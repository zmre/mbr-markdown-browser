//! The repository's most recently modified notes, from the index alone (no
//! I/O): what the iOS app downloads ahead of time and logs on every refresh.
//!
//! A file provider (iCloud Drive on iOS) keeps a note edited on another device
//! *dataless* — listed with its size and time, its bytes still in the cloud —
//! so content search skips it. Downloading the newest few notes ahead of
//! time covers the common case: edit on the desktop, pick up on the phone.

use std::path::PathBuf;

use super::Repo;

/// One markdown note by modification time. See [`Repo::recent_notes`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecentNote {
    /// The index key (absolute for a local vault).
    pub key: PathBuf,
    /// Relative to the repository root, as `site.json`'s `raw_path`.
    pub raw_path: PathBuf,
    /// Nanoseconds since the Unix epoch (0 when unknown).
    pub modified_ns: u64,
    /// The bytes were not on the device as of the last scan or refresh.
    /// Always `false` without change tracking (the desktop).
    pub not_downloaded: bool,
}

/// The `n` newest of `notes`, newest first; equal times by key, so the order
/// never depends on the index's iteration order. Pure.
pub fn newest_notes(mut notes: Vec<RecentNote>, n: usize) -> Vec<RecentNote> {
    let order = |a: &RecentNote, b: &RecentNote| {
        b.modified_ns
            .cmp(&a.modified_ns)
            .then_with(|| a.key.cmp(&b.key))
    };
    if n < notes.len() {
        notes.select_nth_unstable_by(n, order);
        notes.truncate(n);
    }
    notes.sort_unstable_by(order);
    notes
}

/// The notes to download ahead of time: of the `n` newest notes **of all**
/// (downloaded or not), those not downloaded. Never "the `n` newest among the
/// not-downloaded ones", which would walk back through the whole vault, `n`
/// notes per refresh, as each batch arrived. Pure.
pub fn prefetch_candidates(notes: Vec<RecentNote>, n: usize) -> Vec<RecentNote> {
    newest_notes(notes, n)
        .into_iter()
        .filter(|note| note.not_downloaded)
        .collect()
}

impl Repo {
    /// Every indexed markdown note with its modification time and whether it
    /// is downloaded, from the index and its change-tracking stamps (no I/O).
    ///
    /// The time is the stamp's (nanoseconds, the listing's own) when change
    /// tracking recorded one, else the index's seconds.
    pub fn recent_note_candidates(&self) -> Vec<RecentNote> {
        let stamps = self.stamps.as_ref().map(|stamps| stamps.pin());
        self.markdown_files
            .pin()
            .iter()
            .map(|(key, info)| {
                let stamp = stamps.as_ref().and_then(|stamps| stamps.get(key).copied());
                RecentNote {
                    key: key.clone(),
                    raw_path: info.raw_path.clone(),
                    modified_ns: stamp.map_or_else(
                        || info.modified.saturating_mul(1_000_000_000),
                        |stamp| stamp.modified_ns,
                    ),
                    not_downloaded: stamp.is_some_and(|stamp| stamp.not_downloaded),
                }
            })
            .collect()
    }

    /// The `n` most recently modified markdown notes, newest first
    /// ([`newest_notes`] over [`Self::recent_note_candidates`]).
    pub fn recent_notes(&self, n: usize) -> Vec<RecentNote> {
        newest_notes(self.recent_note_candidates(), n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vault::{Availability, MemVault, Vault};
    use proptest::prelude::*;
    use std::path::Path;
    use std::sync::Arc;
    use std::time::{Duration, SystemTime};

    fn note(name: &str, modified_ns: u64, not_downloaded: bool) -> RecentNote {
        RecentNote {
            key: PathBuf::from(format!("/r/{name}")),
            raw_path: PathBuf::from(name),
            modified_ns,
            not_downloaded,
        }
    }

    fn names(notes: &[RecentNote]) -> Vec<String> {
        notes
            .iter()
            .map(|n| crate::url_path::path_to_url(&n.raw_path))
            .collect()
    }

    #[test]
    fn newest_first_with_ties_by_key() {
        let notes = vec![
            note("b.md", 5, false),
            note("old.md", 1, false),
            note("a.md", 5, false),
            note("new.md", 9, false),
        ];
        assert_eq!(
            names(&newest_notes(notes.clone(), 3)),
            ["new.md", "a.md", "b.md"]
        );
        assert_eq!(names(&newest_notes(notes.clone(), 10)).len(), 4);
        assert!(newest_notes(notes, 0).is_empty());
    }

    #[test]
    fn prefetch_takes_the_newest_of_all_then_the_not_downloaded() {
        let notes = vec![
            note("new-local.md", 10, false),
            note("new-cloud.md", 9, true),
            note("mid-local.md", 8, false),
            // Not among the 3 newest: never requested, however many
            // refreshes go by.
            note("old-cloud.md", 2, true),
            note("older-cloud.md", 1, true),
        ];
        assert_eq!(
            names(&prefetch_candidates(notes.clone(), 3)),
            ["new-cloud.md"]
        );
        assert!(prefetch_candidates(notes, 0).is_empty());
    }

    proptest! {
        /// `newest_notes` agrees with a full sort, whatever `n`.
        #[test]
        fn newest_notes_matches_a_full_sort(
            times in proptest::collection::vec((0u64..20, any::<bool>()), 0..40),
            n in 0usize..50,
        ) {
            let notes: Vec<RecentNote> = times
                .iter()
                .enumerate()
                .map(|(i, (t, nd))| note(&format!("{i:03}.md"), *t, *nd))
                .collect();
            let mut sorted = notes.clone();
            sorted.sort_by(|a, b| b.modified_ns.cmp(&a.modified_ns).then_with(|| a.key.cmp(&b.key)));
            sorted.truncate(n);
            prop_assert_eq!(newest_notes(notes.clone(), n), sorted.clone());
            let expected: Vec<RecentNote> = sorted.into_iter().filter(|n| n.not_downloaded).collect();
            prop_assert_eq!(prefetch_candidates(notes, n), expected);
        }
    }

    #[test]
    fn repo_reports_times_and_availability_from_its_stamps() {
        let vault = Arc::new(
            MemVault::new()
                .with_file("a.md", "# A\n")
                .with_file("docs/b.md", "# B\n")
                .with_file("c.md", "# C\n")
                .with_file("static/img.png", "png"),
        );
        let at = |secs| SystemTime::UNIX_EPOCH + Duration::from_secs(secs);
        vault.set_modified("a.md", at(100));
        vault.set_modified("docs/b.md", at(300));
        vault.set_modified("c.md", at(200));
        vault.set_availability("docs/b.md", Availability::NotDownloaded);
        let repo = Repo::init_with_vault(
            Arc::clone(&vault) as Arc<dyn Vault>,
            "static",
            &["md".to_string()],
            &[],
            &[],
            "index.md",
            &[],
            &[],
        )
        .with_change_tracking();
        repo.scan_all().unwrap();

        let recent = repo.recent_notes(2);
        assert_eq!(names(&recent), ["docs/b.md", "c.md"]);
        assert_eq!(recent[0].modified_ns, 300_000_000_000);
        assert!(recent[0].not_downloaded);
        assert!(!recent[1].not_downloaded);
        assert!(recent[0].key.starts_with(vault.root()));
        assert_eq!(
            names(&prefetch_candidates(repo.recent_note_candidates(), 2)),
            ["docs/b.md"]
        );
        assert!(Path::new(&recent[1].raw_path).is_relative());
    }
}
