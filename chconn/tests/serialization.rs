//! What a server sends by protocol revision beyond a column's type: sparse
//! and replicated columns, `String` values laid out as their ends then their
//! bytes, and Log and ProfileEvents blocks that are compressed with the
//! data. Integration tests against a live server named by `CHCONN_TEST_URL`;
//! skipped when it is unset. `CHCONN_TEST_URL_OTHER`, when set, names a
//! second server (of another revision) that columns read from the first are
//! inserted into.

use chconn::codec::column::{
    AnyColumn, Array, Column, DynValue, FixedStr, LowCardinality, Map, Nullable, Num, Str, Tuple,
};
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

/// `ARRAY JOIN` repeats each row once per element; a server from revision
/// 54482 on sends the repeated columns replicated.
#[tokio::test]
async fn replicated_rows_of_array_join() {
    type Cols = (
        Num<u64>,
        Str,
        Array<Num<u64>>,
        Nullable<Num<u64>>,
        Tuple<(Num<u64>, Str)>,
        Map<Str, Num<u64>>,
        LowCardinality<Str>,
        Num<u64>,
    );
    const N: u64 = 3000;
    // Each row of numbers(N) and its elements, as the query returns them.
    let want: Vec<(u64, u64)> = (0..N)
        .flat_map(|n| (0..n % 4).map(move |j| (n, j)))
        .collect();
    for (method, mut conn) in connections().await {
        for block in [1, 7, 65_536] {
            let mut cols: Cols = (
                Num::new(),
                Str::new(),
                Array::new(Num::new()),
                Nullable::new(Num::new()),
                Tuple::default(),
                Map::new(Str::new(), Num::new()),
                LowCardinality::new(Str::new()),
                Num::new(),
            );
            let (c0, c1, c2, c3, c4, c5, c6, c7) = &mut cols;
            let mut sel = conn
                .query(&format!(
                    "SELECT number, toString(number), [number, number * 2], \
                     if(number % 3 = 0, NULL, number), (number, repeat('t', number % 5)), \
                     map(toString(number), number), toLowCardinality(toString(number % 3)), \
                     arrayJoin(range(number % 4))::UInt64 FROM numbers({N})"
                ))
                .setting("max_block_size", block)
                .select((c0, c1, c2, c3, c4, c5, c6, c7))
                .await
                .unwrap();
            let mut at = 0;
            while sel.next().await.unwrap() {
                let (n, s, a, nn, t, m, lc, j) = sel.columns();
                let (t0, t1) = t.columns();
                for r in 0..n.len() {
                    let (wn, wj) = want[at];
                    let at_ = format!("{method}, block {block}, row {at}");
                    assert_eq!((n.values()[r], j.values()[r]), (wn, wj), "{at_}");
                    assert_eq!(s.get_str(r).unwrap(), wn.to_string(), "{at_}");
                    assert_eq!(&a.inner().values()[a.range(r)], &[wn, wn * 2], "{at_}");
                    assert_eq!(nn.is_null(r), wn % 3 == 0, "{at_}");
                    if wn % 3 != 0 {
                        assert_eq!(nn.inner().values()[r], wn, "{at_}");
                    }
                    assert_eq!(t0.values()[r], wn, "{at_}");
                    assert_eq!(
                        t1.get_str(r).unwrap(),
                        "t".repeat((wn % 5) as usize),
                        "{at_}"
                    );
                    let e = m.range(r);
                    assert_eq!(e.len(), 1, "{at_}");
                    assert_eq!(m.keys().get_str(e.start).unwrap(), wn.to_string(), "{at_}");
                    assert_eq!(m.values().values()[e.start], wn, "{at_}");
                    assert_eq!(lc.get(r), (wn % 3).to_string().as_bytes(), "{at_}");
                    at += 1;
                }
            }
            assert_eq!(at, want.len(), "{method}, block {block}");
        }
        // Dynamic, read as AnyColumn, and the whole result skipped.
        let mut sel = conn
            .query("SELECT number::Dynamic, arrayJoin([1, 2]) FROM numbers(1000)")
            .select_any()
            .await
            .unwrap();
        let mut at = 0u64;
        while sel.next().await.unwrap() {
            let AnyColumn::Dynamic(d) = &sel.columns()[0] else {
                panic!("{:?}", sel.columns()[0].type_name())
            };
            for r in 0..d.len() {
                let DynValue::Typed { col, row, .. } = d.get(r) else {
                    panic!("{method}, row {at}")
                };
                let AnyColumn::U64(v) = col else { panic!() };
                assert_eq!(v.values()[row], at / 2, "{method}");
                at += 1;
            }
        }
        assert_eq!(at, 2000, "{method}");
        drop(sel);
        conn.exec("SELECT toString(number), arrayJoin([1, 2, 3]) FROM numbers(10000)")
            .await
            .unwrap();
    }
}

