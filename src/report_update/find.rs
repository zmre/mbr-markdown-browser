//! Finding `ledgeline-reporter`: the reader's setting, then `PATH`, then the
//! folders package managers install into.
//!
//! The last step is there because an app opened from the Dock or Finder gets a
//! short `PATH` (`/usr/bin:/bin:…`) without them. Nothing inside the open
//! repository is ever used: a repository must not be able to bring its own.

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

use super::{TOOL, TOOL_ENV};

/// What the reader set: `MBR_LEDGELINE_REPORTER`, else `path` in
/// `[ledgeline_reporter]` of their global configuration file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Setting {
    /// Nothing: look in the usual places.
    Unset,
    /// `off`: no button.
    Off,
    /// This file, and no other.
    Path(PathBuf),
    /// Neither `off` nor an absolute path. The message says so.
    Invalid(String),
}

impl Setting {
    /// Reads a setting's text: `off`, an absolute path, or one below `~/`.
    pub fn parse(text: &str, home: Option<&Path>) -> Self {
        let text = text.trim();
        if text.is_empty() {
            return Self::Unset;
        }
        if text.eq_ignore_ascii_case("off") {
            return Self::Off;
        }
        let path = match (text.strip_prefix("~/"), home) {
            (Some(rest), Some(home)) => home.join(rest),
            _ => PathBuf::from(text),
        };
        if path.is_absolute() {
            Self::Path(path)
        } else {
            Self::Invalid(format!("`{text}` is not an absolute path or `off`"))
        }
    }

    /// The environment variable when it is set to something, else `file`.
    pub fn or_env(env: Option<OsString>, home: Option<&Path>, file: Self) -> Self {
        match env.map(|value| Self::parse(&value.to_string_lossy(), home)) {
            None | Some(Self::Unset) => file,
            Some(set) => set,
        }
    }
}

/// Where a lookup looks: this process's environment, as values.
#[derive(Debug, Clone)]
pub struct Places {
    pub setting: Setting,
    /// `PATH`.
    pub path: Option<OsString>,
    pub home: Option<PathBuf>,
    /// `USER`, for a per-user Nix profile.
    pub user: Option<OsString>,
    /// The open repository: its root, as given and canonical.
    pub repository: Vec<PathBuf>,
}

/// The result of a lookup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Found {
    Tool(PathBuf),
    /// Turned off.
    Off,
    /// Nowhere.
    Missing,
    /// The setting names something mbr will not run; why.
    BadSetting(String),
}

impl Found {
    pub fn tool(&self) -> Option<&Path> {
        match self {
            Self::Tool(path) => Some(path),
            _ => None,
        }
    }
}

impl Places {
    /// This process's environment, for the repository at `root`, with `file`
    /// the setting from the global configuration file.
    pub fn from_env(root: &Path, file: Setting) -> Self {
        let home = mbr_core::config::home_dir();
        let canonical = root.canonicalize().ok();
        Self {
            setting: Setting::or_env(std::env::var_os(TOOL_ENV), home.as_deref(), file),
            path: std::env::var_os("PATH"),
            home,
            user: std::env::var_os("USER"),
            repository: std::iter::once(root.to_path_buf())
                .chain(canonical)
                .collect(),
        }
    }

    /// Finds the tool. See the module docs for the order.
    ///
    /// A set path is the only one tried: falling back to another copy would
    /// hide a typo behind a tool the reader did not choose.
    pub fn find(&self) -> Found {
        match &self.setting {
            Setting::Off => return Found::Off,
            Setting::Invalid(why) => return Found::BadSetting(why.clone()),
            Setting::Path(path) if !is_executable_file(path) => {
                return Found::BadSetting(format!("{} is not a program", path.display()));
            }
            Setting::Path(path) if self.in_repository(path) => {
                return Found::BadSetting(format!("{} is inside the open folder", path.display()));
            }
            Setting::Path(path) => return Found::Tool(path.clone()),
            Setting::Unset => {}
        }
        let name = format!("{TOOL}{}", std::env::consts::EXE_SUFFIX);
        self.folders()
            .map(|folder| folder.join(&name))
            .find(|tool| is_executable_file(tool) && !self.in_repository(tool))
            .map_or(Found::Missing, Found::Tool)
    }

    /// `PATH` for the tool: the same folders, in the same order. It looks for
    /// `hledger` there, which a Dock launch's `PATH` would not have, and the
    /// repository must not supply that either.
    pub fn path_for_tool(&self) -> Option<OsString> {
        let mut folders: Vec<PathBuf> = Vec::new();
        for folder in self.folders().filter(|folder| !self.in_repository(folder)) {
            if !folders.contains(&folder) {
                folders.push(folder);
            }
        }
        std::env::join_paths(folders).ok()
    }

