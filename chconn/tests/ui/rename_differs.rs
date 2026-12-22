// A column has one name: serialize and deserialize renames must agree.

use chconn::Row;
use serde::{Deserialize, Serialize};

#[derive(Row, Serialize, Deserialize)]
struct R {
    #[serde(rename(serialize = "a", deserialize = "b"))]
    id: u64,
}

fn main() {}
