//! A serde `Deserializer` over one row of a decoded block.
//!
//! A row is a sequence of its fields, positional over the result columns
//! bound once per query; each cell is a `match` on its column and a visitor
//! call, with strings and bytes borrowed from the block.

use std::borrow::Cow;
use std::fmt;
use std::ops::Range;

use serde::Deserialize;
use serde::de::value::{MapDeserializer, SeqDeserializer};
use serde::de::{
    self, DeserializeSeed, Deserializer, IntoDeserializer, MapAccess, SeqAccess, Visitor,
};
use serde::forward_to_deserialize_any;

use crate::Value;
use crate::codec::column::{AnyColumn, DynValue, Json, JsonValue, Order, Str, decode_shared};
use crate::codec::types::ChType;
use crate::error::Error;
use crate::value::{I256_NAME, U256_NAME, Unit, VALUE_NAME};

/// A deserialize error; becomes the crate [`Error`] it holds.
#[derive(Debug)]
pub(crate) struct DeError(pub(crate) Error);

impl fmt::Display for DeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl std::error::Error for DeError {}

impl de::Error for DeError {
    fn custom<T: fmt::Display>(msg: T) -> Self {
        DeError(Error::Schema {
            column: String::new(),
            expected: "a value the field accepts".into(),
            got: msg.to_string(),
        })
    }

    fn invalid_type(unexp: de::Unexpected<'_>, exp: &dyn de::Expected) -> Self {
        DeError(Error::Schema {
            column: String::new(),
            expected: exp.to_string(),
            got: unexp.to_string(),
        })
    }
}

impl DeError {
    /// Names the field's column (and row) in the error.
    #[cold]
    pub(crate) fn at(mut self, name: &str, row: usize) -> Self {
        match &mut self.0 {
            Error::Schema { column, .. } if column.is_empty() => *column = name.to_string(),
            Error::Corrupt(m) => *m = format!("column `{name}`, row {row}: {m}"),
            _ => {}
        }
        self
    }

    /// Names the JSON path in the error; `key` is an object's, from the
    /// innermost out.
    #[cold]
    fn in_json(mut self, key: &str) -> Self {
        if let Error::Schema { got: m, .. } | Error::Corrupt(m) = &mut self.0 {
            *m = match m.strip_prefix("JSON path ") {
                Some(rest) => format!("JSON path {key}.{rest}"),
                None => format!("JSON path {key}: {m}"),
            };
        }
        self
    }
}

/// A newtype struct reads as the value in it.
macro_rules! newtype {
    () => {
        fn deserialize_newtype_struct<V: Visitor<'de>>(
            self,
            _: &'static str,
            v: V,
        ) -> Result<V::Value, DeError> {
            v.visit_newtype_struct(self)
        }
    };
}

/// Checks the unit of a time helper against its column's; plain integers have
/// none.
fn same_unit(helper: Unit, column: Option<Unit>) -> Result<(), DeError> {
    match column {
        Some(own) if own != helper => Err(DeError(Error::Schema {
            column: String::new(),
            expected: format!("the {helper} of the serde helper"),
            got: format!("a value of {own}"),
        })),
        _ => Ok(()),
    }
}

#[cold]
fn not_utf8() -> DeError {
    DeError(Error::Corrupt("String is not valid UTF-8".into()))
}

#[inline]
pub(crate) fn str_at(c: &Str, row: usize) -> Result<&str, DeError> {
    c.get_str(row).map_err(|_| not_utf8())
}

/// Row `row` of a block, read field by field from `cols[map[field]]`.
pub(crate) struct RowDe<'a> {
    pub(crate) cols: &'a [AnyColumn],
    /// Column index of each field.
    pub(crate) map: &'a [usize],
    /// Each field's column name, for errors.
    pub(crate) names: &'static [&'static str],
    pub(crate) row: usize,
}

impl<'de> Deserializer<'de> for RowDe<'de> {
    type Error = DeError;

    fn deserialize_any<V: Visitor<'de>>(self, v: V) -> Result<V::Value, DeError> {
        v.visit_seq(Fields { de: self, pos: 0 })
    }

    fn is_human_readable(&self) -> bool {
        false
    }

    forward_to_deserialize_any! {
        bool i8 i16 i32 i64 i128 u8 u16 u32 u64 u128 f32 f64 char str string
        bytes byte_buf option unit unit_struct newtype_struct seq tuple
        tuple_struct map struct enum identifier ignored_any
    }
}

struct Fields<'a> {
    de: RowDe<'a>,
    pos: usize,
}

impl<'de> SeqAccess<'de> for Fields<'de> {
    type Error = DeError;

    #[inline]
    fn next_element_seed<S: DeserializeSeed<'de>>(
        &mut self,
        seed: S,
    ) -> Result<Option<S::Value>, DeError> {
        let Some(&c) = self.de.map.get(self.pos) else {
            return Ok(None);
        };
        let row = self.de.row;
        let cell = Cell {
            col: &self.de.cols[c],
            row,
        };
        let pos = self.pos;
        self.pos += 1;
        match seed.deserialize(cell) {
            Ok(v) => Ok(Some(v)),
            Err(e) => Err(e.at(self.de.names[pos], row)),
        }
    }

    fn size_hint(&self) -> Option<usize> {
        Some(self.de.map.len() - self.pos)
    }
}

/// One value: row `row` of `col`.
pub(crate) struct Cell<'a> {
    pub(crate) col: &'a AnyColumn,
    pub(crate) row: usize,
}

/// The value of a `Variant`, `Dynamic` or `JSON` path row.
enum Inner<'a> {
    Null,
    Cell(Cell<'a>),
    /// A shared value, decoded (see [`shared_value`]).
    Owned(Value),
}

impl<'a> Inner<'a> {
    fn from_json(v: JsonValue<'a>) -> Result<Self, DeError> {
        Ok(match v {
            JsonValue::Typed { col, row, .. } => Inner::Cell(Cell { col, row }),
            JsonValue::Shared(b) => match decode_shared(b).map_err(DeError)? {
                (ChType::Nothing, _) => Inner::Null,
                (_, col) => match shared_value(Cell { col: &col, row: 0 })? {
                    Value::Null => Inner::Null,
                    v => Inner::Owned(v),
                },
            },
            _ => Inner::Null,
        })
    }

    /// Reads the value with `seed`.
    fn read<S: DeserializeSeed<'a>>(self, seed: S) -> Result<S::Value, DeError> {
        match self {
            Inner::Null => seed.deserialize(().into_deserializer()),
            Inner::Cell(c) => seed.deserialize(c),
            Inner::Owned(v) => seed.deserialize(ValueDe(v)).map_err(shared_error),
        }
    }
}

