//! The opt-in check for a newer release (`update-check` feature).
//!
//! - [`channel_for`] / [`install_channel`]: how this copy was installed. A copy
//!   in the Nix store (nix manages its version) and `MBR_NO_UPDATE_CHECK` never
//!   check.
//! - [`latest_release`]: one `GET` of GitHub's "latest release" (never a draft
//!   or a prerelease): https only, no redirects, `User-Agent: mbr` (no
//!   version), no auth, cookies or query, 10 s, at most 1 MiB read.
//! - [`is_newer`] / [`is_skipped`] / [`release_url_ok`]: the pure decisions.
//! - [`UpdatePrefs`]: the `[updates]` table of the user's global config file
//!   ([`mbr_core::global_config`]), read and written here (with `toml_edit`,
//!   so comments and the user's other keys survive). A repository's
//!   `.mbr/config.toml` and the environment can never set it.
//! - [`startup_action`]: what a launch does (ask, check or nothing).
//! - [`spawn_server_check`]: `mbr -s`'s one line when a newer version exists.
//!   The GUI's dialogs and menu items are [`gui`].
//!
//! Nothing here runs on the startup path: the request is spawned after the
//! server is up (or the first page has loaded), and a failure is only logged
//! at DEBUG and retried on the next launch.

use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use semver::Version;
use serde::Deserialize;

#[cfg(feature = "gui")]
pub mod gui;

/// Where a release's page must live; anything else from the API is replaced
/// by [`LATEST_RELEASE_PAGE`].
pub const RELEASES_PREFIX: &str = "https://github.com/zmre/mbr-markdown-browser/releases/";

/// The page opened when the API's link fails [`release_url_ok`].
pub const LATEST_RELEASE_PAGE: &str =
    "https://github.com/zmre/mbr-markdown-browser/releases/latest";

/// GitHub's latest published release: never a draft or a prerelease.
pub const LATEST_RELEASE_API: &str =
    "https://api.github.com/repos/zmre/mbr-markdown-browser/releases/latest";

/// The operator's switch: set truthy (anything but `0`/`false`/`no`/`off`/
/// empty, so an unrecognized spelling turns the check off) and mbr never
/// checks, asks or shows the menu items.
pub const NO_UPDATE_CHECK_ENV: &str = "MBR_NO_UPDATE_CHECK";

/// The `User-Agent` GitHub requires. No version: the request carries nothing
/// beyond the IP address and the time.
pub const USER_AGENT: &str = "mbr";

/// The whole request's budget.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

/// The largest answer read. A release with its assets and notes is tens of KiB.
const MAX_BODY_BYTES: usize = 1024 * 1024;

/// This build's version.
pub const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");

/// How this copy was installed, which decides whether it checks at all and
/// what the "newer version" message suggests.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Channel {
    /// Run from the Nix store: nix manages the version, so no check.
    Nix,
    /// The Homebrew cask (`MBR.app` with a `Caskroom/mbr` folder).
    Homebrew,
    /// `cargo install` (`$CARGO_HOME/bin`).
    Cargo,
    /// A DMG, an MSI, a zip or a tarball.
    Packaged,
    /// Turned off by [`NO_UPDATE_CHECK_ENV`].
    Disabled,
}

impl Channel {
    /// Whether this channel may check for updates at all.
    pub fn can_check(self) -> bool {
        matches!(self, Self::Homebrew | Self::Cargo | Self::Packaged)
    }

    /// How to upgrade, when the channel has its own way.
    pub fn upgrade_hint(self) -> Option<&'static str> {
        match self {
            Self::Homebrew => Some("Upgrade with `brew upgrade --cask mbr`."),
            Self::Cargo => Some("Upgrade with `cargo install mbr-markdown-browser --locked`."),
            Self::Nix | Self::Packaged | Self::Disabled => None,
        }
    }
}

/// The channel of the executable at `exe` (canonical), given cargo's home
/// (`$CARGO_HOME`, else `~/.cargo`), whether a `Caskroom/mbr` folder exists
/// under `/opt/homebrew` or `/usr/local`, and whether
/// [`NO_UPDATE_CHECK_ENV`] turned the check off. Pure; [`install_channel`]
/// is the real lookup.
pub fn channel_for(
    exe: &Path,
    cargo_home: Option<&Path>,
    caskroom_exists: bool,
    env_off: bool,
) -> Channel {
    if env_off {
        Channel::Disabled
    } else if exe.starts_with("/nix/store") {
        Channel::Nix
    } else if caskroom_exists && exe.components().any(|c| c.as_os_str() == "MBR.app") {
        Channel::Homebrew
    } else if cargo_home.is_some_and(|home| exe.starts_with(home.join("bin"))) {
        Channel::Cargo
    } else {
        Channel::Packaged
    }
}

