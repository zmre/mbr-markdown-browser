use axum::{
    Router,
    body::Body,
    extract::{self, ConnectInfo, DefaultBodyLimit, OriginalUri, State, ws::WebSocketUpgrade},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Json, Response},
    routing::{get, post},
};
use futures_util::{SinkExt, StreamExt};
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, percent_decode_str, utf8_percent_encode};
use std::collections::HashSet;
use std::{net::SocketAddr, path::Path, path::PathBuf, sync::Arc};
use tokio::sync::broadcast;

use crate::errors::ServerError;
use crate::file_write::{FileWriteLocks, create_unique_temp_file};
use crate::link_grep::InboundLinkCache;
use mbr_core::backlinks::{BacklinkIndexConfig as LinkIndexConfig, populate_inbound_index};
use mbr_core::config::{RelationType, SortField, TagSource};
use mbr_core::csp::ContentClass;
use mbr_core::embedded_katex;
use mbr_core::embedded_pico;
use mbr_core::errors::{FlashcardPatchError, MbrError, TaskPatchError};
use mbr_core::link_index::{InboundIndex, LinkCache, resolve_outbound_links};
use mbr_core::link_transform::LinkTransformConfig;
use mbr_core::media::MediaViewerType;
use mbr_core::oembed_cache::OembedCache;
use mbr_core::page_context::{self, ModeFlags, PageChrome, UrlMode, markdown_file_to_json};
use mbr_core::path_resolver::{PathResolverConfig, ResolvedPath, resolve_request_path};
use mbr_core::repo::MarkdownInfo;
use mbr_core::search::{SearchEngine, SearchQuery};
use mbr_core::sorting::sort_files;
use mbr_core::task_query::IncludeFilter;
use mbr_core::templates;
use mbr_core::url_helpers::{generate_breadcrumbs, get_current_dir_name, get_parent_path};
use mbr_core::vault::{Availability, Vault, VaultError, VaultPath};
#[cfg(feature = "media-metadata")]
use mbr_core::video_metadata_cache::VideoMetadataCache;
#[cfg(feature = "media-metadata")]
use mbr_core::video_transcode_cache::HlsCache;
use mbr_core::{markdown, repo::Repo};
use std::time::Instant;
use tower::ServiceExt;
use tower_http::{compression::CompressionLayer, services::ServeFile, trace::TraceLayer};
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt};

/// Default HLS cache size: 200 MB.
#[cfg(feature = "media-metadata")]
const DEFAULT_HLS_CACHE_SIZE: usize = 200 * 1024 * 1024;

/// Maximum time a request waits for an in-progress video-metadata extraction
/// before giving up (degrades a lost wakeup into a retryable `None`).
#[cfg(feature = "media-metadata")]
const METADATA_WAIT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

/// Maximum playback-compatibility probes run concurrently for one page. Each
/// probe occupies a blocking thread while ffmpeg parses container headers, so
/// a gallery page with dozens of clips must not saturate the blocking pool.
#[cfg(feature = "media-metadata")]
const MEDIA_COMPAT_PROBE_CONCURRENCY: usize = 4;

/// Outcome of trying to claim an in-flight single-flight slot for a cache key.
enum InflightClaim {
    /// This caller won the slot and must produce the result, then release it.
    Produce(Arc<tokio::sync::Notify>),
    /// Another caller is already producing; await this notify then re-read the
    /// result cache.
    Wait(Arc<tokio::sync::Notify>),
}

/// Claims (or joins) the single-flight slot for `key`.
///
/// Returns [`InflightClaim::Produce`] to exactly one caller (which inserts a
/// fresh `Notify`) and [`InflightClaim::Wait`] to any caller that finds an
/// existing in-progress entry. Modeled on `HlsCache::start_generation`, so N
/// concurrent requests for the same media only trigger one decode. Also used
/// to single-flight inbound-link greps for links.json requests.
///
/// The claim is one atomic `try_insert`: `pin()` is a seize epoch guard
/// (reclamation only, not mutual exclusion), so a `get`-then-`insert` pair is
/// two independent lock-free operations and two callers can both observe a
/// vacant slot and both produce.
///
/// The winner must hold the returned slot in an [`InflightSlot`] guard so
/// cancellation or a panic cannot leave the key claimed forever.
fn claim_inflight(
    inflight: &papaya::HashMap<String, Arc<tokio::sync::Notify>>,
    key: &str,
) -> InflightClaim {
    let notify = Arc::new(tokio::sync::Notify::new());
    match inflight.pin().try_insert(key.to_string(), notify.clone()) {
        Ok(_) => InflightClaim::Produce(notify),
        Err(papaya::OccupiedError { current, .. }) => InflightClaim::Wait(current.clone()),
    }
}

/// Releases a single-flight slot claimed by [`claim_inflight`] when dropped.
///
/// The producer holds this for the whole produce step so *every* exit path
/// frees the slot and wakes waiters: normal return, `?`, panic, and — the case
/// that motivated it — the handler future being dropped at an `await` because
/// the client disconnected. Releasing only on the success path leaves a
/// permanent entry that no TTL or eviction can clear, so every later request
/// for that key waits the full timeout and then 404s until the process
/// restarts.
struct InflightSlot {
    inflight: Arc<papaya::HashMap<String, Arc<tokio::sync::Notify>>>,
    key: String,
    notify: Arc<tokio::sync::Notify>,
}

impl InflightSlot {
    fn new(
        inflight: Arc<papaya::HashMap<String, Arc<tokio::sync::Notify>>>,
        key: String,
        notify: Arc<tokio::sync::Notify>,
    ) -> Self {
        Self {
            inflight,
            key,
            notify,
        }
    }
}

impl Drop for InflightSlot {
    fn drop(&mut self) {
        self.inflight.pin().remove(&self.key);
        // Waiters re-read the result cache after waking; a miss degrades to a
        // retryable `None` instead of a hang.
        self.notify.notify_waiters();
    }
}

/// Releases an `HlsCache` generation slot claimed by `start_generation` when
/// dropped, unless the producer already published a terminal state.
///
/// Same hazard as [`InflightSlot`], with a worse failure mode: an `InProgress`
/// entry has no TTL and `evict_until_freed` refuses to evict non-`Complete`
/// entries, so a slot abandoned by a cancelled request (the handler future is
/// dropped at the `spawn_blocking` await when the client disconnects) or by a
/// panicking transcode task blocks every later request for that playlist or
/// segment for the full `HLS_WAIT_TIMEOUT` and then 404s, for the life of the
/// process. Recording a failure instead lets waiters wake immediately and
/// lets the cache's `FAILED_ENTRY_TTL` re-open the key for a retry.
#[cfg(feature = "media-metadata")]
struct HlsGenerationSlot<'a> {
    cache: &'a HlsCache,
    /// `None` once the producer settled the entry itself (complete or failed).
    key: Option<mbr_core::video_transcode_cache::HlsCacheKey>,
    notify: Arc<tokio::sync::Notify>,
}

#[cfg(feature = "media-metadata")]
impl<'a> HlsGenerationSlot<'a> {
    fn new(
        cache: &'a HlsCache,
        key: mbr_core::video_transcode_cache::HlsCacheKey,
        notify: Arc<tokio::sync::Notify>,
    ) -> Self {
        Self {
            cache,
            key: Some(key),
            notify,
        }
    }

    /// Disarms the guard after the producer stored a terminal state, so the
    /// drop does not overwrite a completed entry with a failure.
    fn settled(&mut self) {
        self.key = None;
    }
}

#[cfg(feature = "media-metadata")]
impl Drop for HlsGenerationSlot<'_> {
    fn drop(&mut self) {
        if let Some(key) = self.key.take() {
            tracing::warn!("HLS generation abandoned for {key:?}; releasing the in-flight slot");
            self.cache.fail_generation(
                key,
                &mbr_core::video_transcode::TranscodeError::TranscodeFailed(
                    "generation did not finish (request cancelled or worker panicked)".to_string(),
                ),
            );
            self.notify.notify_waiters();
        }
    }
}

/// Drops every cache derived from markdown file *contents* after a batch of
/// file changes.
///
/// The sibling navigation lists, the directory-listing subdirectories, the
/// serialized site.json body, the outbound `LinkCache` and the inbound link
/// cache are all recomputed from the files themselves, and none of the readers
/// re-checks mtimes, so a change that is not followed by this call is served
/// from the pre-edit snapshot indefinitely (`LinkCache` has no TTL at all).
/// All of them are rebuilt lazily on the next render / listing / site.json /
/// links.json request.
///
/// `periodic` says whether the batch may have changed the periodic index
/// ([`may_change_periodic_index`]); when it cannot, the memoized index is
/// kept.
fn invalidate_derived_caches(
    listing_caches: &ListingCaches,
    link_cache: &LinkCache,
    inbound_link_cache: &InboundLinkCache,
    periodic: bool,
) {
    listing_caches.invalidate(periodic);
    link_cache.invalidate_all();
    inbound_link_cache.invalidate_all();
}

/// What the two response shapes of `POST /.mbr/tasks` share, for
/// [`Server::respond_with_task_query`].
trait TaskQueryOutcome: serde::Serialize + Send + 'static {
    /// Set by the handler: the core query cannot know about the scan.
    fn set_scan_in_progress(&mut self, scanning: bool);
    /// One line for the debug log.
    fn summary(&self) -> String;
}

impl TaskQueryOutcome for mbr_core::task_query::TaskQueryResponse {
    fn set_scan_in_progress(&mut self, scanning: bool) {
        self.scan_in_progress = scanning;
    }

    fn summary(&self) -> String {
        format!(
            "{} matches in {} group(s), {}ms",
            self.total_matches,
            self.groups.len(),
            self.duration_ms
        )
    }
}

impl TaskQueryOutcome for mbr_core::task_query::TaskGridResponse {
    fn set_scan_in_progress(&mut self, scanning: bool) {
        self.scan_in_progress = scanning;
    }

    fn summary(&self) -> String {
        format!(
            "{} matches over {} day(s), {}ms",
            self.total_matches,
            self.days.len(),
            self.duration_ms
        )
    }
}

/// The path-resolution inputs, owned rather than borrowed.
///
/// [`PathResolverConfig`] borrows from [`ServerState`], which is right for a
/// request handler but impossible for the `'static` markdown-page probe the
/// link transform carries into the renderer. Built per page render; the clones
/// are a handful of short strings.
fn owned_resolver_config(config: &ServerState) -> mbr_core::path_resolver::OwnedPathResolverConfig {
    mbr_core::path_resolver::OwnedPathResolverConfig::for_repo(
        &config.repo,
        &config.static_folder,
        &config.markdown_extensions,
        &config.index_file,
        mbr_core::config::tag_sources_to_url_sources(&config.tag_sources),
    )
}

/// The three caches that hold pre-rendered *listings* of the repository: the
/// per-directory file lists, the per-directory subdirectory lists, and the
/// serialized `/.mbr/site.json` body.
///
/// Grouped so every invalidation site clears all three. They are derived from
/// the same data, and there are several invalidation sites (the watcher task,
/// the create handler, the move handler); clearing only some of them serves a
/// page whose navigation disagrees with its content.
#[derive(Clone)]
struct ListingCaches {
    sibling_nav_cache: Arc<papaya::HashMap<PathBuf, Arc<Vec<serde_json::Value>>>>,
    subdir_cache: Arc<papaya::HashMap<PathBuf, Arc<Vec<serde_json::Value>>>>,
    site_json_cache: Arc<parking_lot::RwLock<SiteJsonCache>>,
}

impl ListingCaches {
    /// Drops every listing cache; the periodic index too when `periodic`
    /// ([`may_change_periodic_index`]).
    fn invalidate(&self, periodic: bool) {
        self.sibling_nav_cache.pin().clear();
        self.subdir_cache.pin().clear();
        self.site_json_cache.write().invalidate(periodic);
    }
}

/// What rendering a note through its page template came to
/// (`Server::render_with_page_template`).
enum PageTemplateRender {
    Html(String),
    /// Not usable: the error page.
    Failed(mbr_core::page_template::PageTemplateError),
    /// The template, or a sibling it needs, did not arrive in time: the
    /// "Downloading" page.
    Downloading,
}

/// Whether `path` has an `.html` extension (ASCII case-insensitive): the only
/// files that can be a note's page template.
fn is_html_path(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("html"))
}

/// Whether a change at `path` (repository-relative) can change the periodic
/// index: a markdown file whose stem names a period — a periodic note, or
/// one that was — or anything that is not a markdown file, since a folder's
/// event can carry periodic notes with it. Editing any other note cannot:
/// the index holds only periodic notes and their titles.
fn may_change_periodic_index(path: &Path, markdown_extensions: &[String]) -> bool {
    let is_markdown = path
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| {
            markdown_extensions
                .iter()
                .any(|known| known.eq_ignore_ascii_case(ext))
        });
    !is_markdown
        || path
            .file_stem()
            .and_then(|stem| stem.to_str())
            .is_some_and(|stem| mbr_core::calendar::period_from_stem(stem).is_some())
}

/// The memoized `/.mbr/site.json` body plus a generation counter.
///
/// The counter closes the fill/invalidate race: a rebuild that started before a
/// file change would otherwise publish its pre-change snapshot *after* the
/// invalidation cleared the slot, and that stale body would then be served
/// until the next change. A builder captures the generation up front and its
/// store is rejected if the generation moved meanwhile.
///
/// It also memoizes the [`PeriodicIndex`](mbr_core::calendar::PeriodicIndex)
/// (periodic-note navigation), derived from the same index. It lives in a
/// [`OnceLock`](std::sync::OnceLock) cell that an invalidation *replaces*
/// rather than clears: concurrent first requests wait for one build instead
/// of each running their own, and a build that started before a change
/// fills the discarded cell, never the new one. It is dropped only by a
/// change that can affect it ([`may_change_periodic_index`]).
#[derive(Default)]
pub struct SiteJsonCache {
    generation: u64,
    body: Option<axum::body::Bytes>,
    periodic: Arc<std::sync::OnceLock<Arc<mbr_core::calendar::PeriodicIndex>>>,
}

impl SiteJsonCache {
    /// The current generation and body, read together under one lock.
    fn snapshot(&self) -> (u64, Option<axum::body::Bytes>) {
        (self.generation, self.body.clone())
    }

    /// Publishes `body` only if no invalidation happened since `generation` was
    /// observed.
    fn store(&mut self, generation: u64, body: axum::body::Bytes) {
        if self.generation == generation {
            self.body = Some(body);
        }
    }

    /// Drops the body, and the periodic index when `periodic`.
    fn invalidate(&mut self, periodic: bool) {
        self.generation = self.generation.wrapping_add(1);
        self.body = None;
        if periodic {
            self.periodic = Arc::default();
        }
    }

    /// The current periodic-index cell, to fill or read outside the lock.
    fn periodic_cell(&self) -> Arc<std::sync::OnceLock<Arc<mbr_core::calendar::PeriodicIndex>>> {
        Arc::clone(&self.periodic)
    }
}

impl From<&ServerState> for ListingCaches {
    fn from(state: &ServerState) -> Self {
        Self {
            sibling_nav_cache: Arc::clone(&state.sibling_nav_cache),
            subdir_cache: Arc::clone(&state.subdir_cache),
            site_json_cache: Arc::clone(&state.site_json_cache),
        }
    }
}

/// What the live-reload WebSocket loop should do with a broadcast receive
/// result.
#[derive(Debug)]
enum LiveReloadAction {
    /// Serialize and forward this event to the client.
    Forward(mbr_core::change_event::FileChangeEvent),
    /// This client fell behind and the channel dropped events; keep listening.
    Skip,
    /// The sender is gone (server shutting down); close the socket.
    Close,
}

/// Maps a file-change broadcast result to the live-reload loop's next action.
///
/// Extracted so the lag path is unit-testable: the loop must keep forwarding
/// after a `Lagged` error rather than treating it as terminal. Dropped events
/// only cost this client a missed reload, and the client re-fetches the page
/// on the next event it does receive.
fn live_reload_action(
    result: Result<mbr_core::change_event::FileChangeEvent, broadcast::error::RecvError>,
) -> LiveReloadAction {
    match result {
        Ok(event) => LiveReloadAction::Forward(event),
        Err(broadcast::error::RecvError::Lagged(skipped)) => {
            tracing::warn!("Live reload client lagged; {skipped} file change event(s) dropped");
            LiveReloadAction::Skip
        }
        Err(broadcast::error::RecvError::Closed) => {
            tracing::debug!("File change channel closed; ending live reload stream");
            LiveReloadAction::Close
        }
    }
}

/// Default outbound link cache size: 2 MB.
const DEFAULT_LINK_CACHE_SIZE: usize = 2 * 1024 * 1024;

/// Default inbound link cache size: 4 MB. Sized for the sidebar mini graph,
/// which fans out links.json requests for many pages at once.
const DEFAULT_INBOUND_LINK_CACHE_SIZE: usize = 4 * 1024 * 1024;

/// TTL for inbound link cache entries in seconds. The editing endpoints
/// (`/.mbr/create`, `/.mbr/move`, `/.mbr/mkdir`) invalidate this cache when
/// they mutate the repo, and the file watcher drops it wholesale (together with
/// the outbound `LinkCache`) after each debounced batch of changes, but a
/// bounded TTL still guards against any missed invalidation and keeps
/// mini-graph bursts from re-grepping the repo.
const INBOUND_LINK_CACHE_TTL_SECS: u64 = 300;

/// Maximum inbound-link greps allowed to run concurrently. Each grep walks
/// the whole repository, so a burst of links.json requests (the sidebar mini
/// graph fetches 10-80 pages) must not stampede the filesystem.
const INBOUND_GREP_MAX_CONCURRENCY: usize = 2;

/// Maximum time a request waits for an in-progress inbound-link grep before
/// giving up (degrades a lost wakeup into a retryable `None`).
const INBOUND_GREP_WAIT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

/// `content-type` prefixes whose payloads must never be gzipped.
///
/// Two independent reasons, either of which is disqualifying:
///
/// 1. **Correctness.** tower-http drops `content-length` and `accept-ranges`
///    and switches to `transfer-encoding: chunked` on any response it
///    compresses. For `video/*` and `audio/*` that destroys seeking and
///    duration detection in every client that negotiates gzip — verified
///    against WebKit, which is the engine behind mbr's own GUI window. (Range
///    requests are unaffected because tower-http skips compression when
///    `content-range` is present, so the bug only bites the initial plain
///    `GET`.)
/// 2. **Waste.** These formats are already entropy-coded, so gzip burns CPU on
///    every byte of a potentially multi-gigabyte file to save nothing.
///
/// Matched as a prefix against the response's `content-type`, mirroring
/// tower-http's own [`NotForContentType`] semantics.
///
/// [`NotForContentType`]: tower_http::compression::predicate::NotForContentType
const INCOMPRESSIBLE_CONTENT_TYPE_PREFIXES: &[&str] = &[
    "video/",
    "audio/",
    "application/pdf",
    "application/zip",
    "application/gzip",
    "application/x-gzip",
    "application/octet-stream",
];

/// Returns `true` when the response's `content-type` names an already-compressed
/// or range-critical payload that must bypass the compression layer.
///
/// Absent or non-ASCII `content-type` headers compare against the empty string
/// and therefore match nothing, preserving tower-http's compress-by-default
/// behaviour for everything not explicitly listed.
fn is_incompressible_content_type(headers: &HeaderMap) -> bool {
    let content_type = headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();

    INCOMPRESSIBLE_CONTENT_TYPE_PREFIXES
        .iter()
        .any(|prefix| content_type.starts_with(prefix))
}

/// tower-http compression predicate: compress unless the payload is one of the
/// [`INCOMPRESSIBLE_CONTENT_TYPE_PREFIXES`].
///
/// Written as a free function rather than a closure so it coerces cleanly into
/// tower-http's blanket `Predicate` impl for
/// `Fn(StatusCode, Version, &HeaderMap, &Extensions) -> bool`.
fn compress_by_content_type(
    _status: StatusCode,
    _version: axum::http::Version,
    headers: &HeaderMap,
    _extensions: &axum::http::Extensions,
) -> bool {
    !is_incompressible_content_type(headers)
}

/// Builds the compression predicate for the router.
///
/// Keeps every [`DefaultPredicate`] exclusion (gRPC, images, SSE, tiny bodies)
/// and adds [`INCOMPRESSIBLE_CONTENT_TYPE_PREFIXES`] on top.
///
/// [`DefaultPredicate`]: tower_http::compression::predicate::DefaultPredicate
fn compression_predicate() -> impl tower_http::compression::Predicate {
    use tower_http::compression::predicate::{DefaultPredicate, Predicate};

    DefaultPredicate::new().and(compress_by_content_type)
}

/// Query parameters for media viewer routes.
#[derive(Debug, serde::Deserialize)]
pub struct MediaViewerQuery {
    /// Path to the media file (URL-encoded)
    pub path: Option<String>,
}

/// Validates a media path from a query parameter.
///
/// - URL-decodes the path
/// - Rejects paths containing ".." (directory traversal)
/// - Validates the path resolves within the repository root OR the static folder
///
/// # Arguments
///
/// * `path` - The URL-encoded path from the query parameter
/// * `repo_root` - The repository root directory
/// * `static_folder` - The static folder path (may be relative to repo_root, e.g., "../static")
///
/// # Returns
///
/// * `Ok(PathBuf)` - The validated, canonical path to the media file
/// * `Err(MbrError)` - If the path is invalid or attempts directory traversal
///
/// # Security
///
/// When `static_folder` points outside `repo_root` (e.g., `../static`), paths are validated
/// against BOTH directories. This allows serving assets from external static folders while
/// maintaining path traversal protection. Content root takes precedence if the file exists
/// in both locations.
pub fn validate_media_path(
    path: &str,
    repo_root: &Path,
    static_folder: &str,
) -> Result<PathBuf, MbrError> {
    validate_media_path_with_mounts(path, repo_root, static_folder, &[])
}

/// [`validate_media_path`], also accepting a file inside one of the accepted
/// symlink mounts' targets (`mount_targets`, canonical — see
/// [`mbr_core::vault::Mount`]). A path with a hidden segment is refused
/// wherever it would resolve.
pub fn validate_media_path_with_mounts(
    path: &str,
    repo_root: &Path,
    static_folder: &str,
    mount_targets: &[PathBuf],
) -> Result<PathBuf, MbrError> {
    // URL-decode the path
    let decoded = percent_decode_str(path)
        .decode_utf8()
        .map_err(|_| MbrError::InvalidMediaPath("Invalid UTF-8 in path".to_string()))?;

    // Reject paths containing ".." to prevent directory traversal
    if decoded.contains("..") {
        return Err(MbrError::DirectoryTraversal);
    }

    // Remove leading slash if present for path joining
    let clean_path = decoded.trim_start_matches('/');

    // Hidden files are never served (`.env`, `.git/config`).
    if clean_path
        .split(['/', '\\'])
        .any(mbr_core::vault::is_hidden_segment)
    {
        return Err(MbrError::InvalidMediaPath(format!(
            "Path does not exist: {}",
            decoded
        )));
    }

    // Try repo_root first
    let full_path = repo_root.join(clean_path);

    // Canonicalize repo root for validation
    let canonical_root = repo_root
        .canonicalize()
        .map_err(|_| MbrError::InvalidMediaPath("Repository root not found".to_string()))?;

    // Try to resolve within repo_root (or a mount reached through it)
    if let Ok(canonical_path) = full_path.canonicalize()
        && (canonical_path.starts_with(&canonical_root)
            || within_mount_targets(&canonical_path, mount_targets))
    {
        return Ok(canonical_path);
    }

    // If static_folder is non-empty, try resolving against it as a fallback
    if !static_folder.is_empty() {
        let static_root = repo_root.join(static_folder);

        // The static folder must exist
        if let Ok(canonical_static_root) = static_root.canonicalize() {
            let static_full_path = static_root.join(clean_path);

            if let Ok(canonical_path) = static_full_path.canonicalize()
                && (canonical_path.starts_with(&canonical_static_root)
                    || within_mount_targets(&canonical_path, mount_targets))
            {
                return Ok(canonical_path);
            }
        }
    }

    // Neither repo_root nor static_folder contained a valid path
    Err(MbrError::InvalidMediaPath(format!(
        "Path does not exist: {}",
        decoded
    )))
}

/// Safely join a base directory with a relative path for serving MBR assets.
///
/// Returns `Some(PathBuf)` if the path is safe (within base_dir and exists as a file),
/// `None` otherwise. This prevents path traversal attacks.
///
/// # Security
///
/// This function guards against path traversal attacks by:
/// 1. Rejecting paths containing ".." before any filesystem operations
/// 2. Canonicalizing both the base directory and the joined path
/// 3. Verifying the resolved path starts with the base directory
/// 4. Ensuring the path is a file (not a directory)
fn safe_join_asset(base_dir: &Path, relative_path: &str) -> Option<PathBuf> {
    // Early rejection of obvious path traversal attempts
    if relative_path.contains("..") {
        tracing::warn!(
            "Path traversal attempt blocked in MBR assets: {}",
            relative_path
        );
        return None;
    }

    let clean_path = relative_path.trim_start_matches('/');
    let candidate = base_dir.join(clean_path);

    // Canonicalize base_dir first to handle any symlinks in the base
    let canonical_base = base_dir.canonicalize().ok()?;

    // Canonicalize the candidate path - this resolves symlinks and ".."
    let canonical = candidate.canonicalize().ok()?;

    // Verify containment and that it's a file
    if canonical.starts_with(&canonical_base) && canonical.is_file() {
        Some(canonical)
    } else {
        None
    }
}

/// Verify that a file path is safely contained within a base directory.
///
/// Returns `Some(PathBuf)` with the canonical path if valid, `None` if the path
/// escapes the base directory (path traversal) or doesn't exist as a file.
///
/// This is used for defense-in-depth validation of paths that have already
/// been constructed from URL paths.
///
/// # Security
///
/// Guards against path traversal by canonicalizing both paths and verifying containment.
/// Note: We intentionally do NOT reject paths containing ".." before canonicalization
/// because the base_dir itself may be constructed with ".." (e.g., when static_folder
/// is "../static"). The canonicalization resolves all ".." components, and the
/// starts_with check ensures the resolved path is within bounds.
#[cfg(feature = "media-metadata")]
fn validate_path_containment(file_path: &Path, base_dir: &Path) -> Option<PathBuf> {
    let canonical_base = base_dir.canonicalize().ok()?;
    let canonical_file = file_path.canonicalize().ok()?;

    if canonical_file.starts_with(&canonical_base) && canonical_file.is_file() {
        Some(canonical_file)
    } else {
        None
    }
}

/// Resolve a media source file from a URL path with path traversal protection.
///
/// Tries `base_dir/url_path` first, then falls back to
/// `base_dir/static_folder/url_path`. Each candidate is validated with
/// [`validate_path_containment`], so paths that escape their containing
/// directory (e.g. via `..`) return `None`.
///
/// Returns the canonical path of the resolved file, or `None` if the file
/// doesn't exist in either location or the path escapes containment.
///
/// A file inside an accepted symlink mount (`mount_targets`, canonical) is
/// found too, through the link; a path with a hidden segment never is.
#[cfg(feature = "media-metadata")]
fn resolve_media_source_file(
    url_path: &str,
    base_dir: &Path,
    static_folder: &str,
    mount_targets: &[PathBuf],
) -> Option<PathBuf> {
    if url_path
        .split(['/', '\\'])
        .any(mbr_core::vault::is_hidden_segment)
    {
        return None;
    }
    let in_mount = |candidate: PathBuf| {
        let canonical = candidate.canonicalize().ok()?;
        (within_mount_targets(&canonical, mount_targets) && canonical.is_file())
            .then_some(canonical)
    };
    let direct = base_dir.join(url_path);
    let static_dir = base_dir.join(static_folder);
    let in_static = static_dir.join(url_path);
    // Validate path stays within base_dir (defense in depth)
    validate_path_containment(&direct, base_dir)
        // Validate path stays within static folder
        .or_else(|| validate_path_containment(&in_static, &static_dir))
        .or_else(|| in_mount(direct))
        .or_else(|| in_mount(in_static))
}

/// Whether `canonical` is inside one of `mount_targets` (canonical symlink
/// mount targets) with no hidden segment below the target — the served-files
/// rule for a mount, for the path-based checks that do not go through the
/// vault.
fn within_mount_targets(canonical: &Path, mount_targets: &[PathBuf]) -> bool {
    mount_targets.iter().any(|target| {
        canonical.strip_prefix(target).is_ok_and(|below| {
            !below.components().any(|component| match component {
                std::path::Component::Normal(name) => {
                    name.to_str().is_none_or(mbr_core::vault::is_hidden_segment)
                }
                _ => true,
            })
        })
    })
}

/// Name of the per-repository template/configuration folder.
const MBR_TEMPLATE_DIR: &str = ".mbr";

/// File extensions the `/.mbr/*` route is allowed to serve.
///
/// `.mbr/` is a *configuration* directory as much as an asset directory: it
/// holds `config.toml` with the Argon2 `edit_token_hash`. Serving it required
/// no credential, so the route is restricted to the asset types the compiled-in
/// defaults and shipped templates actually reference (stylesheets, scripts,
/// source maps, templates, images, fonts) and everything else 404s.
const MBR_ASSET_EXTENSIONS: &[&str] = &[
    // Documents, styles, scripts and their source maps
    "css",
    "js",
    "mjs",
    "map",
    "json",
    "html",
    "txt", // Images and fonts
    "png",
    "jpg",
    "jpeg",
    "gif",
    "webp",
    "svg",
    "ico",
    "woff",
    "woff2",
    "ttf",
    "otf",
    "eot",
    // Pagefind index shipped inside `.mbr/pagefind/` by a static build
    "wasm",
    "pf_meta",
    "pf_fragment",
    "pf_index",
];

/// Whether `asset_path` (a `/`-prefixed path relative to the template folder)
/// may be served by [`Server::serve_mbr_assets`].
///
/// Requires an allowlisted extension ([`MBR_ASSET_EXTENSIONS`]) and rejects any
/// dot-prefixed component, so neither `config.toml` nor a dotfile such as
/// `.env` can be read out of the template folder.
fn is_servable_mbr_asset(asset_path: &str) -> bool {
    let path = Path::new(asset_path);
    let has_hidden_component = path.components().any(|component| match component {
        std::path::Component::Normal(name) => {
            name.to_str().is_some_and(|name| name.starts_with('.'))
        }
        std::path::Component::CurDir | std::path::Component::ParentDir => true,
        _ => false,
    });
    if has_hidden_component {
        return false;
    }
    path.extension()
        .and_then(|ext| ext.to_str())
        .map(str::to_ascii_lowercase)
        .is_some_and(|ext| MBR_ASSET_EXTENSIONS.contains(&ext.as_str()))
}

/// File extensions the `/.mbr/upload` endpoint accepts.
///
/// Mirrors the image/audio/video/PDF classification in
/// `repo::StaticFileMetadata::empty` (plus the `vtt`/`srt` caption sidecars the
/// video pipeline understands). The uploader must never be able to create a
/// file the browser or the template engine will *execute* — `.html`, `.js`,
/// `.css` and `.toml` are deliberately absent, and so is `.svg`, which executes
/// script when navigated to directly.
const UPLOAD_ALLOWED_EXTENSIONS: &[&str] = &[
    // Images
    "jpg", "jpeg", "png", "webp", "gif", "bmp", "tif", "tiff", // Audio
    "aiff", "aif", "mp3", "aac", "m4a", "ogg", "oga", "opus", "wma", "flac", "wav",
    // Video
    "mp4", "m4v", "mov", "webm", "flv", "mpg", "mpeg", "avi", "3gp", "wmv",
    // Documents and caption sidecars
    "pdf", "vtt", "srt",
];

/// Canonicalizes the deepest existing ancestor of `path` (the path itself when
/// it already exists), so containment checks also work for files that have not
/// been created yet.
fn canonical_existing_ancestor(path: &Path) -> Option<PathBuf> {
    path.ancestors()
        .find_map(|ancestor| ancestor.canonicalize().ok())
}

/// Whether `target` lands inside mbr's template folder — the repository's
/// `.mbr/` directory or an explicitly configured `--template-folder`.
///
/// Checked both lexically (the caller builds `target` by joining onto the
/// canonical root, so `dir=.mbr` is caught before the file exists) and against
/// the canonicalized deepest existing ancestor (so a symlinked `.mbr` or a
/// template folder given by a non-canonical path is caught too).
fn is_template_folder_path(
    target: &Path,
    base_dir: &Path,
    canonical_base_dir: Option<&Path>,
    template_folder: Option<&Path>,
) -> bool {
    let canonical_target = canonical_existing_ancestor(target);
    std::iter::once(base_dir.join(MBR_TEMPLATE_DIR))
        .chain(canonical_base_dir.map(|base| base.join(MBR_TEMPLATE_DIR)))
        .chain(template_folder.map(Path::to_path_buf))
        .any(|root| {
            target.starts_with(&root)
                || match (root.canonicalize(), canonical_target.as_deref()) {
                    (Ok(root), Some(canonical_target)) => canonical_target.starts_with(root),
                    _ => false,
                }
        })
}

/// Extracts the hostname from a `Host` header value, dropping the port and any
/// IPv6 brackets: `127.0.0.1:5200` → `127.0.0.1`, `[::1]:5200` → `::1`,
/// `localhost` → `localhost`.
fn host_header_hostname(host: &str) -> &str {
    let host = host.trim();
    if let Some(rest) = host.strip_prefix('[') {
        // Bracketed IPv6 literal, with or without a port.
        rest.split(']').next().unwrap_or(rest)
    } else if host.matches(':').count() > 1 {
        // Bare IPv6 literal (not RFC-conformant in `Host`, but be lenient).
        host
    } else {
        host.split(':').next().unwrap_or(host)
    }
}

/// Whether a `Host` header names an address this server could have been reached
/// at directly.
///
/// Accepts `localhost`, any loopback IP literal (`127.0.0.1`, `127.0.0.53`,
/// `::1`, `[::1]`) and the configured bind address. Everything else — notably
/// an attacker-controlled name that DNS-rebinds to 127.0.0.1 — is rejected, as
/// is a missing `Host` (HTTP/1.1 requires one and every browser sends it).
///
/// The port is deliberately ignored: `start_with_port_retry` may bind a
/// different port than the configured one, and a rebinding attacker controls
/// the *name*, never the port. A wildcard bind (`0.0.0.0`) is only reachable
/// under a name this rejects, but `Config::validate` already refuses to enable
/// editing on a non-loopback bind without a token, and a configured token skips
/// this check entirely.
fn host_header_is_allowed(headers: &HeaderMap, bind_ip: [u8; 4]) -> bool {
    let Some(raw) = headers.get(header::HOST).and_then(|v| v.to_str().ok()) else {
        return false;
    };
    let hostname = host_header_hostname(raw);
    if hostname.eq_ignore_ascii_case("localhost") {
        return true;
    }
    match hostname.parse::<std::net::IpAddr>() {
        Ok(ip) => ip.is_loopback() || ip == std::net::IpAddr::from(bind_ip),
        Err(_) => false,
    }
}

/// tower-http's `on_failure`, minus the noise.
///
/// Its default logs every 5xx at ERROR. mbr answers `503` only to say "retry
/// shortly", always with `Retry-After`: a note a cloud provider has not
/// downloaded yet, a video still being remuxed. Clients do retry, every second
/// or two, so each one would log an ERROR for an expected, transient state.
/// Those are DEBUG; every other failure keeps tower-http's ERROR line.
fn on_request_failure(
    class: tower_http::classify::ServerErrorsFailureClass,
    latency: std::time::Duration,
    span: &tracing::Span,
) {
    let latency_ms = latency.as_millis();
    match class {
        tower_http::classify::ServerErrorsFailureClass::StatusCode(
            StatusCode::SERVICE_UNAVAILABLE,
        ) => {
            tracing::debug!(parent: span, latency_ms, "response asks for a retry (503)");
        }
        class => {
            tracing::error!(parent: span, classification = %class, latency_ms, "response failed");
        }
    }
}

/// The cloud provider a path lives in, when its location gives it away: the
/// folder each provider syncs into on Apple platforms (iCloud Drive's
/// `Mobile Documents`, on iOS and macOS alike; macOS File Provider folders
/// under `~/Library/CloudStorage`). Third-party providers on iOS live in an
/// anonymous app-group container, so they get no name ("Downloading…").
fn cloud_provider_name(path: &Path) -> Option<&'static str> {
    path.components().find_map(|component| {
        let name = component.as_os_str().to_str()?;
        match name {
            "Mobile Documents" => Some("iCloud"),
            _ if name == "Dropbox" || name.starts_with("Dropbox-") => Some("Dropbox"),
            _ if name.starts_with("GoogleDrive-") => Some("Google Drive"),
            _ if name.starts_with("OneDrive-") => Some("OneDrive"),
            _ if name.starts_with("Box-") => Some("Box"),
            _ => None,
        }
    })
}

/// Seconds a client is asked to wait before retrying a not-downloaded file.
const NOT_DOWNLOADED_RETRY_SECS: &str = "2";

/// How long a `/.mbr/*` request waits for a file it asked a cloud provider
/// for before answering `503`. Short: the page is waiting on it, and a small
/// CSS or SVG file normally arrives within a second or two.
const MBR_ASSET_DOWNLOAD_WAIT: std::time::Duration = std::time::Duration::from_secs(3);

/// How often [`MBR_ASSET_DOWNLOAD_WAIT`] checks whether the file arrived.
const MBR_ASSET_DOWNLOAD_POLL: std::time::Duration = std::time::Duration::from_millis(150);

/// `Retry-After` plus the de-facto `Refresh`, so a browser that honours it
/// reloads the page by itself once the file had time to arrive.
fn add_retry_headers(headers: &mut HeaderMap) {
    headers.insert(
        header::RETRY_AFTER,
        HeaderValue::from_static(NOT_DOWNLOADED_RETRY_SECS),
    );
    headers.insert(
        axum::http::HeaderName::from_static("refresh"),
        HeaderValue::from_static(NOT_DOWNLOADED_RETRY_SECS),
    );
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static(CACHE_CONTROL_NO_STORE),
    );
}

/// `503` for a non-page file (image, PDF, video) that is not downloaded.
fn not_downloaded_response(message: Option<&'static str>) -> Response<Body> {
    let mut response = (
        StatusCode::SERVICE_UNAVAILABLE,
        message.unwrap_or("Not downloaded yet; retry shortly"),
    )
        .into_response();
    add_retry_headers(response.headers_mut());
    response
}

/// Why [`Server::read_editable_bytes`] could not hand a note to an edit
/// endpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EditReadError {
    /// The read failed for a reason other than "not downloaded" (`404`, as
    /// before).
    NotFound,
    /// The provider did not deliver the note in time (`503` + `Retry-After`).
    NotDownloaded,
    /// The blocking read task itself failed (`500`).
    Failed,
    /// A line-level write needs text; the file is not UTF-8 (`400`).
    NotUtf8,
}

impl IntoResponse for EditReadError {
    fn into_response(self) -> Response {
        match self {
            Self::NotFound => (StatusCode::NOT_FOUND, "File not found").into_response(),
            Self::NotDownloaded => {
                not_downloaded_response(Some("Note is still downloading; retry shortly"))
            }
            Self::Failed => (StatusCode::INTERNAL_SERVER_ERROR, "Read failed").into_response(),
            Self::NotUtf8 => (StatusCode::BAD_REQUEST, "File is not valid UTF-8").into_response(),
        }
    }
}

/// Whether a render failed because the note's bytes are not on this device
/// ([`VaultError::NotDownloaded`], which crosses `io::Error` as
/// `WouldBlock`). No desktop read produces it.
fn is_not_downloaded(error: &MbrError) -> bool {
    match error {
        MbrError::Markdown(markdown) => is_not_downloaded_markdown(markdown),
        _ => false,
    }
}

/// [`is_not_downloaded`] for the markdown layer's own error type.
fn is_not_downloaded_markdown(error: &mbr_core::errors::MarkdownError) -> bool {
    error.is_not_downloaded()
}

/// Logs a failed render under `context`.
///
/// A note that is not downloaded yet is an expected, transient state: its page
/// answers 503 "Downloading" with `Refresh: 2`, so the browser asks again every
/// couple of seconds until the provider delivers it, and each of those asks
/// would otherwise log an ERROR. That is DEBUG. Every other failure keeps ERROR.
fn log_render_failure(context: &str, error: &dyn std::fmt::Display, not_downloaded: bool) {
    if not_downloaded {
        tracing::debug!("{context}: not downloaded yet: {error}");
    } else {
        tracing::error!("{context}: {error}");
    }
}

/// Defense-in-depth containment check for a path the router is about to serve.
///
/// Returns `true` only when `path` **canonicalizes** inside the repository root
/// or inside the `static_folder` overlay (which may legitimately resolve
/// outside the root, e.g. `static_folder = "../static"`).
///
/// `Path::starts_with` on an un-canonicalized path is not enough: a symlink
/// whose target lives outside the root is lexically inside it, and both
/// `is_file()` and `ServeFile` follow symlinks. Every resolver in this crate is
/// supposed to reject that, so this is a second, independent gate rather than
/// the primary one.
///
/// A file inside an accepted symlink mount's target (`mount_targets`) is
/// served too: that is what a mount is. The targets come from the vault's own
/// table, so this stays independent of the resolver that produced `path`.
fn is_within_served_roots(
    path: &Path,
    base_dir: &Path,
    canonical_base_dir: Option<&Path>,
    static_folder: &str,
    mount_targets: impl FnOnce() -> Vec<PathBuf>,
) -> bool {
    let Ok(canonical) = path.canonicalize() else {
        return false;
    };
    let owned_base;
    let base = match canonical_base_dir {
        Some(cached) => Some(cached),
        None => {
            owned_base = base_dir.canonicalize().ok();
            owned_base.as_deref()
        }
    };
    if base.is_some_and(|base| canonical.starts_with(base)) {
        return true;
    }
    // Only pay for this canonicalize when the cheap check already failed.
    base_dir
        .join(static_folder)
        .canonicalize()
        .is_ok_and(|static_root| canonical.starts_with(static_root))
        || within_mount_targets(&canonical, &mount_targets())
}

/// Whether the GUI on this platform can show a file in the file manager (the
/// root crate's `external_open::reveal_in_file_manager`: Finder, Explorer,
/// `org.freedesktop.FileManager1`). Where it cannot, the info panel offers to
/// copy the path instead of a reveal button that would do nothing.
pub const REVEAL_IN_FILE_MANAGER: bool = cfg!(any(
    target_os = "macos",
    target_os = "windows",
    target_os = "linux"
));

/// The `file_location` template value (`window.extendedMeta.fileLocation`):
/// the note's absolute path as a reader writes it, and whether the page may
/// offer to reveal it. Only ever built for a GUI page.
fn file_location_json(md_path: &Path, reveal: bool) -> serde_json::Value {
    serde_json::json!({
        "path": mbr_core::outside_link::display_path(md_path),
        "reveal": reveal,
    })
}

pub struct Server {
    pub router: Router,
    pub port: u16,
    pub ip: [u8; 4],
    /// True when a native GUI window fronts this server. Only affects how the
    /// startup banner is announced; see [`Server::announce_listening`].
    pub gui_mode: bool,
    /// File watcher handle - kept alive for the lifetime of the server.
    /// When Server is dropped, this is dropped, stopping the watcher.
    #[cfg(feature = "watcher")]
    _watcher_handle: WatcherHandle,
    /// The repository index the router serves from.
    repo: Arc<Repo>,
    /// How [`Server::refresh`] applies what it finds, shared with the
    /// file-change task.
    changes: ChangeApplier,
    /// Files restored from [`EmbeddedStorage::snapshot`], when it was used.
    restored_files: Option<usize>,
    /// The templates the router renders with (shared: a reload is seen by
    /// every request), for [`Server::reload_templates`].
    templates: mbr_core::templates::Templates,
    /// The change channel: the watcher, the server's own writes and every
    /// live-reload WebSocket. Handed on to the next server by a configuration
    /// reload ([`Server::reinit`]), so the sockets and the watcher outlive it.
    file_change_tx: broadcast::Sender<mbr_core::change_event::FileChangeEvent>,
    /// The per-file write locks, handed on by a configuration reload like the
    /// change channel: a lock taken before the reload still holds after it.
    file_write_locks: Arc<FileWriteLocks>,
    /// See [`ServerConfig::report_updates`].
    report_updates: ReportUpdates,
    /// Set by [`Server::retire`]: the background tasks subscribed to
    /// `file_change_tx` stop at their next idle point. Only a reload retires a
    /// server — the channel it shares never closes, so nothing else would
    /// stop them.
    retired: tokio::sync::watch::Sender<bool>,
    /// What [`Repo::init`] was given, to tell whether the next server may
    /// keep this repository ([`Server::reinit`]). `None` for embedded storage,
    /// which is never carried over this way.
    repo_inputs: Option<serde_json::Value>,
    /// What the watcher was started with, to tell whether the next server may
    /// keep it.
    #[cfg(feature = "watcher")]
    watcher_inputs: serde_json::Value,
    oembed_cache: Arc<OembedCache>,
    oembed_cache_size: usize,
    link_tracking: bool,
}

/// The inputs a [`Repo`] is built from, as one comparable value. Two servers
/// with equal inputs index the same files the same way, so a configuration
/// reload can keep the repository (and every index built over it) instead of
/// rescanning. `None` for embedded storage.
fn repo_inputs(config: &ServerConfig) -> Option<serde_json::Value> {
    if config.embedded.is_some() {
        return None;
    }
    Some(serde_json::json!({
        "base_dir": config.base_dir,
        "static_folder": config.static_folder,
        "markdown_extensions": config.markdown_extensions,
        "ignore_dirs": config.ignore_dirs,
        "ignore_globs": config.ignore_globs,
        "index_file": config.index_file,
        "tag_sources": config.tag_sources,
        "relationship_types": config.relationship_types,
        "explicit_hidden_dirs": config.explicit_hidden_dirs,
        "symlink_mounts": config.symlink_mounts,
        "calendar": config.calendar,
    }))
}

/// The inputs the file watcher is started with ([`spawn_file_watcher`]).
#[cfg(feature = "watcher")]
fn watcher_inputs(config: &ServerConfig) -> serde_json::Value {
    serde_json::json!({
        "base_dir": config.base_dir,
        "template_folder": config.template_folder,
        "watcher_ignore_dirs": config.watcher_ignore_dirs,
        "ignore_globs": config.ignore_globs,
        "explicit_hidden_dirs": config.explicit_hidden_dirs,
        "embedded": config.embedded.is_some(),
    })
}

/// Resolves once `retired` is set by [`Server::retire`]. Never resolves when
/// the server was dropped without being retired: a server that is merely
/// dropped (a test keeping only its router) keeps its tasks, as it always has.
async fn until_retired(retired: &mut tokio::sync::watch::Receiver<bool>) {
    if retired.wait_for(|retired| *retired).await.is_err() {
        std::future::pending::<()>().await;
    }
}

/// Where the background thread parks the file watcher once it is running.
#[cfg(feature = "watcher")]
type WatcherHandle = Arc<std::sync::Mutex<Option<crate::watcher::FileWatcher>>>;

/// Starts the file watcher on a background thread so a large repository
/// cannot delay server startup, feeding `tx`. A watcher that fails to start
/// only disables events from disk: the channel and everything subscribed to
/// it keep working.
///
/// Without the `watcher` feature none of this exists and `tx` carries only
/// the server's own writes (task toggles, edits, uploads, renames).
///
/// The watcher also follows the repository's symlink mounts
/// ([`crate::watcher::FileWatcher::watch_mounts`]). Mounts are discovered by
/// the scan, which races this thread, so both sides sync under the handle's
/// lock: this thread when it parks the watcher, the scan
/// ([`sync_watched_mounts`]) when it finishes. Whichever runs second sees
/// what the other produced.
#[cfg(feature = "watcher")]
#[allow(clippy::too_many_arguments)]
fn spawn_file_watcher(
    watcher_handle: WatcherHandle,
    repo: Arc<Repo>,
    base_dir: PathBuf,
    template_folder: Option<PathBuf>,
    ignore_dirs: Vec<String>,
    ignore_globs: Vec<String>,
    explicit_hidden_dirs: Vec<PathBuf>,
    tx: broadcast::Sender<mbr_core::change_event::FileChangeEvent>,
) -> WatcherHandle {
    let watcher_handle_for_thread = Arc::clone(&watcher_handle);

    std::thread::spawn(move || {
        match crate::watcher::FileWatcher::new_with_sender(
            &base_dir,
            template_folder.as_deref(),
            &ignore_dirs,
            &ignore_globs,
            &explicit_hidden_dirs,
            tx,
        ) {
            Ok(watcher) => {
                tracing::info!("File watcher initialized successfully (background)");
                // Store the watcher in the shared handle so it stays alive
                // and can be properly dropped when Server is dropped
                if let Ok(mut guard) = watcher_handle_for_thread.lock() {
                    watcher.watch_mounts(&repo.mounts());
                    *guard = Some(watcher);
                }
            }
            Err(e) => {
                tracing::warn!(
                    "Failed to initialize file watcher: {}. Live reload disabled.",
                    e
                );
            }
        }
    });

    watcher_handle
}

/// Has the running file watcher (if it has started) follow every symlink
/// mount the repository has discovered so far. See [`spawn_file_watcher`].
#[cfg(feature = "watcher")]
fn sync_watched_mounts(watcher_handle: &WatcherHandle, repo: &Repo) {
    if let Ok(guard) = watcher_handle.lock()
        && let Some(watcher) = guard.as_ref()
    {
        watcher.watch_mounts(&repo.mounts());
    }
}

/// Most file changes in one batch that are applied file by file; a larger
/// batch is a full rescan.
const SURGICAL_THRESHOLD: usize = 50;

/// How long the change task gathers events before applying them.
const DEBOUNCE_DURATION: std::time::Duration = std::time::Duration::from_secs(2);

/// Everything a batch of file changes has to update: the repository index and
/// every index and cache derived from it. See [`ChangeApplier::apply`].
#[derive(Clone)]
struct ChangeApplier {
    repo: Arc<Repo>,
    base_dir: PathBuf,
    markdown_extensions: Vec<String>,
    listing_caches: ListingCaches,
    link_cache: Arc<LinkCache>,
    inbound_link_cache: Arc<InboundLinkCache>,
    inbound_index: Arc<InboundIndex>,
    link_index_config: LinkIndexConfig,
    index_lock: Arc<tokio::sync::Mutex<()>>,
    task_index: Arc<mbr_core::task_index::TaskIndex>,
    #[cfg(feature = "watcher")]
    watcher_handle: WatcherHandle,
}

/// Where a batch of change events came from, which decides how much of it is
/// trusted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ChangeSource {
    /// The watcher and the server's own writes: noisy (editors touch files,
    /// a checkout moves thousands), so modified non-markdown files are
    /// dropped and a large batch is a full rescan.
    Events,
    /// [`Server::refresh`]'s stat-diff: exact, one event per real change, so
    /// every event is applied, file by file, however many there are. A
    /// rescan would also re-read every note and drop the frontmatter the
    /// index kept for files that are listed but no longer downloaded.
    Diff,
}

impl ChangeApplier {
    /// Applies one batch of change events.
    ///
    /// For [`ChangeSource::Events`], small batches (<= [`SURGICAL_THRESHOLD`]
    /// events) are applied file by file and larger ones rescan. What the events
    /// of a small batch mean is first settled against the disk
    /// ([`Repo::resolve_changes`]): a renamed folder is one event however many
    /// files it holds. Modified non-markdown files are dropped (only a markdown
    /// file's contents feed an index). Every derived cache is dropped
    /// afterwards, since none of them re-checks mtimes.
    async fn apply(
        &self,
        pending_events: Vec<mbr_core::change_event::FileChangeEvent>,
        source: ChangeSource,
    ) {
        let markdown_extensions = self.markdown_extensions.clone();
        let is_relevant = move |event: &mbr_core::change_event::FileChangeEvent| match event.event {
            // A configuration reload, not a file change.
            mbr_core::change_event::ChangeEventType::Reloaded => false,
            mbr_core::change_event::ChangeEventType::Created
            | mbr_core::change_event::ChangeEventType::Deleted => true,
            mbr_core::change_event::ChangeEventType::Modified => {
                source == ChangeSource::Diff
                    || markdown_extensions
                        .iter()
                        .any(|ext| event.relative_path.ends_with(&format!(".{}", ext)))
            }
        };
        let relevant = pending_events
            .iter()
            .filter(|event| is_relevant(event))
            .count();
        let rescan = source == ChangeSource::Events && relevant > SURGICAL_THRESHOLD;

        let repo = Arc::clone(&self.repo);
        let base_dir = self.base_dir.clone();
        let inbound_index = Arc::clone(&self.inbound_index);
        let link_index_cfg = self.link_index_config.clone();
        let index_lock = Arc::clone(&self.index_lock);
        let task_index = Arc::clone(&self.task_index);
        #[cfg(feature = "watcher")]
        let watcher_handle = Arc::clone(&self.watcher_handle);

        let periodic_changed = if !rescan {
            // Serialized against the initial index build, which an edit
            // interleaving with it could be undone by (see
            // `backlinks::apply_file_changes`).
            let _index_guard = index_lock.lock().await;
            let applied = tokio::task::spawn_blocking(move || {
                #[cfg(feature = "watcher")]
                let known_mounts = repo.mounts().len();
                // Surgical invalidation: update individual files. A diff is
                // exact as it is.
                let mut changes = match source {
                    ChangeSource::Events => repo.resolve_changes(&pending_events),
                    ChangeSource::Diff => pending_events,
                };
                changes.retain(is_relevant);
                if changes.is_empty() {
                    return changes;
                }
                tracing::debug!("Surgical invalidation for {} file(s)", changes.len());
                // The task index is patched per file, after the repository
                // (a no-op until it has actually been built).
                mbr_core::backlinks::apply_file_changes(
                    &repo,
                    &inbound_index,
                    &link_index_cfg,
                    &changes,
                    |abs_path, event| task_index.invalidate_file(abs_path, event, &repo),
                );
                // A folder that was moved in can hold links out.
                #[cfg(feature = "watcher")]
                if repo.mounts().len() > known_mounts {
                    sync_watched_mounts(&watcher_handle, &repo);
                }
                changes
            })
            .await;
            match applied {
                // A folder that was added or removed changes its parent's
                // listing even when it holds no file.
                Ok(changes) if changes.is_empty() && relevant == 0 => return,
                Ok(changes) => changes.iter().any(|event| {
                    may_change_periodic_index(
                        Path::new(&event.relative_path),
                        &self.markdown_extensions,
                    )
                }),
                Err(_) => true,
            }
        } else {
            // Too many changes — full rescan
            tracing::info!("Full rescan triggered: {relevant} file changes exceed threshold");
            tokio::task::spawn_blocking(move || {
                repo.full_rescan();
                // A rescan can discover links created since startup.
                #[cfg(feature = "watcher")]
                sync_watched_mounts(&watcher_handle, &repo);
                // Every page may have changed, so rebuild rather than
                // patch. `populate_inbound_index` re-marks it ready; the
                // stale index stays queryable in the meantime, which is
                // better than falling back to a full-repo grep per page.
                if inbound_index.is_ready() {
                    populate_inbound_index(&repo, &inbound_index, &link_index_cfg);
                }
                // Same reasoning for tasks: too many files moved for a
                // per-file patch to be cheaper than one read pass. Still
                // a no-op unless somebody has actually used tasks.
                task_index.rebuild_if_built(&repo);
                let _ = base_dir; // keep alive for potential future use
            })
            .await
            .ok();
            true
        };

        // The repository changed, so every cache derived from file
        // contents may be stale. Drop them all; they are rebuilt lazily
        // on the next render/links.json from the freshly invalidated
        // repo.
        invalidate_derived_caches(
            &self.listing_caches,
            &self.link_cache,
            &self.inbound_link_cache,
            periodic_changed,
        );
    }
}

/// Configuration for initializing a Server instance.
///
/// This struct consolidates all parameters needed by `Server::init`,
/// making it easier to construct and pass around configuration.
///
/// # Example
///
/// ```ignore
/// use mbr_server::server::ServerConfig;
/// use mbr_core::config::Config;
///
/// let config = Config::default();
/// let server_config = ServerConfig::from(&config)
///     .with_gui_mode(false)
///     .with_log_filter(Some("mbr=debug"));
/// let server = Server::init(server_config)?;
/// ```
#[derive(Clone)]
pub struct ServerConfig {
    pub ip: [u8; 4],
    pub port: u16,
    pub base_dir: std::path::PathBuf,
    pub static_folder: String,
    pub markdown_extensions: Vec<String>,
    pub ignore_dirs: Vec<String>,
    pub ignore_globs: Vec<String>,
    pub watcher_ignore_dirs: Vec<String>,
    /// Repo-relative hidden directories named on the command line, exempt from
    /// the scanner's and watcher's leading-dot rule. See
    /// [`mbr_core::config::explicit_hidden_dirs`].
    pub explicit_hidden_dirs: Vec<std::path::PathBuf>,
    /// Read-only symlink mounts on (the default) or off
    /// (`Config::no_symlink_mounts`, the operator's kill switch).
    pub symlink_mounts: bool,
    pub index_file: String,
    pub oembed_timeout_ms: u64,
    pub oembed_cache_size: usize,
    /// Budget in bytes for the video/PDF metadata cache (cover images,
    /// chapters, captions). Separate from `oembed_cache_size`, which sizes a
    /// text-metadata cache.
    #[cfg(feature = "media-metadata")]
    pub media_cache_size: usize,
    pub template_folder: Option<std::path::PathBuf>,
    pub sort: Vec<SortField>,
    pub gui_mode: bool,
    pub theme: String,
    pub log_filter: Option<String>,
    pub link_tracking: bool,
    /// Enable typed relationship tracking.
    pub relationship_tracking: bool,
    /// Configured relation types (for the relationship index + site.json).
    pub relationship_types: Vec<RelationType>,
    pub tag_sources: Vec<TagSource>,
    pub sidebar_style: String,
    pub sidebar_max_items: usize,
    /// Depth (hops) of the sidebar mini graph neighborhood (1-5).
    pub graph_depth: usize,
    /// Concentric-mode growth threshold for the flashcard deck (0 < t ≤ 1).
    pub flashcards_concentric_threshold: f64,
    /// Draw review-progress indicators on flashcard notes' reading view.
    pub flashcards_progress_indicators: bool,
    /// The repository's `[slides]` deck defaults, for `__MBR_CONFIG__.slides`.
    pub slides: mbr_core::slides::SlideSettings,
    /// The repository's `[calendar]` table: which notes are periodic, which
    /// frontmatter fields date a note, and `__MBR_CONFIG__.calendar`.
    pub calendar: mbr_core::calendar::CalendarConfig,
    pub title_prefix: String,
    pub title_suffix: String,
    /// Highlight blocks beginning with an incomplete marker (TK/TODO/FIXME/XXX).
    pub mark_incomplete: bool,
    /// Marker strings used by the incomplete-block highlighter.
    pub incomplete_markers: Vec<String>,
    /// Enable the task browser (`POST /.mbr/tasks`).
    pub tasks_enabled: bool,
    /// Emit `data-mbr-line` source lines on block elements.
    pub review_enabled: bool,
    /// Maintain the `@done(...)` annotation when `POST /.mbr/task` toggles a
    /// task's status.
    pub tasks_stamp_done: bool,
    /// Where the task panel's Show filter starts (`tasks`/`markers`/`all`).
    pub tasks_default_include: IncludeFilter,
    /// Globs matched against repo-relative paths whose files are kept out of the
    /// task index (e.g. `templates/**`). Empty by default.
    pub tasks_ignore_globs: Vec<String>,
    /// Enable the in-browser markdown editing endpoints.
    pub edit_enabled: bool,
    /// Require the editing token even for loopback callers.
    pub edit_require_token_on_loopback: bool,
    /// Argon2 PHC hash of the shared editing token (server-side only).
    pub edit_token_hash: Option<String>,
    /// Maximum size in bytes of a single asset uploaded via `/.mbr/upload`.
    pub upload_max_bytes: usize,
    /// The most bytes one page rendered through a template may have
    /// (`template_output_max_bytes`, see [`mbr_core::template_guard`]). An
    /// app opening repositories it did not write may set this after
    /// [`ServerConfig::from`], since a repository's `.mbr/config.toml` can
    /// change the configured value.
    pub template_output_max_bytes: usize,
    #[cfg(feature = "media-metadata")]
    pub transcode_enabled: bool,
    /// Storage (and optionally a saved index) supplied by an app that embeds
    /// the server, instead of the directory scan of `base_dir` the desktop
    /// does. `None` everywhere but the iOS app (`mbr_ffi::mobile`); see
    /// [`EmbeddedStorage`].
    pub embedded: Option<EmbeddedStorage>,
    /// Why the repository's configuration could not be loaded, when the
    /// server runs without it instead of failing: the iOS app falls back to
    /// the defaults, a [`crate::live::LiveServer`] reload keeps the last
    /// configuration that loaded. Reported on every page's `errors.json` as
    /// `config_parse_error`. `None` at a desktop launch, which refuses to
    /// start on a broken file.
    pub config_problem: Option<String>,
    /// HTML an embedding app adds to the `<head>` of every page, after mbr's
    /// own CSS (and after the `theme_vars` style). Emitted verbatim: it is
    /// the host's markup, never a repository's. `None` (the default, and
    /// what [`ServerConfig::from`] gives) adds nothing. See
    /// [`mbr_core::host_head`].
    pub extra_head_html: Option<String>,
    /// CSS custom properties an embedding app sets on every page
    /// (`--pico-primary` → `light-dark(#7c3aed, #a78bfa)`), emitted as one
    /// `:root` rule with `!important` in an inline `<style>`. Validated at
    /// [`Server::init`], which refuses a name or value that could leave its
    /// declaration ([`ServerError::HostHead`]). Empty by default.
    pub theme_vars: std::collections::BTreeMap<String, String>,
    /// `Content-Security-Policy` header per route class (rendered pages,
    /// repository files served as they are, mbr's `/.mbr/` UI). Empty by
    /// default: no header. [`ServerConfig::from`] takes the repository's
    /// `[content_security_policy]` table; an embedding app sets it after,
    /// e.g. to [`mbr_core::csp::ContentSecurityPolicy::sandbox_user_content`].
    /// A value that is not a valid header value fails [`Server::init`]
    /// ([`ServerError::ContentSecurityPolicy`]).
    pub content_security_policy: mbr_core::csp::ContentSecurityPolicy,
    /// What a page render does with HTML written in a note (see
    /// [`mbr_core::raw_html`]). [`ServerConfig::from`] takes `raw_html` from
    /// the configuration; an embedding app that must not let a repository
    /// lower its choice uses
    /// [`mbr_core::raw_html::RawHtmlPolicy::strictest`].
    pub raw_html: mbr_core::raw_html::RawHtmlPolicy,
    /// Fence languages the embedding app renders itself: such a fence is
    /// `<pre data-mbr-claimed="LANG"><code class="language-LANG">`, and mbr
    /// neither highlights it nor treats it as mermaid or math (see
    /// [`mbr_core::fences`]). [`ServerConfig::from`] takes
    /// `claimed_languages` from the configuration; an app adds its own.
    pub claimed_languages: Vec<String>,
    /// Fences rendered folded in `<details class="mbr-fence-collapsed">`, by
    /// language and note `type:` (see [`mbr_core::fences`]).
    /// [`ServerConfig::from`] takes `collapsed_fences` from the
    /// configuration (default: `ledgeline-report` on `type: report`).
    pub collapsed_fences: Vec<mbr_core::fences::CollapsedFence>,
    /// Regions between two marker comments rendered folded in
    /// `<details class="mbr-region-collapsed">`, by note `type:` (see
    /// [`mbr_core::fences`]). [`ServerConfig::from`] takes
    /// `collapsed_regions` from the configuration (default:
    /// `ledgeline-report:data` … `/ledgeline-report:data` on `type: report`).
    pub collapsed_regions: Vec<mbr_core::fences::CollapsedRegion>,
    /// Whether mbr's page-level single-key shortcuts (`/`, `e`, `j`/`k`,
    /// `g g`, …) are on. `true` (the default, and what
    /// [`ServerConfig::from`] gives) keeps them; an embedding app that owns
    /// the keyboard sets `false`, and pages publish it as
    /// `__MBR_CONFIG__.pageShortcuts`. Keys inside mbr's panels and Reveal's
    /// slide keys work either way; the reading actions stay callable as
    /// `window.mbr.scroll*`.
    pub page_shortcuts: bool,
    /// Note types whose per-note page template (`template:`) is ignored, so
    /// such a note always renders with `index.html` and its frontmatter cannot
    /// pull in a repository `.html` file (and the scripts that file loads).
    /// `"*"` means every note. [`ServerConfig::from`] takes
    /// `page_templates_disabled_for` from the configuration; an embedding app
    /// adds its own. See
    /// [`mbr_core::page_template::requested_template_unless_disabled`].
    pub page_templates_disabled_for: Vec<String>,
    /// Whether pages offer "Update charts and tables" on Ledgeline reports.
    /// Off, and stays off, for everyone but mbr's own window: only that window
    /// answers the button (over IPC, never HTTP), so `mbr -s` and embedding
    /// apps have nothing to set here. See [`ReportUpdates`].
    pub report_updates: ReportUpdates,
}

/// A switch the app window shares with its server: whether report pages show
/// the "Update charts and tables" button (`__MBR_CONFIG__.reportUpdate`).
///
/// Shared (clones are one switch) and read on every render, because the window
/// looks for `ledgeline-reporter` on another thread and may finish after the
/// server started. It only shows a button. The server never runs anything: the
/// window that owns the switch does, when the reader asks.
#[derive(Clone, Debug, Default)]
pub struct ReportUpdates(Arc<std::sync::atomic::AtomicBool>);

impl ReportUpdates {
    /// Offers the button from the next rendered page on, or stops offering it.
    pub fn offer(&self, on: bool) {
        self.0.store(on, std::sync::atomic::Ordering::Relaxed);
    }

    /// Whether the button is offered.
    pub fn offered(&self) -> bool {
        self.0.load(std::sync::atomic::Ordering::Relaxed)
    }
}

/// The repository storage an embedding app hands the server.
///
/// With one, the server:
///
/// - reads and writes the repository only through `vault` (it still renders
///   templates and serves `.mbr/` assets from `base_dir` when that is a real
///   directory, and from the compiled-in defaults otherwise);
/// - starts no filesystem watcher — an embedding platform without change
///   events (iOS) calls [`Server::refresh`] instead, which needs the
///   per-file stamps the repository then records
///   ([`Repo::with_change_tracking`]);
/// - restores `snapshot`, when given and still valid, instead of scanning:
///   navigation, `site.json` and metadata search are answered from it
///   immediately, and a [`Server::refresh`] brings it up to date.
///
/// Symlink mounts and an external static overlay are whatever `vault` itself
/// provides; `ServerConfig::symlink_mounts` does not apply.
#[derive(Clone)]
pub struct EmbeddedStorage {
    pub vault: Arc<dyn Vault>,
    pub snapshot: Option<mbr_core::repo::RepoSnapshot>,
}

impl ServerConfig {
    /// Set whether the server is running in GUI mode (native window).
    #[must_use]
    pub fn with_gui_mode(mut self, gui_mode: bool) -> Self {
        self.gui_mode = gui_mode;
        self
    }

    /// Set the log filter for tracing (e.g., "mbr=debug,tower_http=warn").
    #[must_use]
    pub fn with_log_filter(mut self, filter: Option<&str>) -> Self {
        self.log_filter = filter.map(|s| s.to_string());
        self
    }
}

impl From<&mbr_core::config::Config> for ServerConfig {
    fn from(config: &mbr_core::config::Config) -> Self {
        Self {
            ip: config.host.0,
            port: config.port,
            base_dir: config.root_dir.clone(),
            static_folder: config.static_folder.clone(),
            markdown_extensions: config.markdown_extensions.clone(),
            ignore_dirs: config.ignore_dirs.clone(),
            ignore_globs: config.ignore_globs.clone(),
            watcher_ignore_dirs: config.watcher_ignore_dirs.clone(),
            explicit_hidden_dirs: config.explicit_hidden_dirs.clone(),
            symlink_mounts: !config.no_symlink_mounts,
            index_file: config.index_file.clone(),
            oembed_timeout_ms: config.oembed_timeout_ms,
            oembed_cache_size: config.oembed_cache_size,
            #[cfg(feature = "media-metadata")]
            media_cache_size: config.media_cache_size,
            template_folder: config.template_folder.clone(),
            sort: config.sort.clone(),
            gui_mode: false, // Default to server mode
            theme: config.theme.clone(),
            log_filter: None, // Set via with_log_filter()
            link_tracking: config.link_tracking,
            relationship_tracking: config.relationship_tracking,
            relationship_types: config.relationship_types.clone(),
            tag_sources: config.tag_sources.clone(),
            sidebar_style: config.sidebar_style.clone(),
            sidebar_max_items: config.sidebar_max_items,
            graph_depth: config.graph_depth,
            flashcards_concentric_threshold: config.flashcards_concentric_threshold,
            flashcards_progress_indicators: config.flashcards_progress_indicators,
            slides: config.slides.clone(),
            calendar: config.calendar.clone(),
            title_prefix: config.title_prefix.clone(),
            title_suffix: config.title_suffix.clone(),
            // Server/GUI default: on unless config overrides.
            mark_incomplete: config.mark_incomplete.unwrap_or(true),
            incomplete_markers: config.incomplete_markers.clone(),
            tasks_enabled: config.tasks_enabled,
            review_enabled: config.review_enabled,
            tasks_stamp_done: config.tasks_stamp_done,
            tasks_default_include: config.tasks_default_include,
            tasks_ignore_globs: config.tasks_ignore_globs.clone(),
            edit_enabled: config.edit_enabled,
            edit_require_token_on_loopback: config.edit_require_token_on_loopback,
            edit_token_hash: config.edit_token_hash.clone(),
            upload_max_bytes: config.upload_max_bytes,
            template_output_max_bytes: config.template_output_max_bytes,
            #[cfg(feature = "media-metadata")]
            transcode_enabled: config.transcode,
            embedded: None,
            config_problem: None,
            extra_head_html: None,
            theme_vars: std::collections::BTreeMap::new(),
            content_security_policy: config.content_security_policy.clone(),
            raw_html: config.raw_html,
            claimed_languages: config.claimed_languages.clone(),
            collapsed_fences: config.collapsed_fences.clone(),
            collapsed_regions: config.collapsed_regions.clone(),
            page_shortcuts: true,
            report_updates: ReportUpdates::default(),
            page_templates_disabled_for: config.page_templates_disabled_for.clone(),
        }
    }
}

impl ServerState {
    /// The canonical targets of every symlink mount accepted so far, for the
    /// path-based serving checks ([`is_within_served_roots`],
    /// [`validate_media_path_with_mounts`]).
    fn mount_targets(&self) -> Vec<PathBuf> {
        self.repo
            .mounts()
            .into_iter()
            .map(|(_, mount)| mount.target)
            .collect()
    }

    /// Refuses a write into a read-only symlink mount (`403`), before any lock
    /// is taken or byte read. The vault refuses it again at the write itself.
    fn refuse_read_only(&self, key: &Path) -> Result<(), FileOpError> {
        let path = self.vault_path(key)?;
        let vault = self.vault();
        let canonical = path
            .ancestors()
            .find(|ancestor| matches!(vault.stat(ancestor), Ok(Some(_))))
            .and_then(|existing| vault.canonicalize(&existing).ok());
        if vault.is_read_only(&path) || canonical.is_some_and(|c| vault.is_read_only(&c)) {
            return Err(FileOpError::ReadOnly);
        }
        Ok(())
    }

    /// The defense-in-depth containment check for a resolved key, before it
    /// is served: [`is_within_served_roots`] wherever the key is a real file.
    ///
    /// A key with no [`Vault::local_path`] names nothing on disk, so there is
    /// no symlink to escape through: it was produced from a [`VaultPath`],
    /// which cannot leave its vault, and the vault itself resolved it. That
    /// key is served. The desktop's vault always has local paths, so it
    /// always takes the filesystem check.
    ///
    /// A file the vault reports not downloaded may have nothing on disk under
    /// its own name (an iCloud `.name.icloud` placeholder), so the filesystem
    /// check cannot see it. It is still answered — with "downloading" — since
    /// the resolver only produces such a key under a parent the vault itself
    /// canonicalized inside the repository. Asked only when the check failed,
    /// so the desktop (whose vault answers `Local` with no I/O) pays nothing.
    fn is_served(&self, key: &Path) -> bool {
        match self.repo.locate(key) {
            Some((vault, path)) if vault.local_path(&path).is_none() => true,
            located => {
                is_within_served_roots(
                    key,
                    self.base_dir.as_path(),
                    self.canonical_base_dir.as_deref(),
                    &self.static_folder,
                    || self.mount_targets(),
                ) || located.is_some_and(|(vault, path)| {
                    vault.availability(&path) == Availability::NotDownloaded
                })
            }
        }
    }

    /// The repository's storage. Every read and write a handler makes on the
    /// user's files goes through it ([`mbr_core::vault`]).
    fn vault(&self) -> &dyn Vault {
        self.repo.vault().as_ref()
    }

    /// The vault path of an index key — a path the resolver or
    /// `resolve_new_target` produced. A key outside the vault is a traversal.
    fn vault_path(&self, key: &Path) -> Result<VaultPath, FileOpError> {
        Ok(self.vault().vault_path(key)?)
    }

    /// Whether anything (file or directory, links followed) is at `key`, as
    /// `Path::exists` answered.
    fn key_exists(&self, key: &Path) -> bool {
        self.vault_path(key)
            .is_ok_and(|path| matches!(self.vault().stat(&path), Ok(Some(_))))
    }

    /// The periodic-note index, memoized beside the `site.json` body and
    /// dropped by a change batch that can affect it, so it is built at most
    /// once per such batch — by one request, the others waiting for it.
    /// `None` while `[calendar] enabled = false` (no build at all) or before
    /// the initial scan has finished (a partial index would be memoized as
    /// if complete).
    fn periodic_index(&self) -> Option<Arc<mbr_core::calendar::PeriodicIndex>> {
        if !self.calendar.enabled() || !self.repo.is_scan_complete() {
            return None;
        }
        // Cloned out so the build runs without the cache lock: site.json
        // readers are never held up by it.
        let cell = self.site_json_cache.read().periodic_cell();
        let index = cell.get_or_init(|| {
            let started = Instant::now();
            let index = Arc::new(self.repo.periodic_index());
            tracing::debug!(
                "Periodic index built in {:?}: {} periods",
                started.elapsed(),
                index.len()
            );
            index
        });
        Some(Arc::clone(index))
    }

    /// The prev / next / up bar for the note at `md_path` (an index key),
    /// when it is a periodic note.
    fn calendar_nav(
        &self,
        md_path: &Path,
        relative_md_path: &Path,
    ) -> Option<mbr_core::calendar::CalendarNav> {
        // No `enabled` check: with the calendar off no note has a period
        // (`CalendarRules`), so this returns before the index is asked. The
        // index entry is the scan's answer; a note the index does not
        // hold yet (created a moment ago) is judged by its path alone, which
        // is all a period depends on.
        let period = self
            .repo
            .markdown_files
            .pin()
            .get(md_path)
            .map(|info| info.calendar.and_then(|c| c.period))
            .unwrap_or_else(|| {
                self.repo
                    .calendar_rules()
                    .resolve(relative_md_path, None)
                    .and_then(|c| c.period)
            })?;
        Some(self.periodic_index()?.nav(&period))
    }

    /// Whether `key` is an existing directory, as `Path::is_dir` answered.
    fn key_is_dir(&self, key: &Path) -> bool {
        self.vault_path(key)
            .is_ok_and(|path| self.vault().is_dir(&path))
    }

    /// The path-resolver inputs for this server's repository: its vault and
    /// static overlay ([`Repo::vault`], [`Repo::static_vault`]) plus the
    /// configured resolution settings. One definition, so every handler
    /// resolves a URL against the same storage the index was scanned from.
    fn resolver_config<'a>(&'a self, tag_url_sources: &'a [String]) -> PathResolverConfig<'a> {
        PathResolverConfig {
            vault: self.repo.vault().as_ref(),
            static_vault: self.repo.static_vault().map(|vault| vault.as_ref()),
            static_folder: &self.static_folder,
            markdown_extensions: &self.markdown_extensions,
            index_file: &self.index_file,
            tag_sources: tag_url_sources,
            exempt_hidden_dirs: self.repo.exempt_hidden_dirs(),
        }
    }
}

#[derive(Clone)]
pub struct ServerState {
    /// IPv4 address the server was configured to bind. Used to validate the
    /// `Host` header on editing requests (anti DNS-rebinding).
    pub bind_ip: [u8; 4],
    pub base_dir: std::path::PathBuf,
    /// Pre-computed canonical base directory for path resolution (avoids per-request canonicalize)
    pub canonical_base_dir: Option<std::path::PathBuf>,
    pub static_folder: String,
    pub markdown_extensions: Vec<String>,
    pub ignore_dirs: Vec<String>,
    pub ignore_globs: Vec<String>,
    pub index_file: String,
    pub templates: mbr_core::templates::Templates,
    pub repo: Arc<Repo>,
    pub oembed_timeout_ms: u64,
    pub file_change_tx: Option<broadcast::Sender<mbr_core::change_event::FileChangeEvent>>,
    /// Optional template folder that overrides default .mbr/ and compiled defaults
    pub template_folder: Option<std::path::PathBuf>,
    /// Sort configuration for file listings
    pub sort: Vec<SortField>,
    /// Whether the server is running in GUI mode (native window) vs browser mode
    pub gui_mode: bool,
    /// Theme for Pico CSS selection (e.g., "default", "amber", "fluid", "fluid.jade")
    pub theme: String,
    /// Cache for OEmbed page metadata to avoid redundant network requests
    pub oembed_cache: Arc<OembedCache>,
    /// Cache for dynamically generated video metadata (covers, chapters, captions)
    #[cfg(feature = "media-metadata")]
    pub video_metadata_cache: Arc<VideoMetadataCache>,
    /// Whether video transcoding is enabled
    #[cfg(feature = "media-metadata")]
    pub transcode_enabled: bool,
    /// Cache for HLS playlists and transcoded segments
    #[cfg(feature = "media-metadata")]
    pub hls_cache: Arc<HlsCache>,
    /// Single-flight guard for video metadata extraction: maps a metadata cache
    /// key to a `Notify` while an extraction is in progress, so a gallery with N
    /// references to the same clip only spawns one ffmpeg decode (others await).
    #[cfg(feature = "media-metadata")]
    pub metadata_inflight: Arc<papaya::HashMap<String, Arc<tokio::sync::Notify>>>,
    /// Cache of probed video resolutions keyed by path+mtime, so repeated HLS
    /// requests for an unchanged file never re-run a blocking ffmpeg demux.
    #[cfg(feature = "media-metadata")]
    pub video_resolution_cache:
        Arc<papaya::HashMap<String, mbr_core::video_transcode::VideoResolution>>,
    /// Cache of playback-compatibility probes keyed by path+mtime. Both
    /// outcomes are cached, so a page reload never re-opens an unchanged file,
    /// and an edited file is transparently re-probed.
    #[cfg(feature = "media-metadata")]
    pub media_compat_cache:
        Arc<papaya::HashMap<String, mbr_core::video_metadata::PlaybackCompatibility>>,
    /// Per-directory memoized sibling navigation lists (prev/next). Avoids an
    /// O(repo) scan on every markdown render; invalidated when files change.
    ///
    /// Doubles as the *file* half of a directory listing: the listing for a
    /// directory is exactly the sorted sibling list of the files it contains.
    pub sibling_nav_cache: Arc<papaya::HashMap<PathBuf, Arc<Vec<serde_json::Value>>>>,
    /// Per-directory memoized immediate-subdirectory lists, the other half of a
    /// directory listing. Invalidated alongside `sibling_nav_cache`.
    pub subdir_cache: Arc<papaya::HashMap<PathBuf, Arc<Vec<serde_json::Value>>>>,
    /// Fully rendered `/.mbr/site.json` body.
    ///
    /// The payload is a pure function of the repository index, but mbr is a
    /// multi-page app: `shared.ts` fetches it on *every* navigation, and
    /// rebuilding it re-serializes every markdown file's frontmatter each time.
    /// Cleared whenever the repo changes (alongside `sibling_nav_cache`) and
    /// rebuilt lazily on the next request.
    pub site_json_cache: Arc<parking_lot::RwLock<SiteJsonCache>>,
    /// Whether bidirectional link tracking is enabled
    pub link_tracking: bool,
    /// Whether typed relationship tracking is enabled
    pub relationship_tracking: bool,
    /// Configured relation types (for directory-scan temp repos + site.json)
    pub relationship_types: Vec<RelationType>,
    /// Cache for outbound links extracted during page renders
    pub link_cache: Arc<LinkCache>,
    /// Cache for inbound links discovered via grep
    pub inbound_link_cache: Arc<InboundLinkCache>,
    /// Repository-wide backlink index, built once in the background after the
    /// initial scan and maintained incrementally by the watcher. Until it
    /// reports ready, `links.json` falls back to the per-page grep below.
    pub inbound_index: Arc<InboundIndex>,
    /// Bounds concurrent inbound-link greps: each cache miss walks the whole
    /// repository, and the sidebar mini graph fans out many links.json
    /// requests at once, so at most two full-repo walks run at a time.
    pub inbound_grep_semaphore: Arc<tokio::sync::Semaphore>,
    /// Single-flight guard for inbound-link greps: maps a page URL path to a
    /// `Notify` while a grep is in progress, so N concurrent links.json
    /// requests for the same page trigger one repo walk (others await).
    pub inbound_grep_inflight: Arc<papaya::HashMap<String, Arc<tokio::sync::Notify>>>,
    /// Tag sources for frontmatter extraction
    pub tag_sources: Vec<TagSource>,
    /// Sidebar navigation style ("panel" for mbr-browse, "single" for mbr-browse-single)
    pub sidebar_style: String,
    /// Maximum items per section in sidebar navigation
    pub sidebar_max_items: usize,
    /// Depth (hops) of the sidebar mini graph neighborhood (1-5)
    pub graph_depth: usize,
    /// Concentric-mode growth threshold, for `__MBR_CONFIG__`.
    pub flashcards_concentric_threshold: f64,
    /// Whether flashcard notes draw reading-view progress indicators.
    pub flashcards_progress_indicators: bool,
    /// The repository's `[slides]` deck defaults.
    pub slides: mbr_core::slides::SlideSettings,
    /// The repository's `[calendar]` table as pages publish it, serialized
    /// once at startup.
    pub calendar: Arc<page_context::CalendarChrome>,
    /// How page renders treat links that leave the repository (mount mapping,
    /// else `/.mbr/outside/`), built once: it holds the canonical `$HOME`.
    pub outside_links: mbr_core::outside_link::OutsideLinkContext,
    /// Text to prepend to all page titles
    pub title_prefix: String,
    /// Text to append to all page titles
    pub title_suffix: String,
    /// Highlight blocks beginning with TK/TODO/FIXME/XXX (default on in server/GUI).
    pub mark_incomplete: bool,
    /// Marker strings used by the incomplete-block highlighter.
    pub incomplete_markers: Vec<String>,
    /// Claimed fence languages and collapsed fences, for page renders.
    pub fences: mbr_core::fences::FenceRules,
    /// Note types whose `template:` is ignored (`ServerConfig`'s field).
    pub page_templates_disabled_for: Vec<String>,
    /// Whether the task browser (`POST /.mbr/tasks`) is enabled.
    pub tasks_enabled: bool,
    /// Whether block elements carry `data-mbr-line` source lines.
    pub review_enabled: bool,
    /// Whether `POST /.mbr/task` maintains the `@done(...)` annotation when it
    /// toggles a task's status.
    pub tasks_stamp_done: bool,
    /// Where the task panel's Show filter starts (`tasks`/`markers`/`all`).
    /// Reaches the frontend as `window.__MBR_CONFIG__.tasksDefaultInclude`;
    /// the query endpoint itself has no opinion, since the panel always sends
    /// an explicit `include`.
    pub tasks_default_include: IncludeFilter,
    /// Lazy index of the repository's markdown tasks.
    ///
    /// Deliberately *not* built at startup: it is filled on the first task
    /// query and then kept fresh by the watcher, so a server whose user never
    /// opens the task panel never pays for a full-repo read pass.
    pub task_index: Arc<mbr_core::task_index::TaskIndex>,
    /// Whether the in-browser markdown editing endpoints are enabled.
    pub edit_enabled: bool,
    /// Require the editing token even for loopback callers.
    pub edit_require_token_on_loopback: bool,
    /// Argon2 PHC hash of the shared editing token (never sent to the frontend).
    pub edit_token_hash: Option<String>,
    /// Maximum size in bytes of a single asset uploaded via `/.mbr/upload`.
    pub upload_max_bytes: usize,
    /// See [`ServerConfig::config_problem`].
    pub config_problem: Option<String>,
    /// See [`ServerConfig::raw_html`].
    pub raw_html: mbr_core::raw_html::RawHtmlPolicy,
    /// Serializes read-patch-write cycles on one file across the in-place
    /// write endpoints (`/.mbr/edit`, `/.mbr/task`, `/.mbr/flashcard-review`).
    pub file_write_locks: Arc<FileWriteLocks>,
    /// See [`ServerConfig::report_updates`].
    pub report_updates: ReportUpdates,
    /// Applies index changes; a page render uses it to index a note that
    /// arrived from a file provider since the scan (see
    /// [`Server::index_note_if_arrived`]).
    changes: ChangeApplier,
}

/// JSON body for `POST /.mbr/edit/{*path}`.
#[derive(serde::Deserialize)]
pub struct EditRequest {
    /// Full new file contents (frontmatter + body, recombined by the client).
    pub content: String,
    /// SHA-256 hex of the content the client loaded, for optimistic concurrency.
    pub base_hash: String,
}

/// JSON body for `POST /.mbr/task`.
///
/// `expected` is the per-line analogue of [`EditRequest::base_hash`]: it is what
/// makes it safe to patch one line of a file without holding the whole file.
#[derive(serde::Deserialize)]
pub struct TaskToggleRequest {
    /// Repo-relative **filesystem** path of the file to patch (with extension),
    /// the same convention as `/.mbr/raw` and `/.mbr/edit`.
    pub path: String,
    /// 1-based source line of the task.
    pub line: u32,
    /// The exact current text of that line, verbatim. The line terminator is
    /// ignored, everything else must match byte for byte.
    pub expected: String,
    /// Target status: `open`, `done` or `canceled`.
    pub to: mbr_core::tasks::TaskStatus,
    /// The version of the file the client's line numbers come from
    /// ([`mbr_core::edit_auth::content_hash`], as `/.mbr/raw` and the page's
    /// `markdown_source_hash` report it). When present, a file that is any
    /// other version is a `409` even if `expected` happens to match: a line
    /// added above the task moves a *different* task onto `line`. Optional so
    /// that older clients keep the line-only check.
    #[serde(default)]
    pub base_hash: Option<String>,
}

/// Response for a successful `POST /.mbr/task`.
#[derive(serde::Serialize)]
pub struct TaskToggleResponse {
    /// The line that was patched, echoed back.
    pub line: u32,
    /// Its new text, without the terminator — including any `@done(...)` the
    /// server added or removed, which the client cannot predict.
    pub text: String,
    /// The fingerprint of the file as written, the client's next `base_hash`.
    pub hash: String,
}

/// JSON body for `POST /.mbr/flashcard-review`.
///
/// Addressed exactly like [`TaskToggleRequest`]: `line`/`expected` name the
/// card's **term** line, which the page carries as the `<dt>`'s
/// `data-mbr-line`.
#[derive(serde::Deserialize)]
pub struct FlashcardReviewRequest {
    /// Repo-relative **filesystem** path of the note (with extension).
    pub path: String,
    /// 1-based source line of the definition-list term.
    pub line: u32,
    /// The exact current text of that line; the terminator is ignored.
    pub expected: String,
    /// `again`, `hard`, `good` or `easy`.
    pub rating: mbr_core::flashcards::Rating,
    /// The reviewer's local wall-clock time, `YYYY-MM-DD HH:MM` — written as
    /// the entry's timestamp after [`mbr_core::flashcards::parse_review_time`]
    /// checks it. Required.
    pub at: String,
    /// The version of the file the client read; see
    /// [`TaskToggleRequest::base_hash`].
    #[serde(default)]
    pub base_hash: Option<String>,
}

/// Response for a successful `POST /.mbr/flashcard-review`.
///
/// Everything a client holding the file's lines needs to stay in step without
/// re-reading it: the entry (for its in-memory history) and where the lines
/// went (to splice them in and shift every later line number by
/// `inserted.len()`).
#[derive(serde::Serialize)]
pub struct FlashcardReviewResponse {
    /// The entry as written, e.g. `2026-10-06 13:45 - Good`.
    pub entry: String,
    /// 1-based line of the new bullet.
    pub line: u32,
    /// 1-based line of the first inserted line.
    pub inserted_at: u32,
    /// The inserted lines, without terminators (one, or two when the term's
    /// `___Review History___` definition was created).
    pub inserted: Vec<String>,
    /// The fingerprint of the file as written, the client's next `base_hash`.
    pub hash: String,
}

/// JSON body for `POST /.mbr/create/{*path}`.
#[derive(serde::Deserialize)]
pub struct CreateRequest {
    /// Full file contents (frontmatter + body) for the new markdown file.
    pub content: String,
    /// Create any missing parent directories.
    #[serde(default)]
    pub create_dirs: bool,
}

/// JSON body for `POST /.mbr/move/{*path}`.
#[derive(serde::Deserialize)]
pub struct MoveRequest {
    /// Destination repo-relative filesystem path (with markdown extension).
    pub to: String,
    /// Create any missing parent directories at the destination.
    #[serde(default)]
    pub create_dirs: bool,
}

/// Response for a successful `POST /.mbr/create`.
#[derive(serde::Serialize)]
pub struct CreateResponse {
    /// The canonical site URL of the new page.
    pub url_path: String,
    /// The repo-relative filesystem path of the new file.
    pub path: String,
}

/// Response for a successful `POST /.mbr/mkdir`.
#[derive(serde::Serialize)]
pub struct MkdirResponse {
    /// The repo-relative filesystem path of the folder.
    pub path: String,
}

/// Response for a successful `POST /.mbr/move`.
#[derive(serde::Serialize)]
pub struct MoveResponse {
    /// The canonical site URL the page moved *from* (now gone).
    pub from_url: String,
    /// The canonical site URL the page moved *to*.
    pub url_path: String,
    /// The repo-relative filesystem path of the destination file.
    pub path: String,
    /// Site URLs of pages whose inbound links were rewritten (A4-A).
    pub rewritten: Vec<String>,
    /// Site URLs of pages whose bare `[[Name]]` links were rewritten (A4-C).
    pub wikilinks_rewritten: Vec<String>,
    /// Whether any missing destination parent directories were created.
    pub created_dirs: bool,
}

/// Query parameters for `POST /.mbr/upload`.
#[derive(serde::Deserialize)]
pub struct UploadParams {
    /// Repo-relative destination folder (the note's own folder). May be empty
    /// (`""`) for a root-level note.
    #[serde(default)]
    pub dir: String,
    /// Desired filename (basename with extension).
    pub name: String,
}

/// Response for a successful `POST /.mbr/upload`.
#[derive(serde::Serialize)]
pub struct UploadResponse {
    /// Root-absolute, percent-encoded URL of the saved file (matches how mbr
    /// serves it), e.g. `/notes/image.png`.
    pub url: String,
    /// Repo-relative filesystem path of the saved file, e.g. `notes/image.png`.
    pub path: String,
    /// Final filename after collision de-duplication, e.g. `image-1.png`.
    pub name: String,
}

/// Error type for the file-management editing endpoints
/// (`/.mbr/create`, `/.mbr/move`, `/.mbr/mkdir`, `/.mbr/upload`). Mirrors the
/// inline `(StatusCode, &str)` convention used by the other edit handlers rather
/// than the crate-wide `MbrError`.
#[derive(Debug)]
enum FileOpError {
    /// The target path already exists (create/move collision) → `409`.
    AlreadyExists,
    /// The destination parent directory does not exist (and `create_dirs`
    /// was not set) → `400`.
    ParentMissing,
    /// The destination lacks a configured markdown extension → `400`.
    NotMarkdown,
    /// An uploaded filename was empty, contained path separators / `..`, lacked
    /// an extension, carried a markdown extension (markdown goes through
    /// `/.mbr/create`), or was not an allowed media type → `400`.
    InvalidUploadName,
    /// The upload destination is inside the template folder (`.mbr/` or
    /// `--template-folder`), where a file would be executed as a template or
    /// served as site JavaScript → `400`.
    ForbiddenUploadDir,
    /// The move source is not an existing markdown file → `404`.
    SourceNotFound,
    /// The path escaped the repository root (traversal/symlink) → `400`.
    Traversal,
    /// The path is inside a read-only symlink mount → `403`, the status every
    /// other refusal to write answers with (`check_edit_access`), which the
    /// clients already report as "refused".
    ReadOnly,
    /// A filesystem error occurred → `500`.
    Io(std::io::Error),
}

impl From<VaultError> for FileOpError {
    fn from(error: VaultError) -> Self {
        match error {
            VaultError::OutsideRoot { .. } | VaultError::InvalidPath(_) => Self::Traversal,
            VaultError::ReadOnly { .. } => Self::ReadOnly,
            other => Self::Io(other.into()),
        }
    }
}

impl IntoResponse for FileOpError {
    fn into_response(self) -> Response {
        let (status, msg): (StatusCode, &'static str) = match self {
            FileOpError::AlreadyExists => (StatusCode::CONFLICT, "Target already exists"),
            FileOpError::ParentMissing => (
                StatusCode::BAD_REQUEST,
                "Destination parent directory does not exist (set create_dirs to create it)",
            ),
            FileOpError::NotMarkdown => (
                StatusCode::BAD_REQUEST,
                "Path must end in a markdown extension",
            ),
            FileOpError::InvalidUploadName => (
                StatusCode::BAD_REQUEST,
                "Invalid upload filename (must be a basename with an allowed media extension)",
            ),
            FileOpError::ForbiddenUploadDir => (
                StatusCode::BAD_REQUEST,
                "Uploads into the template folder are not allowed",
            ),
            FileOpError::SourceNotFound => {
                (StatusCode::NOT_FOUND, "Source markdown file not found")
            }
            FileOpError::Traversal => (StatusCode::BAD_REQUEST, "Invalid path"),
            FileOpError::ReadOnly => (
                StatusCode::FORBIDDEN,
                "This folder is read-only: it is an external folder mounted through a symlink",
            ),
            FileOpError::Io(e) => {
                tracing::error!("file operation I/O error: {e}");
                (StatusCode::INTERNAL_SERVER_ERROR, "I/O error")
            }
        };
        (status, msg).into_response()
    }
}

/// Resolves a repo-relative path (that may not yet exist) against an
/// already-canonical repository root, guarding against traversal/symlink
/// escape. Shared core of [`Server::resolve_new_target`], factored out for
/// unit testing.
///
/// Rejects any `..` or absolute component, joins onto `canonical_base`, then
/// canonicalizes the deepest **existing** ancestor and asserts it stays within
/// the root (so a symlink in the existing portion cannot escape).
fn resolve_new_target_path(vault: &dyn Vault, rel: &str) -> Result<VaultPath, FileOpError> {
    let clean = rel.trim_start_matches('/');
    if clean.is_empty() {
        return Err(FileOpError::Traversal);
    }
    // Reject `..`/absolute components before any filesystem access. Stricter
    // than `VaultPath`'s own normalization on purpose: a write target is never
    // spelled with a `..`, so one that has it is refused rather than resolved.
    for component in Path::new(clean).components() {
        match component {
            std::path::Component::Normal(_) | std::path::Component::CurDir => {}
            _ => return Err(FileOpError::Traversal),
        }
    }
    // `\` is a separator to `VaultPath` on every platform, so a Unix
    // `a\..\b.md` would otherwise be normalized rather than refused.
    if clean.split(['/', '\\']).any(|segment| segment == "..") {
        return Err(FileOpError::Traversal);
    }
    let candidate = VaultPath::new(clean).map_err(|_| FileOpError::Traversal)?;

    // Canonicalize the deepest existing ancestor to defeat symlink escape
    // through the already-existing portion of the path. The vault root always
    // exists, so the search ends there at the latest.
    let existing = candidate
        .ancestors()
        .find(|ancestor| matches!(vault.stat(ancestor), Ok(Some(_))))
        .unwrap_or_default();
    vault.canonicalize(&existing)?;

    Ok(candidate)
}

/// Percent-encode set for upload-response URLs. Encodes everything except the
/// RFC 3986 unreserved characters (`A-Z a-z 0-9 - . _ ~`) and the `/` path
/// separator, so the returned URL round-trips through mbr's request-path
/// percent-decoding and the browser can load the saved file (e.g. a space in a
/// filename becomes `%20`).
const UPLOAD_URL_ENCODE_SET: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'/')
    .remove(b'-')
    .remove(b'.')
    .remove(b'_')
    .remove(b'~');

/// Sanitizes a desired upload filename down to a safe basename.
///
/// Returns `None` (which callers map to `400`) when `name`:
/// - is empty or whitespace-only,
/// - contains a path separator (`/` or `\`) or a `..` sequence,
/// - is not a pure basename (has directory components),
/// - lacks a non-empty stem or a non-empty extension,
/// - carries a configured markdown extension (those go through `/.mbr/create`),
///   or
/// - carries an extension outside [`UPLOAD_ALLOWED_EXTENSIONS`].
///
/// The allowlist is the important half: rejecting only separators and markdown
/// left the media uploader able to write `index.html` or
/// `components/mbr-components.min.js`, which the watcher hot-reloads into every
/// rendered page.
///
/// On success returns the trimmed, validated basename unchanged.
fn sanitize_upload_name(name: &str, markdown_extensions: &[String]) -> Option<String> {
    let name = name.trim();
    if name.is_empty() {
        return None;
    }
    // Reject path separators and parent-traversal outright: only a basename is
    // accepted. `\\` is rejected too so a Windows-style path can't sneak through.
    if name.contains('/') || name.contains('\\') || name.contains("..") {
        return None;
    }
    // The input must be exactly its own file name (no directory components,
    // and not `.`/`..` which have no file name).
    let path = Path::new(name);
    if path.file_name().and_then(|n| n.to_str()) != Some(name) {
        return None;
    }
    // Require a non-empty stem AND a non-empty extension.
    let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("");
    let ext = match path.extension().and_then(|e| e.to_str()) {
        Some(e) if !e.is_empty() => e,
        _ => return None,
    };
    if stem.is_empty() {
        return None;
    }
    let ext_lower = ext.to_ascii_lowercase();
    // Markdown files must be created via `/.mbr/create`, not uploaded.
    if mbr_core::repo::is_markdown_extension(&ext_lower, markdown_extensions) {
        return None;
    }
    // Only media types the rest of mbr already understands may be uploaded.
    if !UPLOAD_ALLOWED_EXTENSIONS.contains(&ext_lower.as_str()) {
        return None;
    }
    Some(name.to_string())
}

/// Finds a non-colliding destination path for `stem`.`ext` inside `dir`.
///
/// Returns `dir/stem.ext` when free, otherwise the first free
/// `dir/stem-N.ext` (N = 1, 2, 3, …). `exists` reports whether a candidate is
/// taken, so the collision loop is pure and unit-testable without touching the
/// filesystem.
fn dedupe_name(dir: &Path, stem: &str, ext: &str, exists: impl Fn(&Path) -> bool) -> PathBuf {
    std::iter::once(dir.join(format!("{stem}.{ext}")))
        .chain((1u64..).map(|n| dir.join(format!("{stem}-{n}.{ext}"))))
        .find(|candidate| !exists(candidate))
        .expect("candidate sequence is infinite, so a free path always exists")
}

/// Query of `GET /.mbr/notes` ([`Server::notes_handler`]).
#[derive(Debug, serde::Deserialize)]
pub struct NotesParams {
    /// Only notes of this `type` (case-insensitive).
    #[serde(rename = "type")]
    pub note_type: Option<String>,
    /// Comma-separated frontmatter fields to include.
    pub fields: Option<String>,
}

/// Serializable view of the repository for `/.mbr/site.json`.
///
/// Deliberately *not* `serde_json::to_value(&*repo)`: that materializes the
/// whole `other_files` subtree — one `Value` per asset, tens of thousands on a
/// media-heavy repo — only for the handler to delete the key again one
/// statement later. Naming the fields that actually ship means the media
/// catalog is never built here; it is served by `/.mbr/media.json`.
#[derive(serde::Serialize)]
struct SiteJson<'a> {
    index_file: &'a str,
    markdown_files: &'a mbr_core::repo::MarkdownFiles,
    sort: &'a [SortField],
    sidebar_style: &'a str,
    sidebar_max_items: usize,
}

/// The non-repo values that appear in `/.mbr/site.json`.
///
/// Owned (not borrowed from `ServerState`) so the body can be rendered on the
/// blocking pool.
struct SiteJsonParams {
    sort: Vec<SortField>,
    sidebar_style: String,
    sidebar_max_items: usize,
    relationship_tracking: bool,
}

/// Renders the `/.mbr/site.json` body for the current repository snapshot.
///
/// Pure with respect to the caches: the caller decides whether to memoize.
/// Relationship injection still walks a `serde_json::Value`, because it
/// decorates each markdown entry, but that DOM now contains only what ships.
fn render_site_json(
    repo: &Repo,
    params: &SiteJsonParams,
) -> Result<axum::body::Bytes, serde_json::Error> {
    let mut value = serde_json::to_value(SiteJson {
        index_file: &repo.index_file,
        markdown_files: &repo.markdown_files,
        sort: &params.sort,
        sidebar_style: &params.sidebar_style,
        sidebar_max_items: params.sidebar_max_items,
    })?;

    // Add relationship_types + per-note resolved relationships (if enabled).
    if params.relationship_tracking {
        repo.relationship_index.inject_into_site_json(&mut value);
    }
    // Per-note resolved frontmatter links (`frontmatter_links`), for notes
    // that have any.
    repo.inject_frontmatter_links_into_site_json(&mut value);

    Ok(axum::body::Bytes::from(serde_json::to_vec(&value)?))
}

/// Announces the bound address once the listener is up.
///
/// In server mode (`-s`) the URL is the whole point of the command and the
/// user is watching that terminal, so it goes to stdout unchanged. In GUI
/// mode the window is the affordance and the banner is noise: on Windows a
/// console-subsystem binary launched from Explorer gets a console window,
/// and the line lands there, behind the webview the user is actually
/// looking at. It becomes a `tracing::info!` instead, so `-v` still
/// surfaces it while the default `warn` level keeps it hidden.
///
/// The decision reads the server's `gui_mode` rather than relying on which
/// start method was called. `start_with_port_retry` happens to be GUI-only
/// today, but that is incidental and would rot silently the first time a
/// non-GUI caller wanted port retry.
pub(crate) fn announce_listening(gui_mode: bool, local_addr: SocketAddr) {
    tracing::debug!("listening on {}", local_addr);
    if gui_mode {
        tracing::info!("Server running at http://{}/", local_addr);
    } else {
        println!("Server running at http://{}/", local_addr);
    }
}

/// Binds `ip:port`, trying up to `max_retries` successive higher ports while
/// the address is in use (a warning on stderr for each). Returns the listener
/// and the port it is bound to.
pub(crate) async fn bind_with_retry(
    ip: [u8; 4],
    mut port: u16,
    max_retries: u16,
) -> Result<(tokio::net::TcpListener, u16), ServerError> {
    let mut attempts = 0;
    loop {
        let addr = SocketAddr::from((ip, port));
        match tokio::net::TcpListener::bind(addr).await {
            Ok(listener) => return Ok((listener, port)),
            Err(e) if e.kind() == std::io::ErrorKind::AddrInUse && attempts < max_retries => {
                let old_port = port;
                // Fail fast if we've hit the maximum port number
                if port == 65535 {
                    return Err(ServerError::BindFailed {
                        addr: "port range exhausted (reached port 65535)".into(),
                        source: e,
                    });
                }
                port += 1;
                attempts += 1;
                eprintln!("Warning: Port {old_port} already in use, trying port {port}");
                tracing::warn!("Port {old_port} already in use, trying port {port}");
            }
            Err(e) => {
                return Err(ServerError::BindFailed {
                    addr: addr.to_string(),
                    source: e,
                });
            }
        }
    }
}

/// Serves `router` on `listener` until the server stops, with each
/// connection's peer address available to handlers (`ConnectInfo`).
pub(crate) async fn serve(
    listener: tokio::net::TcpListener,
    router: Router,
) -> Result<(), ServerError> {
    axum::serve(
        listener,
        router.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .await
    .map_err(ServerError::StartFailed)
}

impl Server {
    /// Initialize a new server instance with the given configuration.
    pub fn init(config: ServerConfig) -> Result<Self, ServerError> {
        Self::init_with(config, None)
    }

    /// A server for `config` that takes over from `previous` — a
    /// configuration reload ([`crate::live::LiveServer`]). It reads its
    /// templates afresh and builds new router state, and reuses what the
    /// configuration change leaves valid:
    ///
    /// - the change channel, always: open live-reload sockets and the
    ///   server's own write announcements carry on;
    /// - the repository, with its scan, tag, wikilink and relationship
    ///   indexes, when its inputs ([`repo_inputs`]) are unchanged — no
    ///   rescan; otherwise a new one scans in the background, as at startup;
    /// - the backlink index, with the repository, when link tracking stays on;
    /// - the file watcher, when its inputs are unchanged; otherwise a new one
    ///   starts on the same channel;
    /// - the oembed cache, when its size is unchanged.
    ///
    /// Call [`Server::retire`] on `previous` once this one is serving.
    pub(crate) fn reinit(config: ServerConfig, previous: &Server) -> Result<Self, ServerError> {
        Self::init_with(config, Some(previous))
    }

    fn init_with(config: ServerConfig, previous: Option<&Server>) -> Result<Self, ServerError> {
        let repo_inputs = repo_inputs(&config);
        #[cfg(feature = "watcher")]
        let watcher_inputs = watcher_inputs(&config);
        let ServerConfig {
            ip,
            port,
            base_dir,
            static_folder,
            markdown_extensions,
            ignore_dirs,
            ignore_globs,
            watcher_ignore_dirs,
            explicit_hidden_dirs,
            symlink_mounts,
            index_file,
            oembed_timeout_ms,
            oembed_cache_size,
            #[cfg(feature = "media-metadata")]
            media_cache_size,
            template_folder,
            sort,
            gui_mode,
            theme,
            log_filter,
            link_tracking,
            relationship_tracking,
            relationship_types,
            tag_sources,
            sidebar_style,
            sidebar_max_items,
            graph_depth,
            flashcards_concentric_threshold,
            flashcards_progress_indicators,
            slides,
            calendar,
            title_prefix,
            title_suffix,
            mark_incomplete,
            incomplete_markers,
            tasks_enabled,
            review_enabled,
            tasks_stamp_done,
            tasks_default_include,
            tasks_ignore_globs,
            edit_enabled,
            edit_require_token_on_loopback,
            edit_token_hash,
            upload_max_bytes,
            template_output_max_bytes,
            #[cfg(feature = "media-metadata")]
            transcode_enabled,
            embedded,
            config_problem,
            extra_head_html,
            theme_vars,
            content_security_policy,
            raw_html,
            claimed_languages,
            collapsed_fences,
            collapsed_regions,
            page_shortcuts,
            report_updates,
            page_templates_disabled_for,
        } = config;
        let fences = mbr_core::fences::FenceRules::new(&claimed_languages, &collapsed_fences)
            .with_regions(&collapsed_regions);
        let host_head =
            mbr_core::host_head::HostHead::new(extra_head_html.as_deref(), &theme_vars)?;
        let csp_headers = crate::csp::CspHeaders::new(&content_security_policy)?;

        let oembed_cache = match previous {
            Some(previous) if previous.oembed_cache_size == oembed_cache_size => {
                Arc::clone(&previous.oembed_cache)
            }
            _ => Arc::new(OembedCache::new(oembed_cache_size)),
        };
        let file_write_locks = previous.map_or_else(
            || Arc::new(FileWriteLocks::default()),
            |previous| Arc::clone(&previous.file_write_locks),
        );

        // Media metadata (cover JPEGs, chapters, captions) gets its own budget:
        // it used to borrow the oembed *text* cache size, so a couple of dozen
        // covers filled it and `--oembed-cache-size 0` silently disabled media
        // caching too.
        #[cfg(feature = "media-metadata")]
        let video_metadata_cache = Arc::new(VideoMetadataCache::new(media_cache_size));

        #[cfg(feature = "media-metadata")]
        let hls_cache = Arc::new(HlsCache::new(DEFAULT_HLS_CACHE_SIZE));

        // Single-flight guard + probed-resolution cache for media metadata/HLS.
        #[cfg(feature = "media-metadata")]
        let metadata_inflight: Arc<papaya::HashMap<String, Arc<tokio::sync::Notify>>> =
            Arc::new(papaya::HashMap::new());
        #[cfg(feature = "media-metadata")]
        let video_resolution_cache: Arc<
            papaya::HashMap<String, mbr_core::video_transcode::VideoResolution>,
        > = Arc::new(papaya::HashMap::new());
        #[cfg(feature = "media-metadata")]
        let media_compat_cache: Arc<
            papaya::HashMap<String, mbr_core::video_metadata::PlaybackCompatibility>,
        > = Arc::new(papaya::HashMap::new());

        // Listing caches (per-directory files, per-directory subdirectories and
        // the serialized site.json body). Created before the file-change
        // invalidation task so that task can clear them when files change.
        let listing_caches = ListingCaches {
            sibling_nav_cache: Arc::new(papaya::HashMap::new()),
            subdir_cache: Arc::new(papaya::HashMap::new()),
            site_json_cache: Arc::new(parking_lot::RwLock::new(SiteJsonCache::default())),
        };

        // Use try_init to allow multiple server instances in tests
        // RUST_LOG env var takes precedence, then CLI flag, then default (warn)
        let default_filter = log_filter.as_deref().unwrap_or("mbr=warn,tower_http=warn");
        let _ = tracing_subscriber::registry()
            .with(
                tracing_subscriber::EnvFilter::try_from_default_env()
                    .unwrap_or_else(|_| default_filter.into()),
            )
            .with(tracing_subscriber::fmt::layer())
            .try_init();

        let templates = templates::Templates::new(base_dir.as_path(), template_folder.as_deref())
            .map_err(ServerError::TemplateInit)?
            .with_host_head(host_head)
            .with_page_shortcuts(page_shortcuts)
            .with_output_limit(template_output_max_bytes);

        let is_embedded = embedded.is_some();
        // A reload that leaves the scan inputs alone keeps the repository:
        // its scan, if still running, finishes into the same maps.
        let kept_repo = previous
            .filter(|previous| repo_inputs.is_some() && previous.repo_inputs == repo_inputs)
            .map(|previous| Arc::clone(&previous.repo));
        let (repo, snapshot) = match (&kept_repo, embedded) {
            (Some(repo), _) => (Arc::clone(repo), None),
            (None, None) => (
                Repo::init(
                    &base_dir,
                    &static_folder,
                    &markdown_extensions,
                    &ignore_dirs,
                    &ignore_globs,
                    &index_file,
                    &tag_sources,
                    &relationship_types,
                )
                .with_explicit_hidden_dirs(&explicit_hidden_dirs)
                .with_symlink_mounts(symlink_mounts)
                .with_calendar(&calendar)
                .into(),
                None,
            ),
            (None, Some(EmbeddedStorage { vault, snapshot })) => (
                Repo::init_with_vault(
                    vault,
                    static_folder.as_str(),
                    &markdown_extensions,
                    &ignore_dirs,
                    &ignore_globs,
                    index_file.as_str(),
                    &tag_sources,
                    &relationship_types,
                )
                .with_explicit_hidden_dirs(&explicit_hidden_dirs)
                .with_calendar(&calendar)
                .with_change_tracking()
                .into(),
                snapshot,
            ),
        };
        // Synchronous: restoring is in-memory work (no storage reads), and
        // doing it before the first request is what makes the snapshot's
        // navigation available the moment `init` returns.
        let restored_files = snapshot.and_then(|snapshot| match repo.restore_snapshot(snapshot) {
            Ok(count) => {
                tracing::info!("Restored {count} files from the saved index");
                Some(count)
            }
            Err(e) => {
                tracing::info!("Saved index not used ({e}); scanning");
                None
            }
        });

        // Spawn background repo scan so site.json is ready before first request.
        // Phase 1: basic scan (file listing + frontmatter). Phase 2: media metadata (ffmpeg/lopdf).
        // Created before the scan so the scan can hand the watcher the symlink
        // mounts it discovers; the watcher itself starts further down.
        #[cfg(feature = "watcher")]
        let kept_watcher = previous
            .filter(|previous| previous.watcher_inputs == watcher_inputs)
            .map(|previous| Arc::clone(&previous._watcher_handle));
        #[cfg(feature = "watcher")]
        let watcher_handle: WatcherHandle = kept_watcher
            .clone()
            .unwrap_or_else(|| Arc::new(std::sync::Mutex::new(None)));
        #[cfg(feature = "watcher")]
        let watcher_handle_for_scan = Arc::clone(&watcher_handle);
        let repo_for_scan = Arc::clone(&repo);
        let restored = restored_files.is_some();
        // A kept repository was scanned (or is being scanned) already.
        let scan = kept_repo.is_none();
        // A kept repository with a new watcher: hand it the mounts the scan
        // finds, as the scan below would.
        #[cfg(feature = "watcher")]
        if !scan && kept_watcher.is_none() {
            let repo = Arc::clone(&repo);
            let watcher_handle = Arc::clone(&watcher_handle);
            tokio::spawn(async move {
                repo.wait_for_media().await;
                sync_watched_mounts(&watcher_handle, &repo);
            });
        }
        let scan_task = move || {
            // A restored index already holds every file; what changed since
            // it was saved is the embedding app's `Server::refresh`.
            if !restored && let Err(e) = repo_for_scan.scan_all() {
                tracing::error!("Background scan failed: {e}");
            }
            // Build the relationship index once all note titles are known.
            repo_for_scan.build_relationship_index();
            // Build the global wikilink name index (always on) so body
            // `[[Name]]` links resolve globally on first render.
            repo_for_scan.build_wikilink_index();
            repo_for_scan.mark_scan_complete();

            // Phase 1.5: scan static folder (deferred from scan_all for faster search)
            if !restored && let Err(e) = repo_for_scan.scan_static_folder() {
                tracing::error!("Background static scan failed: {e}");
            }
            // Every mount is known now (the scan discovers them as it descends).
            #[cfg(feature = "watcher")]
            sync_watched_mounts(&watcher_handle_for_scan, &repo_for_scan);

            // Phase 2: populate basic file metadata (stat calls for size/timestamps)
            repo_for_scan.populate_basic_metadata();

            // Phase 3: populate media metadata in background (non-blocking for site.json)
            repo_for_scan.populate_media_metadata();
            repo_for_scan.notify_media_populated();

            // Phase 4: extract text from PDFs/text files for search
            repo_for_scan.ensure_text_extracted();
        };
        if scan {
            tokio::task::spawn_blocking(scan_task);
        }

        // The broadcast channel for file changes (the watcher starts in the
        // background). A reload keeps the previous server's, so every socket
        // subscribed to it carries on.
        let file_change_tx = previous.map_or_else(
            || {
                tokio::sync::broadcast::channel::<mbr_core::change_event::FileChangeEvent>(
                    mbr_core::change_event::BROADCAST_CAPACITY,
                )
                .0
            },
            |previous| previous.file_change_tx.clone(),
        );
        // Stops this server's subscribed tasks once a reload replaces it.
        let (retired, _) = tokio::sync::watch::channel(false);

        // Embedded storage has no watcher: its vault need not be a directory
        // at all, and the platform that embeds it (iOS) has no change events
        // worth the descriptors. `Server::refresh` replaces it.
        #[cfg(feature = "watcher")]
        let watcher_handle = if is_embedded || kept_watcher.is_some() {
            watcher_handle
        } else {
            spawn_file_watcher(
                watcher_handle,
                Arc::clone(&repo),
                base_dir.clone(),
                template_folder.clone(),
                watcher_ignore_dirs,
                ignore_globs.clone(),
                explicit_hidden_dirs.clone(),
                file_change_tx.clone(),
            )
        };
        #[cfg(not(feature = "watcher"))]
        let _ = is_embedded;
        // Only the watcher reads this setting.
        #[cfg(not(feature = "watcher"))]
        let _ = watcher_ignore_dirs;

        // Spawn background task to reload templates when .html files change
        let templates_for_reload = templates.clone();
        let templates_for_server = templates.clone();
        // Canonicalize once here, not per event: the watcher reports canonical
        // paths while the configured folder is stored as written, and this
        // cannot change for the life of the process. Fall back to the path as
        // given when canonicalization fails (e.g. the folder does not exist).
        let template_folder_for_reload = template_folder
            .clone()
            .map(|tf| tf.canonicalize().unwrap_or(tf));
        let mut template_change_rx = file_change_tx.subscribe();
        let mut template_retired = retired.subscribe();
        tokio::spawn(async move {
            loop {
                let received = tokio::select! {
                    () = until_retired(&mut template_retired) => break,
                    received = template_change_rx.recv() => received,
                };
                // `while let Ok(..)` here treated a `Lagged` error as the end of
                // the stream, so one burst of file changes silently disabled
                // template hot reload for the life of the process — the same
                // defect as the live-reload WebSocket loop.
                let event = match live_reload_action(received) {
                    LiveReloadAction::Forward(event) => event,
                    LiveReloadAction::Skip => continue,
                    LiveReloadAction::Close => break,
                };

                // Only reload for .html files
                if !event.path.ends_with(".html") {
                    continue;
                }

                // If we have a template folder, only reload for changes in that folder
                // Otherwise, only reload for changes in .mbr folder
                if should_reload_template(&event.path, template_folder_for_reload.as_deref()) {
                    tracing::debug!("Template file changed: {}", event.path);
                    reload_templates(&templates_for_reload);
                }
            }
        });

        // Link caches. Created before the file-change invalidation task so that
        // task can drop them when files change: both are derived from file
        // contents and neither the outbound `LinkCache` nor a served links.json
        // response re-checks mtimes, so a missed invalidation serves pre-edit
        // links until the process restarts.
        let link_cache = Arc::new(LinkCache::new(DEFAULT_LINK_CACHE_SIZE));
        let inbound_link_cache = Arc::new(InboundLinkCache::new(
            DEFAULT_INBOUND_LINK_CACHE_SIZE,
            INBOUND_LINK_CACHE_TTL_SECS,
        ));

        // Repository-wide backlink index. Built once, in the background, after
        // the initial scan (which is what makes the wikilink index — and so
        // link resolution — trustworthy). Until it is ready, links.json falls
        // back to the per-page grep, so startup is not blocked on it.
        //
        // A reload that keeps the repository and link tracking keeps the
        // index too (and the lock that guards it): rebuilding it reads every
        // note.
        let kept_links = previous
            .filter(|previous| kept_repo.is_some() && previous.link_tracking && link_tracking);
        let inbound_index = kept_links.map_or_else(
            || Arc::new(InboundIndex::new()),
            |previous| Arc::clone(&previous.changes.inbound_index),
        );
        // Serializes the initial full build against the watcher's incremental
        // updates. Both mutate the same index, and an update that interleaves
        // with the build can be silently undone by it.
        let index_lock = kept_links.map_or_else(
            || Arc::new(tokio::sync::Mutex::new(())),
            |previous| Arc::clone(&previous.changes.index_lock),
        );
        // The local server names a `../` escape by its absolute path: the
        // reader owns the machine, and the GUI opens its folder from it.
        let outside_links =
            mbr_core::outside_link::OutsideLinkContext::for_repo(&repo).naming_absolute_paths();
        let link_index_config = LinkIndexConfig {
            outside_links: outside_links.clone(),
            base_dir: base_dir.clone(),
            index_file: index_file.clone(),
            markdown_extensions: markdown_extensions.clone(),
            valid_tag_sources: mbr_core::config::tag_sources_to_set(&tag_sources),
            directory_url_probe: mbr_core::link_transform::filesystem_directory_url_probe(
                mbr_core::path_resolver::OwnedPathResolverConfig::for_repo(
                    &repo,
                    &static_folder,
                    &markdown_extensions,
                    &index_file,
                    mbr_core::config::tag_sources_to_url_sources(&tag_sources),
                ),
            ),
        };
        if link_tracking && kept_links.is_none() {
            let repo_for_index = Arc::clone(&repo);
            let index_for_build = Arc::clone(&inbound_index);
            let cfg_for_build = link_index_config.clone();
            let index_lock_for_build = Arc::clone(&index_lock);
            tokio::spawn(async move {
                repo_for_index.wait_for_scan().await;
                let _guard = index_lock_for_build.lock().await;
                let repo = Arc::clone(&repo_for_index);
                tokio::task::spawn_blocking(move || {
                    populate_inbound_index(&repo, &index_for_build, &cfg_for_build);
                })
                .await
                .unwrap_or_else(|e| tracing::error!("Backlink index build task failed: {e}"));
            });
        }

        // Lazy task index. Created here so the watcher can keep it fresh, but
        // deliberately left *empty*: it is filled by the first `/.mbr/tasks`
        // request, and `invalidate_file` is a no-op until then, so a server
        // whose user never opens the task panel never reads a file for it.
        // The ignore patterns and the marker rule are compiled once, by the
        // constructor.
        //
        // The panel follows the highlighter deliberately: with `mark_incomplete`
        // off, the rendered pages carry no `#mbr-marker-N` anchors, so a marker
        // listed here would be a result that cannot be opened. An empty marker
        // list is the constructor's off switch.
        //
        // Read once per server, exactly like `tasks_ignore_globs`: flipping
        // `mark_incomplete` takes a configuration reload, which builds a new
        // (empty, lazy) index (`Server::reinit`).
        let task_index = Arc::new(mbr_core::task_index::TaskIndex::with_markers(
            &tasks_ignore_globs,
            if mark_incomplete {
                &incomplete_markers
            } else {
                &[]
            },
        ));

        // Applies file-change batches to the repository and every index and
        // cache derived from it. One definition, used by the debounced task
        // below (watcher events and the server's own writes) and by
        // `Server::refresh` (an embedding app's stat-diff, which has no
        // watcher).
        let change_applier = ChangeApplier {
            repo: Arc::clone(&repo),
            base_dir: base_dir.clone(),
            markdown_extensions: markdown_extensions.clone(),
            listing_caches: listing_caches.clone(),
            link_cache: Arc::clone(&link_cache),
            inbound_link_cache: Arc::clone(&inbound_link_cache),
            inbound_index: Arc::clone(&inbound_index),
            link_index_config: link_index_config.clone(),
            index_lock: Arc::clone(&index_lock),
            task_index: Arc::clone(&task_index),
            #[cfg(feature = "watcher")]
            watcher_handle: Arc::clone(&watcher_handle),
        };

        // Spawn background task to invalidate repo cache when files change.
        // Uses debouncing: accumulate events for 2 seconds, then apply changes.
        // For small batches (<=50 files): surgical per-file invalidation.
        // For large batches: full clear + rescan.
        let applier_for_task = change_applier.clone();
        let mut repo_change_rx = file_change_tx.subscribe();
        let mut change_retired = retired.subscribe();
        tokio::spawn(async move {
            loop {
                // Wait for the first event. A retired server stops here, never
                // inside a batch: one it has started is applied in full (the
                // server replacing it applies the same events too, which is
                // idempotent).
                let received = tokio::select! {
                    () = until_retired(&mut change_retired) => break,
                    received = repo_change_rx.recv() => received,
                };
                let first_event = match received {
                    Ok(e) => e,
                    Err(broadcast::error::RecvError::Closed) => break,
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                };

                // Accumulate events during the debounce window
                let mut pending_events = vec![first_event];
                let deadline = tokio::time::Instant::now() + DEBOUNCE_DURATION;

                loop {
                    tokio::select! {
                        result = repo_change_rx.recv() => {
                            match result {
                                Ok(event) => pending_events.push(event),
                                Err(broadcast::error::RecvError::Closed) => break,
                                Err(broadcast::error::RecvError::Lagged(_)) => {
                                    // Too many events queued — force full rescan
                                    pending_events.clear();
                                    pending_events.push(mbr_core::change_event::FileChangeEvent {
                                        path: String::new(),
                                        relative_path: String::new(),
                                        event: mbr_core::change_event::ChangeEventType::Created,
                                    });
                                    // Push over threshold to trigger full rescan
                                    for _ in 0..SURGICAL_THRESHOLD {
                                        pending_events.push(mbr_core::change_event::FileChangeEvent {
                                            path: String::new(),
                                            relative_path: String::new(),
                                            event: mbr_core::change_event::ChangeEventType::Created,
                                        });
                                    }
                                    break;
                                }
                            }
                        }
                        _ = tokio::time::sleep_until(deadline) => break,
                    }
                }

                applier_for_task
                    .apply(pending_events, ChangeSource::Events)
                    .await;
            }
        });

        let inbound_grep_semaphore =
            Arc::new(tokio::sync::Semaphore::new(INBOUND_GREP_MAX_CONCURRENCY));
        let inbound_grep_inflight: Arc<papaya::HashMap<String, Arc<tokio::sync::Notify>>> =
            Arc::new(papaya::HashMap::new());

        let canonical_base_dir = base_dir.canonicalize().ok();
        let repo_for_server = Arc::clone(&repo);
        let state = ServerState {
            bind_ip: ip,
            base_dir,
            canonical_base_dir,
            static_folder,
            markdown_extensions,
            ignore_dirs,
            ignore_globs,
            index_file,
            templates,
            repo,
            oembed_timeout_ms,
            file_change_tx: Some(file_change_tx.clone()),
            template_folder,
            sort,
            gui_mode,
            theme,
            oembed_cache: Arc::clone(&oembed_cache),
            #[cfg(feature = "media-metadata")]
            video_metadata_cache,
            #[cfg(feature = "media-metadata")]
            transcode_enabled,
            #[cfg(feature = "media-metadata")]
            hls_cache,
            #[cfg(feature = "media-metadata")]
            metadata_inflight,
            #[cfg(feature = "media-metadata")]
            video_resolution_cache,
            #[cfg(feature = "media-metadata")]
            media_compat_cache,
            sibling_nav_cache: listing_caches.sibling_nav_cache,
            subdir_cache: listing_caches.subdir_cache,
            site_json_cache: listing_caches.site_json_cache,
            link_tracking,
            relationship_tracking,
            relationship_types,
            link_cache,
            inbound_link_cache,
            inbound_index,
            inbound_grep_semaphore,
            inbound_grep_inflight,
            tag_sources,
            sidebar_style,
            sidebar_max_items,
            graph_depth,
            flashcards_concentric_threshold,
            flashcards_progress_indicators,
            slides,
            calendar: Arc::new(page_context::CalendarChrome::new(&calendar)),
            outside_links: outside_links.clone(),
            title_prefix,
            title_suffix,
            mark_incomplete,
            incomplete_markers,
            fences,
            page_templates_disabled_for,
            tasks_enabled,
            review_enabled,
            tasks_stamp_done,
            tasks_default_include,
            task_index,
            file_write_locks: Arc::clone(&file_write_locks),
            report_updates: report_updates.clone(),
            edit_enabled,
            edit_require_token_on_loopback,
            edit_token_hash,
            upload_max_bytes,
            config_problem,
            raw_html,
            changes: change_applier.clone(),
        };

        let router = Router::new()
            .route("/", get(Self::home_page))
            .route("/.mbr/site.json", get(Self::get_site_info))
            .route("/.mbr/media.json", get(Self::get_media_info))
            .route("/.mbr/notes", get(Self::notes_handler))
            .route("/.mbr/fields/{key}/values", get(Self::field_values_handler))
            .route("/.mbr/search", post(Self::search_handler))
            // Task browser query endpoint (gated by tasks_enabled; 404 when off)
            .route("/.mbr/tasks", post(Self::tasks_handler))
            // Editing endpoints: raw source fetch and save (gated by edit_enabled + auth)
            .route("/.mbr/raw/{*path}", get(Self::raw_markdown_handler))
            .route(
                "/.mbr/edit/{*path}",
                post(Self::save_markdown_handler)
                    // Cap edit payloads at 5 MB (axum default is 2 MB).
                    .layer(DefaultBodyLimit::max(5 * 1024 * 1024)),
            )
            // Single-line task toggle (gated by edit_enabled + auth, like the
            // rest of the write endpoints). Singular `/task`, next to the plural
            // `/tasks` query above.
            .route("/.mbr/task", post(Self::task_toggle_handler))
            // Flashcard review: appends one history entry under a term (gated
            // by edit_enabled + auth, like `/task`).
            .route(
                "/.mbr/flashcard-review",
                post(Self::flashcard_review_handler),
            )
            // File-management endpoints (gated by edit_enabled + auth): create a
            // new file, move/rename with repo-wide link rewrite, create a folder.
            .route(
                "/.mbr/create/{*path}",
                post(Self::create_markdown_handler)
                    // Cap create payloads at 5 MB (axum default is 2 MB).
                    .layer(DefaultBodyLimit::max(5 * 1024 * 1024)),
            )
            .route("/.mbr/move/{*path}", post(Self::move_markdown_handler))
            .route("/.mbr/mkdir/{*path}", post(Self::mkdir_handler))
            // Binary asset upload (the editor's image uploader). Body limit comes
            // from `upload_max_bytes`; oversize bodies get 413 automatically.
            .route(
                "/.mbr/upload",
                post(Self::upload_handler).layer(DefaultBodyLimit::max(upload_max_bytes)),
            )
            .route("/.mbr/ws/changes", get(Self::websocket_handler))
            // Media viewer routes - must be before the catch-all /.mbr/{*path}
            .route("/.mbr/videos/", get(Self::serve_media_viewer))
            .route("/.mbr/pdfs/", get(Self::serve_media_viewer))
            .route("/.mbr/audio/", get(Self::serve_media_viewer))
            .route("/.mbr/images/", get(Self::serve_media_viewer))
            .route(
                mbr_core::outside_link::OUTSIDE_VIEWER_ROUTE,
                get(Self::serve_outside_link),
            )
            .route("/.mbr/{*path}", get(Self::serve_mbr_assets))
            .route("/{*path}", get(Self::handle));
        // Innermost, so it sees the handler's class marker before any other layer.
        let router = crate::csp::layer(router, csp_headers)
            .layer(CompressionLayer::new().compress_when(compression_predicate()))
            .layer(TraceLayer::new_for_http().on_failure(on_request_failure))
            .with_state(state);

        Ok(Server {
            router,
            ip,
            port,
            gui_mode,
            #[cfg(feature = "watcher")]
            _watcher_handle: watcher_handle,
            repo: repo_for_server,
            changes: change_applier,
            restored_files,
            templates: templates_for_server,
            file_change_tx,
            file_write_locks,
            report_updates,
            retired,
            repo_inputs,
            #[cfg(feature = "watcher")]
            watcher_inputs,
            oembed_cache,
            oembed_cache_size,
            link_tracking,
        })
    }

    /// Stops this server's background tasks — template hot reload and the
    /// debounced index updates — at their next idle point, once a reload has
    /// put a [`Server::reinit`] successor in its place. Requests already
    /// running on its router finish normally.
    pub(crate) fn retire(&self) {
        self.retired.send_replace(true);
    }

    /// Whether [`Server::retire`] was called.
    #[cfg(test)]
    pub(crate) fn is_retired(&self) -> bool {
        *self.retired.borrow()
    }

    /// The note index this server serves, as the library façade
    /// ([`mbr_core::site::Site`]): the same scan and backlink index, not a
    /// second one, for an application that embeds the server and also reads
    /// notes in-process. The server's watcher keeps them current, so do not
    /// also call `Site::refresh` on it while a watcher runs; an embedder
    /// without one uses [`Self::refresh`].
    pub fn site(&self) -> mbr_core::site::Site {
        mbr_core::site::Site::from_repo(
            Arc::clone(&self.repo),
            Arc::clone(&self.changes.inbound_index),
        )
    }

    /// The change channel: what the watcher and the server's own writes
    /// broadcast and live-reload sockets forward.
    pub fn file_changes(&self) -> &broadcast::Sender<mbr_core::change_event::FileChangeEvent> {
        &self.file_change_tx
    }

    /// Re-reads the templates from `.mbr/` (or the template folder), as the
    /// desktop watcher does when an `.html` file there changes. For an
    /// embedder without a watcher (the iOS app's refresh). A template that
    /// does not parse keeps the previous set and is logged; `false` then.
    pub fn reload_templates(&self) -> bool {
        reload_templates(&self.templates)
    }

    /// The switch behind report pages' "Update charts and tables" button.
    pub fn report_updates(&self) -> &ReportUpdates {
        &self.report_updates
    }

    /// Holds this server's write lock for the note at `path` (its canonical
    /// path) until the guard is dropped, so an editor save, a task toggle or a
    /// flashcard review of that note waits. For the app window while another
    /// program rewrites the note. Blocking: call it from a plain thread.
    pub fn lock_note_blocking(&self, path: &Path) -> tokio::sync::OwnedMutexGuard<()> {
        self.file_write_locks.lock_blocking(path)
    }

    /// The repository index this server serves.
    pub fn repo(&self) -> &Arc<Repo> {
        &self.repo
    }

    /// How many files [`Server::init`] restored from
    /// [`EmbeddedStorage::snapshot`]; `None` when it scanned instead (no
    /// snapshot, or one taken by another build or configuration).
    pub fn restored_files(&self) -> Option<usize> {
        self.restored_files
    }

    /// Brings the index up to date with the repository's storage when there
    /// is no watcher to do it: re-lists the vault, compares every file with
    /// what the index recorded ([`Repo::diff_vault`]), and applies the
    /// differences exactly as a batch of watcher events would be applied —
    /// the same invalidation, index updates and cache drops. Returns what it
    /// found; an empty diff touches nothing.
    ///
    /// Needs [`EmbeddedStorage`] (only then does the repository record the
    /// stamps the diff compares against). Call after the initial scan, which
    /// [`Repo::wait_for_media`] signals.
    pub async fn refresh(&self) -> mbr_core::repo::RepoDiff {
        let repo = Arc::clone(&self.repo);
        let diff = tokio::task::spawn_blocking(move || repo.diff_vault())
            .await
            .unwrap_or_default();
        if !diff.is_empty() {
            let root = self.repo.vault().root().to_path_buf();
            self.changes
                .apply(diff.events(&root), ChangeSource::Diff)
                .await;
        }
        self.repo.record_diff(&diff);
        diff
    }

    /// Announces the bound address; see [`announce_listening`].
    fn announce_listening(&self, local_addr: SocketAddr) {
        announce_listening(self.gui_mode, local_addr);
    }

    pub async fn start(&self) -> Result<(), ServerError> {
        self.start_with_ready_signal(None).await
    }

    /// Serves on a listener the caller has already bound, with no startup
    /// banner. For an embedder that picks its own address — `mbr --pdf` binds
    /// an ephemeral loopback port and must keep stdout free for the PDF.
    pub async fn serve_on(&self, listener: tokio::net::TcpListener) -> Result<(), ServerError> {
        serve(listener, self.router.clone()).await
    }

    /// Starts the server and optionally signals when ready to accept connections.
    /// If a sender is provided, it will receive `()` once the server is bound and listening.
    pub async fn start_with_ready_signal(
        &self,
        ready_tx: Option<tokio::sync::oneshot::Sender<()>>,
    ) -> Result<(), ServerError> {
        let (listener, _) = bind_with_retry(self.ip, self.port, 0).await?;
        let local_addr = listener
            .local_addr()
            .map_err(ServerError::LocalAddrFailed)?;
        self.announce_listening(local_addr);

        // Signal that server is ready before starting to serve
        if let Some(tx) = ready_tx
            && tx.send(()).is_err()
        {
            tracing::debug!("Ready signal receiver dropped (shutdown in progress)");
        }

        serve(listener, self.router.clone()).await
    }

    /// Starts the server with automatic port retry on address-in-use errors.
    ///
    /// If the configured port is already in use, this method will try incrementing
    /// the port (up to `max_retries` times) until it finds an available port.
    /// A warning is printed to stderr when the port is incremented.
    ///
    /// If a sender is provided, it will receive the actual bound port once the
    /// server is listening.
    pub async fn start_with_port_retry(
        &mut self,
        ready_tx: Option<tokio::sync::oneshot::Sender<u16>>,
        max_retries: u16,
    ) -> Result<(), ServerError> {
        let (listener, port) = bind_with_retry(self.ip, self.port, max_retries).await?;
        self.port = port;
        let local_addr = listener
            .local_addr()
            .map_err(ServerError::LocalAddrFailed)?;
        self.announce_listening(local_addr);

        // Signal that server is ready with the actual port
        if let Some(tx) = ready_tx
            && tx.send(port).is_err()
        {
            tracing::debug!("Port signal receiver dropped (shutdown in progress)");
        }

        serve(listener, self.router.clone()).await
    }

    /// WebSocket handler for live reload file change notifications.
    ///
    /// # Security
    ///
    /// WebSocket handshakes are exempt from the same-origin policy, so without
    /// this check any page the user happens to visit could open
    /// `ws://127.0.0.1:<port>/.mbr/ws/changes` and watch the private
    /// file-change feed in real time. Upgrades must therefore be same-origin,
    /// and a handshake with **no** `Origin` is rejected as well (browsers
    /// always send one on a WebSocket upgrade).
    ///
    /// `?source=` names the page's own note (its `markdown_source`), so frames
    /// about it can carry its current fingerprint: see
    /// [`crate::live_reload`].
    pub async fn websocket_handler(
        ws: WebSocketUpgrade,
        State(config): State<ServerState>,
        extract::Query(params): extract::Query<crate::live_reload::LiveReloadParams>,
        headers: HeaderMap,
    ) -> Response {
        if !headers.contains_key(header::ORIGIN) || !Self::is_same_origin(&headers) {
            tracing::warn!("Blocked cross-origin live-reload WebSocket upgrade");
            return (
                StatusCode::FORBIDDEN,
                "Cross-origin WebSocket upgrade blocked",
            )
                .into_response();
        }
        ws.on_upgrade(|socket| Self::handle_websocket(socket, config, params))
            .into_response()
    }

    async fn handle_websocket(
        socket: axum::extract::ws::WebSocket,
        config: ServerState,
        params: crate::live_reload::LiveReloadParams,
    ) {
        let (mut sender, mut receiver) = socket.split();
        let scope = crate::live_reload::LiveReloadScope::new(
            params,
            Arc::clone(config.repo.vault()),
            config.template_folder.as_deref(),
        );
        // A page rendered with its own page template also reloads when that
        // template (or a sibling) is saved.
        let page_template_folder = match scope.source().map(str::to_string) {
            Some(source) => {
                let repo = Arc::clone(&config.repo);
                tokio::task::spawn_blocking(move || {
                    crate::live_reload::page_template_folder(&repo, &source)
                })
                .await
                .ok()
                .flatten()
            }
            None => None,
        };
        let scope = scope.with_page_template_folder(page_template_folder);

        // If file watcher is not initialized, close the connection
        let Some(file_change_tx) = config.file_change_tx else {
            tracing::warn!("WebSocket connection attempted but file watcher is disabled");
            if let Err(e) = sender
                .send(axum::extract::ws::Message::Text(
                    r#"{"error":"File watcher not available"}"#.into(),
                ))
                .await
            {
                tracing::debug!("Failed to send error to WebSocket client: {e}");
            }
            return;
        };

        // Subscribe to file change events
        let mut rx = file_change_tx.subscribe();

        tracing::info!("WebSocket client connected for live reload");

        // Send initial connection confirmation
        if sender
            .send(axum::extract::ws::Message::Text(
                r#"{"status":"connected"}"#.to_string().into(),
            ))
            .await
            .is_err()
        {
            return;
        }

        // Handle bidirectional communication
        loop {
            tokio::select! {
                // Forward file change events to the client. The whole result is
                // bound (never matched with a refutable `Ok(..)` pattern): a
                // pattern mismatch permanently disables the branch for that
                // `select!`, so a single `Lagged` would silently kill live
                // reload for this tab with the socket still open.
                result = rx.recv() => {
                    let change_event = match live_reload_action(result) {
                        LiveReloadAction::Forward(event) => event,
                        LiveReloadAction::Skip => continue,
                        LiveReloadAction::Close => break,
                    };

                    let json = match scope.frame(&change_event).await {
                        Ok(j) => j,
                        Err(e) => {
                            tracing::error!("Failed to serialize change event: {}", e);
                            continue;
                        }
                    };

                    if sender
                        .send(axum::extract::ws::Message::Text(json.into()))
                        .await
                        .is_err()
                    {
                        tracing::info!("WebSocket client disconnected");
                        break;
                    }
                }

                // Handle incoming messages from client (mostly for connection health)
                msg = receiver.next() => {
                    match msg {
                        Some(Ok(axum::extract::ws::Message::Close(_))) => {
                            tracing::info!("WebSocket client closed connection");
                            break;
                        }
                        #[allow(clippy::collapsible_match)]
                        Some(Ok(axum::extract::ws::Message::Ping(data))) => {
                            if sender
                                .send(axum::extract::ws::Message::Pong(data))
                                .await
                                .is_err()
                            {
                                break;
                            }
                        }
                        Some(Err(e)) => {
                            tracing::error!("WebSocket error: {}", e);
                            break;
                        }
                        None => {
                            tracing::info!("WebSocket stream ended");
                            break;
                        }
                        _ => {}
                    }
                }
            }
        }
    }

    /// Serves `/.mbr/site.json` from a cached body.
    ///
    /// The body only changes when the repository does, so it is built once and
    /// reused until `invalidate_derived_caches` drops it. Building it is
    /// blocking CPU work on a large repo, so the (rare) rebuild runs on the
    /// blocking pool rather than stalling an async worker.
    pub async fn get_site_info(
        State(config): State<ServerState>,
    ) -> Result<impl IntoResponse, StatusCode> {
        // Wait for background scan to complete (watcher handles updates)
        if !config.repo.is_scan_complete() {
            tracing::debug!("get_site_info: waiting for background scan...");
            config.repo.wait_for_scan().await;
        }

        let (generation, cached) = config.site_json_cache.read().snapshot();
        let body = match cached {
            Some(body) => body,
            None => {
                let json_start = std::time::Instant::now();
                let repo = Arc::clone(&config.repo);
                let params = SiteJsonParams {
                    sort: config.sort.clone(),
                    sidebar_style: config.sidebar_style.clone(),
                    sidebar_max_items: config.sidebar_max_items,
                    relationship_tracking: config.relationship_tracking,
                };
                let built = tokio::task::spawn_blocking(move || render_site_json(&repo, &params))
                    .await
                    .map_err(|e| {
                        tracing::error!("site.json render task failed: {e}");
                        StatusCode::INTERNAL_SERVER_ERROR
                    })?
                    .inspect_err(|e| tracing::error!("Error serializing site json: {e}"))
                    .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
                // Publish only if the repository did not change while we built
                // (a concurrent request storing an equivalent body is harmless:
                // both were built from the same generation). This response
                // still carries the snapshot the request was answered from.
                config
                    .site_json_cache
                    .write()
                    .store(generation, built.clone());
                tracing::debug!(
                    "get_site_info JSON serialization: {:?}",
                    json_start.elapsed()
                );
                built
            }
        };

        Response::builder()
            .status(StatusCode::OK)
            .header("Content-Type", "application/json")
            .body(Body::from(body))
            .inspect_err(|e| tracing::error!("Error rendering site file: {e}"))
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
            .map(IntoResponse::into_response)
    }

    /// Returns media metadata (other_files) as JSON:
    /// `{"other_files": {...}, "populated": bool}`.
    ///
    /// Waits for the initial scan only, never for media metadata population:
    /// probing every video and PDF can take minutes on a large repository, and
    /// the entries (names, paths, kinds) are useful long before their
    /// durations and dimensions are. `populated` is `false` while that pass is
    /// still running; the media browser refetches until it is `true`.
    pub async fn get_media_info(
        State(config): State<ServerState>,
    ) -> Result<impl IntoResponse, StatusCode> {
        let start = std::time::Instant::now();

        if !config.repo.is_scan_complete() {
            tracing::debug!("get_media_info: waiting for background scan...");
            config.repo.wait_for_scan().await;
        }
        // Read before serializing: a `true` here guarantees every entry below
        // carries its metadata (the flag is published only once all are probed).
        let populated = config.repo.is_media_populated();

        let json_start = std::time::Instant::now();
        let media_data = serde_json::json!({
            "other_files": config.repo.published_other_files(),
            "populated": populated,
        });

        let resp = Response::builder()
            .status(StatusCode::OK)
            .header("Content-Type", "application/json")
            .body(
                serde_json::to_string(&media_data)
                    .inspect_err(|e| tracing::error!("Error serializing media json: {e}"))
                    .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?,
            )
            .inspect_err(|e| tracing::error!("Error rendering media file: {e}"))
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        tracing::debug!(
            "get_media_info completed in {:?} (JSON: {:?})",
            start.elapsed(),
            json_start.elapsed()
        );
        Ok(resp.into_response())
    }

    /// Search endpoint for finding files by metadata and content.
    ///
    /// POST /.mbr/search
    ///
    /// Request body (JSON):
    /// ```json
    /// {
    ///   "q": "search query",
    ///   "limit": 50,           // optional, default 50
    ///   "scope": "all",        // "metadata", "content", or "all"
    ///   "filetype": "markdown",// optional filter
    ///   "folder": "/docs"      // optional folder scope
    /// }
    /// ```
    ///
    /// Response (JSON):
    /// ```json
    /// {
    ///   "query": "search query",
    ///   "total_matches": 42,
    ///   "results": [...],
    ///   "duration_ms": 15
    /// }
    /// ```
    pub async fn search_handler(
        State(config): State<ServerState>,
        Json(query): Json<SearchQuery>,
    ) -> impl IntoResponse {
        tracing::debug!("Search request: q={:?}, scope={:?}", query.q, query.scope);

        // Don't wait for scan — search with whatever files are available now.
        let scan_in_progress = !config.repo.is_scan_complete();

        // Only extract text for non-markdown searches (gated on scan completion)
        if config.repo.is_scan_complete()
            && (query.filetype.as_deref() == Some("all")
                || (query.filetype.is_some() && query.filetype.as_deref() != Some("markdown")))
        {
            config.repo.ensure_text_extracted();
        }

        let repo = config.repo.clone();

        // Clone query string for error handling (query is moved into closure)
        let query_str = query.q.clone();

        // Run search on blocking thread pool (grep does synchronous I/O)
        let search_result = tokio::task::spawn_blocking(move || {
            SearchEngine::new(repo).search_with_other_paths(&query)
        })
        .await;

        let mut response = match search_result {
            Ok(Ok(r)) => r,
            Ok(Err(e)) => {
                tracing::error!("Search error: {e}");
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(serde_json::json!({
                        "error": format!("Search failed: {}", e),
                        "query": query_str,
                        "total_matches": 0,
                        "results": [],
                        "duration_ms": 0
                    })),
                );
            }
            Err(e) => {
                tracing::error!("Search task panicked: {e}");
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(serde_json::json!({
                        "error": "Search task failed",
                        "query": query_str,
                        "total_matches": 0,
                        "results": [],
                        "duration_ms": 0
                    })),
                );
            }
        };

        response.scan_in_progress = scan_in_progress;

        tracing::debug!(
            "Search completed: {} results in {}ms",
            response.total_matches,
            response.duration_ms
        );

        match serde_json::to_value(&response) {
            Ok(value) => (StatusCode::OK, Json(value)),
            Err(e) => {
                tracing::error!("Failed to serialize search response: {e}");
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(serde_json::json!({
                        "error": "Failed to serialize search response",
                        "query": query_str,
                        "total_matches": 0,
                        "results": [],
                        "duration_ms": 0
                    })),
                )
            }
        }
    }

    /// Task query endpoint for the task browser.
    ///
    /// `POST /.mbr/tasks`
    ///
    /// Every request field is optional, so `{}` means "all incomplete tasks in
    /// the repository, grouped by file":
    ///
    /// ```json
    /// {
    ///   "q": "report #work",
    ///   "folder": "/docs/",
    ///   "statuses": ["open"],
    ///   "priorities": [],
    ///   "due": "any",
    ///   "mode": "category",
    ///   "limit": 500
    /// }
    /// ```
    ///
    /// Returns `404` when `tasks_enabled` is off. Server/GUI only — static
    /// builds have no task endpoint at all.
    ///
    /// The first request builds the index (one sequential read pass over the
    /// repository's markdown); later ones reuse it, and the watcher keeps it
    /// fresh. Like search, this does not wait for the repository scan: partial
    /// results with `scan_in_progress: true` beat a hung panel.
    pub async fn tasks_handler(
        State(config): State<ServerState>,
        Json(query): Json<mbr_core::task_query::TaskQuery>,
    ) -> Response<Body> {
        if !config.tasks_enabled {
            return Self::tasks_error(StatusCode::NOT_FOUND, "Task browsing is disabled");
        }

        let scan_in_progress = !config.repo.is_scan_complete();

        if let Err(e) = config.task_index.ensure_built(&config.repo).await {
            tracing::error!("Task index build failed: {e}");
            return Self::tasks_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to build the task index",
            );
        }

        let files = config.task_index.snapshot();
        // The reader's date when the request names one (it always does from
        // the browser), so "overdue" turns over at the reader's midnight.
        let today = query.today.unwrap_or_else(mbr_core::dates::local_today);
        if query.mode == mbr_core::task_query::TaskMode::Grid {
            // The day notes of the range come from the memoized periodic
            // index; while it is unavailable (calendar off, scan still
            // running) no undated counts are reported, and
            // `scan_in_progress` says why.
            let periodic = config.periodic_index();
            return Self::respond_with_task_query(scan_in_progress, move || {
                mbr_core::task_query::run_grid_query(&files, &query, today, periodic.as_deref())
            })
            .await;
        }
        Self::respond_with_task_query(scan_in_progress, move || {
            mbr_core::task_query::run_query(&files, &query, today)
        })
        .await
    }

    /// Runs a task query off the async runtime and answers with it: the one
    /// pipeline (panic → 500, `scan_in_progress`, log, serialize) both
    /// response shapes of `POST /.mbr/tasks` go through.
    ///
    /// Grouping is pure CPU work over an in-memory snapshot, but a repository
    /// with a hundred thousand tasks makes it long enough to be worth keeping
    /// off the async runtime.
    async fn respond_with_task_query<R: TaskQueryOutcome>(
        scan_in_progress: bool,
        run: impl FnOnce() -> R + Send + 'static,
    ) -> Response<Body> {
        let mut response = match tokio::task::spawn_blocking(run).await {
            Ok(response) => response,
            Err(e) => {
                tracing::error!("Task query task panicked: {e}");
                return Self::tasks_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Task query task failed",
                );
            }
        };
        response.set_scan_in_progress(scan_in_progress);
        tracing::debug!("Task query completed: {}", response.summary());
        match serde_json::to_vec(&response) {
            Ok(body) => build_response_or_500(
                Response::builder()
                    .status(StatusCode::OK)
                    .header("Content-Type", "application/json")
                    .body(Body::from(body)),
            ),
            Err(e) => {
                tracing::error!("Failed to serialize task response: {e}");
                Self::tasks_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Failed to serialize task response",
                )
            }
        }
    }

    /// A JSON error body shaped like an empty task response, so the frontend
    /// can render a failure without a second parse path.
    fn tasks_error(status: StatusCode, message: &str) -> Response<Body> {
        let body = serde_json::json!({
            "error": message,
            "groups": [],
            "folders": [],
            "total_matches": 0,
            "duration_ms": 0,
            "scan_in_progress": false,
        });
        build_response_or_500(
            Response::builder()
                .status(status)
                .header("Content-Type", "application/json")
                .body(Body::from(body.to_string())),
        )
    }

    /// Enforces the access policy shared by the raw-fetch and save editing
    /// endpoints. Returns `Ok(())` when the request may proceed, or `Err(resp)`
    /// with the appropriate error response.
    ///
    /// Policy:
    /// 1. Editing must be enabled (`403` otherwise).
    /// 2. CSRF: the request must carry `X-MBR-Edit: 1` and be same-origin
    ///    (`403` otherwise).
    /// 3. Host: when **no** token is configured, the `Host` header must name a
    ///    loopback address or the bound address (`403` otherwise). Same-origin
    ///    alone does not stop DNS rebinding — a rebound attacker page *is*
    ///    genuinely same-origin — so the `Host` name is the only thing that
    ///    distinguishes it. This check is skipped once a token is configured,
    ///    because then the token is the authority and the server may
    ///    legitimately sit behind a reverse proxy presenting any `Host`.
    /// 4. Token: required whenever a token is configured, for any non-loopback
    ///    caller, or when `edit_require_token_on_loopback` is set. Verified
    ///    against `edit_token_hash` as a bearer token (`401` otherwise).
    ///
    /// Deriving (4) from the peer IP alone was a bypass: behind the
    /// TLS-terminating reverse proxy that `docs/features/editing.md` recommends,
    /// every request arrives from 127.0.0.1, so a configured `edit_token_hash`
    /// was never checked. A configured token is now *always* enforced.
    fn check_edit_access(
        config: &ServerState,
        headers: &HeaderMap,
        peer_ip: std::net::IpAddr,
    ) -> Result<(), (StatusCode, &'static str)> {
        if !config.edit_enabled {
            return Err((StatusCode::FORBIDDEN, "Editing is not enabled"));
        }

        // CSRF: custom header that browsers won't send cross-origin without a
        // CORS preflight (which we never grant).
        let csrf_ok = headers
            .get("x-mbr-edit")
            .and_then(|v| v.to_str().ok())
            .map(|v| v == "1")
            .unwrap_or(false);
        if !csrf_ok {
            return Err((
                StatusCode::FORBIDDEN,
                "Missing or invalid X-MBR-Edit header",
            ));
        }

        if !Self::is_same_origin(headers) {
            return Err((StatusCode::FORBIDDEN, "Cross-origin edit request blocked"));
        }

        // Without a token, the only thing separating a DNS-rebound attacker
        // page from the real local UI is the name it used to reach us.
        let token_configured = config.edit_token_hash.is_some();
        if !Self::host_may_edit(config, headers) {
            return Err((
                StatusCode::FORBIDDEN,
                "Host header does not name this server",
            ));
        }

        let caller_is_loopback = peer_ip.is_loopback();
        let require_token =
            token_configured || !caller_is_loopback || config.edit_require_token_on_loopback;
        if require_token {
            let provided = headers
                .get(header::AUTHORIZATION)
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.strip_prefix("Bearer "))
                .map(str::trim);
            let ok = match (&config.edit_token_hash, provided) {
                (Some(hash), Some(token)) => mbr_core::edit_auth::verify_token(hash, token),
                _ => false,
            };
            if !ok {
                return Err((StatusCode::UNAUTHORIZED, "A valid edit token is required"));
            }
        }

        Ok(())
    }

    /// Whether a request that reached us under this `Host` could ever pass
    /// [`Self::check_edit_access`]'s Host gate.
    ///
    /// With a token configured the Host is not checked (the token is the
    /// defence, and a 401 is how a remote reader is asked for it). Without one,
    /// only a loopback name or the bind address may edit. Shared with
    /// [`Self::page_edit_enabled`] so a page never advertises editing the
    /// endpoints will refuse with a 403.
    fn host_may_edit(config: &ServerState, headers: &HeaderMap) -> bool {
        config.edit_token_hash.is_some() || host_header_is_allowed(headers, config.bind_ip)
    }

    /// The `edit_enabled` a page rendered for this request should advertise.
    ///
    /// `config.edit_enabled` alone is not enough: a page reached through
    /// `tailscale serve` or a reverse proxy, with no token configured, would
    /// say editing is on and then have every write refused with a 403 — the
    /// task checkboxes, the editor and flashcard reviews all failing per click.
    fn page_edit_enabled(config: &ServerState, headers: &HeaderMap) -> bool {
        config.edit_enabled && Self::host_may_edit(config, headers)
    }

    /// Best-effort same-origin check for CSRF protection.
    ///
    /// Prefers the `Sec-Fetch-Site` metadata header (sent by all modern
    /// browsers); falls back to comparing the `Origin` host to the `Host`
    /// header. A request with no `Origin` at all (e.g. a non-browser client) is
    /// allowed — CSRF requires an attacker-controlled document, which always
    /// yields an `Origin`/`Sec-Fetch-Site`.
    fn is_same_origin(headers: &HeaderMap) -> bool {
        if let Some(sfs) = headers.get("sec-fetch-site").and_then(|v| v.to_str().ok()) {
            return sfs == "same-origin" || sfs == "none";
        }
        match (
            headers.get(header::ORIGIN).and_then(|v| v.to_str().ok()),
            headers.get(header::HOST).and_then(|v| v.to_str().ok()),
        ) {
            (Some(origin), Some(host)) => origin
                .split_once("://")
                .map(|(_, origin_host)| origin_host == host)
                .unwrap_or(false),
            // No Origin header: not a cross-origin browser request.
            (None, _) => true,
            _ => false,
        }
    }

    /// Resolves a URL path to an existing, editable markdown file on disk.
    ///
    /// Only `ResolvedPath::MarkdownFile` targets are accepted (no file
    /// creation), and the canonical path must stay within the repository root
    /// (defense-in-depth against traversal/symlink escape).
    fn resolve_editable_markdown(
        config: &ServerState,
        path: &str,
    ) -> Result<PathBuf, (StatusCode, &'static str)> {
        let tag_url_sources = mbr_core::config::tag_sources_to_url_sources(&config.tag_sources);
        let resolver_config = config.resolver_config(&tag_url_sources);

        match resolve_request_path(&resolver_config, path) {
            ResolvedPath::MarkdownFile(md_path) => {
                // Defense in depth: canonicalize again, inside the vault, so a
                // link out of the repository can never be written through, and
                // require an existing file.
                let vault = config.vault();
                match vault
                    .vault_path(&md_path)
                    .and_then(|path| vault.canonicalize(&path))
                {
                    Ok(canonical) if vault.is_file(&canonical) => Ok(vault.key(&canonical)),
                    _ => Err((StatusCode::BAD_REQUEST, "Invalid path")),
                }
            }
            _ => Err((StatusCode::NOT_FOUND, "Not an editable markdown file")),
        }
    }

    /// [`Self::resolve_editable_markdown`], asked again after a short pause
    /// while it fails.
    ///
    /// Resolution runs before the per-file write lock (the lock is keyed by
    /// what it returns), so it can `stat` a note while another request's
    /// atomic write is renaming over it. On Windows that open can fail for a
    /// moment (the replaced file is delete-pending, which surfaces as
    /// `PermissionDenied`), and the resolver reads any stat error as "absent":
    /// a spurious 404 (or, from the canonicalize check, 400) for a file that is
    /// plainly there. Seen on CI as `test_concurrent_task_toggles_on_one_file_both_land`
    /// failing on Windows aarch64. A real miss costs three 20 ms pauses, on an
    /// edit endpoint only.
    async fn resolve_editable_markdown_settled(
        config: &ServerState,
        path: &str,
    ) -> Result<PathBuf, (StatusCode, &'static str)> {
        const RETRIES: usize = 3;
        const PAUSE: std::time::Duration = std::time::Duration::from_millis(20);
        let mut result = Self::resolve_editable_markdown(config, path);
        for _ in 0..RETRIES {
            if result.is_ok() {
                break;
            }
            tokio::time::sleep(PAUSE).await;
            result = Self::resolve_editable_markdown(config, path);
        }
        result
    }

    /// GET /.mbr/raw/{*path} — returns the raw markdown source of an existing
    /// file plus an `X-MBR-Content-Hash` header for optimistic concurrency.
    /// Whether a request may see the frontmatter fields `fields`: any public
    /// field, always; a private contact field (`emails`, `phones`,
    /// `addresses`, …; [`mbr_core::contact::is_public_frontmatter_key`]) only
    /// when the request passes [`Self::check_edit_access`] — editing on (GUI,
    /// or `--edit`), same-origin with `X-MBR-Edit: 1`, and the edit token
    /// whenever one is configured or the caller is not on loopback. The same
    /// fields `site.json` leaves out.
    ///
    /// `Some` is the refusal to send.
    fn field_access_refusal<'f>(
        config: &ServerState,
        headers: &HeaderMap,
        peer_ip: std::net::IpAddr,
        mut fields: impl Iterator<Item = &'f str>,
    ) -> Option<Response> {
        if fields.all(mbr_core::contact::is_public_frontmatter_key) {
            return None;
        }
        Self::check_edit_access(config, headers, peer_ip)
            .err()
            .map(|(status, message)| {
                (
                    status,
                    Json(serde_json::json!({
                        "error": format!("private contact fields need edit access: {message}")
                    })),
                )
                    .into_response()
            })
    }

    /// `GET /.mbr/notes?type=person&fields=title,emails`: the notes of a
    /// type (every note without `type`; case-insensitive), each
    /// `{path, url, title, type, tags, fields}` with the named frontmatter
    /// fields lossless ([`mbr_core::site::notes_with_fields`]). Private
    /// contact fields need edit access ([`Self::field_access_refusal`]).
    pub async fn notes_handler(
        extract::Query(params): extract::Query<NotesParams>,
        State(config): State<ServerState>,
        ConnectInfo(peer): ConnectInfo<SocketAddr>,
        headers: HeaderMap,
    ) -> Response {
        let fields: Vec<String> = params
            .fields
            .as_deref()
            .unwrap_or_default()
            .split(',')
            .map(str::trim)
            .filter(|f| !f.is_empty())
            .fold(Vec::new(), |mut fields, field| {
                if !fields.iter().any(|f| f == field) {
                    fields.push(field.to_string());
                }
                fields
            });
        if let Some(refusal) = Self::field_access_refusal(
            &config,
            &headers,
            peer.ip(),
            fields.iter().map(String::as_str),
        ) {
            return refusal;
        }
        if !config.repo.is_scan_complete() {
            config.repo.wait_for_scan().await;
        }
        let repo = Arc::clone(&config.repo);
        let note_type = params.note_type.filter(|t| !t.trim().is_empty());
        match tokio::task::spawn_blocking(move || {
            mbr_core::site::notes_with_fields(&repo, note_type.as_deref(), &fields)
        })
        .await
        {
            Ok(notes) => Json(serde_json::json!({ "notes": notes })).into_response(),
            Err(e) => {
                tracing::error!("notes: task failed: {e}");
                StatusCode::INTERNAL_SERVER_ERROR.into_response()
            }
        }
    }

    /// `GET /.mbr/fields/{key}/values`: the distinct values of a frontmatter
    /// field with how many notes use each, most used first
    /// (`{key, values: [{value, count}]}`; [`mbr_core::site::field_values`]),
    /// for autocomplete. A private contact field needs edit access.
    pub async fn field_values_handler(
        extract::Path(key): extract::Path<String>,
        State(config): State<ServerState>,
        ConnectInfo(peer): ConnectInfo<SocketAddr>,
        headers: HeaderMap,
    ) -> Response {
        if let Some(refusal) =
            Self::field_access_refusal(&config, &headers, peer.ip(), std::iter::once(key.as_str()))
        {
            return refusal;
        }
        if !config.repo.is_scan_complete() {
            config.repo.wait_for_scan().await;
        }
        let values: Vec<serde_json::Value> = mbr_core::site::field_values(&config.repo, &key)
            .into_iter()
            .map(|(value, count)| serde_json::json!({ "value": value, "count": count }))
            .collect();
        Json(serde_json::json!({ "key": key, "values": values })).into_response()
    }

    pub async fn raw_markdown_handler(
        extract::Path(path): extract::Path<String>,
        State(config): State<ServerState>,
        ConnectInfo(peer): ConnectInfo<SocketAddr>,
        headers: HeaderMap,
    ) -> Response {
        if let Err(err) = Self::check_edit_access(&config, &headers, peer.ip()) {
            return err.into_response();
        }
        let md_path = match Self::resolve_editable_markdown_settled(&config, &path).await {
            Ok(p) => p,
            Err(err) => return err.into_response(),
        };

        match Self::read_editable_bytes(&config, &md_path, "editing").await {
            Ok(bytes) => {
                let hash = mbr_core::edit_auth::content_hash(&bytes);
                let mut resp = (StatusCode::OK, bytes).into_response();
                resp.headers_mut().insert(
                    header::CONTENT_TYPE,
                    HeaderValue::from_static("text/markdown; charset=utf-8"),
                );
                if let Ok(hv) = HeaderValue::from_str(&hash) {
                    resp.headers_mut().insert("x-mbr-content-hash", hv);
                }
                resp
            }
            Err(error) => error.into_response(),
        }
    }

    /// POST /.mbr/edit/{*path} — overwrites an existing markdown file with the
    /// provided content, guarded by an optimistic-concurrency hash check and an
    /// atomic temp-file-then-rename write.
    pub async fn save_markdown_handler(
        extract::Path(path): extract::Path<String>,
        State(config): State<ServerState>,
        ConnectInfo(peer): ConnectInfo<SocketAddr>,
        headers: HeaderMap,
        Json(req): Json<EditRequest>,
    ) -> Response {
        if let Err(err) = Self::check_edit_access(&config, &headers, peer.ip()) {
            return err.into_response();
        }
        let md_path = match Self::resolve_editable_markdown_settled(&config, &path).await {
            Ok(p) => p,
            Err(err) => return err.into_response(),
        };
        if let Err(err) = config.refuse_read_only(&md_path) {
            return err.into_response();
        }
        // Held across the hash check and the write, so no other write can
        // land in between and be overwritten unseen.
        let _write_guard = config.file_write_locks.lock(&md_path).await;

        // Optimistic concurrency: reject if the file changed since it was loaded.
        let current = match Self::read_editable_bytes(&config, &md_path, "save").await {
            Ok(bytes) => bytes,
            Err(error) => return error.into_response(),
        };
        if let Some(conflict) = Self::base_hash_conflict(&current, Some(&req.base_hash)) {
            return conflict;
        }

        let new_bytes = req.content.into_bytes();
        let new_hash = mbr_core::edit_auth::content_hash(&new_bytes);

        match Self::atomic_write_file_async(&config, &md_path, new_bytes).await {
            Ok(()) => {}
            Err(e @ FileOpError::ReadOnly) => return e.into_response(),
            Err(e) => {
                tracing::error!("Failed to save markdown: {e:?}");
                return (StatusCode::INTERNAL_SERVER_ERROR, "Write failed").into_response();
            }
        }

        // Trigger live-reload for connected clients.
        if let Some(tx) = &config.file_change_tx {
            let relative =
                pathdiff::diff_paths(&md_path, &config.base_dir).unwrap_or_else(|| md_path.clone());
            let _ = tx.send(mbr_core::change_event::FileChangeEvent {
                path: md_path.to_string_lossy().to_string(),
                relative_path: relative.to_string_lossy().to_string(),
                event: mbr_core::change_event::ChangeEventType::Modified,
            });
        }

        let mut resp = (StatusCode::OK, "Saved").into_response();
        if let Ok(hv) = HeaderValue::from_str(&new_hash) {
            resp.headers_mut().insert("x-mbr-content-hash", hv);
        }
        resp
    }

    /// POST /.mbr/task — flips the status of a single task line.
    ///
    /// ```json
    /// { "path": "docs/guide.md", "line": 42,
    ///   "expected": "- [ ] write the report !!", "to": "done" }
    /// ```
    ///
    /// ```json
    /// { "line": 42, "text": "- [x] write the report !! @done(2026-08-04 14:32)" }
    /// ```
    ///
    /// Gated on `edit_enabled` and the same [`Self::check_edit_access`] policy
    /// as every other write endpoint — this writes to the user's files, so it
    /// answers to the editing switch, not to `tasks_enabled` (in-document
    /// checkboxes exist whether or not the task browser does).
    ///
    /// # `expected` and `base_hash`
    ///
    /// `expected` alone is not enough. It proves that line `line` still reads
    /// the way the client thinks, not that it is the *same task*: add two lines
    /// above a list of identical `- [ ] call back` items and a page rendered
    /// before the edit would toggle a different one, silently. So the client
    /// also sends `base_hash`, the version of the file its line numbers come
    /// from — the page's own render (`markdown_source_hash`) or its
    /// `/.mbr/raw` read — and any other version on disk is a `409`. The
    /// response carries the new version, so a page's consecutive writes chain.
    /// `base_hash` is optional: without it the line check is all there is, as
    /// before.
    ///
    /// | Status | Cause |
    /// |--------|-------|
    /// | `403` / `401` | [`Self::check_edit_access`] (disabled, CSRF, cross-origin, `Host`, token) |
    /// | `404` | The path is not an editable markdown file, or it could not be read |
    /// | `503` | The note is not downloaded (a cloud provider's placeholder) and did not arrive within a few seconds; `Retry-After` |
    /// | `400` | Path outside the root, a file that is not UTF-8, no such line, or the line is not a task |
    /// | `409` | The line no longer matches `expected`, or `base_hash` names another version of the file |
    /// | `422` | The body is not a well-formed request (axum's `Json` rejection, before this handler runs); or, with a JSON body `{"error", "reason": "lone_carriage_return"}`, the note has carriage-return-only line endings and cannot be addressed by line |
    /// | `500` | The write failed |
    pub async fn task_toggle_handler(
        State(config): State<ServerState>,
        ConnectInfo(peer): ConnectInfo<SocketAddr>,
        headers: HeaderMap,
        Json(req): Json<TaskToggleRequest>,
    ) -> Response {
        if let Err(err) = Self::check_edit_access(&config, &headers, peer.ip()) {
            return err.into_response();
        }
        let md_path = match Self::resolve_editable_markdown_settled(&config, &req.path).await {
            Ok(p) => p,
            Err(err) => return err.into_response(),
        };
        if let Err(err) = config.refuse_read_only(&md_path) {
            return err.into_response();
        }
        let _write_guard = config.file_write_locks.lock(&md_path).await;

        let source = match Self::read_markdown_source(&config, &md_path, "task toggle").await {
            Ok(source) => source,
            Err(error) => return error.into_response(),
        };
        if let Some(conflict) =
            Self::base_hash_conflict(source.as_bytes(), req.base_hash.as_deref())
        {
            return conflict;
        }

        // Local wall clock, matching the naive/local dates `tasks.rs` parses.
        let stamp = config.tasks_stamp_done.then(mbr_core::dates::local_now);
        let patched =
            match mbr_core::tasks::patch_task_line(&source, req.line, &req.expected, req.to, stamp)
            {
                Ok(patched) => patched,
                Err(e) => {
                    let status = match e {
                        TaskPatchError::Mismatch { .. } => StatusCode::CONFLICT,
                        TaskPatchError::LineOutOfRange { .. } | TaskPatchError::NotATask { .. } => {
                            StatusCode::BAD_REQUEST
                        }
                        TaskPatchError::LoneCarriageReturn => {
                            return Self::lone_carriage_return_response(&e);
                        }
                    };
                    return (status, e.to_string()).into_response();
                }
            };

        let hash = mbr_core::edit_auth::content_hash(patched.source.as_bytes());
        if let Err(e) =
            Self::atomic_write_file_async(&config, &md_path, patched.source.into_bytes()).await
        {
            tracing::error!("Failed to write task toggle: {e:?}");
            return e.into_response();
        }

        Self::announce_in_place_edit(&config, &md_path);

        Json(TaskToggleResponse {
            line: req.line,
            text: patched.text,
            hash,
        })
        .into_response()
    }

    /// The `409` for a write whose `base_hash` names another version of the
    /// file than `current`, the bytes read under the file's write lock; `None`
    /// when they agree or the client sent no hash.
    ///
    /// The one comparison behind `/.mbr/edit`'s required hash and the optional
    /// one on `/.mbr/task` and `/.mbr/flashcard-review`, all against
    /// [`mbr_core::edit_auth::content_hash`] — the fingerprint `/.mbr/raw`
    /// reports and a rendered page carries as `markdown_source_hash`.
    fn base_hash_conflict(current: &[u8], base_hash: Option<&str>) -> Option<Response> {
        let base_hash = base_hash?;
        (mbr_core::edit_auth::content_hash(current) != base_hash).then(|| {
            (
                StatusCode::CONFLICT,
                "File changed on disk since it was loaded",
            )
                .into_response()
        })
    }

    /// The `422` for a line-addressed write (`/.mbr/task`,
    /// `/.mbr/flashcard-review`) refused because the note has carriage-return-
    /// only line endings: `{"error": <message>, "reason": "lone_carriage_return"}`.
    ///
    /// Not a `409`: the client reads a `409` as "the note changed elsewhere"
    /// and offers a reload, which cannot help here — the note itself has to be
    /// converted. The `reason` is what lets the client say so.
    fn lone_carriage_return_response(error: &dyn std::error::Error) -> Response {
        (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(serde_json::json!({
                "error": error.to_string(),
                "reason": mbr_core::errors::LONE_CARRIAGE_RETURN_REASON,
            })),
        )
            .into_response()
    }

    /// Reads a markdown file a line-level write is about to patch.
    ///
    /// Shared by `POST /.mbr/task` and `POST /.mbr/flashcard-review`; `action`
    /// only names the caller in the log line. Callers hold the file's
    /// [`FileWriteLocks`] guard from before this read until after the write.
    async fn read_markdown_source(
        config: &ServerState,
        md_path: &Path,
        action: &str,
    ) -> Result<String, EditReadError> {
        let bytes = Self::read_editable_bytes(config, md_path, action).await?;
        String::from_utf8(bytes).map_err(|_| EditReadError::NotUtf8)
    }

    /// After a line-level write: live-reload for connected clients, then the
    /// task index, which the watcher would also refresh — but only after its
    /// debounce, and the client that sent the write expects its own next query
    /// to see the change. (A flashcard review inserts lines, which moves every
    /// task below it, so it needs the invalidation as much as a toggle does.)
    fn announce_in_place_edit(config: &ServerState, md_path: &Path) {
        Self::broadcast_change(
            config,
            md_path,
            mbr_core::change_event::ChangeEventType::Modified,
        );
        config.task_index.invalidate_file(
            md_path,
            &mbr_core::change_event::ChangeEventType::Modified,
            &config.repo,
        );
    }

    /// POST /.mbr/flashcard-review — appends one review to a flashcard's
    /// history.
    ///
    /// ```json
    /// { "path": "notes/french.md", "line": 12,
    ///   "expected": "What is the capital of France?", "rating": "good",
    ///   "at": "2026-10-06 13:45" }
    /// ```
    ///
    /// ```json
    /// { "entry": "2026-10-06 13:45 - Good", "line": 15,
    ///   "inserted_at": 14, "inserted": [": ___Review History___", "  * 2026-10-06 13:45 - Good"] }
    /// ```
    ///
    /// Same gate, same `expected` guard and same atomic write as
    /// [`Self::task_toggle_handler`]; the source surgery is
    /// [`mbr_core::flashcards::append_review`].
    ///
    /// The entry is stamped with the **reviewer's** wall clock (`at`), not the
    /// server's: the format carries no offset and the deck replays entries as
    /// browser-local time, so a server in another time zone would put every
    /// review hours away from where FSRS's 1m/10m steps expect it. `at` is
    /// held to the exact entry format and to within
    /// [`mbr_core::flashcards::REVIEW_TIME_WINDOW_HOURS`] of the server's UTC
    /// clock — any real time zone passes, garbage and far past/future do not.
    ///
    /// | Status | Cause |
    /// |--------|-------|
    /// | `403` / `401` | [`Self::check_edit_access`] |
    /// | `404` | The path is not an editable markdown file, or it could not be read |
    /// | `503` | The note is not downloaded (a cloud provider's placeholder) and did not arrive within a few seconds; `Retry-After` |
    /// | `400` | Path outside the root, or a file that is not UTF-8 |
    /// | `409` | `base_hash` names another version of the file; the line is gone, changed, or no longer a top-level term — the client's copy is stale — or no insertion keeps every other card intact |
    /// | `422` | Malformed body, including an unknown rating or a missing, malformed or implausible `at`; or, with a JSON body `{"error", "reason": "lone_carriage_return"}`, the note has carriage-return-only line endings and cannot be addressed by line |
    /// | `500` | The write failed |
    pub async fn flashcard_review_handler(
        State(config): State<ServerState>,
        ConnectInfo(peer): ConnectInfo<SocketAddr>,
        headers: HeaderMap,
        Json(req): Json<FlashcardReviewRequest>,
    ) -> Response {
        if let Err(err) = Self::check_edit_access(&config, &headers, peer.ip()) {
            return err.into_response();
        }
        let md_path = match Self::resolve_editable_markdown_settled(&config, &req.path).await {
            Ok(p) => p,
            Err(err) => return err.into_response(),
        };
        if let Err(err) = config.refuse_read_only(&md_path) {
            return err.into_response();
        }
        let reviewed_at =
            match mbr_core::flashcards::parse_review_time(&req.at, mbr_core::dates::utc_now()) {
                Ok(time) => time,
                Err(e) => return (StatusCode::UNPROCESSABLE_ENTITY, e.to_string()).into_response(),
            };
        let _write_guard = config.file_write_locks.lock(&md_path).await;
        let source = match Self::read_markdown_source(&config, &md_path, "flashcard review").await {
            Ok(source) => source,
            Err(error) => return error.into_response(),
        };
        if let Some(conflict) =
            Self::base_hash_conflict(source.as_bytes(), req.base_hash.as_deref())
        {
            return conflict;
        }

        let patch = match mbr_core::flashcards::append_review(
            &source,
            req.line,
            &req.expected,
            req.rating,
            reviewed_at,
        ) {
            Ok(patch) => patch,
            Err(e @ FlashcardPatchError::LoneCarriageReturn) => {
                return Self::lone_carriage_return_response(&e);
            }
            Err(e) => return (StatusCode::CONFLICT, e.to_string()).into_response(),
        };

        let entry_line = patch.entry_line();
        let hash = mbr_core::edit_auth::content_hash(patch.source.as_bytes());
        if let Err(e) =
            Self::atomic_write_file_async(&config, &md_path, patch.source.into_bytes()).await
        {
            tracing::error!("Failed to write flashcard review: {e:?}");
            return e.into_response();
        }
        Self::announce_in_place_edit(&config, &md_path);

        Json(FlashcardReviewResponse {
            line: entry_line,
            entry: patch.entry,
            inserted_at: patch.inserted_at,
            inserted: patch.inserted,
            hash,
        })
        .into_response()
    }

    /// Resolves a repo-relative path that may not yet exist to an absolute
    /// path, guarding against traversal and symlink escape.
    ///
    /// Rejects any `..` (or absolute) component, joins onto the canonical repo
    /// root, then canonicalizes the deepest **existing** ancestor and asserts it
    /// stays within the root. Does not require the target to exist or to be
    /// markdown — callers enforce extensions where relevant (create/move do;
    /// mkdir does not).
    fn resolve_new_target(config: &ServerState, rel: &str) -> Result<PathBuf, FileOpError> {
        let vault = config.vault();
        resolve_new_target_path(vault, rel).map(|path| vault.key(&path))
    }

    /// Whether `path` ends in a configured markdown extension (case-insensitive).
    fn path_has_markdown_extension(path: &Path, exts: &[String]) -> bool {
        path.extension()
            .and_then(|e| e.to_str())
            .map(|e| mbr_core::repo::is_markdown_extension(&e.to_lowercase(), exts))
            .unwrap_or(false)
    }

    /// Whether `path`'s file name is the configured index file.
    fn path_is_index(path: &Path, index_file: &str) -> bool {
        path.file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n == index_file)
    }

    /// The repo-relative path of `path`, always `/`-separated.
    ///
    /// This feeds the `path` field of the file-operation responses, which is
    /// documented as e.g. `notes/image.png`, so it must not become
    /// `notes\image.png` on Windows.
    fn rel_path_string(path: &Path, base_dir: &Path) -> String {
        let relative = pathdiff::diff_paths(path, base_dir).unwrap_or_else(|| path.to_path_buf());
        mbr_core::url_path::path_to_url(&relative)
    }

    /// [`Vault::write_atomic`] for an index key, with the error the
    /// file-operation endpoints answer with. Blocking; async callers use
    /// [`Self::atomic_write_file_async`]. For the desktop this is
    /// [`crate::file_write::atomic_write`] (temp file beside the target,
    /// permissions kept, rename).
    fn atomic_write_file(
        config: &ServerState,
        path: &Path,
        bytes: &[u8],
    ) -> Result<(), FileOpError> {
        let target = config.vault_path(path)?;
        Ok(config.vault().write_atomic(&target, bytes)?)
    }

    /// [`Self::atomic_write_file`] off the async executor.
    async fn atomic_write_file_async(
        config: &ServerState,
        path: &Path,
        bytes: Vec<u8>,
    ) -> Result<(), FileOpError> {
        let vault = Arc::clone(config.repo.vault());
        let target = config.vault_path(path)?;
        tokio::task::spawn_blocking(move || vault.write_atomic(&target, &bytes))
            .await
            .map_err(|e| FileOpError::Io(std::io::Error::other(e)))?
            .map_err(FileOpError::from)
    }

    /// The bytes of the file behind an index key, read through the vault on a
    /// blocking thread (where `tokio::fs` read them).
    /// Reads a note an edit endpoint (`/.mbr/raw`, `/.mbr/edit`, `/.mbr/task`,
    /// `/.mbr/flashcard-review`) is about to hand out or patch; `action` only
    /// names the caller in the log line.
    ///
    /// A note the vault reports not downloaded — or whose read fails that way
    /// — is requested from the provider and polled for up to
    /// [`MBR_ASSET_DOWNLOAD_WAIT`], like a `/.mbr/*` override
    /// ([`Self::serve_mbr_file`]); still missing, it is a `503` with
    /// `Retry-After` (logged at DEBUG), never the `404` it used to be. On iOS
    /// this is the common case after an edit on another device: iCloud marks
    /// the phone's copy dataless until the new version is fetched, and the
    /// app's fail-fast I/O policy turns the read into `EDEADLK`. Once the
    /// bytes arrive the caller sees the *new* version, so a line-level write
    /// then answers `409` and the page offers to reload.
    ///
    /// Free on the desktop: a `LocalVault` answers `availability` without a
    /// system call and never fails a read `NotDownloaded`.
    async fn read_editable_bytes(
        config: &ServerState,
        path: &Path,
        action: &str,
    ) -> Result<Vec<u8>, EditReadError> {
        let vault = Arc::clone(config.repo.vault());
        let source = vault.vault_path(path).map_err(|e| {
            tracing::error!("Failed to read markdown for {action}: {e}");
            EditReadError::NotFound
        })?;
        let deadline = Instant::now() + MBR_ASSET_DOWNLOAD_WAIT;
        let mut requested = false;
        loop {
            if vault.availability(&source) != Availability::NotDownloaded {
                let (reader, target) = (Arc::clone(&vault), source.clone());
                match tokio::task::spawn_blocking(move || reader.read(&target)).await {
                    Ok(Ok(bytes)) => return Ok(bytes),
                    Ok(Err(VaultError::NotDownloaded { .. })) => {}
                    Ok(Err(e)) => {
                        tracing::error!("Failed to read markdown for {action}: {e}");
                        return Err(EditReadError::NotFound);
                    }
                    Err(e) => {
                        tracing::error!("Failed to read markdown for {action}: {e}");
                        return Err(EditReadError::Failed);
                    }
                }
            }
            if !requested {
                requested = true;
                vault.request_download(std::slice::from_ref(&source));
                continue; // a provider with the bytes at hand has them now
            }
            if Instant::now() >= deadline {
                tracing::debug!(
                    "{source} not downloaded after {}ms for {action}; asking for a retry",
                    MBR_ASSET_DOWNLOAD_WAIT.as_millis()
                );
                return Err(EditReadError::NotDownloaded);
            }
            tokio::time::sleep(MBR_ASSET_DOWNLOAD_POLL).await;
        }
    }

    /// Broadcasts a `FileChangeEvent` for live-reload + watcher reconciliation.
    fn broadcast_change(
        config: &ServerState,
        abs_path: &Path,
        event: mbr_core::change_event::ChangeEventType,
    ) {
        if let Some(tx) = &config.file_change_tx {
            let relative = pathdiff::diff_paths(abs_path, &config.base_dir)
                .unwrap_or_else(|| abs_path.to_path_buf());
            let _ = tx.send(mbr_core::change_event::FileChangeEvent {
                path: abs_path.to_string_lossy().to_string(),
                relative_path: relative.to_string_lossy().to_string(),
                event,
            });
        }
    }

    /// POST /.mbr/create/{*path} — creates a new markdown file with the given
    /// contents. `{*path}` is a repo-relative filesystem path with extension.
    pub async fn create_markdown_handler(
        extract::Path(path): extract::Path<String>,
        State(config): State<ServerState>,
        ConnectInfo(peer): ConnectInfo<SocketAddr>,
        headers: HeaderMap,
        Json(req): Json<CreateRequest>,
    ) -> Response {
        if let Err(err) = Self::check_edit_access(&config, &headers, peer.ip()) {
            return err.into_response();
        }
        let result =
            tokio::task::spawn_blocking(move || Self::do_create(&config, &path, req)).await;
        match result {
            Ok(Ok(resp)) => (StatusCode::OK, Json(resp)).into_response(),
            Ok(Err(e)) => e.into_response(),
            Err(e) => {
                tracing::error!("create task panicked: {e}");
                (StatusCode::INTERNAL_SERVER_ERROR, "Create failed").into_response()
            }
        }
    }

    /// Blocking body of [`Self::create_markdown_handler`].
    fn do_create(
        config: &ServerState,
        rel: &str,
        req: CreateRequest,
    ) -> Result<CreateResponse, FileOpError> {
        let dst = Self::resolve_new_target(config, rel)?;
        config.refuse_read_only(&dst)?;
        if !Self::path_has_markdown_extension(&dst, &config.markdown_extensions) {
            return Err(FileOpError::NotMarkdown);
        }
        if config.key_exists(&dst) {
            return Err(FileOpError::AlreadyExists);
        }
        let parent = dst.parent().unwrap_or_else(|| Path::new("."));
        if !config.key_exists(parent) {
            if req.create_dirs {
                config.vault().create_dir_all(&config.vault_path(parent)?)?;
            } else {
                return Err(FileOpError::ParentMissing);
            }
        }
        Self::atomic_write_file(config, &dst, req.content.as_bytes())?;

        let url_path =
            mbr_core::repo::build_markdown_url_path(&dst, &config.base_dir, &config.index_file);
        let rel_path = Self::rel_path_string(&dst, &config.base_dir);

        // Surgical state update (Created): the new file adds its own tags inline
        // in invalidate_file, so no tag-index rebuild is needed.
        config
            .repo
            .invalidate_file(&dst, &mbr_core::change_event::ChangeEventType::Created);
        config.repo.build_relationship_index();
        config.repo.build_wikilink_index();
        ListingCaches::from(config)
            .invalidate(may_change_periodic_index(&dst, &config.markdown_extensions));
        config.inbound_link_cache.invalidate_all();

        Self::broadcast_change(
            config,
            &dst,
            mbr_core::change_event::ChangeEventType::Created,
        );

        Ok(CreateResponse {
            url_path,
            path: rel_path,
        })
    }

    /// POST /.mbr/mkdir/{*path} — creates a directory (idempotent). `{*path}` is
    /// a repo-relative filesystem path. No request body.
    pub async fn mkdir_handler(
        extract::Path(path): extract::Path<String>,
        State(config): State<ServerState>,
        ConnectInfo(peer): ConnectInfo<SocketAddr>,
        headers: HeaderMap,
    ) -> Response {
        if let Err(err) = Self::check_edit_access(&config, &headers, peer.ip()) {
            return err.into_response();
        }
        let result = tokio::task::spawn_blocking(move || Self::do_mkdir(&config, &path)).await;
        match result {
            Ok(Ok(resp)) => (StatusCode::OK, Json(resp)).into_response(),
            Ok(Err(e)) => e.into_response(),
            Err(e) => {
                tracing::error!("mkdir task panicked: {e}");
                (StatusCode::INTERNAL_SERVER_ERROR, "Mkdir failed").into_response()
            }
        }
    }

    /// Blocking body of [`Self::mkdir_handler`].
    fn do_mkdir(config: &ServerState, rel: &str) -> Result<MkdirResponse, FileOpError> {
        let target = Self::resolve_new_target(config, rel)?;
        config.refuse_read_only(&target)?;
        let rel_path = Self::rel_path_string(&target, &config.base_dir);
        if config.key_is_dir(&target) {
            // Idempotent: pre-creating an existing folder is retry-safe.
            return Ok(MkdirResponse { path: rel_path });
        }
        if config.key_exists(&target) {
            // A file occupies the path.
            return Err(FileOpError::AlreadyExists);
        }
        config
            .vault()
            .create_dir_all(&config.vault_path(&target)?)?;
        Self::broadcast_change(
            config,
            &target,
            mbr_core::change_event::ChangeEventType::Created,
        );
        Ok(MkdirResponse { path: rel_path })
    }

    /// POST /.mbr/upload?dir=<>&name=<> — writes a raw binary asset (the
    /// editor's image uploader) into the repo next to the note being edited and
    /// returns a URL the editor and rendered site both resolve. The body is the
    /// raw file bytes; the body-size cap comes from `upload_max_bytes`
    /// (oversized bodies are rejected with `413` by `DefaultBodyLimit`).
    pub async fn upload_handler(
        State(config): State<ServerState>,
        ConnectInfo(peer): ConnectInfo<SocketAddr>,
        headers: HeaderMap,
        extract::Query(params): extract::Query<UploadParams>,
        body: axum::body::Bytes,
    ) -> Response {
        if let Err(err) = Self::check_edit_access(&config, &headers, peer.ip()) {
            return err.into_response();
        }
        let result = tokio::task::spawn_blocking(move || {
            Self::do_upload(&config, &params.dir, &params.name, &body)
        })
        .await;
        match result {
            Ok(Ok(resp)) => (StatusCode::OK, Json(resp)).into_response(),
            Ok(Err(e)) => e.into_response(),
            Err(e) => {
                tracing::error!("upload task panicked: {e}");
                (StatusCode::INTERNAL_SERVER_ERROR, "Upload failed").into_response()
            }
        }
    }

    /// Blocking body of [`Self::upload_handler`].
    fn do_upload(
        config: &ServerState,
        dir: &str,
        name: &str,
        bytes: &[u8],
    ) -> Result<UploadResponse, FileOpError> {
        let safe_name = sanitize_upload_name(name, &config.markdown_extensions)
            .ok_or(FileOpError::InvalidUploadName)?;

        // Compose `<dir>/<name>` and resolve it traversal-safely. `dir` may be
        // empty (root-level note); leading/trailing slashes are tolerated.
        let dir_clean = dir.trim_matches('/');
        let rel = if dir_clean.is_empty() {
            safe_name.clone()
        } else {
            format!("{dir_clean}/{safe_name}")
        };
        let target = Self::resolve_new_target(config, &rel)?;
        config.refuse_read_only(&target)?;

        // `.mbr` is an ordinary path component to the resolver, so without this
        // the uploader could drop a file into the template folder — where the
        // watcher hot-reloads `*.html` as Tera templates and `components/*.js`
        // shadows the compiled-in bundle in every page.
        if is_template_folder_path(
            &target,
            config.base_dir.as_path(),
            config.canonical_base_dir.as_deref(),
            config.template_folder.as_deref(),
        ) {
            return Err(FileOpError::ForbiddenUploadDir);
        }

        // The destination is normally the note's own (existing) folder; create
        // it defensively if missing. `safe_name` is a pure basename, so the
        // parent is the resolved, containment-checked directory.
        let dest_dir = target
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("."));
        if !config.key_exists(&dest_dir) {
            config
                .vault()
                .create_dir_all(&config.vault_path(&dest_dir)?)?;
        }

        // Collision policy: keep the name, suffix `-1`, `-2`, … on collision.
        let name_path = Path::new(&safe_name);
        let stem = name_path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or(&safe_name);
        let ext = name_path.extension().and_then(|e| e.to_str()).unwrap_or("");
        let final_path = dedupe_name(&dest_dir, stem, ext, |p| config.key_exists(p));

        Self::atomic_write_file(config, &final_path, bytes)?;

        // Root-absolute URL that matches how mbr serves the file. Reuse
        // `build_static_url_path` (same util used for every static asset URL),
        // then percent-encode so special characters load in the browser.
        let root_abs = mbr_core::repo::build_static_url_path(
            &final_path,
            &config.base_dir,
            &config.static_folder,
        );
        let url = utf8_percent_encode(&root_abs, UPLOAD_URL_ENCODE_SET).to_string();
        let rel_path = Self::rel_path_string(&final_path, &config.base_dir);
        let final_name = final_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(&safe_name)
            .to_string();

        // A static asset needs no markdown/index rebuild; the watcher will pick
        // it up into media.json. Broadcast so live-reload clients learn of it.
        Self::broadcast_change(
            config,
            &final_path,
            mbr_core::change_event::ChangeEventType::Created,
        );

        Ok(UploadResponse {
            url,
            path: rel_path,
            name: final_name,
        })
    }

    /// POST /.mbr/move/{*path} — moves/renames a markdown file, rewriting
    /// inbound links repo-wide and (on stem change) bare `[[Name]]` links.
    /// `{*path}` is the source repo-relative filesystem path with extension.
    pub async fn move_markdown_handler(
        extract::Path(path): extract::Path<String>,
        State(config): State<ServerState>,
        ConnectInfo(peer): ConnectInfo<SocketAddr>,
        headers: HeaderMap,
        Json(req): Json<MoveRequest>,
    ) -> Response {
        if let Err(err) = Self::check_edit_access(&config, &headers, peer.ip()) {
            return err.into_response();
        }

        // One inbound-grep permit guards the whole repo-wide rewrite pass, held
        // across the blocking work (mirrors links.json grep throttling).
        let _permit = match config.inbound_grep_semaphore.clone().acquire_owned().await {
            Ok(p) => p,
            Err(_) => {
                return (StatusCode::INTERNAL_SERVER_ERROR, "Server shutting down").into_response();
            }
        };

        let result = tokio::task::spawn_blocking(move || Self::do_move(&config, &path, req)).await;
        match result {
            Ok(Ok(resp)) => (StatusCode::OK, Json(resp)).into_response(),
            Ok(Err(e)) => e.into_response(),
            Err(e) => {
                tracing::error!("move task panicked: {e}");
                (StatusCode::INTERNAL_SERVER_ERROR, "Move failed").into_response()
            }
        }
    }

    /// Blocking body of [`Self::move_markdown_handler`].
    fn do_move(
        config: &ServerState,
        from: &str,
        req: MoveRequest,
    ) -> Result<MoveResponse, FileOpError> {
        // Resolve source (existing markdown) and destination (new path).
        let src = Self::resolve_editable_markdown(config, from).map_err(|(status, _)| {
            if status == StatusCode::NOT_FOUND {
                FileOpError::SourceNotFound
            } else {
                FileOpError::Traversal
            }
        })?;
        // A note in a mount can be neither moved out (its source would have to
        // be deleted) nor moved in.
        config.refuse_read_only(&src)?;
        let dst = Self::resolve_new_target(config, &req.to)?;
        config.refuse_read_only(&dst)?;
        if !Self::path_has_markdown_extension(&dst, &config.markdown_extensions) {
            return Err(FileOpError::NotMarkdown);
        }

        // Collision: destination exists and is not the same file. A case-only
        // rename on a case-insensitive filesystem canonicalizes back to source.
        let vault = config.vault();
        let src_path = config.vault_path(&src)?;
        let dst_path = config.vault_path(&dst)?;
        let dst_exists = config.key_exists(&dst);
        let case_only =
            dst_exists && vault.canonicalize(&dst_path).ok().as_ref() == Some(&src_path);
        if dst_exists && !case_only {
            return Err(FileOpError::AlreadyExists);
        }

        // Create the destination parent if requested.
        let parent = dst.parent().unwrap_or_else(|| Path::new("."));
        let mut created_dirs = false;
        if !config.key_exists(parent) {
            if req.create_dirs {
                vault.create_dir_all(&config.vault_path(parent)?)?;
                created_dirs = true;
            } else {
                return Err(FileOpError::ParentMissing);
            }
        }

        // Compute index-stripped page URLs before touching disk.
        let old_url =
            mbr_core::repo::build_markdown_url_path(&src, &config.base_dir, &config.index_file);
        let new_url =
            mbr_core::repo::build_markdown_url_path(&dst, &config.base_dir, &config.index_file);
        let old_is_index = Self::path_is_index(&src, &config.index_file);
        let new_is_index = Self::path_is_index(&dst, &config.index_file);

        // From the first read of the source until it is gone, no other write
        // may touch either file: a toggle landing on the source in between
        // would be lost with it, or would recreate it after the delete. `src`
        // is canonical and `dst` is resolved under the canonical root, so these
        // are the keys the other writers use. Both are taken in path order
        // (`lock_all_blocking`) and released before the repo-wide rewrites
        // below, which lock each file they change one at a time — never two
        // locks held while waiting for a third.
        let move_guards = config
            .file_write_locks
            .lock_all_blocking(&[src.as_path(), dst.as_path()]);

        // A4-C delta names (bare `[[Name]]` rewrite on stem change) need the
        // source frontmatter (title/aliases) so still-resolvable names are kept.
        let src_meta = mbr_core::markdown::extract_metadata_from_vault(vault, &src_path).ok();
        let old_stem = src
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or_default()
            .to_string();
        let new_stem = dst
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or_default()
            .to_string();
        let delta = Self::wikilink_delta_names(
            src_meta.as_ref().map(|m| &m.metadata),
            &old_stem,
            &new_stem,
        );

        // Read source, re-express its own relative links against the new folder
        // (A4-B), then write the rewritten content to the destination.
        let src_content = vault.read_to_string(&src_path)?;
        let moved_content = crate::link_rewrite::rewrite_moved_file_outbound_links(
            &old_url,
            old_is_index,
            &new_url,
            new_is_index,
            &config.markdown_extensions,
            &src_content,
        );

        // Content changed (A4-B), so this is a temp-write + delete-source, not a
        // plain rename. For a case-only rename the old-cased name must be removed
        // before the rename lands so the new case is preserved.
        match (vault.local_path(&src_path), vault.local_path(&dst_path)) {
            (Some(local_src), Some(local_dst)) => {
                Self::replace_moved_file_locally(
                    &local_src,
                    &local_dst,
                    &moved_content,
                    case_only,
                )?;
            }
            // Without real paths there are no POSIX permissions to carry over:
            // the vault's own atomic write, then the source goes.
            _ => {
                if case_only {
                    vault.remove_file(&src_path)?;
                    vault.write_atomic(&dst_path, moved_content.as_bytes())?;
                } else {
                    vault.write_atomic(&dst_path, moved_content.as_bytes())?;
                    vault.remove_file(&src_path)?;
                }
            }
        }
        drop(move_guards);

        // Skip set for the repo-wide walkers: the destination file (already
        // written); the source no longer exists so it won't be walked.
        let mut skip: HashSet<PathBuf> = HashSet::new();
        skip.insert(dst.clone());
        if let Ok(c) = vault.canonicalize(&dst_path) {
            skip.insert(vault.key(&c));
        }

        // A4-A: rewrite inbound links across the whole repo.
        let rewritten_paths = crate::link_rewrite::rewrite_inbound_links_for_move(
            &old_url,
            &new_url,
            vault,
            &config.markdown_extensions,
            &config.ignore_dirs,
            &config.ignore_globs,
            &skip,
            Some(&config.file_write_locks),
        )
        .map_err(FileOpError::Io)?;

        // A4-C: rewrite bare `[[Name]]` links, guarded by the pre-move index.
        let wiki_paths = crate::link_rewrite::rewrite_bare_wikilinks_for_rename(
            &delta,
            &old_url,
            vault,
            &config.markdown_extensions,
            &config.ignore_dirs,
            &config.ignore_globs,
            &config.index_file,
            &config.repo.wikilink_index,
            &skip,
            Some(&config.file_write_locks),
        )
        .map_err(FileOpError::Io)?;

        // A5: surgical repo/cache updates + broadcasts.
        config
            .repo
            .invalidate_file(&src, &mbr_core::change_event::ChangeEventType::Deleted);
        config
            .repo
            .invalidate_file(&dst, &mbr_core::change_event::ChangeEventType::Created);
        let mut changed_union: Vec<PathBuf> = Vec::new();
        for p in rewritten_paths.iter().chain(wiki_paths.iter()) {
            if !changed_union.iter().any(|q| q == p) {
                changed_union.push(p.clone());
            }
        }
        for p in &changed_union {
            config
                .repo
                .invalidate_file(p, &mbr_core::change_event::ChangeEventType::Modified);
        }
        config.repo.build_relationship_index();
        config.repo.build_wikilink_index();
        config.repo.rebuild_tag_index();
        let periodic = [&src, &dst]
            .into_iter()
            .chain(&changed_union)
            .any(|path| may_change_periodic_index(path, &config.markdown_extensions));
        ListingCaches::from(config).invalidate(periodic);
        config.inbound_link_cache.invalidate_all();
        config.link_cache.invalidate_all();

        Self::broadcast_change(
            config,
            &src,
            mbr_core::change_event::ChangeEventType::Deleted,
        );
        Self::broadcast_change(
            config,
            &dst,
            mbr_core::change_event::ChangeEventType::Created,
        );
        for p in &changed_union {
            Self::broadcast_change(config, p, mbr_core::change_event::ChangeEventType::Modified);
        }

        let to_urls = |paths: &[PathBuf]| -> Vec<String> {
            paths
                .iter()
                .map(|p| {
                    mbr_core::repo::build_markdown_url_path(p, &config.base_dir, &config.index_file)
                })
                .collect()
        };

        Ok(MoveResponse {
            from_url: old_url,
            url_path: new_url,
            path: Self::rel_path_string(&dst, &config.base_dir),
            rewritten: to_urls(&rewritten_paths),
            wikilinks_rewritten: to_urls(&wiki_paths),
            created_dirs,
        })
    }

    /// The move's write on a local filesystem: the rewritten content goes to a
    /// temp file beside the destination carrying the **source's** permissions
    /// (as a rename would keep them), then lands with a rename, and the source
    /// is removed — old-cased name first for a case-only rename, so the new
    /// case is preserved. Not `Vault::write_atomic`, which would take the
    /// permissions of a destination that does not exist yet.
    fn replace_moved_file_locally(
        src: &Path,
        dst: &Path,
        moved_content: &str,
        case_only: bool,
    ) -> Result<(), FileOpError> {
        let parent_dir = dst.parent().unwrap_or_else(|| Path::new("."));
        let dst_name = dst
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("file.md");
        let (tmp, mut tmp_file) =
            create_unique_temp_file(parent_dir, dst_name).map_err(FileOpError::Io)?;
        // The moved note keeps the source's permissions, as a rename would.
        let written = std::io::Write::write_all(&mut tmp_file, moved_content.as_bytes())
            .and_then(|()| std::fs::metadata(src))
            .and_then(|meta| tmp_file.set_permissions(meta.permissions()));
        drop(tmp_file);
        if let Err(e) = written {
            let _ = std::fs::remove_file(&tmp);
            return Err(FileOpError::Io(e));
        }
        let rename_result = if case_only {
            std::fs::remove_file(src).and_then(|()| std::fs::rename(&tmp, dst))
        } else {
            std::fs::rename(&tmp, dst).and_then(|()| std::fs::remove_file(src))
        };
        if let Err(e) = rename_result {
            let _ = std::fs::remove_file(&tmp);
            return Err(FileOpError::Io(e));
        }
        Ok(())
    }

    /// Computes the old resolvable names that no longer resolve to the file
    /// after a move (for A4-C bare-`[[Name]]` rewriting), each paired with the
    /// new filename stem. Title and aliases are unchanged by a move, so in
    /// practice only a changed filename stem contributes.
    fn wikilink_delta_names(
        frontmatter: Option<&mbr_core::markdown::SimpleMetadata>,
        old_stem: &str,
        new_stem: &str,
    ) -> Vec<(String, String)> {
        let title_for = |stem: &str| -> String {
            frontmatter
                .and_then(|fm| fm.get("title"))
                .and_then(|v| v.as_str())
                .map(|s| s.to_string())
                .unwrap_or_else(|| stem.to_string())
        };
        let aliases: Vec<String> = frontmatter
            .map(mbr_core::contact::alias_names_in)
            .unwrap_or_default();

        let old_title = title_for(old_stem);
        let new_title = title_for(new_stem);

        // Names that still resolve to the file after the move must NOT be
        // rewritten: the new stem, the (unchanged) title, and any aliases.
        let mut new_names: HashSet<String> = HashSet::new();
        new_names.insert(mbr_core::relationships::normalize_name(new_stem));
        new_names.insert(mbr_core::relationships::normalize_name(&new_title));
        for a in &aliases {
            new_names.insert(mbr_core::relationships::normalize_name(a));
        }

        let mut out = Vec::new();
        let mut seen = HashSet::new();
        for cand in std::iter::once(old_stem.to_string())
            .chain(std::iter::once(old_title))
            .chain(aliases.iter().cloned())
        {
            let norm = mbr_core::relationships::normalize_name(&cand);
            if new_names.contains(&norm) || !seen.insert(norm) {
                continue;
            }
            out.push((cand, new_stem.to_string()));
        }
        out
    }

    /// Media viewer endpoint for video, PDF, audio, and image content.
    ///
    /// GET /.mbr/videos/?path=<encoded_path>
    /// GET /.mbr/pdfs/?path=<encoded_path>
    /// GET /.mbr/audio/?path=<encoded_path>
    /// GET /.mbr/images/?path=<encoded_path>
    ///
    /// Renders the media_viewer.html template with the appropriate media type
    /// and validated media path. The path query parameter must be URL-encoded
    /// and point to a valid file within the repository.
    pub async fn serve_media_viewer(
        State(config): State<ServerState>,
        OriginalUri(uri): OriginalUri,
        extract::Query(query): extract::Query<MediaViewerQuery>,
    ) -> impl IntoResponse {
        use serde_json::json;

        // Determine media type from route path (the URI path without query string)
        let route_path = uri.path();
        let media_type = match MediaViewerType::from_route(route_path) {
            Some(mt) => mt,
            None => {
                tracing::error!("Invalid media viewer route: {}", route_path);
                return Self::render_error_page(
                    &config,
                    StatusCode::NOT_FOUND,
                    "Not Found",
                    Some("Invalid media viewer route"),
                    route_path,
                );
            }
        };

        // Check for missing path parameter
        let media_path = match &query.path {
            Some(p) if !p.is_empty() => p,
            _ => {
                tracing::warn!("Media viewer called without path parameter");
                return Self::render_error_page(
                    &config,
                    StatusCode::BAD_REQUEST,
                    "Bad Request",
                    Some("Missing required 'path' query parameter"),
                    route_path,
                );
            }
        };

        // Validate the media path
        let validated_path = match validate_media_path_with_mounts(
            media_path,
            &config.base_dir,
            &config.static_folder,
            &config.mount_targets(),
        ) {
            Ok(p) => p,
            Err(MbrError::DirectoryTraversal) => {
                tracing::warn!("Directory traversal attempt: {}", media_path);
                return Self::render_error_page(
                    &config,
                    StatusCode::FORBIDDEN,
                    "Forbidden",
                    Some("Access denied: Invalid path"),
                    route_path,
                );
            }
            Err(MbrError::InvalidMediaPath(msg)) => {
                tracing::warn!("Invalid media path: {} - {}", media_path, msg);
                return Self::render_error_page(
                    &config,
                    StatusCode::NOT_FOUND,
                    "Not Found",
                    Some(&format!("Media file not found: {}", msg)),
                    route_path,
                );
            }
            Err(e) => {
                tracing::error!("Unexpected error validating media path: {}", e);
                return Self::render_error_page(
                    &config,
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Internal Server Error",
                    Some("Failed to validate media path"),
                    route_path,
                );
            }
        };

        // Extract title from filename
        let title = validated_path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("Media Viewer")
            .to_string();

        // Generate breadcrumbs from the URL path (media_path), not the filesystem path
        // The media_path is already the URL path (e.g., "/videos/Jay Sankey/video.mp4")
        let url_path = std::path::Path::new(media_path);
        let breadcrumbs =
            generate_breadcrumbs(url_path.parent().unwrap_or(std::path::Path::new("")));
        let breadcrumbs_json = page_context::breadcrumbs_to_json(&breadcrumbs, &UrlMode::Absolute);

        // Get parent path for back navigation (from URL path)
        let parent_path = url_path.parent().and_then(|p| p.to_str()).map(|p| {
            if p.is_empty() || p == "/" {
                "/".to_string()
            } else {
                // Ensure trailing slash and clean up leading slash for format
                let clean = p.trim_start_matches('/');
                format!("/{}/", clean)
            }
        });

        // Build template context
        let mut context = std::collections::HashMap::new();
        context.insert("media_type".to_string(), json!(media_type.as_str()));
        context.insert("title".to_string(), json!(title));
        context.insert("media_path".to_string(), json!(media_path));
        context.insert("breadcrumbs".to_string(), json!(breadcrumbs_json));
        if let Some(parent) = parent_path {
            context.insert("parent_path".to_string(), json!(parent));
        }
        page_context::insert_page_chrome(
            &mut context,
            &PageChrome {
                mode: ModeFlags::Server {
                    gui_mode: Some(config.gui_mode),
                    mbr_base: true,
                },
                sidebar_style: &config.sidebar_style,
                sidebar_max_items: config.sidebar_max_items,
                graph_depth: config.graph_depth,
                tasks_enabled: config.tasks_enabled,
                review_enabled: config.review_enabled,
                tasks_default_include: config.tasks_default_include,
                title_affixes: Some((&config.title_prefix, &config.title_suffix)),
                root_dir: Some(&config.base_dir),
                calendar: &config.calendar,
            },
        );

        // Render the media viewer template
        match config.templates.render_media_viewer(context) {
            Ok(html) => {
                let etag = generate_etag(html.as_bytes());
                build_response_or_500(
                    Response::builder()
                        .status(StatusCode::OK)
                        .header(header::CONTENT_TYPE, "text/html; charset=utf-8")
                        .header(header::CACHE_CONTROL, CACHE_CONTROL_NO_STORE)
                        .header(header::ETAG, etag)
                        .body(Body::from(html)),
                )
            }
            Err(e) => {
                tracing::error!("Failed to render media viewer template: {}", e);
                Self::render_error_page(
                    &config,
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Internal Server Error",
                    Some("Failed to render media viewer"),
                    route_path,
                )
            }
        }
    }

    /// GET /.mbr/outside/?path=<encoded path>
    ///
    /// Where a link out of the repository leads (`mbr_core::outside_link`).
    /// Only page chrome is rendered here: `<mbr-outside-link>` reads `path`
    /// from the URL and shows it as text, exactly as in a static build. The
    /// server never looks at the path — no `stat`, nothing about the target
    /// reaches the page.
    pub async fn serve_outside_link(State(config): State<ServerState>) -> impl IntoResponse {
        let mut context = std::collections::HashMap::new();
        page_context::insert_page_chrome(
            &mut context,
            &PageChrome {
                mode: ModeFlags::Server {
                    gui_mode: Some(config.gui_mode),
                    mbr_base: true,
                },
                sidebar_style: &config.sidebar_style,
                sidebar_max_items: config.sidebar_max_items,
                graph_depth: config.graph_depth,
                tasks_enabled: config.tasks_enabled,
                review_enabled: config.review_enabled,
                tasks_default_include: config.tasks_default_include,
                title_affixes: Some((&config.title_prefix, &config.title_suffix)),
                root_dir: Some(&config.base_dir),
                calendar: &config.calendar,
            },
        );
        match config.templates.render_outside_link(context) {
            Ok(html) => build_response_or_500(
                Response::builder()
                    .status(StatusCode::OK)
                    .header(header::CONTENT_TYPE, "text/html; charset=utf-8")
                    .header(header::CACHE_CONTROL, CACHE_CONTROL_NO_STORE)
                    .body(Body::from(html)),
            ),
            Err(e) => {
                tracing::error!("Failed to render the outside-link page: {e}");
                Self::render_error_page(
                    &config,
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Internal Server Error",
                    Some("Failed to render the outside-link page"),
                    mbr_core::outside_link::OUTSIDE_VIEWER_ROUTE,
                )
            }
        }
    }

    /// Serves assets from /.mbr/* path.
    ///
    /// Priority:
    /// 1. If template_folder is set, serve from there (js/ for components, rest from root)
    /// 2. Otherwise, check .mbr/ directory in base_dir
    /// 3. Fall back to compiled-in DEFAULT_FILES
    ///
    /// # Security
    ///
    /// Path traversal attacks are blocked by `safe_join_asset` which validates
    /// that resolved paths remain within the intended directory, and
    /// [`is_servable_mbr_asset`] restricts what may be read out of that
    /// directory at all — the template folder also holds `config.toml`, which
    /// carries the Argon2 `edit_token_hash` and must never be served.
    pub async fn serve_mbr_assets(
        extract::Path(path): extract::Path<String>,
        State(config): State<ServerState>,
    ) -> Result<impl IntoResponse, StatusCode> {
        tracing::debug!("serve_mbr_assets: {}", path);

        // Normalize path: add leading slash if missing
        let asset_path = if path.starts_with('/') {
            path.clone()
        } else {
            format!("/{}", path)
        };

        // Asset allowlist: `.mbr/` is a config directory as much as an asset
        // directory, so only recognized asset types are ever served from it.
        if !is_servable_mbr_asset(&asset_path) {
            tracing::debug!("serve_mbr_assets: not a servable asset: {}", asset_path);
            return Err(StatusCode::NOT_FOUND);
        }

        // Try template_folder first if set (with path traversal protection)
        if let Some(ref template_folder) = config.template_folder {
            // Map components/* -> components-js/* in template folder
            let relative_path = if asset_path.starts_with("/components/") {
                let component_name = asset_path
                    .strip_prefix("/components/")
                    .unwrap_or(&asset_path);
                format!("components-js/{}", component_name)
            } else {
                asset_path.trim_start_matches('/').to_string()
            };

            tracing::trace!("Checking template folder for: {}", relative_path);

            if let Some(file_path) = safe_join_asset(template_folder, &relative_path) {
                return Self::serve_mbr_file(&config, &file_path)
                    .await
                    .map(|response| crate::csp::mark(response, ContentClass::UserFiles));
            }
        }

        // Try .mbr/ directory in base_dir (with path traversal protection)
        let mbr_dir = config.base_dir.join(MBR_TEMPLATE_DIR);
        tracing::trace!("Checking .mbr dir for: {}", asset_path);

        if let Some(file_path) = safe_join_asset(&mbr_dir, &asset_path) {
            return Self::serve_mbr_file(&config, &file_path)
                .await
                .map(|response| crate::csp::mark(response, ContentClass::UserFiles));
        }

        // Handle /pico.min.css dynamically based on theme config
        if asset_path == "/pico.min.css" {
            return Self::serve_themed_pico(&config.theme);
        }

        // Fall back to compiled-in defaults
        Self::serve_default_file(&asset_path)
    }

    /// Serves one `/.mbr/*` override at `path` (canonical, already vetted by
    /// `safe_join_asset`), waiting briefly for it when a cloud provider has
    /// not downloaded it yet.
    ///
    /// `.mbr/` is a hidden folder, so the scan never reads anything in it and
    /// nothing else asks the provider for its files: on iOS a dataless
    /// `user.css` would otherwise fail every request (`EDEADLK` under the
    /// app's fail-fast I/O policy). When the repository's vault reports the
    /// file not downloaded — or the read fails that way — the download is
    /// requested and the file polled for up to [`MBR_ASSET_DOWNLOAD_WAIT`];
    /// still missing, it is a `503` with `Retry-After`, logged at DEBUG like
    /// every other not-downloaded answer.
    ///
    /// Free on the desktop: a `LocalVault` answers `availability` without a
    /// system call, and a file outside the vault (an external
    /// `template_folder`) is only read, as before.
    async fn serve_mbr_file(
        config: &ServerState,
        path: &Path,
    ) -> Result<Response<Body>, StatusCode> {
        let vault = config.repo.vault();
        let in_vault = vault.vault_path(path).ok();
        let deadline = Instant::now() + MBR_ASSET_DOWNLOAD_WAIT;
        let mut requested = false;
        loop {
            let pending = in_vault
                .as_ref()
                .is_some_and(|p| vault.availability(p) == Availability::NotDownloaded);
            if !pending {
                match tokio::fs::read(path).await {
                    Ok(bytes) => return Self::file_response(path, bytes).await,
                    Err(e) => {
                        let error = VaultError::from_io(path.display(), e);
                        if !matches!(error, VaultError::NotDownloaded { .. }) {
                            tracing::error!("Failed to read file {}: {error}", path.display());
                            return Err(StatusCode::INTERNAL_SERVER_ERROR);
                        }
                    }
                }
            }
            if !requested {
                requested = true;
                if let Some(vault_path) = &in_vault {
                    vault.request_download(std::slice::from_ref(vault_path));
                    continue; // a provider with the bytes at hand has them now
                }
            }
            if Instant::now() >= deadline {
                tracing::debug!(
                    "{} not downloaded after {}ms; asking for a retry",
                    path.display(),
                    MBR_ASSET_DOWNLOAD_WAIT.as_millis()
                );
                return Ok(not_downloaded_response(None));
            }
            tokio::time::sleep(MBR_ASSET_DOWNLOAD_POLL).await;
        }
    }

    /// `bytes` read from `path`, with its MIME type and cache headers.
    async fn file_response(path: &Path, bytes: Vec<u8>) -> Result<Response<Body>, StatusCode> {
        let mime = Self::guess_mime_type(path);

        // Generate ETag from content
        let etag = generate_etag(&bytes);

        // Get Last-Modified from file metadata
        let last_modified = tokio::fs::metadata(path)
            .await
            .ok()
            .and_then(|m| m.modified().ok())
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .and_then(|d| generate_last_modified(d.as_secs()));

        let mut builder = Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, mime)
            .header(header::CACHE_CONTROL, CACHE_CONTROL_NO_CACHE)
            .header(header::ETAG, etag);

        if let Some(lm) = last_modified {
            builder = builder.header(header::LAST_MODIFIED, lm);
        }

        builder
            .body(axum::body::Body::from(bytes))
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
    }

    /// Serve themed Pico CSS based on the configured theme.
    ///
    /// Returns the appropriate Pico CSS variant based on theme config:
    /// - "" or "default" -> pico.min.css
    /// - "{color}" (e.g., "amber") -> pico.{color}.min.css
    /// - "fluid" -> pico.fluid.classless.min.css
    /// - "fluid.{color}" (e.g., "fluid.amber") -> pico.fluid.classless.{color}.min.css
    fn serve_themed_pico(theme: &str) -> Result<Response<Body>, StatusCode> {
        match embedded_pico::get_pico_css(theme) {
            Some(bytes) => {
                let etag = generate_etag(bytes);
                Response::builder()
                    .status(StatusCode::OK)
                    .header(header::CONTENT_TYPE, "text/css")
                    .header(header::CACHE_CONTROL, CACHE_CONTROL_NO_CACHE)
                    .header(header::ETAG, etag)
                    .body(Body::from(bytes.to_vec()))
                    .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
            }
            None => {
                eprintln!(
                    "Warning: Invalid theme '{}'. Valid themes: {}",
                    theme,
                    embedded_pico::valid_themes_display()
                );
                Err(StatusCode::NOT_FOUND)
            }
        }
    }

    /// Guess MIME type from file extension
    fn guess_mime_type(path: &std::path::Path) -> &'static str {
        match path.extension().and_then(|e| e.to_str()) {
            Some("html") => "text/html",
            Some("css") => "text/css",
            Some("js") => "application/javascript",
            Some("json") => "application/json",
            Some("map") => "application/json",
            Some("svg") => "image/svg+xml",
            Some("png") => "image/png",
            Some("jpg") | Some("jpeg") => "image/jpeg",
            Some("gif") => "image/gif",
            Some("woff") => "font/woff",
            Some("woff2") => "font/woff2",
            Some("ttf") => "font/ttf",
            Some("eot") => "application/vnd.ms-fontobject",
            _ => "application/octet-stream",
        }
    }

    /// Render an error page using the error.html template.
    /// Falls back to a plain text response if template rendering fails.
    ///
    /// Takes the whole [`ServerState`] rather than its chrome fields one by
    /// one: an error page carries the same per-site chrome as any other page
    /// (sidebar, tasks, `__MBR_CONFIG__.calendar`, …), and a discrete
    /// parameter list is where one of them silently fell back to a default.
    fn render_error_page(
        config: &ServerState,
        status_code: StatusCode,
        error_title: &str,
        error_message: Option<&str>,
        requested_url: &str,
    ) -> Response<Body> {
        Self::render_error_page_with(
            config,
            status_code,
            error_title,
            error_message,
            requested_url,
            Vec::new(),
        )
    }

    /// [`Self::render_error_page`] with extra template context: `extra`'s
    /// keys are added after the standard ones (the Downloading page's
    /// `downloading`, `note_name`, `download_provider`).
    fn render_error_page_with(
        config: &ServerState,
        status_code: StatusCode,
        error_title: &str,
        error_message: Option<&str>,
        requested_url: &str,
        extra: Vec<(&'static str, serde_json::Value)>,
    ) -> Response<Body> {
        use std::collections::HashMap;

        let mut context: HashMap<String, serde_json::Value> = HashMap::new();
        page_context::insert_error_keys(
            &mut context,
            status_code.as_u16(),
            error_title,
            error_message,
        );
        context.insert(
            "requested_url".to_string(),
            serde_json::Value::String(requested_url.to_string()),
        );
        // Server mode uses absolute paths; error pages omit title affixes
        page_context::insert_page_chrome(
            &mut context,
            &PageChrome {
                mode: ModeFlags::Server {
                    gui_mode: Some(config.gui_mode),
                    mbr_base: false,
                },
                sidebar_style: &config.sidebar_style,
                sidebar_max_items: config.sidebar_max_items,
                graph_depth: config.graph_depth,
                tasks_enabled: config.tasks_enabled,
                // An error page has no markdown body, so there is nothing on it a
                // review anchor could point at.
                review_enabled: false,
                tasks_default_include: config.tasks_default_include,
                title_affixes: None,
                // An error page has no markdown body to scope review storage
                // against.
                root_dir: None,
                calendar: &config.calendar,
            },
        );

        context.extend(
            extra
                .into_iter()
                .map(|(key, value)| (key.to_string(), value)),
        );

        match config.templates.render_error(context) {
            Ok(html) => build_response_or_500(
                Response::builder()
                    .status(status_code)
                    .header(header::CONTENT_TYPE, "text/html; charset=utf-8")
                    .body(Body::from(html)),
            ),
            Err(e) => {
                tracing::error!("Failed to render error page: {}", e);
                build_response_or_500(
                    Response::builder()
                        .status(status_code)
                        .header(header::CONTENT_TYPE, "text/plain; charset=utf-8")
                        .body(Body::from(format!(
                            "{} {}",
                            status_code.as_u16(),
                            error_title
                        ))),
                )
            }
        }
    }

    /// Serve from compiled-in DEFAULT_FILES or KATEX_FILES with cache headers.
    fn serve_default_file(path: &str) -> Result<Response<Body>, StatusCode> {
        // First check DEFAULT_FILES
        let file = mbr_core::assets::default_file(path)
            // Then check KATEX_FILES (embedded KaTeX CSS, JS, and fonts)
            .or_else(|| {
                embedded_katex::KATEX_FILES
                    .iter()
                    .find(|(name, _, _)| path == *name)
                    .map(|(_, bytes, mime)| (*bytes, *mime))
            });

        if let Some((bytes, mime)) = file {
            tracing::debug!("found default file");

            // Generate ETag from content
            let etag = generate_etag(bytes);

            Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_TYPE, mime)
                .header(header::CACHE_CONTROL, CACHE_CONTROL_NO_CACHE)
                .header(header::ETAG, etag)
                .body(axum::body::Body::from(bytes))
                .inspect_err(|e| tracing::error!("Error rendering default file: {e}"))
                .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
        } else {
            tracing::debug!("no default found for: {}", path);
            Err(StatusCode::NOT_FOUND)
        }
    }

    async fn handle(
        extract::Path(path): extract::Path<String>,
        State(config): State<ServerState>,
        req: extract::Request<Body>,
    ) -> Result<impl IntoResponse, StatusCode> {
        tracing::debug!("handle: {}", &path);

        let tag_url_sources = mbr_core::config::tag_sources_to_url_sources(&config.tag_sources);
        let resolver_config = config.resolver_config(&tag_url_sources);

        // Defense in depth: never serve a resolved filesystem path that escapes
        // the repository root (or the static-folder overlay). A symlink inside
        // the repo pointing outside it is lexically contained, so the check has
        // to be made on the canonicalized path, right before serving.
        let resolved = match resolve_request_path(&resolver_config, &path) {
            ResolvedPath::StaticFile(resolved_path)
            | ResolvedPath::MarkdownFile(resolved_path)
            | ResolvedPath::DirectoryListing(resolved_path)
                if !config.is_served(&resolved_path) =>
            {
                tracing::warn!(
                    "Blocked request for a path outside the repository root: {}",
                    resolved_path.display()
                );
                ResolvedPath::NotFound
            }
            // A note's page template is page structure, not content: never
            // served. Only an `.html` request asks (templates are `.html`),
            // and the set is memoized, so an image request pays nothing.
            ResolvedPath::StaticFile(resolved_path)
                if is_html_path(&resolved_path)
                    && config.repo.is_page_template_file(&resolved_path) =>
            {
                tracing::debug!("Not serving page template {}", resolved_path.display());
                ResolvedPath::NotFound
            }
            other => other,
        };

        match resolved {
            ResolvedPath::StaticFile(file_path) => {
                // Check if this is a PDF cover sidecar file that might be stale
                #[cfg(feature = "media-metadata")]
                if let Some(response) =
                    Self::try_serve_pdf_cover_sidecar(&path, &file_path, &config).await
                {
                    return Ok(crate::csp::mark(response, ContentClass::UserFiles));
                }
                tracing::debug!("serving static file: {:?}", &file_path);
                let Some((vault, vault_path)) = config.repo.locate_shared(&file_path) else {
                    return Err(StatusCode::NOT_FOUND);
                };
                // A file a cloud provider has not downloaded would stall (or,
                // with the mobile app's fail-fast I/O policy, break) half-way
                // through the body. Free on the desktop, whose vault answers
                // `Local` without a system call.
                if vault.availability(&vault_path) == Availability::NotDownloaded {
                    vault.request_download(std::slice::from_ref(&vault_path));
                    return Ok(not_downloaded_response(None));
                }
                // `ServeFile` (Range, ETag, Last-Modified, content type) for a
                // real file — every file on the desktop. Anything else streams
                // through the vault, with the same Range handling.
                // Served as it is: the user-files class, whatever its path.
                match vault.local_path(&vault_path) {
                    Some(local) => Self::serve_static_file(local, req).await,
                    None => Self::serve_vault_file(vault, vault_path, req).await,
                }
                .map(|response| crate::csp::mark(response, ContentClass::UserFiles))
            }
            ResolvedPath::MarkdownFile(md_path) => {
                // A markdown page has exactly one URL — the directory-style one
                // (`docs/guide.md` -> `/docs/guide/`). Serving it at any other
                // spelling with a 200 is not harmless: the browser's base for
                // that page's own relative links becomes `/docs/` instead of
                // `/docs/guide/`, so every `../` href the renderer emitted for
                // the trailing-slash convention lands one directory too high
                // and 404s. The damage therefore shows up one click *after* the
                // wrong URL, which is what makes it so hard to trace back.
                //
                // Redirecting here is the general fix: it repairs hand-typed
                // URLs, inbound external links and stale bookmarks, not just
                // hrefs mbr generated itself.
                if let Some(canonical) = mbr_core::path_resolver::canonical_page_redirect(
                    &path,
                    &mbr_core::repo::build_markdown_url_path(
                        &md_path,
                        config
                            .canonical_base_dir
                            .as_deref()
                            .unwrap_or(config.base_dir.as_path()),
                        &config.index_file,
                    ),
                ) {
                    return Ok(canonical_redirect_response(&canonical, req.uri().query()));
                }
                tracing::debug!("rendering markdown: {:?}", &md_path);
                let edit_enabled = Self::page_edit_enabled(&config, req.headers());
                match Self::markdown_to_html(&md_path, &config, edit_enabled).await {
                    Ok(response) => Ok(response),
                    // Listed by the provider, but its bytes are in the cloud:
                    // ask for them and say so, rather than a 500.
                    Err(e) if is_not_downloaded(&e) => {
                        if let Some((vault, path)) = config.repo.locate(&md_path) {
                            vault.request_download(std::slice::from_ref(&path));
                        }
                        Ok(Self::not_downloaded_page(&config, &path, &md_path))
                    }
                    Err(e) => {
                        tracing::error!("Error rendering markdown: {e}");
                        Err(StatusCode::INTERNAL_SERVER_ERROR)
                    }
                }
            }
            ResolvedPath::DirectoryListing(dir_path) => {
                tracing::debug!("generating directory listing: {:?}", &dir_path);
                let edit_enabled = Self::page_edit_enabled(&config, req.headers());
                Self::directory_to_html(
                    &dir_path,
                    &config.templates,
                    config.base_dir.as_path(),
                    &config,
                    edit_enabled,
                )
                .await
                .map_err(|e| {
                    tracing::error!("Error generating directory listing: {e}");
                    StatusCode::INTERNAL_SERVER_ERROR
                })
            }
            ResolvedPath::TagPage { source, value } => {
                tracing::debug!("generating tag page: source={}, value={}", source, value);
                Self::tag_page_to_html(&source, &value, &config)
                    .await
                    .map_err(|e| {
                        tracing::error!("Error generating tag page: {e}");
                        StatusCode::INTERNAL_SERVER_ERROR
                    })
            }
            ResolvedPath::TagSourceIndex { source } => {
                tracing::debug!("generating tag source index: source={}", source);
                Self::tag_source_index_to_html(&source, &config)
                    .await
                    .map_err(|e| {
                        tracing::error!("Error generating tag source index: {e}");
                        StatusCode::INTERNAL_SERVER_ERROR
                    })
            }
            ResolvedPath::Redirect(canonical_url) => Ok(canonical_redirect_response(
                &canonical_url,
                req.uri().query(),
            )),
            ResolvedPath::NotFound => {
                // Try to serve HLS content (playlist or segment) for transcoded variants
                #[cfg(feature = "media-metadata")]
                if config.transcode_enabled
                    && let Some(response) = Self::try_serve_hls_content(&path, &config).await
                {
                    return Ok(response);
                }

                // Try to serve the stream-copy (remux) HLS variant. Deliberately
                // NOT gated on `transcode_enabled`: a remux costs a fraction of
                // a re-encode and is how a video the browser refused to play
                // gets recovered.
                #[cfg(feature = "media-metadata")]
                if let Some(response) = Self::try_serve_remux_content(&path, &config).await {
                    return Ok(response);
                }

                // Try to serve dynamically generated video metadata (server mode only)
                #[cfg(feature = "media-metadata")]
                if let Some(response) = Self::try_serve_video_metadata(&path, &config).await {
                    return Ok(response);
                }

                // Try to serve dynamically generated PDF cover image (server mode only)
                #[cfg(feature = "media-metadata")]
                if let Some(response) = Self::try_serve_pdf_cover(&path, &config).await {
                    return Ok(response);
                }

                // Try to serve errors.json for per-page problem reporting
                // (server/GUI only — static builds never register this)
                if let Some(response) = Self::try_serve_errors_json(&path, &config).await {
                    return Ok(response);
                }

                // Try to serve links.json for bidirectional link tracking
                if let Some(response) = Self::try_serve_links_json(&path, &config).await {
                    return Ok(response);
                }

                tracing::debug!("resource not found: {}", &path);
                let requested_url = format!("/{}", path);
                Ok(Self::render_error_page(
                    &config,
                    StatusCode::NOT_FOUND,
                    "Not Found",
                    Some("The requested page could not be found."),
                    &requested_url,
                ))
            }
        }
    }

    /// Serves a static file that has no local path, through its vault, with
    /// `Range` support ([`crate::vault_body`]). The counterpart of
    /// [`Self::serve_static_file`] for vaults whose bytes are not files.
    async fn serve_vault_file(
        vault: Arc<dyn Vault>,
        path: VaultPath,
        req: extract::Request<Body>,
    ) -> Result<Response, StatusCode> {
        let stat_vault = Arc::clone(&vault);
        let stat_path = path.clone();
        let entry = tokio::task::spawn_blocking(move || stat_vault.stat(&stat_path))
            .await
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        let entry = match entry {
            Ok(Some(entry)) if entry.is_file() => entry,
            Ok(_) => return Err(StatusCode::NOT_FOUND),
            Err(e) => {
                tracing::error!("Error serving {path}: {e}");
                return Err(StatusCode::INTERNAL_SERVER_ERROR);
            }
        };
        let content_type = mime_guess::from_path(path.as_str())
            .first_raw()
            .unwrap_or("application/octet-stream");
        let last_modified = entry
            .epoch_secs()
            .and_then(|(_, modified)| generate_last_modified(modified));
        let mut response = crate::vault_body::vault_file_response(
            vault,
            path,
            entry.size,
            content_type,
            last_modified,
            req.headers(),
            req.method() == axum::http::Method::HEAD,
        );
        response.headers_mut().insert(
            header::CACHE_CONTROL,
            HeaderValue::from_static(CACHE_CONTROL_NO_CACHE),
        );
        Ok(response)
    }

    /// The page for a note whose bytes are not on this device yet (a cloud
    /// provider's dataless file). The download has been requested; the page
    /// asks to be fetched again shortly (`Retry-After`, and `Refresh` for the
    /// browsers that honour it).
    ///
    /// Still a `503` underneath, but not shown as an error: downloading on
    /// first access is the normal life of a cloud note. `error.html`'s
    /// `downloading` branch draws an indeterminate progress bar, "Downloading
    /// from iCloud…" (when the provider can be told from the path) and the
    /// note's name.
    fn not_downloaded_page(config: &ServerState, path: &str, md_path: &Path) -> Response<Body> {
        let note_name = md_path
            .file_stem()
            .and_then(|stem| stem.to_str())
            .unwrap_or("this note")
            .to_string();
        let provider = cloud_provider_name(md_path);
        let mut response = Self::render_error_page_with(
            config,
            StatusCode::SERVICE_UNAVAILABLE,
            "Downloading",
            Some(
                "This note is stored in the cloud and is not on this device yet. \
                 It is downloading now and will open as soon as it arrives.",
            ),
            &format!("/{path}"),
            vec![
                ("downloading", serde_json::Value::Bool(true)),
                // The page title is the note the reader tapped: mbr's own header
                // and the iOS bar (app-bridge.ts reads it) show its name, not
                // "Downloading".
                ("title", serde_json::Value::String(note_name.clone())),
                ("note_name", serde_json::Value::String(note_name)),
                (
                    "download_provider",
                    provider.map_or(serde_json::Value::Null, |name| {
                        serde_json::Value::String(name.to_string())
                    }),
                ),
            ],
        );
        add_retry_headers(response.headers_mut());
        response
    }

    /// Serves a static file using tower's ServeFile service with cache headers.
    /// ServeFile already provides Last-Modified and ETag headers.
    async fn serve_static_file(
        file_path: std::path::PathBuf,
        req: extract::Request<Body>,
    ) -> Result<Response, StatusCode> {
        let static_service = ServeFile::new(file_path);
        let mut response = static_service
            .oneshot(req)
            .await
            .map(|r| r.into_response())
            .map_err(|e| {
                tracing::error!("Error serving static file: {e}");
                StatusCode::INTERNAL_SERVER_ERROR
            })?;

        // Add Cache-Control header for browser revalidation
        response.headers_mut().insert(
            header::CACHE_CONTROL,
            HeaderValue::from_static(CACHE_CONTROL_NO_CACHE),
        );

        Ok(response)
    }

    /// Builds a response from a cached video-metadata entry, or `None` for a
    /// negative (`NotAvailable`) marker so the caller falls through to a 404.
    #[cfg(feature = "media-metadata")]
    fn metadata_response_from_cache(
        cached: mbr_core::video_metadata_cache::CachedMetadata,
    ) -> Option<Response<Body>> {
        use mbr_core::video_metadata_cache::CachedMetadata;
        match cached {
            CachedMetadata::Cover(bytes) => Some(Self::build_jpg_response(bytes)),
            CachedMetadata::Chapters(vtt) | CachedMetadata::Captions(vtt) => {
                Some(Self::build_vtt_response(vtt))
            }
            CachedMetadata::NotAvailable => None,
        }
    }

    /// Runs the (blocking) ffmpeg extraction for a single metadata type off the
    /// async worker, stores the result (positive or negative) in the cache, and
    /// returns the response. This is only ever called by the single producer for
    /// a given cache key (see `try_serve_video_metadata`).
    #[cfg(feature = "media-metadata")]
    async fn extract_video_metadata_and_cache(
        video_file: std::path::PathBuf,
        metadata_type: mbr_core::video_metadata::MetadataType,
        key: String,
        config: &ServerState,
    ) -> Option<Response<Body>> {
        use mbr_core::video_metadata::{
            MetadataType, extract_captions, extract_chapters, extract_cover,
        };
        use mbr_core::video_metadata_cache::CachedMetadata;

        // ffmpeg decoding is blocking CPU/IO work; keep it off the tokio worker
        // threads (finding #16). Owned `video_file`/`metadata_type` are `Send`.
        let extracted = tokio::task::spawn_blocking(move || match metadata_type {
            MetadataType::Cover => extract_cover(&video_file).map(CachedMetadata::Cover),
            MetadataType::Chapters => extract_chapters(&video_file).map(CachedMetadata::Chapters),
            MetadataType::Captions => extract_captions(&video_file).map(CachedMetadata::Captions),
        })
        .await;

        match extracted {
            Ok(Ok(cached)) => {
                config.video_metadata_cache.insert(key, cached.clone());
                Self::metadata_response_from_cache(cached)
            }
            Ok(Err(e)) => {
                tracing::debug!("Failed to extract video metadata: {}", e);
                config
                    .video_metadata_cache
                    .insert(key, CachedMetadata::NotAvailable);
                None
            }
            Err(e) => {
                tracing::warn!("Video metadata extraction task panicked: {}", e);
                None
            }
        }
    }

    /// Try to serve dynamically generated video metadata (cover, chapters, captions).
    ///
    /// Returns Some(Response) if the request was for video metadata and we successfully
    /// generated it, None otherwise (fall through to 404).
    #[cfg(feature = "media-metadata")]
    async fn try_serve_video_metadata(path: &str, config: &ServerState) -> Option<Response<Body>> {
        use mbr_core::video_metadata::{MetadataType, parse_metadata_request};
        use mbr_core::video_metadata_cache::cache_key_with_mtime;

        // Check if this is a video metadata request
        let (video_url_path, metadata_type) = parse_metadata_request(path)?;

        let cache_type_str = match metadata_type {
            MetadataType::Cover => "cover",
            MetadataType::Chapters => "chapters",
            MetadataType::Captions => "captions",
        };

        // Resolve the video file path (with path-traversal protection) *before*
        // computing the cache key so the key can be scoped to the file's mtime
        // (finding #13). If the file no longer exists, fall through to 404.
        let Some(video_file) = resolve_media_source_file(
            video_url_path,
            &config.base_dir,
            &config.static_folder,
            &config.mount_targets(),
        ) else {
            tracing::debug!(
                "Video file not found for metadata generation: {}",
                video_url_path
            );
            return None;
        };

        // mtime-scoped key: editing the source file yields a new key so stale
        // positive/negative entries are naturally missed and re-extracted.
        let key = cache_key_with_mtime(&video_file, cache_type_str);

        // Fast path: serve a cached result (may be a negative marker).
        if let Some(cached) = config.video_metadata_cache.get(&key) {
            return Self::metadata_response_from_cache(cached);
        }

        // Single-flight (finding #20): ensure only one ffmpeg decode runs per
        // (path, type). Either we claim the slot and produce, or another request
        // is already producing and we await its result. Mirrors the race-free
        // HlsCache pattern (register interest before re-checking).
        match claim_inflight(&config.metadata_inflight, &key) {
            InflightClaim::Produce(notify) => {
                tracing::debug!(
                    "Generating {} for: {}",
                    cache_type_str,
                    video_file.display()
                );
                // Hold the slot in a drop guard: a client disconnect drops this
                // future at the await below, and a release that only runs on the
                // success path would leave `key` claimed forever, wedging every
                // later request for it into a full `METADATA_WAIT_TIMEOUT` wait
                // followed by a 404. The guard releases the slot and wakes any
                // waiters (who then read the freshly-populated cache entry) on
                // every exit path.
                let _slot =
                    InflightSlot::new(Arc::clone(&config.metadata_inflight), key.clone(), notify);
                Self::extract_video_metadata_and_cache(
                    video_file,
                    metadata_type,
                    key.clone(),
                    config,
                )
                .await
            }
            InflightClaim::Wait(notify) => {
                // Register interest before re-checking so a completion that lands
                // between claim and here is not missed.
                let notified = notify.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if let Some(cached) = config.video_metadata_cache.get(&key) {
                    return Self::metadata_response_from_cache(cached);
                }
                match tokio::time::timeout(METADATA_WAIT_TIMEOUT, notified).await {
                    Ok(()) => config
                        .video_metadata_cache
                        .get(&key)
                        .and_then(Self::metadata_response_from_cache),
                    Err(_) => {
                        tracing::warn!(
                            "Timed out waiting for in-progress metadata decode: {}",
                            key
                        );
                        None
                    }
                }
            }
        }
    }

    /// Try to serve a PDF cover sidecar file, handling staleness detection.
    ///
    /// This is called from the StaticFile branch when a `.pdf.cover.jpg` sidecar exists.
    /// It checks if the sidecar is stale (PDF modified after sidecar) and regenerates if needed.
    ///
    /// Returns:
    /// - `Some(Response)` if the sidecar is stale and we regenerated the cover
    /// - `None` if the sidecar is fresh (caller should serve as normal static file)
    ///   or if this is not a PDF cover sidecar request
    #[cfg(feature = "media-metadata")]
    async fn try_serve_pdf_cover_sidecar(
        url_path: &str,
        sidecar_file_path: &std::path::Path,
        config: &ServerState,
    ) -> Option<Response<Body>> {
        use mbr_core::pdf_metadata::parse_pdf_cover_request;
        use mbr_core::video_metadata_cache::{CachedMetadata, cache_key_with_mtime};

        // Check if this is a PDF cover request
        let _pdf_url_path = parse_pdf_cover_request(url_path)?;

        // Find the PDF file path (corresponding to this sidecar)
        // The sidecar is at {pdf_path}.cover.jpg, so remove .cover.jpg to get pdf_path
        let pdf_file = {
            let sidecar_str = sidecar_file_path.to_str()?;
            let pdf_path_str = sidecar_str.strip_suffix(".cover.jpg")?;
            std::path::PathBuf::from(pdf_path_str)
        };

        // Build an mtime-scoped cache key from the resolved source file so an
        // edited PDF invalidates a stale cached cover at runtime (finding #13).
        let key = cache_key_with_mtime(&pdf_file, "pdf_cover");

        // Check memory cache first
        if let Some(cached) = config.video_metadata_cache.get(&key) {
            return match cached {
                CachedMetadata::Cover(bytes) => Some(Self::build_jpg_response(bytes)),
                CachedMetadata::NotAvailable => None, // Cached negative result
                _ => None,                            // Other types not relevant for PDF covers
            };
        }

        // If PDF doesn't exist, let static file serving handle it
        if !pdf_file.is_file() {
            // Cache and serve the sidecar contents
            if let Ok(bytes) = tokio::fs::read(sidecar_file_path).await {
                tracing::debug!(
                    "Serving PDF cover sidecar (orphaned, no PDF): {}",
                    sidecar_file_path.display()
                );
                config
                    .video_metadata_cache
                    .insert(key, CachedMetadata::Cover(bytes.clone()));
                return Some(Self::build_jpg_response(bytes));
            }
            return None;
        }

        // Compare modification times
        let pdf_meta = tokio::fs::metadata(&pdf_file).await.ok()?;
        let sidecar_meta = tokio::fs::metadata(sidecar_file_path).await.ok()?;
        let pdf_mtime = pdf_meta.modified().ok()?;
        let sidecar_mtime = sidecar_meta.modified().ok()?;

        if pdf_mtime > sidecar_mtime {
            // Sidecar is stale - regenerate
            tracing::debug!(
                "Sidecar is stale (PDF modified after sidecar), regenerating: {}",
                sidecar_file_path.display()
            );

            // Generate new cover (async with concurrency control)
            match mbr_core::pdf_metadata::extract_cover_async(&pdf_file).await {
                Ok(bytes) => {
                    config
                        .video_metadata_cache
                        .insert(key, CachedMetadata::Cover(bytes.clone()));
                    return Some(Self::build_jpg_response(bytes));
                }
                Err(e) => {
                    tracing::debug!("Failed to regenerate PDF cover: {}", e);
                    // Fall through to serve stale sidecar instead of failing
                }
            }
        }

        // Sidecar is fresh (or regeneration failed) - read, cache, and serve
        if let Ok(bytes) = tokio::fs::read(sidecar_file_path).await {
            tracing::debug!(
                "Serving PDF cover from fresh sidecar: {}",
                sidecar_file_path.display()
            );
            config
                .video_metadata_cache
                .insert(key, CachedMetadata::Cover(bytes.clone()));
            return Some(Self::build_jpg_response(bytes));
        }

        // Let static file serving handle it
        None
    }

    /// Try to serve dynamically generated PDF cover image.
    ///
    /// Returns Some(Response) if the request was for a PDF cover image and we successfully
    /// generated it, None otherwise (fall through to 404).
    ///
    /// Request pattern: `/path/to/document.pdf.cover.jpg` -> extract cover from `/path/to/document.pdf`
    ///
    /// This function implements accelerated serving with pre-generated covers:
    /// 1. If a sidecar file (e.g., `document.pdf.cover.jpg`) exists and is newer than the PDF,
    ///    it is served directly from disk (with memory caching for subsequent requests).
    /// 2. If the sidecar is stale (PDF modified after sidecar), the cover is regenerated.
    /// 3. If no sidecar exists, the cover is dynamically generated from the PDF.
    #[cfg(feature = "media-metadata")]
    async fn try_serve_pdf_cover(path: &str, config: &ServerState) -> Option<Response<Body>> {
        use mbr_core::pdf_metadata::parse_pdf_cover_request;
        use mbr_core::video_metadata_cache::{CachedMetadata, cache_key_with_mtime};

        // Check if this is a PDF cover request
        let pdf_url_path = parse_pdf_cover_request(path)?;

        // Resolve the PDF file path (with path-traversal protection) *before*
        // computing the cache key so the key can be scoped to the file's mtime
        // (finding #13). First try the direct path, then the static_folder prefix.
        let Some(pdf_file) = resolve_media_source_file(
            pdf_url_path,
            &config.base_dir,
            &config.static_folder,
            &config.mount_targets(),
        ) else {
            tracing::debug!("PDF file not found for cover generation: {}", pdf_url_path);
            return None;
        };

        // Build an mtime-scoped cache key so an edited PDF invalidates a stale
        // cached cover at runtime (finding #13).
        let key = cache_key_with_mtime(&pdf_file, "pdf_cover");

        // Check memory cache first
        if let Some(cached) = config.video_metadata_cache.get(&key) {
            return match cached {
                CachedMetadata::Cover(bytes) => Some(Self::build_jpg_response(bytes)),
                CachedMetadata::NotAvailable => None, // Cached negative result
                _ => None,                            // Other types not relevant for PDF covers
            };
        }

        // Build sidecar path: {pdf_path}.cover.jpg
        let sidecar_path = {
            let mut sidecar = pdf_file.clone();
            let file_name = sidecar.file_name()?.to_str()?;
            sidecar.set_file_name(format!("{}.cover.jpg", file_name));
            sidecar
        };

        // Check if we can serve from sidecar file
        if let Some(bytes) = Self::try_serve_from_sidecar(&pdf_file, &sidecar_path).await {
            tracing::debug!("Serving PDF cover from sidecar: {}", sidecar_path.display());
            // Cache the sidecar contents for subsequent requests
            config
                .video_metadata_cache
                .insert(key, CachedMetadata::Cover(bytes.clone()));
            return Some(Self::build_jpg_response(bytes));
        }

        // Sidecar doesn't exist or is stale - generate dynamically
        tracing::debug!("Generating PDF cover for: {}", pdf_file.display());

        // Generate the cover image (async with concurrency control)
        match mbr_core::pdf_metadata::extract_cover_async(&pdf_file).await {
            Ok(bytes) => {
                config
                    .video_metadata_cache
                    .insert(key, CachedMetadata::Cover(bytes.clone()));
                Some(Self::build_jpg_response(bytes))
            }
            Err(mbr_core::errors::PdfMetadataError::PasswordProtected { .. }) => {
                tracing::debug!("PDF is password-protected: {}", pdf_file.display());
                config
                    .video_metadata_cache
                    .insert(key, CachedMetadata::NotAvailable);
                None
            }
            Err(e) => {
                tracing::debug!("Failed to extract PDF cover: {}", e);
                config
                    .video_metadata_cache
                    .insert(key, CachedMetadata::NotAvailable);
                None
            }
        }
    }

    /// Try to serve a PDF cover from a pre-generated sidecar file.
    ///
    /// Returns `Some(bytes)` if:
    /// 1. The sidecar file exists
    /// 2. The sidecar is newer than the PDF (not stale)
    /// 3. The file can be read successfully
    ///
    /// Returns `None` if the sidecar doesn't exist, is stale, or can't be read.
    #[cfg(feature = "media-metadata")]
    async fn try_serve_from_sidecar(
        pdf_path: &std::path::Path,
        sidecar_path: &std::path::Path,
    ) -> Option<Vec<u8>> {
        // Ensure the sidecar path stays within the same directory as the validated PDF path.
        // This provides an additional defense-in-depth check against path traversal before
        // performing any filesystem operations on the sidecar file.
        if let Some(pdf_dir) = pdf_path.parent() {
            // First, ensure that the sidecar's parent directory is exactly the same as the PDF's
            // parent directory. Since `sidecar_path` was constructed from `pdf_path` by only
            // changing the file name, any deviation here indicates an unexpected or unsafe path.
            if let Some(sidecar_dir) = sidecar_path.parent() {
                if sidecar_dir != pdf_dir {
                    tracing::warn!(
                        "Sidecar path is not in the same directory as PDF; skipping sidecar. \
                         pdf_dir='{}', sidecar_dir='{}'",
                        pdf_dir.display(),
                        sidecar_dir.display()
                    );
                    return None;
                }
            } else {
                // A sidecar without a parent directory is unexpected; treat as invalid.
                tracing::warn!(
                    "Sidecar path has no parent directory; skipping sidecar: {}",
                    sidecar_path.display()
                );
                return None;
            }

            // Additionally, validate that the sidecar path, once canonicalized, still resides
            // under the PDF's directory. This guards against any remaining path traversal risks.
            if validate_path_containment(sidecar_path, pdf_dir).is_none() {
                tracing::warn!(
                    "Sidecar path failed containment validation: {}",
                    sidecar_path.display()
                );
                return None;
            }
        } else {
            // If the PDF has no parent directory, treat this as invalid and do not use the sidecar.
            tracing::warn!(
                "PDF path has no parent directory; skipping sidecar: {}",
                pdf_path.display()
            );
            return None;
        }

        // Check if sidecar exists
        let sidecar_meta = tokio::fs::metadata(sidecar_path).await.ok()?;

        // Get PDF modification time for staleness check
        let pdf_meta = tokio::fs::metadata(pdf_path).await.ok()?;
        let pdf_mtime = pdf_meta.modified().ok()?;
        let sidecar_mtime = sidecar_meta.modified().ok()?;

        // If PDF is newer than sidecar, sidecar is stale
        if pdf_mtime > sidecar_mtime {
            tracing::debug!(
                "Sidecar is stale (PDF modified after sidecar): {}",
                sidecar_path.display()
            );
            return None;
        }

        // Read and return sidecar contents
        tokio::fs::read(sidecar_path).await.ok()
    }

    /// Try to serve links.json for bidirectional link tracking.
    ///
    /// Returns Some(Response) if the request was for links.json and we successfully
    /// generated it, None otherwise (fall through to 404).
    async fn try_serve_links_json(path: &str, config: &ServerState) -> Option<Response<Body>> {
        use mbr_core::link_index::PageLinks;

        // Check if this is a links.json request
        if !path.ends_with("links.json") {
            return None;
        }

        // If link tracking is disabled, return None (404)
        if !config.link_tracking {
            tracing::debug!("links.json requested but link tracking is disabled");
            return None;
        }

        // Extract the page URL path from the request
        // e.g., "docs/guide/links.json" -> "/docs/guide/". The axum catch-all
        // delivers `path` without a leading slash, so add one explicitly (as
        // `try_serve_errors_json` does): this is the shared `link_cache` /
        // `inbound_link_cache` key, and the site-absolute form is what
        // `markdown_to_html` and `try_serve_errors_json` write. Keying it
        // `docs/guide/` here instead made every render's back-fill invisible to
        // this handler, so an edited page kept serving its first-seen links.
        let page_path = path.strip_suffix("links.json")?;
        let page_url_path = if page_path.is_empty() || page_path == "/" {
            "/".to_string()
        } else {
            let normalized = page_path.trim_end_matches('/').trim_start_matches('/');
            format!("/{}/", normalized)
        };

        tracing::debug!("links.json request for page: {}", page_url_path);

        // Check if the page exists and get outbound links
        // If not cached, we need to verify the page exists and render it to extract links
        let outbound = if let Some(cached) = config.link_cache.get(&page_url_path) {
            cached
        } else {
            // Resolve the path to find the markdown file
            let tag_url_sources = mbr_core::config::tag_sources_to_url_sources(&config.tag_sources);
            let resolver_config = config.resolver_config(&tag_url_sources);

            // Convert page_url_path to a request path for the resolver
            // "/docs/guide/" -> "docs/guide"
            let request_path = page_url_path.trim_matches('/');

            match resolve_request_path(&resolver_config, request_path) {
                ResolvedPath::MarkdownFile(md_path) => {
                    tracing::debug!(
                        "links.json: rendering page to extract links: {:?}",
                        &md_path
                    );

                    // Render the page to extract outbound links
                    let is_index_file = md_path
                        .file_name()
                        .and_then(|f| f.to_str())
                        .is_some_and(|f| f == config.index_file);

                    let link_transform_config = LinkTransformConfig {
                        markdown_extensions: config.markdown_extensions.clone(),
                        index_file: config.index_file.clone(),
                        is_index_file,
                        url_depth: None,
                        current_page_url: page_url_path.clone(),
                        // The page render's probe: links.json must list the
                        // hrefs the page shows, canonical slash included.
                        directory_url_probe: Some(
                            mbr_core::link_transform::filesystem_directory_url_probe(
                                owned_resolver_config(config),
                            ),
                        ),
                        outside_links: Some(config.outside_links.clone()),
                    };

                    // Kept for resolving the collected links against this
                    // page; the render consumes its own copy.
                    let page_links_config = link_transform_config.clone();
                    let valid_tag_sources =
                        mbr_core::config::tag_sources_to_set(&config.tag_sources);
                    match markdown::render_from_vault_with_cache(
                        Arc::clone(config.repo.vault()),
                        md_path,
                        &config.base_dir,
                        config.oembed_timeout_ms,
                        link_transform_config,
                        Some(config.oembed_cache.clone()),
                        true,  // server_mode
                        false, // transcode_enabled (not needed for link extraction)
                        valid_tag_sources,
                        // A links-only render: nothing consumes the HTML, so `data-mbr-line` would
                        // be pure cost.
                        markdown::ReviewLines::Omit,
                        false, // mark_incomplete: not needed for link extraction
                        &config.incomplete_markers,
                        Some(config.repo.wikilink_index.clone()),
                    )
                    .await
                    {
                        Ok(render_result) => {
                            // Resolve to site-absolute page URLs before caching.
                            let resolved_links = resolve_outbound_links(
                                render_result.outbound_links,
                                &page_links_config,
                            );
                            // Cache the outbound links
                            config
                                .link_cache
                                .insert(page_url_path.clone(), resolved_links.clone());
                            resolved_links
                        }
                        Err(e) => {
                            tracing::error!("links.json: failed to render page: {}", e);
                            return None;
                        }
                    }
                }
                ResolvedPath::TagPage { source, value } => {
                    tracing::debug!(
                        "links.json: building tag page links for {}/{}",
                        source,
                        value
                    );
                    build_tag_page_outbound_links(
                        &source,
                        &value,
                        &config.repo.tag_index,
                        &config.tag_sources,
                    )
                }
                ResolvedPath::TagSourceIndex { source } => {
                    tracing::debug!("links.json: building tag index links for {}", source);
                    build_tag_index_outbound_links(&source, &config.repo.tag_index)
                }
                _ => {
                    // Page doesn't exist
                    tracing::debug!("links.json: page not found: {}", page_url_path);
                    return None;
                }
            }
        };

        // Get inbound links from cache, or grep with single-flight + bounded
        // concurrency: each miss walks the whole repository, and the sidebar
        // mini graph fans out many links.json requests at once, so a burst
        // must not stampede the filesystem. Mirrors the race-free video
        // metadata pattern (register interest before re-checking).
        let inbound = if config.inbound_index.is_ready() {
            // The repository-wide index is authoritative once built: it was
            // produced by inverting every page's resolved links, the same way
            // static builds do, so no grep and no per-page cache is involved.
            config.inbound_index.get(&page_url_path)
        } else if let Some(cached) = config.inbound_link_cache.get(&page_url_path) {
            cached
        } else {
            match claim_inflight(&config.inbound_grep_inflight, &page_url_path) {
                InflightClaim::Produce(notify) => {
                    // Release the slot and wake waiters on every exit path —
                    // failure, `?`, panic, and a client disconnect that drops
                    // this future at the grep await — so waiters degrade to a
                    // retryable miss instead of hanging and the key is never
                    // left permanently claimed.
                    let _slot = InflightSlot::new(
                        Arc::clone(&config.inbound_grep_inflight),
                        page_url_path.clone(),
                        notify,
                    );
                    // Re-check the cache after winning the slot: a previous
                    // producer may have populated it between our miss and the
                    // claim.
                    let links = match config.inbound_link_cache.get(&page_url_path) {
                        Some(cached) => Some(cached),
                        None => Self::grep_inbound_links_bounded(&page_url_path, config).await,
                    };
                    links?
                }
                InflightClaim::Wait(notify) => {
                    // Register interest before re-checking so a completion
                    // that lands between claim and here is not missed.
                    let notified = notify.notified();
                    tokio::pin!(notified);
                    notified.as_mut().enable();
                    if let Some(cached) = config.inbound_link_cache.get(&page_url_path) {
                        cached
                    } else {
                        match tokio::time::timeout(INBOUND_GREP_WAIT_TIMEOUT, notified).await {
                            Ok(()) => config.inbound_link_cache.get(&page_url_path)?,
                            Err(_) => {
                                tracing::warn!(
                                    "Timed out waiting for in-progress inbound link grep: {}",
                                    page_url_path
                                );
                                return None;
                            }
                        }
                    }
                }
            }
        };

        // Typed relationships (declared + derived) for this page, if enabled.
        // The index normalises keys (leading slash) on both insert and lookup,
        // so `page_url_path` can be passed through without compensation.
        let relationships = if config.relationship_tracking {
            config.repo.relationship_index.get(&page_url_path)
        } else {
            Vec::new()
        };

        let page_links = PageLinks {
            inbound,
            outbound,
            relationships,
        };

        let json = match serde_json::to_string(&page_links) {
            Ok(j) => j,
            Err(e) => {
                tracing::error!("Failed to serialize links.json: {}", e);
                return None;
            }
        };

        Some(build_response_or_500(
            Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::CACHE_CONTROL, CACHE_CONTROL_NO_CACHE)
                .body(Body::from(json)),
        ))
    }

    /// Runs the inbound-link grep for `page_url_path` on a blocking thread,
    /// bounded by the inbound-grep semaphore, and caches the result. Returns
    /// `None` if the task fails (callers degrade to a retryable miss).
    async fn grep_inbound_links_bounded(
        page_url_path: &str,
        config: &ServerState,
    ) -> Option<Vec<mbr_core::link_index::InboundLink>> {
        use crate::link_grep::find_inbound_links;

        // Bound concurrent full-repo walks. The semaphore is never closed, so
        // acquire only fails if the runtime is shutting down.
        let _permit = config.inbound_grep_semaphore.acquire().await.ok()?;

        // Grep for inbound links. This walks the whole repository (blocking
        // filesystem + CPU work), so run it on a blocking thread to avoid
        // stalling the async worker. All captured data is owned/`Send`.
        let target = page_url_path.to_string();
        let vault = Arc::clone(config.repo.vault());
        let markdown_extensions = config.markdown_extensions.clone();
        let ignore_dirs = config.ignore_dirs.clone();
        let ignore_globs = config.ignore_globs.clone();
        let index_file = config.index_file.clone();
        let links = tokio::task::spawn_blocking(move || {
            find_inbound_links(
                &target,
                vault.as_ref(),
                &markdown_extensions,
                &ignore_dirs,
                &ignore_globs,
                &index_file,
            )
        })
        .await
        .inspect_err(|e| tracing::error!("inbound link grep task failed: {e}"))
        .ok()?;
        // Cache the result
        config
            .inbound_link_cache
            .insert(page_url_path.to_string(), links.clone());
        Some(links)
    }

    /// Try to serve `errors.json` for per-page problem reporting.
    ///
    /// This endpoint is server/GUI only — static builds never register it and
    /// the template guards the corresponding `<mbr-page-errors>` element with
    /// `{% if server_mode %}`. Triple-gated to guarantee zero leakage into
    /// static output.
    ///
    /// Returns:
    /// - `Some(200 JSON)` with an `errors: []` array (possibly empty) when the
    ///   request targets a valid page.
    /// - `None` (→ 404) when the path is not `errors.json`, when link tracking
    ///   is disabled, or when the underlying page does not exist.
    async fn try_serve_errors_json(path: &str, config: &ServerState) -> Option<Response<Body>> {
        use mbr_core::page_errors::{
            PageErrors, ambiguous_relationship_endpoint_errors, ambiguous_wikilink_errors,
            contact_problem_errors, detect_unresolved_wikilinks, frontmatter_parse_errors,
            relationship_cycle_errors, slide_setting_errors, validate_frontmatter_links,
            validate_internal_links, validate_media_references, validate_rendered_links,
            validate_slide_background,
        };

        // Only handle exact `errors.json` tails. This keeps the endpoint
        // tightly scoped and avoids colliding with a user-authored file that
        // happens to have "errors" in its stem.
        if !path.ends_with("errors.json") {
            return None;
        }

        // Respect the `--no-link-tracking` flag: the whole feature is gated on
        // link tracking being on, so reuse that switch rather than introducing
        // a new toggle. When disabled, the component stays silent (see
        // `mbr-page-errors.ts`'s 404 handling).
        if !config.link_tracking {
            tracing::debug!("errors.json requested but link tracking is disabled");
            return None;
        }

        // Reconstruct the canonical page URL for the resolver.
        // e.g. "docs/guide/errors.json" -> "/docs/guide/". The axum catch-all
        // delivers `path` without a leading slash, so we add one explicitly
        // to yield a canonical site-absolute URL in the JSON payload.
        let page_path = path.strip_suffix("errors.json")?;
        let page_url_path = if page_path.is_empty() || page_path == "/" {
            "/".to_string()
        } else {
            let normalized = page_path.trim_end_matches('/').trim_start_matches('/');
            format!("/{}/", normalized)
        };

        tracing::debug!("errors.json request for page: {}", page_url_path);

        let tag_url_sources = mbr_core::config::tag_sources_to_url_sources(&config.tag_sources);
        let resolver_config = config.resolver_config(&tag_url_sources);

        let request_path = page_url_path.trim_matches('/');

        // Resolve the page and render if it is a markdown file. We need the
        // rendered HTML for media / wikilink scans (the `LinkCache` only holds
        // outbound links), so unlike `try_serve_links_json` we cannot short-
        // circuit through the cache when the HTML is missing.
        /// What a render found wrong with the page itself, beside its links
        /// and HTML. Empty for tag pages, which have no authored body.
        #[derive(Default)]
        struct RenderProblems {
            frontmatter_error: Option<String>,
            ambiguous_wikilinks: Vec<mbr_core::wikilink_index::AmbiguousWikilink>,
            contact_problems: Vec<mbr_core::contact::ContactProblem>,
            slides: Option<mbr_core::slides::SlideFrontmatter>,
        }
        let (outbound_links, html_for_scan, render_problems): (
            Vec<mbr_core::link_index::OutboundLink>,
            String,
            RenderProblems,
        ) = match resolve_request_path(&resolver_config, request_path) {
            ResolvedPath::MarkdownFile(md_path) => {
                let is_index_file = md_path
                    .file_name()
                    .and_then(|f| f.to_str())
                    .is_some_and(|f| f == config.index_file);

                let link_transform_config = LinkTransformConfig {
                    markdown_extensions: config.markdown_extensions.clone(),
                    index_file: config.index_file.clone(),
                    is_index_file,
                    url_depth: None,
                    current_page_url: page_url_path.clone(),
                    // Must match `markdown_to_html`: the hrefs this render
                    // produces are the ones `validate_rendered_links` judges,
                    // so a checker rendering without the probe would report
                    // every extension-less markdown link as non-canonical while
                    // the page a reader sees is perfectly fine.
                    directory_url_probe: Some(
                        mbr_core::link_transform::filesystem_directory_url_probe(
                            owned_resolver_config(config),
                        ),
                    ),
                    outside_links: Some(config.outside_links.clone()),
                };

                // Kept for resolving the collected links against this page;
                // the render consumes its own copy.
                let page_links_config = link_transform_config.clone();
                let valid_tag_sources = mbr_core::config::tag_sources_to_set(&config.tag_sources);

                match markdown::render_from_vault_with_cache(
                    Arc::clone(config.repo.vault()),
                    md_path,
                    &config.base_dir,
                    config.oembed_timeout_ms,
                    link_transform_config,
                    Some(config.oembed_cache.clone()),
                    true,  // server_mode
                    false, // transcode_enabled (not needed for error scan)
                    valid_tag_sources,
                    // The error scan reads hrefs, never `data-mbr-line`.
                    markdown::ReviewLines::Omit,
                    false, // mark_incomplete: not needed for error scan
                    &config.incomplete_markers,
                    Some(config.repo.wikilink_index.clone()),
                )
                .await
                {
                    Ok(render_result) => {
                        let resolved_links = resolve_outbound_links(
                            render_result.outbound_links,
                            &page_links_config,
                        );
                        // Back-fill the link cache so a subsequent links.json
                        // call is a hit (mirrors `try_serve_links_json`).
                        config
                            .link_cache
                            .insert(page_url_path.clone(), resolved_links.clone());
                        (
                            resolved_links,
                            render_result.html,
                            RenderProblems {
                                frontmatter_error: render_result.frontmatter_error,
                                ambiguous_wikilinks: render_result.ambiguous_wikilinks,
                                contact_problems: render_result
                                    .contact
                                    .map(|c| c.problems)
                                    .unwrap_or_default(),
                                slides: render_result.slides,
                            },
                        )
                    }
                    // The page itself answers 503 "Downloading" and is
                    // retried every couple of seconds; its errors.json is
                    // fetched on each of those loads. Answer cleanly, with
                    // the problems that do not depend on the note's body.
                    Err(e) if is_not_downloaded_markdown(&e) => {
                        log_render_failure("errors.json", &e, true);
                        return Some(Self::not_downloaded_errors_json(config, page_url_path));
                    }
                    Err(e) => {
                        tracing::error!("errors.json: failed to render page: {}", e);
                        return None;
                    }
                }
            }
            ResolvedPath::TagPage { source, value } => {
                // Tag pages have no authored HTML and no media; there is
                // nothing for the validators to flag. Return an empty
                // payload so the UI can stay silent.
                let outbound = build_tag_page_outbound_links(
                    &source,
                    &value,
                    &config.repo.tag_index,
                    &config.tag_sources,
                );
                (outbound, String::new(), RenderProblems::default())
            }
            ResolvedPath::TagSourceIndex { source } => {
                let outbound = build_tag_index_outbound_links(&source, &config.repo.tag_index);
                (outbound, String::new(), RenderProblems::default())
            }
            _ => {
                tracing::debug!("errors.json: page not found: {}", page_url_path);
                return None;
            }
        };

        let mut errors = Vec::new();
        if let Some(message) = &config.config_problem {
            errors.push(mbr_core::page_errors::PageError::ConfigParseError {
                message: message.clone(),
            });
        }
        let RenderProblems {
            frontmatter_error,
            ambiguous_wikilinks,
            contact_problems,
            slides,
        } = render_problems;
        errors.extend(frontmatter_parse_errors(&frontmatter_error));
        errors.extend(contact_problem_errors(&contact_problems));
        if let Some(slides) = &slides {
            errors.extend(slide_setting_errors(&slides.problems));
            // The deck's default background lives in frontmatter, not in the
            // HTML, so the media scan below cannot see it.
            errors.extend(
                slides.settings.background_image.as_deref().and_then(|src| {
                    validate_slide_background(src, &resolver_config, &page_url_path)
                }),
            );
        }
        if html_for_scan.is_empty() {
            // Tag pages and tag indexes have no authored body; their outbound
            // links are synthesized absolute URLs, so that list is the only
            // thing to check.
            errors.extend(validate_internal_links(&outbound_links, &resolver_config));
        } else {
            // For a rendered page, read the hrefs that actually went into the
            // HTML. `outbound_links` holds the *authored* destinations resolved
            // with markdown semantics, so re-resolving those re-applies the
            // same rules the transform used and can never see a transform bug —
            // which is exactly how a missing trailing slash stayed invisible.
            errors.extend(validate_rendered_links(
                &html_for_scan,
                &resolver_config,
                &page_url_path,
            ));
            errors.extend(validate_media_references(
                &html_for_scan,
                &resolver_config,
                &page_url_path,
            ));
            errors.extend(detect_unresolved_wikilinks(&html_for_scan));
            // Frontmatter links are not in the body's HTML: judged by their
            // resolved targets, reported like a broken body link.
            errors.extend(validate_frontmatter_links(
                &outbound_links,
                &resolver_config,
            ));
            #[cfg(feature = "media-metadata")]
            errors.extend(
                Self::detect_unplayable_media(
                    &html_for_scan,
                    &resolver_config,
                    &page_url_path,
                    config,
                )
                .await,
            );
        }
        errors.extend(ambiguous_wikilink_errors(&ambiguous_wikilinks));

        // Relationship data problems. Detected once per index rebuild, so this
        // is a pair of map lookups; gated on the feature that produced them so
        // `--no-relationship-tracking` reports nothing (the index is empty then
        // anyway, but the gate keeps the contract explicit).
        if config.relationship_tracking {
            let index = &config.repo.relationship_index;
            errors.extend(relationship_cycle_errors(&index.cycles_for(&page_url_path)));
            errors.extend(ambiguous_relationship_endpoint_errors(
                &index.ambiguous_endpoints_for(&page_url_path),
            ));
        }

        // A periodic note that lost its period to another note. The index is
        // the one the navigation bar uses, so the two cannot disagree.
        if let Some(duplicate) = config
            .periodic_index()
            .and_then(|index| index.duplicate_of(&page_url_path).cloned())
        {
            errors.push(mbr_core::page_errors::periodic_duplicate_error(&duplicate));
        }

        let payload = PageErrors {
            page_url: page_url_path,
            errors,
            not_downloaded: false,
        };

        let json = match serde_json::to_string(&payload) {
            Ok(j) => j,
            Err(e) => {
                tracing::error!("Failed to serialize errors.json: {}", e);
                return None;
            }
        };

        Some(build_response_or_500(
            Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::CACHE_CONTROL, CACHE_CONTROL_NO_CACHE)
                .body(Body::from(json)),
        ))
    }

    /// `errors.json` for a note whose bytes are not on this device yet: `200`
    /// with only the problems that do not depend on the note's body (an
    /// ignored configuration) and `not_downloaded: true`, never cached, so the
    /// load after the download completes gets the real list.
    /// `mbr-page-errors.ts` treats it like any other answer: no indicator
    /// unless there is a problem to show, and nothing in the console.
    fn not_downloaded_errors_json(config: &ServerState, page_url: String) -> Response<Body> {
        let errors = config
            .config_problem
            .iter()
            .map(
                |message| mbr_core::page_errors::PageError::ConfigParseError {
                    message: message.clone(),
                },
            )
            .collect();
        let payload = mbr_core::page_errors::PageErrors {
            page_url,
            errors,
            not_downloaded: true,
        };
        match serde_json::to_string(&payload) {
            Ok(json) => build_response_or_500(
                Response::builder()
                    .status(StatusCode::OK)
                    .header(header::CONTENT_TYPE, "application/json")
                    .header(header::CACHE_CONTROL, CACHE_CONTROL_NO_STORE)
                    .body(Body::from(json)),
            ),
            Err(e) => {
                tracing::error!("Failed to serialize errors.json: {}", e);
                StatusCode::INTERNAL_SERVER_ERROR.into_response()
            }
        }
    }

    /// Probes a media file for tracks that break browser playback, memoized by
    /// path+mtime.
    ///
    /// `probe_playback_compatibility` opens the container (blocking work), so a
    /// cache miss runs on a blocking thread. Both outcomes are cached, so a
    /// page with fine videos costs one probe per file for the lifetime of the
    /// server rather than one per `errors.json` request.
    #[cfg(feature = "media-metadata")]
    async fn probe_playback_compat_cached(
        media_file: &std::path::Path,
        config: &ServerState,
    ) -> Option<mbr_core::video_metadata::PlaybackCompatibility> {
        use mbr_core::video_metadata::probe_playback_compatibility;
        use mbr_core::video_metadata_cache::cache_key_with_mtime;

        let key = cache_key_with_mtime(media_file, "playback-compat");
        if let Some(compat) = config.media_compat_cache.pin().get(&key).cloned() {
            return Some(compat);
        }

        let path = media_file.to_path_buf();
        let probed = tokio::task::spawn_blocking(move || probe_playback_compatibility(&path))
            .await
            .inspect_err(|e| tracing::warn!("playback-compat probe task failed: {e}"))
            .ok()?
            .inspect_err(|e| tracing::debug!("playback-compat probe of {media_file:?}: {e}"))
            .ok()?;

        config.media_compat_cache.pin().insert(key, probed.clone());
        Some(probed)
    }

    /// Detects videos on the page that resolve and serve correctly but that
    /// the browser cannot decode.
    ///
    /// Deliberately lives here rather than in `vid.rs` / `markdown.rs`: this
    /// opens every referenced video with ffmpeg, which must never sit on the
    /// markdown render path. `errors.json` is fetched lazily in the background
    /// by `<mbr-page-errors>`, so the cost is off the critical path, bounded by
    /// [`MEDIA_COMPAT_PROBE_CONCURRENCY`], and paid at most once per
    /// file+mtime.
    #[cfg(feature = "media-metadata")]
    async fn detect_unplayable_media(
        html: &str,
        resolver_config: &PathResolverConfig<'_>,
        page_url: &str,
        config: &ServerState,
    ) -> Vec<mbr_core::page_errors::PageError> {
        use futures::stream::StreamExt;
        use itertools::Itertools;
        use mbr_core::page_errors::{MediaKind, PageError, collect_media_references};
        use mbr_core::video_metadata::{PlaybackCompatibility, has_video_extension};

        // `collect_media_references` already dedupes by src; filtering to video
        // extensions keeps images and PDFs out of the ffmpeg path entirely.
        let references: Vec<_> = collect_media_references(html, resolver_config, page_url)
            .into_iter()
            .filter(|reference| has_video_extension(&reference.path.to_string_lossy()))
            .collect();

        if references.is_empty() {
            return Vec::new();
        }

        // One probe per distinct file. A page can reference the same clip under
        // several spellings (the reported repro embeds it both percent-encoded
        // and angle-bracketed), and each spelling needs its own error so the
        // frontend can match every element — but the bytes are read once.
        //
        // `buffered` (not `buffer_unordered`) bounds concurrency without making
        // the result order depend on probe timing.
        let unique_paths: Vec<PathBuf> = references
            .iter()
            .map(|reference| reference.path.clone())
            .unique()
            .collect();

        let probes: std::collections::HashMap<PathBuf, PlaybackCompatibility> =
            futures::stream::iter(unique_paths)
                .map(|path| async move {
                    let compat = Self::probe_playback_compat_cached(&path, config).await?;
                    Some((path, compat))
                })
                .buffered(MEDIA_COMPAT_PROBE_CONCURRENCY)
                .filter_map(|probe| async move { probe })
                .collect()
                .await;

        references
            .into_iter()
            .filter_map(|reference| {
                let compat = probes.get(&reference.path)?;
                let reason = compat.reason()?;
                Some(PageError::UnplayableMedia {
                    src: reference.src,
                    // The diagnosis is about the file, not the element, so the
                    // media type is reported rather than `source`.
                    kind: MediaKind::Video,
                    reason,
                    remedy: compat.remedy(),
                    // Heuristic hint, never a verdict — see the variant docs.
                    advisory: true,
                })
            })
            .collect()
    }

    /// Build a JPEG image response.
    #[cfg(feature = "media-metadata")]
    fn build_jpg_response(bytes: Vec<u8>) -> Response<Body> {
        build_response_or_500(
            Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_TYPE, "image/jpeg")
                .header(header::CACHE_CONTROL, CACHE_CONTROL_NO_CACHE)
                .body(Body::from(bytes)),
        )
    }

    /// Build a WebVTT response.
    #[cfg(feature = "media-metadata")]
    fn build_vtt_response(vtt: String) -> Response<Body> {
        build_response_or_500(
            Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_TYPE, "text/vtt; charset=utf-8")
                .header(header::CACHE_CONTROL, CACHE_CONTROL_NO_CACHE)
                .body(Body::from(vtt)),
        )
    }

    /// Build an HLS playlist response.
    #[cfg(feature = "media-metadata")]
    fn build_hls_playlist_response(playlist: Arc<Vec<u8>>) -> Response<Body> {
        build_response_or_500(
            Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_TYPE, "application/vnd.apple.mpegurl")
                .header(header::CONTENT_LENGTH, playlist.len())
                .header(header::CACHE_CONTROL, CACHE_CONTROL_NO_CACHE)
                .body(Body::from(playlist.as_ref().clone())),
        )
    }

    /// Build an HLS segment response.
    #[cfg(feature = "media-metadata")]
    fn build_hls_segment_response(segment: Arc<Vec<u8>>) -> Response<Body> {
        build_response_or_500(
            Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_TYPE, "video/mp2t")
                .header(header::CONTENT_LENGTH, segment.len())
                .header(header::CACHE_CONTROL, CACHE_CONTROL_NO_CACHE)
                .body(Body::from(segment.as_ref().clone())),
        )
    }

    /// Build a response for one part of the stream-copy (remux) variant.
    #[cfg(feature = "media-metadata")]
    fn build_remux_response(
        part: mbr_core::video_remux::RemuxPart,
        data: Arc<Vec<u8>>,
    ) -> Response<Body> {
        use mbr_core::video_remux::{
            INIT_CONTENT_TYPE, PLAYLIST_CONTENT_TYPE, RemuxPart, SEGMENT_CONTENT_TYPE,
        };

        let content_type = match part {
            RemuxPart::Playlist => PLAYLIST_CONTENT_TYPE,
            RemuxPart::Init => INIT_CONTENT_TYPE,
            RemuxPart::Segment(_) => SEGMENT_CONTENT_TYPE,
        };

        build_response_or_500(
            Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_TYPE, content_type)
                .header(header::CONTENT_LENGTH, data.len())
                .header(header::CACHE_CONTROL, CACHE_CONTROL_NO_CACHE)
                .body(Body::from(data.as_ref().clone())),
        )
    }

    /// Serve one part of the remux variant from cache, or generate it exactly
    /// once and serve that.
    ///
    /// Wraps the single-flight state machine in `HlsCache` so N concurrent
    /// requests for the same key run one generation: the winner produces and the
    /// rest await its result. That, plus the caching, is what bounds the
    /// concurrent ffmpeg work a player can provoke.
    ///
    /// The generation is detached (see `HlsCache::spawn_generation`), so a client
    /// that disconnects mid-request — which Safari's HLS loader does routinely —
    /// cannot cancel the work or skip the cache bookkeeping. Awaiting the returned
    /// `JoinHandle` is how this request reads the result; dropping it merely stops
    /// listening.
    ///
    /// Every failure carries a status: an empty body or a bare 404 would leave a
    /// player retrying or stalled with nothing to report.
    #[cfg(feature = "media-metadata")]
    async fn generate_remux_part<F>(
        cache: &Arc<mbr_core::video_transcode_cache::HlsCache>,
        key: mbr_core::video_transcode_cache::HlsCacheKey,
        generate: F,
    ) -> Result<Arc<Vec<u8>>, Box<Response<Body>>>
    where
        F: FnOnce() -> Result<Vec<u8>, mbr_core::video_transcode::TranscodeError> + Send + 'static,
    {
        use mbr_core::video_transcode_cache::{HLS_WAIT_TIMEOUT, HlsCache, HlsCacheStartResult};

        match cache.start_generation(key.clone()) {
            HlsCacheStartResult::Started(notify) => {
                let handle = HlsCache::spawn_generation(cache, key.clone(), notify, generate);
                match handle.await {
                    Ok(Ok(data)) => Ok(data),
                    Ok(Err(error)) => Err(Box::new(Self::build_remux_error_response(&error))),
                    // The detached task itself failed to finish; its guard has
                    // released the claim, so a retry can succeed.
                    Err(join_error) => {
                        tracing::warn!("remux generation task did not finish: {join_error}");
                        Err(Box::new(Self::build_remux_retry_response(
                            "generation did not complete",
                        )))
                    }
                }
            }
            HlsCacheStartResult::AlreadyInProgress(notify) => {
                match cache
                    .wait_for_completion(&key, notify, HLS_WAIT_TIMEOUT)
                    .await
                {
                    Some(data) => Ok(data),
                    // Not complete: either the producer recorded a failure, or
                    // the wait timed out / the claim was released. Distinguish
                    // them so the client is told something true.
                    None => Err(Box::new(Self::remux_incomplete_response(cache, &key))),
                }
            }
            HlsCacheStartResult::AlreadyComplete(data) => Ok(data),
            HlsCacheStartResult::PreviouslyFailed(message) => {
                tracing::debug!("previous remux generation failed: {message}");
                Err(Box::new(Self::build_remux_unprocessable_response(&message)))
            }
            // With caching off there is no entry to settle, but the work is still
            // detached so a disconnect cannot orphan a half-finished mux.
            HlsCacheStartResult::CacheDisabled => {
                let notify = Arc::new(tokio::sync::Notify::new());
                let handle = HlsCache::spawn_generation(cache, key, notify, generate);
                match handle.await {
                    Ok(Ok(data)) => Ok(data),
                    Ok(Err(error)) => Err(Box::new(Self::build_remux_error_response(&error))),
                    Err(join_error) => {
                        tracing::warn!("remux generation task did not finish: {join_error}");
                        Err(Box::new(Self::build_remux_retry_response(
                            "generation did not complete",
                        )))
                    }
                }
            }
        }
    }

    /// Explain why a waiter never saw completed content.
    ///
    /// A `Failed` entry means the producer got a real error worth reporting; the
    /// alternative (timed out, or the claim was released by an interrupted
    /// producer) is transient and retryable, so it must not be reported as a
    /// permanent failure.
    #[cfg(feature = "media-metadata")]
    fn remux_incomplete_response(
        cache: &mbr_core::video_transcode_cache::HlsCache,
        key: &mbr_core::video_transcode_cache::HlsCacheKey,
    ) -> Response<Body> {
        use mbr_core::video_transcode_cache::HlsCacheState;

        match cache.get_state(key) {
            Some(HlsCacheState::Failed(message)) => {
                Self::build_remux_unprocessable_response(&message)
            }
            _ => Self::build_remux_retry_response("generation is not available yet"),
        }
    }

    /// A permanent "this variant cannot be produced" answer.
    #[cfg(feature = "media-metadata")]
    fn build_remux_unprocessable_response(message: &str) -> Response<Body> {
        build_response_or_500(
            Response::builder()
                .status(StatusCode::UNPROCESSABLE_ENTITY)
                .header(header::CONTENT_TYPE, "text/plain; charset=utf-8")
                .body(Body::from(format!("Cannot serve this variant: {message}"))),
        )
    }

    /// A transient "try again" answer.
    ///
    /// `503` with `Retry-After: 1` rather than a 404, because the content may
    /// well exist on the next attempt and a player should be told to come back
    /// rather than treat the segment as missing.
    #[cfg(feature = "media-metadata")]
    fn build_remux_retry_response(reason: &str) -> Response<Body> {
        build_response_or_500(
            Response::builder()
                .status(StatusCode::SERVICE_UNAVAILABLE)
                .header(header::CONTENT_TYPE, "text/plain; charset=utf-8")
                .header(header::RETRY_AFTER, "1")
                .body(Body::from(format!("{reason}; please retry"))),
        )
    }

    /// Map a remux failure to an honest status code.
    ///
    /// An empty playlist or a silent 404 would make a player hang or retry
    /// forever, so every failure gets a status and a reason.
    #[cfg(feature = "media-metadata")]
    fn build_remux_error_response(
        error: &mbr_core::video_transcode::TranscodeError,
    ) -> Response<Body> {
        use mbr_core::video_transcode::TranscodeError;

        let status = match error {
            // Nothing to copy, or nothing a player could decode.
            TranscodeError::NoVideoStream { .. }
            | TranscodeError::NoKeyframeIndex
            | TranscodeError::UnsupportedFormat => StatusCode::UNPROCESSABLE_ENTITY,
            // The client asked for a segment that does not exist.
            TranscodeError::SegmentOutOfRange { .. } => StatusCode::NOT_FOUND,
            _ => StatusCode::INTERNAL_SERVER_ERROR,
        };

        tracing::warn!("remux failed ({status}): {error}");
        build_response_or_500(
            Response::builder()
                .status(status)
                .header(header::CONTENT_TYPE, "text/plain; charset=utf-8")
                .body(Body::from(error.to_string())),
        )
    }

    /// Try to serve the stream-copy (remux) HLS variant.
    ///
    /// Reachable **without** `--transcode`: a remux is a stream copy costing a
    /// tiny fraction of the 720p/480p re-encode, and it exists to recover a
    /// video the browser has already failed to play, so it does not warrant the
    /// same opt-in. Still server/GUI only — static builds never register this
    /// route.
    ///
    /// Returns `Some(Response)` when the path was a remux URL, `None` to fall
    /// through to the remaining handlers.
    #[cfg(feature = "media-metadata")]
    async fn try_serve_remux_content(path: &str, config: &ServerState) -> Option<Response<Body>> {
        use mbr_core::video_metadata_cache::cache_key_with_mtime;
        use mbr_core::video_remux::{
            RemuxPart, generate_remux_init, generate_remux_playlist, generate_remux_segment,
            parse_remux_request,
        };
        use mbr_core::video_transcode_cache::HlsCacheKey;

        let request = parse_remux_request(path)?;

        // Path-traversal protection, and the source of the mtime the cache key
        // is scoped to.
        let Some(video_file) = resolve_media_source_file(
            request.video_path,
            &config.base_dir,
            &config.static_folder,
            &config.mount_targets(),
        ) else {
            tracing::debug!("no video file for remux request: {}", request.video_path);
            return None;
        };

        let cache_key =
            HlsCacheKey::remux(cache_key_with_mtime(&video_file, "remux"), request.part);

        // Segment URIs in the playlist are relative to the playlist URL, so the
        // base name keeps the video's own extension.
        let base_name = std::path::Path::new(request.video_path)
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("video")
            .to_string();

        let part = request.part;
        let source = video_file.clone();
        let generate = move || match part {
            RemuxPart::Playlist => {
                generate_remux_playlist(&source, &base_name).map(String::into_bytes)
            }
            RemuxPart::Init => generate_remux_init(&source),
            RemuxPart::Segment(index) => generate_remux_segment(&source, index),
        };

        tracing::debug!("remux request for {:?}: {:?}", video_file, part);
        Some(
            match Self::generate_remux_part(&config.hls_cache, cache_key, generate).await {
                Ok(data) => Self::build_remux_response(part, data),
                Err(response) => *response,
            },
        )
    }

    /// Probes a video's resolution, memoized by path+mtime.
    ///
    /// The underlying `probe_video_resolution` demuxes the file, which is
    /// blocking work, so on a cache miss it runs on a blocking thread. The
    /// result is cached keyed by the file's mtime, so an unchanged file is never
    /// re-demuxed and an edited file is transparently re-probed (finding #17).
    #[cfg(feature = "media-metadata")]
    async fn probe_resolution_cached(
        video_file: &std::path::Path,
        config: &ServerState,
    ) -> Option<mbr_core::video_transcode::VideoResolution> {
        use mbr_core::video_metadata_cache::cache_key_with_mtime;
        use mbr_core::video_transcode::probe_video_resolution;

        let key = cache_key_with_mtime(video_file, "resolution");
        if let Some(res) = config.video_resolution_cache.pin().get(&key).cloned() {
            return Some(res);
        }

        let path = video_file.to_path_buf();
        let probed = tokio::task::spawn_blocking(move || probe_video_resolution(&path))
            .await
            .inspect_err(|e| tracing::warn!("resolution probe task failed: {e}"))
            .ok()?
            .ok()?;
        config
            .video_resolution_cache
            .pin()
            .insert(key, probed.clone());
        Some(probed)
    }

    /// Try to serve HLS content (playlist or segment) for transcoded video variants.
    ///
    /// Returns Some(Response) if the request was for HLS content and we
    /// successfully served it, None otherwise (fall through to other handlers).
    #[cfg(feature = "media-metadata")]
    async fn try_serve_hls_content(path: &str, config: &ServerState) -> Option<Response<Body>> {
        use mbr_core::video_transcode::{
            HlsRequest, TranscodeError, generate_hls_playlist, parse_hls_request, should_transcode,
            transcode_segment,
        };
        use mbr_core::video_transcode_cache::{
            HLS_WAIT_TIMEOUT, HlsCacheKey, HlsCacheStartResult, HlsCacheState,
        };

        // Helper to build error response for transcode errors
        fn build_transcode_error_response(error: &TranscodeError) -> Option<Response<Body>> {
            match error {
                TranscodeError::SourceTooSmall {
                    source_height,
                    target_height,
                } => Some(build_response_or_500(
                    Response::builder()
                        .status(StatusCode::UNPROCESSABLE_ENTITY)
                        .header(header::CONTENT_TYPE, "text/plain")
                        .body(Body::from(format!(
                            "Cannot transcode: source ({}p) not larger than target ({}p)",
                            source_height, target_height
                        ))),
                )),
                TranscodeError::SegmentOutOfRange {
                    segment_index,
                    video_duration,
                } => Some(build_response_or_500(
                    Response::builder()
                        .status(StatusCode::NOT_FOUND)
                        .header(header::CONTENT_TYPE, "text/plain")
                        .body(Body::from(format!(
                            "Segment {} is out of range (video duration: {:.1}s)",
                            segment_index, video_duration
                        ))),
                )),
                // For other errors, fall through to 404 (return None)
                _ => None,
            }
        }

        // Check if this is an HLS request
        let hls_request = parse_hls_request(path)?;

        // Extract the video path and target from the request
        let (video_path, target) = match &hls_request {
            HlsRequest::Playlist { video_path, target } => (video_path.clone(), *target),
            HlsRequest::Segment {
                video_path, target, ..
            } => (video_path.clone(), *target),
        };

        tracing::debug!("HLS request: {:?}", hls_request);

        // Resolve the original video file path with path traversal protection
        let Some(video_file) = resolve_media_source_file(
            &video_path,
            &config.base_dir,
            &config.static_folder,
            &config.mount_targets(),
        ) else {
            tracing::debug!("Original video file not found for HLS: {}", video_path);
            return None;
        };

        // Fast path (finding #17): if the requested playlist/segment is already
        // cached, serve it without probing the source. The blocking ffmpeg
        // demux in `probe_video_resolution` must not run on cache hits.
        let content_key = match &hls_request {
            HlsRequest::Playlist { .. } => HlsCacheKey::playlist(video_file.clone(), target),
            HlsRequest::Segment { segment_index, .. } => {
                HlsCacheKey::segment(video_file.clone(), target, *segment_index)
            }
        };
        if let Some(HlsCacheState::Complete(data)) = config.hls_cache.get_state(&content_key) {
            tracing::debug!("Serving cached HLS content (pre-probe fast path)");
            return Some(match hls_request {
                HlsRequest::Playlist { .. } => Self::build_hls_playlist_response(data),
                HlsRequest::Segment { .. } => Self::build_hls_segment_response(data),
            });
        }

        // Cache miss: probe the source to decide whether transcoding applies.
        // The probe demuxes the file (blocking), so it runs off the async worker
        // and its result is cached by path+mtime so repeated misses for an
        // unchanged file never re-demux (finding #17 + #16).
        let resolution = Self::probe_resolution_cached(&video_file, config).await?;
        if !should_transcode(resolution.height, target) {
            tracing::debug!(
                "Video already at or below target resolution: {}x{} <= {}",
                resolution.width,
                resolution.height,
                target.height()
            );
            // Return 422 instead of None (404) with helpful message
            return Some(build_response_or_500(
                Response::builder()
                    .status(StatusCode::UNPROCESSABLE_ENTITY)
                    .header(header::CONTENT_TYPE, "text/plain")
                    .body(Body::from(format!(
                        "Cannot transcode: source ({}p) not larger than target ({}p)",
                        resolution.height,
                        target.height()
                    ))),
            ));
        }

        match hls_request {
            HlsRequest::Playlist { .. } => {
                // Generate or serve cached playlist
                let cache_key = HlsCacheKey::playlist(video_file.clone(), target);

                // Extract base name for playlist URLs
                let base_name = std::path::Path::new(&video_path)
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or("video");

                match config.hls_cache.start_generation(cache_key.clone()) {
                    HlsCacheStartResult::Started(notify) => {
                        tracing::debug!("Generating HLS playlist for {:?}", video_file);

                        // Guard the claimed slot: if this future is dropped at
                        // the await below (client disconnect) or the worker
                        // panics, the guard records a failure so the key is not
                        // stuck `InProgress` forever.
                        let mut slot = HlsGenerationSlot::new(
                            &config.hls_cache,
                            cache_key.clone(),
                            Arc::clone(&notify),
                        );

                        let video_file_clone = video_file.clone();
                        let base_name = base_name.to_string();
                        let result = tokio::task::spawn_blocking(move || {
                            generate_hls_playlist(&video_file_clone, target, &base_name)
                        })
                        .await;

                        match result {
                            Ok(Ok(playlist)) => {
                                config
                                    .hls_cache
                                    .complete_generation(cache_key.clone(), playlist.into_bytes());
                                slot.settled();
                                notify.notify_waiters();

                                if let Some(HlsCacheState::Complete(data)) =
                                    config.hls_cache.get_state(&cache_key)
                                {
                                    return Some(Self::build_hls_playlist_response(data));
                                }
                            }
                            Ok(Err(e)) => {
                                tracing::warn!("Playlist generation failed: {}", e);
                                config.hls_cache.fail_generation(cache_key, &e);
                                slot.settled();
                                notify.notify_waiters();
                                // Return meaningful error response for known error types
                                if let Some(response) = build_transcode_error_response(&e) {
                                    return Some(response);
                                }
                                return None;
                            }
                            Err(e) => {
                                // `slot` releases the wedged entry on the way out.
                                tracing::warn!("Playlist generation task panicked: {}", e);
                                return None;
                            }
                        }
                    }
                    HlsCacheStartResult::AlreadyInProgress(notify) => {
                        tracing::debug!("Waiting for in-progress playlist generation");
                        match config
                            .hls_cache
                            .wait_for_completion(&cache_key, notify, HLS_WAIT_TIMEOUT)
                            .await
                        {
                            Some(data) => return Some(Self::build_hls_playlist_response(data)),
                            None => return None,
                        }
                    }
                    HlsCacheStartResult::AlreadyComplete(data) => {
                        tracing::debug!("Serving cached playlist");
                        return Some(Self::build_hls_playlist_response(data));
                    }
                    HlsCacheStartResult::PreviouslyFailed(msg) => {
                        tracing::debug!("Previous playlist generation failed: {}", msg);
                        // Return 422 with cached error message instead of None (404)
                        return Some(build_response_or_500(
                            Response::builder()
                                .status(StatusCode::UNPROCESSABLE_ENTITY)
                                .header(header::CONTENT_TYPE, "text/plain")
                                .body(Body::from(format!("Transcode failed: {}", msg))),
                        ));
                    }
                    HlsCacheStartResult::CacheDisabled => {
                        // Generate without caching
                        let video_file_clone = video_file.clone();
                        let base_name = base_name.to_string();
                        let result = tokio::task::spawn_blocking(move || {
                            generate_hls_playlist(&video_file_clone, target, &base_name)
                        })
                        .await;

                        match result {
                            Ok(Ok(playlist)) => {
                                return Some(Self::build_hls_playlist_response(Arc::new(
                                    playlist.into_bytes(),
                                )));
                            }
                            Ok(Err(e)) => {
                                tracing::warn!("Playlist generation failed: {}", e);
                                // Return meaningful error response for known error types
                                if let Some(response) = build_transcode_error_response(&e) {
                                    return Some(response);
                                }
                                return None;
                            }
                            Err(e) => {
                                tracing::warn!("Playlist generation task panicked: {}", e);
                                return None;
                            }
                        }
                    }
                }
            }
            HlsRequest::Segment { segment_index, .. } => {
                // Generate or serve cached segment
                let cache_key = HlsCacheKey::segment(video_file.clone(), target, segment_index);

                match config.hls_cache.start_generation(cache_key.clone()) {
                    HlsCacheStartResult::Started(notify) => {
                        tracing::info!(
                            "Transcoding segment {} for {:?} @ {:?}",
                            segment_index,
                            video_file,
                            target
                        );

                        // See the playlist arm: the guard frees the claimed
                        // slot if this future is cancelled mid-transcode or the
                        // worker panics.
                        let mut slot = HlsGenerationSlot::new(
                            &config.hls_cache,
                            cache_key.clone(),
                            Arc::clone(&notify),
                        );

                        let video_file_clone = video_file.clone();
                        let result = tokio::task::spawn_blocking(move || {
                            transcode_segment(&video_file_clone, target, segment_index)
                        })
                        .await;

                        match result {
                            Ok(Ok(data)) => {
                                config
                                    .hls_cache
                                    .complete_generation(cache_key.clone(), data);
                                slot.settled();
                                notify.notify_waiters();

                                if let Some(HlsCacheState::Complete(data)) =
                                    config.hls_cache.get_state(&cache_key)
                                {
                                    return Some(Self::build_hls_segment_response(data));
                                }
                            }
                            Ok(Err(e)) => {
                                tracing::warn!("Segment transcode failed: {}", e);
                                config.hls_cache.fail_generation(cache_key, &e);
                                slot.settled();
                                notify.notify_waiters();
                                // Return meaningful error response for known error types
                                if let Some(response) = build_transcode_error_response(&e) {
                                    return Some(response);
                                }
                                return None;
                            }
                            Err(e) => {
                                // `slot` releases the wedged entry on the way out.
                                tracing::warn!("Segment transcode task panicked: {}", e);
                                return None;
                            }
                        }
                    }
                    HlsCacheStartResult::AlreadyInProgress(notify) => {
                        tracing::debug!("Waiting for in-progress segment transcode");
                        match config
                            .hls_cache
                            .wait_for_completion(&cache_key, notify, HLS_WAIT_TIMEOUT)
                            .await
                        {
                            Some(data) => return Some(Self::build_hls_segment_response(data)),
                            None => return None,
                        }
                    }
                    HlsCacheStartResult::AlreadyComplete(data) => {
                        tracing::debug!("Serving cached segment");
                        return Some(Self::build_hls_segment_response(data));
                    }
                    HlsCacheStartResult::PreviouslyFailed(msg) => {
                        tracing::debug!("Previous segment transcode failed: {}", msg);
                        // Return 422 with cached error message instead of None (404)
                        return Some(build_response_or_500(
                            Response::builder()
                                .status(StatusCode::UNPROCESSABLE_ENTITY)
                                .header(header::CONTENT_TYPE, "text/plain")
                                .body(Body::from(format!("Transcode failed: {}", msg))),
                        ));
                    }
                    HlsCacheStartResult::CacheDisabled => {
                        // Transcode without caching (not recommended for segments)
                        let video_file_clone = video_file.clone();
                        let result = tokio::task::spawn_blocking(move || {
                            transcode_segment(&video_file_clone, target, segment_index)
                        })
                        .await;

                        match result {
                            Ok(Ok(data)) => {
                                return Some(Self::build_hls_segment_response(Arc::new(data)));
                            }
                            Ok(Err(e)) => {
                                tracing::warn!("Segment transcode failed: {}", e);
                                // Return meaningful error response for known error types
                                if let Some(response) = build_transcode_error_response(&e) {
                                    return Some(response);
                                }
                                return None;
                            }
                            Err(e) => {
                                tracing::warn!("Segment transcode task panicked: {}", e);
                                return None;
                            }
                        }
                    }
                }
            }
        }

        None
    }

    /// `edit_enabled` is the per-request value from [`Self::page_edit_enabled`],
    /// not `config.edit_enabled`.
    /// The modification time (Unix seconds) of the file behind an index key,
    /// stat'ed through the vault on a blocking thread.
    async fn modified_secs(config: &ServerState, path: &Path) -> Option<u64> {
        let vault = Arc::clone(config.repo.vault());
        let source = vault.vault_path(path).ok()?;
        tokio::task::spawn_blocking(move || vault.stat(&source))
            .await
            .ok()?
            .ok()??
            .modified
            .duration_since(std::time::UNIX_EPOCH)
            .ok()
            .map(|d| d.as_secs())
    }

    /// Indexes the note about to be rendered when the index recorded it as not
    /// downloaded and its bytes have arrived ([`Repo::diff_arrived`]), so the
    /// page and the `site.json` its scripts read next carry its frontmatter:
    /// its relationships (the contact card's rows and the relationship
    /// charts, which render nothing for a note with none), title, type and
    /// tags. Without it a note that was in the cloud at scan time — most of an
    /// iCloud vault on iOS — was indexed by name alone until the app's next
    /// refresh. A no-op without change tracking (the desktop: one branch).
    async fn index_note_if_arrived(md_path: &Path, config: &ServerState) {
        if !config.repo.tracks_changes() {
            return;
        }
        let repo = Arc::clone(&config.repo);
        let key = md_path.to_path_buf();
        let diff = tokio::task::spawn_blocking(move || repo.diff_arrived(&key))
            .await
            .unwrap_or_default();
        if diff.is_empty() {
            return;
        }
        tracing::debug!("indexing {} (downloaded since the scan)", md_path.display());
        let root = config.repo.vault().root().to_path_buf();
        config
            .changes
            .apply(diff.events(&root), ChangeSource::Diff)
            .await;
        config.repo.record_file_stamps(&diff);
    }

    /// Renders a note through its page template (`requested`: the
    /// frontmatter value, or why it is not usable).
    ///
    /// A template — or a sibling the render names — that the vault reports
    /// not downloaded (iCloud on iOS) is requested from the provider and the
    /// whole resolve + render retried every [`MBR_ASSET_DOWNLOAD_POLL`] for up
    /// to [`MBR_ASSET_DOWNLOAD_WAIT`], the wait `/.mbr/*` overrides and edit
    /// reads get; still missing, the answer is the "Downloading" page
    /// ([`PageTemplateRender::Downloading`]), logged at DEBUG, whose
    /// `Refresh` retries the load. Siblings the template never uses are never
    /// requested: core reports one only once a render error names it.
    ///
    /// Free on the desktop: `LocalVault` answers `availability` without I/O
    /// and never fails a read `NotDownloaded`, so the first attempt is the
    /// only one.
    async fn render_with_page_template(
        config: &ServerState,
        md_path: &Path,
        requested: Result<String, mbr_core::page_template::PageTemplateError>,
        html: &str,
        frontmatter: markdown::SimpleMetadata,
        extra_context: std::collections::HashMap<String, serde_json::Value>,
    ) -> PageTemplateRender {
        let requested = match requested {
            Ok(requested) => requested,
            Err(e) => return PageTemplateRender::Failed(e),
        };
        let deadline = Instant::now() + MBR_ASSET_DOWNLOAD_WAIT;
        let mut asked: HashSet<mbr_core::vault::VaultPath> = HashSet::new();
        loop {
            let attempt = match Self::load_page_template(config, md_path, &requested).await {
                Ok(template) => config.templates.render_page_template(
                    &template,
                    html,
                    frontmatter.clone(),
                    extra_context.clone(),
                ),
                Err(e) => Err(e),
            };
            let missing = match attempt {
                Ok(html) => return PageTemplateRender::Html(html),
                Err(e) => match e.not_downloaded_files() {
                    Some(files) => files.to_vec(),
                    None => return PageTemplateRender::Failed(e),
                },
            };
            let new: Vec<_> = missing
                .into_iter()
                .filter(|file| asked.insert(file.clone()))
                .collect();
            if !new.is_empty() {
                config.repo.vault().request_download(&new);
                continue; // a provider with the bytes at hand has them now
            }
            if Instant::now() >= deadline {
                tracing::debug!(
                    "page template of {} not downloaded after {}ms; asking for a retry",
                    md_path.display(),
                    MBR_ASSET_DOWNLOAD_WAIT.as_millis()
                );
                return PageTemplateRender::Downloading;
            }
            tokio::time::sleep(MBR_ASSET_DOWNLOAD_POLL).await;
        }
    }

    /// Locates and reads the page template a note asks for
    /// ([`mbr_core::page_template::resolve_page_template`]) on the blocking
    /// pool.
    async fn load_page_template(
        config: &ServerState,
        md_path: &Path,
        requested: &str,
    ) -> Result<mbr_core::page_template::PageTemplate, mbr_core::page_template::PageTemplateError>
    {
        use mbr_core::page_template::PageTemplateError;
        let requested = requested.to_string();
        let repo = Arc::clone(&config.repo);
        let key = md_path.to_path_buf();
        tokio::task::spawn_blocking(move || {
            let vault = repo.vault();
            let note = vault
                .vault_path(&key)
                .map_err(|_| PageTemplateError::OutsideRoot {
                    template: requested.clone(),
                })?;
            mbr_core::page_template::resolve_page_template(
                vault.as_ref(),
                &note,
                &requested,
                repo.exempt_hidden_dirs(),
            )
        })
        .await
        .unwrap_or_else(|e| {
            Err(PageTemplateError::Render {
                template: String::new(),
                message: format!("the template task failed: {e}"),
            })
        })
    }

    /// The page a note gets when its page template cannot be used: the
    /// error template, `500`, naming the note and the problem (escaped by
    /// the template). `500` for a missing template too, not `404`: the page
    /// the reader asked for exists, and it is the note's own configuration
    /// that failed — a `404` would send them looking for the wrong thing.
    fn page_template_error_page(
        config: &ServerState,
        md_path: &Path,
        error: &mbr_core::page_template::PageTemplateError,
    ) -> Response<Body> {
        let note = pathdiff::diff_paths(md_path, &config.base_dir)
            .map(|relative| mbr_core::url_path::path_to_url(&relative))
            .unwrap_or_else(|| md_path.display().to_string());
        tracing::warn!(
            "Page template of {note}: {}",
            mbr_core::templates::error_summary(&error.to_string())
        );
        let current_url = mbr_core::repo::build_markdown_url_path(
            md_path,
            config
                .canonical_base_dir
                .as_deref()
                .unwrap_or(config.base_dir.as_path()),
            &config.index_file,
        );
        Self::render_error_page(
            config,
            StatusCode::INTERNAL_SERVER_ERROR,
            "Page template error",
            Some(&format!("{note}: {error}")),
            &current_url,
        )
    }

    async fn markdown_to_html(
        md_path: &Path,
        config: &ServerState,
        edit_enabled: bool,
    ) -> Result<Response<Body>, MbrError> {
        Self::index_note_if_arrived(md_path, config).await;
        let root_path = config.base_dir.as_path();

        // Determine if this is an index file (which doesn't need ../ prefix for links)
        let is_index_file = md_path
            .file_name()
            .and_then(|f| f.to_str())
            .is_some_and(|f| f == config.index_file);

        let link_transform_config = LinkTransformConfig {
            markdown_extensions: config.markdown_extensions.clone(),
            index_file: config.index_file.clone(),
            is_index_file,
            url_depth: None,
            current_page_url: mbr_core::repo::build_markdown_url_path(
                md_path,
                root_path,
                &config.index_file,
            ),
            // The page a reader is actually looking at: extension-less
            // markdown targets must come out with the trailing slash their
            // canonical URL has, or every relative link on the page they lead
            // to resolves one directory too high.
            directory_url_probe: Some(mbr_core::link_transform::filesystem_directory_url_probe(
                owned_resolver_config(config),
            )),
            outside_links: Some(config.outside_links.clone()),
        };

        // Kept for resolving the page's outbound links (the link cache
        // below); the render consumes its own copy.
        let page_links_config = link_transform_config.clone();

        // Transcoding is only available with media-metadata feature
        #[cfg(feature = "media-metadata")]
        let transcode_enabled = config.transcode_enabled;
        #[cfg(not(feature = "media-metadata"))]
        let transcode_enabled = false;

        let valid_tag_sources = mbr_core::config::tag_sources_to_set(&config.tag_sources);
        // Read here rather than inside the render so the page can carry the
        // fingerprint of exactly the bytes it was rendered from: every line
        // number on it (`data-mbr-line`, `mbr-task-N`) is relative to them.
        let source = markdown::read_source_fingerprinted(
            Arc::clone(config.repo.vault()),
            md_path.to_path_buf(),
        )
        .await
        .inspect_err(|e| {
            log_render_failure("Error rendering markdown", e, is_not_downloaded_markdown(e))
        })?;
        let render_result = markdown::render_text_with_cache(
            &source.text,
            md_path,
            markdown::RenderOptions {
                root_path,
                oembed_timeout_ms: config.oembed_timeout_ms,
                link_transform_config,
                oembed_cache: Some(config.oembed_cache.clone()),
                server_mode: true,
                transcode_enabled,
                valid_tag_sources,
                // The one place the feature is ever on: the real page render.
                // Editing alone still numbers `<dt>`s, for flashcard reviews.
                review: markdown::ReviewLines::for_server(
                    config.review_enabled,
                    config.edit_enabled,
                ),
                mark_incomplete: config.mark_incomplete,
                incomplete_markers: &config.incomplete_markers,
                wikilink_index: Some(config.repo.wikilink_index.clone()),
                math_fences: true,
                data_fences: true,
                raw_html: config.raw_html,
                fences: config.fences.clone(),
            },
        )
        .await
        .inspect_err(|e| {
            log_render_failure("Error rendering markdown", e, is_not_downloaded_markdown(e))
        })?;
        let mut frontmatter = render_result.frontmatter;
        let headings = render_result.headings;
        let inner_html_output = render_result.html;
        let outbound_links = render_result.outbound_links;
        let has_h1 = render_result.has_h1;
        let word_count = render_result.word_count;
        let contact = render_result.contact;
        let slides = render_result.slides;
        let frontmatter_value = render_result.frontmatter_value;
        // Re-checked against the repository: the render could only assume the
        // targets exist. A few path-resolver lookups, and none for the
        // overwhelming majority of notes, which have no frontmatter links.
        let mut frontmatter_links = render_result.frontmatter_links;
        if !frontmatter_links.is_empty() {
            mbr_core::frontmatter_links::check_targets(
                &mut frontmatter_links,
                &config.repo.link_lookup(),
            );
        }
        let readability_counts = mbr_core::readability::ReadabilityCounts {
            words: render_result.word_count,
            sentences: render_result.sentence_count,
            syllables: render_result.syllable_count,
        };
        let readability_scores = mbr_core::readability::scores(&readability_counts);
        // The note's own page template (`template:`), resolved and rendered
        // in place of `index.html` below. Notes without one pay a map lookup.
        let page_template = mbr_core::page_template::requested_template_unless_disabled(
            &frontmatter,
            &config.page_templates_disabled_for,
        )
        .map(|requested| requested.map(str::to_string));
        // Use relative path for markdown_source so live reload can match it.
        // `path_to_url` keeps it `/`-separated: the editor splits this value on
        // `/` to build the raw/save URLs and to derive the note's folder for
        // image uploads, so a Windows `docs\guide.md` would collapse to a single
        // segment and drop uploads into the repo root.
        let relative_md_path =
            pathdiff::diff_paths(md_path, root_path).unwrap_or_else(|| md_path.to_path_buf());
        frontmatter.insert(
            "markdown_source".into(),
            mbr_core::url_path::path_to_url(&relative_md_path).into(),
        );
        // The version of `markdown_source` this page shows. In-place writes
        // from the page send it back as `base_hash`, so a note changed
        // elsewhere since the render answers 409 instead of having a line the
        // page never saw patched (`task-toggle.ts`).
        frontmatter.insert("markdown_source_hash".into(), source.hash.into());
        // Indicate server mode for frontend search functionality
        frontmatter.insert("server_mode".into(), "true".into());
        // Indicate GUI mode for native window detection
        frontmatter.insert(
            "gui_mode".into(),
            if config.gui_mode { "true" } else { "" }.into(),
        );

        // Compute breadcrumbs based on the URL path, not the file path
        // For a file like docs/guide.md, the URL is /docs/guide/ so breadcrumbs should include docs
        let url_path_buf = if is_index_file {
            // index.md -> use parent directory path
            // e.g., docs/index.md -> /docs/ -> breadcrumbs path is "docs"
            relative_md_path
                .parent()
                .unwrap_or(Path::new(""))
                .to_path_buf()
        } else {
            // regular.md -> use parent + file stem
            // e.g., docs/guide.md -> /docs/guide/ -> breadcrumbs path is "docs/guide"
            let parent = relative_md_path.parent().unwrap_or(Path::new(""));
            let stem = relative_md_path
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("");
            parent.join(stem)
        };

        // This page's canonical URL. Built with `path_to_url` rather than
        // `display()`: on Windows the latter yields `/docs\guide/`, which never
        // matches the `/docs/guide/` key the links.json request handler looks
        // up, making the link cache a permanent miss. (The `replace` collapses
        // the `//` produced when the path is empty, i.e. the root index.)
        let current_url =
            format!("/{}/", mbr_core::url_path::path_to_url(&url_path_buf)).replace("//", "/");

        // Cache outbound links for links.json endpoint if link tracking is
        // enabled. An empty list is cached too: skipping the insert would leave
        // a page that just lost its last link serving its stale pre-edit entry
        // (`LinkCache` has no TTL and nothing else overwrites it).
        if config.link_tracking {
            // Resolve to site-absolute page URLs before caching, against the
            // same URL the cache is keyed by.
            let resolved_links = resolve_outbound_links(
                outbound_links,
                &LinkTransformConfig {
                    current_page_url: current_url.clone(),
                    ..page_links_config
                },
            );
            config
                .link_cache
                .insert(current_url.clone(), resolved_links);
        }

        // Get modified date from file metadata, through the vault on a
        // blocking thread (blocking fs work stays off the executor). Also the
        // page's Last-Modified below.
        let modified_secs = Self::modified_secs(config, md_path).await;

        // Compute prev/next sibling pages for navigation (reuses `current_url`
        // computed above).
        let parent_dir = relative_md_path.parent().unwrap_or(Path::new(""));

        // Get sibling markdown files in the same directory. The sorted list is
        // memoized per parent directory so we avoid an O(repo) scan on every
        // render; the cache is cleared whenever files change.
        let siblings: Arc<Vec<serde_json::Value>> = cached_dir_files(config, parent_dir);

        // Periodic-note navigation (`_calendar_nav.html`), for a periodic note.
        let calendar_nav = config.calendar_nav(md_path, &relative_md_path);

        // Build the extra context (navigation, TOC, readability, chrome) via
        // the shared builder; server mode uses absolute URLs.
        let mut extra_context = page_context::markdown_extra_context(
            &page_context::MarkdownPageParams {
                breadcrumb_path: &url_path_buf,
                headings: &headings,
                has_h1,
                word_count,
                readability: &readability_scores,
                file_path: &relative_md_path.to_string_lossy(),
                modified_secs,
                current_url: &current_url,
                siblings: &siblings,
                slides: slides.as_ref().map(|s| &s.settings),
                calendar_nav: calendar_nav.as_ref(),
                frontmatter: Some(&frontmatter_value),
                frontmatter_links: Some(&frontmatter_links),
            },
            &page_context::MarkdownContextOptions {
                tag_sources: &config.tag_sources,
                sidebar_style: &config.sidebar_style,
                sidebar_max_items: config.sidebar_max_items,
                graph_depth: config.graph_depth,
                flashcards_concentric_threshold: config.flashcards_concentric_threshold,
                flashcards_progress_indicators: config.flashcards_progress_indicators,
                tasks_enabled: config.tasks_enabled,
                review_enabled: config.review_enabled,
                tasks_default_include: config.tasks_default_include,
                title_prefix: &config.title_prefix,
                title_suffix: &config.title_suffix,
                root_dir: Some(&config.base_dir),
                slides: &config.slides,
                calendar: &config.calendar,
            },
            &page_context::UrlMode::Absolute,
        );
        // Whether this page may edit (drives the edit button, task checkboxes and
        // flashcard reviews): off when the request's Host would be refused.
        // A template variable, not a frontmatter entry: frontmatter is
        // serialized into `window.frontmatter`, where the info panel lists every
        // key as note metadata ("Edit enabled: true"). The page reads the flag
        // from `window.__MBR_CONFIG__.editEnabled` (`_head.html`).
        extra_context.insert(
            "edit_enabled".to_string(),
            serde_json::Value::Bool(edit_enabled),
        );
        // The "Update charts and tables" button of a Ledgeline report. Always
        // inserted, `false` included: a frontmatter key of the same name would
        // otherwise become the variable.
        extra_context.insert(
            "report_update".to_string(),
            serde_json::Value::Bool(
                config.gui_mode && edit_enabled && config.report_updates.offered(),
            ),
        );
        // Where the note is on disk, for the info panel's File row — GUI only:
        // a served page must never tell its readers the host's filesystem
        // layout. `md_path` is the index key, i.e. under the canonical root.
        if config.gui_mode {
            extra_context.insert(
                "file_location".to_string(),
                file_location_json(md_path, REVEAL_IN_FILE_MANAGER),
            );
        }
        if contact.is_some() {
            let relationships = if config.relationship_tracking {
                config.repo.relationship_index.get(&current_url)
            } else {
                Vec::new()
            };
            // A hash hit once the inbound index is built; until then (and with
            // link tracking off) the card falls back to the lazy chip.
            let backlinks = (config.link_tracking && config.inbound_index.is_ready())
                .then(|| config.inbound_index.source_count(&current_url));
            page_context::insert_contact(
                &mut extra_context,
                contact,
                &relationships,
                config.repo.relationship_index.registry(),
                backlinks,
                &page_context::UrlMode::Absolute,
            );
        }

        let full_html_output = match page_template {
            Some(requested) => match Self::render_with_page_template(
                config,
                md_path,
                requested,
                &inner_html_output,
                frontmatter,
                extra_context,
            )
            .await
            {
                PageTemplateRender::Html(html) => html,
                PageTemplateRender::Failed(e) => {
                    return Ok(Self::page_template_error_page(config, md_path, &e));
                }
                PageTemplateRender::Downloading => {
                    return Ok(Self::not_downloaded_page(
                        config,
                        current_url.trim_start_matches('/'),
                        md_path,
                    ));
                }
            },
            None => config
                .templates
                .render_markdown(&inner_html_output, frontmatter, extra_context)
                .inspect_err(|e| tracing::error!("Error rendering template: {e}"))?,
        };
        tracing::debug!("generated the html");

        // Generate ETag from rendered content
        let etag = generate_etag(full_html_output.as_bytes());

        // Last-Modified from the same stat as `modified_secs`.
        let last_modified = modified_secs.and_then(generate_last_modified);

        let mut builder = Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "text/html; charset=utf-8")
            .header(header::CACHE_CONTROL, CACHE_CONTROL_NO_CACHE)
            .header(header::ETAG, etag);

        if let Some(lm) = last_modified {
            builder = builder.header(header::LAST_MODIFIED, lm);
        }

        builder
            .body(Body::from(full_html_output))
            .map_err(MbrError::from)
    }

    /// Scans `dir_path` from disk to produce a directory listing's files and
    /// subdirectories.
    ///
    /// Only used before the background scan finishes — see
    /// [`Self::directory_to_html`]. Scanning is blocking filesystem work (and
    /// re-parses the YAML frontmatter of every file in the directory), so it
    /// runs on a blocking thread. All captured data is owned/`Send`.
    async fn scan_directory_children(
        dir_path: &Path,
        relative_path: &Path,
        config: &ServerState,
    ) -> Result<(Vec<serde_json::Value>, Vec<serde_json::Value>), MbrError> {
        let dir_path = dir_path.to_path_buf();
        let relative_path = relative_path.to_path_buf();
        let static_folder = config.static_folder.clone();
        let markdown_extensions = config.markdown_extensions.clone();
        let ignore_dirs = config.ignore_dirs.clone();
        let ignore_globs = config.ignore_globs.clone();
        let index_file = config.index_file.clone();
        let tag_sources = config.tag_sources.clone();
        let relationship_types = config.relationship_types.clone();
        let sort = config.sort.clone();

        let vault = Arc::clone(config.repo.vault());
        let static_vault = config.repo.static_vault().cloned();

        let scan_result = tokio::task::spawn_blocking(move || {
            // Create a temporary repo instance, over the server's own vault, to
            // scan this directory
            let temp_repo = Repo::init_with_vault(
                Arc::clone(&vault),
                static_folder,
                &markdown_extensions,
                &ignore_dirs,
                &ignore_globs,
                index_file.clone(),
                &tag_sources,
                &relationship_types,
            )
            .with_static_vault(static_vault);

            // Scan this directory only (non-recursive). `dir_path` is the
            // resolver's key, so its vault path needs no relativizing against a
            // possibly non-canonical configured root.
            let folder = match vault.vault_path(&dir_path) {
                Ok(folder) => folder,
                Err(_) => VaultPath::from_relative_native(&relative_path).unwrap_or_default(),
            };
            temp_repo.scan_vault_folder(&folder).inspect_err(|e| {
                tracing::error!("Error scanning directory: {e}");
            })?;

            // Extract markdown files and transform to JSON using helper
            let mut files: Vec<serde_json::Value> = temp_repo
                .markdown_files
                .pin()
                .iter()
                .map(|(_, file_info)| markdown_file_to_json(file_info))
                .collect();

            // Sort files using configurable sort order
            sort_files(&mut files, &sort);

            // Extract subdirectories. This scan is non-recursive, so a
            // subfolder's index note is not in `temp_repo`; its frontmatter
            // (for the sort title) is read straight from disk — one 8 KB read
            // per subfolder, on the pre-scan path only.
            let mut subdirs: Vec<serde_json::Value> = temp_repo
                .queued_folders
                .pin()
                .iter()
                .filter_map(|(abs_path, queued)| {
                    // Only include immediate children
                    let parent = abs_path.parent()?;
                    if parent == dir_path.as_path() {
                        let name = abs_path.file_name()?.to_str()?.to_string();
                        let mut url_path = queued.path.as_str().to_string();
                        if !url_path.starts_with('/') {
                            url_path = "/".to_string() + &url_path;
                        }
                        if !url_path.ends_with('/') {
                            url_path.push('/');
                        }
                        let index_fm = queued
                            .path
                            .join(&index_file)
                            .ok()
                            .filter(|p| vault.is_file(p))
                            .and_then(|p| {
                                markdown::extract_metadata_from_vault(vault.as_ref(), &p).ok()
                            })
                            .map(|m| m.metadata);
                        Some(mbr_core::sorting::folder_entry(
                            &name,
                            url_path,
                            index_fm.as_ref(),
                        ))
                    } else {
                        None
                    }
                })
                .collect();
            mbr_core::sorting::sort_folders(&mut subdirs, &sort);

            Ok::<_, mbr_core::errors::RepoError>((files, subdirs))
        })
        .await;

        match scan_result {
            Ok(Ok(pair)) => Ok(pair),
            Ok(Err(e)) => Err(e.into()),
            Err(e) => {
                tracing::error!("directory scan task failed: {e}");
                Err(e.into())
            }
        }
    }

    /// `edit_enabled` is the per-request value from [`Self::page_edit_enabled`]:
    /// a listing carries `<mbr-editor>` too (its "New note" entry point), so it
    /// must advertise editing exactly when a markdown page here would.
    async fn directory_to_html(
        dir_path: &Path,
        templates: &mbr_core::templates::Templates,
        root_path: &Path,
        config: &ServerState,
        edit_enabled: bool,
    ) -> Result<Response<Body>, MbrError> {
        use serde_json::json;

        // Calculate relative path from root
        let relative_path = pathdiff::diff_paths(dir_path, root_path)
            .unwrap_or_else(|| std::path::PathBuf::from("."));

        // Serve the listing from the in-memory repository index, memoized per
        // directory. The previous implementation built a throwaway `Repo` and
        // re-parsed the YAML frontmatter of every file in the directory on
        // *every* request — data already resident in `repo.markdown_files`.
        // While the initial scan is still running that index is incomplete, so
        // a per-request disk scan remains the fallback.
        // The memoized lists are shared between requests, so this page takes its
        // own copy to hand to the template engine.
        let (files, subdirs) = if config.repo.is_scan_complete() {
            let dir_key = listing_dir_key(&relative_path);
            (
                cached_dir_files(config, &dir_key).as_ref().clone(),
                cached_dir_subdirs(config, &dir_key, root_path)
                    .as_ref()
                    .clone(),
            )
        } else {
            Self::scan_directory_children(dir_path, &relative_path, config).await?
        };

        // Use helper functions for navigation elements
        let breadcrumbs = generate_breadcrumbs(&relative_path);
        let breadcrumbs_json = page_context::breadcrumbs_to_json(&breadcrumbs, &UrlMode::Absolute);

        let current_dir_name = get_current_dir_name(&relative_path);
        let parent_path = get_parent_path(&relative_path);

        // Build context
        let mut context = std::collections::HashMap::new();
        // `Value::Array`, not `json!`: the lists are already `Value`s, and the
        // macro would deep-clone every entry a second time.
        context.insert("files".to_string(), serde_json::Value::Array(files));
        context.insert("subdirs".to_string(), serde_json::Value::Array(subdirs));
        context.insert("breadcrumbs".to_string(), json!(breadcrumbs_json));
        context.insert("current_dir_name".to_string(), json!(current_dir_name));
        context.insert(
            "current_path".to_string(),
            json!(relative_path.to_string_lossy()),
        );
        if let Some(parent) = parent_path {
            context.insert("parent_path".to_string(), json!(parent));
        }

        // Add full config to template context
        context.insert(
            "config".to_string(),
            json!({
                "static_folder": config.static_folder,
                "markdown_extensions": config.markdown_extensions,
                "index_file": config.index_file,
                "oembed_timeout_ms": config.oembed_timeout_ms,
            }),
        );

        // Pass tag_sources configuration for frontend (consistent with markdown pages)
        context.insert(
            "tag_sources".to_string(),
            json!(page_context::tag_sources_json(&config.tag_sources)),
        );

        // Mode flags, sidebar navigation configuration, and title affixes
        page_context::insert_page_chrome(
            &mut context,
            &PageChrome {
                mode: ModeFlags::Server {
                    gui_mode: Some(config.gui_mode),
                    mbr_base: false,
                },
                sidebar_style: &config.sidebar_style,
                sidebar_max_items: config.sidebar_max_items,
                graph_depth: config.graph_depth,
                tasks_enabled: config.tasks_enabled,
                review_enabled: config.review_enabled,
                tasks_default_include: config.tasks_default_include,
                title_affixes: Some((&config.title_prefix, &config.title_suffix)),
                root_dir: Some(&config.base_dir),
                calendar: &config.calendar,
            },
        );

        // Detect if we're at the root directory
        let is_root =
            relative_path.as_os_str().is_empty() || relative_path == std::path::Path::new(".");

        // Add is_home to context for template conditional rendering
        context.insert("is_home".to_string(), json!(is_root));
        // Drives `window.__MBR_CONFIG__.editEnabled` and the nav's
        // `<mbr-editor>`, which on a listing offers "New note" here. Off when the
        // request's Host would be refused, as on a markdown page.
        context.insert("edit_enabled".to_string(), json!(edit_enabled));

        let full_html_output = if is_root {
            templates
                .render_home(context)
                .inspect_err(|e| tracing::error!("Error rendering home template: {e}"))?
        } else {
            templates
                .render_section(context)
                .inspect_err(|e| tracing::error!("Error rendering section template: {e}"))?
        };

        tracing::debug!("generated directory listing html");

        // Generate ETag from rendered content
        let etag = generate_etag(full_html_output.as_bytes());

        // Directory listings are dynamic - use no-store to always fetch fresh
        Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "text/html; charset=utf-8")
            .header(header::CACHE_CONTROL, CACHE_CONTROL_NO_STORE)
            .header(header::ETAG, etag)
            .body(Body::from(full_html_output))
            .map_err(MbrError::from)
    }

    /// Renders a tag page showing all pages with a specific tag value.
    async fn tag_page_to_html(
        source: &str,
        value: &str,
        config: &ServerState,
    ) -> Result<Response<Body>, MbrError> {
        // Find the TagSource config to get labels (fallback: capitalized source name)
        let (label, label_plural) =
            page_context::tag_labels(&config.tag_sources, source, &capitalize_first(source));

        // Get pages with this tag from the index
        let pages = config.repo.tag_index.get_pages(source, value);

        // Get display value for the tag
        let display_value = config
            .repo
            .tag_index
            .get_tag_display(source, value)
            .unwrap_or_else(|| value.to_string());

        // Build template context
        let mut context = std::collections::HashMap::new();
        page_context::insert_tag_page_keys(
            &mut context,
            source,
            &display_value,
            &label,
            &label_plural,
            &pages,
            &UrlMode::Absolute,
        );
        page_context::insert_page_chrome(
            &mut context,
            &PageChrome {
                mode: ModeFlags::Server {
                    gui_mode: None,
                    mbr_base: true,
                },
                sidebar_style: &config.sidebar_style,
                sidebar_max_items: config.sidebar_max_items,
                graph_depth: config.graph_depth,
                tasks_enabled: config.tasks_enabled,
                review_enabled: config.review_enabled,
                tasks_default_include: config.tasks_default_include,
                title_affixes: Some((&config.title_prefix, &config.title_suffix)),
                root_dir: Some(&config.base_dir),
                calendar: &config.calendar,
            },
        );

        let html_output = config.templates.render_tag(context)?;

        let etag = generate_etag(html_output.as_bytes());

        Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "text/html; charset=utf-8")
            .header(header::CACHE_CONTROL, CACHE_CONTROL_NO_STORE)
            .header(header::ETAG, etag)
            .body(Body::from(html_output))
            .map_err(MbrError::from)
    }

    /// Renders a tag source index showing all tags from a source.
    async fn tag_source_index_to_html(
        source: &str,
        config: &ServerState,
    ) -> Result<Response<Body>, MbrError> {
        // Find the TagSource config to get labels (fallback: capitalized source name)
        let (label, label_plural) =
            page_context::tag_labels(&config.tag_sources, source, &capitalize_first(source));

        // Get all tags for this source
        let tags = config.repo.tag_index.get_all_tags(source);

        // Build template context
        let mut context = std::collections::HashMap::new();
        page_context::insert_tag_index_keys(&mut context, source, &label, &label_plural, &tags);
        page_context::insert_page_chrome(
            &mut context,
            &PageChrome {
                mode: ModeFlags::Server {
                    gui_mode: None,
                    mbr_base: true,
                },
                sidebar_style: &config.sidebar_style,
                sidebar_max_items: config.sidebar_max_items,
                graph_depth: config.graph_depth,
                tasks_enabled: config.tasks_enabled,
                review_enabled: config.review_enabled,
                tasks_default_include: config.tasks_default_include,
                title_affixes: Some((&config.title_prefix, &config.title_suffix)),
                root_dir: Some(&config.base_dir),
                calendar: &config.calendar,
            },
        );

        let html_output = config.templates.render_tag_index(context)?;

        let etag = generate_etag(html_output.as_bytes());

        Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "text/html; charset=utf-8")
            .header(header::CACHE_CONTROL, CACHE_CONTROL_NO_STORE)
            .header(header::ETAG, etag)
            .body(Body::from(html_output))
            .map_err(MbrError::from)
    }

    /// Handler for the root path "/" - renders the home page using the same
    /// logic as other directories but with the home.html template.
    async fn home_page(
        State(config): State<ServerState>,
        headers: HeaderMap,
    ) -> Result<impl IntoResponse, StatusCode> {
        tracing::debug!("home_page handler");

        let tag_url_sources = mbr_core::config::tag_sources_to_url_sources(&config.tag_sources);
        let resolver_config = config.resolver_config(&tag_url_sources);

        // Resolve empty path (root)
        match resolve_request_path(&resolver_config, "") {
            ResolvedPath::MarkdownFile(md_path) => {
                tracing::debug!("home: rendering index markdown: {:?}", &md_path);
                let edit_enabled = Self::page_edit_enabled(&config, &headers);
                match Self::markdown_to_html(&md_path, &config, edit_enabled).await {
                    Ok(response) => Ok(response),
                    Err(e) if is_not_downloaded(&e) => {
                        if let Some((vault, path)) = config.repo.locate(&md_path) {
                            vault.request_download(std::slice::from_ref(&path));
                        }
                        Ok(Self::not_downloaded_page(&config, "", &md_path))
                    }
                    Err(e) => {
                        tracing::error!("Error rendering home markdown: {e}");
                        Err(StatusCode::INTERNAL_SERVER_ERROR)
                    }
                }
            }
            ResolvedPath::DirectoryListing(dir_path) => {
                tracing::debug!("home: generating directory listing: {:?}", &dir_path);
                Self::directory_to_html(
                    &dir_path,
                    &config.templates,
                    config.base_dir.as_path(),
                    &config,
                    Self::page_edit_enabled(&config, &headers),
                )
                .await
                .map_err(|e| {
                    tracing::error!("Error generating home directory listing: {e}");
                    StatusCode::INTERNAL_SERVER_ERROR
                })
            }
            _ => {
                tracing::debug!("home: unexpected resolution, showing directory listing");
                Self::directory_to_html(
                    &config.base_dir,
                    &config.templates,
                    config.base_dir.as_path(),
                    &config,
                    Self::page_edit_enabled(&config, &headers),
                )
                .await
                .map_err(|e| {
                    tracing::error!("Error generating home directory listing: {e}");
                    StatusCode::INTERNAL_SERVER_ERROR
                })
            }
        }
    }
}

// ============================================================================
// Pure helper functions for directory listing (extracted for testability)
// ============================================================================

/// Decides whether a watcher file event should trigger a template reload.
///
/// `template_folder` must already be canonicalized by the caller. `notify`
/// reports canonical absolute paths, but the configured template folder is
/// stored as written: only the CLI canonicalizes it, while `.mbr/config.toml`
/// and `MBR_TEMPLATE_FOLDER` deserialize verbatim into a plain `PathBuf`. A
/// relative value (`mytemplates`) or one reached through a symlink therefore
/// never matches a canonical event path, which silently disables template hot
/// reload. Canonicalization belongs in the caller so this stays pure and off
/// the per-event hot path — the folder cannot change during the process.
///
/// Comparison is component-wise via [`Path::starts_with`], not a string prefix
/// test: `"/x/tmpl-backup/index.html"` textually starts with `"/x/tmpl"` but is
/// a sibling directory, not a template.
/// Reloads `templates`, logging a failure: the watcher's template task and
/// [`Server::reload_templates`] share it. `false` when the reload failed.
fn reload_templates(templates: &mbr_core::templates::Templates) -> bool {
    match templates.reload() {
        Ok(()) => true,
        Err(e) => {
            tracing::error!("Failed to reload templates: {}", e);
            false
        }
    }
}

fn should_reload_template(event_path: &str, template_folder: Option<&Path>) -> bool {
    match template_folder {
        Some(tf) => Path::new(event_path).starts_with(tf),
        // Match `.mbr` as a path component rather than substring
        // matching "/.mbr/". The watcher reports native separators,
        // so on Windows this string is `...\.mbr\theme.css` and the
        // slash form would never match, silently disabling template
        // hot reload.
        None => Path::new(event_path)
            .components()
            .any(|c| c.as_os_str() == ".mbr"),
    }
}

/// Builds the sorted list of sibling markdown files that share `parent_dir`.
///
/// This is the pure core of prev/next navigation: it filters the provided
/// markdown-file infos to those whose parent directory equals `parent_dir`,
/// converts each to its template JSON form, and sorts using `sort`. Extracted
/// so it can be memoized per directory (see `sibling_nav_cache`) and unit
/// tested independently of the live repository.
fn compute_sibling_files<'a>(
    files: impl Iterator<Item = &'a MarkdownInfo>,
    parent_dir: &Path,
    sort: &[SortField],
) -> Vec<serde_json::Value> {
    let mut siblings: Vec<serde_json::Value> = files
        .filter_map(|info| {
            let file_parent = info.raw_path.parent()?;
            (file_parent == parent_dir).then(|| markdown_file_to_json(info))
        })
        .collect();
    sort_files(&mut siblings, sort);
    siblings
}

/// Normalizes a repo-relative directory path into the key used by the listing
/// caches and by `MarkdownInfo::raw_path.parent()`.
///
/// `pathdiff` yields an empty path for the repo root, but the callers that go
/// through `home_page`'s fallback branch can produce `.`; both must map to the
/// same key, and it must be the empty path because that is what
/// `Path::new("root.md").parent()` returns.
fn listing_dir_key(relative_dir: &Path) -> PathBuf {
    if relative_dir == Path::new(".") {
        PathBuf::new()
    } else {
        relative_dir.to_path_buf()
    }
}

/// Returns the immediate subdirectory name of `dir` on the way to `file_path`,
/// or `None` if `file_path` is not below a subdirectory of `dir`.
///
/// Both paths are repo-relative. A direct child *file* of `dir` yields `None`
/// (its first remaining component is the file itself, not a directory).
fn immediate_subdir_name<'a>(file_path: &'a Path, dir: &Path) -> Option<&'a std::ffi::OsStr> {
    let rest = if dir.as_os_str().is_empty() {
        file_path
    } else {
        file_path.strip_prefix(dir).ok()?
    };
    let mut components = rest.components();
    let first = components.next()?;
    // There must be at least one more component (the file name), otherwise
    // `first` is the file, not a directory.
    components.next()?;
    match first {
        std::path::Component::Normal(name) => Some(name),
        _ => None,
    }
}

/// Builds the deduplicated list of immediate subdirectories of `dir` from the
/// repo-relative paths of every indexed file, in sidebar order (see
/// [`mbr_core::sorting::sort_folders`]; `folder_frontmatter` supplies each
/// folder's index-note title, keyed by folder URL).
///
/// Derived from the file index rather than from a disk walk so it can be
/// memoized and refreshed by the same invalidation that refreshes the file
/// lists. Like the static builder's section pages
/// (`build::build_dir_children_index`), a directory that contains no files at
/// any depth is not listed.
fn compute_subdir_entries<'a>(
    file_paths: impl Iterator<Item = &'a Path>,
    dir: &Path,
    folder_frontmatter: &std::collections::HashMap<String, mbr_core::markdown::SimpleMetadata>,
    sort: &[SortField],
) -> Vec<serde_json::Value> {
    let mut entries = file_paths
        .filter_map(|path| immediate_subdir_name(path, dir))
        .map(|name| name.to_string_lossy().into_owned())
        .collect::<std::collections::BTreeSet<String>>()
        .into_iter()
        .map(|name| {
            let url_path = format!("/{}/", mbr_core::url_path::path_to_url(&dir.join(&name)));
            let index_fm = folder_frontmatter.get(&url_path);
            mbr_core::sorting::folder_entry(&name, url_path, index_fm)
        })
        .collect::<Vec<_>>();
    mbr_core::sorting::sort_folders(&mut entries, sort);
    entries
}

/// The index-note frontmatter of `dir`'s immediate subfolders, keyed by
/// folder URL, for [`compute_subdir_entries`].
fn subfolder_index_frontmatter<'a>(
    files: impl Iterator<Item = &'a MarkdownInfo>,
    dir: &Path,
    index_file: &str,
) -> std::collections::HashMap<String, mbr_core::markdown::SimpleMetadata> {
    mbr_core::sorting::folder_index_frontmatter(
        files.filter(|info| info.raw_path.parent().and_then(Path::parent) == Some(dir)),
        index_file,
    )
}

/// Returns the sorted markdown-file list for `dir`, memoized per directory.
///
/// Shared by prev/next sibling navigation and by directory listings: both need
/// exactly "the files whose parent directory is `dir`, in sort order". Only
/// memoized once the initial scan is complete, so a partially populated result
/// is never frozen into the cache.
fn cached_dir_files(config: &ServerState, dir: &Path) -> Arc<Vec<serde_json::Value>> {
    if let Some(cached) = config.sibling_nav_cache.pin().get(dir).cloned() {
        return cached;
    }
    let computed = Arc::new(compute_sibling_files(
        config
            .repo
            .markdown_files
            .pin()
            .iter()
            .map(|(_, info)| info),
        dir,
        &config.sort,
    ));
    if config.repo.is_scan_complete() {
        config
            .sibling_nav_cache
            .pin()
            .insert(dir.to_path_buf(), Arc::clone(&computed));
    }
    computed
}

/// Returns the immediate subdirectories of `dir`, memoized per directory.
///
/// Non-markdown files are keyed by absolute path in the repo index, so they
/// are relativized against `root_path` here; anything that does not sit under
/// the root is skipped rather than emitting a `../` entry.
fn cached_dir_subdirs(
    config: &ServerState,
    dir: &Path,
    root_path: &Path,
) -> Arc<Vec<serde_json::Value>> {
    if let Some(cached) = config.subdir_cache.pin().get(dir).cloned() {
        return cached;
    }
    let markdown_guard = config.repo.markdown_files.pin();
    let other_guard = config.repo.other_files.pin();
    let folder_frontmatter = subfolder_index_frontmatter(
        markdown_guard.iter().map(|(_, info)| info),
        dir,
        &config.index_file,
    );
    let computed = Arc::new(compute_subdir_entries(
        markdown_guard
            .iter()
            .map(|(_, info)| info.raw_path.as_path())
            .chain(
                other_guard
                    .iter()
                    .filter_map(|(abs_path, _)| abs_path.strip_prefix(root_path).ok()),
            ),
        dir,
        &folder_frontmatter,
        &config.sort,
    ));
    if config.repo.is_scan_complete() {
        config
            .subdir_cache
            .pin()
            .insert(dir.to_path_buf(), Arc::clone(&computed));
    }
    computed
}

// ============================================================================
// Cache header helpers (extracted for testability and reuse)
// ============================================================================

/// Capitalizes the first character of a string, leaving the remainder intact.
///
/// UTF-8 safe: uses character boundaries rather than byte indexing, so a
/// leading multi-byte character (e.g. "étiquettes") does not panic.
fn capitalize_first(s: &str) -> String {
    let mut chars = s.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
        None => String::new(),
    }
}

/// Finalizes an HTTP response builder, falling back to a plain 500 response
/// if the builder was misconfigured (e.g. an invalid header value).
///
/// Our builders use fixed, known-valid headers, so the fallback is effectively
/// unreachable — but a malformed value must degrade to a 500, never panic the
/// request handler.
fn build_response_or_500(result: Result<Response<Body>, axum::http::Error>) -> Response<Body> {
    result.unwrap_or_else(|e| {
        tracing::error!("Failed to build HTTP response: {e}");
        let mut response = Response::new(Body::from("Internal Server Error"));
        *response.status_mut() = StatusCode::INTERNAL_SERVER_ERROR;
        response
    })
}

/// Builds the `301 Moved Permanently` that sends a non-canonical page URL to
/// its canonical, trailing-slash form.
///
/// The query string is carried over verbatim, because it is part of the
/// request the client made and dropping it silently changes what the target
/// page renders. The **fragment** is deliberately *not* carried: fragments
/// never leave the browser, and RFC 9110 §10.2.2 says a client applies the
/// original request's fragment to a `Location` that has none — so emitting no
/// fragment is exactly how `#section` survives the hop.
fn canonical_redirect_response(canonical_url: &str, query: Option<&str>) -> Response<Body> {
    let location = match query {
        Some(query) if !query.is_empty() => format!("{canonical_url}?{query}"),
        _ => canonical_url.to_string(),
    };
    tracing::debug!("redirecting to canonical URL: {}", &location);
    build_response_or_500(
        Response::builder()
            .status(StatusCode::MOVED_PERMANENTLY)
            .header(header::LOCATION, &location)
            .body(Body::empty()),
    )
}

/// Generates a weak ETag from content bytes using a simple hash.
/// Weak ETags (W/"...") indicate semantic equivalence, not byte-for-byte identity.
fn generate_etag(content: &[u8]) -> String {
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};

    let mut hasher = DefaultHasher::new();
    content.hash(&mut hasher);
    let hash = hasher.finish();
    format!("W/\"{:x}\"", hash)
}

/// Generates a Last-Modified header value from a Unix timestamp.
fn generate_last_modified(timestamp: u64) -> Option<String> {
    jiff::Timestamp::from_second(i64::try_from(timestamp).ok()?)
        .ok()
        .map(|t| t.strftime("%a, %d %b %Y %H:%M:%S GMT").to_string())
}

/// Standard cache control header value for development mode.
/// `no-cache` allows the browser to cache but requires revalidation on every request.
const CACHE_CONTROL_NO_CACHE: &str = "no-cache";

/// Standard cache control header for truly dynamic content that shouldn't be cached.
const CACHE_CONTROL_NO_STORE: &str = "no-store";

// ============================================================================
// Tag page link helpers
// ============================================================================

/// Builds outbound links for a tag page (e.g., /tags/rust/).
///
/// Returns links to all pages tagged with this tag, plus a link back to the tag source index.
fn build_tag_page_outbound_links(
    source: &str,
    value: &str,
    tag_index: &mbr_core::tag_index::TagIndex,
    tag_sources: &[TagSource],
) -> Vec<mbr_core::link_index::OutboundLink> {
    use mbr_core::link_index::OutboundLink;

    let mut outbound = Vec::new();

    // Add links to all tagged pages
    for page in tag_index.get_pages(source, value) {
        outbound.push(OutboundLink {
            to: page.url_path,
            text: page.title,
            anchor: None,
            internal: true,
            origin: None,
        });
    }

    // Add link back to tag source index
    let label = tag_sources
        .iter()
        .find(|ts| ts.url_source() == source)
        .map(|ts| ts.plural_label())
        .unwrap_or_else(|| source.to_string());

    outbound.push(OutboundLink {
        to: format!("/{}/", source),
        text: label,
        anchor: None,
        internal: true,
        origin: None,
    });

    outbound
}

/// Builds outbound links for a tag source index page (e.g., /tags/).
///
/// Returns links to all individual tag pages under this source.
fn build_tag_index_outbound_links(
    source: &str,
    tag_index: &mbr_core::tag_index::TagIndex,
) -> Vec<mbr_core::link_index::OutboundLink> {
    use mbr_core::link_index::OutboundLink;

    tag_index
        .get_all_tags(source)
        .into_iter()
        .map(|tag| OutboundLink {
            to: format!("/{}/{}/", source, tag.normalized),
            text: tag.display,
            anchor: None,
            internal: true,
            origin: None,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn test_http_build_error_converts_to_mbr_error() {
        // `MbrError::Http` is type-erased so `errors.rs` does not depend on
        // axum; the conversion here must keep the message and the source.
        let http_err = Response::builder()
            .header("bad header name", "x")
            .body(Body::empty())
            .unwrap_err();
        let inner = http_err.to_string();
        let err = MbrError::from(http_err);
        assert!(matches!(err, MbrError::Http(_)));
        assert_eq!(
            err.to_string(),
            format!("Failed to build HTTP response: {inner}")
        );
        let source = std::error::Error::source(&err).expect("source is kept");
        assert_eq!(source.to_string(), inner);
    }

    #[test]
    fn test_capitalize_first_ascii() {
        assert_eq!(capitalize_first("tags"), "Tags");
        assert_eq!(capitalize_first("t"), "T");
    }

    #[test]
    fn test_capitalize_first_multibyte() {
        // A leading multi-byte character must not panic (regression for
        // byte-slicing `&source[1..]`).
        assert_eq!(capitalize_first("étiquettes"), "Étiquettes");
        assert_eq!(capitalize_first("über"), "Über");
        // Non-Latin scripts have no uppercase form; content is preserved.
        assert_eq!(capitalize_first("日本語"), "日本語");
    }

    #[test]
    fn test_capitalize_first_empty() {
        assert_eq!(capitalize_first(""), "");
    }

    #[test]
    fn test_should_reload_template_inside_template_folder() {
        let tf = Path::new("/x/tmpl");
        assert!(should_reload_template("/x/tmpl/index.html", Some(tf)));
        assert!(should_reload_template(
            "/x/tmpl/partials/_nav.html",
            Some(tf)
        ));
    }

    #[test]
    fn test_should_reload_template_rejects_sibling_prefix() {
        // `str::starts_with` matches this sibling directory; `Path::starts_with`
        // compares whole components and does not.
        assert!(!should_reload_template(
            "/x/tmpl-backup/index.html",
            Some(Path::new("/x/tmpl"))
        ));
    }

    #[test]
    fn test_should_reload_template_outside_template_folder() {
        assert!(!should_reload_template(
            "/other/place/index.html",
            Some(Path::new("/x/tmpl"))
        ));
    }

    #[test]
    fn test_should_reload_template_without_folder_matches_mbr_component() {
        assert!(should_reload_template("/repo/.mbr/index.html", None));
        assert!(!should_reload_template("/repo/docs/index.html", None));
        // Substring-only matches are not path components.
        assert!(!should_reload_template("/repo/.mbrx/index.html", None));
    }

    /// The caller canonicalizes the template folder before handing it to
    /// `should_reload_template`; without that step a symlinked folder never
    /// matches the canonical paths the watcher reports.
    #[cfg(unix)]
    #[test]
    fn test_should_reload_template_matches_through_symlinked_folder() {
        let temp = tempfile::tempdir().expect("create temp dir");
        let real = temp.path().join("real-templates");
        std::fs::create_dir(&real).expect("create real template dir");
        let link = temp.path().join("link-templates");
        std::os::unix::fs::symlink(&real, &link).expect("create symlink");

        // What the watcher reports: a canonical path under the real directory.
        let event_path = real
            .canonicalize()
            .expect("canonicalize real dir")
            .join("index.html");
        let event_path = event_path.to_string_lossy().to_string();

        // Configured as the symlink, used verbatim: no match.
        assert!(!should_reload_template(&event_path, Some(link.as_path())));

        // Canonicalized once by the caller, as `Server::init` does: match.
        let canonical = link.canonicalize().unwrap_or(link);
        assert!(should_reload_template(&event_path, Some(&canonical)));
    }

    // ==================== validate_media_path Tests ====================

    #[test]
    fn test_validate_media_path_rejects_directory_traversal() {
        let temp_dir = tempfile::tempdir().unwrap();
        let result = validate_media_path("../etc/passwd", temp_dir.path(), "");
        assert!(matches!(result, Err(MbrError::DirectoryTraversal)));
    }

    #[test]
    fn cloud_provider_names_come_from_the_sync_folder() {
        let name = |p: &str| cloud_provider_name(std::path::Path::new(p));
        assert_eq!(
            name("/private/var/mobile/Library/Mobile Documents/com~apple~CloudDocs/Notes/a.md"),
            Some("iCloud")
        );
        assert_eq!(
            name("/Users/me/Library/Mobile Documents/com~apple~CloudDocs/a.md"),
            Some("iCloud")
        );
        assert_eq!(
            name("/Users/me/Library/CloudStorage/Dropbox/notes/a.md"),
            Some("Dropbox")
        );
        assert_eq!(
            name("/Users/me/Library/CloudStorage/GoogleDrive-me@example.com/My Drive/a.md"),
            Some("Google Drive")
        );
        assert_eq!(
            name("/Users/me/Library/CloudStorage/OneDrive-Personal/a.md"),
            Some("OneDrive")
        );
        // An iOS third-party provider's container is anonymous.
        assert_eq!(
            name("/private/var/mobile/Containers/Shared/AppGroup/1234/File Provider Storage/a.md"),
            None
        );
        assert_eq!(name("/Users/me/notes/Dropboxes/a.md"), None);
    }

    #[test]
    fn test_validate_media_path_rejects_embedded_directory_traversal() {
        let temp_dir = tempfile::tempdir().unwrap();
        let result = validate_media_path("some/../../etc/passwd", temp_dir.path(), "");
        assert!(matches!(result, Err(MbrError::DirectoryTraversal)));
    }

    #[test]
    fn test_validate_media_path_rejects_url_encoded_traversal() {
        let temp_dir = tempfile::tempdir().unwrap();
        // URL-encoded ".." = "%2e%2e"
        let result = validate_media_path("%2e%2e/etc/passwd", temp_dir.path(), "");
        assert!(matches!(result, Err(MbrError::DirectoryTraversal)));
    }

    #[test]
    fn test_validate_media_path_rejects_nonexistent_file() {
        let temp_dir = tempfile::tempdir().unwrap();
        let result = validate_media_path("nonexistent.mp4", temp_dir.path(), "");
        assert!(matches!(result, Err(MbrError::InvalidMediaPath(_))));
    }

    #[test]
    fn test_validate_media_path_accepts_valid_file() {
        let temp_dir = tempfile::tempdir().unwrap();
        let test_file = temp_dir.path().join("test.mp4");
        std::fs::write(&test_file, "dummy content").unwrap();

        let result = validate_media_path("test.mp4", temp_dir.path(), "");
        assert!(result.is_ok());
        assert_eq!(result.unwrap(), test_file.canonicalize().unwrap());
    }

    #[test]
    fn test_validate_media_path_handles_leading_slash() {
        let temp_dir = tempfile::tempdir().unwrap();
        let test_file = temp_dir.path().join("test.mp4");
        std::fs::write(&test_file, "dummy content").unwrap();

        let result = validate_media_path("/test.mp4", temp_dir.path(), "");
        assert!(result.is_ok());
        assert_eq!(result.unwrap(), test_file.canonicalize().unwrap());
    }

    #[test]
    fn test_validate_media_path_handles_url_encoded_spaces() {
        let temp_dir = tempfile::tempdir().unwrap();
        let test_file = temp_dir.path().join("test file.mp4");
        std::fs::write(&test_file, "dummy content").unwrap();

        // URL-encoded space = "%20"
        let result = validate_media_path("test%20file.mp4", temp_dir.path(), "");
        assert!(result.is_ok());
        assert_eq!(result.unwrap(), test_file.canonicalize().unwrap());
    }

    #[test]
    fn test_validate_media_path_handles_nested_paths() {
        let temp_dir = tempfile::tempdir().unwrap();
        let subdir = temp_dir.path().join("videos").join("2024");
        std::fs::create_dir_all(&subdir).unwrap();
        let test_file = subdir.join("demo.mp4");
        std::fs::write(&test_file, "dummy content").unwrap();

        let result = validate_media_path("videos/2024/demo.mp4", temp_dir.path(), "");
        assert!(result.is_ok());
        assert_eq!(result.unwrap(), test_file.canonicalize().unwrap());
    }

    // ==================== validate_media_path External Static Folder Tests ====================

    #[test]
    fn test_validate_media_path_external_static_folder_works() {
        // Create parent directory with content and static subdirs
        let parent_dir = tempfile::tempdir().unwrap();
        let content_dir = parent_dir.path().join("content");
        let static_dir = parent_dir.path().join("static");
        std::fs::create_dir_all(&content_dir).unwrap();
        std::fs::create_dir_all(static_dir.join("videos")).unwrap();

        // Create a video file in the external static folder
        let video_file = static_dir.join("videos").join("test.mp4");
        std::fs::write(&video_file, "video content").unwrap();

        // static_folder = "../static" relative to content_dir
        let result = validate_media_path("videos/test.mp4", &content_dir, "../static");
        assert!(result.is_ok());
        assert_eq!(result.unwrap(), video_file.canonicalize().unwrap());
    }

    #[test]
    fn test_validate_media_path_content_root_takes_precedence() {
        // Create parent directory with content and static subdirs
        let parent_dir = tempfile::tempdir().unwrap();
        let content_dir = parent_dir.path().join("content");
        let static_dir = parent_dir.path().join("static");
        std::fs::create_dir_all(content_dir.join("videos")).unwrap();
        std::fs::create_dir_all(static_dir.join("videos")).unwrap();

        // Create the same file in both locations
        let content_video = content_dir.join("videos").join("test.mp4");
        let static_video = static_dir.join("videos").join("test.mp4");
        std::fs::write(&content_video, "content version").unwrap();
        std::fs::write(&static_video, "static version").unwrap();

        // Content root should take precedence
        let result = validate_media_path("videos/test.mp4", &content_dir, "../static");
        assert!(result.is_ok());
        assert_eq!(result.unwrap(), content_video.canonicalize().unwrap());
    }

    #[test]
    fn test_validate_media_path_rejects_traversal_in_external_static() {
        // Create parent directory with content and static subdirs
        let parent_dir = tempfile::tempdir().unwrap();
        let content_dir = parent_dir.path().join("content");
        let static_dir = parent_dir.path().join("static");
        std::fs::create_dir_all(&content_dir).unwrap();
        std::fs::create_dir_all(&static_dir).unwrap();

        // Even with an external static folder, path traversal should be rejected
        let result = validate_media_path("../etc/passwd", &content_dir, "../static");
        assert!(matches!(result, Err(MbrError::DirectoryTraversal)));
    }

    #[test]
    fn test_validate_media_path_empty_static_folder_disables_fallback() {
        // Create a single directory
        let temp_dir = tempfile::tempdir().unwrap();

        // With empty static_folder, only content root is checked
        let result = validate_media_path("nonexistent.mp4", temp_dir.path(), "");
        assert!(matches!(result, Err(MbrError::InvalidMediaPath(_))));
    }

    #[test]
    fn test_validate_media_path_external_static_nested_path() {
        // Create parent directory with content and static subdirs
        let parent_dir = tempfile::tempdir().unwrap();
        let content_dir = parent_dir.path().join("content");
        let static_dir = parent_dir.path().join("static");
        std::fs::create_dir_all(&content_dir).unwrap();
        let nested_dir = static_dir.join("videos").join("Jay Sankey").join("2024");
        std::fs::create_dir_all(&nested_dir).unwrap();

        // Create a video file in nested directory
        let video_file = nested_dir.join("performance.mp4");
        std::fs::write(&video_file, "video content").unwrap();

        let result = validate_media_path(
            "videos/Jay%20Sankey/2024/performance.mp4",
            &content_dir,
            "../static",
        );
        assert!(result.is_ok());
        assert_eq!(result.unwrap(), video_file.canonicalize().unwrap());
    }

    #[test]
    fn test_validate_media_path_nonexistent_static_folder_fallback_fails() {
        // Create content directory only
        let temp_dir = tempfile::tempdir().unwrap();
        let content_dir = temp_dir.path().join("content");
        std::fs::create_dir_all(&content_dir).unwrap();

        // Static folder doesn't exist - should fail gracefully
        let result = validate_media_path("videos/test.mp4", &content_dir, "../nonexistent");
        assert!(matches!(result, Err(MbrError::InvalidMediaPath(_))));
    }

    // ==================== resolve_media_source_file Tests ====================

    #[cfg(feature = "media-metadata")]
    #[test]
    fn test_resolve_media_source_file_rejects_traversal() {
        let temp_dir = tempfile::tempdir().unwrap();
        let base = temp_dir.path().join("base");
        std::fs::create_dir_all(&base).unwrap();
        // Secret file OUTSIDE base - unvalidated join + is_file() would have found it
        std::fs::write(temp_dir.path().join("secret.mp4"), b"secret").unwrap();

        let result = resolve_media_source_file("../secret.mp4", &base, "static", &[]);
        assert!(
            result.is_none(),
            "path traversal outside base_dir must be rejected"
        );
    }

    #[cfg(feature = "media-metadata")]
    #[test]
    fn test_resolve_media_source_file_accepts_file_in_base() {
        let temp_dir = tempfile::tempdir().unwrap();
        let video_file = temp_dir.path().join("demo.mp4");
        std::fs::write(&video_file, b"video content").unwrap();

        let result = resolve_media_source_file("demo.mp4", temp_dir.path(), "static", &[]);
        assert_eq!(result, Some(video_file.canonicalize().unwrap()));
    }

    #[cfg(feature = "media-metadata")]
    #[test]
    fn test_resolve_media_source_file_accepts_file_in_static_folder() {
        let temp_dir = tempfile::tempdir().unwrap();
        let static_dir = temp_dir.path().join("static");
        std::fs::create_dir_all(&static_dir).unwrap();
        let video_file = static_dir.join("demo.mp4");
        std::fs::write(&video_file, b"video content").unwrap();

        let result = resolve_media_source_file("demo.mp4", temp_dir.path(), "static", &[]);
        assert_eq!(result, Some(video_file.canonicalize().unwrap()));
    }

    // ==================== safe_join_asset Tests ====================

    #[test]
    fn test_safe_join_asset_accepts_valid_file() {
        let temp_dir = tempfile::tempdir().unwrap();
        let test_file = temp_dir.path().join("theme.css");
        std::fs::write(&test_file, "body {}").unwrap();

        let result = safe_join_asset(temp_dir.path(), "theme.css");
        assert!(result.is_some());
        assert_eq!(result.unwrap(), test_file.canonicalize().unwrap());
    }

    #[test]
    fn test_safe_join_asset_handles_leading_slash() {
        let temp_dir = tempfile::tempdir().unwrap();
        let test_file = temp_dir.path().join("theme.css");
        std::fs::write(&test_file, "body {}").unwrap();

        let result = safe_join_asset(temp_dir.path(), "/theme.css");
        assert!(result.is_some());
        assert_eq!(result.unwrap(), test_file.canonicalize().unwrap());
    }

    #[test]
    fn test_safe_join_asset_rejects_directory_traversal() {
        let temp_dir = tempfile::tempdir().unwrap();

        // Various path traversal attempts
        let attacks = vec![
            "../etc/passwd",
            "../../etc/passwd",
            "foo/../../../etc/passwd",
            "../theme.css",
        ];

        for attack in attacks {
            let result = safe_join_asset(temp_dir.path(), attack);
            assert!(
                result.is_none(),
                "Path traversal should be blocked for: {}",
                attack
            );
        }
    }

    #[test]
    fn test_safe_join_asset_rejects_nonexistent_file() {
        let temp_dir = tempfile::tempdir().unwrap();

        let result = safe_join_asset(temp_dir.path(), "nonexistent.css");
        assert!(result.is_none());
    }

    #[test]
    fn test_safe_join_asset_rejects_directory() {
        let temp_dir = tempfile::tempdir().unwrap();
        let subdir = temp_dir.path().join("subdir");
        std::fs::create_dir(&subdir).unwrap();

        let result = safe_join_asset(temp_dir.path(), "subdir");
        assert!(result.is_none(), "Directories should not be served");
    }

    #[test]
    fn test_safe_join_asset_handles_nested_paths() {
        let temp_dir = tempfile::tempdir().unwrap();
        let nested = temp_dir.path().join("components-js").join("module");
        std::fs::create_dir_all(&nested).unwrap();
        let test_file = nested.join("app.js");
        std::fs::write(&test_file, "export {}").unwrap();

        let result = safe_join_asset(temp_dir.path(), "components-js/module/app.js");
        assert!(result.is_some());
        assert_eq!(result.unwrap(), test_file.canonicalize().unwrap());
    }

    #[cfg(unix)]
    #[test]
    fn test_safe_join_asset_blocks_symlink_escape() {
        use std::os::unix::fs::symlink;

        let temp_dir = tempfile::tempdir().unwrap();

        // Create a symlink pointing outside the base directory
        let link_path = temp_dir.path().join("escape");
        if symlink("/tmp", &link_path).is_ok() {
            // Try to access a file through the symlink
            let result = safe_join_asset(temp_dir.path(), "escape/some_file");
            assert!(result.is_none(), "Symlink escape should be blocked");
        }
    }

    fn mk_markdown_info(raw: &str, url: &str, title: &str) -> MarkdownInfo {
        let mut frontmatter = mbr_core::markdown::SimpleMetadata::new();
        frontmatter.insert(
            "title".to_string(),
            serde_json::Value::String(title.to_string()),
        );
        MarkdownInfo {
            raw_path: PathBuf::from(raw),
            url_path: url.to_string(),
            frontmatter: Some(frontmatter),
            created: 0,
            modified: 0,
            calendar: None,
            relationships: Vec::new(),
            frontmatter_links: Vec::new(),
        }
    }

    fn title_sort() -> Vec<SortField> {
        vec![SortField {
            field: "title".to_string(),
            order: "asc".to_string(),
            compare: "string".to_string(),
        }]
    }

    /// The memoizable sibling helper (finding #18) must return exactly what the
    /// previous inline full-scan produced for the same directory and sort.
    #[test]
    fn test_compute_sibling_files_matches_full_scan() {
        let files = [
            mk_markdown_info("docs/b.md", "/docs/b/", "Beta"),
            mk_markdown_info("docs/a.md", "/docs/a/", "Alpha"),
            mk_markdown_info("other/c.md", "/other/c/", "Gamma"),
            mk_markdown_info("root.md", "/root/", "Root"),
        ];
        let sort = title_sort();
        let parent = Path::new("docs");

        let got = compute_sibling_files(files.iter(), parent, &sort);

        // Reference implementation of the prior full-scan behavior.
        let mut expected: Vec<serde_json::Value> = files
            .iter()
            .filter_map(|info| {
                let file_parent = info.raw_path.parent()?;
                (file_parent == parent).then(|| markdown_file_to_json(info))
            })
            .collect();
        sort_files(&mut expected, &sort);

        assert_eq!(got, expected);
        assert_eq!(got.len(), 2);
        // Sorted by title ascending regardless of input order.
        assert_eq!(got[0]["title"], "Alpha");
        assert_eq!(got[1]["title"], "Beta");
    }

    /// A directory with no markdown children yields an empty sibling list.
    #[test]
    fn test_compute_sibling_files_no_children() {
        let files = [mk_markdown_info("docs/a.md", "/docs/a/", "Alpha")];
        let got = compute_sibling_files(files.iter(), Path::new("empty"), &title_sort());
        assert!(got.is_empty());
    }

    /// A move must not rewrite `[[Mare]]` when `Mare` is still one of the
    /// note's names — including when it is a *labeled* alias, which the
    /// simplified frontmatter now carries as a plain name.
    #[test]
    fn test_wikilink_delta_names_keeps_labeled_aliases() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("mare.md");
        std::fs::write(
            &path,
            "---\ntitle: Mary Doe\naliases:\n  - nickname: Mare\n---\n",
        )
        .unwrap();
        let fm = mbr_core::markdown::extract_metadata_from_file(&path)
            .unwrap()
            .metadata;
        let delta = Server::wikilink_delta_names(Some(&fm), "mare", "mary");
        assert!(delta.is_empty(), "{delta:?}");
    }

    // ===== directory listings served from the in-memory index =====

    /// Only a file that lives *below* a subdirectory of `dir` contributes a
    /// subdirectory name; a direct child file contributes nothing.
    #[test]
    fn test_immediate_subdir_name_rules() {
        let root = Path::new("");
        assert_eq!(
            immediate_subdir_name(Path::new("docs/guide.md"), root)
                .map(|n| n.to_string_lossy().into_owned()),
            Some("docs".to_string())
        );
        assert_eq!(immediate_subdir_name(Path::new("readme.md"), root), None);
        assert_eq!(
            immediate_subdir_name(Path::new("docs/deep/x.md"), Path::new("docs"))
                .map(|n| n.to_string_lossy().into_owned()),
            Some("deep".to_string())
        );
        // Not below `dir` at all.
        assert_eq!(
            immediate_subdir_name(Path::new("other/x.md"), Path::new("docs")),
            None
        );
        // A direct child file of a non-root directory.
        assert_eq!(
            immediate_subdir_name(Path::new("docs/guide.md"), Path::new("docs")),
            None
        );
    }

    /// Subdirectory entries are deduplicated and name-sorted, and their URLs
    /// are `/`-separated regardless of the host separator.
    #[test]
    fn test_compute_subdir_entries_dedupes_and_sorts() {
        let paths = [
            Path::new("docs/zeta/a.md"),
            Path::new("docs/alpha/b.md"),
            Path::new("docs/alpha/c.md"),
            Path::new("docs/readme.md"),
            Path::new("elsewhere/d.md"),
        ];
        let got = compute_subdir_entries(
            paths.into_iter(),
            Path::new("docs"),
            &Default::default(),
            &[],
        );
        assert_eq!(got.len(), 2);
        assert_eq!(got[0]["name"], "alpha");
        assert_eq!(got[0]["url_path"], "/docs/alpha/");
        assert_eq!(got[1]["name"], "zeta");
        assert_eq!(got[1]["url_path"], "/docs/zeta/");
    }

    /// `.` and the empty path both name the repository root, because that is
    /// the key `raw_path.parent()` produces for a root-level file.
    #[test]
    fn test_listing_dir_key_normalizes_dot_to_root() {
        assert_eq!(listing_dir_key(Path::new(".")), PathBuf::new());
        assert_eq!(listing_dir_key(Path::new("")), PathBuf::new());
        assert_eq!(listing_dir_key(Path::new("docs")), PathBuf::from("docs"));
    }

    /// Builds a small on-disk fixture and returns its canonical root.
    fn listing_fixture() -> tempfile::TempDir {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        std::fs::create_dir_all(root.join("docs/deep")).unwrap();
        std::fs::create_dir_all(root.join("assets")).unwrap();
        std::fs::write(root.join("beta.md"), "---\ntitle: Beta\n---\n\nB\n").unwrap();
        std::fs::write(root.join("alpha.md"), "---\ntitle: Alpha\n---\n\nA\n").unwrap();
        std::fs::write(root.join("docs/guide.md"), "---\ntitle: Guide\n---\n\nG\n").unwrap();
        std::fs::write(root.join("docs/deep/x.md"), "# X\n").unwrap();
        std::fs::write(root.join("assets/pic.png"), b"not-really-a-png").unwrap();
        tmp
    }

    fn fixture_repo(root: &Path) -> Repo {
        Repo::init(
            root,
            "static",
            &["md".to_string()],
            &[],
            &[],
            "index.md",
            &[],
            &[],
        )
    }

    /// The [`LinkIndexConfig`] `Server::init` builds for `fixture_repo`.
    fn test_link_index_config(repo: &Repo, root: &Path) -> LinkIndexConfig {
        LinkIndexConfig {
            outside_links: mbr_core::outside_link::OutsideLinkContext::for_repo(repo),
            base_dir: root.to_path_buf(),
            index_file: "index.md".to_string(),
            markdown_extensions: vec!["md".to_string()],
            valid_tag_sources: HashSet::new(),
            directory_url_probe: mbr_core::link_transform::filesystem_directory_url_probe(
                mbr_core::path_resolver::OwnedPathResolverConfig::for_repo(
                    repo,
                    "static",
                    &["md".to_string()],
                    "index.md",
                    Vec::new(),
                ),
            ),
        }
    }

    /// Regression: a note linked only by extension-less spellings — relative
    /// (`[x](../target)`), root-relative (`[x](/target)`) and a folder with an
    /// index (`[x](/folder)`) — must still show those backlinks. The index
    /// canonicalizes links with the page render's own probe.
    #[test]
    fn test_inbound_index_counts_extensionless_links() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        std::fs::create_dir_all(root.join("docs")).unwrap();
        std::fs::create_dir_all(root.join("folder")).unwrap();
        std::fs::write(root.join("target.md"), "# Target\n").unwrap();
        std::fs::write(root.join("folder/index.md"), "# Folder\n").unwrap();
        std::fs::write(
            root.join("rooted.md"),
            "# Rooted\n\nSee [t](/target) and [f](/folder).\n",
        )
        .unwrap();
        std::fs::write(
            root.join("docs/relative.md"),
            "# Relative\n\nSee [t](../target) and [f](../folder).\n",
        )
        .unwrap();

        let repo = Arc::new(fixture_repo(&root));
        repo.scan_all().unwrap();
        repo.build_wikilink_index();

        let index = InboundIndex::new();
        populate_inbound_index(&repo, &index, &test_link_index_config(&repo, &root));

        for page in ["/target/", "/folder/"] {
            let mut sources: Vec<String> = index.get(page).into_iter().map(|l| l.from).collect();
            sources.sort();
            assert_eq!(
                sources,
                ["/docs/relative/", "/rooted/"],
                "backlinks of {page}"
            );
        }
    }

    /// The backlink index must report exactly what the full-repository grep it
    /// replaces reported.
    ///
    /// These are two independent implementations of the same question — the
    /// grep matches path spellings inside each file, the index inverts the
    /// renderer's own resolved links — and the server answered `links.json`
    /// with the grep until this index landed. Any disagreement is a
    /// user-visible change in the info panel and the mini graph, so it has to
    /// be asserted rather than assumed.
    #[test]
    fn test_inbound_index_agrees_with_grep_backlinks() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        std::fs::create_dir_all(root.join("docs")).unwrap();

        std::fs::write(
            root.join("alpha.md"),
            "---\ntitle: Alpha\n---\n\nSee [the guide](docs/guide.md) and [beta](beta.md).\n",
        )
        .unwrap();
        std::fs::write(
            root.join("beta.md"),
            "---\ntitle: Beta\n---\n\nBack to [alpha](alpha.md).\n",
        )
        .unwrap();
        std::fs::write(
            root.join("docs/guide.md"),
            "---\ntitle: Guide\n---\n\nUp to [alpha](../alpha.md); also [beta](../beta.md).\n",
        )
        .unwrap();
        // A page nobody links to: both implementations must report empty.
        std::fs::write(
            root.join("orphan.md"),
            "---\ntitle: Orphan\n---\n\nAlone.\n",
        )
        .unwrap();

        let repo = Arc::new(fixture_repo(&root));
        repo.scan_all().unwrap();
        repo.build_wikilink_index();

        let cfg = test_link_index_config(&repo, &root);
        let index = InboundIndex::new();
        populate_inbound_index(&repo, &index, &cfg);
        assert!(index.is_ready());

        for page in ["/alpha/", "/beta/", "/docs/guide/", "/orphan/"] {
            let indexed: Vec<String> = index.get(page).into_iter().map(|l| l.from).collect();

            let mut grepped = crate::link_grep::find_inbound_links(
                page,
                repo.vault().as_ref(),
                &["md".to_string()],
                &[],
                &[],
                "index.md",
            );
            mbr_core::link_index::sort_inbound_links(&mut grepped);
            let grepped: Vec<String> = grepped.into_iter().map(|l| l.from).collect();

            assert_eq!(
                indexed, grepped,
                "backlink sources for {page} disagree: index={indexed:?} grep={grepped:?}"
            );
        }

        // Sanity-check the fixture actually exercises the comparison, so a
        // future edit that silently stops producing backlinks still fails.
        assert_eq!(
            index.get("/alpha/").len(),
            2,
            "alpha should be linked from beta and the guide"
        );
        assert!(index.get("/orphan/").is_empty());
    }

    /// The in-memory listing must reproduce what the per-request disk scan
    /// produced: same files (order included) and same subdirectories (the old
    /// implementation read them out of a concurrent map, so order was
    /// arbitrary — compare as sets).
    #[test]
    fn test_directory_listing_from_index_matches_disk_scan() {
        let tmp = listing_fixture();
        let root = tmp.path().canonicalize().unwrap();
        let sort = title_sort();

        let indexed = fixture_repo(&root);
        indexed.scan_all().unwrap();

        for dir in [Path::new(""), Path::new("docs")] {
            // Reference: the previous per-request implementation.
            let scan_dir = if dir.as_os_str().is_empty() {
                PathBuf::from(".")
            } else {
                dir.to_path_buf()
            };
            let temp_repo = fixture_repo(&root);
            temp_repo.scan_folder(&scan_dir).unwrap();
            let mut expected_files: Vec<serde_json::Value> = temp_repo
                .markdown_files
                .pin()
                .iter()
                .map(|(_, info)| markdown_file_to_json(info))
                .collect();
            sort_files(&mut expected_files, &sort);
            let abs_dir = root.join(dir);
            let expected_subdirs: std::collections::BTreeSet<String> = temp_repo
                .queued_folders
                .pin()
                .iter()
                .filter_map(|(abs_path, _)| {
                    (abs_path.parent()? == abs_dir.as_path())
                        .then(|| abs_path.file_name()?.to_str().map(|s| s.to_string()))?
                })
                .collect();

            // New: served straight from the repository index.
            let got_files = compute_sibling_files(
                indexed.markdown_files.pin().iter().map(|(_, info)| info),
                dir,
                &sort,
            );
            let markdown_guard = indexed.markdown_files.pin();
            let other_guard = indexed.other_files.pin();
            let got_subdir_entries = compute_subdir_entries(
                markdown_guard
                    .iter()
                    .map(|(_, info)| info.raw_path.as_path())
                    .chain(
                        other_guard
                            .iter()
                            .filter_map(|(abs, _)| abs.strip_prefix(&root).ok()),
                    ),
                dir,
                &Default::default(),
                &[],
            );
            let got_subdirs: std::collections::BTreeSet<String> = got_subdir_entries
                .iter()
                .filter_map(|entry| entry["name"].as_str().map(|s| s.to_string()))
                .collect();

            assert_eq!(got_files, expected_files, "files mismatch for {dir:?}");
            assert_eq!(
                got_subdirs, expected_subdirs,
                "subdirs mismatch for {dir:?}"
            );
            assert!(
                !got_files.is_empty(),
                "fixture should have files in {dir:?}"
            );
            assert!(
                !got_subdirs.is_empty(),
                "fixture should have subdirs in {dir:?}"
            );
        }
    }

    /// A directory holding only assets (no markdown at any depth) still shows
    /// up in its parent's listing, exactly as the disk scan reported it.
    #[test]
    fn test_subdirs_include_asset_only_directories() {
        let tmp = listing_fixture();
        let root = tmp.path().canonicalize().unwrap();
        let repo = fixture_repo(&root);
        repo.scan_all().unwrap();

        let markdown_guard = repo.markdown_files.pin();
        let other_guard = repo.other_files.pin();
        let entries = compute_subdir_entries(
            markdown_guard
                .iter()
                .map(|(_, info)| info.raw_path.as_path())
                .chain(
                    other_guard
                        .iter()
                        .filter_map(|(abs, _)| abs.strip_prefix(&root).ok()),
                ),
            Path::new(""),
            &Default::default(),
            &[],
        );
        let names: Vec<&str> = entries
            .iter()
            .filter_map(|e| e["name"].as_str())
            .collect::<Vec<_>>();
        assert!(
            names.contains(&"assets"),
            "asset-only directory must still be listed: {names:?}"
        );
    }

    // ===== site.json payload =====

    /// The site.json body must contain the markdown index and the sort/sidebar
    /// config, and must never materialize the media catalog (`other_files`),
    /// which is served by `/.mbr/media.json`.
    #[test]
    fn test_render_site_json_omits_other_files() {
        let tmp = listing_fixture();
        let root = tmp.path().canonicalize().unwrap();
        let repo = fixture_repo(&root);
        repo.scan_all().unwrap();
        repo.scan_static_folder().unwrap();
        assert!(
            !repo.other_files.pin().is_empty(),
            "fixture must contain at least one non-markdown file"
        );

        let params = SiteJsonParams {
            sort: title_sort(),
            sidebar_style: "panel".to_string(),
            sidebar_max_items: 42,
            relationship_tracking: false,
        };
        let bytes = render_site_json(&repo, &params).expect("site.json renders");
        let value: serde_json::Value = serde_json::from_slice(&bytes).expect("valid json");

        assert!(
            value.get("other_files").is_none(),
            "site.json must not include the media catalog"
        );
        let files = value["markdown_files"]
            .as_array()
            .expect("markdown_files array");
        assert_eq!(files.len(), 4);
        assert_eq!(value["index_file"], "index.md");
        assert_eq!(value["sidebar_style"], "panel");
        assert_eq!(value["sidebar_max_items"], 42);
        assert_eq!(value["sort"][0]["field"], "title");

        // Deterministic: same snapshot, byte-identical body.
        let again = render_site_json(&repo, &params).expect("site.json renders");
        assert_eq!(bytes, again);
    }

    /// Finding #20: N concurrent requests for the same (path, type) must trigger
    /// exactly one decode; every other request awaits and reads the cached
    /// result rather than starting its own decode.
    #[cfg(feature = "media-metadata")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn test_metadata_single_flight_one_decode() {
        use mbr_core::video_metadata_cache::{CachedMetadata, VideoMetadataCache};
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::time::Duration;

        let inflight: Arc<papaya::HashMap<String, Arc<tokio::sync::Notify>>> =
            Arc::new(papaya::HashMap::new());
        let cache = Arc::new(VideoMetadataCache::new(1024 * 1024));
        let decodes = Arc::new(AtomicUsize::new(0));
        let key = "videos/clip.mp4::cover::mtime=1".to_string();

        // The producer claims the slot first (as the request handler would).
        let producer_notify = match claim_inflight(&inflight, &key) {
            InflightClaim::Produce(notify) => notify,
            InflightClaim::Wait(_) => panic!("first claim must produce"),
        };

        // Spawn several concurrent "requests" that all find the slot occupied.
        let mut handles = Vec::new();
        for _ in 0..8 {
            let inflight = Arc::clone(&inflight);
            let cache = Arc::clone(&cache);
            let decodes = Arc::clone(&decodes);
            let key = key.clone();
            handles.push(tokio::spawn(async move {
                match claim_inflight(&inflight, &key) {
                    InflightClaim::Produce(_) => {
                        // A waiter must never become a second producer.
                        decodes.fetch_add(1, Ordering::SeqCst);
                        panic!("concurrent request unexpectedly started a decode");
                    }
                    InflightClaim::Wait(notify) => {
                        let notified = notify.notified();
                        tokio::pin!(notified);
                        notified.as_mut().enable();
                        if cache.get(&key).is_none() {
                            tokio::time::timeout(Duration::from_secs(5), notified)
                                .await
                                .expect("waiter timed out");
                        }
                        cache.get(&key).is_some()
                    }
                }
            }));
        }

        // Give the waiters a moment to register interest.
        tokio::time::sleep(Duration::from_millis(50)).await;

        // The single producer performs exactly one decode and publishes it.
        decodes.fetch_add(1, Ordering::SeqCst);
        cache.insert(key.clone(), CachedMetadata::Cover(vec![1, 2, 3, 4]));
        inflight.pin().remove(&key);
        producer_notify.notify_waiters();

        for handle in handles {
            assert!(handle.await.unwrap(), "waiter did not observe the result");
        }
        assert_eq!(
            decodes.load(Ordering::SeqCst),
            1,
            "only the producer should have decoded"
        );
    }

    // ===== single-flight slot release (cancellation safety) =====

    /// A producer whose future is dropped mid-flight (client disconnect) must
    /// release its single-flight slot, so the next request becomes the new
    /// producer instead of waiting on a claim nobody will ever settle.
    #[tokio::test]
    async fn test_inflight_slot_released_when_producer_future_dropped() {
        let inflight: Arc<papaya::HashMap<String, Arc<tokio::sync::Notify>>> =
            Arc::new(papaya::HashMap::new());
        let key = "videos/clip.mp4::cover::mtime=1";

        {
            let inflight = Arc::clone(&inflight);
            let producing = async {
                let notify = match claim_inflight(&inflight, key) {
                    InflightClaim::Produce(notify) => notify,
                    InflightClaim::Wait(_) => panic!("first claim must produce"),
                };
                let _slot = InflightSlot::new(Arc::clone(&inflight), key.to_string(), notify);
                // Stands in for the `spawn_blocking` await the handler is
                // parked on when the client goes away.
                std::future::pending::<()>().await;
            };
            // `timeout` polls the inner future once, then drops it — exactly
            // what axum does to a handler whose connection died.
            assert!(
                tokio::time::timeout(std::time::Duration::ZERO, producing)
                    .await
                    .is_err()
            );
        }

        assert!(
            inflight.pin().get(key).is_none(),
            "cancelled producer must not leave its claim behind"
        );
        assert!(
            matches!(claim_inflight(&inflight, key), InflightClaim::Produce(_)),
            "next request must be able to produce, not wedge on a stale claim"
        );
    }

    /// Waiters parked on a cancelled producer's notify are woken rather than
    /// left to burn the full wait timeout.
    #[tokio::test]
    async fn test_inflight_slot_wakes_waiters_when_dropped() {
        let inflight: Arc<papaya::HashMap<String, Arc<tokio::sync::Notify>>> =
            Arc::new(papaya::HashMap::new());
        let key = "videos/clip.mp4::chapters::mtime=1";

        let producer_notify = match claim_inflight(&inflight, key) {
            InflightClaim::Produce(notify) => notify,
            InflightClaim::Wait(_) => panic!("first claim must produce"),
        };
        let waiter_notify = match claim_inflight(&inflight, key) {
            InflightClaim::Wait(notify) => notify,
            InflightClaim::Produce(_) => panic!("second claim must wait"),
        };
        let notified = waiter_notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();

        drop(InflightSlot::new(
            Arc::clone(&inflight),
            key.to_string(),
            producer_notify,
        ));

        tokio::time::timeout(std::time::Duration::from_secs(5), notified)
            .await
            .expect("waiter must be woken when the producer releases the slot");
    }

    /// `claim_inflight` must admit exactly one producer per key even when many
    /// threads claim it at the same instant: `pin()` is only an epoch guard, so
    /// a `get`-then-`insert` pair can hand `Produce` to two callers.
    #[test]
    fn test_claim_inflight_admits_one_producer_under_concurrent_claims() {
        use std::sync::Barrier;
        use std::sync::atomic::{AtomicUsize, Ordering};

        const THREADS: usize = 8;
        const KEYS: usize = 400;

        let inflight: Arc<papaya::HashMap<String, Arc<tokio::sync::Notify>>> =
            Arc::new(papaya::HashMap::new());
        let barrier = Arc::new(Barrier::new(THREADS));
        let producers = Arc::new(AtomicUsize::new(0));

        std::thread::scope(|scope| {
            for _ in 0..THREADS {
                let inflight = Arc::clone(&inflight);
                let barrier = Arc::clone(&barrier);
                let producers = Arc::clone(&producers);
                scope.spawn(move || {
                    for i in 0..KEYS {
                        let key = format!("key-{i}");
                        // All threads race on the same key at the same moment.
                        barrier.wait();
                        if let InflightClaim::Produce(_) = claim_inflight(&inflight, &key) {
                            producers.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                });
            }
        });

        assert_eq!(
            producers.load(Ordering::Relaxed),
            KEYS,
            "each key must be claimed by exactly one producer"
        );
    }

    /// An abandoned HLS generation must not leave the key stuck `InProgress`:
    /// that state has no TTL and is never evicted, so every later request would
    /// block for `HLS_WAIT_TIMEOUT` and then 404 until restart.
    #[cfg(feature = "media-metadata")]
    #[tokio::test]
    async fn test_hls_generation_slot_released_when_future_dropped() {
        use mbr_core::video_transcode::TranscodeTarget;
        use mbr_core::video_transcode_cache::{HlsCacheKey, HlsCacheStartResult};

        let cache = HlsCache::new(1024 * 1024);
        let key = HlsCacheKey::segment(
            PathBuf::from("/videos/clip.mp4"),
            TranscodeTarget::Resolution720p,
            3,
        );

        {
            let key = key.clone();
            let producing = async {
                let notify = match cache.start_generation(key.clone()) {
                    HlsCacheStartResult::Started(notify) => notify,
                    _ => panic!("first start_generation must start"),
                };
                let _slot = HlsGenerationSlot::new(&cache, key, notify);
                std::future::pending::<()>().await;
            };
            assert!(
                tokio::time::timeout(std::time::Duration::ZERO, producing)
                    .await
                    .is_err()
            );
        }

        // The slot is settled (not `InProgress`), so the next request gets an
        // immediate answer instead of waiting on a generation nobody is running.
        assert!(
            !matches!(
                cache.start_generation(key),
                HlsCacheStartResult::AlreadyInProgress(_)
            ),
            "cancelled generation must not leave the key wedged in progress"
        );
    }

    // ===== live reload broadcast handling =====

    /// A lagging live-reload client must keep receiving events. Consuming the
    /// broadcast with a refutable `Ok(..)` pattern inside `select!` disables the
    /// branch permanently on the first `Lagged`, silently killing live reload
    /// for that tab.
    #[tokio::test]
    async fn test_live_reload_action_keeps_forwarding_after_lag() {
        use mbr_core::change_event::{ChangeEventType, FileChangeEvent};

        let event = |name: &str| FileChangeEvent {
            path: format!("/repo/{name}"),
            relative_path: name.to_string(),
            event: ChangeEventType::Modified,
        };

        let (tx, mut rx) = broadcast::channel::<FileChangeEvent>(2);
        // Overflow the channel so the receiver falls behind.
        for i in 0..5 {
            tx.send(event(&format!("a{i}.md"))).unwrap();
        }

        assert!(
            matches!(live_reload_action(rx.recv().await), LiveReloadAction::Skip),
            "an overflowed receiver must report lag, not terminate"
        );

        // Everything still queued, and everything sent afterwards, is forwarded.
        assert!(matches!(
            live_reload_action(rx.recv().await),
            LiveReloadAction::Forward(_)
        ));
        tx.send(event("after-lag.md")).unwrap();
        while let LiveReloadAction::Forward(forwarded) = live_reload_action(rx.recv().await) {
            if forwarded.relative_path == "after-lag.md" {
                return;
            }
        }
        panic!("event sent after the lag was never forwarded");
    }

    /// When the sender is dropped (server shutting down) the loop closes.
    #[tokio::test]
    async fn test_live_reload_action_closes_when_sender_dropped() {
        let (tx, mut rx) = broadcast::channel::<mbr_core::change_event::FileChangeEvent>(2);
        drop(tx);
        assert!(matches!(
            live_reload_action(rx.recv().await),
            LiveReloadAction::Close
        ));
    }

    // ===== derived cache invalidation =====

    /// A file change must drop the link caches too, not just sibling nav:
    /// `LinkCache` has no TTL, so a survivor serves pre-edit links forever.
    /// The directory-listing subdirectories and the serialized site.json body
    /// are derived from the same data and must go with them.
    #[test]
    fn test_invalidate_derived_caches_clears_link_caches() {
        use mbr_core::link_index::{InboundLink, OutboundLink};

        let listing_caches = ListingCaches {
            sibling_nav_cache: Arc::new(papaya::HashMap::new()),
            subdir_cache: Arc::new(papaya::HashMap::new()),
            site_json_cache: Arc::new(parking_lot::RwLock::new(SiteJsonCache {
                periodic: Arc::default(),
                generation: 0,
                body: Some(axum::body::Bytes::from_static(b"{\"markdown_files\":[]}")),
            })),
        };
        listing_caches
            .sibling_nav_cache
            .pin()
            .insert(PathBuf::from("docs"), Arc::new(vec![serde_json::json!({})]));
        listing_caches
            .subdir_cache
            .pin()
            .insert(PathBuf::new(), Arc::new(vec![serde_json::json!({})]));

        let link_cache = LinkCache::new(1024 * 1024);
        link_cache.insert(
            "/docs/guide/".to_string(),
            vec![OutboundLink {
                to: "/docs/other/".to_string(),
                text: "Other".to_string(),
                anchor: None,
                internal: true,
                origin: None,
            }],
        );

        let inbound_link_cache = InboundLinkCache::new(1024 * 1024, 300);
        inbound_link_cache.insert(
            "/docs/other/".to_string(),
            vec![InboundLink {
                from: "/docs/guide/".to_string(),
                text: "Other".to_string(),
                anchor: None,
                origin: None,
            }],
        );

        invalidate_derived_caches(&listing_caches, &link_cache, &inbound_link_cache, true);

        assert!(listing_caches.sibling_nav_cache.pin().is_empty());
        assert!(
            listing_caches.subdir_cache.pin().is_empty(),
            "directory subdirectory lists must be dropped on file change"
        );
        assert!(
            listing_caches.site_json_cache.read().body.is_none(),
            "the cached site.json body must be dropped on file change"
        );
        assert!(
            link_cache.get("/docs/guide/").is_none(),
            "outbound link cache must be dropped on file change"
        );
        assert!(
            inbound_link_cache.get("/docs/other/").is_none(),
            "inbound link cache must be dropped on file change"
        );
    }

    /// A site.json rebuild that started before a file change must not publish
    /// its pre-change snapshot afterwards: the invalidation already ran, so the
    /// stale body would be served until the *next* change.
    #[test]
    fn test_site_json_cache_rejects_store_from_a_raced_rebuild() {
        let cache = parking_lot::RwLock::new(SiteJsonCache::default());

        // A request finds the slot empty and starts rebuilding.
        let (generation, cached) = cache.read().snapshot();
        assert!(cached.is_none());

        // A file change lands while that rebuild is in flight.
        cache.write().invalidate(false);

        // The rebuild finishes and tries to publish its stale snapshot.
        cache
            .write()
            .store(generation, axum::body::Bytes::from_static(b"stale"));
        assert!(
            cache.read().body.is_none(),
            "a body built before the invalidation must not be published"
        );

        // A rebuild started after the change publishes normally.
        let (generation, _) = cache.read().snapshot();
        cache
            .write()
            .store(generation, axum::body::Bytes::from_static(b"fresh"));
        assert_eq!(cache.read().body.as_deref(), Some(&b"fresh"[..]));
    }

    /// Only a change that can touch a periodic note drops the periodic
    /// index: a periodic stem (or what may be a folder) does, any other
    /// note does not.
    #[test]
    fn test_periodic_index_survives_unrelated_changes() {
        let md = vec!["md".to_string(), "markdown".to_string()];
        let touches = |p: &str| may_change_periodic_index(Path::new(p), &md);
        assert!(touches("daily/2026-10-31.md"));
        assert!(touches("weekly/2026-W44.MD"));
        assert!(touches("1984.markdown"));
        assert!(touches("daily"), "a folder may carry periodic notes");
        assert!(touches("images/photo.png"));
        assert!(!touches("notes/meeting.md"));
        assert!(!touches("2026-10-31 Acme sync.md"), "dated, not periodic");

        let cache = parking_lot::RwLock::new(SiteJsonCache::default());
        let first = cache.read().periodic_cell();
        let index = Arc::new(mbr_core::calendar::PeriodicIndex::default());
        assert!(first.set(Arc::clone(&index)).is_ok());

        cache.write().invalidate(false);
        let kept = cache.read().periodic_cell();
        assert!(
            kept.get().is_some_and(|got| Arc::ptr_eq(got, &index)),
            "kept across an unrelated change"
        );
        assert!(cache.read().body.is_none(), "site.json still dropped");

        cache.write().invalidate(true);
        assert!(cache.read().periodic_cell().get().is_none(), "dropped");
        // A build that started before the change fills the old cell only.
        assert!(first.get().is_some());
    }

    /// The media metadata cache must not inherit the oembed *text* cache
    /// budget: disabling link previews with `--oembed-cache-size 0` used to
    /// disable cover/chapter/caption caching along with it.
    #[cfg(feature = "media-metadata")]
    #[test]
    fn test_media_cache_size_is_independent_of_oembed_cache_size() {
        use mbr_core::video_metadata_cache::{CachedMetadata, VideoMetadataCache};

        let config = mbr_core::config::Config {
            oembed_cache_size: 0,
            ..Default::default()
        };
        let server_config = ServerConfig::from(&config);
        assert_eq!(server_config.oembed_cache_size, 0);
        assert_eq!(server_config.media_cache_size, 64 * 1024 * 1024);

        // The cache built from that budget still caches a cover payload.
        let cache = VideoMetadataCache::new(server_config.media_cache_size);
        let key = "videos/clip.mp4::cover::mtime=1".to_string();
        cache.insert(key.clone(), CachedMetadata::Cover(vec![0u8; 256 * 1024]));
        assert!(
            cache.get(&key).is_some(),
            "media caching must stay enabled when the oembed cache is disabled"
        );

        // And the default budget holds many covers, not a couple of dozen.
        let cache = VideoMetadataCache::new(server_config.media_cache_size);
        for i in 0..100 {
            cache.insert(
                format!("videos/clip-{i}.mp4::cover::mtime=1"),
                CachedMetadata::Cover(vec![0u8; 256 * 1024]),
            );
        }
        assert_eq!(
            cache.len(),
            100,
            "100 covers of 256 KB must fit in the default media cache"
        );
    }

    /// `announce_listening` routes the startup banner on `Server.gui_mode`:
    /// stdout in server mode, `tracing::info!` in GUI mode. That only works if
    /// `init` actually carries the flag off `ServerConfig` onto `Server` — if
    /// it were dropped and defaulted to `false`, the GUI would silently go back
    /// to printing to the console window it is trying to stay out of, and every
    /// existing test would still pass.
    #[tokio::test]
    async fn test_server_init_carries_gui_mode() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::write(temp.path().join("index.md"), "# Test").unwrap();

        for gui_mode in [true, false] {
            let config = mbr_core::config::Config {
                root_dir: temp.path().to_path_buf(),
                ..Default::default()
            };
            let server = Server::init(ServerConfig::from(&config).with_gui_mode(gui_mode))
                .expect("server init should succeed over a temp repo");

            assert_eq!(
                server.gui_mode, gui_mode,
                "Server::init must carry gui_mode through to Server; \
                 announce_listening reads it to decide stdout vs tracing"
            );
        }
    }

    /// Call-site smoke test for the metadata cache path: a cached cover produces
    /// a JPEG response, and a negative marker falls through to `None` (404).
    #[cfg(feature = "media-metadata")]
    #[test]
    fn test_metadata_response_from_cache_variants() {
        use mbr_core::video_metadata_cache::CachedMetadata;

        let jpg = Server::metadata_response_from_cache(CachedMetadata::Cover(vec![0xFF, 0xD8]));
        assert!(jpg.is_some());
        assert_eq!(
            jpg.unwrap().headers().get(header::CONTENT_TYPE).unwrap(),
            "image/jpeg"
        );

        let vtt =
            Server::metadata_response_from_cache(CachedMetadata::Captions("WEBVTT".to_string()));
        assert!(vtt.is_some());

        assert!(Server::metadata_response_from_cache(CachedMetadata::NotAvailable).is_none());
    }

    // ===== resolve_new_target_path (file-management path safety) =====

    #[test]
    fn test_resolve_new_target_rejects_parent_traversal() {
        let dir = tempfile::TempDir::new().unwrap();
        let base = dir.path().canonicalize().unwrap();
        assert!(matches!(
            resolve_new_target_path(&mbr_core::vault::LocalVault::new(&base), "../escape.md"),
            Err(FileOpError::Traversal)
        ));
        assert!(matches!(
            resolve_new_target_path(
                &mbr_core::vault::LocalVault::new(&base),
                "docs/../../escape.md"
            ),
            Err(FileOpError::Traversal)
        ));
        // Nothing was written outside the root.
        assert!(!base.join("../escape.md").exists());
    }

    /// The same refusal for `..` spelled with backslashes, which `VaultPath`
    /// treats as separators on every platform.
    #[test]
    fn test_resolve_new_target_rejects_backslash_traversal() {
        let dir = tempfile::TempDir::new().unwrap();
        let vault = mbr_core::vault::LocalVault::new(dir.path());
        for rel in ["docs\\..\\..\\escape.md", "..\\escape.md", "docs\\..\\x.md"] {
            assert!(
                matches!(
                    resolve_new_target_path(&vault, rel),
                    Err(FileOpError::Traversal)
                ),
                "{rel:?}"
            );
        }
    }

    /// A symlink in the existing part of the path that leads out of the
    /// repository is a traversal, even though the target does not exist yet.
    #[cfg(unix)]
    #[test]
    fn test_resolve_new_target_rejects_symlinked_ancestor_outside_root() {
        let dir = tempfile::TempDir::new().unwrap();
        let outside = tempfile::TempDir::new().unwrap();
        std::os::unix::fs::symlink(outside.path(), dir.path().join("leak")).unwrap();
        let vault = mbr_core::vault::LocalVault::new(dir.path());
        assert!(matches!(
            resolve_new_target_path(&vault, "leak/new.md"),
            Err(FileOpError::Traversal)
        ));
        assert!(!outside.path().join("new.md").exists());
    }

    /// Through a vault with no filesystem: valid targets resolve under the
    /// root, escapes are refused.
    #[test]
    fn test_resolve_new_target_through_a_mem_vault() {
        let vault = mbr_core::vault::MemVault::new().with_dir("docs");
        let resolved = resolve_new_target_path(&vault, "docs/sub/new.md").expect("valid path");
        assert_eq!(resolved.as_str(), "docs/sub/new.md");
        assert!(matches!(
            resolve_new_target_path(&vault, "../x.md"),
            Err(FileOpError::Traversal)
        ));
    }

    #[test]
    fn test_resolve_new_target_rejects_empty_or_root() {
        let dir = tempfile::TempDir::new().unwrap();
        let base = dir.path().canonicalize().unwrap();
        assert!(matches!(
            resolve_new_target_path(&mbr_core::vault::LocalVault::new(&base), ""),
            Err(FileOpError::Traversal)
        ));
        assert!(matches!(
            resolve_new_target_path(&mbr_core::vault::LocalVault::new(&base), "/"),
            Err(FileOpError::Traversal)
        ));
    }

    #[test]
    fn test_resolve_new_target_accepts_valid_new_path() {
        let dir = tempfile::TempDir::new().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let vault = mbr_core::vault::LocalVault::new(&base);
        let resolved = resolve_new_target_path(&vault, "docs/new.md").expect("valid path");
        assert_eq!(vault.key(&resolved), base.join("docs/new.md"));
    }

    #[test]
    fn test_resolve_new_target_normalizes_leading_slash() {
        // A leading slash is treated as repo-root-relative, never an escape.
        let dir = tempfile::TempDir::new().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let vault = mbr_core::vault::LocalVault::new(&base);
        let resolved = resolve_new_target_path(&vault, "/docs/new.md").expect("valid path");
        assert_eq!(vault.key(&resolved), base.join("docs/new.md"));
    }

    // ===== sanitize_upload_name (upload filename validation) =====

    fn md_exts() -> Vec<String> {
        vec!["md".to_string(), "markdown".to_string()]
    }

    #[test]
    fn test_sanitize_upload_name_basename_and_trim() {
        assert_eq!(
            sanitize_upload_name("image.png", &md_exts()).as_deref(),
            Some("image.png")
        );
        // Surrounding whitespace is trimmed.
        assert_eq!(
            sanitize_upload_name("  pic.jpeg  ", &md_exts()).as_deref(),
            Some("pic.jpeg")
        );
        // Multiple dots: only the final segment is the extension.
        assert_eq!(
            sanitize_upload_name("clip.final.cut.mp4", &md_exts()).as_deref(),
            Some("clip.final.cut.mp4")
        );
    }

    #[test]
    fn test_sanitize_upload_name_enforces_media_allowlist() {
        // Executable/site-controlling types must never be uploadable: these are
        // what turned the media uploader into a page-hijacking primitive.
        for name in [
            "index.html",
            "mbr-components.min.js",
            "theme.css",
            "config.toml",
            "evil.svg",
            "archive.tar.gz",
            "payload.sh",
        ] {
            assert_eq!(
                sanitize_upload_name(name, &md_exts()),
                None,
                "{name} must not be uploadable"
            );
        }
        // Media stays uploadable, extension case-insensitively.
        for name in ["pic.png", "PIC.PNG", "clip.mp4", "song.mp3", "doc.pdf"] {
            assert_eq!(
                sanitize_upload_name(name, &md_exts()).as_deref(),
                Some(name),
                "{name} must be uploadable"
            );
        }
    }

    #[test]
    fn test_sanitize_upload_name_rejects_separators_and_traversal() {
        assert_eq!(sanitize_upload_name("../secret.png", &md_exts()), None);
        assert_eq!(sanitize_upload_name("notes/pic.png", &md_exts()), None);
        assert_eq!(sanitize_upload_name("a\\b.png", &md_exts()), None);
        assert_eq!(sanitize_upload_name("..", &md_exts()), None);
        assert_eq!(sanitize_upload_name(".", &md_exts()), None);
        assert_eq!(sanitize_upload_name("my..pic.png", &md_exts()), None);
    }

    #[test]
    fn test_sanitize_upload_name_requires_stem_and_extension() {
        // No extension at all.
        assert_eq!(sanitize_upload_name("noext", &md_exts()), None);
        // Dotfile with no other extension → no extension.
        assert_eq!(sanitize_upload_name(".png", &md_exts()), None);
        // Trailing dot → empty extension.
        assert_eq!(sanitize_upload_name("pic.", &md_exts()), None);
        // Empty / whitespace-only.
        assert_eq!(sanitize_upload_name("", &md_exts()), None);
        assert_eq!(sanitize_upload_name("   ", &md_exts()), None);
    }

    #[test]
    fn test_sanitize_upload_name_rejects_markdown_extensions() {
        // Markdown files must be created via /.mbr/create, not uploaded.
        assert_eq!(sanitize_upload_name("note.md", &md_exts()), None);
        assert_eq!(sanitize_upload_name("note.markdown", &md_exts()), None);
        // Case-insensitive.
        assert_eq!(sanitize_upload_name("note.MD", &md_exts()), None);
        // A non-markdown extension is still accepted.
        assert_eq!(
            sanitize_upload_name("note.pdf", &md_exts()).as_deref(),
            Some("note.pdf")
        );
    }

    // ===== Host header validation (DNS-rebinding defense) =====

    fn host_headers(value: &str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(header::HOST, HeaderValue::from_str(value).unwrap());
        headers
    }

    #[test]
    fn test_host_header_hostname_strips_port_and_brackets() {
        assert_eq!(host_header_hostname("127.0.0.1:5200"), "127.0.0.1");
        assert_eq!(host_header_hostname("localhost:5200"), "localhost");
        assert_eq!(host_header_hostname("localhost"), "localhost");
        assert_eq!(host_header_hostname("[::1]:5200"), "::1");
        assert_eq!(host_header_hostname("[::1]"), "::1");
        assert_eq!(host_header_hostname("::1"), "::1");
        assert_eq!(
            host_header_hostname(" evil.example.com "),
            "evil.example.com"
        );
    }

    #[test]
    fn test_host_header_is_allowed_accepts_local_names() {
        let loopback = [127, 0, 0, 1];
        for value in [
            "localhost",
            "LocalHost:5200",
            "127.0.0.1:5200",
            "127.0.0.53",
            "[::1]:5200",
        ] {
            assert!(
                host_header_is_allowed(&host_headers(value), loopback),
                "{value} should be an allowed Host"
            );
        }
        // A non-loopback bind address is allowed under its own IP literal.
        assert!(host_header_is_allowed(
            &host_headers("192.168.1.5:5200"),
            [192, 168, 1, 5]
        ));
    }

    #[test]
    fn test_host_header_is_allowed_rejects_rebinding_names() {
        let loopback = [127, 0, 0, 1];
        // A DNS-rebinding host resolves to 127.0.0.1 but must not be trusted,
        // and neither may a name that merely embeds an allowed one.
        for value in [
            "evil.example.com",
            "evil.example.com:5200",
            "localhost.evil.example.com",
            "127.0.0.1.evil.example.com",
            "192.168.1.5",
        ] {
            assert!(
                !host_header_is_allowed(&host_headers(value), loopback),
                "{value} must be rejected"
            );
        }
        // A missing Host header is rejected (HTTP/1.1 requires one).
        assert!(!host_header_is_allowed(&HeaderMap::new(), loopback));
    }

    // ===== /.mbr asset allowlist =====

    #[test]
    fn test_is_servable_mbr_asset_allows_known_asset_types() {
        for path in [
            "/theme.css",
            "/components/mbr-components.min.js",
            "/components/mbr-graph.min.js.map",
            "/favicon.png",
            "/fonts/KaTeX_Main-Bold.woff2",
            "/index.html",
        ] {
            assert!(is_servable_mbr_asset(path), "{path} should be servable");
        }
    }

    #[test]
    fn test_is_servable_mbr_asset_rejects_config_and_dotfiles() {
        // config.toml carries the Argon2 edit_token_hash.
        for path in [
            "/config.toml",
            "/config.TOML",
            "/.env",
            "/secrets/.env.local",
            "/notes.md",
            "/id_rsa",
            "/",
        ] {
            assert!(!is_servable_mbr_asset(path), "{path} must not be servable");
        }
    }

    // ===== upload destination guard =====

    #[test]
    fn test_is_template_folder_path_blocks_mbr_and_template_folder() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        std::fs::create_dir_all(base.join(".mbr/components")).unwrap();
        let template_folder = base.join("custom-templates");
        std::fs::create_dir_all(&template_folder).unwrap();

        // Targets inside .mbr/ (which do not exist yet) are rejected.
        for rel in [".mbr/index.html", ".mbr/components/mbr-components.min.js"] {
            assert!(
                is_template_folder_path(&base.join(rel), &base, Some(&base), None),
                "{rel} must be blocked"
            );
        }
        // So are targets inside an explicit --template-folder.
        assert!(is_template_folder_path(
            &template_folder.join("index.html"),
            &base,
            Some(&base),
            Some(&template_folder)
        ));
        // Ordinary note folders are unaffected.
        assert!(!is_template_folder_path(
            &base.join("notes/pic.png"),
            &base,
            Some(&base),
            Some(&template_folder)
        ));
        // A folder that merely starts with the same characters is not `.mbr`.
        assert!(!is_template_folder_path(
            &base.join(".mbrx/pic.png"),
            &base,
            Some(&base),
            None
        ));
    }

    // ===== served-path containment (symlink escape defense in depth) =====

    #[test]
    fn test_is_within_served_roots_accepts_repo_and_static_overlay() {
        let parent = tempfile::tempdir().unwrap();
        let repo = parent.path().join("content");
        let static_dir = parent.path().join("static");
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::create_dir_all(&static_dir).unwrap();
        let inside = repo.join("note.md");
        std::fs::write(&inside, "# hi").unwrap();
        let overlay = static_dir.join("logo.png");
        std::fs::write(&overlay, "png").unwrap();
        let canonical_repo = repo.canonicalize().unwrap();

        assert!(is_within_served_roots(
            &inside,
            &repo,
            Some(&canonical_repo),
            "static",
            Vec::new
        ));
        assert!(is_within_served_roots(
            &repo,
            &repo,
            Some(&canonical_repo),
            "",
            Vec::new
        ));
        // The static_folder overlay may legitimately live outside the root.
        assert!(is_within_served_roots(
            &overlay,
            &repo,
            Some(&canonical_repo),
            "../static",
            Vec::new
        ));
    }

    #[test]
    fn test_is_within_served_roots_rejects_symlink_escape() {
        let parent = tempfile::tempdir().unwrap();
        let repo = parent.path().join("content");
        std::fs::create_dir_all(&repo).unwrap();
        let outside = parent.path().join("secret.txt");
        std::fs::write(&outside, "top secret").unwrap();
        let canonical_repo = repo.canonicalize().unwrap();

        // A path that is lexically inside the repo but canonicalizes outside it
        // (a symlink) must be rejected.
        let link = repo.join("secret.txt");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside, &link).unwrap();
        #[cfg(windows)]
        let _ = std::os::windows::fs::symlink_file(&outside, &link);

        if link.exists() {
            assert!(!is_within_served_roots(
                &link,
                &repo,
                Some(&canonical_repo),
                "static",
                Vec::new
            ));
        }
        // A path that does not exist at all is never servable.
        assert!(!is_within_served_roots(
            &repo.join("missing.txt"),
            &repo,
            Some(&canonical_repo),
            "static",
            Vec::new
        ));
    }

    /// The path-based serving checks — the media viewers' `?path=` and the
    /// serving gate — accept a file reached through an accepted mount and
    /// refuse hidden files anywhere.
    #[cfg(unix)]
    #[test]
    fn test_path_checks_follow_mounts_and_refuse_hidden_files() {
        let outside = tempfile::Builder::new()
            .prefix("mbr-server-test-")
            .tempdir()
            .unwrap();
        let target = outside.path().canonicalize().unwrap();
        std::fs::create_dir(target.join(".secret")).unwrap();
        std::fs::write(target.join("clip.mp4"), b"clip").unwrap();
        std::fs::write(target.join(".secret/key"), b"key").unwrap();
        let repo = tempfile::tempdir().unwrap();
        let root = repo.path().canonicalize().unwrap();
        std::fs::write(root.join(".env"), b"SECRET=1").unwrap();
        std::os::unix::fs::symlink(&target, root.join("videos")).unwrap();
        let mounts = [target.clone()];

        assert!(matches!(
            validate_media_path(".env", &root, ""),
            Err(MbrError::InvalidMediaPath(_))
        ));
        assert!(validate_media_path("videos/clip.mp4", &root, "").is_err());
        assert_eq!(
            validate_media_path_with_mounts("videos/clip.mp4", &root, "", &mounts).unwrap(),
            target.join("clip.mp4")
        );
        assert!(validate_media_path_with_mounts("videos/.secret/key", &root, "", &mounts).is_err());

        let link = root.join("videos/clip.mp4");
        assert!(!is_within_served_roots(
            &link,
            &root,
            Some(&root),
            "",
            Vec::new
        ));
        assert!(is_within_served_roots(
            &link,
            &root,
            Some(&root),
            "",
            || { mounts.to_vec() }
        ));
        assert!(!is_within_served_roots(
            &root.join("videos/.secret/key"),
            &root,
            Some(&root),
            "",
            || mounts.to_vec()
        ));
    }

    // ===== dedupe_name (collision suffixing) =====

    #[test]
    fn test_dedupe_name_no_collision() {
        let dir = Path::new("/repo/notes");
        let chosen = dedupe_name(dir, "pic", "png", |_| false);
        assert_eq!(chosen, dir.join("pic.png"));
    }

    #[test]
    fn test_dedupe_name_first_collision() {
        let dir = Path::new("/repo");
        let taken: std::collections::HashSet<PathBuf> = [dir.join("a.txt")].into_iter().collect();
        let chosen = dedupe_name(dir, "a", "txt", |p| taken.contains(p));
        assert_eq!(chosen, dir.join("a-1.txt"));
    }

    #[test]
    fn test_dedupe_name_suffix_sequence() {
        let dir = Path::new("/repo/notes");
        let taken: std::collections::HashSet<PathBuf> = [
            dir.join("pic.png"),
            dir.join("pic-1.png"),
            dir.join("pic-2.png"),
        ]
        .into_iter()
        .collect();
        let chosen = dedupe_name(dir, "pic", "png", |p| taken.contains(p));
        assert_eq!(chosen, dir.join("pic-3.png"));
    }

    // --- Compression predicate --------------------------------------------

    fn headers_with_content_type(value: &str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(header::CONTENT_TYPE, HeaderValue::from_str(value).unwrap());
        headers
    }

    /// Builds a response big enough to clear tower-http's 32-byte `SizeAbove`
    /// floor, so the content-type rule is what decides the outcome.
    fn response_with_content_type(value: &str) -> Response<Body> {
        Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, value)
            .header(header::CONTENT_LENGTH, 1_000_000)
            .body(Body::from(vec![0u8; 64]))
            .unwrap()
    }

    #[test]
    fn video_and_audio_content_types_are_incompressible() {
        // Regression: gzipping video makes tower-http drop `content-length`
        // and `accept-ranges`, which breaks seeking and duration in WebKit.
        for content_type in [
            "video/mp4",
            "video/quicktime",
            "video/mp4; charset=binary",
            "audio/mpeg",
            "application/pdf",
            "application/zip",
            "application/gzip",
            "application/x-gzip",
            "application/octet-stream",
        ] {
            assert!(
                is_incompressible_content_type(&headers_with_content_type(content_type)),
                "{content_type} must bypass compression"
            );
        }
    }

    #[test]
    fn text_content_types_stay_compressible() {
        for content_type in [
            "text/html; charset=utf-8",
            "text/css",
            "application/json",
            "application/javascript",
            "image/svg+xml",
        ] {
            assert!(
                !is_incompressible_content_type(&headers_with_content_type(content_type)),
                "{content_type} should still be compressed"
            );
        }
    }

    #[test]
    fn missing_content_type_stays_compressible() {
        assert!(!is_incompressible_content_type(&HeaderMap::new()));
    }

    #[test]
    fn compression_predicate_skips_media_and_keeps_defaults() {
        use tower_http::compression::predicate::Predicate;

        let predicate = compression_predicate();

        assert!(!predicate.should_compress(&response_with_content_type("video/mp4")));
        assert!(!predicate.should_compress(&response_with_content_type("audio/mpeg")));
        // DefaultPredicate exclusions must survive the composition.
        assert!(!predicate.should_compress(&response_with_content_type("image/png")));
        assert!(!predicate.should_compress(&response_with_content_type("text/event-stream")));
        // ...and normal text still compresses.
        assert!(predicate.should_compress(&response_with_content_type("text/html")));
    }
}

#[cfg(test)]
mod proptests {
    use super::*;
    use proptest::prelude::*;

    proptest! {
        // ==================== validate_media_path Property Tests ====================

        /// Any path containing ".." should be rejected
        #[test]
        fn prop_validate_media_path_rejects_dotdot(
            prefix in "[a-zA-Z0-9_-]{0,10}",
            suffix in "[a-zA-Z0-9_-]{0,10}"
        ) {
            let temp_dir = tempfile::tempdir().unwrap();
            // Test various ".." patterns
            let test_paths = vec![
                format!("{}/../{}", prefix, suffix),
                format!("../{}/{}", prefix, suffix),
                format!("{}/{}/..", prefix, suffix),
                format!("{}%2F..%2F{}", prefix, suffix), // URL-encoded /
            ];

            for path in test_paths {
                // Any path with ".." should be rejected as directory traversal
                // Note: URL-decoded path is what matters
                if path.contains("..") {
                    let result = validate_media_path(&path, temp_dir.path(), "");
                    // Path either doesn't exist or is rejected as traversal
                    prop_assert!(
                        result.is_err(),
                        "Path containing '..' should be rejected: {:?}",
                        path
                    );
                }
            }
        }

        /// validate_media_path is deterministic - same input always gives same output
        #[test]
        fn prop_validate_media_path_deterministic(
            path in "[a-zA-Z0-9_/-]{1,30}"
        ) {
            let temp_dir = tempfile::tempdir().unwrap();
            let result1 = validate_media_path(&path, temp_dir.path(), "");
            let result2 = validate_media_path(&path, temp_dir.path(), "");

            // Both should be the same (both errors or both same Ok value)
            match (&result1, &result2) {
                (Ok(p1), Ok(p2)) => prop_assert_eq!(p1, p2),
                (Err(_), Err(_)) => (), // Both errors is fine
                _ => prop_assert!(false, "Results should be consistent: {:?} vs {:?}", result1, result2),
            }
        }

        /// URL-encoded paths decode correctly
        #[test]
        fn prop_validate_media_path_decodes_url_encoding(
            filename in "[a-zA-Z0-9]{1,15}"
        ) {
            let temp_dir = tempfile::tempdir().unwrap();

            // Create a test file
            let test_file = temp_dir.path().join(&filename);
            std::fs::write(&test_file, "test").unwrap();

            // Test with URL-encoded path (spaces as %20)
            let encoded = format!("%20{}", filename); // Leading space encoded
            let result = validate_media_path(&encoded, temp_dir.path(), "");

            // The decoded path " filename" doesn't exist, so should fail
            prop_assert!(result.is_err(), "Encoded path with non-existent target should fail");

            // Test with the actual filename - should succeed
            let result = validate_media_path(&filename, temp_dir.path(), "");
            prop_assert!(result.is_ok(), "Valid path should succeed: {:?}", filename);
        }

        /// Valid paths within repo root succeed
        #[test]
        fn prop_validate_media_path_valid_paths_succeed(
            filename in "[a-zA-Z0-9_-]{1,15}"
        ) {
            let temp_dir = tempfile::tempdir().unwrap();

            // Create a test file
            let test_file = temp_dir.path().join(&filename);
            std::fs::write(&test_file, "test content").unwrap();

            // Validate the path
            let result = validate_media_path(&filename, temp_dir.path(), "");
            prop_assert!(result.is_ok(), "Valid file path should succeed: {:?}", filename);

            // Result should be the canonical path to the file
            if let Ok(canonical) = result {
                let expected_canonical = test_file.canonicalize().unwrap();
                prop_assert_eq!(canonical, expected_canonical);
            }
        }

        /// Paths with leading slash are handled correctly
        #[test]
        fn prop_validate_media_path_handles_leading_slash(
            filename in "[a-zA-Z0-9_-]{1,15}"
        ) {
            let temp_dir = tempfile::tempdir().unwrap();

            // Create a test file
            let test_file = temp_dir.path().join(&filename);
            std::fs::write(&test_file, "test content").unwrap();

            // Test with leading slash
            let path_with_slash = format!("/{}", filename);
            let result = validate_media_path(&path_with_slash, temp_dir.path(), "");
            prop_assert!(result.is_ok(), "Path with leading slash should work: {:?}", path_with_slash);

            // Test without leading slash
            let result_no_slash = validate_media_path(&filename, temp_dir.path(), "");
            prop_assert!(result_no_slash.is_ok(), "Path without leading slash should work: {:?}", filename);

            // Both should resolve to the same canonical path
            if let (Ok(p1), Ok(p2)) = (result, result_no_slash) {
                prop_assert_eq!(p1, p2, "Leading slash should not change result");
            }
        }
    }
}
