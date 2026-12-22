//! Value types for ClickHouse columns Rust has no native scalar for.

use std::cmp::Ordering;
use std::fmt;
use std::str::FromStr;

use bytemuck::{Pod, Zeroable};
use serde::de::{self, Deserialize, Deserializer, SeqAccess, Visitor};
use serde::{Serialize, Serializer};

/// A value that does not fit the target type.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OutOfRange;

impl fmt::Display for OutOfRange {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("value out of range")
    }
}

impl std::error::Error for OutOfRange {}

/// Why a decimal string is not a 256-bit integer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum ParseWideIntError {
    /// No digits.
    Empty,
    /// A character that is not a decimal digit (a leading `-` is also invalid for `U256`).
    InvalidDigit,
    /// More than 256 bits.
    OutOfRange,
}

impl fmt::Display for ParseWideIntError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Empty => "cannot parse an integer from an empty string",
            Self::InvalidDigit => "invalid digit in integer",
            Self::OutOfRange => "integer out of range for 256 bits",
        })
    }
}

impl std::error::Error for ParseWideIntError {}

type Limbs = [u64; 4];

fn to_limbs(b: &[u8; 32]) -> Limbs {
    std::array::from_fn(|i| u64::from_le_bytes(b[i * 8..i * 8 + 8].try_into().unwrap()))
}

fn from_limbs(l: Limbs) -> [u8; 32] {
    let mut b = [0u8; 32];
    for (i, x) in l.iter().enumerate() {
        b[i * 8..i * 8 + 8].copy_from_slice(&x.to_le_bytes());
    }
    b
}

fn negate(l: Limbs) -> Limbs {
    let mut out = [0u64; 4];
    let mut carry = true;
    for i in 0..4 {
        let (v, c) = (!l[i]).overflowing_add(u64::from(carry));
        out[i] = v;
        carry = c;
    }
    out
}

/// Divides in place, returning the remainder.
fn divmod_small(l: &mut Limbs, d: u64) -> u64 {
    let mut rem = 0u128;
    for x in l.iter_mut().rev() {
        let cur = (rem << 64) | u128::from(*x);
        *x = (cur / u128::from(d)) as u64;
        rem = cur % u128::from(d);
    }
    rem as u64
}

/// `l = l * m + a`; false on overflow past 256 bits.
fn mul_add_small(l: &mut Limbs, m: u64, a: u64) -> bool {
    let mut carry = u128::from(a);
    for x in l.iter_mut() {
        let cur = u128::from(*x) * u128::from(m) + carry;
        *x = cur as u64;
        carry = cur >> 64;
    }
    carry == 0
}

fn write_magnitude(mut l: Limbs, negative: bool, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    const CHUNK: u64 = 10_000_000_000_000_000_000;
    let mut chunks = Vec::with_capacity(5);
    while l != [0; 4] {
        chunks.push(divmod_small(&mut l, CHUNK));
    }
    let mut s = String::with_capacity(80);
    if negative {
        s.push('-');
    }
    match chunks.pop() {
        None => s.push('0'),
        Some(first) => {
            s.push_str(&first.to_string());
            for c in chunks.iter().rev() {
                s.push_str(&format!("{c:019}"));
            }
        }
    }
    f.pad_integral(!negative, "", s.trim_start_matches('-'))
}

fn parse_magnitude(digits: &str) -> Result<Limbs, ParseWideIntError> {
    if digits.is_empty() {
        return Err(ParseWideIntError::Empty);
    }
    let mut l = [0u64; 4];
    for c in digits.bytes() {
        if !c.is_ascii_digit() {
            return Err(ParseWideIntError::InvalidDigit);
        }
        if !mul_add_small(&mut l, 10, u64::from(c - b'0')) {
            return Err(ParseWideIntError::OutOfRange);
        }
    }
    Ok(l)
}

const SIGN: u64 = 1 << 63;

/// A signed 256-bit integer, little-endian two's complement (`Int256`).
#[derive(Clone, Copy, PartialEq, Eq, Hash, Pod, Zeroable)]
#[repr(transparent)]
pub struct I256(pub [u8; 32]);

/// An unsigned 256-bit integer, little-endian (`UInt256`).
#[derive(Clone, Copy, PartialEq, Eq, Hash, Pod, Zeroable)]
#[repr(transparent)]
pub struct U256(pub [u8; 32]);

impl I256 {
    /// -2^255.
    pub const MIN: Self = {
        let mut b = [0u8; 32];
        b[31] = 0x80;
        Self(b)
    };
    /// 2^255 - 1.
    pub const MAX: Self = {
        let mut b = [0xffu8; 32];
        b[31] = 0x7f;
        Self(b)
    };
}

impl U256 {
    /// 2^256 - 1.
    pub const MAX: Self = Self([0xff; 32]);
}