/// Whether [`NO_UPDATE_CHECK_ENV`] turns the check off (fail closed, like
/// `MBR_NO_SYMLINK_MOUNTS`).
pub fn no_update_check_from_env() -> bool {
    std::env::var_os(NO_UPDATE_CHECK_ENV)
        .is_some_and(|value| mbr_core::config::env_flag_is_set(&value))
}

/// This process's [`Channel`]: [`channel_for`] over `current_exe`, resolved
/// through symlinks (a nix profile's link, Homebrew's `/Applications` copy).
/// An executable that cannot be found or resolved is [`Channel::Packaged`].
pub fn install_channel() -> Channel {
    let exe = std::env::current_exe()
        .and_then(|exe| exe.canonicalize())
        .unwrap_or_default();
    let cargo_home = std::env::var_os("CARGO_HOME")
        .filter(|home| !home.is_empty())
        .map(PathBuf::from)
        .or_else(|| mbr_core::config::home_dir().map(|home| home.join(".cargo")))
        .map(|home| home.canonicalize().unwrap_or(home));
    let caskroom_exists = cfg!(target_os = "macos")
        && ["/opt/homebrew/Caskroom/mbr", "/usr/local/Caskroom/mbr"]
            .iter()
            .any(|dir| Path::new(dir).is_dir());
    channel_for(
        &exe,
        cargo_home.as_deref(),
        caskroom_exists,
        no_update_check_from_env(),
    )
}

/// `text` as a version: trimmed, one leading `v` dropped.
pub fn parse_version(text: &str) -> Option<Version> {
    let text = text.trim();
    Version::parse(text.strip_prefix('v').unwrap_or(text)).ok()
}

/// Whether `latest` is a release this build should be told about:
/// semver-greater than `current`, and not a prerelease.
pub fn is_newer(current: &Version, latest: &Version) -> bool {
    latest.pre.is_empty() && latest > current
}

/// Whether the user skipped `latest`: it is no newer than the version they
/// chose to skip. A skipped value that is not a version skips nothing.
pub fn is_skipped(latest: &Version, skipped: Option<&str>) -> bool {
    skipped
        .and_then(parse_version)
        .is_some_and(|skipped| *latest <= skipped)
}

/// Whether `url` is a page under mbr's GitHub releases: the exact prefix (so
/// `…/releases.evil` or another repository never match), something after it,
/// and no `..`, query, fragment, backslash, whitespace or control character.
pub fn release_url_ok(url: &str) -> bool {
    url.strip_prefix(RELEASES_PREFIX).is_some_and(|rest| {
        !rest.is_empty()
            && !rest.contains("..")
            && !rest.contains(['?', '#', '\\'])
            && !rest.chars().any(|c| c.is_control() || c.is_whitespace())
    })
}

/// Why a check failed. Shown after **Check for Updates…**; only logged (at
/// DEBUG) for a startup check.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum UpdateCheckError {
    #[error("couldn't reach GitHub: {0}")]
    Network(String),
    #[error("GitHub answered HTTP {0}")]
    Status(u16),
    #[error("GitHub's answer couldn't be read: {0}")]
    Parse(String),
}

/// The latest release, as far as mbr cares.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Release {
    /// The tag without its `v` (`0.9.2`), as shown to the user.
    pub tag: String,
    /// The tag as a version; `None` when it is not one (never newer).
    pub version: Option<Version>,
    /// The release page, checked ([`release_url_ok`]) or the fallback.
    pub url: String,
}

/// The fields read from GitHub's release object.
#[derive(Deserialize)]
struct ApiRelease {
    tag_name: String,
    #[serde(default)]
    html_url: Option<String>,
    /// `releases/latest` never answers one, but a prerelease is never newer.
    #[serde(default)]
    prerelease: bool,
}

