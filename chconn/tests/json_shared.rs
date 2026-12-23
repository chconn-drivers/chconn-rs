//! JSON paths past `max_dynamic_paths` and the shared values they become,
//! against a live server named by `CHCONN_TEST_URL`. Skipped when it is
//! unset.

use chconn::codec::column::{AnyColumn, Column, DynValue, Json, Num, decode_shared};
use chconn::codec::types::parse;
use chconn::{Config, Conn, Error, Query, Row};
use serde::Serialize;
use serde_json::{Value, json};

async fn connect() -> Option<Conn> {
    let Ok(url) = std::env::var("CHCONN_TEST_URL") else {
        eprintln!("skipping: CHCONN_TEST_URL not set");
        return None;
    };
    let cfg = Config::from_url(&url).expect("CHCONN_TEST_URL");
    Some(Conn::connect(&cfg).await.expect("connect"))
}

/// The rows of a query of one column, each as text.
async fn texts(conn: &mut Conn, sql: &str, exp: &[String]) -> Vec<String> {
    let mut sel = with(conn.query(sql), exp).select_any().await.unwrap();
    let mut out = Vec::new();
    while sel.next().await.unwrap() {
        let AnyColumn::Str(s) = &sel.columns()[0] else {
            panic!("{sql}: {:?}", sel.columns()[0])
        };
        out.extend((0..s.len()).map(|i| s.get_str(i).unwrap().to_string()));
    }
    out
}

/// The experimental settings this server knows, for JSON, Dynamic and
/// Variant.
async fn experimental(conn: &mut Conn) -> Vec<String> {
    texts(
        conn,
        "SELECT name FROM system.settings WHERE name IN ('allow_experimental_json_type', \
         'allow_experimental_dynamic_type', 'allow_experimental_variant_type', \
         'enable_time_time64_type')",
        &[],
    )
    .await
}

fn with<'c>(mut q: Query<'c>, exp: &[String]) -> Query<'c> {
    for s in exp {
        q = q.setting(s, 1);
    }
    q
}

fn json_of(ty: &str) -> Json {
    match AnyColumn::for_type(&parse(ty).unwrap()) {
        Ok(AnyColumn::Json(j)) => *j,
        c => panic!("{ty}: {c:?}"),
    }
}

async fn exec(conn: &mut Conn, sql: &str, exp: &[String]) {
    with(conn.query(sql), exp).exec().await.unwrap();
}

/// The server's memory tracker: past a few GiB it no longer counts right.
async fn assert_memory_sane(conn: &mut Conn) {
    let m = texts(
        conn,
        "SELECT toString(value) FROM system.metrics WHERE metric = 'MemoryTracking'",
        &[],
    )
    .await;
    let bytes: i128 = m[0].parse().unwrap();
    assert!(
        bytes < 16 << 30,
        "the server tracks {bytes} bytes of memory"
    );
}