/// A `JOIN` repeats the rows of one side once per match; of a MergeTree
/// table with sparse columns, the repeated columns come sparse and
/// replicated at once.
#[tokio::test]
async fn replicated_rows_of_join() {
    let Some(mut conn) = connect().await else {
        return;
    };
    let table = "chconn_test_replicated_join";
    conn.exec(&format!("DROP TABLE IF EXISTS {table}"))
        .await
        .unwrap();
    // Sparse Nullable columns where the server has them.
    let nullable_sparse = ", serialization_info_version = 'with_types', \
                           nullable_serialization_version = 'allow_sparse'";
    let create = |extra: &str| {
        format!(
            "CREATE TABLE {table} (id UInt64, s String, n Nullable(UInt32), \
             t Tuple(a UInt32, b String)) ENGINE = MergeTree ORDER BY id \
             SETTINGS ratio_of_defaults_for_sparse_serialization = 0.1, \
             min_bytes_for_wide_part = 0{extra}"
        )
    };
    match conn.exec(&create(nullable_sparse)).await {
        Ok(()) => {}
        Err(Error::Server(e)) if e.code == 115 => conn.exec(&create("")).await.unwrap(),
        Err(e) => panic!("{e}"),
    }
    conn.exec(&format!(
        "INSERT INTO {table} SELECT number, if(number % 7 = 0, toString(number), ''), \
         if(number % 7 = 0, toUInt32(number), NULL), \
         if(number % 7 = 0, (toUInt32(number), 'x'), (0, '')) FROM numbers({ROWS})"
    ))
    .await
    .unwrap();
    conn.exec(&format!("OPTIMIZE TABLE {table} FINAL"))
        .await
        .unwrap();
    for (method, mut conn) in connections().await {
        for block in [5, 65_536] {
            let mut id = Num::<u64>::new();
            let mut s = Str::new();
            let mut n = Nullable::new(Num::<u32>::new());
            let mut t = Tuple::<(Num<u32>, Str)>::default();
            let mut v = Num::<u64>::new();
            let mut sel = conn
                .query(&format!(
                    "SELECT p.id, p.s, p.n, p.t, r.v FROM {table} AS p \
                     JOIN (SELECT number % 1000 AS k, number AS v FROM numbers(3000)) AS r \
                     ON p.id = r.k ORDER BY r.v"
                ))
                .setting("max_block_size", block)
                .select((&mut id, &mut s, &mut n, &mut t, &mut v))
                .await
                .unwrap();
            let mut at = 0u64;
            while sel.next().await.unwrap() {
                let (id, s, n, t, v) = sel.columns();
                let (a, b) = t.columns();
                for r in 0..id.len() {
                    let i = at % 1000;
                    let on = i.is_multiple_of(7);
                    let at_ = format!("{method}, block {block}, row {at}");
                    assert_eq!((id.values()[r], v.values()[r]), (i, at), "{at_}");
                    let want = if on { i.to_string() } else { String::new() };
                    assert_eq!(s.get_str(r).unwrap(), want, "{at_}");
                    assert_eq!(n.is_null(r), !on, "{at_}");
                    if on {
                        assert_eq!(n.inner().values()[r], i as u32, "{at_}");
                    }
                    assert_eq!(a.values()[r], if on { i as u32 } else { 0 }, "{at_}");
                    assert_eq!(b.get_str(r).unwrap(), if on { "x" } else { "" }, "{at_}");
                    at += 1;
                }
            }
            assert_eq!(at, 3000, "{method}, block {block}");
        }
    }
    conn.exec(&format!("DROP TABLE {table}")).await.unwrap();
}

