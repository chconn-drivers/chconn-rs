// A block and its rows borrow the cursor: holding them across another
// `next_block()` must not compile.

use chconn::{Conn, Row};
use serde::Deserialize;

#[derive(Row, Deserialize)]
struct R<'a> {
    s: &'a str,
}

async fn hold(conn: &mut Conn) -> chconn::Result<()> {
    let mut cur = conn.query("SELECT 'x' AS s").fetch::<R<'_>>().await?;
    let block = cur.next_block().await?.unwrap();
    let first = block.iter().next().unwrap()?;
    let next = cur.next_block().await?;
    println!("{} {} {}", block.len(), first.s, next.is_some());
    Ok(())
}

fn main() {
    let _ = hold;
}
