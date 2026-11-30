//! Centralized error types for the mbr markdown browser.
//!
//! This module provides typed errors using thiserror to replace
//! `Box<dyn std::error::Error>` throughout the codebase.

use std::path::PathBuf;
use thiserror::Error;

/// Boxed error from a crate layered above this one.
///
/// [`MbrError::Server`] and [`MbrError::Browser`] carry errors whose types live
/// in crates that depend on this one (`mbr_server::errors::ServerError`, the
/// binary's `BrowserError`), so this crate cannot name them. Each owning crate
/// provides the `From` impl, which keeps `?` working into `MbrError` and the
/// messages unchanged; `downcast_ref` recovers the concrete type.
pub type UpstreamError = Box<dyn std::error::Error + Send + Sync>;

/// Top-level error type for the mbr application.
#[derive(Debug, Error)]
pub enum MbrError {
    /// The HTTP server failed (`mbr_server::errors::ServerError`).
    #[error("Server error: {0}")]
    Server(#[source] UpstreamError),

    #[error("Configuration error: {0}")]
    Config(#[from] ConfigError),

    #[error("Configuration parsing error: {0}")]
    ConfigParse(Box<figment::Error>),

    #[error("Markdown error: {0}")]
    Markdown(#[from] MarkdownError),

    #[error("Template error: {0}")]
    Template(#[from] TemplateError),

    /// A note's own page template (`template:`) could not be used.
    #[error("Page template error: {0}")]
    PageTemplate(#[from] crate::page_template::PageTemplateError),

    #[error("Repository error: {0}")]
    Repo(#[from] RepoError),

    /// The native GUI window failed (the `mbr` binary's `BrowserError`).
    #[error("Browser error: {0}")]
    Browser(#[source] UpstreamError),

    #[error("Build error: {0}")]
    Build(Box<BuildError>),

    #[cfg(feature = "media-metadata")]
    #[error("Video metadata error: {0}")]
    Metadata(#[from] MetadataError),

    #[cfg(feature = "media-metadata")]
    #[error("PDF metadata error: {0}")]
    PdfMetadata(#[from] PdfMetadataError),

    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),

    #[error("URL parse error: {0}")]
    UrlParse(#[from] url::ParseError),

    /// Building an HTTP response failed.
    ///
    /// Type-erased so this enum does not name the HTTP stack's types; the
    /// `From<http::Error>` impl below is what the server's `?` goes through.
    #[error("Failed to build HTTP response: {0}")]
    Http(#[source] UpstreamError),

    #[error("Background task failed: {0}")]
    TaskJoin(#[from] tokio::task::JoinError),

    #[error("Invalid media path: {0}")]
    InvalidMediaPath(String),

    #[error("Directory traversal attempt detected")]
    DirectoryTraversal,
}

/// Lets `?` turn a failed response build (`axum::http::Error` is a re-export
/// of `http::Error`) into [`MbrError::Http`].
///
/// It lives here, not beside the server's response builders, because the
/// orphan rule forbids implementing a foreign trait for two foreign types:
/// once the server is its own crate, only the crate owning `MbrError` may
/// write this impl. `http` is already in this crate's graph through reqwest,
/// so naming it adds no crate.
impl From<http::Error> for MbrError {
    fn from(err: http::Error) -> Self {
        MbrError::Http(Box::new(err))
    }
}

/// Errors related to configuration loading and parsing.
#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("Failed to get current directory")]
    CurrentDirFailed(#[source] std::io::Error),

    #[error("Failed to find root directory from path: {path}")]
    RootDirNotFound { path: PathBuf },

    #[error("Failed to get parent directory of: {path}")]
    NoParentDir { path: PathBuf },

    #[error("Configuration parsing failed")]
    ParseFailed(Box<figment::Error>),

    #[error("Failed to canonicalize path: {path}")]
    CanonicalizeFailed {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("Failed to calculate relative path from {from} to {to}")]
    RelativePathFailed { from: PathBuf, to: PathBuf },

    #[error("Template folder is not a directory: {}", path.display())]
    TemplateFolderNotDirectory { path: PathBuf },

    #[error(
        "Invalid host address: {host}. Must be a valid IPv4 address (e.g., 127.0.0.1 or 0.0.0.0)"
    )]
    InvalidHost { host: String },

    #[error("Invalid port: {port}. Port must be between 1 and 65535")]
    InvalidPort { port: u16 },

    #[error("Invalid sidebar_max_items: {value}. Must be greater than 0")]
    InvalidSidebarMaxItems { value: usize },

    #[error("Invalid graph_depth: {value}. Must be between 1 and 5")]
    InvalidGraphDepth { value: usize },

    #[error("Invalid base_url {value:?}: {reason}")]
    InvalidBaseUrl { value: String, reason: String },

    #[error(
        "Invalid flashcards_concentric_threshold: {value}. Must be greater than 0 and at most 1"
    )]
    InvalidFlashcardsConcentricThreshold { value: f64 },

    #[error("Invalid build_concurrency: {value}. Must be greater than 0")]
    InvalidBuildConcurrency { value: usize },

    #[error("Invalid template_output_max_bytes: {value}. Must be greater than 0")]
    InvalidTemplateOutputMaxBytes { value: usize },

    #[error(
        "Invalid MBR_TEMPLATE_OUTPUT_MAX_BYTES: {value:?}. Must be a whole number of bytes \
         greater than 0"
    )]
    InvalidTemplateOutputMaxBytesEnv { value: String },

    #[error(
        "Invalid tasks_ignore_globs pattern {pattern:?}: {reason}. \
         Patterns match a file's repository-relative path, e.g. \"templates/**\" \
         or \"**/templates/**\""
    )]
    InvalidTasksIgnoreGlob { pattern: String, reason: String },

    #[error(
        "Editing is enabled on a non-loopback host but no edit_token_hash is set. \
         Run `mbr --generate-edit-token` and add the printed edit_token_hash to \
         .mbr/config.toml or set it in the MBR_EDIT_TOKEN_HASH environment variable \
         (no change to the repository needed), or bind to 127.0.0.1."
    )]
    EditingRequiresToken,
}

/// Errors related to markdown parsing and rendering.
#[derive(Debug, Error)]
pub enum MarkdownError {
    #[error("Failed to read markdown file: {path}")]
    ReadFailed {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("Failed to parse YAML frontmatter")]
    YamlParseFailed,

