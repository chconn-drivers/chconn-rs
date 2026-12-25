//! `Nullable(T)`: a null map (1 = NULL) followed by the inner column.

use super::kinds::{Budget, Pick, Rollback};
use super::{BadEnum, Column, StrLayout, fit, read_part};
use crate::codec::reader::Reader;
use crate::codec::types::ChType;
use crate::error::{DecodeError, Error};

/// A `Nullable(T)` column. NULL rows hold a zero or empty inner value.
#[derive(Debug, Clone, Default)]
pub struct Nullable<C: Column> {
    nulls: Vec<u8>,
    inner: C,
}

impl<C: Column> Nullable<C> {
    pub fn new(inner: C) -> Self {
        Self {
            nulls: Vec::new(),
            inner,
        }
    }

    /// The null map (1 is NULL) and the values, taking them.
    pub fn into_parts(self) -> (Vec<u8>, C) {
        (self.nulls, self.inner)
    }

    /// Whether row `i` is NULL. Panics when `i >= len()`.
    pub fn is_null(&self, i: usize) -> bool {
        self.nulls[i] != 0
    }

    /// The null map, one byte per row, non-zero where the row is NULL.
    pub fn nulls(&self) -> &[u8] {
        &self.nulls
    }

    /// The values, with a zero or empty one in NULL rows.
    pub fn inner(&self) -> &C {
        &self.inner
    }

    /// Mutable access to the values. Rows must be added through
    /// [`push_with`](Self::push_with) / [`push_null`](Self::push_null) so the
    /// null map stays in step.
    pub fn inner_mut(&mut self) -> &mut C {
        &mut self.inner
    }

    /// The null map and the values, for the row read to swap out a block's
    /// buffers and back (see [`crate::row::fast`]).
    pub(crate) fn parts_mut(&mut self) -> (&mut Vec<u8>, &mut C) {
        (&mut self.nulls, &mut self.inner)
    }

    pub fn push_null(&mut self) {
        self.inner.push_zero();
        self.nulls.push(1);
    }

    /// Appends a non-NULL row; `f` must push exactly one value to the inner
    /// column (anything else is a caller bug and panics).
    pub fn push_with(&mut self, f: impl FnOnce(&mut C)) {
        let rows = self.nulls.len();
        let value = Rollback {
            col: &mut self.inner,
            rows,
        };
        f(value.col);
        assert_eq!(
            value.col.len(),
            rows + 1,
            "push_with must push exactly one value"
        );
        std::mem::forget(value);
        self.nulls.push(0);
    }

    /// Appends a non-NULL row whose value `f` pushes to the inner column. On
    /// an error the null map is left as it was: the caller rolls the inner
    /// column back with [`Column::truncate`].
    pub(crate) fn try_push_with<E>(
        &mut self,
        f: impl FnOnce(&mut C) -> Result<(), E>,
    ) -> Result<(), E> {
        f(&mut self.inner)?;
        self.nulls.push(0);
        Ok(())
    }
}

impl<C: Column> Nullable<C> {
    /// [`Column::read`], or with `more` [`Column::read_more`].
    fn read_rows(
        &mut self,
        r: &mut Reader<'_>,
        rows: usize,
        more: bool,
    ) -> Result<(), DecodeError> {
        let src = r.bytes(rows)?;
        fit(&mut self.nulls, rows);
        self.nulls.extend_from_slice(src);
        read_part(&mut self.inner, r, rows, more)
    }

    /// [`Column::read_dict`], or with `more` [`Column::read_dict_more`].
    fn read_dict_rows(
        &mut self,
        r: &mut Reader<'_>,
        rows: usize,
        more: bool,
    ) -> Result<(), DecodeError> {
        read_part(&mut self.inner, r, rows, more)?;
        self.nulls.clear();
        self.nulls.resize(rows, 0);
        if let Some(first) = self.nulls.first_mut() {
            *first = 1;
        }
        Ok(())
    }
}

#[allow(private_interfaces)]
impl<C: Column> Column for Nullable<C> {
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
        w.extend_from_slice(&self.nulls);
        self.inner.write_layout(w, layout);
    }

    // As a LowCardinality dictionary the null map is implicit: index 0 is NULL.
    fn read_dict(&mut self, r: &mut Reader<'_>, rows: usize) -> Result<(), DecodeError> {
        self.read_dict_rows(r, rows, false)
    }

    fn read_dict_more(&mut self, r: &mut Reader<'_>, rows: usize) -> Result<(), DecodeError> {
        self.read_dict_rows(r, rows, true)
    }

    fn write_dict(&self, w: &mut Vec<u8>) {
        self.inner.write(w);
    }

    fn dict_bytes(&self, k: usize) -> Option<&[u8]> {
        self.inner.dict_bytes(k).filter(|_| self.nulls[k] == 0)
    }

    fn is_nullable(&self) -> bool {
        true
    }

    fn push_default(&mut self) {
        self.push_null();
    }

    fn len(&self) -> usize {
        self.nulls.len()
    }

    fn clear(&mut self) {
        self.nulls.clear();
        self.inner.clear();
    }

    fn clear_for_more(&mut self) {
        self.nulls.clear();
        self.inner.clear_for_more();
    }

    fn truncate(&mut self, rows: usize) {
        self.nulls.truncate(rows);
        self.inner.truncate(rows);
    }

    fn consistent(&self) -> bool {
        self.nulls.len() == self.inner.len() && self.inner.consistent()
    }

    fn check_write(&self, server: Option<(u64, u64)>) -> Result<(), Error> {
        self.inner.check_write(server)
    }

    /// The value under a NULL is not checked: the server itself puts 0 there,
    /// which its Enum may not have.
    fn check_values(&self, t: &ChType, bad: &mut BadEnum<'_>) -> Result<(), Error> {
        match &*t.resolved() {
            ChType::Nullable(t) => self.inner.check_values(t, &mut |i, x, t| {
                if self.is_null(i) {
                    return Ok(());
                }
                bad(i, x, t)
            }),
            _ => Ok(()),
        }
    }

    fn encoded_len(&self) -> usize {
        self.nulls.len() + self.inner.encoded_len()
    }

    fn read_sparse_values(
        &mut self,
        r: &mut Reader<'_>,
        rows: usize,
        more: bool,
    ) -> Result<(), DecodeError> {
        // The values of a sparse Nullable are those that are not NULL.
        read_part(&mut self.inner, r, rows, more)?;
        self.nulls.clear();
        self.nulls.resize(rows, 0);
        Ok(())
    }

    fn take_rows(&mut self, pick: &Pick<'_>, budget: &mut Budget) -> Result<(), DecodeError> {
        budget.charge(pick.len())?;
        self.inner.take_rows(pick, budget)?;
        self.nulls = pick.gather(&self.nulls);
        Ok(())
    }

    fn accepts(&self, t: &ChType) -> bool {
        matches!(&*t.resolved(), ChType::Nullable(i) if self.inner.accepts(i))
    }

    fn type_name(&self) -> String {
        format!("Nullable<{}>", self.inner.type_name())
    }
}