/// An async insert that waits for its data to be written ends with a
/// Progress packet from revision 54484 on. (Servers up to 26.8 report no
/// rows in it.)
#[tokio::test]
async fn progress_of_an_async_insert() {
    let Some(mut conn) = connect().await else {
        return;
    };
    let table = "chconn_test_async_insert";
    conn.exec(&format!("DROP TABLE IF EXISTS {table}"))
        .await
        .unwrap();
    conn.exec(&format!(
        "CREATE TABLE {table} (id UInt64, s String) ENGINE = MergeTree ORDER BY id"
    ))
    .await
    .unwrap();
    let reports = conn.server().revision >= 54484;
    let mut reported = 0;
    let mut ins = conn
        .query(&format!("INSERT INTO {table}"))
        .setting("async_insert", 1)
        .setting("wait_for_async_insert", 1)
        .on_progress(|_| reported += 1)
        .insert()
        .await
        .unwrap();
    let (mut id, mut s) = (Num::<u64>::new(), Str::new());
    for i in 0..1000u64 {
        id.push(i);
        s.push_str(&format!("v{i}"));
    }
    ins.write(&(&mut id, &mut s)).await.unwrap();
    ins.finish().await.unwrap();
    if reports {
        assert!(reported > 0);
    }
    let mut n = Num::<u64>::new();
    let mut sel = conn
        .query(&format!(
            "SELECT count() FROM {table} WHERE s = concat('v', toString(id))"
        ))
        .select((&mut n,))
        .await
        .unwrap();
    assert!(sel.next().await.unwrap());
    assert_eq!(sel.columns().0.values(), &[1000]);
    drop(sel);
    conn.exec(&format!("DROP TABLE {table}")).await.unwrap();
}

