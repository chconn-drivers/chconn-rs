//! JSON paths past `max_dynamic_paths` and the shared values they become,
//! against a live server named by `CHCONN_TEST_URL`. Skipped when it is
//! unset.

use chconn::codec::column::{AnyColumn, Column, DynValue, Json, encode_shared};
use chconn::{Config, Conn, Query};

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

/// `encode_shared` of a value gives the bytes the server puts in a
/// Dynamic's shared variant for it.
#[tokio::test]
async fn encode_shared_matches_the_server() {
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
                let got = encode_shared(&ty, v, 0).unwrap_or_else(|err| panic!("{sql}: {err}"));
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