/// Reads a `Variant` or `Dynamic` row as its value, with the same method:
/// NULL as `None`.
macro_rules! inner_first {
    ($self:ident, $v:ident, $m:ident($($a:expr),*)) => {
        if let Some(inner) = $self.inner() {
            return match inner? {
                Inner::Null => $v.visit_none(),
                Inner::Cell(c) => c.$m($($a,)* $v),
                Inner::Owned(x) => ValueDe(x).$m($($a,)* $v).map_err(shared_error),
            };
        }
    };
}

impl<'a> Cell<'a> {
    /// A `Variant` or `Dynamic` row's value; `None` for any other column.
    fn inner(&self) -> Option<Result<Inner<'a>, DeError>> {
        match self.col {
            AnyColumn::Variant(c) => Some(Ok(match c.discriminator(self.row) {
                None => Inner::Null,
                Some(d) => Inner::Cell(Cell {
                    col: c.variant(d),
                    row: c.offset(self.row),
                }),
            })),
            AnyColumn::Dynamic(c) => Some(Inner::from_json(c.get(self.row).into())),
            _ => None,
        }
    }

    /// Whether the row is NULL (a JSON object leaves it out).
    fn is_null(&self) -> bool {
        match self.col {
            AnyColumn::Nothing(_) => true,
            AnyColumn::Nullable(c) => c.is_null(self.row),
            AnyColumn::LowCardinality(c) => Cell {
                col: c.dict(),
                row: c.key(self.row),
            }
            .is_null(),
            AnyColumn::Variant(c) => c.discriminator(self.row).is_none(),
            AnyColumn::Dynamic(c) => matches!(c.get(self.row), DynValue::Null),
            _ => false,
        }
    }
}

impl Cell<'_> {
    fn is_nullable(&self) -> bool {
        match self.col {
            AnyColumn::Nullable(_) => true,
            AnyColumn::LowCardinality(c) => matches!(c.dict(), AnyColumn::Nullable(_)),
            _ => false,
        }
    }
}

impl<'de> Cell<'de> {
    /// The value as it is, a `Tuple` as a sequence.
    #[inline]
    fn visit<V: Visitor<'de>>(self, v: V) -> Result<V::Value, DeError> {
        let i = self.row;
        inner_first!(self, v, visit());
        match self.col {
            AnyColumn::I8(c) => v.visit_i8(c.values()[i]),
            AnyColumn::U8(c) => v.visit_u8(c.values()[i]),
            AnyColumn::Bool(c) => v.visit_bool(c.values()[i] != 0),
            AnyColumn::I16(c) => v.visit_i16(c.values()[i]),
            AnyColumn::U16(c) => v.visit_u16(c.values()[i]),
            AnyColumn::I32(c) => v.visit_i32(c.values()[i]),
            AnyColumn::U32(c) => v.visit_u32(c.values()[i]),
            AnyColumn::I64(c) => v.visit_i64(c.values()[i]),
            AnyColumn::U64(c) => v.visit_u64(c.values()[i]),
            AnyColumn::I128(c) => v.visit_i128(c.values()[i]),
            AnyColumn::U128(c) => v.visit_u128(c.values()[i]),
            AnyColumn::I256(c) => v.visit_bytes(&c.values()[i].0),
            AnyColumn::U256(c) => v.visit_bytes(&c.values()[i].0),
            AnyColumn::Bf16(c) => v.visit_f32(c.values()[i].to_f32()),
            AnyColumn::F32(c) => v.visit_f32(c.values()[i]),
            AnyColumn::F64(c) => v.visit_f64(c.values()[i]),
            AnyColumn::Str(c) => v.visit_borrowed_str(str_at(c, i)?),
            AnyColumn::FixedStr(c) => v.visit_borrowed_bytes(c.get(i)),
            AnyColumn::AggregateState(c) => v.visit_borrowed_bytes(c.get(i)),
            AnyColumn::Uuid(c) => v.visit_bytes(&c.get(i)),
            AnyColumn::Nothing(_) => v.visit_unit(),
            AnyColumn::Map(c) => v.visit_map(Entries {
                keys: c.keys(),
                values: c.values(),
                rows: c.range(i),
            }),
            AnyColumn::Tuple(c) => v.visit_seq(Elements {
                cols: c.columns().iter(),
                row: i,
            }),
            AnyColumn::Nullable(c) if c.is_null(i) => v.visit_none(),
            AnyColumn::Nullable(c) => v.visit_some(Cell {
                col: c.inner(),
                row: i,
            }),
            AnyColumn::LowCardinality(c) => Cell {
                col: c.dict(),
                row: c.key(i),
            }
            .visit(v),
            AnyColumn::Array(c) => v.visit_seq(Elems {
                col: c.inner(),
                rows: c.range(i),
            }),
            AnyColumn::Json(c) => v.visit_map(Object::new(json_object(c, i)?)),
            AnyColumn::Variant(_) | AnyColumn::Dynamic(_) => unreachable!("read by inner_first"),
        }
    }
}