    #[error("Failed to fetch oembed data for URL: {url}")]
    OembedFetchFailed { url: String },

    #[error("HTTP request failed: {0}")]
    HttpFailed(#[from] reqwest::Error),
}

impl MarkdownError {
    /// Whether the note could not be read because its vault has not
    /// downloaded it yet (an evicted iCloud file on iOS): an expected state,
    /// not a failure to warn about.
    pub fn is_not_downloaded(&self) -> bool {
        match self {
            MarkdownError::ReadFailed { source, .. } => {
                source.kind() == std::io::ErrorKind::WouldBlock
                    || source
                        .get_ref()
                        .and_then(|inner| inner.downcast_ref::<crate::vault::VaultError>())
                        .is_some_and(|e| {
                            matches!(e, crate::vault::VaultError::NotDownloaded { .. })
                        })
            }
            _ => false,
        }
    }
}

/// Errors related to template rendering.
#[derive(Debug, Error)]
pub enum TemplateError {
    #[error("Failed to initialize templates from: {path}")]
    InitFailed {
        path: PathBuf,
        #[source]
        source: tera::Error,
    },

    #[error("Failed to render template: {template_name}")]
    RenderFailed {
        template_name: String,
        #[source]
        source: tera::Error,
    },

    #[error("Template error: {0}")]
    Tera(#[from] tera::Error),

    #[error("Invalid path encoding")]
    InvalidPathEncoding,
}

/// Errors related to repository scanning.
#[derive(Debug, Error)]
pub enum RepoError {
    #[error("Failed to scan folder: {path}")]
    ScanFailed {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("Failed to canonicalize path: {path}")]
    CanonicalizeFailed {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("Failed to serialize repository to JSON")]
    JsonSerializeFailed(#[from] serde_json::Error),

    #[error("Failed to read file metadata: {path}")]
    MetadataFailed {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("Failed to get file times: {0}")]
    SystemTimeFailed(#[from] std::time::SystemTimeError),

    #[error("Invalid UTF-8 in path: {path}")]
    InvalidUtf8Path { path: PathBuf },
}

/// Errors related to search functionality.
#[derive(Debug, Error)]
pub enum SearchError {
    #[error("Invalid search pattern: {pattern}")]
    PatternInvalid { pattern: String, reason: String },

    #[error("Search failed: {0}")]
    SearchFailed(String),

    #[error("File read error during search: {}", path.display())]
    FileReadError {
        path: std::path::PathBuf,
        #[source]
        source: std::io::Error,
    },
}

/// Errors related to building the lazy task index.
///
/// Deliberately narrow: an individual unreadable file is skipped with a debug
/// log rather than failing the whole build, so the only way to get here is for
/// the blocking build task itself to fail.
#[derive(Debug, Error)]
pub enum TaskIndexError {
    #[error("Task index build failed: {reason}")]
    BuildFailed { reason: String },
}

/// Why [`crate::tasks::patch_task_line`] refused to rewrite a line.
///
/// The first three are the ways a single-line patch can be aimed at something
/// other than the task the client thinks it is aimed at, which is exactly what
/// the per-line optimistic-concurrency check exists to catch.
/// `LoneCarriageReturn` is a property of the note rather than of the client's
/// copy: no retry or reload can fix it, so the handler answers it with a
/// distinct `422` (`reason: "lone_carriage_return"`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum TaskPatchError {
    #[error("The file has no line {line}")]
    LineOutOfRange { line: u32 },

    #[error("Line {line} is not what the client last saw; the file changed on disk")]
    Mismatch { line: u32 },

    #[error("Line {line} is not a task")]
    NotATask { line: u32 },

    /// The note has a `\r` not followed by `\n` (classic Mac line endings).
    /// Lines are counted at `\n`, so every task would sit on line 1 and the
    /// toggle could rewrite the wrong one.
    #[error(
        "The note uses carriage-return-only line endings; convert it to LF or CRLF to update tasks"
    )]
    LoneCarriageReturn,
}

/// The machine-readable `reason` the line-addressed write endpoints
/// (`/.mbr/task`, `/.mbr/flashcard-review`) send, in a `422` JSON body
/// `{"error": …, "reason": …}`, for a note with carriage-return-only line
/// endings. The client (`components/src/stale-note.ts`) matches this string.
pub const LONE_CARRIAGE_RETURN_REASON: &str = "lone_carriage_return";

/// Why [`crate::flashcards::parse_review_time`] refused a reviewer's clock.
///
/// Both are a bad request rather than a stale file, so the handler answers
/// `422`, the same as any other malformed body.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum ReviewTimeError {
    #[error("`at` must be local wall-clock time as YYYY-MM-DD HH:MM")]
    Malformed,

