//! What a batch of change events means for the index.
//!
//! An event says that *something* happened at a path, not what is there now:
//!
//! - A rename is one event per name, and FSEvents (macOS) does not say which
//!   name is the old one. Moving a file out of the repository, to the Trash for
//!   instance, reports only the old name.
//! - A renamed or moved folder is reported alone, on every platform. Nothing is
//!   said about the notes in it.
//! - An editor that saves through a temporary file renames it over the note, so
//!   a perfectly present note can be reported as removed, and events for one
//!   path can arrive in any order.
//!
//! So [`Repo::resolve_changes`] asks storage what is at each reported path and
//! answers with the per-file events that bring the index in line with it.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use super::{Repo, is_markdown_extension, should_ignore_compiled};
use crate::change_event::{ChangeEventType, FileChangeEvent};
use crate::vault::{Vault, VaultPath};

/// Everything a batch said about one path.
struct Reported<'a> {
    /// The last event, for a path storage cannot answer for.
    last: &'a FileChangeEvent,
    /// Created, removed or renamed at some point, not only modified. A folder
    /// is merely "modified" whenever something directly in it changes.
    replaced: bool,
}

/// The per-file events found so far, each path once.
#[derive(Default)]
struct Resolved {
    events: Vec<FileChangeEvent>,
    paths: HashSet<PathBuf>,
}

impl Resolved {
    fn push(&mut self, root: &Path, key: &Path, event: ChangeEventType) {
        if self.paths.insert(key.to_path_buf()) {
            self.events.push(FileChangeEvent {
                path: key.to_string_lossy().into_owned(),
                relative_path: pathdiff::diff_paths(key, root)
                    .map(|path| crate::url_path::path_to_url(&path))
                    .unwrap_or_default(),
                event,
            });
        }
    }
}

impl Repo {
    /// The per-file changes behind a batch of change events, judged by what
    /// storage holds now, for [`crate::backlinks::apply_file_changes`].
    ///
    /// - A path that is gone is `Deleted`, and so is every indexed file below
    ///   it (a folder that was renamed, moved away or removed). Gone means
    ///   storage answered that there is nothing there: a file that is not
    ///   downloaded is there, and any other error leaves the event as it was
    ///   reported.
    /// - A path that is there is never `Deleted`, whatever was reported.
    /// - A file the index does not have is `Created`, unless the scan would
    ///   skip it.
    /// - A folder that appeared is listed, and its files take its place.
    ///
    /// One `stat` per path. The index is walked at most once per batch, and
    /// only when a path that was not an indexed file is gone or a folder
    /// appeared. Blocking.
    pub fn resolve_changes(&self, events: &[FileChangeEvent]) -> Vec<FileChangeEvent> {
        let mut order: Vec<&Path> = Vec::new();
        let mut reported: HashMap<&Path, Reported> = HashMap::new();
        for event in events {
            if event.path.is_empty() || event.event == ChangeEventType::Reloaded {
                continue;
            }
            let path = Path::new(&event.path);
            let entry = reported.entry(path).or_insert_with(|| {
                order.push(path);
                Reported {
                    last: event,
                    replaced: false,
                }
            });
            entry.last = event;
            entry.replaced |= event.event != ChangeEventType::Modified;
        }
        // Names that differ only in case, for `is_old_spelling`.
        let mut spellings: HashMap<String, usize> = HashMap::new();
        for path in &order {
            *spellings
                .entry(path.to_string_lossy().to_lowercase())
                .or_default() += 1;
        }

        let root = self.canonical_root.as_path();
        let mut resolved = Resolved::default();
        let mut gone_folders: HashSet<&Path> = HashSet::new();
        let mut listed_folders: HashSet<&Path> = HashSet::new();
        for key in order {
            let Reported { last, replaced } = &reported[key];
            let Some((vault, path)) = self.locate(key) else {
                // Outside the repository (a template folder): nothing to ask.
                resolved.events.push((*last).clone());
                continue;
            };
            // The watched root itself going away says nothing about the notes:
            // a volume was ejected, or the folder is being replaced.
            if path.is_root() {
                continue;
            }
            let renamed_case = || {
                spellings[&key.to_string_lossy().to_lowercase()] > 1
                    && is_old_spelling(vault, &path)
            };
            match vault.stat(&path) {
                Ok(Some(_)) if renamed_case() => {
                    resolved.push(root, key, ChangeEventType::Deleted);
                    gone_folders.insert(key);
                }
                Ok(Some(entry)) if entry.is_dir() => {
                    if *replaced && !self.scan_skips(vault, &path, true) {
                        listed_folders.insert(key);
                        for file in self.listed_files(vault, &path).files {
                            let file_key = vault.key(&file.path);
                            let event = if self.is_indexed(&file_key) {
                                ChangeEventType::Modified
                            } else {
                                ChangeEventType::Created
                            };
                            resolved.push(root, &file_key, event);
                        }
                    }
                }
                Ok(Some(_)) => {
                    if !self.is_indexed(key) {
                        if !self.scan_skips(vault, &path, false) {
                            resolved.push(root, key, ChangeEventType::Created);
                        }
                    } else if *replaced && !self.is_markdown_key(key) {
                        // Read again: only its size and times are known.
                        resolved.push(root, key, ChangeEventType::Created);
                    } else {
                        resolved.push(root, key, ChangeEventType::Modified);
                    }
                }
                Ok(None) => {
                    // A mount whose target went away (an ejected volume) is
                    // the root's case again; the link itself is still there.
                    if vault
                        .mounts()
                        .iter()
                        .any(|mount| mount.location == path && !mount.target.exists())
                    {
                        continue;
                    }
                    if !self.is_indexed(key) {
                        gone_folders.insert(key);
                    }
                    resolved.push(root, key, ChangeEventType::Deleted);
                }
                Err(e) => {
                    tracing::debug!("Cannot tell what is at {}: {e}", key.display());
                    resolved.push(root, key, last.event.clone());
                }
            }
        }

        if !gone_folders.is_empty() || !listed_folders.is_empty() {
            for key in self.indexed_keys_below(&gone_folders) {
                resolved.push(root, &key, ChangeEventType::Deleted);
            }
            // A folder that took another's name: what the listing did not
            // find is asked for by name, so that a folder which could not be
            // listed (not downloaded, not readable) loses nothing.
            for key in self.indexed_keys_below(&listed_folders) {
                if !resolved.paths.contains(&key)
                    && self
                        .locate(&key)
                        .is_some_and(|(vault, path)| matches!(vault.stat(&path), Ok(None)))
                {
                    resolved.push(root, &key, ChangeEventType::Deleted);
                }
            }
        }
        resolved.events
    }

