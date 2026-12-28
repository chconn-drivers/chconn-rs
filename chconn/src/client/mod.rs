//! The connection and its pool: queries, columnar and row selects, and
//! columnar and row inserts.

mod chunked;
mod config;
pub(crate) mod conn;
#[cfg(feature = "http")]
mod http;
mod insert;
mod pool;
mod row_insert;
mod rows;
mod select;

pub use config::Config;
#[cfg(feature = "tls")]
pub use config::{TlsConfig, TlsRoots};
pub use conn::{Conn, Query};
pub use insert::Insert;
pub use pool::{Pool, PoolOptions, PooledConn};
pub use row_insert::RowInsert;
pub use rows::{RowBlock, RowCursor};
pub use select::Select;
