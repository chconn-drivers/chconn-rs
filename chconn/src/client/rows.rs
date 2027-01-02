use std::future::Future;
use std::marker::PhantomData;
use std::ops::Range;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context, Poll, ready};

use futures_core::Stream;

use super::conn::Query;
use super::select::Select;
use crate::codec::column::{AnyColumn, Column};
use crate::error::{Error, Result};
use crate::row::fast::BlockRead;
use crate::row::{Row, RowRead};

impl<'c> Query<'c> {
    /// Runs the query; its result is read row by row into `T`.
    ///
    /// Each of `T`'s columns must be in the result (matched by name). Result
    /// columns that `T` does not read are still decoded, so every result
    /// column must be of a supported type: an unsupported one fails the
    /// query with [`Error::Unsupported`] even if no field reads it.
    ///
    /// A field of a type `#[derive(Row)]` knows (a number, `String` or
    /// `&str`) whose column's type it can never read fails here, before any
    /// row is read, with [`Error::Schema`] naming the column, the field's
    /// Rust type as `expected` and the server's type as `got`. Other fields,
    /// and values a known type takes only some of (a number out of range,
    /// bytes that are not UTF-8), are checked per row.
    pub async fn fetch<T: RowRead>(self) -> Result<RowCursor<'c, T>> {
        // Two fields bound to one column would share its per-block slot.
        let names = T::COLUMN_NAMES;
        if let Some(i) = (1..names.len()).find(|&i| names[..i].contains(&names[i])) {
            return Err(Error::Usage(format!(
                "the row reads column `{}` into two fields",
                names[i]
            )));
        }
        let select = self.select_any().await?;
        let map = match select.schema() {
            Some(schema) => T::COLUMN_NAMES
                .iter()
                .map(|&name| {
                    schema
                        .iter()
                        .position(|c| c.name == name)
                        .ok_or_else(|| Error::Schema {
                            column: name.to_string(),
                            expected: format!("a column named `{name}`"),
                            got: format!(
                                "columns {}",
                                schema
                                    .iter()
                                    .map(|c| format!("`{}`", c.name))
                                    .collect::<Vec<_>>()
                                    .join(", ")
                            ),
                        })
                })
                .collect::<Result<_>>()?,
            // A statement without a result header returns no rows.
            None => Vec::new(),
        };
        if let Some(schema) = select.schema() {
            for ((check, &c), &name) in T::__TYPES.iter().zip(&map).zip(names) {
                if let Some((rust, accepts)) = check
                    && !accepts(&schema[c].ty)
                {
                    return Err(Error::Schema {
                        column: name.to_string(),
                        expected: (*rust).to_string(),
                        got: schema[c].type_name.clone(),
                    });
                }
            }
        }
        Ok(RowCursor {
            select,
            map,
            row: 0,
            rows: 0,
            failed: AtomicBool::new(false),
            block: T::__Block::default(),
            _row: PhantomData,
        })
    }
}

/// The rows of a running query, read with [`next`](RowCursor::next), a
/// block at a time with [`next_block`](RowCursor::next_block), or as owned
/// rows with [`into_stream`](RowCursor::into_stream).
///
/// A row may borrow strings and bytes from the block it was read from, so it
/// lives until the next call to `next`. Dropping the cursor before `next`
/// returns `None` cancels the query, as for a dropped [`Select`].
///
/// A row that cannot be read into `T` (a value out of the field's range, a
/// `String` that is not UTF-8 read into `&str`, or a type mismatch in a field
/// that [`fetch`](Query::fetch) does not check) is an error that ends the
/// cursor: later calls fail, and the connection is broken.
pub struct RowCursor<'c, T: Row> {
    select: Select<'c, Vec<AnyColumn>>,
    /// Result column of each of `T`'s fields.
    map: Vec<usize>,
    /// Next row to read in the current block, and the block's row count.
    row: usize,
    rows: usize,
    /// A row could not be read into `T`. Atomic so that a [`RowBlock`]
    /// sets it through a shared borrow and stays `Send`.
    failed: AtomicBool,
    /// The current block's columns bound to `T`'s fields.
    block: T::__Block,
    _row: PhantomData<fn() -> T>,
}

