use std::io;
use std::time::Duration;

#[cfg(feature = "tls")]
use tokio::io::AsyncReadExt;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpStream;
use tokio::time::{Instant, timeout, timeout_at};

use super::chunked::{Dechunk, MAX_CHUNK, frame};
use super::config::Config;
#[cfg(feature = "tls")]
use super::config::{TlsConfig, TlsRoots};
use super::insert::Insert;
use super::select::Select;
use crate::codec::block::{
    BlockOpts, ColumnHeader, Partial, encode_block_head, encode_column, skip_block_resume,
};
use crate::codec::column::{AnyColumn, ColumnSet};
use crate::codec::compress::{Compression, FrameScratch, inflate, put_frames};
use crate::codec::reader::Reader;
use crate::codec::stream::{SHRINK_ABOVE, StreamDecoder, grow};
use crate::error::{DecodeError, Error, Result, ServerException};
use crate::protocol::{
    CLIENT_REVISION, Chunked, Progress, QueryPacket, REV_COMPRESSED_LOGS_PROFILE_EVENTS,
    ServerInfo, ServerPacket, decode_packet_head, encode_addendum, encode_cancel, encode_data,
    encode_data_head, encode_hello, encode_query, read_table_columns,
};

/// Spare buffer capacity offered to each socket read.
const READ_CHUNK: usize = 1 << 20;

/// What a write buffer over [`SHRINK_ABOVE`] is shrunk to once a query ends.
const KEEP_WRITE: usize = 1 << 20;
/// A chunked message up to this size is moved for its header, to go out in
/// one write with it.
const SMALL_MESSAGE: usize = 64 << 10;

/// How long a write that failed waits for the reason that the server sent.
const EXPLAIN_TIME: Duration = Duration::from_secs(1);

/// A block being sent goes out whenever this much of it is encoded.
const SEND_CHUNK: usize = 1 << 20;

/// A query's progress callback; it lives with the query and goes with it.
pub(crate) type ProgressFn<'c> = Box<dyn FnMut(&Progress) + Send + 'c>;

/// The socket, plain or TLS, or the HTTP connection in its place.
pub(super) enum Transport {
    Plain(TcpStream),
    #[cfg(feature = "tls")]
    Tls(Box<tokio_rustls::client::TlsStream<TcpStream>>),
    #[cfg(feature = "http")]
    Http(Box<super::http::Http>),
}

impl Transport {
    async fn write_all(&mut self, b: &[u8]) -> io::Result<()> {
        match self {
            Transport::Plain(s) => s.write_all(b).await,
            #[cfg(feature = "tls")]
            Transport::Tls(s) => {
                s.write_all(b).await?;
                s.flush().await
            }
            #[cfg(feature = "http")]
            Transport::Http(_) => unreachable!("packets are not for HTTP"),
        }
    }
}

/// What a connect needs that does not change between connects: with TLS,
/// the client config and the name the certificate must hold. Built once,
/// before connecting, so a bad config fails without touching the network.
#[derive(Clone)]
pub(crate) struct Connector {
    #[cfg(feature = "tls")]
    pub(super) tls: Option<(
        tokio_rustls::TlsConnector,
        rustls::pki_types::ServerName<'static>,
    )>,
}

impl Connector {
    /// Errors are [`Error::Config`] messages.
    pub(crate) fn new(cfg: &Config) -> std::result::Result<Connector, String> {
        if cfg.http {
            #[cfg(feature = "http")]
            super::http::check(cfg)?;
            #[cfg(not(feature = "http"))]
            return Err("HTTP (`Config::http`) needs the `http` feature".into());
        } else if !cfg.http_path.is_empty() {
            return Err("http_path is for HTTP addresses".into());
        }
        Ok(Connector {
            #[cfg(feature = "tls")]
            tls: cfg
                .tls
                .as_ref()
                .map(|t| tls_connector(t, &cfg.host))
                .transpose()?,
        })
    }
}

/// A TLS connector for `t`, and the name the certificate must hold.
#[cfg(feature = "tls")]
fn tls_connector(
    t: &TlsConfig,
    host: &str,
) -> std::result::Result<
    (
        tokio_rustls::TlsConnector,
        rustls::pki_types::ServerName<'static>,
    ),
    String,
> {
    use rustls::pki_types::pem::PemObject;
    use rustls::pki_types::{CertificateDer, ServerName};
    let mut roots = rustls::RootCertStore::empty();
    match &t.roots {
        TlsRoots::WebPki => roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned()),
        TlsRoots::Pem(pem) => {
            for c in CertificateDer::pem_slice_iter(pem) {
                let c = c.map_err(|e| format!("TLS roots: {e}"))?;
                roots.add(c).map_err(|e| format!("TLS roots: {e}"))?;
            }
            if roots.is_empty() {
                return Err("TLS roots: no certificate in the PEM".into());
            }
        }
    }
    let name = t.server_name.as_deref().unwrap_or(host);
    let name = ServerName::try_from(name.to_string())
        .map_err(|_| format!("`{name}` is not a valid TLS server name"))?;
    // Always this provider, never a process-wide default someone else set.
    let provider = std::sync::Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let cfg = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| format!("TLS: {e}"))?
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok((
        tokio_rustls::TlsConnector::from(std::sync::Arc::new(cfg)),
        name,
    ))
}

/// Polls a TLS read once: `WouldBlock` if no plaintext is ready, as
/// `try_read_buf` on a plain socket.
#[cfg(feature = "tls")]
async fn try_read_tls(
    s: &mut tokio_rustls::client::TlsStream<TcpStream>,
    buf: &mut bytes::BytesMut,
) -> io::Result<usize> {
    use std::future::Future;
    use std::task::Poll;
    let mut read = std::pin::pin!(s.read_buf(buf));
    std::future::poll_fn(|cx| match read.as_mut().poll(cx) {
        Poll::Ready(r) => Poll::Ready(r),
        Poll::Pending => Poll::Ready(Err(io::ErrorKind::WouldBlock.into())),
    })
    .await
}

fn closed() -> Error {
    Error::Io(io::Error::new(
        io::ErrorKind::UnexpectedEof,
        "the server closed the connection",
    ))
}

/// What a packet read returned: a decoded Data block, or any other packet.
pub(crate) enum Incoming<T> {
    Data(T),
    Packet(ServerPacket),
}

/// Decodes the blocks of a query nobody reads (drain, exec): each is read
/// and dropped. It resumes at the column a short attempt stopped on, even
/// one where an abandoned select stopped, and the finished columns leave the
/// buffer, so a block arriving in many pieces costs linear work.
pub(crate) fn discard(
    r: &mut Reader<'_>,
    o: BlockOpts,
    partial: &mut Option<Partial>,
) -> Result<usize, DecodeError> {
    skip_block_resume(r, o, partial)
}

