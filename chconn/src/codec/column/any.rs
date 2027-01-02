//! [`AnyColumn`]: a column picked at run time from a server-declared type.

use super::kinds::{Budget, Kinds, Pick};
use super::{
    AggregateState, Array, BadEnum, Column, Dynamic, FixedStr, Json, LowCardinality, Map, Nothing,
    Nullable, Num, Str, StrLayout, Tuple, Uuid, Variant,
};
use crate::codec::reader::Reader;
use crate::codec::types::ChType;
use crate::error::{DecodeError, Error};
use crate::types::{Bf16, I256, U256};
use crate::value::Unit;

/// Any supported column. Build one with [`AnyColumn::for_type`].
#[derive(Debug, Clone)]
#[non_exhaustive]
pub enum AnyColumn {
    I8(Num<i8>),
    U8(Num<u8>),
    /// `Bool`: a `UInt8` of 0 or 1 on the wire, read as a bool. (A `Bool`
    /// column used to be [`U8`](AnyColumn::U8); match this variant for it.)
    Bool(Num<u8>),
    I16(Num<i16>),
    U16(Num<u16>),
    I32(Num<i32>),
    U32(Num<u32>),
    I64(Num<i64>),
    U64(Num<u64>),
    I128(Num<i128>),
    U128(Num<u128>),
    I256(Num<I256>),
    U256(Num<U256>),
    Bf16(Num<Bf16>),
    F32(Num<f32>),
    F64(Num<f64>),
    Str(Str),
    FixedStr(FixedStr),
    Uuid(Uuid),
    Nothing(Nothing),
    Nullable(Box<Nullable<AnyColumn>>),
    LowCardinality(Box<LowCardinality<AnyColumn>>),
    Array(Box<Array<AnyColumn>>),
    Map(Box<Map<AnyColumn, AnyColumn>>),
    Tuple(Box<Tuple<Vec<AnyColumn>>>),
    Variant(Box<Variant>),
    Dynamic(Box<Dynamic>),
    Json(Box<Json>),
    AggregateState(AggregateState),
}

impl AnyColumn {
    /// An empty column for the server type `t`; [`Error::Unsupported`] when
    /// this version has no column for it, [`Error::Usage`] for `FixedString(0)`.
    pub fn for_type(t: &ChType) -> Result<AnyColumn, Error> {
        use ChType as T;
        Ok(match t {
            T::Int8 => Self::I8(Num::new()),
            T::Enum8(v) => Self::I8(Num::of_enum(v)),
            T::UInt8 => Self::U8(Num::new()),
            T::Bool => Self::Bool(Num::new()),
            T::Int16 => Self::I16(Num::new()),
            T::Enum16(v) => Self::I16(Num::of_enum(v)),
            T::UInt16 => Self::U16(Num::new()),
            T::Date => Self::U16(Num::with_unit(Unit::Days)),
            T::Int32 | T::Decimal(..=9, _) => Self::I32(Num::new()),
            T::Date32 => Self::I32(Num::with_unit(Unit::Days)),
            T::Time => Self::I32(Num::with_unit(Unit::Time(0))),
            T::UInt32 | T::Ipv4 => Self::U32(Num::new()),
            T::DateTime(_) => Self::U32(Num::with_unit(Unit::DateTime(0))),
            T::Time64(p) if *p > 9 => return Err(Error::Unsupported(t.to_string())),
            T::DateTime64(p, _) => Self::I64(Num::with_unit(Unit::DateTime(*p))),
            T::Time64(p) => Self::I64(Num::with_unit(Unit::Time(*p))),
            T::Int64 | T::Decimal(10..=18, _) | T::Interval(_) => Self::I64(Num::new()),
            T::UInt64 => Self::U64(Num::new()),
            T::Int128 | T::Decimal(19..=38, _) => Self::I128(Num::new()),
            T::UInt128 => Self::U128(Num::new()),
            T::Int256 | T::Decimal(39..=76, _) => Self::I256(Num::new()),
            T::UInt256 => Self::U256(Num::new()),
            T::BFloat16 => Self::Bf16(Num::new()),
            T::SimpleAggregateFunction(_, inner) => Self::for_type(inner)?,
            T::Float32 => Self::F32(Num::new()),
            T::Float64 => Self::F64(Num::new()),
            T::String => Self::Str(Str::new()),
            T::FixedString(0) => {
                return Err(Error::Usage("FixedString(0) is not supported".into()));
            }
            T::FixedString(n) => Self::FixedStr(FixedStr::new(*n)),
            T::Ipv6 => Self::FixedStr(FixedStr::new(16)),
            T::Uuid => Self::Uuid(Uuid::new()),
            T::Nothing => Self::Nothing(Nothing::new()),
            // The parser bounds nesting at 32, so this recursion is bounded.
            T::Nullable(i) => Self::Nullable(Box::new(Nullable::new(Self::for_type(i)?))),
            T::LowCardinality(i) => {
                Self::LowCardinality(Box::new(LowCardinality::new(Self::for_type(i)?)))
            }
            T::Array(i) => Self::Array(Box::new(Array::new(Self::for_type(i)?))),
            T::Map(k, v) => Self::Map(Box::new(Map::new(Self::for_type(k)?, Self::for_type(v)?))),
            T::Tuple(elems) if elems.is_empty() => return Err(Error::Unsupported(t.to_string())),
            T::Tuple(elems) => Self::Tuple(Box::new(Tuple::for_elements(elems)?)),
            T::Geo(k) => Self::for_type(&k.structure())?,
            T::Variant(members) => Self::Variant(Box::new(Variant::new(members)?)),
            T::Dynamic { max_types } => Self::Dynamic(Box::new(Dynamic::new(*max_types))),
            T::Json(p) => Self::Json(Box::new(Json::new(p)?)),
            T::Other(s) if s.starts_with("AggregateFunction(") => {
                Self::AggregateState(AggregateState::new(s)?)
            }
            other => return Err(Error::Unsupported(other.to_string())),
        })
    }