impl<'c, T: RowRead> RowCursor<'c, T> {
    /// The next row, or `None` at the end of the result.
    pub async fn next(&mut self) -> Result<Option<T::Value<'_>>> {
        if *self.failed.get_mut() {
            return Err(Error::Broken);
        }
        if self.row == self.rows && !self.advance().await? {
            return Ok(None);
        }
        let row = self.row;
        self.row += 1;
        match self.block.read(self.select.columns(), &self.map, row) {
            Ok(v) => Ok(Some(v)),
            Err(e) => {
                *self.failed.get_mut() = true;
                Err(e)
            }
        }
    }

    /// The rest of the current block, or the next block, or `None` at the end
    /// of the result. Its rows can be held together until the next call on
    /// the cursor; rows already read with [`next`](Self::next) are not in it.
    ///
    /// A row of the block that cannot be read into `T` is an error for that
    /// row; the others still read, and the cursor ends with the block.
    pub async fn next_block(&mut self) -> Result<Option<RowBlock<'_, T>>> {
        if *self.failed.get_mut() {
            return Err(Error::Broken);
        }
        if self.row == self.rows && !self.advance().await? {
            return Ok(None);
        }
        let rows = self.row..self.rows;
        self.row = self.rows;
        Ok(Some(RowBlock {
            cols: self.select.columns(),
            map: &self.map,
            block: &self.block,
            rows,
            failed: &self.failed,
        }))
    }

    /// The rows as a stream of owned values, for a `T` that borrows nothing.
    /// The stream ends after the first error. Dropping it before the end
    /// cancels the query, as dropping the cursor does.
    pub fn into_stream(self) -> impl Stream<Item = Result<T>>
    where
        T: for<'a> Row<Value<'a> = T>,
    {
        RowStream {
            cursor: Some(Box::new(self)),
            advance: None,
            start: advance_owned::<T>,
        }
    }

    /// Moves to the next block with rows: `false` at the end of the result.
    async fn advance(&mut self) -> Result<bool> {
        while self.row == self.rows {
            if self.rows > 0 {
                // Binding again gives the block's columns back, so the next
                // block decodes into them rather than into a second set.
                T::__bind(&mut self.block, self.select.columns_mut(), &self.map);
                self.row = 0;
                self.rows = 0;
            }
            // Boxed: this await runs once per block, and keeping its
            // future out of line keeps the per-row future small.
            if !Box::pin(self.select.next()).await? {
                return Ok(false);
            }
            self.rows = self.select.columns().first().map_or(0, Column::len);
            self.row = 0;
            // `fetch` maps the fields from the result's header; rows of a
            // result that ended without one have no columns to read.
            if self.rows > 0 && self.map.len() < T::COLUMN_NAMES.len() {
                *self.failed.get_mut() = true;
                return Err(Error::Protocol(
                    "rows after a result without a header".into(),
                ));
            }
            T::__bind(&mut self.block, self.select.columns_mut(), &self.map);
        }
        Ok(true)
    }
}

impl<T: Row> Drop for RowCursor<'_, T> {
    fn drop(&mut self) {
        // A row that could not be read poisons the connection.
        if *self.failed.get_mut() {
            self.select.poison();
        }
    }
}

/// The rows of one block of a [`RowCursor`], from
/// [`next_block`](RowCursor::next_block).
pub struct RowBlock<'a, T: Row> {
    cols: &'a [AnyColumn],
    map: &'a [usize],
    block: &'a T::__Block,
    rows: Range<usize>,
    /// The cursor's: set when a row cannot be read.
    failed: &'a AtomicBool,
}

impl<T: RowRead> RowBlock<'_, T> {
    /// The number of rows.
    pub fn len(&self) -> usize {
        self.rows.len()
    }

    /// Whether the block has no rows; a block from `next_block` has some.
    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }

    /// The rows, in order. Each borrows the block, and any number can be
    /// held at once.
    pub fn iter(&self) -> impl Iterator<Item = Result<T::Value<'_>>> + use<'_, T> {
        let (cols, map, block, failed) = (self.cols, self.map, self.block, self.failed);
        self.rows.clone().map(move |row| {
            block
                .read(cols, map, row)
                .inspect_err(|_| failed.store(true, Ordering::Relaxed))
        })
    }
}