/// A packet whose head was read and whose block is read next.
#[derive(Debug, Clone, Copy)]
enum InBlock {
    Data,
    /// With compression only; otherwise read whole with the head.
    Totals,
    /// With compression only, as Totals.
    Extremes,
    /// With compression from revision 54481 on, as Totals.
    Log,
    /// As Log.
    ProfileEvents,
    /// As Log; its table name and columns are framed too.
    TableColumns,
}

/// What a packet head decode gave: a whole packet, or a block to read.
enum Head {
    Done(ServerPacket),
    Block(InBlock),
}

/// One native-protocol connection. It runs one query at a time.
///
/// Timeouts ([`Config::connect_timeout`], [`Config::query_timeout`]) return
/// [`Error::Timeout`]. A query that times out while reading is abandoned and
/// drained as below; one that times out while writing breaks the connection.
///
/// A query not read to its end is cancelled: a [`Select`] dropped before
/// `next()` returned `false`, a [`RowCursor`](crate::RowCursor) dropped
/// before `next()` returned `None`, an [`Insert`] dropped without `finish`
/// (or a [`RowInsert`](crate::RowInsert) without `end`),
/// or a call whose future was dropped while it waited for the server (by a
/// timeout, say). The next call on the connection sends Cancel and reads the
/// rest of that query before running its own, within
/// [`Config::drain_timeout`]. Over HTTP (see [`Config::http`]) there is nothing
/// to read: the HTTP connection of such a query is closed at once, and the next
/// call opens a new one.
///
/// These leave the connection broken, after which every later call returns
/// [`Error::Broken`] (see [`is_broken`](Conn::is_broken)); open a new one:
///
/// - a transport failure (an I/O error, or the server closing the socket);
/// - result data that cannot be decoded, or does not match the bound
///   columns ([`Error::Corrupt`], [`Error::Schema`] raised while decoding
///   data), including a row that cannot be read into its struct. A
///   [`Error::Schema`] from the header check when a fetch starts, from
///   `insert_rows`'s header check, or from [`Insert::write`]'s check before
///   anything is sent leaves the connection usable. A column whose pending
///   bytes pass 256 MiB is [`Error::Limit`]; the cap is on the column being
///   decoded, not on a whole block;
/// - a result column of a type this version does not support
///   ([`Error::Unsupported`]);
/// - a write that did not complete, such as an [`Insert::write`] whose
///   future was dropped while it sent the block: nothing can resume it;
/// - a cancelled query that does not end within the drain timeout.
///
/// A server exception ([`Error::Server`]) ends the query and leaves the
/// connection usable, unless it came while something was being sent, such as
/// the blocks of an insert.
/// [`Error::Usage`] and an insert block rejected by [`Insert::write`]'s schema
/// check before anything is sent leave it usable too.
pub struct Conn {
    pub(super) stream: Transport,
    /// Bytes as received; over HTTP, those of the blocks.
    pub(super) dec: StreamDecoder,
    /// Decompressed frames of the block being read, with compression on.
    plain: StreamDecoder,
    /// The packet whose block is being read: from `plain` with
    /// compression, else from `dec`.
    block: Option<InBlock>,
    /// Where that block's decode stopped: the columns before it are done
    /// and gone from the buffer. Kept here, not by the reader, so whoever
    /// reads on (a drain after a cancelled select) starts there.
    pub(super) partial: Option<Partial>,
    compression: Compression,
    /// Kept between blocks sent compressed.
    frames: FrameScratch,
    pub(super) wbuf: Vec<u8>,
    /// Which directions frame their packets in chunks.
    chunked: Chunked,
    /// With chunked reads: takes the chunk headers out of what is received.
    dechunk: Dechunk,
    /// With chunked writes: a message was begun and not yet ended.
    chunk_open: bool,
    pub(super) server: ServerInfo,
    /// Negotiated revision: min(CLIENT_REVISION, server).
    pub(super) revision: u64,
    pub(super) settings: Vec<(String, String)>,
    drain_timeout: Duration,
    query_timeout: Option<Duration>,
    /// When the running query times out, and its configured limit.
    pub(super) deadline: Option<(Instant, Duration)>,
    pub(crate) state: ConnState,
}

/// Where the connection is in the protocol.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ConnState {
    /// At a protocol boundary: a query may be sent.
    Idle,
    /// A query was sent and has not ended.
    Pending,
    /// A query was abandoned; the next call cancels it and reads to its end.
    Draining { cancel_sent: bool },
    /// Out of sync with the server, or closed: never used again.
    Poisoned,
}

impl Conn {
    /// Connects, exchanges hellos and sends the addendum. With
    /// `Config::tls` the TLS handshake comes first; it is bounded by the
    /// same connect timeout.
    pub async fn connect(cfg: &Config) -> Result<Conn> {
        let connector = Connector::new(cfg).map_err(Error::Config)?;
        Conn::connect_with(cfg, &connector).await
    }

    /// [`connect`](Conn::connect) with a connector built from `cfg`.
    pub(crate) async fn connect_with(cfg: &Config, connector: &Connector) -> Result<Conn> {
        match timeout(cfg.connect_timeout, Conn::open(cfg, connector)).await {
            Ok(r) => r,
            Err(_) => Err(Error::Timeout {
                what: "connect",
                after: cfg.connect_timeout,
            }),
        }
    }

    async fn open(cfg: &Config, connector: &Connector) -> Result<Conn> {
        #[cfg(feature = "http")]
        if cfg.http {
            return Box::pin(Conn::open_http(cfg, connector)).await;
        }
        #[cfg(not(feature = "tls"))]
        let _ = connector;
        let tcp = TcpStream::connect((cfg.host.as_str(), cfg.port)).await?;
        tcp.set_nodelay(true)?;
        #[cfg(feature = "tls")]
        let stream = match &connector.tls {
            Some((c, name)) => Transport::Tls(Box::new(c.connect(name.clone(), tcp).await?)),
            None => Transport::Plain(tcp),
        };
        #[cfg(not(feature = "tls"))]
        let stream = Transport::Plain(tcp);
        let mut conn = Conn::new(cfg, stream);
        encode_hello(&mut conn.wbuf, &cfg.database, &cfg.user, &cfg.password);
        conn.flush().await?;
        let chunked = match conn.read_packet(no_data).await? {
            Incoming::Packet(ServerPacket::Hello(info, extra)) => {
                conn.revision = info.revision.min(CLIENT_REVISION);
                conn.server = info;
                extra.chunked
            }
            Incoming::Packet(ServerPacket::Exception(e)) => return Err(Error::Server(e)),
            Incoming::Packet(p) => return Err(unexpected(&p, "the server hello")),
            Incoming::Data(n) => match n {},
        };
        encode_addendum(&mut conn.wbuf, conn.revision, chunked);
        if !conn.wbuf.is_empty() {
            conn.flush().await?;
        }
        // Both sides frame what follows the addendum. The server sends
        // nothing before a query, so no bytes after its hello are buffered.
        conn.chunked = chunked;
        Ok(conn)
    }