/// A value in a JSON's shared data has the bytes the server puts in a
/// Dynamic's shared variant for it.
#[tokio::test]
async fn shared_values_match_the_server() {
    let Some(mut conn) = connect().await else {
        return;
    };
    let exp = experimental(&mut conn).await;
    let exprs = [
        "toUInt8(200)",
        "toInt8(-3)",
        "toUInt16(60000)",
        "toInt16(-300)",
        "toUInt32(4000000000)",
        "toInt32(-70000)",
        "toUInt64(18446744073709551615)",
        "toInt64(-5)",
        "toUInt128('340282366920938463463374607431768211455')",
        "toInt128('-170141183460469231731687303715884105728')",
        "toUInt256('115792089237316195423570985008687907853269984665640564039457584007913129639935')",
        "toInt256('-5')",
        "toFloat32(1.5)",
        "toFloat64(-2.25)",
        "toDecimal32('1.23', 2)",
        "toDecimal64('-1.2345', 4)",
        "toDecimal128('12345678901234567890.1', 10)",
        "toDecimal256('-1.5', 40)",
        "'abc\\0é'",
        "toFixedString('ab', 3)",
        "toDate('2020-01-02')",
        "toDate32('1900-01-01')",
        "toDateTime('2020-01-01 00:00:00', 'UTC')",
        "toDateTime64('2020-01-01 00:00:00.123', 3, 'Asia/Tehran')",
        "toDateTime64('2020-01-01 00:00:00.123456', 6)",
        "toUUID('00112233-4455-6677-8899-aabbccddeeff')",
        "toIPv4('1.2.3.4')",
        "toIPv6('2001:db8::1')",
        "true",
        "CAST('b', 'Enum8(\\'a\\' = 1, \\'b\\' = -2)')",
        "CAST('y', 'Enum16(\\'x\\' = 1000, \\'y\\' = -1000)')",
        "CAST([1, 2], 'Array(UInt8)')",
        "CAST([], 'Array(String)')",
        "CAST([[1], [], [2, 3]], 'Array(Array(Int64))')",
        "CAST([NULL, 1], 'Array(Nullable(Int32))')",
        "CAST((1, 'x'), 'Tuple(UInt8, String)')",
        "CAST((1, 'x'), 'Tuple(a UInt8, b String)')",
        "CAST(map('a', 1, 'b', 2), 'Map(String, UInt8)')",
        "CAST(map(1, [NULL, 2.5]), 'Map(UInt8, Array(Nullable(Float64)))')",
        "CAST(['a', 'b', 'a'], 'Array(LowCardinality(String))')",
        "CAST(['a', NULL], 'Array(LowCardinality(Nullable(String)))')",
        "[CAST(1::UInt64, 'Variant(String, UInt64)'), CAST('x', 'Variant(String, UInt64)'), NULL]",
        "toIntervalDay(5)",
        "toIntervalNanosecond(-7)",
        "CAST((1.5, 2.5), 'Point')",
        "CAST([[(1., 2.), (3., 4.)]], 'Polygon')",
        "[NULL, 1::Dynamic, 'x'::Dynamic]",
        "CAST('{\"a\": 1, \"b\": {\"c\": \"x\"}, \"d\": [1, 2]}', 'JSON(max_dynamic_paths=1)')",
        "CAST('{\"a\": 1, \"z\": 2.5}', 'JSON(a UInt8, SKIP q, SKIP REGEXP \\'^r\\')')",
        "toBFloat16(1.5)",
        "'12:34:56'::Time",
        "'-12:34:56.789'::Time64(3)",
    ];
    let mut checked = 0;
    for e in exprs {
        // Not a constant, which some servers cast by its literal's type.
        let sql = format!("SELECT materialize({e}) AS v, CAST(v AS Dynamic(max_types=0)) AS d");
        let skipped = match with(conn.query(&sql), &exp).select_any().await {
            // A type or function this server does not have.
            Err(err) => Some(err.to_string()),
            Ok(mut sel) => {
                assert!(sel.next().await.unwrap(), "{sql}");
                let ty = sel.schema().unwrap()[0].ty.clone();
                let (v, d) = (&sel.columns()[0], &sel.columns()[1]);
                let AnyColumn::Dynamic(d) = d else {
                    panic!("{sql}: {d:?}")
                };
                let DynValue::Shared(want) = d.get(0) else {
                    panic!("{sql}: not in the shared variant: {:?}", d.get(0))
                };
                let mut j = json_of("JSON(max_dynamic_paths=0)");
                j.push_row(|r| {
                    r.dynamic("p", &ty.to_string(), |c| {
                        *c = v.clone();
                        Ok(())
                    })
                })
                .unwrap_or_else(|err| panic!("{sql}: {err}"));
                let (_, got) = j.shared(0).next().unwrap();
                assert_eq!(got, want, "{sql} ({ty})");
                while sel.next().await.unwrap() {}
                None
            }
        };
        if let Some(err) = skipped {
            eprintln!("skipping {e}: {err}");
            conn = connect().await.unwrap();
            continue;
        }
        checked += 1;
    }
    assert!(checked >= 45, "only {checked} values checked");
}

/// A row's values, as JSON text and as the types the server infers from it.
#[derive(Clone)]
enum V {
    Int(i64),
    Str(&'static str),
    Float(f64),
    Bool(bool),
    Ints(Vec<Option<i64>>),
}

impl V {
    fn text(&self) -> String {
        match self {
            V::Int(n) => n.to_string(),
            V::Str(s) => format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\"")),
            V::Float(f) => format!("{f:?}"),
            V::Bool(b) => b.to_string(),
            V::Ints(v) => {
                let items: Vec<String> = v
                    .iter()
                    .map(|x| x.map_or("null".into(), |n| n.to_string()))
                    .collect();
                format!("[{}]", items.join(","))
            }
        }
    }

    fn type_name(&self) -> &'static str {
        match self {
            V::Int(_) => "Int64",
            V::Str(_) => "String",
            V::Float(_) => "Float64",
            V::Bool(_) => "Bool",
            V::Ints(_) => "Array(Nullable(Int64))",
        }
    }

    fn push(&self, c: &mut AnyColumn) {
        match (self, c) {
            (V::Int(n), AnyColumn::I64(c)) => c.push(*n),
            (V::Str(s), AnyColumn::Str(c)) => c.push_str(s),
            (V::Float(f), AnyColumn::F64(c)) => c.push(*f),
            (V::Bool(b), AnyColumn::Bool(c)) => c.push(u8::from(*b)),
            (V::Ints(v), AnyColumn::Array(a)) => {
                a.push_with(|c| {
                    let AnyColumn::Nullable(n) = c else {
                        panic!("{c:?}")
                    };
                    for x in v {
                        match x {
                            None => n.push_null(),
                            Some(x) => n.push_with(|c| {
                                let AnyColumn::I64(c) = c else {
                                    panic!("{c:?}")
                                };
                                c.push(*x)
                            }),
                        }
                    }
                });
            }
            (v, c) => panic!("{} into {c:?}", v.type_name()),
        }
    }
}

