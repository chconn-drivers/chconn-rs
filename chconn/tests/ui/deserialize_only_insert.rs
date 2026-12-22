// A row that only derives `Deserialize` can be fetched but not inserted.

use chconn::{Conn, Row};
use serde::Deserialize;

#[derive(Row, Deserialize)]
struct R {
    id: u64,
}

async fn read(conn: &mut Conn) -> chconn::Result<Option<u64>> {
    let mut cur = conn.query("SELECT 1 AS id").fetch::<R>().await?;
    Ok(cur.next().await?.map(|r| r.id))
}

async fn write(conn: &mut Conn) {
    let _ = conn.query("INSERT INTO t").insert_rows::<R>().await;
}

fn main() {
    let _ = (read, write);
}
