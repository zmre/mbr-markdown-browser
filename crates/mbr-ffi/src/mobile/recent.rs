//! The vault's most recently modified notes: downloaded ahead of time, and
//! logged.
//!
//! A note edited on another device reaches the phone *dataless* (listed, its
//! bytes in the cloud), so content search skips it until something opens it.
//! After the initial indexing and after every refresh, the newest
//! `[mobile] prefetch_recent_notes` notes **of all** are looked at and those
//! still in the cloud are requested — again on each refresh until they
//! arrive, which the next refresh's diff reports as changed (and reads their
//! frontmatter). The count is reported on `OpenReport`/`RefreshSummary` as
//! `recent_downloads_requested`, which keeps the app refreshing on its
//! backoff while it is non-zero.
//!
//! The log line (`Recent notes:`) lists the same notes with their times and
//! whether they are downloaded, so the phone's view of the vault can be
//! compared with the desktop's: an edit missing from it never reached the
//! device's replica at all.

use std::fmt::Write as _;

use mbr_core::repo::{RecentNote, Repo, newest_notes};

/// How many notes the log lists when prefetching is off (`0`).
pub(super) const LOGGED_WHEN_OFF: usize = 10;

/// Logs the newest notes and requests the not-downloaded ones among the
/// newest `prefetch`, in one [`mbr_core::vault::Vault::request_download`]
/// call. Returns how many were requested. Reads the index only (no I/O); the
/// request itself returns at once (the app downloads on its own queue).
pub(super) fn prefetch_recent_notes(repo: &Repo, prefetch: u32) -> u32 {
    let prefetch = usize::try_from(prefetch).unwrap_or(usize::MAX);
    let logged = if prefetch == 0 {
        LOGGED_WHEN_OFF
    } else {
        prefetch
    };
    let newest = newest_notes(repo.recent_note_candidates(), logged);
    tracing::info!("{}", describe(&newest, prefetch));
    let vault = repo.vault();
    let wanted: Vec<_> = newest
        .iter()
        .take(prefetch)
        .filter(|note| note.not_downloaded)
        .filter_map(|note| vault.vault_path(&note.key).ok())
        .collect();
    if !wanted.is_empty() {
        vault.request_download(&wanted);
    }
    u32::try_from(wanted.len()).unwrap_or(u32::MAX)
}

/// The `Recent notes:` log text: one line per note, newest first.
fn describe(newest: &[RecentNote], prefetch: usize) -> String {
    let tz = jiff::tz::TimeZone::system();
    let mut text = format!(
        "Recent notes: newest {} (prefetch {}):",
        newest.len(),
        if prefetch == 0 {
            "off".to_owned()
        } else {
            prefetch.to_string()
        }
    );
    for note in newest {
        let _ = write!(
            text,
            "\n  {}  {}  {}",
            format_time(note.modified_ns, &tz),
            if note.not_downloaded {
                "not downloaded"
            } else {
                "downloaded    "
            },
            mbr_core::url_path::path_to_url(&note.raw_path),
        );
    }
    text
}

/// `2026-12-02 13:20:44 EST`, in `tz`; the raw nanoseconds if out of range.
fn format_time(modified_ns: u64, tz: &jiff::tz::TimeZone) -> String {
    i64::try_from(modified_ns / 1_000_000_000)
        .ok()
        .and_then(|secs| jiff::Timestamp::from_second(secs).ok())
        .map_or_else(
            || format!("{modified_ns}ns"),
            |ts| {
                ts.to_zoned_datetime(tz.clone())
                    .strftime("%Y-%m-%d %H:%M:%S %Z")
                    .to_string()
            },
        )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn note(raw: &str, secs: u64, not_downloaded: bool) -> RecentNote {
        RecentNote {
            key: PathBuf::from(format!("/r/{raw}")),
            raw_path: PathBuf::from(raw),
            modified_ns: secs * 1_000_000_000,
            not_downloaded,
        }
    }

    #[test]
    fn describe_lists_time_availability_and_path() {
        let text = describe(
            &[note("a/b.md", 1_764_700_000, true), note("c.md", 0, false)],
            10,
        );
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines[0], "Recent notes: newest 2 (prefetch 10):");
        assert!(lines[1].contains("not downloaded") && lines[1].ends_with("a/b.md"));
        assert!(
            lines[1].trim_start().starts_with("2025-12-0"),
            "{}",
            lines[1]
        );
        assert!(lines[2].contains("downloaded") && !lines[2].contains("not"));
        assert!(describe(&[], 0).starts_with("Recent notes: newest 0 (prefetch off):"));
    }

    #[test]
    fn format_time_survives_any_value() {
        let tz = jiff::tz::TimeZone::UTC;
        assert_eq!(format_time(0, &tz), "1970-01-01 00:00:00 UTC");
        assert!(!format_time(u64::MAX, &tz).is_empty());
    }
}
