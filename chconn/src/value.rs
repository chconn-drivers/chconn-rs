//! [`Value`]: any value a row field can hold, for columns whose type is only
//! known per row (`Variant`, `Dynamic`, `JSON`) or not at all.

use std::fmt;

use serde::de::{
    self, Deserialize, Deserializer, EnumAccess, MapAccess, SeqAccess, VariantAccess, Visitor,
};
use serde::ser::{Serialize, SerializeMap, SerializeSeq, SerializeTuple, Serializer};

use crate::types::{I256, U256};

/// The newtype struct a [`Value`] asks to read: a column of this crate
/// gives an `Int256` or `UInt256` value as an enum of [`I256_NAME`] or
/// [`U256_NAME`] holding its bytes, where any other field reads the bytes
/// alone. Any other deserializer reads it as the value inside.
pub(crate) const VALUE_NAME: &str = "\0chconn::Value";
/// The struct, and its only field, that a `serde_json::Number` is written as,
/// and some numbers read as, with its text, when a crate of the program turns
/// on `arbitrary_precision`.
pub(crate) const JSON_NUMBER: &str = "$serde_json::private::Number";
/// As [`JSON_NUMBER`], for a `serde_json::value::RawValue`.
pub(crate) const JSON_RAW: &str = "$serde_json::private::RawValue";

/// The number that a [`JSON_NUMBER`] has the text of, of the type that
/// `serde_json` gives it without that feature; but an integer beyond 64 bits is
/// one of 128 bits and not a float. `None` when no type holds it.
pub(crate) fn json_number(text: &str) -> Option<Value> {
    if text == "-0" || text.contains(['.', 'e', 'E']) {
        let float = text.parse().ok().filter(|v: &f64| v.is_finite());
        return float.map(Value::F64);
    }
    let unsigned = text.parse().map(Value::U64).ok();
    unsigned
        .or_else(|| text.parse().map(Value::I64).ok())
        .or_else(|| text.parse().map(Value::I128).ok())
        .or_else(|| text.parse().map(Value::U128).ok())
}

/// The newtype struct [`Value::I256`] is written as (around its bytes), and
/// the enum variant it is read from.
pub(crate) const I256_NAME: &str = "\0chconn::I256";
/// As [`I256_NAME`], for [`Value::U256`].
pub(crate) const U256_NAME: &str = "\0chconn::U256";
/// The newtype struct a [`Value::Object`] is written as (around a map), so
/// that a `Tuple` column takes it as a struct.
pub(crate) const OBJECT_NAME: &str = "\0chconn::Object";
/// As [`OBJECT_NAME`], for an object collected from a struct.
pub(crate) const STRUCT_NAME: &str = "\0chconn::Struct";
/// As [`STRUCT_NAME`], for a struct with a skipped field.
pub(crate) const PARTIAL_NAME: &str = "\0chconn::Partial";

/// What a time column counts, since 1970 or midnight.
#[doc(hidden)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unit {
    /// Days: `Date` and `Date32`.
    Days,
    /// Ticks of `DateTime64` with this precision; `DateTime` is 0.
    DateTime(u8),
    /// Ticks of `Time64` with this precision; `Time` is 0.
    Time(u8),
}

/// The newtype struct each time helper of [`crate::serde`] writes and reads
/// its integer as, so that a column of another unit refuses it.
const UNITS: [(&str, Unit); 9] = [
    ("\0chconn::Date", Unit::Days),
    ("\0chconn::DateTime64(0)", Unit::DateTime(0)),
    ("\0chconn::DateTime64(3)", Unit::DateTime(3)),
    ("\0chconn::DateTime64(6)", Unit::DateTime(6)),
    ("\0chconn::DateTime64(9)", Unit::DateTime(9)),
    ("\0chconn::Time64(0)", Unit::Time(0)),
    ("\0chconn::Time64(3)", Unit::Time(3)),
    ("\0chconn::Time64(6)", Unit::Time(6)),
    ("\0chconn::Time64(9)", Unit::Time(9)),
];