    /// A connection on which nothing was sent yet.
    pub(super) fn new(cfg: &Config, stream: Transport) -> Conn {
        Conn {
            stream,
            dec: StreamDecoder::new(),
            plain: StreamDecoder::new(),
            block: None,
            partial: None,
            compression: cfg.compression,
            frames: FrameScratch::default(),
            wbuf: Vec::new(),
            chunked: Chunked::default(),
            dechunk: Dechunk::default(),
            chunk_open: false,
            server: ServerInfo {
                name: String::new(),
                version: (0, 0, 0),
                revision: 0,
                timezone: String::new(),
                display_name: String::new(),
            },
            revision: CLIENT_REVISION,
            settings: cfg.settings.clone(),
            drain_timeout: cfg.drain_timeout,
            query_timeout: cfg.query_timeout,
            deadline: None,
            state: ConnState::Idle,
        }
    }

    /// Whether the connection is broken: every query on it fails with
    /// [`Error::Broken`].
    pub fn is_broken(&self) -> bool {
        self.state == ConnState::Poisoned
    }

    /// Cancels a query that was not read to its end (see [`Conn`]) and
    /// reads the rest of it, within [`Config::drain_timeout`], leaving the
    /// connection ready for a new query. That covers an [`Insert`] dropped
    /// without `finish` (or a [`RowInsert`](crate::RowInsert) without `end`)
    /// as well as a dropped [`Select`]: the INSERT is cancelled; whether
    /// blocks it already sent were stored is up to the server. With no such
    /// query it returns `Ok` at once.
    ///
    /// Every call settles the connection before it starts its own query, so
    /// this is never needed for correctness: call it to stop the server's
    /// query now rather than at the connection's next use, for instance
    /// before keeping an idle connection around.
    ///
    /// [`Error::Broken`] when the connection is broken (see
    /// [`is_broken`](Conn::is_broken)), or the drain failed or timed out,
    /// which breaks it.
    pub async fn settle(&mut self) -> Result<()> {
        // The drain has its own bound; an expired query deadline must not cut it.
        self.deadline = None;
        // Over HTTP the connection was closed, or is now: nothing to drain.
        if self.is_http() && self.state != ConnState::Poisoned {
            self.abandon();
            self.state = ConnState::Idle;
            return Ok(());
        }
        match self.state {
            ConnState::Idle => return Ok(()),
            ConnState::Poisoned => return Err(Error::Broken),
            // A call's future was dropped mid-query.
            ConnState::Pending => self.abandon(),
            ConnState::Draining { .. } => {}
        }
        match tokio::time::timeout(self.drain_timeout, self.drain()).await {
            Ok(Ok(())) => Ok(()),
            _ => {
                self.state = ConnState::Poisoned;
                Err(Error::Broken)
            }
        }
    }

    /// Whether the connection is HTTP.
    pub(crate) fn is_http(&self) -> bool {
        #[cfg(feature = "http")]
        return matches!(self.stream, Transport::Http(_));
        #[cfg(not(feature = "http"))]
        false
    }

    /// Marks a running query abandoned: the next call cancels and drains it.
    /// Over HTTP its connection is closed now.
    pub(crate) fn abandon(&mut self) {
        #[cfg(feature = "http")]
        if self.state != ConnState::Idle {
            self.http_close();
        }
        if self.state == ConnState::Pending {
            self.state = ConnState::Draining { cancel_sent: false };
        }
    }

    /// Sends Cancel once, then discards packets up to EndOfStream or an
    /// exception (which belongs to the abandoned query).
    async fn drain(&mut self) -> Result<()> {
        if self.state == (ConnState::Draining { cancel_sent: false }) {
            encode_cancel(&mut self.wbuf);
            self.flush().await?;
            self.state = ConnState::Draining { cancel_sent: true };
        }
        loop {
            let o = self.block_opts();
            let p = self.read_packet(|r, p| discard(r, o, p)).await?;
            if let Incoming::Packet(p) = p {
                // An abandoned query's callback is gone with it.
                match self.end_of_query(p, "a cancelled query", &mut None) {
                    Ok(true) | Err(Error::Server(_)) => return Ok(()),
                    Ok(false) => {}
                    Err(e) => return Err(e),
                }
            }
        }
    }

    /// The bytes held by the connection's buffers (read, write and
    /// compression), for tests of what it keeps between queries. Exact once
    /// a query has ended; during one, the read buffers' consumed bytes still
    /// allocated in front of them are left out.
    #[doc(hidden)]
    pub fn buffer_capacity(&self) -> usize {
        self.dec.capacity()
            + self.plain.capacity()
            + self.wbuf.capacity()
            + self.frames.body.capacity()
            + self.frames.out.capacity()
    }

    /// Whether a read buffer's allocation could take `n` more bytes in
    /// place: how tests see how large it grew.
    #[cfg(test)]
    pub(crate) fn read_buffers_could_take(&mut self, n: usize) -> bool {
        self.dec.buffer_mut().try_reclaim(n) || self.plain.buffer_mut().try_reclaim(n)
    }

    /// Whether a block's decode stopped after some of it was read.
    #[cfg(test)]
    pub(crate) fn mid_block(&self) -> bool {
        self.partial.is_some()
    }

    /// What the server said about itself in its hello.
    pub fn server(&self) -> &ServerInfo {
        &self.server
    }

    /// Runs a statement to its end, discarding any result blocks. An INSERT
    /// given without its data (`INSERT INTO t VALUES`) inserts zero rows.
    pub async fn exec(&mut self, sql: &str) -> Result<()> {
        self.query(sql).exec().await
    }

