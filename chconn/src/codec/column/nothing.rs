//! `Nothing` column.

use super::Column;
use super::kinds::{Budget, Pick};
use crate::codec::reader::Reader;
use crate::codec::types::ChType;
use crate::error::DecodeError;

/// A `Nothing` column: the type of `NULL` and of empty `[]` literals, seen
/// inside `Nullable(Nothing)` and `Array(Nothing)`. It holds no values, only a
/// row count. On the wire each row is one placeholder byte: written as the ASCII character `'0'`,
/// and on read any value is accepted.
#[derive(Debug, Clone, Default)]
pub struct Nothing {
    rows: usize,
}

impl Nothing {
    pub fn new() -> Self {
        Self::default()
    }

    /// Appends one row.
    pub fn push(&mut self) {
        self.rows += 1;
    }
}

#[allow(private_interfaces)]
impl Column for Nothing {
    fn read(&mut self, r: &mut Reader<'_>, rows: usize) -> Result<(), DecodeError> {
        r.bytes(rows)?;
        self.rows = rows;
        Ok(())
    }

    fn write(&self, w: &mut Vec<u8>) {
        w.resize(w.len() + self.rows, b'0');
    }

    fn push_default(&mut self) {
        self.rows += 1;
    }

    fn len(&self) -> usize {
        self.rows
    }

    fn clear(&mut self) {
        self.rows = 0;
    }

    fn truncate(&mut self, rows: usize) {
        self.rows = self.rows.min(rows);
    }

    fn encoded_len(&self) -> usize {
        self.rows
    }

    /// Charged the byte per row a write takes: held, the rows are a count.
    fn take_rows(&mut self, pick: &Pick<'_>, budget: &mut Budget) -> Result<(), DecodeError> {
        let rows = pick.len();
        budget.charge(rows)?;
        self.rows = rows;
        Ok(())
    }

    fn accepts(&self, t: &ChType) -> bool {
        matches!(&*t.resolved(), ChType::Nothing)
    }

    fn type_name(&self) -> String {
        "Nothing".into()
    }
}