impl<'de> Deserializer<'de> for Cell<'de> {
    type Error = DeError;

    /// A `Tuple` with names is a map: serde keeps a copy of what an
    /// untagged or internally tagged enum, or a flattened field, reads, and
    /// takes a struct from it by position if it is a sequence.
    fn deserialize_any<V: Visitor<'de>>(self, v: V) -> Result<V::Value, DeError> {
        inner_first!(self, v, deserialize_any());
        match self.col {
            AnyColumn::Tuple(c) if !c.names().is_empty() => {
                let row = self.row;
                let cells = c.columns().iter().map(|col| Cell { col, row });
                v.visit_map(MapDeserializer::new(
                    c.names().iter().map(|n| Name(n)).zip(cells),
                ))
            }
            _ => self.visit(v),
        }
    }

    fn is_human_readable(&self) -> bool {
        false
    }

    /// A `&[u8]` field reads a `String` without a UTF-8 check.
    fn deserialize_bytes<V: Visitor<'de>>(self, v: V) -> Result<V::Value, DeError> {
        inner_first!(self, v, deserialize_bytes());
        match self.col {
            AnyColumn::Str(c) => v.visit_borrowed_bytes(c.get(self.row)),
            AnyColumn::LowCardinality(c) => Cell {
                col: c.dict(),
                row: c.key(self.row),
            }
            .deserialize_bytes(v),
            _ => self.visit(v),
        }
    }

    fn deserialize_byte_buf<V: Visitor<'de>>(self, v: V) -> Result<V::Value, DeError> {
        self.deserialize_bytes(v)
    }

    /// A `Vec<u8>` field reads a `String`, `FixedString` or `AggregateFunction` as its bytes,
    /// without a UTF-8 check; a `Vec<(K, V)>` reads a `Map`'s entries.
    fn deserialize_seq<V: Visitor<'de>>(self, v: V) -> Result<V::Value, DeError> {
        inner_first!(self, v, deserialize_seq());
        match self.col {
            AnyColumn::Str(c) => v.visit_seq(Bytes(c.get(self.row).iter())),
            AnyColumn::FixedStr(c) => v.visit_seq(Bytes(c.get(self.row).iter())),
            AnyColumn::AggregateState(c) => v.visit_seq(Bytes(c.get(self.row).iter())),
            AnyColumn::Map(c) => v.visit_seq(Pairs {
                keys: c.keys(),
                values: c.values(),
                rows: c.range(self.row),
            }),
            AnyColumn::LowCardinality(c) => Cell {
                col: c.dict(),
                row: c.key(self.row),
            }
            .deserialize_seq(v),
            _ => self.visit(v),
        }
    }

    /// A byte array (`[u8; 16]`, which an `Ipv6Addr` reads) reads a
    /// `FixedString`'s bytes.
    ///
    /// A `FixedString`, `Tuple` or `Array` row of another length than the
    /// tuple's is an error, not cut short.
    fn deserialize_tuple<V: Visitor<'de>>(self, len: usize, v: V) -> Result<V::Value, DeError> {
        inner_first!(self, v, deserialize_tuple(len));
        // A `UUID` read as two `u64`, high then low, which is
        // `Uuid::as_u64_pair`.
        if let (AnyColumn::Uuid(c), 2) = (self.col, len) {
            let id = c.get(self.row);
            let word = |b: &[u8]| u64::from_be_bytes(b.try_into().expect("8 bytes"));
            let words = [word(&id[..8]), word(&id[8..])];
            let words = words.into_iter().map(|w| ValueDe(Value::U64(w)));
            return v.visit_seq(SeqDeserializer::new(words));
        }
        let got = match self.col {
            AnyColumn::FixedStr(c) => c.get(self.row).len(),
            AnyColumn::Tuple(c) => c.columns().len(),
            AnyColumn::Array(c) => c.range(self.row).len(),
            AnyColumn::LowCardinality(c) => {
                return Cell {
                    col: c.dict(),
                    row: c.key(self.row),
                }
                .deserialize_tuple(len, v);
            }
            _ => return self.visit(v),
        };
        if got != len {
            return Err(de::Error::invalid_length(got, &v));
        }
        match self.col {
            AnyColumn::FixedStr(c) => v.visit_seq(Bytes(c.get(self.row).iter())),
            _ => self.visit(v),
        }
    }

    fn deserialize_tuple_struct<V: Visitor<'de>>(
        self,
        _: &'static str,
        len: usize,
        v: V,
    ) -> Result<V::Value, DeError> {
        self.deserialize_tuple(len, v)
    }

    /// An `Int256` or `UInt256` is not text.
    fn deserialize_str<V: Visitor<'de>>(self, v: V) -> Result<V::Value, DeError> {
        inner_first!(self, v, deserialize_str());
        match self.col {
            AnyColumn::I256(_) => Err(de::Error::invalid_type(de::Unexpected::Other("Int256"), &v)),
            AnyColumn::U256(_) => Err(de::Error::invalid_type(
                de::Unexpected::Other("UInt256"),
                &v,
            )),
            _ => self.visit(v),
        }
    }

    fn deserialize_string<V: Visitor<'de>>(self, v: V) -> Result<V::Value, DeError> {
        self.deserialize_str(v)
    }

    fn deserialize_i8<V: Visitor<'de>>(self, v: V) -> Result<V::Value, DeError> {
        self.integer(v)
    }

    fn deserialize_i16<V: Visitor<'de>>(self, v: V) -> Result<V::Value, DeError> {
        self.integer(v)
    }

    fn deserialize_i32<V: Visitor<'de>>(self, v: V) -> Result<V::Value, DeError> {
        self.integer(v)
    }

    fn deserialize_i64<V: Visitor<'de>>(self, v: V) -> Result<V::Value, DeError> {
        self.integer(v)
    }

    fn deserialize_i128<V: Visitor<'de>>(self, v: V) -> Result<V::Value, DeError> {
        self.integer(v)
    }

    fn deserialize_u8<V: Visitor<'de>>(self, v: V) -> Result<V::Value, DeError> {
        self.integer(v)
    }

    fn deserialize_u16<V: Visitor<'de>>(self, v: V) -> Result<V::Value, DeError> {
        self.integer(v)
    }

    fn deserialize_u32<V: Visitor<'de>>(self, v: V) -> Result<V::Value, DeError> {
        self.integer(v)
    }

    fn deserialize_u64<V: Visitor<'de>>(self, v: V) -> Result<V::Value, DeError> {
        self.integer(v)
    }

    fn deserialize_u128<V: Visitor<'de>>(self, v: V) -> Result<V::Value, DeError> {
        self.integer(v)
    }

    /// An `Option` field reads any column; only a nullable one yields `None`.
    fn deserialize_option<V: Visitor<'de>>(self, v: V) -> Result<V::Value, DeError> {
        inner_first!(self, v, deserialize_option());
        if self.is_nullable() {
            self.visit(v)
        } else {
            v.visit_some(self)
        }
    }

    fn deserialize_bool<V: Visitor<'de>>(self, v: V) -> Result<V::Value, DeError> {
        inner_first!(self, v, deserialize_bool());
        match self.col {
            AnyColumn::U8(c) | AnyColumn::Bool(c) => v.visit_bool(c.values()[self.row] != 0),
            _ => self.visit(v),
        }
    }

    /// A `Bool` reads into a float as its `UInt8`.
    fn deserialize_f32<V: Visitor<'de>>(self, v: V) -> Result<V::Value, DeError> {
        self.float(v)
    }

    fn deserialize_f64<V: Visitor<'de>>(self, v: V) -> Result<V::Value, DeError> {
        self.float(v)
    }

    /// A [`Value`] reads an `Int256` or `UInt256` as such (see
    /// [`VALUE_NAME`]); any other newtype struct reads the value inside, a
    /// time helper's only from a column of its unit.
    fn deserialize_newtype_struct<V: Visitor<'de>>(
        self,
        name: &'static str,
        v: V,
    ) -> Result<V::Value, DeError> {
        if let Some(unit) = Unit::named(name) {
            inner_first!(self, v, deserialize_newtype_struct(name));
            same_unit(unit, self.col.unit())?;
        }
        if name != VALUE_NAME {
            return v.visit_newtype_struct(self);
        }
        inner_first!(self, v, deserialize_newtype_struct(name));
        match self.col {
            AnyColumn::I256(c) => v.visit_enum(Wide(I256_NAME, c.values()[self.row].0)),
            AnyColumn::U256(c) => v.visit_enum(Wide(U256_NAME, c.values()[self.row].0)),
            _ => self.visit(v),
        }
    }

    /// A nested struct reads a `Tuple` whose elements have its field names
    /// by name, in any order, and any other by position, unless a field then
    /// reads another one's element (see [`Order::Moved`]). A `Tuple` or
    /// `Array` row of another length than the struct's is an error, not cut
    /// short.
    fn deserialize_struct<V: Visitor<'de>>(
        self,
        name: &'static str,
        fields: &'static [&'static str],
        v: V,
    ) -> Result<V::Value, DeError> {
        inner_first!(self, v, deserialize_struct(name, fields));
        let got = match self.col {
            AnyColumn::Tuple(c) => c.columns().len(),
            AnyColumn::Array(c) => c.range(self.row).len(),
            _ => return self.visit(v),
        };
        if got != fields.len() {
            return Err(struct_length(name, got, fields));
        }
        let AnyColumn::Tuple(c) = self.col else {
            return self.visit(v);
        };
        let (cols, row) = (c.columns(), self.row);
        match c.order(fields) {
            Order::Position => v.visit_seq(Elements {
                cols: cols.iter(),
                row,
            }),
            Order::Names(order) => v.visit_seq(Elements {
                cols: order.iter().map(|&i| &cols[i]),
                row,
            }),
            Order::Moved(i) => Err(moved_field(name, fields[i], c.named_type())),
        }
    }

    fn deserialize_map<V: Visitor<'de>>(self, v: V) -> Result<V::Value, DeError> {
        inner_first!(self, v, deserialize_map());
        let tuple = matches!(self.col, AnyColumn::Tuple(_));
        let r = self.visit(v);
        if tuple { r.map_err(tuple_as_map) } else { r }
    }

    forward_to_deserialize_any! {
        char unit unit_struct
        enum identifier ignored_any
    }
}

