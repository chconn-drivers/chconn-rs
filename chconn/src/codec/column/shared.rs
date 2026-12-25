//! Values that `Dynamic` keeps outside its typed members, in its shared
//! variant, and that JSON keeps in its shared data: each is the server's
//! binary encoding of a data type (one tag byte, then the type's
//! parameters), then a value of that type in binary (RowBinary) encoding.
//!
//! A value is decoded by laying it out as one row of the type's Native column
//! and reading that with the type's [`AnyColumn`], so it holds exactly what a
//! column of that type read from the server would.

use super::dynamic::value_type;
use super::num::put_le;
use super::{AnyColumn, Column};
use crate::codec::block::wire_error;
use crate::codec::reader::Reader;
use crate::codec::types::{
    ChType, DEFAULT_DYNAMIC_PATHS, DEFAULT_DYNAMIC_TYPES, GeoKind, IntervalKind, JsonParams,
    MAX_DEPTH, MAX_DYNAMIC_TYPES, MAX_LEN, decimal, fixed_string_width, parse_sent,
    subsecond_precision,
};
use crate::error::{DecodeError, Error};

/// The name the server gives Dynamic's shared variant among its members.
pub(crate) const SHARED: &str = "SharedVariant";

/// The cells a shared value may add beyond one per byte of it: Array and
/// Map elements (by the slots they fill) and default cells, which its
/// bytes alone do not bound.
const BASE_CELLS: usize = 1 << 20;

/// The Native bytes of a default that cost one cell of the budget.
const CELL_BYTES: usize = 8;

/// Interval kinds by their binary index.
const INTERVALS: [IntervalKind; 11] = [
    IntervalKind::Nanosecond,
    IntervalKind::Microsecond,
    IntervalKind::Millisecond,
    IntervalKind::Second,
    IntervalKind::Minute,
    IntervalKind::Hour,
    IntervalKind::Day,
    IntervalKind::Week,
    IntervalKind::Month,
    IntervalKind::Quarter,
    IntervalKind::Year,
];

/// Decodes one value of a Dynamic's shared variant or a JSON's shared data
/// (see [`DynValue::Shared`](super::DynValue::Shared) and
/// [`JsonValue::Shared`](super::JsonValue::Shared)): its type, and a
/// one-row column of that type holding it. A NULL is `Nothing` with a
/// one-row [`Nothing`](super::Nothing) column. A JSON value's paths other
/// than its typed paths are in the column's shared data.
///
/// [`Error::Unsupported`] names a type this crate has no column for (or one
/// whose binary encoding it does not read); [`Error::Corrupt`] for bytes
/// that are not one whole value, [`Error::Limit`] for a type nested deeper
/// than 32.
///
/// What a value may add is bounded by its length: 2^20 cells plus one per
/// byte. Each Array and Map element spends a cell, and so does each default
/// the value implies but does not hold (a NULL of a Nullable, a JSON typed
/// path a row lacks, a nullable LowCardinality's dictionary default): a
/// scalar default spends a cell per 8 bytes of its Native width
/// (`FixedString(N)` is N bytes), at least one. So a value with very many
/// NULLs of a wide type is [`Error::Corrupt`] even when the server sent it.
pub fn decode_shared(bytes: &[u8]) -> Result<(ChType, AnyColumn), Error> {
    decode_checked(bytes, false)
}

/// [`decode_shared`]; when `strict`, also an error when the value holds a
/// Dynamic or JSON value of a type no server has.
fn decode_checked(bytes: &[u8], strict: bool) -> Result<(ChType, AnyColumn), Error> {
    decode(bytes, strict).map_err(|e| match e {
        DecodeError::NeedMore(_) => Error::Corrupt("truncated shared variant value".into()),
        e => e.into(),
    })
}

/// The cells a value being decoded may still add.
struct Cells {
    left: usize,
    /// Holds the types encoded to check them, when [`decode_checked`] does.
    strict: Option<Vec<u8>>,
}

fn decode(bytes: &[u8], strict: bool) -> Result<(ChType, AnyColumn), DecodeError> {
    let mut r = Reader::new(bytes);
    let t = read_type(&mut r, 1)?;
    let mut col = AnyColumn::for_type(&t).map_err(wire_error)?;
    // Every Array and Map element and every default cell of the whole value
    // spends from one budget, so the work stays linear in the input.
    let mut budget = Cells {
        left: BASE_CELLS + bytes.len(),
        strict: strict.then(Vec::new),
    };
    let mut g = Gather::of(&t, 1, &mut budget)?;
    g.add(&mut r, &mut budget)?;
    if r.remaining() != 0 {
        return Err(DecodeError::Corrupt(format!(
            "{} bytes after a shared variant value of {t}",
            r.remaining()
        )));
    }
    let mut native = Vec::new();
    g.prefix(&mut native);
    g.data(&mut native);
    let mut nr = Reader::new(&native);
    col.read_prefix(&mut nr)?;
    col.read(&mut nr, 1)?;
    if nr.remaining() != 0 {
        return Err(DecodeError::Corrupt(format!(
            "shared variant value of {t} did not lay out as one row"
        )));
    }
    Ok((t, col))
}

fn corrupt(what: &str) -> DecodeError {
    DecodeError::Corrupt(format!("invalid binary type: {what}"))
}

/// A count of items that each take at least one byte: more than are left
/// cannot be real.
fn items(r: &mut Reader<'_>, what: &str) -> Result<usize, DecodeError> {
    let n = r.uvarint()?;
    match usize::try_from(n) {
        Ok(n) if n <= r.remaining() => Ok(n),
        _ => Err(corrupt(&format!("{n} {what}, more than the bytes left"))),
    }
}

fn utf8(r: &mut Reader<'_>, what: &str) -> Result<String, DecodeError> {
    let b = r.string()?;
    if b.len() > MAX_LEN {
        return Err(DecodeError::Limit {
            what: "binary type string length",
            value: b.len() as u64,
            max: MAX_LEN as u64,
        });
    }
    String::from_utf8(b.to_vec()).map_err(|_| corrupt(&format!("{what} is not UTF-8")))
}

