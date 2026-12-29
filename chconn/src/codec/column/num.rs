//! Fixed-width numeric columns: one bulk copy each way.

use super::kinds::{Budget, Pick};
use super::{BadEnum, Column, fit};
use crate::codec::reader::Reader;
use crate::codec::types::ChType;
use crate::error::{DecodeError, Error};
use crate::types::{Bf16, I256, U256};
use crate::value::Unit;

/// A scalar whose wire form is its little-endian bytes.
pub trait FixedWidth: bytemuck::Pod + Send + Sync {
    /// Whether its bytes in memory are in the machine's order; if not, they
    /// are little-endian on every machine.
    const NATIVE_ORDER: bool = true;

    /// Whether a column of this scalar can hold the server type `t`.
    fn accepts(t: &ChType) -> bool;
}

macro_rules! fixed_width {
    ($($t:ty => |$ty:ident| $pat:pat),* $(,)?) => {$(
        impl FixedWidth for $t {
            fn accepts($ty: &ChType) -> bool {
                matches!($ty, $pat)
            }
        }
    )*};
}

// Decimal storage width follows precision: <=9 i32, <=18 i64, <=38 i128, <=76 Int256.
fixed_width! {
    i8 => |t| ChType::Int8 | ChType::Enum8(_),
    u8 => |t| ChType::UInt8 | ChType::Bool,
    i16 => |t| ChType::Int16 | ChType::Enum16(_),
    u16 => |t| ChType::UInt16 | ChType::Date,
    i32 => |t| ChType::Int32 | ChType::Date32 | ChType::Decimal(..=9, _) | ChType::Time,
    u32 => |t| ChType::UInt32 | ChType::DateTime(_) | ChType::Ipv4,
    i64 => |t| ChType::Int64 | ChType::DateTime64(..)
        | ChType::Decimal(10..=18, _)
        | ChType::Time64(..=9)
        | ChType::Interval(_),
    u64 => |t| ChType::UInt64,
    i128 => |t| ChType::Int128 | ChType::Decimal(19..=38, _),
    u128 => |t| ChType::UInt128,
    Bf16 => |t| ChType::BFloat16,
    f32 => |t| ChType::Float32,
    f64 => |t| ChType::Float64,
}

impl FixedWidth for I256 {
    const NATIVE_ORDER: bool = false;

    fn accepts(t: &ChType) -> bool {
        matches!(t, ChType::Int256 | ChType::Decimal(39..=76, _))
    }
}

impl FixedWidth for U256 {
    const NATIVE_ORDER: bool = false;

    fn accepts(t: &ChType) -> bool {
        matches!(t, ChType::UInt256)
    }
}

/// Appends the little-endian bytes of `x`.
#[inline]
pub(super) fn put_le<T: FixedWidth>(x: &T, w: &mut Vec<u8>) {
    let start = w.len();
    w.extend_from_slice(bytemuck::bytes_of(x));
    if cfg!(target_endian = "big") && T::NATIVE_ORDER {
        w[start..].reverse();
    }
}

/// The numbers of an Enum: a bit for each from the lowest on.
struct EnumSet {
    min: i16,
    bits: Vec<u64>,
}

impl EnumSet {
    fn of<N: Copy + Into<i16>>(values: &[(String, N)]) -> Self {
        let numbers = || values.iter().map(|&(_, x)| x.into());
        let mut set = Self {
            min: numbers().min().unwrap_or(0),
            bits: Vec::new(),
        };
        for x in numbers() {
            let i = set.index(x);
            if set.bits.len() <= i / 64 {
                set.bits.resize(i / 64 + 1, 0);
            }
            set.bits[i / 64] |= 1 << (i % 64);
        }
        set
    }

    /// The bit of `x`: one below `min` wraps, so each number has its own.
    fn index(&self, x: i16) -> usize {
        usize::from(x.wrapping_sub(self.min) as u16)
    }

    fn has(&self, x: i16) -> bool {
        let i = self.index(x);
        self.bits
            .get(i / 64)
            .is_some_and(|b| b >> (i % 64) & 1 != 0)
    }

    /// [`Column::check_values`] for the `values` of an Enum `t`.
    fn check<N: Copy + Into<i16>>(
        &self,
        values: &[N],
        t: &ChType,
        bad: &mut BadEnum<'_>,
    ) -> Result<(), Error> {
        for (row, &x) in values.iter().enumerate() {
            if !self.has(x.into()) {
                bad(row, x.into(), t)?;
            }
        }
        Ok(())
    }
}

/// A column of fixed-width scalars.
#[derive(Debug, Clone, Default)]
pub struct Num<T: FixedWidth> {
    pub(super) v: Vec<T>,
    /// The default of an Enum, for others `None`: 0.
    default: Option<T>,
    /// The numbers of an Enum, sorted, for a column made for its type.
    numbers: Option<Box<[T]>>,
    /// What the integers of a time column count.
    pub(super) unit: Option<Unit>,
}

