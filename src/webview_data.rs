//! Where the webview keeps its profile (cookies, `localStorage`, caches).
//!
//! Only Windows needs a choice. With no data folder, WebView2 puts its
//! profile beside the executable (`<exe dir>\mbr.exe.WebView2`), and creating
//! the webview fails with `E_ACCESSDENIED` wherever that folder is not
//! writable — `Program Files`, a read-only share, an unzipped download in a
//! protected location. So on Windows every webview in the process uses a
//! per-user folder, [`windows_data_dir`]: `%LOCALAPPDATA%\mbr\WebView2`.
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

/// The folder a webview's storage uses on Windows: `requested` as given (a
/// host's choice), else mbr's own, [`windows_data_dir`].
#[cfg(any(windows, test))]
fn chosen_data_dir(
    requested: Option<&Path>,
    local_app_data: Option<&std::ffi::OsStr>,
    temp_dir: &Path,
) -> PathBuf {
    requested.map_or_else(
        || windows_data_dir(local_app_data, temp_dir),
        Path::to_path_buf,
    )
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
    /// view, `ExportViewOptions::with_webview_data_dir`), else mbr's own.
    /// Resolves (and creates) the folder on Windows; creation failing is only
    /// logged: WebView2 tries again itself, and its error (which names the
    /// folder, see [`Self::data_dir`]) says why. Elsewhere `data_dir` is
    /// ignored: WKWebView has no data folder, and handing one to WebKitGTK
    /// would give the view a separate profile from the platform default.
    pub(crate) fn with_data_dir(data_dir: Option<&Path>) -> Self {
        #[cfg(windows)]
        {
            let dir = chosen_data_dir(
                data_dir,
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
                Some(local.as_os_str()),
                &std::env::temp_dir()
            ),
            requested
        );
    }

    #[test]
    fn no_requested_data_dir_is_mbrs_own() {
        let local = std::env::temp_dir().join("Local");
        let temp = std::env::temp_dir().join("t");
        assert_eq!(
            chosen_data_dir(None, Some(local.as_os_str()), &temp),
            windows_data_dir(Some(local.as_os_str()), &temp)
        );
    }
}
