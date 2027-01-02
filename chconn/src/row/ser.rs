//! A serde `Serializer` that appends one row to the columns of an insert.
//!
//! A row is a struct whose fields are written positionally: field `i` is
//! appended to column `map[i]`. Each value is matched against the column the
//! server declared; one it cannot hold fails the row, and every column is
//! truncated back to its row count.

use std::fmt;

use serde::Serialize;
use serde::ser::{
    self, Impossible, SerializeMap, SerializeSeq, SerializeStruct, SerializeTuple,
    SerializeTupleStruct, Serializer,
};

use crate::Value;
use crate::codec::block::ColumnHeader;
use crate::codec::column::{
    AnyColumn, Array, Column, Dynamic, Json, JsonRow, LowCardinality, Map, Tuple, Variant, by_name,
};
use crate::codec::types::ChType;
use crate::error::Error;
use crate::types::{Bf16, I256, U256};
use crate::value::{
    I256_NAME, JSON_NUMBER, JSON_RAW, OBJECT_NAME, PARTIAL_NAME, STRUCT_NAME, U256_NAME, Unit,
    Written, json_number, origin,
};

/// Why a value was not appended.
#[derive(Debug)]
pub(crate) enum SerError {
    /// The column cannot hold this kind of value.
    Mismatch,
    /// The value is out of the column's range, or too long for it.
    Value(String),
    /// The row's own `Serialize` failed with this message.
    Custom(String),
    /// Fully formed: names the column already.
    Done(Error),
}

impl fmt::Display for SerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SerError::Mismatch => f.write_str("the column cannot hold this type"),
            SerError::Value(m) | SerError::Custom(m) => f.write_str(m),
            SerError::Done(e) => e.fmt(f),
        }
    }
}

impl std::error::Error for SerError {}

impl ser::Error for SerError {
    fn custom<T: fmt::Display>(msg: T) -> Self {
        SerError::Custom(msg.to_string())
    }
}

impl SerError {
    /// The crate error for a value of Rust type `rust` written to column `h`.
    #[cold]
    fn at(self, h: &ColumnHeader, rust: &str) -> Error {
        let got = match self {
            SerError::Mismatch => rust.to_string(),
            SerError::Value(m) => format!("{m} ({rust})"),
            SerError::Custom(m) => m,
            SerError::Done(e) => return e,
        };
        Error::Schema {
            column: h.name.clone(),
            expected: h.type_name.clone(),
            got,
        }
    }

    /// The crate error for a failure outside any field: the row's own
    /// `Serialize` failing before field `pos`, which names the column.
    #[cold]
    fn into_error(self, pos: usize, map: &[usize], schema: &[ColumnHeader]) -> Error {
        match (self, map.get(pos)) {
            (SerError::Done(e), _) => e,
            (e, Some(&c)) => e.at(&schema[c], "the row"),
            (e, None) => row_error("a struct", e.to_string()),
        }
    }
}

#[cold]
fn row_error(expected: &str, got: String) -> Error {
    Error::Schema {
        column: "(row)".into(),
        expected: expected.into(),
        got,
    }
}

/// The row: a struct whose fields go to `cols[map[i]]`.
struct RowSer<'a> {
    cols: &'a mut [AnyColumn],
    /// Column index of each field.
    map: &'a [usize],
    schema: &'a [ColumnHeader],
    /// Reused for values collected before they are appended (`Vec<u8>`).
    scratch: &'a mut Vec<u8>,
    /// The fields appended so far.
    pos: &'a mut usize,
}

/// Serializer methods that fail with `err`.
macro_rules! fail {
    ($err:expr; $($name:ident($($arg:ty),*) -> $ret:ty;)*) => {$(
        fn $name(self, $(_: $arg),*) -> Result<$ret, SerError> {
            Err($err)
        }
    )*};
}

/// Every `Serializer` method but those listed by the caller, failing with `err`.
macro_rules! fail_rest {
    ($err:expr) => {
        fail! { $err;
            serialize_bool(bool) -> ();
            serialize_i8(i8) -> ();
            serialize_i16(i16) -> ();
            serialize_i32(i32) -> ();
            serialize_i64(i64) -> ();
            serialize_i128(i128) -> ();
            serialize_u16(u16) -> ();
            serialize_u32(u32) -> ();
            serialize_u64(u64) -> ();
            serialize_u128(u128) -> ();
            serialize_f32(f32) -> ();
            serialize_f64(f64) -> ();
            serialize_char(char) -> ();
            serialize_str(&str) -> ();
            serialize_bytes(&[u8]) -> ();
            serialize_none() -> ();
            serialize_unit() -> ();
            serialize_unit_struct(&'static str) -> ();
            serialize_unit_variant(&'static str, u32, &'static str) -> ();
            serialize_seq(Option<usize>) -> Self::SerializeSeq;
            serialize_tuple(usize) -> Self::SerializeTuple;
            serialize_tuple_struct(&'static str, usize) -> Self::SerializeTupleStruct;
            serialize_tuple_variant(&'static str, u32, &'static str, usize)
                -> Self::SerializeTupleVariant;
            serialize_map(Option<usize>) -> Self::SerializeMap;
            serialize_struct_variant(&'static str, u32, &'static str, usize)
                -> Self::SerializeStructVariant;
        }

        fn serialize_some<T: ?Sized + Serialize>(self, _: &T) -> Result<(), SerError> {
            Err($err)
        }

        fn serialize_newtype_variant<T: ?Sized + Serialize>(
            self,
            _: &'static str,
            _: u32,
            _: &'static str,
            _: &T,
        ) -> Result<(), SerError> {
            Err($err)
        }
    };
}

/// Writes `v` to a column that [`captures`] its values, and returns.
macro_rules! capture {
    ($self:ident, $v:expr) => {
        if captures($self.col) {
            return write_value($self.col, $self.scratch, $v);
        }
    };
}

#[cold]
fn not_a_struct() -> SerError {
    SerError::Done(row_error(
        "a struct with named fields",
        "another type".into(),
    ))
}

impl<'a> Serializer for RowSer<'a> {
    type Ok = ();
    type Error = SerError;
    type SerializeSeq = Impossible<(), SerError>;
    type SerializeTuple = Impossible<(), SerError>;
    type SerializeTupleStruct = Impossible<(), SerError>;
    type SerializeTupleVariant = Impossible<(), SerError>;
    type SerializeMap = Impossible<(), SerError>;
    type SerializeStruct = Fields<'a>;
    type SerializeStructVariant = Impossible<(), SerError>;

    fn is_human_readable(&self) -> bool {
        false
    }

    #[inline]
    fn serialize_struct(self, _: &'static str, _: usize) -> Result<Fields<'a>, SerError> {
        Ok(Fields { row: self })
    }

    fn serialize_newtype_struct<T: ?Sized + Serialize>(
        self,
        _: &'static str,
        v: &T,
    ) -> Result<(), SerError> {
        v.serialize(self)
    }

    fail! { not_a_struct(); serialize_u8(u8) -> (); }
    fail_rest!(not_a_struct());
}

/// The fields of one row, in order.
struct Fields<'a> {
    row: RowSer<'a>,
}

impl Fields<'_> {
    #[cold]
    fn count_error(&self, got: String) -> SerError {
        SerError::Done(row_error(&format!("{} fields", self.row.map.len()), got))
    }
}

impl SerializeStruct for Fields<'_> {
    type Ok = ();
    type Error = SerError;

    #[inline]
    fn serialize_field<T: ?Sized + Serialize>(
        &mut self,
        key: &'static str,
        v: &T,
    ) -> Result<(), SerError> {
        let Some(&c) = self.row.map.get(*self.row.pos) else {
            return Err(self.count_error(format!("field `{key}` beyond them")));
        };
        let cell = Cell {
            col: &mut self.row.cols[c],
            scratch: self.row.scratch,
        };
        v.serialize(cell)
            .map_err(|e| SerError::Done(e.at(&self.row.schema[c], std::any::type_name::<T>())))?;
        *self.row.pos += 1;
        Ok(())
    }

    fn skip_field(&mut self, key: &'static str) -> Result<(), SerError> {
        Err(self.count_error(format!("field `{key}` skipped")))
    }

    fn end(self) -> Result<(), SerError> {
        if *self.row.pos != self.row.map.len() {
            return Err(self.count_error(format!("{} fields", self.row.pos)));
        }
        Ok(())
    }
}

/// One value appended to `col`.
struct Cell<'a> {
    col: &'a mut AnyColumn,
    scratch: &'a mut Vec<u8>,
}

#[cold]
fn out_of_range(v: impl fmt::Display) -> SerError {
    SerError::Value(format!("{v} is out of range"))
}

#[cold]
fn not_in_enum(v: i128) -> SerError {
    SerError::Value(format!("{v} is not a value of the Enum"))
}

/// Appends integer `v` to an integer column it fits, of an Enum one of its
/// numbers.
#[inline]
fn push_int(col: &mut AnyColumn, v: i128) -> Result<(), SerError> {
    macro_rules! fit {
        ($c:expr) => {
            $c.push(v.try_into().map_err(|_| out_of_range(v))?)
        };
    }
    macro_rules! fit_enum {
        ($c:expr) => {{
            let x = v.try_into().map_err(|_| out_of_range(v))?;
            if !$c.allows(x) {
                return Err(not_in_enum(v));
            }
            $c.push(x)
        }};
    }
    match col {
        AnyColumn::I8(c) => fit_enum!(c),
        AnyColumn::U8(c) | AnyColumn::Bool(c) => fit!(c),
        AnyColumn::I16(c) => fit_enum!(c),
        AnyColumn::U16(c) => fit!(c),
        AnyColumn::I32(c) => fit!(c),
        AnyColumn::U32(c) => fit!(c),
        AnyColumn::I64(c) => fit!(c),
        AnyColumn::U64(c) => fit!(c),
        AnyColumn::I128(c) => c.push(v),
        AnyColumn::U128(c) => fit!(c),
        AnyColumn::I256(c) => c.push(I256::from(v)),
        AnyColumn::U256(c) => c.push(U256::from(u128::try_from(v).map_err(|_| out_of_range(v))?)),
        AnyColumn::LowCardinality(c) => return int_in_dict(c, v),
        _ => return Err(SerError::Mismatch),
    }
    Ok(())
}

/// Appends `v` to a `String`, `FixedString` (zero-padded), `UUID` (16
/// bytes), `Int256` or `UInt256` (32 bytes, little-endian) column, or a
/// `LowCardinality` of one.
#[inline]
fn push_bytes(col: &mut AnyColumn, v: &[u8]) -> Result<(), SerError> {
    match col {
        AnyColumn::Str(c) => c.push(v),
        AnyColumn::FixedStr(c) => {
            if !c.push_padded(v) {
                return Err(SerError::Value(format!("{} bytes is too long", v.len())));
            }
        }
        AnyColumn::AggregateState(c) => {
            return c.push(v).map_err(|e| SerError::Value(e.to_string()));
        }
        AnyColumn::Uuid(c) => match <[u8; 16]>::try_from(v) {
            Ok(id) => c.push(id),
            Err(_) => return Err(SerError::Value(format!("{} bytes, not 16", v.len()))),
        },
        AnyColumn::I256(c) => c.push(I256(wide_bytes(v)?)),
        AnyColumn::U256(c) => c.push(U256(wide_bytes(v)?)),
        AnyColumn::LowCardinality(c) => {
            if !c.push_bytes(v) {
                return bytes_in_dict(c, v);
            }
        }
        _ => return Err(SerError::Mismatch),
    }
    Ok(())
}

fn wide_bytes(v: &[u8]) -> Result<[u8; 32], SerError> {
    <[u8; 32]>::try_from(v).map_err(|_| SerError::Value(format!("{} bytes, not 32", v.len())))
}

/// The column a single value goes into: the dictionary of a `LowCardinality`
/// one, without its `Nullable`.
fn value_column(col: &AnyColumn) -> &AnyColumn {
    match col {
        AnyColumn::LowCardinality(c) => match c.dict() {
            AnyColumn::Nullable(c) => c.inner(),
            c => c,
        },
        c => c,
    }
}

// These are kept out of line: they lead back to the functions that call them,
// which would then not be inlined for plain columns, and rows got slower.
#[cold]
#[inline(never)]
fn int_in_dict(c: &mut LowCardinality<AnyColumn>, v: i128) -> Result<(), SerError> {
    c.push_one(|c| push_int(c, v))
}

#[cold]
#[inline(never)]
fn bytes_in_dict(c: &mut LowCardinality<AnyColumn>, v: &[u8]) -> Result<(), SerError> {
    c.push_one(|c| push_bytes(c, v))
}

#[inline(never)]
fn str_in_dict(c: &mut LowCardinality<AnyColumn>, v: &str) -> Result<(), SerError> {
    if c.push_bytes(v.as_bytes()) {
        return Ok(());
    }
    let dict = match c.dict() {
        AnyColumn::Nullable(d) => d.inner(),
        d => d,
    };
    if !matches!(dict, AnyColumn::FixedStr(_)) {
        return Err(SerError::Mismatch);
    }
    bytes_in_dict(c, v.as_bytes())
}

/// Appends `v` to a `LowCardinality` column, as its dictionary's type takes it.
#[cold]
#[inline(never)]
fn in_dict<T: ?Sized + Serialize>(
    c: &mut LowCardinality<AnyColumn>,
    scratch: &mut Vec<u8>,
    v: &T,
) -> Result<(), SerError> {
    c.push_one(|col| v.serialize(Cell { col, scratch }))
}

impl<'a> Cell<'a> {
    /// A sequence value: an `Array` row, a `Tuple` row's elements, a `Map`
    /// row's `(key, value)` pairs, bytes (a `Vec<u8>` or `[u8; N]`, see
    /// `push_bytes`), or a [`Value`] (`tuple` for a tuple) for a column that
    /// [`captures`].
    fn seq(self, tuple: bool) -> Result<Seq<'a>, SerError> {
        let scratch = self.scratch;
        match self.col {
            col if captures(col) => Ok(Seq::Value {
                col,
                scratch,
                items: Vec::new(),
                tuple,
            }),
            AnyColumn::Array(col) => Ok(Seq::Array { col, scratch }),
            AnyColumn::Tuple(col) => Ok(Seq::Tuple {
                col,
                scratch,
                pos: 0,
            }),
            AnyColumn::Map(col) => Ok(Seq::Pairs {
                col,
                scratch,
                len: 0,
            }),
            col if matches!(
                value_column(col),
                AnyColumn::Str(_)
                    | AnyColumn::FixedStr(_)
                    | AnyColumn::Uuid(_)
                    | AnyColumn::AggregateState(_)
            ) =>
            {
                scratch.clear();
                Ok(Seq::Bytes { col, buf: scratch })
            }
            _ => Err(SerError::Mismatch),
        }
    }
}

impl<'a> Serializer for Cell<'a> {
    type Ok = ();
    type Error = SerError;
    type SerializeSeq = Seq<'a>;
    type SerializeTuple = Seq<'a>;
    type SerializeTupleStruct = Seq<'a>;
    type SerializeTupleVariant = Impossible<(), SerError>;
    type SerializeMap = MapSer<'a>;
    type SerializeStruct = StructSer<'a>;
    type SerializeStructVariant = Impossible<(), SerError>;

    fn is_human_readable(&self) -> bool {
        false
    }

    fn serialize_bool(self, v: bool) -> Result<(), SerError> {
        capture!(self, Value::Bool(v));
        match self.col {
            AnyColumn::U8(c) | AnyColumn::Bool(c) => c.push(u8::from(v)),
            AnyColumn::LowCardinality(c) => return in_dict(c, self.scratch, &v),
            _ => return Err(SerError::Mismatch),
        }
        Ok(())
    }

    #[inline]
    fn serialize_i8(self, v: i8) -> Result<(), SerError> {
        capture!(self, Value::I8(v));
        push_int(self.col, v.into())
    }

    #[inline]
    fn serialize_i16(self, v: i16) -> Result<(), SerError> {
        capture!(self, Value::I16(v));
        push_int(self.col, v.into())
    }

    #[inline]
    fn serialize_i32(self, v: i32) -> Result<(), SerError> {
        capture!(self, Value::I32(v));
        push_int(self.col, v.into())
    }

    #[inline]
    fn serialize_i64(self, v: i64) -> Result<(), SerError> {
        capture!(self, Value::I64(v));
        push_int(self.col, v.into())
    }

    #[inline]
    fn serialize_i128(self, v: i128) -> Result<(), SerError> {
        capture!(self, Value::I128(v));
        push_int(self.col, v)
    }

    #[inline]
    fn serialize_u8(self, v: u8) -> Result<(), SerError> {
        capture!(self, Value::U8(v));
        push_int(self.col, v.into())
    }

    #[inline]
    fn serialize_u16(self, v: u16) -> Result<(), SerError> {
        capture!(self, Value::U16(v));
        push_int(self.col, v.into())
    }

    #[inline]
    fn serialize_u32(self, v: u32) -> Result<(), SerError> {
        capture!(self, Value::U32(v));
        push_int(self.col, v.into())
    }

    #[inline]
    fn serialize_u64(self, v: u64) -> Result<(), SerError> {
        capture!(self, Value::U64(v));
        push_int(self.col, v.into())
    }

    fn serialize_u128(self, v: u128) -> Result<(), SerError> {
        capture!(self, Value::U128(v));
        match (self.col, i128::try_from(v)) {
            (AnyColumn::U128(c), _) => c.push(v),
            (AnyColumn::U256(c), _) => c.push(U256::from(v)),
            (AnyColumn::I256(c), _) => c.push(I256(U256::from(v).0)),
            (AnyColumn::LowCardinality(c), _) => return in_dict(c, self.scratch, &v),
            (col, Ok(v)) => return push_int(col, v),
            (_, Err(_)) => return Err(out_of_range(v)),
        }
        Ok(())
    }

    fn serialize_f32(self, v: f32) -> Result<(), SerError> {
        capture!(self, Value::F32(v));
        match self.col {
            AnyColumn::F32(c) => c.push(v),
            AnyColumn::F64(c) => c.push(v.into()),
            AnyColumn::Bf16(c) => c.push(Bf16::from_f32(v)),
            AnyColumn::LowCardinality(c) => return in_dict(c, self.scratch, &v),
            _ => return Err(SerError::Mismatch),
        }
        Ok(())
    }

    /// A `BFloat16` takes the value rounded to `f32` first, then truncated
    /// to 16 bits.
    #[inline]
    fn serialize_f64(self, v: f64) -> Result<(), SerError> {
        capture!(self, Value::F64(v));
        match self.col {
            AnyColumn::F64(c) => c.push(v),
            AnyColumn::Bf16(c) => c.push(Bf16::from_f32(v as f32)),
            AnyColumn::LowCardinality(c) => return in_dict(c, self.scratch, &v),
            _ => return Err(SerError::Mismatch),
        }
        Ok(())
    }

    fn serialize_char(self, v: char) -> Result<(), SerError> {
        self.serialize_str(v.encode_utf8(&mut [0; 4]))
    }

    #[inline]
    fn serialize_str(self, v: &str) -> Result<(), SerError> {
        capture!(self, Value::String(v.into()));
        match self.col {
            // A UUID and a wide integer take their bytes, not text.
            AnyColumn::Uuid(_) | AnyColumn::I256(_) | AnyColumn::U256(_) => Err(SerError::Mismatch),
            AnyColumn::LowCardinality(c) => str_in_dict(c, v),
            col => push_bytes(col, v.as_bytes()),
        }
    }

    fn serialize_bytes(self, v: &[u8]) -> Result<(), SerError> {
        capture!(self, Value::Bytes(v.into()));
        push_bytes(self.col, v)
    }

    fn serialize_none(self) -> Result<(), SerError> {
        capture!(self, Value::Null);
        match self.col {
            AnyColumn::Nothing(c) => c.push(),
            AnyColumn::Nullable(c) => c.push_null(),
            AnyColumn::LowCardinality(c) if c.dict().is_nullable() => c.push_default(),
            _ => return Err(SerError::Mismatch),
        }
        Ok(())
    }

    /// A value of a `Nullable` column, or of any other column as itself.
    fn serialize_some<T: ?Sized + Serialize>(self, v: &T) -> Result<(), SerError> {
        let scratch = self.scratch;
        match self.col {
            AnyColumn::Nullable(c) => c.try_push_with(|inner| {
                v.serialize(Cell {
                    col: inner,
                    scratch,
                })
            }),
            col => v.serialize(Cell { col, scratch }),
        }
    }

    fn serialize_newtype_struct<T: ?Sized + Serialize>(
        self,
        name: &'static str,
        v: &T,
    ) -> Result<(), SerError> {
        capture!(self, ValueSer.serialize_newtype_struct(name, v)?);
        if is_object(name)
            && let AnyColumn::Tuple(c) = self.col
        {
            return match ValueSer.serialize_newtype_struct(name, v)? {
                Value::Object(o) => write_object(c, self.scratch, &o),
                _ => Err(SerError::Mismatch),
            };
        }
        if let Some(unit) = Unit::named(name)
            && let Some(own) = self.col.unit()
            && own != unit
        {
            return Err(SerError::Value(format!(
                "the serde helper of {unit} for a value of {own}"
            )));
        }
        v.serialize(self)
    }

    /// A `Nothing` row, or a NULL of `Nullable(Nothing)`.
    fn serialize_unit(self) -> Result<(), SerError> {
        capture!(self, Value::Null);
        match self.col {
            AnyColumn::Nothing(c) => c.push(),
            AnyColumn::Nullable(c) if matches!(c.inner(), AnyColumn::Nothing(_)) => c.push_null(),
            _ => return Err(SerError::Mismatch),
        }
        Ok(())
    }

