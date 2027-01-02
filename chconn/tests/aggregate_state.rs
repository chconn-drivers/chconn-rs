//! `AggregateFunction` columns against the server named by `CHCONN_TEST_URL`
//! (see client.rs). Skipped when it is unset.

use chconn::codec::column::{AggregateState, AnyColumn, Num, Str};
use chconn::{Config, Conn, Error, Row};
use serde::{Deserialize, Serialize};

async fn connect() -> Option<Conn> {
    let Ok(url) = std::env::var("CHCONN_TEST_URL") else {
        eprintln!("skipping: CHCONN_TEST_URL not set");
        return None;
    };
    let cfg = Config::from_url(&url).expect("CHCONN_TEST_URL");
    Some(Conn::connect(&cfg).await.expect("connect"))
}

async fn strings(conn: &mut Conn, query: &str) -> Vec<Vec<u8>> {
    let mut col = Str::new();
    let mut rows = conn.query(query).select((&mut col,)).await.unwrap();
    let mut got = Vec::new();
    while rows.next().await.unwrap() {
        got.extend(rows.columns().0.iter().map(<[u8]>::to_vec));
    }
    got
}

#[tokio::test]
async fn states_are_copied() {
    let Some(mut conn) = connect().await else {
        return;
    };
    for (i, (function, args, value, known)) in [
        ("count", "String", "toString(number)", true),
        ("sum", "Int32", "toInt32(number)", true),
        ("sum", "Decimal(18, 3)", "toDecimal64(number, 3)", true),
        (
            "sum",
            "Nullable(Float64)",
            "if(number % 3 = 0, NULL, number / 2)",
            true,
        ),
        ("avg", "UInt128", "toUInt128(number)", true),
        ("min", "DateTime", "toDateTime(number)", true),
        ("any", "String", "repeat('x', number)", true),
        (
            "anyLast",
            "Nullable(String)",
            "if(number % 3 = 0, NULL, toString(number))",
            true,
        ),
        ("uniq", "UInt64", "number", false),
        ("quantile(0.5)", "UInt64", "number", false),
        ("groupArray", "String", "toString(number)", false),
    ]
    .into_iter()
    .enumerate()
    {
        let ty = format!("AggregateFunction({function}, {args})");
        let (name, params) = function.split_at(function.find('(').unwrap_or(function.len()));
        let table = format!("chconn_test_state_{i}");
        let source = format!(
            "SELECT toUInt8(number % 7) AS k, {name}State{params}({value}) AS s \
             FROM numbers(100) GROUP BY k ORDER BY k"
        );
        let states = strings(
            &mut conn,
            &format!("SELECT CAST(s AS String) FROM ({source})"),
        )
        .await;
        assert_eq!(states.len(), 7);

        conn.exec(&format!("DROP TABLE IF EXISTS {table}"))
            .await
            .unwrap();
        conn.exec(&format!(
            "CREATE TABLE {table} (k UInt8, s {ty}) ENGINE = Memory"
        ))
        .await
        .unwrap();
        let (mut k, mut s) = (Num::<u8>::new(), AggregateState::new(&ty).unwrap());
        for (i, state) in states.iter().enumerate() {
            k.push(i as u8);
            s.push(state).unwrap();
        }
        let insert = format!("INSERT INTO {table} (k, s) VALUES");
        let mut ins = conn.query(&insert).insert().await.unwrap();
        ins.write(&(&mut k, &mut s)).await.unwrap();
        ins.finish().await.unwrap();

        // The server has the values of the states it gave.
        let result = |from: &str| {
            format!("SELECT toString(tuple(k, finalizeAggregation(s))) FROM ({from}) ORDER BY k")
        };
        let want = strings(&mut conn, &result(&source)).await;
        let got = strings(&mut conn, &result(&format!("SELECT k, s FROM {table}"))).await;
        assert_eq!(got, want, "{ty}");

        let query = format!("SELECT s, [s] FROM {table} ORDER BY k");
        let read = async {
            let mut rows = conn.query(&query).select_any().await?;
            let mut got = Vec::new();
            while rows.next().await? {
                let AnyColumn::AggregateState(s) = &rows.columns()[0] else {
                    panic!("{ty}")
                };
                got.extend(s.iter().map(<[u8]>::to_vec));
            }
            Ok::<_, Error>(got)
        }
        .await;
        match read {
            Ok(got) => assert!(known && got == states, "{ty}"),
            Err(Error::Unsupported(m)) => {
                assert!(!known && m.contains("CAST(column AS String)"), "{ty}: {m}");
                conn = connect().await.unwrap();
            }
            Err(e) => panic!("{ty}: {e}"),
        }
        conn.exec(&format!("DROP TABLE {table}")).await.unwrap();
    }
}

#[derive(Row, Serialize, Deserialize, Debug, PartialEq)]
struct Day {
    k: u8,
    s: Vec<u8>,
}

#[tokio::test]
async fn states_as_rows() {
    let Some(mut conn) = connect().await else {
        return;
    };
    conn.exec("DROP TABLE IF EXISTS chconn_test_state_rows")
        .await
        .unwrap();
    conn.exec("CREATE TABLE chconn_test_state_rows (k UInt8, s AggregateFunction(sum, UInt64)) ENGINE = Memory")
        .await
        .unwrap();
    let days = [
        Day {
            k: 1,
            s: 5u64.to_le_bytes().into(),
        },
        Day {
            k: 2,
            s: 300u64.to_le_bytes().into(),
        },
    ];
    let mut ins = conn
        .query("INSERT INTO chconn_test_state_rows")
        .insert_rows::<Day>()
        .await
        .unwrap();
    for day in &days {
        ins.write(day).await.unwrap();
    }
    ins.end().await.unwrap();
    let mut rows = conn
        .query("SELECT k, s FROM chconn_test_state_rows ORDER BY k")
        .fetch::<Day>()
        .await
        .unwrap();
    let mut got = Vec::new();
    while let Some(day) = rows.next().await.unwrap() {
        got.push(day);
    }
    drop(rows);
    assert_eq!(got, days);
    let sum = strings(
        &mut conn,
        "SELECT toString(sumMerge(s)) FROM chconn_test_state_rows",
    )
    .await;
    assert_eq!(sum, [b"305"]);
    conn.exec("DROP TABLE chconn_test_state_rows")
        .await
        .unwrap();
}
