//! Where the webview keeps its profile (cookies, `localStorage`, caches).
//!
//! Only Windows needs a choice. With no data folder, WebView2 puts its
//! profile beside the executable (`<exe dir>\mbr.exe.WebView2`), and creating
//! the webview fails with `E_ACCESSDENIED` wherever that folder is not
//! writable — `Program Files`, a read-only share, an unzipped download in a
//! protected location. So on Windows every webview in the process uses a
//! per-user folder, [`windows_data_dir`]: `%LOCALAPPDATA%\mbr\WebView2`.
//!
//! **Portable copies.** A folder named `data` beside `mbr.exe` (the release
//! zip ships one) makes the copy portable: the profile goes to
//! `<exe dir>\data\WebView2` instead, so review notes and other browser
//! data travel with the folder. Only when that folder can be written —
//! [`portable_data_dir`] creates it and a probe file first; a `data` folder
//! in a read-only place falls back to the per-user folder with a warning
//! rather than failing as described above. The order is
//! [`chosen_data_dir`]'s: a host's folder, the portable one, the per-user one.
//!
//! **One folder, one set of options.** WebView2 refuses to create a second
//! environment on a folder an environment with *different*
//! `CoreWebView2EnvironmentOptions` is using, in this process or another. The
//! GUI window, Save as PDF…'s hidden export view and `mbr --pdf` all build
//! their webviews through [`WebViewStorage::builder`] and set none of the
//! options wry folds into the environment (autoplay, proxy, extra browser
//! arguments, extensions, scroll-bar style), so they share it. Keep it that
//! way: an environment option set on one of them must be set on all.
//!
//! **A host application may choose the export view's folder.** A program
//! that links mbr and runs `pdf_export::ExportSession` on its own loop can
//! name a folder with `ExportViewOptions::with_webview_data_dir` (its own app
//! folder, or the one its own webviews use). Sharing one with its own
//! webviews works only if those set no environment option either; see that
//! method.
//!
//! macOS and Linux are unchanged: their builders are plain
//! [`WebViewBuilder::new`] (WKWebView's and WebKitGTK's own defaults).

use std::path::{Path, PathBuf};

use wry::WebViewBuilder;

/// The folder under `%LOCALAPPDATA%` (or the temp folder) that holds mbr's
/// WebView2 profile.
#[cfg(any(windows, test))]
const APP_FOLDER: &str = "mbr";

/// WebView2's profile folder for `local_app_data` (the `LOCALAPPDATA`
/// variable): `<local_app_data>\mbr\WebView2`. Without a usable value (unset,
/// empty or relative — a relative folder would follow the working
/// directory), `<temp_dir>\mbr\WebView2`: a profile that may be cleaned away
/// beats a window that cannot open.
#[cfg(any(windows, test))]
pub(crate) fn windows_data_dir(
    local_app_data: Option<&std::ffi::OsStr>,
    temp_dir: &Path,
) -> PathBuf {
    local_app_data
        .map(Path::new)
        .filter(|dir| dir.is_absolute())
        .unwrap_or(temp_dir)
        .join(APP_FOLDER)
        .join("WebView2")
}

/// The folder beside the executable whose presence makes a copy portable.
/// Shared with the global config file's location
/// (`mbr_core::global_config`): a portable copy keeps its `config.toml` there
/// too.
#[cfg(any(windows, test))]
const PORTABLE_FOLDER: &str = mbr_core::global_config::PORTABLE_DATA_FOLDER;

/// The folder a webview's storage uses on Windows: `requested` as given (a
/// host's choice), else `portable` (a usable [`portable_data_dir`]), else
/// mbr's per-user folder, [`windows_data_dir`].
#[cfg(any(windows, test))]
fn chosen_data_dir(
    requested: Option<&Path>,
    portable: Option<&Path>,
    local_app_data: Option<&std::ffi::OsStr>,
    temp_dir: &Path,
) -> PathBuf {
    requested.or(portable).map_or_else(
        || windows_data_dir(local_app_data, temp_dir),
        Path::to_path_buf,
    )
}

/// A portable copy's profile folder, `<exe_dir>\data\WebView2`, when
/// `<exe_dir>\data` exists and the profile folder can be written (created,
/// and a probe file made and removed in it). `None` without a `data` folder
/// (an installed copy: nothing to say), and `None` with a warning naming the
/// folder when it cannot be written, so the caller falls back to the
/// per-user folder instead of a webview that fails with `E_ACCESSDENIED`.
///
/// `exe_dir` is used as given, not canonicalized: the executable's path is
/// already absolute, and canonicalizing on Windows adds a `\\?\` prefix
/// WebView2 has no use for.
#[cfg(any(windows, test))]
fn portable_data_dir(exe_dir: &Path) -> Option<PathBuf> {
    let data = exe_dir.join(PORTABLE_FOLDER);
    if !data.is_dir() {
        return None;
    }
    let dir = data.join("WebView2");
    match probe_writable(&dir) {
        Ok(()) => {
            tracing::info!("Portable mode: browser data is kept in {}", dir.display());
            Some(dir)
        }
        Err(e) => {
            tracing::warn!(
                "Found {} beside mbr, but cannot write to {} ({e}); keeping browser \
                 data in the per-user folder instead",
                data.display(),
                dir.display()
            );
            None
        }
    }
}

