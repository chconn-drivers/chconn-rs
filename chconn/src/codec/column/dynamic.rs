//! `Dynamic` / `Dynamic(max_types=N)`: a `Variant` of the types its rows
//! hold plus the shared variant, a `String` of values of the types beyond
//! `max_types` (each a binary type then a binary value; see
//! [`decode_shared`](super::decode_shared)).
//!
//! The prefix gives the serialization version: V1 (`1`) writes `max_types`
//! then the type list, V2 (`2`) only the type list; then the Variant's
//! prefix. The types are listed per block, so they can change between blocks.

use super::kinds::{Budget, Pick};
use super::shared::{SHARED, SharedWriters};
use super::variant::push_one;
use super::{AnyColumn, BadEnum, Column, StrLayout, Variant};
use crate::codec::block::wire_error;
use crate::codec::reader::Reader;
use crate::codec::types::{
    ChType, DEFAULT_DYNAMIC_TYPES, MAX_DYNAMIC_TYPES, MAX_LEN, oldest_spelling, orders_as, parse,
    parse_sent, quote_skips,
};
use crate::codec::write::{put_string, put_uvarint};
use crate::error::{DecodeError, Error};

const V1: u64 = 1;
const V2: u64 = 2;
const FLATTENED: u64 = 3;

/// A row of a [`Dynamic`] column.
#[derive(Debug, Clone, Copy)]
#[non_exhaustive]
pub enum DynValue<'a> {
    Null,
    /// Row `row` of `col`, a column of type `ty`.
    Typed {
        ty: &'a ChType,
        col: &'a AnyColumn,
        row: usize,
    },
    /// A value of the shared variant, still binary-encoded with its type;
    /// [`decode_shared`](super::decode_shared) decodes it.
    Shared(&'a [u8]),
}

/// A `Dynamic` column: each row is NULL or a value of a type of its own.
///
/// Values read from the server are typed members (one column per type the
/// block lists) or shared ones. [`push`](Self::push) adds a member for each
/// new type; the first push after [`clear`](Column::clear) starts the type
/// list over. The members go by type name, and server versions quote the names
/// `from`, `select`, `values` and the JSON path `skip` differently: a value of
/// a type with one of them goes to the shared variant instead. A block may hold more
/// types than `max_types`: the server moves the rest to the shared variant
/// as it takes the block.
#[derive(Debug, Clone)]
pub struct Dynamic {
    /// The type's `max_types` (32 when it gives none).
    max_types: u32,
    /// The row whose push added each member; 0 for one of a block read, which
    /// so stays when `truncate` leaves it no rows, until its place is needed.
    added: Vec<usize>,
    /// Its member with no type is the shared variant.
    variant: Variant,
    /// The layout reads take, for the members of the next block too.
    layout: StrLayout,
    /// The types pushed whose values go to the shared variant.
    writers: SharedWriters,
}

/// The shared variant alone.
fn shared_only() -> Variant {
    Variant::from_sorted(vec![(
        SHARED.into(),
        None,
        AnyColumn::Str(Default::default()),
    )])
}

/// The Arrays in a type name: a Nested in it is one more in the type's own.
fn arrays(name: &str) -> usize {
    name.matches("Array(").count()
}

impl Dynamic {
    pub(crate) fn new(max_types: Option<u32>) -> Self {
        let max_types = max_types.unwrap_or(DEFAULT_DYNAMIC_TYPES);
        Self {
            max_types,
            added: vec![0],
            variant: shared_only(),
            layout: StrLayout::Inline,
            writers: SharedWriters::default(),
        }
    }

