//! Which folders the reader allowed, and the tool's path: the
//! `[ledgeline_reporter]` table of their global configuration file.
//!
//! ```toml
//! [ledgeline_reporter]
//! path = "~/bin/ledgeline-reporter"        # or "off"
//! approved_folders = ["/Users/me/finance-notes"]
//! ```
//!
//! Only that file: a repository's own table is ignored (`mbr_core::config`
//! warns once). An approval covers exactly the folder it names, never one
//! above, below or beside it. Where the file cannot be written (turned off, or
//! managed by Nix) an approval lasts until mbr quits.

use std::collections::HashSet;
use std::io;
use std::path::{Path, PathBuf};

use mbr_core::outside_link::display_path;
use parking_lot::Mutex;

use super::LEDGELINE_REPORTER_TABLE;
use super::find::Setting;

const PATH_KEY: &str = "path";
const APPROVED_KEY: &str = "approved_folders";

/// Why the table could not be read or changed. Nothing is written then.
#[derive(Debug, thiserror::Error)]
pub enum SettingsError {
    #[error("{path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("{path} is not valid TOML: {message}")]
    Parse { path: PathBuf, message: String },
    #[error("{path}: `{LEDGELINE_REPORTER_TABLE}` does not have the expected shape")]
    Shape { path: PathBuf },
    #[error("{path} is read-only")]
    ReadOnly { path: PathBuf },
}

