// The derive's per-block state type is not an item of the user's module.

use chconn::Row;
use serde::Deserialize;

#[derive(Row, Deserialize)]
pub struct R {
    id: u64,
}

fn main() {
    let _ = __ChconnRowBlockR::default();
}
