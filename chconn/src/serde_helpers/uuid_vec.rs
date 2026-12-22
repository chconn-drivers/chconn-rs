//! A `Vec<Uuid>` as an `Array(UUID)` column.

use std::fmt;

use ::serde::de::{Error as _, SeqAccess, Visitor};
use ::serde::ser::SerializeSeq;
use ::serde::{Deserializer, Serializer};
use ::uuid_crate::Uuid;

pub fn serialize<S: Serializer>(ids: &[Uuid], s: S) -> Result<S::Ok, S::Error> {
    let text = s.is_human_readable();
    let mut seq = s.serialize_seq(Some(ids.len()))?;
    for id in ids {
        if text {
            seq.serialize_element(&id.to_string())?;
        } else {
            seq.serialize_element(&id.as_u64_pair())?;
        }
    }
    seq.end()
}

struct Ids {
    text: bool,
}

impl<'de> Visitor<'de> for Ids {
    type Value = Vec<Uuid>;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a sequence of UUIDs")
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Vec<Uuid>, A::Error> {
        let mut ids = Vec::with_capacity(seq.size_hint().unwrap_or(0).min(4096));
        if self.text {
            while let Some(text) = seq.next_element::<&str>()? {
                ids.push(Uuid::parse_str(text).map_err(A::Error::custom)?);
            }
        } else {
            while let Some((high, low)) = seq.next_element::<(u64, u64)>()? {
                ids.push(Uuid::from_u64_pair(high, low));
            }
        }
        Ok(ids)
    }
}

pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<Uuid>, D::Error> {
    let text = d.is_human_readable();
    d.deserialize_seq(Ids { text })
}
