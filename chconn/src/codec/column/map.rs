//! `Map(K, V)`: on the wire an `Array(Tuple(K, V))`: cumulative `UInt64` end
//! offsets, then every key, then every value.

use std::ops::Range;

use super::array::row_of;
use super::kinds::{Budget, Pick, refund_runs, take_ranges};
use super::{BadEnum, Column, StrLayout, fit, read_part};
use crate::codec::reader::Reader;
use crate::codec::types::ChType;
use crate::error::{DecodeError, Error};

/// A `Map(K, V)` column.
#[derive(Debug, Clone, Default)]
pub struct Map<K: Column, V: Column> {
    ends: Vec<u64>,
    keys: K,
    values: V,
}

impl<K: Column, V: Column> Map<K, V> {
    pub fn new(keys: K, values: V) -> Self {
        Self {
            ends: Vec::new(),
            keys,
            values,
        }
    }

    /// The range of row `i`'s entries in [`keys`](Self::keys) and
    /// [`values`](Self::values). Panics when `i >= len()`.
    pub fn range(&self, i: usize) -> Range<usize> {
        let start = if i == 0 { 0 } else { self.ends[i - 1] };
        start as usize..self.ends[i] as usize
    }

    /// The keys of all rows, flattened.
    pub fn keys(&self) -> &K {
        &self.keys
    }

    /// The values of all rows, flattened.
    pub fn values(&self) -> &V {
        &self.values
    }

    /// The keys, for appending a row's entries before [`push_row`](Self::push_row).
    pub fn keys_mut(&mut self) -> &mut K {
        &mut self.keys
    }

    /// The values, for appending a row's entries before [`push_row`](Self::push_row).
    pub fn values_mut(&mut self) -> &mut V {
        &mut self.values
    }

    /// Closes a row of `len` entries, which the caller has just appended to
    /// both [`keys_mut`](Self::keys_mut) and [`values_mut`](Self::values_mut).
    ///
    /// # Panics
    ///
    /// When the keys or the values are not exactly `len` longer than they were
    /// at the end of the previous row.
    pub fn push_row(&mut self, len: usize) {
        let end = self.ends.last().map_or(0, |&e| e as usize) + len;
        assert!(
            self.keys.len() == end && self.values.len() == end,
            "Map::push_row({len}): expected {end} keys and values in all, found {} keys and {} values",
            self.keys.len(),
            self.values.len()
        );
        self.ends.push(end as u64);
    }
}

impl<K: Column, V: Column> Map<K, V> {
    /// [`Column::read`], or with `more` [`Column::read_more`].
    fn read_rows(
        &mut self,
        r: &mut Reader<'_>,
        rows: usize,
        more: bool,
    ) -> Result<(), DecodeError> {
        let Some(n) = rows.checked_mul(8) else {
            return Err(DecodeError::Corrupt("row count × width overflows".into()));
        };
        let src = r.bytes(n)?;
        fit(&mut self.ends, rows);
        self.ends.resize(rows, 0);
        let dst: &mut [u8] = bytemuck::cast_slice_mut(&mut self.ends[..]);
        dst.copy_from_slice(src);
        #[cfg(target_endian = "big")]
        dst.chunks_exact_mut(8).for_each(<[u8]>::reverse);
        if self.ends.windows(2).any(|w| w[0] > w[1]) {
            return Err(DecodeError::Corrupt(
                "map offsets are not non-decreasing".into(),
            ));
        }
        let last = self.ends.last().copied().unwrap_or(0);
        let entries = usize::try_from(last)
            .map_err(|_| DecodeError::Corrupt("map offset does not fit usize".into()))?;
        // Every key takes at least one byte (the parser rejects the one
        // zero-width type, FixedString(0)); don't let a claim outrun the input.
        if entries > r.remaining() {
            return Err(DecodeError::NeedMore(entries - r.remaining()));
        }
        read_part(&mut self.keys, r, entries, more)?;
        read_part(&mut self.values, r, entries, more)
    }
}

#[allow(private_interfaces)]
impl<K: Column, V: Column> Column for Map<K, V> {
    fn read_prefix(&mut self, r: &mut Reader<'_>) -> Result<(), DecodeError> {
        self.keys.read_prefix(r)?;
        self.values.read_prefix(r)
    }

