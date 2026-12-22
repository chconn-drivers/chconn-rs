// Two fields read the same column: the derive rejects it.

use chconn::Row;
use serde::Deserialize;

#[derive(Row, Deserialize)]
struct R {
    id: u64,
    #[serde(rename = "id")]
    other: u64,
}

fn main() {}