/// Reads one binary-encoded data type (the server's `BinaryTypeEncoding`).
pub(crate) fn read_type(r: &mut Reader<'_>, depth: usize) -> Result<ChType, DecodeError> {
    if depth > MAX_DEPTH {
        return Err(DecodeError::Limit {
            what: "type nesting depth",
            value: depth as u64,
            max: MAX_DEPTH as u64,
        });
    }
    let inner = |r: &mut Reader<'_>| read_type(r, depth + 1).map(Box::new);
    let tag = r.u8()?;
    Ok(match tag {
        0x00 => ChType::Nothing,
        0x01 => ChType::UInt8,
        0x02 => ChType::UInt16,
        0x03 => ChType::UInt32,
        0x04 => ChType::UInt64,
        0x05 => ChType::UInt128,
        0x06 => ChType::UInt256,
        0x07 => ChType::Int8,
        0x08 => ChType::Int16,
        0x09 => ChType::Int32,
        0x0a => ChType::Int64,
        0x0b => ChType::Int128,
        0x0c => ChType::Int256,
        0x0d => ChType::Float32,
        0x0e => ChType::Float64,
        0x0f => ChType::Date,
        0x10 => ChType::Date32,
        0x11 => ChType::DateTime(None),
        0x12 => ChType::DateTime(Some(utf8(r, "time zone")?)),
        0x13 => ChType::DateTime64(subsecond_precision(r.u8()?).map_err(|m| corrupt(&m))?, None),
        0x14 => {
            let p = subsecond_precision(r.u8()?).map_err(|m| corrupt(&m))?;
            ChType::DateTime64(p, Some(utf8(r, "time zone")?))
        }
        0x15 => ChType::String,
        0x16 => ChType::FixedString(fixed_string_width(r.uvarint()?).map_err(wire_error)?),
        0x17 => {
            let mut v = Vec::new();
            for _ in 0..items(r, "Enum8 values")? {
                let name = utf8(r, "Enum8 name")?;
                v.push((name, r.u8()? as i8));
            }
            v.sort_by_key(|&(_, value)| value);
            ChType::Enum8(v)
        }
        0x18 => {
            let mut v = Vec::new();
            for _ in 0..items(r, "Enum16 values")? {
                let name = utf8(r, "Enum16 name")?;
                let b = r.bytes(2)?;
                v.push((name, i16::from_le_bytes([b[0], b[1]])));
            }
            v.sort_by_key(|&(_, value)| value);
            ChType::Enum16(v)
        }
        0x19..=0x1c => {
            // The server names the width by the precision: Decimal32 holds 1
            // to 9 digits, Decimal64 10 to 18, Decimal128 19 to 38 and
            // Decimal256 39 to 76. Another precision would not fit the
            // values' width.
            let digits = [1..=9, 10..=18, 19..=38, 39..=76][usize::from(tag - 0x19)].clone();
            let p = r.u8()?;
            decimal(p, r.u8()?, digits).map_err(|m| corrupt(&m))?
        }
        0x1d => ChType::Uuid,
        0x1e => ChType::Array(inner(r)?),
        0x1f => {
            let mut v = Vec::new();
            for _ in 0..items(r, "Tuple elements")? {
                v.push((None, read_type(r, depth + 1)?));
            }
            ChType::Tuple(v)
        }
        0x20 | 0x2f => {
            let mut v = Vec::new();
            for _ in 0..items(r, "Tuple elements")? {
                let name = utf8(r, "Tuple element name")?;
                v.push((Some(name), read_type(r, depth + 1)?));
            }
            let t = ChType::Tuple(v);
            if tag == 0x2f {
                ChType::Array(Box::new(t))
            } else {
                t
            }
        }
        0x22 => {
            let k = r.u8()?;
            ChType::Interval(
                *INTERVALS
                    .get(usize::from(k))
                    .ok_or_else(|| corrupt("Interval kind"))?,
            )
        }
        0x23 => ChType::Nullable(inner(r)?),
        0x26 => ChType::LowCardinality(inner(r)?),
        0x27 => {
            let k = inner(r)?;
            ChType::Map(k, inner(r)?)
        }
        0x28 => ChType::Ipv4,
        0x29 => ChType::Ipv6,
        0x2a => {
            let n = items(r, "Variant members")?;
            if n > 255 {
                return Err(corrupt("a Variant of more than 255 members"));
            }
            let mut v = Vec::with_capacity(n);
            for _ in 0..n {
                v.push(read_type(r, depth + 1)?);
            }
            ChType::Variant(v)
        }
        0x2b => {
            let n = u32::from(r.u8()?);
            if n > MAX_DYNAMIC_TYPES {
                return Err(corrupt(&format!("Dynamic(max_types={n})")));
            }
            ChType::Dynamic {
                max_types: Some(n).filter(|n| *n != DEFAULT_DYNAMIC_TYPES),
            }
        }
        0x2c => {
            let name = utf8(r, "custom type name")?;
            parse_sent(&name).map_err(wire_error)?
        }
        0x2d => ChType::Bool,
        0x30 => read_json_type(r, depth)?,
        0x31 => ChType::BFloat16,
        0x32 => ChType::Time,
        0x34 => ChType::Time64(subsecond_precision(r.u8()?).map_err(|m| corrupt(&m))?),
        0x21 => return Err(DecodeError::Unsupported("Set".into())),
        0x24 => return Err(DecodeError::Unsupported("Function".into())),
        0x25 => return Err(DecodeError::Unsupported("AggregateFunction".into())),
        0x2e => return Err(DecodeError::Unsupported("SimpleAggregateFunction".into())),
        t => return Err(DecodeError::Unsupported(format!("binary type 0x{t:02x}"))),
    })
}

/// The type of a value inside a Dynamic or JSON value.
fn inner_type(r: &mut Reader<'_>, depth: usize, budget: &mut Cells) -> Result<ChType, DecodeError> {
    let t = read_type(r, depth)?;
    if let Some(w) = &mut budget.strict {
        w.clear();
        write_type(&t, w).map_err(|e| DecodeError::Corrupt(e.to_string()))?;
    }
    Ok(t)
}

/// The parameters of a binary-encoded JSON type, named as the server names
/// the type.
fn read_json_type(r: &mut Reader<'_>, depth: usize) -> Result<ChType, DecodeError> {
    r.u8()?; // serialization version
    let paths = r.uvarint()?;
    let paths = u32::try_from(paths).map_err(|_| corrupt("JSON max_dynamic_paths"))?;
    let types = u32::from(r.u8()?);
    let mut p = JsonParams {
        max_dynamic_paths: Some(paths).filter(|n| *n != DEFAULT_DYNAMIC_PATHS),
        max_dynamic_types: Some(types).filter(|n| *n != DEFAULT_DYNAMIC_TYPES),
        ..JsonParams::default()
    };
    for _ in 0..items(r, "JSON typed paths")? {
        let path = utf8(r, "JSON path")?;
        p.typed_paths.push((path, read_type(r, depth + 1)?));
    }
    p.typed_paths.sort_by(|a, b| a.0.cmp(&b.0));
    p.typed_paths.dedup_by(|a, b| a.0 == b.0);
    for v in [&mut p.skip, &mut p.skip_regexp] {
        for _ in 0..items(r, "JSON SKIP entries")? {
            v.push(utf8(r, "JSON SKIP entry")?);
        }
        v.sort();
        v.dedup();
    }
    Ok(ChType::Json(p))
}

/// Whether a binary value of `t` takes no bytes.
fn no_bytes(t: &ChType) -> bool {
    match t {
        ChType::Nothing => true,
        ChType::Tuple(v) => v.iter().all(|(_, t)| no_bytes(t)),
        _ => false,
    }
}