/// [`portable_data_dir`] beside this process's executable, decided once per
/// process (one probe, one log line), so every webview agrees on the folder.
#[cfg(windows)]
fn process_portable_data_dir() -> Option<&'static Path> {
    static PORTABLE: std::sync::OnceLock<Option<PathBuf>> = std::sync::OnceLock::new();
    PORTABLE
        .get_or_init(|| {
            std::env::current_exe()
                .ok()
                .and_then(|exe| exe.parent().and_then(portable_data_dir))
        })
        .as_deref()
}

/// Creates `dir` (and its parents) and a uniquely named file in it, then
/// removes the file: whether WebView2 could keep its profile there.
#[cfg(any(windows, test))]
fn probe_writable(dir: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    let (probe, file) = mbr_core::vault::create_unique_temp_file(dir, "write-probe")?;
    drop(file);
    std::fs::remove_file(probe)
}

/// Whether an answer from WebView2's
/// `GetAvailableCoreWebView2BrowserVersionString` (`wry::webview_version`)
/// means a runtime is installed: a version string. Without one the loader
/// answers an error (`ERROR_FILE_NOT_FOUND`) or, in older loaders, success
/// with no string.
#[cfg(any(windows, test))]
fn runtime_found<E: std::fmt::Display>(version: Result<String, E>) -> bool {
    match version {
        Ok(version) if !version.trim().is_empty() => {
            tracing::debug!("WebView2 Runtime {version}");
            true
        }
        Ok(_) => false,
        Err(e) => {
            tracing::debug!("No WebView2 Runtime: {e}");
            false
        }
    }
}

/// Whether this platform's webview can be created at all. On Windows, whether
/// the Microsoft Edge WebView2 Runtime is installed (a registry lookup, no
/// webview made); elsewhere the webview is part of the system: always.
pub(crate) fn webview_runtime_available() -> bool {
    #[cfg(windows)]
    {
        runtime_found(wry::webview_version())
    }
    #[cfg(not(windows))]
    {
        true
    }
}

/// The data folder every webview in this process uses (Windows), or nothing
/// (elsewhere). Build each webview with [`WebViewStorage::builder`] and keep
/// the storage alive until it is built.
pub(crate) struct WebViewStorage {
    #[cfg(windows)]
    context: wry::WebContext,
}

impl WebViewStorage {
    /// mbr's own data folder, [`windows_data_dir`].
    pub(crate) fn new() -> Self {
        Self::with_data_dir(None)
    }

    /// `data_dir` when given (a host application's choice for the PDF export
    /// view, `ExportViewOptions::with_webview_data_dir`), else mbr's own
    /// (portable or per-user, see [`chosen_data_dir`]).
    /// Resolves (and creates) the folder on Windows; creation failing is only
    /// logged: WebView2 tries again itself, and its error (which names the
    /// folder, see [`Self::data_dir`]) says why. Elsewhere `data_dir` is
    /// ignored: WKWebView has no data folder, and handing one to WebKitGTK
    /// would give the view a separate profile from the platform default.
    pub(crate) fn with_data_dir(data_dir: Option<&Path>) -> Self {
        #[cfg(windows)]
        {
            // The portable folder is probed only when no folder was named.
            let portable = data_dir.is_none().then(process_portable_data_dir).flatten();
            let dir = chosen_data_dir(
                data_dir,
                portable,
                std::env::var_os("LOCALAPPDATA").as_deref(),
                &std::env::temp_dir(),
            );
            if let Err(e) = std::fs::create_dir_all(&dir) {
                tracing::warn!(
                    "Could not create the WebView2 data folder {}: {e}",
                    dir.display()
                );
            }
            Self {
                context: wry::WebContext::new(Some(dir)),
            }
        }
        #[cfg(not(windows))]
        {
            let _ = data_dir;
            Self {}
        }
    }