    /// Starts building a query; run it with `select`, `select_any` or `insert`.
    pub fn query(&mut self, sql: &str) -> Query<'_> {
        Query {
            conn: self,
            sql: sql.to_string(),
            settings: Vec::new(),
            params: Vec::new(),
            query_id: None,
            timeout: None,
            progress: None,
        }
    }

    pub(crate) fn block_opts(&self) -> BlockOpts {
        BlockOpts {
            revision: self.revision,
            with_info: true,
        }
    }

    /// [`block_opts`](Conn::block_opts) of the blocks sent.
    pub(crate) fn insert_opts(&self) -> BlockOpts {
        #[cfg(feature = "http")]
        if self.is_http() {
            return super::http::INSERT_BLOCKS;
        }
        self.block_opts()
    }

    /// Appends a Data packet holding `block` (`None`: the empty block) to
    /// the write buffer.
    pub(crate) fn put_data(&mut self, block: Option<(&[ColumnHeader], &dyn ColumnSet)>) {
        encode_data(
            &mut self.wbuf,
            self.revision,
            block,
            self.compression,
            &mut self.frames,
        );
    }

    /// Sends a Data packet holding `cols`, column by column: whenever 1 MiB
    /// is encoded it is sent, so the buffers hold about 1 MiB plus one
    /// column, never the whole block. With compression each send is its own
    /// frames (the server takes a block split anywhere). Poisoned until the
    /// whole block is sent: a failed or cancelled write, or a panic while a
    /// column is encoded, leaves part of it on the wire.
    pub(crate) async fn send_data(
        &mut self,
        headers: &[ColumnHeader],
        cols: &dyn ColumnSet,
    ) -> Result<()> {
        let state = std::mem::replace(&mut self.state, ConnState::Poisoned);
        let o = self.insert_opts();
        let rows = if cols.count() == 0 {
            0
        } else {
            cols.get(0).len()
        };
        if !self.is_http() {
            encode_data_head(&mut self.wbuf);
        }
        self.frames.body.clear();
        encode_block_head(self.block_buf(), o, headers.len(), rows);
        for (i, h) in headers.iter().enumerate() {
            encode_column(self.block_buf(), o, h, cols.get(i), rows);
            if self.block_buf().len() >= SEND_CHUNK {
                self.frame_block_buf();
                self.flush_part(false).await?;
            }
        }
        self.frame_block_buf();
        self.flush().await?;
        self.state = state;
        Ok(())
    }

    /// Sends the end of an insert's data, after blocks if `any`. `false` when
    /// there is no answer to wait for: over HTTP an insert without rows sends
    /// nothing.
    pub(crate) async fn end_data(&mut self, any: bool) -> Result<bool> {
        #[cfg(feature = "http")]
        if self.is_http() {
            return self.http_end_data(any).await;
        }
        let _ = any;
        self.put_data(None);
        self.flush().await?;
        Ok(true)
    }

    /// Where a block being sent is encoded: the write buffer, or with
    /// compression the buffer its frames are made from.
    fn block_buf(&mut self) -> &mut Vec<u8> {
        if self.compression == Compression::None {
            &mut self.wbuf
        } else {
            &mut self.frames.body
        }
    }

    /// With compression, moves the encoded part of a block to the write
    /// buffer as frames.
    fn frame_block_buf(&mut self) {
        if self.compression != Compression::None && !self.frames.body.is_empty() {
            put_frames(
                &mut self.wbuf,
                &self.frames.body,
                self.compression,
                &mut self.frames.out,
            );
            self.frames.body.clear();
        }
    }

    pub(crate) fn wbuf(&mut self) -> &mut Vec<u8> {
        &mut self.wbuf
    }

    /// Handles a non-Data packet of a running query. `Ok(true)`: EndOfStream,
    /// the query is over. An exception also ends it (no EndOfStream follows).
    /// Progress goes to `progress`; other side packets are ignored.
    pub(crate) fn end_of_query(
        &mut self,
        p: ServerPacket,
        during: &str,
        progress: &mut Option<ProgressFn<'_>>,
    ) -> Result<bool> {
        match p {
            ServerPacket::Progress(p) => {
                if let Some(f) = progress {
                    f(&p);
                }
                Ok(false)
            }
            ServerPacket::EndOfStream => {
                self.query_ended();
                Ok(true)
            }
            ServerPacket::Exception(e) => {
                self.query_ended();
                Err(Error::Server(e))
            }
            ServerPacket::ProfileInfo(_)
            | ServerPacket::ProfileEvents
            | ServerPacket::Log
            | ServerPacket::TableColumns
            | ServerPacket::TimezoneUpdate(_)
            | ServerPacket::Totals
            | ServerPacket::Extremes => Ok(false),
            ServerPacket::Hello(..) | ServerPacket::Pong | ServerPacket::Data => {
                self.state = ConnState::Poisoned;
                Err(unexpected(&p, during))
            }
        }
    }

    /// Back at a protocol boundary. Buffers a large query grew are given
    /// back, so an idle connection holds little.
    fn query_ended(&mut self) {
        self.state = ConnState::Idle;
        #[cfg(feature = "http")]
        if let Transport::Http(h) = &mut self.stream {
            h.ended();
        }
        self.dec.shrink();
        self.plain.shrink();
        for v in [&mut self.wbuf, &mut self.frames.body, &mut self.frames.out] {
            if v.capacity() > SHRINK_ABOVE {
                v.shrink_to(KEEP_WRITE);
            }
        }
    }

    /// Starts the time of a query, limited to `timeout` or else the config's.
    pub(super) fn set_deadline(&mut self, timeout: Option<Duration>) {
        // A limit too large to add to the clock is no limit.
        self.deadline = timeout
            .or(self.query_timeout)
            .and_then(|d| Some((Instant::now().checked_add(d)?, d)));
    }

    /// Replaces the query's expired or running deadline with the drain
    /// timeout, for cleanup that must not be cut by the query's own limit.
    pub(crate) fn bound_by_drain_timeout(&mut self) {
        let d = self.drain_timeout;
        self.deadline = Instant::now().checked_add(d).map(|at| (at, d));
    }

    /// Fails unless the running query can still be used: the connection is
    /// broken, or the query was abandoned (a read timed out).
    pub(crate) fn ensure_running(&self) -> Result<()> {
        match self.state {
            ConnState::Poisoned => Err(Error::Broken),
            ConnState::Draining { .. } => Err(Error::Usage(
                "the query was abandoned after a timeout or a cancelled call; drop it".into(),
            )),
            _ => Ok(()),
        }
    }

    /// Writes and clears the write buffer, which ends with a whole packet,
    /// within the query's deadline. Poisoned until the write completes: one
    /// that fails, times out or is cancelled leaves bytes unsent, and nothing
    /// can resume it.
    pub(crate) async fn flush(&mut self) -> Result<()> {
        self.flush_part(true).await
    }

    /// [`flush`](Conn::flush); `end` unset when the write buffer ends inside
    /// a packet, which a chunked message must not end in.
    async fn flush_part(&mut self, end: bool) -> Result<()> {
        #[cfg(feature = "http")]
        if self.is_http() {
            return Box::pin(self.http_flush()).await;
        }
        let state = std::mem::replace(&mut self.state, ConnState::Poisoned);
        let w = async {
            if !self.chunked.send {
                return self.stream.write_all(&self.wbuf).await;
            }
            if self.wbuf.is_empty() && !self.chunk_open {
                return Ok(());
            }
            let n = self.wbuf.len();
            if n > MAX_CHUNK {
                for (head, body) in frame(&self.wbuf, end) {
                    self.stream.write_all(&head).await?;
                    if !body.is_empty() {
                        self.stream.write_all(body).await?;
                    }
                }
            } else {
                // One chunk and the end in the buffer, so a write (a TLS
                // record) each takes whole messages; a large body is not
                // moved for its header, which goes out on its own.
                if end {
                    self.wbuf.extend_from_slice(&[0; 4]);
                }
                let head = (n as u32).to_le_bytes();
                if n > SMALL_MESSAGE {
                    self.stream.write_all(&head).await?;
                } else if n > 0 {
                    self.wbuf.splice(..0, head);
                }
                if !self.wbuf.is_empty() {
                    self.stream.write_all(&self.wbuf).await?;
                }
            }
            self.chunk_open = !end;
            Ok(())
        };
        let r = match self.deadline {
            Some((at, after)) => match timeout_at(at, w).await {
                Ok(r) => r.map_err(Error::from),
                Err(_) => Err(Error::Timeout {
                    what: "query",
                    after,
                }),
            },
            None => w.await.map_err(Error::from),
        };
        self.wbuf.clear();
        if let Err(Error::Io(_)) = &r
            && let Some(e) = self.sent_exception().await
        {
            return Err(Error::Server(e));
        }
        r?;
        self.state = state;
        Ok(())
    }

    /// The exception that the server sent before it closed the connection, if
    /// any: a write that fails can be its first sign. Waits no longer than the
    /// query may take.
    async fn sent_exception(&mut self) -> Option<ServerException> {
        let end = Instant::now() + EXPLAIN_TIME;
        let end = self.deadline.map_or(end, |(at, _)| at.min(end));
        let read = async {
            loop {
                match self.read_packet_inner(no_data, true).await {
                    Ok(Some(Incoming::Packet(ServerPacket::Exception(e)))) => return Some(e),
                    Ok(_) => {}
                    Err(_) => return None,
                }
            }
        };
        timeout_at(end, read).await.ok().flatten()
    }

    /// Reads one whole packet. A Data packet's block is decoded by `data`,
    /// given where a previous attempt at the block stopped (see
    /// [`decode_block_resume`](crate::codec::block::decode_block_resume)).
    /// An error poisons the connection, except a query timeout, which
    /// abandons the query (the next call drains it). A timed out or
    /// cancelled read keeps the bytes read so far, so a later read starts at
    /// the same packet.
    ///
    /// Decoding runs over the buffered bytes before any read is awaited, so a
    /// complete packet in the buffer never waits on the socket.
    pub(crate) async fn read_packet<T>(
        &mut self,
        data: impl FnMut(&mut Reader<'_>, &mut Option<Partial>) -> Result<T, DecodeError>,
    ) -> Result<Incoming<T>> {
        let r = match self.deadline {
            Some((at, after)) => match timeout_at(at, self.read_packet_wait(data)).await {
                Ok(r) => r,
                Err(_) => {
                    self.abandon();
                    return Err(Error::Timeout {
                        what: "query",
                        after,
                    });
                }
            },
            None => self.read_packet_wait(data).await,
        };
        match &r {
            Ok(_) => {}
            // Over HTTP the next query is a new request.
            Err(Error::Http { .. } | Error::Usage(_)) if self.is_http() => self.query_ended(),
            Err(_) => self.state = ConnState::Poisoned,
        }
        r
    }

    async fn read_packet_wait<T>(
        &mut self,
        mut data: impl FnMut(&mut Reader<'_>, &mut Option<Partial>) -> Result<T, DecodeError>,
    ) -> Result<Incoming<T>> {
        // Waiting, the inner read returns only a packet.
        loop {
            if let Some(p) = self.read_packet_inner(&mut data, true).await? {
                return Ok(p);
            }
        }
    }

    /// Reads a packet that has arrived, without waiting for the socket:
    /// `None` when no whole packet is buffered or readable now. Data packets
    /// are a protocol error (an insert reads this between its blocks). An
    /// error poisons the connection.
    pub(crate) async fn try_read_packet(&mut self) -> Result<Option<ServerPacket>> {
        let r = self.read_packet_inner(&mut no_data, false).await;
        if r.is_err() {
            self.state = ConnState::Poisoned;
        }
        Ok(r?.map(|p| match p {
            Incoming::Packet(p) => p,
            Incoming::Data(n) => match n {},
        }))
    }

    /// Reads one packet; with `wait` unset, returns `None` instead of
    /// waiting for the socket.
    async fn read_packet_inner<T>(
        &mut self,
        mut data: impl FnMut(&mut Reader<'_>, &mut Option<Partial>) -> Result<T, DecodeError>,
        wait: bool,
    ) -> Result<Option<Incoming<T>>> {
        #[cfg(feature = "http")]
        if self.is_http() {
            // An insert sees an early answer when it writes.
            return if wait {
                Box::pin(self.read_http(&mut data)).await.map(Some)
            } else {
                Ok(None)
            };
        }
        let revision = self.revision;
        let compressed = self.compression != Compression::None;
        let logs_framed = compressed && revision >= REV_COMPRESSED_LOGS_PROFILE_EVENTS;
        loop {
            if let Some(b) = self.block {
                let o = self.block_opts();
                let partial = &mut self.partial;
                let src = if compressed {
                    &mut self.plain
                } else {
                    &mut self.dec
                };
                let p = src.try_decode(|r| {
                    Ok(match b {
                        InBlock::Data => Incoming::Data(data(r, partial)?),
                        InBlock::Totals => {
                            skip_block_resume(r, o, partial)?;
                            Incoming::Packet(ServerPacket::Totals)
                        }
                        InBlock::Extremes => {
                            skip_block_resume(r, o, partial)?;
                            Incoming::Packet(ServerPacket::Extremes)
                        }
                        InBlock::Log => {
                            skip_block_resume(r, o, partial)?;
                            Incoming::Packet(ServerPacket::Log)
                        }
                        InBlock::ProfileEvents => {
                            skip_block_resume(r, o, partial)?;
                            Incoming::Packet(ServerPacket::ProfileEvents)
                        }
                        InBlock::TableColumns => {
                            read_table_columns(r)?;
                            Incoming::Packet(ServerPacket::TableColumns)
                        }
                    })
                })?;
                if let Some(p) = p {
                    self.block = None;
                    return Ok(Some(p));
                }
                // The finished columns leave the buffer: it holds the
                // column being read, not the block.
                if let Some(n) = partial.as_mut().map(Partial::commit) {
                    src.commit(n);
                }
                if !self.fill(wait).await? {
                    return Ok(None);
                }
                continue;
            }
            let h = self.dec.try_decode(|r| {
                Ok(match decode_packet_head(r, revision, compressed)? {
                    ServerPacket::Data => Head::Block(InBlock::Data),
                    ServerPacket::Totals if compressed => Head::Block(InBlock::Totals),
                    ServerPacket::Extremes if compressed => Head::Block(InBlock::Extremes),
                    ServerPacket::Log if logs_framed => Head::Block(InBlock::Log),
                    ServerPacket::ProfileEvents if logs_framed => {
                        Head::Block(InBlock::ProfileEvents)
                    }
                    ServerPacket::TableColumns if logs_framed => Head::Block(InBlock::TableColumns),
                    p => Head::Done(p),
                })
            })?;
            match h {
                Some(Head::Done(p)) => return Ok(Some(Incoming::Packet(p))),
                Some(Head::Block(b)) => self.block = Some(b),
                None => {
                    if !self.fill(wait).await? {
                        return Ok(None);
                    }
                }
            }
        }
    }

    /// Whether a decode attempt is worth making: on the received bytes, or,
    /// inside a block with compression, on the decompressed ones (whole
    /// frames move there as the block needs them).
    fn ready(&mut self) -> Result<bool> {
        if self.block.is_none() || self.compression == Compression::None {
            return Ok(self.dec.should_retry());
        }
        Ok(inflate(self.dec.buffer_mut(), &mut self.plain)?)
    }

    /// With chunked reads, takes the chunk headers out of what was received
    /// into the decoder's buffer from `from` on.
    fn unchunk(&mut self, from: usize) -> Result<()> {
        if self.chunked.recv {
            self.dechunk.unchunk(self.dec.buffer_mut(), from)?;
        }
        Ok(())
    }

    /// Reads until a decode attempt is worth making: `true`. With `wait`
    /// unset, `false` when that would wait for the socket.
    async fn fill(&mut self, wait: bool) -> Result<bool> {
        loop {
            if self.ready()? {
                return Ok(true);
            }
            let buf = self.dec.buffer_mut();
            grow(buf, READ_CHUNK);
            let from = buf.len();
            let r = match &mut self.stream {
                Transport::Plain(s) => s.try_read_buf(buf),
                #[cfg(feature = "tls")]
                Transport::Tls(s) => try_read_tls(s, buf).await,
                #[cfg(feature = "http")]
                Transport::Http(_) => unreachable!("packets are not for HTTP"),
            };
            match r {
                Ok(n) if n > 0 => self.unchunk(from)?,
                // No more for now, or at all: what came can be a whole packet.
                r => {
                    if self.block.is_some() && self.compression != Compression::None {
                        self.plain.mark_idle();
                    } else {
                        self.dec.mark_idle();
                    }
                    if self.ready()? {
                        return Ok(true);
                    }
                    match r {
                        Ok(_) => return Err(closed()),
                        Err(e) if e.kind() != io::ErrorKind::WouldBlock => return Err(e.into()),
                        Err(_) => {}
                    }
                    if !wait {
                        return Ok(false);
                    }
                    match &mut self.stream {
                        Transport::Plain(s) => s.readable().await?,
                        #[cfg(feature = "tls")]
                        Transport::Tls(s) => {
                            let buf = self.dec.buffer_mut();
                            let from = buf.len();
                            if s.read_buf(buf).await? == 0 {
                                return Err(closed());
                            }
                            self.unchunk(from)?;
                        }
                        #[cfg(feature = "http")]
                        Transport::Http(_) => unreachable!("packets are not for HTTP"),
                    }
                }
            }
        }
    }
}

/// Abandons the query of a connection when dropped, if it has not ended.
struct Abandon<'c>(&'c mut Conn);

impl Drop for Abandon<'_> {
    fn drop(&mut self) {
        self.0.abandon();
    }
}

