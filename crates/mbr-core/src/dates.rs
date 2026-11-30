//! Small conversions between mbr's date vocabulary and [`jiff`]'s.
//!
//! mbr's own types speak `i32` years and `u32` months/days (they are on the
//! wire and in public enums such as [`crate::calendar::Period`]); jiff's civil
//! types use `i16`/`i8`. These helpers are the one place that narrowing
//! happens, so an out-of-range value is `None` rather than a wrapped integer.
//!
//! Pure apart from [`local_now`], [`local_today`] and [`utc_now`], which read
//! the clock (and, for the first two, the system time zone).

use jiff::civil::{Date, DateTime, Time};
use jiff::tz::TimeZone;
use jiff::{Timestamp, ZonedDateTime};

/// The date `year`-`month`-`day`, if it exists (jiff's range is years
/// -9999 to 9999).
pub fn ymd(year: i32, month: u32, day: u32) -> Option<Date> {
    Date::new(
        i16::try_from(year).ok()?,
        i8::try_from(month).ok()?,
        i8::try_from(day).ok()?,
    )
    .ok()
}

/// The time `hour`:`minute`:00, if it exists (hour 0–23, minute 0–59).
pub fn hm(hour: u32, minute: u32) -> Option<Time> {
    Time::new(i8::try_from(hour).ok()?, i8::try_from(minute).ok()?, 0, 0).ok()
}

/// Strictly `YYYY-MM-DD`: four ASCII digits, a hyphen, two, a hyphen, two,
/// nothing around them, and a real calendar date.
pub fn parse_ymd(s: &str) -> Option<Date> {
    let b = s.as_bytes();
    if b.len() != 10 || b[4] != b'-' || b[7] != b'-' {
        return None;
    }
    let number = |digits: &[u8]| {
        digits.iter().all(u8::is_ascii_digit).then(|| {
            digits
                .iter()
                .fold(0u32, |n, d| n * 10 + u32::from(d - b'0'))
        })
    };
    ymd(
        i32::try_from(number(&b[..4])?).ok()?,
        number(&b[5..7])?,
        number(&b[8..10])?,
    )
}

/// The local date, in `tz`, of the instant `secs` unix seconds; `None` when
/// jiff cannot represent the instant.
pub fn date_of_unix_secs(secs: i64, tz: &TimeZone) -> Option<Date> {
    Timestamp::from_second(secs)
        .ok()
        .map(|t| t.to_zoned_datetime(tz.clone()).date())
}

/// The unix seconds of `datetime` read as UTC, computed by day arithmetic so
/// it works across jiff's whole civil range (a [`Timestamp`] cannot hold the
/// first or last day of it at every offset).
pub fn utc_unix_secs(datetime: DateTime) -> i64 {
    const EPOCH: Date = Date::constant(1970, 1, 1);
    let days = i64::from(
        datetime
            .date()
            .since((jiff::Unit::Day, EPOCH))
            .map_or(0, |span| span.get_days()),
    );
    let time = datetime.time();
    days * 86_400
        + i64::from(time.hour()) * 3_600
        + i64::from(time.minute()) * 60
        + i64::from(time.second())
}

/// The system's local date and time now.
pub fn local_now() -> DateTime {
    ZonedDateTime::now().datetime()
}

/// The system's local date now.
pub fn local_today() -> Date {
    ZonedDateTime::now().date()
}

/// The UTC date and time now, without an offset.
pub fn utc_now() -> DateTime {
    Timestamp::now().to_zoned_datetime(TimeZone::UTC).datetime()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ymd_narrows_without_wrapping() {
        assert_eq!(ymd(2026, 2, 28), Some(Date::constant(2026, 2, 28)));
        assert_eq!(ymd(2026, 2, 29), None);
        assert_eq!(ymd(70_000, 1, 1), None);
        assert_eq!(ymd(2026, 256 + 1, 1), None);
        assert_eq!(ymd(2026, 1, 0), None);
    }

    #[test]
    fn hm_bounds() {
        assert!(hm(23, 59).is_some());
        assert_eq!(hm(24, 0), None);
        assert_eq!(hm(12, 60), None);
    }

    #[test]
    fn parse_ymd_is_strict() {
        assert_eq!(parse_ymd("2026-11-06"), Some(Date::constant(2026, 11, 6)));
        assert_eq!(parse_ymd("0999-01-01"), Some(Date::constant(999, 1, 1)));
        for bad in [
            "2026-1-06",
            "2026-11-6",
            "+2026-11-06",
            "2026-11-06 ",
            "2026/11/06",
            "2026-13-01",
            "2026-02-30",
            "２０２６-11-06",
            "",
        ] {
            assert_eq!(parse_ymd(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn utc_unix_secs_spans_the_civil_range() {
        assert_eq!(utc_unix_secs(Date::constant(1970, 1, 1).at(0, 0, 0, 0)), 0);
        assert_eq!(
            utc_unix_secs(Date::constant(1970, 1, 2).at(1, 2, 3, 0)),
            86_400 + 3_723
        );
        assert_eq!(
            utc_unix_secs(Date::constant(9999, 12, 31).at(0, 0, 0, 0)),
            253_402_214_400
        );
        assert_eq!(
            utc_unix_secs(Date::constant(1000, 1, 1).at(0, 0, 0, 0)),
            -30_610_224_000
        );
    }

    #[test]
    fn date_of_unix_secs_uses_the_zone() {
        let tz = TimeZone::fixed(jiff::tz::Offset::constant(-5));
        assert_eq!(
            date_of_unix_secs(0, &tz),
            Some(Date::constant(1969, 12, 31))
        );
        assert_eq!(
            date_of_unix_secs(0, &TimeZone::UTC),
            Some(Date::constant(1970, 1, 1))
        );
    }
}