    fn serialize_seq(self, _: Option<usize>) -> Result<Seq<'a>, SerError> {
        self.seq(false)
    }

    fn serialize_tuple(self, len: usize) -> Result<Seq<'a>, SerError> {
        if len != 2 || !matches!(value_column(self.col), AnyColumn::Uuid(_)) {
            return self.seq(true);
        }
        Ok(Seq::Words {
            col: self.col,
            words: [0; 2],
            pos: 0,
        })
    }

    fn serialize_tuple_struct(self, _: &'static str, _: usize) -> Result<Seq<'a>, SerError> {
        self.seq(true)
    }

    fn serialize_map(self, _: Option<usize>) -> Result<MapSer<'a>, SerError> {
        match self.col {
            AnyColumn::Map(col) => Ok(MapSer::Entries(Entries {
                col,
                scratch: self.scratch,
                keys: 0,
                values: 0,
            })),
            col if captures(col) => Ok(MapSer::Value(Captured::new(col, self.scratch, None))),
            AnyColumn::Tuple(_) => Err(SerError::Value(
                "a Tuple does not take a map or a struct with `#[serde(flatten)]`".into(),
            )),
            _ => Err(SerError::Mismatch),
        }
    }

    /// A struct is a `Tuple` row, its fields going to the elements of their
    /// names (which must be the same), or by position to those of a `Tuple`
    /// without names; or an object, which a `Variant`, `Dynamic` or `JSON`
    /// column takes.
    #[inline]
    fn serialize_struct(self, name: &'static str, _: usize) -> Result<StructSer<'a>, SerError> {
        match self.col {
            col if name == JSON_NUMBER || name == JSON_RAW => Ok(StructSer::Value(Captured::new(
                col,
                self.scratch,
                Some(name),
            ))),
            AnyColumn::Tuple(col) => Ok(StructSer::Tuple {
                row: col.len(),
                col,
                scratch: self.scratch,
                pos: 0,
                unknown: Vec::new(),
            }),
            col if captures(col) => Ok(StructSer::Value(Captured::new(
                col,
                self.scratch,
                Some(name),
            ))),
            _ => Err(SerError::Mismatch),
        }
    }

    fail! { SerError::Mismatch;
        serialize_unit_struct(&'static str) -> ();
        serialize_unit_variant(&'static str, u32, &'static str) -> ();
        serialize_tuple_variant(&'static str, u32, &'static str, usize)
            -> Self::SerializeTupleVariant;
        serialize_struct_variant(&'static str, u32, &'static str, usize)
            -> Self::SerializeStructVariant;
    }

    fn serialize_newtype_variant<T: ?Sized + Serialize>(
        self,
        _: &'static str,
        _: u32,
        _: &'static str,
        _: &T,
    ) -> Result<(), SerError> {
        Err(SerError::Mismatch)
    }
}

/// A sequence value: an `Array` row's elements, a `Tuple` row's elements
/// (`pos` written so far), a `Map` row's `(key, value)` pairs (`len` written
/// so far), or bytes collected in `buf`.
enum Seq<'a> {
    Array {
        col: &'a mut Array<AnyColumn>,
        scratch: &'a mut Vec<u8>,
    },
    Tuple {
        col: &'a mut Tuple<Vec<AnyColumn>>,
        scratch: &'a mut Vec<u8>,
        pos: usize,
    },
    Pairs {
        col: &'a mut Map<AnyColumn, AnyColumn>,
        scratch: &'a mut Vec<u8>,
        len: usize,
    },
    Bytes {
        col: &'a mut AnyColumn,
        buf: &'a mut Vec<u8>,
    },
    /// A `UUID` row written as two `u64`, high then low.
    Words {
        col: &'a mut AnyColumn,
        words: [u64; 2],
        pos: usize,
    },
    /// An array or tuple [`Value`] for a column that [`captures`].
    Value {
        col: &'a mut AnyColumn,
        scratch: &'a mut Vec<u8>,
        items: Vec<Value>,
        tuple: bool,
    },
}

#[cold]
fn element_count(want: usize, got: impl fmt::Display) -> SerError {
    SerError::Value(format!("{got} elements, not {want}"))
}

impl SerializeSeq for Seq<'_> {
    type Ok = ();
    type Error = SerError;

    fn serialize_element<T: ?Sized + Serialize>(&mut self, v: &T) -> Result<(), SerError> {
        match self {
            Seq::Array { col, scratch } => v.serialize(Cell {
                col: col.inner_mut(),
                scratch,
            }),
            Seq::Tuple { col, scratch, pos } => {
                let cols = col.columns_mut();
                let want = cols.len();
                let Some(col) = cols.get_mut(*pos) else {
                    return Err(element_count(want, format!("more than {want}")));
                };
                v.serialize(Cell { col, scratch })?;
                *pos += 1;
                Ok(())
            }
            Seq::Pairs { col, scratch, len } => {
                v.serialize(PairSer { col, scratch })?;
                *len += 1;
                Ok(())
            }
            Seq::Bytes { buf, .. } => v.serialize(Byte(buf)),
            Seq::Words { words, pos, .. } => {
                let Some(word) = words.get_mut(*pos) else {
                    return Err(element_count(2, "more than 2"));
                };
                v.serialize(Word(word))?;
                *pos += 1;
                Ok(())
            }
            Seq::Value { items, .. } => {
                items.push(v.serialize(ValueSer)?);
                Ok(())
            }
        }
    }

    fn end(self) -> Result<(), SerError> {
        match self {
            Seq::Array { col, .. } => {
                col.end_row();
                Ok(())
            }
            Seq::Tuple { col, pos, .. } => {
                let want = col.columns().len();
                if pos != want {
                    return Err(element_count(want, pos));
                }
                Ok(())
            }
            Seq::Pairs { col, len, .. } => end_map(col, len),
            Seq::Bytes { col, buf } => push_bytes(col, buf),
            Seq::Words { col, words, pos } => {
                if pos != 2 {
                    return Err(element_count(2, pos));
                }
                let mut id = [0; 16];
                id[..8].copy_from_slice(&words[0].to_be_bytes());
                id[8..].copy_from_slice(&words[1].to_be_bytes());
                push_bytes(col, &id)
            }
            Seq::Value {
                col,
                scratch,
                items,
                tuple,
            } => {
                let v = if tuple {
                    Value::Tuple(items)
                } else {
                    Value::Array(items)
                };
                write_value(col, scratch, v)
            }
        }
    }
}

impl SerializeTuple for Seq<'_> {
    type Ok = ();
    type Error = SerError;

    fn serialize_element<T: ?Sized + Serialize>(&mut self, v: &T) -> Result<(), SerError> {
        SerializeSeq::serialize_element(self, v)
    }

    fn end(self) -> Result<(), SerError> {
        SerializeSeq::end(self)
    }
}

impl SerializeTupleStruct for Seq<'_> {
    type Ok = ();
    type Error = SerError;

    fn serialize_field<T: ?Sized + Serialize>(&mut self, v: &T) -> Result<(), SerError> {
        SerializeSeq::serialize_element(self, v)
    }

    fn end(self) -> Result<(), SerError> {
        SerializeSeq::end(self)
    }
}

/// Closes a `Map` row of `len` entries, once each has its key and value.
fn end_map(col: &mut Map<AnyColumn, AnyColumn>, len: usize) -> Result<(), SerError> {
    let rows = col.len();
    let start = if rows == 0 {
        0
    } else {
        col.range(rows - 1).end
    };
    if col.keys().len() != start + len || col.values().len() != start + len {
        return Err(SerError::Value(format!(
            "{len} map entries without a key and value each"
        )));
    }
    col.push_row(len);
    Ok(())
}

/// A `Map` row written from a map: keys and values alternate.
struct Entries<'a> {
    col: &'a mut Map<AnyColumn, AnyColumn>,
    scratch: &'a mut Vec<u8>,
    keys: usize,
    values: usize,
}

impl SerializeMap for Entries<'_> {
    type Ok = ();
    type Error = SerError;

    fn serialize_key<T: ?Sized + Serialize>(&mut self, k: &T) -> Result<(), SerError> {
        k.serialize(Cell {
            col: self.col.keys_mut(),
            scratch: self.scratch,
        })?;
        self.keys += 1;
        Ok(())
    }

    fn serialize_value<T: ?Sized + Serialize>(&mut self, v: &T) -> Result<(), SerError> {
        v.serialize(Cell {
            col: self.col.values_mut(),
            scratch: self.scratch,
        })?;
        self.values += 1;
        Ok(())
    }

    fn end(self) -> Result<(), SerError> {
        if self.keys != self.values {
            return Err(SerError::Value(format!(
                "{} map keys for {} values",
                self.keys, self.values
            )));
        }
        end_map(self.col, self.keys)
    }
}

/// One `Map` entry written from a sequence: a `(key, value)` pair.
struct PairSer<'a> {
    col: &'a mut Map<AnyColumn, AnyColumn>,
    scratch: &'a mut Vec<u8>,
}

impl<'a> PairSer<'a> {
    fn fields(self) -> Result<PairFields<'a>, SerError> {
        Ok(PairFields {
            col: self.col,
            scratch: self.scratch,
            pos: 0,
        })
    }
}

impl<'a> Serializer for PairSer<'a> {
    type Ok = ();
    type Error = SerError;
    type SerializeSeq = PairFields<'a>;
    type SerializeTuple = PairFields<'a>;
    type SerializeTupleStruct = PairFields<'a>;
    type SerializeTupleVariant = Impossible<(), SerError>;
    type SerializeMap = Impossible<(), SerError>;
    type SerializeStruct = Impossible<(), SerError>;
    type SerializeStructVariant = Impossible<(), SerError>;

    fn is_human_readable(&self) -> bool {
        false
    }

    fn serialize_seq(self, _: Option<usize>) -> Result<PairFields<'a>, SerError> {
        self.fields()
    }

    fn serialize_tuple(self, _: usize) -> Result<PairFields<'a>, SerError> {
        self.fields()
    }

    fn serialize_tuple_struct(self, _: &'static str, _: usize) -> Result<PairFields<'a>, SerError> {
        self.fields()
    }

    fn serialize_newtype_struct<T: ?Sized + Serialize>(
        self,
        _: &'static str,
        v: &T,
    ) -> Result<(), SerError> {
        v.serialize(self)
    }

    fail! { SerError::Mismatch;
        serialize_bool(bool) -> ();
        serialize_i8(i8) -> ();
        serialize_i16(i16) -> ();
        serialize_i32(i32) -> ();
        serialize_i64(i64) -> ();
        serialize_i128(i128) -> ();
        serialize_u8(u8) -> ();
        serialize_u16(u16) -> ();
        serialize_u32(u32) -> ();
        serialize_u64(u64) -> ();
        serialize_u128(u128) -> ();
        serialize_f32(f32) -> ();
        serialize_f64(f64) -> ();
        serialize_char(char) -> ();
        serialize_str(&str) -> ();
        serialize_bytes(&[u8]) -> ();
        serialize_none() -> ();
        serialize_unit() -> ();
        serialize_unit_struct(&'static str) -> ();
        serialize_unit_variant(&'static str, u32, &'static str) -> ();
        serialize_tuple_variant(&'static str, u32, &'static str, usize)
            -> Self::SerializeTupleVariant;
        serialize_map(Option<usize>) -> Self::SerializeMap;
        serialize_struct(&'static str, usize) -> Self::SerializeStruct;
        serialize_struct_variant(&'static str, u32, &'static str, usize)
            -> Self::SerializeStructVariant;
    }

    fn serialize_some<T: ?Sized + Serialize>(self, _: &T) -> Result<(), SerError> {
        Err(SerError::Mismatch)
    }

    fn serialize_newtype_variant<T: ?Sized + Serialize>(
        self,
        _: &'static str,
        _: u32,
        _: &'static str,
        _: &T,
    ) -> Result<(), SerError> {
        Err(SerError::Mismatch)
    }
}

/// The key (`pos` 0) and value (`pos` 1) of one `Map` entry.
struct PairFields<'a> {
    col: &'a mut Map<AnyColumn, AnyColumn>,
    scratch: &'a mut Vec<u8>,
    pos: usize,
}

impl SerializeSeq for PairFields<'_> {
    type Ok = ();
    type Error = SerError;

    fn serialize_element<T: ?Sized + Serialize>(&mut self, v: &T) -> Result<(), SerError> {
        let col = match self.pos {
            0 => self.col.keys_mut(),
            1 => self.col.values_mut(),
            _ => return Err(element_count(2, "more than 2")),
        };
        v.serialize(Cell {
            col,
            scratch: self.scratch,
        })?;
        self.pos += 1;
        Ok(())
    }

    fn end(self) -> Result<(), SerError> {
        if self.pos != 2 {
            return Err(element_count(2, self.pos));
        }
        Ok(())
    }
}

impl SerializeTuple for PairFields<'_> {
    type Ok = ();
    type Error = SerError;

    fn serialize_element<T: ?Sized + Serialize>(&mut self, v: &T) -> Result<(), SerError> {
        SerializeSeq::serialize_element(self, v)
    }

    fn end(self) -> Result<(), SerError> {
        SerializeSeq::end(self)
    }
}

impl SerializeTupleStruct for PairFields<'_> {
    type Ok = ();
    type Error = SerError;

    fn serialize_field<T: ?Sized + Serialize>(&mut self, v: &T) -> Result<(), SerError> {
        SerializeSeq::serialize_element(self, v)
    }

    fn end(self) -> Result<(), SerError> {
        SerializeSeq::end(self)
    }
}

/// One element of a byte sequence: only a `u8`.
struct Byte<'a>(&'a mut Vec<u8>);

impl Serializer for Byte<'_> {
    type Ok = ();
    type Error = SerError;
    type SerializeSeq = Impossible<(), SerError>;
    type SerializeTuple = Impossible<(), SerError>;
    type SerializeTupleStruct = Impossible<(), SerError>;
    type SerializeTupleVariant = Impossible<(), SerError>;
    type SerializeMap = Impossible<(), SerError>;
    type SerializeStruct = Impossible<(), SerError>;
    type SerializeStructVariant = Impossible<(), SerError>;

    fn is_human_readable(&self) -> bool {
        false
    }

    #[inline]
    fn serialize_u8(self, v: u8) -> Result<(), SerError> {
        self.0.push(v);
        Ok(())
    }

    fn serialize_newtype_struct<T: ?Sized + Serialize>(
        self,
        _: &'static str,
        v: &T,
    ) -> Result<(), SerError> {
        v.serialize(self)
    }

    fail! { SerError::Mismatch;
        serialize_struct(&'static str, usize) -> Self::SerializeStruct;
    }
    fail_rest!(SerError::Mismatch);
}

/// One `u64` of a `UUID` row written as a pair.
struct Word<'a>(&'a mut u64);

impl Serializer for Word<'_> {
    type Ok = ();
    type Error = SerError;
    type SerializeSeq = Impossible<(), SerError>;
    type SerializeTuple = Impossible<(), SerError>;
    type SerializeTupleStruct = Impossible<(), SerError>;
    type SerializeTupleVariant = Impossible<(), SerError>;
    type SerializeMap = Impossible<(), SerError>;
    type SerializeStruct = Impossible<(), SerError>;
    type SerializeStructVariant = Impossible<(), SerError>;

    fn is_human_readable(&self) -> bool {
        false
    }

    fn serialize_u64(self, v: u64) -> Result<(), SerError> {
        *self.0 = v;
        Ok(())
    }

    fn serialize_newtype_struct<T: ?Sized + Serialize>(
        self,
        _: &'static str,
        v: &T,
    ) -> Result<(), SerError> {
        v.serialize(self)
    }

    fail! { SerError::Mismatch;
        serialize_struct(&'static str, usize) -> Self::SerializeStruct;
        serialize_bool(bool) -> ();
        serialize_i8(i8) -> ();
        serialize_i16(i16) -> ();
        serialize_i32(i32) -> ();
        serialize_i64(i64) -> ();
        serialize_i128(i128) -> ();
        serialize_u8(u8) -> ();
        serialize_u16(u16) -> ();
        serialize_u32(u32) -> ();
        serialize_u128(u128) -> ();
        serialize_f32(f32) -> ();
        serialize_f64(f64) -> ();
        serialize_char(char) -> ();
        serialize_str(&str) -> ();
        serialize_bytes(&[u8]) -> ();
        serialize_none() -> ();
        serialize_unit() -> ();
        serialize_unit_struct(&'static str) -> ();
        serialize_unit_variant(&'static str, u32, &'static str) -> ();
        serialize_seq(Option<usize>) -> Self::SerializeSeq;
        serialize_tuple(usize) -> Self::SerializeTuple;
        serialize_tuple_struct(&'static str, usize) -> Self::SerializeTupleStruct;
        serialize_tuple_variant(&'static str, u32, &'static str, usize)
            -> Self::SerializeTupleVariant;
        serialize_map(Option<usize>) -> Self::SerializeMap;
        serialize_struct_variant(&'static str, u32, &'static str, usize)
            -> Self::SerializeStructVariant;
    }

    fn serialize_some<T: ?Sized + Serialize>(self, _: &T) -> Result<(), SerError> {
        Err(SerError::Mismatch)
    }

    fn serialize_newtype_variant<T: ?Sized + Serialize>(
        self,
        _: &'static str,
        _: u32,
        _: &'static str,
        _: &T,
    ) -> Result<(), SerError> {
        Err(SerError::Mismatch)
    }
}

/// Whether `col` takes a whole value at once, its type chosen by the value:
/// a `Variant`, `Dynamic` or `JSON` column. Its value is collected as a
/// [`Value`] from the serde calls, then written by [`write_value`].
fn captures(col: &AnyColumn) -> bool {
    matches!(
        col,
        AnyColumn::Variant(_) | AnyColumn::Dynamic(_) | AnyColumn::Json(_)
    )
}

/// A map value: a `Map` row, or a [`Value`] for a column that [`captures`].
enum MapSer<'a> {
    Entries(Entries<'a>),
    Value(Captured<'a>),
}

impl SerializeMap for MapSer<'_> {
    type Ok = ();
    type Error = SerError;

    fn serialize_key<T: ?Sized + Serialize>(&mut self, k: &T) -> Result<(), SerError> {
        match self {
            MapSer::Entries(e) => e.serialize_key(k),
            MapSer::Value(c) => c.serialize_key(k),
        }
    }

    fn serialize_value<T: ?Sized + Serialize>(&mut self, v: &T) -> Result<(), SerError> {
        match self {
            MapSer::Entries(e) => e.serialize_value(v),
            MapSer::Value(c) => c.serialize_value(v),
        }
    }

    fn end(self) -> Result<(), SerError> {
        match self {
            MapSer::Entries(e) => e.end(),
            MapSer::Value(c) => SerializeMap::end(c),
        }
    }
}

/// A map or struct [`Value`] for a column that [`captures`].
struct Captured<'a> {
    col: &'a mut AnyColumn,
    scratch: &'a mut Vec<u8>,
    map: ValueMap,
}

impl<'a> Captured<'a> {
    fn new(col: &'a mut AnyColumn, scratch: &'a mut Vec<u8>, object: Option<&'static str>) -> Self {
        Captured {
            col,
            scratch,
            map: ValueMap::new(object),
        }
    }
}

impl SerializeMap for Captured<'_> {
    type Ok = ();
    type Error = SerError;

    fn serialize_key<T: ?Sized + Serialize>(&mut self, k: &T) -> Result<(), SerError> {
        self.map.serialize_key(k)
    }

    fn serialize_value<T: ?Sized + Serialize>(&mut self, v: &T) -> Result<(), SerError> {
        self.map.serialize_value(v)
    }

    fn end(self) -> Result<(), SerError> {
        write_value(self.col, self.scratch, SerializeMap::end(self.map)?)
    }
}

impl SerializeStruct for Captured<'_> {
    type Ok = ();
    type Error = SerError;

    fn serialize_field<T: ?Sized + Serialize>(
        &mut self,
        key: &'static str,
        v: &T,
    ) -> Result<(), SerError> {
        SerializeStruct::serialize_field(&mut self.map, key, v)
    }

    fn skip_field(&mut self, key: &'static str) -> Result<(), SerError> {
        self.map.skip_field(key)
    }

    fn end(self) -> Result<(), SerError> {
        write_value(self.col, self.scratch, SerializeStruct::end(self.map)?)
    }
}

/// A struct written to a cell: the elements of `Tuple` row `row` (`pos`
/// written so far, and the fields for which there is none), or an object
/// [`Value`].
enum StructSer<'a> {
    Tuple {
        col: &'a mut Tuple<Vec<AnyColumn>>,
        scratch: &'a mut Vec<u8>,
        row: usize,
        pos: usize,
        unknown: Vec<&'static str>,
    },
    Value(Captured<'a>),
}

impl SerializeStruct for StructSer<'_> {
    type Ok = ();
    type Error = SerError;

    #[inline]
    fn serialize_field<T: ?Sized + Serialize>(
        &mut self,
        key: &'static str,
        v: &T,
    ) -> Result<(), SerError> {
        match self {
            StructSer::Tuple {
                col,
                scratch,
                row,
                pos,
                unknown,
            } => {
                let Some(col) = col.field(*pos, key, *row) else {
                    unknown.push(key);
                    return Ok(());
                };
                v.serialize(Cell { col, scratch })?;
                *pos += 1;
                Ok(())
            }
            StructSer::Value(c) => c.serialize_field(key, v),
        }
    }

    /// By position, the fields after it would go to other elements.
    fn skip_field(&mut self, key: &'static str) -> Result<(), SerError> {
        match self {
            StructSer::Tuple { col, .. } if col.names().is_empty() => {
                Err(skipped(format_args!("field `{key}`")))
            }
            StructSer::Tuple { .. } => Ok(()),
            StructSer::Value(c) => c.skip_field(key),
        }
    }

    #[inline]
    fn end(self) -> Result<(), SerError> {
        match self {
            StructSer::Tuple {
                col,
                row,
                pos,
                unknown,
                ..
            } => {
                let cols = col.columns();
                if pos == cols.len() && unknown.is_empty() {
                    return Ok(());
                }
                if col.names().is_empty() {
                    return Err(field_count(cols.len(), pos + unknown.len()));
                }
                let rows = col.names().iter().zip(cols);
                let missing = rows
                    .filter(|(_, c)| c.len() == row)
                    .map(|(n, _)| n.as_str());
                Err(other_names(&missing.collect::<Vec<_>>(), &unknown))
            }
            StructSer::Value(c) => SerializeStruct::end(c),
        }
    }
}

/// Whether an object is written as newtype struct `name`.
fn is_object(name: &str) -> bool {
    [OBJECT_NAME, STRUCT_NAME, PARTIAL_NAME].contains(&name)
}

#[cold]
fn skipped(what: impl fmt::Display) -> SerError {
    SerError::Value(format!(
        "{what} skipped, of a struct for a Tuple without names"
    ))
}

#[cold]
fn field_count(want: usize, got: usize) -> SerError {
    SerError::Value(format!("a struct of {got} fields, not {want}"))
}

/// The error of a struct that lacks `missing` of the names of a `Tuple`'s
/// elements, or has `unknown` ones (or one twice).
#[cold]
fn other_names(missing: &[impl AsRef<str>], unknown: &[impl AsRef<str>]) -> SerError {
    fn list(what: &str, names: &[impl AsRef<str>]) -> Option<String> {
        let names: Vec<&str> = names.iter().map(AsRef::as_ref).collect();
        (!names.is_empty()).then(|| format!("{what}: {}", names.join(", ")))
    }
    let parts = [list("missing", missing), list("unknown", unknown)];
    SerError::Value(format!(
        "a struct whose fields are not the elements of the Tuple ({}); \
         a Rust tuple goes in by position",
        parts.into_iter().flatten().collect::<Vec<_>>().join("; ")
    ))
}

/// A `Tuple` row from an object, as from the struct it was.
fn write_object(
    c: &mut Tuple<Vec<AnyColumn>>,
    scratch: &mut Vec<u8>,
    o: &[(String, Value)],
) -> Result<(), SerError> {
    let (from, o) = origin(o);
    let keys: Vec<&str> = o.iter().map(|(k, _)| k.as_str()).collect();
    let names: Vec<&str> = c.names().iter().map(String::as_str).collect();
    let order = if names.is_empty() {
        if from == PARTIAL_NAME {
            return Err(skipped("a field"));
        }
        let want = c.columns().len();
        if o.len() != want {
            return Err(field_count(want, o.len()));
        }
        (0..want).collect()
    } else if let Some(order) = by_name(&names, &keys) {
        order
    } else {
        let not_in = |a: &[&'_ str], b: &[&str]| -> Vec<String> {
            let other = a.iter().filter(|x| !b.contains(x));
            other.map(|x| x.to_string()).collect()
        };
        return Err(other_names(&not_in(&names, &keys), &not_in(&keys, &names)));
    };
    let cols = c.columns_mut();
    for ((_, v), i) in o.iter().zip(order) {
        let col = &mut cols[i];
        Written(v, true).serialize(Cell { col, scratch })?;
    }
    Ok(())
}

