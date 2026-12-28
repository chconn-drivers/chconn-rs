//! HTTP in place of the native protocol, for a [`Conn`] whose address says so.
//!
//! The query is the body of a request and the blocks of its result are that of
//! the answer, laid out as over TCP. An insert is two requests: one asks for
//! the columns, and the body of the other is the blocks. [`Http`] holds one
//! HTTP/1.1 connection, which the calls on the `Conn` drive themselves: there
//! is no task, and dropping it closes the socket at once.

mod io;
mod sql;
#[cfg(test)]
mod tests;
mod text;

use std::borrow::Cow;
use std::future::{Future, poll_fn};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, ready};
use std::time::Duration;

use bytes::{Bytes, BytesMut};
use hyper::body::Body as _;
use hyper::client::conn::http1::{Builder, Connection, SendRequest};
use hyper::header::{AUTHORIZATION, HOST, HeaderMap, HeaderValue, TRANSFER_ENCODING, USER_AGENT};
use hyper::{Request, Response, StatusCode};
use tokio::time::{Instant, timeout, timeout_at};

use self::io::{Io, Link, ReqBody};
pub(super) use self::sql::inserts;
use self::text::Marker;
use super::config::Config;
use super::conn::{Conn, ConnState, Connector, Incoming, Query, Transport};
use super::insert::Insert;
use super::select::Select;
use crate::codec::block::{BlockOpts, ColumnHeader, Partial};
use crate::codec::column::AnyColumn;
use crate::codec::compress::{Compression, take_frame};
use crate::codec::reader::Reader;
use crate::codec::stream::{StreamDecoder, grow};
use crate::codec::types::parse_sent;
use crate::error::{DecodeError, Error, Result, ServerException};
use crate::protocol::{CLIENT_NAME, Progress, ServerPacket};

/// The last revision that every server lays its blocks out the same for: an
/// answer does not tell the version of its server, and the next request can
/// reach another one.
const REVISION: u64 = 54491;

/// The data of an insert is read as that of a file, whatever the revision.
pub(super) const INSERT_BLOCKS: BlockOpts = BlockOpts {
    revision: 0,
    with_info: false,
};

/// Shorter than the time a server keeps an idle connection, 10 s or more, so
/// that a query is not sent on one that it is closing.
const MAX_IDLE: Duration = Duration::from_secs(5);
/// The most that is read of the text of an error.
const MAX_ERROR: usize = 1 << 20;
/// How much is kept of the end of an answer whose server marks no errors.
const TAIL: usize = 32 << 10;
/// How much is kept of an answer that is not from ClickHouse.
const MAX_FOREIGN: usize = 1024;
/// How long the end of a result that can't be read is waited for.
const EXPLAIN_TIME: Duration = Duration::from_secs(1);
/// The longest address that `hyper` takes.
const MAX_ADDRESS: usize = u16::MAX as usize - 1;

type Reply = Pin<Box<dyn Future<Output = hyper::Result<Response<hyper::body::Incoming>>> + Send>>;

fn closed() -> Error {
    Error::Io(std::io::Error::new(
        std::io::ErrorKind::UnexpectedEof,
        "the server closed the connection",
    ))
}

/// The I/O error in `e`, or `e` as one.
fn io_error(e: hyper::Error) -> Error {
    let mut source = std::error::Error::source(&e);
    while let Some(s) = source {
        if let Some(io) = s.downcast_ref::<std::io::Error>() {
            return Error::Io(std::io::Error::new(io.kind(), io.to_string()));
        }
        source = s.source();
    }
    if e.is_parse() {
        return Error::Protocol(format!("the answer is not HTTP: {e}"));
    }
    closed()
}

/// An open connection and the request that runs on it.
struct Live {
    wire: Wire,
    sender: SendRequest<ReqBody>,
    /// Until the head of the answer came.
    reply: Option<Reply>,
    body: Option<hyper::body::Incoming>,
}

struct Wire {
    conn: Connection<Io, ReqBody>,
    closed: bool,
}

impl Wire {
    fn poll(&mut self, cx: &mut Context<'_>) {
        if !self.closed && Pin::new(&mut self.conn).poll(cx).is_ready() {
            self.closed = true;
        }
    }

