use jiff::Timestamp;
use jiff::fmt::temporal::DateTimePrinter;
use jiff::tz::Offset;
use serde::Serializer;

fn printer_for(timestamp: Timestamp) -> DateTimePrinter {
    let nanosecond = timestamp.subsec_nanosecond();
    // jiff trims trailing zeros, but stored rows and api clients carry 3, 6 or 9 fraction digits
    let digits = if nanosecond == 0 {
        0
    } else if nanosecond % 1_000_000 == 0 {
        3
    } else if nanosecond % 1_000 == 0 {
        6
    } else {
        9
    };
    DateTimePrinter::new().precision(Some(digits))
}

pub fn format(timestamp: Timestamp) -> String {
    printer_for(timestamp).timestamp_with_offset_to_string(&timestamp, Offset::UTC)
}

pub fn format_zulu(timestamp: Timestamp) -> String {
    printer_for(timestamp).timestamp_to_string(&timestamp)
}

pub fn serialize<S: Serializer>(timestamp: &Timestamp, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.serialize_str(&format_zulu(*timestamp))
}

pub fn serialize_optional<S: Serializer>(
    timestamp: &Option<Timestamp>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    match timestamp {
        Some(timestamp) => serialize(timestamp, serializer),
        None => serializer.serialize_none(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::{Deserialize, Serialize};

    #[derive(Serialize, Deserialize)]
    struct Stamped {
        #[serde(serialize_with = "serialize")]
        at: Timestamp,
        #[serde(serialize_with = "serialize_optional")]
        until: Option<Timestamp>,
    }

    fn noon_and(nanosecond: i32) -> Timestamp {
        let noon: Timestamp = "2026-08-04T12:30:00Z".parse().unwrap();
        Timestamp::new(noon.as_second(), nanosecond).unwrap()
    }

    #[test]
    fn format_writes_the_utc_offset_and_the_fraction_in_groups_of_three() {
        assert_eq!(format(noon_and(0)), "2026-08-04T12:30:00+00:00");
        assert_eq!(
            format(noon_and(500_000_000)),
            "2026-08-04T12:30:00.500+00:00"
        );
        assert_eq!(
            format(noon_and(123_456_000)),
            "2026-08-04T12:30:00.123456+00:00"
        );
        assert_eq!(
            format(noon_and(123_456_780)),
            "2026-08-04T12:30:00.123456780+00:00"
        );
    }

    #[test]
    fn format_zulu_writes_z_and_the_fraction_in_groups_of_three() {
        assert_eq!(format_zulu(noon_and(0)), "2026-08-04T12:30:00Z");
        assert_eq!(
            format_zulu(noon_and(123_400_000)),
            "2026-08-04T12:30:00.123400Z"
        );
    }

    #[test]
    fn json_writes_z_and_the_fraction_in_groups_of_three() {
        let whole = Stamped {
            at: noon_and(0),
            until: None,
        };
        assert_eq!(
            serde_json::to_string(&whole).unwrap(),
            r#"{"at":"2026-08-04T12:30:00Z","until":null}"#
        );

        let fractional = Stamped {
            at: noon_and(120_000_000),
            until: Some(noon_and(1_000)),
        };
        assert_eq!(
            serde_json::to_string(&fractional).unwrap(),
            r#"{"at":"2026-08-04T12:30:00.120Z","until":"2026-08-04T12:30:00.000001Z"}"#
        );
    }

    #[test]
    fn json_reads_what_clients_and_this_server_write() {
        let sent = [
            ("2026-08-04T12:30:00Z", 0),
            ("2026-08-04T12:30:00.000Z", 0),
            ("2026-08-04T12:30:00.120Z", 120_000_000),
            ("2026-08-04T12:30:00+00:00", 0),
            ("2026-08-04T12:30:00.123456780+00:00", 123_456_780),
            ("2026-08-04T14:30:00+02:00", 0),
            ("2026-08-04T07:30:00.5-05:00", 500_000_000),
        ];
        for (text, nanosecond) in sent {
            let json = format!(r#"{{"at":"{text}","until":"{text}"}}"#);
            let stamped: Stamped = serde_json::from_str(&json).unwrap();
            assert_eq!(stamped.at, noon_and(nanosecond), "{text}");
            assert_eq!(stamped.until, Some(noon_and(nanosecond)), "{text}");
        }

        let absent: Stamped = serde_json::from_str(r#"{"at":"2026-08-04T12:30:00Z"}"#).unwrap();
        assert_eq!(absent.until, None);
    }

    #[test]
    fn format_reads_back_to_the_same_instant() {
        for nanosecond in [0, 500_000_000, 123_456_000, 123_456_780] {
            let timestamp = noon_and(nanosecond);
            assert_eq!(format(timestamp).parse::<Timestamp>().unwrap(), timestamp);
        }
    }
}
