//! Tests against a small server that answers what each test needs.

use std::collections::VecDeque;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;

use super::REVISION;
use crate::client::insert::tests::u64_header;
use crate::codec::block::{BlockOpts, ColumnHeader, decode_block_any, encode_block};
use crate::codec::column::{AnyColumn, Num, Str};
use crate::codec::compress::put_frames;
use crate::codec::reader::Reader;
use crate::codec::types::ChType;
use crate::{Compression, Config, Conn, Error, Pool, PoolOptions};

const RESULT: BlockOpts = BlockOpts {
    revision: REVISION,
    with_info: true,
};
const TAG: &str = "abcdefghijklmnop";
const MESSAGE: &str =
    "Code: 395. DB::Exception: Value: 'ü'. (SOME_NAME) (version 26.8.47.5 (official build))\n";

/// The headers of a server that marks its errors, and of one that does not.
const MARKS: &str = "X-ClickHouse-Exception-Tag: abcdefghijklmnop\r\nX-ClickHouse-Query-Id: x\r\n";
const MARKS_NOT: &str = "X-ClickHouse-Query-Id: x\r\nX-ClickHouse-Format: Native\r\n";

/// The end of a result with [`MESSAGE`], where the server marks it.
fn marked() -> String {
    let n = MESSAGE.len();
    format!("\r\n__exception__\r\n{TAG}\r\n{MESSAGE}{n} {TAG}\r\n__exception__\r\n")
}

/// What the server tells a test.
struct Requests {
    rx: mpsc::UnboundedReceiver<Got>,
    /// The connections on which it sent its last answer, and closed them if
    /// it does.
    ended: mpsc::UnboundedReceiver<usize>,
    /// The connections that the client closed while the server hung.
    closed: mpsc::UnboundedReceiver<usize>,
}

impl Requests {
    async fn recv(&mut self) -> Option<Got> {
        self.rx.recv().await
    }
}

/// What the server does once it has a request.
#[derive(Clone)]
enum Do {
    /// Sends this, and takes the next request.
    Answer(Vec<u8>),
    /// Sends this and closes the connection.
    Last(Vec<u8>),
    /// Sends this and then waits for the client to close the connection.
    Hang(Vec<u8>),
    /// Reads this much of the body only, then sends this and neither reads
    /// nor closes.
    Early(usize, Vec<u8>),
    /// The same, but sends it later.
    Late(usize, Vec<u8>),
}

/// A request as the server got it.
#[derive(Debug)]
struct Got {
    /// Which connection it came on.
    conn: usize,
    head: String,
    body: Vec<u8>,
    /// The body came with its end.
    whole: bool,
}

fn response(status: &str, headers: &str, body: &[u8]) -> Vec<u8> {
    let n = body.len();
    let mut r = format!("HTTP/1.1 {status}\r\nContent-Length: {n}\r\n{headers}\r\n").into_bytes();
    r.extend_from_slice(body);
    r
}

fn ok(headers: &str, body: &[u8]) -> Vec<u8> {
    response("200 OK", headers, body)
}

/// A chunked answer; without `end` it is cut.
fn chunked(headers: &str, body: &[u8], end: bool) -> Vec<u8> {
    let mut r =
        format!("HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n{headers}\r\n").into_bytes();
    for c in body.chunks(1000) {
        r.extend(format!("{:x}\r\n", c.len()).bytes());
        r.extend_from_slice(c);
        r.extend(b"\r\n");
    }
    if end {
        r.extend(b"0\r\n\r\n");
    }
    r
}

/// Reads a request; `limit` ends the read of its body early.
async fn read_request(sock: &mut TcpStream, limit: usize) -> Option<(String, Vec<u8>, bool)> {
    let mut head = Vec::new();
    while !head.ends_with(b"\r\n\r\n") {
        head.push(sock.read_u8().await.ok()?);
    }
    let head = String::from_utf8(head).unwrap();
    let mut body = Vec::new();
    if let Some((_, n)) = head.split_once("content-length: ") {
        let n: usize = n.split("\r\n").next().unwrap().parse().unwrap();
        // Only the read of a large query ends early.
        let len = if n > 1 << 20 { n.min(limit) } else { n };
        body.resize(len, 0);
        sock.read_exact(&mut body).await.ok()?;
        return Some((head, body, len == n));
    }
    assert!(head.contains("transfer-encoding: chunked"), "{head}");
    while body.len() < limit {
        let mut line = Vec::new();
        while !line.ends_with(b"\r\n") {
            match sock.read_u8().await {
                Ok(b) => line.push(b),
                Err(_) => return Some((head, body, false)),
            }
        }
        let line = std::str::from_utf8(&line).unwrap().trim();
        let n = usize::from_str_radix(line, 16).unwrap();
        let mut chunk = vec![0; n.min(limit) + 2];
        if sock.read_exact(&mut chunk).await.is_err() {
            return Some((head, body, false));
        }
        if n == 0 {
            return Some((head, body, true));
        }
        body.extend_from_slice(&chunk[..n.min(limit)]);
    }
    Some((head, body, false))
}