    /// Row `i`. Panics when `i >= len()`.
    pub fn get(&self, i: usize) -> DynValue<'_> {
        let Some(d) = self.variant.discriminator(i) else {
            return DynValue::Null;
        };
        let row = self.variant.offset(i);
        let col = self.variant.variant(d);
        match (&self.variant.types()[usize::from(d)], col) {
            (Some(ty), col) => DynValue::Typed { ty, col, row },
            (None, AnyColumn::Str(s)) => DynValue::Shared(s.get(row)),
            (None, c) => unreachable!("the shared variant is a String column, not {c:?}"),
        }
    }

    /// Fails when row `i` is of a type the server sent as a Nested, which is
    /// read as an Array of Tuples: a shared value would have that type.
    pub(crate) fn check_shareable(&self, i: usize) -> Result<(), Error> {
        let Some(d) = self.variant.discriminator(i).map(usize::from) else {
            return Ok(());
        };
        let name = &self.variant.names()[d];
        match &self.variant.types()[d] {
            Some(ty) if name.contains("Nested(") && arrays(&ty.to_string()) != arrays(name) => {
                Err(Error::Usage(format!(
                    "a value of {name} cannot be written as a shared value"
                )))
            }
            _ => Ok(()),
        }
    }

    /// Appends a row of type `type_name` (any spelling the type parser
    /// reads, e.g. `Array(UInt8)`): `f` pushes exactly one value to the
    /// column of that type, which is added when the column has none yet.
    ///
    /// [`Error::Usage`] when the type is not one a Dynamic holds (Nullable,
    /// Variant, Dynamic, Nothing), when it has a Variant whose members server
    /// versions order differently, as `Tuple(from UInt8)` and
    /// `Tuple(a UInt8)`, when a new type would be one more than
    /// the 254 a block can list, or when `f` pushes some other number of
    /// values;
    /// [`Error::Unsupported`] when the type has no column. On error the
    /// column is unchanged.
    pub fn push(
        &mut self,
        type_name: &str,
        f: impl FnOnce(&mut AnyColumn) -> Result<(), Error>,
    ) -> Result<(), Error> {
        if self.starts_block() {
            // The types of the block before stay when the push fails.
            let mut d = Self::new(Some(self.max_types));
            d.layout = self.layout;
            d.push_value(type_name, f)?;
            *self = d;
            return Ok(());
        }
        self.push_value(type_name, f)
    }

    fn push_value(
        &mut self,
        type_name: &str,
        f: impl FnOnce(&mut AnyColumn) -> Result<(), Error>,
    ) -> Result<(), Error> {
        if let Some(d) = self.member(type_name) {
            return self.variant.push_at(d, f);
        }
        if self.writers.has(type_name) {
            return self.push_shared(type_name, f);
        }
        let ty = value_type(type_name)?;
        let name = ty.to_string();
        // A server may write the type with fewer quotes, or more.
        let bare = |n: &str| n.replace('`', "");
        let types = || self.variant.types().iter().zip(self.variant.names());
        let same = types()
            .position(|(t, n)| t.as_ref() == Some(&ty) && bare(n) == bare(&name))
            .or_else(|| {
                // One read may have a Variant's members in another order.
                let sorted = |t: &ChType| parse(&t.to_string()).is_ok_and(|t| t == ty);
                let find = |(t, n): (&Option<ChType>, &String)| {
                    let same = |t: &ChType| sorted(t) && arrays(&t.to_string()) == arrays(n);
                    t.as_ref().is_some_and(same)
                };
                ty.order_varies().then(|| types().position(find))?
            });
        if let Some(d) = same {
            return self.variant.push_at(d, f);
        }
        if ty.name_varies() {
            return self.push_shared(type_name, f);
        }
        let full = self.added.len() > MAX_DYNAMIC_TYPES as usize;
        if full && !self.used().contains(&false) {
            return Err(Error::Usage(format!(
                "a Dynamic block holds at most {MAX_DYNAMIC_TYPES} types; {name} would be one more"
            )));
        }
        let mut col = AnyColumn::for_type(&ty)?;
        col.set_layout(self.layout);
        push_one(&name, &mut col, f)?;
        if full {
            self.retain_members(&self.used());
        }
        let d = self.variant.push_new(name, ty, col);
        self.added.insert(d, self.len() - 1);
        Ok(())
    }

    fn push_shared(
        &mut self,
        type_name: &str,
        f: impl FnOnce(&mut AnyColumn) -> Result<(), Error>,
    ) -> Result<(), Error> {
        let value = self.writers.write(type_name, f)?;
        let shared = self.variant.types().iter().position(Option::is_none);
        self.variant
            .push_at(shared.expect("always a member"), |c| match c {
                AnyColumn::Str(s) => {
                    s.push(&value);
                    Ok(())
                }
                c => unreachable!("the shared variant is a String column, not {c:?}"),
            })
    }

    /// Which members hold rows, the shared variant always among them.
    fn used(&self) -> Vec<bool> {
        let v = &self.variant;
        (0..self.added.len())
            .map(|d| v.types()[d].is_none() || !v.variant(d as u8).is_empty())
            .collect()
    }

    /// Drops the members for which `keep` is false; they must hold no rows.
    fn retain_members(&mut self, keep: &[bool]) {
        if keep.contains(&false) {
            self.variant.retain_members(keep);
            let mut it = keep.iter();
            self.added.retain(|_| *it.next().unwrap());
        }
    }

    /// Appends a NULL row.
    pub fn push_null(&mut self) {
        if self.starts_block() {
            self.variant = shared_only();
            self.added = vec![0];
        }
        self.variant.push_null();
    }

    /// Puts `n` NULL rows before the others.
    pub(super) fn lead_nulls(&mut self, n: usize) {
        self.variant.lead_nulls(n);
        self.added.iter_mut().for_each(|row| *row += n);
    }

    /// The typed member named `name`.
    fn member(&self, name: &str) -> Option<usize> {
        self.variant
            .position(name)
            .filter(|&d| self.variant.types()[d].is_some())
    }

    /// An empty column starts a block: its types are those pushed from now.
    /// Whether it has those of the block before.
    fn starts_block(&self) -> bool {
        self.variant.is_empty() && self.added.len() > 1
    }
}