    /// The absolute folders of `PATH` (a relative one would depend on where
    /// mbr was started), then the usual install folders.
    fn folders(&self) -> impl Iterator<Item = PathBuf> + '_ {
        self.path
            .iter()
            .flat_map(std::env::split_paths)
            .filter(|folder| folder.is_absolute())
            .chain(usual_folders(self.home.as_deref(), self.user.as_deref()))
    }

    /// Whether `path` is in the repository: as written, as its folder
    /// resolves, or as the file itself does.
    fn in_repository(&self, path: &Path) -> bool {
        let resolved = [
            path.canonicalize().ok(),
            path.parent().and_then(|folder| folder.canonicalize().ok()),
        ];
        std::iter::once(path)
            .chain(resolved.iter().flatten().map(PathBuf::as_path))
            .any(|path| self.repository.iter().any(|root| path.starts_with(root)))
    }
}

/// Where package managers put programs: Nix profiles, Homebrew, Cargo.
fn usual_folders(home: Option<&Path>, user: Option<&OsStr>) -> Vec<PathBuf> {
    let in_home = |rest: &str| {
        home.filter(|home| home.is_absolute())
            .map(|home| home.join(rest))
    };
    let per_user = user
        .filter(|user| Path::new(user).components().count() == 1)
        .map(|user| Path::new("/etc/profiles/per-user").join(user).join("bin"));
    let unix = |path: &str| cfg!(unix).then(|| PathBuf::from(path));
    [
        in_home(".nix-profile/bin").filter(|_| cfg!(unix)),
        per_user.filter(|_| cfg!(unix)),
        unix("/run/current-system/sw/bin"),
        unix("/nix/var/nix/profiles/default/bin"),
        unix("/opt/homebrew/bin"),
        unix("/usr/local/bin"),
        in_home(".cargo/bin"),
    ]
    .into_iter()
    .flatten()
    .collect()
}

/// Whether `path` is (or links to) a file this platform would run.
fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.is_file() && meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        meta.is_file()
            && path
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("exe"))
    }
}

#[cfg(test)]
mod setting_tests {
    use super::*;

    #[test]
    fn setting_text() {
        let home = std::env::temp_dir();
        let parse = |text: &str| Setting::parse(text, Some(&home));
        assert_eq!(parse(""), Setting::Unset);
        assert_eq!(parse("  "), Setting::Unset);
        assert_eq!(parse(" OFF "), Setting::Off);
        assert_eq!(parse("~/bin/tool"), Setting::Path(home.join("bin/tool")));
        assert!(matches!(parse("bin/tool"), Setting::Invalid(_)));
        assert!(matches!(Setting::parse("~/x", None), Setting::Invalid(_)));
    }

    #[test]
    fn the_environment_beats_the_file() {
        let file = Setting::Off;
        let home = std::env::temp_dir();
        let or_env =
            |env: Option<&str>| Setting::or_env(env.map(OsString::from), Some(&home), file.clone());
        assert_eq!(or_env(None), Setting::Off);
        assert_eq!(or_env(Some("")), Setting::Off, "empty is not set");
        assert_eq!(or_env(Some("~/t")), Setting::Path(home.join("t")));
        assert!(matches!(or_env(Some("t")), Setting::Invalid(_)));
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt, symlink};

    /// A temp folder holding a repository, some install folders and a home.
    struct World {
        dir: tempfile::TempDir,
    }

    impl World {
        fn new() -> Self {
            let world = Self {
                dir: tempfile::tempdir().unwrap(),
            };
            std::fs::create_dir_all(world.at("repo")).unwrap();
            world
        }

        fn at(&self, path: &str) -> PathBuf {
            self.dir.path().canonicalize().unwrap().join(path)
        }

        /// Puts a copy of the tool in `folder`.
        fn install(&self, folder: &str) -> PathBuf {
            let tool = self.at(folder).join(TOOL);
            self.file(&tool, 0o755);
            tool
        }

        fn file(&self, path: &Path, mode: u32) {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, "").unwrap();
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
        }

