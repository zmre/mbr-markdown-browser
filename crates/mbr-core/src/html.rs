// Copyright 2015 Google Inc. All rights reserved.
//
// Permission is hereby granted, free of charge, to any person obtaining a copy
// of this software and associated documentation files (the "Software"), to deal
// in the Software without restriction, including without limitation the rights
// to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
// copies of the Software, and to permit persons to whom the Software is
// furnished to do so, subject to the following conditions:
//
// The above copyright notice and this permission notice shall be included in
// all copies or substantial portions of the Software.
//
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
// IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
// FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
// AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
// LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
// OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN
// THE SOFTWARE.

//! # MBR HTML Renderer
//!
//! Modified from pulldown-cmark's html.rs to support MBR-specific features.
//!
//! ## MBR Extensions
//!
//! All extensions are controlled via [`HtmlConfig`] and can be enabled/disabled:
//!
//! | Extension | Config Flag | Description |
//! |-----------|-------------|-------------|
//! | **Section wrapping** | `enable_sections` | Wraps content in `<section>` tags with `<hr>` as dividers |
//! | **Mermaid diagrams** | `enable_mermaid` | Renders \`\`\`mermaid blocks as `<pre class="mermaid">` |
//! | **Math fences** | `enable_math_fences` | Renders \`\`\`latex/katex/math/asciimath blocks as `<div class="math math-display">` |
//! | **Data fences** | `enable_data_fences` | Renders \`\`\`csv/tsv/psv/ssv blocks as `<table class="mbr-data-table">` ([`crate::tabular`]) |
//!
//! ## Usage
//!
//! ```rust,ignore
//! // Use MBR defaults (all extensions enabled)
//! html::push_html_mbr(&mut output, events);
//!
//! // Or configure explicitly
//! let config = HtmlConfig { enable_sections: true, enable_mermaid: false, ..Default::default() };
//! html::push_html_with_config(&mut output, events, config);
//! ```
//!
//! ## Upstream Tracking
//!
//! Based on: <https://github.com/pulldown-cmark/pulldown-cmark/blob/master/pulldown-cmark/src/html.rs>
//!
//! Key differences from upstream:
//! - Added [`HtmlConfig`] for extension configuration
//! - Added `section_started` field for section tracking
//! - Added `container_depth` field so section boundaries are only emitted at
//!   top level (a `</section>` inside a blockquote or list mis-nests)
//! - Added `codeblock_state` field for mermaid and math-fence closing tag handling
//! - Added `data_fence` field: a data fence's text is buffered and written as a table
//! - Link and image destinations with a script-capable scheme (`javascript:`,
//!   `vbscript:`, non-image `data:`) are replaced with an inert value
//! - Images are emitted with `loading="lazy" decoding="async"`
//! - Removed `ContainerBlock` handling (not used in MBR)
//!
//! Output is pinned by a golden corpus in `tests/render_golden.rs`.

use std::collections::HashMap;

use crate::attrs::ParsedAttrs;
use crate::fences::FenceRules;
use crate::tabular::{self, TabularFence};
use crate::tasks::{Annotations, TaskPriority, TaskStatus};
use jiff::civil::{DateTime, Time};
use pulldown_cmark_escape::IoWriter;
use pulldown_cmark_escape::{FmtWriter, StrWrite, escape_href, escape_html, escape_html_body_text};

use pulldown_cmark::{
    Alignment, BlockQuoteKind, CodeBlockKind, CowStr,
    Event::{self, *},
    LinkType, Tag, TagEnd,
};

// ============================================================================
// MBR EXTENSION: Configuration
// ============================================================================

/// The source line one block-level element was written on, addressed by the
/// element's `Start` event's index in the stream handed to the writer.
///
/// Built by [`crate::markdown`], which is the only place the parser's byte
/// offsets exist. See `markdown::BlockLines` for the table and for why the
/// index survives the three render passes.
#[derive(Debug, Clone, Copy)]
pub struct BlockLine {
    /// Index of the block's `Start` event in the event stream.
    pub at: u32,
    /// 1-based source line the block starts on.
    pub line: u32,
}

/// Configuration for MBR-specific HTML extensions.
///
/// This struct controls all custom behavior beyond pulldown-cmark's standard
/// HTML output. Use [`HtmlConfig::mbr_defaults()`] for standard MBR behavior,
/// or construct manually for fine-grained control.
#[derive(Debug, Default, Clone)]
pub struct HtmlConfig {
    /// Wrap content in `<section>` tags, using `<hr>` as dividers.
    ///
    /// When enabled:
    /// - Output starts with `<section>\n`
    /// - Each **top-level** `---` (Rule) becomes `</section>\n<hr />\n<section>\n`
    /// - A `---` nested inside a blockquote, list item, footnote definition,
    ///   table cell, or definition renders as a plain `<hr />`: splitting the
    ///   section there would close it outside its container and eject the
    ///   remaining content from the quote/list on reparse
    /// - Output ends with `</section>\n`
    pub enable_sections: bool,

    /// Render \`\`\`mermaid code blocks as `<pre class="mermaid">` without
    /// the `<code>` wrapper, allowing mermaid.js to render diagrams directly.
    pub enable_mermaid: bool,

    /// Render \`\`\`latex, \`\`\`katex, \`\`\`math and \`\`\`asciimath code blocks
    /// as display math: `<div class="math math-display">` (plus
    /// `math-asciimath` for AsciiMath) holding the escaped body, with no
    /// `<code>`, so `<mbr-katex>` renders it and `<mbr-hljs>` never sees it.
    /// See [`math_fence_class`] for the matching rule.
    ///
    /// Off where nothing on the page loads KaTeX (QuickLook): there a
    /// highlighted code block of TeX reads better than an unstyled `<div>`.
    pub enable_math_fences: bool,

    /// Render \`\`\`csv, \`\`\`tsv, \`\`\`psv and \`\`\`ssv code blocks as a
    /// `<table class="mbr-data-table">` ([`crate::tabular`]). Needs no
    /// script, so it is on everywhere mbr renders, QuickLook included.
    pub enable_data_fences: bool,

    /// Attributes for each section (by 1-based index).
    ///
    /// Section 0 is the first section (before any `---`), section 1 is after the
    /// first `---`, etc. When rendering, attributes are applied to the `<section>` tag.
    ///
    /// Use syntax like `--- {#id .class data-attr="value"}` in markdown to set attrs.
    pub section_attrs: HashMap<usize, ParsedAttrs>,

    /// Source lines for block-level elements, ascending by `at`.
    ///
    /// **Empty means the feature is off**, which is what every caller that does
    /// not opt in gets: `HtmlConfig::default()` and [`HtmlConfig::mbr_defaults`]
    /// both leave it empty, so the writer's output is byte-for-byte what it was
    /// before `data-mbr-line` existed.
    ///
    /// When non-empty, the writer emits ` data-mbr-line="N"` on the eight block
    /// tags listed in `markdown::is_review_block_start` — the single definition
    /// of that set, which the arms here must not drift from — but only on the
    /// events the table actually names. A `ReviewLines::TermsOnly` table names
    /// only `<dt>` starts, so every other arm writes nothing.
    pub block_lines: Vec<BlockLine>,

    /// Claimed fence languages and collapsed fences ([`crate::fences`]).
    /// [`FenceRules::NONE`] (the default) leaves every fence as it was.
    pub fences: FenceRules,

    /// The note's `type:` (trimmed), which decides whether a fence is
    /// collapsed ([`FenceRules::collapsed_summary`]).
    pub note_type: Option<String>,

    /// The note's grid layout ([`crate::grid`]): the container's style and
    /// each section's area. `None` (the default) writes the sections as
    /// always. Only with `enable_sections`.
    pub grid: Option<GridSections>,
}

/// A grid layout as the writer applies it: the wrapper's `style` and the
/// area of each top-level section.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GridSections {
    /// The `.mbr-grid` element's `style` value (escaped when written).
    pub container_style: String,
    /// Whether the layout has a `grid-template-narrow`: the grid gets the
    /// `mbr-grid-has-narrow` class, which keeps `theme.css` from stacking it.
    pub has_narrow: bool,
    /// Which area each section takes ([`crate::grid::SectionAreas::area_for`]).
    pub areas: crate::grid::SectionAreas,
}

impl HtmlConfig {
    /// Standard MBR configuration with all extensions enabled and no section attrs.
    pub fn mbr_defaults() -> Self {
        Self {
            enable_sections: true,
            enable_mermaid: true,
            enable_math_fences: true,
            enable_data_fences: true,
            section_attrs: HashMap::new(),
            block_lines: Vec::new(),
            fences: FenceRules::NONE,
            note_type: None,
            grid: None,
        }
    }

    /// Standard MBR configuration with section attributes.
    pub fn mbr_with_section_attrs(section_attrs: HashMap<usize, ParsedAttrs>) -> Self {
        Self {
            enable_sections: true,
            enable_mermaid: true,
            enable_math_fences: true,
            enable_data_fences: true,
            section_attrs,
            block_lines: Vec::new(),
            fences: FenceRules::NONE,
            note_type: None,
            grid: None,
        }
    }

    /// Standard MBR configuration with section attributes and `data-mbr-line`
    /// source lines.
    ///
    /// An empty `block_lines` is exactly [`HtmlConfig::mbr_with_section_attrs`],
    /// so a caller that computed no lines pays nothing and emits nothing.
    pub fn mbr_with_attrs_and_block_lines(
        section_attrs: HashMap<usize, ParsedAttrs>,
        block_lines: Vec<BlockLine>,
    ) -> Self {
        Self {
            enable_sections: true,
            enable_mermaid: true,
            enable_math_fences: true,
            enable_data_fences: true,
            section_attrs,
            block_lines,
            fences: FenceRules::NONE,
            note_type: None,
            grid: None,
        }
    }
}

/// The class list of a fenced code block rendered as display math, or `None`
/// when `lang` (the first word of the info string) is not a math language.
///
/// `latex`, `katex` and `math` hold TeX; `asciimath` holds AsciiMath, which
/// `<mbr-katex>` converts to TeX in the browser, so it carries
/// `math-asciimath` as well. `tex` is deliberately absent: it is the usual
/// language for a TeX *source* listing (a preamble, a macro file), which wants
/// highlighting, not typesetting.
///
/// Matched ASCII-case-insensitively, unlike `mermaid`: `LaTeX` is how the
/// language is normally spelled, and a ```` ```LaTeX ```` fence that silently
/// stayed code would look like a bug. Highlighters (GitHub's linguist,
/// highlight.js) treat fence languages case-insensitively too.
#[must_use]
pub fn math_fence_class(lang: &str) -> Option<&'static str> {
    const TEX_LANGS: [&str; 3] = ["latex", "katex", "math"];
    if TEX_LANGS.iter().any(|l| lang.eq_ignore_ascii_case(l)) {
        Some("math math-display")
    } else if lang.eq_ignore_ascii_case("asciimath") {
        Some("math math-display math-asciimath")
    } else {
        None
    }
}

// ============================================================================
// Internal Types
// ============================================================================

enum TableState {
    Head,
    Body,
}

/// A data fence being read: its dialect, what to fall back to, and its body.
struct DataFence {
    fence: TabularFence,
    /// The language as authored, for the fallback code block's class.
    lang: String,
    /// `data-mbr-line`, captured when the block opened (the line belongs to
    /// the `CodeBlock` start event, which is behind the writer by the end).
    line: Option<u32>,
    body: String,
}

struct HtmlWriter<'a, I, W> {
    /// Iterator supplying events.
    iter: I,

    /// Writer to write to.
    writer: W,

    /// Whether or not the last write wrote a newline.
    end_newline: bool,

    /// Whether if inside a metadata block (text should not be written)
    in_non_writing_block: bool,

    // MBR EXTENSION: Mermaid support - tracks the closing tag for code blocks
    codeblock_state: Option<CowStr<'a>>,

    // MBR EXTENSION: data fences - the open csv/tsv/psv/ssv block, whose text
    // is buffered here and written as a table at its end.
    data_fence: Option<DataFence>,

    table_state: TableState,
    table_alignments: Vec<Alignment>,
    table_cell_index: usize,
    numbers: HashMap<CowStr<'a>, usize>,

    // MBR EXTENSION: Configuration for extensions
    config: HtmlConfig,

    // MBR EXTENSION: Section wrapping - tracks if opening section was emitted
    section_started: bool,

    // MBR EXTENSION: Section attributes - tracks current section index (0-based)
    current_section: usize,
    /// How many automatic grid areas have been handed out (see
    /// [`crate::grid::SectionAreas::area_for`]).
    grid_next_area: usize,

    // MBR EXTENSION: Section wrapping - how many block containers (blockquote,
    // list, list item, table cell, footnote definition, definition list) are
    // currently open. A `<section>` boundary may only be emitted at depth 0.
    container_depth: usize,

    // MBR EXTENSION: `data-mbr-line` - how many events have been pulled off
    // `iter`, which is the key `config.block_lines` is addressed by. Maintained
    // by `next_event` and by nothing else; see that method.
    event_index: usize,

    // MBR EXTENSION: `data-mbr-line` - cursor into `config.block_lines`. The
    // writer's lookups are non-decreasing (it walks the stream front to back),
    // so this walks rather than binary-searching, exactly like
    // `markdown::TextLineCursor`.
    block_line_next: usize,

    // MBR EXTENSION: `data-mbr-line` - hoisted `!config.block_lines.is_empty()`
    // so the off path (every build, CLI and QuickLook render) is one branch.
    emit_block_lines: bool,
}