/// Starts a server: it knows the query of a connect and that of the columns
/// of an insert (one `UInt64`), and does `todo` for the other requests in
/// turn. The requests it got come out of the channel, without those of a
/// connect.
async fn server(todo: Vec<Do>) -> (Config, Requests) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let (tx, rx) = mpsc::unbounded_channel();
    let (ended_tx, ended) = mpsc::unbounded_channel();
    let (closed_tx, closed) = mpsc::unbounded_channel();
    let todo = std::sync::Arc::new(std::sync::Mutex::new(VecDeque::from(todo)));
    tokio::spawn(async move {
        for conn in 0..usize::MAX {
            let (mut sock, _) = listener.accept().await.unwrap();
            let (todo, tx, ended) = (todo.clone(), tx.clone(), ended_tx.clone());
            let closed = closed_tx.clone();
            tokio::spawn(async move {
                loop {
                    let next = todo.lock().unwrap().front().cloned();
                    let limit = match next {
                        Some(Do::Early(n, _) | Do::Late(n, _)) => n,
                        _ => usize::MAX,
                    };
                    let Some((head, body, whole)) = read_request(&mut sock, limit).await else {
                        return;
                    };
                    let frame = |b: Vec<u8>| match head.contains("&compress=1") {
                        true => frames(&b),
                        false => b,
                    };
                    if body.starts_with(b"SELECT version()") {
                        let row = strings(&[&["26.8.47.5"], &["UTC"], &["fake"]]);
                        sock.write_all(&ok(MARKS, &frame(row))).await.unwrap();
                        continue;
                    }
                    let describe = body.starts_with(b"DESCRIBE");
                    let _ = tx.send(Got {
                        conn,
                        head: head.clone(),
                        body,
                        whole,
                    });
                    if describe {
                        let row = strings(&[&["c0"], &["UInt64"], &[""]]);
                        sock.write_all(&ok(MARKS, &frame(row))).await.unwrap();
                        continue;
                    }
                    if !whole && limit == usize::MAX {
                        return;
                    }
                    let next = todo.lock().unwrap().pop_front();
                    match next.expect("a request too many") {
                        Do::Answer(b) => sock.write_all(&b).await.unwrap(),
                        Do::Last(b) => {
                            let _ = sock.write_all(&b).await;
                            drop(sock);
                            let _ = ended.send(conn);
                            return;
                        }
                        Do::Hang(b) => {
                            sock.write_all(&b).await.unwrap();
                            let _ = ended.send(conn);
                            let _ = sock.read_to_end(&mut Vec::new()).await;
                            let _ = closed.send(conn);
                            return;
                        }
                        Do::Early(_, b) => {
                            sock.write_all(&b).await.unwrap();
                            let _ = ended.send(conn);
                            std::future::pending::<()>().await;
                        }
                        Do::Late(_, b) => {
                            tokio::time::sleep(Duration::from_millis(200)).await;
                            sock.write_all(&b).await.unwrap();
                            std::future::pending::<()>().await;
                        }
                    }
                }
            });
        }
    });
    let url = format!("http://someone:secret@127.0.0.1:{port}");
    (
        Config::from_url(&url).unwrap(),
        Requests { rx, ended, closed },
    )
}

fn block(header: &[ColumnHeader], cols: Vec<AnyColumn>) -> Vec<u8> {
    let mut w = Vec::new();
    encode_block(&mut w, RESULT, header, &cols);
    w
}

/// A block of string columns.
fn strings(cols: &[&[&str]]) -> Vec<u8> {
    let header: Vec<_> = (0..cols.len())
        .map(|i| ColumnHeader {
            name: format!("s{i}"),
            type_name: "String".into(),
            ty: ChType::String,
        })
        .collect();
    let cols = cols
        .iter()
        .map(|c| {
            let mut s = Str::new();
            c.iter().for_each(|v| s.push_str(v));
            AnyColumn::Str(s)
        })
        .collect();
    block(&header, cols)
}

/// Two blocks of `rows` numbers each.
fn numbers(rows: u64) -> Vec<u8> {
    let mut n = Num::new();
    (0..rows).for_each(|i| n.push(i * 0x0101_0d0a));
    let b = block(&u64_header(1), vec![AnyColumn::U64(n)]);
    [b.clone(), b].concat()
}

/// `data` in frames, in some pieces, as a server sends them.
fn frames(data: &[u8]) -> Vec<u8> {
    let mut w = Vec::new();
    for piece in data.chunks(300) {
        put_frames(&mut w, piece, Compression::None, &mut Vec::new());
    }
    w
}

async fn count(conn: &mut Conn) -> Result<usize, Error> {
    let mut sel = conn.query("SELECT").select_any().await?;
    let mut rows = 0;
    while sel.next().await? {
        rows += crate::codec::column::Column::len(&sel.columns()[0]);
    }
    Ok(rows)
}

fn column(rows: u64) -> Num<u64> {
    let mut n = Num::new();
    (0..rows).for_each(|i| n.push(i));
    n
}

/// A result that ends early is never one without an error, wherever it ends;
/// and the error of the server is found wherever it comes.
#[tokio::test]
async fn cut_results() {
    let body = numbers(100);
    let compressions = [
        Compression::None,
        #[cfg(feature = "lz4")]
        Compression::Lz4,
    ];
    for compression in compressions {
        let pack = |b: &[u8]| match compression {
            Compression::None => b.to_vec(),
            #[allow(unreachable_patterns)]
            _ => frames(b),
        };
        for headers in [MARKS, MARKS_NOT] {
            let error = if headers == MARKS {
                marked()
            } else {
                MESSAGE.to_string()
            };
            let mut todo = vec![Do::Answer(chunked(headers, &pack(&body), true))];
            let positions: Vec<_> = (0..body.len())
                .filter(|&at| at < 60 || at % 7 == 0 || at > body.len() - 30)
                // Without a marker, a text as long as the missing data is data.
                .filter(|&at| at + error.len() != body.len())
                .collect();
            for &at in &positions {
                let with = pack(&[&body[..at], error.as_bytes()].concat());
                todo.push(Do::Last(chunked(headers, &pack(&body[..at]), false)));
                todo.push(Do::Answer(chunked(headers, &with, true)));
                todo.push(Do::Last(chunked(headers, &with, false)));
                todo.push(Do::Answer(ok(headers, &with)));
            }
            let (mut cfg, _got) = server(todo).await;
            cfg.compression = compression;
            let mut conn = Conn::connect(&cfg).await.unwrap();
            assert_eq!(count(&mut conn).await.unwrap(), 200);
            for at in positions {
                let what = format!("{compression:?} {headers} {at}");
                let e = count(&mut conn).await.expect_err(&what);
                assert!(matches!(e, Error::Io(_)), "{what}: {e:?}");
                assert!(conn.is_broken());
                conn = Conn::connect(&cfg).await.unwrap();
                for i in 0..3 {
                    let e = match i {
                        2 => conn.exec("").await.unwrap_err(),
                        _ => count(&mut conn).await.expect_err(&what),
                    };
                    let Error::Server(e) = e else {
                        panic!("{what}: {e:?}");
                    };
                    assert_eq!((e.code, &*e.message), (395, "Value: 'ü'"), "{what}");
                    assert!(!conn.is_broken());
                }
            }
        }
    }
}

