//! What a server sends by protocol revision beyond a column's type: sparse
//! columns, and Log and ProfileEvents blocks that are compressed with the
//! data. Integration tests against a live server named by
//! `CHCONN_TEST_URL`; skipped when it is unset.

use chconn::codec::column::{AnyColumn, Column, FixedStr, Nullable, Num, Str, Tuple};
use chconn::{Compression, Config, Conn, Error};

fn config() -> Option<Config> {
    let Ok(url) = std::env::var("CHCONN_TEST_URL") else {
        eprintln!("skipping: CHCONN_TEST_URL not set");
        return None;
    };
    Some(Config::from_url(&url).expect("CHCONN_TEST_URL"))
}

async fn connect() -> Option<Conn> {
    Some(Conn::connect(&config()?).await.expect("connect"))
}

/// A connection with each compression the build has.
async fn connections() -> Vec<(&'static str, Conn)> {
    let Some(cfg) = config() else {
        return Vec::new();
    };
    let methods = [
        ("none", Compression::None),
        #[cfg(feature = "lz4")]
        ("lz4", Compression::Lz4),
        #[cfg(feature = "zstd")]
        ("zstd", Compression::Zstd { level: 1 }),
    ];
    let mut out = Vec::new();
    for (name, c) in methods {
        let mut cfg = cfg.clone();
        cfg.compression = c;
        out.push((name, Conn::connect(&cfg).await.expect("connect")));
    }
    out
}

/// The serialization kinds `table`'s active parts keep, by column and
/// subcolumn.
async fn kinds(conn: &mut Conn, table: &str) -> Vec<(String, String)> {
    let (mut c, mut k) = (Str::new(), Str::new());
    let mut s = conn
        .query(&format!(
            "SELECT c.1, c.2 FROM system.parts_columns \
             ARRAY JOIN arrayConcat([(column, serialization_kind)], \
                 arrayMap((n, k) -> (concat(column, '.', n), k), \
                     subcolumns.names, subcolumns.serializations)) AS c \
             WHERE database = currentDatabase() AND table = '{table}' AND active \
             ORDER BY c.1"
        ))
        .select((&mut c, &mut k))
        .await
        .unwrap();
    let mut out = Vec::new();
    while s.next().await.unwrap() {
        let (c, k) = s.columns();
        for i in 0..c.len() {
            out.push((
                c.get_str(i).unwrap().to_owned(),
                k.get_str(i).unwrap().to_owned(),
            ));
        }
    }
    out
}

/// Row `i` holds a value when `i % 13 == 0`, the default otherwise.
fn set(i: u64) -> bool {
    i.is_multiple_of(13)
}

const ROWS: u64 = 20_000;

type Elems = (Num<u32>, Str, Tuple<(Num<u8>, Str)>);