/// GitHub's release JSON as a [`Release`].
///
/// # Errors
///
/// [`UpdateCheckError::Parse`] when it is not a release object.
pub fn parse_release(body: &[u8]) -> Result<Release, UpdateCheckError> {
    let api: ApiRelease =
        serde_json::from_slice(body).map_err(|error| UpdateCheckError::Parse(error.to_string()))?;
    let tag = api.tag_name.trim();
    let tag = tag.strip_prefix('v').unwrap_or(tag);
    if tag.is_empty() || tag.len() > 64 || tag.chars().any(char::is_control) {
        return Err(UpdateCheckError::Parse("the tag isn't a version".into()));
    }
    let version = parse_version(tag).filter(|_| !api.prerelease);
    let url = api
        .html_url
        .filter(|url| release_url_ok(url))
        .unwrap_or_else(|| LATEST_RELEASE_PAGE.to_string());
    Ok(Release {
        tag: tag.to_string(),
        version,
        url,
    })
}

/// One `GET` of [`LATEST_RELEASE_API`]: https only, no redirects, 10 s, no
/// cookie store (reqwest's `cookies` feature is off), bundled roots.
///
/// # Errors
///
/// [`UpdateCheckError`]: offline, a non-200 answer (a rate limit is 403), or a
/// body that is not a release or is larger than 1 MiB.
pub async fn latest_release() -> Result<Release, UpdateCheckError> {
    let network = |error: reqwest::Error| UpdateCheckError::Network(error.to_string());
    let client = mbr_core::http_client_builder()
        .user_agent(USER_AGENT)
        .https_only(true)
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(REQUEST_TIMEOUT)
        .timeout(REQUEST_TIMEOUT)
        .build()
        .map_err(network)?;
    let mut response = client
        .get(LATEST_RELEASE_API)
        .header(reqwest::header::ACCEPT, "application/vnd.github+json")
        .send()
        .await
        .map_err(network)?;
    if response.status() != reqwest::StatusCode::OK {
        return Err(UpdateCheckError::Status(response.status().as_u16()));
    }
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(network)? {
        if body.len() + chunk.len() > MAX_BODY_BYTES {
            return Err(UpdateCheckError::Parse("the answer is too large".into()));
        }
        body.extend_from_slice(&chunk);
    }
    parse_release(&body)
}

/// What a check found, given the version running and the user's skip.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    /// Nothing newer (or the tag is not a version).
    UpToDate,
    /// Newer, but no newer than `skipped_version`.
    Skipped(Release),
    /// Newer, and worth telling the user about.
    Available(Release),
}

/// [`Verdict`] of `release` for `current`. `skipped` is the user's
/// `skipped_version`; a check the user asked for passes `None`, since asking
/// is a reason to see it.
pub fn evaluate(current: &Version, release: Release, skipped: Option<&str>) -> Verdict {
    match release.version.as_ref() {
        Some(latest) if is_newer(current, latest) => {
            if is_skipped(latest, skipped) {
                Verdict::Skipped(release)
            } else {
                Verdict::Available(release)
            }
        }
        _ => Verdict::UpToDate,
    }
}

/// This build's version as a [`Version`]. The crate version always parses;
/// `0.0.0` only guards a broken build.
pub fn current_version() -> Version {
    parse_version(CURRENT_VERSION).unwrap_or_else(|| Version::new(0, 0, 0))
}

/// The one-line message for a newer release, as `mbr -s` prints it.
pub fn server_line(current: &str, release: &Release) -> String {
    format!(
        "mbr {} is available (you have {current}): {}",
        release.tag, release.url
    )
}

/// The `[updates]` table: the user's answers.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UpdatePrefs {
    /// `check_on_startup`; `None` = not asked yet (or not a boolean).
    pub check_on_startup: Option<bool>,
    /// `skipped_version`, as written.
    pub skipped_version: Option<String>,
}

/// The keys of the `[updates]` table.
const CHECK_ON_STARTUP: &str = "check_on_startup";
const SKIPPED_VERSION: &str = "skipped_version";

/// Why the `[updates]` table could not be read or written.
#[derive(Debug, thiserror::Error)]
pub enum PrefsError {
    #[error("{path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("{path} is not valid TOML: {message}")]
    Parse { path: PathBuf, message: String },
    #[error("{path}: `updates` is not a table")]
    NotATable { path: PathBuf },
}

