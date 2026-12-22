// A column has one name: `rename_all` rules for serializing and
// deserializing must agree too.

use chconn::Row;
use serde::{Deserialize, Serialize};

#[derive(Row, Serialize, Deserialize)]
#[serde(rename_all(serialize = "camelCase", deserialize = "snake_case"))]
struct R {
    some_field: u64,
}

fn main() {}
