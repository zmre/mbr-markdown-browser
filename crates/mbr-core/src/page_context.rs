//! Shared template-context assembly for server mode and static site builds.
//!
//! Both `server.rs` (live rendering) and `build.rs` (static site generation)
//! hand a `HashMap<String, serde_json::Value>` to the Tera templates. The two
//! modes insert nearly identical key sets and differ only in:
//!
//! - **Mode flags**: server pages get `server_mode=true` (plus `gui_mode`
//!   and, on some pages, `relative_base="/.mbr/"`); static pages get
//!   `server_mode=false` plus `relative_base`/`relative_root` computed from
//!   the page depth.
//! - **URL style**: server pages use absolute URLs; static pages rewrite
//!   URLs relative to the page depth via `make_relative_url`.
//!
//! The helpers here capture those deltas so each call site only supplies its
//! genuinely page-specific data. Rendered output must remain byte-identical
//! to the previous hand-rolled assembly, so helpers never insert keys a call
//! site did not previously emit.

use std::collections::HashMap;
use std::path::Path;

use serde_json::{Value, json};

use crate::calendar::{CalendarConfig, CalendarNav, CompanionMode, PeriodKind, WeekStart};
use crate::config::TagSource;
use crate::edit_auth::content_hash;
use crate::link_transform::make_relative_url;
use crate::markdown::HeadingInfo;
use crate::readability::ReadabilityScores;
use crate::repo::MarkdownInfo;
use crate::slides::SlideSettings;
use crate::tag_index::{TagInfo, TaggedPage};
use crate::task_query::IncludeFilter;
use crate::url_helpers::{
    Breadcrumb, generate_breadcrumbs, get_current_dir_name, relative_base, relative_root,
};

/// How URLs are emitted into a template context.
pub enum UrlMode {
    /// Server mode: absolute URLs, used as-is.
    Absolute,
    /// Static build: URLs rewritten relative to a page at the given depth.
    RelativeToDepth(usize),
}

impl UrlMode {
    /// Rewrites an absolute URL according to this mode.
    pub fn rewrite(&self, url: &str) -> String {
        match self {
            UrlMode::Absolute => url.to_string(),
            UrlMode::RelativeToDepth(depth) => make_relative_url(url, *depth),
        }
    }

    /// Extracts the `url_path` of a sibling-page JSON object for prev/next
    /// navigation, preserving each mode's historical behavior:
    /// server inserts the raw value (JSON `null` if missing), build falls
    /// back to `/` and relativizes.
    fn nav_url(&self, page: &Value) -> Value {
        match self {
            UrlMode::Absolute => json!(page.get("url_path")),
            UrlMode::RelativeToDepth(depth) => {
                let url = page.get("url_path").and_then(|v| v.as_str()).unwrap_or("/");
                json!(make_relative_url(url, *depth))
            }
        }
    }
}

/// The `server_mode`/`gui_mode`/`relative_base`/`relative_root` key set,
/// which varies per render mode (and per page type within server mode).
pub enum ModeFlags {
    Server {
        /// `Some(flag)` inserts `gui_mode`; `None` omits the key entirely
        /// (tag pages historically don't emit it).
        gui_mode: Option<bool>,
        /// When true, inserts `relative_base: "/.mbr/"` (tag pages and the
        /// media viewer emit it in server mode; other pages don't).
        mbr_base: bool,
    },
    Static {
        /// Page depth used to compute `relative_base`/`relative_root`.
        depth: usize,
    },
    /// A static page whose URL is not known when it is written: `404.html`,
    /// which a host serves at whatever path was missing. `relative_base` and
    /// `relative_root` are anchored at the deployment's root instead
    /// (`{base_url}.mbr/`, `{base_url}`), so they resolve at any depth.
    StaticRooted {
        /// [`crate::config::Config::base_url`], normalized (`/`, `/my-repo/`).
        base_url: String,
    },
}

/// Common page "chrome": mode flags, sidebar configuration, and title
/// prefix/suffix. Every non-markdown assembly site inserts this set.
pub struct PageChrome<'a> {
    pub mode: ModeFlags,
    pub sidebar_style: &'a str,
    pub sidebar_max_items: usize,
    pub graph_depth: usize,
    /// Whether the task browser is available on this page. Always `false` in
    /// static builds: the task index is built from live files.
    pub tasks_enabled: bool,
    /// Whether this page carries `data-mbr-line` source-line attributes.
    /// Always `false` in static builds: an anchor is only meaningful against a
    /// live file, so `mbr -b` never emits one.
    pub review_enabled: bool,
    /// Where the task panel's Show filter starts. Emitted even when
    /// `tasks_enabled` is false (as `graph_depth` is when link tracking is off):
    /// the key is inert without a panel to read it.
    pub tasks_default_include: IncludeFilter,
    /// `Some((prefix, suffix))` for content pages; `None` for error pages,
    /// which historically omit `title_prefix`/`title_suffix`.
    pub title_affixes: Option<(&'a str, &'a str)>,
    /// Repository root directory, used to derive `repo_id` (a stable per-repo
    /// id the frontend uses to scope browser storage — currently just review
    /// notes — to the served repository, not just the origin). `None` means
    /// there is no live repository to scope against: a static build (the
    /// review feature is unconditionally off there) or an error page (no
    /// markdown body, nothing to review).
    pub root_dir: Option<&'a Path>,
    /// The repository's `[calendar]` table, published as
    /// `__MBR_CONFIG__.calendar` (the `d` key works on every page).
    pub calendar: &'a CalendarChrome,
}

/// Inserts the shared chrome key set into a template context.
pub fn insert_page_chrome(ctx: &mut HashMap<String, Value>, chrome: &PageChrome<'_>) {
    match &chrome.mode {
        ModeFlags::Server { gui_mode, mbr_base } => {
            ctx.insert("server_mode".to_string(), json!(true));
            if let Some(gui) = gui_mode {
                ctx.insert("gui_mode".to_string(), json!(gui));
            }
            if *mbr_base {
                ctx.insert("relative_base".to_string(), json!("/.mbr/"));
            }
        }
        ModeFlags::Static { depth } => {
            ctx.insert("server_mode".to_string(), json!(false));
            ctx.insert("relative_base".to_string(), json!(relative_base(*depth)));
            ctx.insert("relative_root".to_string(), json!(relative_root(*depth)));
        }
        ModeFlags::StaticRooted { base_url } => {
            ctx.insert("server_mode".to_string(), json!(false));
            ctx.insert(
                "relative_base".to_string(),
                json!(format!("{base_url}.mbr/")),
            );
            ctx.insert("relative_root".to_string(), json!(base_url));
        }
    }
    ctx.insert("sidebar_style".to_string(), json!(chrome.sidebar_style));
    ctx.insert(
        "sidebar_max_items".to_string(),
        json!(chrome.sidebar_max_items),
    );
    ctx.insert("graph_depth".to_string(), json!(chrome.graph_depth));
    ctx.insert("tasks_enabled".to_string(), json!(chrome.tasks_enabled));
    ctx.insert("review_enabled".to_string(), json!(chrome.review_enabled));
    ctx.insert(
        "tasks_default_include".to_string(),
        json!(chrome.tasks_default_include),
    );
    if let Some((prefix, suffix)) = chrome.title_affixes {
        ctx.insert("title_prefix".to_string(), json!(prefix));
        ctx.insert("title_suffix".to_string(), json!(suffix));
    }
    insert_repo_id(ctx, chrome.root_dir);
    insert_calendar_config(ctx, chrome.calendar);
}