/// An `Int256` or `UInt256` value for a [`Value`]: the variant named
/// [`I256_NAME`] or [`U256_NAME`], holding its bytes.
struct Wide(&'static str, [u8; 32]);

impl<'de> de::EnumAccess<'de> for Wide {
    type Error = DeError;
    type Variant = Self;

    fn variant_seed<S: DeserializeSeed<'de>>(self, seed: S) -> Result<(S::Value, Self), DeError> {
        let tag = seed.deserialize(de::value::StrDeserializer::<DeError>::new(self.0))?;
        Ok((tag, self))
    }
}

impl<'de> de::VariantAccess<'de> for Wide {
    type Error = DeError;

    fn unit_variant(self) -> Result<(), DeError> {
        Err(de::Error::invalid_type(
            de::Unexpected::NewtypeVariant,
            &"a unit variant",
        ))
    }

    fn newtype_variant_seed<S: DeserializeSeed<'de>>(self, seed: S) -> Result<S::Value, DeError> {
        seed.deserialize(de::value::BytesDeserializer::<DeError>::new(&self.1))
    }

    fn tuple_variant<V: Visitor<'de>>(self, _: usize, v: V) -> Result<V::Value, DeError> {
        Err(de::Error::invalid_type(de::Unexpected::NewtypeVariant, &v))
    }

    fn struct_variant<V: Visitor<'de>>(
        self,
        _: &'static [&'static str],
        v: V,
    ) -> Result<V::Value, DeError> {
        Err(de::Error::invalid_type(de::Unexpected::NewtypeVariant, &v))
    }
}

impl<'de> Cell<'de> {
    /// A number field: an `Int256` or `UInt256` value as the narrowest of
    /// `i64`/`i128` or `u64`/`u128` that holds it, which the field's visitor
    /// then range-checks as it does any integer; a `Bool` as its `UInt8`;
    /// any other column as itself.
    #[inline]
    fn integer<V: Visitor<'de>>(self, v: V) -> Result<V::Value, DeError> {
        if let Some(inner) = self.inner() {
            return match inner? {
                Inner::Null => v.visit_none(),
                Inner::Cell(c) => c.integer(v),
                Inner::Owned(x) => ValueDe(x).deserialize_u8(v).map_err(shared_error),
            };
        }
        match self.col {
            AnyColumn::Bool(c) => v.visit_u8(c.values()[self.row]),
            AnyColumn::I256(c) => {
                let x = c.values()[self.row];
                match i128::try_from(x) {
                    Ok(n) => match i64::try_from(n) {
                        Ok(n) => v.visit_i64(n),
                        Err(_) => v.visit_i128(n),
                    },
                    Err(_) => Err(out_of_range(x, &v)),
                }
            }
            AnyColumn::U256(c) => {
                let x = c.values()[self.row];
                if x.0[16..].iter().any(|&b| b != 0) {
                    return Err(out_of_range(x, &v));
                }
                let n = u128::from_le_bytes(x.0[..16].try_into().unwrap());
                match u64::try_from(n) {
                    Ok(n) => v.visit_u64(n),
                    Err(_) => v.visit_u128(n),
                }
            }
            _ => self.visit(v),
        }
    }
}

impl<'de> Cell<'de> {
    /// A float field: a `Bool` as its `UInt8`, any other column as itself.
    fn float<V: Visitor<'de>>(self, v: V) -> Result<V::Value, DeError> {
        if let Some(inner) = self.inner() {
            return match inner? {
                Inner::Null => v.visit_none(),
                Inner::Cell(c) => c.float(v),
                Inner::Owned(x) => ValueDe(x).deserialize_f64(v).map_err(shared_error),
            };
        }
        match self.col {
            AnyColumn::Bool(c) => v.visit_u8(c.values()[self.row]),
            _ => self.visit(v),
        }
    }
}

/// The error of a row of `got` elements for a struct of `fields`, among
/// which serde lists the aliases.
#[cold]
fn struct_length(name: &str, got: usize, fields: &[&str]) -> DeError {
    DeError(Error::Schema {
        column: String::new(),
        expected: format!(
            "struct {name} of {} elements ({})",
            fields.len(),
            fields.join(", ")
        ),
        got: format!("invalid length {got}"),
    })
}

/// The error of [`Order::Moved`].
#[cold]
fn moved_field(name: &str, field: &str, tuple: impl fmt::Display) -> DeError {
    DeError(Error::Schema {
        column: String::new(),
        expected: format!("struct {name}"),
        got: format!(
            "{tuple}: its element for field `{field}` is at another position, \
             and not all their names are the same"
        ),
    })
}

/// Says what does not read a `Tuple`, which is no map.
#[cold]
fn tuple_as_map(mut e: DeError) -> DeError {
    if let Error::Schema { got, .. } = &mut e.0
        && got == "sequence"
    {
        *got = "a Tuple, which a map or a struct with `#[serde(flatten)]` does not read".into();
    }
    e
}

