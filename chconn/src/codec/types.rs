//! ClickHouse type strings: parsing and canonical formatting.

use std::borrow::Cow;
use std::fmt;

use crate::error::{Error, Result};

pub(crate) const MAX_DEPTH: usize = 32;
pub(crate) const MAX_LEN: usize = 65536;
/// The server's limits on `Dynamic(max_types)` and JSON's `max_dynamic_types`
/// and `max_dynamic_paths`.
pub(crate) const MAX_DYNAMIC_TYPES: u32 = 254;
pub(crate) const MAX_DYNAMIC_PATHS: u32 = 10000;
/// The settings the server leaves out of a type name.
pub(crate) const DEFAULT_DYNAMIC_TYPES: u32 = 32;
pub(crate) const DEFAULT_DYNAMIC_PATHS: u32 = 1024;
/// The server's widest `FixedString`.
pub(crate) const MAX_FIXED_STRING: usize = 0xFF_FFFF;
/// Discriminator 255 is NULL, so a Variant holds at most 255 members.
const MAX_VARIANT_MEMBERS: usize = 255;

/// A parsed ClickHouse column type.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub enum ChType {
    Int8,
    Int16,
    Int32,
    Int64,
    Int128,
    Int256,
    UInt8,
    UInt16,
    UInt32,
    UInt64,
    UInt128,
    UInt256,
    Float32,
    Float64,
    BFloat16,
    Bool,
    String,
    FixedString(usize),
    Date,
    Date32,
    DateTime(Option<String>),
    DateTime64(u8, Option<String>),
    Decimal(u8, u8),
    Uuid,
    Ipv4,
    Ipv6,
    Enum8(Vec<(String, i8)>),
    Enum16(Vec<(String, i16)>),
    Nullable(Box<ChType>),
    LowCardinality(Box<ChType>),
    Array(Box<ChType>),
    Tuple(Vec<(Option<String>, ChType)>),
    Map(Box<ChType>, Box<ChType>),
    Nothing,
    Time,
    Time64(u8),
    Interval(IntervalKind),
    /// `SimpleAggregateFunction(function, inner)`; the function is kept as
    /// written, with any parameters.
    SimpleAggregateFunction(String, Box<ChType>),
    /// A geo alias, kept by name because the server names the type that way
    /// and sorts Variant members by that name; [`GeoKind::structure`] is what
    /// it is on the wire.
    Geo(GeoKind),
    /// `Variant(T1, ...)`, the members in the server's order: by type name in
    /// UTF-8 byte order, as the server writes the names, which depends on its
    /// version. [`parse`] sorts them as the newest servers do; the type of a
    /// column a server sent keeps the order it came in.
    Variant(Vec<ChType>),
    /// `Dynamic` or `Dynamic(max_types=N)`; `None` is the server default (32),
    /// also for `max_types=32` as written.
    Dynamic {
        max_types: Option<u32>,
    },
    /// `JSON` with its optional arguments.
    Json(JsonParams),
    /// A type not modelled yet, kept exactly as written.
    Other(String),
}

/// The geo type aliases.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum GeoKind {
    Point,
    Ring,
    LineString,
    MultiLineString,
    Polygon,
    MultiPolygon,
}

impl GeoKind {
    fn from_type_name(name: &str) -> Option<GeoKind> {
        Some(match name {
            "Point" => GeoKind::Point,
            "Ring" => GeoKind::Ring,
            "LineString" => GeoKind::LineString,
            "MultiLineString" => GeoKind::MultiLineString,
            "Polygon" => GeoKind::Polygon,
            "MultiPolygon" => GeoKind::MultiPolygon,
            _ => return None,
        })
    }

    /// The type's name, as the server writes it.
    pub fn type_name(self) -> &'static str {
        match self {
            GeoKind::Point => "Point",
            GeoKind::Ring => "Ring",
            GeoKind::LineString => "LineString",
            GeoKind::MultiLineString => "MultiLineString",
            GeoKind::Polygon => "Polygon",
            GeoKind::MultiPolygon => "MultiPolygon",
        }
    }

    /// Arrays wrapped around the `Tuple(Float64, Float64)` point.
    fn arrays(self) -> usize {
        match self {
            GeoKind::Point => 0,
            GeoKind::Ring | GeoKind::LineString => 1,
            GeoKind::MultiLineString | GeoKind::Polygon => 2,
            GeoKind::MultiPolygon => 3,
        }
    }

    /// The type this alias stands for: a point tuple in `Array` wrappers.
    pub fn structure(self) -> ChType {
        let mut t = ChType::Tuple(vec![(None, ChType::Float64), (None, ChType::Float64)]);
        for _ in 0..self.arrays() {
            t = ChType::Array(Box::new(t));
        }
        t
    }
}

/// The arguments of a `JSON` type.
///
/// A setting is `None` when the type string leaves it out or gives the
/// server's default (1024 paths, 32 types).
#[derive(Debug, Clone, PartialEq, Default)]
#[non_exhaustive]
pub struct JsonParams {
    pub max_dynamic_paths: Option<u32>,
    pub max_dynamic_types: Option<u32>,
    /// Typed paths, sorted by path in UTF-8 byte order and without repeats.
    pub typed_paths: Vec<(String, ChType)>,
    /// `SKIP path` entries, sorted and without repeats.
    pub skip: Vec<String>,
    /// `SKIP REGEXP 're'` entries, sorted and without repeats.
    pub skip_regexp: Vec<String>,
}

/// The unit of an `Interval` type.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum IntervalKind {
    Nanosecond,
    Microsecond,
    Millisecond,
    Second,
    Minute,
    Hour,
    Day,
    Week,
    Month,
    Quarter,
    Year,
}

impl IntervalKind {
    const ALL: [(IntervalKind, &'static str); 11] = [
        (IntervalKind::Nanosecond, "IntervalNanosecond"),
        (IntervalKind::Microsecond, "IntervalMicrosecond"),
        (IntervalKind::Millisecond, "IntervalMillisecond"),
        (IntervalKind::Second, "IntervalSecond"),
        (IntervalKind::Minute, "IntervalMinute"),
        (IntervalKind::Hour, "IntervalHour"),
        (IntervalKind::Day, "IntervalDay"),
        (IntervalKind::Week, "IntervalWeek"),
        (IntervalKind::Month, "IntervalMonth"),
        (IntervalKind::Quarter, "IntervalQuarter"),
        (IntervalKind::Year, "IntervalYear"),
    ];

    fn from_type_name(name: &str) -> Option<Self> {
        Self::ALL.iter().find(|(_, n)| *n == name).map(|(k, _)| *k)
    }

    fn type_name(self) -> &'static str {
        Self::ALL
            .iter()
            .find(|(k, _)| *k == self)
            .map_or("", |(_, n)| n)
    }
}

/// Whether a `DateTime64` or `Time64` precision is one the server allows:
/// at most 9 digits after the second.
pub(crate) fn subsecond_precision(p: u8) -> std::result::Result<u8, String> {
    match p {
        0..=9 => Ok(p),
        _ => Err(format!("precision {p} is not in 0..=9")),
    }
}

/// Whether a `Decimal` precision and scale are ones the server allows:
/// `digits` (within 1..=76) digits, of which `s` after the point.
pub(crate) fn decimal(
    p: u8,
    s: u8,
    digits: std::ops::RangeInclusive<u8>,
) -> std::result::Result<ChType, String> {
    if !digits.contains(&p) {
        return Err(format!(
            "Decimal precision {p} is not in {}..={}",
            digits.start(),
            digits.end()
        ));
    }
    if s > p {
        return Err(format!("Decimal scale {s} is past its precision {p}"));
    }
    Ok(ChType::Decimal(p, s))
}

/// `n`, when it is no wider than the server allows a `FixedString`.
pub(crate) fn fixed_string_width(n: u64) -> Result<usize> {
    match usize::try_from(n) {
        Ok(n) if n <= MAX_FIXED_STRING => Ok(n),
        _ => Err(Error::Limit {
            what: "FixedString width",
            value: n,
            max: MAX_FIXED_STRING as u64,
        }),
    }
}

