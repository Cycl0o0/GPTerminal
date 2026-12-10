//! Time as the state files need it: instants written the way 3.x wrote
//! them, and the local calendar that usage records and transcripts are
//! keyed by.
//!
//! Stores take a [`Clock`] instead of asking the operating system, so a test
//! decides what time it is and which zone is local.

use std::fmt;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use jiff::tz::TimeZone;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// An instant. Its text form is RFC 3339 in UTC with only the fractional
/// digits it needs (`2026-12-09T08:30:16.369209Z`), which is what Go's
/// `time.Time` wrote into every 3.x state file and what it reads back.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Timestamp(jiff::Timestamp);

impl Timestamp {
    /// Reads an RFC 3339 instant with any offset and zero to nine
    /// fractional digits.
    pub fn parse(text: &str) -> Option<Timestamp> {
        text.trim().parse().ok().map(Timestamp)
    }

    pub fn from_unix_seconds(seconds: i64) -> Option<Timestamp> {
        jiff::Timestamp::from_second(seconds).ok().map(Timestamp)
    }

    pub fn from_system_time(time: SystemTime) -> Option<Timestamp> {
        jiff::Timestamp::try_from(time).ok().map(Timestamp)
    }

    #[cfg(test)]
    fn rfc3339(self) -> String {
        self.0.to_string()
    }

    /// Without the fraction, as the serve protocol reports times.
    pub fn rfc3339_seconds(self) -> String {
        self.0.strftime("%Y-%m-%dT%H:%M:%SZ").to_string()
    }

    /// This instant moved forward, stopping at the latest representable one.
    pub fn plus(self, duration: Duration) -> Timestamp {
        Timestamp(
            self.0
                .saturating_add(duration)
                .unwrap_or(jiff::Timestamp::MAX),
        )
    }

    /// How long after `earlier` this is; zero when it is not after it.
    pub fn since(self, earlier: Timestamp) -> Duration {
        self.0
            .duration_since(earlier.0)
            .try_into()
            .unwrap_or(Duration::ZERO)
    }
}

impl fmt::Display for Timestamp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.0, f)
    }
}

impl Serialize for Timestamp {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for Timestamp {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        Timestamp::parse(&text)
            .ok_or_else(|| serde::de::Error::custom(format!("`{text}` is not an RFC 3339 time")))
    }
}

/// A timestamp field read leniently: a missing, null or unreadable value is
/// `None`, so one odd field never makes a whole state file unloadable.
pub(crate) fn lenient_timestamp<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Timestamp>, D::Error> {
    let value = Option::<serde_json::Value>::deserialize(deserializer)?;
    Ok(value
        .as_ref()
        .and_then(serde_json::Value::as_str)
        .and_then(Timestamp::parse))
}

/// Where "now" comes from, and which time zone counts as local.
#[derive(Clone)]
pub struct Clock {
    now: Arc<dyn Fn() -> Timestamp + Send + Sync>,
    zone: TimeZone,
}

impl fmt::Debug for Clock {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Clock")
            .field("zone", &self.zone)
            .finish_non_exhaustive()
    }
}

impl Clock {
    /// The machine's clock and time zone.
    pub fn system() -> Clock {
        Clock {
            now: Arc::new(|| Timestamp(jiff::Timestamp::now())),
            zone: TimeZone::system(),
        }
    }

    /// A clock that reads `now` every time it is asked; local time is UTC.
    pub fn from_fn(now: impl Fn() -> Timestamp + Send + Sync + 'static) -> Clock {
        Clock {
            now: Arc::new(now),
            zone: TimeZone::UTC,
        }
    }

    /// A clock that stands still; local time is UTC.
    pub fn fixed(at: Timestamp) -> Clock {
        Clock::from_fn(move || at)
    }

    /// The same clock with local time a whole number of hours from UTC.
    /// Offsets no real zone has leave the zone unchanged.
    #[cfg(any(test, feature = "test-util"))]
    pub fn with_utc_offset(mut self, hours: i8) -> Clock {
        if let Ok(offset) = jiff::tz::Offset::from_hours(hours) {
            self.zone = TimeZone::fixed(offset);
        }
        self
    }

    pub fn now(&self) -> Timestamp {
        (self.now)()
    }

    pub fn local(&self, at: Timestamp) -> LocalTime {
        LocalTime(at.0.to_zoned(self.zone.clone()))
    }

    pub fn local_now(&self) -> LocalTime {
        self.local(self.now())
    }
}

/// An instant seen in the local time zone, in the formats 3.x printed and
/// keyed its files by.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalTime(jiff::Zoned);

impl LocalTime {
    /// `2026-12`: the month usage is accounted under.
    pub fn month(&self) -> String {
        self.format("%Y-%m")
    }

    /// `2026-12-09`: the key of a day's cost.
    pub fn date(&self) -> String {
        self.format("%Y-%m-%d")
    }

    /// `08:30`: the time shown beside a transcript entry.
    pub fn clock(&self) -> String {
        self.format("%H:%M")
    }

    /// `2026-12-09 08:30`: the session table's `UPDATED` column.
    pub fn date_and_clock(&self) -> String {
        self.format("%Y-%m-%d %H:%M")
    }

    /// `20261209-083016`: the suffix of an automatically named session.
    pub fn compact(&self) -> String {
        self.format("%Y%m%d-%H%M%S")
    }