        fn places(&self, path: &[&str]) -> Places {
            let folders = path.iter().map(|p| match p.strip_prefix("./") {
                Some(relative) => PathBuf::from(relative),
                None => self.at(p),
            });
            Places {
                setting: Setting::Unset,
                path: Some(std::env::join_paths(folders).unwrap()),
                home: Some(self.at("home")),
                user: None,
                repository: vec![self.at("repo")],
            }
        }
    }

    #[test]
    fn setting_then_path_then_usual_folders() {
        let world = World::new();
        let cargo = world.install("home/.cargo/bin");
        let mut places = world.places(&["one", "two"]);
        assert_eq!(places.find(), Found::Tool(cargo));
        let nix = world.install("home/.nix-profile/bin");
        assert_eq!(places.find(), Found::Tool(nix));
        let second = world.install("two");
        assert_eq!(places.find(), Found::Tool(second));
        let first = world.install("one");
        assert_eq!(places.find(), Found::Tool(first));
        let chosen = world.install("chosen");
        places.setting = Setting::Path(chosen.clone());
        assert_eq!(places.find(), Found::Tool(chosen));
        places.setting = Setting::Off;
        assert_eq!(places.find(), Found::Off);
    }

    #[test]
    fn a_set_path_that_cannot_be_run_is_not_replaced_by_another_copy() {
        let world = World::new();
        world.install("one");
        world.file(&world.at("plain"), 0o644);
        let mut places = world.places(&["one"]);
        for set in ["missing", "plain", "one"] {
            places.setting = Setting::Path(world.at(set));
            assert!(matches!(places.find(), Found::BadSetting(_)), "{set}");
        }
    }

    #[test]
    fn only_executable_files_count() {
        let world = World::new();
        world.file(&world.at("one").join(TOOL), 0o644);
        std::fs::create_dir_all(world.at("two").join(TOOL)).unwrap();
        let real = world.install("three");
        assert_eq!(
            world.places(&["one", "two", "three"]).find(),
            Found::Tool(real)
        );
    }

    #[test]
    fn a_copy_inside_the_repository_is_never_used() {
        let world = World::new();
        let planted = world.install("repo/bin");
        std::fs::create_dir_all(world.at("links")).unwrap();
        // A folder outside that leads in, a file outside that leads in, and
        // a file inside that leads out.
        symlink(world.at("repo/bin"), world.at("folder-link")).unwrap();
        symlink(&planted, world.at("links").join(TOOL)).unwrap();
        let real = world.install("real");
        std::fs::create_dir_all(world.at("repo/out")).unwrap();
        symlink(&real, world.at("repo/out").join(TOOL)).unwrap();

        let inside = ["repo/bin", "folder-link", "links", "repo/out"];
        assert_eq!(world.places(&inside).find(), Found::Missing);
        assert_eq!(
            world.places(&["repo/bin", "links", "real"]).find(),
            Found::Tool(real)
        );
        let mut set = world.places(&[]);
        set.setting = Setting::Path(planted);
        assert!(matches!(set.find(), Found::BadSetting(_)));
        // A sibling whose name starts the same is not inside.
        let sibling = world.install("repo-tools");
        assert_eq!(world.places(&["repo-tools"]).find(), Found::Tool(sibling));
    }

    #[test]
    fn relative_path_entries_are_skipped() {
        let world = World::new();
        assert_eq!(world.places(&["./."]).find(), Found::Missing);
        assert_eq!(world.places(&["./target"]).find(), Found::Missing);
    }

    #[test]
    fn the_tool_gets_the_usual_folders_but_not_the_repository() {
        let world = World::new();
        std::fs::create_dir_all(world.at("repo/bin")).unwrap();
        let mut places = world.places(&["one", "./rel", "repo/bin", "one"]);
        places.user = Some("someone".into());
        let path = places.path_for_tool().unwrap();
        let folders: Vec<PathBuf> = std::env::split_paths(&path).collect();
        assert_eq!(folders[0], world.at("one"));
        assert_eq!(folders[1], world.at("home/.nix-profile/bin"));
        assert_eq!(
            folders[2],
            PathBuf::from("/etc/profiles/per-user/someone/bin")
        );
        assert!(folders.contains(&PathBuf::from("/opt/homebrew/bin")));
        assert_eq!(folders.last(), Some(&world.at("home/.cargo/bin")));
        assert!(folders.iter().all(|f| f.is_absolute()));
        assert!(!folders.contains(&world.at("repo/bin")));
    }

    #[test]
    fn a_user_name_that_is_a_path_is_not_a_folder_name() {
        assert!(
            usual_folders(None, Some(OsStr::new("../x")))
                .iter()
                .all(|folder| !folder.starts_with("/etc"))
        );
    }
}