    /// Polls `f`, whose work the connection does: `None` when it is closed.
    fn drive<T>(
        &mut self,
        cx: &mut Context<'_>,
        mut f: impl FnMut(&mut Context<'_>) -> Poll<T>,
    ) -> Poll<Option<T>> {
        if let Poll::Ready(v) = f(cx) {
            return Poll::Ready(Some(v));
        }
        self.poll(cx);
        match f(cx) {
            Poll::Ready(v) => Poll::Ready(Some(v)),
            Poll::Pending if self.closed => Poll::Ready(None),
            Poll::Pending => Poll::Pending,
        }
    }
}

/// The answer to the running request, from its head on.
#[derive(Default)]
struct Answer {
    /// Its body is the blocks of a result; else it is only read to its end.
    blocks: bool,
    /// It is to an insert, and the start of its body, which should have none.
    insert: bool,
    text: Vec<u8>,
    /// The format of a result that is not `Native`.
    format: Option<String>,
    /// Whether such a result is fine, as nobody reads it.
    any_format: bool,
    /// The frames of a compressed body that are not whole yet.
    frames: Option<BytesMut>,
    /// Finds an error in the body. Servers before 25.11 mark none.
    marker: Option<Box<Marker>>,
    /// The end of what was read, when it can be the start of the marker.
    held: Vec<u8>,
    /// The error after the marker, as far as it was read.
    error: Option<BytesMut>,
    /// Without a marker: the end of the body.
    tail: Vec<u8>,
    /// It has no header of ClickHouse: its status and its start.
    foreign: Option<(u16, Vec<u8>)>,
    /// It came before the end of the data of an insert.
    early: bool,
    progress: Option<Progress>,
    /// The body was read to its end, or can't be read further.
    over: bool,
    /// The body was read to the end that HTTP gives it.
    whole: bool,
}

/// The HTTP side of a [`Conn`].
pub(crate) struct Http {
    #[cfg(feature = "tls")]
    connector: Connector,
    host: String,
    port: u16,
    connect_timeout: Duration,
    /// The path of every request, up to its arguments.
    path: String,
    database: String,
    headers: HeaderMap,
    compression: Compression,
    link: Arc<Mutex<Link>>,
    /// In a `Mutex` only for `Conn` to stay `Sync`; it is never locked.
    live: Option<Mutex<Live>>,
    idle_since: Instant,
    /// A request was sent and its answer not read to its end.
    running: bool,
    answer: Answer,
    /// The address of an insert whose request starts with its first block.
    insert: Option<String>,
}

/// Whether a header can have `s`: it loses the spaces around it, and has no
/// control characters.
fn fits_header(s: &str) -> bool {
    s.trim() == s && !s.chars().any(|c| c.is_ascii_control())
}

fn base64(data: &[u8]) -> String {
    const CHARS: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for c in data.chunks(3) {
        let n = c.iter().fold(0, |n, &b| n << 8 | usize::from(b)) << (8 * (3 - c.len()));
        for i in 0..4 {
            let char = CHARS[n >> (18 - 6 * i) & 63];
            out.push(if i <= c.len() { char.into() } else { '=' });
        }
    }
    out
}

/// The headers of every request. Errors are [`Error::Config`] messages.
fn headers(cfg: &Config) -> Result<HeaderMap, String> {
    let mut headers = HeaderMap::new();
    let set = |name, value: String, secret| {
        let mut v = HeaderValue::from_maybe_shared(Bytes::from(value))
            .map_err(|_| format!("the {name} can't be sent over HTTP"))?;
        v.set_sensitive(secret);
        Ok::<_, String>(v)
    };
    let host = if cfg.host.contains(':') {
        format!("[{}]:{}", cfg.host, cfg.port)
    } else {
        format!("{}:{}", cfg.host, cfg.port)
    };
    headers.insert(HOST, set("host", host, false)?);
    headers.insert(USER_AGENT, HeaderValue::from_static(CLIENT_NAME));
    if fits_header(&cfg.user) && fits_header(&cfg.password) {
        headers.insert("x-clickhouse-user", set("user", cfg.user.clone(), false)?);
        if !cfg.password.is_empty() {
            let key = set("password", cfg.password.clone(), true)?;
            headers.insert("x-clickhouse-key", key);
        }
    } else {
        if cfg.user.contains(':') {
            return Err(
                "a user with `:` needs a password without control characters or \
                        spaces around it over HTTP"
                    .into(),
            );
        }
        let both = base64(format!("{}:{}", cfg.user, cfg.password).as_bytes());
        headers.insert(
            AUTHORIZATION,
            set("password", format!("Basic {both}"), true)?,
        );
    }
    Ok(headers)
}

/// `http_path` as requests have it, with its `?`. A `/` at its end is kept, and
/// none is added: a proxy can tell the two apart.
fn base_path(http_path: &str) -> String {
    let mut u = url::Url::parse("http://h").expect("a URL");
    u.set_path(http_path);
    format!("/{}?", u.path().trim_start_matches('/'))
}

/// Refuses the names that a server does not read as settings in an address.
fn check_settings(settings: &[(String, String)]) -> Result<(), String> {
    const NOT_SETTINGS: [&str; 16] = [
        "",
        "user",
        "password",
        "query",
        "database",
        "query_id",
        "compress",
        "decompress",
        "default_format",
        "client_protocol_version",
        "quota_key",
        "session_id",
        "session_timeout",
        "session_check",
        "role",
        "close_session",
    ];
    let bad = settings
        .iter()
        .find(|(n, _)| NOT_SETTINGS.contains(&&**n) || n.starts_with("param_"));
    match bad {
        Some((name, _)) => Err(format!("`{name}` is not a setting")),
        None => Ok(()),
    }
}

/// Checks what of `cfg` only HTTP can refuse. Errors are [`Error::Config`]
/// messages.
pub(super) fn check(cfg: &Config) -> Result<(), String> {
    headers(cfg)?;
    check_settings(&cfg.settings)
}

/// A query to send. For an insert, `sql` goes into the address and the data
/// into the body.
pub(super) struct HttpQuery<'a> {
    pub sql: &'a str,
    pub settings: &'a [(String, String)],
    pub params: &'a [(String, String)],
    pub query_id: Option<&'a str>,
}