/// The `[updates]` table of `text` (a whole global config file). Values of
/// the wrong type read as absent.
///
/// # Errors
///
/// The TOML message when `text` does not parse.
pub fn parse_prefs(text: &str) -> Result<UpdatePrefs, String> {
    let doc: toml_edit::DocumentMut = text
        .parse()
        .map_err(|e: toml_edit::TomlError| e.message().to_string())?;
    let table = doc
        .get(mbr_core::config::UPDATES_TABLE)
        .and_then(toml_edit::Item::as_table_like);
    Ok(UpdatePrefs {
        check_on_startup: table
            .and_then(|t| t.get(CHECK_ON_STARTUP))
            .and_then(toml_edit::Item::as_bool),
        skipped_version: table
            .and_then(|t| t.get(SKIPPED_VERSION))
            .and_then(toml_edit::Item::as_str)
            .map(str::to_string),
    })
}

/// The `[updates]` table of the file at `path`: empty when the file does not
/// exist.
///
/// # Errors
///
/// An unreadable or unparsable file. (The configuration read has already
/// refused an unparsable global file by then, so this is rare.)
pub fn read_prefs(path: &Path) -> Result<UpdatePrefs, PrefsError> {
    match std::fs::read_to_string(path) {
        Ok(text) => parse_prefs(&text).map_err(|message| PrefsError::Parse {
            path: path.to_path_buf(),
            message,
        }),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(UpdatePrefs::default()),
        Err(source) => Err(PrefsError::Io {
            path: path.to_path_buf(),
            source,
        }),
    }
}

/// One change to the `[updates]` table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PrefChange {
    CheckOnStartup(bool),
    SkippedVersion(String),
}

/// `text` (a whole global config file) with `change` applied to its
/// `[updates]` table, everything else — comments, order, other keys —
/// exactly as it was. An absent table is added at the end.
///
/// # Errors
///
/// `Err(None)` when `updates` exists but is not a table (nothing is
/// overwritten); `Err(Some(message))` when `text` does not parse.
pub fn apply_pref_change(text: &str, change: &PrefChange) -> Result<String, Option<String>> {
    let mut doc: toml_edit::DocumentMut = text
        .parse()
        .map_err(|e: toml_edit::TomlError| Some(e.message().to_string()))?;
    let table = doc
        .entry(mbr_core::config::UPDATES_TABLE)
        .or_insert_with(toml_edit::table)
        .as_table_like_mut()
        .ok_or(None)?;
    let (key, value) = match change {
        PrefChange::CheckOnStartup(on) => (CHECK_ON_STARTUP, toml_edit::value(*on)),
        PrefChange::SkippedVersion(version) => {
            (SKIPPED_VERSION, toml_edit::value(version.as_str()))
        }
    };
    match table.get_mut(key) {
        // Keeps the key's own decoration (a trailing comment).
        Some(existing) if existing.is_value() => {
            let decor = existing.as_value().map(|v| v.decor().clone());
            *existing = value;
            if let (Some(decor), Some(v)) = (decor, existing.as_value_mut()) {
                *v.decor_mut() = decor;
            }
        }
        _ => {
            table.insert(key, value);
        }
    }
    Ok(doc.to_string())
}

/// Applies `change` to the file at `path`: read (absent = empty), edited with
/// [`apply_pref_change`], written atomically, its folder created if needed.
///
/// # Errors
///
/// A file that cannot be read, parsed, or written; nothing is written then.
pub fn write_pref(path: &Path, change: &PrefChange) -> Result<(), PrefsError> {
    let io_error = |source| PrefsError::Io {
        path: path.to_path_buf(),
        source,
    };
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(io_error(e)),
    };
    let edited = apply_pref_change(&text, change).map_err(|message| match message {
        Some(message) => PrefsError::Parse {
            path: path.to_path_buf(),
            message,
        },
        None => PrefsError::NotATable {
            path: path.to_path_buf(),
        },
    })?;
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent).map_err(io_error)?;
    }
    mbr_core::vault::atomic_write(path, edited.as_bytes()).map_err(io_error)
}

/// Which mode is asking.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// The GUI window: may ask.
    Gui,
    /// `mbr -s`: never asks.
    Server,
}

/// What a launch does about updates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StartupAction {
    Nothing,
    /// Ask whether to check at startup (GUI, not answered yet).
    Ask,
    /// Check in the background.
    Check,
}