/// The slots one value of `t` fills: one, or one per field of a Tuple,
/// however deep.
fn slots(t: &ChType) -> usize {
    match &*t.resolved() {
        ChType::Tuple(v) => v
            .iter()
            .fold(0usize, |n, (_, t)| n.saturating_add(slots(t)))
            .max(1),
        _ => 1,
    }
}

/// An Array or Map element count: each element takes at least a byte unless
/// none of `types` takes any. Every element spends from `budget`, shared by
/// the whole value, the `each` slots it fills (the [`slots`] of `types`), so
/// nested elements of no bytes and Tuples of many fields of no bytes cannot
/// multiply.
fn count(
    r: &mut Reader<'_>,
    budget: &mut Cells,
    types: &[&ChType],
    each: usize,
) -> Result<usize, DecodeError> {
    let n = r.uvarint()?;
    let left = r.remaining() as u64;
    if n > left && !types.iter().all(|t| no_bytes(t)) {
        return Err(DecodeError::Corrupt(format!(
            "binary value has {n} elements, more than its {left} bytes hold"
        )));
    }
    match usize::try_from(n) {
        Ok(n) if n.checked_mul(each).is_some_and(|c| c <= budget.left) => {
            budget.left -= n * each;
            Ok(n)
        }
        _ => Err(over_budget()),
    }
}

fn over_budget() -> DecodeError {
    DecodeError::Corrupt("binary value has more elements than its bytes allow".into())
}

/// Spends `n` from `budget`, as the cells of a default value.
fn spend(budget: &mut Cells, n: usize) -> Result<(), DecodeError> {
    match budget.left.checked_sub(n) {
        Some(left) => {
            budget.left = left;
            Ok(())
        }
        None => Err(over_budget()),
    }
}

fn put_u64(w: &mut Vec<u8>, n: u64) {
    w.extend_from_slice(&n.to_le_bytes());
}

/// Binary values of one type, gathered into the Native layout of a column
/// of that type.
enum Gather {
    /// A type whose binary value is one Native row; `col` measures it.
    Scalar {
        col: AnyColumn,
        data: Vec<u8>,
        /// Its default's Native bytes in [`CELL_BYTES`] cells, at least 1.
        width: usize,
    },
    /// No bytes in binary, one placeholder byte per row in Native.
    Nothing {
        rows: usize,
    },
    Nullable {
        nulls: Vec<u8>,
        inner: Box<Gather>,
        /// `inner`'s [`width`](Gather::width), spent on each NULL.
        width: usize,
    },
    Array {
        el: ChType,
        /// The [`slots`] of `el`.
        slots: usize,
        ends: Vec<u64>,
        inner: Box<Gather>,
    },
    Map {
        types: Box<(ChType, ChType)>,
        /// The [`slots`] of a key and a value.
        slots: usize,
        ends: Vec<u64>,
        keys: Box<Gather>,
        values: Box<Gather>,
    },
    Tuple(Vec<Gather>),
    /// Each row its own dictionary key (UInt32 keys); key 0 is NULL when
    /// the dictionary is Nullable.
    LowCardinality {
        nullable: bool,
        dict: Box<Gather>,
        dict_len: u32,
        keys: Vec<u32>,
    },
    Variant {
        members: Vec<Gather>,
        disc: Vec<u8>,
    },
    Dynamic(Box<DynGather>),
    Json(Box<JsonGather>),
}

/// A Dynamic in the V1 serialization: a member per type its values have;
/// past `max_types` types, or of a type that server versions name or order
/// differently, values keep their binary form in the shared variant.
struct DynGather {
    max_types: u32,
    depth: usize,
    /// By type name.
    types: Vec<(String, Gather)>,
    shared: Vec<Vec<u8>>,
    /// Each row: `None` for NULL, else its type's index or `types.len()` for
    /// the shared variant (renumbered on write).
    rows: Vec<Option<usize>>,
}

const SHARED_ROW: usize = usize::MAX;

/// A JSON in the V1 serialization with no dynamic paths: the typed paths,
/// and every other path in the shared data, as its binary type and value.
struct JsonGather {
    depth: usize,
    /// Sorted by path, as the type lists them; each with its
    /// [`width`](Gather::width), spent on each row without it.
    typed: Vec<(String, Gather, usize)>,
    /// Each row's end in `shared`.
    ends: Vec<u64>,
    /// Each row's other paths, sorted, and their values.
    shared: Vec<(Vec<u8>, Vec<u8>)>,
}

impl Gather {
    /// A gather of `t`; a default it starts with spends from `budget`.
    fn of(t: &ChType, depth: usize, budget: &mut Cells) -> Result<Gather, DecodeError> {
        let next = depth + 1;
        let t = t.resolved();
        Ok(match &*t {
            ChType::Nothing => Gather::Nothing { rows: 0 },
            ChType::Nullable(i) => {
                let inner = Gather::of(i, next, budget)?;
                Gather::Nullable {
                    nulls: Vec::new(),
                    width: inner.width(),
                    inner: Box::new(inner),
                }
            }
            ChType::Array(el) => Gather::Array {
                el: (**el).clone(),
                slots: slots(el),
                ends: Vec::new(),
                inner: Box::new(Gather::of(el, next, budget)?),
            },
            ChType::Map(k, v) => Gather::Map {
                types: Box::new(((**k).clone(), (**v).clone())),
                slots: slots(k).saturating_add(slots(v)),
                ends: Vec::new(),
                keys: Box::new(Gather::of(k, next, budget)?),
                values: Box::new(Gather::of(v, next, budget)?),
            },
            ChType::Tuple(v) => Gather::Tuple(
                v.iter()
                    .map(|(_, t)| Gather::of(t, next, budget))
                    .collect::<Result<_, _>>()?,
            ),
            ChType::LowCardinality(i) => {
                let (nullable, base) = match &**i {
                    ChType::Nullable(b) => (true, &**b),
                    b => (false, b),
                };
                let mut dict = Gather::of(base, next, budget)?;
                if nullable {
                    spend(budget, dict.width())?;
                    dict.add_default(false);
                }
                Gather::LowCardinality {
                    nullable,
                    dict: Box::new(dict),
                    dict_len: u32::from(nullable),
                    keys: Vec::new(),
                }
            }
            ChType::Variant(members) => Gather::Variant {
                members: members
                    .iter()
                    .map(|m| Gather::of(m, next, budget))
                    .collect::<Result<_, _>>()?,
                disc: Vec::new(),
            },
            ChType::Dynamic { max_types } => Gather::Dynamic(Box::new(DynGather {
                max_types: max_types.unwrap_or(DEFAULT_DYNAMIC_TYPES),
                depth,
                types: Vec::new(),
                shared: Vec::new(),
                rows: Vec::new(),
            })),
            ChType::Json(p) => Gather::Json(Box::new(JsonGather {
                depth,
                typed: p
                    .typed_paths
                    .iter()
                    .map(|(path, t)| {
                        let g = Gather::of(t, next, budget)?;
                        let w = g.width();
                        Ok((path.clone(), g, w))
                    })
                    .collect::<Result<_, DecodeError>>()?,
                ends: Vec::new(),
                shared: Vec::new(),
            })),
            t => {
                let mut col = AnyColumn::for_type(t).map_err(wire_error)?;
                // A FixedString's default is as wide as its type, measured
                // without making it; any other one is small.
                let bytes = match t {
                    ChType::FixedString(n) => *n,
                    _ => {
                        let mut w = Vec::new();
                        col.push_default();
                        col.write(&mut w);
                        col.clear();
                        w.len()
                    }
                };
                Gather::Scalar {
                    col,
                    data: Vec::new(),
                    width: bytes.div_ceil(CELL_BYTES).max(1),
                }
            }
        })
    }