impl Http {
    fn new(cfg: &Config, connector: &Connector) -> Result<Http> {
        #[cfg(not(feature = "tls"))]
        let _ = connector;
        Ok(Http {
            #[cfg(feature = "tls")]
            connector: connector.clone(),
            host: cfg.host.clone(),
            port: cfg.port,
            connect_timeout: cfg.connect_timeout,
            path: base_path(&cfg.http_path),
            database: cfg.database.clone(),
            headers: headers(cfg).map_err(Error::Config)?,
            compression: cfg.compression,
            link: Arc::default(),
            live: None,
            idle_since: Instant::now(),
            running: false,
            answer: Answer::default(),
            insert: None,
        })
    }

    /// Whether to ask for compressed results. Servers send LZ4 whatever the
    /// method: that is only the one of inserts.
    fn compressed(&self) -> bool {
        self.compression != Compression::None && cfg!(feature = "lz4")
    }

    /// The path of the request for `q`.
    fn address(&self, q: &HttpQuery<'_>, insert: bool) -> Result<String> {
        check_settings(q.settings).map_err(Error::Usage)?;
        let revision = REVISION.to_string();
        let mut args: Vec<(Cow<'_, str>, &str)> = vec![
            ("default_format".into(), "Native"),
            ("client_protocol_version".into(), &revision),
        ];
        // The last of a name counts, as over TCP.
        for (i, (name, value)) in q.settings.iter().enumerate() {
            if !q.settings[i + 1..].iter().any(|(n, _)| n == name) {
                args.push((name.into(), value));
            }
        }
        if !self.database.is_empty() {
            args.push(("database".into(), &self.database));
        }
        if let Some(id) = q.query_id {
            args.push(("query_id".into(), id));
        }
        for (name, value) in q.params {
            args.push((format!("param_{name}").into(), value));
        }
        if self.compressed() {
            args.push(("compress".into(), "1"));
        }
        if insert {
            if self.compression != Compression::None {
                args.push(("decompress".into(), "1"));
            }
            args.push(("query".into(), q.sql));
        }
        let mut path =
            url::form_urlencoded::Serializer::for_suffix(self.path.clone(), self.path.len());
        for (name, value) in args {
            path.append_pair(&name, value);
        }
        let path = path.finish();
        if path.len() > MAX_ADDRESS {
            return Err(Error::Limit {
                what: "bytes of settings, parameters and an insert's query in an HTTP address",
                value: path.len() as u64,
                max: MAX_ADDRESS as u64,
            });
        }
        Ok(path)
    }

    async fn open(&self) -> Result<Live> {
        let tcp = tokio::net::TcpStream::connect((self.host.as_str(), self.port)).await?;
        tcp.set_nodelay(true)?;
        #[cfg(feature = "tls")]
        let socket: Box<dyn io::Socket> = match &self.connector.tls {
            Some((c, name)) => Box::new(c.connect(name.clone(), tcp).await?),
            None => Box::new(tcp),
        };
        #[cfg(not(feature = "tls"))]
        let socket: Box<dyn io::Socket> = Box::new(tcp);
        let io = Io::new(socket, self.link.clone());
        let (sender, conn) = Builder::new().handshake(io).await.map_err(io_error)?;
        Ok(Live {
            wire: Wire {
                conn,
                closed: false,
            },
            sender,
            reply: None,
            body: None,
        })
    }

    fn live(&mut self) -> Result<&mut Live> {
        let live = self.live.as_mut().ok_or_else(closed)?;
        Ok(live.get_mut().unwrap_or_else(|e| e.into_inner()))
    }

