//! Integration tests against a live server named by `CHCONN_TEST_URL`
//! (`clickhouse://default@127.0.0.1:<port>/default`, or an `http://` address).
//! Skipped when it is unset.

use std::time::Duration;

use chconn::codec::column::{AnyColumn, Array, Column, LowCardinality, Nullable, Num, Str};
use chconn::codec::types::ChType;
use chconn::{Config, Conn, Error};

async fn connect() -> Option<Conn> {
    let Ok(url) = std::env::var("CHCONN_TEST_URL") else {
        eprintln!("skipping: CHCONN_TEST_URL not set");
        return None;
    };
    let cfg = Config::from_url(&url).expect("CHCONN_TEST_URL");
    Some(Conn::connect(&cfg).await.expect("connect"))
}

/// Whether the tests run over HTTP.
fn over_http() -> bool {
    std::env::var("CHCONN_TEST_URL").is_ok_and(|url| Config::from_url(&url).unwrap().http)
}

/// [`connect`] with each of `settings` that the server's version has set to 1.
async fn connect_with(settings: &[&str]) -> Option<Conn> {
    let mut conn = connect().await?;
    let mut cfg = Config::from_url(&std::env::var("CHCONN_TEST_URL").unwrap()).unwrap();
    for s in settings {
        if conn.query("SELECT 1").setting(s, 1).exec().await.is_ok() {
            cfg.settings.push((s.to_string(), "1".into()));
        }
    }
    Some(Conn::connect(&cfg).await.expect("connect"))
}

#[tokio::test]
async fn bf16_matches_server_conversion() {
    use chconn::types::Bf16;
    let Some(mut conn) = connect().await else {
        return;
    };
    let bits: [u32; 7] = [
        0x3f8c_cccd, // 1.1
        0x3f80_8000,
        0x3f80_8001,
        0x3f81_8000,
        0x3f80_ffff,
        0x7f7f_ffff, // f32::MAX
        0x0000_0001,
    ];
    let list = bits.map(|b| b.to_string()).join(",");
    let (mut b, mut r) = (Num::<u32>::new(), Num::<Bf16>::new());
    let mut s = conn
        .query(&format!(
            "SELECT b, toBFloat16(reinterpretAsFloat32(b)) FROM \
             (SELECT arrayJoin([{list}]::Array(UInt32)) AS b)"
        ))
        .select((&mut b, &mut r))
        .await
        .unwrap();
    let mut seen = 0;
    while s.next().await.unwrap() {
        let (b, r) = s.columns();
        for (b, r) in b.values().iter().zip(r.values()) {
            assert_eq!(*r, Bf16::from_f32(f32::from_bits(*b)), "{b:#x}");
            seen += 1;
        }
    }
    assert_eq!(seen, bits.len());
}

#[tokio::test]
async fn select_numbers_u64() {
    let Some(mut conn) = connect().await else {
        return;
    };
    let mut n = Num::<u64>::new();
    let mut s = conn
        .query("SELECT number FROM numbers(200000)")
        .select((&mut n,))
        .await
        .unwrap();
    let schema = s.schema().unwrap();
    assert_eq!(schema[0].name, "number");
    assert_eq!(schema[0].type_name, "UInt64");
    let (mut sum, mut rows) = (0u64, 0usize);
    while s.next().await.unwrap() {
        let c = &s.columns().0;
        assert!(!c.is_empty(), "next() returned an empty block");
        rows += c.len();
        sum += c.values().iter().sum::<u64>();
    }
    assert_eq!(rows, 200_000);
    assert_eq!(sum, 19_999_900_000);
    assert!(!s.next().await.unwrap(), "stays at the end");
}

#[tokio::test]
async fn select_strings_and_lowcard() {
    let Some(mut conn) = connect().await else {
        return;
    };
    let (mut s, mut lc) = (Str::new(), LowCardinality::new(Str::new()));
    let mut sel = conn
        .query(
            "SELECT toString(number) AS s, toLowCardinality(toString(number % 10)) AS lc \
             FROM numbers(100000)",
        )
        .select((&mut s, &mut lc))
        .await
        .unwrap();
    let mut row = 0u64;
    while sel.next().await.unwrap() {
        let (s, lc) = sel.columns();
        for i in 0..s.len() {
            assert_eq!(s.get_str(i).unwrap(), row.to_string());
            assert_eq!(lc.get(i), (row % 10).to_string().as_bytes());
            row += 1;
        }
    }
    assert_eq!(row, 100_000);
}

#[tokio::test]
async fn select_any_wide() {
    let Some(mut conn) = connect().await else {
        return;
    };
    conn.exec("DROP TABLE IF EXISTS chconn_test_wide")
        .await
        .unwrap();
    conn.exec(
        "CREATE TABLE chconn_test_wide (a UInt8, b Int64, c String, d Nullable(Float64), \
         e Array(UInt32)) ENGINE = Memory",
    )
    .await
    .unwrap();
    conn.exec(
        "INSERT INTO chconn_test_wide VALUES (1, -1, 'x', NULL, [1, 2]), (2, -2, 'yy', 2.5, [])",
    )
    .await
    .unwrap();
    let mut sel = conn
        .query("SELECT * FROM chconn_test_wide ORDER BY a")
        .select_any()
        .await
        .unwrap();
    let names: Vec<_> = sel
        .schema()
        .unwrap()
        .iter()
        .map(|h| format!("{} {}", h.name, h.type_name))
        .collect();
    assert_eq!(
        names,
        [
            "a UInt8",
            "b Int64",
            "c String",
            "d Nullable(Float64)",
            "e Array(UInt32)"
        ]
    );
    assert!(sel.next().await.unwrap());
    let cols = sel.columns();
    assert_eq!(cols.len(), 5);
    let AnyColumn::U8(a) = &cols[0] else {
        panic!("a: {:?}", cols[0])
    };
    assert_eq!(a.values(), &[1, 2]);
    let AnyColumn::I64(b) = &cols[1] else {
        panic!("b: {:?}", cols[1])
    };
    assert_eq!(b.values(), &[-1, -2]);
    let AnyColumn::Str(c) = &cols[2] else {
        panic!("c: {:?}", cols[2])
    };
    assert_eq!((c.get(0), c.get(1)), (&b"x"[..], &b"yy"[..]));
    let AnyColumn::Nullable(d) = &cols[3] else {
        panic!("d: {:?}", cols[3])
    };
    let d: &Nullable<AnyColumn> = d;
    assert!(d.is_null(0) && !d.is_null(1));
    let AnyColumn::F64(dv) = d.inner() else {
        panic!("d inner")
    };
    assert_eq!(dv.values()[1], 2.5);
    let AnyColumn::Array(e) = &cols[4] else {
        panic!("e: {:?}", cols[4])
    };
    let e: &Array<AnyColumn> = e;
    assert_eq!((e.range(0), e.range(1)), (0..2, 2..2));
    let AnyColumn::U32(ev) = e.inner() else {
        panic!("e inner")
    };
    assert_eq!(ev.values(), &[1, 2]);
    assert!(!sel.next().await.unwrap());
    drop(sel);
    conn.exec("DROP TABLE chconn_test_wide").await.unwrap();
}

#[tokio::test]
async fn insert_roundtrip() {
    let Some(mut conn) = connect().await else {
        return;
    };
    conn.exec("DROP TABLE IF EXISTS chconn_test_insert")
        .await
        .unwrap();
    conn.exec(
        "CREATE TABLE chconn_test_insert (id UInt64, s String) ENGINE = MergeTree ORDER BY id",
    )
    .await
    .unwrap();
    const BLOCK: u64 = 65_536;
    let mut ins = conn
        .query("INSERT INTO chconn_test_insert")
        .insert()
        .await
        .unwrap();
    let names: Vec<_> = ins.schema().iter().map(|h| h.name.as_str()).collect();
    assert_eq!(names, ["id", "s"]);
    let (mut id, mut s) = (Num::<u64>::new(), Str::new());
    for b in 0..3 {
        id.clear();
        s.clear();
        for i in b * BLOCK..(b + 1) * BLOCK {
            id.push(i);
            s.push_str(&i.to_string());
        }
        ins.write(&(&mut id, &mut s)).await.unwrap();
    }
    ins.finish().await.unwrap();

    let (mut count, mut sum) = (Num::<u64>::new(), Num::<u64>::new());
    let mut sel = conn
        .query("SELECT count(), sum(id) FROM chconn_test_insert WHERE s = toString(id)")
        .select((&mut count, &mut sum))
        .await
        .unwrap();
    assert!(sel.next().await.unwrap());
    let n = 3 * BLOCK;
    assert_eq!(sel.columns().0.values(), &[n]);
    assert_eq!(sel.columns().1.values(), &[n * (n - 1) / 2]);
    assert!(!sel.next().await.unwrap());
    drop(sel);
    conn.exec("DROP TABLE chconn_test_insert").await.unwrap();
}

#[tokio::test]
async fn insert_write_checks_schema() {
    let Some(mut conn) = connect().await else {
        return;
    };
    conn.exec("DROP TABLE IF EXISTS chconn_test_insert_schema")
        .await
        .unwrap();
    conn.exec("CREATE TABLE chconn_test_insert_schema (id UInt64, s String) ENGINE = Memory")
        .await
        .unwrap();
    let mut ins = conn
        .query("INSERT INTO chconn_test_insert_schema")
        .insert()
        .await
        .unwrap();
    let (mut id, mut s, mut bad) = (Num::<u64>::new(), Str::new(), Num::<u32>::new());
    id.push(1);
    s.push_str("a");
    bad.push(1);
    let e = ins.write(&(&mut bad, &mut s)).await.unwrap_err();
    assert!(
        matches!(&e, Error::Schema { column, expected, got }
            if column == "id" && expected == "UInt64" && got == "Num<u32>"),
        "{e:?}"
    );
    let e = ins.write(&(&mut id,)).await.unwrap_err();
    assert!(matches!(e, Error::Schema { .. }), "{e:?}");
    id.push(2);
    let e = ins.write(&(&mut id, &mut s)).await.unwrap_err();
    assert!(matches!(e, Error::Schema { .. }), "unequal lengths: {e:?}");
    s.push_str("b");
    ins.write(&(&mut id, &mut s)).await.unwrap();
    ins.finish().await.unwrap();
    // exec() answers an insert header with the end of the data: zero rows.
    conn.exec("INSERT INTO chconn_test_insert_schema VALUES")
        .await
        .unwrap();
    let mut n = Num::<u64>::new();
    let mut sel = conn
        .query("SELECT count() FROM chconn_test_insert_schema")
        .select((&mut n,))
        .await
        .unwrap();
    assert!(sel.next().await.unwrap());
    assert_eq!(sel.columns().0.values(), &[2]);
    assert!(!sel.next().await.unwrap());
    drop(sel);
    conn.exec("DROP TABLE chconn_test_insert_schema")
        .await
        .unwrap();
}

/// Typed columns read and write `SimpleAggregateFunction` columns of their
/// type, as on an AggregatingMergeTree table.
#[tokio::test]
async fn simple_aggregate_function_columns_typed() {
    use chconn::codec::column::Uuid;
    let Some(mut conn) = connect().await else {
        return;
    };
    conn.exec("DROP TABLE IF EXISTS chconn_test_saf")
        .await
        .unwrap();
    conn.exec(
        "CREATE TABLE chconn_test_saf (k UInt8, s SimpleAggregateFunction(any, String), \
         n SimpleAggregateFunction(sum, UInt64), u SimpleAggregateFunction(any, UUID), \
         m SimpleAggregateFunction(anyLast, LowCardinality(String)), \
         o SimpleAggregateFunction(any, Nullable(String))) \
         ENGINE = AggregatingMergeTree ORDER BY k",
    )
    .await
    .unwrap();
    let id = [7u8; 16];
    let (mut k, mut s, mut n, mut u) =
        (Num::<u8>::new(), Str::new(), Num::<u64>::new(), Uuid::new());
    let (mut m, mut o) = (LowCardinality::new(Str::new()), Nullable::new(Str::new()));
    k.push(1);
    s.push_str("a");
    n.push(2);
    u.push(id);
    m.push(b"x");
    o.push_with(|s| s.push_str("z"));
    let mut ins = conn
        .query("INSERT INTO chconn_test_saf")
        .insert()
        .await
        .unwrap();
    ins.write(&(&mut k, &mut s, &mut n, &mut u, &mut m, &mut o))
        .await
        .unwrap();
    ins.finish().await.unwrap();

    let (mut s, mut n, mut u) = (Str::new(), Num::<u64>::new(), Uuid::new());
    let (mut m, mut o) = (LowCardinality::new(Str::new()), Nullable::new(Str::new()));
    let mut sel = conn
        .query("SELECT s, n, u, m, o FROM chconn_test_saf")
        .select((&mut s, &mut n, &mut u, &mut m, &mut o))
        .await
        .unwrap();
    assert!(sel.next().await.unwrap());
    let (s, n, u, m, o) = sel.columns();
    assert_eq!(s.get_str(0).unwrap(), "a");
    assert_eq!(n.values(), &[2]);
    assert_eq!(u.get(0), id);
    assert_eq!(m.get(0), b"x");
    assert!(!o.is_null(0));
    assert_eq!(o.inner().get_str(0).unwrap(), "z");
    assert!(!sel.next().await.unwrap());
    drop(sel);
    conn.exec("DROP TABLE chconn_test_saf").await.unwrap();
}

