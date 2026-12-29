//! Row API tests. The server tests run against `CHCONN_TEST_URL`
//! (`clickhouse://default@127.0.0.1:<port>/default`) and are skipped when it is unset.

use chconn::codec::column::{Column, Num, Str};
use chconn::{Config, Conn, Error, Row, RowRead, RowWrite};
use serde::{Deserialize, Serialize};

async fn connect() -> Option<Conn> {
    let Ok(url) = std::env::var("CHCONN_TEST_URL") else {
        eprintln!("skipping: CHCONN_TEST_URL not set");
        return None;
    };
    let cfg = Config::from_url(&url).expect("CHCONN_TEST_URL");
    Some(Conn::connect(&cfg).await.expect("connect"))
}

/// Gives an empty `table` a row of defaults over HTTP, where a result without
/// rows has no header to check.
async fn need_header(conn: &mut Conn, table: &str) {
    let url = std::env::var("CHCONN_TEST_URL").unwrap();
    if Config::from_url(&url).unwrap().http {
        conn.exec(&format!("INSERT INTO {table} SELECT * FROM (SELECT 0, 0)"))
            .await
            .unwrap();
    }
}

/// The select workload's statement over `rows` rows.
fn select_sql(rows: u64) -> String {
    format!(
        "SELECT number AS id, \
         if(number % 10 = 3, concat(toString(number), 'é'), toString(number)) AS s, \
         number / 4 AS f, toDateTime(1000000000 + number, 'UTC') AS t \
         FROM numbers({rows})"
    )
}

/// `rows, sum(id), sum(f) * 4, sum(chars(s)), sum(last char of s), sum(t)`.
#[derive(Debug, Default, PartialEq)]
struct Sum {
    rows: u64,
    u: u64,
    f4: u64,
    sl: u64,
    sc: u64,
    t: u64,
}

impl Sum {
    fn add(&mut self, id: u64, s: &str, f: f64, t: u32) {
        self.rows += 1;
        self.u += id;
        self.f4 += (f * 4.0) as u64;
        self.sl += s.chars().count() as u64;
        self.sc += s.chars().next_back().map_or(0, |c| c as u64);
        self.t += u64::from(t);
    }
}

async fn columnar_sum(conn: &mut Conn, rows: u64) -> Sum {
    let (mut id, mut s, mut f, mut t) = (
        Num::<u64>::new(),
        Str::new(),
        Num::<f64>::new(),
        Num::<u32>::new(),
    );
    let mut sel = conn
        .query(&select_sql(rows))
        .select((&mut id, &mut s, &mut f, &mut t))
        .await
        .unwrap();
    let mut sum = Sum::default();
    while sel.next().await.unwrap() {
        let (id, s, f, t) = sel.columns();
        for i in 0..id.len() {
            sum.add(
                id.values()[i],
                s.get_str(i).unwrap(),
                f.values()[i],
                t.values()[i],
            );
        }
    }
    sum
}

#[derive(Row, Deserialize)]
struct Borrowed<'a> {
    id: u64,
    s: &'a str,
    f: f64,
    t: u32,
}

#[derive(Row, Deserialize)]
struct Owned {
    #[serde(rename = "id")]
    number: u64,
    s: String,
}

#[derive(Row, Deserialize)]
#[allow(dead_code)]
struct Renamed {
    #[serde(rename(serialize = "y", deserialize = "y"))]
    a: u8,
    #[serde(rename(serialize = "z"))]
    b: u8,
    c: u8,
}

#[derive(Row, Deserialize, Serialize)]
#[allow(dead_code)]
struct RawIdent {
    r#type: String,
    n: u64,
}

#[test]
fn derive_column_names() {
    assert_eq!(RawIdent::COLUMN_NAMES, &["type", "n"]);
    assert_eq!(Borrowed::COLUMN_NAMES, &["id", "s", "f", "t"]);
    assert_eq!(Owned::COLUMN_NAMES, &["id", "s"]);
    assert_eq!(Renamed::COLUMN_NAMES, &["y", "z", "c"]);
}

#[tokio::test]
async fn fetch_borrowed_rows() {
    let Some(mut conn) = connect().await else {
        return;
    };
    let want = columnar_sum(&mut conn, 100_000).await;
    assert_eq!(want.rows, 100_000);
    let mut cur = conn
        .query(&select_sql(100_000))
        .fetch::<Borrowed<'_>>()
        .await
        .unwrap();
    let mut got = Sum::default();
    while let Some(r) = cur.next().await.unwrap() {
        got.add(r.id, r.s, r.f, r.t);
    }
    assert_eq!(got, want);
    assert!(cur.next().await.unwrap().is_none(), "stays at the end");
    drop(cur);
    // The query ended at EndOfStream: the connection is reusable.
    assert_eq!(columnar_sum(&mut conn, 10).await.rows, 10);
}

#[tokio::test]
async fn fetch_owned_rows() {
    let Some(mut conn) = connect().await else {
        return;
    };
    let mut cur = conn
        .query("SELECT toString(number) AS s, number AS id FROM numbers(1000)")
        .fetch::<Owned>()
        .await
        .unwrap();
    let mut rows = Vec::new();
    while let Some(r) = cur.next().await.unwrap() {
        rows.push(r);
    }
    assert_eq!(rows.len(), 1000);
    for (i, r) in rows.iter().enumerate() {
        assert_eq!(r.number, i as u64);
        assert_eq!(r.s, i.to_string());
    }
}

#[derive(Row, Deserialize)]
struct OptVec<'a> {
    o: Option<&'a str>,
    v: Vec<u8>,
    lc: &'a str,
}

#[tokio::test]
async fn fetch_option_and_vec() {
    let Some(mut conn) = connect().await else {
        return;
    };
    let mut cur = conn
        .query(
            "SELECT if(number % 2 = 0, NULL, toString(number)) AS o, \
             [toUInt8(number), 7] AS v, toLowCardinality(toString(number % 3)) AS lc \
             FROM numbers(10)",
        )
        .fetch::<OptVec<'_>>()
        .await
        .unwrap();
    let mut n = 0u8;
    while let Some(r) = cur.next().await.unwrap() {
        let odd = n.to_string();
        let want = (n % 2 == 1).then_some(odd.as_str());
        assert_eq!(r.o, want);
        assert_eq!(r.v, vec![n, 7]);
        assert_eq!(r.lc, (n % 3).to_string());
        n += 1;
    }
    assert_eq!(n, 10);
}

#[derive(Row, Deserialize, Debug)]
struct Missing {
    #[allow(dead_code)]
    id: u64,
    #[allow(dead_code)]
    nope: u64,
}

#[tokio::test]
async fn row_missing_field_names_column() {
    let Some(mut conn) = connect().await else {
        return;
    };
    let r = conn
        .query("SELECT number AS id FROM numbers(3)")
        .fetch::<Missing>()
        .await;
    match r {
        Err(Error::Schema {
            column,
            expected,
            got,
        }) => {
            assert_eq!(column, "nope");
            assert!(expected.contains("a column named"), "{expected}");
            assert!(got.contains("id"), "{got}");
        }
        Err(e) => panic!("wrong error: {e}"),
        Ok(_) => panic!("fetch succeeded"),
    }
}

#[derive(Row, Deserialize)]
struct AsStr<'a> {
    s: &'a str,
}

#[derive(Row, Deserialize)]
struct AsBytes<'a> {
    s: &'a [u8],
}

#[tokio::test]
async fn non_utf8_into_str_errors() {
    let Some(mut conn) = connect().await else {
        return;
    };
    let mut cur = conn
        .query("SELECT unhex('FF') AS s")
        .fetch::<AsStr<'_>>()
        .await
        .unwrap();
    match cur.next().await {
        Err(Error::Corrupt(m)) => {
            assert!(m.contains("`s`"), "{m}");
            assert!(m.contains("row 0"), "{m}");
        }
        Err(e) => panic!("wrong error: {e}"),
        Ok(r) => panic!("non-UTF-8 read into &str: {:?}", r.map(|r| r.s)),
    }
    assert!(cur.next().await.is_err(), "the cursor stays failed");
    drop(cur);
    assert!(
        matches!(conn.exec("SELECT 1").await, Err(Error::Broken)),
        "the connection is broken"
    );

    let Some(mut conn) = connect().await else {
        return;
    };
    let mut cur = conn
        .query("SELECT unhex('FF') AS s")
        .fetch::<AsBytes<'_>>()
        .await
        .unwrap();
    assert_eq!(cur.next().await.unwrap().unwrap().s, b"\xFF");
    assert!(cur.next().await.unwrap().is_none());
}

#[derive(Row, Deserialize)]
struct ByteVecs {
    s: Vec<u8>,
    lc: Vec<u8>,
}

#[tokio::test]
async fn vec_u8_reads_string_bytes() {
    let Some(mut conn) = connect().await else {
        return;
    };
    let mut cur = conn
        .query(
            "SELECT s, toLowCardinality(s) AS lc FROM \
             (SELECT arrayJoin(['abc', unhex('FF')]) AS s)",
        )
        .fetch::<ByteVecs>()
        .await
        .unwrap();
    let mut got = Vec::new();
    while let Some(r) = cur.next().await.unwrap() {
        assert_eq!(r.s, r.lc);
        got.push(r.s);
    }
    assert_eq!(got, vec![b"abc".to_vec(), vec![0xFF]]);
}

#[derive(Row, Deserialize)]
struct WithUuid {
    id: uuid_crate::Uuid,
}

#[tokio::test]
async fn uuid_field() {
    let Some(mut conn) = connect().await else {
        return;
    };
    let text = "61f0c404-5cb3-11e7-907b-a6006ad3dba0";
    let mut cur = conn
        .query(&format!("SELECT toUUID('{text}') AS id"))
        .fetch::<WithUuid>()
        .await
        .unwrap();
    assert_eq!(cur.next().await.unwrap().unwrap().id.to_string(), text);
    assert!(cur.next().await.unwrap().is_none());
}

#[tokio::test]
async fn empty_result_no_rows() {
    let Some(mut conn) = connect().await else {
        return;
    };
    let mut cur = conn
        .query("SELECT number AS id, toString(number) AS s FROM numbers(10) WHERE 0")
        .fetch::<Owned>()
        .await
        .unwrap();
    assert!(cur.next().await.unwrap().is_none());
    assert!(cur.next().await.unwrap().is_none());
    drop(cur);
    conn.exec("SELECT 1").await.unwrap();
}

/// Read directly (no serde attribute but `rename` and `borrow`): `a` and `b`
/// have another type than their columns, so each takes the serde fallback;
/// `s` and `l` read `LowCardinality` columns, `n` and `ns` `Nullable` ones.
#[derive(Row, Deserialize, Debug, PartialEq)]
struct Widened<'a> {
    d: u64,
    a: u64,
    b: i64,
    #[serde(rename = "lc")]
    s: String,
    l: &'a str,
    n: Option<u32>,
    #[serde(borrow)]
    ns: Option<&'a str>,
}

/// The same fields, read through serde (a container attribute turns the
/// direct read off).
#[derive(Row, Deserialize, Debug, PartialEq)]
#[serde(deny_unknown_fields)]
struct WidenedSerde<'a> {
    d: u64,
    a: u64,
    b: i64,
    #[serde(rename = "lc")]
    s: String,
    l: &'a str,
    n: Option<u32>,
    #[serde(borrow)]
    ns: Option<&'a str>,
}

/// Several blocks (`max_block_size`), so the direct read's per-block binding
/// is exercised across block boundaries.
const WIDENED_SQL: &str = "SELECT number AS d, toUInt32(number) AS a, toInt8(number % 100) AS b, \
     toLowCardinality(toString(number)) AS lc, toLowCardinality(toString(number * 2)) AS l, \
     if(number % 2 = 0, NULL, toUInt32(number)) AS n, \
     if(number % 3 = 0, NULL, concat(toString(number), 'é')) AS ns FROM numbers(2500) \
     SETTINGS max_block_size = 1000";

#[tokio::test]
async fn direct_and_serde_reads_agree() {
    let Some(mut conn) = connect().await else {
        return;
    };
    let mut direct = Vec::new();
    let mut cur = conn
        .query(WIDENED_SQL)
        .fetch::<Widened<'_>>()
        .await
        .unwrap();
    while let Some(r) = cur.next().await.unwrap() {
        direct.push((
            r.d,
            r.a,
            r.b,
            r.s,
            r.l.to_string(),
            r.n,
            r.ns.map(str::to_string),
        ));
    }
    drop(cur);
    let mut serde = Vec::new();
    let mut cur = conn
        .query(WIDENED_SQL)
        .fetch::<WidenedSerde<'_>>()
        .await
        .unwrap();
    while let Some(r) = cur.next().await.unwrap() {
        serde.push((
            r.d,
            r.a,
            r.b,
            r.s,
            r.l.to_string(),
            r.n,
            r.ns.map(str::to_string),
        ));
    }
    let want: Vec<_> = (0..2500u32)
        .map(|i| {
            let n = (i % 2 == 1).then_some(i);
            let b = i64::from(i % 100);
            (
                u64::from(i),
                u64::from(i),
                b,
                i.to_string(),
                (i * 2).to_string(),
                n,
                (i % 3 != 0).then(|| format!("{i}é")),
            )
        })
        .collect();
    assert_eq!(direct, want);
    assert_eq!(serde, want);
}

#[derive(Row, Deserialize, Debug)]
struct Narrowed {
    #[allow(dead_code)]
    v: u8,
}

#[derive(Row, Deserialize, Debug)]
#[serde(deny_unknown_fields)]
struct NarrowedSerde {
    #[allow(dead_code)]
    v: u8,
}

#[derive(Row, Deserialize, Debug)]
struct DirectStr<'a> {
    #[allow(dead_code)]
    v: &'a str,
}

#[derive(Row, Deserialize, Debug)]
#[serde(deny_unknown_fields)]
struct SerdeStr<'a> {
    #[allow(dead_code)]
    v: &'a str,
}

#[derive(Row, Deserialize, Debug)]
struct DirectString {
    #[allow(dead_code)]
    v: String,
}

#[derive(Row, Deserialize, Debug)]
#[serde(deny_unknown_fields)]
struct SerdeString {
    #[allow(dead_code)]
    v: String,
}

/// The error `sql` gives when read into `T`: from `fetch` when a column's
/// type can never be read into its field, otherwise from the first row.
async fn first_error<T: RowRead>(sql: &str) -> Option<String> {
    let mut conn = connect().await?;
    let mut cur = match conn.query(sql).fetch::<T>().await {
        Ok(cur) => cur,
        Err(e) => return Some(e.to_string()),
    };
    Some(match cur.next().await {
        Err(e) => e.to_string(),
        Ok(_) => panic!("{sql}: the first row was read"),
    })
}