impl<T: FixedWidth> Num<T> {
    pub fn new() -> Self {
        Self {
            v: Vec::new(),
            default: None,
            numbers: None,
            unit: None,
        }
    }

    pub(super) fn set_default(&mut self, default: Option<T>) {
        self.default = default;
    }

    pub(super) fn of_enum(values: &[(String, T)]) -> Self
    where
        T: Ord,
    {
        let mut numbers: Box<[T]> = values.iter().map(|&(_, x)| x).collect();
        numbers.sort_unstable();
        Self {
            default: numbers.first().copied(),
            numbers: Some(numbers),
            ..Self::new()
        }
    }

    /// Whether `x` is a number of the Enum the column was made for, or it was
    /// made for none.
    pub(crate) fn allows(&self, x: T) -> bool
    where
        T: Ord,
    {
        let numbers = self.numbers.as_ref();
        numbers.is_none_or(|n| n.binary_search(&x).is_ok())
    }

    pub(super) fn with_unit(unit: Unit) -> Self {
        Self {
            unit: Some(unit),
            ..Self::new()
        }
    }

    pub fn values(&self) -> &[T] {
        &self.v
    }

    /// The values, taking the column's allocation.
    pub fn into_values(self) -> Vec<T> {
        self.v
    }

    pub fn values_mut(&mut self) -> &mut [T] {
        &mut self.v
    }

    pub fn push(&mut self, x: T) {
        self.v.push(x);
    }

    pub fn extend_from_slice(&mut self, xs: &[T]) {
        self.v.extend_from_slice(xs);
    }
}

#[allow(private_interfaces)]
impl<T: FixedWidth> Column for Num<T> {
    fn read(&mut self, r: &mut Reader<'_>, rows: usize) -> Result<(), DecodeError> {
        let width = size_of::<T>();
        let Some(n) = rows.checked_mul(width) else {
            return Err(DecodeError::Corrupt("row count × width overflows".into()));
        };
        let src = r.bytes(n)?;
        fit(&mut self.v, rows);
        self.v.reserve(rows);
        // SAFETY: `reserve` made room for `rows` elements, and `copy_nonoverlapping`
        // writes all `n = rows * size_of::<T>()` bytes of them: `src` is exactly
        // `n` bytes and cannot overlap the vector's own buffer. `T: Pod`, so every
        // byte pattern is a valid `T` and `u8` writes need no alignment.
        #[allow(unsafe_code)]
        unsafe {
            std::ptr::copy_nonoverlapping(src.as_ptr(), self.v.as_mut_ptr().cast::<u8>(), n);
            self.v.set_len(rows);
        }
        if cfg!(target_endian = "big") && T::NATIVE_ORDER {
            bytemuck::cast_slice_mut::<T, u8>(&mut self.v[..])
                .chunks_exact_mut(width)
                .for_each(<[u8]>::reverse);
        }
        Ok(())
    }

    fn write(&self, w: &mut Vec<u8>) {
        if cfg!(target_endian = "big") {
            self.v.iter().for_each(|x| put_le(x, w));
        } else {
            w.extend_from_slice(bytemuck::cast_slice(&self.v));
        }
    }

    fn push_default(&mut self) {
        self.v.push(self.default.unwrap_or(T::zeroed()));
    }

    fn push_zero(&mut self) {
        self.v.push(T::zeroed());
    }

    fn dict_bytes(&self, k: usize) -> Option<&[u8]> {
        Some(bytemuck::bytes_of(&self.v[k]))
    }

    fn len(&self) -> usize {
        self.v.len()
    }

    fn clear(&mut self) {
        self.v.clear();
    }

    fn truncate(&mut self, rows: usize) {
        self.v.truncate(rows);
    }

    fn encoded_len(&self) -> usize {
        self.v.len() * size_of::<T>()
    }

    fn take_rows(&mut self, pick: &Pick<'_>, budget: &mut Budget) -> Result<(), DecodeError> {
        budget.charge(pick.len().saturating_mul(size_of::<T>()))?;
        self.v = pick.gather(&self.v);
        Ok(())
    }

    fn check_values(&self, t: &ChType, bad: &mut BadEnum<'_>) -> Result<(), Error> {
        // The casts are of `T` to itself: these are the types it accepts.
        match &*t.resolved() {
            t @ ChType::Enum8(e) => {
                EnumSet::of(e).check(bytemuck::cast_slice::<T, i8>(&self.v), t, bad)
            }
            t @ ChType::Enum16(e) => {
                EnumSet::of(e).check(bytemuck::cast_slice::<T, i16>(&self.v), t, bad)
            }
            _ => Ok(()),
        }
    }

    fn accepts(&self, t: &ChType) -> bool {
        T::accepts(&t.resolved())
    }

    fn type_name(&self) -> String {
        format!("Num<{}>", std::any::type_name::<T>())
    }
}
