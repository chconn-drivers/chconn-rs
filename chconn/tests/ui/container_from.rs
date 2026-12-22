// A container attribute that makes serde read another shape would put values
// in the wrong fields: the derive rejects it.

use chconn::Row;
use serde::Deserialize;

#[derive(Deserialize)]
struct Wire {
    b: u64,
    a: u64,
}

impl From<Wire> for Swapped {
    fn from(w: Wire) -> Self {
        Swapped { a: w.a, b: w.b }
    }
}

#[derive(Row, Deserialize)]
#[serde(from = "Wire")]
struct Swapped {
    a: u64,
    b: u64,
}

fn main() {}
