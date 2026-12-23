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
//! A date or time helper is for the columns of its unit: `datetime64::millis`
//! for `DateTime64(3)`, and it is an error on a `DateTime64(6)`, a `DateTime`
//! or a `Time64(3)`. A column of plain integers takes and gives the ticks of
//! any helper. The unit is not checked when serde keeps a copy of the value
//! first: reading an enum that is `untagged` or has a `tag`, or a field with
//! `#[serde(flatten)]`.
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

/// Reads the integer of a time helper; `name` is the newtype struct it was
/// written as (see `UNITS` in `value.rs`).
#[cfg(any(feature = "chrono", feature = "time"))]
fn read<'de, T, D>(name: &'static str, d: D) -> Result<T, D::Error>
where
    T: ::serde::Deserialize<'de>,
    D: ::serde::Deserializer<'de>,
{
    use ::serde::de::{Deserializer, Error, IntoDeserializer, Visitor};

    struct Ticks<T>(std::marker::PhantomData<T>);

    impl<'de, T: ::serde::Deserialize<'de>> Visitor<'de> for Ticks<T> {
        type Value = T;

        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str(std::any::type_name::<T>())
        }

        fn visit_newtype_struct<D: Deserializer<'de>>(self, d: D) -> Result<T, D::Error> {
            T::deserialize(d)
        }

        // A format may give the integer without the newtype struct.
        fn visit_i64<E: Error>(self, v: i64) -> Result<T, E> {
            T::deserialize(v.into_deserializer())
        }

        fn visit_u64<E: Error>(self, v: u64) -> Result<T, E> {
            T::deserialize(v.into_deserializer())
        }
    }

    d.deserialize_newtype_struct(name, Ticks(std::marker::PhantomData))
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