impl Unit {
    /// The unit of a helper, by the name of its newtype struct.
    pub(crate) fn named(name: &str) -> Option<Unit> {
        if !name.starts_with('\0') {
            return None;
        }
        UNITS.iter().find(|(n, _)| *n == name).map(|&(_, u)| u)
    }

    fn name(self) -> &'static str {
        let unit = UNITS.iter().find(|&&(_, u)| u == self);
        unit.expect("the unit of a helper").0
    }
}

impl fmt::Display for Unit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Unit::Days => f.write_str("Date or Date32"),
            Unit::DateTime(0) => f.write_str("DateTime or DateTime64(0)"),
            Unit::DateTime(p) => write!(f, "DateTime64({p})"),
            Unit::Time(0) => f.write_str("Time or Time64(0)"),
            Unit::Time(p) => write!(f, "Time64({p})"),
        }
    }
}

/// What a collected object was ([`OBJECT_NAME`] for a [`Value`]), and its own
/// entries: one more, the last, has that as its name, but may be left out for
/// a [`Value`] whose own last entry has no such name.
pub(crate) fn origin(o: &[(String, Value)]) -> (&'static str, &[(String, Value)]) {
    if let Some(((last, _), rest)) = o.split_last() {
        for name in [OBJECT_NAME, STRUCT_NAME, PARTIAL_NAME] {
            if last == name {
                return (name, rest);
            }
        }
    }
    (OBJECT_NAME, o)
}

/// The entries of an object, written as a map.
struct Entries<'a>(&'a [(String, Value)], bool);

impl Serialize for Entries<'_> {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        let mut m = s.serialize_map(Some(self.0.len()))?;
        for (k, x) in self.0 {
            m.serialize_entry(k, &Written(x, self.1))?;
        }
        m.end()
    }
}

/// Bytes, written as bytes.
struct Raw<'a>(&'a [u8]);

impl Serialize for Raw<'_> {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_bytes(self.0)
    }
}

/// A value of any column, read and written through serde.
///
/// Reading maps each value the column gives to a variant: a `String` to
/// [`String`](Value::String), a `FixedString`, `UUID`, `Int256` or
/// `UInt256` to [`Bytes`](Value::Bytes) (as a field of `Vec<u8>` reads
/// them), dates and times to their integers, an `Array` or `Tuple` to
/// [`Array`](Value::Array), NULL to [`Null`](Value::Null), and a `Map` or
/// `JSON` object to [`Object`](Value::Object) when every key is a string
/// (so an empty `Map` is an empty `Object`), else to [`Map`](Value::Map). A
/// `Bool` reads as [`Bool`](Value::Bool). [`Tuple`](Value::Tuple) is only
/// written: a `Tuple` column reads as an `Array`.
///
/// Writing makes the serde calls the variant stands for, so a value goes
/// back to a column of the type it was read from: any value but
/// [`Null`](Value::Null) as `Some` of itself (so a `Nullable` column takes
/// it too), [`Map`](Value::Map) and [`Object`](Value::Object) as maps (a
/// `Tuple` column takes an `Object` as a struct of its fields),
/// [`Tuple`](Value::Tuple) as a tuple, [`I256`](Value::I256) and
/// [`U256`](Value::U256) as their 32 bytes, which an `Int256` or `UInt256`
/// column takes.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub enum Value {
    Null,
    Bool(bool),
    I8(i8),
    I16(i16),
    I32(i32),
    I64(i64),
    I128(i128),
    U8(u8),
    U16(u16),
    U32(u32),
    U64(u64),
    U128(u128),
    I256(I256),
    U256(U256),
    F32(f32),
    F64(f64),
    String(String),
    Bytes(Vec<u8>),
    Array(Vec<Value>),
    Tuple(Vec<Value>),
    Map(Vec<(Value, Value)>),
    Object(Vec<(String, Value)>),
    /// Only inside this crate: the integer of a time, with its unit.
    #[doc(hidden)]
    Ticks(Unit, Box<Value>),
}

impl Serialize for Value {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        Written(self, false).serialize(s)
    }
}

/// A [`Value`] as it is written, and whether this crate collected it, so that
/// its objects have an [`origin`]: a caller's own have none.
pub(crate) struct Written<'a>(pub(crate) &'a Value, pub(crate) bool);