    /// A builder for a webview that uses this storage.
    pub(crate) fn builder(&mut self) -> WebViewBuilder<'_> {
        #[cfg(windows)]
        {
            WebViewBuilder::new_with_web_context(&mut self.context)
        }
        #[cfg(not(windows))]
        {
            WebViewBuilder::new()
        }
    }

    /// The data folder, for a webview creation error to name (`None` where
    /// mbr chooses none: macOS, Linux).
    pub(crate) fn data_dir(&self) -> Option<PathBuf> {
        #[cfg(windows)]
        {
            self.context.data_directory().map(Path::to_path_buf)
        }
        #[cfg(not(windows))]
        {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsStr;

    #[test]
    fn data_dir_is_under_local_app_data() {
        let local = std::env::temp_dir().join("Users").join("me").join("Local");
        let temp = std::env::temp_dir().join("elsewhere");
        assert_eq!(
            windows_data_dir(Some(local.as_os_str()), &temp),
            local.join("mbr").join("WebView2")
        );
    }

    #[test]
    fn data_dir_falls_back_to_temp_without_a_usable_value() {
        let temp = std::env::temp_dir().join("t");
        let expected = temp.join("mbr").join("WebView2");
        assert_eq!(windows_data_dir(None, &temp), expected);
        assert_eq!(windows_data_dir(Some(OsStr::new("")), &temp), expected);
        assert_eq!(
            windows_data_dir(Some(OsStr::new("relative\\Local")), &temp),
            expected
        );
    }

    #[test]
    fn a_requested_data_dir_is_used_as_given() {
        let requested = std::env::temp_dir().join("Host App").join("WebView2");
        let local = std::env::temp_dir().join("Local");
        assert_eq!(
            chosen_data_dir(
                Some(&requested),
                None,
                Some(local.as_os_str()),
                &std::env::temp_dir()
            ),
            requested
        );
    }

    #[test]
    fn a_requested_data_dir_beats_the_portable_one() {
        let requested = std::env::temp_dir().join("Host App").join("WebView2");
        let portable = std::env::temp_dir()
            .join("mbr")
            .join("data")
            .join("WebView2");
        let local = std::env::temp_dir().join("Local");
        assert_eq!(
            chosen_data_dir(
                Some(&requested),
                Some(&portable),
                Some(local.as_os_str()),
                &std::env::temp_dir()
            ),
            requested
        );
    }

    #[test]
    fn a_portable_data_dir_beats_local_app_data() {
        let portable = std::env::temp_dir()
            .join("mbr")
            .join("data")
            .join("WebView2");
        let local = std::env::temp_dir().join("Local");
        assert_eq!(
            chosen_data_dir(
                None,
                Some(&portable),
                Some(local.as_os_str()),
                &std::env::temp_dir()
            ),
            portable
        );
    }

    #[test]
    fn no_requested_data_dir_is_mbrs_own() {
        let local = std::env::temp_dir().join("Local");
        let temp = std::env::temp_dir().join("t");
        assert_eq!(
            chosen_data_dir(None, None, Some(local.as_os_str()), &temp),
            windows_data_dir(Some(local.as_os_str()), &temp)
        );
        assert_eq!(
            chosen_data_dir(None, None, None, &temp),
            temp.join("mbr").join("WebView2")
        );
    }

    #[test]
    fn a_version_string_means_the_runtime_is_installed() {
        assert!(runtime_found::<String>(Ok("131.0.2903.70".to_owned())));
    }

    #[test]
    fn no_version_means_no_runtime() {
        assert!(!runtime_found(Err(
            "The system cannot find the file specified."
        )));
        assert!(!runtime_found::<String>(Ok(String::new())));
        assert!(!runtime_found::<String>(Ok("  ".to_owned())));
    }

    #[cfg(not(windows))]
    #[test]
    fn the_system_webview_is_always_available() {
        assert!(webview_runtime_available());
    }

    #[test]
    fn no_data_folder_means_not_portable() {
        let exe_dir = tempfile::tempdir().expect("tempdir");
        assert_eq!(portable_data_dir(exe_dir.path()), None);
        // Nothing was created beside the executable.
        assert!(!exe_dir.path().join(PORTABLE_FOLDER).exists());
    }

    #[test]
    fn a_data_file_is_not_a_data_folder() {
        let exe_dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(exe_dir.path().join(PORTABLE_FOLDER), b"").expect("write");
        assert_eq!(portable_data_dir(exe_dir.path()), None);
    }

    #[test]
    fn a_writable_data_folder_holds_the_profile() {
        let exe_dir = tempfile::tempdir().expect("tempdir");
        let data = exe_dir.path().join(PORTABLE_FOLDER);
        std::fs::create_dir(&data).expect("mkdir");
        let expected = data.join("WebView2");
        assert_eq!(portable_data_dir(exe_dir.path()), Some(expected.clone()));
        // Created, and the probe left nothing behind.
        assert_eq!(std::fs::read_dir(&expected).expect("read_dir").count(), 0);
    }

    /// A `data` folder that cannot be written (an unzipped copy in Program
    /// Files) is not used: the per-user folder is, as before portable mode.
    #[cfg(unix)]
    #[test]
    fn a_read_only_data_folder_is_not_used() {
        use std::os::unix::fs::PermissionsExt;
        let exe_dir = tempfile::tempdir().expect("tempdir");
        let data = exe_dir.path().join(PORTABLE_FOLDER);
        std::fs::create_dir(&data).expect("mkdir");
        std::fs::set_permissions(&data, std::fs::Permissions::from_mode(0o555)).expect("chmod");
        // Root ignores permissions; the refusal cannot be observed then.
        let writable_anyway = probe_writable(&data.join("probe-as-root")).is_ok();
        let found = portable_data_dir(exe_dir.path());
        std::fs::set_permissions(&data, std::fs::Permissions::from_mode(0o755))
            .expect("chmod back");
        if !writable_anyway {
            assert_eq!(found, None);
        }
    }
}
