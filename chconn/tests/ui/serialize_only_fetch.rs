// A row that only derives `Serialize` can be inserted but not fetched.

use chconn::{Conn, Row};
use serde::Serialize;

#[derive(Row, Serialize)]
struct R {
    id: u64,
}

async fn write(conn: &mut Conn) -> chconn::Result<u64> {
    let mut ins = conn.query("INSERT INTO t").insert_rows::<R>().await?;
    ins.write(&R { id: 1 }).await?;
    ins.end().await
}

async fn read(conn: &mut Conn) {
    let _ = conn.query("SELECT 1 AS id").fetch::<R>().await;
}

fn main() {
    let _ = (write, read);
}