#[tokio::test]
async fn settings_and_params() {
    let Some(mut conn) = connect().await else {
        return;
    };
    let mut n = Num::<u64>::new();
    let mut sel = conn
        .query("SELECT {n:UInt64} + getSetting('max_threads')")
        .param("n", 5)
        .setting("max_threads", 3)
        .query_id("chconn-test-settings-and-params")
        .select((&mut n,))
        .await
        .unwrap();
    assert!(sel.next().await.unwrap());
    assert_eq!(sel.columns().0.values(), &[8]);
    assert!(!sel.next().await.unwrap());
}

#[tokio::test]
async fn select_type_mismatch_names_column() {
    let Some(mut conn) = connect().await else {
        return;
    };
    let mut n = Num::<u32>::new();
    let res = async {
        let mut sel = conn
            .query("SELECT number FROM numbers(10)")
            .select((&mut n,))
            .await?;
        while sel.next().await? {}
        Ok::<_, Error>(())
    }
    .await;
    let e = res.unwrap_err();
    assert!(
        matches!(&e, Error::Schema { column, expected, got }
            if column == "number" && expected == "Num<u32>" && got == "UInt64"),
        "{e:?}"
    );
}

#[tokio::test]
async fn exception_mid_stream_then_reuse() {
    let Some(mut conn) = connect().await else {
        return;
    };
    let mut c = Num::<u8>::new();
    let mut rows = 0;
    let res = async {
        let mut sel = conn
            .query("SELECT throwIf(number = 100000) FROM numbers(200000)")
            // One thread and small blocks: blocks reach the client before the exception.
            .setting("max_threads", 1)
            .setting("max_block_size", 1000)
            .select((&mut c,))
            .await?;
        while sel.next().await? {
            rows += sel.columns().0.len();
        }
        Ok::<_, Error>(())
    }
    .await;
    let e = res.unwrap_err();
    assert!(matches!(&e, Error::Server(x) if x.code == 395), "{e:?}");
    assert!(rows > 0, "the exception came before any block");

    let mut one = Num::<u8>::new();
    let mut sel = conn.query("SELECT 1").select((&mut one,)).await.unwrap();
    assert!(sel.next().await.unwrap());
    assert_eq!(sel.columns().0.values(), &[1]);
    assert!(!sel.next().await.unwrap());
    drop(sel);
    // A server exception before any block leaves the connection usable too.
    let e = conn.exec("SELEC 1").await.unwrap_err();
    assert!(matches!(e, Error::Server(_)), "{e:?}");
    conn.exec("SELECT 1").await.unwrap();
}

fn assert_broken(e: Error) {
    assert!(matches!(&e, Error::Broken), "{e:?}");
}

/// `SELECT number FROM numbers(10_000_000)` in blocks of 1000 rows.
async fn select_many<'c>(
    conn: &'c mut Conn,
    n: &'c mut Num<u64>,
) -> chconn::Select<'c, (&'c mut Num<u64>,)> {
    conn.query("SELECT number FROM numbers(10000000)")
        .setting("max_block_size", 1000)
        .select((n,))
        .await
        .unwrap()
}

/// `SELECT 42` returns 42 on `conn`.
async fn assert_select_42(conn: &mut Conn) {
    let mut n = Num::<u8>::new();
    let mut sel = conn.query("SELECT 42").select((&mut n,)).await.unwrap();
    assert!(sel.next().await.unwrap());
    assert_eq!(sel.columns().0.values(), &[42]);
    assert!(!sel.next().await.unwrap());
}

#[tokio::test]
async fn dropped_select_then_reuse_is_correct() {
    let Some(mut conn) = connect().await else {
        return;
    };
    let mut n = Num::<u64>::new();
    let mut sel = select_many(&mut conn, &mut n).await;
    assert!(sel.next().await.unwrap());
    assert!(sel.next().await.unwrap());
    drop(sel);
    assert_select_42(&mut conn).await;
    assert!(!conn.is_broken());
}

/// A `next` cancelled while it waits for a block abandons the query; the
/// connection drains it and stays usable.
#[tokio::test]
async fn cancelled_select_next_then_reuse() {
    let Some(mut conn) = connect().await else {
        return;
    };
    let mut n = Num::<u8>::new();
    let mut sel = conn
        .query("SELECT sleep(0.3)")
        .select((&mut n,))
        .await
        .unwrap();
    if over_http() {
        return; // `select` has waited for the block already: there is no header before it
    }
    let r = tokio::time::timeout(Duration::from_micros(1), sel.next()).await;
    assert!(r.is_err(), "next() finished within 1 µs");
    let e = sel.next().await.unwrap_err();
    assert!(matches!(&e, Error::Usage(_)), "{e:?}");
    drop(sel);
    assert_select_42(&mut conn).await;
    assert!(!conn.is_broken());
}

#[tokio::test]
async fn dropped_insert_then_reuse() {
    let Some(mut conn) = connect().await else {
        return;
    };
    conn.exec("DROP TABLE IF EXISTS chconn_test_dropped_insert")
        .await
        .unwrap();
    conn.exec("CREATE TABLE chconn_test_dropped_insert (id UInt64) ENGINE = Memory")
        .await
        .unwrap();
    let mut ins = conn
        .query("INSERT INTO chconn_test_dropped_insert")
        .insert()
        .await
        .unwrap();
    let mut id = Num::<u64>::new();
    id.push(1);
    ins.write(&(&mut id,)).await.unwrap();
    drop(ins);
    let mut n = Num::<u64>::new();
    let mut sel = conn
        .query("SELECT count() FROM chconn_test_dropped_insert")
        .select((&mut n,))
        .await
        .unwrap();
    assert!(sel.next().await.unwrap());
    assert_eq!(sel.columns().0.values(), &[0]);
    assert!(!sel.next().await.unwrap());
    drop(sel);
    assert!(!conn.is_broken());
    conn.exec("DROP TABLE chconn_test_dropped_insert")
        .await
        .unwrap();
}

/// A drain that does not reach the end of the query in time poisons the
/// connection.
#[tokio::test]
async fn drain_timeout_poisons() {
    let Ok(url) = std::env::var("CHCONN_TEST_URL") else {
        eprintln!("skipping: CHCONN_TEST_URL not set");
        return;
    };
    let mut cfg = Config::from_url(&url).unwrap();
    if cfg.http {
        return; // the connection of a dropped query is closed, not drained
    }
    cfg.drain_timeout = Duration::from_millis(1);
    let mut conn = Conn::connect(&cfg).await.unwrap();
    let mut n = Num::<u8>::new();
    let sel = conn
        .query("SELECT sleepEachRow(0.5) FROM numbers(10)")
        // One row per block: the server caps the sleep of one block at 3 s.
        .setting("max_block_size", 1)
        .select((&mut n,))
        .await
        .unwrap();
    drop(sel);
    assert_broken(conn.exec("SELECT 1").await.unwrap_err());
    assert!(conn.is_broken());
}

/// A write cancelled mid-block (here after one poll) must not leave its
/// unsent bytes to be resent by the next call: the connection is poisoned.
#[tokio::test]
async fn cancelled_insert_write_poisons() {
    let Some(mut conn) = connect().await else {
        return;
    };
    conn.exec("DROP TABLE IF EXISTS chconn_test_cancel_insert")
        .await
        .unwrap();
    conn.exec("CREATE TABLE chconn_test_cancel_insert (s String) ENGINE = Null")
        .await
        .unwrap();
    // 64 MiB: mostly more than the socket buffers take in one poll.
    let mut s = Str::new();
    for _ in 0..1_000_000 {
        s.push(&[b'x'; 64]);
    }
    let mut ins = conn
        .query("INSERT INTO chconn_test_cancel_insert")
        .insert()
        .await
        .unwrap();
    let cols = (&mut s,);
    // A server that reads as fast as this writes can take a whole block in one poll.
    let mut cancelled = false;
    for _ in 0..50 {
        let mut write = std::pin::pin!(ins.write(&cols));
        match std::future::poll_fn(|cx| std::task::Poll::Ready(write.as_mut().poll(cx))).await {
            std::task::Poll::Ready(sent) => sent.unwrap(),
            std::task::Poll::Pending => {
                cancelled = true;
                break;
            }
        }
    }
    assert!(cancelled, "each block was sent in one poll");
    assert_broken(ins.write(&cols).await.unwrap_err());
    assert_broken(ins.finish().await.unwrap_err());
    assert!(conn.is_broken());
    assert_broken(conn.exec("SELECT 1").await.unwrap_err());
    let mut conn = connect().await.unwrap();
    conn.exec("DROP TABLE chconn_test_cancel_insert")
        .await
        .unwrap();
}

#[tokio::test]
async fn insert_of_statement_without_data_is_usage_error() {
    let Some(mut conn) = connect().await else {
        return;
    };
    assert!(!conn.is_broken());
    let e = conn
        .query("INSERT INTO FUNCTION null('x UInt8') SELECT 1 FORMAT Native")
        .insert()
        .await
        .err()
        .unwrap();
    assert!(
        matches!(&e, Error::Usage(m) if m.contains("use exec()")),
        "{e:?}"
    );
    assert!(!conn.is_broken());
    conn.exec("SELECT 1").await.unwrap();
}

/// A select of an INSERT would wait for rows while the server waits for
/// data: it fails at once instead, and sends nothing.
#[tokio::test]
async fn select_of_insert_is_usage_error() {
    let Some(mut conn) = connect().await else {
        return;
    };
    let sql = "INSERT INTO FUNCTION null('x UInt8') VALUES";
    let e = conn.query(sql).select_any().await.err().unwrap();
    assert!(
        matches!(&e, Error::Usage(m) if m.contains("insert()")),
        "{e:?}"
    );
    let mut n = Num::<u8>::new();
    let e = conn.query(sql).select((&mut n,)).await.err().unwrap();
    assert!(matches!(&e, Error::Usage(_)), "{e:?}");
    assert!(!conn.is_broken());
    conn.exec("SELECT 1").await.unwrap();
}

#[test]
fn config_default_then_fields() {
    let mut c = Config::default();
    assert_eq!(c.host, "localhost");
    assert_eq!(c.port, 9000);
    assert_eq!(c.user, "default");
    assert_eq!(c.password, "");
    assert_eq!(c.database, "default");
    assert!(c.settings.is_empty());
    c.host = "127.0.0.1".into();
    c.settings.push(("max_threads".into(), "1".into()));
    assert_eq!(c.host, "127.0.0.1");
}

/// The addresses that are HTTP: by their scheme, or by the port.
#[test]
fn config_from_url_http() {
    let c = Config::from_url("clickhouse://h:9000").unwrap();
    assert!(!c.http);
    // Whatever the features: a native port with that number can be told.
    let mut c = Config::from_url("clickhouse://h:8123/db?a=1").unwrap();
    assert!(c.http);
    assert_eq!((c.port, &*c.database, c.settings.len()), (8123, "db", 1));
    let pool = chconn::Pool::new(c.clone(), chconn::PoolOptions::default());
    if cfg!(feature = "http") {
        pool.unwrap();
    } else {
        let e = pool.err().unwrap().to_string();
        assert!(e.contains("`http` feature"), "{e}");
    }
    c.http = false;
    chconn::Pool::new(c, chconn::PoolOptions::default()).unwrap();
    let c = Config::from_url("clickhouse://h:8443?secure=false").unwrap();
    assert!(c.http);

    let config_error = |url: &str, names: &str| match Config::from_url(url) {
        Err(Error::Config(m)) if m.contains(names) => {}
        r => panic!("{url}: {r:?}"),
    };
    config_error("clickhouse://h:9000?http_path=/x", "http_path");
    config_error("clickhouse://h:8123/some/path", "http_path");
    let mut c = Config::default();
    c.http_path = "/x".into();
    let e = chconn::Pool::new(c, chconn::PoolOptions::default()).err();
    assert!(matches!(e, Some(Error::Config(m)) if m.contains("http_path")));
    if !cfg!(feature = "http") {
        config_error("http://h", "`http` feature");
        config_error("https://h", "`http` feature");
        return;
    }
    for (url, port) in [
        ("http://u:p@h/db?a=1", 8123),
        ("http://u:p@h:80/db/?a=1", 80),
        ("http://u:p@h:9000/db?a=1", 9000),
    ] {
        let c = Config::from_url(url).unwrap();
        assert_eq!((c.http, c.port, &*c.host), (true, port, "h"), "{url}");
        assert_eq!((&*c.user, &*c.password, &*c.database), ("u", "p", "db"));
        assert_eq!(c.settings, [("a".to_string(), "1".to_string())]);
    }
    assert_eq!(Config::from_url("http://h/").unwrap().database, "default");
    config_error("http://h/some/path", "http_path");
    config_error("http://h?secure=true", "secure");
    for (url, port) in [
        ("https://h", 8443),
        ("https://h:443", 443),
        ("clickhouse://h:8443", 8443),
        ("clickhouse://h:8123?secure=true", 8123),
    ] {
        #[cfg(feature = "tls")]
        {
            let c = Config::from_url(url).unwrap();
            assert!(c.http && c.tls.is_some(), "{url}");
            assert_eq!(c.port, port);
        }
        #[cfg(not(feature = "tls"))]
        {
            let _ = port;
            config_error(url, "`tls` feature");
        }
    }
}

