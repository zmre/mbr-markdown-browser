//! Error types for the `mbr` application crate.
//!
//! Re-exports every core error ([`mbr_core::errors`]) and the server's
//! [`ServerError`], so `mbr::errors::X` names the same types it did before the
//! workspace split, and adds the GUI-only errors, which need `tao`/`wry`.

pub use mbr_core::errors::*;
#[cfg(feature = "server")]
pub use mbr_server::errors::ServerError;

#[cfg(feature = "gui")]
use thiserror::Error;

/// `" (WebView2 data folder: …)"` for a webview creation error, or nothing
/// when mbr chose no data folder.
#[cfg(feature = "gui")]
fn in_data_folder(dir: Option<&std::path::Path>) -> String {
    dir.map(|dir| format!(" (WebView2 data folder: {})", dir.display()))
        .unwrap_or_default()
}

/// What to tell someone whose Windows has no WebView2 Runtime: the GUI's
/// startup dialog and `mbr --pdf`'s refusal both say it.
pub const WEBVIEW2_MISSING_MESSAGE: &str = "mbr needs the Microsoft Edge WebView2 Runtime, \
     which is not installed on this computer. It comes with Windows 11 and current \
     versions of Windows 10. Install the Evergreen runtime from \
     https://developer.microsoft.com/microsoft-edge/webview2/ (or run the bootstrapper at \
     https://go.microsoft.com/fwlink/p/?LinkId=2124703), then start mbr again.";

/// Errors related to the browser/GUI window.
#[cfg(feature = "gui")]
#[derive(Debug, Error)]
pub enum BrowserError {
    #[error("Failed to create window")]
    WindowCreationFailed(#[source] tao::error::OsError),

    #[error("Failed to create webview{}", in_data_folder(data_dir.as_deref()))]
    WebViewCreationFailed {
        /// The WebView2 data folder it was given (Windows), so an access
        /// error says where; `None` elsewhere.
        data_dir: Option<std::path::PathBuf>,
        #[source]
        source: wry::Error,
    },

    /// Windows without the WebView2 Runtime: found before any window exists.
    #[error("{}", WEBVIEW2_MISSING_MESSAGE)]
    WebView2Missing,

    #[error("Failed to load icon")]
    IconLoadFailed(String),

    #[error("Failed to create icon from RGBA data")]
    IconCreationFailed(#[source] tao::window::BadIcon),

    #[error("Server failed to start for new folder")]
    ServerStartFailed,
}

/// Why handing a URL to the operating system's default handler failed.
///
/// The reason is carried as a `String` rather than the platform error type so
/// this enum stays free of `cfg` noise: the three back ends in
/// [`crate::external_open`] fail with an `NSWorkspace` bool, a Win32 status code
/// and a `glib::Error` respectively, and nothing downstream does more than log.
#[cfg(feature = "gui")]
#[derive(Debug, Error)]
pub enum ExternalOpenError {
    /// The fail-closed refusal: no GUI window is running in this process, so
    /// nothing was handed to the operating system.
    ///
    /// Not a failure to launch — nothing was attempted. Launching applications
    /// is a thing an *interactive window* does on behalf of the person sitting
    /// in front of it. A process answering HTTP has no such person, and must
    /// never be induced to start applications on its host, so
    /// [`crate::external_open::open_external`] refuses before it touches the OS.
    /// The `gui` feature is on by default, so a server-mode process still
    /// *contains* the launcher; this is what keeps it unreachable. The same
    /// rule holds for the one program mbr runs itself, `ledgeline-reporter`
    /// ([`crate::report_update`]).
    #[error(
        "Refusing to open {url}: handing URLs to the operating system is GUI-only, \
         and no GUI window is running in this process"
    )]
    GuiOnly { url: String },

    #[error("The system URL parser rejected {url}")]
    Malformed { url: String },

    #[error("The system refused to open {url}: {reason}")]
    LaunchFailed { url: String, reason: String },
}