    /// Reads one binary value.
    fn add(&mut self, r: &mut Reader<'_>, budget: &mut Cells) -> Result<(), DecodeError> {
        match self {
            Gather::Scalar { col, data, .. } => {
                let rest = r.rest();
                if let AnyColumn::Str(_) = col {
                    // Bounded by the value's bytes, not the column's size limit.
                    r.string()?;
                } else {
                    col.read(r, 1)?;
                    col.clear();
                }
                data.extend_from_slice(&rest[..rest.len() - r.remaining()]);
            }
            Gather::Nothing { rows } => *rows += 1,
            Gather::Nullable {
                nulls,
                inner,
                width,
            } => {
                let null = r.u8()? != 0;
                nulls.push(u8::from(null));
                if null {
                    spend(budget, *width)?;
                    inner.add_default(true);
                } else {
                    inner.add(r, budget)?;
                }
            }
            Gather::Array {
                el,
                slots,
                ends,
                inner,
            } => {
                let n = count(r, budget, &[el], *slots)?;
                for _ in 0..n {
                    inner.add(r, budget)?;
                }
                ends.push(ends.last().copied().unwrap_or(0) + n as u64);
            }
            Gather::Map {
                types,
                slots,
                ends,
                keys,
                values,
            } => {
                let n = count(r, budget, &[&types.0, &types.1], *slots)?;
                for _ in 0..n {
                    keys.add(r, budget)?;
                    values.add(r, budget)?;
                }
                ends.push(ends.last().copied().unwrap_or(0) + n as u64);
            }
            Gather::Tuple(v) => {
                for g in v {
                    g.add(r, budget)?;
                }
            }
            Gather::LowCardinality {
                nullable,
                dict,
                dict_len,
                keys,
            } => {
                if *nullable && r.u8()? != 0 {
                    keys.push(0);
                } else {
                    dict.add(r, budget)?;
                    keys.push(*dict_len);
                    *dict_len += 1;
                }
            }
            Gather::Variant { members, disc } => {
                let d = r.u8()?;
                if d == 255 {
                    disc.push(d);
                } else {
                    let n = members.len();
                    let Some(m) = members.get_mut(usize::from(d)) else {
                        return Err(DecodeError::Corrupt(format!(
                            "Variant discriminator {d} out of range for {n} members"
                        )));
                    };
                    m.add(r, budget)?;
                    disc.push(d);
                }
            }
            Gather::Dynamic(g) => g.add(r, budget)?,
            Gather::Json(g) => g.add(r, budget)?,
        }
        Ok(())
    }

    /// How many cells [`add_default`](Self::add_default) adds, at least 1:
    /// what a default is charged against a value's budget.
    fn width(&self) -> usize {
        let cells = match self {
            Gather::Scalar { width, .. } => *width,
            Gather::Nullable { inner, .. } => 1usize.saturating_add(inner.width()),
            Gather::Tuple(v) => v.iter().fold(0usize, |n, g| n.saturating_add(g.width())),
            Gather::LowCardinality { nullable, dict, .. } => {
                1usize.saturating_add(if *nullable { 0 } else { dict.width() })
            }
            Gather::Json(g) => g
                .typed
                .iter()
                .fold(1usize, |n, (_, _, w)| n.saturating_add(*w)),
            _ => 1,
        };
        cells.max(1)
    }

    /// Adds the type's default, or with `zero` what a NULL row of a Nullable
    /// holds: 0 for an Enum too.
    fn add_default(&mut self, zero: bool) {
        match self {
            Gather::Scalar { col, data, .. } => {
                if zero {
                    col.push_zero();
                } else {
                    col.push_default();
                }
                col.write(data);
                col.clear();
            }
            Gather::Nothing { rows } => *rows += 1,
            Gather::Nullable { nulls, inner, .. } => {
                nulls.push(1);
                inner.add_default(true);
            }
            Gather::Array { ends, .. } | Gather::Map { ends, .. } => {
                ends.push(ends.last().copied().unwrap_or(0));
            }
            Gather::Tuple(v) => v.iter_mut().for_each(|g| g.add_default(zero)),
            Gather::LowCardinality {
                nullable,
                dict,
                dict_len,
                keys,
            } => {
                if *nullable {
                    keys.push(0);
                } else {
                    dict.add_default(zero);
                    keys.push(*dict_len);
                    *dict_len += 1;
                }
            }
            Gather::Variant { disc, .. } => disc.push(255),
            Gather::Dynamic(g) => g.rows.push(None),
            Gather::Json(g) => g.end_row(&[]),
        }
    }

    fn prefix(&self, w: &mut Vec<u8>) {
        match self {
            Gather::Scalar { col, .. } => col.write_prefix(w),
            Gather::Nothing { .. } => {}
            Gather::Nullable { inner, .. } | Gather::Array { inner, .. } => inner.prefix(w),
            Gather::Map { keys, values, .. } => {
                keys.prefix(w);
                values.prefix(w);
            }
            Gather::Tuple(v) => v.iter().for_each(|g| g.prefix(w)),
            Gather::LowCardinality { dict, .. } => {
                put_u64(w, 1); // keys serialization version
                dict.prefix(w);
            }
            Gather::Variant { members, .. } => {
                put_u64(w, 0); // basic discriminators
                members.iter().for_each(|g| g.prefix(w));
            }
            Gather::Dynamic(g) => g.prefix(w),
            Gather::Json(g) => g.prefix(w),
        }
    }

    fn data(&self, w: &mut Vec<u8>) {
        match self {
            Gather::Scalar { data, .. } => w.extend_from_slice(data),
            Gather::Nothing { rows } => w.resize(w.len() + rows, b'0'),
            Gather::Nullable { nulls, inner, .. } => {
                w.extend_from_slice(nulls);
                inner.data(w);
            }
            Gather::Array { ends, inner, .. } => {
                ends.iter().for_each(|&e| put_u64(w, e));
                inner.data(w);
            }
            Gather::Map {
                ends, keys, values, ..
            } => {
                ends.iter().for_each(|&e| put_u64(w, e));
                keys.data(w);
                values.data(w);
            }
            Gather::Tuple(v) => v.iter().for_each(|g| g.data(w)),
            Gather::LowCardinality {
                dict,
                dict_len,
                keys,
                ..
            } => {
                if keys.is_empty() {
                    return;
                }
                put_u64(w, (1 << 9) | 2); // additional keys, UInt32 keys
                put_u64(w, u64::from(*dict_len));
                dict.data(w);
                put_u64(w, keys.len() as u64);
                keys.iter()
                    .for_each(|k| w.extend_from_slice(&k.to_le_bytes()));
            }
            Gather::Variant { members, disc, .. } => {
                w.extend_from_slice(disc);
                members.iter().for_each(|g| g.data(w));
            }
            Gather::Dynamic(g) => g.data(w),
            Gather::Json(g) => g.data(w),
        }
    }
}