/// The server frames its blocks with `network_compression_method` (LZ4 by
/// default): with ZSTD it is set to `zstd`, unless `settings` (the
/// connection's and the query's) already set it.
fn ask_for_method(settings: &mut Vec<(String, String)>, c: Compression) {
    #[cfg(feature = "zstd")]
    if matches!(c, Compression::Zstd { .. })
        && !settings
            .iter()
            .any(|(k, _)| k == "network_compression_method")
    {
        settings.push(("network_compression_method".into(), "zstd".into()));
    }
    #[cfg(not(feature = "zstd"))]
    let _ = (settings, c);
}

/// The Data decoder for reads where no Data packet is expected.
pub(crate) fn no_data(
    _: &mut Reader<'_>,
    _: &mut Option<Partial>,
) -> Result<std::convert::Infallible, DecodeError> {
    Err(DecodeError::Protocol("unexpected Data packet".into()))
}

pub(crate) fn unexpected(p: &ServerPacket, during: &str) -> Error {
    Error::Protocol(format!("unexpected {p:?} packet during {during}"))
}

/// A query being built; run it with [`select`](Query::select),
/// [`select_any`](Query::select_any), [`fetch`](Query::fetch),
/// [`exec`](Query::exec), [`insert`](Query::insert) or
/// [`insert_rows`](Query::insert_rows).
pub struct Query<'c> {
    pub(super) conn: &'c mut Conn,
    pub(super) sql: String,
    pub(super) settings: Vec<(String, String)>,
    pub(super) params: Vec<(String, String)>,
    pub(super) query_id: Option<String>,
    pub(super) timeout: Option<Duration>,
    pub(super) progress: Option<ProgressFn<'c>>,
}