#[test]
fn config_from_url_defaults() {
    let c = Config::from_url("clickhouse://127.0.0.1").unwrap();
    assert_eq!(c.host, "127.0.0.1");
    assert_eq!(c.port, 9000);
    assert_eq!(c.user, "default");
    assert_eq!(c.password, "");
    assert_eq!(c.database, "default");
    assert!(c.settings.is_empty());

    let c = Config::from_url(
        "clickhouse://us%40r:p%40ss%3Aw@[::1]:9440/analytics?max_threads=4&readonly=1",
    )
    .unwrap();
    assert_eq!(c.host, "::1");
    assert_eq!(c.port, 9440);
    assert_eq!(c.user, "us@r");
    assert_eq!(c.password, "p@ss:w");
    assert_eq!(c.database, "analytics");
    assert_eq!(
        c.settings,
        [
            ("max_threads".to_string(), "4".to_string()),
            ("readonly".to_string(), "1".to_string())
        ]
    );
    let dbg = format!("{c:?}");
    assert!(!dbg.contains("p@ss"), "{dbg}");

    assert!(matches!(
        Config::from_url("tcp://127.0.0.1:9000"),
        Err(Error::Config(_))
    ));
    assert!(matches!(
        Config::from_url("not a url"),
        Err(Error::Config(_))
    ));
}

#[tokio::test]
async fn connect_timeout_fires() {
    // The kernel completes the TCP connect; nobody accepts it or answers the hello.
    let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let mut cfg = Config::default();
    cfg.host = "127.0.0.1".into();
    cfg.port = silent.local_addr().unwrap().port();
    cfg.connect_timeout = Duration::from_millis(200);
    let t = std::time::Instant::now();
    let e = Conn::connect(&cfg).await.err().unwrap();
    assert!(
        matches!(&e, Error::Timeout { what: "connect", after } if *after == Duration::from_millis(200)),
        "{e:?}"
    );
    assert!(t.elapsed() < Duration::from_secs(1), "{:?}", t.elapsed());
}

#[tokio::test]
async fn query_timeout_fires_then_reuse() {
    let Some(mut conn) = connect().await else {
        return;
    };
    let mut n = Num::<u8>::new();
    let t = std::time::Instant::now();
    // The header may arrive before the sleep ends, so the timeout can
    // fire in `select` or in the first `next`.
    let e = match conn
        .query("SELECT sleep(2)")
        .timeout(Duration::from_millis(200))
        .select((&mut n,))
        .await
    {
        Err(e) => e,
        Ok(mut sel) => sel.next().await.unwrap_err(),
    };
    assert!(matches!(&e, Error::Timeout { what: "query", .. }), "{e:?}");
    assert!(t.elapsed() < Duration::from_secs(1), "{:?}", t.elapsed());
    assert!(!conn.is_broken());
    assert_select_42(&mut conn).await;
}

#[tokio::test]
async fn query_timeout_is_one_deadline_for_the_whole_query() {
    let Some(mut conn) = connect().await else {
        return;
    };
    // Each block arrives well inside the timeout; the query as a whole does not.
    let mut sel = conn
        .query("SELECT sleepEachRow(0.05) FROM numbers(100)")
        .setting("max_block_size", 1)
        .timeout(Duration::from_millis(500))
        .select_any()
        .await
        .unwrap();
    let e = loop {
        match sel.next().await {
            Ok(true) => {}
            Ok(false) => panic!("the query ended inside its timeout"),
            Err(e) => break e,
        }
    };
    assert!(matches!(&e, Error::Timeout { what: "query", .. }), "{e:?}");
    // The query is abandoned: further reads are a usage error until dropped.
    assert!(matches!(sel.next().await, Err(Error::Usage(_))));
    drop(sel);
    assert_select_42(&mut conn).await;
}

#[tokio::test]
async fn config_query_timeout_applies_and_query_overrides_it() {
    let Ok(url) = std::env::var("CHCONN_TEST_URL") else {
        return;
    };
    let mut cfg = Config::from_url(&url).unwrap();
    cfg.query_timeout = Some(Duration::from_millis(200));
    let mut conn = Conn::connect(&cfg).await.unwrap();
    let e = conn.exec("SELECT sleep(1)").await.unwrap_err();
    assert!(matches!(&e, Error::Timeout { what: "query", .. }), "{e:?}");
    let mut n = Num::<u8>::new();
    let mut sel = conn
        .query("SELECT sleep(1)")
        .timeout(Duration::from_secs(10))
        .select((&mut n,))
        .await
        .unwrap();
    while sel.next().await.unwrap() {}
}

#[tokio::test]
async fn cancelled_finish_is_outcome_unknown() {
    let Some(mut conn) = connect().await else {
        return;
    };
    // An insert into `src` runs the view's SELECT on the rows, and
    // sleepEachRow(2) holds the server for 2 s on the one row: the
    // acknowledgement comes after the end block, past the 1 s timeout.
    for sql in [
        "DROP VIEW IF EXISTS chconn_test_slow_mv",
        "DROP TABLE IF EXISTS chconn_test_slow_src",
        "DROP TABLE IF EXISTS chconn_test_slow_dst",
        "CREATE TABLE chconn_test_slow_src (id UInt64) ENGINE = Null",
        "CREATE TABLE chconn_test_slow_dst (id UInt64, z UInt8) ENGINE = MergeTree ORDER BY id",
        "CREATE MATERIALIZED VIEW chconn_test_slow_mv TO chconn_test_slow_dst AS \
         SELECT id, sleepEachRow(2) AS z FROM chconn_test_slow_src",
    ] {
        conn.exec(sql).await.unwrap();
    }
    let mut ins = conn
        .query("INSERT INTO chconn_test_slow_src")
        .timeout(Duration::from_secs(1))
        .insert()
        .await
        .unwrap();
    let mut id = Num::<u64>::new();
    id.push(1);
    ins.write(&(&mut id,)).await.unwrap();
    let e = ins.finish().await.unwrap_err();
    match &e {
        Error::InsertOutcomeUnknown(inner) => {
            assert!(
                matches!(&**inner, Error::Timeout { what: "query", .. }),
                "{e:?}"
            );
        }
        _ => panic!("{e:?}"),
    }
    assert!(!conn.is_broken());
    assert_select_42(&mut conn).await;
    for sql in [
        "DROP VIEW chconn_test_slow_mv",
        "DROP TABLE chconn_test_slow_src",
        "DROP TABLE chconn_test_slow_dst",
    ] {
        conn.exec(sql).await.unwrap();
    }
}

#[tokio::test]
async fn huge_query_timeout_means_no_limit() {
    let Ok(url) = std::env::var("CHCONN_TEST_URL") else {
        return;
    };
    let mut conn = Conn::connect(&Config::from_url(&url).unwrap())
        .await
        .unwrap();
    let mut n = Num::<u8>::new();
    let mut sel = conn
        .query("SELECT 1")
        .timeout(Duration::MAX)
        .select((&mut n,))
        .await
        .unwrap();
    assert!(sel.next().await.unwrap());
    assert_eq!(sel.columns().0.values(), &[1]);
    assert!(!sel.next().await.unwrap());
    drop(sel);

    let mut cfg =
        Config::from_url(&format!("{url}?query_timeout_ms=18446744073709551615")).unwrap();
    assert_eq!(cfg.query_timeout, Some(Duration::from_millis(u64::MAX)));
    cfg.drain_timeout = Duration::from_secs(5);
    let mut conn = Conn::connect(&cfg).await.unwrap();
    conn.exec("SELECT 1").await.unwrap();
}

#[tokio::test]
async fn progress_callback_sums_rows() {
    let Some(mut conn) = connect().await else {
        return;
    };
    let mut rows = 0u64;
    let mut calls = 0usize;
    {
        let mut n = Num::<u64>::new();
        let mut s = conn
            .query("SELECT sum(number) FROM numbers(5000000)")
            .setting("max_block_size", 65536)
            .on_progress(|p| {
                rows += p.rows;
                calls += 1;
            })
            .select((&mut n,))
            .await
            .unwrap();
        while s.next().await.unwrap() {}
    }
    assert_eq!(rows, 5_000_000);
    if over_http() {
        assert_eq!(calls, 1);
    } else {
        assert!(calls > 1, "{calls} progress packets");
    }
}

#[cfg(feature = "derive")]
#[tokio::test]
async fn progress_callback_in_fetch_and_exec() {
    let Some(mut conn) = connect().await else {
        return;
    };
    #[derive(chconn::Row, serde::Deserialize)]
    #[allow(dead_code)]
    struct R {
        number: u64,
    }
    let mut rows = 0u64;
    {
        let mut c = conn
            .query("SELECT number FROM numbers(300000)")
            .on_progress(|p| rows += p.rows)
            .fetch::<R>()
            .await
            .unwrap();
        while c.next().await.unwrap().is_some() {}
    }
    if over_http() {
        // What was read when the answer started.
        assert!(rows <= 300_000);
    } else {
        assert_eq!(rows, 300_000);
    }

    let mut rows = 0u64;
    conn.query("SELECT count() FROM numbers(300000)")
        .on_progress(|p| rows += p.rows)
        .exec()
        .await
        .unwrap();
    assert_eq!(rows, 300_000);

    conn.exec("DROP TABLE IF EXISTS chconn_test_progress")
        .await
        .unwrap();
    conn.exec("CREATE TABLE chconn_test_progress (a UInt64) ENGINE = MergeTree ORDER BY a")
        .await
        .unwrap();
    // The server reports no progress for rows sent as insert data; an
    // INSERT ... SELECT reports what it wrote.
    let mut written = 0u64;
    conn.query("INSERT INTO chconn_test_progress SELECT number FROM numbers(1000)")
        .on_progress(|p| written += p.written_rows)
        .exec()
        .await
        .unwrap();
    assert_eq!(written, 1000);
    conn.exec("DROP TABLE chconn_test_progress").await.unwrap();
}

#[tokio::test]
async fn abandoned_query_does_not_call_progress() {
    let Some(mut conn) = connect().await else {
        return;
    };
    let mut calls = 0usize;
    {
        let mut n = Num::<u64>::new();
        let mut s = conn
            .query("SELECT number FROM numbers(50000000)")
            .setting("max_block_size", 65536)
            .on_progress(|_| calls += 1)
            .select((&mut n,))
            .await
            .unwrap();
        assert!(s.next().await.unwrap());
    }
    let seen = calls;
    // The next call drains the abandoned query without calling its callback.
    conn.exec("SELECT 1").await.unwrap();
    assert_eq!(calls, seen);
}

/// Connects with `compression` (skipped, as `connect`, without a server).
#[cfg(any(feature = "lz4", feature = "zstd"))]
async fn connect_compressed(compression: chconn::Compression) -> Option<Conn> {
    let url = std::env::var("CHCONN_TEST_URL").ok()?;
    let mut cfg = Config::from_url(&url).expect("CHCONN_TEST_URL");
    cfg.compression = compression;
    Some(Conn::connect(&cfg).await.expect("connect"))
}

