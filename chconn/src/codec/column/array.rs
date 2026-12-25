//! `Array(T)`: cumulative `UInt64` end offsets, then the flattened inner column.

use std::ops::Range;

use super::kinds::{Budget, Pick, Rollback, refund_runs, take_ranges};
use super::{BadEnum, Column, StrLayout, fit, read_part};
use crate::codec::reader::Reader;
use crate::codec::types::ChType;
use crate::error::{DecodeError, Error};

/// An `Array(T)` column.
#[derive(Debug, Clone, Default)]
pub struct Array<C: Column> {
    ends: Vec<u64>,
    inner: C,
}

impl<C: Column> Array<C> {
    pub fn new(inner: C) -> Self {
        Self {
            ends: Vec::new(),
            inner,
        }
    }

    /// The range of row `i`'s elements in [`inner`](Self::inner). Panics when `i >= len()`.
    pub fn range(&self, i: usize) -> Range<usize> {
        let start = if i == 0 { 0 } else { self.ends[i - 1] };
        start as usize..self.ends[i] as usize
    }

    /// All elements of all rows, flattened.
    pub fn inner(&self) -> &C {
        &self.inner
    }

    /// Appends a row: `f` pushes its elements to the inner column. Returns how
    /// many it pushed.
    pub fn push_with(&mut self, f: impl FnOnce(&mut C)) -> usize {
        let before = self.inner.len();
        let elements = Rollback {
            col: &mut self.inner,
            rows: before,
        };
        f(elements.col);
        std::mem::forget(elements);
        self.ends.push(self.inner.len() as u64);
        self.inner.len() - before
    }

    /// The flattened elements, for appending a row's elements before
    /// [`end_row`](Self::end_row).
    pub(crate) fn inner_mut(&mut self) -> &mut C {
        &mut self.inner
    }

    /// Ends a row at the elements appended to the inner column so far.
    pub(crate) fn end_row(&mut self) {
        self.ends.push(self.inner.len() as u64);
    }
}

impl<C: Column> Array<C> {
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
                "array offsets are not non-decreasing".into(),
            ));
        }
        let last = self.ends.last().copied().unwrap_or(0);
        let inner_rows = usize::try_from(last)
            .map_err(|_| DecodeError::Corrupt("array offset does not fit usize".into()))?;
        // Every element takes at least one byte (the parser rejects the one
        // zero-width type, FixedString(0)); don't let a claim outrun the input.
        if inner_rows > r.remaining() {
            return Err(DecodeError::NeedMore(inner_rows - r.remaining()));
        }
        read_part(&mut self.inner, r, inner_rows, more)
    }
}

/// The row of element `i`, given where each row's elements end.
pub(super) fn row_of(ends: &[u64], i: usize) -> usize {
    ends.partition_point(|&end| end <= i as u64)
}

#[allow(private_interfaces)]
impl<C: Column> Column for Array<C> {
    fn read_prefix(&mut self, r: &mut Reader<'_>) -> Result<(), DecodeError> {
        self.inner.read_prefix(r)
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
        self.inner.forget_more();
    }

    fn write_prefix(&self, w: &mut Vec<u8>) {
        self.inner.write_prefix(w);
    }

    fn write(&self, w: &mut Vec<u8>) {
        self.write_layout(w, StrLayout::Inline);
    }

    fn set_layout(&mut self, layout: StrLayout) {
        self.inner.set_layout(layout);
    }

    fn write_layout(&self, w: &mut Vec<u8>, layout: StrLayout) {
        #[cfg(target_endian = "little")]
        w.extend_from_slice(bytemuck::cast_slice(&self.ends));
        #[cfg(target_endian = "big")]
        for x in &self.ends {
            w.extend_from_slice(&x.to_le_bytes());
        }
        self.inner.write_layout(w, layout);
    }

    fn push_default(&mut self) {
        self.ends.push(self.inner.len() as u64);
    }

    fn take_rows(&mut self, pick: &Pick<'_>, budget: &mut Budget) -> Result<(), DecodeError> {
        let (ends, runs) = take_ranges(&self.ends, pick, budget)?;
        self.inner.take_rows(&Pick::Runs(&runs), budget)?;
        refund_runs(runs, budget);
        self.ends = ends;
        Ok(())
    }

    fn len(&self) -> usize {
        self.ends.len()
    }

    fn clear(&mut self) {
        self.ends.clear();
        self.inner.clear();
    }

    fn clear_for_more(&mut self) {
        self.ends.clear();
        self.inner.clear_for_more();
    }

    // The inner column even when no row is dropped: a row whose elements
    // failed part way has pushed some of them without ending.
    fn truncate(&mut self, rows: usize) {
        self.ends.truncate(rows);
        let end = self.ends.last().map_or(0, |&end| end as usize);
        self.inner.truncate(end);
    }

    fn consistent(&self) -> bool {
        self.inner.consistent()
    }

    fn check_write(&self, server: Option<(u64, u64)>) -> Result<(), Error> {
        self.inner.check_write(server)
    }

    fn check_values(&self, t: &ChType, bad: &mut BadEnum<'_>) -> Result<(), Error> {
        match &*t.resolved() {
            ChType::Array(t) => self
                .inner
                .check_values(t, &mut |i, x, t| bad(row_of(&self.ends, i), x, t)),
            _ => Ok(()),
        }
    }

    fn encoded_len(&self) -> usize {
        self.ends.len() * 8 + self.inner.encoded_len()
    }

    fn accepts(&self, t: &ChType) -> bool {
        matches!(&*t.resolved(), ChType::Array(i) if self.inner.accepts(i))
    }

    fn type_name(&self) -> String {
        format!("Array<{}>", self.inner.type_name())
    }
}
