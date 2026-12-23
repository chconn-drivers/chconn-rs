//! Types of the [`chrono`](::chrono) crate as date and time columns.

use super::read;
use ::chrono::{DateTime, Duration, NaiveDate, Utc};
use ::serde::de::Error as _;
use ::serde::ser::Error as _;
use ::serde::{Deserializer, Serializer};

/// 1970-01-01, the day 0 of `Date` and `Date32`.
fn epoch() -> NaiveDate {
    NaiveDate::from_yo_opt(1970, 1).expect("1970-01-01 is a date")
}

type Utc_ = DateTime<Utc>;

/// A `DateTime<Utc>` as `DateTime`, in seconds.
pub mod datetime {
    use super::*;

    option!(Utc_, "`Option<DateTime<Utc>>` as `Nullable(DateTime)`.");

    pub fn serialize<S: Serializer>(dt: &Utc_, s: S) -> Result<S::Ok, S::Error> {
        let ticks = u32::try_from(dt.timestamp())
            .map_err(|_| S::Error::custom(format!("{dt} is not a DateTime")))?;
        s.serialize_newtype_struct("\0chconn::DateTime64(0)", &ticks)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Utc_, D::Error> {
        let secs = read::<u32, _>("\0chconn::DateTime64(0)", d)?;
        DateTime::from_timestamp(i64::from(secs), 0)
            .ok_or_else(|| D::Error::custom(format!("{secs} is not a DateTime<Utc>")))
    }
}

/// A `DateTime<Utc>` as `DateTime64`, one module per precision.
pub mod datetime64 {
    use super::*;

    macro_rules! precision {
        ($name:ident, $doc:literal, $to:expr, $from:expr) => {
            #[doc = $doc]
            pub mod $name {
                use super::*;

                option!(
                    Utc_,
                    concat!("`Option<DateTime<Utc>>` as `Nullable(", $doc, ")`.")
                );

                pub fn serialize<S: Serializer>(dt: &Utc_, s: S) -> Result<S::Ok, S::Error> {
                    let to: fn(&Utc_) -> Option<i64> = $to;
                    let ticks = to(dt)
                        .ok_or_else(|| S::Error::custom(format!("{dt} is not a {}", $doc)))?;
                    s.serialize_newtype_struct(concat!("\0chconn::", $doc), &ticks)
                }

                pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Utc_, D::Error> {
                    let ticks = read::<i64, _>(concat!("\0chconn::", $doc), d)?;
                    let from: fn(i64) -> Option<Utc_> = $from;
                    from(ticks)
                        .ok_or_else(|| D::Error::custom(format!("{ticks} is not a DateTime<Utc>")))
                }
            }
        };
    }

    precision!(secs, "DateTime64(0)", |dt| Some(dt.timestamp()), |t| {
        DateTime::from_timestamp(t, 0)
    });
    precision!(
        millis,
        "DateTime64(3)",
        |dt| Some(dt.timestamp_millis()),
        DateTime::from_timestamp_millis
    );
    precision!(
        micros,
        "DateTime64(6)",
        |dt| Some(dt.timestamp_micros()),
        DateTime::from_timestamp_micros
    );
    precision!(nanos, "DateTime64(9)", |dt| dt.timestamp_nanos_opt(), |t| {
        Some(DateTime::from_timestamp_nanos(t))
    });
}

/// A [`NaiveDate`] as `Date`, in days since 1970-01-01 (1970 to 2149).
pub mod date {
    use super::*;

    option!(NaiveDate, "`Option<NaiveDate>` as `Nullable(Date)`.");

    pub fn serialize<S: Serializer>(date: &NaiveDate, s: S) -> Result<S::Ok, S::Error> {
        let ticks = u16::try_from((*date - epoch()).num_days())
            .map_err(|_| S::Error::custom(format!("{date} is not a Date")))?;
        s.serialize_newtype_struct("\0chconn::Date", &ticks)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<NaiveDate, D::Error> {
        let days = read::<u16, _>("\0chconn::Date", d)?;
        Ok(epoch() + Duration::days(i64::from(days)))
    }
}

/// A [`NaiveDate`] as `Date32`, in days since 1970-01-01 (1900 to 2299).
pub mod date32 {
    use super::*;

    option!(NaiveDate, "`Option<NaiveDate>` as `Nullable(Date32)`.");

    pub fn serialize<S: Serializer>(date: &NaiveDate, s: S) -> Result<S::Ok, S::Error> {
        let min = NaiveDate::from_yo_opt(1900, 1).expect("a date");
        let max = NaiveDate::from_yo_opt(2299, 365).expect("a date");
        if *date < min || *date > max {
            return Err(S::Error::custom(format!("{date} is not a Date32")));
        }
        let ticks = i32::try_from((*date - epoch()).num_days())
            .map_err(|_| S::Error::custom(format!("{date} is not a Date32")))?;
        s.serialize_newtype_struct("\0chconn::Date", &ticks)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<NaiveDate, D::Error> {
        let days = read::<i32, _>("\0chconn::Date", d)?;
        epoch()
            .checked_add_signed(Duration::days(i64::from(days)))
            .ok_or_else(|| D::Error::custom(format!("{days} days is out of range")))
    }
}

/// A [`Duration`] as `Time`, in whole seconds.
#[allow(clippy::module_inception)]
pub mod time {
    use super::*;

    option!(Duration, "`Option<Duration>` as `Nullable(Time)`.");

    pub fn serialize<S: Serializer>(v: &Duration, s: S) -> Result<S::Ok, S::Error> {
        let ticks = i32::try_from(v.num_seconds())
            .map_err(|_| S::Error::custom(format!("{v} is not a Time")))?;
        s.serialize_newtype_struct("\0chconn::Time64(0)", &ticks)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Duration, D::Error> {
        let secs = read::<i32, _>("\0chconn::Time64(0)", d)?;
        Duration::try_seconds(i64::from(secs))
            .ok_or_else(|| D::Error::custom(format!("{secs} seconds is out of range")))
    }
}

/// A [`Duration`] as `Time64`, one module per precision.
pub mod time64 {
    use super::*;

    macro_rules! precision {
        ($name:ident, $doc:literal, $whole:expr, $make:expr) => {
            #[doc = $doc]
            pub mod $name {
                use super::*;

                option!(
                    Duration,
                    concat!("`Option<Duration>` as `Nullable(", $doc, ")`.")
                );

                pub fn serialize<S: Serializer>(v: &Duration, s: S) -> Result<S::Ok, S::Error> {
                    let whole: fn(&Duration) -> Option<i64> = $whole;
                    let ticks = whole(v)
                        .ok_or_else(|| S::Error::custom(format!("{v} is not a {}", $doc)))?;
                    s.serialize_newtype_struct(concat!("\0chconn::", $doc), &ticks)
                }

                pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Duration, D::Error> {
                    let ticks = read::<i64, _>(concat!("\0chconn::", $doc), d)?;
                    let make: fn(i64) -> Option<Duration> = $make;
                    make(ticks).ok_or_else(|| D::Error::custom(format!("{ticks} is out of range")))
                }
            }
        };
    }

    precision!(
        secs,
        "Time64(0)",
        |v| Some(v.num_seconds()),
        Duration::try_seconds
    );
    precision!(
        millis,
        "Time64(3)",
        |v| Some(v.num_milliseconds()),
        Duration::try_milliseconds
    );
    precision!(micros, "Time64(6)", |v| v.num_microseconds(), |t| Some(
        Duration::microseconds(t)
    ));
    precision!(nanos, "Time64(9)", |v| v.num_nanoseconds(), |t| Some(
        Duration::nanoseconds(t)
    ));
}