impl DynGather {
    fn add(&mut self, r: &mut Reader<'_>, budget: &mut Cells) -> Result<(), DecodeError> {
        let start = r.rest();
        let t = inner_type(r, self.depth + 1, budget)?;
        if t == ChType::Nothing {
            self.rows.push(None);
            return Ok(());
        }
        let name = t.to_string();
        if let Some(i) = self.types.iter().position(|(n, _)| *n == name) {
            self.types[i].1.add(r, budget)?;
            self.rows.push(Some(i));
            return Ok(());
        }
        // The type must have a column, here as where the value is read.
        AnyColumn::for_type(&t).map_err(wire_error)?;
        let mut g = Gather::of(&t, self.depth + 1, budget)?;
        g.add(r, budget)?;
        // A server may order the type otherwise, by a name this one is not.
        let varies = t.name_varies() || t.order_varies();
        if varies || self.types.len() >= self.max_types as usize {
            self.shared
                .push(start[..start.len() - r.remaining()].to_vec());
            self.rows.push(Some(SHARED_ROW));
        } else {
            self.rows.push(Some(self.types.len()));
            self.types.push((name, g));
        }
        Ok(())
    }

    /// The members' names sorted, the shared variant among them; each with
    /// its index into `types` (`SHARED_ROW` for the shared variant).
    fn order(&self) -> Vec<(&str, usize)> {
        let mut v: Vec<(&str, usize)> = self
            .types
            .iter()
            .enumerate()
            .map(|(i, (n, _))| (n.as_str(), i))
            .collect();
        v.push((SHARED, SHARED_ROW));
        v.sort();
        v
    }

    fn prefix(&self, w: &mut Vec<u8>) {
        put_u64(w, 1); // V1
        // As the server writes it: max_types is the number of types.
        crate::codec::write::put_uvarint(w, self.types.len() as u64);
        crate::codec::write::put_uvarint(w, self.types.len() as u64);
        for (n, i) in self.order() {
            if i != SHARED_ROW {
                crate::codec::write::put_string(w, n.as_bytes());
            }
        }
        put_u64(w, 0); // basic discriminators
        for (_, i) in self.order() {
            if i != SHARED_ROW {
                self.types[i].1.prefix(w);
            }
        }
    }

    fn data(&self, w: &mut Vec<u8>) {
        let order = self.order();
        let mut disc_of = vec![0u8; self.types.len()];
        let mut shared_disc = 0u8;
        for (at, &(_, i)) in order.iter().enumerate() {
            if i == SHARED_ROW {
                shared_disc = at as u8;
            } else {
                disc_of[i] = at as u8;
            }
        }
        w.extend(self.rows.iter().map(|row| match row {
            None => 255,
            Some(SHARED_ROW) => shared_disc,
            Some(i) => disc_of[*i],
        }));
        for (_, i) in order {
            if i == SHARED_ROW {
                for b in &self.shared {
                    crate::codec::write::put_string(w, b);
                }
            } else {
                self.types[i].1.data(w);
            }
        }
    }
}

impl JsonGather {
    /// A binary JSON value: the number of paths, then each path and its
    /// value, of the path's type when it is a typed path, else a binary type
    /// and a value of it (as in a Dynamic).
    fn add(&mut self, r: &mut Reader<'_>, budget: &mut Cells) -> Result<(), DecodeError> {
        let n = items(r, "JSON paths")?;
        let mut seen = vec![false; self.typed.len()];
        let start = self.shared.len();
        for _ in 0..n {
            let path = r.string()?;
            if path.len() > MAX_LEN {
                return Err(DecodeError::Limit {
                    what: "JSON path length",
                    value: path.len() as u64,
                    max: MAX_LEN as u64,
                });
            }
            let twice = || {
                DecodeError::Corrupt(format!(
                    "binary JSON value has path {} twice",
                    String::from_utf8_lossy(path)
                ))
            };
            if let Ok(k) = self
                .typed
                .binary_search_by(|(p, _, _)| p.as_bytes().cmp(path))
            {
                if seen[k] {
                    return Err(twice());
                }
                seen[k] = true;
                self.typed[k].1.add(r, budget)?;
                continue;
            }
            let value = r.rest();
            let t = inner_type(r, self.depth + 1, budget)?;
            if t == ChType::Nothing {
                continue; // NULL: the path is absent
            }
            Gather::of(&t, self.depth + 1, budget)?.add(r, budget)?;
            let value = &value[..value.len() - r.remaining()];
            self.shared.push((path.to_vec(), value.to_vec()));
        }
        let row = &mut self.shared[start..];
        row.sort_by(|a, b| a.0.cmp(&b.0));
        if let Some(w) = row.windows(2).find(|w| w[0].0 == w[1].0) {
            return Err(DecodeError::Corrupt(format!(
                "binary JSON value has path {} twice",
                String::from_utf8_lossy(&w[0].0)
            )));
        }
        // Paths that are not UTF-8 must not read as another path.
        if row.iter().any(|(p, _)| std::str::from_utf8(p).is_err()) {
            let mut names: Vec<_> = row
                .iter()
                .map(|(p, _)| String::from_utf8_lossy(p))
                .collect();
            names.sort_unstable();
            let typed = |n: &str| self.typed.binary_search_by(|(p, _, _)| p.as_str().cmp(n));
            if let Some(n) = names
                .windows(2)
                .find(|w| w[0] == w[1])
                .map(|w| &w[0])
                .or_else(|| names.iter().find(|n| typed(n).is_ok()))
            {
                return Err(DecodeError::Corrupt(format!(
                    "binary JSON value has paths that read as the same path {n}"
                )));
            }
        }
        let cells = self
            .typed
            .iter()
            .zip(&seen)
            .filter(|(_, seen)| !**seen)
            .fold(0usize, |n, ((_, _, w), _)| n.saturating_add(*w));
        spend(budget, cells)?;
        self.end_row(&seen);
        Ok(())
    }

    /// Ends a row: the typed paths not `seen` (all when `seen` is empty)
    /// get their default.
    fn end_row(&mut self, seen: &[bool]) {
        for (k, (_, g, _)) in self.typed.iter_mut().enumerate() {
            if !seen.get(k).copied().unwrap_or(false) {
                g.add_default(false);
            }
        }
        self.ends.push(self.shared.len() as u64);
    }