#[cold]
fn out_of_range(x: impl fmt::Display, exp: &dyn de::Expected) -> DeError {
    DeError(Error::Schema {
        column: String::new(),
        expected: exp.to_string(),
        got: format!("{x} is out of range"),
    })
}

/// The bytes of one `String` row as a sequence of `u8`.
struct Bytes<'a>(std::slice::Iter<'a, u8>);

impl<'de> SeqAccess<'de> for Bytes<'_> {
    type Error = DeError;

    fn next_element_seed<S: DeserializeSeed<'de>>(
        &mut self,
        seed: S,
    ) -> Result<Option<S::Value>, DeError> {
        match self.0.next() {
            Some(&b) => seed.deserialize(Byte(b)).map(Some),
            None => Ok(None),
        }
    }

    fn size_hint(&self) -> Option<usize> {
        Some(self.0.len())
    }
}

/// One byte of a [`Bytes`]: a `u8`, and no other number.
struct Byte(u8);

/// Number types other than `u8`, which would take a byte too.
macro_rules! not_a_byte {
    ($($method:ident)*) => {$(
        fn $method<V: Visitor<'de>>(self, v: V) -> Result<V::Value, DeError> {
            Err(de::Error::invalid_type(de::Unexpected::Other("a byte of a String"), &v))
        }
    )*};
}

impl<'de> Deserializer<'de> for Byte {
    type Error = DeError;

    fn deserialize_any<V: Visitor<'de>>(self, v: V) -> Result<V::Value, DeError> {
        v.visit_u8(self.0)
    }

    not_a_byte! {
        deserialize_i8 deserialize_i16 deserialize_i32 deserialize_i64 deserialize_i128
        deserialize_u16 deserialize_u32 deserialize_u64 deserialize_u128
        deserialize_f32 deserialize_f64
    }

    newtype!();

    forward_to_deserialize_any! {
        bool u8 char str string bytes byte_buf option unit unit_struct
        seq tuple tuple_struct map struct enum identifier ignored_any
    }
}

/// The elements of one `Array` row.
struct Elems<'a> {
    col: &'a AnyColumn,
    rows: Range<usize>,
}

impl<'de> SeqAccess<'de> for Elems<'de> {
    type Error = DeError;

    fn next_element_seed<S: DeserializeSeed<'de>>(
        &mut self,
        seed: S,
    ) -> Result<Option<S::Value>, DeError> {
        match self.rows.next() {
            Some(row) => seed.deserialize(Cell { col: self.col, row }).map(Some),
            None => Ok(None),
        }
    }

    fn size_hint(&self) -> Option<usize> {
        Some(self.rows.len())
    }
}

/// Row `row` of each of `cols`: a `Tuple` row's elements, or a `Map` entry's
/// key and value.
struct Elements<I> {
    cols: I,
    row: usize,
}

impl<'de, I: ExactSizeIterator<Item = &'de AnyColumn>> SeqAccess<'de> for Elements<I> {
    type Error = DeError;

    fn next_element_seed<S: DeserializeSeed<'de>>(
        &mut self,
        seed: S,
    ) -> Result<Option<S::Value>, DeError> {
        match self.cols.next() {
            Some(col) => seed.deserialize(Cell { col, row: self.row }).map(Some),
            None => Ok(None),
        }
    }

    fn size_hint(&self) -> Option<usize> {
        Some(self.cols.len())
    }
}

/// The name of a `Tuple`'s element, borrowed as a map's key.
struct Name<'a>(&'a str);

impl<'de> IntoDeserializer<'de, DeError> for Name<'de> {
    type Deserializer = de::value::BorrowedStrDeserializer<'de, DeError>;

    fn into_deserializer(self) -> Self::Deserializer {
        de::value::BorrowedStrDeserializer::new(self.0)
    }
}

impl<'de> IntoDeserializer<'de, DeError> for Cell<'de> {
    type Deserializer = Self;

    fn into_deserializer(self) -> Self {
        self
    }
}

/// The entries of one `Map` row, as a map.
struct Entries<'a> {
    keys: &'a AnyColumn,
    values: &'a AnyColumn,
    rows: Range<usize>,
}

impl<'de> MapAccess<'de> for Entries<'de> {
    type Error = DeError;

    fn next_key_seed<K: DeserializeSeed<'de>>(
        &mut self,
        seed: K,
    ) -> Result<Option<K::Value>, DeError> {
        match self.rows.clone().next() {
            Some(row) => seed
                .deserialize(Cell {
                    col: self.keys,
                    row,
                })
                .map(Some),
            None => Ok(None),
        }
    }

    fn next_value_seed<V: DeserializeSeed<'de>>(&mut self, seed: V) -> Result<V::Value, DeError> {
        let Some(row) = self.rows.next() else {
            return Err(de::Error::custom("a map value without a key"));
        };
        seed.deserialize(Cell {
            col: self.values,
            row,
        })
    }

    fn size_hint(&self) -> Option<usize> {
        Some(self.rows.len())
    }
}

/// The entries of one `Map` row, as a sequence of `(key, value)` pairs.
struct Pairs<'a> {
    keys: &'a AnyColumn,
    values: &'a AnyColumn,
    rows: Range<usize>,
}

impl<'de> SeqAccess<'de> for Pairs<'de> {
    type Error = DeError;

    fn next_element_seed<S: DeserializeSeed<'de>>(
        &mut self,
        seed: S,
    ) -> Result<Option<S::Value>, DeError> {
        match self.rows.next() {
            Some(row) => seed
                .deserialize(Pair {
                    keys: self.keys,
                    values: self.values,
                    row,
                })
                .map(Some),
            None => Ok(None),
        }
    }

    fn size_hint(&self) -> Option<usize> {
        Some(self.rows.len())
    }
}

/// One `Map` entry: a sequence of its key and its value.
struct Pair<'a> {
    keys: &'a AnyColumn,
    values: &'a AnyColumn,
    row: usize,
}

impl<'de> Deserializer<'de> for Pair<'de> {
    type Error = DeError;

    fn deserialize_any<V: Visitor<'de>>(self, v: V) -> Result<V::Value, DeError> {
        v.visit_seq(Elements {
            cols: [self.keys, self.values].into_iter(),
            row: self.row,
        })
    }

    fn is_human_readable(&self) -> bool {
        false
    }

    newtype!();

    forward_to_deserialize_any! {
        bool i8 i16 i32 i64 i128 u8 u16 u32 u64 u128 f32 f64 char str string
        bytes byte_buf option unit unit_struct seq tuple
        tuple_struct map struct enum identifier ignored_any
    }
}