impl Serialize for Written<'_> {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        match self.0 {
            Value::Null => s.serialize_none(),
            v => s.serialize_some(&NotNull(v, self.1)),
        }
    }
}

/// A value other than NULL, as itself: [`Value`] writes it as `Some` of
/// this, so it goes to a `Nullable` column as well as to its inner type's.
struct NotNull<'a>(&'a Value, bool);

impl Serialize for NotNull<'_> {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        match self.0 {
            Value::Null => s.serialize_none(),
            Value::Bool(v) => s.serialize_bool(*v),
            Value::I8(v) => s.serialize_i8(*v),
            Value::I16(v) => s.serialize_i16(*v),
            Value::I32(v) => s.serialize_i32(*v),
            Value::I64(v) => s.serialize_i64(*v),
            Value::I128(v) => s.serialize_i128(*v),
            Value::U8(v) => s.serialize_u8(*v),
            Value::U16(v) => s.serialize_u16(*v),
            Value::U32(v) => s.serialize_u32(*v),
            Value::U64(v) => s.serialize_u64(*v),
            Value::U128(v) => s.serialize_u128(*v),
            Value::I256(v) => s.serialize_newtype_struct(I256_NAME, &Raw(&v.0)),
            Value::U256(v) => s.serialize_newtype_struct(U256_NAME, &Raw(&v.0)),
            Value::Ticks(unit, v) => s.serialize_newtype_struct(unit.name(), &NotNull(v, self.1)),
            Value::F32(v) => s.serialize_f32(*v),
            Value::F64(v) => s.serialize_f64(*v),
            Value::String(v) => s.serialize_str(v),
            Value::Bytes(v) => s.serialize_bytes(v),
            Value::Array(v) => {
                let mut seq = s.serialize_seq(Some(v.len()))?;
                for x in v {
                    seq.serialize_element(&Written(x, self.1))?;
                }
                seq.end()
            }
            Value::Tuple(v) => {
                let mut t = s.serialize_tuple(v.len())?;
                for x in v {
                    t.serialize_element(&Written(x, self.1))?;
                }
                t.end()
            }
            Value::Map(v) => {
                let mut m = s.serialize_map(Some(v.len()))?;
                for (k, x) in v {
                    m.serialize_entry(&Written(k, self.1), &Written(x, self.1))?;
                }
                m.end()
            }
            Value::Object(v) => {
                let (name, entries) = if self.1 {
                    origin(v)
                } else {
                    (OBJECT_NAME, &v[..])
                };
                s.serialize_newtype_struct(name, &Entries(entries, self.1))
            }
        }
    }
}

impl<'de> Deserialize<'de> for Value {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let text = d.is_human_readable();
        d.deserialize_newtype_struct(VALUE_NAME, ValueVisitor { text })
    }
}

struct ValueVisitor {
    /// The value comes from text, such as JSON, and not from a column.
    text: bool,
}