/// Each statement fails: a value out of `u8`'s range and non-UTF-8 bytes read
/// as text on the first row, a `String` and a `Nullable` column (not an
/// `Option` field) at `fetch`. The direct read and the serde read give the
/// same error.
#[tokio::test]
async fn direct_and_serde_errors_agree() {
    let mut pairs = Vec::new();
    for sql in [
        "SELECT toUInt64(300) AS v",
        "SELECT '1' AS v",
        "SELECT toNullable(toUInt8(1)) AS v",
    ] {
        pairs.push((
            sql,
            first_error::<Narrowed>(sql).await,
            first_error::<NarrowedSerde>(sql).await,
        ));
    }
    let bad = "SELECT unhex('FF') AS v";
    pairs.push((
        bad,
        first_error::<DirectStr<'_>>(bad).await,
        first_error::<SerdeStr<'_>>(bad).await,
    ));
    pairs.push((
        bad,
        first_error::<DirectString>(bad).await,
        first_error::<SerdeString>(bad).await,
    ));
    for (sql, direct, serde) in pairs {
        let (Some(direct), Some(serde)) = (direct, serde) else {
            return;
        };
        assert_eq!(direct, serde, "{sql}");
        assert!(direct.contains("`v`"), "{direct}");
    }
}

/// Read through serde's struct visitor (a container attribute turns the
/// direct read off): `Array`, `UUID`, and `String` read as `&[u8]` and `Vec<u8>`.
#[derive(Row, Deserialize)]
#[serde(deny_unknown_fields)]
struct SerdeOnly<'a> {
    arr: Vec<u8>,
    id: uuid_crate::Uuid,
    b: &'a [u8],
    v: Vec<u8>,
}

#[tokio::test]
async fn serde_row_path_types() {
    let Some(mut conn) = connect().await else {
        return;
    };
    let text = "61f0c404-5cb3-11e7-907b-a6006ad3dba0";
    let mut cur = conn
        .query(&format!(
            "SELECT [toUInt8(1), 2] AS arr, toUUID('{text}') AS id, unhex('FF00') AS b, 'xy' AS v"
        ))
        .fetch::<SerdeOnly<'_>>()
        .await
        .unwrap();
    let r = cur.next().await.unwrap().unwrap();
    assert_eq!(r.arr, vec![1, 2]);
    assert_eq!(r.id.to_string(), text);
    assert_eq!(r.b, b"\xFF\x00");
    assert_eq!(r.v, b"xy");
    assert!(cur.next().await.unwrap().is_none());
}

/// A hand-written `Row` that names a column twice.
#[derive(Deserialize)]
struct Twice {
    #[allow(dead_code)]
    a: u64,
}

impl Row for Twice {
    const COLUMN_NAMES: &'static [&'static str] = &["id", "id"];
    type Value<'a> = Twice;
    type __Block = ();
}

#[tokio::test]
async fn duplicate_column_names_are_usage_error() {
    let Some(mut conn) = connect().await else {
        return;
    };
    let e = conn
        .query("SELECT number AS id FROM numbers(3)")
        .fetch::<Twice>()
        .await
        .err()
        .unwrap();
    assert!(matches!(&e, Error::Usage(m) if m.contains("`id`")), "{e:?}");
    assert!(!conn.is_broken());
    conn.exec("SELECT 1").await.unwrap();
}

#[tokio::test]
async fn fetch_of_insert_is_usage_error() {
    let Some(mut conn) = connect().await else {
        return;
    };
    let e = conn
        .query("insert into function null('id UInt64') values")
        .fetch::<Missing>()
        .await
        .err()
        .unwrap();
    assert!(matches!(&e, Error::Usage(_)), "{e:?}");
    assert!(!conn.is_broken());
}

#[derive(Row, Deserialize)]
struct Number {
    number: u64,
}

#[tokio::test]
async fn dropped_row_cursor_then_reuse() {
    let Some(mut conn) = connect().await else {
        return;
    };
    let mut cur = conn
        .query("SELECT number FROM numbers(10000000)")
        .setting("max_block_size", 1000)
        .fetch::<Number>()
        .await
        .unwrap();
    // Into the second block.
    for i in 0..1500 {
        assert_eq!(cur.next().await.unwrap().unwrap().number, i);
    }
    drop(cur);
    let mut n = Num::<u8>::new();
    let mut sel = conn.query("SELECT 42").select((&mut n,)).await.unwrap();
    assert!(sel.next().await.unwrap());
    assert_eq!(sel.columns().0.values(), &[42]);
    assert!(!sel.next().await.unwrap());
    drop(sel);
    assert!(!conn.is_broken());
}

#[test]
fn compile_fail() {
    trybuild::TestCases::new().compile_fail("tests/ui/*.rs");
}

/// The pool, the connection and every query handle are `Send`, and so are
/// the futures that use them: they run on multi-threaded runtimes.
#[test]
fn handles_and_futures_are_send() {
    fn assert_send<T: Send>() {}
    fn assert_send_val<T: Send>(_: &T) {}
    fn assert_sync<T: Sync>() {}
    fn assert_clone<T: Clone>() {}

    async fn select_any(c: &mut Conn) {
        let mut s = c.query("SELECT 1").select_any().await.unwrap();
        while s.next().await.unwrap() {}
    }
    async fn insert(c: &mut Conn) {
        let mut id = Num::<u64>::new();
        let mut ins = c.query("INSERT INTO t").insert().await.unwrap();
        ins.write(&(&mut id,)).await.unwrap();
        let dynamic: Vec<&mut dyn chconn::codec::column::Column> = vec![&mut id];
        ins.write(&dynamic).await.unwrap();
        ins.finish().await.unwrap();
    }
    async fn fetch(c: &mut Conn) {
        let mut rows = c.query("SELECT 1").fetch::<Owned>().await.unwrap();
        while rows.next().await.unwrap().is_some() {}
        while let Some(b) = rows.next_block().await.unwrap() {
            for r in b.iter() {
                r.unwrap();
            }
        }
    }
    async fn stream(c: &mut Conn) {
        let s = c
            .query("SELECT 1")
            .fetch::<Owned>()
            .await
            .unwrap()
            .into_stream();
        let mut s = std::pin::pin!(s);
        while poll_next(s.as_mut()).await.is_some() {}
    }
    async fn insert_rows(c: &mut Conn) {
        let mut ins = c.query("INSERT INTO t").insert_rows::<Id>().await.unwrap();
        ins.write(&Id { id: 1 }).await.unwrap();
        ins.end().await.unwrap();
    }
    async fn pooled(p: &chconn::Pool) {
        let mut c = p.get().await.unwrap();
        c.exec("SELECT 1").await.unwrap();
    }
    #[allow(dead_code)]
    fn futures(p: &chconn::Pool, c: &mut Conn) {
        assert_send_val(&p.get());
        assert_send_val(&pooled(p));
        assert_send_val(&select_any(c));
        assert_send_val(&insert(c));
        assert_send_val(&fetch(c));
        assert_send_val(&stream(c));
        assert_send_val(&insert_rows(c));
    }

    assert_send::<chconn::Pool>();
    assert_sync::<chconn::Pool>();
    assert_clone::<chconn::Pool>();
    assert_send::<chconn::PooledConn>();
    assert_send::<Conn>();
    assert_send::<chconn::Select<'static, Vec<chconn::codec::column::AnyColumn>>>();
    assert_send::<chconn::Insert<'static>>();
    assert_send::<chconn::RowCursor<'static, Owned>>();
    assert_send::<chconn::RowBlock<'static, Owned>>();
    assert_send::<chconn::RowInsert<'static, Id>>();
}

/// Every field type the insert maps, borrowed and owned.
#[derive(Row, Serialize, Deserialize, Debug, PartialEq)]
struct AllTypes<'a> {
    id: u64,
    s: &'a str,
    o: String,
    f: f64,
    t: u32,
    n: Option<&'a str>,
    b: Vec<u8>,
    u: uuid_crate::Uuid,
}

const ALL_TYPES_TABLE: &str = "(id UInt64, s String, o String, f Float64, \
     t DateTime('UTC'), n Nullable(String), b String, u UUID) ENGINE = Memory";

fn all_types_row(i: u64, s: &str) -> AllTypes<'_> {
    AllTypes {
        id: i,
        s,
        o: format!("owned-{i}"),
        f: i as f64 / 4.0,
        t: 1_000_000_000 + i as u32,
        n: (!i.is_multiple_of(3)).then_some(s),
        b: vec![(i % 256) as u8, 0xFF, 0],
        u: uuid_crate::Uuid::from_u128(u128::from(i) * 0x1_0000_0001),
    }
}

#[tokio::test]
async fn insert_rows_roundtrip() {
    let Some(mut conn) = connect().await else {
        return;
    };
    conn.exec("DROP TABLE IF EXISTS row_insert_roundtrip")
        .await
        .unwrap();
    conn.exec(&format!(
        "CREATE TABLE row_insert_roundtrip {ALL_TYPES_TABLE}"
    ))
    .await
    .unwrap();
    const N: u64 = 200_000;
    let texts: Vec<String> = (0..N)
        .map(|i| {
            if i % 7 == 0 {
                format!("é{i}")
            } else {
                i.to_string()
            }
        })
        .collect();
    let mut ins = conn
        .query("INSERT INTO row_insert_roundtrip")
        .insert_rows::<AllTypes<'_>>()
        .await
        .unwrap();
    for i in 0..N {
        ins.write(&all_types_row(i, &texts[i as usize]))
            .await
            .unwrap();
    }
    assert_eq!(ins.end().await.unwrap(), N);

    let mut cur = conn
        .query("SELECT id, s, o, f, t, n, b, u FROM row_insert_roundtrip ORDER BY id")
        .fetch::<AllTypes<'_>>()
        .await
        .unwrap();
    let mut i = 0;
    while let Some(r) = cur.next().await.unwrap() {
        assert_eq!(r, all_types_row(i, &texts[i as usize]));
        i += 1;
    }
    assert_eq!(i, N);
    drop(cur);
    conn.exec("DROP TABLE row_insert_roundtrip").await.unwrap();
}

/// Rows go into a `LowCardinality` of other types than `String`.
#[tokio::test]
async fn insert_rows_low_cardinality_of_other_types() {
    #[derive(Row, Serialize, Deserialize, Debug, PartialEq, Clone)]
    struct R {
        n: i64,
        o: Option<u32>,
        d: u16,
        f: [u8; 4],
        a: Vec<f64>,
        #[serde(with = "chconn::serde::uuid")]
        u: uuid_crate::Uuid,
    }
    let Some(mut c) = connect().await else { return };
    c.exec("DROP TABLE IF EXISTS chconn_lc_types")
        .await
        .unwrap();
    c.query(
        "CREATE TABLE chconn_lc_types (n LowCardinality(Int64), \
         o LowCardinality(Nullable(UInt32)), d LowCardinality(Date), \
         f LowCardinality(FixedString(4)), a Array(LowCardinality(Float64)), \
         u LowCardinality(UUID)) ENGINE = Memory",
    )
    .setting("allow_suspicious_low_cardinality_types", 1)
    .exec()
    .await
    .unwrap();
    let rows: Vec<R> = (0..1000u32)
        .map(|i| R {
            n: i64::from(i % 7) - 3,
            o: (i % 3 > 0).then_some(i % 5),
            d: (i % 400) as u16,
            f: *[b"abcd", b"efgh"][i as usize % 2],
            a: vec![f64::from(i % 4) / 2.0; i as usize % 3],
            u: uuid_crate::Uuid::from_u128(u128::from(i % 300) << 90 | 7),
        })
        .collect();
    let mut ins = c
        .query("INSERT INTO chconn_lc_types")
        .insert_rows::<R>()
        .await
        .unwrap();
    for r in &rows {
        ins.write(r).await.unwrap();
    }
    ins.end().await.unwrap();
    let mut got = Vec::new();
    let mut cur = c
        .query("SELECT * FROM chconn_lc_types")
        .fetch::<R>()
        .await
        .unwrap();
    while let Some(r) = cur.next().await.unwrap() {
        got.push(r);
    }
    drop(cur);
    assert_eq!(got, rows);
    let text = "SELECT toString((n, o, d, f, a, u)) AS s FROM chconn_lc_types LIMIT 1";
    let mut s = Str::new();
    let mut q = c.query(text).select((&mut s,)).await.unwrap();
    assert!(q.next().await.unwrap());
    drop(q);
    assert!(
        s.get_str(0)
            .unwrap()
            .starts_with("(-3,NULL,'1970-01-01','abcd',[],'00000000-0000-")
    );
    c.exec("DROP TABLE chconn_lc_types").await.unwrap();
}

