//! Compiled-in default assets served under `/.mbr/*` and copied into static builds.
//!
//! Every asset is its own `pub const`, and [`DEFAULT_FILES`] is a table built
//! from them. The split exists for the consumers that need only a few of these
//! bytes: QuickLook inlines `theme.css` and mermaid into a preview and names
//! exactly those two items, not the whole table, so nothing it does not use has
//! a reason to be linked into it. The table is what the server's `/.mbr/*`
//! fallback and the static build's `.mbr/` step walk.
//!
//! Highlight.js and the default Pico stylesheet are owned by
//! [`crate::embedded_hljs`] and [`crate::embedded_pico`]; the table reuses their
//! constants rather than embedding the same files a second time.

use crate::{embedded_hljs as hljs, embedded_pico};

/// [`DEFAULT_FILES`] route of the lazy task-browser chunk.
///
/// Named because `build.rs` has to skip exactly this entry: the task browser is
/// server/GUI only (the index is built from live files), so shipping the chunk
/// into a static site would be dead weight behind a button that cannot exist.
pub const TASKS_CHUNK_ROUTE: &str = "/components/mbr-tasks.min.js";

/// [`DEFAULT_FILES`] route of the lazy review-notes chunk.
///
/// Skipped by `build.rs` for the same reason as [`TASKS_CHUNK_ROUTE`]: review
/// notes anchor to the `data-mbr-line` attributes only a server/GUI render
/// emits, so `<mbr-review>` never renders in a static site and the chunk would
/// be an unreachable payload in every generated page.
pub const REVIEW_CHUNK_ROUTE: &str = "/components/mbr-review.min.js";

/// [`DEFAULT_FILES`] route of the lazy search-panel extras chunk (folder picker,
/// note-type list).
///
/// Skipped by `build.rs` like [`TASKS_CHUNK_ROUTE`]: the controls it serves —
/// the scope select and the folder scope — render only in server/GUI mode,
/// because static search is Pagefind, which has neither facets nor folders.
pub const SEARCH_EXTRAS_CHUNK_ROUTE: &str = "/components/mbr-search-extras.min.js";

/// [`DEFAULT_FILES`] route of `<mbr-markdown-field>`, the editor as an
/// embeddable form field (`docs/customization/markdown-field.md`).
///
/// Not loaded by any mbr page: it is for a host app that serves mbr's router
/// and edits markdown in its own UI, so it is served under `/.mbr/` and
/// skipped by `build.rs` — a static site has no host to embed it and no way to
/// save what it edits.
pub const MARKDOWN_FIELD_ROUTE: &str = "/components/mbr-markdown-field.min.js";

const JS: &str = "application/javascript";
const CSS: &str = "text/css";

pub const FAVICON_PNG: &[u8] = include_bytes!("../templates/favicon.png");
pub const THEME_CSS: &[u8] = include_bytes!("../templates/theme.css");
pub const USER_CSS: &[u8] = include_bytes!("../templates/user.css");
/// PDF export stylesheet: loaded by `export-ready.ts` only while a page is
/// rendered for `mbr --pdf` / Save as PDF…, never by the print panel.
pub const EXPORT_CSS: &[u8] = include_bytes!("../templates/export.css");

/// Main components bundle: every always-on element plus the lazy-chunk triggers.
pub const COMPONENTS_JS: &[u8] = include_bytes!("../templates/components-js/mbr-components.min.js");
/// Heavy Milkdown/Crepe editor chunk, lazy-loaded by `<mbr-editor>`.
pub const EDITOR_JS: &[u8] = include_bytes!("../templates/components-js/mbr-editor.min.js");
/// `<mbr-markdown-field>`: the editor core of [`EDITOR_JS`] as a standalone
/// form-field element for host apps. See [`MARKDOWN_FIELD_ROUTE`].
pub const MARKDOWN_FIELD_JS: &[u8] =
    include_bytes!("../templates/components-js/mbr-markdown-field.min.js");
