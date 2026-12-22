// `untagged` makes serde read an enum-like shape, not columns in order.

use chconn::Row;
use serde::Deserialize;

#[derive(Row, Deserialize)]
#[serde(untagged)]
struct R {
    a: u64,
    b: u64,
}

fn main() {}