/// Parses a ClickHouse type string such as `Array(Nullable(String))`.
///
/// Nesting deeper than 32 or input longer than 64 KiB is an [`Error::Limit`];
/// malformed input is an [`Error::Corrupt`]; types that are not modelled
/// become [`ChType::Other`].
pub fn parse(s: &str) -> Result<ChType> {
    parse_as(s, false)
}

/// [`parse`] for a type a server wrote: the members of a Variant stay in the
/// order given, which is that of its discriminators.
pub(crate) fn parse_sent(s: &str) -> Result<ChType> {
    parse_as(s, true)
}

fn parse_as(s: &str, sent: bool) -> Result<ChType> {
    if s.len() > MAX_LEN {
        return Err(Error::Limit {
            what: "type string length",
            value: s.len() as u64,
            max: MAX_LEN as u64,
        });
    }
    let mut p = Parser {
        src: s,
        pos: 0,
        sent,
        bare: None,
        ordered: true,
        bare_skips: Vec::new(),
    };
    let t = p.ty(1)?;
    p.ws();
    if p.pos < s.len() {
        return Err(p.fail("unexpected trailing input"));
    }
    Ok(t)
}

struct Parser<'a> {
    src: &'a str,
    pos: usize,
    /// See [`parse_sent`].
    sent: bool,
    /// Clears `ordered` at a Variant whose members, as written, a server that
    /// has these words bare orders differently.
    bare: Option<&'static [&'static str]>,
    ordered: bool,
    /// Where the typed JSON paths `skip` without quotes are.
    bare_skips: Vec<usize>,
}

fn is_ident_start(c: u8) -> bool {
    c.is_ascii_alphabetic() || c == b'_'
}

fn is_ident_part(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'_'
}

impl<'a> Parser<'a> {
    fn fail(&self, msg: &str) -> Error {
        Error::Corrupt(format!(
            "invalid type {:?}: {msg} at offset {}",
            self.src, self.pos
        ))
    }

    fn peek(&self) -> Option<u8> {
        self.src.as_bytes().get(self.pos).copied()
    }

    fn ws(&mut self) {
        while matches!(self.peek(), Some(b' ' | b'\t')) {
            self.pos += 1;
        }
    }

    fn eat(&mut self, c: u8) -> bool {
        self.ws();
        if self.peek() == Some(c) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    fn expect(&mut self, c: u8) -> Result<()> {
        if self.eat(c) {
            Ok(())
        } else {
            Err(self.fail(&format!("expected '{}'", c as char)))
        }
    }

    fn ident(&mut self) -> Result<&'a str> {
        let start = self.pos;
        if !self.peek().is_some_and(is_ident_start) {
            return Err(self.fail("expected identifier"));
        }
        while self.peek().is_some_and(is_ident_part) {
            self.pos += 1;
        }
        Ok(&self.src[start..self.pos])
    }