/// Block containers that a `<section>` boundary must never be emitted inside.
///
/// Splitting a section in the middle of one of these emits `</section>` before
/// the container's own closing tag, which a browser resolves by hoisting the
/// remaining content out of the quote/list entirely.
fn is_block_container(tag: &Tag<'_>) -> bool {
    matches!(
        tag,
        Tag::BlockQuote(_)
            | Tag::List(_)
            | Tag::Item
            | Tag::TableCell
            | Tag::FootnoteDefinition(_)
            | Tag::DefinitionList
            | Tag::DefinitionListDefinition
    )
}

/// [`is_block_container`] for the closing half of the event stream.
fn is_block_container_end(tag: &TagEnd) -> bool {
    matches!(
        tag,
        TagEnd::BlockQuote(_)
            | TagEnd::List(_)
            | TagEnd::Item
            | TagEnd::TableCell
            | TagEnd::FootnoteDefinition
            | TagEnd::DefinitionList
            | TagEnd::DefinitionListDefinition
    )
}

// ============================================================================
// MBR EXTENSION: Task list markup
// ============================================================================

/// Closing tag for the span [`task_text_open`] opens.
pub(crate) const TASK_TEXT_CLOSE: &str = "</span>";

/// Renders the checkbox that stands in for a markdown task marker.
///
/// `line` is the 1-based source line the checkbox was written on. It is `Some`
/// on the document render path, where [`crate::markdown`] recovers it from the
/// parser's byte offsets, and `None` on the raw [`push_html_mbr`] path, which
/// has no source to measure against.
///
/// The checkbox is `disabled` in **every** mode — server, GUI, static build and
/// QuickLook alike. Making it live is a frontend concern: a later phase removes
/// the attribute at runtime when edit mode is on, which keeps config plumbing
/// out of the render path and keeps a static build byte-identical to a served
/// page.
pub(crate) fn task_checkbox_html(status: TaskStatus, line: Option<u32>) -> String {
    // Long enough for the widest form (`canceled`, four-digit line) without a
    // reallocation.
    let mut html = String::with_capacity(128);
    html.push_str("<input type=\"checkbox\" class=\"mbr-task-check\"");
    if let Some(line) = line {
        // `id` is the anchor the task browser deep-links to (`#mbr-task-42`);
        // `data-mbr-task-line` is what a line patch sends back to the server.
        let _ = write!(
            html,
            " id=\"mbr-task-{line}\" data-mbr-task-line=\"{line}\""
        );
    }
    // `checked` alone cannot distinguish canceled from open, so the status is
    // also written out for CSS and for the toggle handler.
    let _ = write!(
        html,
        " data-mbr-task-status=\"{}\"",
        task_status_slug(status)
    );
    if status == TaskStatus::Done {
        html.push_str(" checked");
    }
    html.push_str(" disabled>");
    html
}

/// Opening tag for the span wrapping a task's display text.
///
/// The status class goes here rather than on the `<li>` so that a canceled
/// parent task strikes through its own text only, leaving its subtasks and its
/// annotation chips untouched. (`<li>` carries no class at all: pulldown-cmark
/// gives the writer no attribute channel for list items, and CSS reaches it
/// with `:has()` — see the task rules in `templates/theme.css`.)
pub(crate) const fn task_text_open(status: TaskStatus) -> &'static str {
    match status {
        TaskStatus::Canceled => "<span class=\"mbr-task-text mbr-task-canceled\">",
        TaskStatus::Open | TaskStatus::Done => "<span class=\"mbr-task-text\">",
    }
}

/// Renders the annotations stripped out of a task's text as chips.
///
/// Returns an empty string for a task with no annotations, which is the common
/// case and the one worth not allocating for.
pub(crate) fn task_annotations_html(annotations: &Annotations) -> String {
    let mut html = String::new();

    if let Some((class, label)) = task_priority_chip(annotations.priority) {
        // Empty content on purpose: the dot is drawn by CSS, so the label has
        // to reach a screen reader some other way.
        let _ = write!(
            html,
            " <span class=\"mbr-task-pri {class}\" role=\"img\" aria-label=\"{label}\" title=\"{label}\"></span>"
        );
    }
    for tag in &annotations.tags {
        html.push_str(" <span class=\"mbr-task-tag\">#");
        // The tag grammar is `[A-Za-z0-9_-]+`, so this can never change a byte.
        // It stays because markup assembled by hand is exactly where a later
        // grammar widening turns into an injection.
        let _ = escape_html(&mut html, tag);
        html.push_str("</span>");
    }
    if let Some(due) = annotations.due {
        push_task_time(&mut html, "mbr-task-due", due, annotations.due_has_time);
    }
    if let Some(scheduled) = annotations.scheduled {
        push_task_time(
            &mut html,
            "mbr-task-scheduled",
            scheduled,
            annotations.scheduled_has_time,
        );
    }
    if let Some(done) = annotations.done {
        push_task_time(
            &mut html,
            "mbr-task-completed",
            done,
            annotations.done_has_time,
        );
    }
    if let Some(canceled_on) = annotations.canceled_on {
        push_task_time(
            &mut html,
            "mbr-task-canceled-on",
            canceled_on.to_datetime(Time::midnight()),
            false,
        );
    }
    if let Some(moved_to) = annotations.moved_to {
        push_task_time(
            &mut html,
            "mbr-task-moved",
            moved_to.to_datetime(Time::midnight()),
            false,
        );
    }

    html
}

/// The value written to `data-mbr-task-status`.
const fn task_status_slug(status: TaskStatus) -> &'static str {
    match status {
        TaskStatus::Open => "open",
        TaskStatus::Done => "done",
        TaskStatus::Canceled => "canceled",
    }
}

/// Modifier class and accessible label for a priority dot, or `None` for the
/// default priority, which draws nothing.
const fn task_priority_chip(priority: TaskPriority) -> Option<(&'static str, &'static str)> {
    match priority {
        TaskPriority::Normal => None,
        TaskPriority::High => Some(("mbr-task-pri-high", "High priority")),
        TaskPriority::Urgent => Some(("mbr-task-pri-urgent", "Urgent priority")),
    }
}

/// Appends one `<time>` chip.
///
/// The chip is the same whatever notation the date was written in (`@due`,
/// `📅`, `[due:: …]`, `DEADLINE:`): the kind is told by the class, whose icon
/// `theme.css` draws as a mask. The source's emoji is not repeated in the
/// label, since a colour emoji is exactly what those masks replaced.
///
/// The visible label deliberately omits the year: a chip reading "Aug 5" is
/// legible at a glance, and the unabbreviated value is already in `datetime`
/// for anything that needs to compute with it. Nothing here is relative to
/// *today* — a server render is cached and a static build is frozen, so an
/// "overdue" class baked in at render time would be a lie by tomorrow. Marking
/// overdue is left to the frontend, which knows what day it is.
fn push_task_time(html: &mut String, class: &str, value: DateTime, has_time: bool) {
    let (attr, label) = if has_time {
        (
            value.strftime("%Y-%m-%dT%H:%M").to_string(),
            value.strftime("%b %-d, %-I:%M %p").to_string(),
        )
    } else {
        (
            value.strftime("%Y-%m-%d").to_string(),
            value.strftime("%b %-d").to_string(),
        )
    };
    let _ = write!(
        html,
        " <time class=\"{class}\" datetime=\"{attr}\">{label}</time>"
    );
}

/// Opens the horizontal scroll container every markdown table is wrapped in
/// (closed after `</table>`). `theme.css` styles `.mbr-table-scroll`; a
/// repository's own theme can use the same hook.
pub(crate) const TABLE_SCROLL_OPEN: &str = "<div class=\"mbr-table-scroll\">";

// ============================================================================
// MBR EXTENSION: Destination scheme filtering
// ============================================================================

/// Written in place of a link or image destination whose URL scheme can execute
/// script. The element and its text survive; only the navigation is made inert.
const BLOCKED_DESTINATION: &str = "about:blank#blocked";

/// Length of the longest scheme [`is_blocked_destination`] rejects (`javascript`).
const MAX_BLOCKED_SCHEME_LEN: usize = 10;

/// True when `dest` carries a URL scheme that can execute script.
///
/// Markdown is routinely authored by someone other than the person serving it,
/// so `[click me](javascript:…)` must not become a live href. `data:` is rejected
/// too, except for `data:image/*` — inline images are legitimate (and preserved
/// verbatim by `link_transform`), whereas `data:text/html` is a script vector.
///
/// The scheme is normalized the way a browser normalizes one before resolving a
/// URL: leading C0 control characters and spaces are ignored, and embedded tab,
/// line feed, and carriage return characters are removed anywhere they appear.
/// Without that, `" java\tscript:alert(1)"` would slip through while still
/// navigating.
pub(crate) fn is_blocked_destination(dest: &str) -> bool {
    let mut scheme = [0u8; MAX_BLOCKED_SCHEME_LEN];
    let mut len = 0usize;
    let mut found_colon = false;

    for c in dest.trim_start_matches(|c: char| c <= ' ').chars() {
        match c {
            '\t' | '\n' | '\r' => continue,
            ':' => {
                found_colon = true;
                break;
            }
            _ if c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.') => {
                if len == MAX_BLOCKED_SCHEME_LEN {
                    // Longer than every scheme we reject, so it cannot match.
                    return false;
                }
                scheme[len] = c.to_ascii_lowercase() as u8;
                len += 1;
            }
            // Not a scheme character: the destination is relative or malformed.
            _ => return false,
        }
    }

    if !found_colon {
        return false;
    }

    match &scheme[..len] {
        b"javascript" | b"vbscript" => true,
        b"data" => !is_inline_image_data_url(dest),
        _ => false,
    }
}

/// True for `data:image/…` destinations, the only `data:` shape MBR allows.
fn is_inline_image_data_url(dest: &str) -> bool {
    let Some((_, payload)) = dest.split_once(':') else {
        return false;
    };
    let mut actual = payload
        .chars()
        .filter(|c| !matches!(c, '\t' | '\n' | '\r'))
        .map(|c| c.to_ascii_lowercase());
    "image/"
        .chars()
        .all(|expected| actual.next() == Some(expected))
}