/// Row `i`: paths of all five kinds, some in every row, some in few, some
/// nested; its JSON text has them in the order given.
fn row(i: usize) -> Vec<(String, V)> {
    let mut r = vec![("id".to_string(), V::Int(i as i64))];
    if i.is_multiple_of(2) {
        r.push(("s".into(), V::Str(["x", "y\"q\\", "é"][i % 3])));
    }
    if i.is_multiple_of(3) {
        r.push(("o.f".into(), V::Float(i as f64 + 0.5)));
        r.push(("o.b".into(), V::Bool(i % 2 == 1)));
    }
    if i.is_multiple_of(5) {
        r.push(("arr".into(), V::Ints(vec![Some(i as i64), None])));
    }
    r.push((format!("k{}", i % 7), V::Int(-(i as i64))));
    r
}

fn text(r: &[(String, V)]) -> String {
    // Paths nest: "o.f" is {"o": {"f": ..}}; o's paths come together.
    let mut top: Vec<String> = Vec::new();
    let mut nested: Vec<String> = Vec::new();
    for (p, v) in r {
        match p.split_once('.') {
            Some((_, leaf)) => nested.push(format!("\"{leaf}\":{}", v.text())),
            None => top.push(format!("\"{p}\":{}", v.text())),
        }
    }
    if !nested.is_empty() {
        top.push(format!("\"o\":{{{}}}", nested.join(",")));
    }
    format!("{{{}}}", top.join(","))
}

fn push_json(j: &mut Json, r: &[(String, V)]) {
    j.push_row(|row| {
        for (p, v) in r {
            row.dynamic(p, v.type_name(), |c| {
                v.push(c);
                Ok(())
            })?;
        }
        Ok(())
    })
    .unwrap();
}

