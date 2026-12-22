//! `chconn::serde` helpers against a server (`CHCONN_TEST_URL`, skipped when unset).

#![cfg(feature = "uuid")]

use std::net::Ipv4Addr;

use chconn::{Config, Conn, Row};
use serde::{Deserialize, Serialize};
use uuid_crate::Uuid;

async fn connect() -> Option<Conn> {
    let Ok(url) = std::env::var("CHCONN_TEST_URL") else {
        eprintln!("skipping: CHCONN_TEST_URL not set");
        return None;
    };
    let cfg = Config::from_url(&url).expect("CHCONN_TEST_URL");
    Some(Conn::connect(&cfg).await.expect("connect"))
}

#[derive(Row, Serialize, Deserialize, Debug, PartialEq)]
struct Visit {
    id: u32,
    #[serde(with = "chconn::serde::ipv4")]
    ip: Ipv4Addr,
    #[serde(with = "chconn::serde::ipv4::option")]
    ip_opt: Option<Ipv4Addr>,
    #[serde(with = "chconn::serde::uuid")]
    u: Uuid,
    #[serde(with = "chconn::serde::uuid::option")]
    u_opt: Option<Uuid>,
    #[serde(with = "chconn::serde::uuid_vec")]
    us: Vec<Uuid>,
}

fn visit(i: u32) -> Visit {
    let u = Uuid::from_u128(0x0123_4567_89ab_cdef_fedc_ba98_7654_3210 ^ u128::from(i));
    Visit {
        id: i,
        ip: Ipv4Addr::new(10, 1, 2, i as u8),
        ip_opt: i
            .is_multiple_of(2)
            .then(|| Ipv4Addr::new(192, 168, 0, i as u8)),
        u,
        u_opt: (i % 2 == 1).then_some(u),
        us: (0..i)
            .map(|k| Uuid::from_u128(u128::from(k) << 70 | 5))
            .collect(),
    }
}

#[derive(Row, Deserialize)]
struct Text {
    s: String,
}

#[tokio::test]
async fn serde_ipv4_and_uuid() {
    let Some(mut conn) = connect().await else {
        return;
    };
    conn.exec("DROP TABLE IF EXISTS serde_uuid_visits")
        .await
        .unwrap();
    conn.exec(
        "CREATE TABLE serde_uuid_visits (id UInt32, ip IPv4, ip_opt Nullable(IPv4), \
         u UUID, u_opt Nullable(UUID), us Array(UUID)) ENGINE = Memory",
    )
    .await
    .unwrap();
    let rows: Vec<Visit> = (0..5).map(visit).collect();
    let mut ins = conn
        .query("INSERT INTO serde_uuid_visits")
        .setting("async_insert", 0)
        .insert_rows::<Visit>()
        .await
        .unwrap();
    for r in &rows {
        ins.write(r).await.unwrap();
    }
    assert_eq!(ins.end().await.unwrap(), 5);

    let mut cur = conn
        .query("SELECT id, ip, ip_opt, u, u_opt, us FROM serde_uuid_visits ORDER BY id")
        .fetch::<Visit>()
        .await
        .unwrap();
    let mut got = Vec::new();
    while let Some(r) = cur.next().await.unwrap() {
        got.push(r);
    }
    drop(cur);
    assert_eq!(got, rows);

    // The server's own rendering of each UUID is the one `Uuid` prints.
    let mut cur = conn
        .query("SELECT toString(u) AS s FROM serde_uuid_visits ORDER BY id")
        .fetch::<Text>()
        .await
        .unwrap();
    let mut texts = Vec::new();
    while let Some(r) = cur.next().await.unwrap() {
        texts.push(r.s);
    }
    drop(cur);
    let want: Vec<String> = rows.iter().map(|r| r.u.to_string()).collect();
    assert_eq!(texts, want);
    let mut cur = conn
        .query("SELECT toString(arrayElement(us, 1)) AS s FROM serde_uuid_visits WHERE id = 3")
        .fetch::<Text>()
        .await
        .unwrap();
    assert_eq!(
        cur.next().await.unwrap().unwrap().s,
        rows[3].us[0].to_string()
    );
    drop(cur);
    conn.exec("DROP TABLE serde_uuid_visits").await.unwrap();
}