/// Types holding `String` values in each place a server may lay them out
/// by revision, with a value for row `number`.
const SHAPES: &[(&str, &str)] = &[
    (
        "String",
        "if(number % 7 = 0, '', concat('s', toString(number), repeat('\u{e9}', number % 5)))",
    ),
    ("String", "if(number % 40 = 0, toString(number), '')"),
    (
        "Array(String)",
        "arrayMap(i -> concat('a', toString(i)), range(number % 4))",
    ),
    (
        "Array(Array(String))",
        "arrayMap(i -> arrayMap(j -> repeat('x', j), range(i)), range(number % 3))",
    ),
    (
        "Map(String, String)",
        "mapFromArrays(arrayMap(i -> toString(i), range(number % 3)), \
         arrayMap(i -> repeat('v', i), range(number % 3)))",
    ),
    (
        "Nullable(String)",
        "if(number % 3 = 0, NULL, toString(number))",
    ),
    (
        "Tuple(a String, b UInt32, c Array(Nullable(String)))",
        "(toString(number), number, [toString(number), NULL, ''])",
    ),
    (
        "Variant(String, UInt64)",
        "if(number % 2 = 0, toString(number)::Variant(String, UInt64), \
         number::Variant(String, UInt64))",
    ),
    (
        "Dynamic",
        "multiIf(number % 3 = 0, toString(number)::Dynamic, number % 3 = 1, \
         number::Dynamic, [toString(number)]::Dynamic)",
    ),
    // Types past the first go to the shared variant.
    (
        "Dynamic(max_types=1)",
        "multiIf(number % 3 = 0, toString(number)::Dynamic, number % 3 = 1, \
         number::Dynamic, [toString(number)]::Dynamic)",
    ),
    (
        "JSON(t String)",
        "concat('{\"t\":\"', toString(number), '\",\"a\":\"x', toString(number), \
         '\",\"n\":', toString(number), '}')::JSON(t String)",
    ),
    // Paths past the first go to the shared data.
    (
        "JSON(max_dynamic_paths=1)",
        "concat('{\"a\":\"', toString(number), '\",\"b\":\"y', toString(number), \
         '\",\"c\":[\"', toString(number), '\"]}')::JSON(max_dynamic_paths=1)",
    ),
    // Every value in the shared variant.
    (
        "Dynamic(max_types=0)",
        "if(number % 2 = 0, toString(number)::Dynamic, number::Dynamic)",
    ),
    (
        "JSON(max_dynamic_paths=0)",
        "concat('{\"a\":\"', toString(number), '\"}')::JSON",
    ),
    (
        "Array(LowCardinality(String))",
        "[toString(number % 5), '']",
    ),
    ("LowCardinality(String)", "toString(number % 10)"),
    (
        "Array(LowCardinality(Nullable(String)))",
        "[toString(number % 5), NULL, '']",
    ),
    (
        "Map(LowCardinality(String), Array(String))",
        "map(toString(number % 4), [toString(number), ''])",
    ),
];

/// Each of [`SHAPES`] read back from the server and inserted again,
/// through another connection (to another server with
/// `CHCONN_TEST_URL_OTHER`): the server compares both tables.
#[tokio::test]
async fn strings_of_each_shape_round_trip() {
    let Some(cfg) = config() else {
        return;
    };
    let other = match std::env::var("CHCONN_TEST_URL_OTHER") {
        Ok(url) => Config::from_url(&url).expect("CHCONN_TEST_URL_OTHER"),
        Err(_) => cfg.clone(),
    };
    let mut src = Conn::connect(&cfg).await.unwrap();
    let mut dst = Conn::connect(&other).await.unwrap();
    let sized = src.server().revision >= 54492;
    for (i, (ty, value)) in SHAPES.iter().enumerate() {
        let (from, to) = (
            format!("chconn_test_shape_{i}"),
            format!("chconn_test_shape_{i}_copy"),
        );
        for (conn, table) in [(&mut src, &from), (&mut dst, &to)] {
            conn.exec(&format!("DROP TABLE IF EXISTS {table}"))
                .await
                .unwrap();
            conn.exec(&format!(
                "CREATE TABLE {table} (id UInt64, v {ty}) ENGINE = MergeTree ORDER BY id"
            ))
            .await
            .unwrap();
        }
        src.exec(&format!(
            "INSERT INTO {from} SELECT number, {value} FROM numbers(5000)"
        ))
        .await
        .unwrap();
        let mut sel = src
            .query(&format!("SELECT id, v FROM {from} ORDER BY id"))
            .setting("max_block_size", 1500)
            .select_any()
            .await
            .unwrap();
        let mut ins = dst
            .query(&format!("INSERT INTO {to}"))
            .insert()
            .await
            .unwrap();
        while sel.next().await.unwrap() {
            if let AnyColumn::Str(s) = &sel.columns()[1] {
                assert_eq!(s.offsets_and_bytes().is_some(), sized, "{ty}");
            }
            ins.write(sel.columns()).await.unwrap();
        }
        drop(sel);
        ins.finish().await.unwrap();
        let mut sums = Vec::new();
        for (conn, table) in [(&mut src, &from), (&mut dst, &to)] {
            let (mut n, mut h) = (Num::<u64>::new(), Num::<u64>::new());
            let mut q = conn
                .query(&format!(
                    "SELECT count(), sum(cityHash64(id, toString(tuple(v)))) FROM {table}"
                ))
                .select((&mut n, &mut h))
                .await
                .unwrap();
            assert!(q.next().await.unwrap());
            let (n, h) = q.columns();
            sums.push((n.values()[0], h.values()[0]));
        }
        assert_eq!(sums[0].0, 5000, "{ty}");
        assert_eq!(sums[0], sums[1], "{ty}");
        src.exec(&format!("DROP TABLE {from}")).await.unwrap();
        dst.exec(&format!("DROP TABLE {to}")).await.unwrap();
    }
}