/// The most `.`-separated segments a JSON path is read as: each is an object
/// nested in the one before.
const MAX_JSON_DEPTH: usize = 128;

/// A JSON path's value, or the paths nested under it.
enum Node<'a> {
    Leaf(Inner<'a>),
    Object(Vec<(Cow<'a, str>, Node<'a>)>),
}

/// Row `row` of `c` as nested objects: each path with a value (typed,
/// dynamic or shared) split on `.`, the keys of each object in order. NULL
/// and absent paths are left out; a path that has a value and also paths
/// nested under it (`a` and `a.b`) is an error.
fn json_object(c: &Json, row: usize) -> Result<Vec<(Cow<'_, str>, Node<'_>)>, DeError> {
    let mut paths = Vec::new();
    for p in c.paths() {
        let v = match c.get(p, row) {
            JsonValue::Typed { col, row, .. } if Cell { col, row }.is_null() => continue,
            v => Inner::from_json(v)?,
        };
        add_path(&mut paths, Cow::Borrowed(p), v)?;
    }
    for (p, v) in c.shared(row) {
        let v = Inner::from_json(JsonValue::Shared(v))?;
        add_path(&mut paths, String::from_utf8_lossy(p), v)?;
    }
    paths.sort_by(|a, b| a.0.cmp(&b.0));
    nest(&mut paths, 0)
}

/// A JSON path's segments and value.
type Path<'a> = (Vec<Cow<'a, str>>, Option<Inner<'a>>);

/// Adds `path` to `paths` split on `.`, unless its value is NULL.
fn add_path<'a>(
    paths: &mut Vec<Path<'a>>,
    path: Cow<'a, str>,
    v: Inner<'a>,
) -> Result<(), DeError> {
    if matches!(v, Inner::Null) {
        return Ok(());
    }
    let segments: Vec<_> = match path {
        Cow::Borrowed(p) => p.split('.').map(Cow::Borrowed).collect(),
        Cow::Owned(p) => p.split('.').map(|s| Cow::Owned(s.to_owned())).collect(),
    };
    if segments.len() > MAX_JSON_DEPTH {
        return Err(json_error(format!(
            "a path of {} segments, more than {MAX_JSON_DEPTH}",
            segments.len()
        )));
    }
    paths.push((segments, Some(v)));
    Ok(())
}

#[cold]
fn json_error(got: String) -> DeError {
    DeError(Error::Schema {
        column: String::new(),
        expected: "a JSON object".into(),
        got,
    })
}

/// The object of `paths` (sorted, sharing their first `depth` segments)
/// keyed on segment `depth`.
fn nest<'a>(
    paths: &mut [Path<'a>],
    depth: usize,
) -> Result<Vec<(Cow<'a, str>, Node<'a>)>, DeError> {
    let mut object = Vec::new();
    let mut rest = paths;
    while let Some(first) = rest.first() {
        let key = &first.0[depth];
        let n = rest
            .iter()
            .position(|p| p.0[depth] != *key)
            .unwrap_or(rest.len());
        let (group, tail) = rest.split_at_mut(n);
        rest = tail;
        let key = group[0].0[depth].clone();
        let node = if group[0].0.len() == depth + 1 {
            if group.len() > 1 {
                let path = group[0].0.join(".");
                let why = if group[1].0.len() == depth + 1 {
                    "is in the row twice"
                } else {
                    "holds a value and also nested paths"
                };
                return Err(json_error(format!("path `{path}` {why}")));
            }
            Node::Leaf(group[0].1.take().expect("each path is read once"))
        } else {
            Node::Object(nest(group, depth + 1)?)
        };
        object.push((key, node));
    }
    Ok(object)
}

/// A JSON object's entries, as a map.
struct Object<'a> {
    entries: std::vec::IntoIter<(Cow<'a, str>, Node<'a>)>,
    /// The entry whose key was read.
    entry: Option<(Cow<'a, str>, Node<'a>)>,
}

impl<'a> Object<'a> {
    fn new(entries: Vec<(Cow<'a, str>, Node<'a>)>) -> Self {
        Object {
            entries: entries.into_iter(),
            entry: None,
        }
    }
}

impl<'de> MapAccess<'de> for Object<'de> {
    type Error = DeError;

    fn next_key_seed<K: DeserializeSeed<'de>>(
        &mut self,
        seed: K,
    ) -> Result<Option<K::Value>, DeError> {
        self.entry = self.entries.next();
        match &self.entry {
            Some((k, _)) => seed.deserialize(Key(k.clone())).map(Some),
            None => Ok(None),
        }
    }

    fn next_value_seed<V: DeserializeSeed<'de>>(&mut self, seed: V) -> Result<V::Value, DeError> {
        let Some((key, node)) = self.entry.take() else {
            return Err(de::Error::custom("a map value without a key"));
        };
        match node {
            Node::Leaf(v) => v.read(seed),
            Node::Object(o) => seed.deserialize(ObjectDe(o)),
        }
        .map_err(|e| e.in_json(&key))
    }

    fn size_hint(&self) -> Option<usize> {
        Some(self.entries.len())
    }
}

/// A key of a JSON object.
struct Key<'a>(Cow<'a, str>);

impl<'de> Deserializer<'de> for Key<'de> {
    type Error = DeError;

    fn deserialize_any<V: Visitor<'de>>(self, v: V) -> Result<V::Value, DeError> {
        match self.0 {
            Cow::Borrowed(k) => v.visit_borrowed_str(k),
            Cow::Owned(k) => v.visit_string(k),
        }
    }

    fn deserialize_enum<V: Visitor<'de>>(
        self,
        name: &'static str,
        variants: &'static [&'static str],
        v: V,
    ) -> Result<V::Value, DeError> {
        self.0
            .into_deserializer()
            .deserialize_enum(name, variants, v)
    }

    newtype!();

    forward_to_deserialize_any! {
        bool i8 i16 i32 i64 i128 u8 u16 u32 u64 u128 f32 f64 char str string
        bytes byte_buf option unit unit_struct seq tuple
        tuple_struct map struct identifier ignored_any
    }
}

/// A nested JSON object.
struct ObjectDe<'a>(Vec<(Cow<'a, str>, Node<'a>)>);

impl<'de> Deserializer<'de> for ObjectDe<'de> {
    type Error = DeError;

    fn deserialize_any<V: Visitor<'de>>(self, v: V) -> Result<V::Value, DeError> {
        v.visit_map(Object::new(self.0))
    }

    fn deserialize_option<V: Visitor<'de>>(self, v: V) -> Result<V::Value, DeError> {
        v.visit_some(self)
    }

    fn is_human_readable(&self) -> bool {
        false
    }

    newtype!();

    forward_to_deserialize_any! {
        bool i8 i16 i32 i64 i128 u8 u16 u32 u64 u128 f32 f64 char str string
        bytes byte_buf unit unit_struct seq tuple
        tuple_struct map struct enum identifier ignored_any
    }
}

