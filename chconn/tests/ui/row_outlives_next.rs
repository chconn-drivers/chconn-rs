// A row borrows the cursor's current block: holding it across another
// `next()` must not compile.

use chconn::{Conn, Row};
use serde::Deserialize;

#[derive(Row, Deserialize)]
struct R<'a> {
    s: &'a str,
}

async fn hold(conn: &mut Conn) -> chconn::Result<()> {
    let mut cur = conn.query("SELECT 'x' AS s").fetch::<R<'_>>().await?;
    let first = cur.next().await?.unwrap();
    let second = cur.next().await?.unwrap();
    println!("{} {}", first.s, second.s);
    Ok(())
}

fn main() {
    let _ = hold;
}
