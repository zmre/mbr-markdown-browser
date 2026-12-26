use serde::{Deserialize, Serialize, Serializer};
use std::sync::atomic::{AtomicBool, Ordering};
use std::{
    net::IpAddr,
    path::{Path, PathBuf},
};

use figment::{
    Figment,
    providers::{Env, Format, Serialized, Toml},
};

use crate::calendar::CalendarConfig;
use crate::errors::ConfigError;
use crate::pdf_config::PdfConfig;
use crate::slides::SlideSettings;
use crate::task_query::IncludeFilter;

const DEFAULT_PORT: u16 = 5200;
const DEFAULT_OEMBED_TIMEOUT_MS: u64 = 500;
const DEFAULT_OEMBED_CACHE_SIZE: usize = 2 * 1024 * 1024; // 2 MB
/// Default budget for the in-memory media metadata cache: 64 MB.
///
/// Deliberately independent of [`DEFAULT_OEMBED_CACHE_SIZE`]: the oembed cache
/// holds short text metadata, while this one holds full JPEG cover images
/// (a PDF cover renders up to 1200 px wide). Sharing the 2 MB oembed budget fit
/// only a couple of dozen covers before FIFO eviction, and setting
/// `oembed_cache_size = 0` to turn off link previews silently disabled media
/// caching as well.
const DEFAULT_MEDIA_CACHE_SIZE: usize = 64 * 1024 * 1024; // 64 MB
const DEFAULT_UPLOAD_MAX_BYTES: usize = 25 * 1024 * 1024; // 25 MiB (26214400)

/// Serde default for [`Config::media_cache_size`].
fn default_media_cache_size() -> usize {
    DEFAULT_MEDIA_CACHE_SIZE
}

/// Configuration for a single sort field in multi-level sorting.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SortField {
    /// Field to sort by: "title", "filename", "created", "modified", or any frontmatter field
    pub field: String,
    /// Sort order: "asc" or "desc"
    #[serde(default = "default_sort_order")]
    pub order: String,
    /// Comparison type: "string" or "numeric"
    #[serde(default = "default_sort_compare")]
    pub compare: String,
}

fn default_sort_order() -> String {
    "asc".to_string()
}

fn default_sort_compare() -> String {
    "string".to_string()
}

fn default_link_tracking() -> bool {
    true
}

fn default_relationship_tracking() -> bool {
    true
}

fn default_tasks_enabled() -> bool {
    true
}

fn default_review_enabled() -> bool {
    true
}

fn default_tasks_stamp_done() -> bool {
    true
}

/// Default for [`Config::tasks_default_include`].
///
/// Checkboxes only, not the wire default of [`IncludeFilter::All`]: the panel
/// widens to `all` on its own when a tasks-only query comes back empty, so a
/// repository that uses `TODO:` markers and no checkboxes still opens on its
/// work — while one that uses both is not made to read them mixed together.
fn default_tasks_default_include() -> IncludeFilter {
    IncludeFilter::Tasks
}

/// Default markers that flag work as incomplete.
///
/// A marker is highlighted anywhere in a line, case-sensitively and with a
/// conditional word boundary on each side; see [`crate::tasks::MarkerRule`]. A
/// block that *starts* with one is wrapped whole, any other occurrence is
/// wrapped on its own, and the first wrapper on a source line also carries an
/// `id="mbr-marker-{line}"` deep-link anchor.
pub fn default_incomplete_markers() -> Vec<String> {
    vec![
        "TK".to_string(),
        "TODO:".to_string(),
        "FIXME".to_string(),
        "XXXX".to_string(),
    ]
}

fn default_build_tag_pages() -> bool {
    true
}

fn default_sidebar_style() -> String {
    "panel".to_string()
}

const DEFAULT_SIDEBAR_MAX_ITEMS: usize = 100;

fn default_sidebar_max_items() -> usize {
    DEFAULT_SIDEBAR_MAX_ITEMS
}

fn default_base_url() -> String {
    "/".to_string()
}

/// Normalizes [`Config::base_url`] to a root-anchored URL path with a trailing
/// slash: `my-repo` → `/my-repo/`, `""` → `/`, `/a//b` → `/a/b/`.
///
/// It is a path, not a URL: a scheme or host (`https://…`, `//host/`) is
/// refused, as are `?`, `#`, `.`/`..` segments, whitespace, control
/// characters, backslashes, quotes and angle brackets. The last few are not
/// style: the value is written verbatim into `404.html`'s `href`/`src`
/// attributes and into an inline script's string literal.
pub fn normalize_base_url(raw: &str) -> Result<String, ConfigError> {
    let invalid = |reason: &str| ConfigError::InvalidBaseUrl {
        value: raw.to_string(),
        reason: reason.to_string(),
    };
    let trimmed = raw.trim();
    if trimmed.contains("://") || trimmed.starts_with("//") {
        return Err(invalid(
            "it must be a URL path such as /my-repo/, not a full URL",
        ));
    }
    if let Some(c) = trimmed.chars().find(|c| {
        c.is_control()
            || c.is_whitespace()
            || matches!(c, '"' | '\'' | '`' | '<' | '>' | '\\' | '?' | '#')
    }) {
        return Err(invalid(&format!("it may not contain {c:?}")));
    }
    let segments: Vec<&str> = trimmed.split('/').filter(|s| !s.is_empty()).collect();
    if segments.iter().any(|s| *s == "." || *s == "..") {
        return Err(invalid("it may not contain . or .. segments"));
    }
    if segments.is_empty() {
        Ok("/".to_string())
    } else {
        Ok(format!("/{}/", segments.join("/")))
    }
}

fn default_graph_depth() -> usize {
    2
}

/// Default for [`Config::flashcards_concentric_threshold`]: with the default
/// six-card stack, 70% means five of six cards known (rated Good or Easy last,
/// this session).
const DEFAULT_FLASHCARDS_CONCENTRIC_THRESHOLD: f64 = 0.7;

fn default_flashcards_concentric_threshold() -> f64 {
    DEFAULT_FLASHCARDS_CONCENTRIC_THRESHOLD
}

fn default_flashcards_progress_indicators() -> bool {
    true
}

/// Whether the native menu bar is shown in the window.
///
/// Only Linux ever consults this. macOS puts the menu in the system-wide bar
/// at the top of the screen, where it costs the window nothing, and Windows
/// treats an in-window menu bar as the native convention; on both, the value is
/// ignored. On Linux the bar is a `GtkMenuBar` packed into the window itself,
/// which under a tiling compositor with no global-menu protocol is a strip of
/// chrome above every page.
///
/// Hiding it costs discoverability and nothing else: `muda` attaches the
/// accelerator group to the *window*, not to the bar, so every shortcut keeps
/// working while the bar is hidden. See `browser::menu_bar_starts_visible`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum MenuBarVisibility {
    /// Follow the platform convention: hidden on Linux, shown elsewhere.
    #[default]
    Auto,
    /// Always start with the bar visible.
    Always,
    /// Never show the bar. F10 does not reveal it.
    Never,
}

/// Serde default for [`Config::gui_menu_bar`].
fn default_gui_menu_bar() -> MenuBarVisibility {
    MenuBarVisibility::Auto
}

fn default_upload_max_bytes() -> usize {
    DEFAULT_UPLOAD_MAX_BYTES
}

/// Serde default for [`Config::template_output_max_bytes`].
fn default_template_output_max_bytes() -> usize {
    crate::template_guard::DEFAULT_TEMPLATE_OUTPUT_MAX_BYTES
}

/// Configuration for a tag source - a frontmatter field that contains tags.
///
/// # Examples
///
/// Basic tag source:
/// ```toml
/// tag_sources = [
///     { field = "tags" }
/// ]
/// ```
///
/// Tag source with custom labels:
/// ```toml
/// tag_sources = [
///     { field = "taxonomy.performers", label = "Performer", label_plural = "Performers" }
/// ]
/// ```
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct TagSource {
    /// The frontmatter field to extract tags from.
    /// Supports dot-notation for nested fields (e.g., "taxonomy.tags").
    pub field: String,

    /// Singular label for the tag source (e.g., "Tag", "Performer").
    /// Auto-derived from field name if not specified.
    #[serde(default)]
    pub label: Option<String>,

    /// Plural label for the tag source (e.g., "Tags", "Performers").
    /// Auto-derived from field name if not specified.
    #[serde(default)]
    pub label_plural: Option<String>,
}

impl TagSource {
    /// Returns the singular label for this tag source.
    ///
    /// Priority:
    /// 1. Explicit `label` field
    /// 2. Title-cased field name (last segment for dot-notation)
    pub fn singular_label(&self) -> String {
        if let Some(ref label) = self.label {
            return label.clone();
        }

        // Extract last segment for dot-notation (taxonomy.tags -> tags)
        let field_name = self.field.rsplit('.').next().unwrap_or(&self.field);

        // Title case the field name
        title_case(field_name)
    }

    /// Returns the plural label for this tag source.
    ///
    /// Priority:
    /// 1. Explicit `label_plural` field
    /// 2. Singular label + "s"
    pub fn plural_label(&self) -> String {
        if let Some(ref label) = self.label_plural {
            return label.clone();
        }

        // Simple pluralization: add "s"
        format!("{}s", self.singular_label())
    }

    /// Returns the URL source identifier for this tag source.
    ///
    /// This is the normalized field name used in URLs.
    /// For dot-notation fields, uses the full path with dots (e.g., "taxonomy.performers").
    /// Lowercased for URL consistency and sanitized against path traversal.
    pub fn url_source(&self) -> String {
        crate::wikilink::sanitize_path_component(&self.field.to_lowercase())
    }
}

/// Simple title-case conversion for a field name.
///
/// Converts "tags" to "Tag", "performers" to "Performer", etc.
/// Removes trailing 's' for simple singular form.
fn title_case(s: &str) -> String {
    if s.is_empty() {
        return String::new();
    }

    // Remove trailing 's' for simple singular form
    let base = s.strip_suffix('s').unwrap_or(s);
    if base.is_empty() {
        return "S".to_string();
    }

    // Capitalize first letter
    let mut chars = base.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => String::new(),
    }
}

/// Returns the default tag sources configuration.
///
/// Default: a single source extracting from the "tags" frontmatter field.
pub fn default_tag_sources() -> Vec<TagSource> {
    vec![TagSource {
        field: "tags".to_string(),
        label: None,
        label_plural: None,
    }]
}

/// Converts tag sources to a HashSet of field names for wikilink matching.
///
/// The HashSet contains the field names from each TagSource, which are used
/// to detect valid tag link patterns like `[[Tags:rust]]` or `[text](tags:value)`.
pub fn tag_sources_to_set(sources: &[TagSource]) -> std::collections::HashSet<String> {
    sources.iter().map(|s| s.field.clone()).collect()
}

/// Converts tag sources to a Vec of URL source identifiers.
///
/// Each TagSource is converted to its lowercase URL identifier via `url_source()`.
/// This is used for path resolution to detect tag URLs like `/tags/rust/`.
pub fn tag_sources_to_url_sources(sources: &[TagSource]) -> Vec<String> {
    sources.iter().map(|s| s.url_source()).collect()
}

/// Configuration for a relation type used by typed note relationships.
///
/// A relation type names an edge predicate (e.g. "parent", "spouse") and
/// declares its semantics for automatic reverse-edge derivation:
/// - `symmetric = true` — the reverse reads the same (spouse, sibling).
/// - `inverse = Some("child")` — the reverse reads as the inverse (parent ↔
///   child). Symmetric and inverse are mutually exclusive.
///
/// Unknown relation types (not listed here) are tolerated: they are tracked
/// directed with no relabelling.
///
/// # Examples
///
/// ```toml
/// relationship_types = [
///     { name = "parent", inverse = "child", label = "Parent", label_plural = "Parents" },
///     { name = "child", inverse = "parent", label = "Child", label_plural = "Children" },
///     { name = "spouse", symmetric = true, label = "Spouse", label_plural = "Spouses" },
/// ]
/// ```
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct RelationType {
    /// The relation-type name / predicate (e.g. "parent").
    pub name: String,

    /// Whether the relation is symmetric (the reverse reads the same).
    #[serde(default)]
    pub symmetric: bool,

    /// The inverse relation-type name, if this is one half of an inverse pair.
    #[serde(default)]
    pub inverse: Option<String>,

    /// Singular display label (e.g. "Parent"). Auto-derived from `name` if unset.
    #[serde(default)]
    pub label: Option<String>,

    /// Plural display label (e.g. "Parents"). Auto-derived from the singular
    /// label if unset. Set explicitly for irregular plurals (e.g. "Children").
    #[serde(default)]
    pub label_plural: Option<String>,

    /// Which way the edge points in a hierarchy, read from the declaring
    /// note's side: `up` means the **object** ranks above the subject (my
    /// parent, my manager, my employer). `None` = not hierarchical.
    ///
    /// Charts orient edges by this rather than by guessing from names, so a
    /// custom pair such as `mentor`/`mentee` draws the right way up. The two
    /// halves of an inverse pair must point opposite ways; the registry fills
    /// in a missing half and repairs a contradictory one (with a warning).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hierarchy: Option<Hierarchy>,

    /// Free-form grouping the charts use to pick which edges they draw:
    /// `family` (family chart, timeline) and `work` (org chart). Inherited by
    /// the reciprocal half of an inverse pair when that half leaves it unset.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub category: Option<String>,
}

/// Direction of a hierarchical relation type. See [`RelationType::hierarchy`].
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Hierarchy {
    /// The object ranks above the subject (`parent`, `reports_to`).
    Up,
    /// The object ranks below the subject (`child`, `manages`).
    Down,
}

impl Hierarchy {
    /// The direction the other half of an inverse pair points.
    pub fn flipped(self) -> Self {
        match self {
            Self::Up => Self::Down,
            Self::Down => Self::Up,
        }
    }

    /// The config/JSON spelling (`"up"` / `"down"`).
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Up => "up",
            Self::Down => "down",
        }
    }
}

impl RelationType {
    /// Returns the singular label (explicit `label`, else title-cased `name`).
    pub fn singular_label(&self) -> String {
        self.label
            .clone()
            .unwrap_or_else(|| title_case_word(&self.name))
    }

    /// Returns the plural label (explicit `label_plural`, else singular + "s").
    pub fn plural_label(&self) -> String {
        self.label_plural
            .clone()
            .unwrap_or_else(|| format!("{}s", self.singular_label()))
    }
}

/// Title-cases a single word (capitalizes the first letter), preserving the
/// rest. Unlike [`title_case`], it does not strip a trailing plural "s".
pub(crate) fn title_case_word(s: &str) -> String {
    let mut chars = s.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => String::new(),
    }
}

/// Returns the default relation types: family and work.
///
/// | name         | inverse      | symmetric | hierarchy | category |
/// |--------------|--------------|-----------|-----------|----------|
/// | `parent`     | `child`      |           | up        | family   |
/// | `child`      | `parent`     |           | down      | family   |
/// | `spouse`     |              | yes       |           | family   |
/// | `sibling`    |              | yes       |           | family   |
/// | `reports_to` | `manages`    |           | up        | work     |
/// | `manages`    | `reports_to` |           | down      | work     |
/// | `assistant`  | `assists`    |           | down      | work     |
/// | `assists`    | `assistant`  |           | up        | work     |
/// | `employer`   | `employee`   |           | up        | work     |
/// | `employee`   | `employer`   |           | down      | work     |
/// | `colleague`  |              | yes       |           | work     |
///
/// A repository that sets `relationship_types` replaces this list wholesale.
pub fn default_relationship_types() -> Vec<RelationType> {
    use Hierarchy::{Down, Up};
    // (name, inverse, symmetric, hierarchy, category, label, label_plural)
    type Row = (
        &'static str,
        Option<&'static str>,
        bool,
        Option<Hierarchy>,
        &'static str,
        &'static str,
        &'static str,
    );
    const FAMILY: &str = "family";
    const WORK: &str = "work";
    let table: [Row; 11] = [
        (
            "parent",
            Some("child"),
            false,
            Some(Up),
            FAMILY,
            "Parent",
            "Parents",
        ),
        (
            "child",
            Some("parent"),
            false,
            Some(Down),
            FAMILY,
            "Child",
            "Children",
        ),
        ("spouse", None, true, None, FAMILY, "Spouse", "Spouses"),
        ("sibling", None, true, None, FAMILY, "Sibling", "Siblings"),
        (
            "reports_to",
            Some("manages"),
            false,
            Some(Up),
            WORK,
            "Reports to",
            "Reports to",
        ),
        (
            "manages",
            Some("reports_to"),
            false,
            Some(Down),
            WORK,
            "Manages",
            "Manages",
        ),
        (
            "assistant",
            Some("assists"),
            false,
            Some(Down),
            WORK,
            "Assistant",
            "Assistants",
        ),
        (
            "assists",
            Some("assistant"),
            false,
            Some(Up),
            WORK,
            "Assists",
            "Assists",
        ),
        (
            "employer",
            Some("employee"),
            false,
            Some(Up),
            WORK,
            "Employer",
            "Employers",
        ),
        (
            "employee",
            Some("employer"),
            false,
            Some(Down),
            WORK,
            "Employee",
            "Employees",
        ),
        (
            "colleague",
            None,
            true,
            None,
            WORK,
            "Colleague",
            "Colleagues",
        ),
    ];
    table
        .into_iter()
        .map(
            |(name, inverse, symmetric, hierarchy, category, label, label_plural)| RelationType {
                name: name.to_string(),
                symmetric,
                inverse: inverse.map(str::to_string),
                label: Some(label.to_string()),
                label_plural: Some(label_plural.to_string()),
                hierarchy,
                category: Some(category.to_string()),
            },
        )
        .collect()
}

impl Default for SortField {
    fn default() -> Self {
        Self {
            field: "title".to_string(),
            order: default_sort_order(),
            compare: default_sort_compare(),
        }
    }
}