/// Collects a value's serde calls as a [`Value`].
struct ValueSer;

impl Serializer for ValueSer {
    type Ok = Value;
    type Error = SerError;
    type SerializeSeq = ValueSeq;
    type SerializeTuple = ValueSeq;
    type SerializeTupleStruct = ValueSeq;
    type SerializeTupleVariant = Impossible<Value, SerError>;
    type SerializeMap = ValueMap;
    type SerializeStruct = ValueMap;
    type SerializeStructVariant = Impossible<Value, SerError>;

    fn is_human_readable(&self) -> bool {
        false
    }

    fn serialize_bool(self, v: bool) -> Result<Value, SerError> {
        Ok(Value::Bool(v))
    }

    fn serialize_i8(self, v: i8) -> Result<Value, SerError> {
        Ok(Value::I8(v))
    }

    fn serialize_i16(self, v: i16) -> Result<Value, SerError> {
        Ok(Value::I16(v))
    }

    fn serialize_i32(self, v: i32) -> Result<Value, SerError> {
        Ok(Value::I32(v))
    }

    fn serialize_i64(self, v: i64) -> Result<Value, SerError> {
        Ok(Value::I64(v))
    }

    fn serialize_i128(self, v: i128) -> Result<Value, SerError> {
        Ok(Value::I128(v))
    }

    fn serialize_u8(self, v: u8) -> Result<Value, SerError> {
        Ok(Value::U8(v))
    }

    fn serialize_u16(self, v: u16) -> Result<Value, SerError> {
        Ok(Value::U16(v))
    }

    fn serialize_u32(self, v: u32) -> Result<Value, SerError> {
        Ok(Value::U32(v))
    }

    fn serialize_u64(self, v: u64) -> Result<Value, SerError> {
        Ok(Value::U64(v))
    }

    fn serialize_u128(self, v: u128) -> Result<Value, SerError> {
        Ok(Value::U128(v))
    }

    fn serialize_f32(self, v: f32) -> Result<Value, SerError> {
        Ok(Value::F32(v))
    }

    fn serialize_f64(self, v: f64) -> Result<Value, SerError> {
        Ok(Value::F64(v))
    }

    fn serialize_char(self, v: char) -> Result<Value, SerError> {
        Ok(Value::String(v.into()))
    }

    fn serialize_str(self, v: &str) -> Result<Value, SerError> {
        Ok(Value::String(v.into()))
    }

    fn serialize_bytes(self, v: &[u8]) -> Result<Value, SerError> {
        Ok(Value::Bytes(v.into()))
    }

    fn serialize_none(self) -> Result<Value, SerError> {
        Ok(Value::Null)
    }

    fn serialize_some<T: ?Sized + Serialize>(self, v: &T) -> Result<Value, SerError> {
        v.serialize(self)
    }

    fn serialize_unit(self) -> Result<Value, SerError> {
        Ok(Value::Null)
    }

    /// [`Value::I256`], [`Value::U256`] and [`Value::Object`] as themselves
    /// (see [`I256_NAME`]), a time with its unit; any other newtype struct as
    /// the value inside.
    fn serialize_newtype_struct<T: ?Sized + Serialize>(
        self,
        name: &'static str,
        v: &T,
    ) -> Result<Value, SerError> {
        let inner = v.serialize(self)?;
        if let Some(unit) = Unit::named(name) {
            return Ok(Value::Ticks(unit, Box::new(inner)));
        }
        if is_object(name) {
            return Ok(match object(inner) {
                Ok(mut o) => {
                    // Its own last entry may have the name of a mark.
                    if name != OBJECT_NAME || o.last().is_some_and(|(k, _)| is_object(k)) {
                        o.push((name.into(), Value::Null));
                    }
                    Value::Object(o)
                }
                Err(v) => v,
            });
        }
        let wide = match &inner {
            Value::Bytes(b) if name == I256_NAME || name == U256_NAME => {
                <[u8; 32]>::try_from(b.as_slice()).ok()
            }
            _ => None,
        };
        Ok(match wide {
            Some(w) if name == I256_NAME => Value::I256(I256(w)),
            Some(w) => Value::U256(U256(w)),
            None => inner,
        })
    }

    fn serialize_seq(self, _: Option<usize>) -> Result<ValueSeq, SerError> {
        Ok(ValueSeq(Vec::new(), false))
    }

    fn serialize_tuple(self, _: usize) -> Result<ValueSeq, SerError> {
        Ok(ValueSeq(Vec::new(), true))
    }

    fn serialize_tuple_struct(self, _: &'static str, _: usize) -> Result<ValueSeq, SerError> {
        Ok(ValueSeq(Vec::new(), true))
    }

    fn serialize_map(self, _: Option<usize>) -> Result<ValueMap, SerError> {
        Ok(ValueMap::new(None))
    }

    fn serialize_struct(self, name: &'static str, _: usize) -> Result<ValueMap, SerError> {
        Ok(ValueMap::new(Some(name)))
    }

    fn serialize_unit_struct(self, _: &'static str) -> Result<Value, SerError> {
        Err(SerError::Mismatch)
    }

    fn serialize_unit_variant(
        self,
        _: &'static str,
        _: u32,
        _: &'static str,
    ) -> Result<Value, SerError> {
        Err(SerError::Mismatch)
    }

    fn serialize_newtype_variant<T: ?Sized + Serialize>(
        self,
        _: &'static str,
        _: u32,
        _: &'static str,
        _: &T,
    ) -> Result<Value, SerError> {
        Err(SerError::Mismatch)
    }

    fn serialize_tuple_variant(
        self,
        _: &'static str,
        _: u32,
        _: &'static str,
        _: usize,
    ) -> Result<Self::SerializeTupleVariant, SerError> {
        Err(SerError::Mismatch)
    }

    fn serialize_struct_variant(
        self,
        _: &'static str,
        _: u32,
        _: &'static str,
        _: usize,
    ) -> Result<Self::SerializeStructVariant, SerError> {
        Err(SerError::Mismatch)
    }
}

/// An array (or, when `.1`, tuple) [`Value`] being collected.
struct ValueSeq(Vec<Value>, bool);

impl SerializeSeq for ValueSeq {
    type Ok = Value;
    type Error = SerError;

    fn serialize_element<T: ?Sized + Serialize>(&mut self, v: &T) -> Result<(), SerError> {
        self.0.push(v.serialize(ValueSer)?);
        Ok(())
    }

    fn end(self) -> Result<Value, SerError> {
        Ok(if self.1 {
            Value::Tuple(self.0)
        } else {
            Value::Array(self.0)
        })
    }
}

impl SerializeTuple for ValueSeq {
    type Ok = Value;
    type Error = SerError;

    fn serialize_element<T: ?Sized + Serialize>(&mut self, v: &T) -> Result<(), SerError> {
        SerializeSeq::serialize_element(self, v)
    }

    fn end(self) -> Result<Value, SerError> {
        SerializeSeq::end(self)
    }
}

impl SerializeTupleStruct for ValueSeq {
    type Ok = Value;
    type Error = SerError;

    fn serialize_field<T: ?Sized + Serialize>(&mut self, v: &T) -> Result<(), SerError> {
        SerializeSeq::serialize_element(self, v)
    }

    fn end(self) -> Result<Value, SerError> {
        SerializeSeq::end(self)
    }
}

/// A map [`Value`] being collected; an object for a struct.
struct ValueMap {
    entries: Vec<(Value, Value)>,
    key: Option<Value>,
    /// For a struct, [`STRUCT_NAME`] or [`PARTIAL_NAME`].
    object: Option<&'static str>,
    /// The name of a struct.
    name: &'static str,
}

impl ValueMap {
    /// `name` is that of a struct, or `None` for a map.
    fn new(name: Option<&'static str>) -> Self {
        ValueMap {
            entries: Vec::new(),
            key: None,
            object: name.map(|_| STRUCT_NAME),
            name: name.unwrap_or_default(),
        }
    }
}

impl SerializeMap for ValueMap {
    type Ok = Value;
    type Error = SerError;

    fn serialize_key<T: ?Sized + Serialize>(&mut self, k: &T) -> Result<(), SerError> {
        self.key = Some(k.serialize(ValueSer)?);
        Ok(())
    }

    fn serialize_value<T: ?Sized + Serialize>(&mut self, v: &T) -> Result<(), SerError> {
        let Some(k) = self.key.take() else {
            return Err(SerError::Value("a map value without a key".into()));
        };
        self.entries.push((k, v.serialize(ValueSer)?));
        Ok(())
    }

    fn end(self) -> Result<Value, SerError> {
        let Some(name) = self.object else {
            return Ok(Value::Map(self.entries));
        };
        let fields = self.entries.into_iter().map(|(k, v)| match k {
            Value::String(k) => (k, v),
            k => unreachable!("a struct field name is a string, not {k:?}"),
        });
        let mark = (name.into(), Value::Null);
        Ok(Value::Object(fields.chain([mark]).collect()))
    }
}

impl SerializeStruct for ValueMap {
    type Ok = Value;
    type Error = SerError;

    fn serialize_field<T: ?Sized + Serialize>(
        &mut self,
        key: &'static str,
        v: &T,
    ) -> Result<(), SerError> {
        self.entries
            .push((Value::String(key.into()), v.serialize(ValueSer)?));
        Ok(())
    }

    fn skip_field(&mut self, _: &'static str) -> Result<(), SerError> {
        self.object = Some(PARTIAL_NAME);
        Ok(())
    }

    fn end(self) -> Result<Value, SerError> {
        if let [(Value::String(field), Value::String(text))] = &self.entries[..]
            && field == self.name
        {
            match self.name {
                JSON_NUMBER => return json_number(text).ok_or_else(|| out_of_range(text)),
                JSON_RAW => {
                    return Err(SerError::Value(
                        "a `serde_json::value::RawValue` is JSON text: parse it to a \
                         `serde_json::Value`"
                            .into(),
                    ));
                }
                _ => {}
            }
        }
        SerializeMap::end(self)
    }
}

/// Writes `v` to a column that [`captures`] it.
fn write_value(col: &mut AnyColumn, scratch: &mut Vec<u8>, v: Value) -> Result<(), SerError> {
    match col {
        AnyColumn::Variant(c) => write_variant(c, scratch, v),
        AnyColumn::Dynamic(c) => write_dynamic(c, scratch, v),
        AnyColumn::Json(c) => write_json(c, scratch, v),
        col => Written(&v, true).serialize(Cell { col, scratch }),
    }
}

/// A column push callback that writes `v`; its error is kept in `err`
/// (see [`kept`]).
fn writer<'a>(
    v: &'a Value,
    scratch: &'a mut Vec<u8>,
    err: &'a mut Option<SerError>,
) -> impl FnOnce(&mut AnyColumn) -> Result<(), Error> + 'a {
    move |col| {
        Written(v, true)
            .serialize(Cell { col, scratch })
            .map_err(|e| {
                let msg = e.to_string();
                *err = Some(e);
                Error::Usage(msg)
            })
    }
}

/// The error of a push given a [`writer`]: the writer's when it failed,
/// else the push's own.
fn kept(r: Result<(), Error>, err: Option<SerError>) -> Result<(), SerError> {
    r.map_err(|e| err.unwrap_or_else(|| SerError::Value(e.to_string())))
}

/// A `Variant` row: NULL, or a value of the member whose type is the
/// value's own ([`fits`] exactly: a `u64` a `UInt64`, 16 bytes a `UUID`;
/// an error when several members are, as an empty array is of every
/// `Array` member), else of the member of the type [`infer`] gives it, else
/// of the first plain integer member that holds it. No other member takes
/// it: a `Date`, `Decimal` or `String` member does not take an integer.
/// Before all of these comes the member with a `Tuple` that a struct goes to
/// by name, also if it only holds its integers; more than one that takes it
/// so is an error.
fn write_variant(c: &mut Variant, scratch: &mut Vec<u8>, v: Value) -> Result<(), SerError> {
    if v == Value::Null {
        c.push_null();
        return Ok(());
    }
    // The members that take `v`.
    let fitting = |widen: bool| -> Vec<(usize, &ChType)> {
        let members = c.types();
        let types = members.iter().enumerate();
        types
            .filter_map(|(d, t)| Some((d, t.as_ref()?)))
            .filter(|&(member, t)| {
                let by = Fit {
                    widen,
                    member,
                    members,
                };
                fits(&v, t, by)
            })
            .collect()
    };
    // Leaves the members that take the most objects by name, if any does.
    let named = |found: &mut Vec<(usize, &ChType)>| {
        let most = found.iter().map(|(_, t)| by_names(&v, t)).max();
        found.retain(|(_, t)| Some(by_names(&v, t)) == most);
        most > Some(0)
    };
    // A value may be one of several member types as it is (16 bytes a UUID
    // or a FixedString(16), and so in an Array or Tuple): which one is not
    // for this to guess.
    let several = |found: &[(usize, &ChType)]| {
        let names: Vec<&str> = found.iter().map(|&(d, _)| c.names()[d].as_str()).collect();
        let names = names.join(", ");
        SerError::Value(format!("a value that members {names} all take"))
    };
    let mut found = fitting(false);
    if let (all, true) = objects(&v) {
        // None takes more by name than one of its types that takes all.
        let done = found.iter().any(|(_, t)| by_names(&v, t) == all);
        let mut wide = if done { found.clone() } else { fitting(true) };
        if named(&mut wide) {
            found.retain(|(d, _)| wide.iter().any(|(w, _)| w == d));
            if found.is_empty() {
                found = wide;
            }
        }
    }
    if found.len() > 1 {
        return Err(several(&found));
    }
    let (d, v) = if let Some(&(d, _)) = found.first() {
        (d, v)
    } else if let Some((d, x)) = infer(&v)
        .ok()
        .and_then(|(ty, x)| Some((c.position(&ty)?, x)))
    {
        (d, x)
    } else {
        let mut found = fitting(true);
        if found.len() > 1 && named(&mut found) && found.len() > 1 {
            return Err(several(&found));
        }
        (found.first().ok_or(SerError::Mismatch)?.0, v)
    };
    let mut err = None;
    let r = c.push_at(d, writer(&v, scratch, &mut err));
    kept(r, err)
}

/// How many outermost objects `v` has, and whether one is a struct.
fn objects(v: &Value) -> (usize, bool) {
    let sum = |(n, s): (usize, bool), v| {
        let (m, t) = objects(v);
        (n + m, s || t)
    };
    match v {
        Value::Object(o) => (1, origin(o).0 != OBJECT_NAME),
        Value::Array(items) | Value::Tuple(items) => items.iter().fold((0, false), sum),
        Value::Map(m) => m.iter().flat_map(|(k, x)| [k, x]).fold((0, false), sum),
        _ => (0, false),
    }
}

/// How many of the outermost objects in `v`, which [`fits`] `t`, go to a
/// `Tuple` by name.
fn by_names(v: &Value, t: &ChType) -> usize {
    use ChType as T;
    use Value as V;
    match (v, t) {
        (v, T::Nullable(t)) => by_names(v, t),
        (V::Object(_), T::Tuple(ts)) => ts.iter().all(|(n, _)| n.is_some()).into(),
        (V::Array(items), T::Array(t)) => items.iter().map(|x| by_names(x, t)).sum(),
        (V::Array(items) | V::Tuple(items), T::Tuple(ts)) => {
            let items = items.iter().zip(ts);
            items.map(|(x, (_, t))| by_names(x, t)).sum()
        }
        (V::Map(m), T::Map(kt, vt)) => m
            .iter()
            .map(|(k, x)| by_names(k, kt) + by_names(x, vt))
            .sum(),
        _ => 0,
    }
}

/// How [`fits`] matches a value to a member of a `Variant`.
#[derive(Clone, Copy)]
struct Fit<'a> {
    /// An integer to any plain integer type that holds it.
    widen: bool,
    /// Which of `members` it is.
    member: usize,
    members: &'a [Option<ChType>],
}

impl Fit<'_> {
    /// Whether an object may be from another member. From this one it is not,
    /// where that has a `Tuple`, which reads as an array.
    fn other_gives_objects(self) -> bool {
        let mut members = self.members.iter().enumerate();
        members.any(|(d, t)| d != self.member && t.as_ref().is_some_and(gives_objects))
    }
}

/// Whether type `t` may read as an object, or have one in it. [`fits`] need
/// not match it back: the items of a `Map(String, Date)` read as integers.
fn gives_objects(t: &ChType) -> bool {
    use ChType as T;
    match t {
        T::Map(..) | T::Json(_) | T::Dynamic { .. } | T::Variant(_) => true,
        T::Nullable(t) | T::Array(t) | T::SimpleAggregateFunction(_, t) => gives_objects(t),
        T::Tuple(ts) => ts.iter().any(|(_, t)| gives_objects(t)),
        _ => false,
    }
}

/// Whether `v` is a value of type `t` as it is: of the type its serde call
/// names (a `String` or `LowCardinality(String)` for a string; a `UUID`,
/// `Int256`, `UInt256` or `FixedString(n)` for bytes of their width), or,
/// when `by.widen`, an integer that a plain integer type `t` holds.
fn fits(v: &Value, t: &ChType, by: Fit<'_>) -> bool {
    use ChType as T;
    use Value as V;
    match (v, t) {
        (V::Ticks(_, v), t) => fits(v, t, by),
        (_, T::LowCardinality(t)) => fits(v, t, by),
        (V::Null, T::Nullable(_)) => true,
        (v, T::Nullable(t)) => fits(v, t, by),
        (V::Bool(_), T::Bool)
        | (V::F32(_), T::Float32)
        | (V::F64(_), T::Float64)
        | (V::String(_), T::String)
        | (V::I256(_), T::Int256)
        | (V::U256(_), T::UInt256) => true,
        (V::Bytes(b), T::Uuid) => b.len() == 16,
        (V::Bytes(b), T::Int256 | T::UInt256) => b.len() == 32,
        (V::Bytes(b), T::FixedString(n)) => b.len() == *n,
        (V::Array(items), T::Array(t)) => items.iter().all(|x| fits(x, t, by)),
        (V::Array(items) | V::Tuple(items), T::Tuple(ts)) => {
            items.len() == ts.len() && items.iter().zip(ts).all(|(x, (_, t))| fits(x, t, by))
        }
        // By name, or by position to a Tuple without names.
        (V::Object(o), T::Tuple(ts)) => {
            let (from, o) = origin(o);
            if from == OBJECT_NAME && by.other_gives_objects() {
                return false;
            }
            let keys: Vec<&str> = o.iter().map(|(k, _)| k.as_str()).collect();
            let names = ts.iter().map(|(n, _)| n.as_deref());
            let names: Vec<&str> = names.collect::<Option<_>>().unwrap_or_default();
            let order = if names.is_empty() {
                if o.len() != ts.len() || from == PARTIAL_NAME {
                    return false;
                }
                (0..o.len()).collect()
            } else if let Some(order) = by_name(&names, &keys) {
                order
            } else {
                return false;
            };
            let mut fields = o.iter().zip(order);
            fields.all(|((_, x), i)| fits(x, &ts[i].1, by))
        }
        (V::Map(m), T::Map(kt, vt)) => m.iter().all(|(k, x)| fits(k, kt, by) && fits(x, vt, by)),
        (V::Object(o), T::Map(kt, vt)) => {
            let (from, o) = origin(o);
            // An empty map of any keys reads as an empty object.
            let empty = from == OBJECT_NAME && o.is_empty();
            (empty || fits(&V::String(String::new()), kt, by))
                && o.iter().all(|(_, x)| fits(x, vt, by))
        }
        (v, t) => fits_int(v, t, by),
    }
}

/// Whether integer `v` is of plain integer type `t` (exactly its width and
/// sign unless `by.widen`, then any that holds it).
fn fits_int(v: &Value, t: &ChType, by: Fit<'_>) -> bool {
    use ChType as T;
    use Value as V;
    let exact = matches!(
        (v, t),
        (V::I8(_), T::Int8)
            | (V::I16(_), T::Int16)
            | (V::I32(_), T::Int32)
            | (V::I64(_), T::Int64)
            | (V::I128(_), T::Int128)
            | (V::U8(_), T::UInt8)
            | (V::U16(_), T::UInt16)
            | (V::U32(_), T::UInt32)
            | (V::U64(_), T::UInt64)
            | (V::U128(_), T::UInt128)
    );
    if exact || !by.widen {
        return exact;
    }
    // The value, or past `i128` a `u128`.
    let n: Result<i128, u128> = match *v {
        V::I8(n) => Ok(n.into()),
        V::I16(n) => Ok(n.into()),
        V::I32(n) => Ok(n.into()),
        V::I64(n) => Ok(n.into()),
        V::I128(n) => Ok(n),
        V::U8(n) => Ok(n.into()),
        V::U16(n) => Ok(n.into()),
        V::U32(n) => Ok(n.into()),
        V::U64(n) => Ok(n.into()),
        V::U128(n) => i128::try_from(n).map_err(|_| n),
        _ => return false,
    };
    match (n, t) {
        (Ok(n), T::Int8) => i8::try_from(n).is_ok(),
        (Ok(n), T::Int16) => i16::try_from(n).is_ok(),
        (Ok(n), T::Int32) => i32::try_from(n).is_ok(),
        (Ok(n), T::Int64) => i64::try_from(n).is_ok(),
        (Ok(_), T::Int128 | T::Int256) => true,
        (Ok(n), T::UInt8) => u8::try_from(n).is_ok(),
        (Ok(n), T::UInt16) => u16::try_from(n).is_ok(),
        (Ok(n), T::UInt32) => u32::try_from(n).is_ok(),
        (Ok(n), T::UInt64) => u64::try_from(n).is_ok(),
        (Ok(n), T::UInt128 | T::UInt256) => n >= 0,
        (Err(_), T::UInt128 | T::UInt256 | T::Int256) => true,
        _ => false,
    }
}

/// A `Dynamic` row: NULL, or the value as the type [`infer`] gives it.
fn write_dynamic(c: &mut Dynamic, scratch: &mut Vec<u8>, v: Value) -> Result<(), SerError> {
    if v == Value::Null {
        c.push_null();
        return Ok(());
    }
    let (ty, v) = infer(&v)?;
    let mut err = None;
    let r = c.push(&ty, writer(&v, scratch, &mut err));
    kept(r, err)
}