#[cfg(any(feature = "lz4", feature = "zstd"))]
#[tokio::test]
async fn select_and_insert_compressed() {
    let methods = [
        #[cfg(feature = "lz4")]
        ("lz4", chconn::Compression::Lz4),
        #[cfg(feature = "zstd")]
        ("zstd", chconn::Compression::Zstd { level: 3 }),
    ];
    for (name, c) in methods {
        let Some(mut conn) = connect_compressed(c).await else {
            return;
        };
        let table = format!("chconn_test_compressed_{name}");
        conn.exec(&format!("DROP TABLE IF EXISTS {table}"))
            .await
            .unwrap();
        conn.exec(&format!(
            "CREATE TABLE {table} (id UInt64, s String) ENGINE = MergeTree ORDER BY id"
        ))
        .await
        .unwrap();

        // Blocks of several frames each.
        const ROWS: u64 = 200_000;
        const BLOCK: u64 = 65_536;
        let mut ins = conn
            .query(&format!("INSERT INTO {table}"))
            .insert()
            .await
            .unwrap();
        let (mut id, mut s) = (Num::<u64>::new(), Str::new());
        for start in (0..ROWS).step_by(BLOCK as usize) {
            id.clear();
            s.clear();
            for i in start..(start + BLOCK).min(ROWS) {
                id.push(i);
                s.push_str(&format!("row-{i}-{}", i % 7));
            }
            ins.write(&(&mut id, &mut s)).await.unwrap();
        }
        ins.finish().await.unwrap();

        // The server's checksums of what it stored.
        let (mut count, mut sum, mut hash) =
            (Num::<u64>::new(), Num::<u64>::new(), Num::<u64>::new());
        let mut sel = conn
            .query(&format!(
                "SELECT count(), sum(id), sum(cityHash64(s)) FROM {table} \
                 WHERE s = concat('row-', toString(id), '-', toString(id % 7))"
            ))
            .select((&mut count, &mut sum, &mut hash))
            .await
            .unwrap();
        assert!(sel.next().await.unwrap());
        let want_hash = sel.columns().2.values()[0];
        assert_eq!(sel.columns().0.values(), &[ROWS], "{name}");
        assert_eq!(sel.columns().1.values(), &[ROWS * (ROWS - 1) / 2], "{name}");
        assert!(!sel.next().await.unwrap());
        drop(sel);

        // Read it all back in one large block, then the same checksum locally.
        let (mut id, mut s, mut h) = (Num::<u64>::new(), Str::new(), Num::<u64>::new());
        let mut sel = conn
            .query(&format!(
                "SELECT id, s, cityHash64(s) FROM {table} ORDER BY id"
            ))
            .setting("max_block_size", ROWS)
            .select((&mut id, &mut s, &mut h))
            .await
            .unwrap();
        let (mut rows, mut got_hash) = (0u64, 0u64);
        while sel.next().await.unwrap() {
            let (id, s, h) = sel.columns();
            for (i, &v) in id.values().iter().enumerate() {
                assert_eq!(v, rows, "{name}");
                assert_eq!(s.get(i), format!("row-{v}-{}", v % 7).as_bytes(), "{name}");
                rows += 1;
            }
            got_hash = h.values().iter().fold(got_hash, |a, &x| a.wrapping_add(x));
        }
        assert_eq!((rows, got_hash), (ROWS, want_hash), "{name}");
        drop(sel);

        // Totals and Extremes blocks are framed too.
        let (mut k, mut n) = (Num::<u8>::new(), Num::<u64>::new());
        let mut sel = conn
            .query(
                "SELECT number % 3 AS k, count() AS n FROM numbers(1000) \
                 GROUP BY k WITH TOTALS ORDER BY k",
            )
            .setting("extremes", 1)
            .select((&mut k, &mut n))
            .await
            .unwrap();
        let mut got = Vec::new();
        while sel.next().await.unwrap() {
            let (k, n) = sel.columns();
            got.extend(k.values().iter().copied().zip(n.values().iter().copied()));
        }
        assert_eq!(got, [(0, 334), (1, 333), (2, 333)], "{name}");
        drop(sel);

        // An abandoned select's framed blocks are drained.
        let mut n = Num::<u64>::new();
        let mut sel = select_many(&mut conn, &mut n).await;
        assert!(sel.next().await.unwrap());
        drop(sel);
        assert_select_42(&mut conn).await;

        conn.exec(&format!("DROP TABLE {table}")).await.unwrap();
        assert!(!conn.is_broken());
    }
}

/// Reads 100 MB in large blocks; once the query ends, the buffers it grew
/// past 4 MiB are given back and at most `max` bytes stay.
async fn large_select_then_buffers(conn: &mut Conn, name: &str, max: usize) {
    let mut s = Str::new();
    let mut sel = conn
        .query("SELECT repeat('x', 1000) FROM numbers(100000)")
        .setting("max_block_size", 100_000)
        .select((&mut s,))
        .await
        .unwrap();
    let mut rows = 0;
    while sel.next().await.unwrap() {
        rows += sel.columns().0.len();
    }
    assert_eq!(rows, 100_000, "{name}");
    drop(sel);
    let cap = conn.buffer_capacity();
    assert!(cap <= max, "{name}: {cap} bytes of buffers kept");
    assert_select_42(conn).await;
}

#[tokio::test]
async fn buffers_shrink_after_large_query() {
    let Some(mut conn) = connect().await else {
        return;
    };
    large_select_then_buffers(&mut conn, "none", 1 << 20).await;
    #[cfg(any(feature = "lz4", feature = "zstd"))]
    for (name, c) in [
        #[cfg(feature = "lz4")]
        ("lz4", chconn::Compression::Lz4),
        #[cfg(feature = "zstd")]
        ("zstd", chconn::Compression::Zstd { level: 3 }),
    ] {
        // The frames compress 100:1, so the received bytes never pass
        // 4 MiB and are kept; the decompressed block's buffer is freed.
        let mut conn = connect_compressed(c).await.unwrap();
        large_select_then_buffers(&mut conn, name, 4 << 20).await;
    }
}

/// Inserts blocks of several MiB, sent in pieces of about 1 MiB (frames,
/// with compression, that split the block anywhere), and checks what the
/// server stored.
async fn insert_large_blocks(conn: &mut Conn, name: &str) {
    let table = format!("chconn_test_large_insert_{name}");
    conn.exec(&format!("DROP TABLE IF EXISTS {table}"))
        .await
        .unwrap();
    conn.exec(&format!(
        "CREATE TABLE {table} (a UInt64, s String, b UInt64) ENGINE = MergeTree ORDER BY a"
    ))
    .await
    .unwrap();
    const ROWS: u64 = 600_000;
    const BLOCK: u64 = 300_000;
    let mut ins = conn
        .query(&format!("INSERT INTO {table}"))
        .insert()
        .await
        .unwrap();
    let (mut a, mut s, mut b) = (Num::<u64>::new(), Str::new(), Num::<u64>::new());
    for start in (0..ROWS).step_by(BLOCK as usize) {
        a.clear();
        s.clear();
        b.clear();
        for i in start..start + BLOCK {
            a.push(i);
            s.push_str(&format!("v{i}"));
            b.push(i * 3);
        }
        ins.write(&(&mut a, &mut s, &mut b)).await.unwrap();
    }
    ins.finish().await.unwrap();
    let (mut count, mut sum, mut ok) = (Num::<u64>::new(), Num::<u64>::new(), Num::<u64>::new());
    let mut sel = conn
        .query(&format!(
            "SELECT count(), sum(b), countIf(s = concat('v', toString(a)) AND b = a * 3) \
             FROM {table}"
        ))
        .select((&mut count, &mut sum, &mut ok))
        .await
        .unwrap();
    assert!(sel.next().await.unwrap());
    let (c, sm, k) = sel.columns();
    assert_eq!(
        (c.values(), sm.values(), k.values()),
        (&[ROWS][..], &[3 * ROWS * (ROWS - 1) / 2][..], &[ROWS][..]),
        "{name}"
    );
    assert!(!sel.next().await.unwrap());
    drop(sel);
    conn.exec(&format!("DROP TABLE {table}")).await.unwrap();
}

#[tokio::test]
async fn insert_large_blocks_streamed() {
    let Some(mut conn) = connect().await else {
        return;
    };
    insert_large_blocks(&mut conn, "none").await;
    #[cfg(any(feature = "lz4", feature = "zstd"))]
    for (name, c) in [
        #[cfg(feature = "lz4")]
        ("lz4", chconn::Compression::Lz4),
        #[cfg(feature = "zstd")]
        ("zstd", chconn::Compression::Zstd { level: 3 }),
    ] {
        let mut conn = connect_compressed(c).await.unwrap();
        insert_large_blocks(&mut conn, name).await;
    }
}

/// Run in CI with `-- --ignored insert_ten_thousand_blocks`.
#[tokio::test]
#[ignore = "soak: run explicitly"]
async fn insert_ten_thousand_blocks() {
    const BLOCKS: u64 = 10_000;
    const ROWS: u64 = 100;
    let Some(mut conn) = connect().await else {
        return;
    };
    conn.exec("DROP TABLE IF EXISTS chconn_test_soak")
        .await
        .unwrap();
    conn.exec("CREATE TABLE chconn_test_soak (id UInt64, s String) ENGINE = MergeTree ORDER BY id")
        .await
        .unwrap();
    let run = async {
        // Real blocks, not buffered by the server's asynchronous insert.
        let mut ins = conn
            .query("INSERT INTO chconn_test_soak")
            .setting("async_insert", 0)
            .insert()
            .await
            .unwrap();
        let (mut id, mut s) = (Num::<u64>::new(), Str::new());
        for b in 0..BLOCKS {
            id.clear();
            s.clear();
            for i in b * ROWS..(b + 1) * ROWS {
                id.push(i);
                s.push_str(&i.to_string());
            }
            ins.write(&(&mut id, &mut s)).await.unwrap();
        }
        ins.finish().await.unwrap();
    };
    tokio::time::timeout(Duration::from_secs(120), run)
        .await
        .expect("the insert stalled");

    let mut count = Num::<u64>::new();
    let mut sel = conn
        .query("SELECT count() FROM chconn_test_soak")
        .select((&mut count,))
        .await
        .unwrap();
    assert!(sel.next().await.unwrap());
    assert_eq!(sel.columns().0.values(), &[BLOCKS * ROWS]);
    assert!(!sel.next().await.unwrap());
    drop(sel);
    conn.exec("DROP TABLE chconn_test_soak").await.unwrap();
}

#[tokio::test]
async fn select_null_and_empty_array() {
    let Some(mut conn) = connect().await else {
        return;
    };
    let mut sel = conn
        .query("SELECT NULL AS n, [] AS a")
        .select_any()
        .await
        .unwrap();
    assert!(sel.next().await.unwrap());
    let cols = sel.columns();
    let AnyColumn::Nullable(n) = &cols[0] else {
        panic!("n: {:?}", cols[0])
    };
    let n: &Nullable<AnyColumn> = n;
    assert_eq!(n.nulls().len(), 1);
    assert!(n.is_null(0));
    assert!(matches!(n.inner(), AnyColumn::Nothing(_)));
    let AnyColumn::Array(a) = &cols[1] else {
        panic!("a: {:?}", cols[1])
    };
    let a: &Array<AnyColumn> = a;
    assert_eq!(a.range(0), 0..0);
    assert!(matches!(a.inner(), AnyColumn::Nothing(_)));
    assert!(!sel.next().await.unwrap());
}

#[tokio::test]
async fn nested_and_geo_columns() {
    let Some(mut conn) = connect().await else {
        return;
    };
    // Nested is Array(Tuple(x, y)) once flattening is off.
    let mut sel = conn
        .query("SELECT CAST([(1,'a')] AS Nested(x UInt8, y String))")
        .setting("flatten_nested", 0)
        .select_any()
        .await
        .unwrap();
    assert_eq!(
        sel.schema().unwrap()[0].type_name,
        "Nested(x UInt8, y String)"
    );
    assert!(sel.next().await.unwrap());
    let AnyColumn::Array(a) = &sel.columns()[0] else {
        panic!("nested: {:?}", sel.columns()[0])
    };
    assert_eq!(a.range(0), 0..1);
    let AnyColumn::Tuple(t) = a.inner() else {
        panic!("nested inner: {:?}", a.inner())
    };
    let [AnyColumn::U8(x), AnyColumn::Str(y)] = &t.columns()[..] else {
        panic!("nested elements: {:?}", t.columns())
    };
    assert_eq!(x.values(), &[1]);
    assert_eq!(y.get(0), b"a");
    assert!(!sel.next().await.unwrap());
    drop(sel);

    let mut sel = conn
        .query("SELECT (1.5, 2.5)::Point, [[(0.,0.),(1.,1.)]]::Polygon")
        .select_any()
        .await
        .unwrap();
    assert!(sel.next().await.unwrap());
    let cols = sel.columns();
    let AnyColumn::Tuple(p) = &cols[0] else {
        panic!("point: {:?}", cols[0])
    };
    let [AnyColumn::F64(px), AnyColumn::F64(py)] = &p.columns()[..] else {
        panic!("point elements: {:?}", p.columns())
    };
    assert_eq!((px.values(), py.values()), (&[1.5][..], &[2.5][..]));
    let AnyColumn::Array(rings) = &cols[1] else {
        panic!("polygon: {:?}", cols[1])
    };
    assert_eq!(rings.range(0), 0..1);
    let AnyColumn::Array(points) = rings.inner() else {
        panic!("polygon ring: {:?}", rings.inner())
    };
    assert_eq!(points.range(0), 0..2);
    let AnyColumn::Tuple(pt) = points.inner() else {
        panic!("polygon point: {:?}", points.inner())
    };
    let [AnyColumn::F64(xs), AnyColumn::F64(ys)] = &pt.columns()[..] else {
        panic!("polygon point elements: {:?}", pt.columns())
    };
    assert_eq!(
        (xs.values(), ys.values()),
        (&[0.0, 1.0][..], &[0.0, 1.0][..])
    );
    assert!(!sel.next().await.unwrap());
}