/// The type `type_name` names, when a Dynamic holds values of it.
pub(crate) fn value_type(type_name: &str) -> Result<ChType, Error> {
    let ty = parse(type_name)
        .map_err(|e| Error::Usage(format!("Dynamic cannot hold type {type_name}: {e}")))?;
    let barred = match &ty {
        ChType::Nullable(_) => true,
        ChType::LowCardinality(i) => matches!(**i, ChType::Nullable(_)),
        ChType::Variant(_) | ChType::Dynamic { .. } | ChType::Nothing => true,
        _ => false,
    };
    if barred {
        return Err(Error::Usage(format!("Dynamic cannot hold type {ty}")));
    }
    Ok(ty)
}

/// A type name from the list, its length bounded as the type parser's input.
fn type_name<'a>(r: &mut Reader<'a>) -> Result<&'a str, DecodeError> {
    let len = r.uvarint()?;
    if len > MAX_LEN as u64 {
        return Err(DecodeError::Limit {
            what: "type string length",
            value: len,
            max: MAX_LEN as u64,
        });
    }
    std::str::from_utf8(r.bytes(len as usize)?)
        .map_err(|_| DecodeError::Corrupt("Dynamic type name is not UTF-8".into()))
}

#[allow(private_interfaces)]
impl Column for Dynamic {
    fn read_prefix(&mut self, r: &mut Reader<'_>) -> Result<(), DecodeError> {
        let version = r.u64()?;
        let max = match version {
            V1 => {
                let max = r.uvarint()?;
                if max > u64::from(MAX_DYNAMIC_TYPES) {
                    return Err(DecodeError::Limit {
                        what: "Dynamic max_types",
                        value: max,
                        max: u64::from(MAX_DYNAMIC_TYPES),
                    });
                }
                max
            }
            // None given: a block may hold more types than the type's
            // max_types (the server's own reader checks only this).
            V2 => u64::from(MAX_DYNAMIC_TYPES),
            FLATTENED => {
                return Err(DecodeError::Unsupported(
                    "the flattened Dynamic serialization \
                     (output_format_native_use_flattened_dynamic_and_json_serialization)"
                        .into(),
                ));
            }
            v => {
                return Err(DecodeError::Corrupt(format!(
                    "unknown Dynamic serialization version {v}"
                )));
            }
        };
        let n = r.uvarint()?;
        if n > max {
            return Err(DecodeError::Corrupt(format!(
                "Dynamic lists {n} types, more than its max_types {max}"
            )));
        }
        let mut members: Vec<(String, Option<ChType>, AnyColumn)> = Vec::new();
        for _ in 0..n {
            let name = type_name(r)?;
            let ty = parse_sent(name).map_err(wire_error)?;
            let col = AnyColumn::for_type(&ty).map_err(wire_error)?;
            members.push((name.into(), Some(ty), col));
        }
        // The server's order: by name. A block of 24.8 written again has quotes
        // that its order is without.
        if !members.is_sorted_by(|a, b| a.0 < b.0)
            && !members.is_sorted_by(|a, b| oldest_spelling(&a.0) < oldest_spelling(&b.0))
        {
            members.sort_by(|a, b| a.0.cmp(&b.0));
        }
        // The shared variant is among them.
        let shared = members.partition_point(|m| m.0.as_str() < SHARED);
        let col = AnyColumn::Str(Default::default());
        members.insert(shared, (SHARED.into(), None, col));
        if let Some(w) = members.windows(2).find(|w| w[0].0 == w[1].0) {
            return Err(DecodeError::Corrupt(format!(
                "Dynamic lists type {} twice",
                w[0].0
            )));
        }
        let mut variant = Variant::from_sorted(members);
        // The shared variant's values too.
        variant.set_layout(self.layout);
        variant.read_prefix(r)?;
        self.added = vec![0; variant.types().len()];
        self.variant = variant;
        self.writers.clear();
        Ok(())
    }