/// JSON values with more paths than `max_dynamic_paths`, in several blocks,
/// plain and inside Array, Map and Tuple: the server holds what it makes of
/// the same JSON text, and its memory tracking stays sane.
#[tokio::test]
async fn json_past_max_dynamic_paths_in_blocks() {
    let Some(mut conn) = connect().await else {
        return;
    };
    let exp = experimental(&mut conn).await;
    const BLOCKS: usize = 3;
    const ROWS: usize = 40;
    for engine in ["Memory", "MergeTree ORDER BY id"] {
        for max in [
            "max_dynamic_paths=0",
            "max_dynamic_paths=1",
            "max_dynamic_paths=3",
            "",
        ] {
            let j = if max.is_empty() {
                "JSON".to_string()
            } else {
                format!("JSON({max})")
            };
            let cols =
                format!("id UInt32, j {j}, a Array({j}), m Map(String, {j}), t Tuple(x {j})");
            for t in [
                "chconn_test_js_ours",
                "chconn_test_js_ref",
                "chconn_test_js_text",
            ] {
                exec(&mut conn, &format!("DROP TABLE IF EXISTS {t}"), &exp).await;
            }
            for t in ["chconn_test_js_ours", "chconn_test_js_ref"] {
                exec(
                    &mut conn,
                    &format!("CREATE TABLE {t} ({cols}) ENGINE = {engine}"),
                    &exp,
                )
                .await;
            }
            exec(
                &mut conn,
                "CREATE TABLE chconn_test_js_text (id UInt32, s String, s2 String) ENGINE = Memory",
                &exp,
            )
            .await;

            let mut ins = with(conn.query("INSERT INTO chconn_test_js_ours"), &exp)
                .insert()
                .await
                .unwrap();
            let mut cols: Vec<AnyColumn> = ins
                .schema()
                .iter()
                .map(|h| AnyColumn::for_type(&h.ty).unwrap())
                .collect();
            let mut text_rows = Vec::new();
            for b in 0..BLOCKS {
                cols.iter_mut().for_each(Column::clear);
                for i in b * ROWS..(b + 1) * ROWS {
                    let (r, r2) = (row(i), row(i + 1000));
                    let [
                        AnyColumn::U32(id),
                        AnyColumn::Json(j),
                        AnyColumn::Array(a),
                        AnyColumn::Map(m),
                        AnyColumn::Tuple(t),
                    ] = &mut cols[..]
                    else {
                        panic!("columns: {cols:?}")
                    };
                    id.push(i as u32);
                    push_json(j, &r);
                    a.push_with(|c| {
                        let AnyColumn::Json(c) = c else {
                            panic!("{c:?}")
                        };
                        push_json(c, &r);
                        push_json(c, &r2);
                    });
                    let AnyColumn::Str(k) = m.keys_mut() else {
                        panic!("map keys")
                    };
                    k.push_str("k");
                    let AnyColumn::Json(v) = m.values_mut() else {
                        panic!("map values")
                    };
                    push_json(v, &r);
                    m.push_row(1);
                    let AnyColumn::Json(x) = &mut t.columns_mut()[0] else {
                        panic!("tuple")
                    };
                    push_json(x, &r2);
                    text_rows.push((i, text(&r), text(&r2)));
                }
                ins.write(&cols).await.unwrap();
            }
            ins.finish().await.unwrap();

            let mut ins = conn
                .query("INSERT INTO chconn_test_js_text")
                .insert()
                .await
                .unwrap();
            let mut cols: Vec<AnyColumn> = ins
                .schema()
                .iter()
                .map(|h| AnyColumn::for_type(&h.ty).unwrap())
                .collect();
            {
                let [AnyColumn::U32(id), AnyColumn::Str(s), AnyColumn::Str(s2)] = &mut cols[..]
                else {
                    panic!("columns: {cols:?}")
                };
                for (i, t, t2) in &text_rows {
                    id.push(*i as u32);
                    s.push_str(t);
                    s2.push_str(t2);
                }
            }
            ins.write(&cols).await.unwrap();
            ins.finish().await.unwrap();
            exec(
                &mut conn,
                &format!(
                    "INSERT INTO chconn_test_js_ref SELECT id, s::{j}, [s::{j}, s2::{j}], \
                     map('k', s::{j}), tuple(s2::{j}) FROM chconn_test_js_text"
                ),
                &exp,
            )
            .await;
            if engine.starts_with("MergeTree") {
                for t in ["chconn_test_js_ours", "chconn_test_js_ref"] {
                    exec(&mut conn, &format!("OPTIMIZE TABLE {t} FINAL"), &exp).await;
                }
            }

            // Each value as the server sees it, ours then the reference's.
            let view = |t: &str| {
                format!(
                    "SELECT concat(toString(id), ' ', toJSONString(j), ' ', toJSONString(a), ' ', \
                     toJSONString(m), ' ', toJSONString(t), ' ', \
                     toString(JSONAllPathsWithTypes(j)), ' ', \
                     toString(JSONAllPathsWithTypes(a[2])), ' ', \
                     toString(JSONAllPathsWithTypes(m['k'])), ' ', \
                     toString(JSONAllPathsWithTypes(t.x)), ' ', \
                     toString(arraySort(arrayConcat(JSONDynamicPaths(j), JSONSharedDataPaths(j))))) \
                     FROM {t} ORDER BY id"
                )
            };
            let ours = texts(&mut conn, &view("chconn_test_js_ours"), &exp).await;
            let want = texts(&mut conn, &view("chconn_test_js_ref"), &exp).await;
            assert_eq!(ours.len(), BLOCKS * ROWS, "{engine} {j}");
            for (o, w) in ours.iter().zip(&want) {
                assert_eq!(o, w, "{engine} {j}");
            }
            // The dynamic paths and the shared data, as the server keeps them.
            let split = |t: &str| {
                format!(
                    "SELECT toString((arraySort(groupUniqArrayArray(JSONDynamicPaths(j))), \
                     arraySort(groupUniqArrayArray(JSONSharedDataPaths(j))), \
                     max(length(JSONDynamicPaths(j))))) FROM {t}"
                )
            };
            let ours = texts(&mut conn, &split("chconn_test_js_ours"), &exp).await;
            let want = texts(&mut conn, &split("chconn_test_js_ref"), &exp).await;
            eprintln!("{engine} {j}: ours {ours:?}, the server's {want:?}");
            let n_ours = texts(
                &mut conn,
                "SELECT toString(max(length(JSONDynamicPaths(j)))) FROM chconn_test_js_ours",
                &exp,
            )
            .await;
            let limit: usize = max
                .strip_prefix("max_dynamic_paths=")
                .map_or(1024, |n| n.parse().unwrap());
            assert!(n_ours[0].parse::<usize>().unwrap() <= limit, "{engine} {j}");
            assert_memory_sane(&mut conn).await;
        }
    }
    for t in [
        "chconn_test_js_ours",
        "chconn_test_js_ref",
        "chconn_test_js_text",
    ] {
        exec(&mut conn, &format!("DROP TABLE IF EXISTS {t}"), &exp).await;
    }
    assert_memory_sane(&mut conn).await;
}

#[derive(Row, Serialize)]
struct Cell<'a> {
    id: u32,
    v: &'a Value,
}

/// A table of one `v` column of type `ty`; `None` when the server has no
/// such type.
async fn table(conn: &mut Conn, name: &str, ty: &str, exp: &[String]) -> Option<()> {
    exec(conn, &format!("DROP TABLE IF EXISTS {name}"), exp).await;
    let sql = format!("CREATE TABLE {name} (id UInt32, v {ty}) ENGINE = MergeTree ORDER BY id");
    match with(conn.query(&sql), exp).exec().await {
        Ok(()) => Some(()),
        Err(e) => {
            eprintln!("skipping {ty}: {e}");
            *conn = connect().await.unwrap();
            None
        }
    }
}

