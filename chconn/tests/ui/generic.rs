// Type parameters are rejected.

use chconn::Row;
use serde::Deserialize;

#[derive(Row, Deserialize)]
struct R<T> {
    v: T,
}

fn main() {}