/// Returns the default sort configuration: title ascending, string comparison.
pub fn default_sort_config() -> Vec<SortField> {
    vec![SortField::default()]
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct IpArray(pub [u8; 4]);

#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct Config {
    pub root_dir: PathBuf,
    /// Hidden (leading-dot) directories the user *named on the command line*,
    /// as root-relative paths. Exempted from the scanner's leading-dot rule —
    /// see [`explicit_hidden_dirs`] for why, and [`crate::repo::should_ignore`]
    /// for where.
    ///
    /// `serde(skip)`, like nothing else in this struct: it is derived at
    /// startup from the invocation, so `.mbr/config.toml` and `MBR_*` must not
    /// be able to name it. A repository that could set it would be declaring
    /// which of *its own* hidden directories the operator's scan walks into,
    /// which is the config file asserting a fact about the command line.
    #[serde(skip)]
    pub explicit_hidden_dirs: Vec<PathBuf>,
    /// The operator's kill switch for read-only symlink mounts
    /// ([`crate::vault::MountPolicy`]): `--no-symlink-mounts` or
    /// `MBR_NO_SYMLINK_MOUNTS`. When set, a link out of the repository is
    /// refused exactly as before mounts existed.
    ///
    /// `serde(skip)` for the reason `explicit_hidden_dirs` is: the switch
    /// protects the operator *from* the repository, so the repository's own
    /// `.mbr/config.toml` must not be able to turn mounts back on. Skipping it
    /// also keeps figment's `MBR_*` layer from reading it (that layer cannot be
    /// told apart from the file by the time `Config` is extracted), so
    /// [`Config::read`] reads the environment variable itself
    /// ([`no_symlink_mounts_from_env`]) and the CLI sets it afterwards. Negative
    /// on purpose: a skipped field deserializes to `false`, which must mean
    /// "mounts on" — the default.
    #[serde(skip)]
    pub no_symlink_mounts: bool,
    pub host: IpArray,
    pub port: u16,
    pub static_folder: String,
    /// File extensions rendered as markdown (default `md`, `markdown`). The
    /// order is the precedence when two notes differ only in extension
    /// (`foo.md`, `foo.markdown`): both would be served at `/foo/`, so only the
    /// first is indexed and served (`repo::markdown_extension_rank`).
    pub markdown_extensions: Vec<String>,
    pub theme: String,
    pub index_file: String,
    pub ignore_dirs: Vec<String>,
    pub ignore_globs: Vec<String>,
    /// Directories to ignore in the file watcher. These directories will not trigger
    /// live reload events when files inside them change.
    pub watcher_ignore_dirs: Vec<String>,
    /// Timeout in milliseconds for fetching oembed/OpenGraph metadata from URLs.
    /// If the fetch doesn't complete in time, falls back to a plain link.
    /// Set to 0 to disable oembed fetching entirely (uses plain links for all URLs
    /// except YouTube and Giphy which are embedded without network calls).
    pub oembed_timeout_ms: u64,
    /// Maximum size in bytes for the oembed cache. The cache stores fetched page
    /// metadata to avoid redundant network requests when rendering multiple files.
    /// Set to 0 to disable caching entirely. Default: 2MB (2097152 bytes).
    pub oembed_cache_size: usize,
    /// Maximum size in bytes for the media metadata cache (server/GUI mode).
    ///
    /// Holds dynamically generated video/PDF metadata: cover images (JPEG
    /// payloads), chapters and captions. Sized separately from
    /// `oembed_cache_size` because a single cover can be hundreds of kilobytes,
    /// so the 2 MB oembed budget evicted covers almost immediately — and
    /// turning oembed caching off must not turn media caching off with it.
    /// Set to 0 to disable caching entirely. Default: 64MB (67108864 bytes).
    #[serde(default = "default_media_cache_size")]
    pub media_cache_size: usize,
    /// Optional template folder that overrides the default .mbr/ and compiled defaults.
    /// Files found here take precedence; missing files fall back to compiled defaults.
    #[serde(default)]
    pub template_folder: Option<PathBuf>,
    /// Sort configuration for file listings. Supports multi-level sorting by any field.
    /// Default: sort by title (falling back to filename), ascending, string comparison.
    #[serde(default = "default_sort_config")]
    pub sort: Vec<SortField>,
    /// Build concurrency: number of files to process in parallel during static builds.
    /// None = auto-detect based on CPU cores (2x cores, capped at 32).
    #[serde(default)]
    pub build_concurrency: Option<usize>,
    /// Enable dynamic video transcoding to serve lower-resolution variants (720p, 480p).
    /// Only active in server/GUI mode. Videos are transcoded on-demand as HLS segments
    /// and cached in memory. Default: false (disabled).
    #[serde(default)]
    pub transcode: bool,
    /// Skip internal link validation during static site builds.
    /// When true, the build will not check if internal links point to valid files.
    /// Default: false (link checking enabled).
    #[serde(default)]
    pub skip_link_checks: bool,
    /// Enable bidirectional link tracking (backlinks).
    /// When enabled, generates links.json endpoints/files for each page with inbound/outbound links.
    /// Server mode: lazy grep-based discovery on-demand with caching.
    /// Build mode: eager collection during render, inverted for inbound links.
    /// Default: true (enabled).
    #[serde(default = "default_link_tracking")]
    pub link_tracking: bool,
    /// Tag sources configuration for extracting tags from frontmatter fields.
    /// Supports dot-notation for nested fields (e.g., "taxonomy.tags").
    /// Default: extract from "tags" field.
    #[serde(default = "default_tag_sources")]
    pub tag_sources: Vec<TagSource>,
    /// Enable typed relationship tracking (named frontmatter relationships).
    /// When enabled, per-note relationships are exposed via links.json and
    /// site.json, and rendered in the info panel.
    /// Default: true (enabled). Cheap when unused.
    #[serde(default = "default_relationship_tracking")]
    pub relationship_tracking: bool,
    /// Relation types configuration for typed note relationships.
    /// Declares symmetric / inverse-pair semantics and display labels.
    /// Default: genealogy defaults (parent↔child, spouse, sibling).
    #[serde(default = "default_relationship_types")]
    pub relationship_types: Vec<RelationType>,
    /// Generate tag landing pages during static site builds.
    /// When enabled, creates /{source}/{value}/ pages for each tag value
    /// and /{source}/ index pages listing all tags.
    /// Default: true (enabled).
    #[serde(default = "default_build_tag_pages")]
    pub build_tag_pages: bool,
    /// Sidebar navigation style.
    /// - "panel": Three-pane modal browser (default, existing mbr-browse)
    /// - "single": Persistent single-column sidebar (new mbr-browse-single)
    #[serde(default = "default_sidebar_style")]
    pub sidebar_style: String,
    /// Maximum items per section in sidebar navigation.
    /// Default: 100. Only applies when sidebar_style = "single".
    #[serde(default = "default_sidebar_max_items")]
    pub sidebar_max_items: usize,
    /// Depth (hops) of the link/relationship neighborhood shown in the
    /// sidebar mini graph. Range 1-5.
    /// Default: 2.
    #[serde(default = "default_graph_depth")]
    pub graph_depth: usize,
    /// Share of the stack that must be known (rated Good or Easy last, this
    /// session) before the flashcard deck's Concentric mode folds another card
    /// into it; checked after every rating, one card at a time.
    /// Range: greater than 0, at most 1. Default: 0.7.
    #[serde(default = "default_flashcards_concentric_threshold")]
    pub flashcards_concentric_threshold: f64,
    /// Whether flashcard notes show review-progress indicators in the reading
    /// view (a rating-coloured border on reviewed questions, a pie per heading).
    /// Default: true.
    #[serde(default = "default_flashcards_progress_indicators")]
    pub flashcards_progress_indicators: bool,
    /// Whether the GUI window shows the native menu bar. `"auto"` (default)
    /// follows the platform convention — hidden on Linux, shown on macOS and
    /// Windows; `"always"` and `"never"` pin it.
    ///
    /// GUI mode only, and only Linux reads it; see [`MenuBarVisibility`] for
    /// why. On Linux, F10 toggles the bar at runtime unless this is `"never"`.
    #[serde(default = "default_gui_menu_bar")]
    pub gui_menu_bar: MenuBarVisibility,
    /// Text to prepend to all page titles (e.g., "My Site: ").
    /// Default: empty string (no prefix).
    #[serde(default)]
    pub title_prefix: String,
    /// Text to append to all page titles (e.g., " | My Site").
    /// Default: empty string (no suffix).
    #[serde(default)]
    pub title_suffix: String,
    /// The URL path a static build is deployed under: `/` at a host's root,
    /// `/my-repo/` for a GitHub project page. Default: `"/"`.
    ///
    /// Read only by the static build's `404.html`. Every other page links
    /// relatively and works under any prefix, but a host serves `404.html` at
    /// whatever URL was missing (`/a/b/c/`), so its asset and home links must be
    /// anchored at the site root. Normalized by [`normalize_base_url`] (leading
    /// and trailing `/`) when the configuration is read.
    #[serde(default = "default_base_url")]
    pub base_url: String,
    /// Markers that flag work as incomplete, matched anywhere in a line and
    /// wrapped in `<span class="mbr-incomplete">…</span>`. A paragraph,
    /// heading, list item, or table cell whose *first* text starts with one is
    /// wrapped whole. Never matched inside code, image alt text, link
    /// destinations or frontmatter.
    /// Default: `["TK", "TODO", "FIXME", "XXX"]`.
    #[serde(default = "default_incomplete_markers")]
    pub incomplete_markers: Vec<String>,
    /// Fence languages an embedding app renders itself
    /// ([`crate::fences`]): such a fence becomes `<pre data-mbr-claimed="LANG">`
    /// and mbr does not highlight it (nor treat it as mermaid or math).
    /// Default: none.
    #[serde(default)]
    pub claimed_languages: Vec<String>,
    /// Fences rendered folded inside `<details class="mbr-fence-collapsed">`,
    /// by language and note `type:` ([`crate::fences::CollapsedFence`]).
    /// Default: `ledgeline-report` fences on `type: report` notes. `[]` turns
    /// it off.
    #[serde(default = "crate::fences::default_collapsed_fences")]
    pub collapsed_fences: Vec<crate::fences::CollapsedFence>,
    /// Regions between two marker comments rendered folded inside
    /// `<details class="mbr-region-collapsed">`, by note `type:`
    /// ([`crate::fences::CollapsedRegion`]). Default:
    /// `ledgeline-report:data` … `/ledgeline-report:data` on `type: report`
    /// notes. `[]` turns it off.
    #[serde(default = "crate::fences::default_collapsed_regions")]
    pub collapsed_regions: Vec<crate::fences::CollapsedRegion>,
    /// Note types whose per-note page template (`template:`) is ignored:
    /// such a note renders with `index.html`, as if it named none
    /// ([`crate::page_template::requested_template_unless_disabled`]).
    /// Compared trimmed, ignoring ASCII case; `"*"` means every note.
    /// Default: none.
    #[serde(default)]
    pub page_templates_disabled_for: Vec<String>,
    /// Enable incomplete-block marking. `None` = mode default (on for
    /// server/GUI, off for static build). CLI flags
    /// `--mark-incomplete` / `--no-mark-incomplete` force a value.
    #[serde(default)]
    pub mark_incomplete: Option<bool>,
    /// Enable the task browser (`POST /.mbr/tasks` and the task panel).
    ///
    /// Server/GUI only: the tasks index is built from live files, so static
    /// builds never expose it regardless of this value. When disabled, the
    /// endpoint returns 404 and the frontend does not offer the panel.
    /// Default: true (enabled). CLI flag `--no-tasks` disables it.
    #[serde(default = "default_tasks_enabled")]
    pub tasks_enabled: bool,
    /// Emit `data-mbr-line="{1-based source line}"` on block-level elements, so
    /// a frontend feature can anchor a text selection back to `file.md:LINE`.
    ///
    /// Server/GUI only: a static build, the CLI and QuickLook pass
    /// `ReviewLines::Omit` unconditionally rather than reading this, because an
    /// anchor is only meaningful against a live file. Setting it in a
    /// `.mbr/config.toml` therefore has no effect on `mbr -b`.
    ///
    /// Default: true (enabled). CLI flag `--no-review` disables it.
    ///
    /// Deliberately absent from `validate`: a bool has no invalid state, and an
    /// entry there would be a line of code asserting `true || false`.
    #[serde(default = "default_review_enabled")]
    pub review_enabled: bool,
    /// Maintain the `@done(YYYY-MM-DD HH:MM)` annotation when a task's status
    /// is toggled through `POST /.mbr/task`: stamp it on completion, remove it
    /// when the task is reopened or canceled.
    ///
    /// Turn it off to have that endpoint rewrite nothing but the marker byte,
    /// leaving any `@done(...)` exactly as its author wrote it. Nothing else in
    /// mbr ever writes to a markdown file on its own.
    /// Default: true (stamp).
    #[serde(default = "default_tasks_stamp_done")]
    pub tasks_stamp_done: bool,
    /// Which entries the task panel's **Show** filter starts on: `"tasks"`
    /// (checkboxes), `"markers"` (`TODO:`-style lines), or `"all"`.
    ///
    /// Only the starting position — the user can change it in the ⚙ popover for
    /// the life of that panel, and the panel widens to `all` by itself when the
    /// configured default returns nothing (see `mbr-tasks-panel.ts`). That
    /// fallback is why the default is the narrow `"tasks"` rather than `"all"`:
    /// a repository with no checkboxes at all still opens on its markers, and
    /// one with both is not made to read them interleaved.
    ///
    /// Typed as the real [`IncludeFilter`] rather than a `String` so serde
    /// rejects a typo at startup, the way an out-of-range `graph_depth` is.
    /// Config file and `MBR_TASKS_DEFAULT_INCLUDE` only; there is no CLI flag.
    /// Default: `"tasks"`.
    #[serde(default = "default_tasks_default_include")]
    pub tasks_default_include: IncludeFilter,
    /// Deck-wide Reveal.js settings for slide notes: the `[slides]` table
    /// (`transition`, `transition_speed`, `background_transition`,
    /// `slide_number`, `controls`, `progress`, `background_image`,
    /// `background_size`, `background_opacity`). Every key is optional; an
    /// unset key keeps mbr's built-in deck (transition `slide`, controls and
    /// progress shown, Reveal's own defaults for the rest). A note's `slides:`
    /// frontmatter map overrides it key by key, and a slide's own
    /// `data-*` attributes beat both. Typed, so a typo fails at startup.
    ///
    /// Environment: `MBR_SLIDES__TRANSITION=fade` (figment splits on `__`), or
    /// the whole table as `MBR_SLIDES='{transition="fade"}'`.
    /// `background_image` here is a site URL, relative to the repository
    /// root (see `page_context::insert_slide_settings`).
    #[serde(default)]
    pub slides: SlideSettings,
    /// Calendar-aware browsing: the `[calendar]` table (`enabled`, `periods`,
    /// `periodic_folders`, `date_fields`, `week_start`, `week_numbers`,
    /// `companion`, `agenda_chips`). Decides which notes are periodic notes
    /// (`2026-10-31.md`, `2026-W44.md`, …) and which frontmatter fields date a
    /// note, and is published to the browser as `__MBR_CONFIG__.calendar`.
    /// Typed with `deny_unknown_fields`, so a typo fails at startup.
    ///
    /// Environment: `MBR_CALENDAR__ENABLED=false`,
    /// `MBR_CALENDAR__PERIODS='["day","week"]'` (figment splits on `__`).
    /// See `docs/reference/configuration.md` and [`crate::calendar`].
    #[serde(default)]
    pub calendar: CalendarConfig,
    /// PDF export (`mbr --pdf`, the GUI's Save as PDF…): the `[pdf]` table
    /// (`paper`, `orientation`, `margin`, `page_numbers`, `link_base`,
    /// `timeout_ms`). Typed with `deny_unknown_fields`, so a typo fails at
    /// startup. Command-line flags (`--pdf-*`) beat it.
    ///
    /// Environment: `MBR_PDF__PAPER=a4`, `MBR_PDF__MARGIN="0.5in"` (figment
    /// splits on `__`). See [`crate::pdf_config`].
    #[serde(default)]
    pub pdf: PdfConfig,
    /// Settings only the iOS app reads: the `[mobile]` table
    /// (`prefetch_recent_notes`). The desktop server, GUI and static builds
    /// ignore it. Typed with `deny_unknown_fields`, so a typo fails at
    /// startup (on iOS: the vault opens with the defaults and says why).
    ///
    /// Environment: `MBR_MOBILE__PREFETCH_RECENT_NOTES=20` (figment splits on
    /// `__`). See [`MobileConfig`].
    #[serde(default)]
    pub mobile: MobileConfig,
    /// What a render does with HTML written in a note: `passthrough` (the
    /// default: verbatim), `sanitize` (allowed formatting kept, scripts,
    /// handlers and script URLs removed) or `escape` (shown as text). See
    /// [`crate::raw_html`]. Environment: `MBR_RAW_HTML=sanitize`.
    ///
    /// A repository may set it here, since a stricter setting only protects
    /// its readers. An app embedding the server decides last (it sets
    /// `ServerConfig::raw_html` after reading this) and can keep a
    /// repository from lowering its own choice with
    /// [`crate::raw_html::RawHtmlPolicy::strictest`].
    #[serde(default)]
    pub raw_html: crate::raw_html::RawHtmlPolicy,
    /// `Content-Security-Policy` header per route class: the
    /// `[content_security_policy]` table (`pages`, `user_files`,
    /// `mbr_assets`), server and GUI only. Nothing is sent by default. See
    /// [`crate::csp`]. Environment:
    /// `MBR_CONTENT_SECURITY_POLICY__PAGES="sandbox allow-same-origin"`.
    #[serde(default)]
    pub content_security_policy: crate::csp::ContentSecurityPolicy,
    /// Glob patterns whose matching files are left out of the **task index**.
    ///
    /// Each pattern is matched against a markdown file's repository-relative
    /// path, always `/`-separated (`docs/templates/onboarding.md`). A file that
    /// matches any pattern contributes nothing to the task browser: no tasks, no
    /// folder in the folder pane, no counts.
    ///
    /// The use case is a folder of checklist *templates*, which is full of
    /// deliberately unchecked boxes that are nobody's actual work. Rendering is
    /// untouched — those files stay readable and their checkboxes stay
    /// clickable, because in-document checkboxes exist whether or not the task
    /// browser does.
    ///
    /// Patterns name **files**, not folders, so exclude a folder's contents
    /// (`templates/**`) rather than the folder (`templates`, which matches
    /// nothing). Default: empty, so nothing is excluded.
    ///
    /// Config file and `MBR_TASKS_IGNORE_GLOBS` only; there is no CLI flag.
    #[serde(default)]
    pub tasks_ignore_globs: Vec<String>,
    /// Enable the in-browser markdown editing endpoints in server/GUI mode:
    /// `/.mbr/raw` + `/.mbr/edit` (read/save an existing file) and the
    /// file-management endpoints `/.mbr/create` (new file), `/.mbr/move`
    /// (move/rename with repo-wide link rewrite), and `/.mbr/mkdir` (new
    /// folder).
    ///
    /// The default depends on the mode: **on in the GUI** ([`Config::read_for_gui`],
    /// a private window on loopback), **off everywhere else** ([`Config::read`]:
    /// `mbr -s` must be asked). A value in `.mbr/config.toml` or
    /// `MBR_EDIT_ENABLED` wins over either default; `--edit` / `--no-edit` win
    /// over everything. Static builds never edit, whatever this says.
    #[serde(default)]
    pub edit_enabled: bool,
    /// Argon2 PHC hash of the shared editing token. Required when editing is
    /// enabled on a non-loopback host; requests must present the matching token
    /// as `Authorization: Bearer <token>`. Generate with
    /// `mbr --generate-edit-token`. Never sent to the frontend.
    #[serde(default)]
    pub edit_token_hash: Option<String>,
    /// Require the editing token even for loopback callers. Off by default:
    /// loopback edits are allowed without a token (still CSRF-protected).
    #[serde(default)]
    pub edit_require_token_on_loopback: bool,
    /// Maximum size in bytes for a single asset uploaded via `/.mbr/upload`
    /// (the in-browser editor's image uploader). Requests with a larger body are
    /// rejected with `413 Payload Too Large`. Default: 25 MiB (26214400 bytes).
    #[serde(default = "default_upload_max_bytes")]
    pub upload_max_bytes: usize,
    /// The most bytes one page rendered through a template may have. A
    /// template writing more (a runaway loop in a `.mbr/` override or a
    /// note's page template) stops there with an error instead of building
    /// the whole page in memory. Default: 16 MiB (16777216 bytes). Applies
    /// to the server, GUI, `mbr -o`, `--pdf` and QuickLook; static builds
    /// use the default. See [`crate::template_guard`].
    ///
    /// **Operator-only**, like [`Config::no_symlink_mounts`]: the cap
    /// protects the operator from the repository's templates, so the
    /// repository's `.mbr/config.toml` must not be able to raise it.
    /// `serde(skip)` keeps both the file and figment's `MBR_*` layer from
    /// setting it; [`Config::read`] reads [`TEMPLATE_OUTPUT_MAX_BYTES_ENV`]
    /// itself ([`template_output_max_bytes_from_env`]), and an embedder sets
    /// the field (or `ServerConfig::template_output_max_bytes`) directly.
    #[serde(skip, default = "default_template_output_max_bytes")]
    pub template_output_max_bytes: usize,
}

/// The `[mobile]` table: settings only the iOS app reads.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct MobileConfig {
    /// How many of the vault's most recently modified notes the app asks the
    /// file provider (iCloud Drive) to download, after the vault opens and on
    /// every refresh. Notes edited on another device arrive on the phone as
    /// names only, so content search cannot find them until they download.
    /// Counted over **all** notes, downloaded or not: only those among the
    /// newest N that are still in the cloud are requested. `0` turns it off.
    /// Default: [`DEFAULT_PREFETCH_RECENT_NOTES`] (10).
    pub prefetch_recent_notes: u32,
}

/// [`MobileConfig::prefetch_recent_notes`]'s default.
pub const DEFAULT_PREFETCH_RECENT_NOTES: u32 = 10;

impl Default for MobileConfig {
    fn default() -> Self {
        Self {
            prefetch_recent_notes: DEFAULT_PREFETCH_RECENT_NOTES,
        }
    }
}

impl std::fmt::Display for IpArray {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let [a, b, c, d] = self.0;
        write!(f, "{a}.{b}.{c}.{d}")
    }
}

impl<'de> Deserialize<'de> for IpArray {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let ip_str = String::deserialize(deserializer)?;
        let ip: IpAddr = ip_str.parse().map_err(serde::de::Error::custom)?;

        match ip {
            IpAddr::V4(v4) => Ok(IpArray(v4.octets())),
            IpAddr::V6(_) => Err(serde::de::Error::custom("IPv6 addresses are not supported")),
        }
    }
}

impl Serialize for IpArray {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let ip = std::net::Ipv4Addr::from(self.0);
        serializer.serialize_str(&ip.to_string())
    }
}

impl Default for Config {
    fn default() -> Self {
        Config {
            root_dir: std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
            explicit_hidden_dirs: Vec::new(),
            no_symlink_mounts: false,
            host: IpArray([127, 0, 0, 1]),
            port: DEFAULT_PORT,
            static_folder: "static".to_string(),
            markdown_extensions: vec!["md".to_string(), "markdown".to_string()],
            theme: "default".to_string(),
            index_file: "index.md".to_string(),
            ignore_dirs: [
                "target",
                "result",
                "build",
                "node_modules",
                "ci",
                "templates",
                ".git",
                ".github",
                "dist",
                "out",
                "coverage",
            ]
            .into_iter()
            .map(|x| x.to_string())
            .collect(),
            ignore_globs: [
                "*.log", "*.bak", "*.lock", "*.sh", "*.css", "*.scss", "*.js", "*.ts",
            ]
            .into_iter()
            .map(|x| x.to_string())
            .collect(),
            watcher_ignore_dirs: [".direnv", ".git", "result", "target", "build"]
                .into_iter()
                .map(|x| x.to_string())
                .collect(),
            oembed_timeout_ms: DEFAULT_OEMBED_TIMEOUT_MS,
            oembed_cache_size: DEFAULT_OEMBED_CACHE_SIZE,
            media_cache_size: DEFAULT_MEDIA_CACHE_SIZE,
            template_folder: None,
            sort: default_sort_config(),
            build_concurrency: None, // Auto-detect based on CPU cores
            transcode: false,        // Disabled by default
            skip_link_checks: false, // Link checking enabled by default
            link_tracking: true,     // Bidirectional link tracking enabled by default
            tag_sources: default_tag_sources(),
            relationship_tracking: true, // Typed relationship tracking enabled by default
            relationship_types: default_relationship_types(),
            build_tag_pages: true, // Tag pages enabled by default
            sidebar_style: default_sidebar_style(),
            sidebar_max_items: default_sidebar_max_items(),
            graph_depth: default_graph_depth(),
            flashcards_concentric_threshold: default_flashcards_concentric_threshold(),
            flashcards_progress_indicators: default_flashcards_progress_indicators(),
            gui_menu_bar: default_gui_menu_bar(),
            title_prefix: String::new(),
            title_suffix: String::new(),
            base_url: default_base_url(),
            incomplete_markers: default_incomplete_markers(),
            claimed_languages: Vec::new(),
            collapsed_fences: crate::fences::default_collapsed_fences(),
            collapsed_regions: crate::fences::default_collapsed_regions(),
            page_templates_disabled_for: Vec::new(),
            mark_incomplete: None,
            tasks_enabled: true, // Task browser enabled by default (server/GUI only)
            review_enabled: true, // `data-mbr-line` emitted by default (server/GUI only)
            tasks_stamp_done: true, // Stamp @done(...) when a task is completed
            tasks_default_include: default_tasks_default_include(),
            slides: SlideSettings::default(),
            calendar: CalendarConfig::default(),
            pdf: PdfConfig::default(),
            mobile: MobileConfig::default(),
            raw_html: crate::raw_html::RawHtmlPolicy::Passthrough,
            content_security_policy: crate::csp::ContentSecurityPolicy::default(),
            tasks_ignore_globs: Vec::new(), // Opt-in: index every file's tasks by default
            edit_enabled: false,
            edit_token_hash: None,
            edit_require_token_on_loopback: false,
            upload_max_bytes: DEFAULT_UPLOAD_MAX_BYTES,
            template_output_max_bytes: default_template_output_max_bytes(),
        }
    }
}