    /// Sends a request, on a new connection unless the last one is still open.
    async fn start(&mut self, path: String, query: Option<&str>) -> Result<()> {
        if self.idle_since.elapsed() > MAX_IDLE {
            self.live = None;
        }
        if let Ok(live) = self.live() {
            let ready = poll_fn(|cx| {
                live.wire.poll(cx);
                live.wire.drive(cx, |cx| live.sender.poll_ready(cx))
            })
            .await;
            if live.wire.closed || !matches!(ready, Some(Ok(()))) {
                self.live = None;
            }
        }
        if self.live.is_none() {
            let live = timeout(self.connect_timeout, self.open()).await;
            let live = live.map_err(|_| Error::Timeout {
                what: "connect",
                after: self.connect_timeout,
            })??;
            self.live = Some(Mutex::new(live));
        }
        *io::lock(&self.link) = Link::default();
        let body = match query {
            Some(sql) => ReqBody::Query(self.link.clone(), Some(sql.as_bytes().to_vec())),
            None => ReqBody::Insert(self.link.clone()),
        };
        let mut req = Request::post(path)
            .body(body)
            .map_err(|e| Error::Usage(format!("the query can't be sent over HTTP: {e}")))?;
        *req.headers_mut() = self.headers.clone();
        self.answer = Answer {
            blocks: query.is_some(),
            insert: query.is_none(),
            ..Answer::default()
        };
        self.running = true;
        let live = self.live()?;
        live.reply = Some(Box::pin(live.sender.send_request(req)));
        Ok(())
    }

    /// Ends the running request, if any, by closing the connection: the
    /// server gets no end of the data of an insert.
    fn close(&mut self) {
        self.insert = None;
        if self.running {
            self.running = false;
            self.live = None;
        }
        // A large query is not kept.
        io::lock(&self.link).sent = None;
    }

    /// The request ended: the connection is kept if both sides are done.
    pub(super) fn ended(&mut self) {
        if self.answer.whole && io::lock(&self.link).sent_all {
            self.running = false;
            self.idle_since = Instant::now();
        }
        self.close();
    }

    /// Sends `data` as the next of an insert, and gives the buffer back.
    async fn write(&mut self, data: &mut Vec<u8>) -> Result<()> {
        if let Some(path) = self.insert.take() {
            self.start(path, None).await?;
        }
        let link = self.link.clone();
        io::lock(&link).next = Some(std::mem::take(data));
        let live = self.live()?;
        let sent = poll_fn(|cx| {
            let reply = &mut live.reply;
            live.wire.drive(cx, |cx| {
                if let Some(Poll::Ready(r)) = reply.as_mut().map(|r| r.as_mut().poll(cx)) {
                    return Poll::Ready(Some(r));
                }
                let l = io::lock(&link);
                // After a failed write the answer, or the end, is still read.
                if l.sent.is_some() && l.write_error.is_none() {
                    return Poll::Ready(None);
                }
                Poll::Pending
            })
        })
        .await;
        match sent {
            Some(None) => {
                *data = io::lock(&link).sent.take().unwrap_or_default();
                Ok(())
            }
            Some(Some(reply)) => {
                live.reply = None;
                Err(match self.begin(reply, true).await? {
                    Some(e) => Error::Server(e),
                    None => answered_early(),
                })
            }
            None => Err(closed()),
        }
    }

    /// Ends the data of an insert; an answer that is there already is not one
    /// to all of it.
    async fn end_data(&mut self) -> Result<()> {
        let live = self.live()?;
        let reply = &mut live.reply;
        let early = poll_fn(|cx| {
            let early = live.wire.drive(cx, |cx| match reply {
                Some(r) => r.as_mut().poll(cx),
                None => Poll::Pending,
            });
            Poll::Ready(early)
        })
        .await;
        match early {
            Poll::Ready(Some(r)) => {
                // An error is kept for the read of the answer.
                live.reply = Some(Box::pin(std::future::ready(r)));
                self.answer.early = true;
            }
            Poll::Ready(None) => return Err(closed()),
            Poll::Pending => io::lock(&self.link).last = true,
        }
        Ok(())
    }

    /// Waits for the head of the answer. `Some`: it is an error of the server.
    async fn head(&mut self) -> Result<Option<ServerException>> {
        let live = self.live()?;
        let Some(reply) = &mut live.reply else {
            return Ok(None);
        };
        let r = poll_fn(|cx| live.wire.drive(cx, |cx| reply.as_mut().poll(cx))).await;
        live.reply = None;
        let early = self.answer.early;
        self.begin(r.ok_or_else(closed)?, early).await
    }