/// An error reading a shared value into a field that borrows (a `&str`):
/// says that the value is not in the block to borrow.
#[cold]
fn shared_error(mut e: DeError) -> DeError {
    if let Error::Schema { expected, got, .. } = &mut e.0
        && expected.contains("borrowed")
    {
        got.push_str(" (a value from the shared data, which is not borrowed from the block)");
    }
    e
}

/// `ValueDe` number methods, read as `deserialize_u8` reads them.
macro_rules! forward_numbers {
    ($($m:ident)*) => {$(
        fn $m<V: Visitor<'de>>(self, v: V) -> Result<V::Value, DeError> {
            self.deserialize_u8(v)
        }
    )*};
}

/// A shared value (decoded once, so owned) read as [`Cell`] reads its
/// column: a `u8` as a `bool`, a string as bytes or a byte sequence, a map
/// as a sequence of pairs. A field that borrows cannot read it.
struct ValueDe(Value);

impl<'de> IntoDeserializer<'de, DeError> for ValueDe {
    type Deserializer = Self;

    fn into_deserializer(self) -> Self {
        self
    }
}

/// A shared value as a [`Value`] for [`ValueDe`]: as a [`Value`] reads it,
/// but a `Tuple` with names is a [`Value::Tuple`] of one object, its
/// elements by name.
fn shared_value(cell: Cell<'_>) -> Result<Value, DeError> {
    fn inner(v: Inner<'_>) -> Result<Value, DeError> {
        match v {
            Inner::Null => Ok(Value::Null),
            Inner::Cell(c) => shared_value(c),
            Inner::Owned(v) => Ok(v),
        }
    }
    fn object(o: Vec<(Cow<'_, str>, Node<'_>)>) -> Result<Value, DeError> {
        let entry = |(k, n): (Cow<'_, str>, Node<'_>)| {
            let v = match n {
                Node::Leaf(v) => inner(v)?,
                Node::Object(o) => object(o)?,
            };
            Ok((k.into_owned(), v))
        };
        Ok(Value::Object(
            o.into_iter().map(entry).collect::<Result<_, _>>()?,
        ))
    }
    if let Some(v) = cell.inner() {
        return inner(v?);
    }
    let row = cell.row;
    let at = |col, row| shared_value(Cell { col, row });
    Ok(match cell.col {
        AnyColumn::Nullable(c) if !c.is_null(row) => at(c.inner(), row)?,
        AnyColumn::Array(c) => Value::Array(
            c.range(row)
                .map(|i| at(c.inner(), i))
                .collect::<Result<_, _>>()?,
        ),
        AnyColumn::Map(c) => {
            let entry = |i| Ok((at(c.keys(), i)?, at(c.values(), i)?));
            Value::Map(c.range(row).map(entry).collect::<Result<_, _>>()?)
        }
        AnyColumn::Tuple(c) => {
            let items = c.columns().iter().map(|c| at(c, row));
            if c.names().is_empty() {
                return Ok(Value::Array(items.collect::<Result<_, _>>()?));
            }
            let entry = |(n, v): (&String, Result<Value, DeError>)| Ok((n.clone(), v?));
            let named = c.names().iter().zip(items).map(entry);
            Value::Tuple(vec![Value::Object(named.collect::<Result<_, _>>()?)])
        }
        AnyColumn::Json(c) => object(json_object(c, row)?)?,
        col => match (col.unit(), Value::deserialize(cell)?) {
            (Some(unit), v) if v != Value::Null => Value::Ticks(unit, Box::new(v)),
            (_, v) => v,
        },
    })
}

/// The elements of an array, or of a tuple with names (see
/// [`shared_value`]) and those names.
fn elements(v: Value) -> Result<(Vec<Value>, Vec<String>), Value> {
    match v {
        Value::Array(a) => Ok((a, Vec::new())),
        Value::Tuple(mut t) => match t.pop() {
            Some(Value::Object(o)) => {
                let (names, items) = o.into_iter().unzip();
                Ok((items, names))
            }
            _ => unreachable!("a tuple with names holds one object"),
        },
        v => Err(v),
    }
}

/// `items` as a sequence.
fn sequence(items: Vec<Value>) -> SeqDeserializer<impl Iterator<Item = ValueDe>, DeError> {
    SeqDeserializer::new(items.into_iter().map(ValueDe))
}

impl ValueDe {
    /// As [`Cell::visit`].
    fn visit<'de, V: Visitor<'de>>(self, v: V) -> Result<V::Value, DeError> {
        match self.0 {
            Value::Null => v.visit_none(),
            Value::Bool(x) => v.visit_bool(x),
            Value::I8(x) => v.visit_i8(x),
            Value::I16(x) => v.visit_i16(x),
            Value::I32(x) => v.visit_i32(x),
            Value::I64(x) => v.visit_i64(x),
            Value::I128(x) => v.visit_i128(x),
            Value::U8(x) => v.visit_u8(x),
            Value::U16(x) => v.visit_u16(x),
            Value::U32(x) => v.visit_u32(x),
            Value::U64(x) => v.visit_u64(x),
            Value::U128(x) => v.visit_u128(x),
            Value::I256(x) => v.visit_bytes(&x.0),
            Value::U256(x) => v.visit_bytes(&x.0),
            Value::Ticks(_, x) => ValueDe(*x).visit(v),
            Value::F32(x) => v.visit_f32(x),
            Value::F64(x) => v.visit_f64(x),
            Value::String(x) => v.visit_string(x),
            Value::Bytes(x) => v.visit_byte_buf(x),
            Value::Map(m) => v.visit_map(MapDeserializer::new(
                m.into_iter().map(|(k, x)| (ValueDe(k), ValueDe(x))),
            )),
            Value::Object(o) => v.visit_map(MapDeserializer::new(
                o.into_iter()
                    .map(|(k, x)| (ValueDe(Value::String(k)), ValueDe(x))),
            )),
            x => match elements(x) {
                Ok((items, _)) => v.visit_seq(sequence(items)),
                Err(x) => unreachable!("every value is visited: {x:?}"),
            },
        }
    }
}

impl<'de> Deserializer<'de> for ValueDe {
    type Error = DeError;

