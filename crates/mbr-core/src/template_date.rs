//! The template `date` filter and `now()` function.
//!
//! Tera 1 shipped both (on chrono); Tera 2 moved them out of the engine, so
//! mbr registers its own, on jiff, with Tera 1's arguments:
//!
//! - `{{ value | date }}`, `{{ value | date(format="%B %-d, %Y") }}`,
//!   `{{ value | date(format="%H:%M %Z", timezone="Europe/Paris") }}`.
//!   `value` is a date or date-time string (`2026-11-30`,
//!   `2026-11-30T14:05:00`, `2026-11-30 14:05`, `2026-11-30T14:05:00+01:00`,
//!   `…Z`, a bracketed zone `…[Europe/Paris]`) or a unix timestamp in seconds
//!   (integer or float). `format` is a [jiff strftime] string, default
//!   `%Y-%m-%d`. A timestamp, or a string without an offset, is taken as UTC
//!   when `timezone` converts it, as Tera 1 did; without `timezone` a string
//!   keeps the offset it was written with, and a timestamp is formatted in
//!   UTC.
//! - `{{ now() }}` is the current local time as RFC 3339
//!   (`2026-11-30T14:05:00.123456789+01:00`), `now(utc=true)` the same in
//!   UTC, `now(timestamp=true)` the unix time in whole seconds.
//!
//! [jiff strftime]: https://docs.rs/jiff/latest/jiff/fmt/strtime/index.html

use jiff::{
    Timestamp, ZonedDateTime,
    civil::{DateTime, Time},
    fmt::{strtime, temporal::Pieces},
    tz::{Offset, TimeZone},
};
use tera::{Kwargs, State, TeraResult, Value};

/// The `date` filter's format when the template names none.
pub const DEFAULT_DATE_FORMAT: &str = "%Y-%m-%d";

/// A parsed `date` input: an instant with the zone it is shown in, or a civil
/// date-time with no offset (formatted as written; `%z` and `%Z` fail).
enum DateInput {
    Zoned(ZonedDateTime),
    Civil(DateTime),
}

/// Registers `date` and `now` on `tera`.
pub fn register(tera: &mut tera::Tera) {
    tera.register_filter("date", date_filter);
    tera.register_function("now", now_function);
}

fn date_filter(value: Value, kwargs: Kwargs, _: &State) -> TeraResult<String> {
    let format = kwargs.get::<&str>("format")?.unwrap_or(DEFAULT_DATE_FORMAT);
    let timezone = kwargs
        .get::<&str>("timezone")?
        .map(|name| {
            TimeZone::get(name).map_err(|e| {
                tera::Error::message(format!("Filter `date`: unknown timezone `{name}`: {e}"))
            })
        })
        .transpose()?;
    let input = parse_date_input(&value)?;
    format_date(input, format, timezone)
}

/// Reads a `date` filter input; see the module docs for what is accepted.
fn parse_date_input(value: &Value) -> TeraResult<DateInput> {
    if let Some(text) = value.as_str() {
        return parse_date_text(text.trim());
    }
    let timestamp = if let Some(seconds) = value.as_i64() {
        Timestamp::from_second(seconds).ok()
    } else if let Some(seconds) = value.as_f64() {
        // Whole nanoseconds; a float out of range is refused below.
        let nanos = seconds * 1e9;
        (nanos.is_finite() && nanos.abs() < i128::MAX as f64)
            .then(|| Timestamp::from_nanosecond(nanos as i128).ok())
            .flatten()
    } else {
        return Err(tera::Error::message(format!(
            "Filter `date` received a {}, but it takes a date string or a unix timestamp",
            value.name()
        )));
    };
    timestamp
        .map(|ts| DateInput::Zoned(ts.to_zoned_datetime(TimeZone::UTC)))
        .ok_or_else(|| tera::Error::message(format!("Filter `date`: `{value}` is out of range")))
}

fn parse_date_text(text: &str) -> TeraResult<DateInput> {
    let unreadable = || {
        tera::Error::message(format!(
            "Filter `date` cannot read `{text}` as a date: write it like 2026-11-30, \
             2026-11-30T14:05:00 or 2026-11-30T14:05:00+01:00"
        ))
    };
    // A bracketed zone (`…[Europe/Paris]`) is the zone it is shown in.
    if text.ends_with(']')
        && let Ok(zoned) = text.parse::<ZonedDateTime>()
    {
        return Ok(DateInput::Zoned(zoned));
    }
    // jiff's Temporal parser takes `T`, `t` or a space between date and time.
    let pieces = Pieces::parse(text).map_err(|_| unreadable())?;
    let civil = pieces
        .date()
        .to_datetime(pieces.time().unwrap_or(Time::midnight()));
    match pieces.to_numeric_offset() {
        Some(offset) => civil
            .to_zoned_datetime(TimeZone::fixed(offset))
            .map(DateInput::Zoned)
            .map_err(|_| unreadable()),
        None => Ok(DateInput::Civil(civil)),
    }
}

fn format_date(input: DateInput, format: &str, timezone: Option<TimeZone>) -> TeraResult<String> {
    let formatted = match (input, timezone) {
        (DateInput::Zoned(zoned), Some(tz)) => strtime::format(format, &zoned.with_time_zone(tz)),
        (DateInput::Zoned(zoned), None) => strtime::format(format, &zoned),
        (DateInput::Civil(civil), Some(tz)) => {
            let zoned = civil
                .to_zoned_datetime(TimeZone::UTC)
                .map_err(|e| tera::Error::message(format!("Filter `date`: {e}")))?;
            strtime::format(format, &zoned.with_time_zone(tz))
        }
        (DateInput::Civil(civil), None) => strtime::format(format, civil),
    };
    formatted.map_err(|e| {
        tera::Error::message(format!("Filter `date` cannot use format `{format}`: {e}"))
    })
}