    /// Takes the head of the answer in `r`; see [`head`](Http::head).
    async fn begin(
        &mut self,
        r: hyper::Result<Response<hyper::body::Incoming>>,
        early: bool,
    ) -> Result<Option<ServerException>> {
        let (head, body) = r.map_err(io_error)?.into_parts();
        let sized = body.size_hint().exact().is_some();
        self.live()?.body = Some(body);
        let get = |name| head.headers.get(name).and_then(|v| v.to_str().ok());
        let a = &mut self.answer;
        a.early = early;
        if head.status != StatusCode::OK {
            let text = self.error_text().await;
            return match self.find_error(&text) {
                Some(e) => Ok(Some(e)),
                None => Err(foreign(head.status.as_u16(), &text)),
            };
        }
        // As `hyper` reads it: a last encoding other than chunked ends with the
        // connection, whatever the length says.
        let coding = head.headers.get_all(TRANSFER_ENCODING).iter().next_back();
        let chunked = coding.is_some_and(|t| {
            let last = t.as_bytes().rsplit(|&b| b == b',').next();
            last.is_some_and(|l| l.trim_ascii().eq_ignore_ascii_case(b"chunked"))
        });
        if !sized && !chunked {
            return Err(Error::Protocol(
                "the answer has no length and is not chunked, so it can't be told whether it is whole"
                    .into(),
            ));
        }
        if let Some(f) = get("x-clickhouse-format").filter(|f| !f.eq_ignore_ascii_case("Native")) {
            a.format = Some(f.to_string());
            a.blocks &= !a.any_format;
        }
        a.progress = get("x-clickhouse-summary").map(text::progress);
        if let Some(tag) = get("x-clickhouse-exception-tag").filter(|t| !t.is_empty()) {
            a.marker = Some(Box::new(Marker::new(tag)));
        } else if !(head.headers.keys()).any(|n| n.as_str().starts_with("x-clickhouse-")) {
            a.foreign = Some((head.status.as_u16(), Vec::new()));
        }
        if self.compressed() {
            self.answer.frames = Some(BytesMut::new());
        }
        Ok(None)
    }

    /// The body of an answer that is an error, as far as it comes.
    async fn error_text(&mut self) -> Vec<u8> {
        let mut text = Vec::new();
        while text.len() < MAX_ERROR {
            match poll_fn(|cx| self.poll_body(cx)).await {
                Ok(Some(b)) => text.extend_from_slice(&b),
                Ok(None) => {
                    self.answer.whole = true;
                    break;
                }
                Err(_) => break,
            }
        }
        text
    }

    /// The error in the body of an answer that is one. An error that comes
    /// while the query runs is after what there was of the result, and
    /// compressed with it.
    fn find_error(&self, body: &[u8]) -> Option<ServerException> {
        if let Some(e) = text::server_error(body) {
            return Some(e);
        }
        if !self.compressed() {
            return text::appended(body)?.ok();
        }
        let (mut frames, mut text) = (BytesMut::from(body), BytesMut::new());
        while text.len() < 8 * MAX_ERROR && take_frame(&mut frames, &mut text).ok()? {}
        text::server_error(&text).or_else(|| text::last_error(&text))
    }

    /// The next bytes of the body as they came; `None` at its end.
    fn poll_body(&mut self, cx: &mut Context<'_>) -> Poll<Result<Option<Bytes>>> {
        let live = self.live()?;
        let Some(body) = &mut live.body else {
            return Poll::Ready(Err(closed()));
        };
        loop {
            let frame = live
                .wire
                .drive(cx, |cx| Pin::new(&mut *body).poll_frame(cx));
            return Poll::Ready(match ready!(frame) {
                None => Err(closed()),
                Some(None) => Ok(None),
                Some(Some(Err(e))) => Err(io_error(e)),
                Some(Some(Ok(f))) => match f.into_data() {
                    Ok(b) => Ok(Some(b)),
                    Err(_) => continue, // trailers
                },
            });
        }
    }

    /// Adds the next bytes of the body to `out`, without the frames of
    /// compression and an error. `false` at the end, and after an error.
    fn poll_read(&mut self, cx: &mut Context<'_>, out: &mut BytesMut) -> Poll<Result<bool>> {
        if self.answer.over {
            return Poll::Ready(Ok(false));
        }
        loop {
            let r = match ready!(self.poll_body(cx)) {
                Ok(Some(b)) => self.answer.take(&b, out),
                Ok(None) => {
                    self.answer.whole = true;
                    self.answer.finish(out)
                }
                Err(e) => Err(e),
            };
            match r {
                Ok(true) => return Poll::Ready(Ok(true)),
                Ok(false) if self.answer.over => return Poll::Ready(Ok(false)),
                Ok(false) => {}
                Err(e) => {
                    self.answer.over = true;
                    // The server drops the connection after an error in a
                    // result, so its text says more.
                    return Poll::Ready(match self.answer.error {
                        Some(_) => Ok(false),
                        None => Err(e),
                    });
                }
            }
        }
    }

    async fn read(&mut self, out: &mut BytesMut) -> Result<bool> {
        poll_fn(|cx| self.poll_read(cx, out)).await
    }

    /// Why the result could not be read: the error of the server if there is
    /// one, then `e`.
    async fn explain(&mut self, e: Error) -> Result<ServerException> {
        if self.answer.marker.is_none() {
            let rest = async {
                let (mut out, mut read) = (BytesMut::new(), 0);
                while read < MAX_ERROR && self.read(&mut out).await.unwrap_or(false) {
                    read += out.len();
                    out.clear();
                }
            };
            let _ = timeout(EXPLAIN_TIME, rest).await;
            if let Some(e) = text::appended(&self.answer.tail) {
                return e.map_err(ends_with_error);
            }
        }
        if let (Some((status, head)), false) =
            (&self.answer.foreign, matches!(e, Error::Schema { .. }))
        {
            return Err(foreign(*status, head));
        }
        Err(e)
    }
}