/// Sidebar mini force-graph chunk (d3-force), lazy-loaded by `<mbr-info>` when
/// the info panel first opens.
pub const GRAPH_JS: &[u8] = include_bytes!("../templates/components-js/mbr-graph.min.js");
/// Relationship-charts chunk (family-chart, timeline tree, org chart),
/// lazy-loaded by `<mbr-genealogy>` on person/organization pages only.
pub const GENEALOGY_JS: &[u8] = include_bytes!("../templates/components-js/mbr-genealogy.min.js");
/// Task-browser panel chunk, lazy-loaded by `<mbr-tasks>` the first time the
/// panel is opened. Excluded from static builds — see [`TASKS_CHUNK_ROUTE`].
pub const TASKS_JS: &[u8] = include_bytes!("../templates/components-js/mbr-tasks.min.js");
/// Review-notes panel and form, lazy-loaded by `<mbr-review>` the first time a
/// note is written or the list is opened. Excluded from static builds — see
/// [`REVIEW_CHUNK_ROUTE`].
pub const REVIEW_JS: &[u8] = include_bytes!("../templates/components-js/mbr-review.min.js");
/// Search-panel folder picker and note-type list, lazy-loaded by `<mbr-search>`
/// the first time the modal opens. Excluded from static builds — see
/// [`SEARCH_EXTRAS_CHUNK_ROUTE`].
pub const SEARCH_EXTRAS_JS: &[u8] =
    include_bytes!("../templates/components-js/mbr-search-extras.min.js");
/// Flashcard review overlay (+ ts-fsrs), lazy-loaded by `<mbr-flashcards>` when
/// a deck is opened. Ships in static builds: In order / Random review needs no
/// server, only spaced repetition does.
pub const FLASHCARDS_JS: &[u8] = include_bytes!("../templates/components-js/mbr-flashcards.min.js");
/// Flashcard reading view (collapsed review-history summaries), imported by
/// `<mbr-flashcards>` at idle on `type: flashcard` pages only. Separate from
/// the deck so reading a note never fetches ts-fsrs.
pub const FLASHCARDS_READING_JS: &[u8] =
    include_bytes!("../templates/components-js/mbr-flashcards-reading.min.js");
/// Calendar chunk: the daily-note companion (mini month, day agenda, notes
/// from this day), the agenda time chips and the calendar overlay (month /
/// week / list grids), lazy-loaded by `<mbr-calendar>` at idle on periodic
/// notes and notes with time-prefixed bullets, else on `C`, `c` or a browse /
/// search calendar button. Ships in static builds: everything it draws comes from `site.json` and
/// the pages themselves (only the later task markers need a server).
pub const CALENDAR_JS: &[u8] = include_bytes!("../templates/components-js/mbr-calendar.min.js");
/// "Where did it go?": the site.json matcher and renderer behind the 404
/// page's suggestions and the page-errors panel's "Did you mean" links,
/// lazy-loaded by `<mbr-not-found-suggestions>` (404 pages only) and
/// `<mbr-page-errors>`. Ships in static builds, whose `404.html` uses it.
pub const NOT_FOUND_JS: &[u8] = include_bytes!("../templates/components-js/mbr-not-found.min.js");
/// PDF export: readies a page for paper and waits for it to finish rendering,
/// lazy-loaded by `export-ready.ts` only when the exporter set
/// `window.__MBR_EXPORT__`. Copied by static builds like every always-shipped
/// chunk, though only the exporter's own server loads it.
pub const EXPORT_JS: &[u8] = include_bytes!("../templates/components-js/mbr-export.min.js");
/// PDF export readiness for a page template that does not load the main
/// bundle (`{% include "/.mbr/_export_ready.html" %}`): in export mode it runs
/// the same export as `export-ready.ts`, loading [`EXPORT_JS`]; otherwise it
/// does nothing. A small IIFE, so a `<script defer>` finds the asset base from
/// its own URL. Ships in static builds.
pub const EXPORT_READY_JS: &[u8] =
    include_bytes!("../templates/components-js/mbr-export-ready.min.js");