/// The user's home directory, read from the variable the platform actually sets.
///
/// Windows does not set `HOME`; the equivalent is `USERPROFILE`. Without this
/// the guards below never fire there, so a stray `C:\Users\you\.git` or
/// `.obsidian` would silently make the entire home directory the repo root and
/// trigger a scan of everything the user owns.
pub fn home_dir() -> Option<PathBuf> {
    let home_var = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
    std::env::var_os(home_var).map(PathBuf::from)
}

/// Returns true if the given path is the user's home directory.
///
/// Compares canonical forms when both sides resolve, because callers do not
/// agree on path shape: [`find_root_dir`] walks raw ancestors, while
/// [`static_folder_anchor`] compares an already-canonicalized root. Without
/// this, a `$HOME` reached through a symlink (`/home/me` -> `/mnt/users/me`)
/// would slip past both guards.
fn is_home_dir(path: &Path) -> bool {
    let Some(home) = home_dir() else {
        return false;
    };
    if path == home {
        return true;
    }
    match (path.canonicalize(), home.canonicalize()) {
        (Ok(path), Ok(home)) => path == home,
        _ => false,
    }
}

/// True when `path` is the home directory *or* a directory that contains it.
///
/// [`is_home_dir`] on its own was enough while the overlay could climb only one
/// level: a root whose parent is `/home` would have to be `/home/notes`, which
/// nobody has. At two levels it is `/home/you/notes` — an ordinary layout whose
/// grandparent holds every account on the machine — and `is_home_dir` does not
/// fire on `/home`, because `/home` is not `$HOME`. Ancestors of `$HOME`
/// (`/home`, `/Users`, `C:\Users`) are therefore refused as an anchor too.
///
/// Nothing here helps when `HOME`/`USERPROFILE` is unset, as it can be for a
/// service account started without a login session; the filesystem-root guard
/// in [`static_folder_anchor`] is the only backstop then.
fn contains_home_dir(path: &Path) -> bool {
    if is_home_dir(path) {
        return true;
    }
    // `starts_with("")` is true of every path, and an empty parent is how a
    // *relative* root bottoms out — that case belongs to the filesystem-root
    // guard, not to this one.
    if path.as_os_str().is_empty() {
        return false;
    }
    let Some(home) = home_dir() else {
        return false;
    };
    if home.starts_with(path) {
        return true;
    }
    match (path.canonicalize(), home.canonicalize()) {
        (Ok(path), Ok(home)) => home.starts_with(path),
        _ => false,
    }
}

/// The environment variable that disables symlink mounts.
pub const NO_SYMLINK_MOUNTS_ENV: &str = "MBR_NO_SYMLINK_MOUNTS";

/// The environment variable that sets [`Config::template_output_max_bytes`],
/// the only way besides an embedder's own code (see the field docs).
pub const TEMPLATE_OUTPUT_MAX_BYTES_ENV: &str = "MBR_TEMPLATE_OUTPUT_MAX_BYTES";

/// [`TEMPLATE_OUTPUT_MAX_BYTES_ENV`]: `None` when unset, else its value.
///
/// # Errors
///
/// A value that is not a whole number of bytes (fail closed: a cap must not
/// silently fall back on a spelling it does not understand). `0` parses and
/// is refused by [`Config::validate`].
pub fn template_output_max_bytes_from_env() -> Result<Option<usize>, ConfigError> {
    std::env::var_os(TEMPLATE_OUTPUT_MAX_BYTES_ENV)
        .map(|value| parse_byte_count(&value))
        .transpose()
}

/// The parsing rule of [`template_output_max_bytes_from_env`], testable
/// without the process environment.
fn parse_byte_count(value: &std::ffi::OsStr) -> Result<usize, ConfigError> {
    let text = value.to_string_lossy();
    text.trim()
        .parse::<usize>()
        .map_err(|_| ConfigError::InvalidTemplateOutputMaxBytesEnv {
            value: text.into_owned(),
        })
}

/// Set once by the binary when it was started with `--no-symlink-mounts`
/// ([`disable_symlink_mounts_for_process`]).
static NO_SYMLINK_MOUNTS_FOR_PROCESS: AtomicBool = AtomicBool::new(false);

/// Records `--no-symlink-mounts` for every later [`Config::read`] in this
/// process.
///
/// Process-wide rather than only applied to the first `Config`, because the
/// GUI reads configuration again when the user opens another folder (the
/// folder picker, `Open…`, Finder's "Open With") and those reads never see the
/// command line. An environment variable reaches them by construction; this is
/// the same guarantee for the flag. It can only ever turn mounts off.
pub fn disable_symlink_mounts_for_process() {
    NO_SYMLINK_MOUNTS_FOR_PROCESS.store(true, Ordering::Relaxed);
}

/// Set once by the binary when it was started with `--no-edit`
/// ([`disable_editing_for_process`]).
static EDITING_DISABLED_FOR_PROCESS: AtomicBool = AtomicBool::new(false);

/// Records `--no-edit` for every later [`Config::read`] /
/// [`Config::read_for_gui`] in this process.
///
/// Process-wide for the reason [`disable_symlink_mounts_for_process`] is: the
/// GUI reads configuration again for every folder it opens, those reads never
/// see the command line, and the GUI's default is editing *on*. It can only
/// ever turn editing off.
pub fn disable_editing_for_process() {
    EDITING_DISABLED_FOR_PROCESS.store(true, Ordering::Relaxed);
}

/// Whether [`NO_SYMLINK_MOUNTS_ENV`] asks for symlink mounts to be disabled.
///
/// Any value other than an explicit "off" (`0`, `false`, `no`, `off`, empty —
/// case-insensitive) counts as set: a kill switch should fail closed on a
/// spelling it does not recognize.
pub fn no_symlink_mounts_from_env() -> bool {
    std::env::var_os(NO_SYMLINK_MOUNTS_ENV).is_some_and(|value| env_flag_is_set(&value))
}

/// The truthiness rule of [`no_symlink_mounts_from_env`] (and of the other
/// operator kill switches, e.g. `MBR_NO_UPDATE_CHECK`), separated so it is
/// testable without touching the process environment.
pub fn env_flag_is_set(value: &std::ffi::OsStr) -> bool {
    let value = value.to_string_lossy();
    !matches!(
        value.trim().to_ascii_lowercase().as_str(),
        "" | "0" | "false" | "no" | "off"
    )
}

/// The hidden (leading-dot) directories on the chain from `root_dir` down to
/// `target`, as root-relative paths, in root-to-target order.
///
/// This is the counterpart to [`find_root_dir`], and exists because the two
/// disagree by design. Root discovery walks *upward* to the enclosing
/// repository, so `mbr -s .scratch` inside a git checkout correctly roots at the
/// checkout — but the scanner's leading-dot rule then skips `.scratch`, and mbr
/// indexes everything except the one directory it was asked to serve. The set
/// returned here is what re-admits it: a hidden directory the user *named* is
/// content by definition, whatever the general rule says about dot directories.
///
/// Only the chain itself is returned, never anything below it. `mbr -s .scratch`
/// is a statement about `.scratch`, not a blanket waiver — a `.git` or
/// `.obsidian` *inside* it is tooling state there for exactly the reason it is
/// anywhere else, and stays hidden.
///
/// Paths are root-relative because that is the one base every consumer can
/// rebase from cheaply, and because they are compared against the scanner's
/// canonicalized root rather than the CLI string. Purely lexical: a target
/// outside the root (`strip_prefix` fails) yields an empty set, as does a target
/// equal to the root. A *file* target contributes only its hidden ancestors,
/// since its own name is what it is — no `is_dir` probe is needed, and none is
/// done, which is what keeps this testable without a filesystem.
pub fn explicit_hidden_dirs(root_dir: &Path, target: &Path) -> Vec<PathBuf> {
    let Ok(relative) = target.strip_prefix(root_dir) else {
        return Vec::new();
    };

    relative
        .components()
        .scan(PathBuf::new(), |walked, component| {
            walked.push(component);
            Some(walked.clone())
        })
        .filter(|chain| {
            chain
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with('.'))
        })
        .collect()
}

/// Search upward from the given path to find a repository root directory.
///
/// Searches for directory markers (`.mbr`, `.git`, `.zk`, `.obsidian`) then
/// file markers (`book.toml`, `mkdocs.yml`, `docusaurus.config.js`) in ancestor
/// directories. Falls back to the start path's directory if no markers found.
///
/// Skips matches at `$HOME` to avoid using the entire home directory as root
/// (e.g., when `~/.git` exists for a dotfiles repo).
pub fn find_root_dir(start_path: &Path) -> PathBuf {
    const DIR_MARKERS: &[&str] = &[".mbr", ".git", ".zk", ".obsidian"];
    const FILE_MARKERS: &[&str] = &["book.toml", "mkdocs.yml", "docusaurus.config.js"];

    let dir = if start_path.is_dir() {
        start_path
    } else {
        start_path.parent().unwrap_or(start_path)
    };

    for marker in DIR_MARKERS {
        if let Some(root) = dir
            .ancestors()
            .find(|a| a.join(marker).is_dir())
            .map(|p| p.to_path_buf())
        {
            // `continue`, not `break`: only *this* marker is disqualified. A
            // dotfiles `~/.git` must not stop the search for the `.obsidian`
            // that marks the actual vault further down.
            if is_home_dir(&root) {
                continue;
            }
            return root;
        }
    }

    for marker in FILE_MARKERS {
        if let Some(root) = dir
            .ancestors()
            .find(|a| a.join(marker).is_file())
            .map(|p| p.to_path_buf())
        {
            if is_home_dir(&root) {
                continue;
            }
            return root;
        }
    }

    dir.to_path_buf()
}

/// The `[updates]` table: the update check's answers, which live only in the
/// user's global configuration file (see [`crate::global_config`]).
pub const UPDATES_TABLE: &str = "updates";

/// The `[ledgeline_reporter]` table: which program the app window may run to
/// update Ledgeline reports, and in which folders. Only in the user's global
/// configuration file, which the window reads itself; nothing here runs it.
pub const LEDGELINE_REPORTER_TABLE: &str = "ledgeline_reporter";

/// The tables only the user's global file may hold, and what they are for: a
/// repository must not be able to turn the update check on or off, or to say
/// which program mbr runs.
const GLOBAL_ONLY_TABLES: [(&str, &str); 2] = [
    (UPDATES_TABLE, "update-check"),
    (LEDGELINE_REPORTER_TABLE, "ledgeline-reporter"),
];

/// Warns (once per process each) that a repository's `.mbr/config.toml` has a
/// table of [`GLOBAL_ONLY_TABLES`], which is ignored there.
fn warn_once_if_repo_sets_global_tables(repo_file: &Figment) {
    static WARNED: [AtomicBool; GLOBAL_ONLY_TABLES.len()] =
        [const { AtomicBool::new(false) }; GLOBAL_ONLY_TABLES.len()];
    for ((table, what), warned) in GLOBAL_ONLY_TABLES.iter().zip(&WARNED) {
        if repo_file.find_value(table).is_ok() && !warned.swap(true, Ordering::Relaxed) {
            tracing::warn!(
                "Ignoring [{table}] in the repository's .mbr/config.toml: {what} settings are \
                 read only from your own global config file"
            );
        }
    }
}

impl Config {
    /// Loads configuration for the repository containing `search_config_from`.
    ///
    /// Layers, lowest precedence first (figment's `merge` gives the *later*
    /// provider precedence):
    ///
    /// 1. Compiled-in defaults ([`Config::default`])
    /// 2. The user's global `config.toml`
    ///    ([`crate::global_config::global_config_path`]; absent = empty)
    /// 3. `.mbr/config.toml` in the discovered root
    /// 4. `MBR_*` environment variables
    ///
    /// Environment variables deliberately win over the config file: the file
    /// ships inside the markdown repository, so an operator serving a repo they
    /// did not author must be able to override it from the outside. The
    /// global file is the operator's own, so it is trusted like the
    /// environment (an absolute `static_folder`), but it sits below the
    /// repository's file: a repository's own settings are more specific.
    pub fn read(search_config_from: &Path) -> Result<Self, crate::MbrError> {
        Self::read_with_root(
            find_root_dir(search_config_from),
            search_config_from,
            Config::default(),
            crate::global_config::global_config_path(),
        )
    }

    /// [`Config::read`] without the user's global configuration file: the
    /// repository's `.mbr/config.toml` over the defaults, then `MBR_*`.
    ///
    /// For readers that must not depend on the user's own file — QuickLook,
    /// a sandboxed extension that previews files from anywhere.
    pub fn read_without_global(search_config_from: &Path) -> Result<Self, crate::MbrError> {
        Self::read_with_root(
            find_root_dir(search_config_from),
            search_config_from,
            Config::default(),
            None,
        )
    }

    /// [`Config::read`] for the GUI: the same layers over
    /// [`Config::gui_defaults`] instead of [`Config::default`], so in-browser
    /// editing is on unless `.mbr/config.toml` or `MBR_EDIT_ENABLED` says
    /// otherwise.
    ///
    /// Every GUI read must come through here — the first folder and every
    /// folder opened later in the window — or the default would depend on how
    /// the folder was opened.
    ///
    /// The default yields to the network check [`Config::validate`] enforces:
    /// when the configured host is not loopback and no `edit_token_hash` is
    /// set, an editing default that nobody asked for is dropped (with a WARN)
    /// rather than failing the launch. An *explicit* `edit_enabled = true`
    /// there still fails, exactly as in [`Config::read`].
    pub fn read_for_gui(search_config_from: &Path) -> Result<Self, crate::MbrError> {
        Self::read_with_root(
            find_root_dir(search_config_from),
            search_config_from,
            Config::gui_defaults(),
            crate::global_config::global_config_path(),
        )
    }

    /// The compiled-in defaults the GUI starts from: [`Config::default`] with
    /// `edit_enabled` on. The one place the modes' defaults differ.
    pub fn gui_defaults() -> Self {
        Config {
            edit_enabled: true,
            ..Config::default()
        }
    }

    /// [`Config::read`] for a repository whose root is already known: no
    /// upward search, so no ancestor's marker can become the root and no
    /// ancestor's `.mbr/config.toml` is ever opened.
    ///
    /// For an embedder whose access grant *is* the repository — the iOS app,
    /// where a picked folder is the whole sandbox grant and its ancestors are
    /// outside it. Everything else (environment overrides, validation) is
    /// exactly [`Config::read`]'s, except the user's global configuration
    /// file, which is outside such a grant and never read here.
    pub fn read_at_root(root_dir: &Path) -> Result<Self, crate::MbrError> {
        Self::read_with_root(root_dir.to_path_buf(), root_dir, Config::default(), None)
    }

    fn read_with_root(
        root_dir: PathBuf,
        search_config_from: &Path,
        default_config: Config,
        global_config: Option<PathBuf>,
    ) -> Result<Self, crate::MbrError> {
        let repo_file = Figment::from(Toml::file(root_dir.join(".mbr/config.toml")));
        warn_once_if_repo_sets_global_tables(&repo_file);
        // The layers someone wrote down, apart from the defaults below them,
        // so a default can be told from an explicit value (`edit_enabled`).
        // The global file first: the repository's file and the environment
        // win over it.
        let explicit = global_config
            .as_deref()
            .map_or_else(Figment::new, |global| Figment::from(Toml::file(global)))
            .merge(repo_file)
            // `__` nests: `MBR_SLIDES__TRANSITION` is `[slides] transition`.
            .merge(Env::prefixed("MBR_").split("__"));
        let edit_enabled_is_explicit = explicit.find_value("edit_enabled").is_ok();
        // Kept rather than discarded: figment is the only thing that knows which
        // layer supplied each key, and `static_folder` is trusted differently
        // depending on that (see `reject_repo_supplied_absolute_static_folder`).
        let figment = Figment::new()
            .merge(Serialized::defaults(default_config))
            .merge(explicit);
        let mut config: Config = figment
            .extract()
            .map_err(|e| ConfigError::ParseFailed(Box::new(e)))?;
        if !edit_enabled_is_explicit && config.editing_needs_token() {
            tracing::warn!(
                "In-browser editing is off: it is on by default here, but host {} is not \
                 loopback and no edit_token_hash is configured. Set edit_token_hash (see \
                 `mbr --generate-edit-token`) or bind to 127.0.0.1 to edit.",
                config.host
            );
            config.edit_enabled = false;
        }
        if EDITING_DISABLED_FOR_PROCESS.load(Ordering::Relaxed) {
            config.edit_enabled = false;
        }
        config.base_url = normalize_base_url(&config.base_url)?;
        config.root_dir = root_dir;
        // Assigned here, beside `root_dir`, because this is the only place that
        // holds both halves of the derivation at once: the discovered root and
        // the path the user actually named. Doing it in `main` would leave every
        // other entry point (QuickLook) silently blind to its own argument.
        config.explicit_hidden_dirs = explicit_hidden_dirs(&config.root_dir, search_config_from);
        // Operator-only, like the line above: read from the process environment
        // here, never from the repository's config file (see the field docs).
        config.no_symlink_mounts =
            no_symlink_mounts_from_env() || NO_SYMLINK_MOUNTS_FOR_PROCESS.load(Ordering::Relaxed);
        // Operator-only too: never from the repository's config file.
        if let Some(bytes) = template_output_max_bytes_from_env()? {
            config.template_output_max_bytes = bytes;
        }
        // After `root_dir` is assigned: before it, the value is
        // `Config::default()`'s (the process's working directory), which made
        // the log name the wrong repository.
        tracing::debug!("Loaded config: {:?}", &config);
        config.reject_repo_supplied_absolute_static_folder(&figment, global_config.as_deref())?;
        config.validate()?;
        config.log_external_static_folder();
        Ok(config)
    }

    /// Refuses an absolute `static_folder` that came from the repository's own
    /// `.mbr/config.toml`.
    ///
    /// [`Config::validate`] cannot make this call, and deliberately does not
    /// try: the identical value is legitimate from `MBR_STATIC_FOLDER`, which
    /// only whoever runs the server can set, and a `Config` carries no record of
    /// where its fields came from. Figment does — [`Figment::find_metadata`]
    /// returns the metadata of the provider that supplied the *winning* value
    /// for a key, and only the [`Toml`] provider reports a
    /// [`Source::File`](figment::Source::File). The env provider reports no
    /// source at all, so "has a file source" is exactly "came from the repo".
    ///
    /// The user's global configuration file (`global_config`) is a file too,
    /// but the operator's own, so a value from it is accepted like one from
    /// the environment.
    fn reject_repo_supplied_absolute_static_folder(
        &self,
        figment: &Figment,
        global_config: Option<&Path>,
    ) -> Result<(), ConfigError> {
        if !is_rooted(Path::new(&self.static_folder)) {
            return Ok(());
        }

        let from_file = figment
            .find_metadata("static_folder")
            .and_then(|metadata| metadata.source.as_ref())
            .and_then(figment::Source::file_path)
            .filter(|source| Some(*source) != global_config);

        match from_file {
            Some(source) => Err(invalid_static_folder(
                &self.static_folder,
                &format!(
                    "an absolute path is only honored from the MBR_STATIC_FOLDER environment \
                     variable, not from a repository config file ({})",
                    source.display()
                ),
            )),
            None => Ok(()),
        }
    }

    /// Emits one line when the static overlay lands outside the markdown root,
    /// so an external static root is never silently in effect.
    ///
    /// A *peer* overlay is an ordinary layout and only rates INFO. Reaching two
    /// levels up is rare and much wider — the anchor is the root's grandparent,
    /// so the value could have named any directory under it — so that case is
    /// raised to WARN, which is visible at the default log level.
    fn log_external_static_folder(&self) {
        if let Ok(StaticOverlay::External(dir)) =
            resolve_static_overlay(&self.root_dir, &self.static_folder)
        {
            let within_peer = self
                .root_dir
                .parent()
                .is_some_and(|parent| dir.starts_with(parent));
            if within_peer {
                tracing::info!(
                    "static_folder {:?} resolves outside the markdown root ({}): serving and indexing assets from {}",
                    self.static_folder,
                    self.root_dir.display(),
                    dir.display()
                );
            } else {
                tracing::warn!(
                    "static_folder {:?} resolves two levels above the markdown root ({}): serving and indexing assets from {}",
                    self.static_folder,
                    self.root_dir.display(),
                    dir.display()
                );
            }
        }
    }