#[tokio::test]
async fn raw_identifier_field_is_fetched_by_its_plain_name() {
    let Some(mut conn) = connect().await else {
        return;
    };
    let mut cur = conn
        .query("SELECT 'x' AS type, 1 AS n")
        .fetch::<RawIdent>()
        .await
        .unwrap();
    let r = cur.next().await.unwrap().unwrap();
    assert_eq!((r.r#type.as_str(), r.n), ("x", 1));
}

#[tokio::test]
async fn raw_identifier_field_round_trips_through_insert_rows() {
    let Some(mut conn) = connect().await else {
        return;
    };
    conn.exec("DROP TABLE IF EXISTS row_raw_ident")
        .await
        .unwrap();
    conn.exec("CREATE TABLE row_raw_ident (type String, n UInt64) ENGINE = Memory")
        .await
        .unwrap();
    let mut ins = conn
        .query("INSERT INTO row_raw_ident")
        .insert_rows::<RawIdent>()
        .await
        .unwrap();
    ins.write(&RawIdent {
        r#type: "y".into(),
        n: 7,
    })
    .await
    .unwrap();
    assert_eq!(ins.end().await.unwrap(), 1);
    let mut cur = conn
        .query("SELECT type, n FROM row_raw_ident")
        .fetch::<RawIdent>()
        .await
        .unwrap();
    let r = cur.next().await.unwrap().unwrap();
    assert_eq!((r.r#type.as_str(), r.n), ("y", 7));
    drop(cur);
    conn.exec("DROP TABLE row_raw_ident").await.unwrap();
}

macro_rules! rule_row {
    ($name:ident, $rule:literal) => {
        #[derive(Row, Serialize, Deserialize)]
        #[serde(rename_all = $rule)]
        #[allow(dead_code)]
        struct $name {
            user_id2: u64,
            r#type: u8,
            #[serde(rename = "kept_AS_IS")]
            own_name: u8,
            x: u8,
        }
    };
}

rule_row!(RuleLower, "lowercase");
rule_row!(RuleUpper, "UPPERCASE");
rule_row!(RulePascal, "PascalCase");
rule_row!(RuleCamel, "camelCase");
rule_row!(RuleSnake, "snake_case");
rule_row!(RuleScreamingSnake, "SCREAMING_SNAKE_CASE");
rule_row!(RuleKebab, "kebab-case");
rule_row!(RuleScreamingKebab, "SCREAMING-KEBAB-CASE");

#[derive(Row, Serialize, Deserialize)]
#[serde(rename_all(serialize = "camelCase", deserialize = "camelCase"))]
#[allow(dead_code)]
struct RuleSplitEqual {
    user_id2: u64,
}

#[test]
fn rename_all_column_names() {
    let k = "kept_AS_IS";
    assert_eq!(RuleLower::COLUMN_NAMES, &["user_id2", "type", k, "x"]);
    assert_eq!(RuleUpper::COLUMN_NAMES, &["USER_ID2", "TYPE", k, "X"]);
    assert_eq!(RulePascal::COLUMN_NAMES, &["UserId2", "Type", k, "X"]);
    assert_eq!(RuleCamel::COLUMN_NAMES, &["userId2", "type", k, "x"]);
    assert_eq!(RuleSnake::COLUMN_NAMES, &["user_id2", "type", k, "x"]);
    assert_eq!(
        RuleScreamingSnake::COLUMN_NAMES,
        &["USER_ID2", "TYPE", k, "X"]
    );
    assert_eq!(RuleKebab::COLUMN_NAMES, &["user-id2", "type", k, "x"]);
    assert_eq!(
        RuleScreamingKebab::COLUMN_NAMES,
        &["USER-ID2", "TYPE", k, "X"]
    );
    assert_eq!(RuleSplitEqual::COLUMN_NAMES, &["userId2"]);
}

#[derive(Row, Serialize, Deserialize, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
struct Camel {
    user_id: u64,
    #[serde(rename = "Label")]
    display_name: String,
    maybe_count: Option<u32>,
}

#[tokio::test]
async fn rename_all_fetch_and_insert() {
    let Some(mut conn) = connect().await else {
        return;
    };
    // `rename_all` keeps the direct read: the row has a column binding.
    assert!(std::mem::size_of::<<Camel as Row>::__Block>() > 0);
    conn.exec("DROP TABLE IF EXISTS row_rename_all")
        .await
        .unwrap();
    conn.exec(
        "CREATE TABLE row_rename_all (userId UInt64, Label String, maybeCount Nullable(UInt32)) \
         ENGINE = Memory",
    )
    .await
    .unwrap();
    let rows = vec![
        Camel {
            user_id: 1,
            display_name: "a".into(),
            maybe_count: None,
        },
        Camel {
            user_id: 2,
            display_name: "bé".into(),
            maybe_count: Some(7),
        },
    ];
    let mut ins = conn
        .query("INSERT INTO row_rename_all")
        .insert_rows::<Camel>()
        .await
        .unwrap();
    for r in &rows {
        ins.write(r).await.unwrap();
    }
    assert_eq!(ins.end().await.unwrap(), 2);
    let mut cur = conn
        .query("SELECT userId, Label, maybeCount FROM row_rename_all ORDER BY userId")
        .fetch::<Camel>()
        .await
        .unwrap();
    let mut got = Vec::new();
    while let Some(r) = cur.next().await.unwrap() {
        got.push(r);
    }
    assert_eq!(got, rows);
    drop(cur);
    // The header check sees the renamed columns: a wrong type is refused.
    let wrong = conn
        .query("SELECT toString(userId) AS userId, Label, maybeCount FROM row_rename_all")
        .fetch::<Camel>()
        .await;
    assert!(wrong.is_err(), "type mismatch on a renamed column");
    drop(wrong);
    conn.exec("DROP TABLE row_rename_all").await.unwrap();
}

#[derive(Row, Serialize)]
struct Kib {
    id: u64,
    s: String,
}

#[tokio::test]
async fn insert_rows_flushes_by_bytes() {
    let Some(mut conn) = connect().await else {
        return;
    };
    conn.exec("DROP TABLE IF EXISTS row_insert_bytes")
        .await
        .unwrap();
    conn.exec(
        "CREATE TABLE row_insert_bytes (id UInt64, s String) \
         ENGINE = MergeTree ORDER BY id",
    )
    .await
    .unwrap();
    conn.exec("SYSTEM STOP MERGES row_insert_bytes")
        .await
        .unwrap();
    // Each block sent is one part: not buffered as an async insert, nor squashed.
    let mut ins = conn
        .query("INSERT INTO row_insert_bytes")
        .setting("async_insert", 0)
        .setting("min_insert_block_size_rows", 0)
        .setting("min_insert_block_size_bytes", 0)
        .insert_rows::<Kib>()
        .await
        .unwrap()
        .with_limits(1_000_000, 64 * 1024);
    for id in 0..200 {
        let s = "x".repeat(1024);
        ins.write(&Kib { id, s }).await.unwrap();
    }
    assert_eq!(ins.end().await.unwrap(), 200);
    let mut parts = Num::<u64>::new();
    let mut rows = Num::<u64>::new();
    let mut sel = conn
        .query(
            "SELECT count(), sum(rows) FROM system.parts \
             WHERE database = currentDatabase() AND table = 'row_insert_bytes' AND active",
        )
        .select((&mut parts, &mut rows))
        .await
        .unwrap();
    assert!(sel.next().await.unwrap());
    let (parts, rows) = sel.columns();
    // About 64 rows of 1 KiB a block.
    assert!(parts.values()[0] >= 3, "{} blocks", parts.values()[0]);
    assert_eq!(rows.values()[0], 200);
    drop(sel);
    conn.exec("DROP TABLE row_insert_bytes").await.unwrap();
}

/// Fails on its second field when `id == 5`, after the first was appended.
struct FailsAt5 {
    id: u64,
    s: String,
}

impl Row for FailsAt5 {
    const COLUMN_NAMES: &'static [&'static str] = &["id", "s"];
    type Value<'a> = FailsAt5;
    type __Block = ();
}

impl Serialize for FailsAt5 {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        use serde::ser::{Error as _, SerializeStruct};
        let mut st = s.serialize_struct("FailsAt5", 2)?;
        st.serialize_field("id", &self.id)?;
        if self.id == 5 {
            return Err(S::Error::custom("no fives"));
        }
        st.serialize_field("s", &self.s)?;
        st.end()
    }
}

#[tokio::test]
async fn failed_row_is_rolled_back() {
    let Some(mut conn) = connect().await else {
        return;
    };
    conn.exec("DROP TABLE IF EXISTS row_insert_rollback")
        .await
        .unwrap();
    conn.exec("CREATE TABLE row_insert_rollback (id UInt64, s String) ENGINE = Memory")
        .await
        .unwrap();
    let mut ins = conn
        .query("INSERT INTO row_insert_rollback")
        .insert_rows::<FailsAt5>()
        .await
        .unwrap();
    let mut errors = Vec::new();
    for id in 0..10 {
        let row = FailsAt5 {
            id,
            s: id.to_string(),
        };
        if let Err(e) = ins.write(&row).await {
            errors.push((id, e));
        }
    }
    assert_eq!(errors.len(), 1, "{errors:?}");
    let (id, e) = &errors[0];
    assert_eq!(*id, 5);
    assert!(
        matches!(e, Error::Schema { column, got, .. } if column == "s" && got.contains("no fives")),
        "{e:?}"
    );
    assert_eq!(ins.end().await.unwrap(), 9);
    let mut ids = Num::<u64>::new();
    let mut s = Str::new();
    let mut sel = conn
        .query("SELECT id, s FROM row_insert_rollback ORDER BY id")
        .select((&mut ids, &mut s))
        .await
        .unwrap();
    let mut got = Vec::new();
    while sel.next().await.unwrap() {
        let (ids, s) = sel.columns();
        for i in 0..ids.len() {
            got.push((ids.values()[i], s.get_str(i).unwrap().to_string()));
        }
    }
    let want: Vec<_> = (0..10u64)
        .filter(|&i| i != 5)
        .map(|i| (i, i.to_string()))
        .collect();
    assert_eq!(got, want);
    drop(sel);
    conn.exec("DROP TABLE row_insert_rollback").await.unwrap();
}

#[derive(Row, Serialize)]
struct WithExtra {
    id: u64,
    nope: u64,
}

#[tokio::test]
async fn insert_rows_missing_column_is_schema() {
    let Some(mut conn) = connect().await else {
        return;
    };
    let e = conn
        .query("INSERT INTO function null('id UInt64')")
        .insert_rows::<WithExtra>()
        .await
        .err()
        .unwrap();
    assert!(
        matches!(&e, Error::Schema { column, .. } if column == "nope"),
        "{e:?}"
    );
    assert!(!conn.is_broken());
    conn.exec("SELECT 1").await.unwrap();
}

#[derive(Row, Serialize)]
struct Id {
    id: u64,
}

#[tokio::test]
async fn insert_rows_type_mismatch_names_column_and_types() {
    let Some(mut conn) = connect().await else {
        return;
    };
    #[derive(Row, Serialize)]
    struct Wrong {
        id: u64,
        s: f64,
    }
    let mut ins = conn
        .query("INSERT INTO function null('id UInt64, s String')")
        .insert_rows::<Wrong>()
        .await
        .unwrap();
    let e = ins.write(&Wrong { id: 1, s: 0.5 }).await.unwrap_err();
    match &e {
        Error::Schema {
            column,
            expected,
            got,
        } => {
            assert_eq!(column, "s");
            assert_eq!(expected, "String");
            assert_eq!(got, "f64");
        }
        _ => panic!("{e:?}"),
    }
    assert_eq!(ins.end().await.unwrap(), 0);
    // A table column the row does not write.
    let e = conn
        .query("INSERT INTO function null('id UInt64, other UInt8')")
        .insert_rows::<Id>()
        .await
        .err()
        .unwrap();
    assert!(
        matches!(&e, Error::Schema { column, .. } if column == "other"),
        "{e:?}"
    );
    conn.exec("SELECT 1").await.unwrap();
}

#[tokio::test]
async fn server_exception_during_insert_surfaces() {
    let Some(mut conn) = connect().await else {
        return;
    };
    conn.exec("DROP TABLE IF EXISTS row_insert_check")
        .await
        .unwrap();
    conn.exec(
        "CREATE TABLE row_insert_check (id UInt64, CONSTRAINT c CHECK id < 100) ENGINE = Memory",
    )
    .await
    .unwrap();
    // One block: the exception answers the end of the data.
    let mut ins = conn
        .query("INSERT INTO row_insert_check")
        .insert_rows::<Id>()
        .await
        .unwrap();
    for id in 0..1000 {
        ins.write(&Id { id }).await.unwrap();
    }
    let e = ins.end().await.unwrap_err();
    assert!(matches!(&e, Error::Server(_)), "{e:?}");
    assert!(!conn.is_broken());
    conn.exec("SELECT 1").await.unwrap();

    // Blocks of 100 rows, the second rejected. Each block is checked as it
    // arrives (not buffered as an async insert, nor squashed), and the
    // server's packets are read between blocks; the server reports the
    // exception once the data has ended.
    let mut ins = conn
        .query("INSERT INTO row_insert_check")
        .setting("async_insert", 0)
        .setting("min_insert_block_size_rows", 0)
        .setting("min_insert_block_size_bytes", 0)
        .insert_rows::<Id>()
        .await
        .unwrap()
        .with_limits(100, usize::MAX);
    let mut e = None;
    for id in 0..1000 {
        if let Err(err) = ins.write(&Id { id }).await {
            e = Some(err);
            break;
        }
    }
    match e {
        // Read between blocks: the connection is not reused.
        Some(e) => {
            assert!(matches!(&e, Error::Server(_)), "{e:?}");
            drop(ins);
            assert!(conn.is_broken());
            conn = connect().await.unwrap();
        }
        None => {
            let e = ins.end().await.unwrap_err();
            assert!(matches!(&e, Error::Server(_)), "{e:?}");
            assert!(!conn.is_broken());
        }
    }
    conn.exec("SELECT 1").await.unwrap();
    conn.exec("DROP TABLE row_insert_check").await.unwrap();
}

#[tokio::test]
async fn dropped_row_insert_then_reuse() {
    let Some(mut conn) = connect().await else {
        return;
    };
    let mut ins = conn
        .query("INSERT INTO function null('id UInt64')")
        .insert_rows::<Id>()
        .await
        .unwrap()
        .with_limits(10, usize::MAX);
    for id in 0..25 {
        ins.write(&Id { id }).await.unwrap();
    }
    drop(ins);
    conn.exec("SELECT 1").await.unwrap();
    assert!(!conn.is_broken());
}

/// The next poll of a stream.
async fn poll_next<S: futures_core::Stream>(s: std::pin::Pin<&mut S>) -> Option<S::Item> {
    let mut s = s;
    std::future::poll_fn(|cx| s.as_mut().poll_next(cx)).await
}

#[tokio::test]
async fn into_stream_collects_owned() {
    let Some(mut conn) = connect().await else {
        return;
    };
    let sql = "SELECT toString(number) AS s, number AS id FROM numbers(100000)";
    let mut want = Vec::new();
    let mut cur = conn.query(sql).fetch::<Owned>().await.unwrap();
    while let Some(r) = cur.next().await.unwrap() {
        want.push((r.number, r.s));
    }
    drop(cur);
    assert_eq!(want.len(), 100_000);

    let stream = conn
        .query(sql)
        .fetch::<Owned>()
        .await
        .unwrap()
        .into_stream();
    let mut stream = std::pin::pin!(stream);
    let mut got = Vec::new();
    while let Some(r) = poll_next(stream.as_mut()).await {
        let r = r.unwrap();
        got.push((r.number, r.s));
    }
    assert!(
        poll_next(stream.as_mut()).await.is_none(),
        "the stream stays ended"
    );
    assert_eq!(got, want);
}

#[tokio::test]
async fn into_stream_dropped_then_reuse() {
    let Some(mut conn) = connect().await else {
        return;
    };
    let stream = conn
        .query("SELECT number FROM numbers(10000000)")
        .setting("max_block_size", 1000)
        .fetch::<Number>()
        .await
        .unwrap()
        .into_stream();
    {
        let mut stream = std::pin::pin!(stream);
        // Into the second block.
        for i in 0..1500 {
            assert_eq!(poll_next(stream.as_mut()).await.unwrap().unwrap().number, i);
        }
    }
    conn.exec("SELECT 1").await.unwrap();
    assert!(!conn.is_broken());
}

#[tokio::test]
async fn next_block_holds_many_rows() {
    let Some(mut conn) = connect().await else {
        return;
    };
    let mut cur = conn
        .query("SELECT toString(number) AS s FROM numbers(2500)")
        .setting("max_block_size", 1000)
        .fetch::<AsStr<'_>>()
        .await
        .unwrap();
    // A row read with `next` is not in the block that follows.
    assert_eq!(cur.next().await.unwrap().unwrap().s, "0");
    let mut n = 1usize;
    let mut blocks = 0;
    while let Some(block) = cur.next_block().await.unwrap() {
        let rows: Vec<&str> = block.iter().map(|r| r.unwrap().s).collect();
        assert_eq!(rows.len(), block.len());
        let want: Vec<String> = (n..n + rows.len()).map(|i| i.to_string()).collect();
        assert_eq!(rows, want);
        n += rows.len();
        blocks += 1;
    }
    assert_eq!(n, 2500);
    assert!(blocks >= 3, "{blocks} blocks");
    assert!(cur.next().await.unwrap().is_none());
}

#[tokio::test]
async fn next_block_row_error_is_per_row() {
    let Some(mut conn) = connect().await else {
        return;
    };
    let mut cur = conn
        .query("SELECT if(number = 1, unhex('FF'), toString(number)) AS s FROM numbers(3)")
        .fetch::<AsStr<'_>>()
        .await
        .unwrap();
    {
        let block = cur.next_block().await.unwrap().unwrap();
        let rows: Vec<_> = block.iter().collect();
        assert_eq!(rows[0].as_ref().unwrap().s, "0");
        assert!(matches!(&rows[1], Err(Error::Corrupt(m)) if m.contains("row 1")));
        assert_eq!(rows[2].as_ref().unwrap().s, "2");
    }
    assert!(
        matches!(cur.next_block().await, Err(Error::Broken)),
        "a row that could not be read ends the cursor"
    );
}

#[tokio::test]
async fn type_mismatch_fails_at_fetch() {
    let Some(mut conn) = connect().await else {
        return;
    };
    conn.exec("DROP TABLE IF EXISTS rows_type_mismatch")
        .await
        .unwrap();
    conn.exec("CREATE TABLE rows_type_mismatch (number String, s UInt64) ENGINE = Memory")
        .await
        .unwrap();
    // The table is empty: no row is read, so only a check of the result's
    // header can fail.
    need_header(&mut conn, "rows_type_mismatch").await;
    let e = conn
        .query("SELECT number FROM rows_type_mismatch")
        .fetch::<Number>()
        .await
        .err()
        .expect("fetch succeeded");
    match e {
        Error::Schema {
            column,
            expected,
            got,
        } => {
            assert_eq!(column, "number");
            assert_eq!(expected, "u64");
            assert_eq!(got, "String");
        }
        e => panic!("wrong error: {e}"),
    }
    assert!(!conn.is_broken());
    let e = conn
        .query("SELECT s FROM rows_type_mismatch")
        .fetch::<AsStr<'_>>()
        .await
        .err()
        .expect("fetch succeeded");
    assert!(
        matches!(&e, Error::Schema { column, expected, got }
            if column == "s" && expected == "&'a str" && got == "UInt64"),
        "{e:?}"
    );
    conn.exec("DROP TABLE rows_type_mismatch").await.unwrap();
}

/// `#[serde(borrow)]` on a directly read field changes only serde's
/// lifetimes: the field is still read directly, and checked against its
/// column's type at `fetch`.
#[derive(Row, Deserialize)]
#[allow(dead_code)]
struct BorrowedStr<'a> {
    #[serde(borrow)]
    s: &'a str,
    #[serde(borrow = "'a")]
    n: Option<&'a str>,
}

#[test]
fn serde_borrow_keeps_the_direct_read() {
    assert_ne!(
        std::any::type_name::<<BorrowedStr<'_> as Row>::__Block>(),
        "()"
    );
}

/// `#[serde(borrow)]` on a `Cow` makes serde borrow it from the block, so the
/// struct is read through serde.
#[derive(Row, Deserialize)]
struct BorrowedCow<'a> {
    #[serde(borrow)]
    s: std::borrow::Cow<'a, str>,
    #[serde(borrow)]
    b: std::borrow::Cow<'a, [u8]>,
}