    fn prefix(&self, w: &mut Vec<u8>) {
        put_u64(w, 0); // V1
        crate::codec::write::put_uvarint(w, 0); // max_dynamic_paths
        crate::codec::write::put_uvarint(w, 0); // no dynamic paths
        self.typed.iter().for_each(|(_, g, _)| g.prefix(w));
    }

    fn data(&self, w: &mut Vec<u8>) {
        self.typed.iter().for_each(|(_, g, _)| g.data(w));
        self.ends.iter().for_each(|&e| put_u64(w, e));
        for (path, _) in &self.shared {
            crate::codec::write::put_string(w, path);
        }
        for (_, value) in &self.shared {
            crate::codec::write::put_string(w, value);
        }
    }
}

/// How many types of shared values a column keeps ready.
const MAX_WRITERS: usize = 32;

/// The types of shared values given to a column, by the name given.
#[derive(Debug, Clone, Default)]
pub(crate) struct SharedWriters(Vec<(String, SharedWriter)>);

impl SharedWriters {
    pub(crate) fn has(&self, type_name: &str) -> bool {
        self.0.iter().any(|(n, _)| n == type_name)
    }

    pub(crate) fn clear(&mut self) {
        self.0.clear();
    }

    /// The value of type `type_name` that `f` pushes, as exactly one, encoded.
    pub(crate) fn write(
        &mut self,
        type_name: &str,
        f: impl FnOnce(&mut AnyColumn) -> Result<(), Error>,
    ) -> Result<Vec<u8>, Error> {
        let writers = &mut self.0;
        let k = match writers.iter().position(|(n, _)| n == type_name) {
            Some(k) => k,
            None => {
                let w = SharedWriter::new(type_name)?;
                if writers.len() == MAX_WRITERS {
                    writers.clear();
                }
                writers.push((type_name.into(), w));
                writers.len() - 1
            }
        };
        writers[k].1.write(f).inspect_err(|_| {
            writers.remove(k);
        })
    }
}

/// Encodes values of one type for the shared data of a JSON or Dynamic, as
/// [`decode_shared`] reads them: the type, then the value.
#[derive(Debug, Clone)]
pub(crate) struct SharedWriter {
    ty: ChType,
    /// `ty`'s binary encoding.
    head: Vec<u8>,
    /// The [`cells`] of `ty`.
    cells: Option<usize>,
    /// Holds a value while it is encoded.
    col: AnyColumn,
}

impl SharedWriter {
    /// Errors as [`JsonRow::dynamic`](super::JsonRow::dynamic) for its type.
    pub(crate) fn new(type_name: &str) -> Result<Self, Error> {
        let ty = value_type(type_name)?;
        let col = AnyColumn::for_type(&ty)?;
        let mut head = Vec::new();
        write_value_type(&ty, &mut head)?;
        Ok(Self {
            cells: cells(&ty),
            ty,
            head,
            col,
        })
    }

    /// The value `f` pushes, as exactly one, encoded.
    pub(crate) fn write(
        &mut self,
        f: impl FnOnce(&mut AnyColumn) -> Result<(), Error>,
    ) -> Result<Vec<u8>, Error> {
        let Self {
            ty,
            head,
            cells,
            col,
        } = self;
        col.clear();
        f(col)?;
        if !col.accepts(ty) {
            return Err(Error::Usage(format!(
                "a shared value of {ty}: its column was replaced by a {}",
                col.type_name()
            )));
        }
        col.check_write(None)?;
        if !col.consistent() {
            return Err(Error::Usage(format!(
                "a shared value of {ty} has parts of different row counts"
            )));
        }
        col.check_values(ty, &mut |_, x, e| {
            Err(Error::Usage(format!(
                "a shared value of {ty}: {x} is not a value of {e}"
            )))
        })?;
        if col.len() != 1 {
            return Err(Error::Usage(format!(
                "a shared value of {ty} must push 1 value, not {}",
                col.len()
            )));
        }
        let mut w = head.clone();
        write_value(ty, col, 0, &mut w)?;
        check_readable(ty, *cells, &w)?;
        Ok(w)
    }
}

/// Row `row` of `col`, a column of type `ty`, as a shared value.
pub(crate) fn encode_shared(ty: &ChType, col: &AnyColumn, row: usize) -> Result<Vec<u8>, Error> {
    let mut w = Vec::new();
    write_value_type(ty, &mut w)?;
    write_value(ty, col, row, &mut w)?;
    check_readable(ty, cells(ty), &w)?;
    Ok(w)
}

/// Fails when `value`, a shared value of `ty` whose [`cells`] are `cells`, is
/// one [`decode_shared`] refuses.
fn check_readable(ty: &ChType, cells: Option<usize>, value: &[u8]) -> Result<(), Error> {
    if cells.is_none_or(|n| n.saturating_mul(value.len()) > BASE_CELLS) {
        decode_checked(value, true).map_err(|e| {
            Error::Usage(format!("a shared value of {ty} that cannot be read: {e}"))
        })?;
    }
    Ok(())
}

/// The most cells of the budget that a byte of a value of `t` spends in
/// [`decode`]; `None` when a value may spend more, or nest types deeper than
/// `t` does.
fn cells(t: &ChType) -> Option<usize> {
    // A default past the budget of a value is not made only to be measured.
    let default = |t| {
        let mut budget = Cells {
            left: BASE_CELLS,
            strict: None,
        };
        Gather::of(t, 1, &mut budget).ok().map(|g| g.width())
    };
    match &*t.resolved() {
        ChType::Nothing | ChType::Dynamic { .. } | ChType::Json(_) => None,
        ChType::Nullable(i) => cells(i)?.checked_add(default(i)?),
        ChType::LowCardinality(i) => cells(i),
        ChType::Array(el) => cells(el)?.checked_add(slots(el)),
        ChType::Map(k, v) => cells(k)?
            .checked_add(cells(v)?)?
            .checked_add(slots(k))?
            .checked_add(slots(v)),
        ChType::Tuple(v) => v
            .iter()
            .try_fold(0usize, |n, (_, t)| n.checked_add(cells(t)?)),
        ChType::Variant(v) => v.iter().try_fold(0usize, |n, t| n.checked_add(cells(t)?)),
        _ => Some(0),
    }
}

fn unsupported(t: &ChType) -> Error {
    Error::Unsupported(format!("the binary encoding of {t}"))
}

fn repeats<T: Ord>(items: impl Iterator<Item = T>) -> bool {
    let mut v: Vec<T> = items.collect();
    v.sort_unstable();
    v.windows(2).any(|w| w[0] == w[1])
}