    /// Validates the configuration values.
    ///
    /// Checks that numeric configuration options are within valid bounds:
    /// - `port`: Must be 1-65535 (port 0 means "auto-assign", which isn't useful for display)
    /// - `sidebar_max_items`: Must be > 0
    /// - `graph_depth`: Must be between 1 and 5
    /// - `flashcards_concentric_threshold`: Must be in (0, 1]
    /// - `build_concurrency`: If set, must be > 0
    /// - `template_output_max_bytes`: Must be > 0
    /// - `static_folder`: Must stay inside `root_dir`, or land under a directory
    ///   at most [`MAX_STATIC_FOLDER_ASCENT`] levels above it (see
    ///   [`Config::validate_static_folder`])
    /// - `tasks_ignore_globs`: Every pattern must compile
    ///
    /// Note: `oembed_cache_size` of 0 is valid (disables caching).
    pub fn validate(&self) -> Result<(), ConfigError> {
        self.validate_static_folder()?;
        normalize_base_url(&self.base_url)?;

        // Port 0 means "let OS pick a port" which isn't useful for a server URL
        if self.port == 0 {
            return Err(ConfigError::InvalidPort { port: self.port });
        }

        // sidebar_max_items of 0 would show no items
        if self.sidebar_max_items == 0 {
            return Err(ConfigError::InvalidSidebarMaxItems {
                value: self.sidebar_max_items,
            });
        }

        // graph_depth of 0 would show nothing; more than 5 hops fans out into
        // an unreadable graph (and an explosive number of links.json fetches)
        if !(1..=5).contains(&self.graph_depth) {
            return Err(ConfigError::InvalidGraphDepth {
                value: self.graph_depth,
            });
        }

        // 0 (or less) would grow the stack after every pass whatever the
        // answers; above 1 it could never grow. NaN fails the range check too.
        if !(self.flashcards_concentric_threshold > 0.0
            && self.flashcards_concentric_threshold <= 1.0)
        {
            return Err(ConfigError::InvalidFlashcardsConcentricThreshold {
                value: self.flashcards_concentric_threshold,
            });
        }

        // build_concurrency of 0 would mean no parallelism (None means auto-detect)
        if matches!(self.build_concurrency, Some(0)) {
            return Err(ConfigError::InvalidBuildConcurrency { value: 0 });
        }

        // 0 would refuse every page, the error page included.
        if self.template_output_max_bytes == 0 {
            return Err(ConfigError::InvalidTemplateOutputMaxBytes { value: 0 });
        }

        // Task-ignore patterns are compiled once, at `TaskIndex` construction,
        // and a pattern that fails to compile there is dropped with a log line
        // nobody reads — silently indexing exactly the folder it was meant to
        // exclude. Fail here instead, while there is still a startup to abort.
        if let Some((pattern, reason)) = self.tasks_ignore_globs.iter().find_map(|pattern| {
            glob::Pattern::new(pattern)
                .err()
                .map(|e| (pattern.clone(), e.to_string()))
        }) {
            return Err(ConfigError::InvalidTasksIgnoreGlob { pattern, reason });
        }

        // Refuse to expose an unauthenticated writable endpoint to the network:
        // editing on a non-loopback host requires a token hash.
        if self.editing_needs_token() {
            return Err(ConfigError::EditingRequiresToken);
        }

        Ok(())
    }

    /// Editing is on, the host is not loopback, and there is no token hash:
    /// the combination [`Config::validate`] refuses, because the `Host` gate
    /// alone cannot keep a remote caller out.
    pub fn editing_needs_token(&self) -> bool {
        self.edit_enabled
            && !std::net::Ipv4Addr::from(self.host.0).is_loopback()
            && self.edit_token_hash.is_none()
    }

    /// Rejects a `static_folder` that reaches further above the markdown root
    /// than [`MAX_STATIC_FOLDER_ASCENT`] levels, or that resolves to a directory
    /// containing the root. See [`resolve_static_overlay`] for the policy itself.
    fn validate_static_folder(&self) -> Result<(), ConfigError> {
        resolve_static_overlay(&self.root_dir, &self.static_folder).map(|_| ())
    }
}

/// Where the static overlay landed, once the policy has accepted it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StaticOverlay {
    /// The overlay is disabled, or it resolves inside the markdown root.
    WithinRoot,
    /// The overlay resolves *outside* the markdown root and is permitted there.
    /// Carries the resolved (canonical, when it exists) directory.
    External(PathBuf),
}

/// Applies the `static_folder` policy, returning where the overlay resolved.
///
/// `static_folder` is merged from the repository's own `.mbr/config.toml`, so
/// for an untrusted repo it is attacker-controlled. The path resolver joins it
/// onto the root and serves files found beneath it, and the repo scanner indexes
/// it, so an unrestricted value turns the server into an arbitrary-file reader.
///
/// The policy, in order:
/// - **Empty**: the overlay is disabled — [`StaticOverlay::WithinRoot`].
/// - **Inside the root**: accepted (the `static/` default).
/// - **Rooted/absolute**: accepted, and rejected earlier by
///   [`Config::reject_repo_supplied_absolute_static_folder`] when it came from a
///   repository config file. A value that survives to here was set by the
///   operator via `MBR_STATIC_FOLDER` and is trusted as given.
/// - **Outside the root**: accepted only as a strict descendant of the *anchor*
///   — the directory at most [`MAX_STATIC_FOLDER_ASCENT`] levels above the root
///   that [`static_folder_anchor`] can reach without stepping into `$HOME` or
///   the filesystem root. One level makes the common `repo/content` +
///   `repo/static` layout work; two makes a framework layout work, where the
///   markdown root is pinned by the framework (SvelteKit's `<project>/src/routes`)
///   and the assets live at `<project>/static`.
/// - **Never an ancestor of the root**, even one the anchor would otherwise
///   admit. At two levels the root's own parent has become a legal descendant of
///   the anchor, so without this `static_folder = ".."` would be accepted — and
///   it serves every sibling of the root plus the markdown source itself as raw
///   static files.
///
/// The resolved directory is canonicalized when it exists, so a `static -> /etc`
/// symlink is judged by where it actually lands rather than by how innocent it
/// looks lexically. When it does not exist yet the resolution falls back to
/// lexical normalization, so an escape whose target has not been created is
/// caught too.
///
/// What two levels *does* concede, and what the `warn!` in
/// [`Config::log_external_static_folder`] exists to surface: an untrusted
/// `.mbr/config.toml` can now name any directory under the root's grandparent —
/// `<project>/.git` and its credentials, `<project>/node_modules`. One level
/// already reached `../.git`, so this widens an existing exposure rather than
/// opening a new class. The one genuinely new crossing is serving a repository
/// out of *another* user's home directory, which no `$HOME` check can catch
/// because `$HOME` is the operator's, not theirs.
///
/// This is the single definition of the policy on purpose: `Config::validate`
/// refuses a bad value at startup, and `Repo` uses the *same* call to decide
/// which second directory the scanner may descend into, so the two cannot drift
/// into the scanner accepting a root the validator would have refused.
pub fn resolve_static_overlay(
    root_dir: &Path,
    static_folder: &str,
) -> Result<StaticOverlay, ConfigError> {
    if static_folder.is_empty() {
        return Ok(StaticOverlay::WithinRoot);
    }

    let root = resolve_existing_or_lexical(root_dir);
    // `join` handles a rooted `static_folder` for us: an absolute path replaces
    // the base rather than being appended to it.
    let dir = resolve_existing_or_lexical(&root.join(static_folder));

    if dir.starts_with(&root) {
        return Ok(StaticOverlay::WithinRoot);
    }
    if is_rooted(Path::new(static_folder)) {
        return Ok(StaticOverlay::External(dir));
    }

    let (anchor, stop) = static_folder_anchor(&root);

    // When the climb was stopped on its first turn, `anchor` is the root itself
    // and nothing outside the root can satisfy this — which is exactly the
    // one-level behaviour for a root under `$HOME` or at the filesystem root.
    if !dir.starts_with(&anchor) {
        return Err(invalid_static_folder(static_folder, &stop.refusal(&anchor)));
    }
    // `dir == anchor` is implied by the ancestor test, since the anchor is an
    // ancestor of the root by construction, but it is spelled out so the rule
    // reads as "a strict descendant" without relying on that proof.
    if dir == anchor {
        return Err(invalid_static_folder(
            static_folder,
            &ExternalFolderRefusal::ContainsRoot(root.clone()).to_string(),
        ));
    }
    // The rest is the policy every external folder answers to — symlink mounts
    // ask the same function — so the two cannot drift. Inside the anchor the
    // filesystem-root and `$HOME` arms cannot fire (the anchor never climbs
    // into either); what this adds over the anchor is "never a directory
    // containing the root" and "never a hidden directory" (`../.git`).
    if let Some(refusal) = external_folder_refusal(&dir, &[&root]) {
        return Err(invalid_static_folder(static_folder, &refusal.to_string()));
    }

    Ok(StaticOverlay::External(dir))
}

/// Why a directory outside the markdown root may not be exposed.
///
/// See [`external_folder_refusal`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExternalFolderRefusal {
    /// The filesystem root (`/`, `C:\`).
    FilesystemRoot,
    /// `$HOME` itself, or a directory containing it (`/Users`).
    HomeDir,
    /// A directory containing a served root (the markdown root or the static
    /// overlay) — it would expose every sibling of that root and, for the
    /// markdown root, the markdown source with its hidden files.
    ContainsRoot(PathBuf),
    /// A hidden (leading-dot) directory on the way to it, below the point it
    /// shares with the root: `~/.ssh`, `~/.config/app`, `<project>/.git`.
    Hidden(String),
}

impl std::fmt::Display for ExternalFolderRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::FilesystemRoot => write!(f, "it is the filesystem root"),
            Self::HomeDir => write!(f, "it is the home directory, or contains it"),
            Self::ContainsRoot(root) => write!(
                f,
                "resolves to a directory that contains the markdown root ({}), which would \
                 expose every sibling of the root — and the markdown source itself; name a \
                 specific directory instead",
                root.display()
            ),
            Self::Hidden(name) => write!(
                f,
                "it is inside the hidden directory {name:?}; hidden files are never served"
            ),
        }
    }
}

/// The policy for exposing a directory that lives **outside** the markdown
/// root: the static overlay ([`resolve_static_overlay`]) and read-only symlink
/// mounts ([`crate::vault::MountPolicy`]) both ask this one function, so they
/// cannot drift.
///
/// `dir` must be canonical. `protected_roots` are the canonical directories
/// already being served, the one the folder is being exposed *from* first
/// (the markdown root, or the static overlay for a link inside it). Refused,
/// in order:
///
/// - the filesystem root;
/// - `$HOME`, or any directory containing it (`/home`, `/Users`): a link to
///   the home directory exposes everything the user owns;
/// - any directory containing a protected root (`content -> ..`);
/// - any directory with a hidden component **below the point it shares with
///   `protected_roots[0]`** — `~/.ssh` for a repository in `~/notes`, or
///   `<project>/.git` for `<project>/content`. Only the part below the shared
///   ancestor counts, so a repository that itself lives inside a hidden
///   directory (`~/.local/share/notes`) can still reach a sibling there.
///
/// What this deliberately does *not* refuse: anything else. A directory
/// symlink is an explicit act by whoever created it; the policy only rules out
/// targets that are never a sensible thing to publish.
pub fn external_folder_refusal(
    dir: &Path,
    protected_roots: &[&Path],
) -> Option<ExternalFolderRefusal> {
    let home = home_dir().map(|home| home.canonicalize().unwrap_or(home));
    external_folder_refusal_with_home(dir, protected_roots, home.as_deref())
}

/// [`external_folder_refusal`] with `$HOME` supplied, so the policy is testable
/// without touching the process environment. `home` must be canonical.
pub fn external_folder_refusal_with_home(
    dir: &Path,
    protected_roots: &[&Path],
    home: Option<&Path>,
) -> Option<ExternalFolderRefusal> {
    if dir.parent().is_none() {
        return Some(ExternalFolderRefusal::FilesystemRoot);
    }
    if home.is_some_and(|home| home.starts_with(dir)) {
        return Some(ExternalFolderRefusal::HomeDir);
    }
    if let Some(root) = protected_roots.iter().find(|root| root.starts_with(dir)) {
        return Some(ExternalFolderRefusal::ContainsRoot(root.to_path_buf()));
    }
    let shared = protected_roots.first().map_or(0, |root| {
        dir.components()
            .zip(root.components())
            .take_while(|(a, b)| a == b)
            .count()
    });
    dir.components()
        .skip(shared)
        .filter_map(|component| match component {
            std::path::Component::Normal(name) => name.to_str(),
            _ => None,
        })
        .find(|name| name.starts_with('.'))
        .map(|name| ExternalFolderRefusal::Hidden(name.to_string()))
}

/// How far above the markdown root an outside-the-root `static_folder` may reach.
///
/// One level covers `repo/content` + `repo/static`. Two covers the framework
/// layout this was raised for: SvelteKit puts routes at `<project>/src/routes`
/// (a route's filesystem path *is* its URL, so the markdown root has to live
/// there) while assets live at `<project>/static`.
///
/// Three is not on the table. At three levels the anchor for a repository in a
/// temp directory is the *system* temp directory — which is what
/// `test_validate_static_folder_symlink_escape_fails` relies on being out of
/// reach — and the same shape generalizes: a checkout's anchor becomes the
/// workspace folder holding every unrelated checkout.
const MAX_STATIC_FOLDER_ASCENT: usize = 2;

/// Why [`static_folder_anchor`] stopped climbing, so a refusal names the wall it
/// hit instead of reporting "outside the boundary" for four different reasons.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AscentStop {
    /// Spent the whole ascent budget; the anchor is [`MAX_STATIC_FOLDER_ASCENT`]
    /// levels above the root.
    Budget,
    /// The markdown root has no parent — it *is* a filesystem root.
    RootHasNoParent,
    /// The next directory up is the filesystem root.
    FilesystemRoot,
    /// The next directory up is `$HOME`, or a directory containing it.
    HomeDir,
}

impl AscentStop {
    /// The reason text for a `static_folder` that landed outside `anchor`.
    ///
    /// Naming the anchor tells the operator what *would* have worked, which the
    /// old fixed-boundary messages could leave implicit because there was only
    /// ever one candidate.
    fn refusal(self, anchor: &Path) -> String {
        match self {
            Self::RootHasNoParent => {
                "resolves outside the markdown root, which has no parent directory".to_string()
            }
            Self::HomeDir => format!(
                "resolves outside {}, and the next directory up is the home directory",
                anchor.display()
            ),
            Self::FilesystemRoot => format!(
                "resolves outside {}, and the next directory up is the filesystem root",
                anchor.display()
            ),
            Self::Budget => format!(
                "resolves outside {}; an overlay may reach at most \
                 {MAX_STATIC_FOLDER_ASCENT} levels above the markdown root",
                anchor.display()
            ),
        }
    }
}

/// The highest directory an outside-the-root overlay may live under, and why the
/// climb stopped there.
///
/// Climbs at most [`MAX_STATIC_FOLDER_ASCENT`] levels, refusing at *every* level
/// to step into the filesystem root or into `$HOME` (or a directory containing
/// it). Checking at every level rather than only at the final anchor is what
/// makes the first turn of the loop reproduce the old one-level policy exactly,
/// so the ascent can only ever widen what was already accepted, never narrow it.
fn static_folder_anchor(root: &Path) -> (PathBuf, AscentStop) {
    let mut anchor = root;
    for _ in 0..MAX_STATIC_FOLDER_ASCENT {
        // Only reachable on the first turn: every later `anchor` is a directory
        // this loop has already proved has a parent.
        let Some(parent) = anchor.parent() else {
            return (anchor.to_path_buf(), AscentStop::RootHasNoParent);
        };
        // Tested before the home guard because `contains_home_dir` is true of
        // the filesystem root on every normal system — `$HOME` starts with `/`
        // — and "the next directory up is the home directory" is the wrong
        // thing to tell someone whose root is `/notes`.
        if parent.parent().is_none() {
            return (anchor.to_path_buf(), AscentStop::FilesystemRoot);
        }
        if contains_home_dir(parent) {
            return (anchor.to_path_buf(), AscentStop::HomeDir);
        }
        anchor = parent;
    }
    (anchor.to_path_buf(), AscentStop::Budget)
}

/// True when `path` begins at a filesystem root or a drive prefix.
///
/// Not `Path::is_absolute`: on Windows that is false for `/etc`, which is rooted
/// but prefixless, and a rooted path escapes the root just as thoroughly as a
/// fully-qualified one.
fn is_rooted(path: &Path) -> bool {
    use std::path::Component;
    matches!(
        path.components().next(),
        Some(Component::RootDir | Component::Prefix(_))
    )
}

/// Canonicalizes `path`, falling back to lexical normalization when it does not
/// exist. Never fails, so a not-yet-created path still gets a comparable form.
pub(crate) fn resolve_existing_or_lexical(path: &Path) -> PathBuf {
    path.canonicalize()
        .unwrap_or_else(|_| lexically_normalize(path))
}

/// Resolves `.` and `..` components without touching the filesystem.
///
/// Only sound for paths that are already canonical up to the missing tail, which
/// is how [`resolve_existing_or_lexical`] uses it: symlinks earlier in the path
/// have already been resolved, so popping a component cannot be misled by one.
fn lexically_normalize(path: &Path) -> PathBuf {
    use std::path::Component;
    path.components()
        .fold(PathBuf::new(), |mut normalized, component| {
            match component {
                Component::CurDir => {}
                Component::ParentDir => {
                    // `pop` fails both at a filesystem root (where `..` is a
                    // no-op) and on an empty relative accumulator (where `..`
                    // must be preserved). Only the latter keeps the component.
                    if !normalized.pop() && !is_rooted(&normalized) {
                        normalized.push(Component::ParentDir);
                    }
                }
                other => normalized.push(other),
            }
            normalized
        })
}

/// Builds the error for a rejected `static_folder` value.
///
/// `ConfigError` has no dedicated variant for this, so the message is carried
/// by a synthetic `figment::Error` inside `ParseFailed` (see the followup note
/// in the review: a `ConfigError::InvalidStaticFolder` variant belongs in
/// `errors.rs`).
fn invalid_static_folder(value: &str, reason: &str) -> ConfigError {
    ConfigError::ParseFailed(Box::new(figment::Error::from(format!(
        "Invalid static_folder {value:?}: {reason}"
    ))))
}

impl Config {
    /// The fence rules of `claimed_languages` and `collapsed_fences`
    /// ([`crate::fences`]), for a render.
    pub fn fence_rules(&self) -> crate::fences::FenceRules {
        crate::fences::FenceRules::new(&self.claimed_languages, &self.collapsed_fences)
            .with_regions(&self.collapsed_regions)
    }

    /// Whether `other` configures the same thing as `self`, field for field
    /// (compared in serialized form, so the `#[serde(skip)]` fields — the
    /// CLI-named hidden directories and the mount switch, which come from the
    /// invocation rather than the configuration — do not count). How a configuration reload tells a `config.toml` that was only
    /// touched from one that changed.
    pub fn same_settings(&self, other: &Config) -> bool {
        match (serde_json::to_value(self), serde_json::to_value(other)) {
            (Ok(a), Ok(b)) => a == b,
            _ => false,
        }
    }
}

/// What went wrong loading the configuration, in one line a reader can act
/// on: what a configuration reload logs and puts in `errors.json`'s
/// `config_parse_error`.
///
/// A parse failure's useful part — the file, key and line figment reports —
/// is not in `ConfigError::ParseFailed`'s `Display` and not exposed as its
/// `source`, so it is unwrapped here rather than changing the error's text
/// (which the CLI prints when a launch fails).
pub fn config_error_message(error: &crate::MbrError) -> String {
    match error {
        crate::MbrError::Config(ConfigError::ParseFailed(figment)) => {
            format!("{error}: {figment}")
        }
        other => error_chain(other),
    }
}