    /// An integer as the text of its digits (optional leading `-`).
    fn int_text(&mut self) -> Result<&'a str> {
        self.ws();
        let start = self.pos;
        if self.peek() == Some(b'-') {
            self.pos += 1;
        }
        let digits = self.pos;
        while self.peek().is_some_and(|c| c.is_ascii_digit()) {
            self.pos += 1;
        }
        if self.pos == digits {
            return Err(self.fail("expected integer"));
        }
        Ok(&self.src[start..self.pos])
    }

    fn int<T: std::str::FromStr>(&mut self) -> Result<T> {
        let t = self.int_text()?;
        t.parse()
            .map_err(|_| self.fail(&format!("integer {t} out of range")))
    }

    /// A `q`-quoted string with backslash escapes and doubled-`q` escapes.
    fn quoted(&mut self, q: u8) -> Result<String> {
        self.ws();
        if self.peek() != Some(q) {
            return Err(self.fail(&format!("expected {}", q as char)));
        }
        self.pos += 1;
        let mut out: Vec<u8> = Vec::new();
        loop {
            let Some(c) = self.peek() else {
                return Err(self.fail("unterminated string"));
            };
            self.pos += 1;
            if c == q {
                if self.peek() != Some(q) {
                    break;
                }
                out.push(q);
                self.pos += 1;
            } else if c == b'\\' {
                let Some(n) = self.peek() else {
                    return Err(self.fail("unterminated string"));
                };
                self.pos += 1;
                out.push(match n {
                    b'n' => b'\n',
                    b't' => b'\t',
                    b'r' => b'\r',
                    b'0' => 0,
                    b'b' => 8,
                    b'f' => 12,
                    other => other,
                });
            } else {
                out.push(c);
            }
        }
        String::from_utf8(out).map_err(|_| self.fail("invalid UTF-8 in string"))
    }

    fn ty(&mut self, depth: usize) -> Result<ChType> {
        if depth > MAX_DEPTH {
            return Err(Error::Limit {
                what: "type nesting depth",
                value: depth as u64,
                max: MAX_DEPTH as u64,
            });
        }
        self.ws();
        let start = self.pos;
        let name = self.ident()?;
        let simple = match name {
            "Int8" => Some(ChType::Int8),
            "Int16" => Some(ChType::Int16),
            "Int32" => Some(ChType::Int32),
            "Int64" => Some(ChType::Int64),
            "Int128" => Some(ChType::Int128),
            "Int256" => Some(ChType::Int256),
            "UInt8" => Some(ChType::UInt8),
            "UInt16" => Some(ChType::UInt16),
            "UInt32" => Some(ChType::UInt32),
            "UInt64" => Some(ChType::UInt64),
            "UInt128" => Some(ChType::UInt128),
            "UInt256" => Some(ChType::UInt256),
            "Float32" => Some(ChType::Float32),
            "Float64" => Some(ChType::Float64),
            "BFloat16" => Some(ChType::BFloat16),
            "Bool" => Some(ChType::Bool),
            "String" => Some(ChType::String),
            "Date" => Some(ChType::Date),
            "Date32" => Some(ChType::Date32),
            "UUID" => Some(ChType::Uuid),
            "IPv4" => Some(ChType::Ipv4),
            "IPv6" => Some(ChType::Ipv6),
            "Nothing" => Some(ChType::Nothing),
            "Time" => Some(ChType::Time),
            _ => IntervalKind::from_type_name(name).map(ChType::Interval),
        };
        let has_args = {
            self.ws();
            self.peek() == Some(b'(')
        };
        if let Some(t) = simple {
            if has_args {
                return Err(self.fail(&format!("{name} takes no arguments")));
            }
            return Ok(t);
        }
        match name {
            "FixedString" => {
                self.expect(b'(')?;
                let n = self.int()?;
                if n == 0 {
                    return Err(self.fail("FixedString(0) has no width"));
                }
                fixed_string_width(n as u64)?;
                self.expect(b')')?;
                Ok(ChType::FixedString(n))
            }
            "DateTime" if !has_args => Ok(ChType::DateTime(None)),
            "DateTime" => {
                self.expect(b'(')?;
                let tz = self.quoted(b'\'')?;
                self.expect(b')')?;
                Ok(ChType::DateTime(Some(tz)))
            }
            "DateTime64" => {
                self.expect(b'(')?;
                let p = self.int()?;
                let tz = if self.eat(b',') {
                    Some(self.quoted(b'\'')?)
                } else {
                    None
                };
                self.expect(b')')?;
                let p = subsecond_precision(p).map_err(|m| self.fail(&m))?;
                Ok(ChType::DateTime64(p, tz))
            }
            "Decimal" => {
                self.expect(b'(')?;
                let p = self.int()?;
                self.expect(b',')?;
                let s = self.int()?;
                self.expect(b')')?;
                decimal(p, s, 1..=76).map_err(|m| self.fail(&m))
            }
            "Decimal32" | "Decimal64" | "Decimal128" | "Decimal256" => {
                let p = match name {
                    "Decimal32" => 9,
                    "Decimal64" => 18,
                    "Decimal128" => 38,
                    _ => 76,
                };
                self.expect(b'(')?;
                let s = self.int()?;
                self.expect(b')')?;
                decimal(p, s, p..=p).map_err(|m| self.fail(&m))
            }
            "Enum8" => Ok(ChType::Enum8(self.enum_body()?)),
            "Enum16" => Ok(ChType::Enum16(self.enum_body()?)),
            "Nullable" | "LowCardinality" | "Array" => {
                self.expect(b'(')?;
                let inner = Box::new(self.ty(depth + 1)?);
                self.expect(b')')?;
                // The server allows Nullable(JSON) but no LowCardinality of these.
                let barred = match name {
                    "Nullable" => matches!(*inner, ChType::Variant(_) | ChType::Dynamic { .. }),
                    "LowCardinality" => {
                        let base = match &*inner {
                            ChType::Nullable(i) => i,
                            i => i,
                        };
                        matches!(
                            *base,
                            ChType::Variant(_) | ChType::Dynamic { .. } | ChType::Json(_)
                        )
                    }
                    _ => false,
                };
                if barred {
                    return Err(self.fail(&format!("{name} cannot wrap {inner}")));
                }
                Ok(match name {
                    "Nullable" => ChType::Nullable(inner),
                    "LowCardinality" => ChType::LowCardinality(inner),
                    _ => ChType::Array(inner),
                })
            }
            "Map" => {
                self.expect(b'(')?;
                let k = self.ty(depth + 1)?;
                self.expect(b',')?;
                let v = self.ty(depth + 1)?;
                self.expect(b')')?;
                Ok(ChType::Map(Box::new(k), Box::new(v)))
            }
            "Tuple" => self.tuple(depth),
            "Time64" => {
                self.expect(b'(')?;
                let p = self.int()?;
                self.expect(b')')?;
                Ok(ChType::Time64(
                    subsecond_precision(p).map_err(|m| self.fail(&m))?,
                ))
            }
            "SimpleAggregateFunction" => {
                self.expect(b'(')?;
                self.ws();
                let at = self.pos;
                self.ident()?;
                self.ws();
                if self.peek() == Some(b'(') {
                    self.skip_parens()?;
                }
                let func = self.src[at..self.pos].to_string();
                self.expect(b',')?;
                let inner = Box::new(self.ty(depth + 1)?);
                self.expect(b')')?;
                Ok(ChType::SimpleAggregateFunction(func, inner))
            }
            "Variant" => self.variant(depth),
            "Dynamic" if !has_args => Ok(ChType::Dynamic { max_types: None }),
            "Dynamic" => {
                self.expect(b'(')?;
                let n = self.setting("max_types", MAX_DYNAMIC_TYPES)?;
                self.expect(b')')?;
                Ok(ChType::Dynamic {
                    max_types: Some(n).filter(|n| *n != DEFAULT_DYNAMIC_TYPES),
                })
            }
            "JSON" => self.json(depth, has_args),
            "Nested" => {
                self.nested_depth(depth, 2)?;
                let ChType::Tuple(fields) = self.tuple(depth + 1)? else {
                    unreachable!("tuple() returns a Tuple")
                };
                if fields.is_empty() || fields.iter().any(|(n, _)| n.is_none()) {
                    return Err(self.fail("Nested needs named elements"));
                }
                Ok(ChType::Array(Box::new(ChType::Tuple(fields))))
            }
            "Point" | "Ring" | "LineString" | "MultiLineString" | "Polygon" | "MultiPolygon" => {
                if has_args {
                    return Err(self.fail(&format!("{name} takes no arguments")));
                }
                let kind = GeoKind::from_type_name(name).expect("matched above");
                // The expansion's floats sit one level below the arrays.
                self.nested_depth(depth, kind.arrays() + 1)?;
                Ok(ChType::Geo(kind))
            }
            _ => {
                if has_args {
                    self.skip_parens()?;
                }
                Ok(ChType::Other(self.src[start..self.pos].to_string()))
            }
        }
    }

    /// `name=N` with N in 0..=max.
    fn setting(&mut self, name: &str, max: u32) -> Result<u32> {
        self.ws();
        let got = self.ident()?;
        if got != name {
            return Err(self.fail(&format!("expected {name}, found {got}")));
        }
        self.expect(b'=')?;
        self.setting_value(name, max)
    }

    fn setting_value(&mut self, name: &str, max: u32) -> Result<u32> {
        let n: u32 = self.int()?;
        if n > max {
            return Err(self.fail(&format!("{name} must be at most {max}")));
        }
        Ok(n)
    }

    fn variant(&mut self, depth: usize) -> Result<ChType> {
        self.expect(b'(')?;
        let mut members: Vec<(String, ChType)> = Vec::new();
        let mut last = String::new();
        loop {
            self.ws();
            let at = self.pos;
            let t = self.ty(depth + 1)?;
            if let Some(bare) = self.bare {
                let name = spelled(&self.src[at..self.pos], bare);
                self.ordered &= last <= name;
                last = name;
            }
            let why = match &t {
                ChType::Nullable(_) => Some("Nullable types"),
                ChType::LowCardinality(i) if matches!(**i, ChType::Nullable(_)) => {
                    Some("Nullable types")
                }
                ChType::Variant(_) => Some("nested Variant types"),
                ChType::Dynamic { .. } => Some("Dynamic"),
                ChType::Nothing => Some("Nothing"),
                _ => None,
            };
            if let Some(why) = why {
                return Err(self.fail(&format!("{why} are not allowed in a Variant")));
            }
            members.push((t.to_string(), t));
            if self.eat(b')') {
                break;
            }
            self.expect(b',')?;
        }
        if members.len() > MAX_VARIANT_MEMBERS {
            return Err(self.fail(&format!(
                "Variant has more than {MAX_VARIANT_MEMBERS} members"
            )));
        }
        let mut names: Vec<&str> = members.iter().map(|(n, _)| n.as_str()).collect();
        names.sort_unstable();
        if let Some(w) = names.windows(2).find(|w| w[0] == w[1]) {
            return Err(self.fail(&format!("Variant has {} twice", w[0])));
        }
        if !self.sent {
            members.sort_by(|a, b| a.0.cmp(&b.0));
        }
        Ok(ChType::Variant(
            members.into_iter().map(|(_, t)| t).collect(),
        ))
    }

    fn json(&mut self, depth: usize, has_args: bool) -> Result<ChType> {
        let mut p = JsonParams::default();
        if has_args {
            self.expect(b'(')?;
            if !self.eat(b')') {
                loop {
                    self.json_arg(depth, &mut p)?;
                    if self.eat(b')') {
                        break;
                    }
                    self.expect(b',')?;
                }
            }
        }
        p.typed_paths.sort_by(|a, b| a.0.cmp(&b.0));
        if let Some(w) = p.typed_paths.windows(2).find(|w| w[0].0 == w[1].0) {
            return Err(self.fail(&format!("JSON has typed path {:?} twice", w[0].0)));
        }
        p.max_dynamic_paths = p.max_dynamic_paths.filter(|n| *n != DEFAULT_DYNAMIC_PATHS);
        p.max_dynamic_types = p.max_dynamic_types.filter(|n| *n != DEFAULT_DYNAMIC_TYPES);
        for v in [&mut p.skip, &mut p.skip_regexp] {
            v.sort();
            v.dedup();
        }
        Ok(ChType::Json(p))
    }

    /// The rest of a JSON path after its first part: `.part` repeated, each
    /// an identifier or back-quoted.
    fn json_path(&mut self, mut path: String) -> Result<String> {
        while self.peek() == Some(b'.') {
            self.pos += 1;
            path.push('.');
            if self.peek() == Some(b'`') {
                path.push_str(&self.quoted(b'`')?);
            } else {
                path.push_str(self.ident()?);
            }
        }
        Ok(path)
    }

    fn json_arg(&mut self, depth: usize, p: &mut JsonParams) -> Result<()> {
        self.ws();
        let first = match self.peek() {
            Some(b'`') => self.quoted(b'`')?,
            _ => {
                let at = self.pos;
                let word = self.ident()?;
                // SKIP and REGEXP read in any case, as the server does; it
                // writes the keyword in capitals, and before 25.8 a typed path
                // of that name without quotes.
                if word.eq_ignore_ascii_case("SKIP") {
                    if (!self.sent || word == "SKIP") && self.skip_arg(p)? {
                        return Ok(());
                    }
                    self.bare_skips.push(at);
                }
                word.to_string()
            }
        };
        let name = self.json_path(first)?;
        self.ws();
        if self.peek() == Some(b'=') {
            self.pos += 1;
            let slot = match name.as_str() {
                "max_dynamic_paths" => (&mut p.max_dynamic_paths, MAX_DYNAMIC_PATHS),
                "max_dynamic_types" => (&mut p.max_dynamic_types, MAX_DYNAMIC_TYPES),
                _ => return Err(self.fail(&format!("unknown JSON setting {name}"))),
            };
            if slot.0.is_some() {
                return Err(self.fail(&format!("{name} given twice")));
            }
            *slot.0 = Some(self.setting_value(&name, slot.1)?);
            return Ok(());
        }
        if !self.peek().is_some_and(is_ident_start) {
            return Err(self.fail("expected a type after the JSON path"));
        }
        let t = self.ty(depth + 1)?;
        p.typed_paths.push((name, t));
        Ok(())
    }

    /// After `SKIP`: a path or `REGEXP 're'`. False (nothing consumed) when
    /// neither follows, so `SKIP` is read as a plain path name.
    fn skip_arg(&mut self, p: &mut JsonParams) -> Result<bool> {
        self.ws();
        match self.peek() {
            Some(b'`') => {
                let first = self.quoted(b'`')?;
                p.skip.push(self.json_path(first)?);
            }
            Some(c) if is_ident_start(c) => {
                let at = self.pos;
                let word = self.ident()?;
                self.ws();
                if word.eq_ignore_ascii_case("REGEXP") && self.peek() == Some(b'\'') {
                    p.skip_regexp.push(self.quoted(b'\'')?);
                } else {
                    self.pos = at;
                    let first = self.ident()?.to_string();
                    let path = self.json_path(first)?;
                    if self.sent && self.peek() == Some(b'(') {
                        // The type of a typed path.
                        self.pos = at;
                        return Ok(false);
                    }
                    p.skip.push(path);
                }
            }
            _ => return Ok(false),
        }
        Ok(true)
    }

    /// Errors when an alias at `depth` expanding to `extra` further levels
    /// would pass the nesting bound.
    fn nested_depth(&self, depth: usize, extra: usize) -> Result<()> {
        if depth + extra > MAX_DEPTH {
            return Err(Error::Limit {
                what: "type nesting depth",
                value: (depth + extra) as u64,
                max: MAX_DEPTH as u64,
            });
        }
        Ok(())
    }

    /// By value, as the server sorts them: a Variant orders its members by their names.
    fn enum_body<T: std::str::FromStr + Ord + Copy>(&mut self) -> Result<Vec<(String, T)>> {
        self.expect(b'(')?;
        let mut out = Vec::new();
        if self.eat(b')') {
            return Ok(out);
        }
        loop {
            let name = self.quoted(b'\'')?;
            self.expect(b'=')?;
            out.push((name, self.int()?));
            if self.eat(b')') {
                out.sort_by_key(|&(_, value)| value);
                return Ok(out);
            }
            self.expect(b',')?;
        }
    }

    fn tuple(&mut self, depth: usize) -> Result<ChType> {
        self.expect(b'(')?;
        let mut out = Vec::new();
        if self.eat(b')') {
            return Ok(ChType::Tuple(out));
        }
        loop {
            self.ws();
            let name = match self.peek() {
                Some(b'`') => Some(self.quoted(b'`')?),
                Some(c) if is_ident_start(c) => {
                    // `name Type` when a second word follows, otherwise a bare type.
                    let at = self.pos;
                    let id = self.ident()?;
                    self.ws();
                    if self.peek().is_some_and(is_ident_start) {
                        Some(id.to_string())
                    } else {
                        self.pos = at;
                        None
                    }
                }
                _ => None,
            };
            out.push((name, self.ty(depth + 1)?));
            if self.eat(b')') {
                return Ok(ChType::Tuple(out));
            }
            self.expect(b',')?;
        }
    }

    /// Skips a balanced `( ... )` group, honouring quoted strings and names.
    fn skip_parens(&mut self) -> Result<()> {
        let mut level = 0usize;
        loop {
            let Some(c) = self.peek() else {
                return Err(self.fail("unbalanced parentheses"));
            };
            match c {
                b'(' => {
                    level += 1;
                    self.pos += 1;
                }
                b')' => {
                    level -= 1;
                    self.pos += 1;
                    if level == 0 {
                        return Ok(());
                    }
                }
                b'\'' | b'`' => {
                    self.quoted(c)?;
                }
                _ => self.pos += 1,
            }
        }
    }
}

