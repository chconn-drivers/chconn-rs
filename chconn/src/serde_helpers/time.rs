//! Types of the [`time`](::time) crate as date and time columns.

use ::serde::de::Error as _;
use ::serde::ser::Error as _;
use ::serde::{Deserialize, Deserializer, Serialize, Serializer};
use ::time::{Date, Duration, OffsetDateTime};

/// 1970-01-01, the day 0 of `Date` and `Date32`.
fn epoch() -> Date {
    Date::from_ordinal_date(1970, 1).expect("1970-01-01 is a date")
}

/// An `OffsetDateTime` as `DateTime`, in seconds.
pub mod datetime {
    use super::*;

    option!(
        OffsetDateTime,
        "`Option<OffsetDateTime>` as `Nullable(DateTime)`."
    );

    pub fn serialize<S: Serializer>(dt: &OffsetDateTime, s: S) -> Result<S::Ok, S::Error> {
        u32::try_from(dt.unix_timestamp())
            .map_err(|_| S::Error::custom(format!("{dt} is not a DateTime")))?
            .serialize(s)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<OffsetDateTime, D::Error> {
        let secs = u32::deserialize(d)?;
        OffsetDateTime::from_unix_timestamp(i64::from(secs)).map_err(D::Error::custom)
    }
}

/// An `OffsetDateTime` as `DateTime64`, one module per precision.
pub mod datetime64 {
    use super::*;

    /// `unit` is how many nanoseconds one tick of the column is.
    fn to_ticks<S: Serializer>(dt: &OffsetDateTime, unit: i128, s: S) -> Result<S::Ok, S::Error> {
        i64::try_from(dt.unix_timestamp_nanos() / unit)
            .map_err(|_| S::Error::custom(format!("{dt} is not a DateTime64")))?
            .serialize(s)
    }

    fn from_ticks<'de, D: Deserializer<'de>>(d: D, unit: i128) -> Result<OffsetDateTime, D::Error> {
        let ticks = i64::deserialize(d)?;
        OffsetDateTime::from_unix_timestamp_nanos(i128::from(ticks) * unit)
            .map_err(D::Error::custom)
    }

    macro_rules! precision {
        ($name:ident, $unit:expr, $doc:literal) => {
            #[doc = $doc]
            pub mod $name {
                use super::*;

                option!(
                    OffsetDateTime,
                    concat!("`Option<OffsetDateTime>` as `Nullable(", $doc, ")`.")
                );

                pub fn serialize<S: Serializer>(
                    dt: &OffsetDateTime,
                    s: S,
                ) -> Result<S::Ok, S::Error> {
                    to_ticks(dt, $unit, s)
                }

                pub fn deserialize<'de, D: Deserializer<'de>>(
                    d: D,
                ) -> Result<OffsetDateTime, D::Error> {
                    from_ticks(d, $unit)
                }
            }
        };
    }

    precision!(secs, 1_000_000_000, "DateTime64(0)");
    precision!(millis, 1_000_000, "DateTime64(3)");
    precision!(micros, 1_000, "DateTime64(6)");
    precision!(nanos, 1, "DateTime64(9)");
}

/// A [`Date`] as `Date`, in days since 1970-01-01 (1970 to 2149).
pub mod date {
    use super::*;

    option!(Date, "`Option<Date>` as `Nullable(Date)`.");

    pub fn serialize<S: Serializer>(date: &Date, s: S) -> Result<S::Ok, S::Error> {
        u16::try_from((*date - epoch()).whole_days())
            .map_err(|_| S::Error::custom(format!("{date} is not a Date")))?
            .serialize(s)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Date, D::Error> {
        let days = u16::deserialize(d)?;
        Ok(epoch() + Duration::days(i64::from(days)))
    }
}

/// A [`Date`] as `Date32`, in days since 1970-01-01 (1900 to 2299).
pub mod date32 {
    use super::*;

    option!(Date, "`Option<Date>` as `Nullable(Date32)`.");

    pub fn serialize<S: Serializer>(date: &Date, s: S) -> Result<S::Ok, S::Error> {
        let min = Date::from_ordinal_date(1900, 1).expect("a date");
        let max = Date::from_ordinal_date(2299, 365).expect("a date");
        if *date < min || *date > max {
            return Err(S::Error::custom(format!("{date} is not a Date32")));
        }
        i32::try_from((*date - epoch()).whole_days())
            .map_err(|_| S::Error::custom(format!("{date} is not a Date32")))?
            .serialize(s)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Date, D::Error> {
        let days = i32::deserialize(d)?;
        epoch()
            .checked_add(Duration::days(i64::from(days)))
            .ok_or_else(|| D::Error::custom(format!("{days} days is out of range")))
    }
}

/// A [`Duration`] as `Time`, in whole seconds.
#[allow(clippy::module_inception)]
pub mod time {
    use super::*;

    option!(Duration, "`Option<Duration>` as `Nullable(Time)`.");

    pub fn serialize<S: Serializer>(v: &Duration, s: S) -> Result<S::Ok, S::Error> {
        i32::try_from(v.whole_seconds())
            .map_err(|_| S::Error::custom(format!("{v} is not a Time")))?
            .serialize(s)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Duration, D::Error> {
        i32::deserialize(d).map(|secs| Duration::seconds(i64::from(secs)))
    }
}

/// A [`Duration`] as `Time64`, one module per precision.
pub mod time64 {
    use super::*;

    macro_rules! precision {
        ($name:ident, $doc:literal, $whole:ident, $make:ident) => {
            #[doc = $doc]
            pub mod $name {
                use super::*;

                option!(
                    Duration,
                    concat!("`Option<Duration>` as `Nullable(", $doc, ")`.")
                );

                pub fn serialize<S: Serializer>(v: &Duration, s: S) -> Result<S::Ok, S::Error> {
                    i64::try_from(v.$whole())
                        .map_err(|_| S::Error::custom(format!("{v:?} is not a {}", $doc)))?
                        .serialize(s)
                }

                pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Duration, D::Error> {
                    i64::deserialize(d).map(Duration::$make)
                }
            }
        };
    }

    precision!(secs, "Time64(0)", whole_seconds, seconds);
    precision!(millis, "Time64(3)", whole_milliseconds, milliseconds);
    precision!(micros, "Time64(6)", whole_microseconds, microseconds);
    precision!(nanos, "Time64(9)", whole_nanoseconds, nanoseconds);
}