/// QuickLook's day calendar (design/calendar.md §4.7): a self-contained IIFE
/// that mbr-ffi's `quicklook.rs` inlines into a preview of a dated note with
/// time bullets. **QuickLook only**: not in [`DEFAULT_FILES`], so it is neither
/// served under `/.mbr/*` nor copied into static builds (pages there load the
/// calendar chunk instead).
pub const QUICKLOOK_CALENDAR_JS: &[u8] =
    include_bytes!("../templates/components-js/mbr-quicklook-calendar.min.js");

/// Defines the page globals (`window.__MBR_CONFIG__`, `window.frontmatter`, …)
/// from the templates' `data-mbr-globals` JSON blocks, runs the docked
/// companion's pre-paint check and wires error pages' Back button: the inline
/// scripts the templates used to carry, as a `'self'` file so a strict
/// Content-Security-Policy covers every page (see [`crate::csp`]). Hand-written
/// ES5, served at [`crate::csp::BOOTSTRAP_SCRIPT`] and copied by static builds.
pub const BOOTSTRAP_JS: &[u8] = include_bytes!("../templates/mbr-bootstrap.js");

pub const MERMAID_JS: &[u8] = include_bytes!("../templates/mermaid.12.3.0.min.js");

/// AsciiMath → TeX converter (asciimath2tex, Apache-2.0; its license is
/// vendored beside it as `templates/asciimath2tex.LICENSE`). Loaded by
/// `<mbr-katex>` only on pages with an ```` ```asciimath ```` fence, whose
/// TeX it hands to KaTeX. Vendored by `scripts/update-assets.sh --asciimath2tex`.
pub const ASCIIMATH2TEX_JS: &[u8] = include_bytes!("../templates/asciimath2tex.1.5.0.min.js");

// Reveal.js presentation framework
pub const REVEAL_JS: &[u8] = include_bytes!("../templates/reveal.6.0.2.js");
pub const REVEAL_CSS: &[u8] = include_bytes!("../templates/reveal.6.0.2.css");
pub const REVEAL_THEME_BLANK_CSS: &[u8] =
    include_bytes!("../templates/reveal.theme.blank.5.2.1.css");
pub const REVEAL_THEME_BLACK_CSS: &[u8] =
    include_bytes!("../templates/reveal.theme.black.5.2.1.css");
pub const REVEAL_THEME_WHITE_CSS: &[u8] =
    include_bytes!("../templates/reveal.theme.white.5.2.1.css");
pub const REVEAL_SLIDES_CSS: &[u8] = include_bytes!("../templates/reveal-slides.css");
pub const REVEAL_NOTES_JS: &[u8] = include_bytes!("../templates/reveal.notes.6.0.2.js");