fn quote(s: &str, q: char, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    f.write_str(&q.to_string())?;
    for c in s.chars() {
        match c {
            '\n' => f.write_str("\\n")?,
            '\t' => f.write_str("\\t")?,
            '\r' => f.write_str("\\r")?,
            '\0' => f.write_str("\\0")?,
            '\u{8}' => f.write_str("\\b")?,
            '\u{c}' => f.write_str("\\f")?,
            '\\' => f.write_str("\\\\")?,
            c if c == q => write!(f, "\\{q}")?,
            c => write!(f, "{c}")?,
        }
    }
    write!(f, "{q}")
}

/// A string written as is (`None`) or quoted with the given character.
struct Quoted<'a>(&'a str, Option<char>);

impl fmt::Display for Quoted<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.1 {
            Some(q) => quote(self.0, q, f),
            None => f.write_str(self.0),
        }
    }
}

/// The words that servers write bare and 26.8 has in quotes, by version;
/// `skip` is quoted as a typed JSON path only.
const BARE: [((u64, u64), &[&str]); 4] = [
    ((24, 8), &["from", "select", "skip", "values"]),
    ((25, 8), &["from", "select", "values"]),
    ((26, 3), &["from", "values"]),
    ((26, 8), &[]),
];

/// The `bare` words of a server: two sets when it is between two versions
/// known, of which it has either.
fn bare_words(server: (u64, u64)) -> impl Iterator<Item = &'static [&'static str]> {
    let last = BARE.len() - 1;
    let to = BARE.iter().position(|(v, _)| *v >= server).unwrap_or(last);
    let from = BARE.iter().rposition(|(v, _)| *v <= server).unwrap_or(0);
    BARE[from..=to].iter().map(|(_, bare)| *bare)
}

/// Whether `server` has the types `names` in the order given, and the members
/// of the Variants in them. They are in the order of a server, as it wrote them.
pub(crate) fn orders_as(server: (u64, u64), names: &[String]) -> bool {
    // Only these words are written, and so ordered, by version.
    let words = |n: &String| {
        n.split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
            .any(|w| BARE[0].1.iter().any(|b| w.eq_ignore_ascii_case(b)))
    };
    if !names.iter().any(words) {
        return true;
    }
    let names: Vec<_> = names.iter().map(|n| quote_skips(n)).collect();
    bare_words(server).all(|bare| {
        names.iter().map(|n| spelled(n, bare)).is_sorted()
            && names.iter().all(|n| parsed(n, Some(bare)).ordered)
    })
}