/// Moves `cursor` to its next block with rows, handing it back.
async fn advance_owned<'c, T: RowRead>(
    mut cursor: Box<RowCursor<'c, T>>,
) -> (Box<RowCursor<'c, T>>, Result<bool>) {
    let r = cursor.advance().await;
    (cursor, r)
}

/// [`RowCursor::into_stream`]: rows of the current block are read as they
/// are polled, and a boxed future of [`advance_owned`] fetches each block.
struct RowStream<'c, T: Row, F> {
    /// The cursor, while no block is being fetched; `None` once ended.
    cursor: Option<Box<RowCursor<'c, T>>>,
    /// The block being fetched.
    advance: Option<Pin<Box<F>>>,
    start: fn(Box<RowCursor<'c, T>>) -> F,
}

impl<'c, T, F> Stream for RowStream<'c, T, F>
where
    T: RowRead + for<'a> Row<Value<'a> = T>,
    F: Future<Output = (Box<RowCursor<'c, T>>, Result<bool>)>,
{
    type Item = Result<T>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Result<T>>> {
        // Every field is a `Box`, an `Option` of one, or a fn pointer.
        let this = self.get_mut();
        loop {
            if let Some(advance) = &mut this.advance {
                let (cursor, r) = ready!(advance.as_mut().poll(cx));
                this.advance = None;
                match r {
                    Ok(true) => this.cursor = Some(cursor),
                    // The end, or an error that ends the stream.
                    Ok(false) => return Poll::Ready(None),
                    Err(e) => return Poll::Ready(Some(Err(e))),
                }
            }
            match this.cursor.take() {
                None => return Poll::Ready(None),
                Some(cursor) if cursor.row == cursor.rows => {
                    this.advance = Some(Box::pin((this.start)(cursor)));
                }
                Some(cursor) => {
                    this.cursor = Some(cursor);
                    break;
                }
            }
        }
        let cursor = this.cursor.as_mut().expect("set above");
        let row = cursor.row;
        cursor.row += 1;
        match cursor.block.read(cursor.select.columns(), &cursor.map, row) {
            Ok(v) => Poll::Ready(Some(Ok(v))),
            Err(e) => {
                *cursor.failed.get_mut() = true;
                // Dropping the failed cursor breaks the connection.
                this.cursor = None;
                Poll::Ready(Some(Err(e)))
            }
        }
    }
}

// With a derived row.
#[cfg(all(test, feature = "derive"))]
mod tests {
    use crate::client::insert::tests::{data_packet, hello_and_block, reading_server, u64_header};
    use crate::codec::column::{AnyColumn, Num};
    use crate::codec::write::put_uvarint;
    use crate::protocol::srv;
    use crate::{Compression, Config, Conn, Error};

    #[derive(crate::Row, serde::Deserialize, Debug)]
    struct R {
        // No row is ever read.
        #[allow(dead_code)]
        c0: u64,
    }

    /// A result that starts with the empty block, so without a header, and
    /// then sends rows: an error, not a row read through an empty column map.
    #[tokio::test]
    async fn rows_after_an_empty_first_block_are_an_error() {
        let mut stream = hello_and_block(&[], &Vec::<AnyColumn>::new(), Compression::None);
        let mut n = Num::new();
        n.push(5u64);
        stream.extend(data_packet(
            &u64_header(1),
            &vec![AnyColumn::U64(n)],
            Compression::None,
        ));
        put_uvarint(&mut stream, srv::END_OF_STREAM);
        let (port, server) = reading_server(stream).await;
        let cfg =
            Config::from_url(&format!("clickhouse://default@127.0.0.1:{port}/default")).unwrap();
        let mut conn = Conn::connect(&cfg).await.unwrap();
        let mut cur = conn.query("SELECT").fetch::<R>().await.unwrap();
        let e = cur.next().await.unwrap_err();
        assert!(matches!(e, Error::Protocol(_)), "{e:?}");
        assert!(matches!(cur.next().await, Err(Error::Broken)));
        drop(cur);
        assert!(conn.is_broken());
        drop(conn);
        server.await.unwrap();
    }
}