impl<'a, I, W> HtmlWriter<'a, I, W>
where
    I: Iterator<Item = Event<'a>>,
    W: StrWrite,
{
    fn new(iter: I, writer: W) -> Self {
        Self::new_with_config(iter, writer, HtmlConfig::default())
    }

    fn new_with_config(iter: I, writer: W, config: HtmlConfig) -> Self {
        let emit_block_lines = !config.block_lines.is_empty();
        Self {
            iter,
            writer,
            end_newline: true,
            in_non_writing_block: false,
            codeblock_state: None,
            data_fence: None,
            table_state: TableState::Head,
            table_alignments: vec![],
            table_cell_index: 0,
            numbers: HashMap::new(),
            config,
            section_started: false,
            current_section: 0,
            grid_next_area: 0,
            container_depth: 0,
            event_index: 0,
            block_line_next: 0,
            emit_block_lines,
        }
    }

    /// MBR EXTENSION: the **only** way to pull an event off `iter`.
    ///
    /// # Why this must be the only way
    ///
    /// `config.block_lines` is keyed by an event's position in the stream, so
    /// the counter has to see every event the writer consumes — and the writer
    /// consumes events from *two* loops, not one: [`Self::run`] and
    /// [`Self::raw_text`], which drains an image's inner events into its `alt`
    /// attribute. A counter incremented in `run` alone would desynchronise
    /// permanently after the first image on the page, and every `data-mbr-line`
    /// after it would name the wrong source line — with well-formed HTML, no
    /// panic and no error anywhere. `block_line_index_survives_image_alt_text`
    /// pins this.
    #[inline]
    fn next_event(&mut self) -> Option<Event<'a>> {
        let event = self.iter.next();
        if event.is_some() {
            self.event_index += 1;
        }
        event
    }

    /// MBR EXTENSION: writes ` data-mbr-line="N"` for the event currently being
    /// rendered, when the table has a line for it.
    ///
    /// [`Self::event_index`] is post-incremented by [`Self::next_event`], so the
    /// event in hand sits at `event_index - 1`. That off-by-one is hidden here
    /// rather than repeated at each of the eight call sites.
    fn write_block_line(&mut self) -> Result<(), W::Error> {
        match self.block_line_here() {
            Some(line) => self.write_line_attr(line),
            None => Ok(()),
        }
    }

    fn write_line_attr(&mut self, line: u32) -> Result<(), W::Error> {
        self.write(" data-mbr-line=\"")?;
        write!(&mut self.writer, "{}", line)?;
        self.write("\"")
    }

    /// The table's line for the event currently being rendered, advancing the
    /// cursor past everything before it (see [`Self::write_block_line`]).
    fn block_line_here(&mut self) -> Option<u32> {
        // `None` is unreachable: a tag is only written for an event already pulled.
        let index = self.event_index.checked_sub(1)?;
        // Advance the cursor past everything the writer has already gone by.
        while self
            .config
            .block_lines
            .get(self.block_line_next)
            .is_some_and(|entry| (entry.at as usize) < index)
        {
            self.block_line_next += 1;
        }
        self.config
            .block_lines
            .get(self.block_line_next)
            .filter(|entry| entry.at as usize == index)
            .map(|entry| entry.line)
    }

    /// Writes a new line.
    #[inline]
    fn write_newline(&mut self) -> Result<(), W::Error> {
        self.end_newline = true;
        self.writer.write_str("\n")
    }

    /// Writes a buffer, and tracks whether or not a newline was written.
    #[inline]
    fn write(&mut self, s: &str) -> Result<(), W::Error> {
        self.writer.write_str(s)?;

        if !s.is_empty() {
            self.end_newline = s.ends_with('\n');
        }
        Ok(())
    }

    /// MBR EXTENSION: Writes an `href`/`src` value, substituting
    /// [`BLOCKED_DESTINATION`] for schemes that can execute script.
    #[inline]
    fn write_destination(&mut self, dest: &str) -> Result<(), W::Error> {
        if is_blocked_destination(dest) {
            self.write(BLOCKED_DESTINATION)
        } else {
            escape_href(&mut self.writer, dest)
        }
    }

    /// MBR EXTENSION: opens a `<pre>`, carrying `data-mbr-line` when the feature
    /// is on. With it off this writes exactly `<pre>`, so the three code-block
    /// shapes stay byte-identical to what they were.
    /// Opens a fenced code block in `lang` (empty for none): the `<pre>` (or
    /// mermaid `<pre>`, or display-math `<div>`) and its `<code>`, setting
    /// `codeblock_state` to the closing markup when it is not
    /// `</code></pre>`.
    ///
    /// A data fence (`csv`, …; [`crate::tabular`]) writes nothing here: its
    /// text is buffered and the table written at the block's end
    /// ([`Self::write_data_fence`]).
    fn write_fenced_open(&mut self, lang: &str, info: &str) -> Result<(), W::Error> {
        if lang.is_empty() {
            self.write_pre_open()?;
            self.write("<code>")
        // MBR EXTENSION: a language a host claimed (crate::fences) is marked
        // for the host and gets no mermaid, math or highlighting of mbr's.
        } else if self.config.fences.is_claimed(lang) {
            self.write("<pre data-mbr-claimed=\"")?;
            escape_html(&mut self.writer, lang)?;
            self.write("\"")?;
            if self.emit_block_lines {
                self.write_block_line()?;
            }
            self.write("><code class=\"language-")?;
            escape_html(&mut self.writer, lang)?;
            self.write("\">")
        // MBR EXTENSION: data fences. Only the writer changes: the event
        // stream still holds a `CodeBlock`, so source lines, the task scanner
        // and the editor outline see an ordinary fence.
        } else if self.config.enable_data_fences
            && let Some(fence) = TabularFence::from_info(info)
        {
            let line = if self.emit_block_lines {
                self.block_line_here()
            } else {
                None
            };
            // Nothing to close but a collapsed fence's `</details>`.
            self.codeblock_state = Some("".into());
            self.data_fence = Some(DataFence {
                fence,
                lang: lang.to_owned(),
                line,
                body: String::new(),
            });
            Ok(())
        // MBR EXTENSION: Mermaid diagram support
        } else if self.config.enable_mermaid && lang == "mermaid" {
            self.codeblock_state = Some("</pre>".into());
            self.write("<pre class=\"mermaid\"")?;
            if self.emit_block_lines {
                self.write_block_line()?;
            }
            self.write(">")
        // MBR EXTENSION: fenced display math. The body arrives
        // as `Text` and is escaped by the `Text` arm like any
        // code block's, so only the wrapper differs.
        } else if self.config.enable_math_fences
            && let Some(class) = math_fence_class(lang)
        {
            self.codeblock_state = Some("</div>".into());
            self.write("<div class=\"")?;
            self.write(class)?;
            self.write("\"")?;
            if self.emit_block_lines {
                self.write_block_line()?;
            }
            self.write(">")
        } else {
            self.write_pre_open()?;
            self.write("<code class=\"language-")?;
            escape_html(&mut self.writer, lang)?;
            self.write("\">")
        }
    }

    /// Writes a data fence's table, or, when its body is not one (empty, or
    /// refused by the reader), the code block it would otherwise have been.
    fn write_data_fence(&mut self, data: DataFence) -> Result<(), W::Error> {
        match tabular::analyze(&data.body, data.fence) {
            Some(layout) => {
                tabular::write_table(&mut self.writer, &data.body, data.fence, &layout, data.line)?;
                self.end_newline = false;
                Ok(())
            }
            None => {
                self.write("<pre")?;
                if let Some(line) = data.line {
                    self.write_line_attr(line)?;
                }
                self.write("><code class=\"language-")?;
                escape_html(&mut self.writer, &data.lang)?;
                self.write("\">")?;
                escape_html_body_text(&mut self.writer, &data.body)?;
                self.write("</code></pre>")
            }
        }
    }

    fn write_pre_open(&mut self) -> Result<(), W::Error> {
        if self.emit_block_lines {
            self.write("<pre")?;
            self.write_block_line()?;
            self.write(">")
        } else {
            self.write("<pre>")
        }
    }

    /// The attributes of the `<section>` opening at `self.current_section`:
    /// its `--- {…}` attributes, plus its grid area in a grid layout.
    fn section_attr_string(&mut self) -> String {
        let attrs = self.config.section_attrs.get(&self.current_section);
        let Some(grid) = &self.config.grid else {
            return attrs.map(|a| a.to_html_attr_string()).unwrap_or_default();
        };
        let mut attrs = attrs.cloned().unwrap_or_default();
        if let Some(area) = grid
            .areas
            .area_for(self.current_section, &mut self.grid_next_area)
        {
            let declaration = format!("--mbr-grid-area: {area}");
            match attrs
                .attrs
                .iter_mut()
                .find(|(key, _)| key.eq_ignore_ascii_case("style"))
            {
                Some((_, Some(style))) => {
                    *style = format!("{}; {declaration}", style.trim_end().trim_end_matches(';'));
                }
                Some((_, style)) => *style = Some(declaration),
                None => attrs.attrs.push(("style".to_string(), Some(declaration))),
            }
        }
        attrs.to_html_attr_string()
    }

    fn run(mut self) -> Result<(), W::Error> {
        // MBR EXTENSION: a grid layout wraps the sections (crate::grid): an
        // outer element for the container query, the grid inside it.
        if self.config.enable_sections
            && let Some(grid) = &self.config.grid
        {
            let style = grid.container_style.clone();
            self.write(if grid.has_narrow {
                "<div class=\"mbr-grid-container\"><div class=\"mbr-grid mbr-grid-has-narrow\" style=\""
            } else {
                "<div class=\"mbr-grid-container\"><div class=\"mbr-grid\" style=\""
            })?;
            escape_html(&mut self.writer, &style)?;
            self.write("\">\n")?;
        }
        // MBR EXTENSION: Emit opening section tag with optional attrs
        if self.config.enable_sections {
            let attrs_str = self.section_attr_string();
            self.write(&format!("<section{}>\n", attrs_str))?;
            self.section_started = true;
        }

        // MBR EXTENSION: `next_event`, never `self.iter.next()` — see that
        // method for why the counter must see every consumed event.
        while let Some(event) = self.next_event() {
            match event {
                Start(tag) => {
                    self.start_tag(tag)?;
                }
                End(tag) => {
                    self.end_tag(tag)?;
                }
                Text(text) => {
                    if let Some(data) = self.data_fence.as_mut() {
                        data.body.push_str(&text);
                    } else if !self.in_non_writing_block {
                        escape_html_body_text(&mut self.writer, &text)?;
                        self.end_newline = text.ends_with('\n');
                    }
                }
                Code(text) => {
                    self.write("<code>")?;
                    escape_html_body_text(&mut self.writer, &text)?;
                    self.write("</code>")?;
                }
                InlineMath(text) => {
                    self.write(r#"<span class="math math-inline">"#)?;
                    escape_html(&mut self.writer, &text)?;
                    self.write("</span>")?;
                }
                DisplayMath(text) => {
                    self.write(r#"<span class="math math-display">"#)?;
                    escape_html(&mut self.writer, &text)?;
                    self.write("</span>")?;
                }
                Html(html) | InlineHtml(html) => {
                    self.write(&html)?;
                }
                SoftBreak => {
                    self.write_newline()?;
                }
                HardBreak => {
                    self.write("<br />\n")?;
                }
                // MBR EXTENSION: Section dividers with optional attrs
                Rule => {
                    // The section index advances for every rule, nested or not, so
                    // that it stays aligned with the attribute map that
                    // `markdown.rs` builds by counting `Event::Rule` the same way.
                    if self.config.enable_sections {
                        self.current_section += 1;
                    }

                    if self.config.enable_sections && self.container_depth == 0 {
                        let attrs_str = self.section_attr_string();
                        self.write(&format!("</section>\n<hr />\n<section{}>\n", attrs_str))?;
                    } else {
                        // Standard pulldown-cmark behavior. Also used for rules
                        // nested inside a blockquote/list/footnote: closing the
                        // section there would close outside the container and
                        // eject everything after the rule from it.
                        if self.end_newline {
                            self.write("<hr />\n")?;
                        } else {
                            self.write("\n<hr />\n")?;
                        }
                    }
                }
                FootnoteReference(name) => {
                    let len = self.numbers.len() + 1;
                    self.write("<sup class=\"footnote-reference\"><a href=\"#")?;
                    escape_html(&mut self.writer, &name)?;
                    self.write("\">")?;
                    let number = *self.numbers.entry(name).or_insert(len);
                    write!(&mut self.writer, "{}", number)?;
                    self.write("</a></sup>")?;
                }
                // MBR EXTENSION: the checkbox carries mbr's task classes so the
                // theme styles it the same way here as on the document render
                // path. It cannot carry a source line: this writer is handed an
                // event stream, not the markdown it came from.
                // `markdown::collect_events_and_headings` replaces the marker
                // with a line-numbered checkbox before the events ever reach
                // here, so in the application this arm only runs for callers of
                // `push_html_mbr` that skip that pass.
                TaskListMarker(checked) => {
                    let status = if checked {
                        TaskStatus::Done
                    } else {
                        TaskStatus::Open
                    };
                    self.write(&task_checkbox_html(status, None))?;
                    self.write("\n")?;
                }
            }
        }

        // MBR EXTENSION: Emit closing section tag
        if self.config.enable_sections && self.section_started {
            self.write("</section>\n")?;
        }
        if self.config.enable_sections && self.config.grid.is_some() {
            self.write("</div></div>\n")?;
        }

        Ok(())
    }

    /// Writes the start of an HTML tag.
    fn start_tag(&mut self, tag: Tag<'a>) -> Result<(), W::Error> {
        // MBR EXTENSION: Section wrapping - track open block containers.
        if is_block_container(&tag) {
            self.container_depth += 1;
        }
        match tag {
            Tag::HtmlBlock => Ok(()),
            // MBR EXTENSION: `data-mbr-line`. One of the eight tags in
            // `markdown::is_review_block_start`; keep the two sets in step.
            Tag::Paragraph => {
                if self.emit_block_lines {
                    self.write(if self.end_newline { "<p" } else { "\n<p" })?;
                    self.write_block_line()?;
                    self.write(">")
                } else if self.end_newline {
                    self.write("<p>")
                } else {
                    self.write("\n<p>")
                }
            }
            Tag::Heading {
                level,
                id,
                classes,
                attrs,
            } => {
                if self.end_newline {
                    self.write("<")?;
                } else {
                    self.write("\n<")?;
                }
                write!(&mut self.writer, "{}", level)?;
                // MBR EXTENSION: `data-mbr-line`, emitted after the level and
                // *before* the author's own id/classes/attrs. An HTML parser
                // keeps the FIRST occurrence of a duplicate attribute, so going
                // first is what makes ours authoritative against a heading
                // written as `## Title {data-mbr-line=99}`.
                if self.emit_block_lines {
                    self.write_block_line()?;
                }
                if let Some(id) = id {
                    self.write(" id=\"")?;
                    escape_html(&mut self.writer, &id)?;
                    self.write("\"")?;
                }
                let mut classes = classes.iter();
                if let Some(class) = classes.next() {
                    self.write(" class=\"")?;
                    escape_html(&mut self.writer, class)?;
                    for class in classes {
                        self.write(" ")?;
                        escape_html(&mut self.writer, class)?;
                    }
                    self.write("\"")?;
                }
                for (attr, value) in attrs {
                    self.write(" ")?;
                    escape_html(&mut self.writer, &attr)?;
                    if let Some(val) = value {
                        self.write("=\"")?;
                        escape_html(&mut self.writer, &val)?;
                        self.write("\"")?;
                    } else {
                        self.write("=\"\"")?;
                    }
                }
                self.write(">")
            }
            // MBR EXTENSION: `data-mbr-line` goes on the `<table>`, not on the
            // cells: every cell in a row shares one source line, so per-cell
            // attributes triple the byte cost of a table-heavy document to say
            // the same thing.
            //
            // MBR EXTENSION: every table is wrapped in `div.mbr-table-scroll`,
            // the horizontal scroll container theme.css styles, so a wide table
            // scrolls inside itself instead of widening the page on a phone. A
            // wrapper rather than `display: block` on the table, because WebKit
            // drops a block-displayed table's semantics for VoiceOver. The line
            // stays on the `<table>`: it is the block a review note anchors to.
            Tag::Table(alignments) => {
                self.table_alignments = alignments;
                self.write(TABLE_SCROLL_OPEN)?;
                if self.emit_block_lines {
                    self.write("<table")?;
                    self.write_block_line()?;
                    self.write(">")
                } else {
                    self.write("<table>")
                }
            }
            Tag::TableHead => {
                self.table_state = TableState::Head;
                self.table_cell_index = 0;
                self.write("<thead><tr>")
            }
            Tag::TableRow => {
                self.table_cell_index = 0;
                self.write("<tr>")
            }
            Tag::TableCell => {
                match self.table_state {
                    TableState::Head => {
                        self.write("<th")?;
                    }
                    TableState::Body => {
                        self.write("<td")?;
                    }
                }
                match self.table_alignments.get(self.table_cell_index) {
                    Some(&Alignment::Left) => self.write(" style=\"text-align: left\">"),
                    Some(&Alignment::Center) => self.write(" style=\"text-align: center\">"),
                    Some(&Alignment::Right) => self.write(" style=\"text-align: right\">"),
                    _ => self.write(">"),
                }
            }
            Tag::BlockQuote(kind) => {
                let class_str = match kind {
                    None => "",
                    Some(kind) => match kind {
                        BlockQuoteKind::Note => " class=\"markdown-alert-note\"",
                        BlockQuoteKind::Tip => " class=\"markdown-alert-tip\"",
                        BlockQuoteKind::Important => " class=\"markdown-alert-important\"",
                        BlockQuoteKind::Warning => " class=\"markdown-alert-warning\"",
                        BlockQuoteKind::Caution => " class=\"markdown-alert-caution\"",
                    },
                };
                // MBR EXTENSION: `data-mbr-line`.
                if self.emit_block_lines {
                    self.write(if self.end_newline {
                        "<blockquote"
                    } else {
                        "\n<blockquote"
                    })?;
                    self.write(class_str)?;
                    self.write_block_line()?;
                    self.write(">\n")
                } else if self.end_newline {
                    self.write(&format!("<blockquote{}>\n", class_str))
                } else {
                    self.write(&format!("\n<blockquote{}>\n", class_str))
                }
            }
            Tag::CodeBlock(info) => {
                if !self.end_newline {
                    self.write_newline()?;
                }
                self.codeblock_state = Some("</code></pre>".into());
                // MBR EXTENSION: `data-mbr-line` belongs on the `<pre>` in every
                // shape below — it is the element that stands for the block.
                match info {
                    CodeBlockKind::Fenced(info) => {
                        let lang = info.split(' ').next().unwrap_or_default();
                        // MBR EXTENSION: a collapsed fence (crate::fences) is
                        // the block below inside a closed `<details>`.
                        let collapsed = self
                            .config
                            .fences
                            .collapsed_summary(lang, self.config.note_type.as_deref())
                            .filter(|_| !lang.is_empty())
                            .map(str::to_owned);
                        if let Some(summary) = &collapsed {
                            self.write("<details class=\"mbr-fence-collapsed\"><summary>")?;
                            escape_html_body_text(&mut self.writer, summary)?;
                            self.write("</summary>")?;
                        }
                        self.write_fenced_open(lang, &info)?;
                        if collapsed.is_some() {
                            let closing = self
                                .codeblock_state
                                .take()
                                .map_or_else(|| "</code></pre>".to_string(), |c| c.to_string());
                            self.codeblock_state = Some(format!("{closing}</details>").into());
                        }
                        Ok(())
                    }
                    CodeBlockKind::Indented => {
                        self.write_pre_open()?;
                        self.write("<code>")
                    }
                }
            }
            Tag::List(Some(1)) => {
                if self.end_newline {
                    self.write("<ol>\n")
                } else {
                    self.write("\n<ol>\n")
                }
            }
            Tag::List(Some(start)) => {
                if self.end_newline {
                    self.write("<ol start=\"")?;
                } else {
                    self.write("\n<ol start=\"")?;
                }
                write!(&mut self.writer, "{}", start)?;
                self.write("\">\n")
            }
            Tag::List(None) => {
                if self.end_newline {
                    self.write("<ul>\n")
                } else {
                    self.write("\n<ul>\n")
                }
            }
            // MBR EXTENSION: `data-mbr-line` on the `<li>`, never on the
            // enclosing `<ul>`/`<ol>` — a list's own line always equals its
            // first item's, so an attribute there is pure duplication.
            Tag::Item => {
                if self.emit_block_lines {
                    self.write(if self.end_newline { "<li" } else { "\n<li" })?;
                    self.write_block_line()?;
                    self.write(">")
                } else if self.end_newline {
                    self.write("<li>")
                } else {
                    self.write("\n<li>")
                }
            }
            Tag::DefinitionList => {
                if self.end_newline {
                    self.write("<dl>\n")
                } else {
                    self.write("\n<dl>\n")
                }
            }
            Tag::DefinitionListTitle => {
                // MBR EXTENSION: definition lists render as an FAQ-style
                // disclosure list -- the `<dd>` answer is collapsed until its
                // `<dt>` question is activated. That behaviour is pure CSS (see
                // the "Definition Lists" section of `templates/theme.css`), and
                // pure CSS can only observe activation as `:focus`, which a
                // `<dt>` cannot receive unless it is made focusable. The
                // `tabindex` is therefore load-bearing, not decoration: drop it
                // and every answer becomes permanently unreachable.
                //
                // `data-mbr-line`: one of the tags in
                // `markdown::is_review_block_start`. Flashcard reviews address
                // a card by its term's source line, and a tight term has no
                // `<p>` that could carry the line instead.
                self.write(if self.end_newline { "<dt" } else { "\n<dt" })?;
                if self.emit_block_lines {
                    self.write_block_line()?;
                }
                self.write(" tabindex=\"0\">")
            }
            // MBR EXTENSION: `data-mbr-line`, for the same reason as `<dt>`.
            Tag::DefinitionListDefinition => {
                self.write(if self.end_newline { "<dd" } else { "\n<dd" })?;
                if self.emit_block_lines {
                    self.write_block_line()?;
                }
                self.write(">")
            }
            Tag::Subscript => self.write("<sub>"),
            Tag::Superscript => self.write("<sup>"),
            Tag::Emphasis => self.write("<em>"),
            Tag::Strong => self.write("<strong>"),
            Tag::Strikethrough => self.write("<del>"),
            Tag::Link {
                link_type: LinkType::Email,
                dest_url,
                title,
                id: _,
            } => {
                self.write("<a href=\"mailto:")?;
                escape_href(&mut self.writer, &dest_url)?;
                if !title.is_empty() {
                    self.write("\" title=\"")?;
                    escape_html(&mut self.writer, &title)?;
                }
                self.write("\">")
            }
            Tag::Link {
                link_type: _,
                dest_url,
                title,
                id: _,
            } => {
                self.write("<a href=\"")?;
                self.write_destination(&dest_url)?;
                if !title.is_empty() {
                    self.write("\" title=\"")?;
                    escape_html(&mut self.writer, &title)?;
                }
                self.write("\">")
            }
            Tag::Image {
                link_type: _,
                dest_url,
                title,
                id: _,
            } => {
                self.write("<img src=\"")?;
                self.write_destination(&dest_url)?;
                self.write("\" alt=\"")?;
                self.raw_text()?;
                if !title.is_empty() {
                    self.write("\" title=\"")?;
                    escape_html(&mut self.writer, &title)?;
                }
                // MBR EXTENSION: notes are often image-heavy; defer off-screen
                // requests and keep decoding off the main thread.
                self.write("\" loading=\"lazy\" decoding=\"async\" />")
            }
            Tag::FootnoteDefinition(name) => {
                if self.end_newline {
                    self.write("<div class=\"footnote-definition\" id=\"")?;
                } else {
                    self.write("\n<div class=\"footnote-definition\" id=\"")?;
                }
                escape_html(&mut self.writer, &name)?;
                self.write("\"><sup class=\"footnote-definition-label\">")?;
                let len = self.numbers.len() + 1;
                let number = *self.numbers.entry(name).or_insert(len);
                write!(&mut self.writer, "{}", number)?;
                self.write("</sup>")
            }
            Tag::MetadataBlock(_) => {
                self.in_non_writing_block = true;
                Ok(())
            }
        }
    }

    fn end_tag(&mut self, tag: TagEnd) -> Result<(), W::Error> {
        // MBR EXTENSION: Section wrapping - track open block containers.
        // `saturating_sub` keeps a malformed event stream from panicking.
        if is_block_container_end(&tag) {
            self.container_depth = self.container_depth.saturating_sub(1);
        }
        match tag {
            TagEnd::HtmlBlock => {}
            TagEnd::Paragraph => {
                self.write("</p>\n")?;
            }
            TagEnd::Heading(level) => {
                self.write("</")?;
                write!(&mut self.writer, "{}", level)?;
                self.write(">\n")?;
            }
            TagEnd::Table => {
                self.write("</tbody></table></div>\n")?;
            }
            TagEnd::TableHead => {
                self.write("</tr></thead><tbody>\n")?;
                self.table_state = TableState::Body;
            }
            TagEnd::TableRow => {
                self.write("</tr>\n")?;
            }
            TagEnd::TableCell => {
                match self.table_state {
                    TableState::Head => {
                        self.write("</th>")?;
                    }
                    TableState::Body => {
                        self.write("</td>")?;
                    }
                }
                self.table_cell_index += 1;
            }
            TagEnd::BlockQuote(_) => {
                self.write("</blockquote>\n")?;
            }
            TagEnd::CodeBlock => {
                if let Some(data) = self.data_fence.take() {
                    self.write_data_fence(data)?;
                }
                match self.codeblock_state.take() {
                    Some(closing) => self.write(closing.as_ref())?,
                    None => self.write("</code></pre>")?,
                }
                self.write("\n")?;
            }
            TagEnd::List(true) => {
                self.write("</ol>\n")?;
            }
            TagEnd::List(false) => {
                self.write("</ul>\n")?;
            }
            TagEnd::Item => {
                self.write("</li>\n")?;
            }
            TagEnd::DefinitionList => {
                self.write("</dl>\n")?;
            }
            TagEnd::DefinitionListTitle => {
                self.write("</dt>\n")?;
            }
            TagEnd::DefinitionListDefinition => {
                self.write("</dd>\n")?;
            }
            TagEnd::Emphasis => {
                self.write("</em>")?;
            }
            TagEnd::Superscript => {
                self.write("</sup>")?;
            }
            TagEnd::Subscript => {
                self.write("</sub>")?;
            }
            TagEnd::Strong => {
                self.write("</strong>")?;
            }
            TagEnd::Strikethrough => {
                self.write("</del>")?;
            }
            TagEnd::Link => {
                self.write("</a>")?;
            }
            TagEnd::Image => (), // shouldn't happen, handled in start
            TagEnd::FootnoteDefinition => {
                self.write("</div>\n")?;
            }
            TagEnd::MetadataBlock(_) => {
                self.in_non_writing_block = false;
            }
        }
        Ok(())
    }

    // run raw text, consuming end tag
    fn raw_text(&mut self) -> Result<(), W::Error> {
        let mut nest = 0;
        // MBR EXTENSION: this is the second of the writer's two event loops, and
        // the reason `next_event` exists. Consuming an image's inner events
        // without counting them would shift every later `data-mbr-line` by the
        // size of the alt text.
        while let Some(event) = self.next_event() {
            match event {
                Start(_) => nest += 1,
                End(_) => {
                    if nest == 0 {
                        break;
                    }
                    nest -= 1;
                }
                Html(_) => {}
                InlineHtml(text) | Code(text) | Text(text) => {
                    // Don't use escape_html_body_text here.
                    // The output of this function is used in the `alt` attribute.
                    escape_html(&mut self.writer, &text)?;
                    self.end_newline = text.ends_with('\n');
                }
                InlineMath(text) => {
                    self.write("$")?;
                    escape_html(&mut self.writer, &text)?;
                    self.write("$")?;
                }
                DisplayMath(text) => {
                    self.write("$$")?;
                    escape_html(&mut self.writer, &text)?;
                    self.write("$$")?;
                }
                SoftBreak | HardBreak | Rule => {
                    self.write(" ")?;
                }
                FootnoteReference(name) => {
                    let len = self.numbers.len() + 1;
                    let number = *self.numbers.entry(name).or_insert(len);
                    write!(&mut self.writer, "[{}]", number)?;
                }
                TaskListMarker(true) => self.write("[x]")?,
                TaskListMarker(false) => self.write("[ ]")?,
            }
        }
        Ok(())
    }
}

/// Iterate over an `Iterator` of `Event`s, generate HTML for each `Event`, and
/// push it to a `String`.
///
/// # Examples
///
/// ```
/// use pulldown_cmark::{html, Parser};
///
/// let markdown_str = r#"
/// hello
/// =====
///
/// * alpha
/// * beta
/// "#;
/// let parser = Parser::new(markdown_str);
///
/// let mut html_buf = String::new();
/// html::push_html(&mut html_buf, parser);
///
/// assert_eq!(html_buf, r#"<h1>hello</h1>
/// <ul>
/// <li>alpha</li>
/// <li>beta</li>
/// </ul>
/// "#);
/// ```
pub fn push_html<'a, I>(s: &mut String, iter: I)
where
    I: Iterator<Item = Event<'a>>,
{
    write_html_fmt(s, iter).expect("writing to a String cannot fail")
}

/// Iterate over an `Iterator` of `Event`s, generate HTML for each `Event`, and
/// write it out to an I/O stream.
///
/// **Note**: using this function with an unbuffered writer like a file or socket
/// will result in poor performance. Wrap these in a
/// [`BufWriter`](https://doc.rust-lang.org/std/io/struct.BufWriter.html) to
/// prevent unnecessary slowdowns.
///
/// # Examples
///
/// ```
/// use pulldown_cmark::{html, Parser};
/// use std::io::Cursor;
///
/// let markdown_str = r#"
/// hello
/// =====
///
/// * alpha
/// * beta
/// "#;
/// let mut bytes = Vec::new();
/// let parser = Parser::new(markdown_str);
///
/// html::write_html_io(Cursor::new(&mut bytes), parser);
///
/// assert_eq!(&String::from_utf8_lossy(&bytes)[..], r#"<h1>hello</h1>
/// <ul>
/// <li>alpha</li>
/// <li>beta</li>
/// </ul>
/// "#);
/// ```
pub fn write_html_io<'a, I, W>(writer: W, iter: I) -> std::io::Result<()>
where
    I: Iterator<Item = Event<'a>>,
    W: std::io::Write,
{
    HtmlWriter::new(iter, IoWriter(writer)).run()
}

/// Iterate over an `Iterator` of `Event`s, generate HTML for each `Event`, and
/// write it into Unicode-accepting buffer or stream.
///
/// # Examples
///
/// ```
/// use pulldown_cmark::{html, Parser};
///
/// let markdown_str = r#"
/// hello
/// =====
///
/// * alpha
/// * beta
/// "#;
/// let mut buf = String::new();
/// let parser = Parser::new(markdown_str);
///
/// html::write_html_fmt(&mut buf, parser);
///
/// assert_eq!(buf, r#"<h1>hello</h1>
/// <ul>
/// <li>alpha</li>
/// <li>beta</li>
/// </ul>
/// "#);
/// ```
pub fn write_html_fmt<'a, I, W>(writer: W, iter: I) -> core::fmt::Result
where
    I: Iterator<Item = Event<'a>>,
    W: core::fmt::Write,
{
    HtmlWriter::new(iter, FmtWriter(writer)).run()
}

// ============================================================================
// MBR EXTENSION: Public API
// ============================================================================

/// Push HTML with MBR extensions enabled (sections and mermaid support).
///
/// This is the primary function for MBR's markdown rendering. It wraps content
/// in `<section>` tags with `<hr>` as dividers, and renders mermaid code blocks
/// as `<pre class="mermaid">`.
///
/// # Example
///
/// ```rust,ignore
/// use mbr_core::html::push_html_mbr;
/// use pulldown_cmark::Parser;
///
/// let markdown = "First section\n\n---\n\nSecond section";
/// let parser = Parser::new(markdown);
/// let mut html = String::new();
/// push_html_mbr(&mut html, parser);
///
/// // Output:
/// // <section>
/// // <p>First section</p>
/// // </section>
/// // <hr />
/// // <section>
/// // <p>Second section</p>
/// // </section>
/// ```
pub fn push_html_mbr<'a, I>(s: &mut String, iter: I)
where
    I: Iterator<Item = Event<'a>>,
{
    write_html_fmt_with_config(s, iter, HtmlConfig::mbr_defaults())
        .expect("writing to a String cannot fail")
}

/// Push HTML with MBR extensions and section attributes.
///
/// Like [`push_html_mbr`] but with pre-parsed section attributes. Attributes
/// are applied to `<section>` tags based on their index (0-based).
///
/// # Example
///
/// ```rust,ignore
/// use mbr_core::html::push_html_mbr_with_attrs;
/// use mbr_core::attrs::ParsedAttrs;
/// use pulldown_cmark::Parser;
/// use std::collections::HashMap;
///
/// let markdown = "First section\n\n---\n\nSecond section";
/// let parser = Parser::new(markdown);
///
/// let mut section_attrs = HashMap::new();
/// section_attrs.insert(1, ParsedAttrs::parse("{#intro .highlight}").unwrap());
///
/// let mut html = String::new();
/// push_html_mbr_with_attrs(&mut html, parser, section_attrs);
///
/// // Output includes: <section id="intro" class="highlight">
/// ```
pub fn push_html_mbr_with_attrs<'a, I>(
    s: &mut String,
    iter: I,
    section_attrs: HashMap<usize, ParsedAttrs>,
) where
    I: Iterator<Item = Event<'a>>,
{
    write_html_fmt_with_config(s, iter, HtmlConfig::mbr_with_section_attrs(section_attrs))
        .expect("writing to a String cannot fail")
}