fn ends_with_error(text: String) -> Error {
    Error::Protocol(format!("the result ends with an error: {text}"))
}

fn answered_early() -> Error {
    Error::Protocol("the server answered before all of the request was sent".into())
}

/// An answer that is not from ClickHouse.
fn foreign(status: u16, body: &[u8]) -> Error {
    let text = body.trim_ascii();
    let mut body = String::from_utf8_lossy(&text[..text.len().min(MAX_FOREIGN)]).into_owned();
    if text.len() >= MAX_FOREIGN {
        body.push_str("...");
    }
    Error::Http { status, body }
}

impl Answer {
    /// Adds what is in `b`, the next bytes of the body, to `out`: whether
    /// there was any.
    fn take(&mut self, b: &[u8], out: &mut BytesMut) -> Result<bool> {
        if let Some((_, head)) = &mut self.foreign {
            let n = b.len().min(MAX_FOREIGN - head.len());
            head.extend_from_slice(&b[..n]);
        }
        if let Some(mut error) = self.error.take() {
            let r = self.unpack(b, &mut error);
            self.over = r.is_err() || error.len() > MAX_ERROR;
            self.error = Some(error);
            return Ok(false);
        }
        let from = out.len();
        out.extend_from_slice(&self.held);
        self.held.clear();
        let r = self.unpack(b, out);
        let new = &out[from..];
        if let Some(m) = &self.marker {
            if let Some(i) = m.find(new) {
                self.error = Some(BytesMut::from(&new[i + m.len()..]));
                out.truncate(from + i);
            } else {
                let n = m.starts_at_end(new);
                self.held.extend_from_slice(&new[new.len() - n..]);
                out.truncate(out.len() - n);
            }
        } else {
            let excess = (self.tail.len() + new.len()).saturating_sub(2 * TAIL);
            if excess > 0 {
                let keep = TAIL.saturating_sub(new.len()).min(self.tail.len());
                self.tail.drain(..self.tail.len() - keep);
            }
            self.tail
                .extend_from_slice(&new[new.len().saturating_sub(TAIL)..]);
        }
        let any = out.len() > from;
        r?;
        Ok(any)
    }

    /// Adds `b` to `out`, without the frames of compression.
    fn unpack(&mut self, b: &[u8], out: &mut BytesMut) -> Result<()> {
        if let Some(frames) = &mut self.frames {
            frames.extend_from_slice(b);
            while take_frame(frames, out)? {}
        } else {
            grow(out, b.len());
            out.extend_from_slice(b);
        }
        Ok(())
    }

    /// The body has ended: whether that adds to `out`.
    fn finish(&mut self, out: &mut BytesMut) -> Result<bool> {
        self.over = true;
        if self.error.is_some() {
            return Ok(false);
        }
        if self.frames.as_ref().is_some_and(|f| !f.is_empty()) {
            return Err(closed());
        }
        out.extend_from_slice(&self.held);
        Ok(!std::mem::take(&mut self.held).is_empty())
    }

    /// The error that the server marked in the body, once it is over.
    fn marked(&mut self) -> Option<Result<ServerException>> {
        let (error, marker) = (self.error.take()?, self.marker.as_ref()?);
        Some(text::marked(&error, &marker.tag).map_err(ends_with_error))
    }

    /// The end of a body that is not blocks: the error in it, if any.
    fn unread(&mut self) -> Result<Option<ServerException>> {
        if let Some(e) = text::appended(&self.tail) {
            return e.map(Some).map_err(ends_with_error);
        }
        match &self.foreign {
            Some((status, head)) => Err(foreign(*status, head)),
            _ if !self.text.is_empty() => Err(Error::Protocol(format!(
                "the server answered the insert with: {}",
                String::from_utf8_lossy(&self.text)
            ))),
            _ => Ok(None),
        }
    }
}

impl Conn {
    fn http(&mut self) -> &mut Http {
        match &mut self.stream {
            Transport::Http(h) => h,
            _ => unreachable!("not an HTTP connection"),
        }
    }

