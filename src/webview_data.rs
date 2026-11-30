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
//! macOS and Linux are unchanged: their builders are plain
//! [`WebViewBuilder::new`] (WKWebView's and WebKitGTK's own defaults).

#[cfg(any(windows, test))]
use std::path::Path;
use std::path::PathBuf;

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

/// The data folder every webview in this process uses (Windows), or nothing
/// (elsewhere). Build each webview with [`WebViewStorage::builder`] and keep
/// the storage alive until it is built.
pub(crate) struct WebViewStorage {
    #[cfg(windows)]
    context: wry::WebContext,
}

impl WebViewStorage {
    /// Resolves (and creates) the data folder. Creation failing is only
    /// logged: WebView2 tries again itself, and its error (which names
    /// the folder, see [`Self::data_dir`]) says why.
    pub(crate) fn new() -> Self {
        #[cfg(windows)]
        {
            let dir = windows_data_dir(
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
}