/// A row refused half-way leaves nothing for the rows after it: the table
/// holds the same as one the refused rows were never written to.
#[tokio::test]
async fn refused_rows_leave_nothing_for_the_next() {
    let Some(mut conn) = connect().await else {
        return;
    };
    let exp = experimental(&mut conn).await;
    // A type, a good row, a refused one and a good row.
    let cases = [
        (
            "JSON(t Array(Int64))",
            json!({"t": [1]}),
            json!({"t": [66, 77, "x"]}),
            json!({"t": [3]}),
        ),
        (
            "JSON(t Map(String, Int64))",
            json!({"t": {"a": 1}}),
            json!({"t": {"bad": 66, "c": "x"}}),
            json!({"t": {"d": 3}}),
        ),
        (
            "JSON(t Tuple(Int64, Array(Int64)))",
            json!({"t": [1, [1]]}),
            json!({"t": [66, [77, "x"]]}),
            json!({"t": [3, [3]]}),
        ),
        (
            "JSON(t Array(LowCardinality(Nullable(String))), u Nullable(Int64))",
            json!({"t": ["a", null], "u": 1}),
            json!({"u": 66, "t": ["bad", 5]}),
            json!({"t": ["b", null]}),
        ),
        (
            "JSON(t JSON(a Array(Int64)))",
            json!({"t": {"a": [1], "b": 1}}),
            json!({"t": {"b": 66, "a": [77, "x"]}}),
            json!({"t": {"a": [3]}}),
        ),
        (
            "JSON",
            json!({"a": [1], "b": 1}),
            json!({"a": [66], "bad": 77, "b": [1, "x"]}),
            json!({"b": 3}),
        ),
        (
            "JSON(max_dynamic_paths=1)",
            json!({}),
            json!({"bad": 66, "a": "bad", "b": [1, "x"]}),
            json!({"b": 3, "a": [3]}),
        ),
        (
            "Array(JSON(max_dynamic_paths=1, t Array(Int64)))",
            json!([{"a": 1, "b": 1}, {"t": [1]}]),
            json!([{"bad": 66, "b": 77}, {"t": [77]}, {"t": [77, "x"]}]),
            json!([{"b": 3}, {"t": [3]}]),
        ),
        (
            "Map(String, JSON(max_dynamic_paths=0, t Array(Int64)))",
            json!({"k": {"a": 1}}),
            json!({"bad": {"a": 66}, "k": {"t": [77, "x"]}}),
            json!({"k": {"t": [3]}}),
        ),
        (
            "Tuple(Int64, JSON(t Array(Int64)))",
            json!([1, {"a": 1}]),
            json!([66, {"a": 77, "t": [77, "x"]}]),
            json!([3, {"t": [3]}]),
        ),
        (
            "Map(LowCardinality(String), Array(Int64))",
            json!({"k": [1]}),
            json!({"bad": [66, "x"]}),
            json!({"k": [3]}),
        ),
    ];
    let mut checked = 0;
    'cases: for (ty, first, bad, last) in &cases {
        let (ours, want) = ("chconn_test_refused", "chconn_test_refused_ref");
        for t in [ours, want] {
            if table(&mut conn, t, ty, &exp).await.is_none() {
                continue 'cases;
            }
            let sql = format!("INSERT INTO {t}");
            let mut ins = with(conn.query(&sql), &exp)
                .insert_rows::<Cell<'_>>()
                .await
                .unwrap();
            let mut n = 0;
            for v in [bad, first, bad, last, bad, first] {
                let row = Cell { id: n, v };
                if v != bad {
                    ins.write(&row).await.unwrap();
                    n += 1;
                } else if t == ours {
                    let e = ins.write(&row).await;
                    assert!(matches!(e, Err(Error::Schema { .. })), "{ty}: {e:?}");
                }
            }
            assert_eq!(ins.end().await.unwrap(), 3);
            checked += 1;
        }
        let view = |t: &str| format!("SELECT toJSONString(v) FROM {t} ORDER BY id");
        let got = texts(&mut conn, &view(ours), &exp).await;
        assert_eq!(got, texts(&mut conn, &view(want), &exp).await, "{ty}");
        assert_eq!(got.len(), 3, "{ty}");
        for s in &got {
            assert!(!s.contains("66") && !s.contains("77") && !s.contains("bad"));
        }
    }
    assert_eq!(checked, 2 * cases.len());
}