/// Push HTML with explicit configuration.
///
/// Allows fine-grained control over which MBR extensions are enabled.
///
/// # Example
///
/// ```rust,ignore
/// use mbr_core::html::{push_html_with_config, HtmlConfig};
/// use pulldown_cmark::Parser;
///
/// let config = HtmlConfig {
///     enable_sections: true,
///     enable_mermaid: false,
///     ..Default::default()
/// };
///
/// let markdown = "Hello world";
/// let parser = Parser::new(markdown);
/// let mut html = String::new();
/// push_html_with_config(&mut html, parser, config);
/// ```
pub fn push_html_with_config<'a, I>(s: &mut String, iter: I, config: HtmlConfig)
where
    I: Iterator<Item = Event<'a>>,
{
    write_html_fmt_with_config(s, iter, config).expect("writing to a String cannot fail")
}

/// Internal: write HTML with explicit configuration.
fn write_html_fmt_with_config<'a, I, W>(writer: W, iter: I, config: HtmlConfig) -> core::fmt::Result
where
    I: Iterator<Item = Event<'a>>,
    W: core::fmt::Write,
{
    HtmlWriter::new_with_config(iter, FmtWriter(writer), config).run()
}

#[cfg(test)]
mod tests {
    use super::*;
    use pulldown_cmark::{Options, Parser};

