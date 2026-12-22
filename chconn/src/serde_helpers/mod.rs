//! `#[serde(with = "…")]` helpers for fields whose Rust type is not what the
//! column's wire form maps to by itself.
//!
//! Every module has `serialize` and `deserialize`, and an `option` module of
//! the same pair for the `Nullable` column. The names and the conversions
//! are those of the `clickhouse` crate's `serde` module, so moving a row
//! type over renames the path and nothing else.
//!
//! Before 1970 a `DateTime64` value finer than its unit is floored by the
//! `chrono` helpers and truncated toward zero by the `time` ones, as in the
//! `clickhouse` crate.
//!
//! ```
//! # #[cfg(all(feature = "uuid", feature = "derive"))] {
//! # use uuid_crate as uuid;
//! use chconn::Row;
//! use serde::{Deserialize, Serialize};
//!
//! #[derive(Row, Serialize, Deserialize)]
//! struct Visit {
//!     #[serde(with = "chconn::serde::uuid")]
//!     id: uuid::Uuid,
//!     #[serde(with = "chconn::serde::ipv4::option")]
//!     ip: Option<std::net::Ipv4Addr>,
//! }
//! # }
//! ```

/// Declares the `option` submodule of the enclosing helper module: its
/// `serialize` and `deserialize` take `Option<$ty>` and go through the
/// parent's pair for the value inside.
macro_rules! option {
    ($ty:ty, $doc:expr) => {
        #[doc = $doc]
        pub mod option {
            use super::*;

            struct Value<'a>(&'a $ty);

            impl ::serde::Serialize for Value<'_> {
                fn serialize<S: ::serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
                    super::serialize(self.0, s)
                }
            }

            struct Owned($ty);

            impl<'de> ::serde::Deserialize<'de> for Owned {
                fn deserialize<D: ::serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
                    super::deserialize(d).map(Owned)
                }
            }

            pub fn serialize<S: ::serde::Serializer>(
                v: &Option<$ty>,
                s: S,
            ) -> Result<S::Ok, S::Error> {
                match v {
                    Some(v) => s.serialize_some(&Value(v)),
                    None => s.serialize_none(),
                }
            }

            pub fn deserialize<'de, D: ::serde::Deserializer<'de>>(
                d: D,
            ) -> Result<Option<$ty>, D::Error> {
                let v: Option<Owned> = ::serde::Deserialize::deserialize(d)?;
                Ok(v.map(|v| v.0))
            }
        }
    };
}

pub mod ipv4;
#[cfg(feature = "uuid")]
pub mod uuid;
#[cfg(feature = "uuid")]
pub mod uuid_vec;

#[cfg(feature = "chrono")]
pub mod chrono;
#[cfg(feature = "time")]
pub mod time;