    #[error("`at` is further from the server's clock than any time zone")]
    OutOfRange,
}

/// Why [`crate::flashcards::append_review`] refused to record a review.
///
/// The first three mean the client's picture of the file is stale — the line
/// moved, changed, or no longer opens a top-level definition-list term.
/// `UnsafeInsert` means the writer could not find an insertion that leaves
/// every card intact, and `LoneCarriageReturn` that the note's line endings
/// are ones it cannot address lines in; either way it refused rather than
/// corrupt the note. The handler answers `LoneCarriageReturn` with `422` and
/// `reason: "lone_carriage_return"` ([`LONE_CARRIAGE_RETURN_REASON`]), since
/// no reload can fix it, and every other variant with `409 Conflict`; nothing
/// is written.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum FlashcardPatchError {
    #[error("The file has no line {line}")]
    LineOutOfRange { line: u32 },

    #[error("Line {line} is not what the client last saw; the file changed on disk")]
    Mismatch { line: u32 },

    #[error("Line {line} does not start a top-level definition-list term")]
    NotATerm { line: u32 },

    #[error("Recording a review for line {line} would change the note's other cards")]
    UnsafeInsert { line: u32 },

    /// The note has a `\r` not followed by `\n` (classic Mac line endings).
    /// Lines are counted at `\n`, so every card would sit on line 1 and the
    /// review could land under the wrong one.
    #[error(
        "The note uses carriage-return-only line endings; convert it to LF or CRLF to record reviews"
    )]
    LoneCarriageReturn,
}