/// The rows before an error in the result are returned first.
#[tokio::test]
async fn rows_before_an_error() {
    let body = [numbers(10), marked().into()].concat();
    let (cfg, _got) = server(vec![Do::Answer(ok(MARKS, &body))]).await;
    let mut conn = Conn::connect(&cfg).await.unwrap();
    let mut sel = conn.query("SELECT").select_any().await.unwrap();
    assert!(sel.next().await.unwrap());
    assert!(sel.next().await.unwrap());
    assert!(matches!(sel.next().await, Err(Error::Server(_))));
    assert!(!sel.next().await.unwrap());
}

/// The text of an error in the data is not one, nor is a marker with another tag.
#[tokio::test]
async fn errors_as_data() {
    let other = marked().replace(TAG, "otherotherothero");
    let body = strings(&[&[&other, "x", &other, MESSAGE.trim()]]);
    let todo = [MARKS, MARKS_NOT, ""]
        .iter()
        .flat_map(|h| [Do::Answer(ok(h, &body)), Do::Answer(ok(h, &body))])
        .collect();
    let (cfg, _got) = server(todo).await;
    let mut conn = Conn::connect(&cfg).await.unwrap();
    for _ in 0..3 {
        assert_eq!(count(&mut conn).await.unwrap(), 4);
        conn.exec("SELECT").await.unwrap();
    }
}

/// An error that is longer than what is kept of the data.
#[tokio::test]
async fn long_error_without_a_marker() {
    let text = format!(
        "Code: 1. DB::Exception: {} (NAME) (version 24.8)\n",
        "x".repeat(100_000)
    );
    let csv = "X-ClickHouse-Format: CSV\r\nX-ClickHouse-Query-Id: x\r\n";
    let (cfg, _got) = server(vec![Do::Answer(ok(csv, text.as_bytes()))]).await;
    let mut conn = Conn::connect(&cfg).await.unwrap();
    let e = conn.exec("SELECT 1 FORMAT CSV").await.unwrap_err();
    assert!(e.to_string().contains("ends with an error"), "{e:?}");
}

/// The caller's columns are wrong: that does not need the end of the result.
#[tokio::test]
async fn wrong_columns_of_a_long_result() {
    for headers in [MARKS, MARKS_NOT, ""] {
        let hang = Do::Hang(
            [
                format!("HTTP/1.1 200 OK\r\nContent-Length: 1000000\r\n{headers}\r\n").into_bytes(),
                numbers(5),
            ]
            .concat(),
        );
        let (cfg, _got) = server(vec![hang]).await;
        let mut conn = Conn::connect(&cfg).await.unwrap();
        let (mut a, mut b) = (Num::<u64>::new(), Num::<u64>::new());
        let select = conn.query("SELECT").select((&mut a, &mut b));
        let r = tokio::time::timeout(Duration::from_secs(5), select).await;
        let e = r.expect("it waits for the end").err();
        assert!(matches!(e, Some(Error::Schema { .. })), "{e:?}");
    }
}

fn assert_foreign(e: &Error, want: u16) {
    let Error::Http { status, body } = e else {
        panic!("{e:?}");
    };
    assert_eq!(*status, want);
    assert!(body.starts_with("<html>Bad") && body.len() < 2000, "{body}");
}

/// The page of a proxy is an error that says so, and does not break the
/// connection.
#[tokio::test]
async fn foreign_answers() {
    let page = format!("<html>{}", "Bad gateway ".repeat(10_000)).into_bytes();
    let bad = response("502 Bad Gateway", "", &page);
    let compressions = [
        Compression::None,
        #[cfg(feature = "lz4")]
        Compression::Lz4,
    ];
    for compression in compressions {
        let (mut cfg, _got) = server(vec![
            Do::Answer(bad.clone()),
            Do::Last(bad[..5000].to_vec()),
            Do::Answer(ok("", &page)),
            Do::Answer(ok("", &page)),
            Do::Answer(response(
                "307 Moved",
                "Location: http://127.0.0.1:1/\r\n",
                b"",
            )),
            Do::Answer(ok("X-ClickHouse-Timezone: UTC\r\n", b"")),
        ])
        .await;
        cfg.compression = compression;
        let mut conn = Conn::connect(&cfg).await.unwrap();
        assert_foreign(&conn.exec("SELECT 1").await.unwrap_err(), 502);
        assert_foreign(&count(&mut conn).await.unwrap_err(), 502);
        assert_foreign(&conn.exec("SELECT 1").await.unwrap_err(), 200);
        assert_foreign(&count(&mut conn).await.unwrap_err(), 200);
        // A redirect is not followed: the other host would get the password.
        let e = conn.exec("SELECT 1").await.unwrap_err();
        assert!(matches!(e, Error::Http { status: 307, .. }), "{e:?}");
        assert!(!conn.is_broken());
        conn.exec("SELECT 1").await.unwrap();
    }
}