/// A `JSON` row from an object (or a map with string keys): nested objects
/// are flattened to dotted paths. A typed path takes its value as its
/// column does; any other path's value is written as the type [`infer`]
/// gives it. An object at a typed path with a value of another typed path is
/// an error: it goes whole to the first. A NULL leaves the path out, as does a `SKIP` path; a type with
/// a `SKIP REGEXP` is not written ([`Error::Unsupported`]), as its paths
/// cannot be matched here.
fn write_json(c: &mut Json, scratch: &mut Vec<u8>, v: Value) -> Result<(), SerError> {
    if !c.params().skip_regexp.is_empty() {
        return Err(SerError::Done(Error::Unsupported(format!(
            "writing rows to {}: its SKIP REGEXP paths cannot be matched",
            c.type_name()
        ))));
    }
    let Ok(entries) = object(v) else {
        return Err(SerError::Mismatch);
    };
    let mut err = None;
    let r = c.push_row(|row| {
        flatten(row, entries, None, scratch).map_err(|e| {
            let msg = e.to_string();
            err = Some(e);
            Error::Usage(msg)
        })
    });
    kept(r, err)
}

/// The entries of an object, or of a map whose keys are all strings; any
/// other value back.
fn object(v: Value) -> Result<Vec<(String, Value)>, Value> {
    match v {
        Value::Object(mut o) => {
            o.truncate(origin(&o).1.len());
            Ok(o)
        }
        Value::Map(m) if m.iter().all(|(k, _)| matches!(k, Value::String(_))) => Ok(m
            .into_iter()
            .map(|(k, v)| match k {
                Value::String(k) => (k, v),
                _ => unreachable!("every key is a string"),
            })
            .collect()),
        v => Err(v),
    }
}

/// Whether object `v` has a value at `path` or below it, or one that is no
/// object above it.
fn has_path(v: &Value, path: &[u8]) -> bool {
    let at = |k: &[u8], x: &Value| {
        let above = path.strip_prefix(k).and_then(|p| p.strip_prefix(b"."));
        let below = k.strip_prefix(path);
        *x != Value::Null
            && (above.is_some_and(|p| has_path(x, p))
                || below.is_some_and(|k| k.is_empty() || k.starts_with(b".")))
    };
    match v {
        Value::Object(o) => o.iter().any(|(k, x)| at(k.as_bytes(), x)),
        // A Map in a typed path has String keys: the server has no other.
        Value::Map(m) => m.iter().any(|(k, x)| match k {
            Value::String(k) => at(k.as_bytes(), x),
            Value::Bytes(k) => at(k, x),
            _ => false,
        }),
        _ => true,
    }
}

/// The typed paths below `path`. They are sorted, so these are together, but
/// not always right after `path`: a `p-x` is between `p` and `p.x`.
fn below<'a>(
    typed: &'a [(String, ChType)],
    path: &str,
) -> impl Iterator<Item = &'a (String, ChType)> {
    let from = typed.partition_point(|(p, _)| {
        let (p, n) = (p.as_bytes(), path.len());
        (&p[..n.min(p.len())], p.get(n)) < (path.as_bytes(), Some(&b'.'))
    });
    typed[from..]
        .iter()
        .take_while(move |(p, _)| p.strip_prefix(path).is_some_and(|p| p.starts_with('.')))
}

/// Sets the paths of `entries` (under `prefix`) in a JSON row.
fn flatten(
    row: &mut JsonRow<'_>,
    entries: Vec<(String, Value)>,
    prefix: Option<&str>,
    scratch: &mut Vec<u8>,
) -> Result<(), SerError> {
    for (k, v) in entries {
        let path = match prefix {
            Some(p) => format!("{p}.{k}"),
            None => k,
        };
        if v == Value::Null {
            continue;
        }
        let params = row.params();
        if let Ok(i) = params
            .typed_paths
            .binary_search_by(|(p, _)| p.as_str().cmp(&path))
        {
            let ty = params.typed_paths[i].1.to_string();
            if matches!(v, Value::Object(_) | Value::Map(_)) {
                let mut below = below(&params.typed_paths, &path);
                if let Some((p, _)) =
                    below.find(|(p, _)| has_path(&v, &p.as_bytes()[path.len() + 1..]))
                {
                    return Err(SerError::Value(format!(
                        "JSON path {path} of type {ty}: the object has a value of path {p}, \
                         typed too"
                    )));
                }
            }
            let mut err = None;
            let r = row.typed(&path, writer(&v, scratch, &mut err));
            kept(r, err)
                .map_err(|e| SerError::Value(format!("JSON path {path} of type {ty}: {e}")))?;
            continue;
        }
        let skipped = params.skip.iter().any(|s| {
            path == *s
                || path
                    .strip_prefix(s.as_str())
                    .is_some_and(|r| r.starts_with('.'))
        });
        if skipped {
            continue;
        }
        let continues = below(&params.typed_paths, &path).next().is_some();
        let v = match object(v) {
            Ok(o) => {
                flatten(row, o, Some(&path), scratch)?;
                continue;
            }
            Err(_) if continues => {
                return Err(SerError::Value(format!(
                    "JSON path {path} is a value where a typed path continues"
                )));
            }
            Err(v) => v,
        };
        let at = |e: SerError| SerError::Value(format!("JSON path {path}: {e}"));
        let (ty, v) = infer(&v).map_err(at)?;
        let mut err = None;
        let r = row.dynamic(&path, &ty, writer(&v, scratch, &mut err));
        kept(r, err).map_err(at)?;
    }
    Ok(())
}

/// How a value's type is inferred: as JSON input is, with integers apart by
/// sign and size so an array finds its elements' common type.
#[derive(Clone, PartialEq)]
enum Kind {
    /// An empty array's element.
    Nothing,
    /// A non-negative `Int64`.
    Int,
    /// A negative `Int64`.
    Negative,
    /// A `UInt64` past the `Int64` maximum.
    UInt,
    /// Negative integers and `UInt64` ones together: only a float among
    /// them gives a type (`Float64`).
    Mixed,
    Float,
    Bool,
    String,
    Int256,
    UInt256,
    Array(Box<Kind>),
}

/// The common kind of `a` and `b`: integers with floats are `Float64`,
/// non-negative integers with `UInt64` ones `UInt64`; an empty array's
/// element takes the other kind. `None` when there is none.
fn common(a: Kind, b: Kind) -> Option<Kind> {
    use Kind as K;
    let number = |k: &Kind| matches!(k, K::Int | K::Negative | K::UInt | K::Mixed | K::Float);
    Some(match (a, b) {
        (a, b) if a == b => a,
        (K::Nothing, k) | (k, K::Nothing) => k,
        (K::Float, k) | (k, K::Float) if number(&k) => K::Float,
        (K::Mixed, k) | (k, K::Mixed) if number(&k) => K::Mixed,
        (K::Negative, K::UInt) | (K::UInt, K::Negative) => K::Mixed,
        (K::Int, K::UInt) | (K::UInt, K::Int) => K::UInt,
        (K::Int, K::Negative) | (K::Negative, K::Int) => K::Negative,
        (K::Array(a), K::Array(b)) => K::Array(Box::new(common(*a, *b)?)),
        _ => return None,
    })
}

#[cold]
fn cannot_infer(what: impl fmt::Display) -> SerError {
    SerError::Value(format!("cannot infer a type for {what}"))
}

/// The kind of `v` (see [`infer`]).
fn kind(v: &Value) -> Result<Kind, SerError> {
    let int = |n: i128| match n {
        n if n < i128::from(i64::MIN) || n > i128::from(u64::MAX) => Err(SerError::Value(format!(
            "{n} is out of the Int64 and UInt64 ranges"
        ))),
        n if n < 0 => Ok(Kind::Negative),
        n if n > i128::from(i64::MAX) => Ok(Kind::UInt),
        _ => Ok(Kind::Int),
    };
    match v {
        Value::Ticks(_, v) => kind(v),
        Value::Bool(_) => Ok(Kind::Bool),
        Value::String(_) | Value::Bytes(_) => Ok(Kind::String),
        Value::I8(n) => int((*n).into()),
        Value::I16(n) => int((*n).into()),
        Value::I32(n) => int((*n).into()),
        Value::I64(n) => int((*n).into()),
        Value::I128(n) => int(*n),
        Value::U8(n) => int((*n).into()),
        Value::U16(n) => int((*n).into()),
        Value::U32(n) => int((*n).into()),
        Value::U64(n) => int((*n).into()),
        Value::U128(n) => match i128::try_from(*n) {
            Ok(n) => int(n),
            Err(_) => Err(SerError::Value(format!(
                "{n} is out of the Int64 and UInt64 ranges"
            ))),
        },
        Value::F32(_) | Value::F64(_) => Ok(Kind::Float),
        Value::I256(_) => Ok(Kind::Int256),
        Value::U256(_) => Ok(Kind::UInt256),
        Value::Array(items) | Value::Tuple(items) => {
            let mut inner = Kind::Nothing;
            for x in items {
                inner = common(inner, kind(x)?)
                    .ok_or_else(|| cannot_infer("an array of mixed types"))?;
            }
            Ok(Kind::Array(Box::new(inner)))
        }
        Value::Null => Err(cannot_infer("NULL in an array")),
        Value::Map(_) | Value::Object(_) => Err(cannot_infer("a map")),
    }
}

/// The type `v` is written as to a `Dynamic` (or a `JSON` path that is not
/// typed), and `v` converted to it: as JSON input is inferred, a bool is
/// `Bool`, an integer `Int64` (`UInt64` past the `Int64` maximum), a float
/// `Float64`, a string or bytes `String`, an array or tuple `Array` of its
/// elements' common type (integers with floats are `Float64`, an empty
/// array `Array(String)`). NULL in an array, a map, and an array of other
/// mixed types are an error.
fn infer(v: &Value) -> Result<(String, Value), SerError> {
    fn name(k: &Kind) -> Result<String, SerError> {
        Ok(match k {
            Kind::Nothing | Kind::String => "String".into(),
            Kind::Int | Kind::Negative => "Int64".into(),
            Kind::UInt => "UInt64".into(),
            Kind::Mixed => {
                return Err(cannot_infer(
                    "negative integers with integers past the Int64 maximum",
                ));
            }
            Kind::Float => "Float64".into(),
            Kind::Bool => "Bool".into(),
            Kind::Int256 => "Int256".into(),
            Kind::UInt256 => "UInt256".into(),
            Kind::Array(k) => format!("Array({})", name(k)?),
        })
    }
    /// `v` as a value of kind `k`.
    fn convert(v: &Value, k: &Kind) -> Value {
        let float = |v: &Value| match *v {
            Value::I8(n) => n.into(),
            Value::I16(n) => n.into(),
            Value::I32(n) => n.into(),
            Value::I64(n) => n as f64,
            Value::I128(n) => n as f64,
            Value::U8(n) => n.into(),
            Value::U16(n) => n.into(),
            Value::U32(n) => n.into(),
            Value::U64(n) => n as f64,
            Value::U128(n) => n as f64,
            Value::F32(n) => n.into(),
            Value::F64(n) => n,
            _ => unreachable!("a number"),
        };
        match (v, k) {
            (Value::Ticks(_, v), k) => convert(v, k),
            (_, Kind::Float) => Value::F64(float(v)),
            (Value::Array(items) | Value::Tuple(items), Kind::Array(k)) => {
                Value::Array(items.iter().map(|x| convert(x, k)).collect())
            }
            (v, _) => v.clone(),
        }
    }
    let k = kind(v)?;
    Ok((name(&k)?, convert(v, &k)))
}