/// Errors related to video metadata extraction.
#[cfg(feature = "media-metadata")]
#[derive(Debug, Error)]
pub enum MetadataError {
    #[error("FFmpeg initialization failed")]
    InitFailed,

    #[error("Failed to open video file: {}", path.display())]
    OpenFailed {
        path: PathBuf,
        #[source]
        source: ffmpeg_next::Error,
    },

    #[error("No video stream found in file: {}", path.display())]
    NoVideoStream { path: PathBuf },

    #[error("No subtitle stream found in file: {}", path.display())]
    NoSubtitleStream { path: PathBuf },

    #[error("No chapters found in file: {}", path.display())]
    NoChapters { path: PathBuf },

    #[error("Failed to decode video frame: {0}")]
    DecodeFailed(String),

    #[error("Failed to encode image: {0}")]
    EncodeFailed(String),

    #[error("Video too short for thumbnail (duration: {duration_secs:.1}s)")]
    VideoTooShort { duration_secs: f64 },

    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),
}

/// Errors related to PDF metadata and cover extraction.
#[cfg(feature = "media-metadata")]
#[derive(Debug, Error)]
pub enum PdfMetadataError {
    #[error("Failed to open PDF file: {}", path.display())]
    OpenFailed {
        path: PathBuf,
        #[source]
        source: lopdf::Error,
    },

    #[error("Failed to initialize PDF renderer")]
    RendererInitFailed,

    #[error("PDF has no pages: {}", path.display())]
    NoPages { path: PathBuf },

    #[error("Failed to render PDF page: {0}")]
    RenderFailed(String),

    #[error("Failed to encode image: {0}")]
    EncodeFailed(String),

    #[error("PDF is password-protected: {}", path.display())]
    PasswordProtected { path: PathBuf },

    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),
}

/// Errors related to oembed URL validation and page metadata fetching.
///
/// These are logged (and degraded to a plain link) rather than surfaced to
/// users, but a typed error keeps the SSRF-check failure modes explicit.
#[derive(Debug, Error)]
pub enum OembedError {
    #[error("URL has no host: {url}")]
    NoHost { url: String },

    #[error("refusing to fetch non-public address {detail}")]
    DisallowedAddress { detail: String },

    #[error("no known port for URL {url}")]
    NoKnownPort { url: String },

    #[error("failed to resolve host {domain}")]
    DnsResolveFailed {
        domain: String,
        #[source]
        source: std::io::Error,
    },

    #[error("no addresses resolved for host {domain}")]
    NoAddressesResolved { domain: String },

    #[error("refusing to fetch non-http(s) URL {url}")]
    NonHttpScheme { url: String },

    #[error("too many redirects (more than {max}) fetching {url}")]
    TooManyRedirects { max: usize, url: String },

    #[error("redirect from {url} without Location header")]
    RedirectWithoutLocation { url: String },

    #[error("invalid Location header in redirect from {url}")]
    InvalidLocationHeader { url: String },

    #[error("Blocked by Cloudflare challenge")]
    CloudflareChallenge,

    #[error("refusing to parse non-HTML content type '{content_type}' from {url}")]
    NonHtmlContentType { content_type: String, url: String },