/// A replicated array of narrow elements that a dense block of the same
/// rows would hold (81 MB): read in full, not refused as too large.
#[tokio::test]
async fn replicated_arrays_of_narrow_elements() {
    let Some(mut conn) = connect().await else {
        return;
    };
    let (mut arr, mut k) = (Array::new(Num::<u8>::new()), Num::<u64>::new());
    let mut sel = conn
        .query(
            "SELECT arrayMap(x -> toUInt8((x + number) % 256), range(9000)) AS arr, \
             arrayJoin(range(9000))::UInt64 AS k FROM numbers(1)",
        )
        .setting("max_block_size", 65536)
        .select((&mut arr, &mut k))
        .await
        .unwrap();
    let mut rows = 0;
    while sel.next().await.unwrap() {
        let (arr, k) = sel.columns();
        for i in 0..arr.len() {
            let v = &arr.inner().values()[arr.range(i)];
            assert_eq!(v.len(), 9000, "row {}", k.values()[i]);
            assert!(v.iter().enumerate().all(|(x, &b)| b == (x % 256) as u8));
        }
        rows += arr.len();
    }
    assert_eq!(rows, 9000);
}

/// The rows a sparse Enum leaves out are 0, also when the Enum has a lower
/// value, which is its default elsewhere.
#[tokio::test]
async fn sparse_enum_from_merge_tree() {
    let Some(mut conn) = connect().await else {
        return;
    };
    let table = "chconn_test_sparse_enum";
    let e = "Enum8('n' = -1, 'z' = 0, 'a' = 1)";
    for sql in [
        format!("DROP TABLE IF EXISTS {table}"),
        format!(
            "CREATE TABLE {table} (id UInt64, e {e}, t Tuple(x {e})) ENGINE = MergeTree \
             ORDER BY id SETTINGS ratio_of_defaults_for_sparse_serialization = 0.1, \
             min_bytes_for_wide_part = 0"
        ),
        format!(
            "INSERT INTO {table} SELECT number, if(number % 13 = 0, 'a', 'z'), \
             tuple(if(number % 13 = 0, 'n', 'z')) FROM numbers(1000)"
        ),
    ] {
        conn.exec(&sql).await.unwrap();
    }
    let k = kinds(&mut conn, table).await;
    for c in ["e", "t.x"] {
        assert!(
            k.iter().any(|(n, k)| n == c && k.contains("Sparse")),
            "{c} is not sparse: {k:?}"
        );
    }
    let mut sel = conn
        .query(&format!("SELECT * FROM {table} ORDER BY id"))
        .select_any()
        .await
        .unwrap();
    let mut rows = 0;
    while sel.next().await.unwrap() {
        let [AnyColumn::U64(id), AnyColumn::I8(e), AnyColumn::Tuple(t)] = &sel.columns()[..] else {
            panic!("{:?}", sel.columns())
        };
        let AnyColumn::I8(x) = &t.columns()[0] else {
            panic!()
        };
        for (i, id) in id.values().iter().enumerate() {
            let on = i8::from(id % 13 == 0);
            assert_eq!((e.values()[i], x.values()[i]), (on, -on), "id {id}");
            rows += 1;
        }
    }
    assert_eq!(rows, 1000);
    drop(sel);
    conn.exec(&format!("DROP TABLE {table}")).await.unwrap();
}
