// The row is read by position: the derive rejects a flattened field.

use chconn::Row;
use serde::Deserialize;

#[derive(Deserialize)]
struct Inner {
    a: u64,
}

#[derive(Row, Deserialize)]
struct R {
    id: u64,
    #[serde(flatten)]
    inner: Inner,
}

fn main() {}
