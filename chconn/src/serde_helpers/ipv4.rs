//! [`Ipv4Addr`] as an `IPv4` column, which holds a `u32`.

use std::net::Ipv4Addr;

use ::serde::{Deserialize, Deserializer, Serialize, Serializer};

option!(Ipv4Addr, "`Option<Ipv4Addr>` as `Nullable(IPv4)`.");

pub fn serialize<S: Serializer>(ip: &Ipv4Addr, s: S) -> Result<S::Ok, S::Error> {
    u32::from(*ip).serialize(s)
}

pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Ipv4Addr, D::Error> {
    u32::deserialize(d).map(Ipv4Addr::from)
}