impl<'c> Query<'c> {
    /// Sets a setting for this query, after the connection's own.
    pub fn setting(mut self, k: &str, v: impl ToString) -> Self {
        self.settings.push((k.to_string(), v.to_string()));
        self
    }

    /// Binds `{name:Type}` to `value`, given as text (what an HTTP
    /// `param_<name>` would carry).
    ///
    /// The server reads the text of a `String` as a field of a TSV file, where a
    /// backslash starts an escape: `\b` in it is one character, and a tab or a
    /// newline is an error. For text that can have them, escape it first:
    ///
    /// ```
    /// # let text = "C:\\new\tfile";
    /// let value = text.replace('\\', "\\\\").replace('\t', "\\t").replace('\n', "\\n");
    /// # assert_eq!(value, "C:\\\\new\\tfile");
    /// ```
    ///
    /// In an `Array`, a `Tuple` or a `Map` strings are SQL literals instead, such
    /// as `['a\\b']`.
    pub fn param(mut self, name: &str, value: impl ToString) -> Self {
        self.params.push((name.to_string(), value.to_string()));
        self
    }

    /// Sets the query id; the default is a random UUID.
    pub fn query_id(mut self, id: &str) -> Self {
        self.query_id = Some(id.to_string());
        self
    }

    /// Limits the whole query, from sending it to the end of its result, to
    /// `d`, in place of [`Config::query_timeout`]. See [`Error::Timeout`].
    pub fn timeout(mut self, d: Duration) -> Self {
        self.timeout = Some(d);
        self
    }