/// Mostly default values in a MergeTree table that keeps them sparse, read
/// back whole, typed, with and without compression, in blocks of several
/// sizes.
#[tokio::test]
async fn sparse_columns_from_merge_tree() {
    let Some(mut conn) = connect().await else {
        return;
    };
    let table = "chconn_test_sparse";
    conn.exec(&format!("DROP TABLE IF EXISTS {table}"))
        .await
        .unwrap();
    conn.exec(&format!(
        "CREATE TABLE {table} (id UInt64, n UInt64, s String, f FixedString(3), \
         t Tuple(a UInt32, b String, c Tuple(x UInt8, y String))) \
         ENGINE = MergeTree ORDER BY id \
         SETTINGS ratio_of_defaults_for_sparse_serialization = 0.1, min_bytes_for_wide_part = 0"
    ))
    .await
    .unwrap();
    conn.exec(&format!(
        "INSERT INTO {table} SELECT number, \
         if(number % 13 = 0, number, 0), \
         if(number % 13 = 0, concat('s', toString(number), 'é'), ''), \
         if(number % 13 = 0, 'abc', ''), \
         if(number % 13 = 0, (toUInt32(number), toString(number), (toUInt8(number % 200), 'y')), \
            (0, '', (0, ''))) \
         FROM numbers({ROWS})"
    ))
    .await
    .unwrap();
    conn.exec(&format!("OPTIMIZE TABLE {table} FINAL"))
        .await
        .unwrap();
    let k = kinds(&mut conn, table).await;
    for c in ["n", "s", "f", "t.a", "t.b", "t.c.x", "t.c.y"] {
        assert!(
            k.iter().any(|(n, k)| n == c && k.contains("Sparse")),
            "{c} is not sparse: {k:?}"
        );
    }

    for (method, mut conn) in connections().await {
        for block in [1, 7, 1000, 65_536] {
            let mut id = Num::<u64>::new();
            let mut n = Num::<u64>::new();
            let mut s = Str::new();
            let mut f = FixedStr::new(3);
            let mut t = Tuple::<Elems>::default();
            let mut sel = conn
                .query(&format!("SELECT id, n, s, f, t FROM {table} ORDER BY id"))
                .setting("max_block_size", block)
                .select((&mut id, &mut n, &mut s, &mut f, &mut t))
                .await
                .unwrap();
            let mut rows = 0;
            while sel.next().await.unwrap() {
                let (id, n, s, f, t) = sel.columns();
                let (a, b, c) = t.columns();
                let (x, y) = c.columns();
                for (r, &i) in id.values().iter().enumerate() {
                    let on = set(i);
                    let at = format!("{method}, block {block}, id {i}");
                    assert_eq!(n.values()[r], if on { i } else { 0 }, "{at}");
                    let want = if on { format!("s{i}é") } else { String::new() };
                    assert_eq!(s.get_str(r).unwrap(), want, "{at}");
                    assert_eq!(f.get(r), if on { b"abc" } else { &[0; 3] }, "{at}");
                    assert_eq!(a.values()[r], if on { i as u32 } else { 0 }, "{at}");
                    let want = if on { i.to_string() } else { String::new() };
                    assert_eq!(b.get_str(r).unwrap(), want, "{at}");
                    assert_eq!(x.values()[r], if on { (i % 200) as u8 } else { 0 }, "{at}");
                    assert_eq!(y.get_str(r).unwrap(), if on { "y" } else { "" }, "{at}");
                }
                rows += id.len();
            }
            assert_eq!(rows as u64, ROWS, "{method}, block {block}");
        }
        // Read as AnyColumn, and skipped.
        let mut sel = conn
            .query(&format!("SELECT * FROM {table} ORDER BY id"))
            .select_any()
            .await
            .unwrap();
        let mut rows = 0;
        while sel.next().await.unwrap() {
            let cols = sel.columns();
            let AnyColumn::U64(n) = &cols[1] else {
                panic!("{:?}", cols[1].type_name())
            };
            rows += n.len();
        }
        assert_eq!(rows as u64, ROWS);
        drop(sel);
        conn.exec(&format!("SELECT * FROM {table}")).await.unwrap();
    }
    conn.exec(&format!("DROP TABLE {table}")).await.unwrap();
}

/// A Nullable column kept sparse (when the server can): NULL is the
/// default, and the values come without a null map.
#[tokio::test]
async fn sparse_nullable_from_merge_tree() {
    let Some(mut conn) = connect().await else {
        return;
    };
    let table = "chconn_test_sparse_nullable";
    conn.exec(&format!("DROP TABLE IF EXISTS {table}"))
        .await
        .unwrap();
    let created = conn
        .exec(&format!(
            "CREATE TABLE {table} (id UInt64, n Nullable(UInt32), s Nullable(String), \
             t Tuple(a Nullable(UInt64), b UInt8)) \
             ENGINE = MergeTree ORDER BY id \
             SETTINGS ratio_of_defaults_for_sparse_serialization = 0.1, \
             min_bytes_for_wide_part = 0, serialization_info_version = 'with_types', \
             nullable_serialization_version = 'allow_sparse'"
        ))
        .await;
    match created {
        Ok(()) => {}
        // A server without sparse Nullable columns.
        Err(Error::Server(e)) if e.code == 115 => {
            eprintln!("skipping: {}", e.message);
            return;
        }
        Err(e) => panic!("{e}"),
    }
    conn.exec(&format!(
        "INSERT INTO {table} SELECT number, \
         if(number % 13 = 0, toUInt32(number), NULL), \
         if(number % 13 = 0, toString(number), NULL), \
         (if(number % 13 = 0, number, NULL), number % 3) \
         FROM numbers({ROWS})"
    ))
    .await
    .unwrap();
    conn.exec(&format!("OPTIMIZE TABLE {table} FINAL"))
        .await
        .unwrap();
    let k = kinds(&mut conn, table).await;
    for c in ["n", "s", "t.a"] {
        assert!(
            k.iter().any(|(n, k)| n == c && k.contains("Sparse")),
            "{c} is not sparse: {k:?}"
        );
    }
    for (method, mut conn) in connections().await {
        let mut id = Num::<u64>::new();
        let mut n = Nullable::new(Num::<u32>::new());
        let mut s = Nullable::new(Str::new());
        let mut t = Tuple::<(Nullable<Num<u64>>, Num<u8>)>::default();
        let mut sel = conn
            .query(&format!("SELECT id, n, s, t FROM {table} ORDER BY id"))
            .setting("max_block_size", 999)
            .select((&mut id, &mut n, &mut s, &mut t))
            .await
            .unwrap();
        let mut rows = 0;
        while sel.next().await.unwrap() {
            let (id, n, s, t) = sel.columns();
            let (a, b) = t.columns();
            for (r, &i) in id.values().iter().enumerate() {
                let on = set(i);
                let at = format!("{method}, id {i}");
                assert_eq!(n.is_null(r), !on, "{at}");
                assert_eq!(s.is_null(r), !on, "{at}");
                assert_eq!(a.is_null(r), !on, "{at}");
                if on {
                    assert_eq!(n.inner().values()[r], i as u32, "{at}");
                    assert_eq!(s.inner().get_str(r).unwrap(), i.to_string(), "{at}");
                    assert_eq!(a.inner().values()[r], i, "{at}");
                }
                assert_eq!(b.values()[r], (i % 3) as u8, "{at}");
            }
            rows += id.len();
        }
        assert_eq!(rows as u64, ROWS, "{method}");
    }
    conn.exec(&format!("DROP TABLE {table}")).await.unwrap();
}

