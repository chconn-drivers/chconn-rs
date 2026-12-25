use std::marker::PhantomData;

use super::conn::Query;
use super::insert::Insert;
use crate::codec::column::{AnyColumn, Column};
use crate::error::{Error, Result};
use crate::row::RowWrite;
use crate::row::ser::append_row;

/// Rows a block holds before it is sent, by default.
const MAX_ROWS: usize = 65_536;
/// About how many encoded bytes a block holds before it is sent, by default.
const MAX_BYTES: usize = 16 << 20;
/// Most rows appended between two measures of the block's encoded size.
const MEASURE_EVERY: usize = 64;

impl<'c> Query<'c> {
    /// Starts an INSERT whose rows are written from `T`, as for
    /// [`insert`](Query::insert).
    ///
    /// The insert takes exactly `T`'s columns, matched by name: a column of
    /// `T` the insert does not take, or one the insert takes that `T` does
    /// not write, is [`Error::Schema`] (list `T`'s columns in the INSERT to
    /// leave the table's other columns to their defaults). A column of a type
    /// this version does not support is [`Error::Unsupported`]. Either way
    /// the insert is cancelled and the connection stays usable.
    pub async fn insert_rows<T: RowWrite>(self) -> Result<RowInsert<'c, T>> {
        let names = T::COLUMN_NAMES;
        if let Some(i) = (1..names.len()).find(|&i| names[..i].contains(&names[i])) {
            return Err(Error::Usage(format!(
                "the row writes column `{}` from two fields",
                names[i]
            )));
        }
        let insert = self.insert().await?;
        let schema = insert.schema();
        let map = names
            .iter()
            .map(|&name| {
                schema
                    .iter()
                    .position(|c| c.name == name)
                    .ok_or_else(|| Error::Schema {
                        column: name.to_string(),
                        expected: format!(
                            "the insert's columns {}",
                            schema
                                .iter()
                                .map(|c| format!("`{}`", c.name))
                                .collect::<Vec<_>>()
                                .join(", ")
                        ),
                        got: format!("a field for column `{name}`"),
                    })
            })
            .collect::<Result<Vec<_>>>()?;
        if let Some(h) = schema.iter().find(|h| !names.contains(&h.name.as_str())) {
            return Err(Error::Schema {
                column: h.name.clone(),
                expected: format!("a field for column `{}` ({})", h.name, h.type_name),
                got: "no such field; list the row's columns in the INSERT".into(),
            });
        }
        // Strings pushed in the connection's layout: their encoded size is
        // what the block takes on the wire.
        let layout = insert.str_layout();
        let cols = schema
            .iter()
            .map(|h| {
                let mut c = AnyColumn::for_type(&h.ty)?;
                c.set_layout(layout);
                Ok(c)
            })
            .collect::<Result<_>>()?;
        Ok(RowInsert {
            insert,
            cols,
            map,
            scratch: Vec::new(),
            rows: 0,
            measure_at: 1,
            written: 0,
            max_rows: MAX_ROWS,
            max_bytes: MAX_BYTES,
            _row: PhantomData,
        })
    }
}

/// A running INSERT of rows of `T`: [`write`](RowInsert::write) each row,
/// then [`end`](RowInsert::end).
///
/// Rows are gathered into a block, sent when it reaches 65,536 rows or about
/// 16 MiB encoded (see [`with_limits`](RowInsert::with_limits)), so the
/// memory an insert holds is bounded by one block. Dropping it without `end`
/// cancels the insert, as for a dropped [`Insert`]: rows sent in earlier
/// blocks may or may not be written.
///
/// A server exception (a constraint failing, say) ends the insert as for
/// [`Insert`]. One reported while a block is sent, by a `write` or by `end`
/// sending the last rows, breaks the connection; one reported after the end
/// of the data, the usual case, leaves it usable.
pub struct RowInsert<'c, T> {
    insert: Insert<'c>,
    /// One per insert column, in the insert's order.
    cols: Vec<AnyColumn>,
    /// Insert column of each of `T`'s fields.
    map: Vec<usize>,
    scratch: Vec<u8>,
    /// Rows in `cols`.
    rows: usize,
    /// Row count at which the block's encoded size is next measured.
    measure_at: usize,
    /// Rows written so far, sent or not.
    written: u64,
    max_rows: usize,
    max_bytes: usize,
    _row: PhantomData<fn(&T)>,
}

impl<T: RowWrite> RowInsert<'_, T> {
    /// Sends a block once it holds `max_rows` rows or about `max_bytes`
    /// encoded bytes (the defaults are 65,536 and 16 MiB). Each is at least 1.
    ///
    /// The encoded size is measured every 64 rows, and sooner when the rows
    /// so far, at their average size, would reach `max_bytes` earlier; so a
    /// block passes `max_bytes` by at most 64 rows, or by however much its
    /// last rows exceed the average.
    pub fn with_limits(mut self, max_rows: usize, max_bytes: usize) -> Self {
        self.max_rows = max_rows.max(1);
        self.max_bytes = max_bytes.max(1);
        self
    }

    /// Appends `row`, sending the block when it is full.
    ///
    /// A field that its column cannot take (a type mismatch, a value out of
    /// range or not in an `Enum`, or `T`'s `Serialize` failing) is
    /// [`Error::Schema`] naming the column, the server's type and the Rust
    /// type: the row is not written, none of its fields is kept, and the insert
    /// goes on. Errors sending the block are those of [`Insert::write`]: an
    /// [`Error::Io`] or [`Error::Timeout`] after earlier blocks were sent means
    /// those rows may already be stored.
    pub async fn write(&mut self, row: &T) -> Result<()> {
        self.insert.running()?;
        append_row(
            row,
            &mut self.cols,
            &self.map,
            self.insert.schema(),
            &mut self.scratch,
            self.rows,
        )?;
        self.rows += 1;
        self.written += 1;
        if self.rows >= self.max_rows || self.full_by_bytes() {
            self.send().await?;
        }
        Ok(())
    }

    /// Sends the rows not yet sent, then ends the insert as
    /// [`Insert::finish`] does, with the same errors (an [`Error::Io`] or
    /// [`Error::Timeout`] after earlier blocks were sent means those rows may
    /// already be stored). Returns how many rows were written.
    pub async fn end(mut self) -> Result<u64> {
        self.send().await?;
        self.insert.finish().await?;
        Ok(self.written)
    }

    /// Whether the block has reached `max_bytes`, measured only at
    /// `measure_at` rows (see [`with_limits`](Self::with_limits)): summing
    /// every column's size each row would cost a call per column per row.
    fn full_by_bytes(&mut self) -> bool {
        if self.rows < self.measure_at {
            return false;
        }
        let bytes: usize = self.cols.iter().map(Column::encoded_len).sum();
        if bytes >= self.max_bytes {
            return true;
        }
        let per_row = bytes.div_ceil(self.rows).max(1);
        let fit = (self.max_bytes - bytes) / per_row;
        self.measure_at = self.rows + fit.clamp(1, MEASURE_EVERY);
        false
    }

    /// Sends the gathered rows as one block.
    async fn send(&mut self) -> Result<()> {
        if self.rows == 0 {
            return Ok(());
        }
        let r = self.insert.write(&self.cols).await;
        for c in &mut self.cols {
            c.clear();
        }
        self.rows = 0;
        self.measure_at = 1;
        r
    }
}