    /// Connects over HTTP: asks the server for what a hello says over TCP, so
    /// wrong credentials fail here.
    pub(super) async fn open_http(cfg: &Config, connector: &Connector) -> Result<Conn> {
        let http = Http::new(cfg, connector)?;
        let mut conn = Conn::new(cfg, Transport::Http(Box::new(http)));
        conn.revision = REVISION;
        conn.http_start(&HttpQuery {
            sql: "SELECT version(), serverTimezone(), displayName()",
            settings: &[],
            params: &[],
            query_id: None,
        })
        .await?;
        let mut sel = Select::any(&mut conn, None).await?;
        let mut got = None;
        while sel.next().await? {
            got = Some(strings(sel.columns(), 0)?);
        }
        drop(sel);
        let Some([version, timezone, display_name]) = got else {
            return Err(Error::Protocol(
                "the server did not tell its version".into(),
            ));
        };
        let mut v = version.split('.').map(|n| n.parse().unwrap_or(0));
        let mut v = || v.next().unwrap_or(0);
        conn.server.name = "ClickHouse".into();
        conn.server.version = (v(), v(), v());
        conn.server.revision = REVISION;
        conn.server.timezone = timezone;
        conn.server.display_name = display_name;
        Ok(conn)
    }

    /// Sends `q` within the query's deadline; it is pending until it ends.
    pub(super) async fn http_start(&mut self, q: &HttpQuery<'_>) -> Result<()> {
        if sql::needs_session(q.sql) {
            return Err(Error::Unsupported(
                "SET, USE and temporary tables need a session, which HTTP connections don't have"
                    .into(),
            ));
        }
        self.reset_read();
        let deadline = self.deadline;
        let h = self.http();
        let path = h.address(q, false)?;
        within(deadline, h.start(path, Some(q.sql))).await?;
        self.state = ConnState::Pending;
        Ok(())
    }

    /// Drops what an earlier result left unread.
    fn reset_read(&mut self) {
        if self.partial.take().is_some() || !self.dec.buffer_mut().is_empty() {
            self.dec = StreamDecoder::new();
        }
    }

    /// The result of the running query can have any format, as it is not read;
    /// that of an `insert` is none.
    pub(super) fn http_exec(&mut self, insert: bool) {
        if let Transport::Http(h) = &mut self.stream {
            h.answer.any_format = true;
            h.answer.insert = insert;
            h.answer.blocks = !insert;
        }
    }

    /// Closes the HTTP connection if a request runs on it.
    pub(super) fn http_close(&mut self) {
        if let Transport::Http(h) = &mut self.stream {
            h.close();
        }
    }

    /// [`flush`](Conn::flush) over HTTP: the write buffer is data of an insert.
    pub(super) async fn http_flush(&mut self) -> Result<()> {
        let state = std::mem::replace(&mut self.state, ConnState::Poisoned);
        let deadline = self.deadline;
        let mut data = std::mem::take(&mut self.wbuf);
        let r = within(deadline, self.http().write(&mut data)).await;
        self.wbuf = data;
        self.wbuf.clear();
        r?;
        self.state = state;
        Ok(())
    }

    /// Ends the data of an insert that sent `any`: whether an answer comes.
    pub(super) async fn http_end_data(&mut self, any: bool) -> Result<bool> {
        if any {
            let r = self.http().end_data().await;
            if r.is_err() {
                self.state = ConnState::Poisoned;
            }
            return r.map(|_| true);
        }
        self.http().insert = None;
        self.state = ConnState::Idle;
        match self.deadline {
            Some((at, after)) if at <= Instant::now() => Err(Error::Timeout {
                what: "query",
                after,
            }),
            _ => Ok(false),
        }
    }

