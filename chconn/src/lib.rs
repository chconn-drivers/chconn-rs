//! Fast ClickHouse native-protocol driver.

#![deny(unsafe_code)]

// `#[derive(Row)]` names the crate `chconn`, as its users do.
#[cfg(test)]
extern crate self as chconn;

mod client;
pub mod codec;
mod error;
mod native;
mod protocol;
mod row;
#[path = "serde_helpers/mod.rs"]
pub mod serde;
pub mod types;
mod value;

#[cfg(feature = "derive")]
pub use chconn_derive::Row;
pub use client::{
    Config, Conn, Insert, Pool, PoolOptions, PooledConn, Query, RowBlock, RowCursor, RowInsert,
    Select,
};
#[cfg(feature = "tls")]
pub use client::{TlsConfig, TlsRoots};
pub use codec::block::ColumnHeader;
pub use codec::compress::Compression;
pub use error::{Error, Result, ServerException};
pub use native::NativeReader;
pub use protocol::{Progress, ServerInfo};
pub use row::{Row, RowRead, RowWrite};
pub use value::Value;

/// Compiles the README's examples as doctests.
#[cfg(doctest)]
#[doc = include_str!("../../README.md")]
struct ReadmeDoctests;

/// Used by the code `#[derive(Row)]` generates. Not a public API.
#[doc(hidden)]
pub use row::fast as __private;

/// Entry points for the fuzz targets in `chconn/fuzz`. Not a public API.
#[cfg(feature = "fuzzing")]
#[doc(hidden)]
#[path = "fuzz.rs"]
pub mod __fuzz;
