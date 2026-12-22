//! Fixed-width numeric columns: one bulk copy each way.

use super::kinds::{Budget, Pick};
use super::{Column, fit};
use crate::codec::reader::Reader;
use crate::codec::types::ChType;
use crate::error::DecodeError;
use crate::types::{Bf16, I256, U256};

/// A scalar whose wire form is its little-endian bytes.
pub trait FixedWidth: bytemuck::Pod + Send + Sync {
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
    I256 => |t| ChType::Int256 | ChType::Decimal(39..=76, _),
    U256 => |t| ChType::UInt256,
    Bf16 => |t| ChType::BFloat16,
    f32 => |t| ChType::Float32,
    f64 => |t| ChType::Float64,
}

/// A column of fixed-width scalars.
#[derive(Debug, Clone, Default)]
pub struct Num<T: FixedWidth> {
    pub(super) v: Vec<T>,
}

impl<T: FixedWidth> Num<T> {
    pub fn new() -> Self {
        Self { v: Vec::new() }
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
        #[cfg(target_endian = "big")]
        bytemuck::cast_slice_mut::<T, u8>(&mut self.v[..])
            .chunks_exact_mut(width)
            .for_each(<[u8]>::reverse);
        Ok(())
    }

    fn write(&self, w: &mut Vec<u8>) {
        #[cfg(target_endian = "little")]
        w.extend_from_slice(bytemuck::cast_slice(&self.v));
        #[cfg(target_endian = "big")]
        for x in &self.v {
            let start = w.len();
            w.extend_from_slice(bytemuck::bytes_of(x));
            w[start..].reverse();
        }
    }

    fn push_default(&mut self) {
        self.v.push(T::zeroed());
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

    fn accepts(&self, t: &ChType) -> bool {
        T::accepts(&t.resolved())
    }

    fn type_name(&self) -> String {
        format!("Num<{}>", std::any::type_name::<T>())
    }
}