#[tokio::test]
async fn serde_borrow_cow_borrows_from_the_block() {
    let Some(mut conn) = connect().await else {
        return;
    };
    let mut cur = conn
        .query("SELECT toString(number) AS s, toString(number * 2) AS b FROM numbers(3)")
        .fetch::<BorrowedCow<'_>>()
        .await
        .unwrap();
    let mut n = 0u64;
    while let Some(r) = cur.next().await.unwrap() {
        assert!(matches!(r.s, std::borrow::Cow::Borrowed(_)), "row {n}");
        assert!(matches!(r.b, std::borrow::Cow::Borrowed(_)), "row {n}");
        assert_eq!(r.s, n.to_string());
        assert_eq!(&*r.b, (n * 2).to_string().as_bytes());
        n += 1;
    }
    assert_eq!(n, 3);
}

#[tokio::test]
async fn borrowed_field_type_mismatch_fails_at_fetch() {
    let Some(mut conn) = connect().await else {
        return;
    };
    conn.exec("DROP TABLE IF EXISTS rows_borrow_mismatch")
        .await
        .unwrap();
    conn.exec("CREATE TABLE rows_borrow_mismatch (s UInt64, n Nullable(String)) ENGINE = Memory")
        .await
        .unwrap();
    need_header(&mut conn, "rows_borrow_mismatch").await;
    let e = conn
        .query("SELECT s, n FROM rows_borrow_mismatch")
        .fetch::<BorrowedStr<'_>>()
        .await
        .err()
        .expect("fetch succeeded");
    assert!(
        matches!(&e, Error::Schema { column, expected, got }
            if column == "s" && expected == "&'a str" && got == "UInt64"),
        "{e:?}"
    );
    conn.exec("DROP TABLE rows_borrow_mismatch").await.unwrap();
}

/// Creates the `MergeTree` table `table` of `columns` (ordered by `id`),
/// dropping any table left by an earlier run.
async fn create(conn: &mut Conn, table: &str, columns: &str) {
    conn.exec(&format!("DROP TABLE IF EXISTS {table}"))
        .await
        .unwrap();
    conn.exec(&format!(
        "CREATE TABLE {table} ({columns}) ENGINE = MergeTree ORDER BY id"
    ))
    .await
    .unwrap();
}

/// Inserts `rows` into `table` as real blocks.
async fn insert_all<T: RowWrite>(conn: &mut Conn, table: &str, rows: &[T]) {
    let mut ins = conn
        .query(&format!("INSERT INTO {table}"))
        .setting("async_insert", 0)
        .insert_rows::<T>()
        .await
        .unwrap();
    for r in rows {
        ins.write(r).await.unwrap();
    }
    assert_eq!(ins.end().await.unwrap(), rows.len() as u64);
}

/// Every row of `table` in `id` order, read into `T`.
async fn fetch_all<T>(conn: &mut Conn, table: &str) -> Vec<T>
where
    T: RowRead + for<'a> Row<Value<'a> = T>,
{
    let mut cur = conn
        .query(&format!("SELECT * FROM {table} ORDER BY id"))
        .fetch::<T>()
        .await
        .unwrap();
    let mut got = Vec::new();
    while let Some(r) = cur.next().await.unwrap() {
        got.push(r);
    }
    got
}

/// Writes `rows` to a new table `table` of `columns`, reads them back, and
/// drops the table.
async fn roundtrip<T>(conn: &mut Conn, table: &str, columns: &str, rows: &[T]) -> Vec<T>
where
    T: RowWrite + RowRead + for<'a> Row<Value<'a> = T>,
{
    create(conn, table, columns).await;
    insert_all(conn, table, rows).await;
    let got = fetch_all(conn, table).await;
    conn.exec(&format!("DROP TABLE {table}")).await.unwrap();
    got
}

/// The `Schema` error of writing `row` to `INSERT INTO function null(columns)`.
async fn write_error<T: RowWrite>(conn: &mut Conn, columns: &str, row: &T) -> Error {
    let mut ins = conn
        .query(&format!("INSERT INTO function null('{columns}')"))
        .insert_rows::<T>()
        .await
        .unwrap();
    let e = ins.write(row).await.unwrap_err();
    assert_eq!(ins.end().await.unwrap(), 0);
    e
}

fn schema_column(e: &Error) -> &str {
    match e {
        Error::Schema { column, .. } => column,
        _ => panic!("{e:?}"),
    }
}

#[tokio::test]
async fn wide_and_bf16_rows_roundtrip() {
    use chconn::types::{I256, U256};
    let Some(mut conn) = connect().await else {
        return;
    };
    #[derive(Row, Serialize, Deserialize, Debug, PartialEq)]
    struct Wide {
        id: u64,
        i: I256,
        u: U256,
        d: I256,
        b: f32,
        b64: f64,
    }
    let big: I256 = "-57896044618658097711785492504343953926634992332820282019728792003956564819"
        .parse()
        .unwrap();
    let rows = [
        Wide {
            id: 0,
            i: I256::MIN,
            u: U256::MAX,
            d: I256::from(-1_234_567_890_123_456_789i128),
            b: 1.5,
            b64: -2.0,
        },
        Wide {
            id: 1,
            i: I256::MAX,
            u: U256::from(0u128),
            d: I256::from(0),
            b: f32::from_bits(0x4049_0000),
            b64: 0.0,
        },
        Wide {
            id: 2,
            i: big,
            u: "115792089237316195423570985008687907853269984665640564039457584007913129639935"
                .parse()
                .unwrap(),
            d: I256::from(i128::MAX),
            b: -0.0,
            b64: 65536.0,
        },
    ];
    let got = roundtrip(
        &mut conn,
        "row_wide_bf16",
        "id UInt64, i Int256, u UInt256, d Decimal(76, 10), b BFloat16, b64 BFloat16",
        &rows,
    )
    .await;
    assert_eq!(got, rows);

    // Plain integers write into Int256 and UInt256.
    #[derive(Row, Serialize)]
    struct Small {
        id: u64,
        i: i128,
        u: u64,
        uu: u128,
    }
    #[derive(Row, Deserialize, Debug, PartialEq)]
    struct SmallWide {
        id: u64,
        i: I256,
        u: U256,
        uu: U256,
    }
    let table = "row_wide_from_small";
    create(
        &mut conn,
        table,
        "id UInt64, i Int256, u UInt256, uu UInt256",
    )
    .await;
    insert_all(
        &mut conn,
        table,
        &[
            Small {
                id: 0,
                i: i128::MIN,
                u: u64::MAX,
                uu: u128::MAX,
            },
            Small {
                id: 1,
                i: -1,
                u: 7,
                uu: 0,
            },
        ],
    )
    .await;
    let got: Vec<SmallWide> = fetch_all(&mut conn, table).await;
    assert_eq!(
        got,
        [
            SmallWide {
                id: 0,
                i: I256::from(i128::MIN),
                u: U256::from(u128::from(u64::MAX)),
                uu: U256::from(u128::MAX),
            },
            SmallWide {
                id: 1,
                i: I256::from(-1),
                u: U256::from(7u128),
                uu: U256::from(0u128),
            },
        ]
    );
    conn.exec(&format!("DROP TABLE {table}")).await.unwrap();

    // A negative value does not fit UInt256.
    #[derive(Row, Serialize)]
    struct Neg {
        u: i64,
    }
    let e = write_error(&mut conn, "u UInt256", &Neg { u: -1 }).await;
    assert_eq!(schema_column(&e), "u", "{e:?}");
    assert!(e.to_string().contains("-1 is out of range"), "{e}");
    // Only 32 bytes write an Int256.
    #[derive(Row, Serialize)]
    struct Short<'a> {
        #[serde(with = "serde_bytes_ref")]
        i: &'a [u8],
    }
    let e = write_error(&mut conn, "i Int256", &Short { i: &[1; 31] }).await;
    assert_eq!(schema_column(&e), "i", "{e:?}");
}

/// Serializes a byte slice with `serialize_bytes`.
mod serde_bytes_ref {
    pub fn serialize<S: serde::Serializer>(v: &[u8], s: S) -> Result<S::Ok, S::Error> {
        s.serialize_bytes(v)
    }
}

#[derive(Serialize, Deserialize, Debug, PartialEq, Clone)]
struct Pair(i32, Option<String>);

#[tokio::test]
async fn tuple_rows_roundtrip() {
    let Some(mut conn) = connect().await else {
        return;
    };
    #[derive(Row, Serialize, Deserialize, Debug, PartialEq)]
    struct Tup {
        id: u64,
        t: (u8, String),
        p: Pair,
    }
    let rows: Vec<Tup> = (0..5)
        .map(|i| Tup {
            id: i,
            t: (i as u8, format!("s{i}")),
            p: Pair(-(i as i32), (i % 2 == 0).then(|| format!("p{i}"))),
        })
        .collect();
    let got = roundtrip(
        &mut conn,
        "row_tuple",
        "id UInt64, t Tuple(UInt8, String), p Tuple(a Int32, b Nullable(String))",
        &rows,
    )
    .await;
    assert_eq!(got, rows);

    // A tuple of another length names the column.
    #[derive(Row, Serialize)]
    struct Three {
        t: (u8, String, u8),
    }
    let e = write_error(
        &mut conn,
        "t Tuple(UInt8, String)",
        &Three {
            t: (1, "x".into(), 2),
        },
    )
    .await;
    assert_eq!(schema_column(&e), "t", "{e:?}");
    #[derive(Row, Serialize)]
    struct One {
        t: (u8,),
    }
    let e = write_error(&mut conn, "t Tuple(UInt8, String)", &One { t: (1,) }).await;
    assert_eq!(schema_column(&e), "t", "{e:?}");
}

