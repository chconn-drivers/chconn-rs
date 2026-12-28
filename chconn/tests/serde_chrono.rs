//! `chconn::serde` helpers against a server (`CHCONN_TEST_URL`, skipped when unset).

#![cfg(feature = "chrono")]

use chconn::{Config, Conn, Row, RowRead, RowWrite};
use chrono::{DateTime, Duration, NaiveDate, Utc};
use serde::{Deserialize, Serialize};

async fn connect() -> Option<Conn> {
    let Ok(url) = std::env::var("CHCONN_TEST_URL") else {
        eprintln!("skipping: CHCONN_TEST_URL not set");
        return None;
    };
    let mut cfg = Config::from_url(&url).expect("CHCONN_TEST_URL");
    cfg.settings
        .push(("enable_time_time64_type".into(), "1".into()));
    Some(Conn::connect(&cfg).await.expect("connect"))
}

#[derive(Row, Serialize, Deserialize, Debug, PartialEq)]
struct Plain {
    id: u32,
    #[serde(with = "chconn::serde::chrono::datetime")]
    dt: DateTime<Utc>,
    #[serde(with = "chconn::serde::chrono::datetime64::secs")]
    dt0: DateTime<Utc>,
    #[serde(with = "chconn::serde::chrono::datetime64::millis")]
    dt3: DateTime<Utc>,
    #[serde(with = "chconn::serde::chrono::datetime64::micros")]
    dt6: DateTime<Utc>,
    #[serde(with = "chconn::serde::chrono::datetime64::nanos")]
    dt9: DateTime<Utc>,
    #[serde(with = "chconn::serde::chrono::date")]
    d: NaiveDate,
    #[serde(with = "chconn::serde::chrono::date32")]
    d32: NaiveDate,
    #[serde(with = "chconn::serde::chrono::time")]
    t: Duration,
    #[serde(with = "chconn::serde::chrono::time64::secs")]
    t0: Duration,
    #[serde(with = "chconn::serde::chrono::time64::millis")]
    t3: Duration,
    #[serde(with = "chconn::serde::chrono::time64::micros")]
    t6: Duration,
    #[serde(with = "chconn::serde::chrono::time64::nanos")]
    t9: Duration,
}

#[derive(Row, Serialize, Deserialize, Debug, PartialEq)]
struct Nullable {
    id: u32,
    #[serde(with = "chconn::serde::chrono::datetime::option")]
    dt: Option<DateTime<Utc>>,
    #[serde(with = "chconn::serde::chrono::datetime64::secs::option")]
    dt0: Option<DateTime<Utc>>,
    #[serde(with = "chconn::serde::chrono::datetime64::millis::option")]
    dt3: Option<DateTime<Utc>>,
    #[serde(with = "chconn::serde::chrono::datetime64::micros::option")]
    dt6: Option<DateTime<Utc>>,
    #[serde(with = "chconn::serde::chrono::datetime64::nanos::option")]
    dt9: Option<DateTime<Utc>>,
    #[serde(with = "chconn::serde::chrono::date::option")]
    d: Option<NaiveDate>,
    #[serde(with = "chconn::serde::chrono::date32::option")]
    d32: Option<NaiveDate>,
    #[serde(with = "chconn::serde::chrono::time::option")]
    t: Option<Duration>,
    #[serde(with = "chconn::serde::chrono::time64::secs::option")]
    t0: Option<Duration>,
    #[serde(with = "chconn::serde::chrono::time64::millis::option")]
    t3: Option<Duration>,
    #[serde(with = "chconn::serde::chrono::time64::micros::option")]
    t6: Option<Duration>,
    #[serde(with = "chconn::serde::chrono::time64::nanos::option")]
    t9: Option<Duration>,
}

