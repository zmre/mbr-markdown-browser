//! The user's own configuration file, below every repository's.
//!
//! mbr's configuration used to be per repository only (`.mbr/config.toml`).
//! This adds a user layer that applies to every folder mbr opens:
//!
//! | Source                                       | Path                                                  |
//! |----------------------------------------------|-------------------------------------------------------|
//! | `--no-global-config` ([`disable_global_config_for_process`]) | none                                  |
//! | [`GLOBAL_CONFIG_ENV`] (`MBR_GLOBAL_CONFIG`)  | that path; `off` (or empty) = none                    |
//! | Windows portable copy (`<exe dir>\data`)     | `<exe dir>\data\config.toml`                          |
//! | Windows                                      | `%APPDATA%\mbr\config.toml`                           |
//! | macOS, Linux                                 | `$XDG_CONFIG_HOME/mbr/config.toml`, else `~/.config/mbr/config.toml` |
//!
//! The first that applies wins. [`resolve_global_config_path`] is that table
//! as a pure function of its inputs (tested per platform on any host);
//! [`global_config_path`] feeds it this process's environment.
//!
//! **Operator-trusted.** The file is the user's, like the environment, so
//! anything mbr accepts only from the operator (an absolute `static_folder`)
//! is accepted from it too. [`crate::config::Config::read`] layers it
//! *below* the repository's `.mbr/config.toml`, environment variables and
//! flags.
//!
//! **Who reads it.** The `mbr` binary's modes (`Config::read`,
//! `Config::read_for_gui`). Never `Config::read_at_root` (the iOS app: the
//! file is outside its sandbox grant), QuickLook
//! (`Config::read_without_global`), or a library embedder that builds its
//! own `Config`.
//!
//! **App-only tables.** `[updates]` (the update check's answers) lives only
//! here; `Config` ignores it, and the update check reads and writes it itself.
//! `[ledgeline_reporter]` (the program that updates Ledgeline reports, and the
//! folders it may do so in) is the same for the app window's `report_update`.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

/// The environment variable naming the global configuration file, or `off`.
pub const GLOBAL_CONFIG_ENV: &str = "MBR_GLOBAL_CONFIG";

/// The folder beside a Windows `mbr.exe` whose presence makes the copy
/// portable: its browser data and its global configuration stay in it.
pub const PORTABLE_DATA_FOLDER: &str = "data";

/// The folder (under `%APPDATA%` or the XDG config home) holding the file.
const APP_FOLDER: &str = "mbr";

/// The file's name, in every location.
pub const GLOBAL_CONFIG_FILE: &str = "config.toml";

/// Set by `--no-global-config` ([`disable_global_config_for_process`]).
static DISABLED_FOR_PROCESS: AtomicBool = AtomicBool::new(false);

/// Records `--no-global-config` for every later read in this process.
///
/// Process-wide for the reason `disable_editing_for_process` is: the GUI
/// reads configuration again for every folder it opens, and those reads never
/// see the command line. It can only ever turn the global layer off. Tests
/// and hermetic tools use it (or `MBR_GLOBAL_CONFIG=off`) so the developer's
/// own file cannot change their outcome.
pub fn disable_global_config_for_process() {
    DISABLED_FOR_PROCESS.store(true, Ordering::Relaxed);
}

/// Whether [`disable_global_config_for_process`] has been called.
pub fn global_config_disabled_for_process() -> bool {
    DISABLED_FOR_PROCESS.load(Ordering::Relaxed)
}

/// Which platform's location rules apply.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Platform {
    /// `%APPDATA%`, and a portable copy's `data` folder.
    Windows,
    /// macOS, Linux and the other Unixes: the XDG config home.
    Unix,
}

impl Platform {
    /// The platform this process runs on.
    pub fn current() -> Self {
        if cfg!(windows) {
            Self::Windows
        } else {
            Self::Unix
        }
    }
}

/// Everything [`resolve_global_config_path`] looks at, so the decision is
/// testable without the process environment or filesystem.
#[derive(Debug, Clone, Copy, Default)]
pub struct GlobalConfigInputs<'a> {
    /// `--no-global-config` (or the process-wide switch) was given.
    pub disabled: bool,
    /// The value of [`GLOBAL_CONFIG_ENV`], if set.
    pub env_override: Option<&'a OsStr>,
    /// The working directory, to make a relative [`GLOBAL_CONFIG_ENV`]
    /// absolute (figment would otherwise search parent directories for it).
    pub cwd: Option<&'a Path>,
    /// Windows: `<exe dir>\data`, when that folder exists.
    pub portable_data_dir: Option<&'a Path>,
    /// Windows: `%APPDATA%`.
    pub app_data: Option<&'a OsStr>,
    /// Unix: `$XDG_CONFIG_HOME`.
    pub xdg_config_home: Option<&'a OsStr>,
    /// The home directory (`$HOME`, or `%USERPROFILE%` on Windows).
    pub home: Option<&'a Path>,
}