    fn read(&mut self, r: &mut Reader<'_>, rows: usize) -> Result<(), DecodeError> {
        self.variant.read(r, rows)
    }

    /// V1; as the server writes it, `max_types` is the number of types.
    fn write_prefix(&self, w: &mut Vec<u8>) {
        let n = (self.added.len() - 1) as u64;
        w.extend_from_slice(&V1.to_le_bytes());
        put_uvarint(w, n);
        put_uvarint(w, n);
        for (name, t) in self.variant.names().iter().zip(self.variant.types()) {
            if t.is_some() {
                put_string(w, quote_skips(name).as_bytes());
            }
        }
        self.variant.write_prefix(w);
    }

    fn write(&self, w: &mut Vec<u8>) {
        self.write_layout(w, StrLayout::Inline);
    }

    fn set_layout(&mut self, layout: StrLayout) {
        self.layout = layout;
        self.variant.set_layout(layout);
    }

    fn write_layout(&self, w: &mut Vec<u8>, layout: StrLayout) {
        self.variant.write_layout(w, layout);
    }

    /// NULL, as the server's default for a Dynamic.
    fn push_default(&mut self) {
        self.push_null();
    }

    fn take_rows(&mut self, pick: &Pick<'_>, budget: &mut Budget) -> Result<(), DecodeError> {
        self.added.fill(0);
        self.variant.take_rows(pick, budget)
    }

    fn len(&self) -> usize {
        self.variant.len()
    }

    fn clear(&mut self) {
        self.variant.clear();
    }

    /// Also drops the types the dropped rows added.
    fn truncate(&mut self, rows: usize) {
        if rows >= self.len() {
            return;
        }
        self.variant.truncate(rows);
        let keep: Vec<bool> = self
            .variant
            .types()
            .iter()
            .zip(&self.added)
            .map(|(t, &row)| t.is_none() || row < rows)
            .collect();
        self.retain_members(&keep);
    }

    fn consistent(&self) -> bool {
        self.added.len() == self.variant.names().len() && self.variant.consistent()
    }

    fn check_write(&self, server: Option<(u64, u64)>) -> Result<(), Error> {
        // A block read has the order of the server it came from.
        if let Some((major, minor)) = server
            && !orders_as((major, minor), self.variant.names())
        {
            return Err(Error::Usage(format!(
                "a Dynamic block of types that server {major}.{minor} orders differently: {}",
                self.variant.names().join(", ")
            )));
        }
        self.variant.check_write(server)
    }

    /// Not the shared values: a push checks its own.
    fn check_values(&self, t: &ChType, bad: &mut BadEnum<'_>) -> Result<(), Error> {
        self.variant.check_values(t, bad)
    }

    fn encoded_len(&self) -> usize {
        let names: usize = self.variant.names().iter().map(|n| n.len() + 10).sum();
        8 + 20 + names + self.variant.encoded_len()
    }

    fn accepts(&self, t: &ChType) -> bool {
        matches!(&*t.resolved(), ChType::Dynamic { max_types }
            if max_types.unwrap_or(DEFAULT_DYNAMIC_TYPES) == self.max_types)
    }

    fn type_name(&self) -> String {
        ChType::Dynamic {
            max_types: Some(self.max_types).filter(|n| *n != DEFAULT_DYNAMIC_TYPES),
        }
        .to_string()
    }
}