/// An error and its sources, one line; a source already part of the message
/// is not repeated.
fn error_chain(error: &dyn std::error::Error) -> String {
    let mut message = error.to_string();
    let mut source = error.source();
    while let Some(cause) = source {
        let text = cause.to_string();
        if !message.contains(&text) {
            message.push_str(": ");
            message.push_str(&text);
        }
        source = cause.source();
    }
    message
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_title_case() {
        assert_eq!(title_case("tags"), "Tag");
        assert_eq!(title_case("performers"), "Performer");
        assert_eq!(title_case("category"), "Category");
        assert_eq!(title_case("Tag"), "Tag");
        assert_eq!(title_case("s"), "S");
        assert_eq!(title_case(""), "");
    }

    #[test]
    fn test_tag_source_singular_label_explicit() {
        let source = TagSource {
            field: "taxonomy.performers".to_string(),
            label: Some("Performer".to_string()),
            label_plural: None,
        };
        assert_eq!(source.singular_label(), "Performer");
    }

    #[test]
    fn test_tag_source_singular_label_derived() {
        let source = TagSource {
            field: "tags".to_string(),
            label: None,
            label_plural: None,
        };
        assert_eq!(source.singular_label(), "Tag");
    }

    #[test]
    fn test_tag_source_singular_label_derived_nested() {
        let source = TagSource {
            field: "taxonomy.performers".to_string(),
            label: None,
            label_plural: None,
        };
        assert_eq!(source.singular_label(), "Performer");
    }

    #[test]
    fn test_tag_source_plural_label_explicit() {
        let source = TagSource {
            field: "taxonomy.performers".to_string(),
            label: None,
            label_plural: Some("Performers".to_string()),
        };
        assert_eq!(source.plural_label(), "Performers");
    }

    #[test]
    fn test_tag_source_plural_label_derived() {
        let source = TagSource {
            field: "tags".to_string(),
            label: None,
            label_plural: None,
        };
        assert_eq!(source.plural_label(), "Tags");
    }

    #[test]
    fn test_tag_source_url_source() {
        let source = TagSource {
            field: "Tags".to_string(),
            label: None,
            label_plural: None,
        };
        assert_eq!(source.url_source(), "tags");

        let source = TagSource {
            field: "taxonomy.Performers".to_string(),
            label: None,
            label_plural: None,
        };
        assert_eq!(source.url_source(), "taxonomy.performers");
    }

    #[test]
    fn test_default_tag_sources() {
        let sources = default_tag_sources();
        assert_eq!(sources.len(), 1);
        assert_eq!(sources[0].field, "tags");
        assert_eq!(sources[0].singular_label(), "Tag");
        assert_eq!(sources[0].plural_label(), "Tags");
        assert_eq!(sources[0].url_source(), "tags");
    }

    #[test]
    fn test_config_default_has_tag_sources() {
        let config = Config::default();
        assert_eq!(config.tag_sources.len(), 1);
        assert_eq!(config.tag_sources[0].field, "tags");
        assert!(config.build_tag_pages);
    }

    #[test]
    fn test_config_default_has_relationship_types() {
        let config = Config::default();
        assert!(config.relationship_tracking);
        let names: Vec<&str> = config
            .relationship_types
            .iter()
            .map(|t| t.name.as_str())
            .collect();
        assert_eq!(
            names,
            [
                "parent",
                "child",
                "spouse",
                "sibling",
                "reports_to",
                "manages",
                "assistant",
                "assists",
                "employer",
                "employee",
                "colleague",
            ]
        );
    }

    #[test]
    fn test_default_relationship_types_semantics() {
        let types = default_relationship_types();
        let parent = types.iter().find(|t| t.name == "parent").unwrap();
        assert!(!parent.symmetric);
        assert_eq!(parent.inverse.as_deref(), Some("child"));
        assert_eq!(parent.plural_label(), "Parents");

        let child = types.iter().find(|t| t.name == "child").unwrap();
        assert_eq!(child.inverse.as_deref(), Some("parent"));
        assert_eq!(child.plural_label(), "Children");

        let spouse = types.iter().find(|t| t.name == "spouse").unwrap();
        assert!(spouse.symmetric);
        assert!(spouse.inverse.is_none());
    }

    /// Every default inverse pair must name each other and point opposite ways
    /// in the hierarchy, and share a category — the charts rely on all three.
    #[test]
    fn test_default_relationship_types_pairs_are_coherent() {
        let types = default_relationship_types();
        let by_name = |n: &str| types.iter().find(|t| t.name == n).unwrap();
        for t in &types {
            assert!(t.category.is_some(), "{} has no category", t.name);
            if t.symmetric {
                assert!(t.hierarchy.is_none(), "{} is symmetric", t.name);
                continue;
            }
            let inverse = by_name(t.inverse.as_deref().expect("inverse"));
            assert_eq!(inverse.inverse.as_deref(), Some(t.name.as_str()));
            assert_eq!(inverse.hierarchy, t.hierarchy.map(Hierarchy::flipped));
            assert_eq!(inverse.category, t.category);
        }
        assert_eq!(by_name("reports_to").hierarchy, Some(Hierarchy::Up));
        assert_eq!(by_name("assistant").hierarchy, Some(Hierarchy::Down));
        assert_eq!(by_name("employer").category.as_deref(), Some("work"));
        assert_eq!(by_name("parent").category.as_deref(), Some("family"));
        assert_eq!(by_name("reports_to").plural_label(), "Reports to");
    }

    #[test]
    fn test_relation_type_hierarchy_and_category_deserialize() {
        let json =
            r#"{"name": "mentor", "inverse": "mentee", "hierarchy": "up", "category": "work"}"#;
        let rel: RelationType = serde_json::from_str(json).unwrap();
        assert_eq!(rel.hierarchy, Some(Hierarchy::Up));
        assert_eq!(rel.category.as_deref(), Some("work"));

        let bad = r#"{"name": "mentor", "hierarchy": "sideways"}"#;
        assert!(serde_json::from_str::<RelationType>(bad).is_err());
    }

    #[test]
    fn test_relation_type_label_derivation() {
        let rel = RelationType {
            name: "cousin".to_string(),
            symmetric: true,
            inverse: None,
            label: None,
            label_plural: None,
            hierarchy: None,
            category: None,
        };
        // Auto-derived from name.
        assert_eq!(rel.singular_label(), "Cousin");
        assert_eq!(rel.plural_label(), "Cousins");
    }

    #[test]
    fn test_relation_type_deserialization_minimal() {
        let json = r#"{"name": "friend", "symmetric": true}"#;
        let rel: RelationType = serde_json::from_str(json).unwrap();
        assert_eq!(rel.name, "friend");
        assert!(rel.symmetric);
        assert!(rel.inverse.is_none());
        assert!(rel.label.is_none());
    }

    #[test]
    fn test_tag_source_serialization() {
        let source = TagSource {
            field: "taxonomy.tags".to_string(),
            label: Some("Tag".to_string()),
            label_plural: Some("Tags".to_string()),
        };

        let json = serde_json::to_string(&source).unwrap();
        let parsed: TagSource = serde_json::from_str(&json).unwrap();
        assert_eq!(source, parsed);
    }

    #[test]
    fn test_tag_source_deserialization_minimal() {
        let json = r#"{"field": "tags"}"#;
        let source: TagSource = serde_json::from_str(json).unwrap();
        assert_eq!(source.field, "tags");
        assert!(source.label.is_none());
        assert!(source.label_plural.is_none());
    }

    // ==================== Config Validation Tests ====================

    #[test]
    fn test_validate_default_config_passes() {
        let config = Config::default();
        assert!(config.validate().is_ok());
    }

    #[test]
    fn test_validate_port_zero_fails() {
        let config = Config {
            port: 0,
            ..Default::default()
        };
        let result = config.validate();
        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(matches!(err, ConfigError::InvalidPort { port: 0 }));
    }

    #[test]
    fn test_validate_valid_ports_pass() {
        // Test minimum valid port
        let config = Config {
            port: 1,
            ..Default::default()
        };
        assert!(config.validate().is_ok());

        // Test common ports
        let config = Config {
            port: 80,
            ..Default::default()
        };
        assert!(config.validate().is_ok());

        let config = Config {
            port: 443,
            ..Default::default()
        };
        assert!(config.validate().is_ok());

        // Test maximum valid port
        let config = Config {
            port: 65535,
            ..Default::default()
        };
        assert!(config.validate().is_ok());
    }

    #[test]
    fn test_validate_sidebar_max_items_zero_fails() {
        let config = Config {
            sidebar_max_items: 0,
            ..Default::default()
        };
        let result = config.validate();
        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(matches!(
            err,
            ConfigError::InvalidSidebarMaxItems { value: 0 }
        ));
    }

    #[test]
    fn test_validate_valid_sidebar_max_items_pass() {
        let config = Config {
            sidebar_max_items: 1,
            ..Default::default()
        };
        assert!(config.validate().is_ok());

        let config = Config {
            sidebar_max_items: 100,
            ..Default::default()
        };
        assert!(config.validate().is_ok());

        let config = Config {
            sidebar_max_items: 10000,
            ..Default::default()
        };
        assert!(config.validate().is_ok());
    }

    #[test]
    fn test_default_gui_menu_bar_is_auto() {
        let config = Config::default();
        assert_eq!(config.gui_menu_bar, MenuBarVisibility::Auto);
    }

    // Typed rather than a `String` so a misspelling is a startup error, not a
    // setting that is silently ignored for the life of the window.
    #[test]
    fn test_gui_menu_bar_parses_each_variant() {
        for (text, expected) in [
            ("auto", MenuBarVisibility::Auto),
            ("always", MenuBarVisibility::Always),
            ("never", MenuBarVisibility::Never),
        ] {
            let parsed: MenuBarVisibility = serde_json::from_str(&format!("\"{text}\"")).unwrap();
            assert_eq!(parsed, expected, "parsing {text}");
        }
    }

    #[test]
    fn test_gui_menu_bar_rejects_unknown_value() {
        let parsed: Result<MenuBarVisibility, _> = serde_json::from_str("\"sometimes\"");
        assert!(parsed.is_err(), "an unknown visibility must not parse");
    }

    // The config-file path, not just the bare enum: a `.mbr/config.toml` that
    // sets this must actually reach `Config`.
    #[test]
    fn test_gui_menu_bar_from_config_file() {
        let config: Config = Figment::from(Serialized::defaults(Config::default()))
            .merge(Toml::string("gui_menu_bar = \"always\""))
            .extract()
            .unwrap();
        assert_eq!(config.gui_menu_bar, MenuBarVisibility::Always);
    }

    #[test]
    fn test_fence_settings_from_config_file() {
        let defaults = Config::default();
        assert!(defaults.claimed_languages.is_empty());
        assert_eq!(
            defaults.collapsed_fences,
            crate::fences::default_collapsed_fences()
        );

        let config: Config = Figment::from(Serialized::defaults(Config::default()))
            .merge(Toml::string(
                "claimed_languages = [\"ledgeline-report\"]\n\
                 [[collapsed_fences]]\nlanguage = \"sql\"\nnote_types = [\"report\"]\n\
                 [[collapsed_fences]]\nlanguage = \"dot\"\nsummary = \"Show graph source\"\n",
            ))
            .extract()
            .unwrap();
        assert_eq!(config.claimed_languages, ["ledgeline-report"]);
        assert_eq!(
            config.collapsed_fences,
            [
                crate::fences::CollapsedFence {
                    language: "sql".to_string(),
                    note_types: vec!["report".to_string()],
                    summary: None,
                },
                crate::fences::CollapsedFence {
                    language: "dot".to_string(),
                    note_types: vec![],
                    summary: Some("Show graph source".to_string()),
                },
            ]
        );

        let off: Config = Figment::from(Serialized::defaults(Config::default()))
            .merge(Toml::string("collapsed_fences = []"))
            .extract()
            .unwrap();
        assert!(off.collapsed_fences.is_empty());

        assert_eq!(
            Config::default().collapsed_regions,
            crate::fences::default_collapsed_regions()
        );
        let regions: Config = Figment::from(Serialized::defaults(Config::default()))
            .merge(Toml::string(
                "[[collapsed_regions]]\nstart = \"a\"\nend = \"/a\"\nnote_types = [\"dash\"]\n",
            ))
            .extract()
            .unwrap();
        assert_eq!(
            regions.collapsed_regions,
            [crate::fences::CollapsedRegion {
                start: "a".to_string(),
                end: "/a".to_string(),
                summary: None,
                note_types: vec!["dash".to_string()],
            }]
        );
        assert_eq!(regions.fence_rules().regions_for(Some("dash")).count(), 1);
    }

    #[test]
    fn test_default_graph_depth_is_2() {
        let config = Config::default();
        assert_eq!(config.graph_depth, 2);
    }

    #[test]
    fn test_validate_graph_depth_zero_fails() {
        let config = Config {
            graph_depth: 0,
            ..Default::default()
        };
        let result = config.validate();
        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(matches!(err, ConfigError::InvalidGraphDepth { value: 0 }));
    }

    #[test]
    fn test_validate_graph_depth_six_fails() {
        let config = Config {
            graph_depth: 6,
            ..Default::default()
        };
        let result = config.validate();
        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(matches!(err, ConfigError::InvalidGraphDepth { value: 6 }));
    }

    #[test]
    fn test_validate_graph_depth_bounds_pass() {
        let config = Config {
            graph_depth: 1,
            ..Default::default()
        };
        assert!(config.validate().is_ok());

        let config = Config {
            graph_depth: 5,
            ..Default::default()
        };
        assert!(config.validate().is_ok());
    }

    #[test]
    fn test_default_flashcards_options() {
        let config = Config::default();
        assert!((config.flashcards_concentric_threshold - 0.7).abs() < f64::EPSILON);
        assert!(config.flashcards_progress_indicators);
    }

    #[test]
    fn test_validate_flashcards_concentric_threshold_bounds() {
        for bad in [0.0, -0.5, 1.01, f64::NAN, f64::INFINITY] {
            let config = Config {
                flashcards_concentric_threshold: bad,
                ..Default::default()
            };
            assert!(
                matches!(
                    config.validate(),
                    Err(ConfigError::InvalidFlashcardsConcentricThreshold { .. })
                ),
                "{bad} must be rejected"
            );
        }
        for good in [0.01, 0.5, 1.0] {
            let config = Config {
                flashcards_concentric_threshold: good,
                ..Default::default()
            };
            assert!(config.validate().is_ok(), "{good} must be accepted");
        }
    }

    #[test]
    fn test_config_read_flashcards_options_from_toml() {
        let _guard = env_lock();
        let repo = repo_with_mbr_dir(Some(
            "flashcards_concentric_threshold = 0.85\nflashcards_progress_indicators = false\n",
        ));

        let config = Config::read(repo.path()).expect("toml must load");

        assert!((config.flashcards_concentric_threshold - 0.85).abs() < f64::EPSILON);
        assert!(!config.flashcards_progress_indicators);
    }

    #[test]
    fn test_config_read_flashcards_options_from_env() {
        let _guard = env_lock();
        let repo = repo_with_mbr_dir(Some("flashcards_concentric_threshold = 0.9\n"));
        let _env = EnvVars::set(&[
            ("MBR_FLASHCARDS_CONCENTRIC_THRESHOLD", "0.6"),
            ("MBR_FLASHCARDS_PROGRESS_INDICATORS", "false"),
        ]);

        let config = Config::read(repo.path()).expect("env must load");

        assert!((config.flashcards_concentric_threshold - 0.6).abs() < f64::EPSILON);
        assert!(!config.flashcards_progress_indicators);
    }

    #[test]
    fn test_config_read_rejects_out_of_range_flashcards_threshold() {
        let _guard = env_lock();
        let repo = repo_with_mbr_dir(Some("flashcards_concentric_threshold = 1.5\n"));

        let err = Config::read(repo.path()).expect_err("1.5 must abort loading");

        assert!(
            matches!(
                err,
                crate::MbrError::Config(ConfigError::InvalidFlashcardsConcentricThreshold { .. })
            ),
            "got: {err:?}"
        );
    }

    #[test]
    fn test_template_output_max_bytes_defaults_reads_and_validates() {
        let _guard = env_lock();
        assert_eq!(
            Config::default().template_output_max_bytes,
            crate::template_guard::DEFAULT_TEMPLATE_OUTPUT_MAX_BYTES
        );

        // The repository's config file can neither raise nor lower the cap,
        // and the key does not break parsing (unknown keys are ignored).
        for toml in [
            "template_output_max_bytes = 999999999999\n",
            "template_output_max_bytes = 0\n",
            "template_output_max_bytes = \"lots\"\n",
        ] {
            let repo = repo_with_mbr_dir(Some(toml));
            for read in [Config::read, Config::read_at_root, Config::read_for_gui] {
                assert_eq!(
                    read(repo.path()).unwrap().template_output_max_bytes,
                    crate::template_guard::DEFAULT_TEMPLATE_OUTPUT_MAX_BYTES,
                    "{toml}"
                );
            }
        }

        // The operator's environment sets it, beating the file, on every path.
        let repo = repo_with_mbr_dir(Some("template_output_max_bytes = 4096\n"));
        {
            let _env = EnvVars::set(&[(TEMPLATE_OUTPUT_MAX_BYTES_ENV, " 8192 ")]);
            for read in [Config::read, Config::read_at_root, Config::read_for_gui] {
                assert_eq!(read(repo.path()).unwrap().template_output_max_bytes, 8192);
            }
        }

        // Fail closed: 0 and an unparsable value refuse to load.
        {
            let _env = EnvVars::set(&[(TEMPLATE_OUTPUT_MAX_BYTES_ENV, "0")]);
            let err = Config::read(repo.path()).expect_err("0 must abort loading");
            assert!(
                matches!(
                    err,
                    crate::MbrError::Config(ConfigError::InvalidTemplateOutputMaxBytes {
                        value: 0
                    })
                ),
                "got: {err:?}"
            );
        }
        for bad in ["16MB", "-1", "", "1e6"] {
            let _env = EnvVars::set(&[(TEMPLATE_OUTPUT_MAX_BYTES_ENV, bad)]);
            let err = Config::read(repo.path()).expect_err(bad);
            assert!(
                matches!(
                    err,
                    crate::MbrError::Config(ConfigError::InvalidTemplateOutputMaxBytesEnv { .. })
                ),
                "{bad}: {err:?}"
            );
        }
    }

    #[test]
    fn test_validate_build_concurrency_zero_fails() {
        let config = Config {
            build_concurrency: Some(0),
            ..Default::default()
        };
        let result = config.validate();
        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(matches!(
            err,
            ConfigError::InvalidBuildConcurrency { value: 0 }
        ));
    }

    #[test]
    fn test_validate_build_concurrency_none_passes() {
        let config = Config {
            build_concurrency: None, // Auto-detect
            ..Default::default()
        };
        assert!(config.validate().is_ok());
    }

    #[test]
    fn test_validate_valid_build_concurrency_pass() {
        let config = Config {
            build_concurrency: Some(1),
            ..Default::default()
        };
        assert!(config.validate().is_ok());

        let config = Config {
            build_concurrency: Some(8),
            ..Default::default()
        };
        assert!(config.validate().is_ok());

        let config = Config {
            build_concurrency: Some(32),
            ..Default::default()
        };
        assert!(config.validate().is_ok());
    }

    #[test]
    fn test_base_url_defaults_to_root() {
        let config = Config::default();
        assert_eq!(config.base_url, "/");
        assert!(config.validate().is_ok());
    }

    #[test]
    fn test_normalize_base_url_anchors_both_ends() {
        for (raw, expected) in [
            ("", "/"),
            ("/", "/"),
            ("  /  ", "/"),
            ("my-repo", "/my-repo/"),
            ("/my-repo", "/my-repo/"),
            ("my-repo/", "/my-repo/"),
            ("/my-repo/", "/my-repo/"),
            ("/a//b///", "/a/b/"),
            ("/docs/v2/", "/docs/v2/"),
            ("/my%20site/", "/my%20site/"),
        ] {
            assert_eq!(normalize_base_url(raw).unwrap(), expected, "{raw:?}");
        }
    }

    #[test]
    fn test_normalize_base_url_refuses_non_paths() {
        for raw in [
            "https://example.com/my-repo/",
            "//cdn.example.com/",
            "/a/../b/",
            "/./",
            "/my repo/",
            "/a?b",
            "/a#b",
            "/a\\b",
            "/a\"b",
            "/a'b",
            "/a<b",
            "/a>b",
            "/a`b",
            "/a\nb",
        ] {
            let err = normalize_base_url(raw).expect_err(raw);
            assert!(err.to_string().contains("base_url"), "{err}");
        }
    }

    #[test]
    fn test_validate_rejects_bad_base_url() {
        let config = Config {
            base_url: "https://example.com/".to_string(),
            ..Config::default()
        };
        assert!(matches!(
            config.validate(),
            Err(ConfigError::InvalidBaseUrl { .. })
        ));
    }

    #[test]
    fn test_default_title_prefix_empty() {
        let config = Config::default();
        assert_eq!(config.title_prefix, "");
    }

    #[test]
    fn test_default_title_suffix_empty() {
        let config = Config::default();
        assert_eq!(config.title_suffix, "");
    }

    #[test]
    fn test_validate_editing_non_loopback_without_token_fails() {
        let config = Config {
            edit_enabled: true,
            host: IpArray([0, 0, 0, 0]),
            edit_token_hash: None,
            ..Default::default()
        };
        assert!(matches!(
            config.validate(),
            Err(ConfigError::EditingRequiresToken)
        ));
    }

    #[test]
    fn test_validate_editing_non_loopback_with_token_passes() {
        let config = Config {
            edit_enabled: true,
            host: IpArray([0, 0, 0, 0]),
            edit_token_hash: Some("$argon2id$fake".to_string()),
            ..Default::default()
        };
        assert!(config.validate().is_ok());
    }

    #[test]
    fn test_validate_editing_loopback_without_token_passes() {
        let config = Config {
            edit_enabled: true,
            host: IpArray([127, 0, 0, 1]),
            edit_token_hash: None,
            ..Default::default()
        };
        assert!(config.validate().is_ok());
    }

    #[test]
    fn test_validate_oembed_cache_size_zero_is_valid() {
        // Zero means disabled, which is valid
        let config = Config {
            oembed_cache_size: 0,
            ..Default::default()
        };
        assert!(config.validate().is_ok());
    }

    /// The media metadata cache must have its own budget: it stores JPEG cover
    /// payloads, not the oembed cache's short text metadata.
    #[test]
    fn test_media_cache_size_default_is_independent_of_oembed() {
        let config = Config::default();
        assert_eq!(config.media_cache_size, 64 * 1024 * 1024);
        assert_ne!(
            config.media_cache_size, config.oembed_cache_size,
            "media cache must not inherit the oembed text-metadata budget"
        );
    }

    /// Disabling the oembed cache (`--oembed-cache-size 0`) must not disable
    /// media caching as a side effect.
    #[test]
    fn test_disabling_oembed_cache_keeps_media_cache_enabled() {
        let config = Config {
            oembed_cache_size: 0,
            ..Default::default()
        };
        assert!(config.validate().is_ok());
        assert_eq!(config.media_cache_size, 64 * 1024 * 1024);
    }

    /// A `.mbr/config.toml` written before this option existed must still load
    /// (falling back to the default), and an explicit value must win.
    #[test]
    fn test_media_cache_size_config_file_layering() {
        let without: Config = Figment::new()
            .merge(Serialized::defaults(Config::default()))
            .merge(Toml::string("port = 5201"))
            .extract()
            .expect("config without the key parses");
        assert_eq!(without.media_cache_size, 64 * 1024 * 1024);

        let with: Config = Figment::new()
            .merge(Serialized::defaults(Config::default()))
            .merge(Toml::string("media_cache_size = 1048576"))
            .extract()
            .expect("explicit value parses");
        assert_eq!(with.media_cache_size, 1024 * 1024);
    }

    // ==================== find_root_dir Edge Case Tests ====================

    #[test]
    fn test_find_root_dir_file_without_markers_returns_parent() {
        // Create a temp dir with no markers and a file inside it
        let tmp = tempfile::tempdir().unwrap();
        let file_path = tmp.path().join("test.md");
        std::fs::write(&file_path, "# Hello").unwrap();

        let root = find_root_dir(&file_path);

        // Should return the parent directory, not the file itself
        assert!(
            root.is_dir(),
            "root_dir should be a directory, got: {root:?}"
        );
        assert_eq!(root, tmp.path());
    }

    #[test]
    fn test_find_root_dir_directory_without_markers_returns_itself() {
        let tmp = tempfile::tempdir().unwrap();

        let root = find_root_dir(tmp.path());

        assert!(root.is_dir());
        // Should return the directory itself (or CWD if it's an ancestor)
        // Either way, it should be a directory
        assert!(
            root.is_dir(),
            "root_dir should be a directory, got: {root:?}"
        );
    }

    #[test]
    fn test_find_root_dir_with_git_marker_returns_marker_parent() {
        // When .git exists in a non-home ancestor, find_root_dir should use it
        let tmp = tempfile::tempdir().unwrap();
        let nested = tmp.path().join("sub").join("dir");
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::create_dir(tmp.path().join(".git")).unwrap();

        let file_path = nested.join("test.md");
        std::fs::write(&file_path, "# Hello").unwrap();

        let root = find_root_dir(&file_path);

        // Should find .git and return its parent (tmp root)
        assert_eq!(root, tmp.path().to_path_buf());
        assert!(root.is_dir());
    }

    #[test]
    fn test_is_home_dir() {
        // Reads `HOME` twice (here and inside `is_home_dir`), so it must not
        // interleave with the tests below that swap `HOME` for a temp dir.
        let _guard = env_lock();
        if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
            assert!(is_home_dir(&home));
            assert!(!is_home_dir(Path::new("/tmp")));
        }
    }

    // ==================== static_folder Validation Tests ====================

    /// Builds `<tmp>/project/{content,static}` and returns the temp dir plus the
    /// markdown root (`content`).
    ///
    /// The nesting is deliberate. `Config::default()` uses the *current
    /// directory* as `root_dir`, which would make every boundary assertion below
    /// depend on where the checkout happens to live. Here the root's parent is
    /// `project` (a peer boundary), and `project`'s own parent is the temp dir,
    /// so neither `$HOME` nor the filesystem root is ever the boundary by
    /// accident.
    fn peer_layout() -> (tempfile::TempDir, PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("project/content");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(tmp.path().join("project/static")).unwrap();
        (tmp, root)
    }

    fn config_with_static(root: &Path, static_folder: &str) -> Config {
        Config {
            root_dir: root.to_path_buf(),
            static_folder: static_folder.to_string(),
            ..Default::default()
        }
    }

    /// Retargeted twice: first from "any `..` is an escape" to a one-level
    /// boundary, now to a two-level one. `repo/content` + `repo/static` and
    /// `<project>/src/routes` + `<project>/static` are both real layouts, so
    /// climbing is legal up to [`MAX_STATIC_FOLDER_ASCENT`]. What this still
    /// covers is a hostile `.mbr/config.toml` reaching past that budget, or
    /// grabbing an ancestor of the root wholesale — `..` and `../..` are both
    /// ancestors of `project/content` and would expose the markdown source
    /// itself as raw static files.
    #[test]
    fn test_validate_static_folder_parent_escape_fails() {
        let (_tmp, root) = peer_layout();
        for value in [
            "..",
            "../..",
            "../../../assets",
            "assets/../../../..",
            "assets/../../..",
        ] {
            let err = match config_with_static(&root, value).validate() {
                Err(err) => err,
                Ok(()) => panic!("escaping static_folder must be rejected: {value:?}"),
            };
            assert!(
                format!("{err:?}").contains("static_folder"),
                "error should name static_folder, got: {err:?}"
            );
        }
    }

    /// A `static_folder` that resolves into `$HOME` is refused even though it is
    /// only one level up, because "one level up from a note directory in your
    /// home folder" is the whole home folder. This is the case that keeps
    /// `~/notes` + `static_folder = "../.ssh"` from being servable.
    #[test]
    fn test_validate_static_folder_into_home_fails() {
        let _guard = env_lock();
        let home = tempfile::tempdir().unwrap();
        // macOS hands out `/var/...` temp dirs that canonicalize to
        // `/private/var/...`; `is_home_dir` bridges the two forms, and this
        // keeps the fixture honest about which form it planted.
        let home_str = home.path().to_string_lossy().into_owned();
        let _env = EnvVars::set(&[("HOME", &home_str), ("USERPROFILE", &home_str)]);

        let root = home.path().join("notes");
        std::fs::create_dir(&root).unwrap();
        std::fs::create_dir(home.path().join(".ssh")).unwrap();

        for value in ["..", "../.ssh"] {
            assert!(
                config_with_static(&root, value).validate().is_err(),
                "static_folder {value:?} resolving into $HOME must be rejected"
            );
        }

        // The guard is about *leaving* the root, not about living under $HOME:
        // a normal in-root overlay still works for a vault in the home folder.
        std::fs::create_dir(root.join("static")).unwrap();
        assert!(
            config_with_static(&root, "static").validate().is_ok(),
            "an in-root static folder must still work under $HOME"
        );

        // One level deeper, the ascent budget alone would reach `$HOME` on the
        // second step. The climb has to stop at `<home>/project`, which still
        // leaves the ordinary peer layout working inside it.
        let nested = home.path().join("project/content");
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::create_dir(home.path().join("project/static")).unwrap();
        assert!(
            config_with_static(&nested, "../static").validate().is_ok(),
            "a peer overlay one level below $HOME must still be accepted"
        );
        for value in ["../../static", "../../.ssh", "../.."] {
            assert!(
                config_with_static(&nested, value).validate().is_err(),
                "static_folder {value:?} must not climb through $HOME"
            );
        }
    }

    /// A markdown root sitting directly under `/` has no boundary above it that
    /// isn't the filesystem root itself, so nothing outside it is reachable.
    /// One level down, the ascent budget stops one short for the same reason.
    #[test]
    fn test_validate_static_folder_filesystem_root_boundary_fails() {
        let (root, nested) = if cfg!(windows) {
            (r"C:\notes", r"C:\srv\notes")
        } else {
            ("/notes", "/srv/notes")
        };
        assert!(
            config_with_static(Path::new(root), "../etc")
                .validate()
                .is_err(),
            "a root whose parent is the filesystem root must not reach outside itself"
        );
        assert!(
            config_with_static(Path::new(nested), "../../etc")
                .validate()
                .is_err(),
            "the climb must stop below the filesystem root rather than spending its budget"
        );
    }

    /// Retargeted: an absolute `static_folder` is no longer rejected by
    /// `validate`, because the identical value is legitimate from
    /// `MBR_STATIC_FOLDER`. The untrusted-repo half of the threat moved to
    /// load time — see `test_config_read_rejects_absolute_static_folder_from_toml`.
    /// What is asserted here is the Windows nuance that decision depends on:
    /// `/etc` is rooted even though `Path::is_absolute` says otherwise there.
    #[test]
    fn test_validate_static_folder_absolute_is_deferred_to_provenance() {
        assert!(is_rooted(Path::new("/etc")), "`/etc` is rooted everywhere");
        assert!(
            is_rooted(Path::new(r"C:\etc")) || !cfg!(windows),
            "a drive-prefixed path is rooted on Windows"
        );
        assert!(!is_rooted(Path::new("static")));
        assert!(!is_rooted(Path::new("../static")));

        let (_tmp, root) = peer_layout();
        let absolute = if cfg!(windows) { r"C:\etc" } else { "/etc" };
        for value in [absolute, "/etc"] {
            assert!(
                config_with_static(&root, value).validate().is_ok(),
                "validate must defer an absolute static_folder {value:?} to provenance"
            );
        }
    }

    /// Retargeted: a `static -> ../static` symlink is now the same thing as
    /// writing `static_folder = "../static"`, so it is allowed. The threat that
    /// remains — and that this still covers — is a symlink used to reach
    /// somewhere the literal value could never name, past the peer boundary.
    #[cfg(unix)]
    #[test]
    fn test_validate_static_folder_symlink_escape_fails() {
        let unrelated = tempfile::tempdir().unwrap();
        let secrets = unrelated.path().join("secrets");
        std::fs::create_dir(&secrets).unwrap();

        let (_tmp, root) = peer_layout();
        std::os::unix::fs::symlink(&secrets, root.join("static")).unwrap();

        assert!(
            config_with_static(&root, "static").validate().is_err(),
            "a static_folder symlinked past the peer boundary must be rejected"
        );
    }

    /// A symlink that lands on a legitimate peer is indistinguishable from
    /// naming that peer directly, so it must be accepted for the same reason
    /// `../static` is.
    #[cfg(unix)]
    #[test]
    fn test_validate_static_folder_symlink_to_peer_passes() {
        let (tmp, root) = peer_layout();
        std::os::unix::fs::symlink(tmp.path().join("project/static"), root.join("assets")).unwrap();

        assert!(
            config_with_static(&root, "assets").validate().is_ok(),
            "a static_folder symlinked to a peer of the root must be accepted"
        );
    }

    #[test]
    fn test_validate_static_folder_relative_passes() {
        let (_tmp, root) = peer_layout();
        for value in ["", "static", "assets", "public/assets", "./static"] {
            assert!(
                config_with_static(&root, value).validate().is_ok(),
                "relative static_folder {value:?} must be accepted"
            );
        }
    }

    /// The regression this whole change exists for: `repo/content` holding the
    /// markdown (and the `.mbr/` folder) with `repo/static` alongside it, named
    /// as `static_folder = "../static"`.
    #[test]
    fn test_validate_static_folder_peer_passes() {
        let (tmp, root) = peer_layout();
        std::fs::create_dir_all(tmp.path().join("project/static/videos")).unwrap();

        for value in ["../static", "../static/videos", "./../static"] {
            assert!(
                config_with_static(&root, value).validate().is_ok(),
                "peer static_folder {value:?} must be accepted"
            );
        }
    }

    /// Builds `<tmp>/project/{src/routes,static}` and returns the temp dir plus
    /// the markdown root (`src/routes`) — the SvelteKit shape, where the
    /// framework pins the markdown root two levels below the project because a
    /// route's filesystem path *is* its URL.
    ///
    /// Nested inside a `project` directory for the same reason as
    /// [`peer_layout`]: the anchor two levels up must be `project`'s own parent
    /// (the temp dir), never `$HOME` or the filesystem root by accident.
    fn two_deep_layout() -> (tempfile::TempDir, PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("project/src/routes");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(tmp.path().join("project/static/images")).unwrap();
        (tmp, root)
    }

    /// The regression this change exists for: SvelteKit's `src/routes` holding
    /// the markdown (and `.mbr/`) with the project's `static/` two levels up.
    #[test]
    fn test_validate_static_folder_two_levels_up_passes() {
        let (_tmp, root) = two_deep_layout();

        for value in [
            "../../static",
            "../../static/images",
            "./../../static",
            "../../not-created-yet",
        ] {
            assert!(
                config_with_static(&root, value).validate().is_ok(),
                "two-level static_folder {value:?} must be accepted"
            );
        }
    }

    /// The anchor alone is not the whole rule. With two levels of ascent the
    /// root's own parent has become a legal *descendant* of the anchor, so
    /// without the ancestor check `..` would be accepted — and it serves the
    /// entire `src/` tree, including the markdown sources, as raw static files.
    #[test]
    fn test_validate_static_folder_ancestor_of_root_fails() {
        let (_tmp, root) = two_deep_layout();

        for value in ["..", "../..", "../../src", "../../src/routes/.."] {
            let err = match config_with_static(&root, value).validate() {
                Err(err) => err,
                Ok(()) => panic!("an ancestor of the markdown root must be rejected: {value:?}"),
            };
            assert!(
                format!("{err:?}").contains("contains the markdown root"),
                "error should say the value contains the root, got: {err:?}"
            );
        }
    }

    /// Two levels is the budget, and spending it is what the refusal must say —
    /// these values are neither ancestors of the root nor near `$HOME`, so the
    /// budget is the only thing refusing them.
    #[test]
    fn test_validate_static_folder_three_levels_up_fails() {
        let (_tmp, root) = two_deep_layout();

        for value in ["../../../elsewhere", "../../../../elsewhere"] {
            let err = match config_with_static(&root, value).validate() {
                Err(err) => err,
                Ok(()) => {
                    panic!("static_folder past the ascent budget must be rejected: {value:?}")
                }
            };
            assert!(
                format!("{err:?}").contains("levels above the markdown root"),
                "error should name the ascent limit, got: {err:?}"
            );
        }
    }

    /// The anchor is the one thing the whole policy is measured against, so it
    /// must always be the root or one of its ancestors, and never more than
    /// [`MAX_STATIC_FOLDER_ASCENT`] levels up. A bug that let it wander would
    /// widen every other rule at once.
    #[test]
    fn test_static_folder_anchor_never_leaves_the_root_line() {
        let (tmp, peer_root) = peer_layout();
        let (tmp2, deep_root) = two_deep_layout();

        for root in [
            peer_root.as_path(),
            deep_root.as_path(),
            tmp.path(),
            tmp2.path(),
            Path::new("/"),
            Path::new("/notes"),
        ] {
            let (anchor, _) = static_folder_anchor(root);
            assert!(
                root.starts_with(&anchor),
                "anchor {} is not an ancestor of root {}",
                anchor.display(),
                root.display()
            );
            let climbed = root.components().count() - anchor.components().count();
            assert!(
                climbed <= MAX_STATIC_FOLDER_ASCENT,
                "anchor {} climbed {climbed} levels above {}",
                anchor.display(),
                root.display()
            );
        }
    }

    /// `is_home_dir` fires only on `$HOME` itself, which was enough at one
    /// level. At two it is not: the anchor for `/home/you/notes` would be
    /// `/home`, and `../bob` would then name another account. The climb has to
    /// stop below any directory that *contains* `$HOME`.
    #[test]
    fn test_ascent_stops_at_a_directory_containing_home() {
        let _guard = env_lock();
        let tmp = tempfile::tempdir().unwrap();
        let users = tmp.path().join("Users");
        let home = users.join("alice");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(users.join("bob")).unwrap();

        let home_str = home.to_string_lossy().into_owned();
        let _env = EnvVars::set(&[("HOME", &home_str), ("USERPROFILE", &home_str)]);

        // A root sitting directly under `Users` is the case `is_home_dir` alone
        // misses: its parent is not `$HOME`, it merely *contains* it, and one
        // level of budget is all it takes to get there.
        let beside_home = users.join("notes");
        std::fs::create_dir(&beside_home).unwrap();
        let (anchor, stop) = static_folder_anchor(&beside_home);
        assert_eq!(
            anchor, beside_home,
            "the climb must not step into a directory holding $HOME"
        );
        assert_eq!(stop, AscentStop::HomeDir);
        assert!(
            config_with_static(&beside_home, "../alice")
                .validate()
                .is_err(),
            "$HOME must not be reachable from a sibling of it"
        );

        // And the case it does catch, one level lower, still stops for the
        // same reason rather than spending the second level of budget.
        let root = home.join("notes");
        std::fs::create_dir(&root).unwrap();
        assert_eq!(static_folder_anchor(&root).1, AscentStop::HomeDir);
        assert!(
            config_with_static(&root, "../../bob").validate().is_err(),
            "another account under the same Users directory must not be reachable"
        );
    }

    /// A relative `root_dir` bottoms out at an empty parent rather than at a
    /// filesystem root, and `contains_home_dir` must not claim that empty path
    /// as `$HOME` — `starts_with("")` is true of every path. Pinned because the
    /// distinction is invisible until someone constructs a `Config` by hand.
    #[test]
    fn test_validate_static_folder_relative_root_dir() {
        let root = PathBuf::from("no-such-root-8f2c/content");
        for value in ["../../x", "../../../x"] {
            assert!(
                config_with_static(&root, value).validate().is_err(),
                "a relative root must not reach outside itself: {value:?}"
            );
        }
    }

    /// A UNC share root behaves exactly like `C:\`: it has no parent, so the
    /// climb stops there rather than reaching another share.
    #[cfg(windows)]
    #[test]
    fn test_validate_static_folder_unc_share_boundary() {
        let root = Path::new(r"\\server\share\proj\content");
        assert!(
            config_with_static(root, r"..\..\x").validate().is_err(),
            "the climb must stop at a UNC share root"
        );
    }

    /// Four different walls produce four different refusals. The messages are
    /// the only thing an operator sees when mbr refuses to start, and "outside
    /// the boundary" for all four would not tell them which knob to turn.
    #[test]
    fn test_static_folder_refusal_messages_name_the_wall() {
        let anchor = Path::new("/project");

        assert!(
            AscentStop::RootHasNoParent
                .refusal(anchor)
                .contains("no parent directory")
        );
        assert!(
            AscentStop::HomeDir
                .refusal(anchor)
                .contains("the home directory")
        );
        assert!(
            AscentStop::FilesystemRoot
                .refusal(anchor)
                .contains("the filesystem root")
        );

        let budget = AscentStop::Budget.refusal(anchor);
        assert!(budget.contains("levels above the markdown root"));
        // Each message names the anchor, which is what tells the operator where
        // an overlay *would* have been accepted.
        for stop in [
            AscentStop::HomeDir,
            AscentStop::FilesystemRoot,
            AscentStop::Budget,
        ] {
            assert!(
                stop.refusal(anchor).contains("/project"),
                "refusal should name the anchor: {}",
                stop.refusal(anchor)
            );
        }
    }

    /// A directory that does not exist yet must be judged the same way an
    /// existing one is: `canonicalize` fails, so the lexical fallback has to
    /// produce the same verdict rather than silently passing everything.
    #[test]
    fn test_validate_static_folder_nonexistent_paths_use_lexical_fallback() {
        let (_tmp, root) = peer_layout();
        for value in ["../not-created-yet", "../../not-created-yet"] {
            assert!(
                config_with_static(&root, value).validate().is_ok(),
                "a not-yet-created directory within the ascent budget is still allowed: {value:?}"
            );
        }
        assert!(
            config_with_static(&root, "../../../not-created-yet")
                .validate()
                .is_err(),
            "a nonexistent path past the ascent budget must still be rejected"
        );
    }

    // ==================== find_root_dir $HOME Skip Tests ====================

    /// Serializes tests that mutate process-global environment variables.
    /// Rust runs tests in parallel threads within one process, so `HOME` /
    /// `MBR_*` mutation would otherwise race.
    static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn env_lock() -> std::sync::MutexGuard<'static, ()> {
        // A panicking test poisons the mutex; the guarded state is only the
        // environment, which each test sets up for itself.
        ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Sets environment variables for the duration of a scope and restores
    /// their previous values on drop (including on panic).
    struct EnvVars {
        saved: Vec<(String, Option<std::ffi::OsString>)>,
    }

    impl EnvVars {
        fn set(pairs: &[(&str, &str)]) -> Self {
            let saved = pairs
                .iter()
                .map(|(key, value)| {
                    let previous = std::env::var_os(key);
                    // SAFETY: all environment mutation in these tests happens
                    // under `ENV_LOCK`, and no other thread in the test binary
                    // reads the environment concurrently.
                    unsafe { std::env::set_var(key, value) };
                    ((*key).to_string(), previous)
                })
                .collect();
            Self { saved }
        }
    }

    impl Drop for EnvVars {
        fn drop(&mut self) {
            for (key, previous) in &self.saved {
                // SAFETY: as above - still holding `ENV_LOCK`.
                unsafe {
                    match previous {
                        Some(value) => std::env::set_var(key, value),
                        None => std::env::remove_var(key),
                    }
                }
            }
        }
    }

    /// Regression: a `$HOME` marker match used to `break` out of the whole
    /// marker loop, so a dotfiles `~/.git` hid the `.obsidian` that marks the
    /// real vault and the root collapsed to the leaf directory.
    #[test]
    fn test_find_root_dir_home_marker_does_not_abort_search() {
        let _guard = env_lock();
        let home = tempfile::tempdir().unwrap();
        let home_str = home.path().to_string_lossy().into_owned();
        let _env = EnvVars::set(&[("HOME", &home_str), ("USERPROFILE", &home_str)]);

        // ~/.git (dotfiles repo) plus a real vault at ~/notes.
        std::fs::create_dir(home.path().join(".git")).unwrap();
        let vault = home.path().join("notes");
        std::fs::create_dir(&vault).unwrap();
        std::fs::create_dir(vault.join(".obsidian")).unwrap();
        let leaf = vault.join("projects");
        std::fs::create_dir(&leaf).unwrap();
        let note = leaf.join("plan.md");
        std::fs::write(&note, "# Plan").unwrap();

        assert_eq!(
            find_root_dir(&note),
            vault,
            "the `.obsidian` vault must win once the `$HOME` `.git` is skipped"
        );
    }

    /// The `$HOME` guard itself still holds: when every marker only matches at
    /// `$HOME`, the root falls back to the start directory.
    #[test]
    fn test_find_root_dir_only_home_marker_falls_back() {
        let _guard = env_lock();
        let home = tempfile::tempdir().unwrap();
        let home_str = home.path().to_string_lossy().into_owned();
        let _env = EnvVars::set(&[("HOME", &home_str), ("USERPROFILE", &home_str)]);

        std::fs::create_dir(home.path().join(".git")).unwrap();
        let leaf = home.path().join("notes/projects");
        std::fs::create_dir_all(&leaf).unwrap();
        let note = leaf.join("plan.md");
        std::fs::write(&note, "# Plan").unwrap();

        assert_eq!(find_root_dir(&note), leaf);
    }

    // ==================== explicit_hidden_dirs Tests ====================
    //
    // Purely lexical, so none of these touch the filesystem.

    #[test]
    fn explicit_hidden_dirs_target_equal_to_root_is_empty() {
        let root = Path::new("/repo");
        assert_eq!(explicit_hidden_dirs(root, root), Vec::<PathBuf>::new());
    }

    #[test]
    fn explicit_hidden_dirs_target_is_a_dot_dir() {
        assert_eq!(
            explicit_hidden_dirs(Path::new("/repo"), Path::new("/repo/.scratch")),
            vec![PathBuf::from(".scratch")]
        );
    }

    /// `mbr -s .scratch/sub`: the *chain* is exempt, so `.scratch` is re-admitted
    /// even though the user named something below it. `sub` is not hidden and so
    /// contributes nothing — it never needed re-admitting.
    #[test]
    fn explicit_hidden_dirs_target_nested_under_a_dot_dir() {
        assert_eq!(
            explicit_hidden_dirs(Path::new("/repo"), Path::new("/repo/.scratch/sub")),
            vec![PathBuf::from(".scratch")]
        );
    }

    /// Every hidden link in the chain is returned, not just the outermost: the
    /// scanner prunes at each level, so exempting only `.a` would still leave
    /// `.a/.b` unreachable.
    #[test]
    fn explicit_hidden_dirs_returns_every_hidden_link_in_the_chain() {
        assert_eq!(
            explicit_hidden_dirs(Path::new("/repo"), Path::new("/repo/.a/plain/.b/notes.md")),
            vec![PathBuf::from(".a"), PathBuf::from(".a/plain/.b")]
        );
    }

    #[test]
    fn explicit_hidden_dirs_target_under_a_normal_dir_is_empty() {
        assert_eq!(
            explicit_hidden_dirs(Path::new("/repo"), Path::new("/repo/docs/guide.md")),
            Vec::<PathBuf>::new()
        );
    }

    /// A target that is not under the root cannot name anything the scan would
    /// reach, so it exempts nothing rather than exempting by coincidence of name.
    #[test]
    fn explicit_hidden_dirs_target_outside_root_is_empty() {
        assert_eq!(
            explicit_hidden_dirs(Path::new("/repo"), Path::new("/elsewhere/.scratch")),
            Vec::<PathBuf>::new()
        );
    }

    /// The field is derived from the invocation, so `Config::read` must fill it
    /// in — and `.mbr/config.toml` must not be able to.
    #[test]
    fn test_config_read_derives_explicit_hidden_dirs_from_the_target() {
        let _guard = env_lock();
        let repo = repo_with_mbr_dir(Some("explicit_hidden_dirs = [\".sneaky\"]\n"));
        let scratch = repo.path().join(".scratch");
        std::fs::create_dir(&scratch).unwrap();

        let config = Config::read(&scratch).expect("config must load");

        assert_eq!(config.root_dir, repo.path());
        assert_eq!(config.explicit_hidden_dirs, vec![PathBuf::from(".scratch")]);
    }

    /// `read_at_root` never climbs: a subfolder of a repository is its own
    /// root, and the enclosing repository's config file is not read.
    #[test]
    fn test_config_read_at_root_ignores_enclosing_repositories() {
        let _guard = env_lock();
        let repo = repo_with_mbr_dir(Some("index_file = \"home.md\"\n"));
        let sub = repo.path().join("notes");
        std::fs::create_dir(&sub).unwrap();

        let climbed = Config::read(&sub).expect("config must load");
        assert_eq!(climbed.root_dir, repo.path());
        assert_eq!(climbed.index_file, "home.md");

        let pinned = Config::read_at_root(&sub).expect("config must load");
        assert_eq!(pinned.root_dir, sub);
        assert_eq!(pinned.index_file, Config::default().index_file);
        assert!(pinned.explicit_hidden_dirs.is_empty());
    }

    #[test]
    fn test_config_read_leaves_explicit_hidden_dirs_empty_for_a_plain_target() {
        let _guard = env_lock();
        let repo = repo_with_mbr_dir(None);

        let config = Config::read(repo.path()).expect("config must load");

        assert!(config.explicit_hidden_dirs.is_empty());
    }

    // ==================== Config::read Layering Tests ====================

    /// Creates a repo root pinned by a `.mbr/` directory so `find_root_dir`
    /// cannot wander into whatever markers exist above the temp directory.
    fn repo_with_mbr_dir(config_toml: Option<&str>) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let mbr = dir.path().join(".mbr");
        std::fs::create_dir(&mbr).unwrap();
        if let Some(contents) = config_toml {
            std::fs::write(mbr.join("config.toml"), contents).unwrap();
        }
        dir
    }

    #[test]
    fn test_config_read_defaults_only() {
        let _guard = env_lock();
        let repo = repo_with_mbr_dir(None);

        let config = Config::read(repo.path()).expect("defaults must load");

        assert_eq!(config.theme, Config::default().theme);
        assert_eq!(config.port, DEFAULT_PORT);
        assert_eq!(config.root_dir, repo.path());
    }

    #[test]
    fn test_config_read_toml_overrides_defaults() {
        let _guard = env_lock();
        let repo = repo_with_mbr_dir(Some("theme = \"amber\"\nport = 5321\n"));

        let config = Config::read(repo.path()).expect("toml must load");

        assert_eq!(config.theme, "amber");
        assert_eq!(config.port, 5321);
    }

    #[test]
    fn test_config_read_env_overrides_defaults() {
        let _guard = env_lock();
        let repo = repo_with_mbr_dir(None);
        let _env = EnvVars::set(&[("MBR_THEME", "cyan"), ("MBR_PORT", "5322")]);

        let config = Config::read(repo.path()).expect("env must load");

        assert_eq!(config.theme, "cyan");
        assert_eq!(config.port, 5322);
    }

    /// `EditingRequiresToken` tells operators they can supply the hash as
    /// `MBR_EDIT_TOKEN_HASH` instead of editing the repository's config.toml.
    /// Pin that the env layer really maps to `edit_token_hash`, and that it
    /// satisfies the non-loopback check on its own.
    #[test]
    fn test_config_read_edit_token_hash_from_env() {
        let _guard = env_lock();
        let repo = repo_with_mbr_dir(Some("edit_enabled = true\nhost = \"0.0.0.0\"\n"));
        let _env = EnvVars::set(&[("MBR_EDIT_TOKEN_HASH", "$argon2id$from-env")]);

        let config = Config::read(repo.path()).expect("env-supplied hash must satisfy validate");

        assert_eq!(
            config.edit_token_hash.as_deref(),
            Some("$argon2id$from-env")
        );
    }

    // ==================== edit_enabled defaults per mode ====================

    #[test]
    fn test_edit_enabled_defaults_off_for_read_and_on_for_gui() {
        let _guard = env_lock();
        let repo = repo_with_mbr_dir(None);

        assert!(
            !Config::read(repo.path()).unwrap().edit_enabled,
            "server/build"
        );
        assert!(!Config::read_at_root(repo.path()).unwrap().edit_enabled);
        assert!(
            Config::read_for_gui(repo.path()).unwrap().edit_enabled,
            "GUI"
        );
        assert!(!Config::default().edit_enabled);
        assert!(Config::gui_defaults().edit_enabled);
    }

    /// The GUI default is only a default: the repository's config turns it off.
    #[test]
    fn test_gui_edit_default_yields_to_config_false() {
        let _guard = env_lock();
        let repo = repo_with_mbr_dir(Some("edit_enabled = false\n"));

        assert!(!Config::read_for_gui(repo.path()).unwrap().edit_enabled);
    }

    /// ... and so does the environment, over the config file as usual.
    #[test]
    fn test_gui_edit_default_yields_to_env_false() {
        let _guard = env_lock();
        let repo = repo_with_mbr_dir(None);
        let _env = EnvVars::set(&[("MBR_EDIT_ENABLED", "false")]);
        assert!(!Config::read_for_gui(repo.path()).unwrap().edit_enabled);
        drop(_env);

        let repo = repo_with_mbr_dir(Some("edit_enabled = true\n"));
        let _env = EnvVars::set(&[("MBR_EDIT_ENABLED", "false")]);
        assert!(!Config::read_for_gui(repo.path()).unwrap().edit_enabled);
    }

    /// The server is off unless asked, and the config or env can ask.
    #[test]
    fn test_server_edit_enabled_by_config_or_env() {
        let _guard = env_lock();
        let repo = repo_with_mbr_dir(Some("edit_enabled = true\n"));
        assert!(Config::read(repo.path()).unwrap().edit_enabled);

        let repo = repo_with_mbr_dir(None);
        let _env = EnvVars::set(&[("MBR_EDIT_ENABLED", "true")]);
        assert!(Config::read(repo.path()).unwrap().edit_enabled);
    }

    /// A GUI default on a non-loopback host without a token is dropped rather
    /// than failing the launch; asked for explicitly, it still fails.
    #[test]
    fn test_gui_edit_default_dropped_on_a_non_loopback_host_without_a_token() {
        let _guard = env_lock();
        let repo = repo_with_mbr_dir(Some("host = \"0.0.0.0\"\n"));
        let config = Config::read_for_gui(repo.path()).expect("default must not fail");
        assert!(!config.edit_enabled);

        let repo = repo_with_mbr_dir(Some(
            "host = \"0.0.0.0\"\nedit_token_hash = \"$argon2id$x\"\n",
        ));
        assert!(
            Config::read_for_gui(repo.path()).unwrap().edit_enabled,
            "token"
        );

        let repo = repo_with_mbr_dir(Some("host = \"0.0.0.0\"\nedit_enabled = true\n"));
        assert!(matches!(
            Config::read_for_gui(repo.path()),
            Err(crate::MbrError::Config(ConfigError::EditingRequiresToken))
        ));
    }

    #[test]
    fn test_editing_needs_token() {
        let base = Config {
            edit_enabled: true,
            host: IpArray([0, 0, 0, 0]),
            ..Config::default()
        };
        assert!(base.editing_needs_token());
        assert!(
            !Config {
                edit_token_hash: Some("h".into()),
                ..base.clone()
            }
            .editing_needs_token()
        );
        assert!(
            !Config {
                host: IpArray([127, 0, 0, 1]),
                ..base.clone()
            }
            .editing_needs_token()
        );
        assert!(
            !Config {
                edit_enabled: false,
                ..base
            }
            .editing_needs_token()
        );
    }

    /// The documented precedence: `MBR_*` beats `.mbr/config.toml` beats
    /// defaults. This matters for security, not just ergonomics - the toml
    /// layer ships inside the (possibly untrusted) markdown repository, so an
    /// operator must be able to override it from outside.
    #[test]
    fn test_config_read_env_beats_toml_beats_defaults() {
        let _guard = env_lock();
        let repo = repo_with_mbr_dir(Some(
            "theme = \"amber\"\nport = 5321\nindex_file = \"home.md\"\n",
        ));
        let _env = EnvVars::set(&[("MBR_THEME", "cyan")]);

        let config = Config::read(repo.path()).expect("all three layers must load");

        assert_eq!(config.theme, "cyan", "env must win over the config file");
        assert_eq!(
            config.index_file, "home.md",
            "config file must win over defaults where env is silent"
        );
        assert_eq!(
            config.port, 5321,
            "config file must win over defaults where env is silent"
        );
        assert_eq!(
            config.markdown_extensions,
            Config::default().markdown_extensions,
            "untouched keys keep the compiled-in default"
        );
    }

    /// `.markdown` is markdown out of the box, after `.md`: the order is the
    /// precedence when `foo.md` and `foo.markdown` share a URL.
    #[test]
    fn test_markdown_extensions_default_to_md_then_markdown() {
        assert_eq!(Config::default().markdown_extensions, ["md", "markdown"]);
    }

    // ==================== tasks_ignore_globs Tests ====================

    /// Opt-in: an unconfigured repository indexes every file's tasks.
    #[test]
    fn test_tasks_ignore_globs_defaults_to_empty() {
        assert!(Config::default().tasks_ignore_globs.is_empty());
    }

    #[test]
    fn test_config_read_tasks_ignore_globs_from_toml() {
        let _guard = env_lock();
        let repo = repo_with_mbr_dir(Some(
            "tasks_ignore_globs = [\"templates/**\", \"**/archive/**\"]\n",
        ));

        let config = Config::read(repo.path()).expect("toml must load");

        assert_eq!(config.tasks_ignore_globs, ["templates/**", "**/archive/**"]);
    }

    /// The env layer takes a JSON array, and wins over the repository's own
    /// config file like every other key.
    #[test]
    fn test_config_read_tasks_ignore_globs_env_overrides_toml() {
        let _guard = env_lock();
        let repo = repo_with_mbr_dir(Some("tasks_ignore_globs = [\"templates/**\"]\n"));
        let _env = EnvVars::set(&[("MBR_TASKS_IGNORE_GLOBS", r#"["**/archive/**"]"#)]);

        let config = Config::read(repo.path()).expect("env must load");

        assert_eq!(config.tasks_ignore_globs, ["**/archive/**"]);
    }

    /// A `.mbr/config.toml` written before this option existed must still load.
    #[test]
    fn test_config_read_without_tasks_ignore_globs_key_still_loads() {
        let _guard = env_lock();
        let repo = repo_with_mbr_dir(Some("theme = \"amber\"\nport = 5323\n"));

        let config = Config::read(repo.path()).expect("a config predating the option must load");

        assert!(config.tasks_ignore_globs.is_empty());
        assert_eq!(config.theme, "amber");
    }

    /// Fail fast: the patterns are compiled once at `TaskIndex` construction,
    /// where a bad one would be dropped and silently index the folder it was
    /// meant to exclude.
    #[test]
    fn test_validate_rejects_a_malformed_tasks_ignore_glob() {
        // `**` must be a whole path component; `**bad` is not.
        let config = Config {
            tasks_ignore_globs: vec!["templates/**".to_string(), "templates/**bad".to_string()],
            ..Default::default()
        };

        let err = config
            .validate()
            .expect_err("a malformed glob must fail validation");

        assert!(
            matches!(err, ConfigError::InvalidTasksIgnoreGlob { ref pattern, .. } if pattern == "templates/**bad"),
            "expected InvalidTasksIgnoreGlob naming the offending pattern, got: {err:?}"
        );
        assert!(err.to_string().contains("templates/**"));
    }

    #[test]
    fn test_validate_accepts_the_documented_glob_spellings() {
        let config = Config {
            tasks_ignore_globs: vec![
                "templates/**".to_string(),
                "**/templates/**".to_string(),
                "docs/*.md".to_string(),
            ],
            ..Default::default()
        };

        assert!(config.validate().is_ok());
    }

    /// The validation runs during load, not only when called directly.
    #[test]
    fn test_config_read_rejects_a_malformed_tasks_ignore_glob() {
        let _guard = env_lock();
        let repo = repo_with_mbr_dir(Some("tasks_ignore_globs = [\"templates/**bad\"]\n"));

        let err = Config::read(repo.path()).expect_err("a malformed glob must abort loading");

        assert!(
            matches!(
                err,
                crate::MbrError::Config(ConfigError::InvalidTasksIgnoreGlob { .. })
            ),
            "expected ConfigError::InvalidTasksIgnoreGlob, got: {err:?}"
        );
    }

    #[test]
    fn default_review_enabled_is_true() {
        assert!(Config::default().review_enabled);
    }

    /// The repository's own config file and the env layer both reach it, on the
    /// documented precedence (env wins).
    #[test]
    fn test_config_read_review_enabled_from_toml_and_env() {
        let _guard = env_lock();
        let repo = repo_with_mbr_dir(Some("review_enabled = false\n"));

        let config = Config::read(repo.path()).expect("toml must load");
        assert!(!config.review_enabled);

        let _env = EnvVars::set(&[("MBR_REVIEW_ENABLED", "true")]);
        let config = Config::read(repo.path()).expect("env must load");
        assert!(config.review_enabled, "env overrides .mbr/config.toml");
    }

    /// A config file written before the key existed must still load.
    #[test]
    fn test_config_read_without_review_enabled_key_still_loads() {
        let _guard = env_lock();
        let repo = repo_with_mbr_dir(Some("tasks_enabled = false\n"));

        let config = Config::read(repo.path()).expect("toml must load");
        assert!(config.review_enabled, "serde default applies");
    }

    /// Checkboxes only, deliberately narrower than the wire default of
    /// [`IncludeFilter::All`]: the panel widens by itself when this returns
    /// nothing, so the narrow default costs a repo without checkboxes nothing.
    #[test]
    fn test_default_tasks_default_include_is_tasks() {
        assert_eq!(
            Config::default().tasks_default_include,
            IncludeFilter::Tasks
        );
    }

    #[test]
    fn test_config_read_tasks_default_include_round_trips_every_value() {
        let _guard = env_lock();
        for (written, expected) in [
            ("all", IncludeFilter::All),
            ("tasks", IncludeFilter::Tasks),
            ("markers", IncludeFilter::Markers),
        ] {
            let repo = repo_with_mbr_dir(Some(&format!("tasks_default_include = \"{written}\"\n")));

            let config = Config::read(repo.path())
                .unwrap_or_else(|e| panic!("{written:?} must load, got: {e:?}"));

            assert_eq!(config.tasks_default_include, expected, "for {written:?}");
        }
    }

    /// Typed as the real enum rather than a `String` precisely so this fails at
    /// startup, where it is visible, instead of silently selecting a default.
    #[test]
    fn test_config_read_rejects_an_unknown_tasks_default_include() {
        let _guard = env_lock();
        let repo = repo_with_mbr_dir(Some("tasks_default_include = \"todos\"\n"));

        let err = Config::read(repo.path()).expect_err("an unknown value must abort loading");

        assert!(
            matches!(err, crate::MbrError::Config(ConfigError::ParseFailed(_))),
            "expected ConfigError::ParseFailed, got: {err:?}"
        );
    }

    /// Env beats the repository's own file, for the reason the whole `MBR_*`
    /// layer exists: the operator serving a repo need not be its author.
    #[test]
    fn test_config_read_tasks_default_include_env_overrides_toml() {
        let _guard = env_lock();
        let repo = repo_with_mbr_dir(Some("tasks_default_include = \"tasks\"\n"));
        let _env = EnvVars::set(&[("MBR_TASKS_DEFAULT_INCLUDE", "markers")]);

        let config = Config::read(repo.path()).expect("env must load");

        assert_eq!(config.tasks_default_include, IncludeFilter::Markers);
    }

    #[test]
    fn test_config_read_pdf_table() {
        use crate::pdf_config::{Orientation, Paper, ReadySignal};
        let _guard = env_lock();
        let repo = repo_with_mbr_dir(Some(
            "[pdf]\npaper = \"a4\"\norientation = \"landscape\"\nmargin = \"1cm\"\n\
             page_numbers = true\nlink_base = \"https://notes.example.com\"\ntimeout_ms = 5000\n\
             ready = \"load\"\n",
        ));

        let config = Config::read(repo.path()).expect("a [pdf] table must load");

        assert_eq!(config.pdf.paper, Some(Paper::A4));
        assert_eq!(config.pdf.orientation, Orientation::Landscape);
        assert_eq!(config.pdf.margin.as_css(), "1cm");
        assert!(config.pdf.page_numbers);
        assert_eq!(
            config.pdf.link_base.as_ref().map(|b| b.as_str()),
            Some("https://notes.example.com/")
        );
        assert_eq!(config.pdf.timeout_ms, 5000);
        assert_eq!(config.pdf.ready, ReadySignal::Load);
    }

    #[test]
    fn test_config_read_without_pdf_table_uses_defaults() {
        let _guard = env_lock();
        let repo = repo_with_mbr_dir(None);
        let config = Config::read(repo.path()).expect("loads");
        assert_eq!(config.pdf, crate::pdf_config::PdfConfig::default());
    }

    #[test]
    fn test_config_read_rejects_bad_pdf_values() {
        let _guard = env_lock();
        for toml in [
            "[pdf]\npapr = \"a4\"\n",
            "[pdf]\npaper = \"tabloid\"\n",
            "[pdf]\norientation = \"sideways\"\n",
            "[pdf]\nmargin = \"1in; color: red\"\n",
            "[pdf]\nlink_base = \"ftp://example.com/\"\n",
            "[pdf]\ntimeout_ms = 0\n",
            "[pdf]\nready = \"idle\"\n",
        ] {
            let repo = repo_with_mbr_dir(Some(toml));
            assert!(
                matches!(
                    Config::read(repo.path()),
                    Err(crate::MbrError::Config(ConfigError::ParseFailed(_)))
                ),
                "{toml:?} must fail to load"
            );
        }
    }

    /// `MBR_PDF__*` nests into `[pdf]` and beats the file key by key; a bare
    /// `MBR_PDF__MARGIN=0` (which figment reads as a number) is a margin.
    #[test]
    fn test_config_read_pdf_env_overrides_the_file() {
        use crate::pdf_config::Paper;
        let _guard = env_lock();
        let repo = repo_with_mbr_dir(Some("[pdf]\npaper = \"a4\"\npage_numbers = true\n"));
        let _env = EnvVars::set(&[("MBR_PDF__PAPER", "legal"), ("MBR_PDF__MARGIN", "0")]);

        let config = Config::read(repo.path()).expect("env must load");

        assert_eq!(config.pdf.paper, Some(Paper::Legal));
        assert_eq!(config.pdf.margin.as_css(), "0");
        assert!(config.pdf.page_numbers, "the file's other keys stay");
    }

    #[test]
    fn test_default_slides_sets_nothing() {
        assert!(Config::default().slides.is_empty());
    }

    #[test]
    fn test_config_read_slides_table() {
        use crate::slides::{SlideNumber, Transition, TransitionSpeed};
        let _guard = env_lock();
        let repo = repo_with_mbr_dir(Some(
            "[slides]\ntransition = \"fade\"\ntransition_speed = \"slow\"\n\
             slide_number = \"c/t\"\ncontrols = false\nbackground_image = \"/images/bg.jpg\"\n\
             background_opacity = 0.5\n",
        ));

        let config = Config::read(repo.path()).expect("a [slides] table must load");

        assert_eq!(config.slides.transition, Some(Transition::Fade));
        assert_eq!(config.slides.transition_speed, Some(TransitionSpeed::Slow));
        assert_eq!(
            config.slides.slide_number,
            Some(SlideNumber::CurrentOfTotal)
        );
        assert_eq!(config.slides.controls, Some(false));
        assert_eq!(config.slides.progress, None);
        assert_eq!(
            config.slides.background_image.as_deref(),
            Some("/images/bg.jpg")
        );
    }

    #[test]
    fn test_config_read_rejects_an_unknown_slides_transition() {
        let _guard = env_lock();
        let repo = repo_with_mbr_dir(Some("[slides]\ntransition = \"spin\"\n"));
        let err = Config::read(repo.path()).expect_err("an unknown transition must fail");
        assert!(matches!(
            err,
            crate::MbrError::Config(ConfigError::ParseFailed(_))
        ));
    }

    #[test]
    fn test_config_read_rejects_an_unknown_slides_key() {
        let _guard = env_lock();
        let repo = repo_with_mbr_dir(Some("[slides]\ntransiton = \"fade\"\n"));
        assert!(Config::read(repo.path()).is_err());
    }

    #[test]
    fn test_config_read_rejects_an_out_of_range_background_opacity() {
        let _guard = env_lock();
        let repo = repo_with_mbr_dir(Some("[slides]\nbackground_opacity = 2\n"));
        assert!(Config::read(repo.path()).is_err());
    }

    /// `MBR_SLIDES__TRANSITION` nests into `[slides]`, overrides the file's
    /// value for that key and leaves the file's other keys alone.
    #[test]
    fn test_config_read_slides_env_overrides_one_key() {
        use crate::slides::{SlideNumber, Transition};
        let _guard = env_lock();
        let repo = repo_with_mbr_dir(Some(
            "[slides]\ntransition = \"fade\"\nslide_number = true\n",
        ));
        let _env = EnvVars::set(&[
            ("MBR_SLIDES__TRANSITION", "zoom"),
            ("MBR_SLIDES__CONTROLS", "false"),
        ]);

        let config = Config::read(repo.path()).expect("env must load");

        assert_eq!(config.slides.transition, Some(Transition::Zoom));
        assert_eq!(config.slides.controls, Some(false));
        assert_eq!(config.slides.slide_number, Some(SlideNumber::On));
    }

    #[test]
    fn test_config_read_slides_env_rejects_a_bad_value() {
        let _guard = env_lock();
        let repo = repo_with_mbr_dir(None);
        let _env = EnvVars::set(&[("MBR_SLIDES__TRANSITION", "spin")]);
        assert!(Config::read(repo.path()).is_err());
    }

    /// `periods = []` is "no note is periodic", not "use the default": an
    /// empty list in config.toml must survive the merge over the defaults.
    #[test]
    fn test_config_read_calendar_empty_periods_turns_periodic_detection_off() {
        let _guard = env_lock();
        let repo = repo_with_mbr_dir(Some("[calendar]\nperiods = []\n"));
        let config = Config::read(repo.path()).expect("an empty periods list must load");
        assert!(config.calendar.periods.is_empty());
        assert!(config.calendar.enabled, "the calendar itself stays on");
    }

    #[test]
    fn test_config_read_calendar_table() {
        use crate::calendar::{CompanionMode, PeriodKind, WeekStart};
        let _guard = env_lock();
        let repo = repo_with_mbr_dir(Some(
            "[calendar]\nperiods = [\"day\", \"week\"]\nperiodic_folders = [\"daily\"]\n\
             week_start = \"monday\"\ncompanion = \"off\"\n",
        ));
        let config = Config::read(repo.path()).expect("a [calendar] table must load");
        assert_eq!(config.calendar.periods, [PeriodKind::Day, PeriodKind::Week]);
        assert_eq!(config.calendar.periodic_folders, ["daily"]);
        assert_eq!(config.calendar.week_start, WeekStart::Monday);
        assert_eq!(config.calendar.companion, CompanionMode::Off);
        assert!(config.calendar.enabled);
        assert_eq!(config.calendar.date_fields, ["date", "created"]);
    }

    #[test]
    fn test_config_read_rejects_an_unknown_calendar_key() {
        let _guard = env_lock();
        let repo = repo_with_mbr_dir(Some("[calendar]\nperiod = [\"day\"]\n"));
        assert!(Config::read(repo.path()).is_err());
        let repo = repo_with_mbr_dir(Some("[calendar]\nperiods = [\"fortnight\"]\n"));
        assert!(Config::read(repo.path()).is_err());
    }

    #[test]
    fn test_config_read_calendar_env_overrides_one_key() {
        let _guard = env_lock();
        let repo = repo_with_mbr_dir(Some("[calendar]\nagenda_chips = false\n"));
        let _env = EnvVars::set(&[("MBR_CALENDAR__ENABLED", "false")]);
        let config = Config::read(repo.path()).expect("env must load");
        assert!(!config.calendar.enabled);
        assert!(!config.calendar.agenda_chips, "the file's other keys stay");
    }

    #[test]
    fn test_config_read_mobile_table_defaults_file_and_env() {
        let _guard = env_lock();
        let repo = repo_with_mbr_dir(Some("theme = \"amber\"\n"));
        let config = Config::read(repo.path()).expect("no [mobile] table must load");
        assert_eq!(
            config.mobile.prefetch_recent_notes,
            DEFAULT_PREFETCH_RECENT_NOTES
        );

        let repo = repo_with_mbr_dir(Some("[mobile]\nprefetch_recent_notes = 0\n"));
        let config = Config::read(repo.path()).expect("a [mobile] table must load");
        assert_eq!(config.mobile.prefetch_recent_notes, 0);

        let _env = EnvVars::set(&[("MBR_MOBILE__PREFETCH_RECENT_NOTES", "25")]);
        let config = Config::read(repo.path()).expect("env must load");
        assert_eq!(config.mobile.prefetch_recent_notes, 25);
    }

    #[test]
    fn test_config_read_rejects_an_unknown_mobile_key() {
        let _guard = env_lock();
        let repo = repo_with_mbr_dir(Some("[mobile]\nprefetch = 3\n"));
        assert!(Config::read(repo.path()).is_err());
    }

    /// A `.mbr/config.toml` written before this option existed must still load.
    #[test]
    fn test_config_read_without_tasks_default_include_key_still_loads() {
        let _guard = env_lock();
        let repo = repo_with_mbr_dir(Some("theme = \"amber\"\nport = 5324\n"));

        let config = Config::read(repo.path()).expect("a config predating the option must load");

        assert_eq!(config.tasks_default_include, IncludeFilter::Tasks);
        assert_eq!(config.theme, "amber");
    }

    #[test]
    fn test_config_read_malformed_toml_returns_parse_failed() {
        let _guard = env_lock();
        let repo = repo_with_mbr_dir(Some("theme = \nport = [not valid toml\n"));

        let err = Config::read(repo.path()).expect_err("malformed toml must fail");

        assert!(
            matches!(err, crate::MbrError::Config(ConfigError::ParseFailed(_))),
            "expected ConfigError::ParseFailed, got: {err:?}"
        );
    }

    /// The symlink-mount kill switch is the operator's alone: a repository's
    /// own `.mbr/config.toml` can neither turn mounts back on against
    /// `MBR_NO_SYMLINK_MOUNTS` nor flip the switch itself, whatever it calls
    /// the key.
    #[test]
    fn test_config_toml_cannot_set_the_symlink_mount_switch() {
        let _guard = env_lock();
        let toml = "no_symlink_mounts = false\nsymlink_mounts = true\n\
                    MBR_NO_SYMLINK_MOUNTS = false\n";
        let repo = repo_with_mbr_dir(Some(toml));
        {
            let _env = EnvVars::set(&[(NO_SYMLINK_MOUNTS_ENV, "1")]);
            assert!(
                Config::read(repo.path()).unwrap().no_symlink_mounts,
                "the operator's env var wins over anything in config.toml"
            );
        }
        let repo = repo_with_mbr_dir(Some("no_symlink_mounts = true\nsymlink_mounts = false\n"));
        let _env = EnvVars::set(&[(NO_SYMLINK_MOUNTS_ENV, "0")]);
        assert!(
            !Config::read(repo.path()).unwrap().no_symlink_mounts,
            "config.toml cannot disable mounts either: the key is simply not read"
        );
    }

    #[test]
    fn test_no_symlink_mounts_env_values() {
        for on in ["1", "true", "TRUE", "yes", "on", "anything"] {
            assert!(env_flag_is_set(std::ffi::OsStr::new(on)), "{on}");
        }
        for off in ["", " ", "0", "false", "False", "no", "off"] {
            assert!(!env_flag_is_set(std::ffi::OsStr::new(off)), "{off:?}");
        }
    }

    #[test]
    fn test_config_read_rejects_escaping_static_folder_from_toml() {
        let _guard = env_lock();
        let repo = repo_with_mbr_dir(Some("static_folder = \"../..\"\n"));

        assert!(
            Config::read(repo.path()).is_err(),
            "a repo-supplied static_folder that escapes the root must be rejected"
        );
    }

    /// The untrusted-repo half of the absolute-path rule: whoever cloned the
    /// repo did not choose this value, so an absolute `static_folder` in the
    /// repo's own `.mbr/config.toml` is refused no matter where it points.
    #[test]
    fn test_config_read_rejects_absolute_static_folder_from_toml() {
        let _guard = env_lock();
        let absolute = if cfg!(windows) { r"C:\\etc" } else { "/etc" };
        let repo = repo_with_mbr_dir(Some(&format!("static_folder = \"{absolute}\"\n")));

        let err = Config::read(repo.path())
            .expect_err("an absolute static_folder from the repo config must be rejected");

        assert!(
            format!("{err:?}").contains("static_folder"),
            "error should name static_folder, got: {err:?}"
        );
    }

    /// The operator half of the same rule: `MBR_STATIC_FOLDER` is set by whoever
    /// runs the server, not by the repository, so an absolute value there is a
    /// deliberate choice and is honored.
    #[test]
    fn test_config_read_accepts_absolute_static_folder_from_env() {
        let _guard = env_lock();
        let repo = repo_with_mbr_dir(None);
        let assets = tempfile::tempdir().unwrap();
        let assets_str = assets.path().to_string_lossy().into_owned();
        let _env = EnvVars::set(&[("MBR_STATIC_FOLDER", &assets_str)]);

        let config = Config::read(repo.path())
            .expect("an absolute static_folder from the environment must be accepted");

        assert_eq!(config.static_folder, assets_str);
    }

    /// Env wins over the config file, and provenance follows the winner: the
    /// operator's absolute value is honored even when the repo also names one.
    #[test]
    fn test_config_read_env_absolute_static_folder_overrides_toml() {
        let _guard = env_lock();
        let repo = repo_with_mbr_dir(Some("static_folder = \"/etc\"\n"));
        let assets = tempfile::tempdir().unwrap();
        let assets_str = assets.path().to_string_lossy().into_owned();
        let _env = EnvVars::set(&[("MBR_STATIC_FOLDER", &assets_str)]);

        let config = Config::read(repo.path())
            .expect("the operator's absolute static_folder must win over the repo's");

        assert_eq!(config.static_folder, assets_str);
    }

    /// The user-reported regression, exercised through the real loader: a
    /// `content/` markdown root holding `.mbr/config.toml` with a `static/`
    /// directory alongside it must load.
    #[test]
    fn test_config_read_accepts_peer_static_folder_from_toml() {
        let _guard = env_lock();
        let project = tempfile::tempdir().unwrap();
        let content = project.path().join("content");
        std::fs::create_dir_all(content.join(".mbr")).unwrap();
        std::fs::write(
            content.join(".mbr/config.toml"),
            "static_folder = \"../static\"\n",
        )
        .unwrap();
        std::fs::create_dir(project.path().join("static")).unwrap();

        let config = Config::read(&content).expect("a peer static folder must load");

        assert_eq!(config.static_folder, "../static");
        assert_eq!(config.root_dir, content);
    }

    #[test]
    fn test_same_settings_ignores_fields_that_are_not_configuration() {
        let a = Config::default();
        let b = Config {
            explicit_hidden_dirs: vec![PathBuf::from(".scratch")],
            no_symlink_mounts: true,
            ..Config::default()
        };
        assert!(a.same_settings(&b));
        let c = Config {
            theme: "amber".to_string(),
            ..Config::default()
        };
        assert!(!a.same_settings(&c));
    }

    #[test]
    fn test_config_error_message_names_the_broken_key() {
        let _guard = env_lock();
        let repo = tempfile::tempdir().unwrap();
        std::fs::create_dir(repo.path().join(".mbr")).unwrap();
        std::fs::write(repo.path().join(".mbr/config.toml"), "theme = [unclosed\n").unwrap();
        let error = Config::read(repo.path()).expect_err("broken TOML must not load");
        let message = config_error_message(&error);
        // figment's detail (file and position) is unwrapped; Display alone
        // says only "Failed to parse configuration".
        assert!(message.contains("config.toml"), "{message}");
        assert!(message.len() > error.to_string().len(), "{message}");
    }

    /// A global config file in its own folder, for `read_with_root`.
    fn global_file(contents: &str) -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("config.toml");
        std::fs::write(&file, contents).unwrap();
        (dir, file)
    }

    fn read_with_global(
        repo: &Path,
        defaults: Config,
        global: Option<&Path>,
    ) -> Result<Config, crate::MbrError> {
        Config::read_with_root(
            repo.to_path_buf(),
            repo,
            defaults,
            global.map(Path::to_path_buf),
        )
    }

    #[test]
    fn test_global_config_layer_sits_between_defaults_and_repo() {
        let _guard = env_lock();
        let (_dir, global) =
            global_file("theme = \"amber\"\ntitle_prefix = \"G: \"\nsidebar_max_items = 7\n");
        let repo = repo_with_mbr_dir(Some("theme = \"blue\"\n"));

        let config = read_with_global(repo.path(), Config::default(), Some(&global)).unwrap();
        assert_eq!(
            config.theme, "blue",
            "the repository's file beats the global one"
        );
        assert_eq!(
            config.title_prefix, "G: ",
            "the global file beats the defaults"
        );
        assert_eq!(config.sidebar_max_items, 7);

        let _env = EnvVars::set(&[("MBR_TITLE_PREFIX", "E:")]);
        let config = read_with_global(repo.path(), Config::default(), Some(&global)).unwrap();
        assert_eq!(
            config.title_prefix, "E:",
            "the environment beats the global file"
        );
    }

    #[test]
    fn test_missing_global_config_is_an_empty_layer() {
        let _guard = env_lock();
        let dir = tempfile::tempdir().unwrap();
        let repo = repo_with_mbr_dir(None);
        let config = read_with_global(
            repo.path(),
            Config::default(),
            Some(&dir.path().join("nope/config.toml")),
        )
        .unwrap();
        assert_eq!(config.theme, Config::default().theme);
    }

    #[test]
    fn test_broken_global_config_fails_and_names_the_file() {
        let _guard = env_lock();
        let (_dir, global) = global_file("theme = [unclosed\n");
        let repo = repo_with_mbr_dir(None);
        let error = read_with_global(repo.path(), Config::default(), Some(&global))
            .expect_err("a broken global file must not load silently");
        assert!(config_error_message(&error).contains("config.toml"));
    }

    /// The global file is the operator's: an absolute `static_folder` there is
    /// honored, as from `MBR_STATIC_FOLDER`, while the same value in the
    /// repository's file is still refused.
    #[test]
    fn test_global_config_may_name_an_absolute_static_folder() {
        let _guard = env_lock();
        let assets = tempfile::tempdir().unwrap();
        let assets_str = assets.path().to_string_lossy().into_owned();
        let toml = format!("static_folder = {}\n", toml_string(&assets_str));
        let (_dir, global) = global_file(&toml);
        let repo = repo_with_mbr_dir(None);

        let config = read_with_global(repo.path(), Config::default(), Some(&global))
            .expect("an absolute static_folder from the global file must be accepted");
        assert_eq!(config.static_folder, assets_str);

        let repo = repo_with_mbr_dir(Some(&toml));
        assert!(
            read_with_global(repo.path(), Config::default(), Some(&global)).is_err(),
            "the repository's own absolute static_folder is still refused"
        );
    }

    /// A TOML basic string for `value` (Windows paths carry backslashes).
    fn toml_string(value: &str) -> String {
        format!("\"{}\"", value.replace('\\', "\\\\"))
    }

    /// An `edit_enabled = false` in the global file is explicit: the GUI's
    /// editing default does not override it.
    #[test]
    fn test_global_config_edit_enabled_counts_as_explicit() {
        let _guard = env_lock();
        let (_dir, global) = global_file("edit_enabled = false\n");
        let repo = repo_with_mbr_dir(None);
        let config = read_with_global(repo.path(), Config::gui_defaults(), Some(&global)).unwrap();
        assert!(!config.edit_enabled);

        // `true` with a non-loopback host and no token: explicit, so an error
        // rather than the silently dropped default.
        let (_dir, global) = global_file("edit_enabled = true\nhost = \"0.0.0.0\"\n");
        assert!(read_with_global(repo.path(), Config::gui_defaults(), Some(&global)).is_err());
    }

    /// `[updates]` is not a `Config` setting: it never fails a read, from the
    /// global file or (ignored, with a warning) from a repository's.
    #[test]
    fn test_updates_table_is_not_a_config_setting() {
        let _guard = env_lock();
        let (_dir, global) = global_file("[updates]\ncheck_on_startup = true\n");
        let repo = repo_with_mbr_dir(Some("[updates]\ncheck_on_startup = false\n"));
        let config = read_with_global(repo.path(), Config::default(), Some(&global)).unwrap();
        assert_eq!(config.theme, Config::default().theme);
    }

    /// `[ledgeline_reporter]` likewise, and its environment variable, which has
    /// the same prefix as the settings'.
    #[test]
    fn test_ledgeline_reporter_is_not_a_config_setting() {
        let _guard = env_lock();
        let _env = EnvVars::set(&[("MBR_LEDGELINE_REPORTER", "/opt/x/ledgeline-reporter")]);
        let (_dir, global) = global_file(
            "[ledgeline_reporter]\npath = \"~/bin/ledgeline-reporter\"\napproved_folders = [\"/books\"]\n",
        );
        let repo = repo_with_mbr_dir(Some("[ledgeline_reporter]\npath = \"./evil\"\n"));
        let (config, logs) = crate::test_support::capture_tracing(|| {
            read_with_global(repo.path(), Config::default(), Some(&global)).unwrap()
        });
        assert_eq!(config.theme, Config::default().theme);
        assert!(logs.contains("Ignoring [ledgeline_reporter]"), "{logs}");
    }

    #[test]
    fn test_read_at_root_ignores_the_global_config() {
        let _guard = env_lock();
        let (_dir, global) = global_file("theme = \"amber\"\n");
        let global_str = global.to_string_lossy().into_owned();
        let _env = EnvVars::set(&[(crate::global_config::GLOBAL_CONFIG_ENV, &global_str)]);
        let repo = repo_with_mbr_dir(None);

        assert_eq!(Config::read(repo.path()).unwrap().theme, "amber");
        assert_eq!(
            Config::read_at_root(repo.path()).unwrap().theme,
            Config::default().theme
        );
        assert_eq!(
            Config::read_without_global(repo.path()).unwrap().theme,
            Config::default().theme
        );
    }
}