/// An absolute directory from an environment variable's value, or `None`
/// (unset, empty or relative — the XDG spec says to ignore a relative one,
/// and a relative `%APPDATA%` would follow the working directory).
fn absolute_dir(value: Option<&OsStr>) -> Option<&Path> {
    value.map(Path::new).filter(|dir| dir.is_absolute())
}

/// Whether a [`GLOBAL_CONFIG_ENV`] value means "no global layer".
fn env_value_is_off(value: &OsStr) -> bool {
    let value = value.to_string_lossy();
    let value = value.trim();
    value.is_empty() || value.eq_ignore_ascii_case("off")
}

/// The global configuration file for `inputs` on `platform`, or `None` for
/// no global layer. See the module docs for the order.
///
/// `--no-global-config` beats [`GLOBAL_CONFIG_ENV`]: a flag is the strongest
/// layer everywhere else in mbr, and a hermetic run must not be undone by an
/// inherited environment.
pub fn resolve_global_config_path(
    platform: Platform,
    inputs: &GlobalConfigInputs<'_>,
) -> Option<PathBuf> {
    if inputs.disabled {
        return None;
    }
    if let Some(value) = inputs.env_override {
        if env_value_is_off(value) {
            return None;
        }
        let path = PathBuf::from(value);
        return Some(match inputs.cwd {
            Some(cwd) if path.is_relative() => cwd.join(path),
            _ => path,
        });
    }
    match platform {
        Platform::Windows => inputs
            .portable_data_dir
            .map(Path::to_path_buf)
            .or_else(|| {
                absolute_dir(inputs.app_data)
                    .map(|app_data| app_data.join(APP_FOLDER))
                    .or_else(|| {
                        inputs
                            .home
                            .map(|home| home.join("AppData").join("Roaming").join(APP_FOLDER))
                    })
            })
            .map(|dir| dir.join(GLOBAL_CONFIG_FILE)),
        Platform::Unix => absolute_dir(inputs.xdg_config_home)
            .map(Path::to_path_buf)
            .or_else(|| inputs.home.map(|home| home.join(".config")))
            .map(|dir| dir.join(APP_FOLDER).join(GLOBAL_CONFIG_FILE)),
    }
}

/// `<exe dir>\data` beside this process's executable when it is a folder
/// (Windows portable copies; `None` elsewhere).
fn portable_data_dir() -> Option<PathBuf> {
    if !cfg!(windows) {
        return None;
    }
    std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|dir| dir.join(PORTABLE_DATA_FOLDER)))
        .filter(|dir| dir.is_dir())
}

