// A column is matched by one name: the derive rejects `alias`.

use chconn::Row;
use serde::Deserialize;

#[derive(Row, Deserialize)]
struct R {
    #[serde(alias = "old")]
    id: u64,
}

fn main() {}
