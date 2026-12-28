use super::conn::{Conn, ConnState, Incoming, ProgressFn};
use crate::codec::block::{
    BlockOpts, ColumnHeader, Partial, decode_block_any_resume, decode_block_resume,
};
use crate::codec::column::{AnyColumn, ColumnSet};
use crate::codec::reader::Reader;
use crate::error::{DecodeError, Error, Result};

type Decode<C> = fn(
    &mut Reader<'_>,
    BlockOpts,
    &mut C,
    &mut Option<Vec<ColumnHeader>>,
    &mut Option<Partial>,
) -> Result<usize, DecodeError>;

fn decode_typed<C: ColumnSet>(
    r: &mut Reader<'_>,
    o: BlockOpts,
    c: &mut C,
    s: &mut Option<Vec<ColumnHeader>>,
    p: &mut Option<Partial>,
) -> Result<usize, DecodeError> {
    decode_block_resume(r, o, c, s, p)
}

/// A running query whose result blocks are decoded into bound columns.
///
/// Drive it with [`next`](Select::next) until it returns `false`. Dropping it
/// earlier cancels the query: the next call on the connection reads the rest
/// of it (see [`Conn`]).
pub struct Select<'c, C> {
    conn: &'c mut Conn,
    cols: C,
    decode: Decode<C>,
    schema: Option<Vec<ColumnHeader>>,
    /// The columns hold a block not yet returned by `next`.
    pending: bool,
    /// The query has ended (EndOfStream or a server exception).
    done: bool,
    /// A read is under way; still set at the next call if it was cancelled.
    reading: bool,
    progress: Option<ProgressFn<'c>>,
}

impl<'c> Select<'c, Vec<AnyColumn>> {
    pub(crate) async fn any(conn: &'c mut Conn, progress: Option<ProgressFn<'c>>) -> Result<Self> {
        Self::open(conn, Vec::new(), decode_block_any_resume, progress).await
    }
}

impl<'c, C: ColumnSet> Select<'c, C> {
    pub(crate) async fn typed(
        conn: &'c mut Conn,
        cols: C,
        progress: Option<ProgressFn<'c>>,
    ) -> Result<Self> {
        Self::open(conn, cols, decode_typed::<C>, progress).await
    }

    /// Reads up to the result header (the first Data block). A statement
    /// that returns no block ends here and has no schema.
    async fn open(
        conn: &'c mut Conn,
        cols: C,
        decode: Decode<C>,
        progress: Option<ProgressFn<'c>>,
    ) -> Result<Self> {
        let mut s = Select {
            conn,
            cols,
            decode,
            schema: None,
            pending: false,
            done: false,
            reading: false,
            progress,
        };
        match s.read_block().await? {
            Some(rows) => s.pending = rows > 0,
            None => s.done = true,
        }
        Ok(s)
    }

    /// Moves to the next non-empty block. `true`: the columns hold it;
    /// `false`: the result has ended. A server exception ends the query and
    /// leaves the connection usable.
    ///
    /// A cancelled `next` (its future dropped by a timeout, say) abandons the
    /// query: later calls return [`Error::Usage`], and dropping the select
    /// lets the connection cancel and drain it.
    pub async fn next(&mut self) -> Result<bool> {
        if std::mem::take(&mut self.pending) {
            return Ok(true);
        }
        loop {
            if self.done {
                return Ok(false);
            }
            match self.read_block().await? {
                Some(0) => {}
                Some(_) => return Ok(true),
                None => {
                    self.done = true;
                    return Ok(false);
                }
            }
        }
    }

    pub fn columns(&self) -> &C {
        &self.cols
    }

    pub fn columns_mut(&mut self) -> &mut C {
        &mut self.cols
    }

    /// The result's columns, from its header; `None` if it has none.
    pub fn schema(&self) -> Option<&[ColumnHeader]> {
        self.schema.as_deref()
    }

    /// Leaves the connection broken, after a row that cannot be read.
    pub(crate) fn poison(&mut self) {
        self.conn.state = ConnState::Poisoned;
    }

    /// Reads to the next Data block: `Some(rows)`, or `None` at EndOfStream.
    async fn read_block(&mut self) -> Result<Option<usize>> {
        self.conn.ensure_running()?;
        if self.reading {
            self.conn.abandon();
            return Err(Error::Usage(
                "a cancelled next() abandoned the query; drop the select".into(),
            ));
        }
        self.reading = true;
        let r = self.read_block_inner().await;
        self.reading = false;
        if let Err(Error::Server(_) | Error::Http { .. }) = &r {
            self.done = true;
        }
        r
    }

    async fn read_block_inner(&mut self) -> Result<Option<usize>> {
        loop {
            let o = self.conn.block_opts();
            let (cols, schema, decode) = (&mut self.cols, &mut self.schema, self.decode);
            let p = self
                .conn
                .read_packet(|r, p| decode(r, o, cols, schema, p))
                .await?;
            match p {
                Incoming::Data(rows) => return Ok(Some(rows)),
                Incoming::Packet(p) => {
                    if self.conn.end_of_query(p, "a select", &mut self.progress)? {
                        return Ok(None);
                    }
                }
            }
        }
    }
}