/// Why every server version refuses `t`, its parts aside, where the parser
/// does not. The server reads a type in shared data only with its value.
fn refused(t: &ChType) -> Option<&'static str> {
    use ChType as T;
    /// An empty zone is none.
    fn zone(tz: &str) -> bool {
        tz.bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"/_+-:".contains(&c))
            && !tz.starts_with('/')
            && !tz.ends_with('/')
    }
    fn values<N: Ord>(v: &[(String, N)]) -> Option<&'static str> {
        if v.is_empty() {
            Some("it has no values")
        } else if repeats(v.iter().map(|(n, _)| n)) || repeats(v.iter().map(|(_, x)| x)) {
            Some("a name or value is given twice")
        } else {
            None
        }
    }
    /// The server reads a typed path from JSON text, which not every type
    /// has. A JSON inside is refused for itself.
    fn no_text(t: &ChType) -> bool {
        match t {
            T::BFloat16 | T::Interval(_) | T::Nothing => true,
            T::Array(i) | T::Nullable(i) | T::LowCardinality(i) => no_text(i),
            T::Tuple(v) => v.iter().any(|(_, t)| no_text(t)),
            T::Variant(v) => v.iter().any(no_text),
            T::Map(k, v) => {
                let k = match &**k {
                    T::LowCardinality(i) => i,
                    k => k,
                };
                !matches!(k, T::String) || no_text(v)
            }
            _ => false,
        }
    }
    let no = |bad: bool, why| bad.then_some(why);
    match t {
        T::DateTime(Some(tz)) | T::DateTime64(_, Some(tz)) => no(!zone(tz), "no such time zone"),
        T::Enum8(v) => values(v),
        T::Enum16(v) => values(v),
        T::Tuple(v) => {
            let names = || v.iter().filter_map(|(n, _)| n.as_deref());
            let n = names().count();
            no(n != 0 && n != v.len(), "only some elements have a name")
                .or(no(names().any(str::is_empty), "an element name is empty"))
                .or(no(repeats(names()), "an element name is given twice"))
        }
        T::Nullable(i) => no(
            matches!(
                **i,
                T::Array(_) | T::Map(..) | T::Nullable(_) | T::LowCardinality(_)
            ) || matches!(**i, T::Geo(k) if k != GeoKind::Point),
            "Nullable cannot hold it",
        ),
        T::LowCardinality(i) => {
            let i = match &**i {
                T::Nullable(i) => i,
                i => i,
            };
            let bad = matches!(
                i,
                T::Array(_)
                    | T::Map(..)
                    | T::Tuple(_)
                    | T::Geo(_)
                    | T::LowCardinality(_)
                    | T::Nothing
                    | T::Decimal(..)
                    | T::DateTime64(..)
                    | T::Time64(_)
                    | T::Enum8(_)
                    | T::Enum16(_)
            );
            no(bad, "LowCardinality cannot hold it")
        }
        T::Map(k, _) => {
            let k = match &**k {
                T::LowCardinality(i) => i,
                k => k,
            };
            no(matches!(k, T::Nullable(_)), "a Map key cannot be Nullable")
        }
        T::Json(p) => {
            let paths = || p.typed_paths.iter().map(|(n, _)| n);
            let mut skip = p.skip.iter();
            no(
                paths().chain(&p.skip).any(|n| n.is_empty()),
                "a path is empty",
            )
            .or(no(
                skip.any(|s| paths().any(|n| n.starts_with(s.as_str()))),
                "a typed path is skipped",
            ))
            .or(no(
                p.typed_paths.iter().any(|(_, t)| no_text(t)),
                "JSON text cannot hold the type of a typed path",
            ))
        }
        _ => None,
    }
}

/// [`write_type`] for a value to follow. The server numbers the members of a
/// Variant in its own order, not the one written: refused when it may differ.
pub(crate) fn write_value_type(t: &ChType, w: &mut Vec<u8>) -> Result<(), Error> {
    if t.order_varies() {
        return Err(Error::Usage(format!(
            "a value of {t}: not every server orders the Variant's members so"
        )));
    }
    write_type(t, w)
}

/// Writes the server's binary encoding of `t` (`BinaryTypeEncoding`), as
/// [`read_type`] reads it. [`Error::Usage`] when the server has no such type,
/// [`Error::Unsupported`] when it has no binary encoding here.
pub(crate) fn write_type(t: &ChType, w: &mut Vec<u8>) -> Result<(), Error> {
    use crate::codec::write::{put_string, put_uvarint};
    if let Some(why) = refused(t) {
        return Err(Error::Usage(format!("the server has no type {t}: {why}")));
    }
    let tag = |w: &mut Vec<u8>, b: u8| w.push(b);
    match t {
        ChType::Nothing => tag(w, 0x00),
        ChType::UInt8 => tag(w, 0x01),
        ChType::UInt16 => tag(w, 0x02),
        ChType::UInt32 => tag(w, 0x03),
        ChType::UInt64 => tag(w, 0x04),
        ChType::UInt128 => tag(w, 0x05),
        ChType::UInt256 => tag(w, 0x06),
        ChType::Int8 => tag(w, 0x07),
        ChType::Int16 => tag(w, 0x08),
        ChType::Int32 => tag(w, 0x09),
        ChType::Int64 => tag(w, 0x0a),
        ChType::Int128 => tag(w, 0x0b),
        ChType::Int256 => tag(w, 0x0c),
        ChType::Float32 => tag(w, 0x0d),
        ChType::Float64 => tag(w, 0x0e),
        ChType::Date => tag(w, 0x0f),
        ChType::Date32 => tag(w, 0x10),
        ChType::DateTime(None) => tag(w, 0x11),
        ChType::DateTime(Some(tz)) => {
            tag(w, 0x12);
            put_string(w, tz.as_bytes());
        }
        ChType::DateTime64(p, None) => w.extend_from_slice(&[0x13, *p]),
        ChType::DateTime64(p, Some(tz)) => {
            w.extend_from_slice(&[0x14, *p]);
            put_string(w, tz.as_bytes());
        }
        ChType::String => tag(w, 0x15),
        ChType::FixedString(n) => {
            tag(w, 0x16);
            put_uvarint(w, *n as u64);
        }
        ChType::Enum8(v) => {
            tag(w, 0x17);
            put_uvarint(w, v.len() as u64);
            for (name, x) in v {
                put_string(w, name.as_bytes());
                w.push(*x as u8);
            }
        }
        ChType::Enum16(v) => {
            tag(w, 0x18);
            put_uvarint(w, v.len() as u64);
            for (name, x) in v {
                put_string(w, name.as_bytes());
                w.extend_from_slice(&x.to_le_bytes());
            }
        }
        ChType::Decimal(p, s) => {
            let width = match p {
                ..=9 => 0x19,
                10..=18 => 0x1a,
                19..=38 => 0x1b,
                _ => 0x1c,
            };
            w.extend_from_slice(&[width, *p, *s]);
        }
        ChType::Uuid => tag(w, 0x1d),
        ChType::Array(el) => {
            tag(w, 0x1e);
            write_type(el, w)?;
        }
        ChType::Tuple(v) if v.iter().any(|(n, _)| n.is_some()) => {
            tag(w, 0x20);
            put_uvarint(w, v.len() as u64);
            for (n, t) in v {
                put_string(w, n.as_deref().unwrap_or_default().as_bytes());
                write_type(t, w)?;
            }
        }
        ChType::Tuple(v) => {
            tag(w, 0x1f);
            put_uvarint(w, v.len() as u64);
            for (_, t) in v {
                write_type(t, w)?;
            }
        }
        ChType::Interval(k) => {
            let at = INTERVALS
                .iter()
                .position(|i| i == k)
                .ok_or_else(|| unsupported(t))?;
            w.extend_from_slice(&[0x22, at as u8]);
        }
        ChType::Nullable(i) => {
            tag(w, 0x23);
            write_type(i, w)?;
        }
        ChType::LowCardinality(i) => {
            tag(w, 0x26);
            write_type(i, w)?;
        }
        ChType::Map(k, v) => {
            tag(w, 0x27);
            write_type(k, w)?;
            write_type(v, w)?;
        }
        ChType::Ipv4 => tag(w, 0x28),
        ChType::Ipv6 => tag(w, 0x29),
        ChType::Variant(members) => {
            // In the order of the column's discriminators.
            tag(w, 0x2a);
            put_uvarint(w, members.len() as u64);
            for m in members {
                write_type(m, w)?;
            }
        }
        ChType::Dynamic { max_types } => {
            let n = max_types.unwrap_or(DEFAULT_DYNAMIC_TYPES);
            w.extend_from_slice(&[0x2b, n as u8]);
        }
        ChType::Geo(_) => {
            tag(w, 0x2c);
            put_string(w, t.to_string().as_bytes());
        }
        ChType::Bool => tag(w, 0x2d),
        ChType::Json(p) => {
            w.extend_from_slice(&[0x30, 0]); // serialization version
            put_uvarint(
                w,
                u64::from(p.max_dynamic_paths.unwrap_or(DEFAULT_DYNAMIC_PATHS)),
            );
            w.push(p.max_dynamic_types.unwrap_or(DEFAULT_DYNAMIC_TYPES) as u8);
            put_uvarint(w, p.typed_paths.len() as u64);
            for (path, t) in &p.typed_paths {
                put_string(w, path.as_bytes());
                write_type(t, w)?;
            }
            for v in [&p.skip, &p.skip_regexp] {
                put_uvarint(w, v.len() as u64);
                for s in v {
                    put_string(w, s.as_bytes());
                }
            }
        }
        ChType::BFloat16 => tag(w, 0x31),
        ChType::Time => tag(w, 0x32),
        ChType::Time64(p) => w.extend_from_slice(&[0x34, *p]),
        ChType::SimpleAggregateFunction(..) | ChType::Other(_) => return Err(unsupported(t)),
    }
    Ok(())
}