    /// Reads what comes next of the running query, as the packet that it
    /// would be over TCP.
    pub(super) async fn read_http<T>(
        &mut self,
        data: &mut impl FnMut(&mut Reader<'_>, &mut Option<Partial>) -> Result<T, DecodeError>,
    ) -> Result<Incoming<T>> {
        let Transport::Http(h) = &mut self.stream else {
            unreachable!("not an HTTP connection");
        };
        let exception = |e| Ok(Incoming::Packet(ServerPacket::Exception(e)));
        if let Some(e) = h.head().await? {
            return exception(e);
        }
        let e = loop {
            let any = !self.dec.buffer_mut().is_empty();
            if !h.answer.blocks {
                if h.answer.insert {
                    let new = self.dec.buffer_mut();
                    let n = new.len().min(MAX_FOREIGN - h.answer.text.len());
                    h.answer.text.extend_from_slice(&new[..n]);
                }
                self.dec.buffer_mut().clear();
            } else if let (true, Some(f)) = (any, &h.answer.format) {
                break Error::Usage(format!(
                    "the result is {f}, not Native: over HTTP a query that returns rows \
                     can't have a FORMAT"
                ));
            } else if self.dec.should_retry() {
                let partial = &mut self.partial;
                match self.dec.try_decode(|r| data(r, partial)) {
                    Ok(Some(v)) => return Ok(Incoming::Data(v)),
                    Ok(None) => {}
                    Err(e) => break e,
                }
                // The finished columns leave the buffer, as over TCP.
                if let Some(n) = partial.as_mut().map(Partial::commit) {
                    self.dec.commit(n);
                }
            }
            let buf = self.dec.buffer_mut();
            let now = poll_fn(|cx| Poll::Ready(h.poll_read(cx, buf))).await;
            let more = match now {
                Poll::Ready(r) => r,
                Poll::Pending => {
                    self.dec.mark_idle();
                    if h.answer.blocks && self.dec.should_retry() {
                        continue;
                    }
                    h.read(self.dec.buffer_mut()).await
                }
            };
            match more {
                Ok(true) => continue,
                Ok(false) => {}
                Err(e) => break e,
            }
            self.dec.mark_idle();
            if h.answer.blocks && self.dec.should_retry() {
                continue;
            }
            if let Some(e) = h.answer.marked() {
                return exception(e?);
            }
            if !h.answer.blocks {
                if let Some(e) = h.answer.unread()? {
                    return exception(e);
                }
            } else if self.partial.is_some() || !self.dec.buffer_mut().is_empty() {
                break closed();
            } else if let Some((status, head)) = &h.answer.foreign
                && head.is_empty()
            {
                // Not a result without rows.
                return Err(foreign(*status, head));
            }
            if h.answer.early || !io::lock(&h.link).sent_all {
                return Err(answered_early());
            }
            return Ok(Incoming::Packet(match h.answer.progress.take() {
                Some(p) => ServerPacket::Progress(p),
                None => ServerPacket::EndOfStream,
            }));
        };
        exception(h.explain(e).await?)
    }
}

/// `f`, within the deadline of the query.
async fn within<T>(
    deadline: Option<(Instant, Duration)>,
    f: impl Future<Output = Result<T>>,
) -> Result<T> {
    let Some((at, after)) = deadline else {
        return f.await;
    };
    timeout_at(at, f).await.unwrap_or(Err(Error::Timeout {
        what: "query",
        after,
    }))
}

/// Row `i` of the first `N` columns, which are strings.
fn strings<const N: usize>(cols: &[AnyColumn], i: usize) -> Result<[String; N]> {
    let mut out = [const { String::new() }; N];
    for (n, s) in out.iter_mut().enumerate() {
        let Some(AnyColumn::Str(c)) = cols.get(n) else {
            return Err(Error::Protocol("the server sent other columns".into()));
        };
        *s = String::from_utf8_lossy(c.get(i)).into_owned();
    }
    Ok(out)
}

impl<'c> Query<'c> {
    /// [`insert`](Query::insert) over HTTP: asks for the columns of the
    /// table. The request with the data starts with the first block.
    pub(super) async fn insert_http(self) -> Result<Insert<'c>> {
        let insert = sql::parse_insert(&self.sql)?;
        let conn = self.conn;
        conn.settle().await?;
        conn.set_deadline(self.timeout);
        let mut settings = conn.settings.clone();
        settings.extend(self.settings);
        let id = self
            .query_id
            .unwrap_or_else(|| uuid_crate::Uuid::new_v4().to_string());
        let path = conn.http().address(
            &HttpQuery {
                sql: &insert.sql,
                settings: &settings,
                params: &self.params,
                query_id: Some(&id),
            },
            true,
        )?;
        // The limits of results are not for the columns of the table. Without
        // them those of the profile of the user would count, so they are 0.
        for (name, value) in &mut settings {
            if matches!(
                &**name,
                "max_result_rows" | "max_result_bytes" | "limit" | "offset"
            ) {
                *value = "0".into();
            }
        }
        for name in [
            "describe_compact_output",
            "print_pretty_type_names",
            "describe_include_subcolumns",
        ] {
            settings.push((name.into(), "0".into()));
        }
        conn.http_start(&HttpQuery {
            sql: &format!("DESCRIBE TABLE {}", insert.table),
            settings: &settings,
            params: &self.params,
            query_id: None,
        })
        .await?;
        let mut all = Vec::new();
        let mut sel = Select::any(&mut *conn, None).await?;
        while sel.next().await? {
            let cols = sel.columns();
            for i in 0..crate::codec::column::Column::len(&cols[0]) {
                all.push(strings::<3>(cols, i)?);
            }
        }
        drop(sel);
        let header = |[name, type_name, _]: &[String; 3]| {
            Ok(ColumnHeader {
                name: name.clone(),
                type_name: type_name.clone(),
                ty: parse_sent(type_name)?,
            })
        };
        let schema = match &insert.columns {
            None => all
                .iter()
                .filter(|[_, _, kind]| matches!(&**kind, "" | "DEFAULT"))
                .map(header)
                .collect::<Result<Vec<_>>>()?,
            Some(names) => names
                .iter()
                .map(|name| {
                    let Some(c) = all.iter().find(|c| c[0] == *name) else {
                        return Err(Error::Schema {
                            column: name.clone(),
                            expected: format!("a column of {}", insert.table),
                            got: "no such column".into(),
                        });
                    };
                    header(c)
                })
                .collect::<Result<_>>()?,
        };
        conn.http().insert = Some(path);
        conn.state = ConnState::Pending;
        Ok(Insert::new(conn, schema, self.progress))
    }
}