impl<'de> Visitor<'de> for ValueVisitor {
    type Value = Value;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("any value")
    }

    fn visit_bool<E>(self, v: bool) -> Result<Value, E> {
        Ok(Value::Bool(v))
    }

    fn visit_i8<E>(self, v: i8) -> Result<Value, E> {
        Ok(Value::I8(v))
    }

    fn visit_i16<E>(self, v: i16) -> Result<Value, E> {
        Ok(Value::I16(v))
    }

    fn visit_i32<E>(self, v: i32) -> Result<Value, E> {
        Ok(Value::I32(v))
    }

    fn visit_i64<E>(self, v: i64) -> Result<Value, E> {
        Ok(Value::I64(v))
    }

    fn visit_i128<E>(self, v: i128) -> Result<Value, E> {
        Ok(Value::I128(v))
    }

    fn visit_u8<E>(self, v: u8) -> Result<Value, E> {
        Ok(Value::U8(v))
    }

    fn visit_u16<E>(self, v: u16) -> Result<Value, E> {
        Ok(Value::U16(v))
    }

    fn visit_u32<E>(self, v: u32) -> Result<Value, E> {
        Ok(Value::U32(v))
    }

    fn visit_u64<E>(self, v: u64) -> Result<Value, E> {
        Ok(Value::U64(v))
    }

    fn visit_u128<E>(self, v: u128) -> Result<Value, E> {
        Ok(Value::U128(v))
    }

    fn visit_f32<E>(self, v: f32) -> Result<Value, E> {
        Ok(Value::F32(v))
    }

    fn visit_f64<E>(self, v: f64) -> Result<Value, E> {
        Ok(Value::F64(v))
    }

    fn visit_char<E>(self, v: char) -> Result<Value, E> {
        Ok(Value::String(v.into()))
    }

    fn visit_str<E>(self, v: &str) -> Result<Value, E> {
        Ok(Value::String(v.into()))
    }

    fn visit_string<E>(self, v: String) -> Result<Value, E> {
        Ok(Value::String(v))
    }

    fn visit_bytes<E>(self, v: &[u8]) -> Result<Value, E> {
        Ok(Value::Bytes(v.into()))
    }

    fn visit_byte_buf<E>(self, v: Vec<u8>) -> Result<Value, E> {
        Ok(Value::Bytes(v))
    }

    fn visit_none<E>(self) -> Result<Value, E> {
        Ok(Value::Null)
    }

    fn visit_unit<E>(self) -> Result<Value, E> {
        Ok(Value::Null)
    }

    fn visit_some<D: Deserializer<'de>>(self, d: D) -> Result<Value, D::Error> {
        Value::deserialize(d)
    }

    fn visit_newtype_struct<D: Deserializer<'de>>(self, d: D) -> Result<Value, D::Error> {
        d.deserialize_any(self)
    }

    /// An `Int256` or `UInt256` value (see [`VALUE_NAME`]).
    fn visit_enum<A: EnumAccess<'de>>(self, a: A) -> Result<Value, A::Error> {
        let (tag, v): (String, _) = a.variant()?;
        let bytes = v.newtype_variant_seed(BytesSeed)?;
        let wide = <[u8; 32]>::try_from(bytes.as_slice())
            .map_err(|_| de::Error::invalid_length(bytes.len(), &"32 bytes"))?;
        match tag.as_str() {
            I256_NAME => Ok(Value::I256(I256(wide))),
            U256_NAME => Ok(Value::U256(U256(wide))),
            _ => Err(de::Error::unknown_variant(&tag, &[I256_NAME, U256_NAME])),
        }
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut a: A) -> Result<Value, A::Error> {
        // Not sized by the hint: it comes from the input.
        let mut v = Vec::new();
        while let Some(x) = a.next_element()? {
            v.push(x);
        }
        Ok(Value::Array(v))
    }

    fn visit_map<A: MapAccess<'de>>(self, mut a: A) -> Result<Value, A::Error> {
        let mut v: Vec<(Value, Value)> = Vec::new();
        while let Some(e) = a.next_entry()? {
            v.push(e);
        }
        if let [(Value::String(name), Value::String(text))] = &v[..]
            && self.text
            && name == JSON_NUMBER
        {
            return json_number(text)
                .ok_or_else(|| de::Error::custom(format_args!("{text} is out of range")));
        }
        if v.iter().all(|(k, _)| matches!(k, Value::String(_))) {
            let object = v.into_iter().map(|(k, x)| match k {
                Value::String(k) => (k, x),
                _ => unreachable!("every key is a string"),
            });
            return Ok(Value::Object(object.collect()));
        }
        Ok(Value::Map(v))
    }
}

/// Reads bytes.
struct BytesSeed;

impl<'de> de::DeserializeSeed<'de> for BytesSeed {
    type Value = Vec<u8>;

    fn deserialize<D: Deserializer<'de>>(self, d: D) -> Result<Vec<u8>, D::Error> {
        d.deserialize_byte_buf(BytesSeed)
    }
}

impl<'de> Visitor<'de> for BytesSeed {
    type Value = Vec<u8>;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("bytes")
    }

    fn visit_bytes<E>(self, v: &[u8]) -> Result<Vec<u8>, E> {
        Ok(v.into())
    }

    fn visit_byte_buf<E>(self, v: Vec<u8>) -> Result<Vec<u8>, E> {
        Ok(v)
    }
}