/// An empty answer of a proxy is not an empty result, or an insert that is
/// stored. Any header of ClickHouse says that it is from a server.
#[tokio::test]
async fn empty_foreign_answers() {
    let compressions = [
        Compression::None,
        #[cfg(feature = "lz4")]
        Compression::Lz4,
    ];
    for compression in compressions {
        for ours in [false, true] {
            let headers = if ours {
                "X-ClickHouse-Server-Display-Name: x\r\n"
            } else {
                "Server: proxy\r\n"
            };
            let empty = Do::Answer(ok(headers, b""));
            let (mut cfg, _got) = server(vec![empty; 3]).await;
            cfg.compression = compression;
            let mut conn = Conn::connect(&cfg).await.unwrap();
            let exec = conn.exec("SELECT 1").await;
            let select = count(&mut conn).await.map(|n| assert_eq!(n, 0));
            assert!(!conn.is_broken());
            let mut ins = conn.query("INSERT INTO t").insert().await.unwrap();
            ins.write(&(&mut column(10),)).await.unwrap();
            let insert = ins.finish().await.map_err(|e| match e {
                Error::InsertOutcomeUnknown(e) => *e,
                e => panic!("{e:?}"),
            });
            for r in [exec, select, insert] {
                match r {
                    Ok(()) if ours => {}
                    Err(Error::Http { status: 200, .. }) if !ours => {}
                    r => panic!("{compression:?} {ours}: {r:?}"),
                }
            }
        }
    }
}

/// An answer that is not HTTP, and none at all.
#[tokio::test]
async fn not_http() {
    for answer in [&b"\x02\0\0\0garbage\r\n\r\n"[..], b""] {
        let (cfg, _got) = server(vec![Do::Last(answer.to_vec())]).await;
        let mut conn = Conn::connect(&cfg).await.unwrap();
        let e = conn.exec("SELECT 1").await.unwrap_err();
        assert!(matches!(e, Error::Io(_) | Error::Protocol(_)), "{e:?}");
        assert!(conn.is_broken());
    }
}

/// An error that comes with its status while the query runs is compressed,
/// after what there was of the result.
#[cfg(feature = "lz4")]
#[tokio::test]
async fn compressed_error_with_a_status() {
    let nested = "Code: 395. DB::Exception: Code: 60. DB::Exception: nested. (A) (version 1)";
    let (mut cfg, _got) = server(vec![
        Do::Answer(response("500 Error", MARKS, &frames(nested.as_bytes()))),
        Do::Answer(response(
            "500 Error",
            MARKS,
            &frames(&[&numbers(9), MESSAGE.as_bytes()].concat()),
        )),
        Do::Answer(response("404 Error", MARKS, MESSAGE.as_bytes())),
    ])
    .await;
    cfg.compression = Compression::Lz4;
    let mut conn = Conn::connect(&cfg).await.unwrap();
    for _ in 0..3 {
        let e = conn.exec("SELECT 1").await.unwrap_err();
        assert!(matches!(&e, Error::Server(e) if e.code == 395), "{e:?}");
    }
}

/// Without compression the error is after the result as it is.
#[tokio::test]
async fn error_after_blocks_with_a_status() {
    let body = [numbers(9), MESSAGE.into()].concat();
    let todo = [MARKS, MARKS_NOT].map(|h| Do::Answer(response("500 Error", h, &body)));
    let (cfg, _got) = server(todo.to_vec()).await;
    let mut conn = Conn::connect(&cfg).await.unwrap();
    for _ in 0..2 {
        let e = conn.exec("SELECT 1").await.unwrap_err();
        assert!(matches!(&e, Error::Server(e) if e.code == 395), "{e:?}");
        assert!(!conn.is_broken());
    }
}

/// A select can't read another format; a statement can.
#[tokio::test]
async fn other_formats() {
    let csv = ok(
        "X-ClickHouse-Format: CSV\r\nX-ClickHouse-Query-Id: x\r\n",
        b"1,2\n",
    );
    // A server names its own format for what returns nothing.
    let none = ok(
        "X-ClickHouse-Format: TabSeparated\r\nX-ClickHouse-Query-Id: x\r\n",
        b"",
    );
    let todo = [&csv, &csv, &none].map(|b| Do::Answer(b.clone())).to_vec();
    let (cfg, _got) = server(todo).await;
    let mut conn = Conn::connect(&cfg).await.unwrap();
    let e = count(&mut conn).await.unwrap_err();
    assert!(
        matches!(&e, Error::Usage(m) if m.contains("the result is CSV, not Native")),
        "{e:?}"
    );
    conn.exec("SELECT").await.unwrap();
    assert_eq!(count(&mut conn).await.unwrap(), 0);
}