    fn read(&mut self, r: &mut Reader<'_>, rows: usize) -> Result<(), DecodeError> {
        // Parts this read does not reach keep nothing for `clear_for_more`
        // or `read_more`.
        self.clear();
        self.forget_more();
        self.read_rows(r, rows, false)
    }

    fn read_more(&mut self, r: &mut Reader<'_>, rows: usize) -> Result<(), DecodeError> {
        self.read_rows(r, rows, true)
    }

    fn forget_more(&mut self) {
        self.keys.forget_more();
        self.values.forget_more();
    }

    fn write_prefix(&self, w: &mut Vec<u8>) {
        self.keys.write_prefix(w);
        self.values.write_prefix(w);
    }

    fn write(&self, w: &mut Vec<u8>) {
        self.write_layout(w, StrLayout::Inline);
    }

    fn set_layout(&mut self, layout: StrLayout) {
        self.keys.set_layout(layout);
        self.values.set_layout(layout);
    }

    fn write_layout(&self, w: &mut Vec<u8>, layout: StrLayout) {
        #[cfg(target_endian = "little")]
        w.extend_from_slice(bytemuck::cast_slice(&self.ends));
        #[cfg(target_endian = "big")]
        for x in &self.ends {
            w.extend_from_slice(&x.to_le_bytes());
        }
        self.keys.write_layout(w, layout);
        self.values.write_layout(w, layout);
    }

    fn push_default(&mut self) {
        let end = self.ends.last().map_or(0, |&e| e);
        self.ends.push(end);
    }

    fn take_rows(&mut self, pick: &Pick<'_>, budget: &mut Budget) -> Result<(), DecodeError> {
        let (ends, runs) = take_ranges(&self.ends, pick, budget)?;
        let pick = Pick::Runs(&runs);
        self.keys.take_rows(&pick, budget)?;
        self.values.take_rows(&pick, budget)?;
        refund_runs(runs, budget);
        self.ends = ends;
        Ok(())
    }

    fn len(&self) -> usize {
        self.ends.len()
    }

    fn clear(&mut self) {
        self.ends.clear();
        self.keys.clear();
        self.values.clear();
    }

    fn clear_for_more(&mut self) {
        self.ends.clear();
        self.keys.clear_for_more();
        self.values.clear_for_more();
    }

    // The entries even when no row is dropped: a row whose entries failed part
    // way has pushed some of them without ending.
    fn truncate(&mut self, rows: usize) {
        self.ends.truncate(rows);
        let end = self.ends.last().map_or(0, |&end| end as usize);
        self.keys.truncate(end);
        self.values.truncate(end);
    }

    /// The last row ends at the last key and value, so no entry is left
    /// outside a row, and the ends never decrease.
    fn consistent(&self) -> bool {
        let end = self.ends.last().map_or(0, |&e| e);
        self.keys.len() as u64 == end
            && self.values.len() as u64 == end
            && self.ends.windows(2).all(|w| w[0] <= w[1])
            && self.keys.consistent()
            && self.values.consistent()
    }

    fn check_write(&self, server: Option<(u64, u64)>) -> Result<(), Error> {
        self.keys.check_write(server)?;
        self.values.check_write(server)
    }

    fn check_values(&self, t: &ChType, bad: &mut BadEnum<'_>) -> Result<(), Error> {
        let mut bad = |i, x, t: &ChType| bad(row_of(&self.ends, i), x, t);
        match &*t.resolved() {
            ChType::Map(k, v) => {
                self.keys.check_values(k, &mut bad)?;
                self.values.check_values(v, &mut bad)
            }
            _ => Ok(()),
        }
    }

    fn encoded_len(&self) -> usize {
        self.ends.len() * 8 + self.keys.encoded_len() + self.values.encoded_len()
    }

    fn accepts(&self, t: &ChType) -> bool {
        matches!(&*t.resolved(), ChType::Map(k, v) if self.keys.accepts(k) && self.values.accepts(v))
    }

    fn type_name(&self) -> String {
        format!(
            "Map<{}, {}>",
            self.keys.type_name(),
            self.values.type_name()
        )
    }
}