    /// `Wed, 09 Dec 2026 08:30:16 UTC`: the long form `sessions show` and
    /// the markdown export print.
    pub fn rfc1123(&self) -> String {
        self.format("%a, %d %b %Y %H:%M:%S %Z")
    }

    fn format(&self, pattern: &str) -> String {
        self.0.strftime(pattern).to_string()
    }
}

/// The ISO week (`2026-W50`) a `YYYY-MM-DD` date falls in.
pub(crate) fn iso_week(date: &str) -> Option<String> {
    let week = date.parse::<jiff::civil::Date>().ok()?.iso_week_date();
    Some(format!("{}-W{:02}", week.year(), week.week()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(text: &str) -> Timestamp {
        Timestamp::parse(text).unwrap()
    }

    #[test]
    fn instants_are_written_the_way_go_wrote_them() {
        assert_eq!(
            at("2026-12-09T08:30:16.369209Z").rfc3339(),
            "2026-12-09T08:30:16.369209Z"
        );
        assert_eq!(
            at("2026-12-09T08:30:16.500000000Z").rfc3339(),
            "2026-12-09T08:30:16.5Z"
        );
        assert_eq!(at("2026-07-06T10:00:00Z").rfc3339(), "2026-07-06T10:00:00Z");
        assert_eq!(
            serde_json::to_string(&at("2026-07-06T10:00:00.25Z")).unwrap(),
            "\"2026-07-06T10:00:00.25Z\""
        );
    }

    #[test]
    fn instants_are_read_with_any_offset_and_precision() {
        assert_eq!(at("2026-07-07T11:15:02+02:00"), at("2026-07-07T09:15:02Z"));
        assert_eq!(
            at("2026-12-09T08:30:16.123456789Z").rfc3339_seconds(),
            "2026-12-09T08:30:16Z"
        );
        assert_eq!(Timestamp::parse("yesterday"), None);
        assert_eq!(Timestamp::parse("2026-12-09"), None);
        assert!(serde_json::from_str::<Timestamp>("\"soon\"").is_err());
    }

    #[test]
    fn a_lenient_field_survives_anything() {
        #[derive(Deserialize)]
        struct Holder {
            #[serde(default, deserialize_with = "lenient_timestamp")]
            at: Option<Timestamp>,
        }
        let read = |json: &str| serde_json::from_str::<Holder>(json).unwrap().at;
        assert_eq!(
            read(r#"{"at":"2026-07-06T10:00:00Z"}"#),
            Some(at("2026-07-06T10:00:00Z"))
        );
        assert_eq!(read(r#"{"at":"last week"}"#), None);
        assert_eq!(read(r#"{"at":null}"#), None);
        assert_eq!(read(r#"{"at":17}"#), None);
        assert_eq!(read("{}"), None);
    }

    #[test]
    fn arithmetic_never_goes_backwards() {
        let start = at("2026-12-09T08:30:16Z");
        let later = start.plus(Duration::from_secs(90));
        assert_eq!(later, at("2026-12-09T08:31:46Z"));
        assert_eq!(later.since(start), Duration::from_secs(90));
        assert_eq!(start.since(later), Duration::ZERO);
        assert_eq!(
            Timestamp::from_unix_seconds(1_700_000_000),
            Some(at("2023-11-14T22:13:20Z"))
        );
    }

    #[test]
    fn local_formats_follow_the_clocks_zone() {
        let instant = at("2026-12-31T23:30:16Z");
        let utc = Clock::fixed(instant);
        assert_eq!(utc.now(), instant);
        assert_eq!(utc.local_now().month(), "2026-12");
        assert_eq!(utc.local_now().date(), "2026-12-31");
        assert_eq!(utc.local_now().clock(), "23:30");
        assert_eq!(utc.local_now().date_and_clock(), "2026-12-31 23:30");
        assert_eq!(utc.local_now().compact(), "20261231-233016");
        assert_eq!(utc.local_now().rfc1123(), "Thu, 31 Dec 2026 23:30:16 UTC");

        let ahead = utc.clone().with_utc_offset(2);
        assert_eq!(ahead.now(), instant);
        assert_eq!(ahead.local_now().month(), "2027-01");
        assert_eq!(ahead.local_now().date(), "2027-01-01");
        assert_eq!(ahead.local_now().clock(), "01:30");
    }

    #[test]
    fn a_clock_from_a_function_is_read_every_time() {
        use std::sync::atomic::{AtomicI64, Ordering};
        let seconds = Arc::new(AtomicI64::new(1_700_000_000));
        let source = Arc::clone(&seconds);
        let clock = Clock::from_fn(move || {
            Timestamp::from_unix_seconds(source.fetch_add(60, Ordering::SeqCst)).unwrap()
        });
        let first = clock.now();
        assert_eq!(clock.now().since(first), Duration::from_secs(60));
    }

    #[test]
    fn iso_weeks_follow_the_iso_calendar() {
        assert_eq!(iso_week("2026-12-09").as_deref(), Some("2026-W50"));
        // The first days of 2027 still belong to the last ISO week of 2026.
        assert_eq!(iso_week("2027-01-01").as_deref(), Some("2026-W53"));
        assert_eq!(iso_week("2026-02-30"), None);
        assert_eq!(iso_week("today"), None);
    }
}
