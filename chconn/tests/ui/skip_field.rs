// A skipped field would shift the fields after it onto the wrong columns.

use chconn::Row;
use serde::{Deserialize, Serialize};

#[derive(Row, Deserialize)]
struct Skip {
    id: u64,
    #[serde(skip)]
    other: u64,
}

#[derive(Row, Serialize)]
struct SkipIf {
    id: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    other: Option<u64>,
}

fn main() {}