/// This process's global configuration file, or `None` for no global layer:
/// [`resolve_global_config_path`] over the real environment. The file need
/// not exist (a missing file is an empty layer).
pub fn global_config_path() -> Option<PathBuf> {
    let env_override = std::env::var_os(GLOBAL_CONFIG_ENV);
    let cwd = std::env::current_dir().ok();
    let portable = portable_data_dir();
    let app_data = std::env::var_os("APPDATA");
    let xdg_config_home = std::env::var_os("XDG_CONFIG_HOME");
    let home = crate::config::home_dir();
    resolve_global_config_path(
        Platform::current(),
        &GlobalConfigInputs {
            disabled: global_config_disabled_for_process(),
            env_override: env_override.as_deref(),
            cwd: cwd.as_deref(),
            portable_data_dir: portable.as_deref(),
            app_data: app_data.as_deref(),
            xdg_config_home: xdg_config_home.as_deref(),
            home: home.as_deref(),
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    /// An absolute path on the host running the test (`/x` is relative on
    /// Windows, which has no root without a drive).
    fn abs(rest: &str) -> PathBuf {
        let root = if cfg!(windows) { r"C:\" } else { "/" };
        rest.split('/')
            .filter(|segment| !segment.is_empty())
            .fold(PathBuf::from(root), |path, segment| path.join(segment))
    }

    fn os(path: &Path) -> Option<&OsStr> {
        Some(path.as_os_str())
    }

    #[test]
    fn unix_prefers_absolute_xdg_config_home() {
        let (xdg, home) = (abs("xdg"), abs("home/me"));
        let inputs = GlobalConfigInputs {
            xdg_config_home: os(&xdg),
            home: Some(&home),
            ..Default::default()
        };
        assert_eq!(
            resolve_global_config_path(Platform::Unix, &inputs),
            Some(abs("xdg/mbr/config.toml"))
        );
    }

    #[test]
    fn unix_ignores_relative_or_empty_xdg_config_home() {
        let home = abs("home/me");
        for xdg in ["relative/dir", ""] {
            let inputs = GlobalConfigInputs {
                xdg_config_home: Some(OsStr::new(xdg)),
                home: Some(&home),
                ..Default::default()
            };
            assert_eq!(
                resolve_global_config_path(Platform::Unix, &inputs),
                Some(abs("home/me/.config/mbr/config.toml")),
                "XDG_CONFIG_HOME={xdg:?}"
            );
        }
    }

    #[test]
    fn unix_without_home_has_no_global_layer() {
        assert_eq!(
            resolve_global_config_path(Platform::Unix, &GlobalConfigInputs::default()),
            None
        );
    }

    #[test]
    fn unix_never_uses_windows_inputs() {
        let (data, app_data, home) = (abs("opt/mbr/data"), abs("appdata"), abs("home/me"));
        let inputs = GlobalConfigInputs {
            portable_data_dir: Some(&data),
            app_data: os(&app_data),
            home: Some(&home),
            ..Default::default()
        };
        assert_eq!(
            resolve_global_config_path(Platform::Unix, &inputs),
            Some(abs("home/me/.config/mbr/config.toml"))
        );
    }

    #[test]
    fn windows_portable_copy_wins_over_app_data() {
        let (data, app_data) = (abs("portable/data"), abs("appdata"));
        let inputs = GlobalConfigInputs {
            portable_data_dir: Some(&data),
            app_data: os(&app_data),
            ..Default::default()
        };
        assert_eq!(
            resolve_global_config_path(Platform::Windows, &inputs),
            Some(abs("portable/data/config.toml"))
        );
    }

    #[test]
    fn windows_uses_app_data_then_home() {
        let (app_data, home, xdg) = (abs("appdata"), abs("users/me"), abs("xdg"));
        let inputs = GlobalConfigInputs {
            app_data: os(&app_data),
            home: Some(&home),
            xdg_config_home: os(&xdg),
            ..Default::default()
        };
        assert_eq!(
            resolve_global_config_path(Platform::Windows, &inputs),
            Some(abs("appdata/mbr/config.toml"))
        );
        let inputs = GlobalConfigInputs {
            app_data: Some(OsStr::new("relative")),
            home: Some(&home),
            ..Default::default()
        };
        assert_eq!(
            resolve_global_config_path(Platform::Windows, &inputs),
            Some(abs("users/me/AppData/Roaming/mbr/config.toml"))
        );
    }

    #[test]
    fn env_override_names_the_file_on_every_platform() {
        let (file, data, home) = (abs("etc/mbr.toml"), abs("portable/data"), abs("home/me"));
        for platform in [Platform::Unix, Platform::Windows] {
            let inputs = GlobalConfigInputs {
                env_override: os(&file),
                portable_data_dir: Some(&data),
                home: Some(&home),
                ..Default::default()
            };
            assert_eq!(
                resolve_global_config_path(platform, &inputs),
                Some(file.clone())
            );
        }
    }

    #[test]
    fn relative_env_override_is_made_absolute_against_cwd() {
        let cwd = abs("work");
        let inputs = GlobalConfigInputs {
            env_override: Some(OsStr::new("mbr.toml")),
            cwd: Some(&cwd),
            ..Default::default()
        };
        assert_eq!(
            resolve_global_config_path(Platform::Unix, &inputs),
            Some(abs("work/mbr.toml"))
        );
    }

    #[test]
    fn env_off_or_empty_means_no_global_layer() {
        let home = abs("home/me");
        for value in ["off", "OFF", " Off ", ""] {
            let inputs = GlobalConfigInputs {
                env_override: Some(OsStr::new(value)),
                home: Some(&home),
                ..Default::default()
            };
            assert_eq!(
                resolve_global_config_path(Platform::Unix, &inputs),
                None,
                "MBR_GLOBAL_CONFIG={value:?}"
            );
        }
    }

    #[test]
    fn disabled_beats_everything() {
        let (file, home) = (abs("etc/mbr.toml"), abs("home/me"));
        let inputs = GlobalConfigInputs {
            disabled: true,
            env_override: os(&file),
            home: Some(&home),
            ..Default::default()
        };
        for platform in [Platform::Unix, Platform::Windows] {
            assert_eq!(resolve_global_config_path(platform, &inputs), None);
        }
    }

    proptest! {
        /// Whatever the inputs, a resolved path is absolute (given a working
        /// directory), and outside an override it is `…/mbr/config.toml`.
        #[test]
        fn resolved_path_is_absolute_given_a_cwd(
            env in proptest::option::of("[a-z]{0,6}(/[a-z]{1,6}){0,2}"),
            xdg in proptest::option::of("[a-z]{0,6}(/[a-z]{1,6}){0,2}"),
            windows in any::<bool>(),
            xdg_absolute in any::<bool>(),
        ) {
            let platform = if windows { Platform::Windows } else { Platform::Unix };
            let (cwd, home) = (abs("cwd"), abs("home/me"));
            let xdg = xdg.map(|xdg| if xdg_absolute { abs(&xdg).into_os_string() } else { xdg.into() });
            let inputs = GlobalConfigInputs {
                env_override: env.as_deref().map(OsStr::new),
                cwd: Some(&cwd),
                xdg_config_home: xdg.as_deref(),
                app_data: xdg.as_deref(),
                home: Some(&home),
                ..Default::default()
            };
            if let Some(path) = resolve_global_config_path(platform, &inputs) {
                prop_assert!(path.is_absolute(), "{path:?}");
                if env.is_none() {
                    prop_assert!(path.ends_with(Path::new("mbr").join("config.toml")), "{path:?}");
                }
            }
        }
    }
}