#[tokio::test]
async fn tuple_unequal_elements_insert_is_usage() {
    use chconn::codec::column::Tuple;
    let Some(mut conn) = connect().await else {
        return;
    };
    conn.exec("DROP TABLE IF EXISTS chconn_test_tuple_unequal")
        .await
        .unwrap();
    conn.exec("CREATE TABLE chconn_test_tuple_unequal (t Tuple(UInt8, String)) ENGINE = Memory")
        .await
        .unwrap();
    let mut ins = conn
        .query("INSERT INTO chconn_test_tuple_unequal")
        .insert()
        .await
        .unwrap();
    let mut t = Tuple::new((Num::<u8>::new(), Str::new()));
    t.columns_mut().0.push(1);
    t.columns_mut().0.push(2);
    t.columns_mut().1.push_str("a");
    let e = ins.write(&(&mut t,)).await.unwrap_err();
    assert!(matches!(&e, Error::Usage(m) if m.contains('t')), "{e:?}");
    t.columns_mut().1.push_str("b");
    ins.write(&(&mut t,)).await.unwrap();
    ins.finish().await.unwrap();
    conn.exec("DROP TABLE chconn_test_tuple_unequal")
        .await
        .unwrap();
}

/// Map entries appended without closing a row are refused, not sent as
/// bytes the server reads as the next column and then waits past.
#[tokio::test]
async fn map_unclosed_row_insert_is_usage() {
    use chconn::codec::column::Map;
    let Some(mut conn) = connect().await else {
        return;
    };
    conn.exec("DROP TABLE IF EXISTS chconn_test_map_unclosed")
        .await
        .unwrap();
    conn.exec(
        "CREATE TABLE chconn_test_map_unclosed (m Map(UInt8, UInt8), x UInt8) ENGINE = Memory",
    )
    .await
    .unwrap();
    let mut ins = conn
        .query("INSERT INTO chconn_test_map_unclosed")
        .insert()
        .await
        .unwrap();
    let mut m = Map::new(Num::<u8>::new(), Num::<u8>::new());
    m.keys_mut().push(1);
    m.values_mut().push(2);
    m.push_row(1);
    m.keys_mut().push(9);
    m.values_mut().push(9);
    let mut x = Num::<u8>::new();
    x.push(5);
    let e = tokio::time::timeout(Duration::from_secs(10), async move {
        ins.write(&(&mut m, &mut x)).await?;
        ins.finish().await
    })
    .await
    .expect("the insert hung")
    .unwrap_err();
    assert!(
        matches!(&e, Error::Usage(m) if m.contains("column m ")),
        "{e:?}"
    );
    let Some(mut conn) = connect().await else {
        return;
    };
    conn.exec("DROP TABLE chconn_test_map_unclosed")
        .await
        .unwrap();
}