/// What a launch in `mode` does: nothing when the channel cannot check or
/// there is no global file to keep the answer in (`--no-global-config`,
/// `MBR_GLOBAL_CONFIG=off`); else check when the answer is yes, and in the
/// GUI ask when there is none.
pub fn startup_action(
    mode: Mode,
    channel: Channel,
    has_prefs_file: bool,
    check_on_startup: Option<bool>,
) -> StartupAction {
    if !channel.can_check() || !has_prefs_file {
        return StartupAction::Nothing;
    }
    match (check_on_startup, mode) {
        (Some(true), _) => StartupAction::Check,
        (None, Mode::Gui) => StartupAction::Ask,
        _ => StartupAction::Nothing,
    }
}

/// This process's update setup: the channel and where the answers live.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateEnv {
    pub channel: Channel,
    /// The global config file (`None`: no global layer).
    pub prefs_path: Option<PathBuf>,
}

impl UpdateEnv {
    /// The real setup: [`install_channel`] and
    /// [`mbr_core::global_config::global_config_path`].
    pub fn detect() -> Self {
        Self {
            channel: install_channel(),
            prefs_path: mbr_core::global_config::global_config_path(),
        }
    }

    /// The answers, empty when there is no file (or it cannot be read; the
    /// reason is logged at DEBUG).
    pub fn prefs(&self) -> UpdatePrefs {
        self.prefs_path
            .as_deref()
            .map(|path| {
                read_prefs(path).unwrap_or_else(|e| {
                    tracing::debug!("Update check: cannot read preferences: {e}");
                    UpdatePrefs::default()
                })
            })
            .unwrap_or_default()
    }

    /// [`startup_action`] for this process in `mode`.
    pub fn startup_action(&self, mode: Mode) -> StartupAction {
        startup_action(
            mode,
            self.channel,
            self.prefs_path.is_some(),
            self.prefs().check_on_startup,
        )
    }

    /// Writes `change`, logging (WARN) instead of failing.
    pub fn write(&self, change: &PrefChange) {
        let Some(path) = self.prefs_path.as_deref() else {
            tracing::debug!("Update check: no global config file to remember {change:?} in");
            return;
        };
        match write_pref(path, change) {
            Ok(()) => tracing::debug!("Update check: wrote {change:?} to {}", path.display()),
            Err(e) => tracing::warn!("Could not save the update-check setting: {e}"),
        }
    }
}