/// The `[calendar]` table as every page publishes it, prepared **once** per
/// server or build rather than serialized on every render.
///
/// Carries `__MBR_CONFIG__.calendar` already serialized and escaped for an
/// inline `<script>`, plus the two settings page assembly itself reads.
/// The published object is the browser's half of the table only: `periods`
/// and `periodic_folders` are applied at scan time ([`CalendarRules`]) and
/// nothing in the browser reads them, so they are left out here — not with
/// a `skip_serializing` on [`CalendarConfig`], whose serialized form is also
/// figment's defaults layer and the mobile core's config comparison.
///
/// [`CalendarRules`]: crate::calendar::CalendarRules
#[derive(Debug, Clone)]
pub struct CalendarChrome {
    enabled: bool,
    companion: CompanionMode,
    script_json: String,
}

impl CalendarChrome {
    pub fn new(config: &CalendarConfig) -> Self {
        /// The browser's half of [`CalendarConfig`], in its wire spelling.
        #[derive(serde::Serialize)]
        struct Published<'a> {
            enabled: bool,
            date_fields: &'a [String],
            week_start: WeekStart,
            #[serde(skip_serializing_if = "Option::is_none")]
            week_numbers: Option<bool>,
            companion: CompanionMode,
            agenda_chips: bool,
        }
        let published = Published {
            enabled: config.enabled,
            date_fields: &config.date_fields,
            week_start: config.week_start,
            week_numbers: config.week_numbers,
            companion: config.companion,
            agenda_chips: config.agenda_chips,
        };
        let json = serde_json::to_string(&published).unwrap_or_else(|_| "{}".to_string());
        Self {
            enabled: config.enabled,
            companion: config.companion,
            script_json: crate::templates::escape_json_for_script(&json),
        }
    }

    /// `[calendar] enabled`.
    pub fn enabled(&self) -> bool {
        self.enabled
    }
}

impl Default for CalendarChrome {
    fn default() -> Self {
        Self::new(&CalendarConfig::default())
    }
}

/// Inserts `calendar_config`, the browser's half of the `[calendar]` table as
/// script-safe JSON for `_head.html`'s `__MBR_CONFIG__.calendar`, and
/// `calendar_enabled`, which gates `_footer.html`'s `<mbr-calendar>` and
/// `_head.html`'s pre-paint companion preference.
fn insert_calendar_config(ctx: &mut HashMap<String, Value>, calendar: &CalendarChrome) {
    ctx.insert("calendar_config".to_string(), json!(calendar.script_json));
    ctx.insert("calendar_enabled".to_string(), json!(calendar.enabled));
}

/// Whether the daily-note companion docks on this page (§4.1 of
/// `design/calendar.md`): a **day** note under `companion = "auto"`. The
/// window width is the stylesheet's business; this only decides whether the
/// page asks for the column, so the space is reserved before any script runs.
///
/// No `enabled` check: a page has a [`CalendarNav`] only when it is a
/// periodic note, and with the calendar off no note is
/// ([`crate::calendar::CalendarRules`]).
fn companion_docks(nav: Option<&CalendarNav>, companion: CompanionMode) -> bool {
    companion == CompanionMode::Auto && nav.is_some_and(|nav| nav.kind == PeriodKind::Day)
}

/// Inserts `calendar_companion: true` when [`companion_docks`]; the template
/// renderer folds it into the `<body>` class list as `mbr-has-companion`
/// (`templates::COMPANION_BODY_CLASS`), so a custom `.mbr/index.html` that
/// renders `{{ style }}` gets the column without a change.
fn insert_calendar_companion(
    ctx: &mut HashMap<String, Value>,
    nav: Option<&CalendarNav>,
    calendar: &CalendarChrome,
) {
    if companion_docks(nav, calendar.companion) {
        ctx.insert("calendar_companion".to_string(), json!(true));
    }
}

/// Inserts `calendar_nav` (drawn by `_calendar_nav.html`) for a periodic
/// note, with its URLs in `url_mode`'s form. Nothing for any other page.
fn insert_calendar_nav(
    ctx: &mut HashMap<String, Value>,
    nav: Option<&CalendarNav>,
    url_mode: &UrlMode,
) {
    if let Some(nav) = nav {
        let nav = nav.clone().map_urls(|url| url_mode.rewrite(url));
        ctx.insert("calendar_nav".to_string(), json!(nav));
    }
}

/// Inserts `repo_id`, a stable per-repository id derived from the server's
/// root directory, used by the frontend to scope browser storage (currently
/// just review notes) to the served repository as well as the browser
/// origin — several repos served from the same host:port (GUI mode's fixed
/// default port, or a reused dev port) must not share state. The path itself
/// is hashed rather than passed through, so a repo's local filesystem path is
/// never embedded in page HTML. Omits the key entirely (not just empty) when
/// `root_dir` is `None`.
fn insert_repo_id(ctx: &mut HashMap<String, Value>, root_dir: Option<&Path>) {
    if let Some(root_dir) = root_dir {
        ctx.insert(
            "repo_id".to_string(),
            json!(content_hash(root_dir.to_string_lossy().as_bytes())),
        );
    }
}

/// Serializes tag-source configuration as a JSON string for safe template
/// rendering in a JavaScript context (used by frontend tag linking).
///
/// `_head.html` emits this inside an inline `<script>` with `| safe`, and the
/// labels come from `.mbr/config.toml`, so the payload is escaped for script
/// context (see [`crate::templates::escape_json_for_script`]) — otherwise a
/// label containing `</script>` would terminate the block.
pub fn tag_sources_json(tag_sources: &[TagSource]) -> String {
    let json = serde_json::to_string(
        &tag_sources
            .iter()
            .map(|ts| {
                json!({
                    "field": ts.field,
                    "urlSource": ts.url_source(),
                    "label": ts.singular_label(),
                    "labelPlural": ts.plural_label()
                })
            })
            .collect::<Vec<_>>(),
    )
    .unwrap_or_else(|_| "[]".to_string());
    crate::templates::escape_json_for_script(&json)
}

/// Converts breadcrumbs to their JSON template representation, rewriting
/// URLs per the given mode.
pub fn breadcrumbs_to_json(breadcrumbs: &[Breadcrumb], url_mode: &UrlMode) -> Vec<Value> {
    breadcrumbs
        .iter()
        .map(|b| json!({"name": b.name, "url": url_mode.rewrite(&b.url)}))
        .collect()
}

/// Resolves singular/plural labels for a tag source. Falls back to
/// `fallback_base` / `{fallback_base}s` when the source is not configured
/// (server capitalizes the fallback, build uses it verbatim).
pub fn tag_labels(
    tag_sources: &[TagSource],
    source: &str,
    fallback_base: &str,
) -> (String, String) {
    tag_sources
        .iter()
        .find(|ts| ts.url_source() == source)
        .map(|ts| (ts.singular_label(), ts.plural_label()))
        .unwrap_or_else(|| (fallback_base.to_string(), format!("{}s", fallback_base)))
}

/// Inserts the shared key set for a tag page (`tag.html`).
pub fn insert_tag_page_keys(
    ctx: &mut HashMap<String, Value>,
    source: &str,
    display_value: &str,
    label: &str,
    label_plural: &str,
    pages: &[TaggedPage],
    url_mode: &UrlMode,
) {
    ctx.insert("tag_source".to_string(), json!(source));
    ctx.insert("tag_display_value".to_string(), json!(display_value));
    ctx.insert("tag_label".to_string(), json!(label));
    ctx.insert("tag_label_plural".to_string(), json!(label_plural));
    let pages_json: Vec<Value> = pages
        .iter()
        .map(|p| {
            json!({
                "url_path": url_mode.rewrite(&p.url_path),
                "title": p.title,
                "description": p.description,
            })
        })
        .collect();
    ctx.insert("pages".to_string(), json!(pages_json));
    ctx.insert("page_count".to_string(), json!(pages.len()));
}