/// Structs whose fields are in another order than the Tuple's elements, as
/// the server sees them.
#[tokio::test]
async fn structs_match_tuple_names() {
    let Some(mut conn) = connect().await else {
        return;
    };
    #[derive(Serialize, Deserialize, Debug, PartialEq, Clone)]
    struct Ab {
        a: i32,
        #[serde(rename = "bee")]
        b: String,
    }
    #[derive(Row, Serialize, Deserialize, Debug, PartialEq)]
    struct T {
        id: u64,
        t: Ab,
        l: Vec<Ab>,
        m: std::collections::BTreeMap<String, Ab>,
        o: Outer,
        u: Ab,
    }
    #[derive(Serialize, Deserialize, Debug, PartialEq)]
    struct Outer {
        x: Ab,
        y: u8,
    }
    let ab = |a: i32| Ab {
        a,
        b: format!("b{a}"),
    };
    let rows: Vec<T> = (0..3)
        .map(|i| T {
            id: i,
            t: ab(1),
            l: vec![ab(2), ab(3)],
            m: [("k".to_string(), ab(4))].into(),
            o: Outer { x: ab(5), y: 6 },
            u: ab(7),
        })
        .collect();
    let named = "Tuple(bee String, a Int32)";
    let table = "row_tuple_names";
    let columns = format!(
        "id UInt64, t {named}, l Array({named}), m Map(String, {named}), \
         o Tuple(y UInt8, x {named}), u Tuple(Int32, String)"
    );
    create(&mut conn, table, &columns).await;
    insert_all(&mut conn, table, &rows).await;
    assert_eq!(fetch_all::<T>(&mut conn, table).await, rows);

    #[derive(Row, Deserialize)]
    struct S {
        s: String,
    }
    let mut cur = conn
        .query(
            "SELECT toString((t.a, t.bee, l.a, l.bee, m['k'].a, o.x.a, o.x.bee, o.y, u.1)) AS s \
             FROM row_tuple_names LIMIT 1",
        )
        .fetch::<S>()
        .await
        .unwrap();
    let s = cur.next().await.unwrap().unwrap().s;
    assert_eq!(s, "(1,'b1',[2,3],['b2','b3'],4,5,'b5',6,7)");
    drop(cur);

    // A refused row leaves nothing of itself among the others.
    #[derive(Row, Serialize)]
    struct L {
        id: u64,
        l: Vec<Skipped>,
    }
    #[derive(Serialize)]
    struct Skipped {
        a: i32,
        #[serde(skip_serializing_if = "Option::is_none")]
        bee: Option<String>,
    }
    let l = |id, last: Option<&str>| L {
        id,
        l: [Some("x"), last]
            .map(|bee| Skipped {
                a: 1,
                bee: bee.map(Into::into),
            })
            .into(),
    };
    let mut ins = conn
        .query(&format!("INSERT INTO {table} (id, l)"))
        .insert_rows::<L>()
        .await
        .unwrap();
    ins.write(&l(100, Some("y"))).await.unwrap();
    let e = ins.write(&l(101, None)).await.unwrap_err();
    assert!(e.to_string().contains("missing: bee"), "{e}");
    ins.write(&l(102, Some("z"))).await.unwrap();
    assert_eq!(ins.end().await.unwrap(), 2);
    let mut cur = conn
        .query(&format!(
            "SELECT toString(groupArray((id, l.bee))) AS s \
             FROM (SELECT * FROM {table} WHERE id >= 100 ORDER BY id)"
        ))
        .fetch::<S>()
        .await
        .unwrap();
    let s = cur.next().await.unwrap().unwrap().s;
    assert_eq!(s, "[(100,['x','y']),(102,['x','z'])]");
    drop(cur);
    conn.exec(&format!("DROP TABLE {table}")).await.unwrap();

    // The Tuples of a Dynamic, and of a JSON's typed path.
    #[derive(Row, Deserialize)]
    struct D {
        d: Ab,
        j: std::collections::BTreeMap<String, Ab>,
    }
    let v = format!("CAST(('x', 1), '{named}')");
    let mut cur = conn
        .query(&format!(
            "SELECT {v}::Dynamic AS d, \
             CAST('{{\"p\": {{\"a\": 1, \"bee\": \"x\"}}}}', 'JSON(p {named})') AS j"
        ))
        .setting("allow_experimental_json_type", 1)
        .setting("allow_experimental_dynamic_type", 1)
        .fetch::<D>()
        .await
        .unwrap();
    let row = cur.next().await.unwrap().unwrap();
    let want = Ab {
        a: 1,
        b: "x".into(),
    };
    assert_eq!((&row.d, &row.j["p"]), (&want, &want));
}

#[tokio::test]
async fn newtype_fields_roundtrip() {
    use std::collections::BTreeMap;
    let Some(mut conn) = connect().await else {
        return;
    };
    #[derive(Serialize, Deserialize, Debug, PartialEq, Eq, PartialOrd, Ord, Clone)]
    struct W<T>(T);
    #[derive(Row, Serialize, Deserialize, Debug, PartialEq)]
    struct New {
        id: W<u64>,
        t: W<(u8, String)>,
        a: W<Vec<W<i32>>>,
        n: Option<W<String>>,
        o: W<Option<i64>>,
        m: W<BTreeMap<W<String>, W<Vec<u8>>>>,
        l: W<Option<String>>,
    }
    let rows: Vec<New> = (0..4)
        .map(|i| New {
            id: W(i),
            t: W((i as u8, format!("s{i}"))),
            a: W((0..i as i32).map(W).collect()),
            n: (i % 2 == 0).then(|| W(format!("n{i}"))),
            o: W((i % 2 == 1).then_some(i as i64)),
            m: W([(W(format!("k{i}")), W(vec![1, i as u8]))].into()),
            l: W((i % 2 == 0).then(|| "low".into())),
        })
        .collect();
    let got = roundtrip(
        &mut conn,
        "row_newtypes",
        "id UInt64, t Tuple(UInt8, String), a Array(Int32), n Nullable(String), \
         o Nullable(Int64), m Map(String, String), l LowCardinality(Nullable(String))",
        &rows,
    )
    .await;
    assert_eq!(got, rows);
}

#[tokio::test]
async fn map_rows_roundtrip() {
    use std::collections::{BTreeMap, HashMap};
    let Some(mut conn) = connect().await else {
        return;
    };
    #[derive(Row, Serialize, Deserialize, Debug, PartialEq)]
    struct Maps {
        id: u64,
        h: HashMap<String, u64>,
        b: BTreeMap<u8, Option<String>>,
        v: Vec<(String, Vec<i32>)>,
    }
    let rows: Vec<Maps> = (0..6u64)
        .map(|i| Maps {
            id: i,
            h: (0..i).map(|j| (format!("k{j}"), j * i)).collect(),
            b: (0..i as u8 % 3)
                .map(|j| (j, (j % 2 == 0).then(|| j.to_string())))
                .collect(),
            v: (0..i % 4)
                .map(|j| (format!("z{}", 9 - j), (0..j as i32).collect()))
                .collect(),
        })
        .collect();
    let got = roundtrip(
        &mut conn,
        "row_map",
        "id UInt64, h Map(String, UInt64), b Map(UInt8, Nullable(String)), \
         v Map(String, Array(Int32))",
        &rows,
    )
    .await;
    assert_eq!(got, rows);
}

#[derive(
    serde_repr::Serialize_repr, serde_repr::Deserialize_repr, Debug, PartialEq, Clone, Copy,
)]
#[repr(i8)]
enum Color {
    Red = 1,
    Green = -2,
}

#[derive(
    serde_repr::Serialize_repr, serde_repr::Deserialize_repr, Debug, PartialEq, Clone, Copy,
)]
#[repr(i16)]
enum Wide16 {
    Low = -1000,
    High = 1000,
}

#[tokio::test]
async fn enum_rows_roundtrip() {
    let Some(mut conn) = connect().await else {
        return;
    };
    #[derive(Row, Serialize, Deserialize, Debug, PartialEq)]
    struct Enums {
        id: u64,
        c: Color,
        w: Wide16,
        n: Option<Color>,
    }
    let rows: Vec<Enums> = (0..4)
        .map(|i| Enums {
            id: i,
            c: if i % 2 == 0 { Color::Red } else { Color::Green },
            w: if i < 2 { Wide16::Low } else { Wide16::High },
            n: (i != 1).then_some(Color::Green),
        })
        .collect();
    let got = roundtrip(
        &mut conn,
        "row_enum",
        "id UInt64, c Enum8('red' = 1, 'green' = -2), \
         w Enum16('low' = -1000, 'high' = 1000), n Nullable(Enum8('red' = 1, 'green' = -2))",
        &rows,
    )
    .await;
    assert_eq!(got, rows);
}

#[tokio::test]
async fn ipv6_rows_roundtrip() {
    use std::net::Ipv6Addr;
    let Some(mut conn) = connect().await else {
        return;
    };
    #[derive(Row, Serialize, Deserialize, Debug, PartialEq)]
    struct Ip {
        id: u64,
        a: Ipv6Addr,
        n: Option<Ipv6Addr>,
        l: Vec<Ipv6Addr>,
    }
    let addrs: [Ipv6Addr; 3] = [
        Ipv6Addr::LOCALHOST,
        "2001:db8::ff00:42:8329".parse().unwrap(),
        "::ffff:192.0.2.1".parse().unwrap(),
    ];
    let rows: Vec<Ip> = (0..3)
        .map(|i| Ip {
            id: i as u64,
            a: addrs[i],
            n: (i != 1).then_some(addrs[(i + 1) % 3]),
            l: addrs[..i].to_vec(),
        })
        .collect();
    let got = roundtrip(
        &mut conn,
        "row_ipv6",
        "id UInt64, a IPv6, n Nullable(IPv6), l Array(IPv6)",
        &rows,
    )
    .await;
    assert_eq!(got, rows);
    // The server reads the same addresses.
    #[derive(Row, Deserialize)]
    struct Text {
        s: String,
    }
    let mut cur = conn
        .query("SELECT toString(toIPv6('2001:db8::ff00:42:8329')) AS s")
        .fetch::<Text>()
        .await
        .unwrap();
    assert_eq!(cur.next().await.unwrap().unwrap().s, addrs[1].to_string());
}

#[tokio::test]
async fn select_null_and_empty_array() {
    let Some(mut conn) = connect().await else {
        return;
    };
    #[derive(Row, Deserialize, Debug, PartialEq)]
    struct Nothings {
        n: Option<u8>,
        u: Option<()>,
        s: Option<String>,
        a: Vec<u8>,
        e: Vec<()>,
    }
    let mut cur = conn
        .query("SELECT NULL AS n, NULL AS u, NULL AS s, [] AS a, [] AS e")
        .fetch::<Nothings>()
        .await
        .unwrap();
    assert_eq!(
        cur.next().await.unwrap().unwrap(),
        Nothings {
            n: None,
            u: None,
            s: None,
            a: vec![],
            e: vec![],
        }
    );
    assert!(cur.next().await.unwrap().is_none());
}

#[tokio::test]
async fn nested_tuple_and_map_rows_roundtrip() {
    use std::collections::BTreeMap;
    let Some(mut conn) = connect().await else {
        return;
    };
    #[derive(Row, Serialize, Deserialize, Debug, PartialEq)]
    struct Nested {
        id: u64,
        at: Vec<(String, Option<i32>)>,
        am: Vec<BTreeMap<String, Vec<u8>>>,
        tm: (u8, BTreeMap<String, (u16, Option<String>)>),
        mt: BTreeMap<u8, Vec<(u8, String)>>,
    }
    let rows: Vec<Nested> = (0..6u64)
        .map(|i| Nested {
            id: i,
            at: (0..i % 3)
                .map(|j| (format!("a{j}"), (j % 2 == 0).then_some(j as i32 - 1)))
                .collect(),
            am: (0..i % 4)
                .map(|j| {
                    (0..j)
                        .map(|k| (format!("m{k}"), (0..k as u8).collect()))
                        .collect()
                })
                .collect(),
            tm: (
                i as u8,
                (0..i % 3)
                    .map(|j| (j.to_string(), (j as u16, (j == 1).then(|| "x".into()))))
                    .collect(),
            ),
            mt: (0..i as u8 % 2 + 1)
                .map(|j| (j, (0..j).map(|k| (k, k.to_string())).collect()))
                .collect(),
        })
        .collect();
    let got = roundtrip(
        &mut conn,
        "row_nested_tuple_map",
        "id UInt64, at Array(Tuple(String, Nullable(Int32))), \
         am Array(Map(String, Array(UInt8))), \
         tm Tuple(UInt8, Map(String, Tuple(UInt16, Nullable(String)))), \
         mt Map(UInt8, Array(Tuple(UInt8, String)))",
        &rows,
    )
    .await;
    assert_eq!(got, rows);
}

#[tokio::test]
async fn failed_row_in_map_is_rolled_back() {
    use std::collections::BTreeMap;
    let Some(mut conn) = connect().await else {
        return;
    };
    #[derive(Row, Serialize, Deserialize, Debug, PartialEq, Clone)]
    struct M {
        id: u64,
        m: BTreeMap<String, u16>,
        after: Vec<(u8, u16)>,
    }
    let table = "row_map_rollback";
    create(
        &mut conn,
        table,
        "id UInt64, m Map(String, UInt8), after Map(UInt8, UInt8)",
    )
    .await;
    let row = |id: u64, bad_m: bool, bad_after: bool| M {
        id,
        // Sorted keys: the bad value comes after good entries.
        m: [("a", 1), ("b", 2), ("c", if bad_m { 300 } else { 3 })]
            .into_iter()
            .map(|(k, v)| (k.to_string(), v))
            .collect(),
        after: vec![(1, 1), (2, if bad_after { 256 } else { 2 })],
    };
    let mut ins = conn
        .query(&format!("INSERT INTO {table}"))
        .setting("async_insert", 0)
        .insert_rows::<M>()
        .await
        .unwrap();
    let mut want = Vec::new();
    let mut failed = Vec::new();
    for id in 0..8 {
        let (bad_m, bad_after) = (id % 3 == 1, id % 4 == 2);
        let r = row(id, bad_m, bad_after);
        match ins.write(&r).await {
            Ok(()) => want.push(r),
            Err(e) => failed.push((id, schema_column(&e).to_string())),
        }
    }
    assert_eq!(ins.end().await.unwrap(), want.len() as u64);
    assert_eq!(
        failed,
        [
            (1, "m".to_string()),
            (2, "after".to_string()),
            (4, "m".to_string()),
            (6, "after".to_string()),
            (7, "m".to_string()),
        ]
    );
    let got: Vec<M> = fetch_all(&mut conn, table).await;
    assert_eq!(got, want);
    conn.exec(&format!("DROP TABLE {table}")).await.unwrap();
}

#[tokio::test]
async fn int256_into_string_is_an_error() {
    #[allow(dead_code)]
    #[derive(Row, Deserialize)]
    struct S {
        s: String,
    }
    for sql in [
        "SELECT toInt256(5) AS s",
        "SELECT toUInt256(5) AS s",
        "SELECT CAST(toInt256(5) AS Nullable(Int256)) AS s",
    ] {
        if let Some(e) = first_error::<S>(sql).await {
            assert!(e.contains("`s`"), "{sql}: {e}");
        }
    }
    #[allow(dead_code)]
    #[derive(Row, Deserialize)]
    struct O {
        s: Option<String>,
    }
    if let Some(e) = first_error::<O>("SELECT CAST(toInt256(5) AS Nullable(Int256)) AS s").await {
        assert!(e.contains("`s`"), "{e}");
    }
}

#[tokio::test]
async fn tuple_with_extra_elements_is_an_error() {
    #[allow(dead_code)]
    #[derive(Row, Deserialize, Debug)]
    struct T {
        t: (u8, String),
    }
    if let Some(e) = first_error::<T>("SELECT (1, 'a', 7) AS t").await {
        assert!(e.contains("`t`"), "{e}");
    }
    #[allow(dead_code)]
    #[derive(Deserialize, Debug)]
    struct Two(u8, String);
    #[allow(dead_code)]
    #[derive(Row, Deserialize, Debug)]
    struct S {
        t: Two,
    }
    if let Some(e) = first_error::<S>("SELECT (1, 'a', 7) AS t").await {
        assert!(e.contains("`t`"), "{e}");
    }
    // Too few, too.
    if let Some(e) = first_error::<T>("SELECT tuple(1) AS t").await {
        assert!(e.contains("`t`"), "{e}");
    }
}

#[tokio::test]
async fn fixedstring20_into_ipv6_is_an_error() {
    #[allow(dead_code)]
    #[derive(Row, Deserialize, Debug)]
    struct Ip {
        a: std::net::Ipv6Addr,
    }
    if let Some(e) = first_error::<Ip>("SELECT toFixedString('x', 20) AS a").await {
        assert!(e.contains("`a`"), "{e}");
    }
    if let Some(e) = first_error::<Ip>("SELECT toFixedString('x', 4) AS a").await {
        assert!(e.contains("`a`"), "{e}");
    }
}