    /// The unit of a time column, or of the times in a `Nullable` or
    /// `LowCardinality` one.
    pub(crate) fn unit(&self) -> Option<Unit> {
        match self {
            Self::U16(c) => c.unit,
            Self::I32(c) => c.unit,
            Self::U32(c) => c.unit,
            Self::I64(c) => c.unit,
            Self::Nullable(c) => c.inner().unit(),
            Self::LowCardinality(c) => c.dict().unit(),
            _ => None,
        }
    }
}

/// The default of a type, for [`AnyColumn::set_default`].
#[derive(Debug, Clone)]
pub(super) enum TypeDefault {
    I8(Option<i8>),
    I16(Option<i16>),
    Tuple(Vec<TypeDefault>),
    /// Every column of the type has it.
    Same,
}

impl TypeDefault {
    pub(super) fn of(t: &ChType) -> Self {
        match t {
            ChType::SimpleAggregateFunction(_, t) => Self::of(t),
            ChType::Enum8(v) => Self::I8(lowest(v)),
            ChType::Enum16(v) => Self::I16(lowest(v)),
            ChType::Int8 => Self::I8(None),
            ChType::Int16 => Self::I16(None),
            ChType::Tuple(v) => Self::Tuple(v.iter().map(|(_, t)| Self::of(t)).collect()),
            _ => Self::Same,
        }
    }
}

impl AnyColumn {
    /// Gives a column that was put in the place of another the default of
    /// their type.
    pub(super) fn set_default(&mut self, default: &TypeDefault) {
        match (self, default) {
            (Self::I8(c), TypeDefault::I8(x)) => c.set_default(*x),
            (Self::I16(c), TypeDefault::I16(x)) => c.set_default(*x),
            (Self::Tuple(c), TypeDefault::Tuple(v)) => {
                let cols = c.columns_mut().iter_mut();
                cols.zip(v).for_each(|(c, x)| c.set_default(x));
            }
            _ => {}
        }
    }
}

/// An Enum's default, as the server's: its lowest value. A type that was not
/// parsed can have its values in any order.
fn lowest<T: Copy + Ord>(values: &[(String, T)]) -> Option<T> {
    values.iter().map(|(_, x)| *x).min()
}

macro_rules! each {
    ($self:expr, $c:ident => $body:expr) => {
        match $self {
            AnyColumn::I8($c) => $body,
            AnyColumn::U8($c) => $body,
            AnyColumn::Bool($c) => $body,
            AnyColumn::I16($c) => $body,
            AnyColumn::U16($c) => $body,
            AnyColumn::I32($c) => $body,
            AnyColumn::U32($c) => $body,
            AnyColumn::I64($c) => $body,
            AnyColumn::U64($c) => $body,
            AnyColumn::I128($c) => $body,
            AnyColumn::U128($c) => $body,
            AnyColumn::I256($c) => $body,
            AnyColumn::U256($c) => $body,
            AnyColumn::Bf16($c) => $body,
            AnyColumn::F32($c) => $body,
            AnyColumn::F64($c) => $body,
            AnyColumn::Str($c) => $body,
            AnyColumn::FixedStr($c) => $body,
            AnyColumn::Uuid($c) => $body,
            AnyColumn::Nothing($c) => $body,
            AnyColumn::Nullable($c) => $body,
            AnyColumn::LowCardinality($c) => $body,
            AnyColumn::Array($c) => $body,
            AnyColumn::Map($c) => $body,
            AnyColumn::Tuple($c) => $body,
            AnyColumn::Variant($c) => $body,
            AnyColumn::Dynamic($c) => $body,
            AnyColumn::Json($c) => $body,
            AnyColumn::AggregateState($c) => $body,
        }
    };
}