/// Inserts the shared key set for a tag source index page (`tag_index.html`).
pub fn insert_tag_index_keys(
    ctx: &mut HashMap<String, Value>,
    source: &str,
    label: &str,
    label_plural: &str,
    tags: &[TagInfo],
) {
    ctx.insert("tag_source".to_string(), json!(source));
    ctx.insert("tag_label".to_string(), json!(label));
    ctx.insert("tag_label_plural".to_string(), json!(label_plural));
    let tags_json: Vec<Value> = tags
        .iter()
        .map(|t| {
            json!({
                "url_value": t.normalized,
                "display_value": t.display,
                "page_count": t.count,
            })
        })
        .collect();
    ctx.insert("tags".to_string(), json!(tags_json));
    ctx.insert("tag_count".to_string(), json!(tags.len()));
}

/// Inserts the shared key set for an error page (`error.html`).
/// `error_message` is omitted when `None` (matches historical behavior).
pub fn insert_error_keys(
    ctx: &mut HashMap<String, Value>,
    error_code: u16,
    error_title: &str,
    error_message: Option<&str>,
) {
    ctx.insert("error_code".to_string(), json!(error_code));
    ctx.insert("error_title".to_string(), json!(error_title));
    if let Some(msg) = error_message {
        ctx.insert("error_message".to_string(), json!(msg));
    }
}

/// Adds the contact card's context for a `type: person` / `type: organization`
/// page: `contact` (the [`crate::contact::Contact`] model) and, when the
/// backlink count is known without any extra work, `contact_backlinks`.
///
/// Inserts nothing for other notes, so every other page renders byte-for-byte
/// as before. `relationships` are the page's own resolved relationships (one
/// index lookup at the call site; empty with relationship tracking off): they
/// fill the card's Relationships section
/// ([`crate::contact::Contact::set_relationships`], labelled from `registry`)
/// and link a wikilinked `company` (see
/// [`crate::contact::Contact::resolve_company`]). Every note URL among them is
/// made relative in static builds like every other link on the page.
///
/// `backlinks` is `None` whenever counting would cost anything — before the
/// server's inbound index is ready, in static builds — and the card then emits
/// a placeholder that the browser fills from `links.json` on idle. `Some(0)`
/// emits nothing, which is also how a viewer with no server (QuickLook) keeps
/// the interactive chip out.
pub fn insert_contact(
    ctx: &mut HashMap<String, Value>,
    contact: Option<crate::contact::Contact>,
    relationships: &[crate::relationships::ResolvedRelationship],
    registry: &crate::relationships::RelationTypeRegistry,
    backlinks: Option<usize>,
    url_mode: &UrlMode,
) {
    let Some(mut contact) = contact else {
        return;
    };
    contact.resolve_company(relationships);
    contact.set_relationships(relationships, registry);
    if let UrlMode::RelativeToDepth(depth) = url_mode {
        let relativize = |url: &mut Option<String>| {
            *url = url.take().map(|url| make_relative_url(&url, *depth));
        };
        if let Some(company) = contact.company.as_mut() {
            relativize(&mut company.url);
        }
        contact
            .relationships
            .iter_mut()
            .flat_map(|group| group.items.iter_mut())
            .for_each(|item| relativize(&mut item.url));
    }
    ctx.insert("contact".to_string(), json!(contact));
    if let Some(count) = backlinks {
        ctx.insert("contact_backlinks".to_string(), json!(count));
    }
}

/// Page-specific inputs for the shared markdown-page context builder.
///
/// Sibling computation stays with the caller (server memoizes via a cache,
/// build uses a pre-built index); this struct only carries the results.
pub struct MarkdownPageParams<'a> {
    /// URL-shaped path used for breadcrumbs and `current_dir_name`.
    pub breadcrumb_path: &'a Path,
    pub headings: &'a [HeadingInfo],
    pub has_h1: bool,
    pub word_count: usize,
    pub readability: &'a ReadabilityScores,
    /// File path relative to the repository root.
    pub file_path: &'a str,
    /// File mtime as seconds since the Unix epoch, if available.
    pub modified_secs: Option<u64>,
    /// Absolute URL of this page, used to locate it among its siblings.
    pub current_url: &'a str,
    /// Sorted sibling pages (JSON objects with `url_path`/`title`).
    pub siblings: &'a [Value],
    /// The note's own `slides:` frontmatter settings (already validated, its
    /// `background_image` already resolved against the note), if any.
    pub slides: Option<&'a SlideSettings>,
    /// The prev / next / up bar of a periodic note
    /// ([`crate::calendar::PeriodicIndex::nav`]), site-absolute; `None` for
    /// every other page and whenever `[calendar] enabled = false`.
    pub calendar_nav: Option<&'a CalendarNav>,
    /// The note's lossless frontmatter
    /// ([`crate::markdown::MarkdownRenderResult::frontmatter_value`]),
    /// published to templates as `frontmatter`. `None` leaves the template's
    /// `frontmatter` to the simplified map.
    pub frontmatter: Option<&'a Value>,
    /// The note's frontmatter links
    /// ([`crate::markdown::MarkdownRenderResult::frontmatter_links`], checked
    /// against the repository when there is one), published to templates as
    /// `frontmatter_links.<key>` = `{url, title, text, raw, resolved}` (a
    /// list for a list value). URLs follow `url_mode`. `None` or empty leaves
    /// `frontmatter_links` an empty map, so `{% if frontmatter_links.x %}`
    /// works on every page.
    pub frontmatter_links: Option<&'a [crate::frontmatter_links::FrontmatterLink]>,
}

/// Repository-level configuration for the markdown-page context builder.
pub struct MarkdownContextOptions<'a> {
    pub tag_sources: &'a [TagSource],
    pub sidebar_style: &'a str,
    pub sidebar_max_items: usize,
    pub graph_depth: usize,
    /// Concentric-mode growth threshold, read by the flashcard deck as
    /// `__MBR_CONFIG__.flashcardsConcentricThreshold`. Markdown pages only:
    /// the deck exists only on a `type: flashcard` note, so the chrome-only
    /// pages omit the key (`_head.html` emits it only when set) and the
    /// client's fallback applies.
    pub flashcards_concentric_threshold: f64,
    /// Whether the reading view draws flashcard progress indicators
    /// (`__MBR_CONFIG__.flashcardsProgressIndicators`). Markdown pages only.
    pub flashcards_progress_indicators: bool,
    /// Whether the task browser is available on this page. Markdown pages do
    /// not go through [`insert_page_chrome`], so this is the sibling of
    /// [`PageChrome::tasks_enabled`] for them. Always `false` in static builds.
    pub tasks_enabled: bool,
    /// Sibling of [`PageChrome::review_enabled`] for markdown pages.
    pub review_enabled: bool,
    /// Sibling of [`PageChrome::tasks_default_include`] for markdown pages.
    pub tasks_default_include: IncludeFilter,
    pub title_prefix: &'a str,
    pub title_suffix: &'a str,
    /// Sibling of [`PageChrome::root_dir`] for markdown pages.
    pub root_dir: Option<&'a Path>,
    /// The repository's `[slides]` defaults (`config.slides`).
    pub slides: &'a SlideSettings,
    /// The repository's `[calendar]` table (`config.calendar`), prepared once.
    pub calendar: &'a CalendarChrome,
}