#[tokio::test]
async fn array_of_three_into_pair_is_an_error() {
    #[allow(dead_code)]
    #[derive(Row, Deserialize, Debug)]
    struct P {
        p: (u8, u8),
    }
    if let Some(e) = first_error::<P>("SELECT [1, 2, 3] AS p").await {
        assert!(e.contains("`p`"), "{e}");
    }
    // The right length reads.
    let Some(mut conn) = connect().await else {
        return;
    };
    let mut cur = conn.query("SELECT [1, 2] AS p").fetch::<P>().await.unwrap();
    assert_eq!(cur.next().await.unwrap().unwrap().p, (1, 2));
}

#[tokio::test]
async fn i128_and_u128_roundtrip_int256() {
    let Some(mut conn) = connect().await else {
        return;
    };
    #[derive(Row, Serialize, Deserialize, Debug, PartialEq)]
    struct Narrow {
        id: u64,
        i: i128,
        u: u128,
        small: i64,
        n: Option<u64>,
    }
    let rows = [
        Narrow {
            id: 0,
            i: i128::MIN,
            u: u128::MAX,
            small: i64::MIN,
            n: Some(u64::MAX),
        },
        Narrow {
            id: 1,
            i: i128::MAX,
            u: 0,
            small: -1,
            n: None,
        },
    ];
    let got = roundtrip(
        &mut conn,
        "row_narrow_int256",
        "id UInt64, i Int256, u UInt256, small Int256, n Nullable(UInt256)",
        &rows,
    )
    .await;
    assert_eq!(got, rows);

    // A value the field cannot hold fails its row.
    #[allow(dead_code)]
    #[derive(Row, Deserialize, Debug)]
    struct I {
        v: i128,
    }
    #[allow(dead_code)]
    #[derive(Row, Deserialize, Debug)]
    struct U {
        v: u128,
    }
    #[allow(dead_code)]
    #[derive(Row, Deserialize, Debug)]
    struct B {
        v: u8,
    }
    for e in [
        first_error::<I>("SELECT toInt256('170141183460469231731687303715884105728') AS v").await,
        first_error::<U>("SELECT toUInt256('340282366920938463463374607431768211456') AS v").await,
        first_error::<U>("SELECT toInt256(-1) AS v").await,
        first_error::<B>("SELECT toUInt256(256) AS v").await,
    ]
    .into_iter()
    .flatten()
    {
        assert!(e.contains("`v`"), "{e}");
    }
}

/// The `n` that `sql` selects: how many rows hold a shared value.
async fn shared_rows(conn: &mut Conn, sql: &str) -> u64 {
    #[derive(Row, Deserialize)]
    struct N {
        n: u64,
    }
    let mut cur = conn.query(sql).fetch::<N>().await.unwrap();
    let n = cur.next().await.unwrap().unwrap().n;
    while cur.next().await.unwrap().is_some() {}
    n
}

#[tokio::test]
async fn variant_rows_roundtrip() {
    use chconn::Value;
    let Some(mut conn) = connect().await else {
        return;
    };
    #[derive(Row, Serialize, Deserialize, Debug, PartialEq)]
    struct V {
        id: u64,
        v: Value,
        o: Option<i64>,
    }
    let vs = [
        Value::String("a".into()),
        Value::U64(7),
        Value::Null,
        Value::Array(vec![Value::U8(1), Value::U8(2)]),
    ];
    let rows: Vec<V> = (0..8u64)
        .map(|i| V {
            id: i,
            v: vs[i as usize % 4].clone(),
            o: (i % 3 != 0).then_some(i as i64 - 4),
        })
        .collect();
    let got = roundtrip(
        &mut conn,
        "row_variant",
        "id UInt64, v Variant(String, UInt64, Array(UInt8)), o Variant(Int64, String)",
        &rows,
    )
    .await;
    assert_eq!(got, rows);

    // A value no member takes names the Variant's types.
    let e = write_error(
        &mut conn,
        "id UInt64, v Variant(String, UInt64), o Variant(Int64, String)",
        &V {
            id: 0,
            v: Value::Bool(true),
            o: None,
        },
    )
    .await;
    assert!(
        matches!(&e, Error::Schema { column, expected, .. }
            if column == "v" && expected == "Variant(String, UInt64)"),
        "{e:?}"
    );
}

#[tokio::test]
async fn variant_lowcardinality_member_rows_roundtrip() {
    let Some(mut conn) = connect().await else {
        return;
    };
    #[derive(Row, Serialize, Deserialize, Debug, PartialEq)]
    struct V {
        id: u64,
        v: chconn::Value,
        s: Option<String>,
    }
    let rows: Vec<V> = (0..6u64)
        .map(|i| V {
            id: i,
            v: if i % 2 == 0 {
                chconn::Value::String(format!("s{}", i % 3))
            } else {
                chconn::Value::U64(i)
            },
            s: (i % 3 != 0).then(|| format!("t{}", i % 2)),
        })
        .collect();
    let got = roundtrip(
        &mut conn,
        "row_variant_lc",
        "id UInt64, v Variant(LowCardinality(String), UInt64), \
         s Variant(LowCardinality(String), Array(UInt8))",
        &rows,
    )
    .await;
    assert_eq!(got, rows);
}

#[tokio::test]
async fn dynamic_rows_roundtrip() {
    use chconn::Value;
    let Some(mut conn) = connect().await else {
        return;
    };
    #[derive(Row, Serialize, Deserialize, Debug, PartialEq, Clone)]
    struct D {
        id: u64,
        d: Value,
        n: Option<i64>,
    }
    let row = |id, d, n| D { id, d, n };
    let rows = vec![
        row(0, Value::I64(-7), Some(1)),
        row(1, Value::String("hi".into()), None),
        row(2, Value::Null, Some(-3)),
        row(3, Value::U64(u64::MAX), Some(4)),
        row(4, Value::Array(vec![Value::I8(1), Value::F64(2.5)]), None),
        row(5, Value::Array(vec![]), Some(5)),
        row(6, Value::Bool(true), Some(6)),
        row(7, Value::F32(0.5), Some(7)),
        row(8, Value::U8(3), Some(8)),
    ];
    let got = roundtrip(
        &mut conn,
        "row_dynamic",
        "id UInt64, d Dynamic, n Dynamic",
        &rows,
    )
    .await;
    // Values are written as the type inferred for them: integers as Int64
    // (UInt64 past its maximum), floats as Float64, an array of integers and
    // floats as Array(Float64), an empty array as Array(String).
    let mut want = rows.clone();
    want[4].d = Value::Array(vec![Value::F64(1.0), Value::F64(2.5)]);
    want[7].d = Value::F64(0.5);
    want[8].d = Value::I64(3);
    assert_eq!(got, want);

    // A map has no inferred type.
    let e = write_error(
        &mut conn,
        "id UInt64, d Dynamic, n Dynamic",
        &row(0, Value::Object(vec![("a".into(), Value::I64(1))]), None),
    )
    .await;
    assert_eq!(schema_column(&e), "d", "{e:?}");
}

/// A `Dynamic(max_types=1)` holds one type; the server keeps the others in
/// the shared variant, which reads back the same.
#[tokio::test]
async fn dynamic_shared_variant_rows() {
    use chconn::Value;
    let Some(mut conn) = connect().await else {
        return;
    };
    #[derive(Row, Deserialize, Debug, PartialEq)]
    struct D {
        id: u64,
        d: Value,
    }
    create(
        &mut conn,
        "row_dynamic_shared",
        "id UInt64, d Dynamic(max_types=1)",
    )
    .await;
    conn.exec(
        "INSERT INTO row_dynamic_shared SETTINGS async_insert = 0 VALUES \
         (1, 42::Int64), (2, 'str'), (3, [1, 2]::Array(Int64))",
    )
    .await
    .unwrap();
    // `VALUES` would infer NULL as the Int64 0.
    conn.exec("INSERT INTO row_dynamic_shared SETTINGS async_insert = 0 SELECT 4, NULL")
        .await
        .unwrap();
    let shared = shared_rows(
        &mut conn,
        "SELECT countIf(isDynamicElementInSharedData(d)) AS n FROM row_dynamic_shared",
    )
    .await;
    assert_eq!(shared, 2);
    let got: Vec<D> = fetch_all(&mut conn, "row_dynamic_shared").await;
    conn.exec("DROP TABLE row_dynamic_shared").await.unwrap();
    let want = vec![
        D {
            id: 1,
            d: Value::I64(42),
        },
        D {
            id: 2,
            d: Value::String("str".into()),
        },
        D {
            id: 3,
            d: Value::Array(vec![Value::I64(1), Value::I64(2)]),
        },
        D {
            id: 4,
            d: Value::Null,
        },
    ];
    assert_eq!(got, want);
}

#[tokio::test]
async fn json_rows_roundtrip() {
    use chconn::Value;
    use serde_json::json;
    let Some(mut conn) = connect().await else {
        return;
    };
    #[derive(Row, Serialize, Deserialize, Debug, PartialEq)]
    struct J {
        id: u64,
        j: serde_json::Value,
    }
    let rows = vec![
        J {
            id: 0,
            j: json!({"a": {"b": 1}, "c": "x", "d": [1, 2], "e": {"f": 2.5, "g": null}}),
        },
        J {
            id: 1,
            j: json!({"a": {"b": 2}, "c": "y"}),
        },
        J {
            id: 2,
            j: json!({"h": -1, "i": {"j": {"k": []}}}),
        },
    ];
    let got = roundtrip(
        &mut conn,
        "row_json",
        "id UInt64, j JSON(a.b UInt32)",
        &rows,
    )
    .await;
    // A NULL leaves its path out; a typed path the row leaves out reads its
    // type's default.
    let want = vec![
        J {
            id: 0,
            j: json!({"a": {"b": 1}, "c": "x", "d": [1, 2], "e": {"f": 2.5}}),
        },
        J {
            id: 1,
            j: json!({"a": {"b": 2}, "c": "y"}),
        },
        J {
            id: 2,
            j: json!({"a": {"b": 0}, "h": -1, "i": {"j": {"k": []}}}),
        },
    ];
    assert_eq!(got, want);

    #[derive(Row, Serialize, Deserialize, Debug, PartialEq)]
    struct JV {
        id: u64,
        j: Value,
    }
    let obj = |kv: Vec<(&str, Value)>| {
        Value::Object(kv.into_iter().map(|(k, v)| (k.to_string(), v)).collect())
    };
    let rows = vec![JV {
        id: 0,
        j: obj(vec![
            ("z", Value::String("last".into())),
            ("a", obj(vec![("b", Value::U32(5)), ("c", Value::I8(-1))])),
            ("m", Value::Array(vec![Value::U64(1), Value::U64(2)])),
        ]),
    }];
    let got = roundtrip(
        &mut conn,
        "row_json_value",
        "id UInt64, j JSON(a.b UInt32)",
        &rows,
    )
    .await;
    // Keys in path order; the dynamic paths as their inferred types.
    let want = vec![JV {
        id: 0,
        j: obj(vec![
            ("a", obj(vec![("b", Value::U32(5)), ("c", Value::I64(-1))])),
            ("m", Value::Array(vec![Value::I64(1), Value::I64(2)])),
            ("z", Value::String("last".into())),
        ]),
    }];
    assert_eq!(got, want);
}

/// A row past `max_dynamic_paths` keeps its other paths in the shared data,
/// which a `serde_json::Value` reads with the rest.
#[tokio::test]
async fn json_shared_paths_rows() {
    use serde_json::json;
    let Some(mut conn) = connect().await else {
        return;
    };
    #[derive(Row, Deserialize, Debug, PartialEq)]
    struct J {
        id: u64,
        j: serde_json::Value,
    }
    create(
        &mut conn,
        "row_json_shared",
        "id UInt64, j JSON(max_dynamic_paths=1)",
    )
    .await;
    conn.exec(
        r#"INSERT INTO row_json_shared SETTINGS async_insert = 0 VALUES
           (1, '{"a": 1, "b": "x", "c": {"d": [1, 2]}}'), (2, '{"b": "y"}'), (3, '{}')"#,
    )
    .await
    .unwrap();
    let shared = shared_rows(
        &mut conn,
        "SELECT countIf(notEmpty(JSONSharedDataPaths(j))) AS n FROM row_json_shared",
    )
    .await;
    assert_eq!(shared, 2);
    let got: Vec<J> = fetch_all(&mut conn, "row_json_shared").await;
    conn.exec("DROP TABLE row_json_shared").await.unwrap();
    let want = vec![
        J {
            id: 1,
            j: json!({"a": 1, "b": "x", "c": {"d": [1, 2]}}),
        },
        J {
            id: 2,
            j: json!({"b": "y"}),
        },
        J {
            id: 3,
            j: json!({}),
        },
    ];
    assert_eq!(got, want);
}

/// A path with a value and paths nested under it (`a` and `a.b`) cannot be
/// one object: the row is an error naming the column.
#[tokio::test]
async fn json_path_with_value_and_nested_paths_is_an_error() {
    #[allow(dead_code)]
    #[derive(Row, Deserialize, Debug)]
    struct J {
        j: serde_json::Value,
    }
    let Some(e) = first_error::<J>(r#"SELECT '{"a": 1, "a.b": 2}'::JSON AS j"#).await else {
        return;
    };
    assert!(e.contains("`j`") && e.contains("`a`"), "{e}");
}

/// The check of typed paths below a Map compares only String keys: no server
/// has another key type there.
#[tokio::test]
async fn json_typed_maps_have_string_keys() {
    let Some(mut conn) = connect().await else {
        return;
    };
    conn.exec("DROP TABLE IF EXISTS rows_json_typed_map")
        .await
        .unwrap();
    for (key, ok) in [
        ("String", true),
        ("LowCardinality(String)", true),
        ("FixedString(1)", false),
        ("LowCardinality(FixedString(1))", false),
        ("Int64", false),
        ("Bool", false),
        ("UUID", false),
        ("IPv4", false),
        ("IPv6", false),
        ("Date", false),
        ("DateTime", false),
        ("Enum8('a' = 1)", false),
        ("Float64", false),
    ] {
        for ty in [
            "Map(K, Int64)",
            "Array(Map(K, Int64))",
            "JSON(q Map(K, Int64))",
        ] {
            let ty = ty.replace('K', key);
            let r = conn
                .query(&format!(
                    "CREATE TABLE rows_json_typed_map (j JSON(p {ty})) ENGINE = Memory"
                ))
                .setting("allow_experimental_json_type", 1)
                .setting("allow_suspicious_low_cardinality_types", 1)
                .exec()
                .await;
            assert_eq!(r.is_ok(), ok, "{ty}: {r:?}");
            if ok {
                conn.exec("DROP TABLE rows_json_typed_map").await.unwrap();
            }
        }
    }
}