#[allow(private_interfaces)]
impl Column for AnyColumn {
    fn read_prefix(&mut self, r: &mut Reader<'_>) -> Result<(), DecodeError> {
        each!(self, c => c.read_prefix(r))
    }

    fn read(&mut self, r: &mut Reader<'_>, rows: usize) -> Result<(), DecodeError> {
        each!(self, c => c.read(r, rows))
    }

    fn read_more(&mut self, r: &mut Reader<'_>, rows: usize) -> Result<(), DecodeError> {
        each!(self, c => c.read_more(r, rows))
    }

    fn forget_more(&mut self) {
        each!(self, c => c.forget_more())
    }

    fn write_prefix(&self, w: &mut Vec<u8>) {
        each!(self, c => c.write_prefix(w))
    }

    fn set_layout(&mut self, layout: StrLayout) {
        each!(self, c => c.set_layout(layout))
    }

    fn write_layout(&self, w: &mut Vec<u8>, layout: StrLayout) {
        each!(self, c => c.write_layout(w, layout))
    }

    fn write(&self, w: &mut Vec<u8>) {
        each!(self, c => c.write(w))
    }

    fn read_dict(&mut self, r: &mut Reader<'_>, rows: usize) -> Result<(), DecodeError> {
        each!(self, c => c.read_dict(r, rows))
    }

    fn read_dict_more(&mut self, r: &mut Reader<'_>, rows: usize) -> Result<(), DecodeError> {
        each!(self, c => c.read_dict_more(r, rows))
    }

    fn write_dict(&self, w: &mut Vec<u8>) {
        each!(self, c => c.write_dict(w))
    }

    fn dict_bytes(&self, k: usize) -> Option<&[u8]> {
        each!(self, c => c.dict_bytes(k))
    }

    fn is_nullable(&self) -> bool {
        each!(self, c => c.is_nullable())
    }

    fn push_default(&mut self) {
        each!(self, c => c.push_default())
    }

    fn push_zero(&mut self) {
        each!(self, c => c.push_zero())
    }

    fn len(&self) -> usize {
        each!(self, c => c.len())
    }

    fn clear(&mut self) {
        each!(self, c => c.clear())
    }

    fn clear_for_more(&mut self) {
        each!(self, c => c.clear_for_more())
    }

    fn truncate(&mut self, rows: usize) {
        each!(self, c => c.truncate(rows))
    }

    fn consistent(&self) -> bool {
        each!(self, c => c.consistent())
    }

    fn check_write(&self, server: Option<(u64, u64)>) -> Result<(), Error> {
        each!(self, c => c.check_write(server))
    }

    fn check_values(&self, t: &ChType, bad: &mut BadEnum<'_>) -> Result<(), Error> {
        each!(self, c => c.check_values(t, bad))
    }

    fn encoded_len(&self) -> usize {
        each!(self, c => c.encoded_len())
    }

    fn accepts(&self, t: &ChType) -> bool {
        each!(self, c => c.accepts(&t.resolved()))
    }

    fn type_name(&self) -> String {
        each!(self, c => c.type_name())
    }

    fn set_kinds(&mut self, kinds: &Kinds) {
        each!(self, c => c.set_kinds(kinds))
    }

    fn read_sparse_values(
        &mut self,
        r: &mut Reader<'_>,
        rows: usize,
        more: bool,
    ) -> Result<(), DecodeError> {
        each!(self, c => c.read_sparse_values(r, rows, more))
    }

    fn expand_elements(&mut self, rows: usize, budget: &mut Budget) -> Result<(), DecodeError> {
        each!(self, c => c.expand_elements(rows, budget))
    }

    fn take_rows(&mut self, pick: &Pick<'_>, budget: &mut Budget) -> Result<(), DecodeError> {
        each!(self, c => c.take_rows(pick, budget))
    }
}