    fn is_markdown_key(&self, key: &Path) -> bool {
        key.extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| is_markdown_extension(ext, &self.markdown_extensions))
    }

    /// Whether the index has the file behind `key`.
    fn is_indexed(&self, key: &Path) -> bool {
        self.markdown_files.pin().contains_key(key) || self.other_files.pin().contains_key(key)
    }

    /// Every indexed file in one of `folders`, at any depth. Compares whole
    /// path components, so `/a/b` never covers `/a/bc`.
    fn indexed_keys_below(&self, folders: &HashSet<&Path>) -> Vec<PathBuf> {
        if folders.is_empty() {
            return Vec::new();
        }
        let below = |key: &&PathBuf| key.ancestors().skip(1).any(|dir| folders.contains(dir));
        self.markdown_files
            .pin()
            .keys()
            .filter(below)
            .chain(self.other_files.pin().keys().filter(below))
            .cloned()
            .collect()
    }

    /// Whether the scan would not have reached `path`: it, or a folder it is
    /// in, is hidden or ignored.
    fn scan_skips(&self, vault: &dyn Vault, path: &VaultPath, is_dir: bool) -> bool {
        path.ancestors()
            .filter(|ancestor| !ancestor.is_root())
            .any(|ancestor| {
                should_ignore_compiled(
                    &vault.key(&ancestor),
                    is_dir || ancestor != *path,
                    &self.ignore_dirs,
                    &self.compiled_ignore_globs,
                    &self.exempt_hidden_dirs,
                )
            })
    }
}

/// Whether `path` opens only because the disk ignores case: its folder lists
/// the entry under another spelling. A listing, so asked only when a batch
/// reports two spellings of one name, as a rename that changes case does.
fn is_old_spelling(vault: &dyn Vault, path: &VaultPath) -> bool {
    let folder = path.parent().unwrap_or_default();
    vault
        .list_dir(&folder)
        .is_ok_and(|entries| !entries.iter().any(|entry| entry.path == *path))
}