/// A nested struct and a map at a typed path, against the server's own text of
/// the row; a type that takes no object is refused by its path.
#[tokio::test]
async fn json_row_objects_at_typed_paths() {
    #[derive(Serialize, Deserialize, Debug, PartialEq, Clone)]
    struct Outer<T> {
        p: T,
    }
    #[derive(Serialize, Deserialize, Debug, PartialEq, Clone)]
    struct Inner {
        a: i64,
    }
    type Map = std::collections::BTreeMap<String, i64>;
    #[derive(Row, Serialize, Deserialize, Debug, PartialEq, Clone)]
    struct R {
        id: u64,
        s: Outer<Inner>,
        m: Outer<Map>,
    }
    #[derive(Row, Deserialize, Debug)]
    struct Struct {
        #[allow(dead_code)]
        s: Outer<Inner>,
    }
    let Some(mut conn) = connect().await else {
        return;
    };
    let row = R {
        id: 1,
        s: Outer { p: Inner { a: 7 } },
        m: Outer {
            p: Map::from([("a".into(), 7)]),
        },
    };
    let text = r#"'{"p": {"a": 7}}'"#;
    for (ty, written) in [
        ("JSON", true),
        ("JSON(p JSON)", true),
        ("JSON(p Map(String, Int64))", true),
        ("JSON(p Variant(Int64, Map(String, Int64)))", true),
        ("JSON(p.a Int64)", true),
        ("JSON(p Dynamic)", false),
        ("JSON(p Variant(Int64, JSON))", false),
    ] {
        let mut cur = conn
            .query(&format!(
                "SELECT 1::UInt64 AS id, {text}::{ty} AS s, {text}::{ty} AS m"
            ))
            .fetch::<R>()
            .await
            .unwrap();
        assert_eq!(cur.next().await.unwrap().unwrap(), row, "{ty}");
        drop(cur);
        let columns = format!("id UInt64, s {ty}, m {ty}");
        if !written {
            let e = write_error(&mut conn, &columns, &row).await.to_string();
            assert!(e.contains("JSON path p "), "{ty}: {e}");
            continue;
        }
        create(&mut conn, "row_json_objects", &columns).await;
        insert_all(&mut conn, "row_json_objects", std::slice::from_ref(&row)).await;
        let got: Vec<R> = fetch_all(&mut conn, "row_json_objects").await;
        assert_eq!(got, std::slice::from_ref(&row), "{ty}");
        let same = r#"SELECT throwIf(toJSONString(s) != '{"p":{"a":7}}' OR
            toJSONString(m) != '{"p":{"a":7}}') FROM row_json_objects"#;
        conn.exec(same).await.unwrap();
        conn.exec("DROP TABLE row_json_objects").await.unwrap();
    }
    // A Tuple is read by a struct, and written from a tuple alone.
    let tuple = "JSON(p Tuple(a Int64))";
    let mut cur = conn
        .query(&format!("SELECT {text}::{tuple} AS s"))
        .fetch::<Struct>()
        .await
        .unwrap();
    assert_eq!(cur.next().await.unwrap().unwrap().s, row.s);
    drop(cur);
    let e = write_error(&mut conn, &format!("id UInt64, s {tuple}, m {tuple}"), &row).await;
    assert!(e.to_string().contains("JSON path p "), "{e}");
    // Both typed: the server has a value at each, which is no one object.
    for ty in ["JSON", "Map(String, Int64)"] {
        let ty = format!("JSON(p {ty}, p.a Int64)");
        let e = write_error(&mut conn, &format!("id UInt64, s {ty}, m {ty}"), &row).await;
        assert!(e.to_string().contains("path p.a, typed too"), "{e}");
        let e = first_error::<Struct>(&format!("SELECT {text}::{ty} AS s")).await;
        assert!(e.unwrap().contains("path `p` holds a value"));
    }
}

#[tokio::test]
async fn json_row_typed_path_mismatch_errors() {
    use serde_json::json;
    let Some(mut conn) = connect().await else {
        return;
    };
    #[derive(Row, Serialize, Deserialize, Debug, PartialEq)]
    struct J {
        id: u64,
        j: serde_json::Value,
    }
    let bad = J {
        id: 1,
        j: json!({"x": 1, "a": {"b": "text"}}),
    };
    let e = write_error(&mut conn, "id UInt64, j JSON(a.b UInt32)", &bad).await;
    assert!(
        matches!(&e, Error::Schema { column, got, .. } if column == "j" && got.contains("a.b")),
        "{e:?}"
    );

    // The failed row leaves nothing behind: the next one is written alone.
    create(
        &mut conn,
        "row_json_mismatch",
        "id UInt64, j JSON(a.b UInt32)",
    )
    .await;
    let mut ins = conn
        .query("INSERT INTO row_json_mismatch")
        .setting("async_insert", 0)
        .insert_rows::<J>()
        .await
        .unwrap();
    ins.write(&bad).await.unwrap_err();
    let good = J {
        id: 2,
        j: json!({"a": {"b": 3}, "y": "z"}),
    };
    ins.write(&good).await.unwrap();
    assert_eq!(ins.end().await.unwrap(), 1);
    let got: Vec<J> = fetch_all(&mut conn, "row_json_mismatch").await;
    conn.exec("DROP TABLE row_json_mismatch").await.unwrap();
    assert_eq!(got, vec![good]);
}

/// A row of `Value`s read from columns of many types, written back to a
/// table of the same types, reads back the same.
#[tokio::test]
async fn value_serde_matches_columns() {
    use chconn::Value;
    use chconn::types::{I256, U256};
    let Some(mut conn) = connect().await else {
        return;
    };
    #[derive(Row, Serialize, Deserialize, Debug, PartialEq, Clone)]
    struct R {
        id: u64,
        i8: Value,
        u64: Value,
        i128: Value,
        i256: Value,
        f32: Value,
        s: Value,
        fs: Value,
        uuid: Value,
        date: Value,
        n: Value,
        a: Value,
        t: Value,
        m: Value,
        mu: Value,
        lc: Value,
        v: Value,
        d: Value,
        j: Value,
        b: Value,
        i16: Value,
        u32: Value,
        u128: Value,
        u256: Value,
        f64: Value,
        tu: Value,
    }
    let columns = "id UInt64, i8 Int8, u64 UInt64, i128 Int128, i256 Int256, f32 Float32, \
                   s String, fs FixedString(2), uuid UUID, date Date, n Nullable(String), \
                   a Array(Nullable(Int32)), t Tuple(UInt8, String), m Map(String, UInt16), \
                   mu Map(UInt8, String), lc LowCardinality(String), \
                   v Variant(String, UInt64), d Dynamic, j JSON, b Bool, i16 Int16, \
                   u32 UInt32, u128 UInt128, u256 UInt256, f64 Float64, \
                   tu Tuple(Int64, Array(String))";
    create(&mut conn, "row_value_a", columns).await;
    conn.exec(
        "INSERT INTO row_value_a SETTINGS async_insert = 0 VALUES \
         (1, -5, 18446744073709551615, -170141183460469231731687303715884105728, -2, 1.5, \
          'hé', 'ab', '00000000-0000-0000-0000-000000000001', '1970-01-03', NULL, \
          [1, NULL], (7, 'x'), {'k': 9}, {3: 'three'}, 'low', 42, 'dyn', '{\"p\": {\"q\": 1}}', true, -300, 4000000000, \
          340282366920938463463374607431768211455, 5, -0.25, (-1, ['x', 'y']))",
    )
    .await
    .unwrap();
    let got: Vec<R> = fetch_all(&mut conn, "row_value_a").await;
    conn.exec("DROP TABLE row_value_a").await.unwrap();
    let mut uuid = vec![0; 16];
    uuid[15] = 1;
    let want = R {
        id: 1,
        i8: Value::I8(-5),
        u64: Value::U64(u64::MAX),
        i128: Value::I128(i128::MIN),
        i256: Value::I256(I256::from(-2)),
        f32: Value::F32(1.5),
        s: Value::String("hé".into()),
        fs: Value::Bytes(b"ab".to_vec()),
        uuid: Value::Bytes(uuid),
        date: Value::U16(2),
        n: Value::Null,
        a: Value::Array(vec![Value::I32(1), Value::Null]),
        t: Value::Array(vec![Value::U8(7), Value::String("x".into())]),
        m: Value::Object(vec![("k".into(), Value::U16(9))]),
        mu: Value::Map(vec![(Value::U8(3), Value::String("three".into()))]),
        lc: Value::String("low".into()),
        v: Value::U64(42),
        d: Value::String("dyn".into()),
        j: Value::Object(vec![(
            "p".into(),
            Value::Object(vec![("q".into(), Value::I64(1))]),
        )]),
        b: Value::Bool(true),
        i16: Value::I16(-300),
        u32: Value::U32(4_000_000_000),
        u128: Value::U128(u128::MAX),
        u256: Value::U256(U256::from(5u128)),
        f64: Value::F64(-0.25),
        tu: Value::Array(vec![
            Value::I64(-1),
            Value::Array(vec![Value::String("x".into()), Value::String("y".into())]),
        ]),
    };
    assert_eq!(got, vec![want.clone()]);

    // Written back, as read and with the wide integers as bytes and the
    // tuple as a tuple.
    let mut wide = want.clone();
    wide.id = 2;
    wide.i256 = Value::Bytes(I256::from(-2).0.to_vec());
    wide.u256 = Value::Bytes(U256::from(5u128).0.to_vec());
    wide.tu = Value::Tuple(vec![
        Value::I64(-1),
        Value::Array(vec![Value::String("x".into()), Value::String("y".into())]),
    ]);
    let back = roundtrip(&mut conn, "row_value_b", columns, &[want.clone(), wide]).await;
    let mut want2 = want.clone();
    want2.id = 2;
    assert_eq!(back, vec![want, want2]);
}

/// A `Bool` reads as a bool wherever it is: as a column, in a Nullable, an
/// Array, a Variant, a Dynamic (typed or shared) and a JSON path (dynamic or
/// shared); `bool` and `u8` fields read it too.
#[tokio::test]
async fn bool_rows_roundtrip() {
    use chconn::Value;
    use serde_json::json;
    let Some(mut conn) = connect().await else {
        return;
    };
    #[derive(Row, Serialize, Deserialize, Debug, PartialEq, Clone)]
    struct B {
        id: u64,
        b: Value,
        n: Value,
        a: Value,
        v: Value,
        d: Value,
        j: Value,
    }
    let columns = "id UInt64, b Bool, n Nullable(Bool), a Array(Bool), \
                   v Variant(Bool, String), d Dynamic, j JSON";
    let t = Value::Bool(true);
    let f = Value::Bool(false);
    let rows = vec![
        B {
            id: 1,
            b: t.clone(),
            n: f.clone(),
            a: Value::Array(vec![t.clone(), f.clone()]),
            v: t.clone(),
            d: f.clone(),
            j: Value::Object(vec![
                ("f".into(), t.clone()),
                ("g".into(), Value::Array(vec![f.clone()])),
            ]),
        },
        B {
            id: 2,
            b: f.clone(),
            n: Value::Null,
            a: Value::Array(vec![]),
            v: Value::String("s".into()),
            d: t.clone(),
            j: Value::Object(vec![]),
        },
    ];
    create(&mut conn, "row_bool", columns).await;
    insert_all(&mut conn, "row_bool", &rows).await;
    let got: Vec<B> = fetch_all(&mut conn, "row_bool").await;
    assert_eq!(got, rows);

    #[derive(Row, Deserialize, Debug, PartialEq)]
    struct J {
        id: u64,
        b: serde_json::Value,
        n: serde_json::Value,
        a: serde_json::Value,
        v: serde_json::Value,
        d: serde_json::Value,
        j: serde_json::Value,
    }
    let got: Vec<J> = fetch_all(&mut conn, "row_bool").await;
    let want = vec![
        J {
            id: 1,
            b: json!(true),
            n: json!(false),
            a: json!([true, false]),
            v: json!(true),
            d: json!(false),
            j: json!({"f": true, "g": [false]}),
        },
        J {
            id: 2,
            b: json!(false),
            n: json!(null),
            a: json!([]),
            v: json!("s"),
            d: json!(true),
            j: json!({}),
        },
    ];
    assert_eq!(got, want);

    // `bool` and `u8` fields, the `u8` one read directly.
    #[derive(Row, Deserialize, Debug, PartialEq)]
    struct N {
        id: u64,
        b: bool,
        u: u8,
        o: Option<u8>,
        f: f64,
    }
    let mut cur = conn
        .query("SELECT id, b, b AS u, n AS o, b AS f FROM row_bool ORDER BY id")
        .fetch::<N>()
        .await
        .unwrap();
    let mut got = Vec::new();
    while let Some(r) = cur.next().await.unwrap() {
        got.push(r);
    }
    drop(cur);
    assert_eq!(
        got,
        [
            N {
                id: 1,
                b: true,
                u: 1,
                o: Some(0),
                f: 1.0
            },
            N {
                id: 2,
                b: false,
                u: 0,
                o: None,
                f: 0.0
            }
        ]
    );
    conn.exec("DROP TABLE row_bool").await.unwrap();

    // Shared: a Bool past Dynamic(max_types=1) and past max_dynamic_paths=1.
    #[derive(Row, Deserialize, Debug, PartialEq)]
    struct S {
        id: u64,
        d: Value,
        j: serde_json::Value,
    }
    create(
        &mut conn,
        "row_bool_shared",
        "id UInt64, d Dynamic(max_types=1), j JSON(max_dynamic_paths=1)",
    )
    .await;
    conn.exec(
        r#"INSERT INTO row_bool_shared SETTINGS async_insert = 0 VALUES
           (1, 1::Int64, '{"a": 1, "f": true}'), (2, true, '{"f": false, "g": [true]}')"#,
    )
    .await
    .unwrap();
    let shared = shared_rows(
        &mut conn,
        "SELECT countIf(isDynamicElementInSharedData(d)) + \
         countIf(notEmpty(JSONSharedDataPaths(j))) AS n FROM row_bool_shared",
    )
    .await;
    assert_eq!(shared, 3);
    let got: Vec<S> = fetch_all(&mut conn, "row_bool_shared").await;
    conn.exec("DROP TABLE row_bool_shared").await.unwrap();
    assert_eq!(
        got,
        [
            S {
                id: 1,
                d: Value::I64(1),
                j: json!({"a": 1, "f": true}),
            },
            S {
                id: 2,
                d: Value::Bool(true),
                j: json!({"f": false, "g": [true]}),
            }
        ]
    );
}