/// The parser after `name`, or the part of it that parses: the shared variant
/// among a Dynamic's names is no type.
fn parsed<'a>(name: &'a str, bare: Option<&'static [&'static str]>) -> Parser<'a> {
    let mut p = Parser {
        src: name,
        pos: 0,
        sent: true,
        bare,
        ordered: true,
        bare_skips: Vec::new(),
    };
    let _ = p.ty(1);
    p
}

/// The type name `name` as a server wrote it, with quotes around each typed
/// JSON path `skip`: 24.8 leaves them out, and then reads its own name as the
/// keyword.
pub(crate) fn quote_skips(name: &str) -> Cow<'_, str> {
    let skip = |w: &[u8]| w.eq_ignore_ascii_case(b"skip");
    if !name.contains("JSON") || !name.as_bytes().windows(4).any(skip) {
        return name.into();
    }
    let mut quoted = name.to_string();
    for at in parsed(name, None).bare_skips.into_iter().rev() {
        quoted.insert(at + "skip".len(), '`');
        quoted.insert(at, '`');
    }
    quoted.into()
}

/// The type name `name` of a server as the oldest one writes it.
pub(crate) fn oldest_spelling(name: &str) -> String {
    spelled(&quote_skips(name), BARE[0].1)
}

/// The type name `name`, written by a server or `Display`, as one that has
/// the words `bare` without quotes writes it. A typed JSON path `skip` has its
/// quotes in `name`, see [`quote_skips`].
fn spelled(name: &str, bare: &[&str]) -> String {
    let mut out = String::with_capacity(name.len());
    let unquoted = |s: &str, out: &mut String| {
        for part in s.split_inclusive(|c: char| !c.is_ascii_alphanumeric() && c != '_') {
            let word = part.trim_end_matches(|c: char| !c.is_ascii_alphanumeric() && c != '_');
            let is = |w: &&str| word.eq_ignore_ascii_case(w);
            if ["from", "select", "values"].iter().any(is) && !bare.iter().any(is) {
                out.push_str(&format!("`{word}`{}", &part[word.len()..]));
            } else {
                out.push_str(part);
            }
        }
    };
    let mut rest = name;
    while let Some(at) = rest.find(['`', '\'']) {
        let b = rest.as_bytes();
        let mut end = at + 1;
        // A doubled quote is one in the name.
        while end < b.len() && (b[end] != b[at] || b.get(end + 1) == Some(&b[at])) {
            end += 1 + usize::from(b[end] == b'\\' || b[end] == b[at]);
        }
        if end >= b.len() {
            break;
        }
        unquoted(&rest[..at], &mut out);
        let word = &rest[at + 1..end];
        if b[at] == b'`' && bare.iter().any(|w| word.eq_ignore_ascii_case(w)) {
            out.push_str(word);
        } else {
            out.push_str(&rest[at..=end]);
        }
        rest = &rest[end + 1..];
    }
    unquoted(rest, &mut out);
    out
}

/// Whether the newest servers write a name without quotes: an identifier, but
/// for some words. Older ones quote fewer of them, see [`BARE`].
fn is_plain(name: &str) -> bool {
    const QUOTED: [&str; 7] = [
        "all", "distinct", "from", "null", "select", "table", "values",
    ];
    name.bytes().next().is_some_and(is_ident_start)
        && name.bytes().all(is_ident_part)
        && !QUOTED.iter().any(|w| name.eq_ignore_ascii_case(w))
}

/// How a JSON path is written: bare when it is plain, otherwise
/// back-quoted. A typed path that reads as the SKIP keyword is quoted too.
fn path_quote(path: &str, typed: bool) -> Option<char> {
    if is_plain(path) && !(typed && path.eq_ignore_ascii_case("SKIP")) {
        None
    } else {
        Some('`')
    }
}

fn list<T>(
    f: &mut fmt::Formatter<'_>,
    items: &[T],
    mut each: impl FnMut(&mut fmt::Formatter<'_>, &T) -> fmt::Result,
) -> fmt::Result {
    for (i, it) in items.iter().enumerate() {
        if i > 0 {
            f.write_str(", ")?;
        }
        each(f, it)?;
    }
    Ok(())
}

impl ChType {
    /// The type itself, or the inner type of a `SimpleAggregateFunction`;
    /// a geo alias becomes its structure.
    pub(crate) fn resolved(&self) -> Cow<'_, ChType> {
        let mut t = self;
        while let ChType::SimpleAggregateFunction(_, inner) = t {
            t = inner;
        }
        match t {
            ChType::Geo(k) => Cow::Owned(k.structure()),
            t => Cow::Borrowed(t),
        }
    }

    /// Whether the server versions write the type's name differently, and so
    /// may order it differently among others.
    pub(crate) fn name_varies(&self) -> bool {
        let name = self.to_string();
        BARE.iter().any(|(_, bare)| spelled(&name, bare) != name)
    }

    /// Whether some server version orders the members of a Variant in the type
    /// otherwise than given, by the names `Display` writes.
    pub(crate) fn order_varies(&self) -> bool {
        match self {
            ChType::Variant(members) => {
                let names: Vec<String> = members.iter().map(ToString::to_string).collect();
                members.iter().any(Self::order_varies)
                    || BARE
                        .iter()
                        .any(|(_, bare)| !names.iter().map(|n| spelled(n, bare)).is_sorted())
            }
            ChType::Nullable(t)
            | ChType::LowCardinality(t)
            | ChType::Array(t)
            | ChType::SimpleAggregateFunction(_, t) => t.order_varies(),
            ChType::Map(k, v) => k.order_varies() || v.order_varies(),
            ChType::Tuple(v) => v.iter().any(|(_, t)| t.order_varies()),
            ChType::Json(p) => p.typed_paths.iter().any(|(_, t)| t.order_varies()),
            _ => false,
        }
    }
}