#[tokio::test]
async fn variant_type_order_matches_server() {
    use chconn::codec::types::parse;
    let allow = [
        "allow_suspicious_variant_types",
        "allow_experimental_variant_type",
    ];
    let Some(mut conn) = connect_with(&allow).await else {
        return;
    };
    conn.exec("DROP TABLE IF EXISTS chconn_test_variant_order")
        .await
        .unwrap();
    for t in [
        "Variant(Point, String, Int8)",
        "Variant(Ring, Array(UInt8))",
        "Variant(Array(Point), Array(Ring), Int8)",
        "Variant(Enum8('a' = 1, 'b' = -2), Enum8('b' = 1, 'a' = -2))",
        "Nullable(JSON)",
    ] {
        let made = conn
            .exec(&format!(
                "CREATE TABLE chconn_test_variant_order (c {t}) ENGINE = Memory"
            ))
            .await;
        match made {
            // 24.8 has no Nullable(JSON).
            Err(Error::Server(e)) if t == "Nullable(JSON)" && e.code == 43 => continue,
            r => r.unwrap(),
        }
        let mut sel = conn
            .query(
                "SELECT type FROM system.columns \
                 WHERE database = currentDatabase() AND table = 'chconn_test_variant_order'",
            )
            .select_any()
            .await
            .unwrap();
        assert!(sel.next().await.unwrap());
        let AnyColumn::Str(c) = &sel.columns()[0] else {
            panic!("type column: {:?}", sel.columns()[0])
        };
        let server = c.get_str(0).unwrap().to_string();
        assert!(!sel.next().await.unwrap());
        drop(sel);
        assert_eq!(parse(t).unwrap().to_string(), server, "{t}");
        conn.exec("DROP TABLE chconn_test_variant_order")
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn variant_roundtrip() {
    let Some(mut conn) = connect().await else {
        return;
    };
    // Settings go out as important, so a server that no longer knows this
    // one would reject it: set it only where it exists (it does on 26.x,
    // where Variant is no longer experimental).
    let mut sel = conn
        .query("SELECT count() FROM system.settings WHERE name = 'allow_experimental_variant_type'")
        .select_any()
        .await
        .unwrap();
    assert!(sel.next().await.unwrap());
    let AnyColumn::U64(n) = &sel.columns()[0] else {
        panic!("count: {:?}", sel.columns()[0])
    };
    let known = n.values()[0] == 1;
    fn exp(q: chconn::Query<'_>, known: bool) -> chconn::Query<'_> {
        if known {
            q.setting("allow_experimental_variant_type", 1)
        } else {
            q
        }
    }
    while sel.next().await.unwrap() {}
    drop(sel);
    conn.exec("DROP TABLE IF EXISTS chconn_test_variant")
        .await
        .unwrap();
    exp(
        conn.query(
            "CREATE TABLE chconn_test_variant (id UInt8, v Variant(Point, String, UInt64)) \
             ENGINE = Memory",
        ),
        known,
    )
    .exec()
    .await
    .unwrap();
    let mut ins = exp(conn.query("INSERT INTO chconn_test_variant"), known)
        .setting("async_insert", 0)
        .insert()
        .await
        .unwrap();
    let mut cols: Vec<AnyColumn> = ins
        .schema()
        .iter()
        .map(|h| AnyColumn::for_type(&h.ty).unwrap())
        .collect();
    {
        let [AnyColumn::U8(id), AnyColumn::Variant(v)] = &mut cols[..] else {
            panic!("columns: {cols:?}")
        };
        let point = |x: f64, y: f64| {
            move |c: &mut AnyColumn| {
                let AnyColumn::Tuple(t) = c else {
                    panic!("Point: {c:?}")
                };
                let [AnyColumn::F64(px), AnyColumn::F64(py)] = &mut t.columns_mut()[..] else {
                    panic!("Point elements")
                };
                px.push(x);
                py.push(y);
                Ok(())
            }
        };
        v.push("Point", point(1.5, 2.5)).unwrap();
        v.push_null();
        v.push("String", |c| {
            let AnyColumn::Str(s) = c else { panic!() };
            s.push_str("hi");
            Ok(())
        })
        .unwrap();
        v.push("UInt64", |c| {
            let AnyColumn::U64(n) = c else { panic!() };
            n.push(u64::MAX);
            Ok(())
        })
        .unwrap();
        v.push("Point", point(0.0, -1.0)).unwrap();
        (0..5).for_each(|i| id.push(i));
    }
    ins.write(&cols).await.unwrap();
    ins.finish().await.unwrap();

    let mut sel = exp(
        conn.query("SELECT v, toString(variantType(v)) FROM chconn_test_variant ORDER BY id"),
        known,
    )
    .select_any()
    .await
    .unwrap();
    assert!(sel.next().await.unwrap());
    let cols = sel.columns();
    let AnyColumn::Variant(v) = &cols[0] else {
        panic!("v: {:?}", cols[0])
    };
    let AnyColumn::Str(types) = &cols[1] else {
        panic!("types: {:?}", cols[1])
    };
    let types: Vec<_> = (0..5).map(|i| types.get_str(i).unwrap()).collect();
    assert_eq!(types, ["Point", "None", "String", "UInt64", "Point"]);
    let got: Vec<String> = (0..v.len())
        .map(|i| {
            let Some(d) = v.discriminator(i) else {
                return "NULL".into();
            };
            let o = v.offset(i);
            match v.variant(d) {
                AnyColumn::Tuple(t) => {
                    let [AnyColumn::F64(x), AnyColumn::F64(y)] = &t.columns()[..] else {
                        panic!("Point elements")
                    };
                    format!("({}, {})", x.values()[o], y.values()[o])
                }
                AnyColumn::Str(s) => s.get_str(o).unwrap().to_owned(),
                AnyColumn::U64(n) => n.values()[o].to_string(),
                c => panic!("member {c:?}"),
            }
        })
        .collect();
    assert_eq!(
        got,
        [
            "(1.5, 2.5)",
            "NULL",
            "hi",
            "18446744073709551615",
            "(0, -1)"
        ]
    );
    assert!(!sel.next().await.unwrap());
    drop(sel);
    conn.exec("DROP TABLE chconn_test_variant").await.unwrap();

    // A LowCardinality member, mixed with the other member and NULL.
    let t = "Variant(LowCardinality(String), UInt64)";
    let mut sel = exp(
        conn.query(&format!(
            "SELECT multiIf(number % 3 = 0, CAST(['a', 'b'][number % 2 + 1] AS {t}), \
             number % 3 = 1, CAST(number * 1000 AS {t}), CAST(NULL AS {t})) \
             FROM numbers(7) ORDER BY number"
        )),
        known,
    )
    .select_any()
    .await
    .unwrap();
    assert!(sel.next().await.unwrap());
    let AnyColumn::Variant(v) = &sel.columns()[0] else {
        panic!("v: {:?}", sel.columns()[0])
    };
    let got: Vec<String> = (0..v.len())
        .map(|i| {
            let Some(d) = v.discriminator(i) else {
                return "NULL".into();
            };
            let o = v.offset(i);
            match v.variant(d) {
                AnyColumn::LowCardinality(l) => {
                    let AnyColumn::Str(dict) = l.dict() else {
                        panic!("dictionary {:?}", l.dict())
                    };
                    dict.get_str(l.key(o)).unwrap().to_owned()
                }
                AnyColumn::U64(n) => n.values()[o].to_string(),
                c => panic!("member {c:?}"),
            }
        })
        .collect();
    assert_eq!(got, ["a", "1000", "NULL", "b", "4000", "NULL", "a"]);
    assert!(!sel.next().await.unwrap());
}

/// Row `i` of a Dynamic member or a decoded shared value, as text.
fn dyn_member_cell(c: &AnyColumn, i: usize) -> String {
    match c {
        AnyColumn::I64(n) => n.values()[i].to_string(),
        AnyColumn::Str(s) => s.get_str(i).unwrap().to_owned(),
        AnyColumn::Array(a) => {
            let AnyColumn::U8(n) = a.inner() else {
                panic!("array of {:?}", a.inner())
            };
            format!("{:?}", &n.values()[a.range(i)])
        }
        c => panic!("member {c:?}"),
    }
}

#[tokio::test]
async fn dynamic_roundtrip() {
    use chconn::codec::column::{DynValue, decode_shared};
    let Some(mut conn) = connect().await else {
        return;
    };
    // Set only where the server knows it, as for Variant.
    let mut sel = conn
        .query("SELECT count() FROM system.settings WHERE name = 'allow_experimental_dynamic_type'")
        .select_any()
        .await
        .unwrap();
    assert!(sel.next().await.unwrap());
    let AnyColumn::U64(n) = &sel.columns()[0] else {
        panic!("count: {:?}", sel.columns()[0])
    };
    let known = n.values()[0] == 1;
    fn exp(q: chconn::Query<'_>, known: bool) -> chconn::Query<'_> {
        if known {
            q.setting("allow_experimental_dynamic_type", 1)
        } else {
            q
        }
    }
    while sel.next().await.unwrap() {}
    drop(sel);
    conn.exec("DROP TABLE IF EXISTS chconn_test_dynamic")
        .await
        .unwrap();
    exp(
        conn.query("CREATE TABLE chconn_test_dynamic (id UInt8, d Dynamic) ENGINE = Memory"),
        known,
    )
    .exec()
    .await
    .unwrap();
    let mut ins = exp(conn.query("INSERT INTO chconn_test_dynamic"), known)
        .setting("async_insert", 0)
        .insert()
        .await
        .unwrap();
    let mut cols: Vec<AnyColumn> = ins
        .schema()
        .iter()
        .map(|h| AnyColumn::for_type(&h.ty).unwrap())
        .collect();
    {
        let [AnyColumn::U8(id), AnyColumn::Dynamic(d)] = &mut cols[..] else {
            panic!("columns: {cols:?}")
        };
        let int = |v: i64| {
            move |c: &mut AnyColumn| {
                let AnyColumn::I64(n) = c else { panic!() };
                n.push(v);
                Ok(())
            }
        };
        d.push("Int64", int(-7)).unwrap();
        d.push("String", |c| {
            let AnyColumn::Str(s) = c else { panic!() };
            s.push_str("hi");
            Ok(())
        })
        .unwrap();
        d.push_null();
        d.push("Array(UInt8)", |c| {
            let AnyColumn::Array(a) = c else { panic!() };
            a.push_with(|inner| {
                let AnyColumn::U8(n) = inner else { panic!() };
                n.extend_from_slice(&[1, 2, 3]);
            });
            Ok(())
        })
        .unwrap();
        d.push("Int64", int(i64::MAX)).unwrap();
        (0..5).for_each(|i| id.push(i));
    }
    ins.write(&cols).await.unwrap();
    ins.finish().await.unwrap();

    let want = [
        "Int64 -7",
        "String hi",
        "NULL",
        "Array(UInt8) [1, 2, 3]",
        "Int64 9223372036854775807",
    ];
    // As inserted, then as Dynamic(max_types=1): one type keeps a column of
    // its own, the others go to the shared variant.
    for (ty, shared_rows) in [("Dynamic", 0), ("Dynamic(max_types=1)", 2)] {
        let mut sel = exp(
            conn.query(&format!(
                "SELECT d::{ty}, CAST(dynamicType(d) AS String) FROM chconn_test_dynamic ORDER BY id"
            )),
            known,
        )
        .select_any()
        .await
        .unwrap();
        assert!(sel.next().await.unwrap());
        let cols = sel.columns();
        let AnyColumn::Dynamic(d) = &cols[0] else {
            panic!("d: {:?}", cols[0])
        };
        let AnyColumn::Str(types) = &cols[1] else {
            panic!("types: {:?}", cols[1])
        };
        let types: Vec<_> = (0..5).map(|i| types.get_str(i).unwrap()).collect();
        assert_eq!(
            types,
            ["Int64", "String", "None", "Array(UInt8)", "Int64"],
            "{ty}"
        );
        let mut shared = 0;
        let got: Vec<String> = (0..d.len())
            .map(|i| match d.get(i) {
                DynValue::Null => "NULL".into(),
                DynValue::Typed { ty, col, row } => format!("{ty} {}", dyn_member_cell(col, row)),
                DynValue::Shared(b) => {
                    shared += 1;
                    let (ty, col) = decode_shared(b).unwrap();
                    assert_eq!(col.len(), 1);
                    format!("{ty} {}", dyn_member_cell(&col, 0))
                }
                v => panic!("{v:?}"),
            })
            .collect();
        assert_eq!(got, want, "{ty}");
        assert_eq!(shared, shared_rows, "{ty}");
        assert!(!sel.next().await.unwrap());
    }
    conn.exec("DROP TABLE chconn_test_dynamic").await.unwrap();
}

/// A JSON row's values of the types `json_roundtrip` uses: each path with a
/// value, sorted, as `path: type value`; with how many came from shared data.
fn json_row(j: &chconn::codec::column::Json, i: usize) -> (String, usize) {
    use chconn::codec::column::{JsonValue, decode_shared};
    fn cell(c: &AnyColumn, i: usize) -> String {
        match c {
            AnyColumn::I64(n) => n.values()[i].to_string(),
            AnyColumn::U32(n) => n.values()[i].to_string(),
            AnyColumn::Str(s) => s.get_str(i).unwrap().to_owned(),
            AnyColumn::Nullable(n) if n.is_null(i) => "NULL".into(),
            AnyColumn::Nullable(n) => cell(n.inner(), i),
            AnyColumn::Array(a) => {
                let v: Vec<String> = a.range(i).map(|j| cell(a.inner(), j)).collect();
                format!("[{}]", v.join(", "))
            }
            c => panic!("value {c:?}"),
        }
    }
    let mut paths: Vec<String> = j.paths().map(String::from).collect();
    paths.extend(
        j.shared(i)
            .map(|(p, _)| String::from_utf8(p.to_vec()).unwrap()),
    );
    paths.sort();
    let mut shared = 0;
    let cells: Vec<String> = paths
        .iter()
        .filter_map(|p| match j.get(p, i) {
            JsonValue::Null => None,
            JsonValue::Typed { ty, col, row } => Some(format!("{p}: {ty} {}", cell(col, row))),
            JsonValue::Shared(b) => {
                shared += 1;
                let (ty, col) = decode_shared(b).unwrap();
                assert_eq!(col.len(), 1);
                Some(format!("{p}: {ty} {}", cell(&col, 0)))
            }
            v => panic!("{v:?}"),
        })
        .collect();
    (format!("{{{}}}", cells.join(", ")), shared)
}

/// Whether the server has the setting that allows JSON, to set it only there,
/// as for Variant and Dynamic.
async fn knows_json_setting(conn: &mut chconn::Conn) -> bool {
    let mut sel = conn
        .query("SELECT count() FROM system.settings WHERE name = 'allow_experimental_json_type'")
        .select_any()
        .await
        .unwrap();
    assert!(sel.next().await.unwrap());
    let AnyColumn::U64(n) = &sel.columns()[0] else {
        panic!("count: {:?}", sel.columns()[0])
    };
    let known = n.values()[0] == 1;
    while sel.next().await.unwrap() {}
    known
}

fn allow_json(q: chconn::Query<'_>, known: bool) -> chconn::Query<'_> {
    if known {
        q.setting("allow_experimental_json_type", 1)
    } else {
        q
    }
}

#[tokio::test]
async fn json_roundtrip() {
    let Some(mut conn) = connect().await else {
        return;
    };
    let known = knows_json_setting(&mut conn).await;
    conn.exec("DROP TABLE IF EXISTS chconn_test_json")
        .await
        .unwrap();
    allow_json(
        conn.query("CREATE TABLE chconn_test_json (id UInt8, j JSON(a.b UInt32)) ENGINE = Memory"),
        known,
    )
    .exec()
    .await
    .unwrap();
    let mut ins = allow_json(conn.query("INSERT INTO chconn_test_json"), known)
        .setting("async_insert", 0)
        .insert()
        .await
        .unwrap();
    let mut cols: Vec<AnyColumn> = ins
        .schema()
        .iter()
        .map(|h| AnyColumn::for_type(&h.ty).unwrap())
        .collect();
    {
        let [AnyColumn::U8(id), AnyColumn::Json(j)] = &mut cols[..] else {
            panic!("columns: {cols:?}")
        };
        let ab = |v: u32| {
            move |c: &mut AnyColumn| {
                let AnyColumn::U32(n) = c else { panic!() };
                n.push(v);
                Ok(())
            }
        };
        let int = |v: i64| {
            move |c: &mut AnyColumn| {
                let AnyColumn::I64(n) = c else { panic!() };
                n.push(v);
                Ok(())
            }
        };
        let s = |v: &'static str| {
            move |c: &mut AnyColumn| {
                let AnyColumn::Str(s) = c else { panic!() };
                s.push_str(v);
                Ok(())
            }
        };
        let arr = |v: &'static [i64]| {
            move |c: &mut AnyColumn| {
                let AnyColumn::Array(a) = c else { panic!() };
                a.push_with(|c| {
                    let AnyColumn::I64(n) = c else { panic!() };
                    n.extend_from_slice(v);
                });
                Ok(())
            }
        };
        j.push_row(|r| {
            r.typed("a.b", ab(1))?;
            r.dynamic("x", "Int64", int(-7))?;
            r.dynamic("s", "String", s("one"))?;
            r.dynamic("arr", "Array(Int64)", arr(&[1, 2]))
        })
        .unwrap();
        // No x.
        j.push_row(|r| {
            r.typed("a.b", ab(2))?;
            r.dynamic("s", "String", s("two"))
        })
        .unwrap();
        // {}
        j.push_row(|_| Ok(())).unwrap();
        j.push_row(|r| {
            r.dynamic("arr", "Array(Int64)", arr(&[]))?;
            r.dynamic("x", "Int64", int(i64::MAX))
        })
        .unwrap();
        (0..4).for_each(|i| id.push(i));
    }
    ins.write(&cols).await.unwrap();
    ins.finish().await.unwrap();

    let want = [
        "{a.b: UInt32 1, arr: Array(Int64) [1, 2], s: String one, x: Int64 -7}",
        "{a.b: UInt32 2, s: String two}",
        "{a.b: UInt32 0}",
        "{a.b: UInt32 0, arr: Array(Int64) [], x: Int64 9223372036854775807}",
    ];
    // As inserted, then with one dynamic path, which puts the others in
    // shared data.
    for (ty, min_shared) in [
        ("JSON(a.b UInt32)", 0),
        ("JSON(max_dynamic_paths=1, a.b UInt32)", 1),
    ] {
        let sel = allow_json(
            conn.query(&format!(
                "SELECT j2, CAST(dynamicType(j2.arr) AS String) \
                 FROM (SELECT id, j::{ty} AS j2 FROM chconn_test_json) ORDER BY id"
            )),
            known,
        )
        .select_any()
        .await;
        let mut sel = match sel {
            // 24.8 casts only a String to JSON.
            Err(Error::Server(e)) if min_shared > 0 && e.code == 53 => continue,
            r => r.unwrap(),
        };
        assert!(sel.next().await.unwrap());
        let AnyColumn::Json(j) = &sel.columns()[0] else {
            panic!("j: {:?}", sel.columns()[0])
        };
        // The server's own type for arr: a cast to other JSON settings makes
        // it Array(Nullable(Int64)).
        let AnyColumn::Str(arr) = &sel.columns()[1] else {
            panic!("arr: {:?}", sel.columns()[1])
        };
        let arr_ty = arr.get_str(0).unwrap();
        assert_eq!(arr.get_str(3).unwrap(), arr_ty);
        let want = want.map(|w| w.replace("Array(Int64)", arr_ty));
        assert_eq!(
            j.paths().count(),
            if min_shared == 0 { 4 } else { 2 },
            "{ty}"
        );
        let mut shared = 0;
        let got: Vec<String> = (0..j.len())
            .map(|i| {
                let (row, n) = json_row(j, i);
                shared += n;
                row
            })
            .collect();
        assert_eq!(got, want, "{ty}");
        if min_shared == 0 {
            assert_eq!(shared, 0, "{ty}");
        } else {
            assert!(shared >= min_shared, "{ty}: {shared} shared values");
        }
        assert!(!sel.next().await.unwrap());
    }
    conn.exec("DROP TABLE chconn_test_json").await.unwrap();
}

/// The server names a shared `Decimal` value's width by its precision: a
/// `Decimal32` tag for up to 9 digits, `Decimal64` for up to 18, and so on.
#[tokio::test]
async fn shared_decimal_tag_follows_its_precision() {
    use chconn::codec::column::{DynValue, decode_shared};
    use chconn::codec::types::ChType;
    let Some(mut conn) = connect_with(&["allow_experimental_dynamic_type"]).await else {
        return;
    };
    for (p, tag) in [
        (2, 0x19),
        (9, 0x19),
        (10, 0x1a),
        (18, 0x1a),
        (19, 0x1b),
        (38, 0x1b),
        (39, 0x1c),
        (76, 0x1c),
    ] {
        let sql = format!(
            "SELECT CAST(toDecimal256('-1.25', 2)::Decimal({p}, 2) AS Dynamic(max_types=0)) AS d"
        );
        let mut sel = conn.query(&sql).select_any().await.unwrap();
        assert!(sel.next().await.unwrap());
        let AnyColumn::Dynamic(d) = &sel.columns()[0] else {
            panic!("{sql}: not a Dynamic column")
        };
        let DynValue::Shared(b) = d.get(0) else {
            panic!("{sql}: not a shared value")
        };
        assert_eq!((b[0], b[2]), (tag, 2), "{sql}");
        // 24.8 gives the most digits of the size.
        let most = [9, 18, 38, 76][usize::from(tag - 0x19)];
        assert!(b[1] == p || b[1] == most, "{sql}: {}", b[1]);
        let (t, col) = decode_shared(b).unwrap();
        assert_eq!(t, ChType::Decimal(b[1], 2), "{sql}");
        let v = match &col {
            AnyColumn::I32(n) => i128::from(n.values()[0]),
            AnyColumn::I64(n) => i128::from(n.values()[0]),
            AnyColumn::I128(n) => n.values()[0],
            AnyColumn::I256(n) => i128::try_from(n.values()[0]).unwrap(),
            c => panic!("{sql}: {c:?}"),
        };
        assert_eq!(v, -125, "{sql}");
        while sel.next().await.unwrap() {}
    }
}

/// A `LowCardinality(Nullable(String))` column built from the insert header
/// with `AnyColumn::for_type`, filled by `push_bytes` and `push_null`.
#[tokio::test]
async fn insert_lowcard_nullable_through_any_column() {
    let Some(mut conn) = connect().await else {
        return;
    };
    conn.exec("DROP TABLE IF EXISTS chconn_test_lc_any")
        .await
        .unwrap();
    conn.exec(
        "CREATE TABLE chconn_test_lc_any (id UInt8, s LowCardinality(Nullable(String))) \
         ENGINE = Memory",
    )
    .await
    .unwrap();
    let mut ins = conn
        .query("INSERT INTO chconn_test_lc_any")
        .insert()
        .await
        .unwrap();
    let mut cols: Vec<AnyColumn> = ins
        .schema()
        .iter()
        .map(|h| AnyColumn::for_type(&h.ty).unwrap())
        .collect();
    {
        let [AnyColumn::U8(id), AnyColumn::LowCardinality(s)] = &mut cols[..] else {
            panic!("columns: {cols:?}")
        };
        for (i, v) in [Some("a"), None, Some("b"), Some("a"), None]
            .into_iter()
            .enumerate()
        {
            id.push(i as u8);
            match v {
                Some(v) => assert!(s.push_bytes(v.as_bytes())),
                None => assert!(s.push_null()),
            }
        }
    }
    ins.write(&cols).await.unwrap();
    ins.finish().await.unwrap();

    let mut s = Str::new();
    let mut sel = conn
        .query("SELECT CAST(ifNull(s, '<null>') AS String) FROM chconn_test_lc_any ORDER BY id")
        .select((&mut s,))
        .await
        .unwrap();
    assert!(sel.next().await.unwrap());
    let got: Vec<_> = sel.columns().0.iter().collect();
    assert_eq!(got, [&b"a"[..], b"<null>", b"b", b"a", b"<null>"]);
    assert!(!sel.next().await.unwrap());
    drop(sel);
    conn.exec("DROP TABLE chconn_test_lc_any").await.unwrap();
}

/// How many queries with `id` the server is running.
async fn running(conn: &mut Conn, id: &str) -> u64 {
    let mut n = Num::<u64>::new();
    let mut sel = conn
        .query(&format!(
            "SELECT count() FROM system.processes WHERE query_id = '{id}'"
        ))
        .select((&mut n,))
        .await
        .unwrap();
    assert!(sel.next().await.unwrap());
    sel.columns().0.values()[0]
}

/// `settle` cancels a dropped select at once: the server stops running it
/// before the connection's next query.
#[tokio::test]
async fn settle_cancels_dropped_select_now() {
    let Some(mut conn) = connect().await else {
        return;
    };
    let mut other = connect().await.unwrap();
    let id = uuid_crate::Uuid::new_v4().to_string();
    let mut n = Num::<u64>::new();
    let mut sel = conn
        .query("SELECT number FROM system.numbers")
        .query_id(&id)
        .setting("max_block_size", 1000)
        .select((&mut n,))
        .await
        .unwrap();
    assert!(sel.next().await.unwrap());
    drop(sel);
    if !over_http() {
        assert_eq!(running(&mut other, &id).await, 1);
    }
    conn.settle().await.unwrap();
    assert!(!conn.is_broken());
    // The server unregisters a cancelled query shortly after its end.
    let mut left = false;
    for _ in 0..50 {
        if running(&mut other, &id).await == 0 {
            left = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(left, "the query is still running");
    // Settling an idle connection does nothing.
    conn.settle().await.unwrap();
    assert_select_42(&mut conn).await;
}

/// `settle` cancels a dropped insert and leaves the connection usable.
#[tokio::test]
async fn settle_after_dropped_insert() {
    let Some(mut conn) = connect().await else {
        return;
    };
    conn.exec("DROP TABLE IF EXISTS chconn_test_settle_insert")
        .await
        .unwrap();
    conn.exec("CREATE TABLE chconn_test_settle_insert (id UInt64) ENGINE = Memory")
        .await
        .unwrap();
    let mut ins = conn
        .query("INSERT INTO chconn_test_settle_insert")
        .insert()
        .await
        .unwrap();
    let mut id = Num::<u64>::new();
    id.push(1);
    ins.write(&(&mut id,)).await.unwrap();
    drop(ins);
    conn.settle().await.unwrap();
    assert!(!conn.is_broken());
    assert_select_42(&mut conn).await;
    conn.exec("DROP TABLE chconn_test_settle_insert")
        .await
        .unwrap();
}

/// A Variant's members stay in the server's order, which follows the names as
/// that server writes them: some plain Tuple names in quotes (which ones
/// depends on the version), and `Nested` as itself.
#[tokio::test]
async fn variant_members_keep_the_server_order() {
    use chconn::codec::column::{DynValue, decode_shared};
    use chconn::codec::types::{ChType, parse};
    /// Row `i` of `col`, a Variant or an Array of one: its member's type and
    /// value, a UInt8 alone or in a Tuple or Nested.
    fn member(ty: &ChType, col: &AnyColumn, i: usize) -> (ChType, u8) {
        match (ty, col) {
            (ChType::Array(ty), AnyColumn::Array(a)) => member(ty, a.inner(), a.range(i).start),
            (ChType::Variant(types), AnyColumn::Variant(v)) => {
                let d = v.discriminator(i).unwrap();
                let mut col = v.variant(d);
                let mut i = v.offset(i);
                loop {
                    match col {
                        AnyColumn::Array(a) => (i, col) = (a.range(i).start, a.inner()),
                        AnyColumn::Tuple(t) => col = &t.columns()[0],
                        AnyColumn::U8(n) => return (types[usize::from(d)].clone(), n.values()[i]),
                        c => panic!("member {c:?}"),
                    }
                }
            }
            (t, c) => panic!("{t}: {c:?}"),
        }
    }
    fn push(c: &mut AnyColumn, x: u8) {
        match c {
            AnyColumn::Array(a) => _ = a.push_with(|c| push(c, x)),
            AnyColumn::Tuple(t) => push(&mut t.columns_mut()[0], x),
            AnyColumn::U8(n) => n.push(x),
            c => panic!("member {c:?}"),
        }
    }
    let allow = [
        "allow_suspicious_variant_types",
        "allow_experimental_variant_type",
        "allow_experimental_dynamic_type",
    ];
    let Some(mut conn) = connect_with(&allow).await else {
        return;
    };
    let cases: [&[&str]; 3] = [
        &["Tuple(a UInt8)", "Tuple(`table` UInt8)"],
        &[
            "Tuple(z UInt8)",
            "Tuple(`from` UInt8)",
            "Tuple(`Values` UInt8)",
            "Tuple(Z UInt8)",
            "Tuple(`all` UInt8)",
        ],
        &["Nested(a UInt8)", "UInt8", "Tuple(`distinct` UInt8)"],
    ];
    for members in cases {
        let variant = format!("Variant({})", members.join(", "));
        conn.exec("DROP TABLE IF EXISTS chconn_test_member_order")
            .await
            .unwrap();
        conn.exec(&format!(
            "CREATE TABLE chconn_test_member_order (id UInt8, v {variant}) ENGINE = Memory"
        ))
        .await
        .unwrap();
        for (i, m) in members.iter().enumerate() {
            // 24.8 puts a constant in the wrong member.
            let value = match m {
                m if m.starts_with("Nested") => format!("[tuple(materialize({i}))]"),
                m if m.starts_with("Tuple") => format!("tuple(materialize({i}))"),
                _ => i.to_string(),
            };
            conn.exec(&format!(
                "INSERT INTO chconn_test_member_order \
                 SELECT {i}, CAST(CAST({value}, '{m}'), '{variant}')"
            ))
            .await
            .unwrap();
        }
        // Back in through the client, by the members' names.
        let mut ins = conn
            .query("INSERT INTO chconn_test_member_order")
            .insert()
            .await
            .unwrap();
        let mut cols: Vec<AnyColumn> = ins
            .schema()
            .iter()
            .map(|h| AnyColumn::for_type(&h.ty).unwrap())
            .collect();
        let [AnyColumn::U8(id), AnyColumn::Variant(v)] = &mut cols[..] else {
            panic!("{cols:?}")
        };
        for (i, m) in (0u8..).zip(members) {
            id.push(100 + i);
            v.push(&parse(m).unwrap().to_string(), |c| {
                push(c, i);
                Ok(())
            })
            .unwrap();
        }
        ins.write(&cols).await.unwrap();
        ins.finish().await.unwrap();

        let sql = "SELECT v, [v], toString(variantType(v)), CAST([v], 'Dynamic'), \
                   CAST([v], 'Dynamic(max_types=0)') \
                   FROM chconn_test_member_order ORDER BY id SETTINGS max_threads = 1";
        let mut sel = conn.query(sql).select_any().await.unwrap();
        let mut row = 0;
        while sel.next().await.unwrap() {
            let schema = sel.schema().unwrap().to_vec();
            let cols = sel.columns();
            for i in 0..cols[0].len() {
                let want = (
                    parse(members[row % members.len()]).unwrap(),
                    (row % members.len()) as u8,
                );
                let AnyColumn::Str(server) = &cols[2] else {
                    panic!("{:?}", cols[2])
                };
                let server = parse(server.get_str(i).unwrap()).unwrap();
                assert_eq!(server, want.0, "{variant}, row {row}");
                assert_eq!(member(&schema[0].ty, &cols[0], i), want, "{variant}");
                assert_eq!(member(&schema[1].ty, &cols[1], i), want, "{variant}");
                for c in &cols[3..] {
                    let AnyColumn::Dynamic(d) = c else {
                        panic!("{c:?}")
                    };
                    let got = match d.get(i) {
                        DynValue::Typed { ty, col, row } => member(ty, col, row),
                        DynValue::Shared(b) => {
                            let (ty, col) = decode_shared(b).unwrap();
                            member(&ty, &col, 0)
                        }
                        v => panic!("{v:?}"),
                    };
                    assert_eq!(got, want, "{variant} in a Dynamic");
                }
                row += 1;
            }
        }
        assert_eq!(row, 2 * members.len());
    }
    conn.exec("DROP TABLE chconn_test_member_order")
        .await
        .unwrap();
}

/// Types whose names the versions spell, and so order, differently: their
/// values go to a Dynamic's shared variant, which has no order.
#[tokio::test]
async fn dynamic_types_that_versions_order_differently() {
    use chconn::codec::column::{DynValue, decode_shared};
    use chconn::codec::types::parse;
    /// The UInt8 in row `i`.
    fn last(c: &AnyColumn, i: usize) -> u8 {
        match c {
            AnyColumn::Array(a) => last(a.inner(), a.range(i).start),
            AnyColumn::Variant(v) => last(v.variant(v.discriminator(i).unwrap()), v.offset(i)),
            AnyColumn::Tuple(t) => last(&t.columns()[0], i),
            AnyColumn::U8(n) => n.values()[i],
            c => panic!("{c:?}"),
        }
    }
    fn push(c: &mut AnyColumn, x: u8) {
        match c {
            AnyColumn::Array(a) => _ = a.push_with(|c| push(c, x)),
            AnyColumn::Variant(v) => v
                .push("Tuple(from UInt8)", |c| {
                    push(c, x);
                    Ok(())
                })
                .unwrap(),
            AnyColumn::Tuple(t) => push(&mut t.columns_mut()[0], x),
            AnyColumn::U8(n) => n.push(x),
            c => panic!("{c:?}"),
        }
    }
    let allow = [
        "allow_experimental_variant_type",
        "allow_experimental_dynamic_type",
    ];
    let Some(mut conn) = connect_with(&allow).await else {
        return;
    };
    let cases: [&[&str]; 6] = [
        &["Tuple(from UInt8)", "Tuple(a UInt8)"],
        &["Tuple(a UInt8)", "Tuple(from UInt8)"],
        &[
            "Tuple(`select` UInt8)",
            "Tuple(a UInt8)",
            "Tuple(FROM UInt8)",
        ],
        &["Tuple(z Tuple(a UInt8))", "Tuple(z Tuple(Values UInt8))"],
        &[
            "Array(Variant(Tuple(from UInt8), String))",
            "Array(Tuple(a UInt8))",
        ],
        &["Tuple(from UInt8)"],
    ];
    for types in cases {
        conn.exec("DROP TABLE IF EXISTS chconn_test_dynamic_order")
            .await
            .unwrap();
        conn.exec("CREATE TABLE chconn_test_dynamic_order (id UInt8, v Dynamic) ENGINE = Memory")
            .await
            .unwrap();
        let mut ins = conn
            .query("INSERT INTO chconn_test_dynamic_order")
            .insert()
            .await
            .unwrap();
        let mut cols: Vec<AnyColumn> = ins
            .schema()
            .iter()
            .map(|h| AnyColumn::for_type(&h.ty).unwrap())
            .collect();
        let [AnyColumn::U8(id), AnyColumn::Dynamic(d)] = &mut cols[..] else {
            panic!("{cols:?}")
        };
        let rows = 2 * types.len();
        for (i, t) in (0u8..).zip(types.iter().cycle().take(rows)) {
            id.push(i);
            d.push(t, |c| {
                push(c, i);
                Ok(())
            })
            .unwrap();
        }
        ins.write(&cols).await.unwrap();
        ins.finish().await.unwrap();

        let mut sel = conn
            .query(
                "SELECT CAST(dynamicType(v), 'String'), toString(v), v \
                 FROM chconn_test_dynamic_order ORDER BY id",
            )
            .select_any()
            .await
            .unwrap();
        let mut row = 0;
        while sel.next().await.unwrap() {
            let [AnyColumn::Str(ty), AnyColumn::Str(v), AnyColumn::Dynamic(d)] = &sel.columns()[..]
            else {
                panic!("{:?}", sel.columns())
            };
            for i in 0..ty.len() {
                let t = types[row % types.len()];
                let got = parse(ty.get_str(i).unwrap()).unwrap();
                assert_eq!(got, parse(t).unwrap(), "{types:?}, row {row}");
                let digits = v.get_str(i).unwrap().replace(['(', ')', '[', ']'], "");
                assert_eq!(digits, row.to_string(), "{types:?}, row {row}");
                let (got, x) = match d.get(i) {
                    DynValue::Typed { ty, col, row } => (ty.clone(), last(col, row)),
                    DynValue::Shared(b) => {
                        let (ty, col) = decode_shared(b).unwrap();
                        let x = last(&col, 0);
                        (ty, x)
                    }
                    v => panic!("{v:?}"),
                };
                assert_eq!(got, parse(t).unwrap(), "{types:?}, row {row}");
                assert_eq!(usize::from(x), row, "{types:?}");
                row += 1;
            }
        }
        assert_eq!(row, rows);
    }
    conn.exec("DROP TABLE chconn_test_dynamic_order")
        .await
        .unwrap();
}

/// The typed Enum paths that a JSON row lacks, against the server's own row.
#[tokio::test]
async fn json_enum_defaults_match_the_server() {
    let Some(mut conn) = connect().await else {
        return;
    };
    let table = "chconn_test_enum_default";
    conn.exec(&format!("DROP TABLE IF EXISTS {table}"))
        .await
        .unwrap();
    let e = "Enum8('b' = 2, 'a' = 1)";
    let known = knows_json_setting(&mut conn).await;
    let create = format!(
        "CREATE TABLE {table} (j JSON(e {e}, t Tuple({e}, UInt8), u Nullable({e}), \
         n.e Enum16('a' = 3, 'z' = 0, 'b' = -2), j JSON(e {e}))) ENGINE = Memory"
    );
    allow_json(conn.query(&create), known).exec().await.unwrap();
    let mut ins = conn
        .query(&format!("INSERT INTO {table}"))
        .setting("async_insert", 0)
        .insert()
        .await
        .unwrap();
    let mut col = AnyColumn::for_type(&ins.schema()[0].ty).unwrap();
    let AnyColumn::Json(j) = &mut col else {
        panic!("{col:?}")
    };
    j.push_row(|_| Ok(())).unwrap();
    ins.write(&vec![col]).await.unwrap();
    ins.finish().await.unwrap();
    // For an absent j, servers before 26.8 write a 0 for its Enum, which they
    // cannot read again.
    conn.exec(&format!("INSERT INTO {table} VALUES ('{{\"j\": {{}}}}')"))
        .await
        .unwrap();

    let mut text = Str::new();
    let mut sel = conn
        .query(&format!("SELECT toString(j) FROM {table}"))
        .select((&mut text,))
        .await
        .unwrap();
    let mut rows = Vec::new();
    while sel.next().await.unwrap() {
        let c = &sel.columns().0;
        rows.extend((0..c.len()).map(|i| c.get_str(i).unwrap().to_string()));
    }
    drop(sel);
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0], rows[1]);
    assert!(rows[0].contains("\"a\""), "{}", rows[0]);
    conn.exec(&format!("DROP TABLE {table}")).await.unwrap();
}

/// Appends a row to `c`, a column of type `ty`, with `x` wherever the type has
/// an Enum.
fn push_enum(c: &mut AnyColumn, ty: &ChType, x: i16) {
    match (c, ty) {
        (AnyColumn::I8(c), _) => c.push(x as i8),
        (AnyColumn::I16(c), _) => c.push(x),
        (AnyColumn::Nullable(c), ChType::Nullable(t)) => c.push_with(|c| push_enum(c, t, x)),
        (AnyColumn::Array(c), ChType::Array(t)) => {
            c.push_with(|c| push_enum(c, t, x));
        }
        (AnyColumn::Map(c), ChType::Map(k, v)) => {
            push_enum(c.keys_mut(), k, x);
            push_enum(c.values_mut(), v, x);
            c.push_row(1);
        }
        (AnyColumn::Tuple(c), ChType::Tuple(v)) => {
            for (c, (_, t)) in c.columns_mut().iter_mut().zip(v) {
                push_enum(c, t, x);
            }
        }
        (AnyColumn::Variant(c), ChType::Variant(v)) => {
            let t = v.iter().find(|t| t.to_string().contains("Enum")).unwrap();
            c.push(&t.to_string(), |c| {
                push_enum(c, t, x);
                Ok(())
            })
            .unwrap();
        }
        (AnyColumn::Dynamic(c), _) => {
            c.push("Enum8('a' = 1, 'b' = -2)", |c| {
                push_enum(c, &ChType::Int8, x);
                Ok(())
            })
            .unwrap();
        }
        (AnyColumn::Json(c), _) => {
            let put = |c: &mut AnyColumn| {
                push_enum(c, &ChType::Int8, x);
                Ok(())
            };
            c.push_row(|r| r.typed("e", put)).unwrap();
        }
        (AnyColumn::Str(c), _) => c.push(b"s"),
        (c, t) => panic!("{t}: {}", c.type_name()),
    }
}

/// A number that an Enum does not have would be stored and then fail every
/// read of its row. The block with it is refused and the insert goes on.
#[tokio::test]
async fn numbers_an_enum_does_not_have_are_refused() {
    let Some(mut conn) = connect().await else {
        return;
    };
    let table = "chconn_test_enum_number";
    let known = knows_json_setting(&mut conn).await;
    let e = "Enum8('a' = 1, 'b' = -2)";
    let types = [
        e.to_string(),
        "Enum16('a' = 1, 'b' = -2, 'c' = 1000)".into(),
        format!("Nullable({e})"),
        format!("Array({e})"),
        format!("Array(Array(Nullable({e})))"),
        format!("Map(String, {e})"),
        format!("Map({e}, String)"),
        format!("Tuple(String, {e})"),
        format!("Variant({e}, Array(String))"),
        "SimpleAggregateFunction(any, Enum8('a' = 1, 'b' = -2))".into(),
        "Dynamic".into(),
        format!("JSON(e {e})"),
    ];
    for ty in types {
        conn.exec(&format!("DROP TABLE IF EXISTS {table}"))
            .await
            .unwrap();
        let create = format!("CREATE TABLE {table} (v {ty}) ENGINE = Memory");
        allow_json(conn.query(&create), known)
            .setting("allow_experimental_variant_type", 1)
            .setting("allow_experimental_dynamic_type", 1)
            .exec()
            .await
            .unwrap();
        let mut ins = conn
            .query(&format!("INSERT INTO {table}"))
            .setting("async_insert", 0)
            .insert()
            .await
            .unwrap();
        let t = ins.schema()[0].ty.clone();
        for bad in [5, -1, 0] {
            let mut c = AnyColumn::for_type(&t).unwrap();
            for x in [1, -2, bad, 1] {
                push_enum(&mut c, &t, x);
            }
            let r = ins.write(&vec![c]).await;
            let Err(Error::Schema { column, got, .. }) = r else {
                panic!("{ty}: {bad}: {r:?}")
            };
            assert_eq!(column, "v", "{ty}");
            let want = format!("{bad} in row 2, not a value of Enum");
            assert!(got.starts_with(&want), "{ty}: {got}");
        }
        let mut c = AnyColumn::for_type(&t).unwrap();
        push_enum(&mut c, &t, 1);
        push_enum(&mut c, &t, -2);
        let mut rows = 2;
        if let AnyColumn::Nullable(c) = &mut c {
            // Nothing reads the number under a NULL.
            c.push_null();
            let AnyColumn::I8(n) = c.inner_mut() else {
                panic!()
            };
            n.values_mut()[2] = 5;
            rows = 3;
        }
        ins.write(&vec![c]).await.unwrap();
        ins.finish().await.unwrap();

        let mut text = Str::new();
        let sql = format!("SELECT ifNull(toString(v), 'NULL') FROM {table}");
        let mut sel = conn.query(&sql).select((&mut text,)).await.unwrap();
        let mut got = 0;
        while sel.next().await.unwrap() {
            got += sel.columns().0.len();
        }
        drop(sel);
        assert_eq!(got, rows, "{ty}");
    }
    conn.exec(&format!("DROP TABLE {table}")).await.unwrap();
}

/// The ways to write an INSERT: names in quotes, comments, a list of columns,
/// settings and parameters.
#[tokio::test]
async fn insert_statements() {
    let Some(mut conn) = connect().await else {
        return;
    };
    let name = "chconn_test_statements";
    conn.exec(&format!("DROP TABLE IF EXISTS {name}"))
        .await
        .unwrap();
    conn.exec(&format!(
        "CREATE TABLE {name} (`VALUES` UInt64, `it``s` UInt64, n Nested(k UInt64), \
         m UInt64 MATERIALIZED 1, a UInt64 ALIAS 2) ENGINE = Memory"
    ))
    .await
    .unwrap();
    let mut n = Num::<u64>::new();
    n.push(7);
    for sql in [
        format!("insert into {name} (`VALUES`)values"),
        format!("/* INSERT */ INSERT INTO\n `{name}` (\n\"it`s\" -- VALUES )\n) VALUES "),
        format!(
            "INSERT INTO TABLE default . {name} (`it``s`) \
             SETTINGS max_threads = 1, log_comment = 'VALUES (1)' VALUES"
        ),
        "INSERT INTO {t:Identifier} (`VALUES`) VALUES".to_string(),
    ] {
        let q = conn.query(&sql).param("t", name);
        let mut ins = q.insert().await.unwrap_or_else(|e| panic!("{sql}: {e}"));
        ins.write(&(&mut n,)).await.unwrap();
        ins.finish().await.unwrap();
    }
    let mut list = Array::new(Num::<u64>::new());
    list.push_with(|c| {
        c.push(1);
        c.push(2);
    });
    let sql = format!("INSERT INTO {name} (n.k) VALUES");
    let mut ins = conn.query(&sql).insert().await.unwrap();
    ins.write(&(&mut list,)).await.unwrap();
    ins.finish().await.unwrap();
    // Without a list, the columns are those that an insert can fill.
    let mut three = Num::<u64>::new();
    three.push(3);
    let mut ins = conn
        .query(&format!("INSERT INTO {name}"))
        .insert()
        .await
        .unwrap();
    ins.write(&(&mut n, &mut three, &mut list)).await.unwrap();
    ins.finish().await.unwrap();

    let (mut rows, mut sum) = (Num::<u64>::new(), Num::<u64>::new());
    let sql = format!("SELECT count(), sum(`VALUES` + `it``s` + length(n.k)) FROM {name}");
    let mut sel = conn
        .query(&sql)
        .select((&mut rows, &mut sum))
        .await
        .unwrap();
    assert!(sel.next().await.unwrap());
    assert_eq!(sel.columns().0.values(), &[6]);
    assert_eq!(sel.columns().1.values(), &[4 * 7 + 2 + 7 + 3 + 2]);
    drop(sel);
    let sql = format!("INSERT INTO {name} (no_such_column)");
    let e = conn.query(&sql).insert().await.err().unwrap();
    assert!(
        matches!(e, Error::Server(_) | Error::Schema { .. }),
        "{e:?}"
    );
    let e = conn
        .query("INSERT INTO chconn_no_such_table")
        .insert()
        .await;
    assert!(matches!(e.err(), Some(Error::Server(e)) if e.code == 60));
    conn.exec(&format!("DROP TABLE {name}")).await.unwrap();
}

/// The server refuses a block while more of them are sent. Over HTTP it reads
/// all of them before it says so; over TCP it closes the connection, which a
/// write can notice before the error is read.
#[tokio::test]
async fn insert_refused_midway() {
    let Some(mut conn) = connect().await else {
        return;
    };
    if !over_http() {
        return;
    }
    let name = "chconn_test_refused_midway";
    conn.exec(&format!("DROP TABLE IF EXISTS {name}"))
        .await
        .unwrap();
    conn.exec(&format!(
        "CREATE TABLE {name} (a UInt64, CONSTRAINT small CHECK a < 1000000) ENGINE = Memory"
    ))
    .await
    .unwrap();
    let sql = format!("INSERT INTO {name}");
    let q = conn.query(&sql).setting("min_insert_block_size_rows", 1000);
    let mut ins = q.insert().await.unwrap();
    let mut a = Num::<u64>::new();
    let mut r = Ok(());
    for block in 0..2000u64 {
        a.clear();
        (0..10_000).for_each(|i| a.push(block * 10_000 + i));
        r = ins.write(&(&mut a,)).await;
        if r.is_err() {
            break;
        }
    }
    if r.is_ok() {
        r = ins.finish().await;
    }
    assert!(
        matches!(&r, Err(Error::Server(e)) if e.code == 469),
        "{r:?}"
    );
    let mut conn = connect().await.unwrap();
    conn.exec(&format!("DROP TABLE {name}")).await.unwrap();
}