/// A Variant row goes to the member of the value's own type, else of its
/// inferred type, else a plain integer member that holds it; never to a
/// member that would change it.
#[tokio::test]
async fn variant_write_picks_the_exact_member() {
    use chconn::Value;
    let Some(mut conn) = connect().await else {
        return;
    };
    #[derive(Row, Serialize, Debug)]
    struct One {
        v: Value,
    }
    for (ty, v) in [
        ("Variant(Date, String)", Value::I64(5)),
        ("Variant(Decimal(9, 2), String)", Value::I64(5)),
        ("Variant(DateTime, Float64)", Value::U32(5)),
        ("Variant(Bool, String)", Value::U8(1)),
        ("Variant(String, UInt64)", Value::I64(-1)),
        ("Variant(Int8, String)", Value::I64(300)),
        (
            "Variant(FixedString(3), UInt8)",
            Value::String("abc".into()),
        ),
    ] {
        let e = write_error(&mut conn, &format!("v {ty}"), &One { v: v.clone() }).await;
        assert!(
            matches!(&e, Error::Schema { column, expected, .. } if column == "v" && expected == ty),
            "{ty} {v:?}: {e:?}"
        );
    }

    #[derive(Row, Serialize, Deserialize, Debug, PartialEq, Clone)]
    struct V {
        id: u64,
        a: Value,
        b: Value,
        c: Value,
        d: Value,
    }
    let uuid = Value::Bytes((1..=16).collect());
    let rows = vec![
        V {
            id: 1,
            a: Value::U64(5),
            b: uuid.clone(),
            c: Value::U8(7),
            d: Value::I8(-3),
        },
        V {
            id: 2,
            a: Value::I64(5),
            b: Value::Bytes(b"text".to_vec()),
            c: Value::I64(-7),
            d: Value::U64(70000),
        },
    ];
    conn.exec("DROP TABLE IF EXISTS row_variant_exact")
        .await
        .unwrap();
    // Members of similar types are allowed only by this setting.
    conn.query(
        "CREATE TABLE row_variant_exact (id UInt64, a Variant(Int64, UInt64), \
         b Variant(String, UUID), c Variant(Int16, UInt8), d Variant(Int64, String, UInt32)) \
         ENGINE = MergeTree ORDER BY id",
    )
    .setting("allow_suspicious_variant_types", 1)
    .exec()
    .await
    .unwrap();
    insert_all(&mut conn, "row_variant_exact", &rows).await;
    let got: Vec<V> = fetch_all(&mut conn, "row_variant_exact").await;
    conn.exec("DROP TABLE row_variant_exact").await.unwrap();
    // `c`'s -7 has no Int64 member: it widens to Int16; `d`'s Int8 and
    // UInt64 are inferred as Int64.
    let mut want = rows.clone();
    want[1].b = Value::String("text".into());
    want[1].c = Value::I16(-7);
    want[0].d = Value::I64(-3);
    want[1].d = Value::I64(70000);
    assert_eq!(got, want);

    // A UUID read into a Value goes back as a UUID.
    create(
        &mut conn,
        "row_variant_uuid",
        "id UInt64, b Variant(String, UUID)",
    )
    .await;
    conn.exec(
        "INSERT INTO row_variant_uuid SETTINGS async_insert = 0 \
         SELECT 1, '01020304-0506-0708-090a-0b0c0d0e0f10'::UUID",
    )
    .await
    .unwrap();
    #[derive(Row, Serialize, Deserialize, Debug, PartialEq, Clone)]
    struct U {
        id: u64,
        b: Value,
    }
    let read: Vec<U> = fetch_all(&mut conn, "row_variant_uuid").await;
    conn.exec("DROP TABLE row_variant_uuid").await.unwrap();
    assert_eq!(read, [U { id: 1, b: uuid }]);
    let back = roundtrip(
        &mut conn,
        "row_variant_uuid2",
        "id UInt64, b Variant(String, UUID)",
        &read,
    )
    .await;
    assert_eq!(back, read);
    #[derive(Row, Deserialize)]
    struct T {
        t: String,
    }
    create(
        &mut conn,
        "row_variant_uuid3",
        "id UInt64, b Variant(String, UUID)",
    )
    .await;
    insert_all(&mut conn, "row_variant_uuid3", &read).await;
    let mut cur = conn
        .query("SELECT toString(variantType(b)) AS t FROM row_variant_uuid3")
        .fetch::<T>()
        .await
        .unwrap();
    assert_eq!(cur.next().await.unwrap().unwrap().t, "UUID");
    while cur.next().await.unwrap().is_some() {}
    drop(cur);
    conn.exec("DROP TABLE row_variant_uuid3").await.unwrap();
}

/// Rows are not written to a JSON type with a `SKIP REGEXP`, whose paths
/// cannot be matched here; an exact `SKIP` path is left out.
#[tokio::test]
async fn json_skip_rows() {
    use serde_json::json;
    let Some(mut conn) = connect().await else {
        return;
    };
    #[derive(Row, Serialize, Deserialize, Debug, PartialEq)]
    struct J {
        id: u64,
        j: serde_json::Value,
    }
    create(
        &mut conn,
        "row_json_regexp",
        "id UInt64, j JSON(SKIP REGEXP 'x.*')",
    )
    .await;
    let mut ins = conn
        .query("INSERT INTO row_json_regexp")
        .insert_rows::<J>()
        .await
        .unwrap();
    let e = ins
        .write(&J {
            id: 1,
            j: json!({"a": 1}),
        })
        .await
        .unwrap_err();
    assert_eq!(ins.end().await.unwrap(), 0);
    conn.exec("DROP TABLE row_json_regexp").await.unwrap();
    assert!(
        matches!(&e, Error::Unsupported(m) if m.contains("SKIP REGEXP")),
        "{e:?}"
    );
    let got = roundtrip(
        &mut conn,
        "row_json_skip",
        "id UInt64, j JSON(SKIP s)",
        &[J {
            id: 1,
            j: json!({"a": 1, "s": {"t": 2}, "st": 3}),
        }],
    )
    .await;
    assert_eq!(
        got,
        [J {
            id: 1,
            j: json!({"a": 1, "st": 3}),
        }]
    );
}

/// A block may hold more Dynamic types and JSON paths than the type's max:
/// the server keeps the rest as shared values.
#[tokio::test]
async fn rows_past_the_type_maximums() {
    use chconn::Value;
    let Some(mut conn) = connect().await else {
        return;
    };
    #[derive(Row, Serialize, Deserialize, Debug, PartialEq)]
    struct D {
        id: u64,
        d: Value,
    }
    let rows = vec![
        D {
            id: 1,
            d: Value::I64(1),
        },
        D {
            id: 2,
            d: Value::String("two".into()),
        },
        D {
            id: 3,
            d: Value::Array(vec![Value::F64(3.5)]),
        },
    ];
    let got = roundtrip(
        &mut conn,
        "row_dynamic_past_max",
        "id UInt64, d Dynamic(max_types=1)",
        &rows,
    )
    .await;
    assert_eq!(got, rows);

    #[derive(Row, Serialize, Deserialize, Debug, PartialEq)]
    struct J {
        id: u64,
        j: serde_json::Value,
    }
    let object: serde_json::Map<String, serde_json::Value> = (0..1100)
        .map(|i| (format!("k{i}"), serde_json::json!(i)))
        .collect();
    let rows = vec![J {
        id: 1,
        j: serde_json::Value::Object(object),
    }];
    let got = roundtrip(&mut conn, "row_json_past_max", "id UInt64, j JSON", &rows).await;
    assert_eq!(got, rows);
}

/// Bytes that more than one Variant member takes (16 for a UUID or a
/// FixedString(16)) are an error, not written to the first; a wide integer
/// reads into a `Value` as itself, so it goes back to its own member.
#[tokio::test]
async fn variant_byte_members() {
    use chconn::Value;
    use chconn::types::I256;
    let Some(mut conn) = connect().await else {
        return;
    };
    #[derive(Row, Serialize, Deserialize, Debug, PartialEq, Clone)]
    struct V {
        id: u64,
        v: Value,
    }
    async fn read_back(conn: &mut Conn, table: &str, columns: &str, sql: &str) -> Vec<V> {
        create(conn, table, columns).await;
        conn.exec(&format!(
            "INSERT INTO {table} SETTINGS async_insert = 0 {sql}"
        ))
        .await
        .unwrap();
        let got = fetch_all(conn, table).await;
        conn.exec(&format!("DROP TABLE {table}")).await.unwrap();
        got
    }

    let columns = "id UInt64, v Variant(FixedString(16), UUID)";
    let read = read_back(
        &mut conn,
        "row_variant_bytes16",
        columns,
        "SELECT 1, '01020304-0506-0708-090a-0b0c0d0e0f10'::UUID",
    )
    .await;
    assert_eq!(
        read,
        [V {
            id: 1,
            v: Value::Bytes((1..=16).collect())
        }]
    );
    let e = write_error(&mut conn, columns, &read[0]).await;
    assert!(
        matches!(&e, Error::Schema { column, got, .. }
            if column == "v" && got.contains("FixedString(16), UUID")),
        "{e:?}"
    );

    let columns = "id UInt64, v Variant(FixedString(32), Int256)";
    let read = read_back(
        &mut conn,
        "row_variant_bytes32",
        columns,
        "SELECT 1, toInt256(-5)",
    )
    .await;
    assert_eq!(
        read,
        [V {
            id: 1,
            v: Value::I256(I256::from(-5))
        }]
    );
    let back = roundtrip(&mut conn, "row_variant_i256", columns, &read).await;
    assert_eq!(back, read);

    // As much inside an Array or a Tuple.
    for (columns, v) in [
        (
            "id UInt64, v Variant(Array(FixedString(16)), Array(UUID))",
            Value::Array(vec![Value::Bytes(vec![1; 16])]),
        ),
        (
            "id UInt64, v Variant(Tuple(FixedString(16)), Tuple(UUID))",
            Value::Tuple(vec![Value::Bytes(vec![1; 16])]),
        ),
    ] {
        let e = write_error(&mut conn, columns, &V { id: 1, v }).await;
        assert!(
            matches!(&e, Error::Schema { column, got, .. }
                if column == "v" && got.contains("FixedString(16)") && got.contains("UUID")),
            "{columns}: {e:?}"
        );
    }

    let e = write_error(
        &mut conn,
        "id UInt64, v Variant(Int256, UInt256)",
        &V {
            id: 1,
            v: Value::Bytes(vec![0; 32]),
        },
    )
    .await;
    assert!(
        matches!(&e, Error::Schema { got, .. } if got.contains("Int256, UInt256")),
        "{e:?}"
    );
}

/// A shared value cannot be borrowed: a `&str` field's error says so, and
/// another field's error does not.
#[tokio::test]
async fn shared_value_errors() {
    #[allow(dead_code)]
    #[derive(Row, Deserialize, Debug)]
    struct S<'a> {
        d: &'a str,
    }
    #[allow(dead_code)]
    #[derive(Row, Deserialize, Debug)]
    struct I {
        d: i64,
    }
    let sql = "SELECT 'x'::Dynamic(max_types=0) AS d";
    let Some(e) = first_error::<S<'_>>(sql).await else {
        return;
    };
    assert!(e.contains("`d`") && e.contains("shared data"), "{e}");
    let e = first_error::<I>(sql).await.unwrap();
    assert!(e.contains("`d`") && !e.contains("shared data"), "{e}");
}

#[tokio::test]
async fn nested_struct_of_another_length_than_its_tuple_is_an_error() {
    #[allow(dead_code)]
    #[derive(Deserialize, Debug, PartialEq)]
    struct Inner {
        a: u8,
        b: String,
    }
    #[allow(dead_code)]
    #[derive(Row, Deserialize, Debug)]
    struct S {
        t: Inner,
    }
    for sql in [
        "SELECT (1, 'a', 7) AS t",
        "SELECT tuple(1, 'a', 7)::Tuple(a UInt8, b String, c UInt8) AS t",
        "SELECT tuple(1) AS t",
        "SELECT [1, 2, 3] AS t",
        "SELECT CAST((toUInt8(1), 'a', toUInt8(7)) AS Dynamic) AS t",
        "SELECT CAST((toUInt8(1), 'a', toUInt8(7)) AS Dynamic(max_types=0)) AS t",
    ] {
        if let Some(e) = first_error::<S>(sql).await {
            assert!(
                e.contains("`t`") && e.contains("invalid length"),
                "{sql}: {e}"
            );
        }
    }
    let Some(mut conn) = connect().await else {
        return;
    };
    for sql in [
        "SELECT (toUInt8(1), 'a') AS t",
        "SELECT CAST((toUInt8(1), 'a') AS Dynamic(max_types=0)) AS t",
    ] {
        let mut cur = conn.query(sql).fetch::<S>().await.unwrap();
        let s = cur.next().await.unwrap().unwrap();
        assert_eq!(
            s.t,
            Inner {
                a: 1,
                b: "a".into()
            },
            "{sql}"
        );
        assert!(cur.next().await.unwrap().is_none());
    }
}

/// A row with a number that its Enum does not have is refused, and the rows
/// around it are stored.
#[tokio::test]
async fn insert_rows_refuses_numbers_an_enum_does_not_have() {
    #[derive(Row, Serialize, Clone)]
    struct R {
        id: u8,
        e: i8,
        w: i32,
        n: Option<i8>,
        a: Vec<i8>,
        t: (String, i8),
    }
    let Some(mut conn) = connect().await else {
        return;
    };
    let table = "chconn_test_enum_number_rows";
    conn.exec(&format!("DROP TABLE IF EXISTS {table}"))
        .await
        .unwrap();
    let e = "Enum8('a' = 1, 'b' = -2)";
    conn.exec(&format!(
        "CREATE TABLE {table} (id UInt8, e {e}, w Enum16('a' = 1, 'c' = 1000), \
         n Nullable({e}), a Array({e}), t Tuple(String, {e})) ENGINE = Memory"
    ))
    .await
    .unwrap();
    let mut ins = conn
        .query(&format!("INSERT INTO {table}"))
        .insert_rows::<R>()
        .await
        .unwrap();
    let good = R {
        id: 1,
        e: -2,
        w: 1000,
        n: None,
        a: vec![1, -2],
        t: ("s".into(), 1),
    };
    ins.write(&good).await.unwrap();
    type Set = fn(&mut R);
    let bad: [(&str, Set); 5] = [
        ("e", |r| r.e = 5),
        ("w", |r| r.w = 5),
        ("n", |r| r.n = Some(5)),
        ("a", |r| r.a[1] = 5),
        ("t", |r| r.t.1 = 5),
    ];
    for (name, set) in bad {
        let mut row = good.clone();
        set(&mut row);
        let r = ins.write(&row).await;
        let Err(Error::Schema { column, got, .. }) = r else {
            panic!("{name}: {r:?}")
        };
        assert_eq!(column, name);
        assert!(got.starts_with("5 is not a value of the Enum"), "{got}");
    }
    ins.write(&good).await.unwrap();
    assert_eq!(ins.end().await.unwrap(), 2);
    let mut n = Num::<u64>::new();
    let sql = format!("SELECT count() FROM {table} WHERE toString(e) = 'b'");
    let mut sel = conn.query(&sql).select((&mut n,)).await.unwrap();
    assert!(sel.next().await.unwrap());
    assert_eq!(sel.columns().0.values(), [2]);
    drop(sel);
    conn.exec(&format!("DROP TABLE {table}")).await.unwrap();
}
