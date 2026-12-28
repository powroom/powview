//! The time of the stored records.
//!
//! A record holds its times as RFC 3339 text in UTC with milliseconds, such as
//! `2026-12-21T10:00:00.000Z`. The text is read once, where it enters the program, and is a
//! [`Timestamp`] from then on. A text that is not RFC 3339 refuses the file that holds it.

use std::fmt;
use std::str::FromStr;

use chrono::{DateTime, ParseError, SecondsFormat, SubsecRound, Utc};
use serde::de::{self, Unexpected, Visitor};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// A moment in UTC, held to whole milliseconds, which is the precision of the stored records.
///
/// The text form is RFC 3339 with a `Z` suffix and three decimals. Reading accepts any RFC 3339
/// offset and gives the same moment.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Timestamp(DateTime<Utc>);

impl Timestamp {
    /// The current time, cut to whole milliseconds.
    #[must_use]
    pub fn now() -> Self {
        Self::from(Utc::now())
    }

    /// The moment as a [`DateTime`] in UTC.
    #[must_use]
    pub fn as_datetime(self) -> DateTime<Utc> {
        self.0
    }
}

impl From<DateTime<Utc>> for Timestamp {
    /// Cuts the sub-millisecond digits off. A time then equals the time that is read back from its
    /// text.
    fn from(time: DateTime<Utc>) -> Self {
        Self(time.trunc_subsecs(3))
    }
}

impl FromStr for Timestamp {
    type Err = ParseError;

    /// Reads RFC 3339 text. The offset is converted to UTC, and the text is cut to milliseconds.
    fn from_str(text: &str) -> Result<Self, ParseError> {
        DateTime::parse_from_rfc3339(text).map(|time| Self::from(time.with_timezone(&Utc)))
    }
}

impl fmt::Display for Timestamp {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0.to_rfc3339_opts(SecondsFormat::Millis, true))
    }
}

impl Serialize for Timestamp {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for Timestamp {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_str(TimestampVisitor)
    }
}

/// Reads a time from text. Any other JSON type, and any text that is not RFC 3339, is refused with
/// a message that names the expected form.
struct TimestampVisitor;

impl Visitor<'_> for TimestampVisitor {
    type Value = Timestamp;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a time in RFC 3339 form, such as 2026-12-21T10:00:00.000Z")
    }

    fn visit_str<E: de::Error>(self, text: &str) -> Result<Timestamp, E> {
        text.parse::<Timestamp>()
            .map_err(|_| E::invalid_value(Unexpected::Str(text), &self))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn time(text: &str) -> Timestamp {
        text.parse().expect("a time in RFC 3339 form")
    }

    #[test]
    fn the_text_form_is_utc_with_milliseconds_and_a_z_suffix() {
        let stamp = time("2023-11-14T22:13:20.123Z");
        assert_eq!(stamp.to_string(), "2023-11-14T22:13:20.123Z");
        assert_eq!(
            serde_json::to_value(stamp).expect("json"),
            serde_json::json!("2023-11-14T22:13:20.123Z")
        );
    }

    #[test]
    fn a_whole_second_still_has_three_decimals() {
        assert_eq!(
            time("2023-11-14T22:13:20Z").to_string(),
            "2023-11-14T22:13:20.000Z"
        );
    }

    #[test]
    fn sub_millisecond_digits_are_cut_off_and_the_text_round_trips() {
        let stamp = Timestamp::from(DateTime::<Utc>::from_timestamp_nanos(
            1_700_000_000_123_456_789,
        ));
        assert_eq!(stamp.to_string(), "2023-11-14T22:13:20.123Z");
        let text = serde_json::to_string(&stamp).expect("json");
        let back: Timestamp = serde_json::from_str(&text).expect("the text reads back");
        assert_eq!(back, stamp);
        assert_eq!(back.as_datetime().timestamp_subsec_nanos(), 123_000_000);
    }

    #[test]
    fn an_offset_other_than_z_is_the_same_moment() {
        let utc = time("2026-01-01T08:00:00.000Z");
        let offset = time("2026-01-01T10:00:00.000+02:00");
        assert_eq!(utc, offset);
        assert_eq!(offset.to_string(), "2026-01-01T08:00:00.000Z");
    }

    #[test]
    fn an_empty_text_and_now_are_refused_with_the_expected_form() {
        for text in ["", "now", "2026-01-01", "10:00:00Z"] {
            let error = serde_json::from_value::<Timestamp>(serde_json::json!(text))
                .expect_err("not a time");
            let message = error.to_string();
            assert!(
                message.contains("expected a time in RFC 3339 form"),
                "{message}"
            );
        }
    }

    #[test]
    fn a_value_that_is_not_text_is_refused_with_the_expected_form() {
        for value in [
            serde_json::Value::Null,
            serde_json::json!(1_700_000_000_000_i64),
        ] {
            let error = serde_json::from_value::<Timestamp>(value).expect_err("not text");
            assert!(
                error
                    .to_string()
                    .contains("expected a time in RFC 3339 form"),
                "{error}"
            );
        }
    }

    #[test]
    fn the_order_follows_the_moment_and_not_the_text() {
        // The text "10:00" sorts after "09:00", but with +02:00 it is 08:00 UTC, the earlier moment.
        let text_later = time("2026-01-01T10:00:00.000+02:00");
        let text_earlier = time("2026-01-01T09:00:00.000Z");
        assert!(text_later < text_earlier);
        assert_eq!(text_later.max(text_earlier), text_earlier);
    }
}