fn now_function(kwargs: Kwargs, _: &State) -> TeraResult<Value> {
    let now = Timestamp::now();
    if kwargs.get::<bool>("timestamp")?.unwrap_or(false) {
        return Ok(Value::from(now.as_second()));
    }
    let offset = if kwargs.get::<bool>("utc")?.unwrap_or(false) {
        Offset::UTC
    } else {
        TimeZone::system().to_offset(now)
    };
    Ok(Value::from(now.display_with_offset(offset).to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tera::{Context, Tera};

    fn render(source: &str, context: &Context) -> TeraResult<String> {
        let mut tera = Tera::default();
        register(&mut tera);
        tera.add_raw_template("t.txt", source)?;
        tera.render("t.txt", context)
    }

    fn date(value: impl serde::Serialize, args: &str) -> TeraResult<String> {
        let mut context = Context::new();
        context.insert("v", &value);
        let args = if args.is_empty() {
            String::new()
        } else {
            format!("({args})")
        };
        render(&format!("{{{{ v | date{args} }}}}"), &context)
    }

    #[test]
    fn reads_every_documented_string_form() {
        for (input, args, expected) in [
            ("2026-11-30", "", "2026-11-30"),
            ("2026-11-30", r#"format="%B %-d, %Y""#, "November 30, 2026"),
            ("2026-11-30T14:05:00", r#"format="%H:%M""#, "14:05"),
            (
                "2026-11-30 14:05",
                r#"format="%Y-%m-%d %H:%M""#,
                "2026-11-30 14:05",
            ),
            (
                "2026-11-30T14:05:00+01:00",
                r#"format="%H:%M %z""#,
                "14:05 +0100",
            ),
            (
                "2026-11-30T14:05:00Z",
                r#"format="%H:%M %z""#,
                "14:05 +0000",
            ),
            ("  2026-11-30  ", "", "2026-11-30"),
        ] {
            assert_eq!(date(input, args).unwrap(), expected, "{input} {args}");
        }
        if has_tz_database() {
            assert_eq!(
                date(
                    "2026-11-30T14:05:00+01:00[Europe/Paris]",
                    r#"format="%H:%M %Z""#
                )
                .unwrap(),
                "14:05 CET"
            );
        }
    }

    /// Zone names resolve through the system's time zone database (Windows:
    /// the bundled copy). A build sandbox has none, and then only the
    /// offset-based cases can be checked.
    fn has_tz_database() -> bool {
        let found = TimeZone::get("Asia/Tokyo").is_ok();
        if !found {
            eprintln!("no time zone database; skipping zone-name cases");
        }
        found
    }

    #[test]
    fn timezone_converts_and_takes_offsetless_input_as_utc() {
        if !has_tz_database() {
            return;
        }
        assert_eq!(
            date(
                "2026-11-30T14:05:00Z",
                r#"format="%H:%M %Z", timezone="Asia/Tokyo""#
            )
            .unwrap(),
            "23:05 JST"
        );
        assert_eq!(
            date(
                "2026-11-30T14:05:00",
                r#"format="%H:%M", timezone="America/New_York""#
            )
            .unwrap(),
            "09:05"
        );
    }

    #[test]
    fn reads_unix_timestamps_as_utc() {
        assert_eq!(
            date(1_764_511_500_i64, r#"format="%Y-%m-%d %H:%M""#).unwrap(),
            "2025-11-30 14:05"
        );
        assert_eq!(
            date(1_764_511_500.75_f64, r#"format="%H:%M:%S%.3f""#).unwrap(),
            "14:05:00.750"
        );
    }

    #[test]
    fn refuses_what_it_cannot_read() {
        for (input, args, says) in [
            (
                serde_json::json!("next tuesday"),
                "",
                "cannot read `next tuesday`",
            ),
            (serde_json::json!(true), "", "takes a date string"),
            (
                serde_json::json!("2026-11-30"),
                r#"timezone="Mars/Olympus""#,
                "unknown timezone",
            ),
            (
                serde_json::json!("2026-11-30"),
                r#"format="%Q""#,
                "cannot use format",
            ),
            (
                serde_json::json!("2026-11-30"),
                r#"format="%z""#,
                "cannot use format",
            ),
        ] {
            let error = date(&input, args).unwrap_err().to_string();
            assert!(error.contains(says), "{input} {args}: {error}");
        }
    }

    #[test]
    fn now_has_tera_1_shapes_and_round_trips_through_date() {
        let context = Context::new();
        let local = render("{{ now() }}", &context).unwrap();
        assert!(
            Pieces::parse(&local).unwrap().to_numeric_offset().is_some(),
            "{local}"
        );
        let utc = render("{{ now(utc=true) }}", &context).unwrap();
        assert!(utc.ends_with('Z') || utc.ends_with("+00:00"), "{utc}");
        let seconds: i64 = render("{{ now(timestamp=true) }}", &context)
            .unwrap()
            .parse()
            .unwrap();
        assert!((Timestamp::now().as_second() - seconds).abs() < 5);
        let year = render(r#"{{ now() | date(format="%Y") }}"#, &context).unwrap();
        assert_eq!(year.len(), 4, "{year}");
    }
}