    /// Calls `f` for each progress report of this query, whichever way it is
    /// run. The values are per report, not running totals. Over HTTP it is
    /// called once, at the end, with what the server knew when its answer
    /// started.
    pub fn on_progress(mut self, f: impl FnMut(&Progress) + Send + 'c) -> Self {
        self.progress = Some(Box::new(f));
        self
    }

    /// Runs the statement to its end, discarding any result blocks. An INSERT
    /// given without its data (`INSERT INTO t VALUES`) inserts zero rows.
    pub async fn exec(self) -> Result<()> {
        let insert = is_insert(&self.sql);
        #[cfg(feature = "http")]
        let inserts = super::http::inserts(&self.sql);
        let (conn, mut progress) = self.send().await?;
        let guard = Abandon(conn);
        let conn = &mut *guard.0;
        #[cfg(feature = "http")]
        conn.http_exec(inserts);
        // Over HTTP the server does not wait for data.
        let (mut table_columns, mut data_ended) = (false, conn.is_http());
        loop {
            let o = conn.block_opts();
            let p = conn.read_packet(|r, p| discard(r, o, p)).await?;
            match p {
                Incoming::Data(_) if !data_ended && (insert || table_columns) => {
                    // The insert header: the server waits for data. Send none.
                    data_ended = true;
                    conn.put_data(None);
                    conn.flush().await?;
                }
                Incoming::Data(_) => {}
                Incoming::Packet(ServerPacket::TableColumns) => table_columns = true,
                Incoming::Packet(p) => {
                    if conn.end_of_query(p, "a statement", &mut progress)? {
                        return Ok(());
                    }
                }
            }
        }
    }

    /// Runs the query; result blocks are decoded into `cols`. An INSERT is
    /// [`Error::Usage`]: run it with [`insert`](Query::insert) or
    /// [`Conn::exec`].
    pub async fn select<C: ColumnSet>(self, cols: C) -> Result<Select<'c, C>> {
        self.check_not_insert()?;
        let (conn, progress) = self.send().await?;
        Select::typed(conn, cols, progress).await
    }

    /// Runs the query; result columns are built from the result's header.
    /// An INSERT is [`Error::Usage`], as for [`select`](Query::select).
    pub async fn select_any(self) -> Result<Select<'c, Vec<AnyColumn>>> {
        self.check_not_insert()?;
        let (conn, progress) = self.send().await?;
        Select::any(conn, progress).await
    }

    /// Starts an INSERT and waits for the server's insert header. ` FORMAT
    /// Native` is appended unless the statement ends with `VALUES` or
    /// `FORMAT <name>`.
    pub async fn insert(mut self) -> Result<Insert<'c>> {
        #[cfg(feature = "http")]
        if self.conn.is_http() {
            return Box::pin(self.insert_http()).await;
        }
        self.sql = insert_sql(&self.sql);
        let (conn, progress) = self.send().await?;
        Insert::open(conn, progress).await
    }

    /// The server would wait for an INSERT's data while a select waits for rows.
    fn check_not_insert(&self) -> Result<()> {
        if is_insert(&self.sql) {
            return Err(Error::Usage(
                "an INSERT returns no rows; use insert() or exec()".into(),
            ));
        }
        Ok(())
    }

    /// Settles the connection, then writes the Query packet and the empty
    /// Data block that ends its input. The query is pending until it ends.
    async fn send(self) -> Result<(&'c mut Conn, Option<ProgressFn<'c>>)> {
        let conn = self.conn;
        conn.settle().await?;
        let query_id = match self.query_id {
            Some(id) => id,
            None => uuid_crate::Uuid::new_v4().to_string(),
        };
        let mut settings = conn.settings.clone();
        settings.extend(self.settings);
        // The query of an HTTP request is sent as its answer is read.
        #[cfg(feature = "http")]
        if conn.is_http() {
            conn.set_deadline(self.timeout);
            let q = super::http::HttpQuery {
                sql: &self.sql,
                settings: &settings,
                params: &self.params,
                query_id: Some(&query_id),
            };
            Box::pin(conn.http_start(&q)).await?;
            return Ok((conn, self.progress));
        }
        ask_for_method(&mut settings, conn.compression);
        conn.wbuf.clear();
        encode_query(
            &mut conn.wbuf,
            conn.revision,
            &QueryPacket {
                query_id: &query_id,
                sql: &self.sql,
                settings: &settings,
                params: &self.params,
                compression: conn.compression != Compression::None,
            },
        )?;
        conn.put_data(None);
        conn.state = ConnState::Pending;
        conn.set_deadline(self.timeout);
        conn.flush().await?;
        Ok((conn, self.progress))
    }
}

/// Skips leading whitespace and `--`, `#` and `/* */` comments.
fn skip_lead(mut s: &str) -> &str {
    loop {
        let t = s.trim_start();
        s = if let Some(rest) = t.strip_prefix("--").or_else(|| t.strip_prefix('#')) {
            rest.split_once('\n').map_or("", |(_, r)| r)
        } else if let Some(rest) = t.strip_prefix("/*") {
            rest.split_once("*/").map_or("", |(_, r)| r)
        } else {
            return t;
        };
    }
}

fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// The statement starts with INSERT: a Data block in its reply is the insert header.
fn is_insert(sql: &str) -> bool {
    let s = skip_lead(sql);
    s.get(..6).is_some_and(|w| w.eq_ignore_ascii_case("insert")) && !s[6..].starts_with(is_word)
}

/// The INSERT sent by `insert()`: unchanged if it ends with `VALUES` or
/// `FORMAT <name>` (ignoring trailing whitespace and `;`), else with
/// `\nFORMAT Native` appended (`INSERT INTO t (a, b)` alone is a syntax error).
fn insert_sql(sql: &str) -> String {
    let body = sql.trim_end_matches(|c: char| c.is_whitespace() || c == ';');
    if ends_with_values(body) || ends_with_format(body) {
        sql.to_string()
    } else {
        format!("{body}\nFORMAT Native")
    }
}