#[cfg(test)]
mod tests {
    use std::io;
    use std::sync::Arc;

    use super::*;
    use crate::backlinks::{BacklinkIndexConfig, apply_file_changes, populate_inbound_index};
    use crate::link_index::InboundIndex;
    use crate::outside_link::OutsideLinkContext;
    use crate::vault::{Availability, Entry, LocalVault, MemVault, VaultError};
    use tempfile::TempDir;

    use ChangeEventType::{Created, Deleted, Modified};

    fn repo_over(vault: Arc<dyn Vault>) -> Repo {
        let repo = Repo::init_with_vault(
            vault,
            "static",
            &["md".to_string(), "markdown".to_string()],
            &["node_modules".to_string()],
            &["*.log".to_string()],
            "index.md",
            &[],
            &[],
        )
        .with_change_tracking();
        repo.scan_all().unwrap();
        repo.scan_static_folder().unwrap();
        repo.build_relationship_index();
        repo.build_wikilink_index();
        repo
    }

    fn link_config(repo: &Repo) -> BacklinkIndexConfig {
        BacklinkIndexConfig::for_repo(repo, OutsideLinkContext::for_repo(repo))
    }

    fn write(root: &Path, relative: &str, contents: &str) {
        let path = root.join(relative);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, contents).unwrap();
    }

    /// A scanned repository on disk, holding `files`.
    fn on_disk(files: &[&str]) -> (TempDir, PathBuf, Repo) {
        let dir = TempDir::new().unwrap();
        let root = dir.path().canonicalize().unwrap();
        for file in files {
            write(&root, file, "# Note\n");
        }
        let repo = repo_over(Arc::new(LocalVault::new(&root)));
        (dir, root, repo)
    }

    fn event(root: &Path, relative: &str, event: ChangeEventType) -> FileChangeEvent {
        FileChangeEvent {
            path: root.join(relative).to_string_lossy().into_owned(),
            relative_path: relative.to_string(),
            event,
        }
    }

    /// What `reported` resolves to, as sorted (relative path, kind) pairs.
    fn resolve(
        repo: &Repo,
        root: &Path,
        reported: &[(&str, ChangeEventType)],
    ) -> Vec<(String, ChangeEventType)> {
        let events: Vec<_> = reported
            .iter()
            .map(|(path, kind)| event(root, path, kind.clone()))
            .collect();
        let mut resolved: Vec<_> = repo
            .resolve_changes(&events)
            .into_iter()
            .map(|event| (event.relative_path, event.event))
            .collect();
        resolved.sort_by(|a, b| a.0.cmp(&b.0));
        resolved
    }

    fn expect(changes: &[(&str, ChangeEventType)]) -> Vec<(String, ChangeEventType)> {
        changes
            .iter()
            .map(|(path, kind)| ((*path).to_string(), kind.clone()))
            .collect()
    }

    fn indexed_urls(repo: &Repo) -> Vec<String> {
        let mut urls: Vec<String> = repo
            .markdown_files
            .pin()
            .values()
            .map(|info| info.url_path.clone())
            .chain(
                repo.other_files
                    .pin()
                    .values()
                    .map(|info| info.url_path.clone()),
            )
            .collect();
        urls.sort();
        urls
    }

    #[test]
    fn an_ordinary_save_stays_one_modified_event() {
        let (_dir, root, repo) = on_disk(&["a.md", "b.md"]);
        assert_eq!(
            resolve(&repo, &root, &[("a.md", Modified), ("a.md", Modified)]),
            expect(&[("a.md", Modified)])
        );
    }

    #[test]
    fn a_rename_reported_as_two_modifications_removes_the_old_name() {
        let (_dir, root, repo) = on_disk(&["a.md", "b.md"]);
        std::fs::rename(root.join("b.md"), root.join("c.md")).unwrap();
        assert_eq!(
            resolve(&repo, &root, &[("b.md", Modified), ("c.md", Modified)]),
            expect(&[("b.md", Deleted), ("c.md", Created)])
        );
    }

    /// An editor or mbr itself saves by renaming a temporary file over the
    /// note, which can be reported as a removal, in any order.
    #[test]
    fn a_note_that_is_there_is_never_removed() {
        let (_dir, root, repo) = on_disk(&["a.md"]);
        for reported in [
            vec![("a.md", Deleted)],
            vec![("a.md", Deleted), ("a.md", Created)],
            vec![("a.md", Created), ("a.md", Deleted)],
            vec![("a.md", Modified), ("a.md", Deleted), ("a.md", Modified)],
        ] {
            assert_eq!(
                resolve(&repo, &root, &reported),
                expect(&[("a.md", Modified)]),
                "{reported:?}"
            );
        }
    }

    #[test]
    fn a_renamed_folder_is_followed_by_path_components() {
        let (_dir, root, repo) = on_disk(&[
            "a/b/one.md",
            "a/b/deep/two.md",
            "a/b/photo.png",
            "a/bc/three.md",
            "a/b.md",
        ]);
        std::fs::rename(root.join("a/b"), root.join("a/z")).unwrap();
        assert_eq!(
            resolve(&repo, &root, &[("a/b", Deleted), ("a/z", Created)]),
            expect(&[
                ("a/b", Deleted),
                ("a/b/deep/two.md", Deleted),
                ("a/b/one.md", Deleted),
                ("a/b/photo.png", Deleted),
                ("a/z/deep/two.md", Created),
                ("a/z/one.md", Created),
                ("a/z/photo.png", Created),
            ])
        );
    }

    /// `b` moved away and another folder renamed to `b`, in one batch.
    #[test]
    fn a_folder_that_takes_anothers_name_replaces_its_files() {
        let (_dir, root, repo) = on_disk(&["b/old.md", "b/both.md", "c/new.md", "c/both.md"]);
        std::fs::remove_dir_all(root.join("b")).unwrap();
        std::fs::rename(root.join("c"), root.join("b")).unwrap();
        assert_eq!(
            resolve(&repo, &root, &[("b", Created), ("c", Deleted)]),
            expect(&[
                ("b/both.md", Modified),
                ("b/new.md", Created),
                ("b/old.md", Deleted),
                ("c", Deleted),
                ("c/both.md", Deleted),
                ("c/new.md", Deleted),
            ])
        );
    }

    /// Every save touches the folder it is in; that must not list it.
    #[test]
    fn a_modified_folder_changes_nothing() {
        let (_dir, root, repo) = on_disk(&["docs/a.md"]);
        write(&root, "docs/unreported.md", "# New\n");
        assert_eq!(resolve(&repo, &root, &[("docs", Modified)]), expect(&[]));
    }

    #[test]
    fn a_new_folder_is_listed_by_the_rules_of_the_scan() {
        let (_dir, root, repo) = on_disk(&["a.md"]);
        for file in [
            "new/note.md",
            "new/node_modules/skip.md",
            "new/.hidden/skip.md",
            "new/debug.log",
        ] {
            write(&root, file, "x");
        }
        write(&root, "node_modules/pkg/readme.md", "x");
        assert_eq!(
            resolve(
                &repo,
                &root,
                &[
                    ("new", Created),
                    ("node_modules/pkg", Created),
                    ("node_modules/pkg/readme.md", Created),
                ]
            ),
            expect(&[("new/note.md", Created)])
        );
    }

    /// The disk under the repository going away (an ejected volume) is not
    /// ten thousand deleted notes.
    #[test]
    fn the_root_going_away_removes_nothing() {
        let (_dir, root, repo) = on_disk(&["a.md"]);
        std::fs::remove_dir_all(&root).unwrap();
        assert_eq!(resolve(&repo, &root, &[("", Deleted)]), expect(&[]));
    }

    #[test]
    fn a_path_outside_the_repository_is_passed_through() {
        let (_dir, _root, repo) = on_disk(&["a.md"]);
        let template = event(Path::new("/elsewhere"), "index.html", Modified);
        assert_eq!(
            repo.resolve_changes(std::slice::from_ref(&template)),
            vec![template]
        );
    }

    #[test]
    fn a_configuration_reload_is_not_a_change() {
        let (_dir, root, repo) = on_disk(&["a.md"]);
        assert_eq!(
            resolve(&repo, &root, &[("a.md", ChangeEventType::Reloaded)]),
            expect(&[])
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_mount_follows_its_link_and_survives_its_target_going_away() {
        let dir = TempDir::new().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let (root, target) = (base.join("notes"), base.join("shared"));
        write(&target, "one.md", "# One\n");
        write(&root, "a.md", "# A\n");
        std::os::unix::fs::symlink(&target, root.join("link")).unwrap();
        let repo = repo_over(Arc::new(LocalVault::with_mounts(
            &root,
            crate::vault::MountPolicy::default(),
        )));
        assert_eq!(indexed_urls(&repo), ["/a/", "/link/one/"]);

        // A rename inside the target, reported at the link.
        std::fs::rename(target.join("one.md"), target.join("two.md")).unwrap();
        assert_eq!(
            resolve(
                &repo,
                &root,
                &[("link/one.md", Modified), ("link/two.md", Modified)]
            ),
            expect(&[("link/one.md", Deleted), ("link/two.md", Created)])
        );

        // The volume behind the link is ejected.
        std::fs::remove_dir_all(&target).unwrap();
        assert_eq!(resolve(&repo, &root, &[("link", Deleted)]), expect(&[]));
    }

    #[test]
    fn a_file_or_folder_that_is_not_downloaded_is_not_removed() {
        let vault = Arc::new(
            MemVault::new()
                .with_file("a.md", "# A\n")
                .with_file("trips/rome.md", "# Rome\n"),
        );
        let root = vault.root().to_path_buf();
        let repo = repo_over(Arc::clone(&vault) as Arc<dyn Vault>);
        vault.set_availability("a.md", Availability::NotDownloaded);
        vault.set_dir_availability("trips", Availability::NotDownloaded);
        for kind in [Modified, Created, Deleted] {
            let resolved = resolve(&repo, &root, &[("a.md", kind.clone()), ("trips", kind)]);
            assert_eq!(resolved, expect(&[("a.md", Modified)]));
        }
    }

    /// A vault whose `stat` fails for everything under one folder.
    #[derive(Debug)]
    struct UnreadableVault {
        inner: MemVault,
        denied: &'static str,
        error: fn(&VaultPath) -> VaultError,
    }

    impl Vault for UnreadableVault {
        fn root(&self) -> &Path {
            self.inner.root()
        }
        fn stat(&self, path: &VaultPath) -> Result<Option<Entry>, VaultError> {
            if path.as_str().starts_with(self.denied) {
                return Err((self.error)(path));
            }
            self.inner.stat(path)
        }
        fn list_dir(&self, dir: &VaultPath) -> Result<Vec<Entry>, VaultError> {
            self.inner.list_dir(dir)
        }
        fn canonicalize(&self, path: &VaultPath) -> Result<VaultPath, VaultError> {
            self.inner.canonicalize(path)
        }
        fn read(&self, path: &VaultPath) -> Result<Vec<u8>, VaultError> {
            self.inner.read(path)
        }
        fn read_prefix(&self, path: &VaultPath, max_len: usize) -> Result<Vec<u8>, VaultError> {
            self.inner.read_prefix(path, max_len)
        }
        fn write_atomic(&self, path: &VaultPath, bytes: &[u8]) -> Result<(), VaultError> {
            self.inner.write_atomic(path, bytes)
        }
        fn create_dir_all(&self, path: &VaultPath) -> Result<(), VaultError> {
            self.inner.create_dir_all(path)
        }
        fn remove_file(&self, path: &VaultPath) -> Result<(), VaultError> {
            self.inner.remove_file(path)
        }
        fn rename(&self, from: &VaultPath, to: &VaultPath) -> Result<(), VaultError> {
            self.inner.rename(from, to)
        }
    }

    /// Only "there is nothing there" removes a note.
    #[test]
    fn a_stat_that_fails_is_no_proof_of_removal() {
        let errors: [fn(&VaultPath) -> VaultError; 3] = [
            |path| VaultError::NotDownloaded {
                path: path.to_string(),
            },
            |path| VaultError::PermissionDenied {
                path: path.to_string(),
            },
            |path| VaultError::Io {
                path: path.to_string(),
                source: io::Error::other("disk"),
            },
        ];
        for error in errors {
            let vault = UnreadableVault {
                inner: MemVault::new()
                    .with_file("a.md", "# A\n")
                    .with_file("trips/rome.md", "# Rome\n"),
                denied: "trips",
                error,
            };
            let root = vault.root().to_path_buf();
            let repo = repo_over(Arc::new(vault));
            assert_eq!(
                resolve(
                    &repo,
                    &root,
                    &[("trips/rome.md", Modified), ("trips", Modified)]
                ),
                expect(&[("trips", Modified), ("trips/rome.md", Modified)])
            );
            assert_eq!(indexed_urls(&repo), ["/a/", "/trips/rome/"]);
        }
    }

    /// Resolved changes bring the index and the change-tracking stamps to
    /// what a fresh scan of the disk gives.
    #[test]
    fn applying_renames_leaves_the_index_as_a_scan_would() {
        let (_dir, root, repo) = on_disk(&["a.md", "trip/rome.md", "trip/2024/oslo.md", "one.png"]);
        write(&root, "links.md", "[rome](trip/rome.md) [a](a.md)\n");
        repo.full_rescan();
        repo.build_wikilink_index();
        let inbound = InboundIndex::new();
        let cfg = link_config(&repo);
        populate_inbound_index(&repo, &inbound, &cfg);

        std::fs::rename(root.join("trip"), root.join("voyage")).unwrap();
        std::fs::rename(root.join("one.png"), root.join("two.png")).unwrap();
        std::fs::remove_file(root.join("a.md")).unwrap();
        let reported = [
            event(&root, "trip", Modified),
            event(&root, "voyage", Created),
            event(&root, "one.png", Modified),
            event(&root, "two.png", Modified),
            event(&root, "a.md", Deleted),
        ];
        let changes = repo.resolve_changes(&reported);
        apply_file_changes(&repo, &inbound, &cfg, &changes, |_, _| {});

        let expected = ["/links/", "/two.png", "/voyage/2024/oslo/", "/voyage/rome/"];
        assert_eq!(indexed_urls(&repo), expected);
        let fresh = repo_over(Arc::new(LocalVault::new(&root)));
        assert_eq!(indexed_urls(&fresh), expected);
        let diff = repo.diff_vault();
        assert!(diff.is_empty(), "{diff:?}");
    }

    /// Renaming the extension keeps the page, so it keeps its links.
    #[test]
    fn a_rename_that_keeps_the_url_keeps_the_links() {
        for (from, to) in [("b.markdown", "b.md"), ("b.md", "b/index.md")] {
            let (_dir, root, repo) = on_disk(&["a.md"]);
            write(&root, from, "[a](/a/)\n");
            repo.full_rescan();
            repo.build_wikilink_index();
            let inbound = InboundIndex::new();
            let cfg = link_config(&repo);
            populate_inbound_index(&repo, &inbound, &cfg);
            assert_eq!(inbound.source_count("/a/"), 1);

            std::fs::create_dir_all(root.join(to).parent().unwrap()).unwrap();
            std::fs::rename(root.join(from), root.join(to)).unwrap();
            for reported in [[to, from], [from, to]] {
                let events = reported.map(|path| event(&root, path, Modified));
                let changes = repo.resolve_changes(&events);
                apply_file_changes(&repo, &inbound, &cfg, &changes, |_, _| {});
                assert_eq!(indexed_urls(&repo), ["/a/", "/b/"], "{from} to {to}");
                assert_eq!(inbound.source_count("/a/"), 1, "{from} to {to}");
            }
        }
    }

    /// A rescan re-reads the pages that are there; the links of the pages
    /// that are not have to go as well.
    #[test]
    fn a_rebuilt_backlink_index_forgets_pages_that_are_gone() {
        let (_dir, root, repo) = on_disk(&["a.md"]);
        write(&root, "b.md", "[a](a.md)\n");
        repo.full_rescan();
        let inbound = InboundIndex::new();
        let cfg = link_config(&repo);
        populate_inbound_index(&repo, &inbound, &cfg);
        assert_eq!(inbound.source_count("/a/"), 1);

        std::fs::rename(root.join("b.md"), root.join("c.md")).unwrap();
        repo.full_rescan();
        populate_inbound_index(&repo, &inbound, &cfg);
        let sources: Vec<String> = inbound
            .get("/a/")
            .into_iter()
            .map(|link| link.from)
            .collect();
        assert_eq!(sources, ["/c/"]);
    }
}