    /// Helper to render markdown with custom config
    fn render_with_config(markdown: &str, config: HtmlConfig) -> String {
        let parser = Parser::new(markdown);
        let mut html = String::new();
        push_html_with_config(&mut html, parser, config);
        html
    }

    // ---- task markup ---------------------------------------------------------

    #[test]
    fn task_checkbox_carries_its_line_when_one_is_known() {
        assert_eq!(
            task_checkbox_html(TaskStatus::Open, Some(42)),
            concat!(
                r#"<input type="checkbox" class="mbr-task-check" id="mbr-task-42" "#,
                r#"data-mbr-task-line="42" data-mbr-task-status="open" disabled>"#
            )
        );
        assert_eq!(
            task_checkbox_html(TaskStatus::Done, Some(1)),
            concat!(
                r#"<input type="checkbox" class="mbr-task-check" id="mbr-task-1" "#,
                r#"data-mbr-task-line="1" data-mbr-task-status="done" checked disabled>"#
            )
        );
    }

    #[test]
    fn task_checkbox_without_a_line_omits_the_anchor() {
        let html = task_checkbox_html(TaskStatus::Canceled, None);
        assert_eq!(
            html,
            r#"<input type="checkbox" class="mbr-task-check" data-mbr-task-status="canceled" disabled>"#
        );
        assert!(!html.contains("id="));
    }

    #[test]
    fn every_task_checkbox_is_inert() {
        for status in [TaskStatus::Open, TaskStatus::Done, TaskStatus::Canceled] {
            for line in [None, Some(7)] {
                assert!(
                    task_checkbox_html(status, line).ends_with(" disabled>"),
                    "{status:?} {line:?}"
                );
            }
        }
    }

    #[test]
    fn a_task_with_no_annotations_renders_no_chips() {
        assert_eq!(task_annotations_html(&Annotations::default()), "");
    }

    #[test]
    fn annotation_chips_render_in_a_fixed_order() {
        let annotations = Annotations {
            priority: TaskPriority::Urgent,
            tags: vec!["work".to_string(), "ops".to_string()],
            due: Some(jiff::civil::date(2026, 8, 5).at(15, 0, 0, 0)),
            due_has_time: true,
            scheduled: Some(jiff::civil::date(2026, 8, 3).at(9, 30, 0, 0)),
            scheduled_has_time: true,
            done: Some(jiff::civil::date(2026, 8, 4).at(0, 0, 0, 0)),
            done_has_time: false,
            canceled_on: Some(jiff::civil::date(2026, 8, 6)),
            moved_to: Some(jiff::civil::date(2026, 9, 1)),
        };
        assert_eq!(
            task_annotations_html(&annotations),
            concat!(
                r#" <span class="mbr-task-pri mbr-task-pri-urgent" role="img" "#,
                r#"aria-label="Urgent priority" title="Urgent priority"></span>"#,
                r#" <span class="mbr-task-tag">#work</span>"#,
                r#" <span class="mbr-task-tag">#ops</span>"#,
                r#" <time class="mbr-task-due" datetime="2026-08-05T15:00">Aug 5, 3:00 PM</time>"#,
                r#" <time class="mbr-task-scheduled" datetime="2026-08-03T09:30">Aug 3, 9:30 AM</time>"#,
                r#" <time class="mbr-task-completed" datetime="2026-08-04">Aug 4</time>"#,
                r#" <time class="mbr-task-canceled-on" datetime="2026-08-06">Aug 6</time>"#,
                r#" <time class="mbr-task-moved" datetime="2026-09-01">Sep 1</time>"#
            )
        );
    }