/// Splits off the trailing word (`[A-Za-z0-9_]+`).
fn last_word(s: &str) -> (&str, &str) {
    let i = s.trim_end_matches(is_word).len();
    s.split_at(i)
}

/// A trailing `VALUES` keyword, not the end of a dotted name such as `db.values`.
fn ends_with_values(body: &str) -> bool {
    let (head, word) = last_word(body);
    word.eq_ignore_ascii_case("values") && !head.trim_end().ends_with('.')
}

/// A trailing `FORMAT <name>`.
fn ends_with_format(body: &str) -> bool {
    let (head, name) = last_word(body);
    if name.is_empty() || head.len() == head.trim_end().len() {
        return false;
    }
    let (_, kw) = last_word(head.trim_end());
    kw.eq_ignore_ascii_case("format")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::insert::tests::{hello_and_block, reading_server, refusal, u64_header};
    use crate::codec::column::Num;

    /// An exception whose last part comes right before the end of the
    /// connection is read, although a decode was tried on its first part.
    #[tokio::test]
    async fn exception_in_parts_before_the_end() {
        let header = [AnyColumn::U64(Num::new())].to_vec();
        let hello = hello_and_block(&u64_header(1), &header, Compression::None);
        let reason = refusal();
        let (first, rest) = reason.split_at(reason.len() - 3);
        let (first, rest) = (first.to_vec(), rest.to_vec());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (seen, wait) = tokio::sync::oneshot::channel::<()>();
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            sock.write_all(&hello).await.unwrap();
            sock.write_all(&first).await.unwrap();
            wait.await.unwrap();
            sock.write_all(&rest).await.unwrap();
        });
        let url = format!("clickhouse://default@127.0.0.1:{port}/default");
        let mut conn = Conn::connect(&Config::from_url(&url).unwrap())
            .await
            .unwrap();
        drop(conn.query("INSERT INTO t").insert().await.unwrap());
        // Takes the first part, and tries to decode it.
        let first = timeout(Duration::from_millis(50), conn.sent_exception()).await;
        assert!(first.is_err());
        seen.send(()).unwrap();
        server.await.unwrap(); // the rest and the end are there
        let e = conn.sent_exception().await.expect("an exception");
        assert_eq!(e.code, 469);
    }

    /// The wait for the reason of a failed write ends with the query's time.
    #[tokio::test]
    async fn sent_exception_keeps_the_deadline() {
        let header = [AnyColumn::U64(Num::new())].to_vec();
        let hello = hello_and_block(&u64_header(1), &header, Compression::None);
        let (port, _server) = reading_server(hello).await;
        let url = format!("clickhouse://default@127.0.0.1:{port}/default");
        let mut conn = Conn::connect(&Config::from_url(&url).unwrap())
            .await
            .unwrap();
        let after = Duration::from_millis(50);
        let q = conn.query("INSERT INTO t").timeout(after);
        drop(q.insert().await.unwrap());
        let start = Instant::now();
        assert!(conn.sent_exception().await.is_none());
        assert!(start.elapsed() < EXPLAIN_TIME, "{:?}", start.elapsed());
    }

    #[cfg(feature = "tls")]
    #[test]
    fn tls_config_is_checked_before_connecting() {
        let tls = |server_name: Option<&str>, roots: TlsRoots| TlsConfig {
            server_name: server_name.map(Into::into),
            roots,
        };
        let err = |t: TlsConfig, host: &str| match tls_connector(&t, host) {
            Err(m) => m,
            Ok(_) => panic!("accepted"),
        };
        assert!(
            err(tls(None, TlsRoots::Pem(b"no PEM here".to_vec())), "h").contains("no certificate")
        );
        let junk = b"-----BEGIN CERTIFICATE-----\nAAAA\n-----END CERTIFICATE-----\n";
        assert!(err(tls(None, TlsRoots::Pem(junk.to_vec())), "h").contains("TLS roots"));
        assert!(err(tls(Some("not a name!"), TlsRoots::WebPki), "h").contains("server name"));
        assert!(err(tls(None, TlsRoots::WebPki), "a b").contains("server name"));
        // `None` checks the host, which may be an IP address.
        for host in ["db.internal", "127.0.0.1", "::1"] {
            let (_, name) = tls_connector(&tls(None, TlsRoots::WebPki), host).unwrap();
            assert_eq!(name.to_str(), host);
        }
    }

    #[cfg(feature = "zstd")]
    #[test]
    fn zstd_asks_for_zstd_unless_the_method_is_set() {
        let kv = |k: &str, v: &str| (k.to_string(), v.to_string());
        let zstd = Compression::Zstd { level: 1 };
        let mut s = vec![kv("max_threads", "2")];
        ask_for_method(&mut s, zstd);
        assert_eq!(
            s,
            [
                kv("max_threads", "2"),
                kv("network_compression_method", "zstd")
            ]
        );
        // Set by the connection or the query (both are in `settings` by now).
        let mut s = vec![kv("network_compression_method", "lz4")];
        ask_for_method(&mut s, zstd);
        assert_eq!(s, [kv("network_compression_method", "lz4")]);
        let mut s = Vec::new();
        ask_for_method(&mut s, Compression::None);
        assert!(s.is_empty());
    }

    #[test]
    fn insert_detection() {
        assert!(is_insert("insert into t"));
        assert!(is_insert("  -- c\n/* x */ # y\nINSERT INTO t VALUES"));
        assert!(!is_insert("INSERTS"));
        assert!(!is_insert("SELECT 1"));
        assert!(!is_insert("ins"));
    }

    #[test]
    fn insert_sql_appends_format_native() {
        assert_eq!(insert_sql("INSERT INTO t"), "INSERT INTO t\nFORMAT Native");
        assert_eq!(
            insert_sql("INSERT INTO t (a, b) ;\n"),
            "INSERT INTO t (a, b)\nFORMAT Native"
        );
        assert_eq!(insert_sql("INSERT INTO t VALUES"), "INSERT INTO t VALUES");
        assert_eq!(insert_sql("insert into t values;"), "insert into t values;");
        assert_eq!(
            insert_sql("INSERT INTO t FORMAT Native"),
            "INSERT INTO t FORMAT Native"
        );
        assert_eq!(
            insert_sql("INSERT INTO db.values"),
            "INSERT INTO db.values\nFORMAT Native"
        );
        assert_eq!(
            insert_sql("INSERT INTO myvalues"),
            "INSERT INTO myvalues\nFORMAT Native"
        );
        assert_eq!(
            insert_sql("INSERT INTO format"),
            "INSERT INTO format\nFORMAT Native"
        );
    }
}