/// `mbr -s`: when the global file says `check_on_startup = true`, checks in
/// the background and prints one line if a newer, unskipped version exists.
/// Never asks and never writes. Must be called inside a tokio runtime.
pub fn spawn_server_check() {
    tokio::spawn(async {
        let env = tokio::task::spawn_blocking(UpdateEnv::detect).await;
        let Ok(env) = env else { return };
        if env.startup_action(Mode::Server) != StartupAction::Check {
            return;
        }
        let skipped = env.prefs().skipped_version;
        match latest_release().await {
            Ok(release) => {
                if let Verdict::Available(release) =
                    evaluate(&current_version(), release, skipped.as_deref())
                {
                    println!("{}", server_line(CURRENT_VERSION, &release));
                }
            }
            Err(e) => tracing::debug!("Update check failed: {e}"),
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn v(text: &str) -> Version {
        parse_version(text).unwrap()
    }

    #[test]
    fn channel_detection() {
        let cargo = Path::new("/home/me/.cargo");
        let cases = [
            ("/nix/store/abc-mbr/bin/mbr", false, Channel::Nix),
            (
                "/Applications/MBR.app/Contents/MacOS/mbr",
                true,
                Channel::Homebrew,
            ),
            (
                "/Applications/MBR.app/Contents/MacOS/mbr",
                false,
                Channel::Packaged,
            ),
            ("/home/me/.cargo/bin/mbr", false, Channel::Cargo),
            ("/home/me/.cargo/bin/mbr", true, Channel::Cargo),
            ("/usr/local/bin/mbr", true, Channel::Packaged),
            ("", false, Channel::Packaged),
        ];
        for (exe, cask, expected) in cases {
            assert_eq!(
                channel_for(Path::new(exe), Some(cargo), cask, false),
                expected,
                "{exe} cask={cask}"
            );
        }
        assert_eq!(
            channel_for(Path::new("/opt/mbr"), None, false, false),
            Channel::Packaged
        );
        // The env switch beats every location, even the store.
        for exe in ["/nix/store/x/mbr", "/home/me/.cargo/bin/mbr", "/opt/mbr"] {
            assert_eq!(
                channel_for(Path::new(exe), Some(cargo), true, true),
                Channel::Disabled
            );
        }
    }

    #[test]
    fn only_checkable_channels_check() {
        assert!(Channel::Homebrew.can_check());
        assert!(Channel::Cargo.can_check());
        assert!(Channel::Packaged.can_check());
        assert!(!Channel::Nix.can_check());
        assert!(!Channel::Disabled.can_check());
        assert!(Channel::Homebrew.upgrade_hint().unwrap().contains("brew"));
        assert!(
            Channel::Cargo
                .upgrade_hint()
                .unwrap()
                .contains("cargo install")
        );
        assert_eq!(Channel::Packaged.upgrade_hint(), None);
    }

    #[test]
    fn version_compare_and_skip() {
        assert_eq!(parse_version(" v0.9.2 "), Some(v("0.9.2")));
        assert_eq!(parse_version("nope"), None);
        assert!(is_newer(&v("0.9.0"), &v("0.9.1")));
        assert!(!is_newer(&v("0.9.1"), &v("0.9.1")));
        assert!(!is_newer(&v("0.9.1"), &v("0.9.0")));
        assert!(!is_newer(&v("0.9.0"), &v("0.10.0-rc.1")), "prerelease");
        assert!(is_newer(&v("0.9.0-rc.1"), &v("0.9.0")));
        assert!(is_skipped(&v("0.9.2"), Some("0.9.2")));
        assert!(is_skipped(&v("0.9.2"), Some("v0.9.3")));
        assert!(!is_skipped(&v("0.9.3"), Some("0.9.2")));
        assert!(!is_skipped(&v("0.9.3"), Some("garbage")));
        assert!(!is_skipped(&v("0.9.3"), None));
    }

    #[test]
    fn evaluate_honours_skip_only_when_given() {
        let release = Release {
            tag: "0.9.2".into(),
            version: Some(v("0.9.2")),
            url: LATEST_RELEASE_PAGE.into(),
        };
        let current = v("0.9.1");
        assert_eq!(
            evaluate(&current, release.clone(), None),
            Verdict::Available(release.clone())
        );
        assert_eq!(
            evaluate(&current, release.clone(), Some("0.9.2")),
            Verdict::Skipped(release.clone())
        );
        assert_eq!(
            evaluate(&v("0.9.2"), release.clone(), None),
            Verdict::UpToDate
        );
        let not_a_version = Release {
            version: None,
            ..release
        };
        assert_eq!(evaluate(&current, not_a_version, None), Verdict::UpToDate);
    }

    #[test]
    fn release_url_check() {
        assert!(release_url_ok(
            "https://github.com/zmre/mbr-markdown-browser/releases/tag/v0.9.2"
        ));
        assert!(release_url_ok(LATEST_RELEASE_PAGE));
        for bad in [
            "https://github.com/zmre/mbr-markdown-browser/releases/",
            "https://github.com/zmre/mbr-markdown-browser/releases.evil/x",
            "https://github.com/evil/mbr-markdown-browser/releases/tag/v1",
            "http://github.com/zmre/mbr-markdown-browser/releases/tag/v1",
            "https://github.com/zmre/mbr-markdown-browser/releases/../../evil",
            "https://github.com/zmre/mbr-markdown-browser/releases/tag/v1?x=1",
            "https://github.com/zmre/mbr-markdown-browser/releases/tag/v1#x",
            "https://github.com/zmre/mbr-markdown-browser/releases/tag/v 1",
            "https://github.com/zmre/mbr-markdown-browser/releases/tag\\v1",
            "javascript:alert(1)",
        ] {
            assert!(!release_url_ok(bad), "{bad}");
        }
    }

    #[test]
    fn release_parse() {
        let body = br#"{"tag_name":"v0.9.2","html_url":"https://github.com/zmre/mbr-markdown-browser/releases/tag/v0.9.2","prerelease":false,"draft":false}"#;
        let release = parse_release(body).unwrap();
        assert_eq!(release.tag, "0.9.2");
        assert_eq!(release.version, Some(v("0.9.2")));
        assert!(release.url.ends_with("/tag/v0.9.2"));

        let evil = br#"{"tag_name":"v1.0.0","html_url":"https://evil.example/"}"#;
        assert_eq!(parse_release(evil).unwrap().url, LATEST_RELEASE_PAGE);

        let pre = br#"{"tag_name":"v1.0.0-rc.1","prerelease":true}"#;
        assert_eq!(parse_release(pre).unwrap().version, None);

        let flagged = br#"{"tag_name":"v1.0.0","prerelease":true}"#;
        assert_eq!(parse_release(flagged).unwrap().version, None);

        assert!(parse_release(b"not json").is_err());
        assert!(parse_release(br#"{"tag_name":""}"#).is_err());
        assert!(parse_release(br#"{"tag_name":"v\u0007"}"#).is_err());
        let long = format!(r#"{{"tag_name":"{}"}}"#, "1".repeat(65));
        assert!(parse_release(long.as_bytes()).is_err());
    }

    #[test]
    fn server_line_format() {
        let release = Release {
            tag: "0.9.2".into(),
            version: Some(v("0.9.2")),
            url: "https://github.com/zmre/mbr-markdown-browser/releases/tag/v0.9.2".into(),
        };
        assert_eq!(
            server_line("0.9.1", &release),
            "mbr 0.9.2 is available (you have 0.9.1): https://github.com/zmre/mbr-markdown-browser/releases/tag/v0.9.2"
        );
    }

    #[test]
    fn prefs_parse() {
        assert_eq!(parse_prefs("").unwrap(), UpdatePrefs::default());
        assert_eq!(
            parse_prefs("[updates]\ncheck_on_startup = true\nskipped_version = \"0.9.2\"\n")
                .unwrap(),
            UpdatePrefs {
                check_on_startup: Some(true),
                skipped_version: Some("0.9.2".into()),
            }
        );
        assert_eq!(
            parse_prefs("updates = { check_on_startup = false }\n")
                .unwrap()
                .check_on_startup,
            Some(false)
        );
        // Wrong types read as not answered.
        assert_eq!(
            parse_prefs("[updates]\ncheck_on_startup = \"yes\"\n").unwrap(),
            UpdatePrefs::default()
        );
        assert_eq!(
            parse_prefs("updates = 3\n").unwrap(),
            UpdatePrefs::default()
        );
        assert!(parse_prefs("[updates\n").is_err());
    }

    #[test]
    fn pref_change_preserves_comments_and_other_keys() {
        let text = "# my mbr settings\ntheme = \"amber\" # warm\n\n[updates]\n# asked once\ncheck_on_startup = false # for now\n\n[pdf]\npaper = \"a4\"\n";
        let edited = apply_pref_change(text, &PrefChange::CheckOnStartup(true)).unwrap();
        assert_eq!(
            edited,
            "# my mbr settings\ntheme = \"amber\" # warm\n\n[updates]\n# asked once\ncheck_on_startup = true # for now\n\n[pdf]\npaper = \"a4\"\n"
        );
        let edited =
            apply_pref_change(&edited, &PrefChange::SkippedVersion("0.9.2".into())).unwrap();
        assert!(edited.starts_with("# my mbr settings\ntheme = \"amber\" # warm\n"));
        assert!(edited.contains("[pdf]\npaper = \"a4\"\n"));
        assert_eq!(
            parse_prefs(&edited).unwrap(),
            UpdatePrefs {
                check_on_startup: Some(true),
                skipped_version: Some("0.9.2".into()),
            }
        );
    }

    #[test]
    fn pref_change_adds_a_table_to_a_file_without_one() {
        let edited =
            apply_pref_change("theme = \"blue\"\n", &PrefChange::CheckOnStartup(false)).unwrap();
        assert!(edited.starts_with("theme = \"blue\"\n"));
        assert_eq!(parse_prefs(&edited).unwrap().check_on_startup, Some(false));
        let edited = apply_pref_change("", &PrefChange::CheckOnStartup(true)).unwrap();
        assert_eq!(edited, "[updates]\ncheck_on_startup = true\n");
        // The result is still a configuration file mbr reads.
        let edited =
            apply_pref_change("theme = \"blue\"\n", &PrefChange::CheckOnStartup(true)).unwrap();
        assert!(edited.parse::<toml_edit::DocumentMut>().is_ok());
    }

    #[test]
    fn pref_change_never_overwrites_what_it_cannot_read() {
        assert_eq!(
            apply_pref_change("updates = 3\n", &PrefChange::CheckOnStartup(true)),
            Err(None)
        );
        assert!(matches!(
            apply_pref_change("[updates\n", &PrefChange::CheckOnStartup(true)),
            Err(Some(_))
        ));
    }

    #[test]
    fn write_pref_creates_the_folder_and_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested/mbr/config.toml");
        assert_eq!(read_prefs(&path).unwrap(), UpdatePrefs::default());
        write_pref(&path, &PrefChange::CheckOnStartup(true)).unwrap();
        write_pref(&path, &PrefChange::SkippedVersion("1.2.3".into())).unwrap();
        assert_eq!(
            read_prefs(&path).unwrap(),
            UpdatePrefs {
                check_on_startup: Some(true),
                skipped_version: Some("1.2.3".into()),
            }
        );
        // A broken file is left alone.
        std::fs::write(&path, "[updates\n").unwrap();
        assert!(write_pref(&path, &PrefChange::CheckOnStartup(false)).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "[updates\n");
    }

    #[test]
    fn startup_actions() {
        use Channel::*;
        use Mode::*;
        use StartupAction::*;
        let cases = [
            (Gui, Packaged, true, None, Ask),
            (Gui, Packaged, true, Some(true), Check),
            (Gui, Packaged, true, Some(false), Nothing),
            (Server, Packaged, true, None, Nothing),
            (Server, Homebrew, true, Some(true), Check),
            (Server, Cargo, true, Some(false), Nothing),
            (Gui, Nix, true, None, Nothing),
            (Gui, Nix, true, Some(true), Nothing),
            (Server, Disabled, true, Some(true), Nothing),
            (Gui, Packaged, false, None, Nothing),
            (Gui, Packaged, false, Some(true), Nothing),
        ];
        for (mode, channel, has_file, answer, expected) in cases {
            assert_eq!(
                startup_action(mode, channel, has_file, answer),
                expected,
                "{mode:?} {channel:?} file={has_file} {answer:?}"
            );
        }
    }

    fn version_strategy() -> impl Strategy<Value = Version> {
        (
            0u64..20,
            0u64..20,
            0u64..20,
            proptest::option::of("[a-z]{1,4}(\\.[1-9])?"),
        )
            .prop_map(|(major, minor, patch, pre)| {
                let mut version = Version::new(major, minor, patch);
                if let Some(pre) = pre {
                    version.pre = semver::Prerelease::new(&pre).unwrap();
                }
                version
            })
    }

    proptest! {
        /// Never newer than itself; never both ways; a prerelease is never
        /// newer; a newer version is always semver-greater.
        #[test]
        fn is_newer_is_a_strict_order_on_releases(a in version_strategy(), b in version_strategy()) {
            prop_assert!(!is_newer(&a, &a));
            prop_assert!(!(is_newer(&a, &b) && is_newer(&b, &a)));
            if is_newer(&a, &b) {
                prop_assert!(b > a);
                prop_assert!(b.pre.is_empty());
            }
        }

        /// Skipping a version skips it and everything older, nothing newer.
        #[test]
        fn skip_covers_exactly_what_is_not_newer(a in version_strategy(), b in version_strategy()) {
            prop_assert_eq!(is_skipped(&a, Some(&b.to_string())), a <= b);
        }

        /// Whatever follows the prefix, an accepted URL starts with it and
        /// carries no query, fragment, traversal or whitespace.
        #[test]
        fn accepted_urls_stay_under_the_releases_prefix(rest in "\\PC{0,40}") {
            let url = format!("{RELEASES_PREFIX}{rest}");
            if release_url_ok(&url) {
                prop_assert!(!rest.is_empty());
                prop_assert!(!rest.contains(".."));
                prop_assert!(!rest.contains(['?', '#', '\\', ' ']));
            }
        }

        /// No other prefix is ever accepted.
        #[test]
        fn other_prefixes_are_refused(url in "https?://[a-z./-]{0,60}") {
            if release_url_ok(&url) {
                prop_assert!(url.starts_with(RELEASES_PREFIX));
            }
        }

        /// A preference change parses back to what was written.
        #[test]
        fn pref_change_round_trips(on in any::<bool>(), version in "[0-9]{1,2}\\.[0-9]{1,2}\\.[0-9]{1,2}") {
            let text = apply_pref_change("theme = \"x\"\n", &PrefChange::CheckOnStartup(on)).unwrap();
            let text = apply_pref_change(&text, &PrefChange::SkippedVersion(version.clone())).unwrap();
            let prefs = parse_prefs(&text).unwrap();
            prop_assert_eq!(prefs.check_on_startup, Some(on));
            prop_assert_eq!(prefs.skipped_version, Some(version));
            prop_assert!(text.starts_with("theme = \"x\"\n"));
        }
    }
}