fn plain(i: i64) -> Plain {
    Plain {
        id: i as u32,
        dt: DateTime::from_timestamp(1_700_000_000 + i, 0).unwrap(),
        dt0: DateTime::from_timestamp(-86_400 + i, 0).unwrap(),
        dt3: DateTime::from_timestamp_millis(1_700_000_000_123 + i).unwrap(),
        dt6: DateTime::from_timestamp_micros(1_700_000_000_123_456 + i).unwrap(),
        dt9: DateTime::from_timestamp_nanos(1_700_000_000_123_456_789 + i),
        d: NaiveDate::from_yo_opt(2024, 60 + i as u32).unwrap(),
        d32: NaiveDate::from_yo_opt(1950, 10 + i as u32).unwrap(),
        t: Duration::seconds(3_723 - 7_000 * i),
        t0: Duration::seconds(-3_723 + i),
        t3: Duration::milliseconds(3_723_456 + i),
        t6: Duration::microseconds(-3_723_456_789 + i),
        t9: Duration::nanoseconds(3_723_456_789_012 + i),
    }
}

fn nullable(i: i64) -> Nullable {
    let p = plain(i);
    Nullable {
        id: p.id,
        dt: (i % 2 == 1).then_some(p.dt),
        dt0: (i % 2 == 1).then_some(p.dt0),
        dt3: (i % 2 == 1).then_some(p.dt3),
        dt6: (i % 2 == 1).then_some(p.dt6),
        dt9: (i % 2 == 1).then_some(p.dt9),
        d: (i % 2 == 1).then_some(p.d),
        d32: (i % 2 == 1).then_some(p.d32),
        t: (i % 2 == 1).then_some(p.t),
        t0: (i % 2 == 1).then_some(p.t0),
        t3: (i % 2 == 1).then_some(p.t3),
        t6: (i % 2 == 1).then_some(p.t6),
        t9: (i % 2 == 1).then_some(p.t9),
    }
}

const PLAIN_TABLE: &str = "(id UInt32, dt DateTime('UTC'), dt0 DateTime64(0, 'UTC'), dt3 DateTime64(3, 'UTC'), dt6 DateTime64(6, 'UTC'), dt9 DateTime64(9, 'UTC'), d Date, d32 Date32, t Time, t0 Time64(0), t3 Time64(3), t6 Time64(6), t9 Time64(9)) ENGINE = Memory";
const NULLABLE_TABLE: &str = "(id UInt32, dt Nullable(DateTime('UTC')), dt0 Nullable(DateTime64(0, 'UTC')), dt3 Nullable(DateTime64(3, 'UTC')), dt6 Nullable(DateTime64(6, 'UTC')), dt9 Nullable(DateTime64(9, 'UTC')), d Nullable(Date), d32 Nullable(Date32), t Nullable(Time), t0 Nullable(Time64(0)), t3 Nullable(Time64(3)), t6 Nullable(Time64(6)), t9 Nullable(Time64(9))) ENGINE = Memory";
const COLUMNS: &str = "id, dt, dt0, dt3, dt6, dt9, d, d32, t, t0, t3, t6, t9";

async fn round_trip<T>(conn: &mut Conn, table: &str, schema: &str, rows: Vec<T>)
where
    T: RowWrite + RowRead + PartialEq + std::fmt::Debug + for<'a> Row<Value<'a> = T>,
{
    conn.exec(&format!("DROP TABLE IF EXISTS {table}"))
        .await
        .unwrap();
    conn.exec(&format!("CREATE TABLE {table} {schema}"))
        .await
        .unwrap();
    let mut ins = conn
        .query(&format!("INSERT INTO {table}"))
        .setting("async_insert", 0)
        .insert_rows::<T>()
        .await
        .unwrap();
    for r in &rows {
        ins.write(r).await.unwrap();
    }
    assert_eq!(ins.end().await.unwrap(), rows.len() as u64);
    let mut cur = conn
        .query(&format!("SELECT {COLUMNS} FROM {table} ORDER BY id"))
        .fetch::<T>()
        .await
        .unwrap();
    let mut got = Vec::new();
    while let Some(r) = cur.next().await.unwrap() {
        got.push(r);
    }
    drop(cur);
    assert_eq!(got, rows);
    conn.exec(&format!("DROP TABLE {table}")).await.unwrap();
}