/// Every compiled-in default asset as `(route, bytes, mime type)`.
///
/// Routes are relative to `/.mbr`. The order is the one the static build
/// writes them in.
pub const DEFAULT_FILES: &[(&str, &[u8], &str)] = &[
    ("/favicon.png", FAVICON_PNG, "image/png"),
    ("/theme.css", THEME_CSS, CSS),
    ("/user.css", USER_CSS, CSS),
    ("/export.css", EXPORT_CSS, CSS),
    (crate::csp::BOOTSTRAP_SCRIPT, BOOTSTRAP_JS, JS),
    ("/pico.min.css", embedded_pico::PICO_DEFAULT, CSS),
    ("/components/mbr-components.min.js", COMPONENTS_JS, JS),
    ("/components/mbr-editor.min.js", EDITOR_JS, JS),
    (MARKDOWN_FIELD_ROUTE, MARKDOWN_FIELD_JS, JS),
    ("/components/mbr-graph.min.js", GRAPH_JS, JS),
    ("/components/mbr-genealogy.min.js", GENEALOGY_JS, JS),
    (TASKS_CHUNK_ROUTE, TASKS_JS, JS),
    (REVIEW_CHUNK_ROUTE, REVIEW_JS, JS),
    (SEARCH_EXTRAS_CHUNK_ROUTE, SEARCH_EXTRAS_JS, JS),
    ("/components/mbr-flashcards.min.js", FLASHCARDS_JS, JS),
    (
        "/components/mbr-flashcards-reading.min.js",
        FLASHCARDS_READING_JS,
        JS,
    ),
    ("/components/mbr-calendar.min.js", CALENDAR_JS, JS),
    ("/components/mbr-not-found.min.js", NOT_FOUND_JS, JS),
    ("/components/mbr-export.min.js", EXPORT_JS, JS),
    ("/components/mbr-export-ready.min.js", EXPORT_READY_JS, JS),
    ("/hljs.dark.css", hljs::HLJS_DARK_CSS, CSS),
    ("/hljs.atom-one-dark.css", hljs::HLJS_ATOM_ONE_DARK_CSS, CSS),
    ("/hljs.js", hljs::HLJS_JS, JS),
    ("/hljs.lang.css.js", hljs::HLJS_LANG_CSS, JS),
    ("/hljs.lang.javascript.js", hljs::HLJS_LANG_JAVASCRIPT, JS),
    ("/hljs.lang.typescript.js", hljs::HLJS_LANG_TYPESCRIPT, JS),
    ("/hljs.lang.rust.js", hljs::HLJS_LANG_RUST, JS),
    ("/hljs.lang.python.js", hljs::HLJS_LANG_PYTHON, JS),
    ("/hljs.lang.bash.js", hljs::HLJS_LANG_BASH, JS),
    ("/hljs.lang.java.js", hljs::HLJS_LANG_JAVA, JS),
    ("/hljs.lang.scala.js", hljs::HLJS_LANG_SCALA, JS),
    ("/hljs.lang.go.js", hljs::HLJS_LANG_GO, JS),
    ("/hljs.lang.ruby.js", hljs::HLJS_LANG_RUBY, JS),
    ("/hljs.lang.nix.js", hljs::HLJS_LANG_NIX, JS),
    ("/hljs.lang.json.js", hljs::HLJS_LANG_JSON, JS),
    ("/hljs.lang.yaml.js", hljs::HLJS_LANG_YAML, JS),
    ("/hljs.lang.xml.js", hljs::HLJS_LANG_XML, JS),
    ("/hljs.lang.sql.js", hljs::HLJS_LANG_SQL, JS),
    ("/hljs.lang.dockerfile.js", hljs::HLJS_LANG_DOCKERFILE, JS),
    ("/hljs.lang.markdown.js", hljs::HLJS_LANG_MARKDOWN, JS),
    ("/hljs.lang.ledger.js", hljs::HLJS_LANG_LEDGER, JS),
    ("/hljs.lang.beancount.js", hljs::HLJS_LANG_BEANCOUNT, JS),
    ("/mermaid.min.js", MERMAID_JS, JS),
    ("/asciimath2tex.min.js", ASCIIMATH2TEX_JS, JS),
    ("/reveal.js", REVEAL_JS, JS),
    ("/reveal.css", REVEAL_CSS, CSS),
    ("/reveal-theme-blank.css", REVEAL_THEME_BLANK_CSS, CSS),
    ("/reveal-theme-black.css", REVEAL_THEME_BLACK_CSS, CSS),
    ("/reveal-theme-white.css", REVEAL_THEME_WHITE_CSS, CSS),
    ("/reveal-slides.css", REVEAL_SLIDES_CSS, CSS),
    ("/reveal-notes.js", REVEAL_NOTES_JS, JS),
];

