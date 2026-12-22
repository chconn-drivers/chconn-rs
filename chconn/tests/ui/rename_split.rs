// A column has one name: renames split across `rename(..)` lists or
// `#[serde]` attributes must agree too.

use chconn::Row;
use serde::{Deserialize, Serialize};

#[derive(Row, Serialize, Deserialize)]
struct Lists {
    #[serde(rename(serialize = "a"), rename(deserialize = "b"))]
    id: u64,
}

#[derive(Row, Serialize, Deserialize)]
struct Attributes {
    #[serde(rename(serialize = "a"))]
    #[serde(rename(deserialize = "b"))]
    id: u64,
}

fn main() {}