/// The requests of a query and of an insert: their address, headers and body.
#[tokio::test]
async fn requests() {
    let yes = Do::Answer(ok(MARKS, b""));
    let (mut cfg, mut got) = server(vec![yes.clone(), yes.clone()]).await;
    cfg.database = "my db".into();
    cfg.settings.push(("a".into(), "1".into()));
    cfg.settings.push(("b".into(), "1&2".into()));
    let mut conn = Conn::connect(&cfg).await.unwrap();
    let info = conn.server();
    assert_eq!((info.version, &*info.timezone), ((26, 8, 47), "UTC"));
    assert_eq!(info.display_name, "fake");
    conn.query("SELECT {p:String}")
        .param("p", "ü \\n")
        .setting("a", 2)
        .query_id("id")
        .exec()
        .await
        .unwrap();
    let q = got.recv().await.unwrap();
    assert_eq!(q.body, b"SELECT {p:String}");
    let path = q.head.split(' ').nth(1).unwrap();
    assert_eq!(
        path,
        "/?default_format=Native&client_protocol_version=54491&b=1%262&a=2&database=my+db\
         &query_id=id&param_p=%C3%BC+%5Cn"
    );
    assert!(q.head.contains("x-clickhouse-user: someone\r\n"));
    assert!(q.head.contains("x-clickhouse-key: secret\r\n"));
    assert!(q.head.contains("host: 127.0.0.1:"));

    let mut ins = conn
        .query("INSERT INTO t (c0) VALUES")
        .insert()
        .await
        .unwrap();
    let mut n = column(3);
    ins.write(&(&mut n,)).await.unwrap();
    ins.write(&(&mut n,)).await.unwrap();
    ins.finish().await.unwrap();
    let q = got.recv().await.unwrap();
    assert_eq!(q.body, b"DESCRIBE TABLE t");
    let q = got.recv().await.unwrap();
    assert!(
        q.head
            .contains("&query=INSERT+INTO+t+%28c0%29%0AFORMAT+Native")
    );
    assert!(q.whole);
    let mut r = Reader::new(&q.body);
    for _ in 0..2 {
        let (mut cols, mut schema) = (Vec::new(), None);
        let rows = decode_block_any(&mut r, super::INSERT_BLOCKS, &mut cols, &mut schema);
        assert_eq!(rows.unwrap(), 3);
    }
    assert_eq!(r.remaining(), 0);
    // All on one connection.
    assert_eq!(q.conn, 0);
}

/// The limits of results are for the insert, not for the question for its columns.
#[tokio::test]
async fn insert_with_result_limits() {
    let (mut cfg, mut got) = server(vec![Do::Answer(ok(MARKS, b""))]).await;
    cfg.settings = vec![
        ("max_result_rows".into(), "1".into()),
        ("max_threads".into(), "2".into()),
    ];
    let mut conn = Conn::connect(&cfg).await.unwrap();
    let mut ins = conn
        .query("INSERT INTO t (c0) VALUES")
        .setting("max_result_bytes", "1")
        .setting("limit", "1")
        .setting("offset", "2")
        .insert()
        .await
        .unwrap();
    ins.write(&(&mut column(3),)).await.unwrap();
    ins.finish().await.unwrap();
    let limits = [
        "max_result_rows=1",
        "max_result_bytes=1",
        "limit=1",
        "offset=2",
    ];
    let q = got.recv().await.unwrap();
    assert_eq!(q.body, b"DESCRIBE TABLE t");
    assert!(q.head.contains("&max_threads=2"));
    // Not left out, as those of the profile of the user would count then.
    for s in limits {
        let (name, _) = s.split_once('=').unwrap();
        assert!(q.head.contains(&format!("&{name}=0")), "{}", q.head);
        assert!(!q.head.contains(s), "{}", q.head);
    }
    let q = got.recv().await.unwrap();
    assert!(limits.iter().all(|s| q.head.contains(s)), "{}", q.head);
}

/// A server behind a path: every request goes to it, also those of an insert.
#[tokio::test]
async fn http_path() {
    for (path, want) in [
        ("/clickhouse", "/clickhouse?"),
        ("/clickhouse/", "/clickhouse/?"),
        ("a/b", "/a/b?"),
        ("/a b%3F", "/a%20b%3F?"),
        ("/", "/?"),
    ] {
        let yes = Do::Answer(ok(MARKS, b""));
        let (cfg, mut got) = server(vec![yes.clone(), yes]).await;
        let url = format!("http://127.0.0.1:{}/db", cfg.port);
        let mut url = url::Url::parse(&url).unwrap();
        url.query_pairs_mut().append_pair("http_path", path);
        let cfg = Config::from_url(url.as_str()).unwrap();
        assert_eq!((&*cfg.http_path, &*cfg.database), (path, "db"));
        assert!(cfg.settings.is_empty());
        let mut conn = Conn::connect(&cfg).await.unwrap();
        conn.exec("SELECT 1").await.unwrap();
        let mut ins = conn.query("INSERT INTO t").insert().await.unwrap();
        ins.write(&(&mut column(3),)).await.unwrap();
        ins.finish().await.unwrap();
        for _ in 0..3 {
            let head = got.recv().await.unwrap().head;
            let want = format!("POST {want}default_format=");
            assert!(head.starts_with(&want), "{head}");
            assert!(head.contains("&database=db"), "{head}");
        }
    }
}

/// A password that a header can't have goes with Basic authentication.
#[tokio::test]
async fn passwords() {
    for (password, basic) in [
        (" pass ", "c29tZW9uZTogcGFzcyA="),
        ("pa\nss", "c29tZW9uZTpwYQpzcw=="),
        ("\x7f\x01", "c29tZW9uZTp/AQ=="),
    ] {
        let (mut cfg, mut got) = server(vec![Do::Answer(ok(MARKS, b""))]).await;
        cfg.password = password.into();
        let mut conn = Conn::connect(&cfg).await.unwrap();
        conn.exec("SELECT 1").await.unwrap();
        let head = got.recv().await.unwrap().head;
        let want = format!("authorization: Basic {basic}\r\n");
        assert!(head.contains(&want), "{head}");
        assert!(!head.contains("x-clickhouse-"), "{head}");
        cfg.user = "a:b".into();
        let e = Pool::new(cfg, PoolOptions::default()).err().unwrap();
        assert!(matches!(e, Error::Config(_)), "{e:?}");
    }
}