    #[error("URL parse error: {0}")]
    UrlParse(#[from] url::ParseError),

    #[error("HTTP request failed: {0}")]
    Http(#[from] reqwest::Error),
}

/// Errors related to static site building.
#[derive(Debug, Error)]
pub enum BuildError {
    #[error("Static site generation is not supported on Windows")]
    UnsupportedPlatform,

    #[error("Failed to create output directory: {}", path.display())]
    CreateDirFailed {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("Failed to render markdown: {}", path.display())]
    RenderFailed {
        path: PathBuf,
        #[source]
        source: Box<MbrError>,
    },

    #[error("Failed to write output file: {}", path.display())]
    WriteFailed {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("Failed to create symlink: {} -> {}", link.display(), target.display())]
    SymlinkFailed {
        target: PathBuf,
        link: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("Failed to copy file: {} -> {}", from.display(), to.display())]
    CopyFailed {
        from: PathBuf,
        to: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("Repository scan failed")]
    RepoScan(#[from] RepoError),

    #[error("Template error")]
    Template(#[from] TemplateError),

    #[error("Markdown error")]
    Markdown(#[from] MarkdownError),

    #[error("Configuration error")]
    Config(Box<ConfigError>),

    #[error("Default Pico theme is missing from embedded assets")]
    MissingDefaultTheme,

    /// Notes whose page template (`template:` in frontmatter) could not be
    /// used, as `(note, problem)` sorted by note. A static build has no
    /// fallback for them.
    #[error("{} page template problem(s):{}", problems.len(), format_page_template_problems(problems))]
    PageTemplates { problems: Vec<(String, String)> },
}

/// `BuildError::PageTemplates`' list: one `\n  note: problem` line each.
fn format_page_template_problems(problems: &[(String, String)]) -> String {
    problems
        .iter()
        .map(|(note, problem)| format!("\n  {note}: {problem}"))
        .collect()
}

// Convenience type alias for Results using MbrError
pub type Result<T> = std::result::Result<T, MbrError>;

// Auto-box BuildError when converting to MbrError
impl From<BuildError> for MbrError {
    fn from(err: BuildError) -> Self {
        MbrError::Build(Box::new(err))
    }
}

// Auto-box ConfigError when converting to BuildError
impl From<ConfigError> for BuildError {
    fn from(err: ConfigError) -> Self {
        BuildError::Config(Box::new(err))
    }
}

// Auto-box figment::Error when converting to MbrError
impl From<figment::Error> for MbrError {
    fn from(err: figment::Error) -> Self {
        MbrError::ConfigParse(Box::new(err))
    }
}

// Auto-box figment::Error when converting to ConfigError
impl From<figment::Error> for ConfigError {
    fn from(err: figment::Error) -> Self {
        ConfigError::ParseFailed(Box::new(err))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Error as IoError, ErrorKind};

    // ==================== Error Display Tests ====================

    #[test]
    fn test_mbr_error_display() {
        let io_err = MbrError::Io(IoError::new(ErrorKind::NotFound, "file not found"));
        assert!(io_err.to_string().contains("file not found"));

        let config_err = MbrError::Config(ConfigError::RootDirNotFound {
            path: PathBuf::from("/test/path"),
        });
        assert!(config_err.to_string().contains("Configuration error"));
    }

    #[test]
    fn test_config_error_display() {
        let err = ConfigError::RootDirNotFound {
            path: PathBuf::from("/missing/root"),
        };
        assert!(err.to_string().contains("/missing/root"));

        let err = ConfigError::InvalidHost {
            host: "invalid-host".to_string(),
        };
        assert!(err.to_string().contains("invalid-host"));
        assert!(err.to_string().contains("IPv4"));

        let err = ConfigError::InvalidPort { port: 0 };
        assert!(err.to_string().contains("0"));
        assert!(err.to_string().contains("Port must be between 1 and 65535"));

        let err = ConfigError::InvalidSidebarMaxItems { value: 0 };
        assert!(err.to_string().contains("sidebar_max_items"));
        assert!(err.to_string().contains("greater than 0"));

        let err = ConfigError::InvalidGraphDepth { value: 6 };
        assert!(err.to_string().contains("graph_depth"));
        assert!(err.to_string().contains("6"));
        assert!(err.to_string().contains("between 1 and 5"));

        let err = ConfigError::InvalidBuildConcurrency { value: 0 };
        assert!(err.to_string().contains("build_concurrency"));
        assert!(err.to_string().contains("greater than 0"));
    }

    #[test]
    fn test_markdown_error_display() {
        let err = MarkdownError::ReadFailed {
            path: PathBuf::from("/test/doc.md"),
            source: IoError::new(ErrorKind::NotFound, "not found"),
        };
        assert!(err.to_string().contains("/test/doc.md"));

        let err = MarkdownError::OembedFetchFailed {
            url: "https://example.com".to_string(),
        };
        assert!(err.to_string().contains("https://example.com"));
    }

    #[test]
    fn test_template_error_display() {
        let err = TemplateError::RenderFailed {
            template_name: "index.html".to_string(),
            source: tera::Error::message("missing variable"),
        };
        assert!(err.to_string().contains("index.html"));
    }

    #[test]
    fn test_build_error_display() {
        let err = BuildError::UnsupportedPlatform;
        assert!(err.to_string().contains("Windows"));

        let err = BuildError::SymlinkFailed {
            target: PathBuf::from("/target"),
            link: PathBuf::from("/link"),
            source: IoError::new(ErrorKind::PermissionDenied, "permission denied"),
        };
        assert!(err.to_string().contains("/target"));
        assert!(err.to_string().contains("/link"));
    }

    // ==================== Error Conversion Tests ====================

    #[test]
    fn test_build_error_to_mbr_error() {
        let build_err = BuildError::UnsupportedPlatform;
        let mbr_err: MbrError = build_err.into();

        match mbr_err {
            MbrError::Build(boxed) => {
                assert!(matches!(*boxed, BuildError::UnsupportedPlatform));
            }
            _ => panic!("Expected MbrError::Build, got {:?}", mbr_err),
        }
    }

    #[test]
    fn test_config_error_to_build_error() {
        let config_err = ConfigError::RootDirNotFound {
            path: PathBuf::from("/test"),
        };
        let build_err: BuildError = config_err.into();

        match build_err {
            BuildError::Config(boxed) => {
                assert!(matches!(*boxed, ConfigError::RootDirNotFound { .. }));
            }
            _ => panic!("Expected BuildError::Config, got {:?}", build_err),
        }
    }

    #[test]
    fn test_figment_error_to_mbr_error() {
        // Create a figment error by trying to parse invalid TOML
        let figment_err = figment::Error::from("test figment error".to_string());
        let mbr_err: MbrError = figment_err.into();

        match mbr_err {
            MbrError::ConfigParse(boxed) => {
                assert!(boxed.to_string().contains("test figment error"));
            }
            _ => panic!("Expected MbrError::ConfigParse, got {:?}", mbr_err),
        }
    }

    #[test]
    fn test_figment_error_to_config_error() {
        let figment_err = figment::Error::from("parse failed".to_string());
        let config_err: ConfigError = figment_err.into();

        match config_err {
            ConfigError::ParseFailed(boxed) => {
                assert!(boxed.to_string().contains("parse failed"));
            }
            _ => panic!("Expected ConfigError::ParseFailed, got {:?}", config_err),
        }
    }

    // ==================== Auto From Derive Tests ====================

    #[test]
    fn test_io_error_to_mbr_error() {
        let io_err = IoError::new(ErrorKind::NotFound, "file missing");
        let mbr_err: MbrError = io_err.into();

        match mbr_err {
            MbrError::Io(err) => {
                assert_eq!(err.kind(), ErrorKind::NotFound);
                assert!(err.to_string().contains("file missing"));
            }
            _ => panic!("Expected MbrError::Io, got {:?}", mbr_err),
        }
    }

    #[test]
    fn test_markdown_error_to_mbr_error() {
        let md_err = MarkdownError::YamlParseFailed;
        let mbr_err: MbrError = md_err.into();

        match mbr_err {
            MbrError::Markdown(MarkdownError::YamlParseFailed) => {}
            _ => panic!(
                "Expected MbrError::Markdown(YamlParseFailed), got {:?}",
                mbr_err
            ),
        }
    }

    #[test]
    fn test_template_error_to_mbr_error() {
        let tpl_err = TemplateError::InvalidPathEncoding;
        let mbr_err: MbrError = tpl_err.into();

        match mbr_err {
            MbrError::Template(TemplateError::InvalidPathEncoding) => {}
            _ => panic!(
                "Expected MbrError::Template(InvalidPathEncoding), got {:?}",
                mbr_err
            ),
        }
    }

    #[test]
    fn test_repo_error_to_mbr_error() {
        let repo_err = RepoError::InvalidUtf8Path {
            path: PathBuf::from("/bad/path"),
        };
        let mbr_err: MbrError = repo_err.into();

        match mbr_err {
            MbrError::Repo(RepoError::InvalidUtf8Path { path }) => {
                assert_eq!(path, PathBuf::from("/bad/path"));
            }
            _ => panic!(
                "Expected MbrError::Repo(InvalidUtf8Path), got {:?}",
                mbr_err
            ),
        }
    }

    // ==================== Error Chain Tests ====================

    #[test]
    fn test_error_chain_preserves_source() {
        use std::error::Error;

        let io_err = IoError::new(ErrorKind::PermissionDenied, "access denied");
        let config_err = ConfigError::CanonicalizeFailed {
            path: PathBuf::from("/test"),
            source: io_err,
        };

        // Check that source() returns the underlying IO error
        let source = config_err.source();
        assert!(source.is_some());
        assert!(source.unwrap().to_string().contains("access denied"));
    }

    #[test]
    fn test_nested_error_chain() {
        use std::error::Error;

        let io_err = IoError::new(ErrorKind::NotFound, "file not found");
        let md_err = MarkdownError::ReadFailed {
            path: PathBuf::from("/test.md"),
            source: io_err,
        };
        let mbr_err: MbrError = md_err.into();

        // MbrError -> MarkdownError -> IoError
        let source1 = mbr_err.source();
        assert!(source1.is_some());

        let source2 = source1.unwrap().source();
        assert!(source2.is_some());
        assert!(source2.unwrap().to_string().contains("file not found"));
    }

    // ==================== Question Mark Operator Tests ====================

    fn fallible_operation() -> std::result::Result<(), IoError> {
        Err(IoError::other("operation failed"))
    }

    fn uses_question_mark() -> Result<()> {
        fallible_operation()?; // Should auto-convert IoError to MbrError
        Ok(())
    }

    #[test]
    fn test_question_mark_conversion() {
        let result = uses_question_mark();
        assert!(result.is_err());

        match result {
            Err(MbrError::Io(io_err)) => {
                assert!(io_err.to_string().contains("operation failed"));
            }
            Err(other) => panic!("Expected MbrError::Io, got {:?}", other),
            Ok(_) => panic!("Expected error, got Ok"),
        }
    }

    // ==================== Edge Case Tests ====================

    #[test]
    fn test_empty_error_message() {
        let converted: MbrError = IoError::other("").into();

        // Should not panic on empty message
        let _ = converted.to_string();
    }

    #[test]
    fn test_unicode_in_error_message() {
        let converted: MbrError = IoError::other("文件未找到 🔍").into();

        match converted {
            MbrError::Io(io_err) => {
                assert!(io_err.to_string().contains("文件未找到"));
                assert!(io_err.to_string().contains("🔍"));
            }
            _ => panic!("Expected MbrError::Io"),
        }
    }
}
