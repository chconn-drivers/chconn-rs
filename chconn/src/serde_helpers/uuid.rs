//! [`Uuid`] as a `UUID` column, written as the pair of `u64`s that
//! [`Uuid::as_u64_pair`] gives (text when the format is human readable).

use ::serde::de::Error as _;
use ::serde::{Deserialize, Deserializer, Serialize, Serializer};
use ::uuid_crate::Uuid;

option!(Uuid, "`Option<Uuid>` as `Nullable(UUID)`.");

pub fn serialize<S: Serializer>(id: &Uuid, s: S) -> Result<S::Ok, S::Error> {
    if s.is_human_readable() {
        id.to_string().serialize(s)
    } else {
        id.as_u64_pair().serialize(s)
    }
}

pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Uuid, D::Error> {
    if d.is_human_readable() {
        let text = <&str>::deserialize(d)?;
        Uuid::parse_str(text).map_err(D::Error::custom)
    } else {
        let (high, low) = <(u64, u64)>::deserialize(d)?;
        Ok(Uuid::from_u64_pair(high, low))
    }
}