/// A connection is used again while the server keeps it, and a new one is
/// opened else.
#[tokio::test]
async fn connections() {
    let body = numbers(5);
    let yes = Do::Answer(ok(MARKS, &body));
    let (cfg, mut got) = server(vec![
        yes.clone(),
        Do::Answer(chunked(MARKS, &body, true)),
        Do::Last(ok(MARKS, &body)),
        Do::Last(ok(&format!("{MARKS}Connection: close\r\n"), &body)),
        Do::Hang(chunked(MARKS, &body, false)),
        yes.clone(),
        yes,
    ])
    .await;
    let mut conn = Conn::connect(&cfg).await.unwrap();
    let mut used = Vec::new();
    for i in 0..6 {
        if i == 4 {
            // Left before its end: its connection is closed at once.
            let mut sel = conn.query("SELECT").select_any().await.unwrap();
            assert!(sel.next().await.unwrap());
        } else {
            assert_eq!(count(&mut conn).await.unwrap(), 10, "{i}");
        }
        used.push(got.recv().await.unwrap().conn);
        if i == 2 || i == 3 {
            got.ended.recv().await.unwrap();
            // The runtime has to see that the connection was closed.
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
    assert_eq!(used, [0, 0, 0, 1, 2, 3]);
    // One that was idle for long can be closed by the server any time.
    conn.http().idle_since = tokio::time::Instant::now() - Duration::from_secs(6);
    count(&mut conn).await.unwrap();
    assert_eq!(got.recv().await.unwrap().conn, 4);
}

/// An insert that is dropped, or whose write is, has no end for the server.
#[tokio::test]
async fn unfinished_inserts_have_no_end() {
    let (cfg, mut got) = server(vec![Do::Answer(ok(MARKS, b""))]).await;
    for case in 0..4 {
        let mut conn = Conn::connect(&cfg).await.unwrap();
        let mut ins = conn.query("INSERT INTO t").insert().await.unwrap();
        got.recv().await.unwrap(); // the DESCRIBE
        let mut n = column(1000);
        ins.write(&(&mut n,)).await.unwrap();
        match case {
            0 => drop(ins),
            1 => {
                drop(ins);
                conn.settle().await.unwrap();
                assert!(!conn.is_broken());
            }
            2 => {
                // The insert still waits for a block when the connection goes.
                std::mem::forget(ins);
                drop(conn);
            }
            _ => {
                // More than the socket takes at once.
                let mut n = column(4 << 20);
                let cols = (&mut n,);
                {
                    let mut write = std::pin::pin!(ins.write(&cols));
                    let polled =
                        std::future::poll_fn(|cx| std::task::Poll::Ready(write.as_mut().poll(cx)));
                    assert!(polled.await.is_pending());
                }
                drop(ins);
                assert!(conn.is_broken());
            }
        }
        // The server knows before the connection is dropped.
        let q = got.recv().await.unwrap();
        assert!(!q.whole && !q.body.is_empty(), "{case}");
    }
}

/// An insert without rows sends nothing, and leaves the connection usable.
#[tokio::test]
async fn insert_without_rows() {
    let (cfg, mut got) = server(vec![Do::Answer(ok(MARKS, b""))]).await;
    let mut conn = Conn::connect(&cfg).await.unwrap();
    for finish in [true, false] {
        let mut ins = conn.query("INSERT INTO t").insert().await.unwrap();
        ins.write(&(&mut Num::<u64>::new(),)).await.unwrap();
        if finish {
            ins.finish().await.unwrap();
        }
        assert_eq!(got.recv().await.unwrap().conn, 0);
    }
    conn.exec("SELECT 1").await.unwrap();
    let q = got.recv().await.unwrap();
    assert_eq!((q.conn, &*q.body), (0, &b"SELECT 1"[..]));
    // It is not a success after its time.
    let q = conn
        .query("INSERT INTO t")
        .timeout(Duration::from_millis(50));
    let ins = q.insert().await.unwrap();
    tokio::time::sleep(Duration::from_millis(60)).await;
    let e = ins.finish().await.unwrap_err();
    assert!(matches!(e, Error::Timeout { what: "query", .. }), "{e:?}");
}

/// An answer that comes before the end of the data is not one to all of it.
#[tokio::test]
async fn insert_answered_early() {
    let error = response("500 Error", MARKS, MESSAGE.as_bytes());
    for (answer, finish) in [
        (ok(MARKS, b""), false),
        (ok(MARKS, b""), true),
        (error.clone(), false),
        (error.clone(), true),
        // An answer that ends with an error.
        (ok(MARKS, marked().as_bytes()), true),
    ] {
        let is_error = String::from_utf8_lossy(&answer).contains("395");
        let (cfg, mut got) = server(vec![Do::Early(10, answer)]).await;
        let mut conn = Conn::connect(&cfg).await.unwrap();
        let mut ins = conn.query("INSERT INTO t").insert().await.unwrap();
        ins.write(&(&mut column(10),)).await.unwrap();
        got.ended.recv().await.unwrap();
        let e = if finish {
            ins.finish().await.unwrap_err()
        } else {
            // More than the sockets take when nobody reads.
            let mut n = column(4 << 20);
            let e = ins.write(&(&mut n,)).await.unwrap_err();
            assert!(matches!(ins.finish().await, Err(Error::Broken)));
            e
        };
        match e {
            Error::Server(e) if is_error => assert_eq!(e.code, 395),
            Error::Protocol(_) if !is_error && !finish => {}
            Error::InsertOutcomeUnknown(e) if !is_error && finish => {
                assert!(matches!(*e, Error::Protocol(_)), "{e:?}");
            }
            e => panic!("{is_error} {finish}: {e:?}"),
        }
    }
}

/// A success is not one if the end of the data did not leave.
#[tokio::test]
async fn insert_not_sent_to_its_end() {
    for headers in [MARKS, MARKS_NOT] {
        let (cfg, _got) = server(vec![Do::Late(10, ok(headers, b""))]).await;
        let mut conn = Conn::connect(&cfg).await.unwrap();
        let link = conn.http().link.clone();
        let mut ins = conn.query("INSERT INTO t").insert().await.unwrap();
        ins.write(&(&mut column(10),)).await.unwrap();
        let e = std::io::ErrorKind::BrokenPipe.into();
        super::io::lock(&link).write_error = Some(e);
        let e = ins.finish().await.unwrap_err();
        let Error::InsertOutcomeUnknown(e) = e else {
            panic!("{e:?}");
        };
        assert!(matches!(*e, Error::Protocol(_)), "{e:?}");
    }
}

/// An insert has no result, so any text is an error, if not one we know.
#[tokio::test]
async fn insert_answered_with_text() {
    let text = "std::exception. Code: 1001, type: std::length_error, e.what() = x (version 24.8)";
    let compressions = [
        Compression::None,
        #[cfg(feature = "lz4")]
        Compression::Lz4,
    ];
    for compression in compressions {
        for headers in [MARKS, MARKS_NOT] {
            let body = match compression {
                Compression::None => text.into(),
                #[allow(unreachable_patterns)]
                _ => frames(text.as_bytes()),
            };
            let (mut cfg, _got) = server(vec![Do::Answer(ok(headers, &body))]).await;
            cfg.compression = compression;
            let mut conn = Conn::connect(&cfg).await.unwrap();
            let mut ins = conn.query("INSERT INTO t").insert().await.unwrap();
            ins.write(&(&mut column(10),)).await.unwrap();
            let e = ins.finish().await.unwrap_err();
            assert!(matches!(e, Error::InsertOutcomeUnknown(_)), "{e:?}");
            assert!(e.to_string().contains("std::length_error"), "{e}");
        }
    }
}

/// A body that ends with the connection can be cut anywhere, and look whole.
#[tokio::test]
async fn answers_without_a_length() {
    let headers = [
        "",
        // Not a length: the encoding goes before it.
        "Content-Length: 1000\r\nTransfer-Encoding: identity\r\n",
        "Transfer-Encoding: chunked\r\nTransfer-Encoding: identity\r\n",
    ];
    for (headers, insert) in headers.iter().flat_map(|h| [(h, false), (h, true)]) {
        let mut answer = format!("HTTP/1.1 200 OK\r\n{MARKS}{headers}\r\n").into_bytes();
        if !insert {
            answer.extend(numbers(5));
        }
        let (cfg, _got) = server(vec![Do::Last(answer)]).await;
        let mut conn = Conn::connect(&cfg).await.unwrap();
        let e = if insert {
            let mut ins = conn.query("INSERT INTO t").insert().await.unwrap();
            ins.write(&(&mut column(10),)).await.unwrap();
            ins.finish().await.unwrap_err()
        } else {
            count(&mut conn).await.unwrap_err()
        };
        assert!(e.to_string().contains("length"), "{e:?}");
        assert!(
            matches!(e, Error::InsertOutcomeUnknown(_)) == insert,
            "{e:?}"
        );
    }
}

/// A dropped `exec` closes its connection then, not at the next call.
#[tokio::test]
async fn dropped_exec_closes_at_once() {
    for pooled in [false, true] {
        let next = Do::Answer(ok(MARKS, b""));
        let (cfg, mut got) = server(vec![Do::Hang(Vec::new()), next]).await;
        let pool = Pool::new(cfg, PoolOptions::default()).unwrap();
        let mut conn = pool.get().await.unwrap();
        let exec = conn.exec("SELECT 1");
        let r = tokio::time::timeout(Duration::from_millis(100), exec).await;
        assert!(r.is_err());
        let mut held = Some(conn);
        if pooled {
            held = None;
        }
        let closed = tokio::time::timeout(Duration::from_secs(5), got.closed.recv());
        closed.await.expect("the connection is still open").unwrap();
        // The next call opens another.
        let mut conn = match held {
            Some(conn) => conn,
            None => pool.get().await.unwrap(),
        };
        conn.exec("SELECT 1").await.unwrap();
    }
}

/// The rest of a large query that was answered before it was read is not
/// waited for by the next one.
#[tokio::test]
async fn large_query_answered_early() {
    let error = response("500 Error", MARKS, MESSAGE.as_bytes());
    let next = Do::Answer(ok(MARKS, b""));
    let (cfg, _got) = server(vec![Do::Early(10, error), next]).await;
    let mut conn = Conn::connect(&cfg).await.unwrap();
    let sql = format!("SELECT '{}'", "x".repeat(64 << 20));
    let e = conn.exec(&sql).await.unwrap_err();
    assert!(matches!(&e, Error::Server(e) if e.code == 395), "{e:?}");
    let next = tokio::time::timeout(Duration::from_secs(5), conn.exec("SELECT 1"));
    next.await.expect("it waits for the first query").unwrap();
}

/// An INSERT with its data in the query: a success that comes before the
/// server has read all of it is none, nor is one with a text.
#[tokio::test]
async fn exec_of_an_insert() {
    let (cfg, _got) = server(vec![Do::Early(10, ok(MARKS, b""))]).await;
    let mut conn = Conn::connect(&cfg).await.unwrap();
    let sql = format!("INSERT INTO t VALUES ('{}')", "x".repeat(64 << 20));
    let e = conn.exec(&sql).await.unwrap_err();
    assert!(matches!(&e, Error::Protocol(_)), "{e:?}");

    let text = b"std::exception. Code: 1001, type: std::length_error";
    // The result of a query that is not Native can end with such an error too.
    let body = format!("1\n{} (version 24.8.1.1)", String::from_utf8_lossy(text));
    // From a server that does not mark its errors.
    let headers = "X-ClickHouse-Format: CSV\r\n";
    let (cfg, _got) = server(vec![Do::Answer(ok(headers, body.as_bytes()))]).await;
    let mut conn = Conn::connect(&cfg).await.unwrap();
    let e = conn.exec("SELECT 1 FORMAT CSV").await.unwrap_err();
    assert!(e.to_string().contains("std::length_error"), "{e:?}");

    for format in ["", "X-ClickHouse-Format: TabSeparated\r\n"] {
        let headers = format!("{MARKS}{format}");
        for sql in [
            "INSERT INTO t VALUES (1)",
            "WITH (SELECT 1) AS x INSERT INTO t SELECT x",
        ] {
            let (cfg, _got) = server(vec![Do::Answer(ok(&headers, text))]).await;
            let mut conn = Conn::connect(&cfg).await.unwrap();
            let e = conn.exec(sql).await.unwrap_err();
            assert!(e.to_string().contains("std::length_error"), "{e:?}");
        }
    }
}

/// The page of a proxy, or no answer, is not an insert that succeeded.
#[tokio::test]
async fn insert_outcomes() {
    for (answer, http) in [
        (Do::Answer(ok("", b"<html>Bad login")), true),
        (Do::Answer(response("504 X", "", b"<html>Bad")), true),
        (Do::Last(b"".to_vec()), false),
        (Do::Last(chunked(MARKS, b"", false)), false),
    ] {
        let (cfg, _got) = server(vec![answer]).await;
        let mut conn = Conn::connect(&cfg).await.unwrap();
        let mut ins = conn.query("INSERT INTO t").insert().await.unwrap();
        ins.write(&(&mut column(10),)).await.unwrap();
        let e = ins.finish().await.unwrap_err();
        let Error::InsertOutcomeUnknown(e) = e else {
            panic!("{e:?}");
        };
        assert_eq!(matches!(*e, Error::Http { .. }), http, "{e:?}");
        assert_eq!(matches!(*e, Error::Io(_)), !http, "{e:?}");
    }
}

/// The time of a query ends a write to a server that does not read, and a
/// wait for its answer.
#[tokio::test]
async fn timeouts() {
    let (cfg, _got) = server(vec![Do::Early(10, Vec::new()), Do::Hang(Vec::new())]).await;
    let mut conn = Conn::connect(&cfg).await.unwrap();
    let q = conn
        .query("INSERT INTO t")
        .timeout(Duration::from_millis(100));
    let mut ins = q.insert().await.unwrap();
    let e = ins.write(&(&mut column(4 << 20),)).await.unwrap_err();
    assert!(matches!(e, Error::Timeout { what: "query", .. }), "{e:?}");
    drop(ins);
    assert!(conn.is_broken());

    let mut conn = Conn::connect(&cfg).await.unwrap();
    let q = conn.query("SELECT 1").timeout(Duration::from_millis(100));
    let e = q.exec().await.unwrap_err();
    assert!(matches!(e, Error::Timeout { what: "query", .. }), "{e:?}");
    assert!(!conn.is_broken());
}

/// What HTTP can't do is an error before anything is sent.
#[tokio::test]
async fn refused_before_sending() {
    let (mut cfg, mut got) = server(Vec::new()).await;
    let mut conn = Conn::connect(&cfg).await.unwrap();
    for sql in ["SET a = 1", "CREATE TEMPORARY TABLE t (a UInt8)"] {
        let e = conn.exec(sql).await.unwrap_err();
        assert!(matches!(e, Error::Unsupported(_)), "{e:?}");
    }
    for name in ["query", "param_x", "password", ""] {
        let e = conn.query("SELECT 1").setting(name, 1).exec().await;
        assert!(matches!(e, Err(Error::Usage(_))), "{e:?}");
    }
    let long = "x".repeat(70_000);
    let e = conn.query("SELECT 1").param("p", long).exec().await;
    assert!(matches!(e, Err(Error::Limit { .. })), "{e:?}");
    let e = conn.query("INSERT INTO t SELECT 1").insert().await.err();
    assert!(matches!(e, Some(Error::Usage(_))), "{e:?}");
    assert!(!conn.is_broken());
    assert!(got.rx.try_recv().is_err());

    cfg.settings.push(("user".into(), "x".into()));
    let e = Conn::connect(&cfg).await.err();
    assert!(matches!(e, Some(Error::Config(_))), "{e:?}");
}

/// Errors have neither the password nor the parameters.
#[tokio::test]
async fn errors_have_no_secrets() {
    let (cfg, _got) = server(vec![Do::Last(Vec::new())]).await;
    let mut conn = Conn::connect(&cfg).await.unwrap();
    let q = conn.query("SELECT {p:String}").param("p", "private");
    let e = q.exec().await.unwrap_err();
    let text = format!("{e} {e:?} {cfg:?}");
    assert!(
        !text.contains("secret") && !text.contains("private"),
        "{text}"
    );
}

/// The progress callback is called once, at the end.
#[tokio::test]
async fn progress() {
    let headers =
        format!("{MARKS}X-ClickHouse-Summary: {{\"read_rows\":\"7\",\"written_rows\":\"3\"}}\r\n");
    let (cfg, _got) = server(vec![
        Do::Answer(ok(&headers, &numbers(5))),
        Do::Answer(ok(&headers, b"")),
    ])
    .await;
    let mut conn = Conn::connect(&cfg).await.unwrap();
    let mut seen = Vec::new();
    let q = conn.query("SELECT").on_progress(|p| seen.push(p.rows));
    q.exec().await.unwrap();
    let q = conn.query("INSERT INTO t");
    let q = q.on_progress(|p| seen.push(p.written_rows));
    let mut ins = q.insert().await.unwrap();
    ins.write(&(&mut column(3),)).await.unwrap();
    ins.finish().await.unwrap();
    assert_eq!(seen, [7, 3]);
}

/// The feature takes no trait from the types that a program can depend on.
#[test]
fn conn_is_send_and_sync() {
    fn check<T: Send + Sync>() {}
    check::<Conn>();
    check::<Pool>();
}