impl Ord for I256 {
    fn cmp(&self, other: &Self) -> Ordering {
        let (a, b) = (to_limbs(&self.0), to_limbs(&other.0));
        (a[3] ^ SIGN)
            .cmp(&(b[3] ^ SIGN))
            .then(a[2].cmp(&b[2]))
            .then(a[1].cmp(&b[1]))
            .then(a[0].cmp(&b[0]))
    }
}

impl PartialOrd for I256 {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for U256 {
    fn cmp(&self, other: &Self) -> Ordering {
        let (a, b) = (to_limbs(&self.0), to_limbs(&other.0));
        a[3].cmp(&b[3])
            .then(a[2].cmp(&b[2]))
            .then(a[1].cmp(&b[1]))
            .then(a[0].cmp(&b[0]))
    }
}

impl PartialOrd for U256 {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl From<i128> for I256 {
    fn from(v: i128) -> Self {
        let mut b = if v < 0 { [0xff; 32] } else { [0; 32] };
        b[..16].copy_from_slice(&v.to_le_bytes());
        Self(b)
    }
}

impl From<u128> for U256 {
    fn from(v: u128) -> Self {
        let mut b = [0; 32];
        b[..16].copy_from_slice(&v.to_le_bytes());
        Self(b)
    }
}

impl TryFrom<I256> for i128 {
    type Error = OutOfRange;

    fn try_from(v: I256) -> Result<i128, OutOfRange> {
        let ext = if v.0[15] & 0x80 != 0 { 0xff } else { 0 };
        if v.0[16..].iter().any(|&b| b != ext) {
            return Err(OutOfRange);
        }
        Ok(i128::from_le_bytes(v.0[..16].try_into().unwrap()))
    }
}

impl fmt::Display for I256 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let l = to_limbs(&self.0);
        if l[3] & SIGN != 0 {
            write_magnitude(negate(l), true, f)
        } else {
            write_magnitude(l, false, f)
        }
    }
}

impl fmt::Display for U256 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write_magnitude(to_limbs(&self.0), false, f)
    }
}

impl fmt::Debug for I256 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "I256({self})")
    }
}

impl fmt::Debug for U256 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "U256({self})")
    }
}

impl FromStr for I256 {
    type Err = ParseWideIntError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let (negative, digits) = match s.strip_prefix('-') {
            Some(d) => (true, d),
            None => (false, s),
        };
        let mag = parse_magnitude(digits)?;
        // The magnitude may reach 2^255 only for the minimum.
        let limit = if negative { SIGN } else { SIGN - 1 };
        let over = mag[3] > limit || (negative && mag[3] == SIGN && mag[..3] != [0; 3]);
        if over {
            return Err(ParseWideIntError::OutOfRange);
        }
        Ok(Self(from_limbs(if negative { negate(mag) } else { mag })))
    }
}

impl FromStr for U256 {
    type Err = ParseWideIntError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Ok(Self(from_limbs(parse_magnitude(s)?)))
    }
}

macro_rules! wide_serde {
    ($t:ident, $visitor:ident) => {
        impl Serialize for $t {
            fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
                s.serialize_bytes(&self.0)
            }
        }

        struct $visitor;

        impl<'de> Visitor<'de> for $visitor {
            type Value = $t;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("32 bytes")
            }

            fn visit_bytes<E: de::Error>(self, v: &[u8]) -> Result<$t, E> {
                <[u8; 32]>::try_from(v)
                    .map($t)
                    .map_err(|_| E::invalid_length(v.len(), &self))
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<$t, A::Error> {
                let mut b = [0u8; 32];
                for (i, slot) in b.iter_mut().enumerate() {
                    *slot = seq
                        .next_element()?
                        .ok_or_else(|| de::Error::invalid_length(i, &self))?;
                }
                if seq.next_element::<u8>()?.is_some() {
                    return Err(de::Error::invalid_length(33, &self));
                }
                Ok($t(b))
            }
        }

        impl<'de> Deserialize<'de> for $t {
            fn deserialize<D: Deserializer<'de>>(d: D) -> Result<$t, D::Error> {
                d.deserialize_bytes($visitor)
            }
        }
    };
}

wide_serde!(I256, I256Visitor);
wide_serde!(U256, U256Visitor);

/// BFloat16: the upper 16 bits of an `f32`. Equality and hashing compare bits.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Default, Pod, Zeroable)]
#[repr(transparent)]
pub struct Bf16(pub u16);

impl Bf16 {
    /// Keeps the upper 16 bits, as the server's `toBFloat16` does (no rounding).
    /// The one deviation: a signalling NaN stays a NaN here, where the server
    /// turns it into +Inf.
    pub fn from_f32(v: f32) -> Self {
        let b = v.to_bits();
        if v.is_nan() {
            return Self((b >> 16) as u16 | 0x0040);
        }
        Self((b >> 16) as u16)
    }

    pub fn to_f32(self) -> f32 {
        f32::from_bits(u32::from(self.0) << 16)
    }
}

impl From<Bf16> for f32 {
    fn from(v: Bf16) -> f32 {
        v.to_f32()
    }
}

impl fmt::Display for Bf16 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.to_f32(), f)
    }
}
