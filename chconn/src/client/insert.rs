use super::conn::{Conn, ConnState, Incoming, ProgressFn, no_data};
use crate::codec::block::{ColumnHeader, decode_block_any};
use crate::codec::column::{AnyColumn, ColumnSet, StrLayout};
use crate::error::{Error, Result};
use crate::protocol::{ServerPacket, encode_ping};

/// A running INSERT. Send blocks with [`write`](Insert::write), then call
/// [`finish`](Insert::finish). Dropping it unfinished cancels the insert: the
/// next call on the connection reads the rest of it (see [`Conn`]).
///
/// Before each block, the packets the server has sent by then are read
/// without waiting for more. A server exception among them ends the insert:
/// that `write` returns it as [`Error::Server`] and the connection is broken
/// (where the server stands in the protocol is unknown). ClickHouse
/// normally reports a rejected block only after the end of the data, from
/// [`finish`](Insert::finish), which leaves the connection usable.
pub struct Insert<'c> {
    conn: &'c mut Conn,
    schema: Vec<ColumnHeader>,
    /// A Data block with rows has been sent.
    sent_data: bool,
    progress: Option<ProgressFn<'c>>,
}

impl<'c> Insert<'c> {
    /// Reads up to the server's insert header (a Data block with no rows).
    pub(crate) async fn open(
        conn: &'c mut Conn,
        mut progress: Option<ProgressFn<'c>>,
    ) -> Result<Insert<'c>> {
        let o = conn.block_opts();
        let mut cols: Vec<AnyColumn> = Vec::new();
        let mut schema = None;
        loop {
            match conn
                .read_packet(|r, _| decode_block_any(r, o, &mut cols, &mut schema))
                .await?
            {
                Incoming::Data(0) => break,
                Incoming::Data(_) => {
                    conn.state = ConnState::Poisoned;
                    return Err(Error::Protocol(
                        "expected the insert header block, got a block with rows".into(),
                    ));
                }
                Incoming::Packet(p) => {
                    if conn.end_of_query(p, "an insert", &mut progress)? {
                        return Err(Error::Usage(
                            "statement does not accept data; use exec()".into(),
                        ));
                    }
                }
            }
        }
        Ok(Insert::new(conn, schema.unwrap_or_default(), progress))
    }

    /// An insert of the columns `schema`, which the server is ready for.
    pub(super) fn new(
        conn: &'c mut Conn,
        schema: Vec<ColumnHeader>,
        progress: Option<ProgressFn<'c>>,
    ) -> Insert<'c> {
        Insert {
            conn,
            schema,
            sent_data: false,
            progress,
        }
    }

    /// The columns the insert takes, from the server's insert header.
    pub fn schema(&self) -> &[ColumnHeader] {
        &self.schema
    }

    /// How the connection lays out `String` values.
    pub(crate) fn str_layout(&self) -> StrLayout {
        self.conn.insert_opts().str_layout()
    }

    /// Sends `cols` as one block. They must match the schema in count and
    /// type, have equal lengths and hold only numbers that their `Enum` types
    /// have, or this returns [`Error::Schema`] and sends nothing. A block with
    /// no rows sends nothing.
    ///
    /// A `Dynamic` read from a server of another version is refused with
    /// [`Error::Usage`] when this one orders its types, or the members of a
    /// `Variant` in them, differently: versions quote names such as `from` in
    /// `Tuple(from UInt8)` differently, and order by the result. Values in the
    /// shared data of a `Dynamic` or `JSON` are not checked: a `Variant` with
    /// such members in one of them may be read as another member's there.
    ///
    /// An [`Error::Io`] or [`Error::Timeout`] after earlier blocks were sent
    /// means those rows may already be stored.
    pub async fn write(&mut self, cols: &dyn ColumnSet) -> Result<()> {
        self.running()?;
        self.check(cols)?;
        if cols.count() == 0 || cols.get(0).is_empty() {
            return Ok(());
        }
        self.read_arrived().await?;
        self.conn.send_data(&self.schema, cols).await?;
        self.sent_data = true;
        Ok(())
    }

    /// Fails unless the insert can take more (see `Conn::ensure_running`).
    pub(crate) fn running(&self) -> Result<()> {
        self.conn.ensure_running()
    }

    /// Reads the packets that have arrived, without waiting for more.
    async fn read_arrived(&mut self) -> Result<()> {
        while let Some(p) = self.conn.try_read_packet().await? {
            match self.conn.end_of_query(p, "an insert", &mut self.progress) {
                Ok(false) => {}
                Ok(true) => {
                    self.conn.state = ConnState::Poisoned;
                    return Err(Error::Protocol(
                        "the server ended the insert before its data".into(),
                    ));
                }
                // Whether the server still waits for the rest of the data
                // cannot be told: an empty block sent to a server that has
                // ended the query closes the connection, and a ping may be
                // answered mid-data. The connection is not reused.
                Err(e @ Error::Server(_)) => {
                    self.conn.state = ConnState::Poisoned;
                    return Err(e);
                }
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    fn check(&self, cols: &dyn ColumnSet) -> Result<()> {
        if cols.count() != self.schema.len() {
            return Err(Error::Schema {
                column: "(block)".into(),
                expected: format!("{} columns", self.schema.len()),
                got: format!("{} columns", cols.count()),
            });
        }
        let (major, minor, _) = self.conn.server().version;
        let server = (major, minor);
        let mut rows = None;
        for (i, h) in self.schema.iter().enumerate() {
            let c = cols.get(i);
            if !c.accepts(&h.ty) {
                return Err(Error::Schema {
                    column: h.name.clone(),
                    expected: h.type_name.clone(),
                    got: c.type_name(),
                });
            }
            if !c.consistent() {
                return Err(Error::Usage(format!(
                    "column {} has parts of unequal length",
                    h.name
                )));
            }
            c.check_write(Some(server))
                .map_err(|e| e.at(format_args!("column {}", h.name)))?;
            c.check_values(&h.ty, &mut |row, x, e| {
                Err(Error::Schema {
                    column: h.name.clone(),
                    expected: h.type_name.clone(),
                    got: format!("{x} in row {row}, not a value of {e}"),
                })
            })?;
            let first = *rows.get_or_insert(c.len());
            if c.len() != first {
                return Err(Error::Schema {
                    column: h.name.clone(),
                    expected: format!("{first} rows"),
                    got: format!("{} rows", c.len()),
                });
            }
        }
        Ok(())
    }

    /// Sends the end of the data and waits for the server to confirm. A
    /// server exception (a constraint, say) is [`Error::Server`]. Once the
    /// end is sent, a failure to read the reply is
    /// [`Error::InsertOutcomeUnknown`]: the rows may or may not be written.
    /// An [`Error::Io`] or [`Error::Timeout`] after earlier blocks were sent
    /// likewise means those rows may already be stored.
    pub async fn finish(mut self) -> Result<()> {
        self.running()?;
        if !self.conn.end_data(self.sent_data).await? {
            return Ok(());
        }
        let unknown = |e| Error::InsertOutcomeUnknown(Box::new(e));
        loop {
            let p = match self.conn.read_packet(no_data).await.map_err(unknown)? {
                Incoming::Packet(p) => p,
                Incoming::Data(n) => match n {},
            };
            match self.conn.end_of_query(p, "an insert", &mut self.progress) {
                Ok(true) => return Ok(()),
                Ok(false) => {}
                Err(e @ Error::Server(_)) if self.sent_data && !self.conn.is_http() => {
                    self.sync_after_data_error().await;
                    return Err(e);
                }
                Err(e @ Error::Server(_)) => return Err(e),
                Err(e) => return Err(unknown(e)),
            }
        }
    }

    /// The server closes the connection when an exception came from data it
    /// could not read, and keeps it otherwise: a ping tells which. The
    /// connection is poisoned unless the Pong arrives.
    async fn sync_after_data_error(&mut self) {
        self.conn.state = ConnState::Poisoned;
        self.conn.bound_by_drain_timeout();
        encode_ping(self.conn.wbuf());
        if self.conn.flush().await.is_err() {
            return;
        }
        loop {
            match self.conn.read_packet(no_data).await {
                Ok(Incoming::Packet(ServerPacket::Pong)) => {
                    self.conn.state = ConnState::Idle;
                    return;
                }
                Ok(Incoming::Packet(
                    ServerPacket::Progress(_) | ServerPacket::Log | ServerPacket::ProfileEvents,
                )) => {}
                // Anything else leaves the connection poisoned.
                _ => return,
            }
        }
    }
}

impl Drop for Insert<'_> {
    fn drop(&mut self) {
        self.conn.abandon();
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::time::Duration;

    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    use crate::codec::block::{BlockOpts, encode_block};
    use crate::codec::column::{AnyColumn, Num};
    use crate::codec::compress::put_frames;
    use crate::codec::types::ChType;
    use crate::codec::write::{put_i32, put_string, put_u8, put_uvarint};
    use crate::protocol::{CLIENT_REVISION, srv};
    use crate::{ColumnHeader, Config, Conn, Error};

    /// The server's hello and an insert header for `id UInt64`.
    fn hello_and_header() -> Vec<u8> {
        hello_and_header_of(1, crate::Compression::None)
    }

    /// The server's hello and an insert header for `columns` UInt64 columns
    /// (`c0`, `c1`, ...), framed with `c`.
    fn hello_and_header_of(columns: usize, c: crate::Compression) -> Vec<u8> {
        let cols: Vec<AnyColumn> = (0..columns).map(|_| AnyColumn::U64(Num::new())).collect();
        hello_and_block(&u64_header(columns), &cols, c)
    }

    /// The server's hello and a Data packet holding `cols`, framed with `c`.
    pub(crate) fn hello_and_block(
        header: &[ColumnHeader],
        cols: &dyn crate::codec::column::ColumnSet,
        c: crate::Compression,
    ) -> Vec<u8> {
        let mut w = Vec::new();
        put_uvarint(&mut w, srv::HELLO);
        put_string(&mut w, b"ClickHouse");
        put_uvarint(&mut w, 26);
        put_uvarint(&mut w, 8);
        put_uvarint(&mut w, CLIENT_REVISION);
        put_uvarint(&mut w, 0); // parallel replicas protocol
        put_string(&mut w, b"UTC");
        put_string(&mut w, b"fake");
        put_uvarint(&mut w, 0); // patch
        put_string(&mut w, b"notchunked");
        put_string(&mut w, b"notchunked");
        put_uvarint(&mut w, 0); // no password rules
        w.extend_from_slice(&[0; 8]); // nonce
        put_string(&mut w, b""); // no settings
        put_uvarint(&mut w, 0); // query plan serialization
        put_uvarint(&mut w, 0); // cluster function protocol
        w.extend(data_packet(header, cols, c));
        w
    }

    /// A Data packet holding `cols`, framed with `c`.
    pub(crate) fn data_packet(
        header: &[ColumnHeader],
        cols: &dyn crate::codec::column::ColumnSet,
        c: crate::Compression,
    ) -> Vec<u8> {
        let mut w = Vec::new();
        put_uvarint(&mut w, srv::DATA);
        put_string(&mut w, b"");
        let mut block = Vec::new();
        encode_block(&mut block, OPTS, header, cols);
        if c == crate::Compression::None {
            w.extend_from_slice(&block);
        } else {
            put_frames(&mut w, &block, c, &mut Vec::new());
        }
        w
    }

    const OPTS: BlockOpts = BlockOpts {
        revision: CLIENT_REVISION,
        with_info: true,
    };

    pub(crate) fn u64_header(columns: usize) -> Vec<ColumnHeader> {
        (0..columns)
            .map(|i| ColumnHeader {
                name: format!("c{i}"),
                type_name: "UInt64".into(),
                ty: ChType::UInt64,
            })
            .collect()
    }

    /// A server that sends `hello` and then reads until the client closes;
    /// returns its port and what it read.
    pub(crate) async fn reading_server(hello: Vec<u8>) -> (u16, tokio::task::JoinHandle<Vec<u8>>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            sock.write_all(&hello).await.unwrap();
            let mut got = Vec::new();
            sock.read_to_end(&mut got).await.unwrap();
            got
        });
        (port, server)
    }

    /// A block of 16 columns of 2 MiB each is sent column by column: the
    /// buffers hold about 1 MiB plus one column, not the 32 MiB block.
    async fn large_block_is_streamed(c: crate::Compression) {
        const COLUMNS: usize = 16;
        const ROWS: u64 = 1 << 18;
        let (port, server) = reading_server(hello_and_header_of(COLUMNS, c)).await;
        let mut cfg =
            Config::from_url(&format!("clickhouse://default@127.0.0.1:{port}/default")).unwrap();
        cfg.compression = c;
        let mut conn = Conn::connect(&cfg).await.unwrap();
        let mut ins = conn.query("INSERT INTO t").insert().await.unwrap();
        let cols: Vec<AnyColumn> = (0..COLUMNS as u64)
            .map(|k| {
                let mut n = Num::new();
                for i in 0..ROWS {
                    n.push(i * k);
                }
                AnyColumn::U64(n)
            })
            .collect();
        ins.write(&cols).await.unwrap();
        // The read buffer's 1 MiB chunk, and a write buffer of 1 MiB plus
        // one column that may have doubled once as it grew.
        let column = 8 * ROWS as usize;
        let bound = (1 << 20) + 2 * ((1 << 20) + column + 4096);
        let cap = ins.conn.buffer_capacity();
        assert!(cap <= bound, "{c:?}: {cap} bytes buffered, bound {bound}");
        drop(ins);
        drop(conn);
        let got = server.await.unwrap();
        if c == crate::Compression::None {
            // The bytes sent are the block's encoding, as one piece would be.
            let mut want = Vec::new();
            crate::protocol::encode_data(
                &mut want,
                CLIENT_REVISION,
                Some((&u64_header(COLUMNS), &cols)),
                c,
                &mut Default::default(),
            );
            assert!(got.ends_with(&want), "the block sent differs");
        }
    }

    #[tokio::test]
    async fn large_block_is_streamed_uncompressed() {
        large_block_is_streamed(crate::Compression::None).await;
    }

    #[cfg(feature = "lz4")]
    #[tokio::test]
    async fn large_block_is_streamed_lz4() {
        large_block_is_streamed(crate::Compression::Lz4).await;
    }

    /// A column whose encoding panics, `rows` rows long.
    struct PanicOnWrite(usize);

    impl crate::codec::column::Column for PanicOnWrite {
        fn read(
            &mut self,
            _: &mut crate::codec::reader::Reader<'_>,
            _: usize,
        ) -> Result<(), crate::error::DecodeError> {
            unreachable!()
        }
        fn write(&self, _: &mut Vec<u8>) {
            panic!("encoding failed");
        }
        fn push_default(&mut self) {}
        fn len(&self) -> usize {
            self.0
        }
        fn clear(&mut self) {}
        fn truncate(&mut self, _: usize) {}
        fn encoded_len(&self) -> usize {
            0
        }
        fn accepts(&self, _: &ChType) -> bool {
            true
        }
        fn type_name(&self) -> String {
            "PanicOnWrite".into()
        }
    }

    /// A column that panics while it is encoded, after an earlier part of
    /// its block was sent: the connection is broken, not left to cancel a
    /// query with half a block on the wire.
    #[tokio::test]
    async fn panic_mid_block_breaks_the_connection() {
        use std::panic::{AssertUnwindSafe, catch_unwind};
        use std::task::Poll;
        const ROWS: u64 = 1 << 18; // 2 MiB: sent before the next column
        let (port, server) = reading_server(hello_and_header_of(2, crate::Compression::None)).await;
        let cfg =
            Config::from_url(&format!("clickhouse://default@127.0.0.1:{port}/default")).unwrap();
        let mut conn = Conn::connect(&cfg).await.unwrap();
        let mut ins = conn.query("INSERT INTO t").insert().await.unwrap();
        let mut first = Num::<u64>::new();
        (0..ROWS).for_each(|i| first.push(i));
        let mut bad = PanicOnWrite(ROWS as usize);
        {
            let cols = (&mut first, &mut bad);
            let mut w = std::pin::pin!(ins.write(&cols));
            let r = std::future::poll_fn(|cx| {
                match catch_unwind(AssertUnwindSafe(|| w.as_mut().poll(cx))) {
                    Ok(p) => p.map(|_| false),
                    Err(_) => Poll::Ready(true),
                }
            })
            .await;
            assert!(r, "the write panicked");
        }
        drop(ins);
        assert!(conn.is_broken());
        drop(conn);
        server.await.unwrap();
    }

    /// Profile events and then the exception of a refused block, uncompressed.
    pub(crate) fn refusal() -> Vec<u8> {
        let mut w = Vec::new();
        put_uvarint(&mut w, srv::PROFILE_EVENTS);
        put_string(&mut w, b"");
        encode_block(&mut w, OPTS, &[], &Vec::<AnyColumn>::new());
        put_uvarint(&mut w, srv::EXCEPTION);
        put_i32(&mut w, 469);
        put_string(&mut w, b"DB::Exception");
        put_string(&mut w, b"Constraint `c` is violated");
        put_string(&mut w, b"");
        put_u8(&mut w, 0);
        w
    }

    /// A server that reads `read` bytes, sends `last` and closes the
    /// connection with the rest unread, so that writes fail; it is joined
    /// once it has.
    async fn closing_server(read: usize, last: Vec<u8>) -> (Conn, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            sock.write_all(&hello_and_header()).await.unwrap();
            sock.read_exact(&mut vec![0; read]).await.unwrap();
            sock.write_all(&last).await.unwrap();
        });
        let url = format!("clickhouse://default@127.0.0.1:{port}/default");
        let conn = Conn::connect(&Config::from_url(&url).unwrap()).await;
        (conn.unwrap(), server)
    }

    /// The server refuses a block and closes the connection while more is
    /// written: that gives its exception, not the failed write.
    #[tokio::test]
    async fn exception_during_a_write() {
        for (last, refused) in [(refusal(), true), (Vec::new(), false)] {
            // More than the hello and the query, so the block is on its way.
            let (mut conn, server) = closing_server(1 << 20, last).await;
            let mut ins = conn.query("INSERT INTO t").insert().await.unwrap();
            let mut id = Num::<u64>::new();
            (0..8 << 20).for_each(|i| id.push(i)); // more than the sockets hold
            let e = ins.write(&(&mut id,)).await.unwrap_err();
            match &e {
                Error::Server(x) if refused => assert_eq!(x.code, 469),
                Error::Io(_) if !refused => {}
                _ => panic!("{refused}: {e:?}"),
            }
            assert!(matches!(ins.finish().await, Err(Error::Broken)));
            assert!(conn.is_broken());
            server.await.unwrap();
        }
    }

    /// The same when the write that fails is that of the end of the data.
    #[tokio::test]
    async fn exception_before_the_end_of_the_data() {
        let (mut conn, server) = closing_server(1 << 20, refusal()).await;
        let mut ins = conn.query("INSERT INTO t").insert().await.unwrap();
        let mut id = Num::<u64>::new();
        (0..(1 << 17) + 1000).for_each(|i| id.push(i));
        ins.write(&(&mut id,)).await.unwrap();
        server.await.unwrap();
        let e = ins.finish().await.unwrap_err();
        assert!(matches!(&e, Error::Server(x) if x.code == 469), "{e:?}");
        assert!(conn.is_broken());
    }

    /// A server that rejects the insert while its blocks still arrive: the
    /// next `write` reads the exception without waiting and returns it; the
    /// connection, its protocol state unknown, is broken.
    #[tokio::test]
    async fn exception_between_blocks_ends_the_insert() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            sock.write_all(&hello_and_header()).await.unwrap();
            tokio::time::sleep(Duration::from_millis(100)).await;
            sock.write_all(&refusal()).await.unwrap();
            let mut buf = [0; 4096];
            while sock.read(&mut buf).await.unwrap_or(0) > 0 {}
        });
        let cfg =
            Config::from_url(&format!("clickhouse://default@127.0.0.1:{port}/default")).unwrap();
        let mut conn = Conn::connect(&cfg).await.unwrap();
        let mut ins = conn.query("INSERT INTO t").insert().await.unwrap();
        let mut id = Num::<u64>::new();
        id.push(1);
        ins.write(&(&mut id,)).await.unwrap();
        tokio::time::sleep(Duration::from_millis(300)).await;
        let e = ins.write(&(&mut id,)).await.unwrap_err();
        assert!(matches!(&e, Error::Server(x) if x.code == 469), "{e:?}");
        let e = ins.write(&(&mut id,)).await.unwrap_err();
        assert!(matches!(&e, Error::Broken), "{e:?}");
        let e = ins.finish().await.unwrap_err();
        assert!(matches!(&e, Error::Broken), "{e:?}");
        assert!(conn.is_broken());
        drop(conn);
        server.await.unwrap();
    }
}