/// Builds the `extra_context` map shared by server-mode and static-build
/// markdown rendering.
///
/// Mode flags (`server_mode`/`gui_mode`) are *not* inserted here: markdown
/// pages carry them in frontmatter (so they appear in `frontmatter_json`),
/// which remains the caller's responsibility. In static mode
/// (`UrlMode::RelativeToDepth`) this also inserts `relative_base` and
/// `relative_root`.
pub fn markdown_extra_context(
    params: &MarkdownPageParams<'_>,
    opts: &MarkdownContextOptions<'_>,
    url_mode: &UrlMode,
) -> HashMap<String, Value> {
    let mut ctx = HashMap::new();

    // Navigation: breadcrumbs and current directory name
    let breadcrumbs = generate_breadcrumbs(params.breadcrumb_path);
    ctx.insert(
        "breadcrumbs".to_string(),
        json!(breadcrumbs_to_json(&breadcrumbs, url_mode)),
    );
    ctx.insert(
        "current_dir_name".to_string(),
        json!(get_current_dir_name(params.breadcrumb_path)),
    );

    // Heading TOC
    ctx.insert("headings".to_string(), json!(params.headings));
    ctx.insert("has_h1".to_string(), json!(params.has_h1));

    // Tag sources configuration for frontend tag linking (pre-serialized as
    // a JSON string for safe template rendering in a JavaScript context)
    ctx.insert(
        "tag_sources".to_string(),
        json!(tag_sources_json(opts.tag_sources)),
    );

    // Word count and reading time (200 words per minute)
    let reading_time_minutes = params
        .word_count
        .div_ceil(crate::constants::WORDS_PER_MINUTE);
    ctx.insert("word_count".to_string(), json!(params.word_count));
    ctx.insert(
        "reading_time_minutes".to_string(),
        json!(reading_time_minutes),
    );

    // Readability scores (Flesch Reading Ease + Flesch-Kincaid Grade Level).
    // `None` values serialize as JSON `null`, which the template outputs
    // literally so the frontend can guard on `!= null`.
    ctx.insert(
        "flesch_reading_ease".to_string(),
        json!(params.readability.flesch_reading_ease),
    );
    ctx.insert(
        "flesch_kincaid_grade".to_string(),
        json!(params.readability.flesch_kincaid_grade),
    );

    // File path (relative to root) for reference
    ctx.insert("file_path".to_string(), json!(params.file_path));

    // Sidebar navigation configuration and title affixes
    ctx.insert("sidebar_style".to_string(), json!(opts.sidebar_style));
    ctx.insert(
        "sidebar_max_items".to_string(),
        json!(opts.sidebar_max_items),
    );
    ctx.insert("graph_depth".to_string(), json!(opts.graph_depth));
    ctx.insert(
        "flashcards_concentric_threshold".to_string(),
        json!(opts.flashcards_concentric_threshold),
    );
    ctx.insert(
        "flashcards_progress_indicators".to_string(),
        json!(opts.flashcards_progress_indicators),
    );
    ctx.insert("tasks_enabled".to_string(), json!(opts.tasks_enabled));
    ctx.insert("review_enabled".to_string(), json!(opts.review_enabled));
    ctx.insert(
        "tasks_default_include".to_string(),
        json!(opts.tasks_default_include),
    );
    ctx.insert("title_prefix".to_string(), json!(opts.title_prefix));
    ctx.insert("title_suffix".to_string(), json!(opts.title_suffix));
    insert_repo_id(&mut ctx, opts.root_dir);
    insert_slide_settings(&mut ctx, opts.slides, params.slides, url_mode);
    insert_calendar_config(&mut ctx, opts.calendar);
    insert_calendar_nav(&mut ctx, params.calendar_nav, url_mode);
    insert_calendar_companion(&mut ctx, params.calendar_nav, opts.calendar);

    // Modified date from file metadata
    if let Some(secs) = params.modified_secs {
        ctx.insert("modified_timestamp".to_string(), json!(secs));
    }

    // Prev/next sibling pages for navigation
    if let Some(current_idx) = params.siblings.iter().position(|f| {
        f.get("url_path")
            .and_then(|v| v.as_str())
            .is_some_and(|p| p == params.current_url)
    }) {
        if current_idx > 0
            && let Some(prev) = params.siblings.get(current_idx - 1)
        {
            ctx.insert(
                "prev_page".to_string(),
                json!({
                    "url": url_mode.nav_url(prev),
                    "title": prev.get("title").and_then(|v| v.as_str()).unwrap_or("Previous")
                }),
            );
        }
        if let Some(next) = params.siblings.get(current_idx + 1) {
            ctx.insert(
                "next_page".to_string(),
                json!({
                    "url": url_mode.nav_url(next),
                    "title": next.get("title").and_then(|v| v.as_str()).unwrap_or("Next")
                }),
            );
        }
    }

    // Relative path variables for static builds
    if let UrlMode::RelativeToDepth(depth) = url_mode {
        ctx.insert("relative_base".to_string(), json!(relative_base(*depth)));
        ctx.insert("relative_root".to_string(), json!(relative_root(*depth)));
    }

    // The note's whole frontmatter, lossless; `Templates` inserts it after
    // every flat frontmatter key, so a key named `frontmatter` cannot hide it.
    if let Some(frontmatter) = params.frontmatter {
        ctx.insert(
            crate::templates::FRONTMATTER_VARIABLE.to_string(),
            frontmatter.clone(),
        );
    }

    let link_style = match url_mode {
        UrlMode::Absolute => crate::frontmatter_links::LinkUrlStyle::Absolute,
        UrlMode::RelativeToDepth(depth) => {
            crate::frontmatter_links::LinkUrlStyle::RelativeToDepth(*depth)
        }
    };
    ctx.insert(
        FRONTMATTER_LINKS_VARIABLE.to_string(),
        Value::Object(crate::frontmatter_links::links_by_key(
            params.frontmatter_links.unwrap_or_default(),
            link_style,
        )),
    );

    ctx
}

/// The template variable holding a note's frontmatter links
/// ([`MarkdownPageParams::frontmatter_links`]).
pub const FRONTMATTER_LINKS_VARIABLE: &str = "frontmatter_links";

/// Inserts the deck settings as script-safe JSON for `_head.html`:
/// `slides_config` (the repository's `[slides]` table, page-independent) and
/// `slides_page` (the note's `slides:` frontmatter). `mbr-slides.ts` merges
/// them, frontmatter over config, key by key.
///
/// A config `background_image` is a site URL — relative to the repository
/// root, `images/bg.jpg` and `/images/bg.jpg` alike — so it is made
/// root-absolute here and, in a static build, relative to the page's depth,
/// which keeps a published site working under any path prefix. External
/// (`https:`, `data:`, `//host`) values are left alone. The note's own value
/// was already resolved against the note by the render.
pub fn insert_slide_settings(
    ctx: &mut HashMap<String, Value>,
    config: &SlideSettings,
    page: Option<&SlideSettings>,
    url_mode: &UrlMode,
) {
    let config = SlideSettings {
        background_image: config
            .background_image
            .as_deref()
            .map(|url| site_url_for_page(url, url_mode)),
        ..config.clone()
    };
    let script_json = |settings: &SlideSettings| {
        crate::templates::escape_json_for_script(
            &serde_json::to_string(settings).unwrap_or_else(|_| "{}".to_string()),
        )
    };
    ctx.insert("slides_config".to_string(), json!(script_json(&config)));
    ctx.insert(
        "slides_page".to_string(),
        json!(script_json(page.unwrap_or(&SlideSettings::UNSET))),
    );
}

/// A URL relative to the site root, as `url_mode` emits site URLs; anything
/// with a scheme or a host, and the empty string, unchanged.
fn site_url_for_page(url: &str, url_mode: &UrlMode) -> String {
    if url.is_empty() || crate::url_path::is_external_url(url) {
        return url.to_string();
    }
    url_mode.rewrite(&format!("/{}", url.trim_start_matches('/')))
}