impl fmt::Display for ChType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ChType::Int8 => f.write_str("Int8"),
            ChType::Int16 => f.write_str("Int16"),
            ChType::Int32 => f.write_str("Int32"),
            ChType::Int64 => f.write_str("Int64"),
            ChType::Int128 => f.write_str("Int128"),
            ChType::Int256 => f.write_str("Int256"),
            ChType::UInt8 => f.write_str("UInt8"),
            ChType::UInt16 => f.write_str("UInt16"),
            ChType::UInt32 => f.write_str("UInt32"),
            ChType::UInt64 => f.write_str("UInt64"),
            ChType::UInt128 => f.write_str("UInt128"),
            ChType::UInt256 => f.write_str("UInt256"),
            ChType::Float32 => f.write_str("Float32"),
            ChType::Float64 => f.write_str("Float64"),
            ChType::BFloat16 => f.write_str("BFloat16"),
            ChType::Bool => f.write_str("Bool"),
            ChType::String => f.write_str("String"),
            ChType::FixedString(n) => write!(f, "FixedString({n})"),
            ChType::Date => f.write_str("Date"),
            ChType::Date32 => f.write_str("Date32"),
            ChType::DateTime(None) => f.write_str("DateTime"),
            ChType::DateTime(Some(tz)) => {
                f.write_str("DateTime(")?;
                quote(tz, '\'', f)?;
                f.write_str(")")
            }
            ChType::DateTime64(p, None) => write!(f, "DateTime64({p})"),
            ChType::DateTime64(p, Some(tz)) => {
                write!(f, "DateTime64({p}, ")?;
                quote(tz, '\'', f)?;
                f.write_str(")")
            }
            ChType::Decimal(p, s) => write!(f, "Decimal({p}, {s})"),
            ChType::Uuid => f.write_str("UUID"),
            ChType::Ipv4 => f.write_str("IPv4"),
            ChType::Ipv6 => f.write_str("IPv6"),
            ChType::Enum8(v) => {
                f.write_str("Enum8(")?;
                list(f, v, |f, (n, x)| {
                    quote(n, '\'', f)?;
                    write!(f, " = {x}")
                })?;
                f.write_str(")")
            }
            ChType::Enum16(v) => {
                f.write_str("Enum16(")?;
                list(f, v, |f, (n, x)| {
                    quote(n, '\'', f)?;
                    write!(f, " = {x}")
                })?;
                f.write_str(")")
            }
            ChType::Nullable(t) => write!(f, "Nullable({t})"),
            ChType::LowCardinality(t) => write!(f, "LowCardinality({t})"),
            ChType::Array(t) => write!(f, "Array({t})"),
            ChType::Tuple(v) => {
                f.write_str("Tuple(")?;
                list(f, v, |f, (n, t)| {
                    if let Some(n) = n {
                        if is_plain(n) {
                            f.write_str(n)?;
                        } else {
                            quote(n, '`', f)?;
                        }
                        f.write_str(" ")?;
                    }
                    write!(f, "{t}")
                })?;
                f.write_str(")")
            }
            ChType::Map(k, v) => write!(f, "Map({k}, {v})"),
            ChType::Nothing => f.write_str("Nothing"),
            ChType::Geo(k) => f.write_str(k.type_name()),
            ChType::Time => f.write_str("Time"),
            ChType::Time64(p) => write!(f, "Time64({p})"),
            ChType::Interval(k) => f.write_str(k.type_name()),
            ChType::SimpleAggregateFunction(func, t) => {
                write!(f, "SimpleAggregateFunction({func}, {t})")
            }
            ChType::Variant(members) => {
                f.write_str("Variant(")?;
                list(f, members, |f, t| write!(f, "{t}"))?;
                f.write_str(")")
            }
            ChType::Dynamic { max_types: Some(n) } => write!(f, "Dynamic(max_types={n})"),
            ChType::Dynamic { max_types: None } => f.write_str("Dynamic"),
            ChType::Json(p) => {
                // The server's order: settings, typed paths, SKIPs, SKIP REGEXPs.
                let mut parts: Vec<String> = Vec::new();
                if let Some(n) = p.max_dynamic_types {
                    parts.push(format!("max_dynamic_types={n}"));
                }
                if let Some(n) = p.max_dynamic_paths {
                    parts.push(format!("max_dynamic_paths={n}"));
                }
                for (path, t) in &p.typed_paths {
                    parts.push(format!("{} {t}", Quoted(path, path_quote(path, true))));
                }
                for path in &p.skip {
                    parts.push(format!("SKIP {}", Quoted(path, path_quote(path, false))));
                }
                for re in &p.skip_regexp {
                    parts.push(format!("SKIP REGEXP {}", Quoted(re, Some('\''))));
                }
                if parts.is_empty() {
                    f.write_str("JSON")
                } else {
                    write!(f, "JSON({})", parts.join(", "))
                }
            }
            ChType::Other(s) => f.write_str(s),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn fixture_types() -> Vec<String> {
        let dir = PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/testdata/native"));
        let mut out = Vec::new();
        for e in std::fs::read_dir(dir).expect("fixture dir") {
            let p = e.unwrap().path();
            if p.extension().is_some_and(|x| x == "json") {
                let text = std::fs::read_to_string(&p).unwrap();
                let mut rest = text.as_str();
                while let Some(i) = rest.find("\"type\"") {
                    rest = &rest[i + 6..];
                    let q1 = rest.find('"').unwrap();
                    let body = &rest[q1 + 1..];
                    let mut end = 0;
                    let b = body.as_bytes();
                    while b[end] != b'"' {
                        end += if b[end] == b'\\' { 2 } else { 1 };
                    }
                    out.push(body[..end].replace("\\\"", "\"").replace("\\\\", "\\"));
                    rest = &body[end..];
                }
            }
        }
        out
    }

    #[test]
    fn fixture_types_round_trip() {
        let types = fixture_types();
        assert!(types.len() > 20, "fixtures not found: {}", types.len());
        for s in types {
            let t = parse(&s).unwrap_or_else(|e| panic!("{s}: {e}"));
            assert!(!matches!(t, ChType::Other(_)), "{s} parsed as Other");
            assert_eq!(t.to_string(), s);
        }
    }

    #[test]
    fn deep_nesting_is_limit() {
        let s = format!("{}UInt8{}", "Array(".repeat(40), ")".repeat(40));
        assert!(matches!(
            parse(&s),
            Err(Error::Limit {
                what: "type nesting depth",
                max: 32,
                ..
            })
        ));
        let ok = format!("{}UInt8{}", "Array(".repeat(31), ")".repeat(31));
        assert!(parse(&ok).is_ok());
    }

    #[test]
    fn long_input_is_limit() {
        let s = "a".repeat(65537);
        assert!(matches!(
            parse(&s),
            Err(Error::Limit {
                what: "type string length",
                ..
            })
        ));
    }

    #[test]
    fn unmodelled_is_other() {
        assert_eq!(
            parse("AggregateFunction(sum, UInt64)").unwrap(),
            ChType::Other("AggregateFunction(sum, UInt64)".into())
        );
        assert_eq!(
            parse("Array(Foo(a, `x)`))").unwrap(),
            ChType::Array(Box::new(ChType::Other("Foo(a, `x)`)".into())))
        );
    }

    fn path(s: &str) -> Option<ChType> {
        parse(s).ok()
    }

    fn json(s: &str) -> JsonParams {
        match parse(s).unwrap() {
            ChType::Json(p) => p,
            t => panic!("{s} parsed as {t:?}"),
        }
    }

    #[test]
    fn variant_dynamic_json_round_trip() {
        for s in [
            "Dynamic",
            "Dynamic(max_types=5)",
            "Variant(Array(UInt8), Int64, String)",
            "JSON",
            "JSON(max_dynamic_types=3, max_dynamic_paths=10, `a.c` String, b UInt8, SKIP `x.y`, SKIP REGEXP 'z.*')",
            "JSON(`a b.c` UInt8)",
            "Array(JSON(a Tuple(b Int8)))",
            "JSON(`SKIP` UInt8)",
            "JSON(`skip` UInt8)",
            "JSON(`Skip` UInt8, SKIP SKIP)",
            "JSON(REGEXP UInt8)",
            "JSON(max_dynamic_paths UInt8)",
            "JSON(`SKIP.x` UInt8)",
            "JSON(`a b` UInt8)",
            "JSON(`1a` UInt8)",
        ] {
            let t = parse(s).unwrap_or_else(|e| panic!("{s}: {e}"));
            assert_eq!(t.to_string(), s);
        }
    }

    #[test]
    fn json_reads_dotted_and_quoted_paths_and_skips() {
        let p = json("JSON(a.`b c`.d UInt8, SKIP a.b, SKIP REGEXP 'x')");
        assert_eq!(p.typed_paths, vec![("a.b c.d".to_string(), ChType::UInt8)]);
        assert_eq!(p.skip, vec!["a.b".to_string()]);
        assert_eq!(p.skip_regexp, vec!["x".to_string()]);
        let t = parse("JSON(`SKIP` UInt8)").unwrap();
        assert_eq!(json(&t.to_string()).typed_paths[0].0, "SKIP");
    }

    #[test]
    fn json_reads_skip_and_regexp_in_any_case() {
        assert_eq!(
            parse("JSON(skip a.b, Skip regexp 'x')")
                .unwrap()
                .to_string(),
            "JSON(SKIP `a.b`, SKIP REGEXP 'x')"
        );
    }

    #[test]
    fn skip_is_a_plain_name_outside_json() {
        assert_eq!(
            parse("Tuple(SKIP String)").unwrap(),
            ChType::Tuple(vec![(Some("SKIP".into()), ChType::String)])
        );
    }

    #[test]
    fn variant_members_sort_by_canonical_name() {
        let t = parse("Variant(UInt8, String, Array(UInt8))").unwrap();
        assert_eq!(
            t,
            ChType::Variant(vec![
                ChType::Array(Box::new(ChType::UInt8)),
                ChType::String,
                ChType::UInt8
            ])
        );
        assert_eq!(t.to_string(), "Variant(Array(UInt8), String, UInt8)");
        // Aliases sort by what they expand to: Decimal(9, 2) sorts before Int8.
        assert_eq!(
            parse("Variant(Int8, Decimal32(2))").unwrap().to_string(),
            "Variant(Decimal(9, 2), Int8)"
        );
    }

    #[test]
    fn json_canonical_order_drops_defaults() {
        assert_eq!(
            parse("JSON(b UInt8, a.c String, SKIP x.y, max_dynamic_paths=10)")
                .unwrap()
                .to_string(),
            "JSON(max_dynamic_paths=10, `a.c` String, b UInt8, SKIP `x.y`)"
        );
        assert_eq!(
            parse("JSON(max_dynamic_paths=1024, max_dynamic_types=32, a UInt8)")
                .unwrap()
                .to_string(),
            "JSON(a UInt8)"
        );
        assert_eq!(
            parse("Dynamic(max_types=32)").unwrap().to_string(),
            "Dynamic"
        );
        assert_eq!(
            parse("JSON(SKIP b, SKIP a, SKIP a)").unwrap().to_string(),
            "JSON(SKIP a, SKIP b)"
        );
        assert_eq!(
            parse("JSON(SKIP REGEXP 'b', SKIP REGEXP 'a', SKIP z)")
                .unwrap()
                .to_string(),
            "JSON(SKIP z, SKIP REGEXP 'a', SKIP REGEXP 'b')"
        );
    }

    #[test]
    fn json_typed_paths_sort_by_utf8_bytes() {
        // U+FF5E (3 bytes, EF BD 9E) sorts before U+10000 (4 bytes, F0 ...)
        // in UTF-8, though after it in UTF-16.
        let p = json(&format!(
            "JSON(`{}` UInt8, `{}` UInt8, b UInt8)",
            '\u{10000}', '\u{ff5e}'
        ));
        let names: Vec<&str> = p.typed_paths.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(names, ["b", "\u{ff5e}", "\u{10000}"]);
    }

    #[test]
    fn variant_sorts_geo_by_alias_name() {
        for (s, want) in [
            (
                "Variant(Point, String, Int8)",
                "Variant(Int8, Point, String)",
            ),
            ("Variant(Ring, Array(UInt8))", "Variant(Array(UInt8), Ring)"),
            ("Variant(Ring, LineString)", "Variant(LineString, Ring)"),
            (
                "Variant(Array(Point), Array(Ring), Int8)",
                "Variant(Array(Point), Array(Ring), Int8)",
            ),
        ] {
            let t = parse(s).unwrap();
            assert_eq!(t.to_string(), want, "{s}");
            assert_eq!(parse(want).unwrap(), t);
        }
    }

    #[test]
    fn defaults_normalize_so_display_round_trips() {
        assert_eq!(
            parse("Dynamic(max_types=32)").unwrap(),
            ChType::Dynamic { max_types: None }
        );
        let p = json("JSON(max_dynamic_paths=1024, max_dynamic_types=32, a UInt8)");
        assert_eq!((p.max_dynamic_paths, p.max_dynamic_types), (None, None));
        for s in [
            "Dynamic(max_types=32)",
            "Dynamic(max_types=5)",
            "JSON(max_dynamic_paths=1024, max_dynamic_types=7, SKIP b, SKIP a)",
            "Variant(Point, String, Int8)",
        ] {
            let t = parse(s).unwrap();
            assert_eq!(parse(&t.to_string()).unwrap(), t, "{s}");
        }
    }

    #[test]
    fn nullable_json_is_allowed() {
        assert!(parse("Nullable(JSON)").is_ok());
        assert!(parse("Array(Nullable(JSON(a UInt8)))").is_ok());
    }

    #[test]
    fn variant_dynamic_json_depth_counts() {
        let n = |k: usize, open: &str, inner: &str| {
            format!("{}{inner}{}", open.repeat(k), ")".repeat(k))
        };
        // Variant and JSON add one level per container, like Array.
        assert!(parse(&n(30, "Array(", "Variant(UInt8)")).is_ok());
        assert!(matches!(
            parse(&n(31, "Array(", "Variant(UInt8)")),
            Err(Error::Limit { .. })
        ));
        assert!(parse(&n(30, "Array(", "JSON(a UInt8)")).is_ok());
        assert!(matches!(
            parse(&n(31, "Array(", "JSON(a UInt8)")),
            Err(Error::Limit { .. })
        ));
    }

    #[test]
    fn variant_dynamic_json_malformed_is_err() {
        for s in [
            "JSON(`a UInt8)",
            "JSON(SKIP `a)",
            "JSON(a UInt8, SKIP REGEXP 'x)",
            "Variant()",
            "Variant(String",
            "Variant(String,)",
            "Dynamic(max_types=)",
            "Dynamic(max_types)",
            "Dynamic(",
            "Dynamic(5)",
            "Dynamic(max_paths=5)",
            "Dynamic(max_types=255)",
            "Dynamic(max_types=-1)",
            "Dynamic(max_types=5, max_types=6)",
            "JSON(max_dynamic_paths=)",
            "JSON(max_dynamic_paths=x)",
            "JSON(max_types=1)",
            "JSON(UInt8)",
            "JSON(max_dynamic_types=255)",
            "JSON(max_dynamic_paths=10001)",
            "JSON(max_dynamic_paths=-1)",
            "JSON(max_dynamic_paths=1, max_dynamic_paths=2)",
            "JSON(a UInt8, a String)",
            "JSON(a UInt8, `a` String)",
            "JSON(a.`b UInt8)",
            "JSON(a. UInt8)",
            "JSON(a UInt8",
            "Nullable(Variant(String))",
            "Nullable(Dynamic)",
            "LowCardinality(JSON)",
            "LowCardinality(Variant(String))",
            "LowCardinality(Nullable(JSON))",
            "LowCardinality(Dynamic)",
            "Variant(Nullable(String))",
            "Variant(LowCardinality(Nullable(String)))",
            "Variant(String, Variant(UInt8))",
            "Variant(Dynamic)",
            "Variant(Nothing)",
            "Variant(String, String)",
            "Variant(String, Array(UInt8), Array(UInt8))",
            "Dynamic extra",
        ] {
            assert!(path(s).is_none(), "{s} parsed");
        }
        let many = (0..256)
            .map(|i| format!("FixedString({})", i + 1))
            .collect::<Vec<_>>()
            .join(", ");
        assert!(parse(&format!("Variant({many})")).is_err());
    }

    #[test]
    fn decimal_aliases_normalize() {
        assert_eq!(parse("Decimal64(4)").unwrap(), ChType::Decimal(18, 4));
        assert_eq!(parse("Decimal256(1)").unwrap(), ChType::Decimal(76, 1));
    }

    #[test]
    fn enum_values_are_in_the_server_order() {
        assert_eq!(
            parse("Variant(Enum8('a' = 1, 'b' = -2), Enum8('b' = 1, 'a' = -2))")
                .unwrap()
                .to_string(),
            "Variant(Enum8('a' = -2, 'b' = 1), Enum8('b' = -2, 'a' = 1))"
        );
    }

    #[test]
    fn escapes_round_trip() {
        for s in [
            r"Enum8('it\'s' = 1, 'a\\b' = 2)",
            r"DateTime('a\'b')",
            r"Tuple(`a b` String, c UInt8)",
        ] {
            assert_eq!(parse(s).unwrap().to_string(), s);
        }
        assert_eq!(
            parse(r"Enum8('it\'s' = 1)").unwrap(),
            ChType::Enum8(vec![("it's".into(), 1)])
        );
    }

    #[test]
    fn precision_and_scale_out_of_range_are_corrupt() {
        for s in [
            "DateTime64(10)",
            "DateTime64(255)",
            "DateTime64(10, 'UTC')",
            "Time64(10)",
            "Decimal(0, 0)",
            "Decimal(9, 10)",
            "Decimal(77, 0)",
            "Decimal(200, 0)",
            "Decimal32(10)",
            "Decimal256(77)",
        ] {
            assert!(matches!(parse(s), Err(Error::Corrupt(_))), "{s}");
        }
        for (s, t) in [
            ("DateTime64(9)", ChType::DateTime64(9, None)),
            ("Time64(0)", ChType::Time64(0)),
            ("Decimal(1, 0)", ChType::Decimal(1, 0)),
            ("Decimal(76, 76)", ChType::Decimal(76, 76)),
            ("Decimal32(9)", ChType::Decimal(9, 9)),
            ("Decimal256(76)", ChType::Decimal(76, 76)),
        ] {
            assert_eq!(parse(s).unwrap(), t, "{s}");
        }
    }

    #[test]
    fn malformed_is_corrupt() {
        for s in [
            "Array(UInt8",
            "Array(UInt8))",
            "FixedString(x)",
            "FixedString(-1)",
            "FixedString(0)",
            "Enum8('a' = 300)",
            "Enum8('a' 1)",
            "Variant(String",
            "",
            "UInt8(1)",
        ] {
            assert!(matches!(parse(s), Err(Error::Corrupt(_))), "{s}");
        }
        // Wider than the server allows.
        assert_eq!(
            parse("FixedString(16777215)").unwrap(),
            ChType::FixedString(0xFF_FFFF)
        );
        assert!(matches!(
            parse("FixedString(16777216)"),
            Err(Error::Limit { .. })
        ));
    }

    #[test]
    fn parses_time_interval_and_simple_aggregate() {
        assert_eq!(parse("Time").unwrap(), ChType::Time);
        assert_eq!(parse("Time64(3)").unwrap(), ChType::Time64(3));
        assert_eq!(
            parse("IntervalSecond").unwrap(),
            ChType::Interval(IntervalKind::Second)
        );
        assert_eq!(
            parse("IntervalYear").unwrap(),
            ChType::Interval(IntervalKind::Year)
        );
        assert_eq!(
            parse("SimpleAggregateFunction(sum, UInt64)").unwrap(),
            ChType::SimpleAggregateFunction("sum".into(), Box::new(ChType::UInt64))
        );
        assert_eq!(
            parse("SimpleAggregateFunction(groupUniqArrayArray(10), Array(UInt8))").unwrap(),
            ChType::SimpleAggregateFunction(
                "groupUniqArrayArray(10)".into(),
                Box::new(ChType::Array(Box::new(ChType::UInt8)))
            )
        );
    }

    #[test]
    fn aliases_resolve_to_structure() {
        let point = || parse("Tuple(Float64, Float64)").unwrap();
        let arr = |t| ChType::Array(Box::new(t));
        assert_eq!(
            parse("Nested(a String, b UInt8)").unwrap(),
            parse("Array(Tuple(a String, b UInt8))").unwrap()
        );
        let geo = |s: &str| match parse(s).unwrap() {
            ChType::Geo(k) => k.structure(),
            t => panic!("{s} parsed as {t:?}"),
        };
        assert_eq!(geo("Point"), point());
        assert_eq!(geo("Ring"), arr(point()));
        assert_eq!(geo("LineString"), arr(point()));
        assert_eq!(geo("MultiLineString"), arr(arr(point())));
        assert_eq!(geo("Polygon"), arr(arr(point())));
        assert_eq!(geo("MultiPolygon"), arr(arr(arr(point()))));
        assert_eq!(
            parse("Array(Nullable(Point))").unwrap(),
            arr(ChType::Nullable(Box::new(ChType::Geo(GeoKind::Point))))
        );
    }

    #[test]
    fn alias_expansion_stays_in_depth_bound() {
        let wrap =
            |n: usize, inner: &str| format!("{}{inner}{}", "Array(".repeat(n), ")".repeat(n));
        // Point's floats sit one level below the alias.
        assert!(parse(&wrap(31, "Point")).is_err());
        assert!(parse(&wrap(30, "Point")).is_ok());
        assert!(parse(&wrap(28, "MultiPolygon")).is_err());
        assert!(parse(&wrap(27, "MultiPolygon")).is_ok());
        assert!(matches!(
            parse(&wrap(30, "Nested(a UInt8)")),
            Err(Error::Limit { .. })
        ));
        assert!(parse(&wrap(29, "Nested(a UInt8)")).is_ok());
    }

    #[test]
    fn alias_misuse_is_corrupt() {
        for s in [
            "Point(1)",
            "Nested()",
            "Nested(UInt8)",
            "Time64",
            "Time(3)",
            "IntervalDay(1)",
        ] {
            assert!(matches!(parse(s), Err(Error::Corrupt(_))), "{s}");
        }
    }

    #[test]
    fn display_roundtrips_new_types() {
        for s in [
            "Time",
            "Time64(6)",
            "IntervalNanosecond",
            "IntervalMicrosecond",
            "IntervalMillisecond",
            "IntervalSecond",
            "IntervalMinute",
            "IntervalHour",
            "IntervalDay",
            "IntervalWeek",
            "IntervalMonth",
            "IntervalQuarter",
            "IntervalYear",
            "SimpleAggregateFunction(sum, UInt64)",
            "SimpleAggregateFunction(groupUniqArrayArray(10), Array(UInt8))",
            "Array(Nullable(Time64(3)))",
        ] {
            let t = parse(s).unwrap();
            assert_eq!(t.to_string(), s);
            assert_eq!(parse(&t.to_string()).unwrap(), t);
        }
        for s in [
            "Point",
            "Ring",
            "Polygon",
            "MultiPolygon",
            "Nested(a String, b UInt8)",
        ] {
            let t = parse(s).unwrap();
            assert_eq!(parse(&t.to_string()).unwrap(), t, "{s}");
        }
        for k in [
            "Point",
            "Ring",
            "LineString",
            "MultiLineString",
            "Polygon",
            "MultiPolygon",
        ] {
            assert_eq!(parse(k).unwrap().to_string(), k);
        }
        assert_eq!(
            parse("Nested(a String)").unwrap().to_string(),
            "Array(Tuple(a String))"
        );
    }

    /// The spelling of 26.8; 24.8 leaves out some of the quotes.
    #[test]
    fn reserved_names_are_quoted() {
        for t in [
            "Tuple(`all` UInt8, `ALL` UInt8, `distinct` UInt8, `from` UInt8, `null` UInt8, \
             `select` UInt8, `table` UInt8, `Values` UInt8, array UInt8, where UInt8, tables UInt8)",
            "JSON(`from` UInt8, `skip` UInt8, `values` UInt8, SKIP b, SKIP `select`, SKIP `table`)",
        ] {
            assert_eq!(parse(t).unwrap().to_string(), t);
            assert_eq!(
                parse(&t.replace("`table`", "table")).unwrap().to_string(),
                t
            );
        }
    }

    /// A server writes the keyword SKIP in capitals, and before 25.8 the path
    /// `skip` without quotes.
    #[test]
    fn bare_skip_of_a_server_is_a_path() {
        for (sent, want) in [
            ("JSON(skip UInt8)", "JSON(`skip` UInt8)"),
            (
                "JSON(a Int8, skip Array(UInt8), SKIP skip, SKIP REGEXP 'x')",
                "JSON(a Int8, `skip` Array(UInt8), SKIP skip, SKIP REGEXP 'x')",
            ),
            ("JSON(SKIP Array(UInt8))", "JSON(`SKIP` Array(UInt8))"),
            ("JSON(SKIP a.b, SKIP `c d`)", "JSON(SKIP `a.b`, SKIP `c d`)"),
        ] {
            assert_eq!(parse_sent(sent).unwrap().to_string(), want, "{sent}");
        }
        assert_eq!(quote_skips("JSON (skip UInt8)"), "JSON (`skip` UInt8)");
        // By hand it is the keyword, in any case.
        assert_eq!(parse("JSON(skip a)").unwrap().to_string(), "JSON(SKIP a)");
    }
}