#[tokio::test]
async fn serde_chrono_helpers() {
    let Some(mut conn) = connect().await else {
        return;
    };
    round_trip(
        &mut conn,
        "serde_chrono_plain",
        PLAIN_TABLE,
        (0..4).map(plain).collect(),
    )
    .await;
    round_trip(
        &mut conn,
        "serde_chrono_nullable",
        NULLABLE_TABLE,
        (0..4).map(nullable).collect(),
    )
    .await;
}

/// `DateTime64(3)` and `Time64(3)` helpers on columns of microseconds.
#[tokio::test]
async fn helpers_of_another_precision_are_errors() {
    #[derive(Row, Serialize, Deserialize, Debug)]
    struct At {
        #[serde(with = "chconn::serde::chrono::datetime64::millis")]
        v: DateTime<Utc>,
    }
    #[derive(Row, Serialize, Deserialize, Debug)]
    struct Of {
        #[serde(with = "chconn::serde::chrono::time64::millis::option")]
        v: Option<Duration>,
    }
    async fn check<T>(ty: &str, own: &str, text: &str, row: T)
    where
        T: RowWrite + RowRead + std::fmt::Debug + for<'a> Row<Value<'a> = T>,
    {
        let Some(mut conn) = connect().await else {
            return;
        };
        let named = |e: chconn::Error| {
            let e = e.to_string();
            assert!(e.contains(own) && e.contains(&own.replace('3', "6")), "{e}");
        };
        conn.exec("DROP TABLE IF EXISTS serde_chrono_precision")
            .await
            .unwrap();
        conn.exec(&format!(
            "CREATE TABLE serde_chrono_precision (v {ty}) ENGINE = Memory"
        ))
        .await
        .unwrap();
        let mut ins = conn
            .query("INSERT INTO serde_chrono_precision")
            .setting("async_insert", 0)
            .insert_rows::<T>()
            .await
            .unwrap();
        named(ins.write(&row).await.unwrap_err());
        assert_eq!(ins.end().await.unwrap(), 0);
        let mut cur = conn
            .query(&format!("SELECT CAST('{text}', '{ty}') AS v"))
            .fetch::<T>()
            .await
            .unwrap();
        named(cur.next().await.unwrap_err());
    }
    let v = DateTime::from_timestamp_millis(1234).unwrap();
    check(
        "DateTime64(6)",
        "DateTime64(3)",
        "1970-01-01 00:00:01.234",
        At { v },
    )
    .await;
    let v = Some(Duration::milliseconds(1234));
    check("Nullable(Time64(6))", "Time64(3)", "00:00:01.234", Of { v }).await;
}

#[test]
fn chrono_helpers_reject_values_outside_the_column() {
    use serde_json::value::Serializer as S;
    let before = NaiveDate::from_yo_opt(1969, 365).unwrap();
    assert!(chconn::serde::chrono::date::serialize(&before, S).is_err());
    let negative = DateTime::from_timestamp(-1, 0).unwrap();
    assert!(chconn::serde::chrono::datetime::serialize(&negative, S).is_err());
    let early = NaiveDate::from_yo_opt(1899, 365).unwrap();
    let late = NaiveDate::from_yo_opt(2300, 1).unwrap();
    assert!(chconn::serde::chrono::date32::serialize(&early, S).is_err());
    assert!(chconn::serde::chrono::date32::serialize(&late, S).is_err());
    let far = DateTime::from_timestamp(9_300_000_000, 0).unwrap();
    assert!(chconn::serde::chrono::datetime64::nanos::serialize(&far, S).is_err());
}