    /// As [`Cell`] reads it: a `Tuple` with names is a map.
    fn deserialize_any<V: Visitor<'de>>(self, v: V) -> Result<V::Value, DeError> {
        match self.0 {
            Value::Tuple(mut t) => ValueDe(t.pop().expect("one object")).visit(v),
            x => ValueDe(x).visit(v),
        }
    }

    fn deserialize_map<V: Visitor<'de>>(self, v: V) -> Result<V::Value, DeError> {
        self.visit(v)
    }

    fn deserialize_option<V: Visitor<'de>>(self, v: V) -> Result<V::Value, DeError> {
        match self.0 {
            Value::Null => v.visit_none(),
            x => v.visit_some(ValueDe(x)),
        }
    }

    fn deserialize_bool<V: Visitor<'de>>(self, v: V) -> Result<V::Value, DeError> {
        match self.0 {
            Value::U8(x) => v.visit_bool(x != 0),
            x => ValueDe(x).visit(v),
        }
    }

    /// A number field: a `Bool` as its `UInt8`, as [`Cell`] reads it.
    fn deserialize_u8<V: Visitor<'de>>(self, v: V) -> Result<V::Value, DeError> {
        match self.0 {
            Value::Bool(x) => v.visit_u8(x.into()),
            x => ValueDe(x).visit(v),
        }
    }

    forward_numbers! {
        deserialize_i8 deserialize_i16 deserialize_i32 deserialize_i64 deserialize_i128
        deserialize_u16 deserialize_u32 deserialize_u64 deserialize_u128
        deserialize_f32 deserialize_f64
    }

    fn deserialize_bytes<V: Visitor<'de>>(self, v: V) -> Result<V::Value, DeError> {
        match self.0 {
            Value::String(x) => v.visit_byte_buf(x.into_bytes()),
            x => ValueDe(x).visit(v),
        }
    }

    fn deserialize_byte_buf<V: Visitor<'de>>(self, v: V) -> Result<V::Value, DeError> {
        self.deserialize_bytes(v)
    }

    fn deserialize_seq<V: Visitor<'de>>(self, v: V) -> Result<V::Value, DeError> {
        match self.0 {
            Value::String(x) => ValueDe(Value::Bytes(x.into_bytes())).deserialize_seq(v),
            Value::Bytes(x) => v.visit_seq(SeqDeserializer::new(
                x.into_iter().map(|b| ValueDe(Value::U8(b))),
            )),
            Value::Map(m) => v.visit_seq(SeqDeserializer::new(
                m.into_iter()
                    .map(|(k, x)| ValueDe(Value::Array(vec![k, x]))),
            )),
            Value::Object(o) => v.visit_seq(SeqDeserializer::new(
                o.into_iter()
                    .map(|(k, x)| ValueDe(Value::Array(vec![Value::String(k), x]))),
            )),
            x => ValueDe(x).visit(v),
        }
    }

    fn deserialize_tuple<V: Visitor<'de>>(self, len: usize, v: V) -> Result<V::Value, DeError> {
        let (got, x) = match elements(self.0) {
            Ok((items, _)) => (items.len(), Value::Array(items)),
            Err(Value::Bytes(x)) => (x.len(), Value::Bytes(x)),
            Err(x) => return ValueDe(x).visit(v),
        };
        if got != len {
            return Err(de::Error::invalid_length(got, &v));
        }
        ValueDe(x).deserialize_seq(v)
    }

    fn deserialize_tuple_struct<V: Visitor<'de>>(
        self,
        _: &'static str,
        len: usize,
        v: V,
    ) -> Result<V::Value, DeError> {
        self.deserialize_tuple(len, v)
    }

    fn is_human_readable(&self) -> bool {
        false
    }

    /// As [`Cell`] reads it.
    fn deserialize_newtype_struct<V: Visitor<'de>>(
        self,
        name: &'static str,
        v: V,
    ) -> Result<V::Value, DeError> {
        match self.0 {
            Value::I256(x) if name == VALUE_NAME => v.visit_enum(Wide(I256_NAME, x.0)),
            Value::U256(x) if name == VALUE_NAME => v.visit_enum(Wide(U256_NAME, x.0)),
            x if name == VALUE_NAME => ValueDe(x).visit(v),
            Value::Ticks(own, x) => {
                if let Some(unit) = Unit::named(name) {
                    same_unit(unit, Some(own))?;
                }
                v.visit_newtype_struct(ValueDe(Value::Ticks(own, x)))
            }
            x => v.visit_newtype_struct(ValueDe(x)),
        }
    }

    /// As [`Cell`] reads it: a `Tuple` with the field names by name, and a
    /// `Tuple` or `Array` of another length than the struct's is an error.
    fn deserialize_struct<V: Visitor<'de>>(
        self,
        name: &'static str,
        fields: &'static [&'static str],
        v: V,
    ) -> Result<V::Value, DeError> {
        let (mut items, names) = match elements(self.0) {
            Ok(x) => x,
            Err(x) => return ValueDe(x).visit(v),
        };
        if items.len() != fields.len() {
            return Err(struct_length(name, items.len(), fields));
        }
        match Order::of(&names, fields) {
            Order::Position => {}
            Order::Names(order) => {
                let mut take = |i: usize| std::mem::replace(&mut items[i], Value::Null);
                items = order.into_iter().map(&mut take).collect();
            }
            Order::Moved(i) => {
                let tuple = format!("a Tuple of elements {}", names.join(", "));
                return Err(moved_field(name, fields[i], tuple));
            }
        }
        v.visit_seq(sequence(items))
    }

    forward_to_deserialize_any! {
        char str string unit unit_struct enum identifier ignored_any
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn path(p: &str) -> Path<'_> {
        (p.split('.').map(Cow::Borrowed).collect(), Some(Inner::Null))
    }

    #[test]
    fn json_paths_that_do_not_nest_are_errors() {
        let Err(twice) = nest(&mut [path("a"), path("a"), path("b")], 0) else {
            panic!("nested")
        };
        assert!(
            twice.to_string().contains("path `a` is in the row twice"),
            "{twice}"
        );
        let Err(both) = nest(&mut [path("x.a"), path("x.a.b")], 0) else {
            panic!("nested")
        };
        assert!(
            both.to_string()
                .contains("path `x.a` holds a value and also nested paths"),
            "{both}"
        );
        let Ok(ok) = nest(&mut [path("a.b"), path("a.c"), path("d")], 0) else {
            panic!("not nested")
        };
        assert_eq!(ok.len(), 2);
    }

    #[test]
    fn string_bytes_read_only_into_u8_elements() {
        let mut s = Str::new();
        s.push(b"ab");
        let col = AnyColumn::Str(s);
        let cell = || Cell { col: &col, row: 0 };
        assert_eq!(Vec::<u8>::deserialize(cell()).unwrap(), b"ab");
        let e = Vec::<u16>::deserialize(cell()).unwrap_err();
        assert!(matches!(e.0, Error::Schema { .. }), "{e}");
        assert!(Vec::<i64>::deserialize(cell()).is_err());
    }
}