/// As above through the columns: a value refused half-way in a Dynamic, a
/// Variant and a JSON's typed, dynamic and shared paths.
#[tokio::test]
async fn refused_values_leave_nothing_for_the_next() {
    let Some(mut conn) = connect().await else {
        return;
    };
    let exp = experimental(&mut conn).await;
    const MAP: &str = "Map(String, UInt8)";
    fn entry(c: &mut AnyColumn, k: &str, whole: bool) -> Result<(), Error> {
        let AnyColumn::Map(m) = c else {
            panic!("{c:?}")
        };
        let AnyColumn::Str(keys) = m.keys_mut() else {
            panic!("map keys")
        };
        keys.push_str(k);
        if !whole {
            return Err(Error::Usage("refused".into()));
        }
        let AnyColumn::U8(v) = m.values_mut() else {
            panic!("map values")
        };
        v.push(1);
        m.push_row(1);
        Ok(())
    }
    for (ty, path) in [
        ("Dynamic", None),
        ("Variant(Map(String, UInt8), String)", None),
        ("JSON(t Map(String, UInt8))", Some("t")),
        ("JSON", Some("p")),
        ("JSON(max_dynamic_paths=0)", Some("p")),
    ] {
        let t = "chconn_test_refused_values";
        table(&mut conn, t, ty, &exp).await.unwrap();
        let sql = format!("INSERT INTO {t}");
        let mut ins = with(conn.query(&sql), &exp).insert().await.unwrap();
        let mut cols: Vec<AnyColumn> = ins
            .schema()
            .iter()
            .map(|h| AnyColumn::for_type(&h.ty).unwrap())
            .collect();
        for i in 0..3u32 {
            for whole in [false, true] {
                let k = if whole { "good" } else { "bad" };
                let r = match &mut cols[1] {
                    AnyColumn::Dynamic(d) => d.push(MAP, |c| entry(c, k, whole)),
                    AnyColumn::Variant(v) => v.push(MAP, |c| entry(c, k, whole)),
                    AnyColumn::Json(j) => j.push_row(|r| match path.unwrap() {
                        "t" => r.typed("t", |c| entry(c, k, whole)),
                        p => r.dynamic(p, MAP, |c| entry(c, k, whole)),
                    }),
                    c => panic!("{c:?}"),
                };
                assert_eq!(r.is_ok(), whole, "{ty}");
            }
            let AnyColumn::U32(id) = &mut cols[0] else {
                panic!("id")
            };
            id.push(i);
        }
        ins.write(&cols).await.unwrap();
        ins.finish().await.unwrap();
        let got = texts(
            &mut conn,
            &format!("SELECT assumeNotNull(toJSONString(v)) FROM {t}"),
            &exp,
        )
        .await;
        let want = match path {
            None => r#"{"good":1}"#.to_string(),
            Some(p) => format!(r#"{{"{p}":{{"good":1}}}}"#),
        };
        assert_eq!(got, vec![want; 3], "{ty}");
    }
}

/// Rows pushed onto a JSON column that came with shared data: the server
/// holds the values of both.
#[tokio::test]
async fn rows_after_shared_data_keep_every_value() {
    let Some(mut conn) = connect().await else {
        return;
    };
    let exp = experimental(&mut conn).await;
    let int = |v: i64| {
        move |c: &mut AnyColumn| {
            V::Int(v).push(c);
            Ok(())
        }
    };
    let mut outer = json_of("JSON(max_dynamic_paths=0)");
    outer
        .push_row(|r| {
            r.dynamic("p", "JSON", |c| {
                let AnyColumn::Json(j) = c else {
                    panic!("{c:?}")
                };
                j.push_row(|r| r.dynamic("a", "Int64", int(1)))
            })
        })
        .unwrap();
    let (_, value) = outer.shared(0).next().unwrap();
    let (_, mut col) = decode_shared(value).unwrap();
    let AnyColumn::Json(j) = &mut col else {
        panic!("{col:?}")
    };
    j.push_row(|r| {
        r.dynamic("b", "Int64", int(3))?;
        r.dynamic("a", "Int64", int(2))
    })
    .unwrap();
    let t = "chconn_test_onto_shared";
    table(&mut conn, t, "JSON", &exp).await.unwrap();
    let sql = format!("INSERT INTO {t}");
    let mut ins = with(conn.query(&sql), &exp).insert().await.unwrap();
    let mut ids = Num::<u32>::new();
    ids.extend_from_slice(&[0, 1]);
    ins.write(&vec![AnyColumn::U32(ids), col]).await.unwrap();
    ins.finish().await.unwrap();
    let got = texts(
        &mut conn,
        &format!(
            "SELECT toString((v.a::Nullable(Int64), v.b::Nullable(Int64))) FROM {t} ORDER BY id"
        ),
        &exp,
    )
    .await;
    assert_eq!(got, ["(1,NULL)", "(2,3)"]);
}

/// The type of a value for the shared data is refused exactly when the
/// server refuses it, but for what `JsonRow::dynamic` leaves to the caller.
#[tokio::test]
async fn shared_types_are_those_of_the_server() {
    let Some(mut conn) = connect().await else {
        return;
    };
    let exp = experimental(&mut conn).await;
    // Not checked, or not in every server version.
    let unchecked = [
        "DateTime('Nope/Zone')",
        "JSON(SKIP REGEXP '(')",
        "JSON(a Int8, SKIP REGEXP 'a')",
        "Array(Nullable(Tuple(a Int8)))",
        "Array(Nullable(Point))",
        "Array(Nullable(JSON))",
        "BFloat16",
        "Array(LowCardinality(BFloat16))",
        "Map(BFloat16, Int8)",
        "Array(Time)",
        "Array(Time64(3))",
        "Tuple(null Int8)",
    ];
    let mut types: Vec<String> = [
        "DateTime('')",
        "DateTime('a b')",
        "DateTime('../UTC')",
        "DateTime('Etc/GMT+3')",
        "DateTime('Fixed/UTC+01:00:00')",
        "DateTime64(3, 'America/Port-au-Prince')",
        "DateTime64(3, 'a b')",
        "Tuple(a Int64, String)",
        "Tuple(a Int8, a Int8)",
        "Tuple(a Int8, A Int8)",
        "Tuple(`` Int8)",
        "Tuple(`1` Int8, `a.b` Int8)",
        "Nested(a Int8, a Int8)",
        "Nested(a Int8, b Int8)",
        "Enum8('a' = 1, 'a' = 2)",
        "Enum8('a' = 1, 'b' = 1)",
        "Enum16('a' = 1, 'b' = 1)",
        "Enum16('' = 1, 'b' = 0)",
        "Enum8()",
        "Map(Nullable(String), Int8)",
        "Map(LowCardinality(Nullable(String)), Int8)",
        "Map(LowCardinality(String), Int8)",
        "Map(Array(Nullable(Int8)), Int8)",
        "Map(Float64, Int8)",
        "Map(Dynamic, Int8)",
        "Array(Variant(Array(Nullable(Int8)), String))",
        "Array(Variant(Array(Nullable(Array(Int8))), String))",
        "Array(Nothing)",
        "JSON(a Int8, `a.b` Int8)",
        "JSON(a Int8, SKIP a)",
        "JSON(ab Int8, SKIP a)",
        "JSON(a Int8, SKIP a.b)",
        "JSON(a Array(Nullable(Array(Int8))))",
        "JSON(a JSON)",
        "JSON(a BFloat16)",
        "JSON(a IntervalDay)",
        "JSON(a Nothing)",
        "JSON(a Array(IntervalDay))",
        "JSON(a Tuple(b Int8, c Nothing))",
        "JSON(a Variant(IntervalDay, String))",
        "JSON(a LowCardinality(UInt64))",
        "JSON(a Dynamic, b Point)",
        "JSON(a Map(String, IntervalDay))",
        "JSON(a Map(String, Int8))",
        "JSON(a Map(LowCardinality(String), Int8))",
        "JSON(a Map(LowCardinality(UInt64), Int8))",
        "JSON(a Map(FixedString(2), Int8))",
        "JSON(a Map(Int8, Int8))",
        "JSON(a JSON(b IntervalDay))",
        "LineString",
        "MultiLineString",
    ]
    .map(String::from)
    .into();
    types.extend(unchecked.map(String::from));
    let inner = [
        "Int8",
        "UInt64",
        "Int128",
        "UInt256",
        "Float32",
        "Bool",
        "String",
        "FixedString(3)",
        "Date",
        "Date32",
        "DateTime('UTC')",
        "DateTime64(3)",
        "Decimal(9, 2)",
        "Decimal(76, 2)",
        "UUID",
        "IPv4",
        "IPv6",
        "Enum8('a' = 1)",
        "Enum16('a' = 1)",
        "IntervalDay",
        "Nothing",
        "Array(Int8)",
        "Map(String, Int8)",
        "Ring",
        "LowCardinality(String)",
        "Nullable(Int8)",
    ];
    for t in inner {
        types.push(format!("Array(Nullable({t}))"));
        types.push(format!("Array(LowCardinality({t}))"));
        types.push(format!("Array(LowCardinality(Nullable({t})))"));
    }
    let name = "chconn_test_shared_types";
    table(&mut conn, name, "JSON(max_dynamic_paths=0)", &exp)
        .await
        .unwrap();
    for ty in &types {
        // A JSON the server can name may still have a type it cannot read.
        let f = if ty.starts_with("JSON") {
            "toJSONString"
        } else {
            "toTypeName"
        };
        let sql = format!(
            "SELECT {f}(defaultValueOfTypeName('{}'))",
            ty.replace('\'', "\\'")
        );
        let known = match with(conn.query(&sql), &exp).select_any().await {
            Ok(mut sel) => {
                while sel.next().await.unwrap() {}
                true
            }
            Err(_) => false,
        };
        if !known {
            conn = connect().await.unwrap();
        }
        let mut j = json_of("JSON(max_dynamic_paths=0)");
        let r = j.push_row(|r| {
            r.dynamic("p", ty, |c| {
                match c {
                    // No text has a Nothing.
                    AnyColumn::Array(a) if ty != "Array(Nothing)" => {
                        a.push_with(|c| c.push_default());
                    }
                    c => c.push_default(),
                }
                Ok(())
            })
        });
        if unchecked.contains(&ty.as_str()) {
            r.unwrap();
            continue;
        }
        assert_eq!(r.is_ok(), known, "{ty}: {r:?}");
        if !known {
            continue;
        }
        exec(&mut conn, &format!("TRUNCATE TABLE {name}"), &exp).await;
        let sql = format!("INSERT INTO {name}");
        let mut ins = with(conn.query(&sql), &exp).insert().await.unwrap();
        let mut id = Num::<u32>::new();
        id.push(0);
        ins.write(&vec![AnyColumn::U32(id), AnyColumn::Json(Box::new(j))])
            .await
            .unwrap();
        ins.finish().await.unwrap();
        let sql = format!("SELECT concat(toJSONString(v), dynamicType(v.p)) FROM {name}");
        assert_eq!(texts(&mut conn, &sql, &exp).await.len(), 1, "{ty}");
    }
}

/// Values with a Variant whose members only their server orders so (by the
/// name `Nested`, or by one that versions quote differently), read and
/// written again: the same values, or an error.
#[tokio::test]
async fn variants_read_are_written_again_whole_or_refused() {
    let Some(mut conn) = connect().await else {
        return;
    };
    let mut exp = experimental(&mut conn).await;
    exp.push("allow_suspicious_variant_types".into());
    let (src, dst) = ("chconn_test_reorder_src", "chconn_test_reorder_dst");
    let make = |ty: &str, a: &str, b: &str| {
        format!("[CAST(materialize({a}), '{ty}'), CAST(materialize({b}), '{ty}')]")
    };
    let values = [
        make(
            "Variant(Int8, Nested(a UInt8))",
            "7::Int8",
            "CAST([tuple(8)], 'Nested(a UInt8)')",
        ),
        make(
            "Variant(Tuple(a UInt8), Tuple(from UInt8))",
            "CAST(tuple(7), 'Tuple(a UInt8)')",
            "CAST(tuple(8), 'Tuple(from UInt8)')",
        ),
    ];
    let show = |t: &str| {
        format!(
            "SELECT concat(CAST(dynamicType(d), 'String'), ' ', toString(d), ' ', \
             assumeNotNull(toJSONString(d))) FROM {t}"
        )
    };
    for value in values {
        for max in [8, 0] {
            let ty = format!("Dynamic(max_types={max})");
            for t in [src, dst] {
                exec(&mut conn, &format!("DROP TABLE IF EXISTS {t}"), &exp).await;
                let sql = format!("CREATE TABLE {t} (d {ty}) ENGINE = Memory");
                exec(&mut conn, &sql, &exp).await;
            }
            let sql = format!("INSERT INTO {src} SELECT {value}");
            exec(&mut conn, &sql, &exp).await;
            let want = texts(&mut conn, &show(src), &exp).await;
            let sql = format!("SELECT d FROM {src}");
            let mut sel = with(conn.query(&sql), &exp).select_any().await.unwrap();
            assert!(sel.next().await.unwrap());
            let read = sel.columns()[0].clone();
            assert!(!sel.next().await.unwrap());
            drop(sel);

            // The column whole, in a value of the shared data.
            let mut j = json_of("JSON(max_dynamic_paths=0)");
            let pushed = j.push_row(|r| {
                r.dynamic("p", &format!("Tuple(x {ty})"), |c| {
                    let AnyColumn::Tuple(t) = c else {
                        panic!("{c:?}")
                    };
                    t.columns_mut()[0] = read.clone();
                    Ok(())
                })
            });
            let mut again = vec![read];
            if max == 0 {
                pushed.unwrap();
                let (_, value) = j.shared(0).next().unwrap();
                let (_, AnyColumn::Tuple(t)) = decode_shared(value).unwrap() else {
                    panic!("{value:?}")
                };
                again.push(t.columns()[0].clone());
            } else {
                let e = pushed.unwrap_err();
                assert!(matches!(e, Error::Usage(_)), "{value}: {e}");
                assert_eq!(j.len(), 0);
            }
            for col in again {
                exec(&mut conn, &format!("TRUNCATE TABLE {dst}"), &exp).await;
                let sql = format!("INSERT INTO {dst}");
                let mut ins = with(conn.query(&sql), &exp).insert().await.unwrap();
                ins.write(&vec![col]).await.unwrap();
                ins.finish().await.unwrap();
                assert_eq!(texts(&mut conn, &show(dst), &exp).await, want, "{ty}");
            }
        }
    }
    for t in [src, dst] {
        exec(&mut conn, &format!("DROP TABLE {t}"), &exp).await;
    }
}

/// A typed path `skip`, which 24.8 writes in the header without quotes, is
/// not the keyword.
#[tokio::test]
async fn typed_path_skip_is_read_and_written() {
    let Some(mut conn) = connect().await else {
        return;
    };
    let exp = experimental(&mut conn).await;
    let t = "chconn_test_js_skip";
    exec(&mut conn, &format!("DROP TABLE IF EXISTS {t}"), &exp).await;
    let sql = format!("CREATE TABLE {t} (j JSON(`skip` UInt8, SKIP b)) ENGINE = Memory");
    exec(&mut conn, &sql, &exp).await;
    let sql = format!(r#"INSERT INTO {t} SELECT '{{"skip": 7, "a": 1, "b": 2}}'"#);
    exec(&mut conn, &sql, &exp).await;
    let sql = format!("SELECT j FROM {t}");
    let mut sel = with(conn.query(&sql), &exp).select_any().await.unwrap();
    assert!(sel.next().await.unwrap());
    let col = sel.columns()[0].clone();
    assert!(!sel.next().await.unwrap());
    drop(sel);
    let AnyColumn::Json(j) = &col else {
        panic!("{col:?}")
    };
    assert_eq!(j.paths().collect::<Vec<_>>(), ["skip", "a"]);
    let sql = format!("INSERT INTO {t}");
    let mut ins = with(conn.query(&sql), &exp).insert().await.unwrap();
    ins.write(&vec![col]).await.unwrap();
    ins.finish().await.unwrap();
    let sql = format!("SELECT toString((j.skip, j.a::Int64)) FROM {t}");
    assert_eq!(texts(&mut conn, &sql, &exp).await, ["(7,1)"; 2]);
    exec(&mut conn, &format!("DROP TABLE {t}"), &exp).await;
}