/// Transforms markdown file info into a JSON value for template rendering.
///
/// The one shape a page listing (`files` in section/home pages, sibling
/// navigation) hands to Tera, shared by the server and the static build.
pub fn markdown_file_to_json(file_info: &MarkdownInfo) -> Value {
    let title = file_info
        .frontmatter
        .as_ref()
        .and_then(|fm| fm.get("title"))
        .cloned()
        .unwrap_or_else(|| {
            Value::String(
                file_info
                    .raw_path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or("Untitled")
                    .to_string(),
            )
        });

    let description = file_info
        .frontmatter
        .as_ref()
        .and_then(|fm| fm.get("description"))
        .cloned();

    let tags = file_info
        .frontmatter
        .as_ref()
        .and_then(|fm| fm.get("tags"))
        .cloned();

    let note_type = file_info
        .frontmatter
        .as_ref()
        .and_then(|fm| fm.get("type"))
        .cloned();

    let modified_date = jiff::Timestamp::from_second(file_info.modified as i64)
        .ok()
        .map(|t| t.strftime("%Y-%m-%d %H:%M").to_string())
        .unwrap_or_else(|| "Unknown".to_string());

    json!({
        "title": title,
        "url_path": file_info.url_path,
        "description": description,
        "tags": tags,
        "type": note_type,
        "modified_date": modified_date,
        "modified": file_info.modified,
        "name": file_info.raw_path.file_name().and_then(|s| s.to_str()).unwrap_or(""),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn test_markdown_file_to_json_with_frontmatter() {
        let mut frontmatter = crate::markdown::SimpleMetadata::new();
        frontmatter.insert("title".to_string(), Value::String("My Title".to_string()));
        frontmatter.insert(
            "description".to_string(),
            Value::String("My description".to_string()),
        );
        frontmatter.insert("tags".to_string(), json!(["rust", "testing"]));

        let file_info = MarkdownInfo {
            raw_path: PathBuf::from("test.md"),
            url_path: "/test/".to_string(),
            frontmatter: Some(frontmatter),
            created: 1699000000,
            modified: 1700000000,
            calendar: None,
            relationships: Vec::new(),
            frontmatter_links: Vec::new(),
        };

        let json = markdown_file_to_json(&file_info);

        assert_eq!(json["title"], "My Title");
        assert_eq!(json["url_path"], "/test/");
        assert_eq!(json["description"], "My description");
        assert_eq!(json["tags"], json!(["rust", "testing"]));
        assert_eq!(json["modified"], 1700000000);
        assert_eq!(json["name"], "test.md");
    }

    #[test]
    fn test_markdown_file_to_json_without_frontmatter() {
        let file_info = MarkdownInfo {
            raw_path: PathBuf::from("my-document.md"),
            url_path: "/my-document/".to_string(),
            frontmatter: None,
            created: 1699000000,
            modified: 1700000000,
            calendar: None,
            relationships: Vec::new(),
            frontmatter_links: Vec::new(),
        };

        let json = markdown_file_to_json(&file_info);

        // Should use file stem as title when no frontmatter
        assert_eq!(json["title"], "my-document");
        assert_eq!(json["url_path"], "/my-document/");
        assert!(json["description"].is_null());
        assert!(json["tags"].is_null());
    }

    #[test]
    fn test_markdown_file_to_json_partial_frontmatter() {
        let mut frontmatter = crate::markdown::SimpleMetadata::new();
        frontmatter.insert("title".to_string(), Value::String("Only Title".to_string()));
        // No description or tags

        let file_info = MarkdownInfo {
            raw_path: PathBuf::from("partial.md"),
            url_path: "/partial/".to_string(),
            frontmatter: Some(frontmatter),
            created: 1699000000,
            modified: 1700000000,
            calendar: None,
            relationships: Vec::new(),
            frontmatter_links: Vec::new(),
        };

        let json = markdown_file_to_json(&file_info);

        assert_eq!(json["title"], "Only Title");
        assert!(json["description"].is_null());
        assert!(json["tags"].is_null());
    }

    fn tag_source(field: &str) -> TagSource {
        TagSource {
            field: field.to_string(),
            label: None,
            label_plural: None,
        }
    }

    #[test]
    fn test_url_mode_rewrite_absolute_is_identity() {
        assert_eq!(UrlMode::Absolute.rewrite("/docs/guide/"), "/docs/guide/");
    }

    #[test]
    fn test_url_mode_rewrite_relative_matches_make_relative_url() {
        assert_eq!(
            UrlMode::RelativeToDepth(2).rewrite("/docs/guide/"),
            make_relative_url("/docs/guide/", 2)
        );
    }

    #[test]
    fn test_insert_page_chrome_server_full() {
        let mut ctx = HashMap::new();
        insert_page_chrome(
            &mut ctx,
            &PageChrome {
                mode: ModeFlags::Server {
                    gui_mode: Some(true),
                    mbr_base: true,
                },
                sidebar_style: "auto",
                sidebar_max_items: 10,
                graph_depth: 3,
                tasks_enabled: true,
                review_enabled: false,
                tasks_default_include: IncludeFilter::Tasks,
                title_affixes: Some(("pre ", " suf")),
                root_dir: Some(Path::new("/repo/root")),
                calendar: &CalendarChrome::default(),
            },
        );
        assert_eq!(ctx.get("server_mode"), Some(&json!(true)));
        assert_eq!(ctx.get("gui_mode"), Some(&json!(true)));
        assert_eq!(ctx.get("relative_base"), Some(&json!("/.mbr/")));
        assert_eq!(ctx.get("sidebar_style"), Some(&json!("auto")));
        assert_eq!(ctx.get("sidebar_max_items"), Some(&json!(10)));
        assert_eq!(ctx.get("graph_depth"), Some(&json!(3)));
        assert_eq!(ctx.get("tasks_enabled"), Some(&json!(true)));
        assert_eq!(ctx.get("title_prefix"), Some(&json!("pre ")));
        assert_eq!(ctx.get("title_suffix"), Some(&json!(" suf")));
        assert!(!ctx.contains_key("relative_root"));
        assert_eq!(
            ctx.get("repo_id"),
            Some(&json!(content_hash(b"/repo/root")))
        );
    }

    #[test]
    fn test_insert_page_chrome_server_omits_optional_keys() {
        let mut ctx = HashMap::new();
        insert_page_chrome(
            &mut ctx,
            &PageChrome {
                mode: ModeFlags::Server {
                    gui_mode: None,
                    mbr_base: false,
                },
                sidebar_style: "auto",
                sidebar_max_items: 10,
                graph_depth: 2,
                tasks_enabled: false,
                review_enabled: false,
                tasks_default_include: IncludeFilter::Tasks,
                title_affixes: None,
                root_dir: None,
                calendar: &CalendarChrome::default(),
            },
        );
        assert_eq!(ctx.get("server_mode"), Some(&json!(true)));
        assert!(!ctx.contains_key("gui_mode"));
        assert!(!ctx.contains_key("relative_base"));
        assert!(!ctx.contains_key("title_prefix"));
        assert!(!ctx.contains_key("title_suffix"));
        assert!(!ctx.contains_key("repo_id"));
    }

    #[test]
    fn test_insert_page_chrome_static() {
        let mut ctx = HashMap::new();
        insert_page_chrome(
            &mut ctx,
            &PageChrome {
                mode: ModeFlags::Static { depth: 2 },
                sidebar_style: "auto",
                sidebar_max_items: 5,
                graph_depth: 2,
                tasks_enabled: false,
                review_enabled: false,
                tasks_default_include: IncludeFilter::Tasks,
                title_affixes: Some(("", "")),
                // Static builds never have a live repo to scope storage
                // against.
                root_dir: None,
                calendar: &CalendarChrome::default(),
            },
        );
        assert_eq!(ctx.get("server_mode"), Some(&json!(false)));
        assert_eq!(ctx.get("relative_base"), Some(&json!("../../.mbr/")));
        assert_eq!(ctx.get("relative_root"), Some(&json!("../../")));
        assert!(!ctx.contains_key("gui_mode"));
        // Static builds never carry the task browser: its index reads live files.
        assert_eq!(ctx.get("tasks_enabled"), Some(&json!(false)));
        assert!(!ctx.contains_key("repo_id"));
    }

    #[test]
    fn test_insert_page_chrome_static_rooted() {
        let mut ctx = HashMap::new();
        insert_page_chrome(
            &mut ctx,
            &PageChrome {
                mode: ModeFlags::StaticRooted {
                    base_url: "/my-repo/".to_string(),
                },
                sidebar_style: "auto",
                sidebar_max_items: 5,
                graph_depth: 2,
                tasks_enabled: false,
                review_enabled: false,
                tasks_default_include: IncludeFilter::Tasks,
                title_affixes: None,
                root_dir: None,
                calendar: &CalendarChrome::default(),
            },
        );
        assert_eq!(ctx.get("server_mode"), Some(&json!(false)));
        assert_eq!(ctx.get("relative_base"), Some(&json!("/my-repo/.mbr/")));
        assert_eq!(ctx.get("relative_root"), Some(&json!("/my-repo/")));
    }

    #[test]
    fn test_tag_sources_json_format() {
        let sources = vec![tag_source("tags")];
        let json_str = tag_sources_json(&sources);
        let parsed: Vec<Value> = serde_json::from_str(&json_str).unwrap();
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0]["field"], "tags");
        assert_eq!(parsed[0]["urlSource"], "tags");
        assert!(parsed[0]["label"].is_string());
        assert!(parsed[0]["labelPlural"].is_string());
    }

    #[test]
    fn test_tag_sources_json_empty() {
        assert_eq!(tag_sources_json(&[]), "[]");
    }

    /// `_head.html` emits this payload inside an inline `<script>` with
    /// `| safe`, so a configured label containing `</script>` would otherwise
    /// terminate the block and wipe out `window.__MBR_CONFIG__`.
    #[test]
    fn test_tag_sources_json_is_escaped_for_script_context() {
        let sources = vec![TagSource {
            field: "tags".to_string(),
            label: Some("</script><img src=x>".to_string()),
            label_plural: None,
        }];
        let json_str = tag_sources_json(&sources);

        assert!(
            !json_str.contains("</script>"),
            "script terminator must not survive: {json_str}"
        );
        assert!(
            json_str.contains("\\u003c/script\\u003e"),
            "expected the escaped terminator in: {json_str}"
        );
        // Escaping is markup-only: the payload still decodes to the original.
        let parsed: Vec<Value> = serde_json::from_str(&json_str).unwrap();
        assert_eq!(parsed[0]["label"], "</script><img src=x>");
    }

    #[test]
    fn test_breadcrumbs_to_json_absolute() {
        let crumbs = generate_breadcrumbs(Path::new("docs/guide"));
        let json_crumbs = breadcrumbs_to_json(&crumbs, &UrlMode::Absolute);
        assert_eq!(json_crumbs.len(), crumbs.len());
        for (jc, c) in json_crumbs.iter().zip(crumbs.iter()) {
            assert_eq!(jc["name"], json!(c.name));
            assert_eq!(jc["url"], json!(c.url));
        }
    }

    #[test]
    fn test_breadcrumbs_to_json_relative() {
        let crumbs = generate_breadcrumbs(Path::new("docs/guide"));
        let json_crumbs = breadcrumbs_to_json(&crumbs, &UrlMode::RelativeToDepth(2));
        for (jc, c) in json_crumbs.iter().zip(crumbs.iter()) {
            assert_eq!(jc["url"], json!(make_relative_url(&c.url, 2)));
        }
    }

    #[test]
    fn test_tag_labels_configured_source() {
        let sources = vec![tag_source("tags")];
        let (label, plural) = tag_labels(&sources, "tags", "fallback");
        assert_eq!(label, sources[0].singular_label());
        assert_eq!(plural, sources[0].plural_label());
    }

    #[test]
    fn test_tag_labels_fallback() {
        let (label, plural) = tag_labels(&[], "performers", "Performers");
        assert_eq!(label, "Performers");
        assert_eq!(plural, "Performerss");

        let (label, plural) = tag_labels(&[], "performers", "performers");
        assert_eq!(label, "performers");
        assert_eq!(plural, "performerss");
    }

    #[test]
    fn test_insert_tag_page_keys() {
        let mut ctx = HashMap::new();
        let pages = vec![TaggedPage::with_description(
            "/docs/rust/",
            "Rust Guide",
            "A guide",
            "Rust",
        )];
        insert_tag_page_keys(
            &mut ctx,
            "tags",
            "Rust",
            "Tag",
            "Tags",
            &pages,
            &UrlMode::Absolute,
        );
        assert_eq!(ctx.get("tag_source"), Some(&json!("tags")));
        assert_eq!(ctx.get("tag_display_value"), Some(&json!("Rust")));
        assert_eq!(ctx.get("tag_label"), Some(&json!("Tag")));
        assert_eq!(ctx.get("tag_label_plural"), Some(&json!("Tags")));
        assert_eq!(ctx.get("page_count"), Some(&json!(1)));
        let pages_val = ctx.get("pages").unwrap();
        assert_eq!(pages_val[0]["url_path"], "/docs/rust/");
        assert_eq!(pages_val[0]["title"], "Rust Guide");
        assert_eq!(pages_val[0]["description"], "A guide");
    }

    #[test]
    fn test_insert_tag_page_keys_null_description_and_relative_url() {
        let mut ctx = HashMap::new();
        let pages = vec![TaggedPage::new("/docs/rust/", "Rust Guide", "Rust")];
        insert_tag_page_keys(
            &mut ctx,
            "tags",
            "Rust",
            "Tag",
            "Tags",
            &pages,
            &UrlMode::RelativeToDepth(2),
        );
        let pages_val = ctx.get("pages").unwrap();
        // Missing description serializes as JSON null (historical behavior)
        assert!(pages_val[0]["description"].is_null());
        assert_eq!(
            pages_val[0]["url_path"],
            json!(make_relative_url("/docs/rust/", 2))
        );
    }

    #[test]
    fn test_insert_tag_index_keys() {
        let mut ctx = HashMap::new();
        let tags = vec![TagInfo {
            normalized: "rust".to_string(),
            display: "Rust".to_string(),
            count: 3,
        }];
        insert_tag_index_keys(&mut ctx, "tags", "Tag", "Tags", &tags);
        assert_eq!(ctx.get("tag_source"), Some(&json!("tags")));
        assert_eq!(ctx.get("tag_count"), Some(&json!(1)));
        let tags_val = ctx.get("tags").unwrap();
        assert_eq!(tags_val[0]["url_value"], "rust");
        assert_eq!(tags_val[0]["display_value"], "Rust");
        assert_eq!(tags_val[0]["page_count"], 3);
    }

    #[test]
    fn test_insert_error_keys_with_and_without_message() {
        let mut ctx = HashMap::new();
        insert_error_keys(&mut ctx, 404, "Not Found", Some("gone"));
        assert_eq!(ctx.get("error_code"), Some(&json!(404)));
        assert_eq!(ctx.get("error_title"), Some(&json!("Not Found")));
        assert_eq!(ctx.get("error_message"), Some(&json!("gone")));

        let mut ctx = HashMap::new();
        insert_error_keys(&mut ctx, 500, "Internal Server Error", None);
        assert!(!ctx.contains_key("error_message"));
    }

    static DEFAULT_CALENDAR: std::sync::LazyLock<CalendarChrome> =
        std::sync::LazyLock::new(CalendarChrome::default);

    fn markdown_opts<'a>(
        sources: &'a [TagSource],
        root_dir: Option<&'a Path>,
    ) -> MarkdownContextOptions<'a> {
        MarkdownContextOptions {
            tag_sources: sources,
            sidebar_style: "auto",
            sidebar_max_items: 10,
            graph_depth: 2,
            flashcards_concentric_threshold: 0.7,
            flashcards_progress_indicators: true,
            tasks_enabled: true,
            review_enabled: false,
            tasks_default_include: IncludeFilter::Tasks,
            title_prefix: "",
            title_suffix: "",
            root_dir,
            slides: &SlideSettings::UNSET,
            calendar: &DEFAULT_CALENDAR,
        }
    }

    #[test]
    fn test_markdown_extra_context_server_mode() {
        let scores = crate::readability::ReadabilityScores {
            flesch_reading_ease: Some(65.0),
            flesch_kincaid_grade: Some(8.0),
        };
        let siblings = vec![
            json!({"url_path": "/docs/a/", "title": "A"}),
            json!({"url_path": "/docs/b/", "title": "B"}),
            json!({"url_path": "/docs/c/", "title": "C"}),
        ];
        let headings = vec![HeadingInfo {
            level: 2,
            text: "Intro".to_string(),
            id: "intro".to_string(),
        }];
        let params = MarkdownPageParams {
            breadcrumb_path: Path::new("docs/b"),
            headings: &headings,
            has_h1: true,
            word_count: 401,
            readability: &scores,
            file_path: "docs/b.md",
            modified_secs: Some(1700000000),
            current_url: "/docs/b/",
            siblings: &siblings,
            slides: None,
            calendar_nav: None,
            frontmatter: None,
            frontmatter_links: None,
        };
        let root_dir = Path::new("/repo/root");
        let ctx = markdown_extra_context(
            &params,
            &markdown_opts(&[], Some(root_dir)),
            &UrlMode::Absolute,
        );

        assert_eq!(ctx.get("has_h1"), Some(&json!(true)));
        assert_eq!(ctx.get("tasks_enabled"), Some(&json!(true)));
        assert_eq!(
            ctx.get("flashcards_concentric_threshold"),
            Some(&json!(0.7))
        );
        assert_eq!(
            ctx.get("flashcards_progress_indicators"),
            Some(&json!(true))
        );
        assert_eq!(ctx.get("word_count"), Some(&json!(401)));
        // 401 words at 200 wpm rounds up to 3 minutes
        assert_eq!(ctx.get("reading_time_minutes"), Some(&json!(3)));
        assert_eq!(ctx.get("flesch_reading_ease"), Some(&json!(65.0)));
        assert_eq!(ctx.get("file_path"), Some(&json!("docs/b.md")));
        assert_eq!(ctx.get("modified_timestamp"), Some(&json!(1700000000u64)));
        assert_eq!(ctx.get("prev_page").unwrap()["url"], "/docs/a/");
        assert_eq!(ctx.get("prev_page").unwrap()["title"], "A");
        assert_eq!(ctx.get("next_page").unwrap()["url"], "/docs/c/");
        // Server mode: no relative path variables
        assert!(!ctx.contains_key("relative_base"));
        assert!(!ctx.contains_key("relative_root"));
        // Mode flags are the caller's responsibility (frontmatter)
        assert!(!ctx.contains_key("server_mode"));
        assert!(!ctx.contains_key("gui_mode"));
        assert_eq!(
            ctx.get("repo_id"),
            Some(&json!(content_hash(root_dir.to_string_lossy().as_bytes())))
        );
    }

    #[test]
    fn test_markdown_extra_context_static_mode() {
        let scores = crate::readability::ReadabilityScores {
            flesch_reading_ease: None,
            flesch_kincaid_grade: None,
        };
        let siblings = vec![
            json!({"url_path": "/docs/a/", "title": "A"}),
            json!({"url_path": "/docs/b/", "title": "B"}),
        ];
        let params = MarkdownPageParams {
            breadcrumb_path: Path::new("/docs/b/"),
            headings: &[],
            has_h1: false,
            word_count: 0,
            readability: &scores,
            file_path: "docs/b.md",
            modified_secs: None,
            current_url: "/docs/b/",
            siblings: &siblings,
            slides: None,
            calendar_nav: None,
            frontmatter: None,
            frontmatter_links: None,
        };
        // Static builds never have a live repo to scope storage against.
        let ctx = markdown_extra_context(
            &params,
            &markdown_opts(&[], None),
            &UrlMode::RelativeToDepth(2),
        );

        // None scores serialize as JSON null
        assert_eq!(ctx.get("flesch_reading_ease"), Some(&json!(null)));
        assert!(!ctx.contains_key("modified_timestamp"));
        assert!(!ctx.contains_key("repo_id"));
        // Static mode: relative path variables present
        assert_eq!(ctx.get("relative_base"), Some(&json!("../../.mbr/")));
        assert_eq!(ctx.get("relative_root"), Some(&json!("../../")));
        // Prev URL is relativized; no next page (current is last)
        assert_eq!(
            ctx.get("prev_page").unwrap()["url"],
            json!(make_relative_url("/docs/a/", 2))
        );
        assert!(!ctx.contains_key("next_page"));
    }

    fn sample_nav() -> CalendarNav {
        use crate::calendar::{Period, PeriodicEntry, PeriodicIndex};
        let entry = |key: &str, url: &str| PeriodicEntry {
            period: Period::parse_key(key).unwrap(),
            url_path: url.to_string(),
            raw_path: format!("{}.md", url.trim_matches('/')),
            title: key.to_string(),
        };
        PeriodicIndex::build([
            entry("2026-10-30", "/daily/2026-10-30/"),
            entry("2026-10-31", "/daily/2026-10-31/"),
            entry("2026-10", "/monthly/2026-10/"),
        ])
        .nav(&Period::parse_key("2026-10-31").unwrap())
    }

    #[test]
    fn test_calendar_nav_is_relativized_in_static_mode() {
        let nav = sample_nav();
        let mut server = HashMap::new();
        insert_calendar_nav(&mut server, Some(&nav), &UrlMode::Absolute);
        assert_eq!(
            server["calendar_nav"]["prev"]["url"],
            json!("/daily/2026-10-30/")
        );
        assert_eq!(server["calendar_nav"]["kind"], json!("day"));
        assert_eq!(server["calendar_nav"]["next"], json!(null));

        let mut static_ctx = HashMap::new();
        insert_calendar_nav(&mut static_ctx, Some(&nav), &UrlMode::RelativeToDepth(2));
        assert_eq!(
            static_ctx["calendar_nav"]["prev"]["url"],
            json!(make_relative_url("/daily/2026-10-30/", 2))
        );
        assert_eq!(
            static_ctx["calendar_nav"]["up"][0]["url"],
            json!(make_relative_url("/monthly/2026-10/", 2))
        );

        let mut none = HashMap::new();
        insert_calendar_nav(&mut none, None, &UrlMode::Absolute);
        assert!(!none.contains_key("calendar_nav"));
    }

    #[test]
    fn test_companion_docks_only_on_day_notes_under_auto() {
        use crate::calendar::{Period, PeriodicEntry, PeriodicIndex};
        let day = sample_nav();
        let month = PeriodicIndex::build([PeriodicEntry {
            period: Period::parse_key("2026-10").unwrap(),
            url_path: "/monthly/2026-10/".to_string(),
            raw_path: "monthly/2026-10.md".to_string(),
            title: "2026-10".to_string(),
        }])
        .nav(&Period::parse_key("2026-10").unwrap());
        let with = |companion| {
            CalendarChrome::new(&CalendarConfig {
                companion,
                ..CalendarConfig::default()
            })
        };

        assert!(companion_docks(Some(&day), CompanionMode::Auto));
        assert!(!companion_docks(Some(&month), CompanionMode::Auto));
        assert!(!companion_docks(None, CompanionMode::Auto));
        assert!(!companion_docks(Some(&day), CompanionMode::OnDemand));
        assert!(!companion_docks(Some(&day), CompanionMode::Off));

        let mut ctx = HashMap::new();
        insert_calendar_companion(&mut ctx, Some(&day), &with(CompanionMode::Auto));
        assert_eq!(ctx.get("calendar_companion"), Some(&json!(true)));
        let mut ctx = HashMap::new();
        insert_calendar_companion(&mut ctx, Some(&month), &with(CompanionMode::Auto));
        assert!(!ctx.contains_key("calendar_companion"));
    }

    #[test]
    fn test_calendar_enabled_flag_follows_config() {
        let mut ctx = HashMap::new();
        insert_calendar_config(&mut ctx, &CalendarChrome::default());
        assert_eq!(ctx.get("calendar_enabled"), Some(&json!(true)));
        let mut ctx = HashMap::new();
        let off = CalendarConfig {
            enabled: false,
            ..CalendarConfig::default()
        };
        insert_calendar_config(&mut ctx, &CalendarChrome::new(&off));
        assert_eq!(ctx.get("calendar_enabled"), Some(&json!(false)));
    }

    #[test]
    fn test_calendar_config_is_script_safe_json() {
        let config = CalendarConfig {
            date_fields: vec!["</script><b>".into()],
            periodic_folders: vec!["journal".into()],
            ..CalendarConfig::default()
        };
        let mut ctx = HashMap::new();
        insert_calendar_config(&mut ctx, &CalendarChrome::new(&config));
        let raw = ctx["calendar_config"].as_str().unwrap();
        assert!(!raw.contains("</script>"), "{raw}");
        let parsed: Value = serde_json::from_str(raw).unwrap();
        assert_eq!(parsed["enabled"], json!(true));
        assert_eq!(parsed["date_fields"], json!(["</script><b>"]));
        assert_eq!(parsed["companion"], json!("auto"));
        assert_eq!(parsed["week_start"], json!("locale"));
        assert_eq!(parsed["agenda_chips"], json!(true));
        assert!(
            parsed.get("week_numbers").is_none(),
            "unset = decided by the browser"
        );
        // Applied at scan time; nothing in the browser reads them.
        assert!(parsed.get("periods").is_none(), "{raw}");
        assert!(parsed.get("periodic_folders").is_none(), "{raw}");
    }

    fn slides_ctx(
        config: &SlideSettings,
        page: Option<&SlideSettings>,
        url_mode: &UrlMode,
    ) -> (Value, Value) {
        let mut ctx = HashMap::new();
        insert_slide_settings(&mut ctx, config, page, url_mode);
        let parse = |key: &str| {
            serde_json::from_str(ctx[key].as_str().expect("a JSON string")).expect("valid JSON")
        };
        (parse("slides_config"), parse("slides_page"))
    }

    #[test]
    fn test_slide_settings_default_to_empty_objects() {
        let (config, page) = slides_ctx(&SlideSettings::UNSET, None, &UrlMode::Absolute);
        assert_eq!(config, json!({}));
        assert_eq!(page, json!({}));
    }

    #[test]
    fn test_slide_settings_carry_config_and_page_values() {
        use crate::slides::{SlideNumber, Transition};
        let config = SlideSettings {
            transition: Some(Transition::Fade),
            controls: Some(false),
            ..SlideSettings::default()
        };
        let page = SlideSettings {
            transition: Some(Transition::Zoom),
            slide_number: Some(SlideNumber::On),
            background_image: Some("../bg.png".to_string()),
            ..SlideSettings::default()
        };
        let (config, page) = slides_ctx(&config, Some(&page), &UrlMode::Absolute);
        assert_eq!(config, json!({"transition": "fade", "controls": false}));
        // The page's URL was resolved by the render; it is passed through.
        assert_eq!(
            page,
            json!({"transition": "zoom", "slide_number": true, "background_image": "../bg.png"})
        );
    }

    /// A config background is a site URL: root-absolute in server mode,
    /// relative to the page's depth in a static build, external untouched.
    #[test]
    fn test_slide_settings_config_background_is_a_site_url() {
        let with_bg = |url: &str| SlideSettings {
            background_image: Some(url.to_string()),
            ..SlideSettings::default()
        };
        let cases = [
            ("images/bg.jpg", UrlMode::Absolute, "/images/bg.jpg"),
            ("/images/bg.jpg", UrlMode::Absolute, "/images/bg.jpg"),
            (
                "images/bg.jpg",
                UrlMode::RelativeToDepth(2),
                "../../images/bg.jpg",
            ),
            (
                "/images/bg.jpg",
                UrlMode::RelativeToDepth(1),
                "../images/bg.jpg",
            ),
            (
                "/images/bg.jpg",
                UrlMode::RelativeToDepth(0),
                "images/bg.jpg",
            ),
            (
                "https://example.com/bg.jpg",
                UrlMode::RelativeToDepth(2),
                "https://example.com/bg.jpg",
            ),
            (
                "//cdn.example.com/bg.jpg",
                UrlMode::Absolute,
                "//cdn.example.com/bg.jpg",
            ),
        ];
        for (written, mode, expected) in cases {
            let (config, _) = slides_ctx(&with_bg(written), None, &mode);
            assert_eq!(config["background_image"], json!(expected), "{written}");
        }
    }

    #[test]
    fn test_slide_settings_json_cannot_break_out_of_script_block() {
        let page = SlideSettings {
            background_image: Some("</script><script>alert(1)</script>".to_string()),
            ..SlideSettings::default()
        };
        let mut ctx = HashMap::new();
        insert_slide_settings(
            &mut ctx,
            &SlideSettings::UNSET,
            Some(&page),
            &UrlMode::Absolute,
        );
        let raw = ctx["slides_page"].as_str().unwrap();
        assert!(!raw.contains('<'), "{raw}");
    }

    #[test]
    fn test_markdown_extra_context_inserts_slide_settings() {
        let scores = crate::readability::ReadabilityScores {
            flesch_reading_ease: None,
            flesch_kincaid_grade: None,
        };
        let page = SlideSettings {
            progress: Some(false),
            ..SlideSettings::default()
        };
        let params = MarkdownPageParams {
            breadcrumb_path: Path::new("deck"),
            headings: &[],
            has_h1: false,
            word_count: 10,
            readability: &scores,
            file_path: "deck.md",
            modified_secs: None,
            current_url: "/deck/",
            siblings: &[],
            slides: Some(&page),
            calendar_nav: None,
            frontmatter: None,
            frontmatter_links: None,
        };
        let ctx = markdown_extra_context(&params, &markdown_opts(&[], None), &UrlMode::Absolute);
        assert_eq!(ctx.get("slides_config"), Some(&json!("{}")));
        assert_eq!(ctx.get("slides_page"), Some(&json!("{\"progress\":false}")));
    }

    #[test]
    fn test_markdown_extra_context_no_siblings_match() {
        let scores = crate::readability::ReadabilityScores {
            flesch_reading_ease: None,
            flesch_kincaid_grade: None,
        };
        let params = MarkdownPageParams {
            breadcrumb_path: Path::new("docs/b"),
            headings: &[],
            has_h1: false,
            word_count: 10,
            readability: &scores,
            file_path: "docs/b.md",
            modified_secs: None,
            current_url: "/not-in-list/",
            siblings: &[],
            slides: None,
            calendar_nav: None,
            frontmatter: None,
            frontmatter_links: None,
        };
        let ctx = markdown_extra_context(&params, &markdown_opts(&[], None), &UrlMode::Absolute);
        assert!(!ctx.contains_key("prev_page"));
        assert!(!ctx.contains_key("next_page"));
    }
}
