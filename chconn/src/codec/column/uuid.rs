//! `UUID` column.

use super::kinds::{Budget, Pick};
use super::{Column, fit};
use crate::codec::reader::Reader;
use crate::codec::types::ChType;
use crate::error::DecodeError;

/// A `UUID` column. Wire form is two little-endian `u64`, high half first,
/// so each stored 16-byte row is the RFC 4122 bytes with each half reversed.
#[derive(Debug, Clone, Default)]
pub struct Uuid {
    pub(super) v: Vec<[u8; 16]>,
}

fn swap_halves(mut b: [u8; 16]) -> [u8; 16] {
    b[..8].reverse();
    b[8..].reverse();
    b
}

impl Uuid {
    pub fn new() -> Self {
        Self::default()
    }

    /// Row `i` in RFC 4122 byte order. Panics when `i >= len()`.
    pub fn get(&self, i: usize) -> [u8; 16] {
        swap_halves(self.v[i])
    }

    pub fn push(&mut self, id: [u8; 16]) {
        self.v.push(swap_halves(id));
    }
}

#[allow(private_interfaces)]
impl Column for Uuid {
    fn read(&mut self, r: &mut Reader<'_>, rows: usize) -> Result<(), DecodeError> {
        let Some(n) = rows.checked_mul(16) else {
            return Err(DecodeError::Corrupt("row count × width overflows".into()));
        };
        let src = r.bytes(n)?;
        fit(&mut self.v, rows);
        self.v.resize(rows, [0; 16]);
        bytemuck::cast_slice_mut::<[u8; 16], u8>(&mut self.v[..]).copy_from_slice(src);
        Ok(())
    }

    fn write(&self, w: &mut Vec<u8>) {
        w.extend_from_slice(bytemuck::cast_slice(&self.v));
    }

    fn push_default(&mut self) {
        self.v.push([0; 16]);
    }

    fn dict_bytes(&self, k: usize) -> Option<&[u8]> {
        Some(&self.v[k])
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
        self.v.len() * 16
    }

    fn take_rows(&mut self, pick: &Pick<'_>, budget: &mut Budget) -> Result<(), DecodeError> {
        budget.charge(pick.len().saturating_mul(16))?;
        self.v = pick.gather(&self.v);
        Ok(())
    }

    fn accepts(&self, t: &ChType) -> bool {
        matches!(&*t.resolved(), ChType::Uuid)
    }

    fn type_name(&self) -> String {
        "Uuid".into()
    }
}