/// Why a PDF export (`mbr --pdf`, the GUI's Save as PDF…) did not produce a
/// file. See [`crate::pdf_export`].
///
/// Messages name the cause and the path, because the CLI prints them as they
/// are and the GUI shows them in a dialog.
#[cfg(feature = "gui")]
#[derive(Debug, Error)]
pub enum PdfError {
    /// This platform has no export backend yet.
    #[error("PDF export is not available on {platform} yet")]
    Unsupported { platform: &'static str },

    /// No display to run a webview on (Linux without X11/Wayland).
    #[error("{0}")]
    NoDisplay(String),

    /// Windows without the WebView2 Runtime, which prints the PDF.
    #[error("{}", WEBVIEW2_MISSING_MESSAGE)]
    WebView2Missing,

    #[error("The folder for the PDF does not exist: {}", dir.display())]
    OutputDirMissing { dir: std::path::PathBuf },

    #[error("Not a folder: {}", dir.display())]
    OutputDirNotDirectory { dir: std::path::PathBuf },

    #[error("Cannot write to the folder {}", dir.display())]
    OutputDirNotWritable {
        dir: std::path::PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("Could not start the server for the export: {0}")]
    Server(String),

    /// A URL the export was given to load, or an origin a host allowed it to
    /// navigate to, is not an `http(s)` URL with a host.
    #[error("Not a usable URL for a PDF export ({url}): {reason}")]
    ExportUrl { url: String, reason: String },

    #[error("Could not create the export window")]
    Window(#[source] tao::error::OsError),

    #[error("Could not create the export webview{}", in_data_folder(data_dir.as_deref()))]
    WebView {
        /// As [`BrowserError::WebViewCreationFailed`]'s.
        data_dir: Option<std::path::PathBuf>,
        #[source]
        source: wry::Error,
    },

    /// The page reported that it could not prepare itself for paper.
    /// The note names a page template (`template:`) that cannot be used.
    /// Refused before the export starts: the server would answer its error
    /// page, and printing that would be the wrong document.
    #[error("{0}")]
    PageTemplate(crate::standalone::PageTemplateProblem),

    #[error("The page could not be prepared for export: {message}")]
    PageFailed { message: String },

    #[error("Printing to PDF failed: {message}")]
    PrintFailed { message: String },

    /// The print system reported success but left no file (macOS does this
    /// for a folder that vanished).
    #[error("No PDF was written to {}", path.display())]
    NotWritten { path: std::path::PathBuf },

    #[error("The PDF written to {} is empty", path.display())]
    Empty { path: std::path::PathBuf },

    #[error("The file written to {} is not a PDF", path.display())]
    NotAPdf { path: std::path::PathBuf },

    #[error("Could not move the PDF into place at {}", path.display())]
    Finalize {
        path: std::path::PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("Could not write the PDF to standard output")]
    Stdout(#[source] std::io::Error),
}

#[cfg(feature = "gui")]
impl PdfError {
    /// Refused before the export started — no backend, no display, no
    /// WebView2 Runtime, an output folder that is missing, not a folder or
    /// not writable, or a server that would not start: the CLI's exit code 2 rather than 1.
    /// Everything from creating the export window on is a failure (1).
    pub fn is_refusal(&self) -> bool {
        matches!(
            self,
            PdfError::Unsupported { .. }
                | PdfError::NoDisplay(_)
                | PdfError::WebView2Missing
                | PdfError::OutputDirMissing { .. }
                | PdfError::OutputDirNotDirectory { .. }
                | PdfError::OutputDirNotWritable { .. }
                | PdfError::Server(_)
                | PdfError::ExportUrl { .. }
                | PdfError::PageTemplate(_)
        )
    }
}

/// Lets `?` lift a [`BrowserError`] into [`MbrError::Browser`], as the derived
/// `#[from]` did when both enums lived in one crate.
#[cfg(feature = "gui")]
impl From<BrowserError> for MbrError {
    fn from(err: BrowserError) -> Self {
        MbrError::Browser(Box::new(err))
    }
}

#[cfg(all(test, feature = "gui"))]
mod tests {
    use super::*;

    #[test]
    fn browser_error_keeps_its_message_through_mbr_error() {
        let mbr_err: MbrError = BrowserError::ServerStartFailed.into();
        assert_eq!(
            mbr_err.to_string(),
            "Browser error: Server failed to start for new folder"
        );
        match &mbr_err {
            MbrError::Browser(inner) => assert!(matches!(
                inner.downcast_ref::<BrowserError>(),
                Some(BrowserError::ServerStartFailed)
            )),
            _ => panic!("Expected MbrError::Browser, got {mbr_err:?}"),
        }
    }

    #[test]
    fn a_missing_webview2_runtime_says_the_same_thing_everywhere() {
        assert_eq!(
            BrowserError::WebView2Missing.to_string(),
            WEBVIEW2_MISSING_MESSAGE
        );
        assert_eq!(
            PdfError::WebView2Missing.to_string(),
            WEBVIEW2_MISSING_MESSAGE
        );
        assert!(
            WEBVIEW2_MISSING_MESSAGE
                .contains("https://developer.microsoft.com/microsoft-edge/webview2/")
        );
    }

    #[test]
    fn a_missing_webview2_runtime_refuses_a_pdf_export() {
        assert!(PdfError::WebView2Missing.is_refusal());
    }
}
