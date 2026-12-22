//! `chconn::serde` helpers against a server (`CHCONN_TEST_URL`, skipped when unset).

#![cfg(feature = "time")]

use chconn::{Config, Conn, Row, RowRead, RowWrite};
use serde::{Deserialize, Serialize};
use time::{Date, Duration, OffsetDateTime};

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
    #[serde(with = "chconn::serde::time::datetime")]
    dt: time::OffsetDateTime,
    #[serde(with = "chconn::serde::time::datetime64::secs")]
    dt0: time::OffsetDateTime,
    #[serde(with = "chconn::serde::time::datetime64::millis")]
    dt3: time::OffsetDateTime,
    #[serde(with = "chconn::serde::time::datetime64::micros")]
    dt6: time::OffsetDateTime,
    #[serde(with = "chconn::serde::time::datetime64::nanos")]
    dt9: time::OffsetDateTime,
    #[serde(with = "chconn::serde::time::date")]
    d: time::Date,
    #[serde(with = "chconn::serde::time::date32")]
    d32: time::Date,
    #[serde(with = "chconn::serde::time::time")]
    t: time::Duration,
    #[serde(with = "chconn::serde::time::time64::secs")]
    t0: time::Duration,
    #[serde(with = "chconn::serde::time::time64::millis")]
    t3: time::Duration,
    #[serde(with = "chconn::serde::time::time64::micros")]
    t6: time::Duration,
    #[serde(with = "chconn::serde::time::time64::nanos")]
    t9: time::Duration,
}

#[derive(Row, Serialize, Deserialize, Debug, PartialEq)]
struct Nullable {
    id: u32,
    #[serde(with = "chconn::serde::time::datetime::option")]
    dt: Option<time::OffsetDateTime>,
    #[serde(with = "chconn::serde::time::datetime64::secs::option")]
    dt0: Option<time::OffsetDateTime>,
    #[serde(with = "chconn::serde::time::datetime64::millis::option")]
    dt3: Option<time::OffsetDateTime>,
    #[serde(with = "chconn::serde::time::datetime64::micros::option")]
    dt6: Option<time::OffsetDateTime>,
    #[serde(with = "chconn::serde::time::datetime64::nanos::option")]
    dt9: Option<time::OffsetDateTime>,
    #[serde(with = "chconn::serde::time::date::option")]
    d: Option<time::Date>,
    #[serde(with = "chconn::serde::time::date32::option")]
    d32: Option<time::Date>,
    #[serde(with = "chconn::serde::time::time::option")]
    t: Option<time::Duration>,
    #[serde(with = "chconn::serde::time::time64::secs::option")]
    t0: Option<time::Duration>,
    #[serde(with = "chconn::serde::time::time64::millis::option")]
    t3: Option<time::Duration>,
    #[serde(with = "chconn::serde::time::time64::micros::option")]
    t6: Option<time::Duration>,
    #[serde(with = "chconn::serde::time::time64::nanos::option")]
    t9: Option<time::Duration>,
}

fn plain(i: i64) -> Plain {
    Plain {
        id: i as u32,
        dt: OffsetDateTime::from_unix_timestamp(1_700_000_000 + i).unwrap(),
        dt0: OffsetDateTime::from_unix_timestamp(-86_400 + i).unwrap(),
        dt3: OffsetDateTime::from_unix_timestamp_nanos(
            1_700_000_000_123_000_000 + i128::from(i) * 1_000_000,
        )
        .unwrap(),
        dt6: OffsetDateTime::from_unix_timestamp_nanos(
            1_700_000_000_123_456_000 + i128::from(i) * 1_000,
        )
        .unwrap(),
        dt9: OffsetDateTime::from_unix_timestamp_nanos(1_700_000_000_123_456_789 + i128::from(i))
            .unwrap(),
        d: Date::from_ordinal_date(2024, 60 + i as u16).unwrap(),
        d32: Date::from_ordinal_date(1950, 10 + i as u16).unwrap(),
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
async fn serde_time_helpers() {
    let Some(mut conn) = connect().await else {
        return;
    };
    round_trip(
        &mut conn,
        "serde_time_plain",
        PLAIN_TABLE,
        (0..4).map(plain).collect(),
    )
    .await;
    round_trip(
        &mut conn,
        "serde_time_nullable",
        NULLABLE_TABLE,
        (0..4).map(nullable).collect(),
    )
    .await;
}

#[test]
fn time_helpers_reject_values_outside_the_column() {
    use serde_json::value::Serializer as S;
    let before = Date::from_ordinal_date(1969, 365).unwrap();
    assert!(chconn::serde::time::date::serialize(&before, S).is_err());
    let negative = OffsetDateTime::from_unix_timestamp(-1).unwrap();
    assert!(chconn::serde::time::datetime::serialize(&negative, S).is_err());
    let early = Date::from_ordinal_date(1899, 365).unwrap();
    let late = Date::from_ordinal_date(2300, 1).unwrap();
    assert!(chconn::serde::time::date32::serialize(&early, S).is_err());
    assert!(chconn::serde::time::date32::serialize(&late, S).is_err());
    let far = OffsetDateTime::from_unix_timestamp(9_300_000_000).unwrap();
    assert!(chconn::serde::time::datetime64::nanos::serialize(&far, S).is_err());
}