/// Server logs at every level come between the data blocks, as do profile
/// events; with compression on, both are compressed from revision 54481 on.
#[tokio::test]
async fn logs_between_blocks() {
    for (method, mut conn) in connections().await {
        let mut n = Num::<u64>::new();
        let mut sel = conn
            .query("SELECT number FROM numbers(300000)")
            .setting("send_logs_level", "trace")
            .setting("max_block_size", 1000)
            .select((&mut n,))
            .await
            .unwrap();
        let (mut rows, mut sum) = (0u64, 0u64);
        while sel.next().await.unwrap() {
            for &v in sel.columns().0.values() {
                assert_eq!(v, rows, "{method}");
                rows += 1;
                sum += v;
            }
        }
        assert_eq!((rows, sum), (300_000, 300_000 * 299_999 / 2), "{method}");
        drop(sel);
        conn.query("SELECT sleep(0.1)")
            .setting("send_logs_level", "trace")
            .exec()
            .await
            .unwrap();
        assert!(!conn.is_broken(), "{method}");
    }
}

/// A JSON column with no dynamic paths keeps every path but its typed ones
/// in shared data; read in blocks of several sizes.
#[tokio::test]
async fn json_with_only_shared_data() {
    use chconn::codec::column::{JsonValue, decode_shared};
    for (method, mut conn) in connections().await {
        for block in [1, 3, 1000] {
            let mut sel = conn
                .query(
                    "SELECT number, concat('{\"t\": ', toString(number), \
                     ', \"s\": \"v', toString(number), '\", \"n\": {\"i\": ', toString(number * 2), '}}')\
                     ::JSON(max_dynamic_paths=0, t UInt64) FROM numbers(2000)",
                )
                .setting("max_block_size", block)
                .select_any()
                .await
                .unwrap();
            let mut rows = 0u64;
            while sel.next().await.unwrap() {
                let cols = sel.columns();
                let AnyColumn::U64(id) = &cols[0] else {
                    panic!("{:?}", cols[0].type_name())
                };
                let AnyColumn::Json(j) = &cols[1] else {
                    panic!("{:?}", cols[1].type_name())
                };
                assert_eq!(j.paths().collect::<Vec<_>>(), ["t"], "{method}");
                for (r, &i) in id.values().iter().enumerate() {
                    let at = format!("{method}, block {block}, row {i}");
                    let JsonValue::Typed { col, row, .. } = j.get("t", r) else {
                        panic!("{at}: t")
                    };
                    let AnyColumn::U64(t) = col else {
                        panic!("{at}")
                    };
                    assert_eq!(t.values()[row], i, "{at}");
                    let mut shared: Vec<(String, String)> = j
                        .shared(r)
                        .map(|(p, b)| {
                            let (ty, c) = decode_shared(b).unwrap();
                            let v = match &c {
                                AnyColumn::I64(n) => n.values()[0].to_string(),
                                AnyColumn::Str(s) => s.get_str(0).unwrap().to_owned(),
                                c => panic!("{at}: {ty} {c:?}"),
                            };
                            (String::from_utf8(p.to_vec()).unwrap(), v)
                        })
                        .collect();
                    shared.sort();
                    let want = [
                        ("n.i".to_owned(), (i * 2).to_string()),
                        ("s".to_owned(), format!("v{i}")),
                    ];
                    assert_eq!(shared, want, "{at}");
                }
                rows += id.len() as u64;
            }
            assert_eq!(rows, 2000, "{method}, block {block}");
        }
    }
}