/// Looks up a compiled-in default asset by its route (relative to `/.mbr`).
///
/// Returns `(bytes, mime type)`, or `None` when no default exists for `route`.
#[must_use]
pub fn default_file(route: &str) -> Option<(&'static [u8], &'static str)> {
    DEFAULT_FILES
        .iter()
        .find(|(name, _, _)| *name == route)
        .map(|(_, bytes, mime)| (*bytes, *mime))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn routes_are_unique_and_rooted() {
        let mut seen = HashSet::new();
        for (route, _, _) in DEFAULT_FILES {
            assert!(route.starts_with('/'), "route {route} must start with /");
            assert!(seen.insert(*route), "duplicate route {route}");
        }
    }

    #[test]
    fn default_file_finds_every_table_entry() {
        for (route, bytes, mime) in DEFAULT_FILES {
            assert_eq!(default_file(route), Some((*bytes, *mime)));
        }
        assert_eq!(default_file("/nope.js"), None);
    }

    #[test]
    fn chunk_routes_are_in_the_table() {
        for route in [
            TASKS_CHUNK_ROUTE,
            REVIEW_CHUNK_ROUTE,
            SEARCH_EXTRAS_CHUNK_ROUTE,
            MARKDOWN_FIELD_ROUTE,
        ] {
            assert!(default_file(route).is_some(), "{route} missing");
        }
    }

    /// Apache-2.0 asks that the license travel with the file, and the served
    /// asset is what a static site redistributes: the banner names it, and the
    /// UMD build defines the global `<mbr-katex>` reads.
    #[test]
    fn asciimath2tex_is_served_with_its_license_banner() {
        let (bytes, mime) = default_file("/asciimath2tex.min.js").expect("in the table");
        assert_eq!(mime, JS);
        let text = std::str::from_utf8(bytes).expect("utf-8");
        let banner = text.lines().next().unwrap_or_default();
        assert!(banner.starts_with("/*! asciimath2tex "), "{banner}");
        assert!(banner.contains("Apache-2.0"), "{banner}");
        assert!(text.contains("AsciiMathParser"));
        assert!(!text.contains("sourceMappingURL"));
    }

    /// `export-ready.ts` loads `/.mbr/export.css` by name (`EXPORT_CSS_FILE`),
    /// and the class it puts on unlinked links is styled there.
    #[test]
    fn export_css_is_served_as_css() {
        let (bytes, mime) = default_file("/export.css").expect("in the table");
        assert_eq!((bytes, mime), (EXPORT_CSS, CSS));
        let text = std::str::from_utf8(bytes).expect("utf-8");
        assert!(text.contains("@media print"));
        assert!(text.contains("a.mbr-export-unlinked"));
        // The chunk that loads it, at the URL `export-chunk.ts` builds.
        assert_eq!(
            default_file("/components/mbr-export.min.js"),
            Some((EXPORT_JS, JS))
        );
    }

    /// A host app loads the field by this URL (`docs/customization/markdown-field.md`),
    /// as an ES module that defines the element itself.
    #[test]
    fn markdown_field_is_served_as_a_self_defining_module() {
        assert_eq!(
            MARKDOWN_FIELD_ROUTE,
            "/components/mbr-markdown-field.min.js"
        );
        let (bytes, mime) = default_file(MARKDOWN_FIELD_ROUTE).expect("in the table");
        assert_eq!((bytes, mime), (MARKDOWN_FIELD_JS, JS));
        let text = std::str::from_utf8(bytes).expect("utf-8");
        assert!(text.contains("mbr-markdown-field"));
        assert!(text.contains("customElements"));
        assert!(!text.contains("sourceMappingURL"));
    }

    #[test]
    fn quicklook_assets_match_their_routes() {
        assert_eq!(default_file("/theme.css").map(|(b, _)| b), Some(THEME_CSS));
        assert_eq!(
            default_file("/mermaid.min.js").map(|(b, _)| b),
            Some(MERMAID_JS)
        );
    }
}