    #[test]
    fn a_high_priority_dot_is_labelled_differently_from_an_urgent_one() {
        let high = task_annotations_html(&Annotations {
            priority: TaskPriority::High,
            ..Annotations::default()
        });
        assert!(high.contains("mbr-task-pri-high"), "{high}");
        assert!(high.contains(r#"aria-label="High priority""#), "{high}");
        assert!(!high.contains("mbr-task-pri-urgent"), "{high}");
    }

    /// The tag grammar cannot produce these today; the escape is there so a
    /// later widening of it does not silently become an injection.
    #[test]
    fn tag_chips_are_html_escaped() {
        let html = task_annotations_html(&Annotations {
            tags: vec!["<script>".to_string()],
            ..Annotations::default()
        });
        assert!(html.contains("&lt;script&gt;"), "{html}");
        assert!(!html.contains("<script>"), "{html}");
    }

    #[test]
    fn only_a_canceled_task_gets_the_canceled_text_class() {
        assert!(task_text_open(TaskStatus::Canceled).contains("mbr-task-canceled"));
        for status in [TaskStatus::Open, TaskStatus::Done] {
            assert_eq!(task_text_open(status), r#"<span class="mbr-task-text">"#);
        }
    }

    /// Renders with the same options the application uses (`Options::all()`),
    /// which is what enables tables, footnotes, task lists and math.
    fn render_mbr(markdown: &str) -> String {
        let parser = Parser::new_ext(markdown, Options::all());
        let mut html = String::new();
        push_html_mbr(&mut html, parser);
        html
    }

    /// Returns the slice strictly between the first `open` tag and the first
    /// `close` tag that follows it.
    ///
    /// Substring *counts* of `<section>`/`</section>` stay balanced even when the
    /// tags are mis-nested, so container nesting has to be inspected directly.
    fn between<'a>(html: &'a str, open: &str, close: &str) -> &'a str {
        let start = html
            .find(open)
            .unwrap_or_else(|| panic!("expected {open} in output:\n{html}"))
            + open.len();
        let end = html[start..]
            .find(close)
            .unwrap_or_else(|| panic!("expected {close} after {open} in output:\n{html}"))
            + start;
        &html[start..end]
    }

    #[test]
    fn test_sections_disabled() {
        // With enable_sections: false, no section wrappers should be added
        let config = HtmlConfig {
            enable_sections: false,
            enable_mermaid: false,
            enable_math_fences: false,
            enable_data_fences: false,
            section_attrs: HashMap::new(),
            block_lines: Vec::new(),
            fences: FenceRules::NONE,
            note_type: None,
            grid: None,
        };
        let html = render_with_config("Hello\n\n---\n\nWorld", config);

        // Should NOT have section tags
        assert!(
            !html.contains("<section"),
            "Sections disabled should not produce section tags. Got: {}",
            html
        );
        // Should still have hr
        assert!(
            html.contains("<hr />"),
            "Should still have hr divider. Got: {}",
            html
        );
    }

    #[test]
    fn test_sections_enabled_default() {
        // With mbr_defaults, sections should be enabled
        let config = HtmlConfig::mbr_defaults();
        let html = render_with_config("Hello\n\n---\n\nWorld", config);

        // Should have section tags
        assert!(
            html.contains("<section>"),
            "Sections enabled should produce section tags. Got: {}",
            html
        );
    }

    #[test]
    fn test_sections_with_attrs() {
        // Section attrs should be applied to the corresponding section
        let mut section_attrs = HashMap::new();
        section_attrs.insert(
            1,
            ParsedAttrs {
                id: Some("second".to_string()),
                classes: vec!["highlight".to_string()],
                attrs: vec![],
            },
        );
        let config = HtmlConfig::mbr_with_section_attrs(section_attrs);
        let html = render_with_config("First\n\n---\n\nSecond", config);

        // Second section should have the attrs
        assert!(
            html.contains(r#"id="second""#),
            "Section should have id. Got: {}",
            html
        );
        assert!(
            html.contains(r#"class="highlight""#),
            "Section should have class. Got: {}",
            html
        );
    }

    #[test]
    fn test_mermaid_disabled() {
        // With enable_mermaid: false, mermaid blocks render as normal code
        let config = HtmlConfig {
            enable_sections: false,
            enable_mermaid: false,
            enable_math_fences: false,
            enable_data_fences: false,
            section_attrs: HashMap::new(),
            block_lines: Vec::new(),
            fences: FenceRules::NONE,
            note_type: None,
            grid: None,
        };
        let html = render_with_config("```mermaid\ngraph TD\n```", config);

        // Should have standard code block structure
        assert!(
            html.contains("<pre><code"),
            "Mermaid disabled should use standard code. Got: {}",
            html
        );
    }

    #[test]
    fn test_mermaid_enabled() {
        // With enable_mermaid: true, mermaid blocks render as <pre class="mermaid">
        let config = HtmlConfig {
            enable_sections: false,
            enable_mermaid: true,
            enable_math_fences: true,
            enable_data_fences: true,
            section_attrs: HashMap::new(),
            block_lines: Vec::new(),
            fences: FenceRules::NONE,
            note_type: None,
            grid: None,
        };
        let html = render_with_config("```mermaid\ngraph TD\n```", config);

        // Should have mermaid-specific structure
        assert!(
            html.contains(r#"<pre class="mermaid">"#),
            "Mermaid enabled should use mermaid class. Got: {}",
            html
        );
        // Should NOT have <code> wrapper
        assert!(
            !html.contains("<code"),
            "Mermaid should not have code wrapper. Got: {}",
            html
        );
    }

    // ---- math fences -----------------------------------------------------

    fn fence_config(claimed: &[&str], note_type: Option<&str>) -> HtmlConfig {
        let claimed: Vec<String> = claimed.iter().map(|c| c.to_string()).collect();
        HtmlConfig {
            fences: FenceRules::new(&claimed, &crate::fences::default_collapsed_fences()),
            note_type: note_type.map(str::to_string),
            ..HtmlConfig::mbr_defaults()
        }
    }

    #[test]
    fn a_claimed_language_is_marked_for_the_host() {
        let html = render_with_config(
            "```ledgeline-report {id=a}\nbalance\n```\n",
            fence_config(&["ledgeline-report"], None),
        );
        assert!(
            html.contains(
                "<pre data-mbr-claimed=\"ledgeline-report\"><code class=\"language-ledgeline-report\">balance\n</code></pre>"
            ),
            "{html}"
        );
        // Unclaimed languages are as before.
        let html = render_with_config(
            "```rust\nfn x() {}\n```\n",
            fence_config(&["ledgeline-report"], None),
        );
        assert!(
            html.contains("<pre><code class=\"language-rust\">"),
            "{html}"
        );
    }

    #[test]
    fn a_claimed_language_is_never_mermaid_or_math() {
        for lang in ["mermaid", "math"] {
            let html =
                render_with_config(&format!("```{lang}\nx\n```\n"), fence_config(&[lang], None));
            assert!(
                html.contains(&format!("<pre data-mbr-claimed=\"{lang}\"><code class=\"language-{lang}\">x\n</code></pre>")),
                "{html}"
            );
        }
    }

    #[test]
    fn a_claimed_language_keeps_its_source_line() {
        let events: Vec<Event<'_>> =
            Parser::new_ext("```chart\nx\n```\n", Options::empty()).collect();
        let config = HtmlConfig {
            block_lines: vec![BlockLine { at: 0, line: 3 }],
            ..fence_config(&["chart"], None)
        };
        let mut html = String::new();
        push_html_with_config(&mut html, events.into_iter(), config);
        assert!(
            html.contains("<pre data-mbr-claimed=\"chart\" data-mbr-line=\"3\"><code class=\"language-chart\">"),
            "{html}"
        );
    }

    #[test]
    fn a_report_fence_on_a_report_note_is_collapsed_and_what_follows_is_not() {
        let source = "```ledgeline-report\nbalance\n```\n\nSnapshot ![chart](c.svg)\n";
        let html = render_with_config(source, fence_config(&[], Some("report")));
        assert!(
            html.contains(
                "<details class=\"mbr-fence-collapsed\"><summary>Show query</summary><pre><code class=\"language-ledgeline-report\">balance\n</code></pre></details>\n"
            ),
            "{html}"
        );
        let after = &html[html.find("</details>").unwrap()..];
        assert!(
            after.contains("<p>Snapshot <img"),
            "the snapshot follows, open: {html}"
        );
        assert_eq!(html.matches("<details").count(), 1);
    }

    #[test]
    fn a_claimed_collapsed_fence_is_claimed_inside_the_details() {
        let html = render_with_config(
            "```ledgeline-report\nbalance\n```\n",
            fence_config(&["ledgeline-report"], Some("report")),
        );
        assert!(
            html.contains(
                "<details class=\"mbr-fence-collapsed\"><summary>Show query</summary><pre data-mbr-claimed=\"ledgeline-report\"><code class=\"language-ledgeline-report\">balance\n</code></pre></details>"
            ),
            "{html}"
        );
    }

    #[test]
    fn a_report_fence_elsewhere_is_open() {
        for note_type in [None, Some("note")] {
            let html = render_with_config(
                "```ledgeline-report\nbalance\n```\n",
                fence_config(&[], note_type),
            );
            assert!(!html.contains("<details"), "{note_type:?}: {html}");
        }
        let html = render_with_config("```\nplain\n```\n", fence_config(&[], Some("report")));
        assert!(!html.contains("<details"), "{html}");
    }

    #[test]
    fn a_collapsed_mermaid_fence_closes_both_elements() {
        let config = HtmlConfig {
            fences: FenceRules::new(
                &[],
                &[crate::fences::CollapsedFence {
                    language: "mermaid".to_string(),
                    note_types: vec![],
                    summary: Some("Diagram <source>".to_string()),
                }],
            ),
            ..HtmlConfig::mbr_defaults()
        };
        let html = render_with_config("```mermaid\ngraph TD\n```\n", config);
        assert!(
            html.contains("<details class=\"mbr-fence-collapsed\"><summary>Diagram &lt;source&gt;</summary><pre class=\"mermaid\">graph TD\n</pre></details>"),
            "{html}"
        );
    }

    fn math_fences_config(enable_math_fences: bool) -> HtmlConfig {
        HtmlConfig {
            enable_math_fences,
            ..HtmlConfig::default()
        }
    }

    fn render_math_fence(lang: &str, body: &str) -> String {
        render_with_config(
            &format!("```{lang}\n{body}\n```\n"),
            math_fences_config(true),
        )
    }

    #[test]
    fn math_fences_render_as_display_math_divs() {
        for lang in ["latex", "katex", "math"] {
            assert_eq!(
                render_math_fence(lang, "x^2"),
                "<div class=\"math math-display\">x^2\n</div>\n",
                "{lang}"
            );
        }
        assert_eq!(
            render_math_fence("asciimath", "x^2"),
            "<div class=\"math math-display math-asciimath\">x^2\n</div>\n"
        );
    }

    #[test]
    fn math_fence_language_is_ascii_case_insensitive_first_word() {
        assert!(
            render_math_fence("LaTeX", "x").starts_with("<div class=\"math math-display\">"),
            "LaTeX"
        );
        assert!(
            render_math_fence("AsciiMath", "x").contains("math-asciimath"),
            "AsciiMath"
        );
        // Only the first word of the info string names the language.
        assert!(
            render_math_fence("math title=\"Euler\"", "x").starts_with("<div class=\"math"),
            "info string with attributes"
        );
    }

    #[test]
    fn non_math_fences_stay_code() {
        for lang in ["tex", "latexx", "mathematica", "ascii", "plaintex"] {
            let html = render_math_fence(lang, "x");
            assert!(
                html.starts_with(&format!("<pre><code class=\"language-{lang}\">")),
                "{lang}: {html}"
            );
            assert!(!html.contains("math-display"), "{lang}: {html}");
        }
        assert_eq!(math_fence_class("tex"), None);
        assert_eq!(math_fence_class(""), None);
    }

    #[test]
    fn math_fence_body_is_escaped_and_has_no_code_element() {
        let html = render_math_fence("latex", "a < b & c > d </div><script>");
        assert_eq!(
            html,
            "<div class=\"math math-display\">a &lt; b &amp; c &gt; d &lt;/div&gt;&lt;script&gt;\n</div>\n"
        );
        assert!(!html.contains("<code"), "{html}");
    }

    #[test]
    fn math_fences_disabled_fall_back_to_code_blocks() {
        let html = render_with_config("```latex\nx^2\n```\n", math_fences_config(false));
        assert_eq!(
            html,
            "<pre><code class=\"language-latex\">x^2\n</code></pre>\n"
        );
        let html = render_with_config("```asciimath\nx^2\n```\n", math_fences_config(false));
        assert_eq!(
            html,
            "<pre><code class=\"language-asciimath\">x^2\n</code></pre>\n"
        );
    }

    /// The reason the fence exists: inside `$$ … $$` a blank line or a line
    /// starting `- ` ends the paragraph and tears the math apart. A fence's
    /// body is verbatim.
    #[test]
    fn math_fence_body_keeps_blank_lines_and_list_markers() {
        let body = "\\begin{aligned}\na &= b \\\\\n- c &= d\n\n> e\n# f\n\\end{aligned}";
        let html = render_with_config(&format!("```math\n{body}\n```\n"), math_fences_config(true));
        assert_eq!(
            html,
            "<div class=\"math math-display\">\\begin{aligned}\na &amp;= b \\\\\n- c &amp;= d\n\n&gt; e\n# f\n\\end{aligned}\n</div>\n"
        );
        assert!(!html.contains("<ul>") && !html.contains("<p>"), "{html}");
    }

    #[test]
    fn math_fence_in_a_list_item_closes_its_div() {
        let html = render_with_config(
            "- item\n\n  ```latex\n  x\n  ```\n- next\n",
            math_fences_config(true),
        );
        assert!(
            html.contains("<div class=\"math math-display\">x\n</div>\n</li>"),
            "{html}"
        );
    }

    // ------------------------------------------------------------------
    // Section wrapping must not tear open block containers
    // ------------------------------------------------------------------

    #[test]
    fn test_rule_inside_blockquote_does_not_close_section() {
        let html = render_mbr("> before\n>\n> ---\n>\n> after");
        let inside = between(&html, "<blockquote>", "</blockquote>");

        assert!(
            !inside.contains("</section>"),
            "A rule inside a blockquote must not close the surrounding section \
             (the browser would hoist everything after it out of the quote). Got: {html}"
        );
        assert!(
            !inside.contains("<section"),
            "A rule inside a blockquote must not open a section. Got: {html}"
        );
        assert!(
            inside.contains("<hr />"),
            "The rule should still render as a plain <hr />. Got: {html}"
        );
        assert!(
            inside.contains("after"),
            "Content after the rule must stay inside the blockquote. Got: {html}"
        );
    }

    #[test]
    fn test_rule_inside_list_item_does_not_close_section() {
        let html = render_mbr("- a\n\n  ---\n\n- b");
        let inside = between(&html, "<li>", "</li>");

        assert!(
            !inside.contains("</section>"),
            "A rule inside a list item must not close the surrounding section. Got: {html}"
        );
        assert!(
            !inside.contains("<section"),
            "A rule inside a list item must not open a section. Got: {html}"
        );
        assert!(
            inside.contains("<hr />"),
            "The rule should still render as a plain <hr />. Got: {html}"
        );
        // The <ul> must also survive intact.
        let list = between(&html, "<ul>", "</ul>");
        assert!(
            !list.contains("section"),
            "The list must not be split by a section boundary. Got: {html}"
        );
    }

    #[test]
    fn test_rule_inside_definition_list_does_not_close_section() {
        let html = render_mbr("Term\n\n: def\n\n  ---\n\n  more\n");
        let inside = between(&html, "<dd>", "</dd>");

        assert!(
            !inside.contains("</section>"),
            "A rule inside a definition must not close the surrounding section. Got: {html}"
        );
        assert!(
            inside.contains("more"),
            "Content after the rule must stay inside the definition. Got: {html}"
        );
    }

    /// `templates/theme.css` renders definition lists as an FAQ-style
    /// disclosure list keyed off `dt:focus`, and only a focusable element can
    /// match `:focus`. Without `tabindex` on every `<dt>` there is no pure-CSS
    /// way to open a `<dd>`, so the answers would be permanently hidden.
    #[test]
    fn test_definition_list_titles_are_focusable() {
        let html = render_mbr("Tight\n: answer\n\nLoose\n\n: first para\n\n  second para\n");

        assert!(
            html.contains("<dl>"),
            "definition lists must still open a <dl>. Got: {html}"
        );
        assert!(
            html.contains("<dd>"),
            "definitions must still render as <dd>. Got: {html}"
        );
        assert_eq!(
            html.matches("<dt tabindex=\"0\">").count(),
            2,
            "every <dt> must be focusable so the CSS disclosure can open its \
             <dd>. Got: {html}"
        );
        assert!(
            !html.contains("<dt>"),
            "no <dt> may be emitted without tabindex -- its answer would be \
             unreachable. Got: {html}"
        );
    }

    /// The two `<dd>` body shapes the disclosure CSS has to collapse. A tight
    /// definition holds bare inline text; a loose one gets its body wrapped in
    /// `<p>`, whose margins would escape a zero-height box if the CSS did not
    /// establish a block formatting context. Pinned here so a parser upgrade
    /// that changes either shape shows up as a test failure rather than as a
    /// silently broken collapse.
    #[test]
    fn test_definition_bodies_are_tight_or_paragraph_wrapped() {
        let tight = render_mbr("Term\n: answer\n");
        assert!(
            tight.contains("<dd>answer</dd>"),
            "a tight definition should hold bare inline text. Got: {tight}"
        );

        let loose = render_mbr("Term\n\n: answer\n");
        assert!(
            loose.contains("<dd>\n<p>answer</p>\n</dd>"),
            "a loose definition should wrap its body in <p>. Got: {loose}"
        );
    }

    /// One question can own several answers. The CSS opens them with `dt:focus
    /// ~ dd` rather than `+ dd` precisely because of this shape -- with the
    /// adjacent combinator the second `<dd>` would stay `visibility: hidden`,
    /// which also makes it untabbable, so its content would be unreachable.
    #[test]
    fn test_one_title_can_own_several_definitions() {
        let html = render_mbr("Term\n: first\n: second\n");

        assert_eq!(
            html.matches("<dt tabindex=\"0\">").count(),
            1,
            "expected a single term. Got: {html}"
        );
        assert_eq!(
            html.matches("<dd>").count(),
            2,
            "expected the term to own two sibling <dd>s. Got: {html}"
        );
    }

    #[test]
    fn test_top_level_rule_still_splits_sections() {
        let html = render_mbr("Hello\n\n---\n\nWorld");

        assert!(
            html.contains("</section>\n<hr />\n<section>"),
            "A top-level rule must still split sections. Got: {html}"
        );
    }

    #[test]
    fn test_nested_rule_does_not_shift_section_attr_indices() {
        // markdown.rs numbers sections by counting every Event::Rule, nested or
        // not, so html.rs must advance its index for the nested rule too or the
        // attrs land on the wrong section.
        let mut section_attrs = HashMap::new();
        section_attrs.insert(
            2,
            ParsedAttrs {
                id: Some("third".to_string()),
                classes: vec![],
                attrs: vec![],
            },
        );
        let config = HtmlConfig::mbr_with_section_attrs(section_attrs);
        let parser = Parser::new_ext("> ---\n\n---\n\ntail", Options::all());
        let mut html = String::new();
        push_html_with_config(&mut html, parser, config);

        assert!(
            html.contains(r#"<section id="third">"#),
            "Section index must count the nested rule. Got: {html}"
        );
    }

    // ------------------------------------------------------------------
    // Script-capable destinations are neutralized
    // ------------------------------------------------------------------

    #[test]
    fn test_javascript_link_destination_is_neutralized() {
        let html = render_mbr("[click me](javascript:alert(1))");

        assert!(
            !html.contains("javascript:"),
            "javascript: href must not survive. Got: {html}"
        );
        assert!(
            html.contains(r#"<a href="about:blank#blocked">"#),
            "Blocked link should get an inert href. Got: {html}"
        );
        assert!(
            html.contains("click me"),
            "Link text must be preserved. Got: {html}"
        );
    }

    #[test]
    fn test_javascript_scheme_obfuscation_is_neutralized() {
        // Browsers strip leading control characters/spaces and every embedded
        // tab/newline/CR before resolving the URL, so these all still navigate.
        for dest in [
            "JaVaScRiPt:alert(1)",
            "  javascript:alert(1)",
            "java\tscript:alert(1)",
            "\u{1}javascript:alert(1)",
        ] {
            let html = render_mbr(&format!("[x](<{dest}>)"));
            assert!(
                html.contains(r#"href="about:blank#blocked""#),
                "{dest:?} should have been neutralized. Got: {html}"
            );
        }
    }

    #[test]
    fn test_vbscript_link_destination_is_neutralized() {
        let html = render_mbr("[x](vbscript:msgbox(1))");
        assert!(
            html.contains(r#"href="about:blank#blocked""#),
            "vbscript: href must be neutralized. Got: {html}"
        );
    }

    #[test]
    fn test_non_image_data_url_is_neutralized() {
        let html = render_mbr("[x](data:text/html;base64,PHNjcmlwdD4=)");
        assert!(
            html.contains(r#"href="about:blank#blocked""#),
            "data:text/html href must be neutralized. Got: {html}"
        );
    }

    #[test]
    fn test_inline_image_data_url_is_preserved() {
        // link_transform.rs deliberately passes data: through for inline images,
        // so data:image/* must keep working in both links and images.
        let html = render_mbr("![alt](data:image/png;base64,iVBORw0KGgo=)");
        assert!(
            html.contains(r#"src="data:image/png;base64,iVBORw0KGgo=""#),
            "data:image/* src must be preserved. Got: {html}"
        );

        let html = render_mbr("[x](data:image/png;base64,iVBORw0KGgo=)");
        assert!(
            html.contains(r#"href="data:image/png;base64,iVBORw0KGgo=""#),
            "data:image/* href must be preserved. Got: {html}"
        );
    }

    #[test]
    fn test_javascript_image_destination_is_neutralized() {
        let html = render_mbr("![alt](javascript:alert(1))");
        assert!(
            !html.contains("javascript:"),
            "javascript: src must not survive. Got: {html}"
        );
        assert!(
            html.contains(r#"<img src="about:blank#blocked""#),
            "Blocked image should get an inert src. Got: {html}"
        );
    }

    #[test]
    fn test_ordinary_destinations_are_untouched() {
        let cases = [
            (
                "[a](https://example.com/p?q=1)",
                "https://example.com/p?q=1",
            ),
            ("[a](http://example.com/)", "http://example.com/"),
            ("[a](../notes/other/)", "../notes/other/"),
            ("[a](/images/pic.png)", "/images/pic.png"),
            ("[a](#anchor)", "#anchor"),
            ("[a](mailto:me@example.com)", "mailto:me@example.com"),
            ("[a](tel:+15551234)", "tel:+15551234"),
            // A relative file that merely looks like a scheme name.
            ("[a](javascript)", "javascript"),
        ];
        for (markdown, expected_href) in cases {
            let html = render_mbr(markdown);
            assert!(
                html.contains(&format!(r#"href="{expected_href}""#)),
                "{markdown} should render href={expected_href:?}. Got: {html}"
            );
        }
    }

    #[test]
    fn test_autolink_email_is_untouched() {
        let html = render_mbr("<me@example.com>");
        assert!(
            html.contains(r#"href="mailto:me@example.com""#),
            "Email autolinks must keep working. Got: {html}"
        );
    }

    // ------------------------------------------------------------------
    // Image loading hints
    // ------------------------------------------------------------------

    #[test]
    fn test_images_get_lazy_loading_and_async_decoding() {
        let html = render_mbr("![alt text](/images/pic.png)");

        assert!(
            html.contains(r#"loading="lazy""#),
            "Images should be lazily loaded. Got: {html}"
        );
        assert!(
            html.contains(r#"decoding="async""#),
            "Images should decode asynchronously. Got: {html}"
        );
    }

    #[test]
    fn test_image_with_title_keeps_loading_hints() {
        let html = render_mbr(r#"![alt](/images/pic.png "A title")"#);

        assert!(
            html.contains(r#"title="A title" loading="lazy" decoding="async" />"#),
            "Title and loading hints should both be emitted. Got: {html}"
        );
    }

    // ------------------------------------------------------------------
    // Scheme normalization unit coverage
    // ------------------------------------------------------------------

    #[test]
    fn test_is_blocked_destination() {
        for dest in [
            "javascript:alert(1)",
            "JAVASCRIPT:alert(1)",
            " \u{c}javascript:alert(1)",
            "v\rbscript:x", // still `vbscript:` once CRs are removed
            "vbscript:x",
            "data:text/html,<script>",
            "data:,plain",
            "data:image",     // no slash: not `image/`
            "data:imag",      // truncated payload
            "javascript:",    // empty body still navigates
            "jAvAsCrIpT\n:x", // newline before the colon
        ] {
            assert!(is_blocked_destination(dest), "{dest:?} should be blocked");
        }

        for dest in [
            "",
            ":",
            "https://example.com",
            "HTTPS://example.com",
            "mailto:me@example.com",
            "../a/b",
            "/a/b",
            "#frag",
            "?q=1",
            "javascript",            // no colon: a relative path
            "a javascript:alert(1)", // space is not stripped mid-URL
            "not-javascript:x",
            "data:image/png;base64,AAAA",
            "DATA:IMAGE/PNG;base64,AAAA",
            "data:image/svg+xml,%3Csvg%3E",
            "blob:https://example.com/uuid",
            "verylongschemename:x",
        ] {
            assert!(
                !is_blocked_destination(dest),
                "{dest:?} should not be blocked"
            );
        }
    }

    // ---- data-mbr-line (review anchors) --------------------------------------

    /// Renders `events` with a `block_lines` table built from `(at, line)` pairs.
    fn render_with_block_lines(events: Vec<Event<'static>>, pairs: &[(u32, u32)]) -> String {
        let block_lines = pairs
            .iter()
            .map(|&(at, line)| BlockLine { at, line })
            .collect();
        let config = HtmlConfig {
            enable_sections: false,
            enable_mermaid: true,
            enable_math_fences: true,
            enable_data_fences: true,
            section_attrs: HashMap::new(),
            block_lines,
            fences: FenceRules::NONE,
            note_type: None,
            grid: None,
        };
        let mut html = String::new();
        push_html_with_config(&mut html, events.into_iter(), config);
        html
    }

    /// Parses `markdown` and renders it with a table built by finding the
    /// indices of the events matching `pick`.
    fn render_markdown_with_block_lines(
        markdown: &str,
        pick: impl Fn(&Event<'_>) -> bool,
    ) -> String {
        let events: Vec<Event<'static>> = Parser::new_ext(markdown, Options::all())
            .map(|e| owned_event(&e))
            .collect();
        let pairs: Vec<(u32, u32)> = events
            .iter()
            .enumerate()
            .filter(|(_, e)| pick(e))
            .map(|(i, _)| (i as u32, (i as u32) + 1))
            .collect();
        render_with_block_lines(events, &pairs)
    }

    /// A `'static` clone of `event`, so test tables can outlive the parser.
    fn owned_event(event: &Event<'_>) -> Event<'static> {
        // Round-tripping through the writer is not needed; only the few shapes
        // these tests use have to survive, and `CowStr::from(String)` is owned.
        match event {
            Start(tag) => Start(owned_tag(tag)),
            End(tag) => End(*tag),
            Text(t) => Text(CowStr::from(t.to_string())),
            Code(t) => Code(CowStr::from(t.to_string())),
            Html(t) => Html(CowStr::from(t.to_string())),
            InlineHtml(t) => InlineHtml(CowStr::from(t.to_string())),
            InlineMath(t) => InlineMath(CowStr::from(t.to_string())),
            DisplayMath(t) => DisplayMath(CowStr::from(t.to_string())),
            FootnoteReference(t) => FootnoteReference(CowStr::from(t.to_string())),
            SoftBreak => SoftBreak,
            HardBreak => HardBreak,
            Rule => Rule,
            TaskListMarker(b) => TaskListMarker(*b),
        }
    }

    fn owned_tag(tag: &Tag<'_>) -> Tag<'static> {
        match tag {
            Tag::Paragraph => Tag::Paragraph,
            Tag::Heading {
                level,
                id,
                classes,
                attrs,
            } => Tag::Heading {
                level: *level,
                id: id.as_ref().map(|i| CowStr::from(i.to_string())),
                classes: classes
                    .iter()
                    .map(|c| CowStr::from(c.to_string()))
                    .collect(),
                attrs: attrs
                    .iter()
                    .map(|(k, v)| {
                        (
                            CowStr::from(k.to_string()),
                            v.as_ref().map(|v| CowStr::from(v.to_string())),
                        )
                    })
                    .collect(),
            },
            Tag::BlockQuote(kind) => Tag::BlockQuote(*kind),
            Tag::CodeBlock(CodeBlockKind::Fenced(info)) => {
                Tag::CodeBlock(CodeBlockKind::Fenced(CowStr::from(info.to_string())))
            }
            Tag::CodeBlock(CodeBlockKind::Indented) => Tag::CodeBlock(CodeBlockKind::Indented),
            Tag::List(start) => Tag::List(*start),
            Tag::Item => Tag::Item,
            Tag::Table(a) => Tag::Table(a.clone()),
            Tag::TableHead => Tag::TableHead,
            Tag::TableRow => Tag::TableRow,
            Tag::TableCell => Tag::TableCell,
            Tag::Emphasis => Tag::Emphasis,
            Tag::Strong => Tag::Strong,
            Tag::Strikethrough => Tag::Strikethrough,
            Tag::Image {
                link_type,
                dest_url,
                title,
                id,
            } => Tag::Image {
                link_type: *link_type,
                dest_url: CowStr::from(dest_url.to_string()),
                title: CowStr::from(title.to_string()),
                id: CowStr::from(id.to_string()),
            },
            Tag::Link {
                link_type,
                dest_url,
                title,
                id,
            } => Tag::Link {
                link_type: *link_type,
                dest_url: CowStr::from(dest_url.to_string()),
                title: CowStr::from(title.to_string()),
                id: CowStr::from(id.to_string()),
            },
            Tag::HtmlBlock => Tag::HtmlBlock,
            Tag::DefinitionList => Tag::DefinitionList,
            Tag::DefinitionListTitle => Tag::DefinitionListTitle,
            Tag::DefinitionListDefinition => Tag::DefinitionListDefinition,
            other => panic!("unhandled tag in test helper: {other:?}"),
        }
    }

    /// Each of the six tags carries the attribute, from a hand-built table.
    #[test]
    fn block_line_attribute_on_each_tag() {
        let events: Vec<Event<'static>> = vec![
            Start(Tag::Paragraph),       // 0
            Text(CowStr::Borrowed("p")), // 1
            End(TagEnd::Paragraph),      // 2
            Start(Tag::Heading {
                // 3
                level: pulldown_cmark::HeadingLevel::H2,
                id: None,
                classes: vec![],
                attrs: vec![],
            }),
            Text(CowStr::Borrowed("h")),                            // 4
            End(TagEnd::Heading(pulldown_cmark::HeadingLevel::H2)), // 5
            Start(Tag::List(None)),                                 // 6
            Start(Tag::Item),                                       // 7
            Text(CowStr::Borrowed("li")),                           // 8
            End(TagEnd::Item),                                      // 9
            End(TagEnd::List(false)),                               // 10
            Start(Tag::BlockQuote(None)),                           // 11
            End(TagEnd::BlockQuote(None)),                          // 12
            Start(Tag::CodeBlock(CodeBlockKind::Fenced(CowStr::Borrowed("")))), // 13
            End(TagEnd::CodeBlock),                                 // 14
            Start(Tag::Table(vec![Alignment::None])),               // 15
            Start(Tag::TableHead),                                  // 16
            Start(Tag::TableCell),                                  // 17
            End(TagEnd::TableCell),                                 // 18
            End(TagEnd::TableHead),                                 // 19
            End(TagEnd::Table),                                     // 20
        ];
        // A distinct line per block, so a mix-up cannot pass.
        let html = render_with_block_lines(
            events,
            &[
                (0, 11),  // <p>
                (3, 22),  // <h2>
                (6, 33),  // Tag::List — recorded here on purpose; see below
                (7, 44),  // <li>
                (11, 55), // <blockquote>
                (13, 66), // <pre>
                (15, 77), // <table>
                (17, 88), // Tag::TableCell — likewise
            ],
        );

        assert!(html.contains(r#"<p data-mbr-line="11">"#), "{html}");
        assert!(html.contains(r#"<h2 data-mbr-line="22">"#), "{html}");
        assert!(html.contains(r#"<li data-mbr-line="44">"#), "{html}");
        assert!(
            html.contains(r#"<blockquote data-mbr-line="55">"#),
            "{html}"
        );
        assert!(html.contains(r#"<pre data-mbr-line="66"><code>"#), "{html}");
        assert!(
            html.contains(r#"<div class="mbr-table-scroll"><table data-mbr-line="77">"#),
            "the line stays on the <table>, inside its scroll wrapper: {html}"
        );

        // The excluded tags stay bare even when the table names them, which is
        // what keeps `markdown::is_review_block_start` the single definition of
        // the set: an entry it never records cannot leak through the writer.
        assert!(html.contains("<ul>"), "no attribute on <ul>: {html}");
        assert!(html.contains("<th>"), "no attribute on <th>: {html}");
        assert!(!html.contains(r#""33""#), "{html}");
        assert!(!html.contains(r#""88""#), "{html}");
    }

    /// GOTCHA: `raw_text` is the writer's *second* event loop. If it consumed
    /// events without counting them, every `data-mbr-line` after the first image
    /// on the page would name the wrong line. Route `raw_text` back through
    /// `self.iter.next()` instead of `next_event` and this test fails.
    #[test]
    fn block_line_index_survives_image_alt_text() {
        // The alt text carries inline markup, so `raw_text` eats several events
        // (`Start(Emphasis)`, `Text`, `End(Emphasis)`, …) before the image's
        // `End`. Every one of them has to advance the counter.
        let markdown =
            "![alt *with* `markup` and **more**](img.png)\n\nSecond paragraph.\n\nThird one.\n";
        let events: Vec<Event<'static>> = Parser::new_ext(markdown, Options::all())
            .map(|e| owned_event(&e))
            .collect();

        // Find the two later paragraph starts and give them recognisable lines.
        let paragraph_starts: Vec<usize> = events
            .iter()
            .enumerate()
            .filter(|(_, e)| matches!(e, Start(Tag::Paragraph)))
            .map(|(i, _)| i)
            .collect();
        assert_eq!(
            paragraph_starts.len(),
            3,
            "the image paragraph plus two more: {events:?}"
        );
        let pairs = [
            (paragraph_starts[0] as u32, 1),
            (paragraph_starts[1] as u32, 3),
            (paragraph_starts[2] as u32, 5),
        ];

        let html = render_with_block_lines(events, &pairs);
        assert!(
            html.contains(r#"<p data-mbr-line="3">Second paragraph.</p>"#),
            "the paragraph after the image must keep its own line: {html}"
        );
        assert!(
            html.contains(r#"<p data-mbr-line="5">Third one.</p>"#),
            "and so must the one after that: {html}"
        );
    }

    /// `<dt>`/`<dd>` take the attribute too, ahead of the `tabindex` the FAQ
    /// disclosure depends on — and with the table empty they are byte-for-byte
    /// what they were before.
    #[test]
    fn block_line_attribute_on_definition_list_tags() {
        let markdown = "Term\n: answer\n";
        let html = render_markdown_with_block_lines(markdown, |e| {
            matches!(
                e,
                Start(Tag::DefinitionListTitle | Tag::DefinitionListDefinition)
            )
        });
        assert!(
            html.contains(r#"<dt data-mbr-line="2" tabindex="0">Term</dt>"#),
            "{html}"
        );
        assert!(
            html.contains(r#"<dd data-mbr-line="5">answer</dd>"#),
            "{html}"
        );

        let plain = render_markdown_with_block_lines(markdown, |_| false);
        assert!(
            plain.contains("<dt tabindex=\"0\">Term</dt>\n<dd>answer</dd>"),
            "{plain}"
        );
    }

    /// The writer numbers exactly the events the table names, which is what
    /// lets `ReviewLines::TermsOnly` (`--no-review` with editing on) be decided
    /// entirely in `markdown.rs`: a table holding only `<dt>` starts leaves
    /// every other element — the paragraph, the item, the `<dd>` — bare, even
    /// though `emit_block_lines` is on for the whole document.
    #[test]
    fn block_lines_holding_only_terms_number_only_terms() {
        let markdown = "Para\n\n- item\n\nTerm\n: answer\n";
        let html = render_markdown_with_block_lines(markdown, |e| {
            matches!(e, Start(Tag::DefinitionListTitle))
        });
        assert!(html.contains("<p>Para</p>"), "{html}");
        assert!(html.contains("<li>item</li>"), "{html}");
        assert!(html.contains("<dd>answer</dd>"), "{html}");
        assert_eq!(html.matches("data-mbr-line=\"").count(), 1, "{html}");
        assert!(html.contains("<dt data-mbr-line="), "{html}");
    }

    #[test]
    fn empty_block_lines_emits_no_attribute() {
        let html = render_with_block_lines(
            vec![
                Start(Tag::Paragraph),
                Text(CowStr::Borrowed("p")),
                End(TagEnd::Paragraph),
            ],
            &[],
        );
        assert_eq!(html, "<p>p</p>\n");
        assert!(!html.contains("data-mbr-line"));
    }

    /// An HTML parser keeps the *first* of a pair of duplicate attributes, so
    /// ours must precede any the author wrote.
    #[test]
    fn our_heading_line_precedes_author_attrs() {
        let html =
            render_markdown_with_block_lines("## Title {#custom .cls data-mbr-line=99}\n", |e| {
                matches!(e, Start(Tag::Heading { .. }))
            });
        let ours = html.find(r#"data-mbr-line="1""#).expect(&html);
        let theirs = html.find(r#"data-mbr-line="99""#).expect(&html);
        assert!(
            ours < theirs,
            "ours must come first so a parser prefers it: {html}"
        );
        // And it must not have displaced the author's id or classes.
        assert!(html.contains(r#"id="custom""#), "{html}");
        assert!(html.contains(r#"class="cls""#), "{html}");
    }

    #[test]
    fn mermaid_pre_carries_block_line() {
        let html = render_markdown_with_block_lines("```mermaid\ngraph TD\n```\n", |e| {
            matches!(e, Start(Tag::CodeBlock(_)))
        });
        assert!(
            html.contains(r#"<pre class="mermaid" data-mbr-line="1">"#),
            "{html}"
        );
        assert!(
            !html.contains("<code"),
            "mermaid keeps its bare <pre>: {html}"
        );
    }

    #[test]
    fn math_fence_div_carries_block_line() {
        let html = render_markdown_with_block_lines("```latex\nx\n```\n", |e| {
            matches!(e, Start(Tag::CodeBlock(_)))
        });
        assert!(
            html.contains(r#"<div class="math math-display" data-mbr-line="1">"#),
            "{html}"
        );
        let html = render_markdown_with_block_lines("```asciimath\nx\n```\n", |e| {
            matches!(e, Start(Tag::CodeBlock(_)))
        });
        assert!(
            html.contains(r#"<div class="math math-display math-asciimath" data-mbr-line="1">"#),
            "{html}"
        );
    }

    #[test]
    fn fenced_lang_pre_carries_block_line() {
        let html = render_markdown_with_block_lines("```rust\nfn main() {}\n```\n", |e| {
            matches!(e, Start(Tag::CodeBlock(_)))
        });
        assert!(
            html.contains(r#"<pre data-mbr-line="1"><code class="language-rust">"#),
            "{html}"
        );
    }

    // ---- data fences (crate::tabular) ---------------------------------------

    #[test]
    fn data_fences_render_as_tables() {
        let html = render_mbr("```csv\nname,qty\npen,3\n```\n\nafter\n");
        assert!(
            html.contains(
                "<div class=\"mbr-table-scroll\"><table class=\"mbr-data-table\">\n\
                 <thead><tr><th>name</th><th class=\"mbr-num\">qty</th></tr></thead>\n\
                 <tbody>\n<tr><td>pen</td><td class=\"mbr-num\">3</td></tr>\n\
                 </tbody></table></div>\n<p>after</p>"
            ),
            "{html}"
        );
        assert!(!html.contains("<pre"), "{html}");
        assert!(!html.contains("<code"), "hljs has nothing to find: {html}");
        for (lang, body) in [("TSV", "a\tb"), ("psv", "a|b"), ("ssv", "a;b")] {
            let html = render_mbr(&format!("```{lang}\n{body}\n```\n"));
            assert!(html.contains("<th>a</th><th>b</th>"), "{lang}: {html}");
        }
    }

    #[test]
    fn data_fence_header_false_and_escaping() {
        let html = render_mbr("```csv header=false\n<b>,a&b\n```\n");
        assert!(!html.contains("<thead>"), "{html}");
        assert!(
            html.contains("<td>&lt;b&gt;</td><td>a&amp;b</td>"),
            "{html}"
        );
    }

    #[test]
    fn empty_data_fence_falls_back_to_a_code_block() {
        let html = render_mbr("```csv\n```\n");
        assert!(
            html.contains("<pre><code class=\"language-csv\"></code></pre>\n"),
            "{html}"
        );
        let html = render_mbr("```CSV\n\n\n```\n");
        assert!(
            html.contains("<pre><code class=\"language-CSV\">\n\n</code></pre>\n"),
            "{html}"
        );
    }

    #[test]
    fn data_fences_disabled_stay_code_blocks() {
        let config = HtmlConfig {
            enable_data_fences: false,
            ..HtmlConfig::mbr_defaults()
        };
        let html = render_with_config("```csv\na,b\n```\n", config);
        assert!(
            html.contains("<pre><code class=\"language-csv\">a,b\n</code></pre>"),
            "{html}"
        );
        // The default config (every extension off) agrees.
        let html = render_with_config("```csv\na,b\n```\n", HtmlConfig::default());
        assert!(!html.contains("mbr-data-table"), "{html}");
    }

    #[test]
    fn a_claimed_data_language_stays_claimed() {
        let html = render_with_config("```csv\na,b\n```\n", fence_config(&["csv"], None));
        assert!(
            html.contains(
                "<pre data-mbr-claimed=\"csv\"><code class=\"language-csv\">a,b\n</code></pre>"
            ),
            "{html}"
        );
    }

    #[test]
    fn a_collapsed_data_fence_wraps_the_table() {
        let config = HtmlConfig {
            fences: FenceRules::new(
                &[],
                &[crate::fences::CollapsedFence {
                    language: "csv".to_string(),
                    note_types: vec![],
                    summary: Some("Data".to_string()),
                }],
            ),
            ..HtmlConfig::mbr_defaults()
        };
        let html = render_with_config("```csv\na\n1\n```\n\nafter\n", config.clone());
        assert!(
            html.contains(
                "<details class=\"mbr-fence-collapsed\"><summary>Data</summary><div class=\"mbr-table-scroll\"><table class=\"mbr-data-table\">"
            ),
            "{html}"
        );
        assert!(
            html.contains("</tbody></table></div></details>\n<p>after</p>"),
            "{html}"
        );
        // The fallback closes inside the details too.
        let html = render_with_config("```csv\n```\n", config);
        assert!(
            html.contains(
                "<summary>Data</summary><pre><code class=\"language-csv\"></code></pre></details>\n"
            ),
            "{html}"
        );
    }

    #[test]
    fn data_fence_table_carries_block_line() {
        let html = render_markdown_with_block_lines("```csv\na\n1\n```\n", |e| {
            matches!(e, Start(Tag::CodeBlock(_)))
        });
        assert!(
            html.contains(r#"<table class="mbr-data-table" data-mbr-line="1">"#),
            "{html}"
        );
        let html = render_markdown_with_block_lines("```csv\n```\n", |e| {
            matches!(e, Start(Tag::CodeBlock(_)))
        });
        assert!(
            html.contains(r#"<pre data-mbr-line="1"><code class="language-csv">"#),
            "the fallback keeps the line: {html}"
        );
    }

    /// The block's text events are buffered, not written, but every one is
    /// still pulled through `next_event`: the lines of what follows (an image's
    /// alt text eaten by `raw_text`, then a paragraph) stay right.
    #[test]
    fn block_line_index_survives_a_data_fence_and_an_image() {
        let markdown = "```csv\na,b\n1,2\n3,4\n```\n\n![alt *x*](i.png)\n\nAfter.\n";
        let events: Vec<Event<'static>> = Parser::new_ext(markdown, Options::all())
            .map(|e| owned_event(&e))
            .collect();
        let pick = |want: fn(&Event<'_>) -> bool| {
            events
                .iter()
                .enumerate()
                .filter(|(_, e)| want(e))
                .map(|(i, _)| i as u32)
                .collect::<Vec<_>>()
        };
        let fence = pick(|e| matches!(e, Start(Tag::CodeBlock(_))));
        let paragraphs = pick(|e| matches!(e, Start(Tag::Paragraph)));
        assert_eq!((fence.len(), paragraphs.len()), (1, 2), "{events:?}");
        let pairs = [(fence[0], 1), (paragraphs[0], 7), (paragraphs[1], 9)];
        let html = render_with_block_lines(events, &pairs);
        assert!(html.contains(r#"data-mbr-line="1">"#), "{html}");
        assert!(html.contains(r#"<p data-mbr-line="7"><img"#), "{html}");
        assert!(
            html.contains(r#"<p data-mbr-line="9">After.</p>"#),
            "{html}"
        );
    }

    #[test]
    fn table_is_wrapped_in_scroll_container() {
        let html = render_mbr("| a | b |\n|---|---|\n| 1 | 2 |\n\nafter\n");
        let open = r#"<div class="mbr-table-scroll"><table>"#;
        assert!(html.contains(open), "{html}");
        assert!(html.contains("</tbody></table></div>\n"), "{html}");
        // Exactly one wrapper, closed before the next block starts.
        assert_eq!(html.matches("mbr-table-scroll").count(), 1, "{html}");
        let wrapper_end = html.find("</table></div>").expect("closed wrapper");
        let next_block = html.find("<p>after</p>").expect("following paragraph");
        assert!(wrapper_end < next_block, "{html}");
    }

    #[test]
    fn every_table_gets_its_own_scroll_container() {
        let html = render_mbr("| a |\n|---|\n| 1 |\n\n> | b |\n> |---|\n> | 2 |\n");
        assert_eq!(
            html.matches(r#"<div class="mbr-table-scroll">"#).count(),
            2,
            "{html}"
        );
        assert_eq!(html.matches("</table></div>").count(), 2, "{html}");
        assert!(
            html.contains("<blockquote>\n<div class=\"mbr-table-scroll\"><table>"),
            "a nested table is wrapped where it stands: {html}"
        );
    }
}