/// Appends `row` to `cols` (field `i` to column `map[i]`; each column holds
/// `rows` rows). On an error every column is truncated back to `rows`, so no
/// field of the row remains.
pub(crate) fn append_row<T: ?Sized + Serialize>(
    row: &T,
    cols: &mut [AnyColumn],
    map: &[usize],
    schema: &[ColumnHeader],
    scratch: &mut Vec<u8>,
    rows: usize,
) -> Result<(), Error> {
    /// Truncates the columns when dropped, also when the row panics.
    struct Rollback<'a>(&'a mut [AnyColumn], usize);
    impl Drop for Rollback<'_> {
        fn drop(&mut self) {
            self.0.iter_mut().for_each(|c| c.truncate(self.1));
        }
    }
    let mut pos = 0;
    let cols = Rollback(cols, rows);
    row.serialize(RowSer {
        cols: &mut *cols.0,
        map,
        schema,
        scratch,
        pos: &mut pos,
    })
    .map_err(|e| e.into_error(pos, map, schema))?;
    std::mem::forget(cols);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codec::types::parse;
    use serde::Deserialize;

    struct Block {
        schema: Vec<ColumnHeader>,
        cols: Vec<AnyColumn>,
        map: Vec<usize>,
        scratch: Vec<u8>,
        rows: usize,
    }

    impl Block {
        fn new(cols: &[(&str, &str)]) -> Self {
            let schema: Vec<_> = cols
                .iter()
                .map(|&(name, ty)| ColumnHeader {
                    name: name.into(),
                    type_name: ty.into(),
                    ty: parse(ty).unwrap(),
                })
                .collect();
            Block {
                cols: schema
                    .iter()
                    .map(|h| AnyColumn::for_type(&h.ty).unwrap())
                    .collect(),
                map: (0..schema.len()).collect(),
                schema,
                scratch: Vec::new(),
                rows: 0,
            }
        }

        fn append<T: Serialize>(&mut self, row: &T) -> Result<(), Error> {
            append_row(
                row,
                &mut self.cols,
                &self.map,
                &self.schema,
                &mut self.scratch,
                self.rows,
            )?;
            self.rows += 1;
            Ok(())
        }

        /// Each column's encoding: equal only if their contents are.
        fn encoded(&self) -> Vec<Vec<u8>> {
            self.cols
                .iter()
                .map(|c| {
                    let mut w = Vec::new();
                    c.write_prefix(&mut w);
                    c.write(&mut w);
                    w
                })
                .collect()
        }
    }

    #[derive(Serialize)]
    struct Nested<'a, L> {
        n: Option<&'a str>,
        a: Vec<Option<u32>>,
        lc: Option<&'a str>,
        last: L,
    }

    const NESTED: [(&str, &str); 4] = [
        ("n", "Nullable(String)"),
        ("a", "Array(Nullable(UInt32))"),
        ("lc", "LowCardinality(Nullable(String))"),
        ("last", "UInt8"),
    ];

    fn nested(i: u32) -> Nested<'static, u8> {
        const S: [&str; 3] = ["x", "", "yz"];
        Nested {
            n: i.is_multiple_of(2).then_some(S[i as usize % 3]),
            a: (0..i % 4).map(|j| (j % 2 == 1).then_some(j)).collect(),
            lc: (!i.is_multiple_of(3)).then_some(S[i as usize % 3]),
            last: i as u8,
        }
    }

    fn lc_keys(c: &AnyColumn) -> &[u32] {
        match c {
            AnyColumn::LowCardinality(c) => c.keys(),
            _ => panic!("not LowCardinality"),
        }
    }

    /// A `serde_json::Number` with the feature `arbitrary_precision`.
    #[derive(Serialize)]
    #[serde(rename = "$serde_json::private::Number")]
    struct TextNumber {
        #[serde(rename = "$serde_json::private::Number")]
        text: &'static str,
    }

    #[test]
    fn a_json_number_with_its_text_is_a_number() {
        #[derive(Serialize)]
        struct In<T> {
            v: T,
        }
        #[derive(Serialize)]
        struct R<T> {
            j: In<Vec<T>>,
            k: In<T>,
            d: T,
        }
        fn row<T>(v: impl Fn() -> T) -> R<T> {
            R {
                j: In { v: vec![v(), v()] },
                k: In { v: v() },
                d: v(),
            }
        }
        fn check<T: Serialize>(text: &'static str, plain: impl Fn() -> T, own: &str) {
            let types = [
                ("j", "JSON"),
                ("k", "JSON(max_dynamic_paths=0)"),
                ("d", "Dynamic"),
            ];
            let (mut got, mut want) = (Block::new(&types), Block::new(&types));
            got.append(&row(|| TextNumber { text })).unwrap();
            want.append(&row(plain)).unwrap();
            assert_eq!(got.encoded(), want.encoded(), "{text}");
            let (mut got, mut want) = (Block::new(&[("v", own)]), Block::new(&[("v", own)]));
            got.append(&In {
                v: TextNumber { text },
            })
            .unwrap();
            want.append(&In {
                v: serde_json::from_str::<serde_json::Value>(text).unwrap(),
            })
            .unwrap();
            assert_eq!(got.encoded(), want.encoded(), "{text} in {own}");
        }
        check("7", || 7u64, "Int64");
        check("7", || 7u64, "Variant(Int64, UInt64)");
        check("7", || 7u64, "Variant(Int32, UInt64)");
        check("-7", || -7i64, "Variant(Int64, UInt64)");
        check("-7", || -7i64, "Int8");
        check("18446744073709551615", || u64::MAX, "UInt64");
        check("1.5", || 1.5f64, "Float64");
        check("-0", || -0.0f64, "Float64");
        check("1e30", || 1e30f64, "Float64");
    }

    /// Only the struct of `serde_json` is a number, not another with such a field,
    /// nor a `Map` row with such a key.
    #[test]
    fn a_struct_or_map_with_the_name_of_a_json_number_stays_one() {
        #[derive(Serialize)]
        struct Own {
            #[serde(rename = "$serde_json::private::Number")]
            text: &'static str,
        }
        #[derive(Serialize)]
        struct R {
            v: Own,
        }
        #[derive(Serialize)]
        struct M {
            v: std::collections::BTreeMap<&'static str, &'static str>,
        }
        let key = "$serde_json::private::Number";
        let want = Value::Object(vec![(key.into(), Value::String("7".into()))]);
        let mut b = Block::new(&[("v", "JSON")]);
        b.append(&R {
            v: Own { text: "7" },
        })
        .unwrap();
        assert_eq!(
            crate::row::fast::cell::<Value>(&b.cols[0], 0, "v").unwrap(),
            want
        );
        let mut b = Block::new(&[("v", "Map(String, String)")]);
        b.append(&M {
            v: [(key, "7")].into(),
        })
        .unwrap();
        assert_eq!(
            crate::row::fast::cell::<Value>(&b.cols[0], 0, "v").unwrap(),
            want
        );
    }

    /// `serde_json` reads some numbers as a map of their text with that feature.
    #[test]
    fn a_value_reads_a_json_number_with_its_text() {
        let read = |text: &str| {
            let json = serde_json::json!([{ "$serde_json::private::Number": text }]);
            serde_json::from_str::<Value>(&json.to_string())
        };
        for (text, want) in [
            ("1.50", Value::F64(1.5)),
            ("7", Value::U64(7)),
            ("-7", Value::I64(-7)),
            ("18446744073709551616", Value::I128(1 << 64)),
        ] {
            assert_eq!(read(text).unwrap(), Value::Array(vec![want]));
        }
        assert!(read("1e999").is_err());
    }

    #[test]
    fn a_json_number_that_no_type_holds_is_refused() {
        #[derive(Serialize)]
        #[serde(rename = "$serde_json::private::RawValue")]
        struct RawText {
            #[serde(rename = "$serde_json::private::RawValue")]
            text: &'static str,
        }
        #[derive(Serialize)]
        struct In<T> {
            v: T,
        }
        #[derive(Serialize)]
        struct R<T> {
            j: In<T>,
        }
        fn error<T: Serialize>(v: T) -> String {
            let mut b = Block::new(&[("j", "JSON")]);
            b.append(&R { j: In { v } }).unwrap_err().to_string()
        }
        for text in [
            "1267650600228229401496703205376",
            "1e999",
            "9".repeat(60).leak(),
        ] {
            let e = error(TextNumber { text });
            assert!(e.contains(text) && e.contains("out of"), "{e}");
        }
        let e = error(RawText { text: "1" });
        assert!(e.contains("RawValue"), "{e}");
        for ty in ["Tuple(String)", "String"] {
            let mut b = Block::new(&[("v", ty)]);
            let row = In {
                v: RawText { text: "1" },
            };
            let e = b.append(&row).unwrap_err().to_string();
            assert!(e.contains("RawValue"), "{ty}: {e}");
        }
    }

    /// A `LowCardinality(Nullable(String))` column's rows.
    fn lc_values(c: &AnyColumn) -> Vec<Option<Vec<u8>>> {
        let AnyColumn::LowCardinality(c) = c else {
            panic!("not LowCardinality")
        };
        let AnyColumn::Nullable(d) = c.dict() else {
            panic!("not Nullable")
        };
        let AnyColumn::Str(s) = d.inner() else {
            panic!("not String")
        };
        c.keys()
            .iter()
            .map(|&k| (!d.is_null(k as usize)).then(|| s.get(k as usize).to_vec()))
            .collect()
    }

    /// A row that fails in its last field, after every nested column took a
    /// value, leaves no row behind: the block encodes as if it was never
    /// written. (A value it added to the LowCardinality dictionary stays,
    /// unused, so that column's values are compared instead.)
    #[test]
    fn failed_row_rolls_back_nullable_array_and_lowcardinality() {
        let mut want = Block::new(&NESTED);
        let mut got = Block::new(&NESTED);
        for i in 0..20 {
            want.append(&nested(i)).unwrap();
            got.append(&nested(i)).unwrap();
            let bad = Nested {
                n: Some("new value"),
                a: vec![Some(1), None, Some(3)],
                lc: Some("another new value"),
                last: 256u32,
            };
            let e = got.append(&bad).unwrap_err();
            assert!(
                matches!(&e, Error::Schema { column, expected, got }
                    if column == "last" && expected == "UInt8" && got.contains("256")),
                "{e:?}"
            );
            assert!(got.cols.iter().all(|c| c.len() == got.rows));
        }
        let (w, g) = (want.encoded(), got.encoded());
        assert_eq!(w[0], g[0]);
        assert_eq!(w[1], g[1]);
        assert_eq!(lc_values(&want.cols[2]), lc_values(&got.cols[2]));
        assert_eq!(w[3], g[3]);
    }

    #[derive(Serialize, Clone)]
    struct Three<A, B, C> {
        a: A,
        b: B,
        c: C,
    }

    /// Appends `rows` to a block of `cols`, the `None`s failing, and checks
    /// that it encodes as a block of only the rows that succeeded.
    fn rolls_back<A: Serialize, B: Serialize, C: Serialize>(
        cols: &[(&str, &str)],
        rows: &[(Three<A, B, C>, bool)],
    ) {
        let mut want = Block::new(cols);
        let mut got = Block::new(cols);
        for (row, ok) in rows {
            if *ok {
                want.append(row).unwrap();
                got.append(row).unwrap();
            } else {
                got.append(row).unwrap_err();
                assert!(got.cols.iter().all(|c| c.len() == got.rows));
            }
        }
        assert_eq!(want.encoded(), got.encoded());
    }

    /// A `LowCardinality` of any type takes what the type itself takes, with
    /// one dictionary entry for equal values, and keeps none of a refused row.
    #[test]
    fn low_cardinality_of_every_type() {
        #[derive(Serialize)]
        struct Row<T> {
            v: T,
            last: u32,
        }
        fn check<T: Serialize>(ty: &str, vals: [T; 2], want: [Value; 2]) {
            for ty in [ty.to_string(), format!("Nullable({ty})")] {
                let lc = format!("LowCardinality({ty})");
                let mut b = Block::new(&[("v", &lc), ("last", "UInt8")]);
                for (i, last) in [(1, 256), (0, 1), (1, 256), (1, 1), (0, 1), (1, 1)] {
                    let r = b.append(&Row { v: &vals[i], last });
                    assert_eq!(r.is_ok(), last == 1, "{lc}: {r:?}");
                }
                let AnyColumn::LowCardinality(c) = &b.cols[0] else {
                    panic!("{lc}")
                };
                let null = u32::from(ty.starts_with("Nullable"));
                assert_eq!(c.keys(), [null, null + 1, null, null + 1], "{lc}");
                assert_eq!(c.dict().len(), 2 + null as usize, "{lc}");
                let cell = |i| crate::row::fast::cell::<Value>(&b.cols[0], i, "v").unwrap();
                assert_eq!([cell(0), cell(1)], want, "{lc}");
            }
        }
        check("Int64", [5i64, -6], [Value::I64(5), Value::I64(-6)]);
        check("Int64", [5u8, 6], [Value::I64(5), Value::I64(6)]);
        let max = u128::MAX;
        check("UInt128", [max, 1], [Value::U128(max), Value::U128(1)]);
        check("Float64", [1.5f64, 2.0], [Value::F64(1.5), Value::F64(2.0)]);
        check("Float32", [1.5f32, 2.0], [Value::F32(1.5), Value::F32(2.0)]);
        check(
            "Bool",
            [true, false],
            [Value::Bool(true), Value::Bool(false)],
        );
        check("Date", [3u16, 4], [Value::U16(3), Value::U16(4)]);
        let bytes = |v: &[u8]| Value::Bytes(v.to_vec());
        check("FixedString(2)", ["a", "bc"], [bytes(b"a\0"), bytes(b"bc")]);
        check(
            "FixedString(2)",
            [b"ab", b"bc"],
            [bytes(b"ab"), bytes(b"bc")],
        );

        let id = 0x0123_4567_89ab_cdef_0123_4567_89ab_cdefu128;
        let words = |id: u128| ((id >> 64) as u64, id as u64);
        let mut b = Block::new(&[("v", "LowCardinality(UUID)"), ("last", "UInt8")]);
        for v in [id, 1, id] {
            let (v, last) = (words(v), 0);
            b.append(&Row { v, last }).unwrap();
        }
        let AnyColumn::LowCardinality(c) = &b.cols[0] else {
            panic!()
        };
        let AnyColumn::Uuid(ids) = c.dict() else {
            panic!()
        };
        assert_eq!((c.keys(), ids.get(0)), (&[0, 1, 0][..], id.to_be_bytes()));

        let mut b = Block::new(&[("v", "LowCardinality(UInt8)"), ("last", "UInt8")]);
        let e = b.append(&Row { v: 256, last: 0 }).unwrap_err();
        assert!(e.to_string().contains("256 is out of range"), "{e}");
        assert!(b.append(&Row { v: "x", last: 0 }).is_err());

        // A sequence of bytes is no number, as in a plain column.
        for ty in [
            "Int256",
            "LowCardinality(Int256)",
            "LowCardinality(Nullable(UInt256))",
        ] {
            let mut b = Block::new(&[("v", ty), ("last", "UInt8")]);
            let v = [1u8; 32];
            assert!(b.append(&Row { v, last: 0 }).is_err(), "{ty}");
        }
    }

    /// A value that fails inside an array, after some of its elements were
    /// appended, leaves none of them: first row, middle row, and each field.
    #[test]
    fn failed_array_element_is_rolled_back() {
        let arr = [
            ("a", "Array(UInt8)"),
            ("b", "Array(UInt8)"),
            ("c", "Array(UInt8)"),
        ];
        let good = |i: u16| vec![i, i + 1];
        let bad = vec![7u16, 300];
        for field in 0..3 {
            let row = |i: u16, fail: bool| {
                let mut r = Three {
                    a: good(i),
                    b: good(i),
                    c: good(i),
                };
                if fail {
                    *[&mut r.a, &mut r.b, &mut r.c][field] = bad.clone();
                }
                (r, !fail)
            };
            rolls_back(
                &arr,
                &[row(0, true), row(1, false), row(2, true), row(3, false)],
            );
        }
        // Nested: the inner array, and a Nullable element.
        let nested = [
            ("a", "Array(Array(UInt8))"),
            ("b", "Array(Nullable(UInt8))"),
            ("c", "UInt8"),
        ];
        let row = |i: u16, a_fails: bool, b_fails: bool| {
            let last = |fails: bool| if fails { 300 } else { i };
            (
                Three {
                    a: vec![vec![i], vec![i, last(a_fails)]],
                    b: vec![Some(i), None, Some(last(b_fails))],
                    c: i,
                },
                !a_fails && !b_fails,
            )
        };
        rolls_back(
            &nested,
            &[
                row(0, true, false),
                row(1, false, false),
                row(2, false, true),
                row(3, false, false),
                row(4, true, false),
            ],
        );
    }

    /// A value that fails inside a `Map` entry or a `Tuple` element, after
    /// others were appended, leaves none of them.
    #[test]
    fn failed_map_and_tuple_values_are_rolled_back() {
        use std::collections::BTreeMap;
        let cols = [
            ("a", "Map(UInt8, UInt8)"),
            ("b", "Map(UInt8, Array(UInt8))"),
            ("c", "Tuple(UInt8, Map(UInt8, UInt8))"),
        ];
        let row = |i: u16, fail: Option<usize>| {
            let bad = |f: usize| if fail == Some(f) { 300 } else { i };
            (
                Three {
                    a: BTreeMap::from([(1u16, i), (2, bad(0))]),
                    b: vec![(1u8, vec![i]), (2, vec![i, bad(1)])],
                    c: (i, BTreeMap::from([(1u8, i), (2, bad(2))])),
                },
                fail.is_none(),
            )
        };
        rolls_back(
            &cols,
            &[
                row(0, Some(0)),
                row(1, None),
                row(2, Some(1)),
                row(3, None),
                row(4, Some(2)),
                row(5, None),
            ],
        );
    }

    #[test]
    fn tuple_and_pair_lengths_must_match() {
        #[derive(Serialize)]
        struct R<T> {
            t: T,
        }
        let mut b = Block::new(&[("t", "Tuple(UInt8, UInt8)")]);
        b.append(&R { t: (1u8, 2u8) }).unwrap();
        b.append(&R { t: [1u8, 2] }).unwrap();
        let e = b.append(&R { t: (1u8,) }).unwrap_err();
        assert_eq!(
            e.to_string(),
            "schema mismatch in column `t`: expected Tuple(UInt8, UInt8), got 1 elements, not 2 ((u8,))"
        );
        let e = b.append(&R { t: vec![1u8, 2, 3] }).unwrap_err();
        assert!(e.to_string().contains("more than 2 elements"), "{e}");
        assert_eq!(b.cols[0].len(), 2);
        let mut b = Block::new(&[("t", "Map(UInt8, UInt8)")]);
        b.append(&R {
            t: vec![(1u8, 2u8)],
        })
        .unwrap();
        assert!(
            b.append(&R {
                t: vec![(1u8, 2u8, 3u8)]
            })
            .is_err()
        );
        assert!(b.append(&R { t: vec![[1u8]] }).is_err());
        assert!(b.append(&R { t: vec![1u8] }).is_err());
        assert_eq!(b.cols[0].len(), 1);
    }

    #[test]
    fn nothing_bf16_and_wide_values_map_to_their_columns() {
        use crate::types::{Bf16, I256, U256};
        #[derive(Serialize)]
        struct R {
            n: (),
            nn: Option<()>,
            unit: (),
            b: f32,
            b64: f64,
            i: i64,
            u: u128,
            ib: I256,
        }
        let mut b = Block::new(&[
            ("n", "Nothing"),
            ("nn", "Nullable(Nothing)"),
            ("unit", "Nullable(Nothing)"),
            ("b", "BFloat16"),
            ("b64", "BFloat16"),
            ("i", "Int256"),
            ("u", "UInt256"),
            ("ib", "Int256"),
        ]);
        b.append(&R {
            n: (),
            nn: None,
            unit: (),
            b: 1.5,
            b64: -2.0,
            i: -3,
            u: u128::MAX,
            ib: I256::MAX,
        })
        .unwrap();
        assert!(b.cols.iter().all(|c| c.len() == 1));
        for c in &b.cols[1..3] {
            let AnyColumn::Nullable(c) = c else { panic!() };
            assert!(c.is_null(0));
        }
        let AnyColumn::Bf16(c) = &b.cols[3] else {
            panic!()
        };
        assert_eq!(c.values()[0], Bf16::from_f32(1.5));
        let AnyColumn::Bf16(c) = &b.cols[4] else {
            panic!()
        };
        assert_eq!(c.values()[0].to_f32(), -2.0);
        let AnyColumn::I256(c) = &b.cols[5] else {
            panic!()
        };
        assert_eq!(c.values()[0], I256::from(-3));
        let AnyColumn::U256(c) = &b.cols[6] else {
            panic!()
        };
        assert_eq!(c.values()[0], U256::from(u128::MAX));
        let AnyColumn::I256(c) = &b.cols[7] else {
            panic!()
        };
        assert_eq!(c.values()[0], I256::MAX);

        // Text and other byte lengths do not write a wide integer.
        #[derive(Serialize)]
        struct S<'a> {
            i: &'a str,
        }
        let mut b = Block::new(&[("i", "Int256")]);
        assert!(b.append(&S { i: "1" }).is_err());
        #[derive(Serialize)]
        struct N {
            u: i8,
        }
        let mut b = Block::new(&[("u", "UInt256")]);
        assert!(b.append(&N { u: -1 }).is_err());
        b.append(&N { u: 1 }).unwrap();
        // A NULL into a non-nullable `Nothing`, a value into `Nothing`.
        #[derive(Serialize)]
        struct V {
            n: Option<u8>,
        }
        let mut b = Block::new(&[("n", "Nothing")]);
        b.append(&V { n: None }).unwrap();
        assert!(b.append(&V { n: Some(1) }).is_err());
        assert_eq!(b.cols[0].len(), 1);
    }

    /// A row whose `Serialize` panics leaves nothing, as one that fails.
    #[test]
    fn a_row_that_panics_is_rolled_back() {
        use std::panic::{AssertUnwindSafe, catch_unwind};
        struct Panics;
        impl Serialize for Panics {
            fn serialize<S: serde::Serializer>(&self, _: S) -> Result<S::Ok, S::Error> {
                panic!("refused")
            }
        }
        #[derive(Serialize)]
        struct R<T> {
            s: &'static str,
            a: (u32, T),
        }
        let cols = [("s", "String"), ("a", "Array(UInt32)")];
        let (mut got, mut want) = (Block::new(&cols), Block::new(&cols));
        for b in [&mut got, &mut want] {
            b.append(&R { s: "x", a: (1, 2) }).unwrap();
        }
        let bad = R {
            s: "bad",
            a: (66, Panics),
        };
        assert!(catch_unwind(AssertUnwindSafe(|| got.append(&bad))).is_err());
        for b in [&mut got, &mut want] {
            b.append(&R { s: "y", a: (3, 4) }).unwrap();
        }
        assert_eq!(got.encoded(), want.encoded());
    }

    #[test]
    fn truncate_drops_nested_rows() {
        let mut got = Block::new(&NESTED);
        let mut want = Block::new(&NESTED);
        for i in 0..10 {
            got.append(&nested(i)).unwrap();
        }
        for c in &mut got.cols {
            c.truncate(4);
        }
        got.rows = 4;
        for i in 0..4 {
            want.append(&nested(i)).unwrap();
        }
        for i in 10..20 {
            got.append(&nested(i)).unwrap();
            want.append(&nested(i)).unwrap();
        }
        let (w, g) = (want.encoded(), got.encoded());
        assert_eq!(w[0], g[0]);
        assert_eq!(w[1], g[1]);
        assert_eq!(lc_keys(&want.cols[2]), lc_keys(&got.cols[2]));
        assert_eq!(w[3], g[3]);
    }

    #[test]
    fn uuid_takes_only_a_pair_of_u64() {
        #[derive(Serialize)]
        struct Pair {
            u: (u64, u64),
        }
        #[derive(Serialize)]
        struct Triple {
            u: (u64, u64, u64),
        }
        #[derive(Serialize)]
        struct Words {
            u: (u32, u32),
        }
        let mut b = Block::new(&[("u", "UUID")]);
        b.append(&Pair { u: (1, 2) }).unwrap();
        let AnyColumn::Uuid(c) = &b.cols[0] else {
            panic!("not a UUID column");
        };
        assert_eq!(c.get(0), [0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 2]);
        assert!(b.append(&Triple { u: (1, 2, 3) }).is_err());
        assert!(b.append(&Words { u: (1, 2) }).is_err());
        assert_eq!(b.cols[0].len(), 1);
    }

    #[test]
    fn type_errors_name_column_server_type_and_rust_type() {
        #[derive(Serialize)]
        struct R {
            s: f64,
        }
        let mut b = Block::new(&[("s", "String")]);
        let e = b.append(&R { s: 1.0 }).unwrap_err();
        assert_eq!(
            e.to_string(),
            "schema mismatch in column `s`: expected String, got f64"
        );
        #[derive(Serialize)]
        struct N {
            v: i64,
        }
        let mut b = Block::new(&[("v", "UInt32")]);
        let e = b.append(&N { v: -1 }).unwrap_err();
        assert!(e.to_string().contains("-1 is out of range (i64)"), "{e}");
        #[derive(Serialize)]
        struct O {
            v: Option<i64>,
        }
        let mut b = Block::new(&[("v", "Nullable(Int8)")]);
        b.append(&O { v: Some(-1) }).unwrap();
        let e = b.append(&O { v: Some(128) }).unwrap_err();
        assert!(e.to_string().contains("(core::option::Option<i64>)"), "{e}");
        assert_eq!(b.cols[0].len(), 1);
        // Only an `Option` writes a `Nullable` column.
        assert!(b.append(&N { v: 1 }).is_err());
    }

    #[test]
    fn values_map_to_their_columns() {
        #[derive(Serialize)]
        struct R<'a> {
            fixed: &'a str,
            bytes: Vec<u8>,
            id: uuid_crate::Uuid,
            lc: &'a str,
            b: bool,
            f: f32,
            big: u128,
        }
        let mut b = Block::new(&[
            ("fixed", "FixedString(4)"),
            ("bytes", "String"),
            ("id", "UUID"),
            ("lc", "LowCardinality(String)"),
            ("b", "Bool"),
            ("f", "Float64"),
            ("big", "UInt128"),
        ]);
        let id = uuid_crate::Uuid::from_u128(0x0102_0304_0506_0708_090a_0b0c_0d0e_0f10);
        for lc in ["a", "b", "a"] {
            b.append(&R {
                fixed: "ab",
                bytes: vec![0xFF, 0],
                id,
                lc,
                b: true,
                f: 0.5,
                big: u128::MAX,
            })
            .unwrap();
        }
        let AnyColumn::FixedStr(c) = &b.cols[0] else {
            panic!()
        };
        assert_eq!(c.get(0), b"ab\0\0");
        let AnyColumn::Str(c) = &b.cols[1] else {
            panic!()
        };
        assert_eq!(c.get(2), b"\xFF\0");
        let AnyColumn::Uuid(c) = &b.cols[2] else {
            panic!()
        };
        assert_eq!(c.get(0), *id.as_bytes());
        assert_eq!(lc_keys(&b.cols[3]), &[0, 1, 0]);
        let AnyColumn::Bool(c) = &b.cols[4] else {
            panic!()
        };
        assert_eq!(c.values(), &[1, 1, 1]);
        let AnyColumn::F64(c) = &b.cols[5] else {
            panic!()
        };
        assert_eq!(c.values()[0], 0.5);
        let AnyColumn::U128(c) = &b.cols[6] else {
            panic!()
        };
        assert_eq!(c.values()[0], u128::MAX);

        #[derive(Serialize)]
        struct Long<'a> {
            fixed: &'a str,
        }
        let mut b = Block::new(&[("fixed", "FixedString(2)")]);
        assert!(b.append(&Long { fixed: "abc" }).is_err());
        assert_eq!(b.cols[0].len(), 0);
    }

    #[test]
    fn field_count_must_match_the_columns() {
        #[derive(Serialize)]
        struct Two {
            a: u8,
            b: u8,
        }
        #[derive(Serialize)]
        struct SkipIf {
            a: u8,
            #[serde(skip_serializing_if = "Option::is_none")]
            b: Option<u8>,
        }
        let mut b = Block::new(&[("a", "UInt8")]);
        assert!(b.append(&Two { a: 1, b: 2 }).is_err());
        assert_eq!(b.cols[0].len(), 0);
        let mut b = Block::new(&[("a", "UInt8"), ("b", "Nullable(UInt8)")]);
        b.append(&SkipIf { a: 1, b: Some(2) }).unwrap();
        let e = b.append(&SkipIf { a: 1, b: None }).unwrap_err();
        assert!(e.to_string().contains("skipped"), "{e}");
        assert!(b.cols.iter().all(|c| c.len() == 1));
        let e = b.append(&5u8).unwrap_err();
        assert!(e.to_string().contains("a struct"), "{e}");
    }

    #[test]
    fn encoded_len_is_never_short() {
        use crate::codec::column::StrLayout;
        // Pushed strings are sized in the layout their columns were set to,
        // as an insert sets them to its connection's.
        for layout in [StrLayout::Inline, StrLayout::Sizes] {
            let mut b = Block::new(&NESTED);
            b.cols.iter_mut().for_each(|c| c.set_layout(layout));
            for i in 0..300 {
                b.append(&nested(i)).unwrap();
            }
            for c in &b.cols {
                let est = c.encoded_len();
                let mut enc = Vec::new();
                c.write_prefix(&mut enc);
                c.write_layout(&mut enc, layout);
                // Over only by a Nullable dictionary's per-entry null byte.
                assert!(est >= enc.len(), "{layout:?}: {est} < {}", enc.len());
                assert!(est <= enc.len() + 8, "{layout:?}: {est} vs {}", enc.len());
            }
        }
    }

    #[test]
    fn dynamic_types_are_inferred_as_json_input() {
        use Value as V;
        let ty = |v: V| infer(&v).map(|(t, _)| t).map_err(|e| e.to_string());
        assert_eq!(ty(V::U8(1)).unwrap(), "Int64");
        assert_eq!(ty(V::U64(u64::MAX)).unwrap(), "UInt64");
        assert_eq!(ty(V::F32(1.0)).unwrap(), "Float64");
        assert_eq!(ty(V::Bytes(vec![1])).unwrap(), "String");
        assert_eq!(ty(V::Array(vec![])).unwrap(), "Array(String)");
        let a = |v: Vec<V>| V::Array(v);
        assert_eq!(
            ty(a(vec![V::I8(-1), V::F64(0.5)])).unwrap(),
            "Array(Float64)"
        );
        assert_eq!(
            ty(a(vec![V::I8(1), V::U64(u64::MAX)])).unwrap(),
            "Array(UInt64)"
        );
        assert_eq!(
            ty(a(vec![a(vec![]), a(vec![V::I8(-1)])])).unwrap(),
            "Array(Array(Int64))"
        );
        assert_eq!(
            ty(a(vec![V::I8(-1), V::U64(u64::MAX), V::F64(0.5)])).unwrap(),
            "Array(Float64)"
        );
        for bad in [
            a(vec![V::I8(-1), V::U64(u64::MAX)]),
            a(vec![V::I8(1), V::String("x".into())]),
            a(vec![V::Null]),
            V::I128(i128::MAX),
            V::Object(vec![]),
        ] {
            assert!(ty(bad.clone()).is_err(), "{bad:?}");
        }
        let e = ty(V::U128(u128::MAX)).unwrap_err();
        assert!(e.contains(&u128::MAX.to_string()), "{e}");
        let (_, v) = infer(&a(vec![V::I8(1), V::F32(0.5)])).unwrap();
        assert_eq!(v, a(vec![V::F64(1.0), V::F64(0.5)]));
    }

    #[derive(Serialize)]
    struct J {
        j: Value,
    }

    fn obj(kv: Vec<(&str, Value)>) -> Value {
        Value::Object(kv.into_iter().map(|(k, v)| (k.into(), v)).collect())
    }

    /// Reads row `row` of the block's only column into `T`.
    fn read<T: for<'a> serde::Deserialize<'a>>(b: &Block, row: usize) -> crate::Result<T> {
        crate::row::fast::cell(&b.cols[0], row, "j")
    }

    #[test]
    fn json_rows_flatten_and_skip() {
        let mut b = Block::new(&[("j", "JSON(a.b UInt8, SKIP s)")]);
        let row = obj(vec![
            ("a", obj(vec![("b", Value::U8(1)), ("c", Value::Null)])),
            ("s", obj(vec![("t", Value::U8(2))])),
            ("st", Value::U8(3)),
        ]);
        b.append(&J { j: row }).unwrap();
        let got: serde_json::Value = read(&b, 0).unwrap();
        assert_eq!(got, serde_json::json!({"a": {"b": 1}, "st": 3}));

        // A value where a typed path goes on fails the row, and leaves
        // nothing behind.
        let e = b
            .append(&J {
                j: obj(vec![("a", Value::U8(1)), ("x", Value::U8(1))]),
            })
            .unwrap_err();
        assert!(e.to_string().contains("typed path continues"), "{e}");
        assert!(b.cols[0].consistent() && b.cols[0].len() == 1);
        let e = b.append(&J { j: Value::U8(1) }).unwrap_err();
        assert!(
            matches!(&e, Error::Schema { column, .. } if column == "j"),
            "{e:?}"
        );
    }

    /// A nested object goes whole to the typed path of its name, so one with a
    /// value of another typed path is refused.
    #[test]
    fn json_objects_at_a_typed_path() {
        let int = |n| Value::I64(n);
        let row = |o: Vec<(&str, Value)>| J {
            j: obj(vec![("p", obj(o))]),
        };
        for ty in ["JSON", "Map(String, Int64)"] {
            let mut b = Block::new(&[("j", &format!("JSON(p {ty})"))]);
            b.append(&row(vec![("a", int(7))])).unwrap();
            let got: serde_json::Value = read(&b, 0).unwrap();
            assert_eq!(got, serde_json::json!({"p": {"a": 7}}));

            // `p-a` and `p a` are before `p.a` in the order, `p0` after it.
            let ty =
                format!("JSON(p {ty}, `p a` Int64, `p-a` Int64, p.a Int64, p.b.c Int64, p0 Int64)");
            let mut b = Block::new(&[("j", &ty)]);
            b.append(&row(vec![("x", int(7)), ("b.x", int(8)), ("ab", int(9))]))
                .unwrap();
            for (o, path) in [
                (vec![("a", int(7))], "p.a"),
                (vec![("b", obj(vec![("c", int(7))]))], "p.b.c"),
                (vec![("b.c", int(7))], "p.b.c"),
                (vec![("b", int(7))], "p.b.c"),
                (vec![("a.x", int(7))], "p.a"),
                (vec![("b.c.x", int(7))], "p.b.c"),
                (vec![("b", obj(vec![("c.x", int(7))]))], "p.b.c"),
            ] {
                let e = b.append(&row(o)).unwrap_err().to_string();
                assert!(e.contains(&format!("path {path}, typed too")), "{e}");
                assert_eq!(b.cols[0].len(), 1);
            }
        }
    }

    /// So is a map whose key is the path as bytes.
    #[test]
    fn json_map_byte_keys_at_a_typed_path() {
        for key in ["String", "LowCardinality(String)"] {
            for (path, good, bad) in [
                ("a", &b"ab"[..], &b"a"[..]),
                ("a", b"a\xff", b"a.x"),
                ("a.b", b"\xff", b"a"),
            ] {
                let ty = format!("JSON(p Map({key}, Int64), p.{path} Int64)");
                let mut b = Block::new(&[("j", &ty)]);
                let row = |k: &[u8]| J {
                    j: obj(vec![(
                        "p",
                        Value::Map(vec![(Value::Bytes(k.to_vec()), Value::I64(7))]),
                    )]),
                };
                b.append(&row(good)).unwrap();
                let e = b.append(&row(bad)).expect_err(&ty).to_string();
                assert!(e.contains("typed too"), "{e}");
                assert_eq!(b.cols[0].len(), 1);
            }
        }
    }

    #[test]
    fn json_read_errors_name_the_path() {
        type M<T> = std::collections::BTreeMap<String, T>;
        for ty in ["JSON", "JSON(p JSON)", "JSON(p Map(String, Int64))"] {
            let mut b = Block::new(&[("j", ty)]);
            let p = obj(vec![("a", Value::I64(7))]);
            b.append(&J {
                j: obj(vec![("p", p)]),
            })
            .unwrap();
            let e = read::<M<M<String>>>(&b, 0).unwrap_err().to_string();
            assert!(e.contains("JSON path p"), "{ty}: {e}");
            assert_eq!(e.contains("JSON path p.a: "), !ty.contains("Map"), "{e}");
        }
    }

    /// Paths past `max_dynamic_paths` go to the shared data and read back,
    /// in a JSON and in an Array of JSON.
    #[test]
    fn json_rows_past_max_dynamic_paths() {
        #[derive(Serialize)]
        struct R {
            j: Value,
            a: Vec<Value>,
        }
        let mut b = Block::new(&[
            ("j", "JSON(max_dynamic_paths=1)"),
            ("a", "Array(JSON(max_dynamic_paths=0))"),
        ]);
        let row = obj(vec![
            (
                "a",
                obj(vec![("b", Value::U8(1)), ("c", Value::String("x".into()))]),
            ),
            ("d", Value::Array(vec![Value::I64(-1), Value::I64(2)])),
        ]);
        let other = obj(vec![("e", Value::Bool(true))]);
        b.append(&R {
            j: row.clone(),
            a: vec![row, other.clone()],
        })
        .unwrap();
        b.append(&R {
            j: other.clone(),
            a: vec![],
        })
        .unwrap();
        let AnyColumn::Json(j) = &b.cols[0] else {
            panic!()
        };
        assert_eq!(j.paths().count(), 1);
        assert_eq!(j.shared(0).count(), 2);
        let want = serde_json::json!({"a": {"b": 1, "c": "x"}, "d": [-1, 2]});
        fn cell<T: for<'a> serde::Deserialize<'a>>(b: &Block, c: usize, row: usize) -> T {
            crate::row::fast::cell(&b.cols[c], row, "j").unwrap()
        }
        let got: serde_json::Value = cell(&b, 0, 0);
        assert_eq!(got, want);
        let got: serde_json::Value = cell(&b, 0, 1);
        assert_eq!(got, serde_json::json!({"e": true}));
        let got: Vec<serde_json::Value> = cell(&b, 1, 0);
        assert_eq!(got, [want, serde_json::json!({"e": true})]);
    }

    #[test]
    fn json_reads_nest_paths() {
        let mut b = Block::new(&[("j", "JSON")]);
        let AnyColumn::Json(c) = &mut b.cols[0] else {
            panic!()
        };
        let int = |c: &mut AnyColumn| {
            let AnyColumn::I64(n) = c else { panic!() };
            n.push(1);
            Ok(())
        };
        // `a` and `a.b`: not one object.
        c.push_row(|r| {
            r.dynamic("a", "Int64", int)?;
            r.dynamic("a.b", "Int64", int)
        })
        .unwrap();
        // A path deeper than objects are read.
        let deep = vec!["x"; 129].join(".");
        c.push_row(|r| r.dynamic(&deep, "Int64", int)).unwrap();
        let ok = vec!["x"; 128].join(".");
        c.push_row(|r| r.dynamic(&ok, "Int64", int)).unwrap();
        let e = read::<Value>(&b, 0).unwrap_err();
        assert!(e.to_string().contains("`a`"), "{e}");
        let e = read::<Value>(&b, 1).unwrap_err();
        assert!(e.to_string().contains("129 segments"), "{e}");
        let mut v: Value = read(&b, 2).unwrap();
        for _ in 0..128 {
            let Value::Object(mut o) = v else { panic!() };
            assert_eq!(o.len(), 1);
            v = o.pop().unwrap().1;
        }
        assert_eq!(v, Value::I64(1));
    }

    #[derive(Serialize, Deserialize, Debug, PartialEq, Clone)]
    struct Ab {
        a: i64,
        b: i64,
    }
    const AB: Ab = Ab { a: 1, b: 2 };

    #[derive(Serialize)]
    struct F<T> {
        f: T,
    }

    /// One row of type `ty`, written from `v`.
    fn write<T: Serialize>(ty: &str, v: T) -> Result<Block, Error> {
        let mut b = Block::new(&[("f", ty)]);
        b.append(&F { f: v })?;
        assert!(b.cols[0].consistent() && b.cols[0].len() == 1);
        Ok(b)
    }

    fn get<T: serde::de::DeserializeOwned>(b: &Block) -> T {
        read(b, 0).unwrap()
    }

    /// Structs go to and come from a named Tuple's elements by name, in any
    /// order; Rust tuples, and an unnamed Tuple's elements, by position.
    #[test]
    fn structs_match_tuple_elements_by_name() {
        for (ty, tuple, ab) in [
            ("Tuple(a Int64, b Int64)", (1, 2), AB),
            ("Tuple(b Int64, a Int64)", (2, 1), AB),
            ("Tuple(Int64, Int64)", (1, 2), AB),
        ] {
            let b = write(ty, tuple).unwrap();
            assert_eq!(get::<Ab>(&b), ab, "{ty}");
            assert_eq!(get::<(i64, i64)>(&b), tuple, "{ty}");
            assert_eq!(get::<Vec<i64>>(&b), [tuple.0, tuple.1], "{ty}");
            let b = write(ty, &ab).unwrap();
            assert_eq!(get::<(i64, i64)>(&b), tuple, "{ty}");
        }
    }

    #[test]
    fn renamed_fields_match_tuple_elements_by_their_new_name() {
        #[derive(Serialize, Deserialize, Debug, PartialEq)]
        #[serde(rename_all = "camelCase")]
        struct R {
            #[serde(rename = "b")]
            a: i64,
            #[serde(rename = "a")]
            b: i64,
            first_name: String,
        }
        let r = || R {
            a: 1,
            b: 2,
            first_name: "n".into(),
        };
        let b = write("Tuple(firstName String, a Int64, b Int64)", r()).unwrap();
        assert_eq!(get::<(String, i64, i64)>(&b), ("n".into(), 2, 1));
        assert_eq!(get::<R>(&b), r());
    }

    #[test]
    fn structs_match_nested_tuples_by_name() {
        use std::collections::BTreeMap;
        type M<T> = BTreeMap<String, T>;
        const T: &str = "Tuple(b Int64, a Int64)";
        let m = M::from([("k".to_string(), AB)]);
        let both = vec![AB, Ab { a: 3, b: 4 }];

        let b = write(&format!("Array({T})"), &both).unwrap();
        assert_eq!(get::<Vec<(i64, i64)>>(&b), [(2, 1), (4, 3)]);
        assert_eq!(get::<Vec<Ab>>(&b), both);

        let b = write("Nested(b Int64, a Int64)", &both).unwrap();
        assert_eq!(get::<Vec<(i64, i64)>>(&b), [(2, 1), (4, 3)]);
        assert_eq!(get::<Vec<Ab>>(&b), both);

        let b = write(&format!("Map(String, {T})"), &m).unwrap();
        assert_eq!(get::<M<(i64, i64)>>(&b)["k"], (2, 1));
        assert_eq!(get::<M<Ab>>(&b), m);

        let b = write(&format!("Nullable({T})"), Some(AB)).unwrap();
        assert_eq!(get::<Option<(i64, i64)>>(&b), Some((2, 1)));
        assert_eq!(get::<Option<Ab>>(&b), Some(AB));
        let b = write(&format!("Nullable({T})"), None::<Ab>).unwrap();
        assert_eq!(get::<Option<Ab>>(&b), None);

        let b = write(&format!("Variant(String, {T})"), AB).unwrap();
        assert_eq!(get::<(i64, i64)>(&b), (2, 1));
        assert_eq!(get::<Ab>(&b), AB);

        // A struct in a struct, each in another order than its Tuple.
        #[derive(Serialize, Deserialize, Debug, PartialEq)]
        struct Outer {
            x: Ab,
            n: Option<String>,
        }
        let o = Outer {
            x: AB,
            n: Some("n".into()),
        };
        let ty = format!("Tuple(n LowCardinality(Nullable(String)), x {T})");
        let b = write(&ty, &o).unwrap();
        assert_eq!(
            get::<(Option<String>, (i64, i64))>(&b),
            (o.n.clone(), (2, 1))
        );
        assert_eq!(get::<Outer>(&b), o);

        for ty in [format!("JSON(p {T})"), format!("JSON(p Array({T}))")] {
            let array = ty.contains("Array");
            let b = if array {
                write(&ty, M::from([("p".to_string(), vec![AB])]))
            } else {
                write(&ty, M::from([("p".to_string(), AB)]))
            }
            .unwrap();
            if array {
                assert_eq!(get::<M<Vec<(i64, i64)>>>(&b)["p"], [(2, 1)]);
                assert_eq!(get::<M<Vec<Ab>>>(&b)["p"], [AB]);
            } else {
                assert_eq!(get::<M<(i64, i64)>>(&b)["p"], (2, 1));
                assert_eq!(get::<M<Ab>>(&b)["p"], AB);
            }
        }
    }

    /// A Dynamic's own types, and those of its shared data.
    #[test]
    fn structs_match_dynamic_tuples_by_name() {
        use std::collections::BTreeMap;
        type M<T> = BTreeMap<String, T>;
        let two = |c: &mut AnyColumn| {
            let AnyColumn::Tuple(t) = c else { panic!() };
            for (c, n) in t.columns_mut().iter_mut().zip([2, 1]) {
                let AnyColumn::I64(c) = c else { panic!() };
                c.push(n);
            }
            Ok(())
        };
        for max in ["max_types=8", "max_types=0"] {
            let mut b = Block::new(&[("f", &format!("Dynamic({max})"))]);
            let AnyColumn::Dynamic(c) = &mut b.cols[0] else {
                panic!()
            };
            c.push("Tuple(b Int64, a Int64)", two).unwrap();
            c.push("Array(Tuple(b Int64, a Int64))", |c| {
                let AnyColumn::Array(c) = c else { panic!() };
                two(c.inner_mut())?;
                c.end_row();
                Ok(())
            })
            .unwrap();
            c.push("Map(String, Tuple(b Int64, a Int64))", |c| {
                let AnyColumn::Map(c) = c else { panic!() };
                let AnyColumn::Str(k) = c.keys_mut() else {
                    panic!()
                };
                k.push_str("k");
                two(c.values_mut())?;
                c.push_row(1);
                Ok(())
            })
            .unwrap();
            assert_eq!(read::<Ab>(&b, 0).unwrap(), AB, "{max}");
            assert_eq!(read::<(i64, i64)>(&b, 0).unwrap(), (2, 1), "{max}");
            assert_eq!(
                read::<Value>(&b, 0).unwrap(),
                Value::Array(vec![Value::I64(2), Value::I64(1)])
            );
            assert_eq!(read::<Vec<Ab>>(&b, 1).unwrap(), [AB], "{max}");
            assert_eq!(read::<M<Ab>>(&b, 2).unwrap()["k"], AB, "{max}");
            assert_eq!(read::<Vec<(String, Ab)>>(&b, 2).unwrap()[0].1, AB, "{max}");
        }
    }

    /// Two structs with fields in another order, written to and read from
    /// one column in turn.
    #[test]
    fn tuple_order_is_each_structs_own() {
        #[derive(Serialize, Deserialize, Debug, PartialEq)]
        struct Ba {
            b: i64,
            a: i64,
        }
        let mut b = Block::new(&[("f", "Tuple(b Int64, a Int64)")]);
        for _ in 0..2 {
            b.append(&F { f: AB }).unwrap();
            b.append(&F {
                f: Ba { b: 2, a: 1 },
            })
            .unwrap();
        }
        for row in 0..4 {
            assert_eq!(read::<(i64, i64)>(&b, row).unwrap(), (2, 1));
            assert_eq!(read::<Ab>(&b, row).unwrap(), AB);
            assert_eq!(read::<Ba>(&b, row).unwrap(), Ba { b: 2, a: 1 });
        }
    }

    /// A Tuple with other names than the struct's is read by position, but
    /// not when that would give a field the value of another one.
    #[test]
    fn a_tuple_with_other_names_is_read_by_position() {
        #[derive(Deserialize, Debug, PartialEq)]
        struct Abc {
            a: i64,
            b: i64,
            c: i64,
        }
        for max in ["max_types=8", "max_types=0"] {
            for (names, ok) in [
                (["x", "y"], true),
                (["a", "x"], true),
                (["x", "b"], true),
                (["b", "x"], false),
                (["x", "a"], false),
            ] {
                let ty = format!("Tuple({} Int64, {} Int64)", names[0], names[1]);
                let mut dynamic = Block::new(&[("f", &format!("Dynamic({max})"))]);
                let AnyColumn::Dynamic(c) = &mut dynamic.cols[0] else {
                    panic!()
                };
                c.push(&ty, |c| {
                    let AnyColumn::Tuple(t) = c else { panic!() };
                    for (c, n) in t.columns_mut().iter_mut().zip([1, 2]) {
                        let AnyColumn::I64(c) = c else { panic!() };
                        c.push(n);
                    }
                    Ok(())
                })
                .unwrap();
                for b in [write(&ty, (1, 2)).unwrap(), dynamic] {
                    // Twice: the order is kept.
                    for _ in 0..2 {
                        let got = read::<Ab>(&b, 0);
                        if ok {
                            assert_eq!(got.unwrap(), AB, "{ty}");
                            continue;
                        }
                        let e = got.unwrap_err().to_string();
                        let field = if names[0] == "b" { "b" } else { "a" };
                        assert!(e.contains(&format!("field `{field}`")), "{e}");
                        assert!(e.contains("struct Ab"), "{e}");
                        if matches!(b.cols[0], AnyColumn::Tuple(_)) {
                            assert!(e.contains(&ty), "{e}");
                        }
                    }
                    assert_eq!(get::<(i64, i64)>(&b), (1, 2));
                    assert!(read::<Abc>(&b, 0).is_err());
                }
            }
        }
    }

    /// A struct goes only to a Tuple with its names, or with none; a refused
    /// one leaves every column as it was.
    #[test]
    fn a_struct_with_other_names_than_a_tuples_is_refused() {
        #[derive(Serialize)]
        struct R<T> {
            id: u8,
            s: String,
            f: T,
        }
        let by_position = "a Rust tuple goes in by position";
        for (ty, want) in [
            ("Tuple(b Int64, x Int64)", "missing: x; unknown: a"),
            ("Tuple(x Int64, y Int64)", "missing: x, y; unknown: a, b"),
            ("Tuple(b Int64)", "unknown: a"),
            ("Tuple(c Int64, b Int64, a Int64)", "missing: c"),
            ("Tuple(Int64)", "2 fields, not 1"),
            ("Tuple(Int64, Int64, Int64)", "2 fields, not 3"),
        ] {
            let columns = [
                ty.to_string(),
                format!("Array({ty})"),
                format!("Map(String, {ty})"),
                format!("Nullable({ty})"),
                format!("JSON(p {ty})"),
            ];
            for (i, column) in columns.iter().enumerate() {
                let key = |v: Value| obj(vec![("p", v)]);
                let ab = || obj(vec![("a", Value::I64(1)), ("b", Value::I64(2))]);
                let mut b = Block::new(&[("id", "UInt8"), ("s", "String"), ("f", column)]);
                let before = b.encoded();
                let (id, s) = (1, "s".to_string());
                let map = || std::collections::BTreeMap::from([("p".to_string(), AB)]);
                let e = match i {
                    0 => b.append(&R { id, s, f: AB }),
                    1 => b.append(&R {
                        id,
                        s,
                        f: vec![AB, AB],
                    }),
                    3 => b.append(&R { id, s, f: Some(AB) }),
                    _ => b.append(&R { id, s, f: map() }),
                }
                .unwrap_err()
                .to_string();
                assert!(e.contains(want), "{column}: {e}");
                assert!(e.contains(column.as_str()), "{column}: {e}");
                assert_eq!(e.contains(by_position), !want.contains("not"), "{e}");
                assert_eq!(b.encoded(), before, "{column}");
                assert!(b.cols.iter().all(|c| c.is_empty() && c.consistent()));
                // A `Value` goes the same way.
                let v = match i {
                    0 | 3 => ab(),
                    1 => Value::Array(vec![ab()]),
                    _ => key(ab()),
                };
                let id = 1;
                let e = b
                    .append(&R {
                        id,
                        s: "s".into(),
                        f: v,
                    })
                    .unwrap_err();
                assert!(e.to_string().contains(want), "{column}: {e}");
                assert_eq!(b.encoded(), before, "{column}");
            }
        }
        assert!(write("Variant(Tuple(b Int64, x Int64))", AB).is_err());
        assert!(write("Variant(Tuple(x Int64, y Int64))", AB).is_err());
    }

    /// What serde's attributes do to a struct in a Tuple.
    #[test]
    fn serde_attributes_of_a_struct_in_a_tuple() {
        const T: &str = "Tuple(b Int64, a Int64)";
        fn err<T>(r: Result<T, Error>) -> String {
            r.err().unwrap().to_string()
        }
        // A skipped field is no element, and reads as its default.
        #[derive(Serialize, Deserialize, Debug, PartialEq)]
        struct Skip {
            a: i64,
            #[serde(skip)]
            no: i64,
            b: i64,
        }
        let b = write(T, Skip { a: 1, no: 9, b: 2 }).unwrap();
        assert_eq!(get::<(i64, i64)>(&b), (2, 1));
        assert_eq!(get::<Skip>(&b), Skip { a: 1, no: 0, b: 2 });

        // One skipped for its value is missing.
        #[derive(Serialize)]
        struct SkipIf {
            a: i64,
            #[serde(skip_serializing_if = "Option::is_none")]
            b: Option<i64>,
        }
        let b = write(T, SkipIf { a: 1, b: Some(2) }).unwrap();
        assert_eq!(get::<(i64, i64)>(&b), (2, 1));
        let e = err(write(T, SkipIf { a: 1, b: None }));
        assert!(e.contains("missing: b"), "{e}");

        // A default does not stand for an element that is not there.
        #[derive(Deserialize, Debug)]
        #[allow(dead_code)]
        struct Default {
            a: i64,
            b: i64,
            #[serde(default)]
            c: i64,
        }
        let e = err(read::<Default>(&b, 0));
        assert!(
            e.contains("3 elements (a, b, c), got invalid length 2"),
            "{e}"
        );

        // Names of their own for each direction.
        #[derive(Serialize, Deserialize, Debug, PartialEq)]
        struct Split {
            #[serde(rename(serialize = "a", deserialize = "b"))]
            x: i64,
            #[serde(rename(serialize = "b", deserialize = "a"))]
            y: i64,
        }
        let b = write(T, Split { x: 1, y: 2 }).unwrap();
        assert_eq!(get::<(i64, i64)>(&b), (2, 1));
        assert_eq!(get::<Split>(&b), Split { x: 2, y: 1 });

        #[derive(Serialize, Deserialize, Debug)]
        #[allow(dead_code)]
        struct Flat {
            a: i64,
            #[serde(flatten)]
            rest: Rest,
        }
        #[derive(Serialize, Deserialize, Debug)]
        struct Rest {
            b: i64,
        }
        let e = err(write(
            T,
            Flat {
                a: 1,
                rest: Rest { b: 2 },
            },
        ));
        assert!(
            e.contains("a Tuple does not take a map or a struct with"),
            "{e}"
        );
        let e = err(read::<Flat>(&b, 0));
        assert!(e.contains("does not read"), "{e}");

        #[derive(Deserialize, Debug)]
        #[allow(dead_code)]
        struct Alias {
            a: i64,
            #[serde(alias = "bee")]
            b: i64,
        }
        // An alias is one name more to serde, which gives no way to tell it.
        let e = err(read::<Alias>(&b, 0));
        assert!(
            e.contains("3 elements (a, b, bee), got invalid length 2"),
            "{e}"
        );
    }

    /// serde reads the structs of these through its own copy of the value.
    #[test]
    fn structs_in_enums_and_flattened_match_tuples_by_name() {
        use std::collections::BTreeMap;
        type M<T> = BTreeMap<String, T>;
        #[derive(Serialize, Deserialize, Debug, PartialEq)]
        #[serde(untagged)]
        enum Untagged {
            New(Ab),
            Fields { a: i64, c: i64 },
        }
        #[derive(Serialize, Deserialize, Debug, PartialEq)]
        #[serde(tag = "t")]
        enum Tagged {
            New(Ab),
            Fields { a: i64, b: i64 },
        }
        #[derive(Deserialize, Debug, PartialEq)]
        #[serde(tag = "t", content = "c")]
        enum Adjacent {
            Fields { a: i64, b: i64 },
        }
        #[derive(Deserialize, Debug, PartialEq)]
        struct Flat<T> {
            #[serde(flatten)]
            rest: T,
        }
        #[derive(Deserialize, Debug, PartialEq)]
        struct P<T> {
            p: T,
        }
        const T: &str = "Tuple(b Int64, a Int64)";

        let b = write(T, Untagged::New(AB)).unwrap();
        assert_eq!(get::<(i64, i64)>(&b), (2, 1));
        assert_eq!(get::<Untagged>(&b), Untagged::New(AB));
        let fields = || Untagged::Fields { a: 1, c: 2 };
        let b = write("Tuple(c Int64, a Int64)", fields()).unwrap();
        assert_eq!(get::<Untagged>(&b), fields());
        let b = write(&format!("Array({T})"), vec![Untagged::New(AB)]).unwrap();
        assert_eq!(get::<Vec<Untagged>>(&b), [Untagged::New(AB)]);
        let b = write("Tuple(Int64, Int64)", Untagged::New(AB)).unwrap();
        assert_eq!(get::<Untagged>(&b), Untagged::New(AB));

        for ty in [
            "Tuple(t String, b Int64, a Int64)",
            "Tuple(b Int64, a Int64, t LowCardinality(String))",
            "Tuple(String, Int64, Int64)",
        ] {
            for v in [Tagged::New(AB), Tagged::Fields { a: 1, b: 2 }] {
                assert_eq!(get::<Tagged>(&write(ty, &v).unwrap()), v, "{ty}");
            }
        }
        let b = write(&format!("Tuple(c {T}, t String)"), ((2, 1), "Fields")).unwrap();
        assert_eq!(get::<Adjacent>(&b), Adjacent::Fields { a: 1, b: 2 });

        let b = write(&format!("JSON(p {T})"), M::from([("p".to_string(), AB)])).unwrap();
        assert_eq!(get::<Flat<P<Ab>>>(&b).rest.p, AB);

        // As a Dynamic, also in its shared data.
        for max in ["max_types=8", "max_types=0"] {
            let mut b = Block::new(&[("f", &format!("Dynamic({max})"))]);
            let AnyColumn::Dynamic(c) = &mut b.cols[0] else {
                panic!()
            };
            c.push(T, |c| {
                let AnyColumn::Tuple(t) = c else { panic!() };
                for (c, n) in t.columns_mut().iter_mut().zip([2, 1]) {
                    let AnyColumn::I64(c) = c else { panic!() };
                    c.push(n);
                }
                Ok(())
            })
            .unwrap();
            assert_eq!(get::<Untagged>(&b), Untagged::New(AB), "{max}");
        }
    }

    /// What reads a Tuple as a sequence does so with names too, but not from
    /// serde's copy of it, which is a map then.
    #[test]
    fn a_named_tuple_is_a_sequence_to_what_asks_for_one() {
        #[derive(Deserialize, Debug, PartialEq)]
        #[serde(untagged)]
        enum Untagged {
            T(i64, i64),
        }
        let named = write("Tuple(b Int64, a Int64)", (2, 1)).unwrap();
        let unnamed = write("Tuple(Int64, Int64)", (2, 1)).unwrap();
        for b in [&named, &unnamed] {
            assert_eq!(get::<(i64, i64)>(b), (2, 1));
            assert_eq!(get::<Vec<i64>>(b), [2, 1]);
            assert_eq!(
                get::<Value>(b),
                Value::Array(vec![Value::I64(2), Value::I64(1)])
            );
            let e = read::<std::collections::BTreeMap<String, i64>>(b, 0).unwrap_err();
            assert!(e.to_string().contains("a Tuple, which a map or"), "{e}");
        }
        assert_eq!(get::<Untagged>(&unnamed), Untagged::T(2, 1));
        assert!(read::<Untagged>(&named, 0).is_err());
    }

    /// A field left out for its value would shift the ones after it.
    #[test]
    fn a_skipped_field_of_a_tuple_without_names_is_refused() {
        #[derive(Serialize)]
        struct S {
            a: i64,
            #[serde(skip_serializing_if = "Option::is_none")]
            b: Option<i64>,
            c: i64,
        }
        #[derive(Serialize)]
        struct P<T> {
            p: T,
        }
        let s = |b| S { a: 1, b, c: 3 };
        for ty in ["Tuple(Int64, Int64)", "Tuple(Int64, Int64, Int64)"] {
            let e = write(ty, s(None)).err().unwrap().to_string();
            assert!(e.contains("field `b` skipped"), "{ty}: {e}");
            let variant = format!("Variant({ty})");
            let array = format!("Variant(Array({ty}))");
            let json = format!("JSON(p {ty})");
            assert!(write(&variant, s(None)).is_err(), "{variant}");
            assert!(write(&array, vec![s(None)]).is_err(), "{array}");
            assert!(write(&json, P { p: s(None) }).is_err(), "{json}");
            if ty.matches("Int64").count() == 3 {
                assert_eq!(
                    get::<(i64, i64, i64)>(&write(ty, s(Some(2))).unwrap()),
                    (1, 2, 3)
                );
                assert_eq!(
                    get::<(i64, i64, i64)>(&write(&variant, s(Some(2))).unwrap()),
                    (1, 2, 3)
                );
            }
        }
        // Where the fields go by name, one less is no matter.
        type M = std::collections::BTreeMap<String, i64>;
        let want = M::from([("a".into(), 1), ("c".into(), 3)]);
        for ty in ["Variant(Map(String, Int64))", "JSON"] {
            assert_eq!(get::<M>(&write(ty, s(None)).unwrap()), want, "{ty}");
        }
    }

    /// Of the members of a Variant that take a struct, the Tuple with its
    /// names is its own.
    #[test]
    fn a_struct_goes_to_the_variants_tuple_with_its_names() {
        let member = |b: &Block| {
            let AnyColumn::Variant(v) = &b.cols[0] else {
                panic!()
            };
            v.names()[v.discriminator(0).unwrap() as usize].clone()
        };
        const T: &str = "Tuple(b Int64, a Int64)";
        for other in [
            "Map(String, Int64)",
            "Map(String, Int32)",
            "Tuple(Int64, Int64)",
        ] {
            let b = write(&format!("Variant({other}, {T})"), AB).unwrap();
            assert_eq!((member(&b).as_str(), get::<Ab>(&b)), (T, AB), "{other}");
            let ty = format!("Variant(Array({other}), Array({T}))");
            let b = write(&ty, vec![AB]).unwrap();
            assert_eq!(member(&b), format!("Array({T})"), "{other}");
        }
        for other in ["Tuple(x Int64, y Int64)", "Tuple(b Int64)"] {
            let b = write(&format!("Variant(Map(String, Int64), {other})"), AB).unwrap();
            assert_eq!(member(&b), "Map(String, Int64)", "{other}");
        }
        // Also when every member only widens it, and whatever is in the struct.
        #[derive(Serialize)]
        struct Narrow {
            a: i32,
            b: i32,
        }
        let narrow = || Narrow { a: 1, b: 2 };
        let ty = format!("Variant(Map(String, Int64), {T})");
        let b = write(&ty, narrow()).unwrap();
        assert_eq!((member(&b).as_str(), get::<Ab>(&b)), (T, AB));
        let ty = format!("Variant({T}, Tuple(a Int64, b Int64))");
        let e = write(&ty, narrow()).err().unwrap().to_string();
        assert!(e.contains("all take"), "{e}");
        #[derive(Serialize)]
        struct Outer {
            a: Ab,
        }
        const O: &str = "Tuple(a Map(String, Int64))";
        let other = "Map(String, Map(String, Int64))";
        let b = write(&format!("Variant({other}, {O})"), Outer { a: AB }).unwrap();
        assert_eq!(member(&b), O);
        let ty = format!("Variant(Array({other}), Array({O}))");
        let b = write(&ty, vec![Outer { a: AB }]).unwrap();
        assert_eq!(member(&b), format!("Array({O})"));
        let ty = format!("Variant(Map(String, {other}), Map(String, {O}))");
        let v = std::collections::BTreeMap::from([("k", Outer { a: AB })]);
        assert_eq!(member(&write(&ty, v).unwrap()), format!("Map(String, {O})"));
        // Of two structs side by side, the more the better.
        let some = format!("Tuple(Map(String, Int64), {T})");
        let both = format!("Tuple({T}, {T})");
        let b = write(&format!("Variant({some}, {both})"), (AB, AB)).unwrap();
        assert_eq!(member(&b), both);
        // An integer still goes to the first member that holds it.
        let b = write("Variant(Int16, Int32)", 1i8).unwrap();
        assert_eq!(member(&b), "Int16");
        // Names for some of the elements only are none.
        for ty in ["Tuple(b Int64, Int64)", "Tuple(Int64, a Int64)"] {
            assert_eq!(get::<Ab>(&write(ty, AB).unwrap()), AB, "{ty}");
            let b = write(&format!("Variant({ty})"), AB).unwrap();
            assert_eq!(get::<Ab>(&b), AB, "{ty}");
        }
        // The struct inside is not what decides.
        let ty = format!("Variant({other}, Map(String, {T}))");
        let e = write(&ty, Outer { a: AB }).err().unwrap().to_string();
        assert!(e.contains("all take"), "{e}");
        let e = write(&format!("Variant({T}, Tuple(a Int64, b Int64))"), AB).err();
        assert!(e.unwrap().to_string().contains("all take"));
    }

    /// A `Value` read from a member of a Variant goes back into it, though a
    /// struct with the same fields goes to the Tuple.
    #[test]
    fn a_value_goes_back_into_the_variants_map() {
        fn same<T: Serialize>(ty: &str, v: T) {
            let mut b = Block::new(&[("f", ty)]);
            b.append(&F { f: v }).unwrap();
            let v: Value = get(&b);
            let mut back = Block::new(&[("f", ty)]);
            back.append(&F { f: &v }).unwrap();
            assert_eq!(back.encoded(), b.encoded(), "{ty} {v:?}");
        }
        type M<T> = std::collections::BTreeMap<String, T>;
        let m = || M::from([("a".to_string(), 1i64), ("b".into(), 2)]);
        let nested = || M::from([("a".to_string(), m())]);
        const MAP: &str = "Map(String, Int64)";
        for t in ["Tuple(a Int64, b Int64)", "Tuple(Int64, Int64)"] {
            let ty = format!("Variant({MAP}, {t})");
            same(&ty, m());
            same(&ty, (1i64, 2i64));
            same(&format!("Variant(Array({MAP}), Array({t}))"), vec![m()]);
            same(&format!("Array({ty})"), vec![m()]);
            same(&format!("Tuple(x {ty})"), (m(),));
            same(
                &format!("Variant(Map(String, {MAP}), Map(String, {t}))"),
                nested(),
            );
            same(
                &format!("Variant(Map(String, {MAP}), Tuple(a {t}))"),
                nested(),
            );
            same(&format!("JSON(a {ty})"), nested());
        }
        // A struct is still one after a JSON collected it.
        #[derive(Serialize)]
        struct P {
            p: Ab,
        }
        let ty = format!("JSON(p Variant({MAP}, Tuple(b Int64, a Int64)))");
        let b = write(&ty, P { p: AB }).unwrap();
        assert_eq!(get::<M<(i64, i64)>>(&b)["p"], (2, 1));
    }

    /// An empty Map reads as an empty object, whatever its keys are.
    #[test]
    fn an_empty_value_goes_back_into_a_map_of_any_keys() {
        for ty in [
            "Map(UInt8, Int64)",
            "Variant(Map(UInt8, Int64))",
            "Variant(Map(UInt8, Int64), String)",
            "Variant(Array(Map(UInt8, Int64)), String)",
        ] {
            let empty = || std::collections::BTreeMap::<u8, i64>::new();
            let b = if ty.contains("Array") {
                write(ty, vec![empty()])
            } else {
                write(ty, empty())
            }
            .unwrap();
            let back = write(ty, get::<Value>(&b)).unwrap();
            assert_eq!(back.encoded(), b.encoded(), "{ty}");
        }
        let ty = "Variant(Map(UInt8, Int64), Map(String, Int64))";
        let e = write(ty, obj(vec![])).err().unwrap().to_string();
        assert!(e.contains("all take"), "{e}");
        assert!(write("Variant(Map(UInt8, Int64))", AB).is_err());
        assert!(
            write(
                "Variant(Map(UInt8, Int64))",
                obj(vec![("1", Value::I64(1))])
            )
            .is_err()
        );
    }

    /// An object may be from a member that cannot take it back: that is no
    /// reason to put it in a Tuple, as a struct is.
    #[test]
    fn a_value_from_a_json_does_not_go_to_a_tuple() {
        let ab = || obj(vec![("a", Value::I64(1)), ("b", Value::I64(2))]);
        for t in ["Tuple(b Int64, a Int64)", "Tuple(Int64, Int64)"] {
            let ty = format!("Variant(JSON, {t})");
            assert!(write(&ty, ab()).is_err(), "{ty}");
            assert_eq!(get::<Ab>(&write(&ty, AB).unwrap()), AB, "{ty}");
            for other in ["JSON", "Dynamic", "Variant(JSON, String)"] {
                let ty = format!("Variant(Array({other}), Array({t}))");
                assert!(write(&ty, vec![ab()]).is_err(), "{ty}");
                assert_eq!(get::<Vec<Ab>>(&write(&ty, vec![AB]).unwrap()), [AB], "{ty}");
            }
            let ty = format!("Variant(String, {t})");
            assert_eq!(get::<Ab>(&write(&ty, ab()).unwrap()), AB, "{ty}");
        }
        let b = write("Variant(JSON, Map(String, Int64))", ab()).unwrap();
        assert_eq!(get::<Value>(&b), ab());
    }

    /// A `Value` read from a Map goes back into it or is refused, also when
    /// its items read as another type than they are written as.
    #[test]
    fn a_value_from_a_map_of_any_type_does_not_go_to_a_tuple() {
        let items = [
            "Int64",
            "UInt16",
            "Int32",
            "Int8",
            "Date",
            "Date32",
            "DateTime",
            "DateTime64(3)",
            "Decimal(9, 2)",
            "Enum8('x' = 1)",
            "Enum16('x' = 1)",
            "IPv4",
            "Time",
            "Bool",
            "String",
            "BFloat16",
            "Float32",
            "Nullable(Date)",
            "Array(Date)",
            "Array(Int64)",
        ];
        let elements = [
            "Int64",
            "UInt16",
            "UInt32",
            "Int32",
            "Int8",
            "Bool",
            "String",
            "Float32",
            "Nullable(Int64)",
            "Array(UInt16)",
            "Array(Int64)",
        ];
        for (item, element) in items.iter().flat_map(|i| elements.map(|e| (i, e))) {
            let map = format!("Map(String, {item})");
            for tuple in [
                format!("Tuple(a {element}, b {element})"),
                format!("Tuple({element}, {element})"),
            ] {
                for wrap in [
                    "@",
                    "Array(@)",
                    "Map(String, @)",
                    "SimpleAggregateFunction(any, @)",
                ] {
                    let of = |t: &str| wrap.replace('@', t);
                    let ty = format!("Variant({}, {})", of(&map), of(&tuple));
                    let mut b = Block::new(&[("f", &ty)]);
                    let AnyColumn::Variant(v) = &mut b.cols[0] else {
                        panic!()
                    };
                    fn fill(c: &mut AnyColumn) {
                        match c {
                            AnyColumn::Array(c) => {
                                fill(c.inner_mut());
                                c.end_row();
                            }
                            AnyColumn::Map(c) => {
                                let nested = matches!(c.values(), AnyColumn::Map(_));
                                let keys: &[&str] = if nested { &["k"] } else { &["a", "b"] };
                                for k in keys {
                                    let AnyColumn::Str(c) = c.keys_mut() else {
                                        panic!()
                                    };
                                    c.push_str(k);
                                }
                                if nested {
                                    fill(c.values_mut());
                                } else {
                                    c.values_mut().push_zero();
                                    c.values_mut().push_zero();
                                }
                                c.push_row(keys.len());
                            }
                            c => panic!("{}", c.type_name()),
                        }
                    }
                    let d = v.position(&of(&map)).unwrap();
                    v.push_at(d, |c| {
                        fill(c);
                        Ok(())
                    })
                    .unwrap();
                    let value: Value = get(&b);
                    if let Ok(back) = write(&ty, &value) {
                        assert_eq!(back.encoded(), b.encoded(), "{ty} {value:?}");
                    }
                }
            }
        }
    }

    /// What a Tuple has inside is no reason to keep an object from it: only
    /// another member can be where the object is from.
    #[test]
    fn a_value_goes_to_a_tuple_that_has_a_map_inside() {
        let maps = || obj(vec![("a", obj(vec![("k", Value::I64(1))]))]);
        let list = || Value::Array(vec![maps()]);
        let of = |v| obj(vec![("k", v)]);
        const T: &str = "Tuple(a Map(String, Int64))";
        for (ty, v) in [
            (T.to_string(), maps()),
            (format!("Array({T})"), list()),
            (format!("Map(String, {T})"), of(maps())),
            (format!("Tuple(k {T})"), of(maps())),
        ] {
            let plain = write(&ty, &v).unwrap();
            for other in ["", ", String", ", Array(Int64)"] {
                let b = write(&format!("Variant({ty}{other})"), &v).unwrap();
                assert_eq!(get::<Value>(&b), get::<Value>(&plain), "{ty}{other}");
            }
            for other in ["Map(String, Date)", "Array(Map(String, Date))", "JSON"] {
                assert!(
                    write(&format!("Variant({ty}, {other})"), &v).is_err(),
                    "{ty} {other}"
                );
            }
        }
        // What is inside may hold the value itself, but is not matched to it.
        for inner in ["JSON", "Dynamic", "Variant(Map(String, Int64), String)"] {
            let ty = format!("Variant(Tuple(a {inner}))");
            assert!(write(&ty, maps()).is_err(), "{ty}");
        }
    }

    /// The names that mark an object are a caller's own in a `Value`.
    #[test]
    fn a_value_with_the_name_of_a_mark_is_kept() {
        const MAP: &str = "Map(String, Nullable(Int64))";
        let names = [OBJECT_NAME, STRUCT_NAME, PARTIAL_NAME];
        for last in names {
            for x in [Value::Null, Value::I64(2)] {
                let mut o = vec![("a", Value::I64(1))];
                o.extend(
                    names
                        .iter()
                        .filter(|n| **n != last)
                        .map(|n| (*n, Value::Null)),
                );
                o.push((last, x));
                let v = obj(o);
                for (ty, v) in [
                    (MAP.to_string(), v.clone()),
                    (format!("Variant({MAP}, Tuple(a Int64))"), v.clone()),
                    (
                        format!("Variant(Array({MAP}))"),
                        Value::Array(vec![v.clone()]),
                    ),
                    (format!("Map(String, {MAP})"), obj(vec![(last, v.clone())])),
                    (format!("JSON(p {MAP})"), obj(vec![("p", v.clone())])),
                    (
                        format!("JSON(p Variant({MAP}))"),
                        obj(vec![("p", v.clone())]),
                    ),
                ] {
                    assert_eq!(get::<Value>(&write(&ty, &v).unwrap()), v, "{ty}");
                }
            }
        }
    }

    #[test]
    fn a_variant_member_is_chosen_by_all_of_a_struct() {
        let member = |ty: &str, b: Result<Block, Error>| {
            let b = b.unwrap_or_else(|e| panic!("{ty}: {e}"));
            let AnyColumn::Variant(v) = &b.cols[0] else {
                panic!()
            };
            v.names()[v.discriminator(0).unwrap() as usize].clone()
        };
        const T: &str = "Tuple(b Int64, a Int64)";
        // A struct that is a key.
        struct Key;
        impl Serialize for Key {
            fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
                s.collect_map([(AB, 1u8)])
            }
        }
        let ty = format!("Variant(Map(Tuple(Int64, Int64), UInt8), Map({T}, UInt8))");
        assert_eq!(member(&ty, write(&ty, Key)), format!("Map({T}, UInt8)"));

        // One without fields is no Tuple of another length.
        #[derive(Serialize)]
        struct Empty {}
        for tuple in ["Tuple(Int64)", "Tuple(Int64, Int64)"] {
            let ty = &format!("Variant(Map(String, Int64), {tuple})");
            assert_eq!(member(ty, write(ty, obj(vec![]))), "Map(String, Int64)");
            assert_eq!(member(ty, write(ty, Empty {})), "Map(String, Int64)");
        }
        assert!(write("Variant(Tuple(Int64))", Empty {}).is_err());

        // By name, though only another member has its exact types.
        #[derive(Serialize, Clone, Copy)]
        struct Narrow {
            a: i32,
            b: i32,
        }
        let n = Narrow { a: 1, b: 2 };
        for other in ["Map(String, Int32)", "Tuple(Int32, Int32)"] {
            let ty = format!("Variant({other}, {T})");
            let b = write(&ty, n).unwrap();
            assert_eq!(get::<(i64, i64)>(&b), (2, 1), "{ty}");
            assert_eq!(member(&ty, Ok(b)), T);
            let ty = format!("Variant(Array({other}), Array({T}))");
            assert_eq!(member(&ty, write(&ty, vec![n])), format!("Array({T})"));
        }
        // Of two by name, the one with its exact types.
        let exact = "Tuple(a Int32, b Int32)";
        let ty = format!("Variant({T}, {exact})");
        assert_eq!(member(&ty, write(&ty, n)), exact);
        // A `Value` goes by its types first.
        let v = obj(vec![("a", Value::I32(1)), ("b", Value::I32(2))]);
        let ty = format!("Variant(Map(String, Int32), {T})");
        assert_eq!(member(&ty, write(&ty, &v)), "Map(String, Int32)");
        let ty = format!("Variant({exact}, {T})");
        assert_eq!(member(&ty, write(&ty, &v)), exact);
    }

    /// A skipped field that is no element of the Tuple does not matter to it.
    #[test]
    fn a_struct_with_a_skipped_extra_field_goes_to_its_tuple() {
        #[derive(Serialize)]
        struct S {
            a: i64,
            b: i64,
            #[serde(skip_serializing_if = "Option::is_none")]
            c: Option<i64>,
        }
        #[derive(Serialize)]
        struct P {
            p: S,
        }
        type M<T> = std::collections::BTreeMap<String, T>;
        const T: &str = "Tuple(b Int64, a Int64)";
        let s = |c| S { a: 1, b: 2, c };
        assert_eq!(get::<(i64, i64)>(&write(T, s(None)).unwrap()), (2, 1));
        for ty in [
            format!("Variant({T})"),
            format!("Variant(Map(String, Int64), {T})"),
        ] {
            let b = write(&ty, s(None)).unwrap();
            assert_eq!(get::<(i64, i64)>(&b), (2, 1), "{ty}");
        }
        for ty in [format!("JSON(p {T})"), format!("JSON(p Variant({T}))")] {
            let b = write(&ty, P { p: s(None) }).unwrap();
            assert_eq!(get::<M<(i64, i64)>>(&b)["p"], (2, 1), "{ty}");
            assert!(write(&ty, P { p: s(Some(3)) }).is_err(), "{ty}");
        }
        // Nor does it to another typed path.
        let ty = format!("JSON(p {T}, p.c Int64)");
        write(&ty, P { p: s(None) }).unwrap();
        let e = write(&ty, P { p: s(Some(3)) }).err().unwrap().to_string();
        assert!(e.contains("path p.c, typed too"), "{e}");
        // By position it does, also where a JSON collected it.
        let ty = "JSON(p Variant(Tuple(Int64, Int64)))";
        assert!(write(ty, P { p: s(None) }).is_err());
        let e = write("JSON(p Tuple(Int64, Int64))", P { p: s(None) });
        let e = e.err().unwrap().to_string();
        assert!(e.contains("skipped"), "{e}");
    }

    /// What the docs say of a Tuple with names in an untagged enum.
    #[test]
    fn untagged_variants_with_fewer_or_more_fields_than_the_tuple() {
        #[derive(Deserialize, Debug, PartialEq)]
        struct A1 {
            a: i64,
        }
        #[derive(Deserialize, Debug, PartialEq)]
        #[serde(deny_unknown_fields)]
        struct Strict {
            a: i64,
        }
        #[derive(Deserialize, Debug, PartialEq)]
        struct Opt {
            a: i64,
            c: Option<i64>,
        }
        #[derive(Deserialize, Debug, PartialEq)]
        #[serde(untagged)]
        enum SmallFirst {
            Small(A1),
            Big(Ab),
        }
        #[derive(Deserialize, Debug, PartialEq)]
        #[serde(untagged)]
        enum StrictFirst {
            Small(Strict),
            Big(Ab),
        }
        #[derive(Deserialize, Debug, PartialEq)]
        #[serde(untagged)]
        enum BigFirst {
            Big(Ab),
            Small(A1),
        }
        #[derive(Deserialize, Debug, PartialEq)]
        #[serde(untagged)]
        enum Missing {
            Opt(Opt),
        }
        #[derive(Deserialize, Debug, PartialEq)]
        #[serde(untagged)]
        enum Any {
            V(Value),
        }
        let two = write("Tuple(b Int64, a Int64)", (2, 1)).unwrap();
        let one = write("Tuple(a Int64)", (1,)).unwrap();
        assert_eq!(get::<SmallFirst>(&two), SmallFirst::Small(A1 { a: 1 }));
        assert_eq!(get::<StrictFirst>(&two), StrictFirst::Big(AB));
        assert_eq!(
            get::<StrictFirst>(&one),
            StrictFirst::Small(Strict { a: 1 })
        );
        assert_eq!(get::<BigFirst>(&two), BigFirst::Big(AB));
        assert_eq!(get::<BigFirst>(&one), BigFirst::Small(A1 { a: 1 }));
        assert_eq!(get::<Missing>(&one), Missing::Opt(Opt { a: 1, c: None }));
        let object = obj(vec![("b", Value::I64(2)), ("a", Value::I64(1))]);
        assert_eq!(get::<Any>(&two), Any::V(object.clone()));
        #[derive(Deserialize)]
        struct Flat {
            #[serde(flatten)]
            rest: Inner,
        }
        #[derive(Deserialize)]
        struct Inner {
            p: Value,
        }
        let v = std::collections::BTreeMap::from([("p", (2, 1))]);
        let b = write("JSON(p Tuple(b Int64, a Int64))", v).unwrap();
        assert_eq!(get::<Flat>(&b).rest.p, object);
    }

    /// Zeros and empty values are values: only a NULL, and an empty object,
    /// which has no path, are left out.
    #[test]
    fn json_rows_keep_zeros_and_empty_values() {
        #[derive(Serialize)]
        struct Z {
            i: i64,
            f: f64,
            b: bool,
            s: String,
            l: Vec<i64>,
            m: std::collections::BTreeMap<String, i64>,
            n: Option<i64>,
            z: Option<i64>,
        }
        let z = Z {
            i: 0,
            f: 0.0,
            b: false,
            s: String::new(),
            l: vec![],
            m: Default::default(),
            n: None,
            z: Some(0),
        };
        assert_eq!(
            get::<serde_json::Value>(&write("JSON", z).unwrap()),
            serde_json::json!({"i": 0, "f": 0.0, "b": false, "s": "", "l": [], "z": 0})
        );
    }

    /// A `Value` object is a plain map to other formats, also flattened.
    #[test]
    fn value_objects_are_maps_elsewhere() {
        #[derive(Serialize)]
        struct R {
            #[serde(flatten)]
            v: Value,
        }
        let v = obj(vec![("a", obj(vec![("b", Value::I64(1))]))]);
        let want = serde_json::json!({"a": {"b": 1}});
        assert_eq!(serde_json::to_value(&v).unwrap(), want);
        assert_eq!(serde_json::to_value(R { v }).unwrap(), want);
    }

    /// A newtype struct is written and read as the value in it, wherever it is.
    #[test]
    fn newtype_structs_are_the_value_in_them() {
        use std::collections::BTreeMap;
        use std::fmt::Debug;
        #[derive(Serialize, Deserialize, Debug, PartialEq, Eq, PartialOrd, Ord, Clone)]
        struct W<T>(T);
        #[derive(Serialize)]
        struct F<T> {
            f: T,
        }
        #[derive(Serialize, Deserialize, Debug, PartialEq, Clone)]
        struct Ab {
            a: i64,
            b: String,
        }
        fn go<T, P>(ty: &str, wrapped: T, plain: P) -> Vec<String>
        where
            T: Serialize + for<'a> Deserialize<'a> + Debug + PartialEq,
            P: Serialize + for<'a> Deserialize<'a> + Debug + PartialEq,
        {
            let mut b = Block::new(&[("f", ty)]);
            let mut p = Block::new(&[("f", ty)]);
            p.append(&F { f: &plain }).unwrap();
            let mut bad = Vec::new();
            match b.append(&F { f: &wrapped }) {
                Ok(()) if b.encoded() == p.encoded() => {}
                r => bad.push(format!("write {ty} {wrapped:?}: {r:?}")),
            }
            match read::<T>(&p, 0) {
                Ok(v) if v == wrapped => {}
                r => bad.push(format!(
                    "read {ty} {wrapped:?}: {:?}",
                    r.map_err(|e| e.to_string())
                )),
            }
            bad
        }
        let s = || "s".to_string();
        let map = || BTreeMap::from([(s(), 1i64)]);
        let mut bad = Vec::new();
        for (int, text, array, m) in [
            ("Int64", "String", "Array(Int64)", "Map(String, Int64)"),
            ("Dynamic", "Dynamic", "Dynamic", "JSON"),
            (
                "Dynamic(max_types=0)",
                "Dynamic(max_types=0)",
                "Dynamic(max_types=0)",
                "JSON(max_dynamic_paths=0)",
            ),
            (
                "Variant(Int64, String)",
                "Variant(Int64, String)",
                "Variant(Array(Int64), String)",
                "Variant(Int64, Map(String, Int64))",
            ),
        ] {
            bad.extend(go(int, W(1i64), 1i64));
            bad.extend(go(int, W(W(1i64)), 1i64));
            bad.extend(go(text, W(s()), s()));
            bad.extend(go(array, W(vec![1i64, 2]), vec![1i64, 2]));
            bad.extend(go(array, vec![W(1i64), W(2)], vec![1i64, 2]));
            bad.extend(go(m, W(map()), map()));
            bad.extend(go(m, BTreeMap::from([(W(s()), W(1i64))]), map()));
            if int != "Int64" {
                bad.extend(go(int, W(None::<i64>), None::<i64>));
                bad.extend(go(int, W(Some(1i64)), Some(1i64)));
            }
        }
        for ty in ["Nullable(Int64)", "Nullable(Int32)"] {
            bad.extend(go(ty, W(None::<i32>), None::<i32>));
            bad.extend(go(ty, W(Some(1i32)), Some(1i32)));
            bad.extend(go(ty, Some(W(1i32)), Some(1i32)));
            bad.extend(go(ty, None::<W<i32>>, None::<i32>));
        }
        let lc = "LowCardinality(Nullable(String))";
        bad.extend(go(lc, W(Some(s())), Some(s())));
        bad.extend(go(lc, Some(W(s())), Some(s())));
        bad.extend(go(lc, W(None::<String>), None::<String>));
        bad.extend(go("Bool", W(true), true));
        bad.extend(go("Tuple(Int64, String)", W((1i64, s())), (1i64, s())));
        bad.extend(go("Tuple(Int64, String)", (W(1i64), W(s())), (1i64, s())));
        bad.extend(go(
            "Array(Array(Int64))",
            W(vec![W(vec![1i64])]),
            vec![vec![1i64]],
        ));
        bad.extend(go(
            "Array(Nullable(Int64))",
            vec![W(Some(1i64)), W(None)],
            vec![Some(1i64), None],
        ));
        bad.extend(go(
            "Map(String, Array(Int64))",
            BTreeMap::from([(W(s()), W(vec![1i64]))]),
            BTreeMap::from([(s(), vec![1i64])]),
        ));
        bad.extend(go(
            "Map(String, Int64)",
            W(vec![W((s(), 1i64))]),
            vec![(s(), 1i64)],
        ));
        bad.extend(go("String", W(vec![1u8, 2]), vec![1u8, 2]));
        bad.extend(go("String", vec![W(1u8), W(2)], vec![1u8, 2]));
        bad.extend(go("FixedString(2)", W([1u8, 2]), [1u8, 2]));
        bad.extend(go("FixedString(2)", [W(1u8), W(2)], [1u8, 2]));
        bad.extend(go("Int256", W(1i64), 1i64));
        bad.extend(go("UUID", W((W(1u64), W(2u64))), (1u64, 2u64)));
        let ab = || Ab { a: 1, b: s() };
        fn nested<T>(v: T) -> BTreeMap<String, T> {
            BTreeMap::from([("s".to_string(), v)])
        }
        bad.extend(go("JSON", W(ab()), ab()));
        bad.extend(go("JSON", nested(W(ab())), nested(ab())));
        bad.extend(go(
            "JSON(max_dynamic_paths=0)",
            nested(W(ab())),
            nested(ab()),
        ));
        bad.extend(go("JSON(s JSON)", nested(W(ab())), nested(ab())));
        const T: &str = "Tuple(b String, a Int64)";
        bad.extend(go(T, W(ab()), ab()));
        bad.extend(go(T, W(W(ab())), ab()));
        bad.extend(go(&format!("Nullable({T})"), Some(W(ab())), Some(ab())));
        bad.extend(go(&format!("Nullable({T})"), W(Some(ab())), Some(ab())));
        bad.extend(go(&format!("Array({T})"), vec![W(ab())], vec![ab()]));
        bad.extend(go(
            &format!("Map(String, {T})"),
            nested(W(ab())),
            nested(ab()),
        ));
        bad.extend(go(&format!("Variant({T}, String)"), W(ab()), ab()));
        bad.extend(go(&format!("JSON(s {T})"), nested(W(ab())), nested(ab())));
        bad.extend(go(
            &format!("Tuple(s String, x {T})"),
            (s(), W(ab())),
            (s(), ab()),
        ));
        #[derive(Serialize, Deserialize, Debug, PartialEq)]
        #[serde(untagged)]
        enum U<T> {
            S(T),
        }
        bad.extend(go(T, U::S(W(ab())), U::S(ab())));
        assert!(bad.is_empty(), "\n{}", bad.join("\n"));
    }

    #[test]
    fn a_newtype_of_a_number_does_not_read_a_tuple_or_array() {
        #[derive(Deserialize, Debug)]
        #[allow(dead_code)]
        struct W(i64);
        for ty in ["Tuple(b Int64, a Int64)", "Tuple(Int64, Int64)"] {
            assert!(read::<W>(&write(ty, (2, 1)).unwrap(), 0).is_err(), "{ty}");
        }
        let b = write("Array(Int64)", vec![2, 1]).unwrap();
        assert!(read::<W>(&b, 0).is_err());
    }

    /// Also from the shared data, where a `Value` still reads a Tuple with
    /// names as an array.
    #[test]
    fn newtype_structs_and_values_read_shared_tuples() {
        #[derive(Deserialize, Debug, PartialEq)]
        struct W<T>(T);
        for max in ["max_types=8", "max_types=0"] {
            let mut b = Block::new(&[("f", &format!("Dynamic({max})"))]);
            let AnyColumn::Dynamic(c) = &mut b.cols[0] else {
                panic!()
            };
            c.push("Array(Tuple(b Int64, a Int64))", |c| {
                let AnyColumn::Array(c) = c else { panic!() };
                let AnyColumn::Tuple(t) = c.inner_mut() else {
                    panic!()
                };
                for (c, n) in t.columns_mut().iter_mut().zip([2, 1]) {
                    let AnyColumn::I64(c) = c else { panic!() };
                    c.push(n);
                }
                c.end_row();
                Ok(())
            })
            .unwrap();
            assert_eq!(get::<W<Vec<W<Ab>>>>(&b), W(vec![W(AB)]), "{max}");
            assert_eq!(get::<Vec<W<(i64, i64)>>>(&b), [W((2, 1))], "{max}");
            let two = Value::Array(vec![Value::I64(2), Value::I64(1)]);
            assert_eq!(get::<Vec<Value>>(&b), [two], "{max}");
        }
    }

    /// The `chconn::serde` helpers of times on columns of other units.
    #[cfg(all(feature = "chrono", feature = "time"))]
    mod time_units {
        use super::*;
        use std::collections::BTreeMap;
        use std::fmt::Debug;

        macro_rules! helpers {
            ($($name:ident: $ty:ty = $with:literal;)*) => {$(
                #[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
                #[serde(transparent)]
                struct $name(#[serde(with = $with)] $ty);
            )*};
        }

        type Utc = ::chrono::DateTime<::chrono::Utc>;

        helpers! {
            Secs: Utc = "crate::serde::chrono::datetime";
            Secs64: Utc = "crate::serde::chrono::datetime64::secs";
            Millis: Utc = "crate::serde::chrono::datetime64::millis";
            Micros: Utc = "crate::serde::chrono::datetime64::micros";
            Nanos: Utc = "crate::serde::chrono::datetime64::nanos";
            Day: ::chrono::NaiveDate = "crate::serde::chrono::date";
            Day32: ::chrono::NaiveDate = "crate::serde::chrono::date32";
            Time: ::chrono::Duration = "crate::serde::chrono::time";
            TimeSecs: ::chrono::Duration = "crate::serde::chrono::time64::secs";
            TimeMillis: ::chrono::Duration = "crate::serde::chrono::time64::millis";
            TimeMicros: ::chrono::Duration = "crate::serde::chrono::time64::micros";
            TimeNanos: ::chrono::Duration = "crate::serde::chrono::time64::nanos";
            TSecs: ::time::OffsetDateTime = "crate::serde::time::datetime";
            TSecs64: ::time::OffsetDateTime = "crate::serde::time::datetime64::secs";
            TMillis: ::time::OffsetDateTime = "crate::serde::time::datetime64::millis";
            TMicros: ::time::OffsetDateTime = "crate::serde::time::datetime64::micros";
            TNanos: ::time::OffsetDateTime = "crate::serde::time::datetime64::nanos";
            TDay: ::time::Date = "crate::serde::time::date";
            TDay32: ::time::Date = "crate::serde::time::date32";
            TTime: ::time::Duration = "crate::serde::time::time";
            TTimeSecs: ::time::Duration = "crate::serde::time::time64::secs";
            TTimeMillis: ::time::Duration = "crate::serde::time::time64::millis";
            TTimeMicros: ::time::Duration = "crate::serde::time::time64::micros";
            TTimeNanos: ::time::Duration = "crate::serde::time::time64::nanos";
        }

        #[derive(Serialize)]
        struct Row<T> {
            v: T,
        }

        fn insert<T: Serialize>(ty: &str, v: T) -> Result<Block, Error> {
            let mut b = Block::new(&[("v", ty)]);
            b.append(&Row { v }).map(|()| b)
        }

        fn select<T: for<'de> Deserialize<'de>>(b: &Block) -> Result<T, Error> {
            crate::row::fast::cell(&b.cols[0], 0, "v")
        }

        /// `v` goes to `ty` and back, or neither when they are of other
        /// units; `raw` makes a row of the same shape from plain integers.
        fn check<T, R>(ty: &str, v: T, raw: R, ok: bool)
        where
            T: Serialize + for<'de> Deserialize<'de> + Debug + PartialEq,
            R: Serialize,
        {
            let read = select::<T>(&insert(ty, raw).unwrap());
            if ok {
                assert_eq!(select::<T>(&insert(ty, &v).unwrap()).unwrap(), v, "{ty}");
                read.unwrap();
                return;
            }
            let Err(e) = insert(ty, &v) else {
                panic!("{v:?} was written to {ty}")
            };
            let e = e.to_string();
            assert!(e.contains("serde helper"), "{ty}: {e}");
            let e = read.expect_err(ty).to_string();
            assert!(e.contains("serde helper"), "{ty}: {e}");
        }

        const COLUMNS: [&str; 14] = [
            "Date",
            "Date32",
            "DateTime",
            "DateTime('UTC')",
            "DateTime64(0)",
            "DateTime64(2)",
            "DateTime64(3)",
            "DateTime64(6, 'UTC')",
            "DateTime64(9)",
            "Time",
            "Time64(0)",
            "Time64(3)",
            "Time64(6)",
            "Time64(9)",
        ];

        /// Every column type takes `v` only if it is one of `own`, at any depth.
        fn check_all<T>(v: T, own: &[&str])
        where
            T: Serialize + for<'de> Deserialize<'de> + Debug + PartialEq + Copy + Ord,
        {
            for ty in COLUMNS {
                let ok = own.contains(&ty);
                check(ty, v, 7, ok);
                check(&format!("Nullable({ty})"), Some(v), Some(7), ok);
                check(&format!("Array({ty})"), vec![v], vec![7], ok);
                check(
                    &format!("Array(Nullable({ty}))"),
                    vec![None, Some(v)],
                    vec![None, Some(7)],
                    ok,
                );
                let map = BTreeMap::from([(1u8, v)]);
                check(
                    &format!("Map(UInt8, {ty})"),
                    map,
                    BTreeMap::from([(1, 7)]),
                    ok,
                );
                let map = BTreeMap::from([(v, 1u8)]);
                check(
                    &format!("Map({ty}, UInt8)"),
                    map,
                    BTreeMap::from([(7, 1)]),
                    ok,
                );
                check(&format!("Tuple(UInt8, {ty})"), (1u8, v), (1, 7), ok);
                check(&format!("SimpleAggregateFunction(max, {ty})"), v, 7, ok);
                // Collected as a value before it is written.
                let p = || "p".to_string();
                let json = BTreeMap::from([(p(), v)]);
                check(
                    &format!("JSON(p {ty})"),
                    json,
                    BTreeMap::from([(p(), 7)]),
                    ok,
                );
                let json = BTreeMap::from([(p(), vec![v])]);
                let raw = BTreeMap::from([(p(), vec![7])]);
                check(&format!("JSON(p Array({ty}))"), json, raw, ok);
            }
        }

        #[test]
        fn a_helper_takes_only_columns_of_its_unit() {
            const DAYS: &[&str] = &["Date", "Date32"];
            const SECS: &[&str] = &["DateTime", "DateTime('UTC')", "DateTime64(0)"];
            const TIME: &[&str] = &["Time", "Time64(0)"];
            let at = Utc::from_timestamp(1, 0).unwrap();
            let day = ::chrono::NaiveDate::from_ymd_opt(1970, 1, 3).unwrap();
            let t = ::chrono::Duration::seconds(1);
            check_all(Secs(at), SECS);
            check_all(Secs64(at), SECS);
            check_all(Millis(at), &["DateTime64(3)"]);
            check_all(Micros(at), &["DateTime64(6, 'UTC')"]);
            check_all(Nanos(at), &["DateTime64(9)"]);
            check_all(Day(day), DAYS);
            check_all(Day32(day), DAYS);
            check_all(Time(t), TIME);
            check_all(TimeSecs(t), TIME);
            check_all(TimeMillis(t), &["Time64(3)"]);
            check_all(TimeMicros(t), &["Time64(6)"]);
            check_all(TimeNanos(t), &["Time64(9)"]);
            let at = ::time::OffsetDateTime::from_unix_timestamp(1).unwrap();
            let day = ::time::Date::from_ordinal_date(1970, 3).unwrap();
            let t = ::time::Duration::seconds(1);
            check_all(TSecs(at), SECS);
            check_all(TSecs64(at), SECS);
            check_all(TMillis(at), &["DateTime64(3)"]);
            check_all(TMicros(at), &["DateTime64(6, 'UTC')"]);
            check_all(TNanos(at), &["DateTime64(9)"]);
            check_all(TDay(day), DAYS);
            check_all(TDay32(day), DAYS);
            check_all(TTime(t), TIME);
            check_all(TTimeSecs(t), TIME);
            check_all(TTimeMillis(t), &["Time64(3)"]);
            check_all(TTimeMicros(t), &["Time64(6)"]);
            check_all(TTimeNanos(t), &["Time64(9)"]);
        }

        /// The error names both, and leaves the row out.
        #[test]
        fn the_error_names_both_units() {
            let v = Millis(Utc::from_timestamp_millis(1234).unwrap());
            let mut b = Block::new(&[("v", "DateTime64(6)")]);
            b.append(&Row { v: 5i64 }).unwrap();
            let before = b.encoded();
            for e in [
                b.append(&Row { v }).unwrap_err(),
                select::<Millis>(&b).unwrap_err(),
            ] {
                let e = e.to_string();
                assert!(
                    e.contains("DateTime64(3)") && e.contains("DateTime64(6)"),
                    "{e}"
                );
            }
            assert_eq!(b.encoded(), before);
            assert_eq!(select::<i64>(&b).unwrap(), 5);
        }

        /// A column of plain integers has no unit: it holds the ticks.
        #[test]
        fn integer_columns_hold_the_ticks() {
            let v = Millis(Utc::from_timestamp_millis(1234).unwrap());
            for ty in ["Int64", "UInt32", "Dynamic", "Variant(Int64, String)"] {
                let b = insert(ty, v).unwrap();
                assert_eq!(select::<i64>(&b).unwrap(), 1234, "{ty}");
                assert_eq!(select::<Millis>(&b).unwrap(), v, "{ty}");
            }
            let b = insert("Dynamic", vec![v]).unwrap();
            assert_eq!(select::<Vec<Millis>>(&b).unwrap(), [v]);
            let b = insert("JSON", BTreeMap::from([("a", v)])).unwrap();
            assert_eq!(select::<BTreeMap<String, Millis>>(&b).unwrap()["a"], v);
        }

        /// A value of a `Variant` or `Dynamic` has the unit of its type, also
        /// in the shared data.
        #[test]
        fn values_of_any_type_keep_their_unit() {
            let push = |c: &mut AnyColumn| {
                let mut scratch = Vec::new();
                5i64.serialize(Cell {
                    col: c,
                    scratch: &mut scratch,
                })
                .unwrap();
                Ok(())
            };
            for ty in [
                "Dynamic",
                "Dynamic(max_types=0)",
                "Variant(DateTime64(6), String)",
            ] {
                let mut b = Block::new(&[("v", ty)]);
                match &mut b.cols[0] {
                    AnyColumn::Dynamic(c) => c.push("DateTime64(6)", push).unwrap(),
                    AnyColumn::Variant(c) => c.push_at(0, push).unwrap(),
                    _ => unreachable!(),
                }
                let us = Micros(Utc::from_timestamp_micros(5).unwrap());
                assert_eq!(select::<Micros>(&b).unwrap(), us, "{ty}");
                assert_eq!(select::<Option<Micros>>(&b).unwrap(), Some(us), "{ty}");
                assert_eq!(select::<i64>(&b).unwrap(), 5, "{ty}");
                assert_eq!(select::<crate::Value>(&b).unwrap(), Value::I64(5), "{ty}");
                let e = select::<Millis>(&b).expect_err(ty).to_string();
                assert!(
                    e.contains("DateTime64(3)") && e.contains("DateTime64(6)"),
                    "{e}"
                );
            }
        }

        /// Other formats see the integer alone, and give it without a newtype.
        #[test]
        fn other_formats_see_the_ticks() {
            use ::serde::de::IntoDeserializer;
            use ::serde::de::value::{Error, I64Deserializer};
            let v = Millis(Utc::from_timestamp_millis(-1234).unwrap());
            assert_eq!(serde_json::to_string(&v).unwrap(), "-1234");
            assert_eq!(serde_json::from_str::<Millis>("-1234").unwrap(), v);
            let d: I64Deserializer<Error> = (-1234i64).into_deserializer();
            assert_eq!(Millis::deserialize(d).unwrap(), v);
        }
    }
}