/// The table of `text`, a whole configuration file.
fn read_table(text: &str) -> Result<(Setting, Vec<String>), String> {
    let doc: toml_edit::DocumentMut = text
        .parse()
        .map_err(|e: toml_edit::TomlError| e.message().to_string())?;
    let table = doc
        .get(LEDGELINE_REPORTER_TABLE)
        .and_then(toml_edit::Item::as_table_like);
    let setting = match table.and_then(|table| table.get(PATH_KEY)) {
        None => Setting::Unset,
        Some(item) => match item.as_str() {
            Some(text) => Setting::parse(text, mbr_core::config::home_dir().as_deref()),
            None => Setting::Invalid(format!("`{PATH_KEY}` is not a string")),
        },
    };
    let approved = table
        .and_then(|table| table.get(APPROVED_KEY))
        .and_then(toml_edit::Item::as_array)
        .map(|folders| {
            folders
                .iter()
                .filter_map(|folder| folder.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default();
    Ok((setting, approved))
}

/// `text` with `folder` added to the approved folders and everything else as
/// it was. `Err(None)` when a key it needs holds something else.
fn with_approved(text: &str, folder: &str) -> Result<String, Option<String>> {
    let mut doc: toml_edit::DocumentMut = text
        .parse()
        .map_err(|e: toml_edit::TomlError| Some(e.message().to_string()))?;
    let folders = doc
        .entry(LEDGELINE_REPORTER_TABLE)
        .or_insert_with(toml_edit::table)
        .as_table_like_mut()
        .ok_or(None)?
        .entry(APPROVED_KEY)
        .or_insert_with(|| toml_edit::value(toml_edit::Array::new()))
        .as_array_mut()
        .ok_or(None)?;
    if !folders.iter().any(|known| known.as_str() == Some(folder)) {
        folders.push(folder);
    }
    Ok(doc.to_string())
}

/// The approvals of this process: the ones in the file, and the ones that
/// could not be saved there.
#[derive(Debug)]
pub struct Approvals {
    /// The global configuration file; `None` when it is turned off.
    file: Option<PathBuf>,
    /// Canonical folders approved until mbr quits.
    session: Mutex<HashSet<PathBuf>>,
}

impl Approvals {
    pub fn new(file: Option<PathBuf>) -> Self {
        Self {
            file,
            session: Mutex::default(),
        }
    }

    /// Reads the file (absent or turned off = empty).
    fn table(&self) -> Result<(Setting, Vec<String>), SettingsError> {
        let Some(path) = &self.file else {
            return Ok((Setting::Unset, Vec::new()));
        };
        let text = read_or_empty(path)?;
        read_table(&text).map_err(|message| SettingsError::Parse {
            path: path.clone(),
            message,
        })
    }

    /// The tool's path as the file sets it.
    pub fn setting(&self) -> Setting {
        self.table()
            .map_or_else(|e| Setting::Invalid(e.to_string()), |(setting, _)| setting)
    }

    /// Whether the reader allowed updates in `folder` (canonical). Read from
    /// the file each time, so a folder removed there is asked about again.
    pub fn contains(&self, folder: &Path) -> bool {
        self.session.lock().contains(folder)
            || saved_form(folder).is_some_and(|folder| {
                self.table()
                    .is_ok_and(|(_, approved)| approved.contains(&folder))
            })
    }

    /// Whether [`Self::add`] could save `folder`, for the dialog to say how
    /// long an answer lasts. Tries it: file permissions alone do not tell.
    pub fn can_save(&self, folder: &Path) -> bool {
        let Some(path) = self.file.as_deref() else {
            return false;
        };
        let Some(folder) = saved_form(folder) else {
            return false;
        };
        edited(path, &folder).is_ok() && folder_is_writable(path)
    }

    /// Records **Allow** for `folder` (canonical): in the file, or for this
    /// process when that is not possible.
    pub fn add(&self, folder: &Path) {
        let saved = match (self.file.as_deref(), saved_form(folder)) {
            (Some(path), Some(folder)) => save(path, &folder),
            _ => {
                self.session.lock().insert(folder.to_path_buf());
                return;
            }
        };
        if let Err(e) = saved {
            tracing::warn!("Report updates stay allowed only until mbr quits: {e}");
            self.session.lock().insert(folder.to_path_buf());
        }
    }
}

/// How a folder is written in the file. `None` when it is not valid Unicode:
/// a lossy spelling could name another folder.
fn saved_form(folder: &Path) -> Option<String> {
    folder.to_str()?;
    Some(display_path(folder))
}

fn read_or_empty(path: &Path) -> Result<String, SettingsError> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(text),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(String::new()),
        Err(source) => Err(SettingsError::Io {
            path: path.to_path_buf(),
            source,
        }),
    }
}

/// The file `path` stands for and its new text. A link is followed, so a
/// configuration kept elsewhere is changed there and never replaced by a
/// plain file, and a file marked read-only is left alone.
fn edited(path: &Path, folder: &str) -> Result<(PathBuf, String), SettingsError> {
    let path = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    if std::fs::metadata(&path).is_ok_and(|meta| meta.permissions().readonly()) {
        return Err(SettingsError::ReadOnly { path });
    }
    let text = with_approved(&read_or_empty(&path)?, folder).map_err(|message| match message {
        Some(message) => SettingsError::Parse {
            path: path.clone(),
            message,
        },
        None => SettingsError::Shape { path: path.clone() },
    })?;
    Ok((path, text))
}

fn save(path: &Path, folder: &str) -> Result<(), SettingsError> {
    let (path, text) = edited(path, folder)?;
    path.parent()
        .map_or(Ok(()), std::fs::create_dir_all)
        .and_then(|()| mbr_core::vault::atomic_write(&path, text.as_bytes()))
        .map_err(|source| SettingsError::Io { path, source })
}

/// Whether a file can be created where `path` is (or, before it exists, in
/// the nearest folder above it that does). Creates one and removes it.
fn folder_is_writable(path: &Path) -> bool {
    let path = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    path.ancestors()
        .skip(1)
        .find(|folder| folder.is_dir())
        .and_then(|folder| mbr_core::vault::create_unique_temp_file(folder, "config.toml").ok())
        .is_some_and(|(probe, _)| std::fs::remove_file(probe).is_ok())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn world() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        (dir, root)
    }

    #[test]
    fn an_approval_is_saved_and_everything_else_kept() {
        let (_dir, root) = world();
        let file = root.join("config.toml");
        let before = "# mine\ntheme = \"amber\" # warm\n\n[ledgeline_reporter]\n# where it is\npath = \"off\" # for now\n\n[updates]\ncheck_on_startup = true\n";
        std::fs::write(&file, before).unwrap();
        let approvals = Approvals::new(Some(file.clone()));
        assert!(!approvals.contains(&root.join("books")));
        assert!(approvals.can_save(&root.join("books")));
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            before,
            "only asked"
        );

        approvals.add(&root.join("books"));
        approvals.add(&root.join("books"));
        let after = std::fs::read_to_string(&file).unwrap();
        for kept in before.lines() {
            assert!(after.contains(kept), "lost {kept:?}");
        }
        let (_, approved) = read_table(&after).unwrap();
        assert_eq!(approved.len(), 1, "{after}");
        assert_eq!(approvals.setting(), Setting::Off);
        // Another launch reads it back; this one kept nothing in memory.
        assert!(approvals.session.lock().is_empty());
        assert!(Approvals::new(Some(file.clone())).contains(&root.join("books")));
        // Still a configuration file mbr accepts.
        assert!(after.parse::<toml_edit::DocumentMut>().is_ok());
        // Nothing left behind by the write or the check before it.
        assert_eq!(std::fs::read_dir(&root).unwrap().count(), 1);
    }

    #[test]
    fn an_approval_covers_exactly_its_folder() {
        let (_dir, root) = world();
        for file in [Some(root.join("config.toml")), None] {
            let approvals = Approvals::new(file);
            approvals.add(&root.join("books"));
            assert!(approvals.contains(&root.join("books")));
            for other in ["books-2", "book", "books/2026", "BOOKS", "other/books", ""] {
                assert!(!approvals.contains(&root.join(other)), "{other}");
            }
            assert!(!approvals.contains(root.parent().unwrap()));
        }
    }

    #[test]
    fn removing_a_folder_from_the_file_withdraws_it() {
        let (_dir, root) = world();
        let file = root.join("config.toml");
        let approvals = Approvals::new(Some(file.clone()));
        approvals.add(&root.join("books"));
        std::fs::write(&file, "[ledgeline_reporter]\napproved_folders = []\n").unwrap();
        assert!(!approvals.contains(&root.join("books")));
    }

    #[test]
    fn without_a_file_an_approval_lasts_for_the_process() {
        let (_dir, root) = world();
        let approvals = Approvals::new(None);
        assert!(!approvals.can_save(&root));
        approvals.add(&root);
        assert!(approvals.contains(&root));
        assert!(!Approvals::new(None).contains(&root));
    }

    #[test]
    fn a_file_it_cannot_change_is_left_alone() {
        let (_dir, root) = world();
        for text in [
            "[ledgeline_reporter\n",
            "ledgeline_reporter = 3\n",
            "[ledgeline_reporter]\napproved_folders = \"all\"\n",
        ] {
            let file = root.join("config.toml");
            std::fs::write(&file, text).unwrap();
            let approvals = Approvals::new(Some(file.clone()));
            assert!(!approvals.can_save(&root), "{text}");
            assert!(!approvals.contains(&root), "{text}");
            approvals.add(&root);
            assert_eq!(std::fs::read_to_string(&file).unwrap(), text);
            assert!(approvals.contains(&root), "for this process: {text}");
        }
    }

    /// Home Manager links `config.toml` to a file in the read-only Nix store.
    #[cfg(unix)]
    #[test]
    fn a_read_only_or_linked_file_is_never_replaced() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let (_dir, root) = world();
        let store = root.join("store");
        std::fs::create_dir(&store).unwrap();
        let target = store.join("mbr-config");
        std::fs::write(&target, "theme = \"blue\"\n").unwrap();
        std::fs::set_permissions(&target, PermissionsExt::from_mode(0o444)).unwrap();
        let file = root.join("config.toml");
        symlink(&target, &file).unwrap();
        let approvals = Approvals::new(Some(file.clone()));
        assert!(!approvals.can_save(&root));
        approvals.add(&root);
        assert!(file.is_symlink());
        assert_eq!(
            std::fs::read_to_string(&target).unwrap(),
            "theme = \"blue\"\n"
        );
        assert!(approvals.contains(&root));

        // A writable target is changed through the link, which stays one.
        std::fs::set_permissions(&target, PermissionsExt::from_mode(0o644)).unwrap();
        let approvals = Approvals::new(Some(file.clone()));
        assert!(approvals.can_save(&root));
        approvals.add(&root);
        assert!(file.is_symlink());
        assert!(
            std::fs::read_to_string(&target)
                .unwrap()
                .contains("approved_folders")
        );
    }

    #[test]
    fn the_folder_for_a_new_file_is_created_only_when_saving() {
        let (_dir, root) = world();
        let file = root.join("new/mbr/config.toml");
        let approvals = Approvals::new(Some(file.clone()));
        assert!(approvals.can_save(&root));
        assert!(!root.join("new").exists());
        approvals.add(&root);
        assert!(file.is_file());
        assert!(approvals.contains(&root));
    }

    #[test]
    fn settings_that_are_not_text_are_reported() {
        let (_dir, root) = world();
        let file = root.join("config.toml");
        let approvals = Approvals::new(Some(file.clone()));
        assert_eq!(approvals.setting(), Setting::Unset);
        std::fs::write(&file, "[ledgeline_reporter]\npath = 3\n").unwrap();
        assert!(matches!(approvals.setting(), Setting::Invalid(_)));
        std::fs::write(&file, "[ledgeline_reporter\n").unwrap();
        assert!(matches!(approvals.setting(), Setting::Invalid(_)));
    }

    proptest::proptest! {
        /// Any folder name comes back as itself, and as nothing else.
        #[test]
        fn folder_names_round_trip(name in "\\PC{1,40}", other in "\\PC{1,40}") {
            let text = with_approved("theme = \"x\"\n", &name).unwrap();
            let (_, approved) = read_table(&text).unwrap();
            proptest::prop_assert_eq!(&approved, &vec![name.clone()]);
            proptest::prop_assert_eq!(approved.contains(&other), name == other);
        }
    }
}