/// Writes row `i` of `col`, a column of type `t`, in binary (RowBinary)
/// encoding, as [`Gather::add`] reads it.
pub(crate) fn write_value(
    t: &ChType,
    col: &AnyColumn,
    i: usize,
    w: &mut Vec<u8>,
) -> Result<(), Error> {
    use crate::codec::write::{put_string, put_uvarint};
    let t = t.resolved();
    let mismatch = || {
        Error::Usage(format!(
            "a {} column is not a column of {t}",
            col.type_name()
        ))
    };
    match (&*t, col) {
        (_, AnyColumn::I8(c)) => put_le(&c.v[i], w),
        (_, AnyColumn::U8(c) | AnyColumn::Bool(c)) => put_le(&c.v[i], w),
        (_, AnyColumn::I16(c)) => put_le(&c.v[i], w),
        (_, AnyColumn::U16(c)) => put_le(&c.v[i], w),
        (_, AnyColumn::I32(c)) => put_le(&c.v[i], w),
        (_, AnyColumn::U32(c)) => put_le(&c.v[i], w),
        (_, AnyColumn::I64(c)) => put_le(&c.v[i], w),
        (_, AnyColumn::U64(c)) => put_le(&c.v[i], w),
        (_, AnyColumn::I128(c)) => put_le(&c.v[i], w),
        (_, AnyColumn::U128(c)) => put_le(&c.v[i], w),
        (_, AnyColumn::I256(c)) => put_le(&c.v[i], w),
        (_, AnyColumn::U256(c)) => put_le(&c.v[i], w),
        (_, AnyColumn::Bf16(c)) => put_le(&c.v[i], w),
        (_, AnyColumn::F32(c)) => put_le(&c.v[i], w),
        (_, AnyColumn::F64(c)) => put_le(&c.v[i], w),
        (_, AnyColumn::Str(c)) => put_string(w, c.get(i)),
        (_, AnyColumn::FixedStr(c)) => w.extend_from_slice(c.get(i)),
        // As the column writes it: each half little-endian.
        (_, AnyColumn::Uuid(c)) => w.extend_from_slice(&c.v[i]),
        (_, AnyColumn::Nothing(_)) => {}
        (ChType::Nullable(inner), AnyColumn::Nullable(c)) => {
            if c.is_null(i) {
                w.push(1);
            } else {
                w.push(0);
                write_value(inner, c.inner(), i, w)?;
            }
        }
        (ChType::LowCardinality(inner), AnyColumn::LowCardinality(c)) => {
            // As the dictionary's type writes it: a Nullable's NULL is key 0.
            write_value(inner, c.dict(), c.key(i), w)?;
        }
        (ChType::Array(el), AnyColumn::Array(c)) => {
            let r = c.range(i);
            put_uvarint(w, r.len() as u64);
            for j in r {
                write_value(el, c.inner(), j, w)?;
            }
        }
        (ChType::Map(kt, vt), AnyColumn::Map(c)) => {
            let r = c.range(i);
            put_uvarint(w, r.len() as u64);
            for j in r {
                write_value(kt, c.keys(), j, w)?;
                write_value(vt, c.values(), j, w)?;
            }
        }
        (ChType::Tuple(elems), AnyColumn::Tuple(c)) => {
            let cols = c.columns();
            if cols.len() != elems.len() {
                return Err(mismatch());
            }
            for ((_, et), ec) in elems.iter().zip(cols) {
                write_value(et, ec, i, w)?;
            }
        }
        (ChType::Variant(_), AnyColumn::Variant(c)) => match c.discriminator(i) {
            None => w.push(255),
            Some(d) => {
                w.push(d);
                let Some(Some(mt)) = c.types().get(usize::from(d)) else {
                    return Err(mismatch());
                };
                write_value(mt, c.variant(d), c.offset(i), w)?;
            }
        },
        (ChType::Dynamic { .. }, AnyColumn::Dynamic(c)) => match c.get(i) {
            super::DynValue::Null => w.push(0x00),
            super::DynValue::Typed { ty, col, row } => {
                c.check_shareable(i)?;
                write_value_type(ty, w)?;
                write_value(ty, col, row, w)?;
            }
            super::DynValue::Shared(b) => w.extend_from_slice(b),
        },
        (ChType::Json(_), AnyColumn::Json(c)) => c.write_binary(i, w)?,
        _ => return Err(mismatch()),
    }
    Ok(())
}