impl<C> Drop for Select<'_, C> {
    fn drop(&mut self) {
        self.conn.abandon();
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    use crate::client::insert::tests::{data_packet, hello_and_block, reading_server, u64_header};
    use crate::codec::column::{AnyColumn, Num};
    use crate::codec::write::put_uvarint;
    use crate::protocol::srv;
    use crate::{Compression, Config, Conn};

    /// A 32 MiB block of 32 columns: the select commits each column as it
    /// is decoded, so the read buffers hold about one column and a read
    /// chunk, not the block.
    async fn large_block_is_read_column_by_column(c: Compression) {
        const COLUMNS: usize = 32;
        const ROWS: u64 = 1 << 17; // 1 MiB a column
        let cols: Vec<AnyColumn> = (0..COLUMNS as u64)
            .map(|k| {
                let mut n = Num::new();
                (0..ROWS).for_each(|i| n.push(i ^ k));
                AnyColumn::U64(n)
            })
            .collect();
        let mut stream = hello_and_block(&u64_header(COLUMNS), &cols, c);
        put_uvarint(&mut stream, srv::END_OF_STREAM);
        let (port, server) = reading_server(stream).await;
        let mut cfg =
            Config::from_url(&format!("clickhouse://default@127.0.0.1:{port}/default")).unwrap();
        cfg.compression = c;
        let mut conn = Conn::connect(&cfg).await.unwrap();
        let mut sel = conn.query("SELECT").select_any().await.unwrap();
        // The block is decoded; had it been buffered whole, its allocation
        // would still be there.
        let held = sel.conn.read_buffers_could_take(8 << 20);
        assert!(sel.next().await.unwrap());
        for (k, col) in sel.columns().iter().enumerate() {
            let AnyColumn::U64(n) = col else {
                panic!("column {k}")
            };
            assert!(
                n.values()
                    .iter()
                    .enumerate()
                    .all(|(i, &v)| v == i as u64 ^ k as u64)
            );
        }
        assert!(!held, "{c:?}: a read buffer grew to hold the 32 MiB block");
        assert!(!sel.next().await.unwrap());
        drop(sel);
        drop(conn);
        server.await.unwrap();
    }

    #[tokio::test]
    async fn large_block_is_read_column_by_column_uncompressed() {
        large_block_is_read_column_by_column(Compression::None).await;
    }

    #[cfg(feature = "lz4")]
    #[tokio::test]
    async fn large_block_is_read_column_by_column_lz4() {
        large_block_is_read_column_by_column(Compression::Lz4).await;
    }

    /// 32 columns of 1 MiB, each value `i ^ k`.
    fn big_block() -> Vec<AnyColumn> {
        (0..32u64)
            .map(|k| {
                let mut n = Num::new();
                (0..1u64 << 17).for_each(|i| n.push(i ^ k));
                AnyColumn::U64(n)
            })
            .collect()
    }

    /// A select that times out with half of a large block read, its first
    /// columns decoded and dropped from the buffer: the next query drains
    /// the rest from the column where the select stopped, then runs.
    async fn timeout_mid_block_then_drain(c: Compression) {
        let mut first = hello_and_block(&u64_header(32), &big_block(), c);
        let rest = first.split_off(first.len() / 2);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            sock.write_all(&first).await.unwrap();
            tokio::time::sleep(Duration::from_millis(300)).await;
            // The rest of the abandoned query, then the next one's result.
            let mut w = rest;
            put_uvarint(&mut w, srv::END_OF_STREAM);
            let mut n = Num::<u64>::new();
            w.extend(data_packet(
                &u64_header(1),
                &vec![AnyColumn::U64(n.clone())],
                c,
            ));
            n.push(42);
            w.extend(data_packet(&u64_header(1), &vec![AnyColumn::U64(n)], c));
            put_uvarint(&mut w, srv::END_OF_STREAM);
            sock.write_all(&w).await.unwrap();
            let mut buf = Vec::new();
            sock.read_to_end(&mut buf).await.unwrap();
        });
        let mut cfg =
            Config::from_url(&format!("clickhouse://default@127.0.0.1:{port}/default")).unwrap();
        cfg.compression = c;
        let mut conn = Conn::connect(&cfg).await.unwrap();
        let e = conn
            .query("SELECT")
            .timeout(Duration::from_millis(100))
            .select_any()
            .await
            .err()
            .expect("timed out");
        assert!(matches!(e, crate::Error::Timeout { .. }), "{e:?}");
        assert!(
            conn.mid_block(),
            "{c:?}: the select stopped inside the block"
        );
        let mut n = Num::<u64>::new();
        let mut sel = conn.query("SELECT 42").select((&mut n,)).await.unwrap();
        assert!(sel.next().await.unwrap());
        assert_eq!(sel.columns().0.values(), &[42]);
        assert!(!sel.next().await.unwrap());
        drop(sel);
        assert!(!conn.is_broken());
        drop(conn);
        server.await.unwrap();
    }

    #[tokio::test]
    async fn timeout_mid_block_then_drain_uncompressed() {
        timeout_mid_block_then_drain(Compression::None).await;
    }

    #[cfg(feature = "lz4")]
    #[tokio::test]
    async fn timeout_mid_block_then_drain_lz4() {
        timeout_mid_block_then_drain(Compression::Lz4).await;
    }
}
