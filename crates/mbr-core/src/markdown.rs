use crate::attrs::ParsedAttrs;
use crate::errors::MarkdownError;
use crate::link_index::{OutboundLink, is_internal_link, split_url_anchor};
use crate::link_transform::{LinkTransformConfig, transform_asset_url, transform_link};
use crate::media::MediaEmbed;
use crate::oembed::PageInfo;
use crate::oembed_cache::OembedCache;
use crate::tasks::{self, MarkerRule, TaskStatus};
use crate::url_path;
use crate::vid::Vid;
use crate::wikilink::{parse_tag_link, transform_wikilinks};
use crate::wikilink_index::WikilinkIndex;
use pulldown_cmark::{
    BlockQuoteKind, CodeBlockKind, CowStr, Event, HeadingLevel, LinkType, MetadataBlockKind,
    Options, Parser as MDParser, Tag, TagEnd, TextMergeStream, TextMergeWithOffset,
};
use regex::Regex;
use std::{
    borrow::Cow,
    collections::{BTreeMap, HashMap, HashSet},
    fs,
    path::{Path, PathBuf},
    sync::{Arc, LazyLock},
};
use yaml_rust2::Yaml;

/// Markdown parser options.
///
/// Uses `Options::all()` to enable all pulldown-cmark features including wikilinks.
///
/// Wikilink processing flow:
/// 1. `transform_wikilinks` runs FIRST on raw markdown, converting tag-style wikilinks
///    like `[[Tags:rust]]` to standard markdown links `[rust](/tags/rust/)`
/// 2. pulldown-cmark then parses the result, handling plain wikilinks like `[[Whatever]]`
///    natively with its ENABLE_WIKILINKS support
///
/// This hybrid approach allows us to:
/// - Support custom tag-source links (`[[Source:value]]`)
/// - Preserve standard wikilink behavior for plain `[[page]]` links
///
/// The metadata-block options are in the set, but no caller may hand it to
/// `Parser::new_ext` directly: pulldown-cmark would then read a metadata block
/// at *any* `---` line. Parse through [`crate::frontmatter::parse`] /
/// [`crate::frontmatter::parse_with_offsets`], which recognise frontmatter only
/// at the start of the document.
pub fn markdown_options() -> Options {
    Options::all()
}

/// UTF-8 byte-order mark. Some editors (notably on Windows) prepend it to
/// markdown files. pulldown-cmark treats it as ordinary content, so a BOM in
/// front of `---` suppresses the YAML metadata block entirely: frontmatter is
/// dropped from site.json, search, and the relationship graph, while the page
/// visibly renders the frontmatter as an em-dash heading. Every entry point
/// that hands text to the parser strips it first.
const BOM: char = '\u{feff}';

/// Returns `input` without a leading [`BOM`].
pub(crate) fn strip_bom(input: &str) -> &str {
    input.strip_prefix(BOM).unwrap_or(input)
}

/// Owned counterpart of [`strip_bom`]: removes a leading [`BOM`] in place.
///
/// Uses `drain` rather than reallocating, and touches nothing at all for the
/// overwhelmingly common BOM-less case.
fn strip_bom_in_place(input: &mut String) {
    if strip_bom(input).len() != input.len() {
        input.drain(..BOM.len_utf8());
    }
}

/// Loads the first YAML document from `text`, returning `None` when the text
/// fails to parse *or* contains no document at all.
///
/// yaml-rust2 returns `Ok(vec![])` for a metadata block whose body is only
/// comments (`# tags: [draft]`), so indexing `[0]` on the result panics — and
/// release builds abort (`panic = 'abort'`). Always go through this helper.
///
/// Loads through [`crate::yaml_load`], so a "billion laughs" alias bomb is
/// refused (→ `None`, like malformed YAML) instead of expanded.
fn load_first_yaml_doc(text: &str) -> Option<Yaml> {
    crate::yaml_load::load_first_yaml_document(text)
        .ok()
        .flatten()
}

/// A note's leading metadata block, parsed: see [`parse_frontmatter_block`].
#[derive(Debug, Clone, Default)]
pub struct FrontmatterBlock {
    /// The block's YAML document; `None` without a block, or when it does not
    /// parse (or holds only comments).
    pub yaml: Option<Yaml>,
    /// Byte range of the whole block in the source (empty at 0 without one;
    /// after a leading BOM otherwise).
    pub block: std::ops::Range<usize>,
    /// First byte of the body: after the block, else after a BOM, else 0.
    pub body_start: usize,
}

/// A note's frontmatter, found in its source text exactly as the renderer
/// finds it (BOM skipped, [`crate::frontmatter::leading_metadata`]), and
/// parsed.
pub fn parse_frontmatter_block(source: &str) -> FrontmatterBlock {
    let bom = source.len() - strip_bom(source).len();
    let Some(leading) = crate::frontmatter::leading_metadata(
        &source[bom..],
        Options::ENABLE_YAML_STYLE_METADATA_BLOCKS,
    ) else {
        return FrontmatterBlock {
            yaml: None,
            block: 0..0,
            body_start: bom,
        };
    };
    FrontmatterBlock {
        yaml: load_first_yaml_doc(&source[bom..][leading.content.clone()]),
        block: bom..bom + leading.body_start,
        body_start: bom + leading.body_start,
    }
}

/// The unresolved frontmatter links of a note's source text and the byte
/// range of its metadata block (see [`parse_frontmatter_block`]).
///
/// For text-level link tools (the server's grep-based backlink fallback) that
/// must treat frontmatter links the way the index does without rendering.
pub fn frontmatter_link_sources_in(
    source: &str,
) -> (
    Vec<crate::frontmatter_links::FrontmatterLinkSource>,
    std::ops::Range<usize>,
) {
    let block = parse_frontmatter_block(source);
    let links = block
        .yaml
        .as_ref()
        .map(crate::frontmatter_links::find_frontmatter_links)
        .unwrap_or_default();
    (links, block.block)
}

/// Result of parsing a markdown file without rendering to HTML.
///
/// Owns the source string so consumers can iterate over events
/// without lifetime concerns. Use [`events()`](Self::events) to
/// get the pulldown-cmark event stream.
#[derive(Debug, Clone)]
pub struct ParsedDocument {
    /// The (possibly wikilink-transformed) markdown source.
    pub source: String,
    /// Frontmatter metadata extracted from the document.
    pub frontmatter: SimpleMetadata,
    /// Table of contents (headings with anchor IDs).
    pub headings: Vec<HeadingInfo>,
    /// Whether the document starts with an H1 heading.
    pub has_h1: bool,
    /// Word count (excluding code blocks and metadata).
    pub word_count: usize,
}

impl ParsedDocument {
    /// Returns an iterator over pulldown-cmark events for this document.
    ///
    /// The events use the same parser options as mbr's HTML renderer,
    /// ensuring consistent parsing behavior.
    pub fn events(&self) -> TextMergeStream<'_, impl Iterator<Item = Event<'_>>> {
        TextMergeStream::new(crate::frontmatter::parse(&self.source, markdown_options()))
    }
}

/// Parse a markdown file into a [`ParsedDocument`] without rendering to HTML.
///
/// Reads the file, extracts frontmatter and headings, and returns the parsed
/// document. Consumers can iterate over the event stream via
/// [`ParsedDocument::events()`] to render in any format (terminal, HTML, etc.).
///
/// Wikilink transforms are not applied (no tag sources configured in this path).
pub fn parse<P: AsRef<Path>>(file: P) -> Result<ParsedDocument, MarkdownError> {
    let file = file.as_ref();
    let mut markdown_input = fs::read_to_string(file).map_err(|e| MarkdownError::ReadFailed {
        path: file.to_path_buf(),
        source: e,
    })?;
    strip_bom_in_place(&mut markdown_input);

    // Task markup is skipped: this entry point returns an event stream for
    // callers to render themselves, and only reads the events here for
    // headings, frontmatter and word counts.
    let (events, headings, _section_attrs) = collect_events_and_headings(
        &markdown_input,
        TaskMarkup::Skip,
        &mut TextLines::disabled(),
        &mut BlockLines::disabled(),
        crate::raw_html::RawHtmlPolicy::Passthrough,
    );
    let has_h1 = headings.first().is_some_and(|h| h.level == 1);

    // Single pass: extract frontmatter and count words
    let mut frontmatter = SimpleMetadata::new();
    let mut word_count: usize = 0;
    let mut in_yaml = false;
    let mut in_code_block = false;
    let mut in_metadata_block = false;
    for event in &events {
        match event {
            Event::Start(Tag::MetadataBlock(MetadataBlockKind::YamlStyle)) => {
                in_yaml = true;
                in_metadata_block = true;
            }
            Event::End(TagEnd::MetadataBlock(MetadataBlockKind::YamlStyle)) => {
                in_yaml = false;
                in_metadata_block = false;
            }
            Event::Text(text) if in_yaml => {
                let metadata_parsed = load_first_yaml_doc(text);
                frontmatter = yaml_frontmatter_simplified(&metadata_parsed);
                in_yaml = false;
            }
            Event::Start(Tag::MetadataBlock(_)) => in_metadata_block = true,
            Event::End(TagEnd::MetadataBlock(_)) => in_metadata_block = false,
            Event::Start(Tag::CodeBlock(_)) => in_code_block = true,
            Event::End(TagEnd::CodeBlock) => in_code_block = false,
            Event::Text(text) if !in_code_block && !in_metadata_block => {
                word_count += text.split_whitespace().count();
            }
            _ => {}
        }
    }

    if !frontmatter.contains_key("title") && has_h1 {
        frontmatter.insert(
            "title".to_string(),
            serde_json::Value::String(headings[0].text.clone()),
        );
    }

    Ok(ParsedDocument {
        source: markdown_input,
        frontmatter,
        headings,
        has_h1,
        word_count,
    })
}

/// Represents a heading in the document for table of contents generation.
#[derive(Debug, Clone, serde::Serialize)]
pub struct HeadingInfo {
    pub level: u8,
    pub text: String,
    pub id: String,
}

/// Result of rendering a markdown file to HTML.
///
/// Contains the rendered HTML along with metadata extracted during parsing.
#[derive(Debug, Clone)]
pub struct MarkdownRenderResult {
    /// Frontmatter metadata (from YAML block at top of file)
    pub frontmatter: SimpleMetadata,
    /// YAML frontmatter parse error, if the metadata block failed to parse.
    ///
    /// When `Some`, the whole frontmatter map was discarded (yaml-rust2 aborts
    /// the document on the first error), so valid fields are silently lost.
    /// Surfaced to the reader via the per-page errors endpoint and to the
    /// builder via a stderr summary.
    pub frontmatter_error: Option<String>,
    /// Table of contents (headings extracted from document)
    pub headings: Vec<HeadingInfo>,
    /// Rendered HTML content
    pub html: String,
    /// Links discovered during rendering (for backlink tracking)
    pub outbound_links: Vec<OutboundLink>,
    /// True if the document's first heading is an H1 (affects title rendering)
    pub has_h1: bool,
    /// Word count of the document (excluding code blocks and metadata)
    pub word_count: usize,
    /// Sentence count of the document (excluding code blocks and metadata).
    ///
    /// Approximated by scanning for terminal punctuation (`.!?`) in text
    /// events, plus one-per-block for paragraphs, headings, and list items
    /// whose final text did not end in terminal punctuation.
    pub sentence_count: usize,
    /// Syllable count of the document (excluding code blocks and metadata).
    ///
    /// Computed via [`crate::readability::count_syllables`] for each
    /// whitespace-delimited word during rendering.
    pub syllable_count: usize,
    /// Bare body wikilinks whose name is shared by several notes, deduped.
    ///
    /// Resolution is unchanged (first-wins); these are surfaced to the reader
    /// via the per-page errors endpoint so an accidental namesake link can be
    /// spotted. Always empty when the render had no wikilink index (CLI /
    /// QuickLook paths).
    pub ambiguous_wikilinks: Vec<crate::wikilink_index::AmbiguousWikilink>,
    /// The contact card model, for `type: person` / `type: organization` notes.
    ///
    /// Parsed here, from the raw YAML, because the simplified `frontmatter`
    /// above has already lost list-of-map fields such as `phones`. Its `image`
    /// is rewritten with the same link transform the body's images get, so a
    /// relative portrait resolves from the page's trailing-slash URL.
    pub contact: Option<crate::contact::Contact>,
    /// The note's `slides:` frontmatter map (deck settings), when it has one:
    /// the settings that parsed and the entries that did not.
    ///
    /// Read from the raw YAML, like `contact`, because the simplified
    /// `frontmatter` flattens the map and stringifies a float. A
    /// `background_image` is rewritten with the image transform, so it
    /// resolves relative to the note exactly like `![](…)` on the same page.
    pub slides: Option<crate::slides::SlideFrontmatter>,
    /// The note's whole frontmatter, **lossless**: nested maps stay maps,
    /// lists of maps stay lists, numbers stay numbers (a float is a float,
    /// not the string the simplified [`Self::frontmatter`] holds), `null`
    /// stays `null`. A JSON object, empty without frontmatter.
    ///
    /// Read from the raw YAML, like `contact` and `slides`. It is the
    /// `frontmatter` variable of every page template
    /// (`page_context::markdown_extra_context`), so a template can loop over
    /// an invoice's `items: [{desc, qty, rate}]` and compute
    /// `{{ i.qty * i.rate }}`. Not rewritten: a URL in it is as authored.
    pub frontmatter_value: serde_json::Value,
    /// The frontmatter values that are links (`customer: "[[Customer X]]"`,
    /// `contract: ./MSA.pdf`), resolved against this page; see
    /// [`crate::frontmatter_links`]. Their targets are checked with
    /// [`crate::frontmatter_links::AssumeTargetsExist`], since a render has
    /// no repository: a caller that has one re-checks them with
    /// [`crate::frontmatter_links::check_targets`]. They are also in
    /// [`Self::outbound_links`], first (frontmatter precedes the body).
    pub frontmatter_links: Vec<crate::frontmatter_links::FrontmatterLink>,
}

struct EventState {
    #[allow(dead_code)] // Reserved for future use (resolving relative paths)
    root_path: PathBuf,
    /// Path of the file being processed, used to name the file in diagnostics.
    ///
    /// Without it a YAML frontmatter warning is unactionable: the reader is told
    /// *that* a metadata block failed to parse but not *which* of their thousands
    /// of notes to open.
    file_path: PathBuf,
    /// Track the current media embed type (if any) for proper closing tags
    current_media: Option<MediaEmbed>,
    in_metadata: bool,
    in_link: bool, // Track when inside a link (including autolinks like <http://...>)
    metadata_source: Option<MetadataBlockKind>,
    metadata_parsed: Option<Yaml>,
    /// Configuration for transforming relative links
    link_transform_config: LinkTransformConfig,
    /// Global name index for Obsidian-style body-wikilink (`[[Name]]`)
    /// resolution. `None` when there is no repo context (CLI/QuickLook paths);
    /// only bare wikilinks not found in the current folder consult it.
    wikilink_index: Option<Arc<WikilinkIndex>>,
    /// Pre-fetched oembed results for bare URLs (populated during parallel fetch phase)
    prefetched_oembed: HashMap<String, PageInfo>,
    /// True in server/GUI mode, false in build/CLI mode
    server_mode: bool,
    /// True when dynamic video transcoding is enabled
    transcode_enabled: bool,
    /// Collected outbound links from the document
    collected_links: Vec<OutboundLink>,
    /// Current link destination URL being processed (set on Start(Link))
    current_link_dest: Option<String>,
    /// Current link text being accumulated
    current_link_text: String,
    /// Valid tag sources for detecting tag links (e.g., "tags", "performers")
    valid_tag_sources: HashSet<String>,
    /// Word count accumulator for text content
    word_count: usize,
    /// Track if we're inside a code block (to exclude from word count)
    in_code_block: bool,
    /// Sentence count accumulator (via terminal punctuation + block-end bumps)
    sentence_count: usize,
    /// Syllable count accumulator (summed per counted word)
    syllable_count: usize,
    /// Whether the last observed non-metadata/non-code text ended with
    /// terminal punctuation. Used to bump `sentence_count` at the end of
    /// paragraphs, headings, and list items whose final text lacked a `.!?`.
    block_needs_sentence_bump: bool,
    /// Captured YAML frontmatter parse error, if the metadata block failed to
    /// parse. When set, the entire frontmatter was discarded (so otherwise
    /// valid fields like `style` are lost); surfaced to the user via the
    /// per-page error reporting and a build-mode summary.
    frontmatter_error: Option<String>,
    /// Bare body wikilinks on this page whose name is shared by several notes,
    /// deduped. Resolution is unaffected; these are reported so the author knows
    /// mbr picked one arbitrarily.
    ambiguous_wikilinks: Vec<crate::wikilink_index::AmbiguousWikilink>,
}

/// Frontmatter metadata as a flat key/value map.
///
/// This is a [`BTreeMap`] rather than a `HashMap` so that serialization is
/// deterministic. `tera`'s `preserve_order` feature turns on
/// `serde_json/indexmap`, which makes JSON object key order equal *insertion*
/// order — with a randomly-seeded `HashMap` that made `window.frontmatter` and
/// every `frontmatter` object in `.mbr/site.json` reshuffle on each run, so two
/// builds of an identical repository produced different bytes. Ordering was
/// never YAML source order, so alphabetical is a strict improvement.
pub type SimpleMetadata = BTreeMap<String, serde_json::Value>;

/// Scan a slice of text for sentence-terminating punctuation (`.!?`).
///
/// Returns `(count, ends_with_terminator)` where:
///
/// * `count` — the number of in-text sentence terminators, defined as a `.!?`
///   that is followed by either whitespace or the end of the slice, and which
///   is not part of a run of terminators (so `...` and `?!` count once).
/// * `ends_with_terminator` — whether the last non-whitespace character is one
///   of `.!?`. This is used by the render loop to decide whether to credit
///   the enclosing block (paragraph/heading/item) with one extra sentence.
///
/// The heuristic is intentionally simple: it does not attempt to detect
/// abbreviations like "Dr." or "e.g." — these false positives are unlikely to
/// materially shift the FRE/FKGL band for a document of any meaningful length.
fn count_sentence_terminators(text: &str) -> (usize, bool) {
    let bytes = text.as_bytes();
    let mut count: usize = 0;
    let mut prev_was_terminator = false;
    for (i, &b) in bytes.iter().enumerate() {
        let is_terminator = matches!(b, b'.' | b'!' | b'?');
        if is_terminator && !prev_was_terminator {
            // Count only when the terminator is followed by whitespace or is
            // the last non-whitespace character. This avoids counting every
            // `.` in URLs and numeric contexts.
            let next_is_boundary = bytes[i + 1..]
                .iter()
                .find(|&&c| !matches!(c, b'.' | b'!' | b'?'))
                .is_none_or(|&c| c.is_ascii_whitespace());
            if next_is_boundary {
                count += 1;
            }
        }
        prev_was_terminator = is_terminator;
    }

    let ends_with_terminator = text
        .trim_end()
        .chars()
        .next_back()
        .is_some_and(|c| matches!(c, '.' | '!' | '?'));

    (count, ends_with_terminator)
}

/// Extracts the first H1 heading text from markdown content.
///
/// This is used to provide a title fallback when no frontmatter title exists.
/// Only extracts the first H1 found; subsequent H1s are ignored.
pub fn extract_first_h1(markdown_input: &str) -> Option<String> {
    first_h1_in_body(crate::frontmatter::body_of(
        markdown_input,
        Options::ENABLE_YAML_STYLE_METADATA_BLOCKS,
    ))
}

/// [`extract_first_h1`] for text whose frontmatter is already gone: parsed with
/// no options at all (ATX and setext headings need none), so a `---` at its
/// start is a rule, never a metadata block.
fn first_h1_in_body(body: &str) -> Option<String> {
    let parser = TextMergeStream::new(MDParser::new_ext(body, Options::empty()));

    let mut in_h1 = false;
    let mut h1_text = String::new();

    for event in parser {
        match event {
            Event::Start(Tag::Heading {
                level: HeadingLevel::H1,
                ..
            }) => {
                in_h1 = true;
            }
            // Inline code spans are part of the visible heading text, so a
            // title like "# The `main` function" must not lose the code word.
            Event::Text(text) | Event::Code(text) if in_h1 => {
                h1_text.push_str(&text);
            }
            Event::End(TagEnd::Heading(HeadingLevel::H1)) => {
                if !h1_text.is_empty() {
                    return Some(h1_text);
                }
                in_h1 = false;
            }
            _ => {}
        }
    }
    None
}

/// Em dash character (U+2014) - what `---` becomes with smart punctuation
const EM_DASH: &str = "\u{2014}";

/// The `{…}` attribute block of a `--- {attrs}` section rule, given the text
/// of the paragraph pulldown-cmark makes of that line.
///
/// `---` followed by anything is not a thematic break in CommonMark, so the
/// line arrives as paragraph text, and smart punctuation has already turned
/// the `---` into an em dash: `— {#id .class}`. A paragraph whose whole
/// (merged) text matches is a section rule — even when the attributes do not
/// parse, in which case the rule simply has none. The single definition of
/// the pattern, shared by the renderer and the editor parity outline.
pub(crate) fn section_rule_attrs(text: &str) -> Option<&str> {
    text.strip_prefix(EM_DASH)
        .filter(|rest| rest.starts_with(" {") && rest.ends_with('}'))
        .map(str::trim)
}

/// The `{…}` block of a `--- {attrs}` section rule exactly as written, given
/// the source of the paragraph [`section_rule_attrs`] matched.
///
/// The paragraph is one line, `---`/`—`/an entity, a space, then the block, so
/// the block runs from its first `{` to its last `}` (a trailing newline may be
/// in the range). Nothing before the block can contain a brace. `None` only
/// when the braces are spelled as entities, where the caller keeps the text.
fn section_rule_source_attrs(paragraph_source: &str) -> Option<&str> {
    let open = paragraph_source.find('{')?;
    let close = paragraph_source.rfind('}')?;
    paragraph_source.get(open..=close).filter(|_| open < close)
}

/// Whether `events` holds nothing but the note's frontmatter (or nothing at
/// all): what precedes a `--- {attrs}` rule that styles the first section.
///
/// Blank lines produce no events, so "only frontmatter and whitespace" is
/// exactly this. Anything else — text, a heading, an HTML comment, a plain
/// `---` — is content, and an attributed rule after it opens a new section.
fn only_frontmatter(events: &[Event<'_>]) -> bool {
    matches!(
        events,
        [] | [
            Event::Start(Tag::MetadataBlock(_)),
            Event::Text(_),
            Event::End(TagEnd::MetadataBlock(_)),
        ]
    )
}

/// Maps a non-standard [remark-hint](https://github.com/sergioramos/remark-hint)
/// paragraph prefix to its GitHub-alert equivalent.
///
/// Returns the [`BlockQuoteKind`] and the text with the marker stripped, or
/// `None` when the text does not begin with a recognized hint marker.
fn detect_hint_prefix(text: &str) -> Option<(BlockQuoteKind, &str)> {
    // Dispatch on the first byte so the common (non-hint) paragraph bails out after
    // a single comparison instead of attempting every prefix.
    let (prefix, kind) = match text.as_bytes().first()? {
        b'!' => ("!> ", BlockQuoteKind::Tip),
        b'?' => ("?> ", BlockQuoteKind::Warning),
        b'x' => ("x> ", BlockQuoteKind::Caution),
        _ => return None,
    };
    text.strip_prefix(prefix).map(|rest| (kind, rest))
}

/// Transform events: detect `--- {attrs}` pattern and convert to Rule + attrs.
///
/// When pulldown-cmark (with TextMergeStream) sees `--- {#id .class}` on a single line,
/// it produces:
/// - Start(Paragraph)
/// - Text("— {#id .class}") (em dash + space + attrs, merged into one Text)
/// - End(Paragraph)
///
/// This function detects that pattern and transforms it into a single Rule event,
/// extracting the attributes for section rendering.
///
/// Returns (transformed_events, section_attrs) where section_attrs maps section
/// index to parsed attributes.
///
/// Note: This logic is now inlined into `collect_events_and_headings` for the main
/// render path. This standalone function is kept for potential standalone use.
#[allow(dead_code)]
fn transform_rule_attrs(events: Vec<Event<'_>>) -> (Vec<Event<'_>>, HashMap<usize, ParsedAttrs>) {
    let mut result = Vec::with_capacity(events.len());
    let mut section_attrs = HashMap::new();
    let mut section_index = 0;
    let mut i = 0;

    while i < events.len() {
        // Detect pattern: Start(Paragraph), Text("— {attrs}"), End(Paragraph)
        // TextMergeStream merges adjacent Text events, so we see a single Text event
        if i + 2 < events.len()
            && let (Event::Start(Tag::Paragraph), Event::Text(text), Event::End(TagEnd::Paragraph)) =
                (&events[i], &events[i + 1], &events[i + 2])
            // Check: text starts with em dash + space + "{" and ends with "}"
            && text.starts_with(EM_DASH)
            && let Some(attrs_str) = text.strip_prefix(EM_DASH)
            && attrs_str.starts_with(" {")
            && attrs_str.ends_with('}')
            && let Some(attrs) = ParsedAttrs::parse(attrs_str.trim())
        {
            // Transform: emit Rule instead of paragraph
            result.push(Event::Rule);
            section_index += 1;
            section_attrs.insert(section_index, attrs);
            i += 3; // Skip all 3 events
            continue;
        }

        // Track real Rule events for section counting
        if matches!(&events[i], Event::Rule) {
            section_index += 1;
        }

        result.push(events[i].clone());
        i += 1;
    }

    (result, section_attrs)
}

/// Byte offset → 1-based line number lookups over a markdown source.
///
/// Built once per document and only when the document actually contains a task
/// checkbox, so prose-only pages — the overwhelming majority — never pay for
/// the scan. Lookups binary-search rather than counting newlines per marker,
/// which keeps a document of a thousand tasks from becoming quadratic.
pub(crate) struct LineIndex {
    /// Byte offset of every `\n`, ascending.
    newlines: Vec<usize>,
}

/// Bytes per line assumed when sizing a [`LineIndex`]. Markdown is prose, so
/// this is a close enough guess that the vector rarely has to grow.
const ASSUMED_LINE_BYTES: usize = 32;

/// Ceiling on that guess, so a file that is one enormous line (a minified blob
/// with a `.md` extension, say) cannot reserve megabytes it will never use.
const MAX_RESERVED_LINES: usize = 1 << 16;

impl LineIndex {
    pub(crate) fn build(source: &str) -> Self {
        // `match_indices` over a `char` pattern takes the standard library's
        // vectorised byte search, which measured ~5x faster than the obvious
        // `bytes().enumerate().filter(..)` loop (32.5us against 6.4us on a
        // 60 kB document) -- and that loop was, before this, the single largest
        // cost of task rendering on a large page.
        let mut newlines =
            Vec::with_capacity((source.len() / ASSUMED_LINE_BYTES).min(MAX_RESERVED_LINES));
        newlines.extend(source.match_indices('\n').map(|(offset, _)| offset));
        Self { newlines }
    }

    /// The 1-based line containing byte `offset`.
    pub(crate) fn line_of(&self, offset: usize) -> u32 {
        // `partition_point` counts the newlines strictly before `offset`, which
        // is the number of complete lines preceding it.
        let preceding = self.newlines.partition_point(|&newline| newline < offset);
        u32::try_from(preceding + 1).unwrap_or(u32::MAX)
    }
}

/// The source line one `Event::Text` came from, addressed by its slot in the
/// pass-1 output.
struct TextLine {
    /// Index of the event in the vector [`collect_events_and_headings`] returns.
    at: u32,
    /// 1-based source line the run starts on.
    line: u32,
}

/// Source lines for the text runs of a document, carried from pass 1
/// ([`collect_events_and_headings`], the only place byte ranges exist) to pass 3
/// ([`mark_incomplete_blocks`], which needs them for `#mbr-marker-{line}`
/// anchors and has no ranges of its own).
///
/// # Why an event index is enough
///
/// [`process_all_events`] sits between the two passes and is a strict 1:1 map
/// (see its `# Invariant`), so a slot recorded in pass 1 still holds the same
/// run in pass 3.
///
/// # Why the run's *start* is enough
///
/// `SoftBreak` and `HardBreak` are their own events and therefore terminate a
/// [`TextMergeWithOffset`] merge, so outside code blocks a merged `Event::Text`
/// never spans a source line break. Every marker in a run is on the run's first
/// line, which means no offset-into-text mapping is needed — and that matters,
/// because [`markdown_options`] enables smart punctuation, so `--` → `–` and
/// `"` → `“` have already desynchronised text bytes from source bytes by the
/// time pass 3 sees them. (Code-block text *is* the one run that spans
/// newlines; pass 3 skips it for exactly that reason.)
///
/// # Why every run is recorded
///
/// Recording only runs in marker-eligible blocks would mean restating pass 3's
/// frame rules 300 lines away with nothing forcing the two to agree. One
/// 8-byte record per run is cheap, and it is only paid when recording is on.
struct TextLines {
    /// Ascending by `at`.
    entries: Vec<TextLine>,
    /// False for the callers that never run pass 3, which then never build a
    /// [`LineIndex`] either. `extract_outbound_links_sync` depends on this: it
    /// runs over every markdown file in the repository to build the backlink
    /// index.
    enabled: bool,
}

impl TextLines {
    /// A table that will be filled in — for a render that will run pass 3.
    fn recording() -> Self {
        Self {
            entries: Vec::new(),
            enabled: true,
        }
    }

    /// A table that stays empty, and whose `record` calls compile down to a
    /// single branch.
    fn disabled() -> Self {
        Self {
            entries: Vec::new(),
            enabled: false,
        }
    }

    /// Notes that the event about to occupy slot `at` is a text run beginning on
    /// `line`. A no-op when disabled or when `line` is `None`.
    fn record(&mut self, at: usize, line: Option<u32>) {
        if !self.enabled {
            return;
        }
        let Some(line) = line else {
            return;
        };
        let at = u32::try_from(at).unwrap_or(u32::MAX);
        debug_assert!(
            self.entries.last().is_none_or(|last| last.at < at),
            "text-line records must be strictly ascending; the monotone cursor \
             that reads them back cannot recover from a repeat or a rewind"
        );
        self.entries.push(TextLine { at, line });
    }

    /// Drops the records for slots at or beyond `len`, after the caller has
    /// shortened the event vector.
    fn truncate_to(&mut self, len: usize) {
        // Ascending by `at`, so the split point is a binary search.
        let keep = self
            .entries
            .partition_point(|entry| (entry.at as usize) < len);
        self.entries.truncate(keep);
    }

    fn cursor(&self) -> TextLineCursor<'_> {
        TextLineCursor {
            entries: &self.entries,
            next: 0,
        }
    }
}

/// Reads a [`TextLines`] table back in ascending index order.
///
/// A cursor rather than a binary search per lookup: pass 3 walks the event
/// vector from the front, so the queries are non-decreasing and each one costs
/// O(1) amortised.
struct TextLineCursor<'a> {
    entries: &'a [TextLine],
    next: usize,
}

impl TextLineCursor<'_> {
    /// The source line of the text run at `index`, or `None` when nothing was
    /// recorded for it.
    ///
    /// `index` must not go backwards between calls.
    fn line_at(&mut self, index: usize) -> Option<u32> {
        while self
            .entries
            .get(self.next)
            .is_some_and(|entry| (entry.at as usize) < index)
        {
            self.next += 1;
        }
        self.entries
            .get(self.next)
            .filter(|entry| entry.at as usize == index)
            .map(|entry| entry.line)
    }
}

/// Whether the render should emit `data-mbr-line` source lines on block-level
/// elements, for a frontend feature that anchors a text selection to
/// `file.md:LINE`.
///
/// An enum rather than a fourth `bool`: the render entry points already take
/// three positional booleans under `#[allow(clippy::too_many_arguments)]`, and a
/// fourth would be swappable with any of them without the compiler noticing.
/// Same reasoning, and the same shape, as [`TaskMarkup`].
///
/// Three states because two features read the attribute. Review notes read it
/// off every block in [`is_review_block_start`]; flashcard reviews
/// (`POST /.mbr/flashcard-review`) address a card by its **term's** line alone,
/// and they answer to `edit_enabled`, not `review_enabled`. Folding both into
/// one boolean meant `--no-review` silently took spaced repetition away from a
/// server that had editing on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReviewLines {
    /// Every block in [`is_review_block_start`].
    Emit,
    /// `<dt>` only ([`is_definition_term_start`]): review notes are off, but a
    /// flashcard review still needs to name its card. Every other element is
    /// exactly what [`ReviewLines::Omit`] renders, so `--no-review` keeps its
    /// meaning everywhere else.
    TermsOnly,
    /// Nothing; byte-identical to a render from before the attribute existed.
    Omit,
}

impl ReviewLines {
    /// The mode for a live page render, from the two switches that read the
    /// attribute. `review_enabled` wins because it is a superset: its blocks
    /// already include every `<dt>`.
    pub fn for_server(review_enabled: bool, edit_enabled: bool) -> Self {
        match (review_enabled, edit_enabled) {
            (true, _) => Self::Emit,
            (false, true) => Self::TermsOnly,
            (false, false) => Self::Omit,
        }
    }
}

/// The **single** definition of which blocks carry a `data-mbr-line` attribute.
///
/// `src/html.rs` renders the attribute; its eight `start_tag` arms name this
/// function in their comments so the two cannot drift apart.
///
/// # What is deliberately excluded
///
/// * **`Tag::List`** (`<ul>`/`<ol>`) — a list's source line is always its first
///   `<li>`'s, so an attribute there says nothing the item does not.
/// * **`Tag::TableCell`** (`<td>`/`<th>`) — every cell in a row shares one
///   source line, so per-cell attributes roughly triple the byte cost of a
///   table-heavy document to repeat the row's line over and over. The `<table>`
///   carries the line instead.
/// * **Inline tags** (`<em>`, `<a>`, …) — anchoring one would need a byte offset
///   *within* a text run, and smart punctuation has already desynchronised text
///   bytes from source bytes by the time the writer sees them (see
///   [`TextLines`]' "Why the run's *start* is enough").
///
/// # Definition lists
///
/// `<dt>` and `<dd>` are in the set because a **tight** definition list's prose
/// is not wrapped in a `<p>`, so without them such a line has no ancestor
/// carrying `data-mbr-line` at all. The `<dt>`'s line is also how a flashcard
/// review addresses its card (`POST /.mbr/flashcard-review`, `flashcards.rs`):
/// the term's own source line is the `line`/`expected` pair the write checks.
fn is_review_block_start(event: &Event<'_>) -> bool {
    matches!(
        event,
        Event::Start(
            Tag::Paragraph
                | Tag::Heading { .. }
                | Tag::Item
                | Tag::BlockQuote(_)
                | Tag::CodeBlock(_)
                | Tag::Table(_)
                | Tag::DefinitionListTitle
                | Tag::DefinitionListDefinition
        )
    )
}

/// The subset of [`is_review_block_start`] that [`ReviewLines::TermsOnly`]
/// records: a definition-list term, the line a flashcard review addresses.
fn is_definition_term_start(event: &Event<'_>) -> bool {
    matches!(event, Event::Start(Tag::DefinitionListTitle))
}

/// Source lines for the block-level elements of a document, carried from pass 1
/// ([`collect_events_and_headings`], the only place byte ranges exist) to the
/// HTML writer, which emits them as `data-mbr-line`.
///
/// # Why an event index is enough
///
/// The same reason [`TextLines`] gives: [`process_all_events`] is a strict 1:1
/// map (see its `# Invariant`), so a slot recorded in pass 1 still holds the
/// same event afterwards.
///
/// # …until pass 3 rewrites it
///
/// [`mark_incomplete_blocks`] is **not** 1:1 — it pushes highlight spans and, in
/// one case, *inserts* one behind an already-emitted `Start`. It therefore
/// rebuilds this table against its own output vector, and what reaches the
/// writer is keyed on output indices, not pass-1 ones. See that function's
/// `# Index alignment`.
///
/// # Why a separate table from [`TextLines`]
///
/// The two answer to independent switches — `TextLines` to `mark_incomplete`,
/// this to [`ReviewLines`] (`review_enabled`, and `edit_enabled` for flashcard
/// terms) — so neither flag can serve both, and a single monotone
/// [`TextLineCursor`] cannot serve two consumers walking different vectors.
///
/// # Scope is decided here, not in the writer
///
/// `html.rs` numbers exactly the events this table names, so a
/// [`ReviewLines::TermsOnly`] table — which only ever *records* `<dt>` starts —
/// needs nothing from the writer, and pass 3's remap carries it unchanged
/// because it re-keys whatever records exist rather than re-deciding which
/// blocks deserve one.
struct BlockLines {
    /// Ascending by `at`, strictly.
    entries: Vec<crate::html::BlockLine>,
    /// False for every caller that does not want `data-mbr-line`, whose
    /// `record` calls then compile down to a single branch. Builds, the CLI,
    /// QuickLook and the repository-wide backlink scan are all disabled.
    enabled: bool,
    /// Record `<dt>` starts only ([`ReviewLines::TermsOnly`]).
    terms_only: bool,
}

impl BlockLines {
    /// The table a render in `mode` fills in.
    fn for_mode(mode: ReviewLines) -> Self {
        Self {
            entries: Vec::new(),
            enabled: mode != ReviewLines::Omit,
            terms_only: mode == ReviewLines::TermsOnly,
        }
    }

    /// A table that will be filled in — for a render that wants `data-mbr-line`.
    #[cfg(test)]
    fn recording() -> Self {
        Self::for_mode(ReviewLines::Emit)
    }

    /// A table that stays empty. An empty table is also how `html.rs` knows the
    /// feature is off, so a disabled render costs one branch and emits nothing.
    fn disabled() -> Self {
        Self::for_mode(ReviewLines::Omit)
    }

    /// A fresh, empty table in the same mode — what pass 3 rebuilds into.
    fn empty_like(&self) -> Self {
        Self {
            entries: Vec::new(),
            enabled: self.enabled,
            terms_only: self.terms_only,
        }
    }

    /// Whether `event` is a block start this table records a line for.
    ///
    /// `enabled` first, so the off path is one predictable branch rather than
    /// the eight-variant `matches!` behind it.
    fn wants(&self, event: &Event<'_>) -> bool {
        self.enabled
            && if self.terms_only {
                is_definition_term_start(event)
            } else {
                is_review_block_start(event)
            }
    }

    /// Whether every recorded block kind is in scope — i.e. review notes are
    /// on. Lines emitted *outside* this table (the chat container's) key off it,
    /// so a terms-only render numbers nothing but `<dt>`.
    fn numbers_every_block(&self) -> bool {
        self.enabled && !self.terms_only
    }

    /// Notes that the event about to occupy slot `at` is a block start on
    /// `line`. A no-op when disabled or when `line` is `None`.
    fn record(&mut self, at: usize, line: Option<u32>) {
        if !self.enabled {
            return;
        }
        let Some(line) = line else {
            return;
        };
        let at = u32::try_from(at).unwrap_or(u32::MAX);
        debug_assert!(
            self.entries.last().is_none_or(|last| last.at < at),
            "block-line records must be strictly ascending; the monotone cursors \
             that read them back cannot recover from a repeat or a rewind"
        );
        self.entries.push(crate::html::BlockLine { at, line });
    }

    /// The line recorded for slot `at`, if any.
    ///
    /// For a pass-1 rewrite that replaces a recorded block start with another:
    /// the replacement inherits the original's line from *this* table, so its
    /// numbering depends only on `BlockLines`'s own gate, never on whether
    /// [`TextLines`] happened to compute a line for the triggering event.
    fn line_recorded_at(&self, at: usize) -> Option<u32> {
        let at = u32::try_from(at).ok()?;
        self.entries
            .last()
            .filter(|entry| entry.at == at)
            .map(|entry| entry.line)
    }

    /// Shifts every record at or after `at` up by one, after the caller has
    /// *inserted* an event at `at`.
    ///
    /// Strict ascension survives: the last untouched entry is `< at`, and the
    /// first bumped one was `>= at`, so it lands `> at` and stays above it.
    fn shift_from(&mut self, at: usize) {
        let at = u32::try_from(at).unwrap_or(u32::MAX);
        let first = self.entries.partition_point(|entry| entry.at < at);
        for entry in &mut self.entries[first..] {
            entry.at += 1;
        }
    }

    /// Drops the records for slots at or beyond `len`, after the caller has
    /// shortened the event vector.
    fn truncate_to(&mut self, len: usize) {
        let keep = self
            .entries
            .partition_point(|entry| (entry.at as usize) < len);
        self.entries.truncate(keep);
    }

    fn cursor(&self) -> BlockLineCursor<'_> {
        BlockLineCursor {
            entries: &self.entries,
            next: 0,
        }
    }

    /// Hands the table to [`crate::html::HtmlConfig`], which owns it from here.
    fn into_entries(self) -> Vec<crate::html::BlockLine> {
        self.entries
    }
}

/// Reads a [`BlockLines`] table back in ascending index order.
///
/// A twin of [`TextLineCursor`] over the other record type, and for the same
/// reason: pass 3 walks the event vector from the front, so the queries are
/// non-decreasing and each costs O(1) amortised.
struct BlockLineCursor<'a> {
    entries: &'a [crate::html::BlockLine],
    next: usize,
}

impl BlockLineCursor<'_> {
    /// The source line of the block start at `index`, or `None` when nothing was
    /// recorded for it.
    ///
    /// `index` must not go backwards between calls.
    fn line_at(&mut self, index: usize) -> Option<u32> {
        while self
            .entries
            .get(self.next)
            .is_some_and(|entry| (entry.at as usize) < index)
        {
            self.next += 1;
        }
        self.entries
            .get(self.next)
            .filter(|entry| entry.at as usize == index)
            .map(|entry| entry.line)
    }
}

/// Pushes `event`, recording `line` against its slot when it is an
/// `Event::Text` (for [`TextLines`]) or a block start (for [`BlockLines`]).
///
/// Every push in [`collect_events_and_headings`] goes through this, so a future
/// arm cannot forget to record and leave pass 3 anchoring a marker to the wrong
/// line. `line` is `None` for every event that is not the current input event
/// (or, for the remark-hint rewrite, the block start it replaces), which makes
/// the guards here belt-and-braces rather than the only check.
///
/// The two record kinds are mutually exclusive — a `Start` is not a `Text` — so
/// one `else if` covers both tables.
fn push_event<'a>(
    events: &mut Vec<Event<'a>>,
    text_lines: &mut TextLines,
    block_lines: &mut BlockLines,
    event: Event<'a>,
    line: Option<u32>,
) {
    if matches!(event, Event::Text(_)) {
        text_lines.record(events.len(), line);
    } else if block_lines.wants(&event) {
        block_lines.record(events.len(), line);
    }
    events.push(event);
}

/// Pops the last event, keeping the [`TextLines`] and [`BlockLines`] tables
/// addressed to the shortened vector.
///
/// For [`TextLines`] this is belt-and-braces. The rule-attrs rewrite pops a
/// *recorded* `Text` and reuses its slot for a `Rule`, so without this the table
/// would hold a record for an event that is no longer there. As the grammar
/// stands today the stale record is inert — [`TextLineCursor`] matches on an
/// exact index and the vacated slot is always refilled by a `Start`, never by
/// another `Text` — but "inert" here depends on pulldown-cmark never emitting a
/// `Text` straight after a thematic break, which is not a promise anyone made
/// us.
///
/// For [`BlockLines`] it is **load-bearing**, not belt-and-braces: both pop
/// sites pop a recorded `Start(Tag::Paragraph)`. The remark-hint rewrite
/// replaces one with a `Start(BlockQuote)` — also a recorded block — and the
/// rule-attrs rewrite replaces one with an unrecorded `Event::Rule`. Without the
/// truncation the first would trip `BlockLines::record`'s ascending assertion,
/// and the second would leave a stale record pointing at whatever later refilled
/// the slot, putting the paragraph's line on an unrelated element.
///
/// Both pop sites go through this, so a future edit cannot reintroduce the
/// hazard by moving a `push` above a `pop`.
fn pop_event<'a>(
    events: &mut Vec<Event<'a>>,
    text_lines: &mut TextLines,
    block_lines: &mut BlockLines,
) -> Option<Event<'a>> {
    let popped = events.pop();
    text_lines.truncate_to(events.len());
    block_lines.truncate_to(events.len());
    popped
}

/// Whether [`collect_events_and_headings`] should also rewrite task list items
/// into mbr's checkbox-and-chips markup.
///
/// [`TaskMarkup::Skip`] exists for the callers that only want the event stream:
/// the repository-wide backlink scan runs over every markdown file in the
/// repository, and running the annotation grammar over every task line of every
/// one of them buys it nothing — it collects link destinations, which this
/// rewrite never touches.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TaskMarkup {
    Render,
    Skip,
}

/// Decodes a task checkbox from `event`, or `None` if it is not one.
///
/// `at_item_start` must be true only when `event` is the first inline event of
/// a list item. That is the sole position where the non-standard `[-]` and
/// `[>]` markers are recognised, and gating on it is also what keeps a `[-]`
/// written inside a fenced code block, a heading, or ordinary prose from
/// turning into a checkbox — none of those is a list item's first inline event.
fn task_marker_status(event: &Event<'_>, at_item_start: bool) -> Option<TaskStatus> {
    match event {
        // pulldown-cmark recognises `[ ]` and `[x]` natively.
        Event::TaskListMarker(true) => Some(TaskStatus::Done),
        Event::TaskListMarker(false) => Some(TaskStatus::Open),
        Event::Text(text) if at_item_start => split_extended_marker(text).map(|(status, _)| status),
        _ => None,
    }
}

/// Splits mbr's `[-]` (canceled) or `[>]` (moved elsewhere) marker off the
/// front of a list item's first text run, returning the status and the text
/// that follows it.
///
/// pulldown-cmark only understands `[ ]` and `[x]`, so these two reach the
/// renderer as ordinary text and mbr has to pick them out itself. The marker
/// must be followed by whitespace or end the run, matching the grammar in
/// [`crate::tasks`], so `[-]x` is not a checkbox.
pub(crate) fn split_extended_marker(text: &str) -> Option<(TaskStatus, &str)> {
    let rest = text
        .strip_prefix("[-]")
        .or_else(|| text.strip_prefix("[>]"))?;
    match rest.as_bytes().first() {
        None => Some((TaskStatus::Canceled, rest)),
        // One ASCII byte, so the split is always on a char boundary.
        Some(b' ' | b'\t') => Some((TaskStatus::Canceled, &rest[1..])),
        Some(_) => None,
    }
}

/// True for events that belong to a block's inline content.
///
/// A task's text span closes at the first event that is not one of these — a
/// nested `Start(List)`, the item's `End(Paragraph)`, or its `End(Item)` — so
/// the annotation chips land at the end of the task's own line rather than
/// after its subtasks.
fn is_inline_event(event: &Event<'_>) -> bool {
    match event {
        Event::Text(_)
        | Event::Code(_)
        | Event::InlineMath(_)
        | Event::DisplayMath(_)
        | Event::InlineHtml(_)
        | Event::FootnoteReference(_)
        | Event::SoftBreak
        | Event::HardBreak
        | Event::TaskListMarker(_) => true,
        Event::Start(tag) => matches!(
            tag,
            Tag::Emphasis
                | Tag::Strong
                | Tag::Strikethrough
                | Tag::Superscript
                | Tag::Subscript
                | Tag::Link { .. }
                | Tag::Image { .. }
        ),
        Event::End(tag) => matches!(
            tag,
            TagEnd::Emphasis
                | TagEnd::Strong
                | TagEnd::Strikethrough
                | TagEnd::Superscript
                | TagEnd::Subscript
                | TagEnd::Link
                | TagEnd::Image
        ),
        // `Event::Html` is a raw *block*, `Event::Rule` a thematic break.
        _ => false,
    }
}

/// Merged pass 1: parse markdown, extract headings with anchor IDs, detect
/// `--- {attrs}` rule patterns, and rewrite task list items -- all in a single
/// iteration over the parser output.
///
/// Returns (events, headings, section_attrs).
///
/// This merges what were previously separate passes (heading extraction loop +
/// `transform_rule_attrs`) into one. The rule-attrs detection uses a 3-element
/// look-back buffer: when we encounter `End(Paragraph)`, we check if the preceding
/// two events form the `Start(Paragraph), Text("em-dash + attrs")` pattern.
///
/// Task rewriting is folded in here rather than run as its own pass for two
/// reasons. The source line each checkbox came from is only knowable from the
/// parser's byte ranges, which exist nowhere else; and a separate pass would
/// have to allocate and move a second copy of the whole event vector, which
/// measured as most of the cost of the feature on a task-heavy document.
/// Everything else discards its range immediately.
///
/// # Task output shape
///
/// For `- [ ] fix **this** !! #bug @due(2026-08-05)` on line 1:
///
/// ```html
/// <li><input type="checkbox" class="mbr-task-check" id="mbr-task-1"
///            data-mbr-task-line="1" data-mbr-task-status="open" disabled>
/// <span class="mbr-task-text">fix <strong>this</strong></span>
/// <span class="mbr-task-pri mbr-task-pri-high" …></span>
/// <span class="mbr-task-tag">#bug</span>
/// <time class="mbr-task-due" datetime="2026-08-05">Aug 5</time></li>
/// ```
///
/// # Caveat: offsets are into the transformed source
///
/// The ranges index `markdown_input`, which is the wikilink-substituted source
/// rather than the file on disk. Line numbers survive that substitution because
/// `transform_wikilinks` only ever rewrites within a single line: a wikilink
/// that spans a line break is not a wikilink (see `wikilink::push_transformed`),
/// so no rewrite can add or remove a newline.
///
/// # Text lines and block lines
///
/// `text_lines` and `block_lines` are out-parameters rather than further tuple
/// fields: the return type is already at the limit of what reads. Each is filled
/// only when the caller passes a `recording()` table — [`TextLines`] exactly
/// when [`mark_incomplete_blocks`] will run, [`BlockLines`] exactly when the
/// page wants `data-mbr-line`. The two switches are independent, which is why
/// they are two tables.
fn collect_events_and_headings<'a>(
    markdown_input: &'a str,
    task_markup: TaskMarkup,
    text_lines: &mut TextLines,
    block_lines: &mut BlockLines,
    raw_html: crate::raw_html::RawHtmlPolicy,
) -> (
    Vec<Event<'a>>,
    Vec<HeadingInfo>,
    HashMap<usize, ParsedAttrs>,
) {
    let parser = crate::raw_html::RawHtmlFilter::new(
        TextMergeWithOffset::new(crate::frontmatter::parse_with_offsets(
            markdown_input,
            markdown_options(),
        )),
        raw_html,
    );

    let mut events = Vec::new();
    let mut headings = Vec::new();
    let mut anchor_ids: HashMap<String, usize> = HashMap::new();
    let mut in_heading_text: Option<String> = None;
    let mut section_attrs = HashMap::new();
    let mut section_index = 0;
    let mut hint_open = false;
    // Built on the first checkbox, so a document without tasks never scans for
    // newlines at all.
    let mut line_index: Option<LineIndex> = None;
    let mut at_item_start = false;
    let mut pending_task: Option<PendingTask> = None;
    let mut chat_block: Option<PendingChat> = None;

    for (event, range) in parser {
        // Computed once here rather than at each push site, and only when
        // somebody is going to read it: building the `LineIndex` is the whole
        // cost, and a document nobody will highlight or anchor must not pay it.
        // Either table wanting this event's line is enough to build the index —
        // and once built it is reused, so the two features together cost no more
        // than one.
        let source_line = if (text_lines.enabled && matches!(event, Event::Text(_)))
            || block_lines.wants(&event)
        {
            let index = line_index.get_or_insert_with(|| LineIndex::build(markdown_input));
            Some(index.line_of(range.start))
        } else {
            None
        };
        let was_at_item_start = at_item_start;
        // A loose list item wraps its content in a paragraph, so the marker
        // arrives one event later there than in a tight list.
        at_item_start = matches!(event, Event::Start(Tag::Item))
            || (at_item_start && matches!(event, Event::Start(Tag::Paragraph)));

        if task_markup == TaskMarkup::Render {
            if let Some(status) = task_marker_status(&event, was_at_item_start) {
                // A marker always opens a fresh item, so nothing should still
                // be open; closing defensively beats emitting a stray `<span>`.
                if let Some(open) = pending_task.take() {
                    close_task(&mut events, open);
                }
                let index = line_index.get_or_insert_with(|| LineIndex::build(markdown_input));
                let line = index.line_of(range.start);

                push_event(
                    &mut events,
                    text_lines,
                    block_lines,
                    Event::Html(CowStr::from(crate::html::task_checkbox_html(
                        status,
                        Some(line),
                    ))),
                    source_line,
                );
                push_event(
                    &mut events,
                    text_lines,
                    block_lines,
                    Event::Html(CowStr::from(crate::html::task_text_open(status))),
                    source_line,
                );

                let mut task = PendingTask {
                    text_at: Vec::new(),
                    breaks_at: Vec::new(),
                };
                // `[-]` / `[>]` are not parser-recognised markers: the checkbox
                // and the first run of display text arrive as one text event, so
                // the remainder has to be put back.
                if let Event::Text(text) = &event
                    && let Some((_, rest)) = split_extended_marker(text)
                {
                    task.text_at.push(events.len());
                    // The remainder is a slice of the same run, so it starts on
                    // the same source line the run did.
                    push_event(
                        &mut events,
                        text_lines,
                        block_lines,
                        Event::Text(CowStr::from(rest.to_string())),
                        source_line,
                    );
                }
                pending_task = Some(task);
                // The marker event itself is replaced, so it is never pushed.
                continue;
            }

            if let Some(task) = pending_task.as_mut() {
                if is_inline_event(&event) {
                    // Pushed here rather than falling through to the match, so
                    // the recorded index is provably the slot the run lands in.
                    // None of the arms below applies to a task's inline content:
                    // the heading arms need an open heading and the hint arm a
                    // `Start(Paragraph)` immediately behind, which the span-open
                    // event displaces.
                    match event {
                        Event::Text(_) => task.text_at.push(events.len()),
                        Event::SoftBreak | Event::HardBreak => task.breaks_at.push(events.len()),
                        _ => {}
                    }
                    push_event(&mut events, text_lines, block_lines, event, source_line);
                    continue;
                }
                // End of the task's own line: close the text span and emit the
                // chips before whatever block comes next (a nested subtask
                // list, the item's end, a second paragraph).
                if let Some(task) = pending_task.take() {
                    close_task(&mut events, task);
                }
            }
        }

        // --- ```chat blocks (see `push_chat_block`) ---
        // Placed after the task handling so a fence inside a task item has
        // already closed the task's span, exactly as any code block does.
        if let Some(chat) = chat_block.as_mut() {
            match event {
                Event::Text(text) => chat.source.push_str(&text),
                Event::End(TagEnd::CodeBlock) => {
                    if let Some(chat) = chat_block.take() {
                        push_chat_block(&mut events, text_lines, block_lines, &chat, raw_html);
                    }
                }
                // A code block holds nothing but text; nothing else can arrive.
                _ => {}
            }
            continue;
        }
        if let Event::Start(Tag::CodeBlock(CodeBlockKind::Fenced(info))) = &event
            && crate::chat::is_chat_info(info)
        {
            let fence_line = (text_lines.enabled || block_lines.enabled).then(|| {
                line_index
                    .get_or_insert_with(|| LineIndex::build(markdown_input))
                    .line_of(range.start)
            });
            chat_block = Some(PendingChat {
                source: String::new(),
                fence_line,
            });
            continue;
        }

        match &event {
            // --- Heading extraction ---
            Event::Start(Tag::Heading { .. }) => {
                in_heading_text = Some(String::new());
                push_event(&mut events, text_lines, block_lines, event, source_line);
            }
            // Heading label accumulation. `Event::Code` (inline code spans) and
            // `Event::InlineMath` carry visible heading text and must be
            // included, otherwise "The `main` function" yields the label
            // "The  function" and the anchor id `the--function`.
            //
            // Deliberately NOT accumulated: `Event::InlineHtml` (its payload is
            // raw markup like `<kbd>`, whose inner text already arrives as a
            // separate `Event::Text`) and `Event::FootnoteReference` (the label
            // is a citation marker, not part of the heading's name).
            Event::Text(text) | Event::Code(text) | Event::InlineMath(text)
                if in_heading_text.is_some() =>
            {
                if let Some(ref mut heading_text) = in_heading_text {
                    heading_text.push_str(text);
                }
                // `source_line` is `None` for the `Code` / `InlineMath` halves
                // of this pattern, so only the `Text` half is recorded.
                push_event(&mut events, text_lines, block_lines, event, source_line);
            }

            // --- remark-hint syntax detection (inline) ---
            // A paragraph whose first text run starts with `!> `/`?> `/`x> ` becomes the
            // matching GitHub-style alert blockquote (Tip/Warning/Caution).
            Event::Text(text) if matches!(events.last(), Some(Event::Start(Tag::Paragraph))) => {
                if let Some((kind, rest)) = detect_hint_prefix(text) {
                    // The `Start(Paragraph)` being replaced *is* recorded (under
                    // `ReviewLines::Emit`), so read its line before `pop_event`
                    // truncates the record, and give it to both synthesized
                    // block starts. `source_line` cannot be used for them: it is
                    // this `Text` event's line, computed only when `TextLines`
                    // is on, so under `--no-mark-incomplete` it is `None` and
                    // the alert would lose `data-mbr-line`. The hint prefix
                    // opens the paragraph, so both lines are the same anyway.
                    let block_line = block_lines.line_recorded_at(events.len() - 1);
                    pop_event(&mut events, text_lines, block_lines); // remove the Start(Paragraph)
                    push_event(
                        &mut events,
                        text_lines,
                        block_lines,
                        Event::Start(Tag::BlockQuote(Some(kind))),
                        block_line,
                    );
                    push_event(
                        &mut events,
                        text_lines,
                        block_lines,
                        Event::Start(Tag::Paragraph),
                        block_line,
                    );
                    // The hint prefix is stripped from the front of the same
                    // run, so the remainder is still on the run's line.
                    push_event(
                        &mut events,
                        text_lines,
                        block_lines,
                        Event::Text(CowStr::from(rest.to_owned())),
                        source_line,
                    );
                    hint_open = true;
                    continue;
                }
                push_event(&mut events, text_lines, block_lines, event, source_line);
            }
            Event::End(TagEnd::Heading(heading_level)) => {
                if let Some(text) = in_heading_text.take() {
                    let id = generate_anchor_id(&text, &mut anchor_ids);
                    let level_num = match heading_level {
                        HeadingLevel::H1 => 1,
                        HeadingLevel::H2 => 2,
                        HeadingLevel::H3 => 3,
                        HeadingLevel::H4 => 4,
                        HeadingLevel::H5 => 5,
                        HeadingLevel::H6 => 6,
                    };

                    headings.push(HeadingInfo {
                        level: level_num,
                        text: text.clone(),
                        id: id.clone(),
                    });

                    // Walk backward to find the matching Start(Heading) and inject the ID
                    for i in (0..events.len()).rev() {
                        if let Event::Start(Tag::Heading {
                            level,
                            id: _,
                            classes,
                            attrs,
                        }) = &events[i]
                        {
                            events[i] = Event::Start(Tag::Heading {
                                level: *level,
                                id: Some(CowStr::from(id)),
                                classes: classes.clone(),
                                attrs: attrs.clone(),
                            });
                            break;
                        }
                    }
                }
                push_event(&mut events, text_lines, block_lines, event, source_line);
            }

            // --- Rule attrs detection (inline) ---
            // Detect End(Paragraph) and look back for the 3-event pattern:
            //   Start(Paragraph), Text("em-dash + {attrs}"), End(Paragraph)
            Event::End(TagEnd::Paragraph) => {
                // Close an open remark-hint alert: emit the paragraph end followed by
                // the blockquote end. A hint paragraph never matches the em-dash rule
                // pattern, so handling it first is safe.
                if hint_open {
                    push_event(&mut events, text_lines, block_lines, event, source_line);
                    push_event(
                        &mut events,
                        text_lines,
                        block_lines,
                        Event::End(TagEnd::BlockQuote(None)),
                        source_line,
                    );
                    hint_open = false;
                    continue;
                }

                let len = events.len();
                // Need at least 2 prior events to form the pattern
                if len >= 2 {
                    let rule_attrs = match (&events[len - 2], &events[len - 1]) {
                        (Event::Start(Tag::Paragraph), Event::Text(text)) => {
                            section_rule_attrs(text)
                        }
                        _ => None,
                    };

                    if let Some(attrs) = rule_attrs {
                        // Detected on the rendered text, but parsed from the
                        // source: smart punctuation has rewritten the text
                        // (`--` → en dash, `'` → curly quote), which breaks
                        // `style="--pico-color:cyan"` and `key='v'`.
                        let parsed = ParsedAttrs::parse(
                            markdown_input
                                .get(range.clone())
                                .and_then(section_rule_source_attrs)
                                .unwrap_or(attrs),
                        );

                        // Remove the Start(Paragraph) and Text events. The Text
                        // is recorded, and the `Rule` pushed below reuses its
                        // slot, so the table has to shrink with the vector.
                        pop_event(&mut events, text_lines, block_lines); // Text
                        pop_event(&mut events, text_lines, block_lines); // Start(Paragraph)

                        // A leading attributed rule styles the first section
                        // rather than opening a second one: emitting a `Rule`
                        // here would leave section 0 empty (an empty first
                        // slide) and put the attributes on section 1. No
                        // `Rule` means the writer's count never advances, so
                        // index 0 is the one it opens with.
                        if let Some(attrs) = parsed
                            .as_ref()
                            .filter(|_| only_frontmatter(&events))
                            .filter(|_| !section_attrs.contains_key(&0))
                        {
                            debug_assert_eq!(section_index, 0);
                            section_attrs.insert(0, attrs.clone());
                            continue;
                        }

                        // Emit a Rule event instead
                        push_event(
                            &mut events,
                            text_lines,
                            block_lines,
                            Event::Rule,
                            source_line,
                        );
                        section_index += 1;

                        if let Some(attrs) = parsed {
                            section_attrs.insert(section_index, attrs);
                        }
                        // Skip pushing the End(Paragraph) event
                        continue;
                    }
                }
                push_event(&mut events, text_lines, block_lines, event, source_line);
            }

            // Track real Rule events for section counting
            Event::Rule => {
                section_index += 1;
                push_event(&mut events, text_lines, block_lines, event, source_line);
            }

            _ => {
                push_event(&mut events, text_lines, block_lines, event, source_line);
            }
        }
    }

    // A document that ends mid-item still has to close its span.
    if let Some(task) = pending_task.take() {
        close_task(&mut events, task);
    }

    (events, headings, section_attrs)
}

/// A ```` ```chat ```` fence whose text is still being collected.
struct PendingChat {
    source: String,
    /// The fence's 1-based source line; `None` when neither line table is
    /// recording, so a page nobody anchors never builds a [`LineIndex`].
    fence_line: Option<u32>,
}

/// Replaces a ```` ```chat ```` code block with bubble markup whose bodies are
/// **real markdown events**, spliced into the page's own stream.
///
/// # Why here and not in `html.rs`
///
/// A writer-side sub-render would be simpler, but it would see bodies after
/// [`process_all_events`] has run, so a relative link inside a bubble would
/// miss the trailing-slash link transform, `[[wikilinks]]` would not resolve,
/// images would not become media embeds, and backlinks / `errors.json` would
/// not see the links at all. Splicing events here sends bodies through every
/// later pass for free. Pass 1 is also the only place source lines exist.
///
/// # Invariants this must keep
///
/// * Every push goes through [`push_event`], with the body's real source line
///   (fence line + 1 + the body's line within the block), so [`TextLines`] and
///   [`BlockLines`] stay strictly ascending and point where a reader expects.
///   Content lines map 1:1 to source lines even inside a list item or
///   blockquote: the parser strips the container prefix but never a newline.
/// * Body events bypass pass 1's own arms. Body headings therefore get no
///   generated id and stay out of the page TOC (a bubble is not a section of
///   the document); `[ ]` stays a plain disabled checkbox (the task index skips
///   code fences, so wiring it would advertise a task nothing can find).
/// * `Event::Rule` becomes a literal `<hr />`: `html.rs` turns a top-level
///   rule into a `</section><section>` split — which would close the section
///   from inside the bubble's `<div>` — and both sides count rules to number
///   `--- {attrs}` sections, so a body rule would shift every later section's
///   attributes by one.
/// * Metadata blocks are disabled for bodies, so a body starting with `---`
///   is a rule rather than a second frontmatter block.
///
/// Wikilinks: plain `[[Note]]` and `[[Tags:x]]` both arrive as
/// `LinkType::WikiLink` from pulldown-cmark itself and are resolved in
/// `process_event`, so no pre-pass is needed. The `transform_wikilinks`
/// pre-pass skips fences (and so these bodies); what it adds over the native
/// path is only `[[Source:value|label]]` label handling.
fn push_chat_block<'a>(
    events: &mut Vec<Event<'a>>,
    text_lines: &mut TextLines,
    block_lines: &mut BlockLines,
    chat: &PendingChat,
    raw_html: crate::raw_html::RawHtmlPolicy,
) {
    use crate::chat::{self, ChatItem};

    // The fence's content starts on the line after the fence.
    let content_line = chat.fence_line.map(|line| line.saturating_add(1));
    // Only the review feature reads the container's `data-mbr-line`; it would
    // otherwise be noise — and under `TermsOnly` it would number a non-term.
    let review_line = chat
        .fence_line
        .filter(|_| block_lines.numbers_every_block());
    let source_index = content_line.map(|_| LineIndex::build(&chat.source));
    // 1-based source line of byte `offset` in the block's text.
    let line_at = |offset: usize| -> Option<u32> {
        let base = content_line?;
        let within = source_index.as_ref()?.line_of(offset);
        Some(base.saturating_add(within - 1))
    };
    let html = |events: &mut Vec<Event<'a>>,
                text_lines: &mut TextLines,
                block_lines: &mut BlockLines,
                html: String| {
        push_event(
            events,
            text_lines,
            block_lines,
            Event::Html(CowStr::from(html)),
            None,
        );
    };

    html(
        events,
        text_lines,
        block_lines,
        chat::open_html(review_line),
    );
    for item in chat::parse(&chat.source) {
        let text_is_comment = matches!(item, ChatItem::Comment { .. });
        match item {
            ChatItem::Message(message) => {
                html(
                    events,
                    text_lines,
                    block_lines,
                    chat::message_open_html(&message),
                );
                push_chat_markdown(
                    events,
                    text_lines,
                    block_lines,
                    &message.body,
                    line_at(message.body_offset),
                    raw_html,
                );
                html(
                    events,
                    text_lines,
                    block_lines,
                    chat::message_close_html(&message),
                );
            }
            ChatItem::Delimiter => html(
                events,
                text_lines,
                block_lines,
                chat::DELIMITER_HTML.to_string(),
            ),
            ChatItem::Comment { text, offset } | ChatItem::Markdown { text, offset } => {
                let open = if text_is_comment {
                    chat::COMMENT_OPEN_HTML
                } else {
                    chat::MARKDOWN_OPEN_HTML
                };
                html(events, text_lines, block_lines, open.to_string());
                push_chat_markdown(
                    events,
                    text_lines,
                    block_lines,
                    &text,
                    line_at(offset),
                    raw_html,
                );
                html(
                    events,
                    text_lines,
                    block_lines,
                    chat::CLOSE_HTML.to_string(),
                );
            }
        }
    }
    html(
        events,
        text_lines,
        block_lines,
        chat::CLOSE_HTML.to_string(),
    );
}

/// Parses one chat body (or the markdown between bubbles) and pushes its events.
///
/// `first_line` is the source line of `text`'s first byte, `None` when no line
/// table is recording.
///
/// Footnotes are off: each body is a parse of its own, so its footnote ids
/// (`[^1]` → `#fn-1`) would repeat those of other bubbles and of the page, and
/// its footnote list would land inside the bubble. A `[^1]` there stays text.
fn push_chat_markdown<'a>(
    events: &mut Vec<Event<'a>>,
    text_lines: &mut TextLines,
    block_lines: &mut BlockLines,
    text: &str,
    first_line: Option<u32>,
    raw_html: crate::raw_html::RawHtmlPolicy,
) {
    let options = markdown_options()
        - Options::ENABLE_YAML_STYLE_METADATA_BLOCKS
        - Options::ENABLE_PLUSES_DELIMITED_METADATA_BLOCKS
        - Options::ENABLE_FOOTNOTES
        - Options::ENABLE_OLD_FOOTNOTES;
    let index = first_line.map(|_| LineIndex::build(text));
    let parser = crate::raw_html::RawHtmlFilter::new(
        TextMergeWithOffset::new(MDParser::new_ext(text, options).into_offset_iter()),
        raw_html,
    );
    for (event, range) in parser {
        let wants_line =
            (text_lines.enabled && matches!(event, Event::Text(_))) || block_lines.wants(&event);
        let line = match (first_line, &index) {
            (Some(base), Some(index)) if wants_line => {
                Some(base.saturating_add(index.line_of(range.start) - 1))
            }
            _ => None,
        };
        let event = match event {
            Event::Rule => Event::Html(CowStr::Borrowed("<hr />\n")),
            // The body is a temporary; the page's events outlive it.
            other => other.into_static(),
        };
        push_event(events, text_lines, block_lines, event, line);
    }
}

/// A task item whose checkbox has been emitted and whose text span is still open.
struct PendingTask {
    /// Positions in the output of the text runs making up the display text.
    ///
    /// Collected rather than stripped as they arrive: the annotation grammar
    /// has end-anchored rules (the trailing `> YYYY-MM-DD`, the whitespace
    /// collapse), so no run can be rewritten until the last one has been seen.
    text_at: Vec<usize>,
    /// Positions in the output of the line breaks inside the task's paragraph,
    /// in order. They split the task line from its continuation lines, which
    /// is where an org / Logseq planning line (`SCHEDULED: <…>`) sits.
    breaks_at: Vec<usize>,
}

/// Closes an open task: strips the annotations out of its text runs, rewrites
/// them in place, and appends the closing span plus the annotation chips.
///
/// # Why this may bypass `push_event`
///
/// The only events it appends are `Event::Html`, which is neither an
/// `Event::Text` nor a block start, so it owes neither [`TextLines`] nor
/// [`BlockLines`] a record. Anything block-shaped added here in future must go
/// through [`push_event`] instead, or the `data-mbr-line` table will address the
/// wrong slots from that point on.
fn close_task(output: &mut Vec<Event<'_>>, task: PendingTask) {
    let planning = take_planning_lines(output, &task);
    let (stripped, mut annotations) = {
        let runs: Vec<&str> = task
            .text_at
            .iter()
            .filter(|index| !planning.consumed.contains(index))
            .map(|&index| match &output[index] {
                Event::Text(text) => text.as_ref(),
                // Only text events are recorded, so this is unreachable.
                _ => "",
            })
            .collect();
        tasks::strip_annotations_across_runs(&runs)
    };
    for found in &planning.lines {
        annotations.absorb_planning(found);
    }

    let kept = task
        .text_at
        .iter()
        .filter(|index| !planning.consumed.contains(index));
    for (&index, text) in kept.zip(stripped) {
        output[index] = Event::Text(CowStr::from(text));
    }

    output.push(Event::Html(CowStr::from(crate::html::TASK_TEXT_CLOSE)));
    let chips = crate::html::task_annotations_html(&annotations);
    if !chips.is_empty() {
        output.push(Event::Html(CowStr::from(chips)));
    }
}

/// The org / Logseq planning lines [`take_planning_lines`] lifted out of a task.
struct TakenPlanning {
    /// Their dates, in source order.
    lines: Vec<tasks::Planning>,
    /// Output positions of the text runs they occupied, now emptied.
    consumed: Vec<usize>,
}

/// Lifts the planning lines (`SCHEDULED: <…>`, `DEADLINE: <…>`) out of a
/// task's continuation lines, blanking each line's text run and the line break
/// in front of it so neither reaches the page.
///
/// The rule is the scanner's (`tasks::scan_source_tasks_with_markers`): only
/// the lines directly after the task line count, and the first line that is
/// not a planning line ends the search. A planning line is a whole source line
/// holding nothing but entries, so here it is a line of exactly **one** text
/// run — a line with inline markup in it is not one.
///
/// Blanking replaces rather than removes, so every recorded output position
/// (the `TextLines` and `BlockLines` tables index by it) stays valid. The break
/// becomes an empty `Event::Html`, which owes neither table a record, for the
/// reason given on [`close_task`].
fn take_planning_lines(output: &mut [Event<'_>], task: &PendingTask) -> TakenPlanning {
    let mut taken = TakenPlanning {
        lines: Vec::new(),
        consumed: Vec::new(),
    };
    for (n, &line_break) in task.breaks_at.iter().enumerate() {
        let line_end = task.breaks_at.get(n + 1).copied().unwrap_or(output.len());
        let run = line_break + 1;
        let planning = match output.get(run..line_end) {
            Some([Event::Text(text)]) => tasks::parse_planning_line(text),
            _ => None,
        };
        let Some(planning) = planning else { break };
        taken.lines.push(planning);
        taken.consumed.push(run);
        output[run] = Event::Text(CowStr::Borrowed(""));
        output[line_break] = Event::Html(CowStr::Borrowed(""));
    }
    taken
}

/// Everything a full render needs besides the markdown text itself.
///
/// Shared by [`render_str`], [`render_sync`] and [`render_with_cache`], which
/// differ only in where the text comes from and in whether bare URLs may be
/// fetched over the network (see [`render_with_cache`]).
pub struct RenderOptions<'a> {
    /// Repository root, for resolving links and media.
    pub root_path: &'a Path,
    /// OpenGraph enrichment timeout. `0` disables it: no fetches and no
    /// cached network results. No-network embeds are produced regardless.
    pub oembed_timeout_ms: u64,
    pub link_transform_config: LinkTransformConfig,
    /// Shared OpenGraph cache: read by every entry point, written only by the
    /// async one, which is the only one that fetches.
    pub oembed_cache: Option<Arc<OembedCache>>,
    /// True in server/GUI mode, false in build/CLI mode.
    pub server_mode: bool,
    /// True when dynamic video transcoding is enabled.
    pub transcode_enabled: bool,
    /// Valid tag source names for `[[Source:value]]` wikilink transformation.
    pub valid_tag_sources: HashSet<String>,
    /// Whether to emit `data-mbr-line` on block elements.
    pub review: ReviewLines,
    /// Whether to highlight TK/TODO/FIXME/XXX (pass 3).
    pub mark_incomplete: bool,
    pub incomplete_markers: &'a [String],
    pub wikilink_index: Option<Arc<WikilinkIndex>>,
    /// Render ```` ```latex ````/`katex`/`math`/`asciimath` fences as display
    /// math (`HtmlConfig::enable_math_fences`). True wherever the page loads
    /// KaTeX (server, GUI, static build, CLI); QuickLook turns it off so a
    /// preview, which has no KaTeX, keeps a highlighted code block.
    pub math_fences: bool,
    /// Render ```` ```csv ````/`tsv`/`psv`/`ssv` fences as tables
    /// (`HtmlConfig::enable_data_fences`, [`crate::tabular`]). Needs no
    /// script, so every caller turns it on, QuickLook included; off keeps
    /// them ordinary code blocks.
    pub data_fences: bool,
    /// What to do with HTML the author wrote in the note (`raw_html` in
    /// config). Applied to the parser's events only, never to mbr's own
    /// markup; see [`crate::raw_html`].
    pub raw_html: crate::raw_html::RawHtmlPolicy,
    /// Claimed fence languages and collapsed fences (`claimed_languages`,
    /// `collapsed_fences` in config; see [`crate::fences`]).
    /// [`crate::fences::FenceRules::NONE`] changes nothing.
    pub fences: crate::fences::FenceRules,
}

/// Rewrites the URL-valued Reveal.js background attributes of every
/// `--- {attrs}` section through [`transform_link`], exactly as an image's
/// `dest_url` is rewritten in pass 2.
///
/// Pages are served at trailing-slash URLs (`deck.md` → `/deck/`), so an
/// authored `data-background-image="images/x.png"` left verbatim resolves to
/// `/deck/images/x.png` — a 404 — while `![](images/x.png)` on the same page
/// works. Running the image transform keeps the two in agreement in server,
/// static-build (`url_depth`) and QuickLook rendering alike.
///
/// - `data-background-image`, `data-background-iframe`: one URL.
/// - `data-background-video`: a comma-separated list, each item rewritten.
/// - `data-background`: Reveal's shorthand, which is a URL only when Reveal
///   itself would treat it as one ([`is_reveal_background_url`]); a colour or
///   gradient is left alone.
///
/// External, root-relative and anchor values are untouched because
/// [`transform_link`] leaves them untouched.
fn transform_section_background_urls(
    section_attrs: HashMap<usize, ParsedAttrs>,
    config: &LinkTransformConfig,
) -> HashMap<usize, ParsedAttrs> {
    section_attrs
        .into_iter()
        .map(|(index, attrs)| {
            let rewritten = attrs
                .attrs
                .into_iter()
                .map(|(key, value)| {
                    let value = value.map(|v| transform_background_attr(&key, v, config));
                    (key, value)
                })
                .collect();
            (
                index,
                ParsedAttrs {
                    attrs: rewritten,
                    ..attrs
                },
            )
        })
        .collect()
}

/// The rewrite for one section attribute; anything not a background URL is
/// returned as is.
fn transform_background_attr(key: &str, value: String, config: &LinkTransformConfig) -> String {
    match key.to_ascii_lowercase().as_str() {
        "data-background-image" | "data-background-iframe" => transform_asset_url(&value, config),
        // A `data:` URL carries its own commas; splitting it would mangle the
        // payload (`data:…;base64,../AAAA`).
        "data-background-video"
            if value
                .trim_start()
                .get(..5)
                .is_some_and(|s| s.eq_ignore_ascii_case("data:")) =>
        {
            value
        }
        "data-background-video" => value
            .split(',')
            .map(|item| {
                let trimmed = item.trim();
                if trimmed.is_empty() {
                    item.to_string()
                } else {
                    // Keep the author's spacing around each comma.
                    let start = item.len() - item.trim_start().len();
                    let end = start + trimmed.len();
                    format!(
                        "{}{}{}",
                        &item[..start],
                        transform_asset_url(trimmed, config),
                        &item[end..]
                    )
                }
            })
            .collect::<Vec<_>>()
            .join(","),
        "data-background" if is_reveal_background_url(&value) => {
            transform_asset_url(&value, config)
        }
        _ => value,
    }
}

/// Whether Reveal.js treats a `data-background` shorthand value as an image
/// URL rather than a CSS background.
///
/// Mirrors Reveal's own test (`backgrounds.js`): a value starting with
/// `http`, `file` or `//`, or containing an image extension followed by
/// `?`, `#`, whitespace or the end. Anything else (`#336`, `red`,
/// `rgb(…)`, `linear-gradient(…)`) is assigned to `style.background` by
/// Reveal and must not be rewritten. Case-insensitive, like Reveal's `/gi`.
pub(crate) fn is_reveal_background_url(value: &str) -> bool {
    const IMAGE_EXTENSIONS: [&str; 7] = ["svg", "png", "jpg", "jpeg", "gif", "bmp", "webp"];
    let lower = value.to_ascii_lowercase();
    if ["http", "file", "//"].iter().any(|p| lower.starts_with(p)) {
        return true;
    }
    lower.match_indices('.').any(|(dot, _)| {
        let rest = &lower[dot + 1..];
        IMAGE_EXTENSIONS.iter().any(|ext| {
            rest.strip_prefix(ext).is_some_and(|after| {
                after
                    .chars()
                    .next()
                    .is_none_or(|c| c == '?' || c == '#' || c.is_whitespace())
            })
        })
    })
}

/// A quoted `src`, `srcset`, `href` or `poster` attribute in raw HTML. The
/// name must stand alone — preceded by whitespace or the start of the chunk —
/// so `data-src=`, `data-srcset=` and `xlink:href=` do not match. Group 1 is
/// everything up to the opening quote, group 2 the attribute name, group 3 a
/// double-quoted value, group 4 a single-quoted one.
pub(crate) static HTML_URL_ATTR: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?i)((?:^|\s)(srcset|src|href|poster)\s*=\s*)(?:"([^"]*)"|'([^']*)')"#)
        .expect("HTML_URL_ATTR is a valid regex")
});

/// Whether `html` names any attribute [`HTML_URL_ATTR`] can match, ASCII
/// case-insensitively. A byte scan, so the common chunk (`<div>`, `</p>`)
/// never reaches the regex and nothing is allocated. `srcset` needs no entry
/// of its own: it contains `src`.
fn mentions_url_attr(html: &str) -> bool {
    const NAMES: [&[u8]; 3] = [b"src", b"href", b"poster"];
    let bytes = html.as_bytes();
    NAMES.iter().any(|name| {
        bytes
            .windows(name.len())
            .any(|window| window.eq_ignore_ascii_case(name))
    })
}

/// Rewrites the relative URLs of quoted `src`, `srcset`, `href` and `poster`
/// attributes in a chunk of raw HTML through [`transform_link`], exactly as
/// pass 2 rewrites a markdown image or link — the raw-HTML counterpart of
/// [`transform_section_background_urls`]. A `srcset` is a list of candidates
/// (`a.png 1x, b.png 2x`): each candidate's URL is transformed on its own and
/// its descriptor and separators kept (see [`url_path::rewrite_srcset`]), so a
/// `<picture>`'s dark-mode `<source>` resolves like its `<img>`.
///
/// Pages are served at trailing-slash URLs (`README.md` → `/README/`), so a
/// README's `<img src="docs/images/x.png">` left verbatim resolves to
/// `/README/docs/images/x.png`, while `![](docs/images/x.png)` beside it
/// works. Values are HTML: entities are decoded before the transform and the
/// result is re-escaped for its quote. External and anchor values are left
/// alone by [`transform_link`], a root-relative one only gains its canonical
/// spelling (`/x.md` or a page's `/x` → `/x/`; relativized in build mode), and
/// a value it does not change keeps its authored bytes; with nothing changed
/// the chunk is returned borrowed.
///
/// Known limits, accepted: an attribute whose name and value sit on different
/// lines is not matched (pulldown-cmark hands an HTML block over a line at a
/// time); unquoted values are left alone, as are `srcset` URLs containing
/// commas (see [`url_path::srcset_url_spans`]); a `<script>`/`<style>`
/// body containing `src="…"` is rewritten too (harmless for the absolute URLs
/// such bodies normally hold).
fn transform_raw_html_urls<'h>(html: &'h str, config: &LinkTransformConfig) -> Cow<'h, str> {
    if !mentions_url_attr(html) {
        return Cow::Borrowed(html);
    }
    let mut rewritten: Option<String> = None;
    let mut copied_to = 0;
    for caps in HTML_URL_ATTR.captures_iter(html) {
        let (value, double_quoted) = match (caps.get(3), caps.get(4)) {
            (Some(v), _) => (v, true),
            (None, Some(v)) => (v, false),
            (None, None) => continue,
        };
        let decoded = html_escape::decode_html_entities(value.as_str());
        let is_srcset = caps
            .get(2)
            .is_some_and(|name| name.as_str().eq_ignore_ascii_case("srcset"));
        let transformed = if is_srcset {
            match url_path::rewrite_srcset(&decoded, |url| {
                let transformed = transform_asset_url(url, config);
                (transformed != url).then_some(transformed)
            }) {
                Cow::Borrowed(_) => continue,
                Cow::Owned(rewritten) => rewritten,
            }
        } else {
            // `href` is followed, `src`/`poster` are loaded.
            let is_href = caps
                .get(2)
                .is_some_and(|name| name.as_str().eq_ignore_ascii_case("href"));
            let transformed = if is_href {
                transform_link(&decoded, config)
            } else {
                transform_asset_url(&decoded, config)
            };
            if transformed == decoded {
                continue;
            }
            transformed
        };
        let escaped = if double_quoted {
            html_escape::encode_double_quoted_attribute(&transformed)
        } else {
            html_escape::encode_single_quoted_attribute(&transformed)
        };
        let out = rewritten.get_or_insert_with(|| String::with_capacity(html.len() + 16));
        out.push_str(&html[copied_to..value.start()]);
        out.push_str(&escaped);
        copied_to = value.end();
    }
    match rewritten {
        Some(mut out) => {
            out.push_str(&html[copied_to..]);
            Cow::Owned(out)
        }
        None => Cow::Borrowed(html),
    }
}

/// Pass 1's output plus the state passes 2 and 3 read back.
///
/// Bundled so the async and sync entry points cannot drift apart between
/// passes: everything that differs between them happens between
/// [`first_pass`] and [`finish_render`].
struct FirstPass<'a> {
    events: Vec<Event<'a>>,
    headings: Vec<HeadingInfo>,
    section_attrs: HashMap<usize, ParsedAttrs>,
    marker_rule: Option<Arc<MarkerRule>>,
    text_lines: TextLines,
    block_lines: BlockLines,
}

/// Strips a leading BOM and substitutes `[[Source:value]]` tag wikilinks with
/// standard markdown links, which must happen before the parser sees the text.
pub(crate) fn prepare_source<'s>(
    source: &'s str,
    valid_tag_sources: &HashSet<String>,
) -> Cow<'s, str> {
    let source = strip_bom(source);
    if valid_tag_sources.is_empty() {
        Cow::Borrowed(source)
    } else {
        Cow::Owned(transform_wikilinks(source, valid_tag_sources))
    }
}

/// Pass 1 of a full render.
///
/// A single merged pass: collect events, extract headings with anchor IDs,
/// detect `--- {attrs}` rule patterns, and rewrite task list items (merging
/// what were previously the heading extraction loop, transform_rule_attrs and
/// a separate task pass into one iteration). Running the task rewrite here
/// rather than after `process_all_events` also means the annotations are gone
/// before text is counted for readability and scanned for bare URLs.
///
/// The marker rule is fetched *before* pass 1 because it decides whether pass 1
/// has to record the source line of every text run for pass 3. `cached`, not
/// `new`: compiling the pattern costs ~80µs, which is several times a small
/// page's entire render, and this runs per page.
fn first_pass<'a>(markdown_input: &'a str, opts: &RenderOptions<'_>) -> FirstPass<'a> {
    let marker_rule = opts
        .mark_incomplete
        .then(|| MarkerRule::cached(opts.incomplete_markers))
        .flatten();
    let mut text_lines = if marker_rule.is_some() {
        TextLines::recording()
    } else {
        TextLines::disabled()
    };
    // Independent of the marker rule: `review_enabled` and `mark_incomplete` are
    // separate switches, which is why these are two tables.
    let mut block_lines = BlockLines::for_mode(opts.review);
    let (events, headings, section_attrs) = collect_events_and_headings(
        markdown_input,
        TaskMarkup::Render,
        &mut text_lines,
        &mut block_lines,
        opts.raw_html,
    );
    FirstPass {
        events,
        headings,
        section_attrs,
        marker_rule,
        text_lines,
        block_lines,
    }
}

/// Passes 2 and 3 of a full render, then HTML generation.
///
/// `prefetched_oembed` is the only input that differs between the entry
/// points; `file` only names the file in diagnostics.
fn finish_render(
    first: FirstPass<'_>,
    markdown_input: &str,
    file: &Path,
    prefetched_oembed: HashMap<String, PageInfo>,
    opts: RenderOptions<'_>,
) -> Result<MarkdownRenderResult, MarkdownError> {
    let FirstPass {
        events,
        headings,
        section_attrs,
        marker_rule,
        text_lines,
        mut block_lines,
    } = first;

    // Detect if the first heading is an H1 (used for conditional title rendering in templates)
    let has_h1 = headings.first().is_some_and(|h| h.level == 1);

    // Read before `opts` is taken apart by pass 2.
    let math_fences = opts.math_fences;
    let data_fences = opts.data_fences;
    let raw_html = opts.raw_html;
    let fences = opts.fences;

    // A gist embed is a `<script>` from gist.github.com: under a raw-HTML
    // policy that keeps an author's scripts out, a bare gist URL must not
    // bring one in. It stays a plain link.
    let mut prefetched_oembed = prefetched_oembed;
    if raw_html != crate::raw_html::RawHtmlPolicy::Passthrough {
        prefetched_oembed.retain(|_, info| !info.embeds_script());
    }

    // Pass 2: process events through our custom logic (link transforms, media embeds, etc.)
    let (processed_events, state) = process_all_events(
        events,
        opts.root_path,
        file,
        opts.link_transform_config,
        prefetched_oembed,
        opts.server_mode,
        opts.transcode_enabled,
        opts.valid_tag_sources,
        opts.wikilink_index,
    );

    // Section attributes are parsed in pass 1, before any link context exists;
    // their Reveal.js background URLs get the same rewrite as an image source.
    let section_attrs =
        transform_section_background_urls(section_attrs, &state.link_transform_config);
    // A grid layout from frontmatter takes each section's `area=` (crate::grid).
    let (section_attrs, grid) = grid_sections(&state.metadata_parsed, section_attrs, file);
    // Author attributes on an element mbr writes: no event handlers or script
    // URLs unless raw HTML passes through.
    let section_attrs = crate::raw_html::filter_section_attrs(section_attrs, raw_html);

    // Pass 3 (optional): highlight TK/TODO/FIXME/XXX. Off by default in build
    // mode. It also re-keys `block_lines` onto its own output; skipping it
    // leaves the pass-1 keying, which is correct because passes 1 and 2 are 1:1.
    let mut processed_events = match &marker_rule {
        Some(rule) => mark_incomplete_blocks(processed_events, rule, &text_lines, &mut block_lines),
        None => processed_events,
    };

    // The note's `type:`, which decides which fences render collapsed. Only
    // looked up when a rule could use it.
    let note_type = if fences == crate::fences::FenceRules::NONE {
        None
    } else {
        note_type_of(&state.metadata_parsed)
    };
    // Collapsed regions between marker comments, and the raw-HTML policy for
    // any marker that does not bound one (crate::fences).
    resolve_region_markers(
        &mut processed_events,
        &fences,
        note_type.as_deref(),
        raw_html,
    );
    let html_config = crate::html::HtmlConfig {
        enable_math_fences: math_fences,
        enable_data_fences: data_fences,
        fences,
        note_type,
        grid,
        ..crate::html::HtmlConfig::mbr_with_attrs_and_block_lines(
            section_attrs,
            block_lines.into_entries(),
        )
    };

    // Generate HTML output and extract frontmatter
    finalize_render(
        processed_events,
        state,
        html_config,
        markdown_input,
        headings,
        has_h1,
    )
}

/// The marker-comment HTML blocks of `events` (`Start(HtmlBlock)`, the
/// comment, `End(HtmlBlock)`), by index of the comment and its name.
fn marker_blocks(events: &[Event<'_>]) -> Vec<(usize, String)> {
    events
        .windows(3)
        .enumerate()
        .filter_map(|(i, window)| match window {
            [
                Event::Start(Tag::HtmlBlock),
                Event::Html(html),
                Event::End(TagEnd::HtmlBlock),
            ] => crate::fences::marker_name(html).map(|name| (i + 1, name.to_string())),
            _ => None,
        })
        .collect()
}

/// Whether the events strictly between two markers are whole blocks at one
/// level: every `Start` closed by its `End` inside, none closing an element
/// opened before, and no top-level `---` (which would end the `<section>`
/// inside the `<details>`).
fn encloses_whole_blocks(events: &[Event<'_>]) -> bool {
    let mut depth: usize = 0;
    for event in events {
        match event {
            Event::Start(_) => depth += 1,
            Event::End(_) => match depth.checked_sub(1) {
                Some(d) => depth = d,
                None => return false,
            },
            Event::Rule if depth == 0 => return false,
            _ => {}
        }
    }
    depth == 0
}

/// Turns each properly enclosed collapsed region (crate::fences) into a
/// closed `<details>`, by rewriting its two marker comments in place (the
/// event count is unchanged, so source-line keys stay aligned). A marker
/// that bounds no region — another note type, no partner, nested in a region
/// of the same kind, or not enclosing whole blocks — gets exactly what the
/// raw-HTML policy would have made of it: kept (passthrough), else nothing
/// (sanitize drops a comment; escape shows no comment text).
fn resolve_region_markers(
    events: &mut [Event<'_>],
    fences: &crate::fences::FenceRules,
    note_type: Option<&str>,
    raw_html: crate::raw_html::RawHtmlPolicy,
) {
    let markers = marker_blocks(events);
    if markers.is_empty() {
        return;
    }
    let regions: Vec<&crate::fences::CollapsedRegion> = fences.regions_for(note_type).collect();
    let mut used = vec![false; markers.len()];
    for region in &regions {
        // This region's markers in order. A group runs from a start at depth
        // 0 back to depth 0; only a group of exactly one start and one end
        // is a region. Deeper groups (nested), a stray end and an
        // unterminated start collapse nothing.
        let mut group: Vec<usize> = Vec::new();
        let mut depth: usize = 0;
        for (index, (_, name)) in markers.iter().enumerate() {
            if used[index] {
                continue;
            }
            if *name == region.start {
                depth += 1;
                group.push(index);
            } else if *name == region.end && depth > 0 {
                depth -= 1;
                group.push(index);
                if depth == 0 {
                    if let [open, close] = group[..] {
                        let (start, end) = (markers[open].0, markers[close].0);
                        if encloses_whole_blocks(&events[start + 2..end - 1]) {
                            let summary = pulldown_cmark_escape_text(region.summary_text());
                            events[start] = Event::Html(CowStr::from(format!(
                                "<details class=\"mbr-region-collapsed\"><summary>{summary}</summary>\n"
                            )));
                            events[end] = Event::Html(CowStr::from("</details>\n"));
                            used[open] = true;
                            used[close] = true;
                        }
                    }
                    group.clear();
                }
            }
        }
    }
    if raw_html == crate::raw_html::RawHtmlPolicy::Passthrough {
        return;
    }
    // Sanitize drops a comment and Escape shows nothing of one
    // (`raw_html::escape_fragment`), so a lone marker block was nothing.
    for (index, (at, _)) in markers.iter().enumerate() {
        if !used[index] {
            events[*at] = Event::Html(CowStr::Borrowed(""));
        }
    }
}

/// `text` escaped for HTML element content.
fn pulldown_cmark_escape_text(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    // Writing to a String cannot fail.
    let _ = pulldown_cmark_escape::escape_html_body_text(&mut escaped, text);
    escaped
}

/// A note's `type:` from its parsed frontmatter, trimmed; `None` when it has
/// none, it is blank or it is not a string.
fn note_type_of(metadata: &Option<Yaml>) -> Option<String> {
    frontmatter_string(metadata, "type")
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

/// The string value of the top-level frontmatter `key`, if it is one.
fn frontmatter_string<'y>(metadata: &'y Option<Yaml>, key: &str) -> Option<&'y str> {
    let Some(Yaml::Hash(map)) = metadata else {
        return None;
    };
    match map.get(&Yaml::String(key.to_string())) {
        Some(Yaml::String(value)) => Some(value),
        _ => None,
    }
}

/// The note's grid layout ([`crate::grid`]) from its `grid-template`,
/// `grid-gap` and `grid-template-narrow` frontmatter, and the section
/// attributes without the `area=` each section used to pick its area. Without
/// a `grid-template` (or with one that is refused, logged at WARN naming
/// `file`), the attributes are returned untouched and there is no grid. A
/// refused `grid-template-narrow` is dropped with a WARN (the wide grid still
/// applies), and one whose area names differ from the wide template's is
/// kept with a WARN.
fn grid_sections(
    metadata: &Option<Yaml>,
    mut section_attrs: HashMap<usize, ParsedAttrs>,
    file: &Path,
) -> (
    HashMap<usize, ParsedAttrs>,
    Option<crate::html::GridSections>,
) {
    let Some(template) = frontmatter_string(metadata, "grid-template") else {
        return (section_attrs, None);
    };
    let gap = frontmatter_string(metadata, "grid-gap");
    let mut layout = match crate::grid::GridLayout::new(template, gap) {
        Ok(layout) => layout,
        Err(error) => {
            tracing::warn!("{}: grid layout ignored: {error}", file.display());
            return (section_attrs, None);
        }
    };
    if let Some(narrow) = frontmatter_string(metadata, "grid-template-narrow") {
        if let Err(error) = layout.set_narrow(narrow) {
            tracing::warn!("{}: narrow grid layout ignored: {error}", file.display());
        } else if let Some(mismatch) = layout.narrow_area_mismatch() {
            tracing::warn!("{}: {mismatch}", file.display());
        }
    }
    let explicit: HashMap<usize, String> = section_attrs
        .iter_mut()
        .filter_map(|(index, attrs)| {
            let at = attrs
                .attrs
                .iter()
                .position(|(key, _)| key.eq_ignore_ascii_case("area"))?;
            let (_, value) = attrs.attrs.remove(at);
            let name = value.unwrap_or_default();
            if crate::grid::is_area_name(&name) {
                Some((*index, name))
            } else {
                tracing::warn!(
                    "{}: {}",
                    file.display(),
                    crate::grid::GridError::AreaName { name }
                );
                None
            }
        })
        .collect();
    let grid = crate::html::GridSections {
        container_style: layout.container_style(),
        has_narrow: layout.has_narrow(),
        areas: layout.section_areas(&explicit),
    };
    (section_attrs, Some(grid))
}

/// Renders markdown text to HTML, synchronously and without network access.
///
/// The one full-render pipeline: [`render_sync`] is this plus a file read, and
/// [`render_with_cache`] shares every pass and differs only in fetching
/// OpenGraph metadata over the network.
///
/// No-network embeds (YouTube, Giphy, GitHub gist, and bare-URL media) ARE
/// produced — they are pure CPU (regex/string) and require no I/O, so they
/// work regardless of `oembed_timeout_ms`. OpenGraph results are never fetched
/// here; when `oembed_timeout_ms > 0` and a cache is present, previously cached
/// network results are merged in.
///
/// `file` only names the source in diagnostics (e.g. a YAML frontmatter parse
/// warning); it is never read.
pub fn render_str(
    source: &str,
    file: &Path,
    opts: RenderOptions<'_>,
) -> Result<MarkdownRenderResult, MarkdownError> {
    let markdown_input = prepare_source(source, &opts.valid_tag_sources);
    let first = first_pass(&markdown_input, &opts);

    let mut prefetched_oembed = collect_local_embeds(&first.events);
    if opts.oembed_timeout_ms > 0
        && let Some(ref cache) = opts.oembed_cache
    {
        for (url, info) in collect_cached_oembed(&first.events, cache) {
            prefetched_oembed.entry(url).or_insert(info);
        }
    }

    finish_render(first, &markdown_input, file, prefetched_oembed, opts)
}

#[allow(clippy::too_many_arguments)]
pub async fn render(
    file: PathBuf,
    root_path: &Path,
    oembed_timeout_ms: u64,
    link_transform_config: LinkTransformConfig,
    server_mode: bool,
    transcode_enabled: bool,
    valid_tag_sources: HashSet<String>,
    review: ReviewLines,
    mark_incomplete: bool,
    incomplete_markers: &[String],
    wikilink_index: Option<Arc<WikilinkIndex>>,
) -> Result<MarkdownRenderResult, MarkdownError> {
    render_with_cache(
        file,
        root_path,
        oembed_timeout_ms,
        link_transform_config,
        None,
        server_mode,
        transcode_enabled,
        valid_tag_sources,
        review,
        mark_incomplete,
        incomplete_markers,
        wikilink_index,
    )
    .await
}

/// Renders a markdown file to HTML with optional OEmbed caching support.
///
/// Identical to [`render_str`] except that, when `oembed_timeout_ms > 0`, bare
/// URLs are enriched with OpenGraph metadata fetched over the network. When
/// `oembed_cache` is provided, cached results are used when available and new
/// results are cached for future use. URLs are fetched in parallel for
/// improved performance when multiple bare URLs are present in the document.
///
/// See [`RenderOptions`] for the parameters.
#[allow(clippy::too_many_arguments)]
pub async fn render_with_cache(
    file: PathBuf,
    root_path: &Path,
    oembed_timeout_ms: u64,
    link_transform_config: LinkTransformConfig,
    oembed_cache: Option<Arc<OembedCache>>,
    server_mode: bool,
    transcode_enabled: bool,
    valid_tag_sources: HashSet<String>,
    review: ReviewLines,
    mark_incomplete: bool,
    incomplete_markers: &[String],
    wikilink_index: Option<Arc<WikilinkIndex>>,
) -> Result<MarkdownRenderResult, MarkdownError> {
    // Read markdown input. Use tokio's async filesystem API so this (potentially
    // slow) read does not block a tokio worker thread in the async render path.
    let raw_markdown_input =
        tokio::fs::read_to_string(&file)
            .await
            .map_err(|e| MarkdownError::ReadFailed {
                path: file.clone(),
                source: e,
            })?;

    let opts = RenderOptions {
        root_path,
        oembed_timeout_ms,
        link_transform_config,
        oembed_cache,
        server_mode,
        transcode_enabled,
        valid_tag_sources,
        review,
        mark_incomplete,
        incomplete_markers,
        wikilink_index,
        math_fences: true,
        data_fences: true,
        raw_html: crate::raw_html::RawHtmlPolicy::Passthrough,
        fences: crate::fences::FenceRules::NONE,
    };
    render_text_with_cache(&raw_markdown_input, &file, opts).await
}

/// [`render_with_cache`] for a file in a vault: `file` is its index key
/// ([`crate::vault::Vault::key`]), read through `vault` on a blocking thread
/// (as `tokio::fs` would read it), then rendered identically.
#[allow(clippy::too_many_arguments)]
pub async fn render_from_vault_with_cache(
    vault: Arc<dyn crate::vault::Vault>,
    file: PathBuf,
    root_path: &Path,
    oembed_timeout_ms: u64,
    link_transform_config: LinkTransformConfig,
    oembed_cache: Option<Arc<OembedCache>>,
    server_mode: bool,
    transcode_enabled: bool,
    valid_tag_sources: HashSet<String>,
    review: ReviewLines,
    mark_incomplete: bool,
    incomplete_markers: &[String],
    wikilink_index: Option<Arc<WikilinkIndex>>,
) -> Result<MarkdownRenderResult, MarkdownError> {
    let raw_markdown_input = read_source_blocking(vault, file.clone()).await?;

    let opts = RenderOptions {
        root_path,
        oembed_timeout_ms,
        link_transform_config,
        oembed_cache,
        server_mode,
        transcode_enabled,
        valid_tag_sources,
        review,
        mark_incomplete,
        incomplete_markers,
        wikilink_index,
        math_fences: true,
        data_fences: true,
        raw_html: crate::raw_html::RawHtmlPolicy::Passthrough,
        fences: crate::fences::FenceRules::NONE,
    };
    render_text_with_cache(&raw_markdown_input, &file, opts).await
}

/// Reads a markdown source through `vault` by its index key `file`.
///
/// The error names the key, as the file-based readers name the path, and
/// keeps the I/O kind ([`crate::vault::VaultError`]'s conversion), so a
/// missing file is still `NotFound`.
pub fn read_source(vault: &dyn crate::vault::Vault, file: &Path) -> Result<String, MarkdownError> {
    vault
        .vault_path(file)
        .and_then(|path| vault.read_to_string(&path))
        .map_err(|e| MarkdownError::ReadFailed {
            path: file.to_path_buf(),
            source: e.into(),
        })
}

/// [`read_source`] on tokio's blocking pool, which is where `tokio::fs` does
/// its reads too.
async fn read_source_blocking(
    vault: Arc<dyn crate::vault::Vault>,
    file: PathBuf,
) -> Result<String, MarkdownError> {
    let key = file.clone();
    tokio::task::spawn_blocking(move || read_source(vault.as_ref(), &key))
        .await
        .map_err(|e| MarkdownError::ReadFailed {
            path: file,
            source: std::io::Error::other(e),
        })?
}

/// A markdown source as read for a page render, with its fingerprint.
#[derive(Debug, Clone)]
pub struct FingerprintedSource {
    /// The file's text, exactly as read.
    pub text: String,
    /// [`crate::edit_auth::content_hash`] of `text`'s bytes: the version of the
    /// file the page was rendered from, which the write endpoints compare
    /// against (`base_hash`) so a page cannot patch a file it never saw.
    pub hash: String,
}

/// [`read_source`] plus the source's fingerprint, both on tokio's blocking
/// pool (hashing a large note is not something to do on an executor thread).
///
/// For the server's page render, the one render whose output can drive a
/// write; every other render skips the hash.
pub async fn read_source_fingerprinted(
    vault: Arc<dyn crate::vault::Vault>,
    file: PathBuf,
) -> Result<FingerprintedSource, MarkdownError> {
    let key = file.clone();
    tokio::task::spawn_blocking(move || {
        read_source(vault.as_ref(), &key).map(|text| FingerprintedSource {
            hash: crate::edit_auth::content_hash(text.as_bytes()),
            text,
        })
    })
    .await
    .map_err(|e| MarkdownError::ReadFailed {
        path: file,
        source: std::io::Error::other(e),
    })?
}

/// The async render of already-read text: [`render_str`] plus network
/// OpenGraph enrichment. Shared by [`render_with_cache`] and
/// [`render_from_vault_with_cache`], which differ only in where the text
/// comes from, and by the server's page render, which reads the text itself
/// ([`read_source_fingerprinted`]).
pub async fn render_text_with_cache(
    raw_markdown_input: &str,
    file: &Path,
    opts: RenderOptions<'_>,
) -> Result<MarkdownRenderResult, MarkdownError> {
    let markdown_input = prepare_source(raw_markdown_input, &opts.valid_tag_sources);
    let first = first_pass(&markdown_input, &opts);

    // No-network embeds (YouTube/Giphy/gist/bare media) are pure CPU and require
    // no I/O, so they are produced regardless of `oembed_timeout_ms` — the docs
    // promise they keep working when oembed is disabled. Only network OpenGraph
    // enrichment is gated by the timeout; `prefetch_oembed_urls` must stay behind
    // that gate because calling it at timeout 0 would fill the cache with empty
    // `PageInfo`s. This is the only step that differs from `render_str`.
    let mut prefetched_oembed = collect_local_embeds(&first.events);
    if opts.oembed_timeout_ms > 0 {
        for (url, info) in
            prefetch_oembed_urls(&first.events, opts.oembed_timeout_ms, &opts.oembed_cache).await
        {
            prefetched_oembed.entry(url).or_insert(info);
        }
    }

    finish_render(first, &markdown_input, file, prefetched_oembed, opts)
}

/// Runs process_event over all events, returning the processed events and final state.
///
/// This is the shared event processing pass used by every full render (through
/// `finish_render`) and by `extract_outbound_links_sync`. It handles link transforms, media embeds, YAML frontmatter,
/// vid shortcodes, bare URL oembed lookups, and word counting.
///
/// `file_path` is only used to name the file in diagnostics (e.g. a YAML
/// frontmatter parse warning); it is never read from.
///
/// # Invariant
///
/// The output has exactly as many events as the input, in the same order —
/// [`process_event`] is a 1:1 map. [`TextLines`] depends on it: it records event
/// *indices* in pass 1 and reads them back in pass 3, on the far side of this
/// function. The `debug_assert_eq!` below is what keeps that from being a
/// comment nobody checks.
#[allow(clippy::too_many_arguments)]
fn process_all_events<'a>(
    events: Vec<Event<'a>>,
    root_path: &Path,
    file_path: &Path,
    link_transform_config: LinkTransformConfig,
    prefetched_oembed: HashMap<String, PageInfo>,
    server_mode: bool,
    transcode_enabled: bool,
    valid_tag_sources: HashSet<String>,
    wikilink_index: Option<Arc<WikilinkIndex>>,
) -> (Vec<Event<'a>>, EventState) {
    let mut state = EventState {
        root_path: root_path.to_path_buf(),
        file_path: file_path.to_path_buf(),
        current_media: None,
        in_metadata: false,
        in_link: false,
        metadata_source: None,
        metadata_parsed: None,
        link_transform_config,
        wikilink_index,
        prefetched_oembed,
        server_mode,
        transcode_enabled,
        collected_links: Vec::new(),
        current_link_dest: None,
        current_link_text: String::new(),
        valid_tag_sources,
        word_count: 0,
        in_code_block: false,
        sentence_count: 0,
        syllable_count: 0,
        block_needs_sentence_bump: false,
        frontmatter_error: None,
        ambiguous_wikilinks: Vec::new(),
    };
    let expected_len = events.len();
    let mut processed_events = Vec::with_capacity(expected_len);

    for event in events {
        let (processed, new_state) = process_event(event, state);
        state = new_state;
        processed_events.push(processed);
    }

    debug_assert_eq!(
        processed_events.len(),
        expected_len,
        "process_event must map one event to one event: `TextLines` addresses \
         pass-3 events by their pass-1 index"
    );

    (processed_events, state)
}

const INCOMPLETE_SPAN_OPEN: &str = "<span class=\"mbr-incomplete\">";
const INCOMPLETE_SPAN_CLOSE: &str = "</span>";

/// Opening tag for one highlight, carrying the `#mbr-marker-{line}` deep-link
/// anchor when this is the first highlight on its source line.
///
/// The class is written *before* the id so an assertion can match on the class
/// prefix alone whether or not an anchor was attached.
///
/// The id is attached only when `line` is strictly greater than the highest line
/// already anchored. A `>` rather than a `!=` makes a duplicate id impossible
/// even if block order ever stopped following source order — table cells, which
/// share a line by construction, are the case that made this matter. Later
/// markers on the same line are still highlighted, just not linkable: duplicate
/// ids are invalid HTML and leave `getElementById` free to pick either one.
fn open_incomplete_span(line: Option<u32>, highest_anchored_line: &mut u32) -> Event<'static> {
    let html = match line {
        Some(line) if line > *highest_anchored_line => {
            *highest_anchored_line = line;
            CowStr::from(format!(
                "<span class=\"mbr-incomplete\" id=\"mbr-marker-{line}\">"
            ))
        }
        _ => CowStr::Borrowed(INCOMPLETE_SPAN_OPEN),
    };
    Event::Html(html)
}

/// Slices `text` without giving up its borrow when it has one.
///
/// A `CowStr::Borrowed` run points straight into the parser's source, so the
/// slice is free; a `Boxed` run (one `TextMergeWithOffset` had to concatenate,
/// which is what smart punctuation produces) and an `Inlined` one (living inside
/// the event value) have to be copied. Byte offsets from a regex match over
/// valid UTF-8 always land on char boundaries, so the slice cannot panic.
fn slice_cow<'a>(text: &CowStr<'a>, range: std::ops::Range<usize>) -> CowStr<'a> {
    match text {
        CowStr::Borrowed(source) => CowStr::Borrowed(&source[range]),
        owned => CowStr::from(owned[range].to_string()),
    }
}

/// Pushes `text`, wrapping each marker at or after `skip_before` in its own
/// `<span class="mbr-incomplete">`.
///
/// `skip_before` is how a block-initial marker avoids being wrapped a second
/// time inside the block-wide span that its own presence opened.
fn push_marked_text<'a>(
    output: &mut Vec<Event<'a>>,
    text: CowStr<'a>,
    rule: &MarkerRule,
    skip_before: usize,
    line: Option<u32>,
    highest_anchored_line: &mut u32,
) {
    // `find_iter` yields ascending, non-overlapping ranges. Collecting an empty
    // iterator does not allocate, so the fast path below stays free.
    let found: Vec<std::ops::Range<usize>> = rule
        .find_iter(&text)
        .filter(|range| range.start >= skip_before)
        .collect();

    // Fast path, and essentially all text: nothing matched, so the run goes
    // through untouched — no clone, no allocation, no re-escaping.
    if found.is_empty() {
        output.push(Event::Text(text));
        return;
    }

    let mut at = 0usize;
    for range in found {
        if range.start > at {
            output.push(Event::Text(slice_cow(&text, at..range.start)));
        }
        output.push(open_incomplete_span(line, highest_anchored_line));
        at = range.end;
        output.push(Event::Text(slice_cow(&text, range)));
        output.push(Event::Html(CowStr::Borrowed(INCOMPLETE_SPAN_CLOSE)));
    }
    if at < text.len() {
        output.push(Event::Text(slice_cow(&text, at..text.len())));
    }
}

/// A block-level event that can open *inside* a pass-3 frame (a list item, a
/// table cell): a block-wide wash, an inline `<span>`, must close before it.
/// `Rule` has no `Start`, so it stands in for its own.
fn is_nested_block_start(event: &Event<'_>) -> bool {
    matches!(
        event,
        Event::Start(
            Tag::Paragraph
                | Tag::Heading { .. }
                | Tag::BlockQuote(_)
                | Tag::CodeBlock(_)
                | Tag::HtmlBlock
                | Tag::List(_)
                | Tag::Table(_)
                | Tag::FootnoteDefinition(_)
                | Tag::DefinitionList
                | Tag::MetadataBlock(_)
        ) | Event::Rule
    )
}

/// The closing counterpart of [`is_nested_block_start`]: the event that ends a
/// nested block, after which a frame's inline content may resume.
fn is_nested_block_end(event: Option<&Event<'_>>) -> bool {
    matches!(
        event,
        Some(
            Event::End(
                TagEnd::Paragraph
                    | TagEnd::Heading(_)
                    | TagEnd::BlockQuote(_)
                    | TagEnd::CodeBlock
                    | TagEnd::HtmlBlock
                    | TagEnd::List(_)
                    | TagEnd::Table
                    | TagEnd::FootnoteDefinition
                    | TagEnd::DefinitionList
                    | TagEnd::MetadataBlock(_)
            ) | Event::Rule
        )
    )
}

/// Highlights markers (TK/TODO/FIXME/XXX, or whatever `incomplete_markers`
/// configures) in `<span class="mbr-incomplete">…</span>`, and gives the first
/// highlight on each source line a `#mbr-marker-{line}` anchor.
///
/// Two shapes of highlight, deliberately:
///
/// * A block whose **first** text starts with a marker has its whole inline
///   content wrapped, so `TK rewrite this paragraph.` washes the paragraph.
///   Eligible (innermost) blocks: `Paragraph`, `Heading{..}`, `Item`,
///   `TableCell`. Other container tags (`BlockQuote`, `List`, `Table`, code
///   blocks, …) are skipped — their inner `Paragraph`, or its absence, is what
///   gets evaluated. The wash is an inline `<span>`, so it covers only the
///   frame's **own inline run**: it opens after any nested block that precedes
///   the text and closes before the first nested block that follows it
///   ([`is_nested_block_start`]). `- TODO: title` over a nested list washes the
///   title and leaves the `<ul>` outside the span, where it is valid HTML; a
///   marker in the nested item gets that item's own wash.
/// * Every **other** occurrence has just the marker word wrapped, so
///   `The market fell 10% (source: TK).` highlights the `TK` and nothing else.
///
/// What counts as a marker lives in [`MarkerRule`], shared with the task
/// scanner so that a highlighted block and an indexed marker cannot disagree.
///
/// # Two things this pass must not touch
///
/// * **Code blocks.** A fence or an indented block *inside a list item* leaves
///   the `Item` frame open with no text seen yet, so before `code_depth` existed
///   `-␣␣␣␣␣TK not a task` emitted `<li><span class="mbr-incomplete"><pre>…`.
///   The old `test_incomplete_negative_code_block` missed it by only covering a
///   top-level fence. Matching anywhere in the line would have widened that from
///   one wrong wrap to every marker in every fenced block in every list item —
///   and each would have been attributed to the wrong line, because code-block
///   text is the one run that spans source newlines (see [`TextLines`]).
/// * **Image alt text.** `html::raw_text` has an `Html(_) => {}` arm: it
///   silently drops any injected `Event::Html`. A span emitted inside alt text
///   would vanish from the output *and* consume that line's one permitted
///   anchor id on the way out.
///
/// # Index alignment
///
/// This is the **only** place in the codebase where an index table has to cross
/// to the *output* side of a pass that is not 1:1, and the reason is one line of
/// code: everything here is `output.push`, except the single
/// `output.insert(top.inline_start, …)` that puts a block-wide wash span behind
/// already-emitted events. That insert shifts every output index recorded at or
/// after `top.inline_start`.
///
/// `inline_start` is the slot after the frame's `Start`, moved past each nested
/// block that ends inside the frame, so the events between it and the text are
/// inline (`Start(Strong)` of `**TODO**`, a task checkbox) and carry no record:
/// in every shape known today the shift moves nothing. It used to be
/// `start_idx + 1`, which for a fenced code block in a tight list item put the
/// span — and a `+1` — in front of the `<pre>`'s record (and the `<pre>` inside
/// the span). The repair stays, because nothing but this argument keeps an
/// insert from landing behind a record.
///
/// [`BlockLines`] therefore cannot simply be carried through. It is **rebuilt**:
/// `block_cursor` reads the incoming (pass-1-keyed) table, `remapped` is written
/// with `output.len()` as the key, and `remapped.shift_from` repairs it at the
/// insert. `output.len()` is exactly the slot the event is about to occupy —
/// every block `Start` reaches an arm that ends in `output.push`. The recording
/// sits near the top of the loop body, ahead of every `continue`; a block start
/// is never an `Event::Text`, so the early text path can never reach it. The
/// one push allowed ahead of it is the wash close a nested block start forces,
/// which is why that close is emitted *before* the record is taken.
///
/// [`TextLines`] needs none of this: it is read on the *input* side, by the
/// `enumerate()` counter.
fn mark_incomplete_blocks<'a>(
    events: Vec<Event<'a>>,
    rule: &MarkerRule,
    text_lines: &TextLines,
    block_lines: &mut BlockLines,
) -> Vec<Event<'a>> {
    struct Frame {
        /// Where a block-wide wash opens: just after the frame's `Start`, or
        /// just after the last nested block that closed inside it, so the wash
        /// never takes in a nested list, code block or quote that precedes the
        /// frame's own first text.
        inline_start: usize,
        has_seen_text: bool,
        marker_open: bool,
    }

    let mut output: Vec<Event<'a>> = Vec::with_capacity(events.len());
    let mut stack: Vec<Frame> = Vec::new();
    let mut cursor = text_lines.cursor();
    // The block table is rebuilt against `output` rather than carried; see
    // `# Index alignment`. `block_cursor` reads the incoming pass-1 keying,
    // `remapped` collects the output keying.
    let mut block_cursor = block_lines.cursor();
    let mut remapped = block_lines.empty_like();
    // Depths rather than booleans: `![a ![b](c) d](e)` nests, and a `<pre>`
    // never should but costs nothing to survive.
    let mut code_depth: usize = 0;
    let mut image_depth: usize = 0;
    // Zero, so the first line of the document can still claim an anchor.
    let mut highest_anchored_line: u32 = 0;

    // The index is the *input* position, which is what `TextLines` recorded;
    // `output` drifts from it as spans are inserted.
    for (index, event) in events.into_iter().enumerate() {
        // A block-wide wash is an inline `<span>`, so it closes before the
        // first nested block of its frame (`- TODO title` + a nested list):
        // left open, it would wrap the `<ul>`. This push must come *before*
        // the event's record below, which keys off `output.len()`.
        if is_nested_block_start(&event)
            && let Some(top) = stack.last_mut()
            && top.marker_open
        {
            output.push(Event::Html(CowStr::Borrowed(INCOMPLETE_SPAN_CLOSE)));
            top.marker_open = false;
        }

        // Re-key this event's `data-mbr-line` record onto the slot it is about
        // to occupy in `output`. Every path below either pushes the event or
        // `continue`s past it, and the text path continues; nothing but the
        // close above may push ahead of it. See `# Index alignment`.
        if block_lines.enabled
            && let Some(line) = block_cursor.line_at(index)
        {
            remapped.record(output.len(), Some(line));
        }

        // Text is split out ahead of the dispatch below so this arm can take
        // ownership of the `CowStr` and hand its borrow on to the slices.
        let event = match event {
            Event::Text(text) => {
                // Outside every eligible block there is nothing to wrap and
                // nowhere to hang the wrap from: frontmatter and raw HTML
                // blocks both land here.
                if code_depth > 0 || image_depth > 0 || stack.is_empty() {
                    output.push(Event::Text(text));
                    continue;
                }
                let line = cursor.line_at(index);

                // A block-initial marker keeps the historical whole-block wash.
                let mut skip_before = 0;
                if let Some(top) = stack.last_mut()
                    && !top.has_seen_text
                {
                    top.has_seen_text = true;
                    let indent = text.len() - text.trim_start().len();
                    if let Some(end) = rule.block_initial_match(text.trim_start()) {
                        // After the frame's Start, or after its last nested
                        // block: ahead of any inline events (`**TODO**`) that
                        // precede this text.
                        output.insert(
                            top.inline_start,
                            open_incomplete_span(line, &mut highest_anchored_line),
                        );
                        // The one non-`push` in this function, and therefore the
                        // one place the output keying has to be repaired. See
                        // `# Index alignment`.
                        if block_lines.enabled {
                            remapped.shift_from(top.inline_start);
                        }
                        top.marker_open = true;
                        // The block-wide span already covers this occurrence.
                        skip_before = indent + end;
                    }
                }

                push_marked_text(
                    &mut output,
                    text,
                    rule,
                    skip_before,
                    line,
                    &mut highest_anchored_line,
                );
                continue;
            }
            other => other,
        };

        match &event {
            Event::Start(Tag::CodeBlock(_)) => {
                code_depth += 1;
                output.push(event);
            }
            Event::End(TagEnd::CodeBlock) => {
                code_depth = code_depth.saturating_sub(1);
                output.push(event);
            }
            // A media embed (`![](clip.mp4)`) has already become `Html` by now,
            // so this only sees real `<img>`s — the ones whose inner text is
            // consumed into an `alt` attribute.
            Event::Start(Tag::Image { .. }) => {
                image_depth += 1;
                output.push(event);
            }
            Event::End(TagEnd::Image) => {
                image_depth = image_depth.saturating_sub(1);
                output.push(event);
            }
            Event::Start(Tag::Paragraph)
            | Event::Start(Tag::Heading { .. })
            | Event::Start(Tag::Item)
            | Event::Start(Tag::TableCell) => {
                output.push(event);
                stack.push(Frame {
                    inline_start: output.len(),
                    has_seen_text: false,
                    marker_open: false,
                });
            }
            Event::End(TagEnd::Paragraph)
            | Event::End(TagEnd::Heading(_))
            | Event::End(TagEnd::Item)
            | Event::End(TagEnd::TableCell) => {
                if let Some(frame) = stack.pop()
                    && frame.marker_open
                {
                    output.push(Event::Html(CowStr::Borrowed(INCOMPLETE_SPAN_CLOSE)));
                }
                output.push(event);
            }
            _ => {
                output.push(event);
            }
        }

        // A nested block just closed inside the innermost frame: a wash for
        // text that follows it starts here, not in front of the block.
        if let Some(top) = stack.last_mut()
            && is_nested_block_end(output.last())
        {
            top.inline_start = output.len();
        }
    }

    // Hand the output-keyed table back to the caller, which passes it to the
    // HTML writer. The pass-1 keying is dead from here on.
    *block_lines = remapped;

    output
}

/// Generates final HTML output and constructs the MarkdownRenderResult.
///
/// Shared finalization logic for both `render_with_cache` and `render_sync`:
/// deduplicates outbound links, generates HTML, extracts frontmatter, and
/// injects H1 title fallback.
///
/// `html_config` is built by [`finish_render`]: the MBR defaults plus the page's
/// section attributes, its `data-mbr-line` table and the math-fence switch. With
/// an empty table it is exactly `HtmlConfig::mbr_with_section_attrs`, so the
/// output is byte-identical to what `push_html_mbr_with_attrs` produced before
/// the attribute existed.
fn finalize_render(
    processed_events: Vec<Event<'_>>,
    state: EventState,
    html_config: crate::html::HtmlConfig,
    markdown_input: &str,
    headings: Vec<HeadingInfo>,
    has_h1: bool,
) -> Result<MarkdownRenderResult, MarkdownError> {
    // Write to a new String buffer with MBR extensions (sections, mermaid)
    let mut html_output = String::with_capacity(markdown_input.len() * 2);

    let frontmatter_link_sources = frontmatter_link_sources(&state);
    let frontmatter_links = crate::frontmatter_links::resolve_frontmatter_links(
        &frontmatter_link_sources,
        &state.link_transform_config,
        &state.valid_tag_sources,
        state.wikilink_index.as_deref(),
        &crate::frontmatter_links::AssumeTargetsExist,
    );
    let deduplicated_links = page_outbound_links(&frontmatter_link_sources, &state);

    crate::html::push_html_with_config(&mut html_output, processed_events.into_iter(), html_config);

    // Extract frontmatter and inject H1 title if no frontmatter title exists
    let mut frontmatter = yaml_frontmatter_simplified(&state.metadata_parsed);
    if !frontmatter.contains_key("title")
        && let Some(h1_text) = headings
            .first()
            .filter(|h| h.level == 1)
            .map(|h| h.text.clone())
    {
        frontmatter.insert("title".to_string(), serde_json::Value::String(h1_text));
    }

    let frontmatter_value = lossless_frontmatter(&state.metadata_parsed);

    let contact = state
        .metadata_parsed
        .as_ref()
        .and_then(crate::contact::Contact::from_yaml)
        .map(|mut contact| {
            contact.image = contact
                .image
                .map(|src| transform_asset_url(&src, &state.link_transform_config));
            contact
        });

    let slides = state
        .metadata_parsed
        .as_ref()
        .and_then(crate::slides::SlideSettings::from_frontmatter)
        .map(|mut slides| {
            slides.settings.background_image = slides
                .settings
                .background_image
                .map(|src| transform_asset_url(&src, &state.link_transform_config));
            slides
        });

    Ok(MarkdownRenderResult {
        frontmatter,
        frontmatter_error: state.frontmatter_error,
        headings,
        html: html_output,
        outbound_links: deduplicated_links,
        has_h1,
        word_count: state.word_count,
        sentence_count: state.sentence_count,
        syllable_count: state.syllable_count,
        ambiguous_wikilinks: state.ambiguous_wikilinks,
        contact,
        slides,
        frontmatter_value,
        frontmatter_links,
    })
}

/// The frontmatter links of the page `state` rendered (none without
/// frontmatter).
fn frontmatter_link_sources(
    state: &EventState,
) -> Vec<crate::frontmatter_links::FrontmatterLinkSource> {
    state
        .metadata_parsed
        .as_ref()
        .map(crate::frontmatter_links::find_frontmatter_links)
        .unwrap_or_default()
}

/// A page's outbound links, as both [`finalize_render`] and
/// [`extract_outbound_links_from_str`] publish them: the frontmatter links
/// first (frontmatter precedes the body), then the body's, deduplicated by
/// target — if a page links to the same target several times only the first
/// occurrence is kept.
fn page_outbound_links(
    frontmatter_link_sources: &[crate::frontmatter_links::FrontmatterLinkSource],
    state: &EventState,
) -> Vec<OutboundLink> {
    let frontmatter = crate::frontmatter_links::frontmatter_outbound_links(
        frontmatter_link_sources,
        &state.link_transform_config,
        &state.valid_tag_sources,
        state.wikilink_index.as_deref(),
    );
    let mut seen_targets: HashSet<String> = HashSet::new();
    frontmatter
        .into_iter()
        .chain(state.collected_links.iter().cloned())
        .filter(|link| seen_targets.insert(link.to.clone()))
        .collect()
}

/// Every frontmatter link in `yaml` (a note's raw frontmatter) resolved
/// against the page `page` and checked with `lookup`: the public entry point
/// for [`crate::frontmatter_links`]. `page` is the note's link-transform
/// configuration (its URL and index flag), `wikilink_index` resolves
/// `[[Name]]` exactly as a body wikilink is, and `lookup` says which targets
/// exist (a [`crate::repo::Repo`], or
/// [`crate::frontmatter_links::AssumeTargetsExist`]).
pub fn frontmatter_links(
    yaml: &Yaml,
    page: &LinkTransformConfig,
    valid_tag_sources: &HashSet<String>,
    wikilink_index: Option<&WikilinkIndex>,
    lookup: &dyn crate::frontmatter_links::LinkTargetLookup,
) -> Vec<crate::frontmatter_links::FrontmatterLink> {
    crate::frontmatter_links::resolve_frontmatter_links(
        &crate::frontmatter_links::find_frontmatter_links(yaml),
        page,
        valid_tag_sources,
        wikilink_index,
        lookup,
    )
}

/// Synchronous counterpart of [`render_with_cache`] for use from rayon threads:
/// reads `file` and renders it with [`render_str`].
///
/// No-network embeds (Giphy, GitHub gist, and bare-URL media) ARE produced in the
/// sync path — they are pure CPU (regex/string) and require no I/O, so they work in
/// build mode regardless of `oembed_timeout_ms`. Only OpenGraph network fetches are
/// skipped here; when `oembed_timeout_ms > 0` and a cache is present, previously
/// cached network results are also merged in (but never fetched fresh).
#[allow(clippy::too_many_arguments)]
pub fn render_sync(
    file: PathBuf,
    root_path: &Path,
    oembed_timeout_ms: u64,
    link_transform_config: LinkTransformConfig,
    oembed_cache: Option<Arc<OembedCache>>,
    server_mode: bool,
    transcode_enabled: bool,
    valid_tag_sources: HashSet<String>,
    review: ReviewLines,
    mark_incomplete: bool,
    incomplete_markers: &[String],
    wikilink_index: Option<Arc<WikilinkIndex>>,
) -> Result<MarkdownRenderResult, MarkdownError> {
    let raw_markdown_input = fs::read_to_string(&file).map_err(|e| MarkdownError::ReadFailed {
        path: file.clone(),
        source: e,
    })?;
    render_str(
        &raw_markdown_input,
        &file,
        RenderOptions {
            root_path,
            oembed_timeout_ms,
            link_transform_config,
            oembed_cache,
            server_mode,
            transcode_enabled,
            valid_tag_sources,
            review,
            mark_incomplete,
            incomplete_markers,
            wikilink_index,
            math_fences: true,
            data_fences: true,
            raw_html: crate::raw_html::RawHtmlPolicy::Passthrough,
            fences: crate::fences::FenceRules::NONE,
        },
    )
}

/// [`render_sync`] for a file in a vault: `file` is its index key, read
/// through `vault` ([`read_source`]) and rendered identically.
#[allow(clippy::too_many_arguments)]
pub fn render_sync_from_vault(
    vault: &dyn crate::vault::Vault,
    file: PathBuf,
    root_path: &Path,
    oembed_timeout_ms: u64,
    link_transform_config: LinkTransformConfig,
    oembed_cache: Option<Arc<OembedCache>>,
    server_mode: bool,
    transcode_enabled: bool,
    valid_tag_sources: HashSet<String>,
    review: ReviewLines,
    mark_incomplete: bool,
    incomplete_markers: &[String],
    wikilink_index: Option<Arc<WikilinkIndex>>,
    raw_html: crate::raw_html::RawHtmlPolicy,
    fences: &crate::fences::FenceRules,
) -> Result<MarkdownRenderResult, MarkdownError> {
    let raw_markdown_input = read_source(vault, &file)?;
    render_str(
        &raw_markdown_input,
        &file,
        RenderOptions {
            root_path,
            oembed_timeout_ms,
            link_transform_config,
            oembed_cache,
            server_mode,
            transcode_enabled,
            valid_tag_sources,
            review,
            mark_incomplete,
            incomplete_markers,
            wikilink_index,
            math_fences: true,
            data_fences: true,
            raw_html,
            fences: fences.clone(),
        },
    )
}

/// Extract only the outbound links of a markdown file.
///
/// Runs the same sync pipeline as [`render_sync`] — BOM strip, tag-wikilink
/// substitution, event collection, `process_all_events` (which is where link
/// transformation and `[[wikilink]]` resolution happen) — and then stops,
/// skipping HTML generation and frontmatter extraction. Callers that need the
/// rendered page should use [`render_sync`]; this exists for the server's
/// repository-wide backlink index, which parses every markdown file once and
/// only ever looks at the collected links.
///
/// Links are deduplicated by target exactly as [`finalize_render`] does, so a
/// page's link list is identical whichever entry point produced it.
///
/// Network oembed is not consulted (the sync pipeline never fetches anyway).
/// That can change which *external* links are collected — a bare URL that
/// would have become an embed stays an autolink — but never the internal ones,
/// which are all the backlink index inverts.
pub fn extract_outbound_links_sync(
    file: PathBuf,
    root_path: &Path,
    link_transform_config: LinkTransformConfig,
    server_mode: bool,
    valid_tag_sources: HashSet<String>,
    wikilink_index: Option<Arc<WikilinkIndex>>,
) -> Result<Vec<OutboundLink>, MarkdownError> {
    let raw_markdown_input = fs::read_to_string(&file).map_err(|e| MarkdownError::ReadFailed {
        path: file.clone(),
        source: e,
    })?;
    Ok(extract_outbound_links_from_str(
        &raw_markdown_input,
        &file,
        root_path,
        link_transform_config,
        server_mode,
        valid_tag_sources,
        wikilink_index,
    ))
}

/// [`extract_outbound_links_sync`] for a file in a vault: `file` is its index
/// key, read through `vault` ([`read_source`]).
pub fn extract_outbound_links_from_vault(
    vault: &dyn crate::vault::Vault,
    file: &Path,
    root_path: &Path,
    link_transform_config: LinkTransformConfig,
    server_mode: bool,
    valid_tag_sources: HashSet<String>,
    wikilink_index: Option<Arc<WikilinkIndex>>,
) -> Result<Vec<OutboundLink>, MarkdownError> {
    let raw_markdown_input = read_source(vault, file)?;
    Ok(extract_outbound_links_from_str(
        &raw_markdown_input,
        file,
        root_path,
        link_transform_config,
        server_mode,
        valid_tag_sources,
        wikilink_index,
    ))
}

/// The outbound links of already-read markdown text; `file` only names it in
/// diagnostics. See [`extract_outbound_links_sync`].
pub fn extract_outbound_links_from_str(
    raw_markdown_input: &str,
    file: &Path,
    root_path: &Path,
    link_transform_config: LinkTransformConfig,
    server_mode: bool,
    valid_tag_sources: HashSet<String>,
    wikilink_index: Option<Arc<WikilinkIndex>>,
) -> Vec<OutboundLink> {
    let markdown_input = prepare_source(raw_markdown_input, &valid_tag_sources);

    // Task markup is skipped: it rewrites text runs, never link destinations,
    // so it cannot change which links this function collects -- and this runs
    // over every markdown file in the repository. Text-line and block-line
    // recording are off for the same reason: there is no pass 3 and no HTML
    // here, and a `LineIndex` per file in the repository would be pure waste.
    let (events_with_ids, _headings, _section_attrs) = collect_events_and_headings(
        &markdown_input,
        TaskMarkup::Skip,
        &mut TextLines::disabled(),
        &mut BlockLines::disabled(),
        crate::raw_html::RawHtmlPolicy::Passthrough,
    );

    let prefetched_oembed = collect_local_embeds(&events_with_ids);

    let (_processed_events, state) = process_all_events(
        events_with_ids,
        root_path,
        file,
        link_transform_config,
        prefetched_oembed,
        server_mode,
        false, // transcode_enabled: irrelevant to link collection
        valid_tag_sources,
        wikilink_index,
    );

    page_outbound_links(&frontmatter_link_sources(&state), &state)
}

/// Compute no-network oembed results (Giphy, gist, bare-URL media) for all
/// bare URLs in `events`. Pure/synchronous — safe for the build (rayon) path.
fn collect_local_embeds(events: &[Event<'_>]) -> HashMap<String, PageInfo> {
    collect_bare_urls(events)
        .into_iter()
        .filter_map(|url| PageInfo::local_embed(&url).map(|info| (url, info)))
        .collect()
}

/// Collect oembed results from cache only (no network fetches).
///
/// Used by `render_sync` to leverage cached oembed data without blocking on I/O.
fn collect_cached_oembed(events: &[Event<'_>], cache: &OembedCache) -> HashMap<String, PageInfo> {
    let urls = collect_bare_urls(events);
    let mut results = HashMap::new();
    for url in urls {
        if let Some(info) = cache.get(&url) {
            results.insert(url, info);
        }
    }
    results
}

/// Pre-pass to collect all bare URLs that need oembed fetching.
///
/// This identifies text events that look like bare URLs (start with "http", no spaces,
/// and not inside a link element). These URLs are then fetched in parallel for better
/// performance.
///
/// Code blocks are skipped: a URL that only appears in a code sample is content,
/// not a link, and fetching it would make mbr issue an outbound request for text
/// the author never intended to embed.
fn collect_bare_urls(events: &[Event<'_>]) -> HashSet<String> {
    let mut urls = HashSet::new();
    let mut in_link = false;
    let mut in_metadata = false;
    let mut in_code_block = false;

    for event in events {
        match event {
            Event::Start(Tag::Link { .. }) => in_link = true,
            Event::End(TagEnd::Link) => in_link = false,
            Event::Start(Tag::MetadataBlock(_)) => in_metadata = true,
            Event::End(TagEnd::MetadataBlock(_)) => in_metadata = false,
            Event::Start(Tag::CodeBlock(_)) => in_code_block = true,
            Event::End(TagEnd::CodeBlock) => in_code_block = false,
            Event::Text(text)
                if !in_link
                    && !in_metadata
                    && !in_code_block
                    && text.starts_with("http")
                    && !text.contains(' ')
                    && !text.trim_start().starts_with("{{") =>
            {
                urls.insert(text.to_string());
            }
            _ => {}
        }
    }

    urls
}

/// Maximum number of oembed URLs fetched concurrently for a single document.
///
/// Small on purpose: unbounded fan-out (one in-flight request per distinct bare
/// URL) pressures the file-descriptor limit and turns a single markdown file
/// into a traffic amplifier against whatever host it names.
const OEMBED_FETCH_CONCURRENCY: usize = 8;

/// Maximum number of distinct bare URLs a single document fetches oembed
/// metadata for. URLs beyond the cap render as plain links.
const MAX_OEMBED_FETCHES_PER_DOC: usize = 100;

/// Applies [`MAX_OEMBED_FETCHES_PER_DOC`] to the list of URLs still needing a
/// network fetch.
///
/// Sorts before truncating so the surviving subset is deterministic:
/// `collect_bare_urls` returns a `HashSet`, whose iteration order varies from
/// process to process, which would otherwise make static builds irreproducible.
/// The sort is skipped entirely when the document is under the cap.
fn cap_fetch_list(mut urls: Vec<String>) -> Vec<String> {
    if urls.len() > MAX_OEMBED_FETCHES_PER_DOC {
        tracing::warn!(
            "oembed prefetch: {} bare URLs exceeds the per-document cap of {}; \
             the remainder will render as plain links",
            urls.len(),
            MAX_OEMBED_FETCHES_PER_DOC
        );
        urls.sort_unstable();
        urls.truncate(MAX_OEMBED_FETCHES_PER_DOC);
    }
    urls
}

/// Fetches oembed data for a collection of URLs in parallel.
///
/// Uses the cache when available to avoid redundant network requests.
/// New results are stored in the cache for future use.
///
/// Concurrency is bounded by [`OEMBED_FETCH_CONCURRENCY`] and the number of
/// fetches per document by [`MAX_OEMBED_FETCHES_PER_DOC`].
async fn prefetch_oembed_urls(
    events: &[Event<'_>],
    oembed_timeout_ms: u64,
    oembed_cache: &Option<Arc<OembedCache>>,
) -> HashMap<String, PageInfo> {
    let urls = collect_bare_urls(events);

    if urls.is_empty() {
        return HashMap::new();
    }

    tracing::debug!("oembed prefetch: found {} bare URLs to fetch", urls.len());

    // Partition URLs into cached and uncached
    let (cached, uncached): (Vec<_>, Vec<_>) = urls
        .into_iter()
        .partition(|url| oembed_cache.as_ref().and_then(|c| c.get(url)).is_some());

    let mut results = HashMap::new();

    // Add cached results
    if let Some(cache) = oembed_cache {
        for url in cached {
            if let Some(info) = cache.get(&url) {
                results.insert(url, info);
            }
        }
    }

    // Fetch uncached URLs with bounded concurrency
    let to_fetch = cap_fetch_list(uncached);
    if !to_fetch.is_empty() {
        use futures::stream::StreamExt;

        tracing::debug!(
            "oembed prefetch: {} cached, {} to fetch",
            results.len(),
            to_fetch.len()
        );

        let fetched: Vec<_> = futures::stream::iter(to_fetch)
            .map(|url| async move {
                tracing::debug!("oembed fetch start: {}", url);
                let result = PageInfo::new_from_url(&url, oembed_timeout_ms)
                    .await
                    .unwrap_or_else(|_| PageInfo {
                        url: url.clone(),
                        ..Default::default()
                    });
                tracing::debug!("oembed fetch complete: {}", url);
                (url, result)
            })
            .buffer_unordered(OEMBED_FETCH_CONCURRENCY)
            .collect()
            .await;

        // Store results and cache them
        for (url, info) in fetched {
            if let Some(cache) = oembed_cache {
                cache.insert(url.clone(), info.clone());
            }
            results.insert(url, info);
        }
    }

    results
}

/// The simplified frontmatter every page feature and `site.json` reads.
///
/// The one entry point for all three parse paths (page render, metadata scan,
/// [`parse`]), so the contact normalisation applied here — flat `aliases`,
/// `dates.<label>` strings — holds everywhere. See
/// [`crate::contact::normalize_simplified`].
fn yaml_frontmatter_simplified(y: &Option<Yaml>) -> SimpleMetadata {
    match y.as_ref().and_then(|yaml| yaml.as_hash()) {
        Some(hash) => {
            let mut hm = yaml_hash_to_metadata(hash);
            crate::contact::normalize_simplified(&mut hm, hash);
            hm
        }
        None => SimpleMetadata::new(),
    }
}

pub use crate::relationships::yaml_to_json;

/// The whole frontmatter as JSON, structure and types kept (see
/// [`MarkdownRenderResult::frontmatter_value`]): an empty object when there is
/// no frontmatter or it is not a map. Per value it is [`yaml_to_json`].
pub fn lossless_frontmatter(y: &Option<Yaml>) -> serde_json::Value {
    match y {
        Some(yaml @ Yaml::Hash(_)) => crate::relationships::yaml_to_json(yaml),
        _ => serde_json::Value::Object(serde_json::Map::new()),
    }
}

/// Converts a YAML hash to simplified metadata, borrowing instead of cloning.
fn yaml_hash_to_metadata(hash: &yaml_rust2::yaml::Hash) -> SimpleMetadata {
    let mut hm = SimpleMetadata::new();
    for (k, v) in hash.iter() {
        match (k, v) {
            (Yaml::String(key), Yaml::String(value)) => {
                tracing::trace!("Frontmatter: {key} = {value}");
                hm.insert(key.clone(), serde_json::Value::String(value.clone()));
            }
            (Yaml::String(key), Yaml::Array(vals)) => {
                // Preserve arrays as JSON arrays instead of joining them
                let arr: Vec<serde_json::Value> = vals
                    .iter()
                    .filter_map(|val| val.as_str())
                    .map(|s| serde_json::Value::String(s.to_string()))
                    .collect();
                tracing::trace!("Frontmatter: {key} = {:?}", &arr);
                hm.insert(key.clone(), serde_json::Value::Array(arr));
            }
            (Yaml::String(key), Yaml::Hash(nested_hash)) => {
                tracing::trace!("Frontmatter: {key} = (nested hash)");
                // Recursively parse nested hashes and flatten with dot notation
                let nested = yaml_hash_to_metadata(nested_hash);
                for (k, v) in nested {
                    hm.insert(key.to_string() + "." + k.as_str(), v);
                }
            }
            (Yaml::String(key), Yaml::Integer(val)) => {
                tracing::trace!("Frontmatter: {key} = {val}");
                hm.insert(key.clone(), serde_json::json!(val));
            }
            (Yaml::String(key), Yaml::Real(val)) => {
                tracing::trace!("Frontmatter: {key} = {val}");
                hm.insert(key.clone(), serde_json::Value::String(val.clone()));
            }
            (Yaml::String(key), Yaml::Boolean(val)) => {
                tracing::trace!("Frontmatter: {key} = {val}");
                hm.insert(key.clone(), serde_json::json!(val));
            }
            (Yaml::String(key), other_val) => {
                tracing::trace!("Frontmatter: {key} = {:?}", &other_val);
                if let Some(str_val) = other_val.as_str() {
                    hm.insert(key.clone(), serde_json::Value::String(str_val.to_string()));
                }
            }
            (k, v) => {
                tracing::warn!("Unexpected frontmatter key-value: {:?} = {:?}", k, v);
            }
        }
    }
    hm
}

/// Bytes read first when extracting frontmatter metadata. Frontmatter is at
/// the top of the file, so this almost always holds all of it; when it does
/// not ([`frontmatter_cut_short`]), the read is repeated up to
/// [`FRONTMATTER_FULL_MAX_BYTES`].
const FRONTMATTER_MAX_BYTES: usize = 8 * 1024;

/// The most read to find a frontmatter block that does not close within
/// [`FRONTMATTER_MAX_BYTES`] (an invoice with many fields, a contact with many
/// addresses). A block still open after this many bytes is reported and
/// ignored, as an unclosed block always was.
const FRONTMATTER_FULL_MAX_BYTES: usize = 1024 * 1024;

/// Whether `prefix`, the first `cap` bytes read of a note, opens a
/// frontmatter block it does not close although the file may go on — the
/// block may close after the cut. A prefix shorter than `cap` is the whole
/// file.
fn frontmatter_cut_short(prefix: &[u8], cap: usize) -> bool {
    if prefix.len() < cap {
        return false;
    }
    let decoded = String::from_utf8_lossy(prefix);
    let text = strip_bom(&decoded);
    let options = Options::ENABLE_YAML_STYLE_METADATA_BLOCKS;
    crate::frontmatter::starts_with_opening_line(text, options)
        && crate::frontmatter::leading_metadata(text, options).is_none()
}

/// The first bytes of a note that hold its whole frontmatter, through
/// `read_prefix(max_len)`: [`FRONTMATTER_MAX_BYTES`], or — when the block
/// does not close within them — up to [`FRONTMATTER_FULL_MAX_BYTES`]. A block
/// still open then is logged as a warning naming `file`; its metadata is
/// ignored, as for any unclosed block.
fn read_frontmatter_bytes<E>(
    file: &Path,
    read_prefix: impl Fn(usize) -> Result<Vec<u8>, E>,
) -> Result<Vec<u8>, E> {
    let prefix = read_prefix(FRONTMATTER_MAX_BYTES)?;
    if !frontmatter_cut_short(&prefix, FRONTMATTER_MAX_BYTES) {
        return Ok(prefix);
    }
    let full = read_prefix(FRONTMATTER_FULL_MAX_BYTES)?;
    if frontmatter_cut_short(&full, FRONTMATTER_FULL_MAX_BYTES) {
        tracing::warn!(
            path = %file.display(),
            "Frontmatter does not close within the first {FRONTMATTER_FULL_MAX_BYTES} \
             bytes; it is ignored for this note"
        );
    }
    Ok(full)
}

/// Frontmatter extracted from a file: the simplified metadata map plus the
/// typed relationships parsed from the raw YAML.
///
/// Returning both from a single read avoids a second file read for the typed
/// relationship path (the simplified map is lossy for array-of-object fields).
#[derive(Debug, Clone, Default)]
pub struct FileMetadata {
    /// The simplified frontmatter metadata (string/array/scalar values).
    pub metadata: SimpleMetadata,
    /// Typed relationships declared in frontmatter (unresolved endpoints).
    pub relationships: Vec<crate::relationships::RawRelationship>,
    /// Frontmatter values that are links, unresolved
    /// ([`crate::frontmatter_links::find_frontmatter_links`]).
    pub frontmatter_links: Vec<crate::frontmatter_links::FrontmatterLinkSource>,
}

pub fn extract_metadata_from_file<P: AsRef<Path>>(path: P) -> Result<FileMetadata, MarkdownError> {
    let path = path.as_ref();
    // Frontmatter is at the top: the first bytes, not the whole file.
    let buffer = read_frontmatter_bytes(path, |max_len| {
        crate::vault::read_prefix_native(path, max_len)
    })
    .map_err(|e| MarkdownError::ReadFailed {
        path: path.to_path_buf(),
        source: e,
    })?;
    Ok(extract_metadata_from_bytes(path, &buffer))
}

/// [`extract_metadata_from_file`] for a file in a vault: the same prefix read
/// ([`FRONTMATTER_MAX_BYTES`], more only for a longer frontmatter), through
/// [`crate::vault::Vault::read_prefix`].
///
/// Errors (and the YAML warning) name the file by its [`Vault::key`], which for
/// a [`crate::vault::LocalVault`] is the path the old file-based call printed.
///
/// [`Vault::key`]: crate::vault::Vault::key
pub fn extract_metadata_from_vault(
    vault: &dyn crate::vault::Vault,
    path: &crate::vault::VaultPath,
) -> Result<FileMetadata, MarkdownError> {
    let key = vault.key(path);
    let buffer =
        read_frontmatter_bytes(&key, |max_len| vault.read_prefix(path, max_len)).map_err(|e| {
            MarkdownError::ReadFailed {
                path: key.clone(),
                source: e.into(),
            }
        })?;
    Ok(extract_metadata_from_bytes(&key, &buffer))
}

/// The **lossless** frontmatter ([`lossless_frontmatter`]) of the note at
/// index key `file`, from the first bytes of it ([`read_frontmatter_bytes`]),
/// read through `vault`. An empty object without frontmatter.
pub fn lossless_frontmatter_from_vault(
    vault: &dyn crate::vault::Vault,
    file: &Path,
) -> Result<serde_json::Value, MarkdownError> {
    let read_failed = |source: std::io::Error| MarkdownError::ReadFailed {
        path: file.to_path_buf(),
        source,
    };
    let path = vault.vault_path(file).map_err(|e| read_failed(e.into()))?;
    let buffer = read_frontmatter_bytes(file, |max_len| vault.read_prefix(&path, max_len))
        .map_err(|e| read_failed(e.into()))?;
    let text = String::from_utf8_lossy(&buffer);
    Ok(lossless_frontmatter(&parse_frontmatter_block(&text).yaml))
}

/// Frontmatter (and the first-H1 title fallback) from the **first bytes** of a
/// markdown file — enough of them to hold the whole frontmatter block
/// ([`read_frontmatter_bytes`]). `path` is only used to name the file in the
/// warning a malformed YAML block logs.
///
/// Invalid UTF-8 is decoded lossily: a prefix can end mid-character, and a
/// stray byte in the body must not cost the note its metadata.
pub fn extract_metadata_from_bytes(path: &Path, buffer: &[u8]) -> FileMetadata {
    let decoded = String::from_utf8_lossy(buffer);
    let markdown_input = strip_bom(&decoded);
    // No markdown parse for the frontmatter: the leading block is found by a
    // byte scan of its own lines, and nothing after it is looked at unless the
    // title has to come from the first H1.
    let leading = crate::frontmatter::leading_metadata(
        markdown_input,
        Options::ENABLE_YAML_STYLE_METADATA_BLOCKS,
    );
    let mut hm = SimpleMetadata::new();
    let mut relationships = Vec::new();
    let mut frontmatter_links = Vec::new();
    if let Some(leading) = &leading {
        // A parse failure discards the *entire* frontmatter: `type`,
        // `aliases`, `relationships` and all. This is the scan path that
        // feeds the relationship index, so a silent drop here shows up as a
        // flood of "unresolved relationship endpoint" warnings from other
        // notes that referenced this one by an alias that never made it into
        // the index. Log it, naming the file, then fall back to empty
        // metadata exactly as before so the scan continues.
        let metadata_parsed = match crate::yaml_load::load_first_yaml_document(
            &markdown_input[leading.content.clone()],
        ) {
            Ok(doc) => doc,
            Err(e) => {
                tracing::warn!(
                    path = %path.display(),
                    "Failed to parse YAML frontmatter: {e}; the whole \
                     frontmatter block (including any `aliases` and \
                     `relationships`) is ignored for this note"
                );
                None
            }
        };

        if let Some(ref yaml) = metadata_parsed {
            relationships = crate::relationships::parse_relationships(yaml);
            frontmatter_links = crate::frontmatter_links::find_frontmatter_links(yaml);
        }
        hm = yaml_frontmatter_simplified(&metadata_parsed);
    }

    // If no frontmatter title, try to extract the first H1 from the content
    let body = leading.map_or(markdown_input, |leading| {
        &markdown_input[leading.body_start..]
    });
    if !hm.contains_key("title")
        && let Some(h1_text) = first_h1_in_body(body)
    {
        hm.insert("title".to_string(), serde_json::Value::String(h1_text));
    }

    FileMetadata {
        metadata: hm,
        relationships,
        frontmatter_links,
    }
}

/// Lowercases `text` and reduces it to alphanumerics and `-`.
///
/// Whitespace becomes `-`; every other non-alphanumeric character is dropped
/// *and* splits the text there, with the pieces rejoined by `-`. Punctuation
/// between two words therefore adds a separator rather than removing one:
/// `Hello, World!` slugifies to `hello--world`, the comma's rejoin dash landing
/// beside the one the space already produced. The doubled dash is load bearing
/// — these slugs are the `#anchor` targets of hand-written links in existing
/// repositories and cannot be "fixed" without breaking them.
///
/// Returns an empty string for input with nothing to keep; callers decide what
/// an empty slug means (`generate_anchor_id` substitutes `heading`, the body
/// class builder in `templates.rs` drops it).
pub(crate) fn slugify(text: &str) -> String {
    text.to_lowercase()
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || c == '-' {
                c
            } else if c.is_whitespace() {
                '-'
            } else {
                // Remove special characters
                ' '
            }
        })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join("-")
}

/// Generates a URL-safe anchor ID from heading text.
///
/// Handles duplicates by appending `-2`, `-3`, … and guarantees the emitted id
/// is unique across the whole document. `anchor_ids` therefore doubles as the
/// set of already-issued ids: a bare per-base counter is not sufficient, because
/// the composed suffix can collide with a *different* heading whose own slug
/// happens to match it (`["Step 1", "Step 1", "Step 1-2"]` would otherwise hand
/// out `step-1-2` twice).
fn generate_anchor_id(text: &str, anchor_ids: &mut HashMap<String, usize>) -> String {
    let base_id = slugify(text);

    // Handle empty IDs
    let base_id = if base_id.is_empty() {
        "heading".to_string()
    } else {
        base_id
    };

    // Walk the suffix upward until the composed candidate is genuinely unused.
    let mut count = anchor_ids.get(&base_id).copied().unwrap_or(0);
    let candidate = loop {
        count += 1;
        let candidate = if count == 1 {
            base_id.clone()
        } else {
            format!("{}-{}", base_id, count)
        };
        if !anchor_ids.contains_key(&candidate) {
            break candidate;
        }
    };

    anchor_ids.insert(base_id, count);
    // Reserve the emitted id itself so a later heading that slugifies straight
    // to it is pushed onto a different suffix instead of colliding.
    anchor_ids.entry(candidate.clone()).or_insert(0);
    candidate
}

/// The href pass 2 writes for a markdown link, and the absolute URL a bare
/// `[[Name]]` resolved to through the global wikilink index (when it did).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkHref {
    /// What goes into `<a href>` (before HTML escaping).
    pub href: String,
    /// `Some(absolute URL)` when a bare body wikilink resolved globally.
    pub global: Option<String>,
}

/// The href a markdown link's destination becomes: a tag link
/// (`Tags:rust`) its tag page, a bare body wikilink (`[[Name]]`, no `/`)
/// Obsidian-style — current folder first, else the first matching note
/// anywhere ([`WikilinkIndex::resolve_wikilink`], which answers only for the
/// global fallback, so same-folder links keep the default transform
/// byte-for-byte) — and anything else [`transform_link`].
///
/// The one implementation pass 2 and the link checker
/// (`crate::link_check`, which maps a broken emitted href back to its source
/// line) share, so the two cannot disagree. Email autolinks never reach it.
pub fn link_href(
    dest_url: &str,
    is_wikilink: bool,
    config: &LinkTransformConfig,
    valid_tag_sources: &HashSet<String>,
    wikilink_index: Option<&WikilinkIndex>,
) -> LinkHref {
    if let Some(wikilink) = parse_tag_link(dest_url, valid_tag_sources) {
        return LinkHref {
            href: transform_link(&wikilink.url_path(), config),
            global: None,
        };
    }
    let global = (is_wikilink && !dest_url.contains('/'))
        .then(|| {
            wikilink_index.and_then(|idx| {
                idx.resolve_wikilink(dest_url, &config.current_page_url, config.is_index_file)
            })
        })
        .flatten();
    match global {
        Some(abs) => LinkHref {
            href: transform_link(&abs, config),
            global: Some(abs),
        },
        None => LinkHref {
            href: transform_link(dest_url, config),
            global: None,
        },
    }
}

/// Processes a single markdown event, transforming it as needed.
///
/// This function is now synchronous because all async work (oembed fetching)
/// is done in the prefetch phase. Bare URLs are looked up in the prefetched
/// results instead of being fetched inline.
///
/// # Invariant
///
/// Exactly one event out for one event in. Arms may *rewrite* an event — a bare
/// URL and a `{{ vid(…) }}` shortcode both turn a `Text` into an `Html`, and a
/// media `Start(Image)` / `End(Image)` pair becomes two `Html`s — but nothing
/// here may insert, drop or reorder. [`TextLines`] records event indices before
/// this pass and reads them back after it, so a single inserted event would
/// silently misattribute every marker anchor after it. A rewritten `Text` is
/// harmless: its record simply goes unread.
fn process_event(
    event: pulldown_cmark::Event<'_>,
    mut state: EventState,
) -> (pulldown_cmark::Event<'_>, EventState) {
    match &event {
        Event::Start(Tag::Image {
            link_type,
            dest_url,
            title,
            id,
        }) => {
            // Transform the URL first for trailing-slash URL convention
            // This applies to all images/media, not just regular images
            let transformed_url = transform_asset_url(dest_url, &state.link_transform_config);

            match MediaEmbed::from_url_and_title(&transformed_url, title) {
                Some(media) => {
                    // the link title is actually the next Text event so need to split this to only produce the open tags
                    let html = media.to_html(true, state.server_mode, state.transcode_enabled);
                    state.current_media = Some(media);
                    (Event::Html(html.into()), state)
                }
                _ => {
                    let new_event = Event::Start(Tag::Image {
                        link_type: *link_type,
                        dest_url: CowStr::from(transformed_url),
                        title: title.clone(),
                        id: id.clone(),
                    });
                    (new_event, state)
                }
            }
        }
        Event::End(TagEnd::Image) => {
            if let Some(media) = state.current_media.take() {
                (Event::Html(media.html_close().into()), state)
            } else {
                (event, state)
            }
        }
        Event::Start(Tag::MetadataBlock(v)) => {
            state.metadata_source = Some(*v);
            state.in_metadata = true;
            (event.clone(), state)
        }
        Event::End(TagEnd::MetadataBlock(_)) => {
            state.in_metadata = false;
            (event.clone(), state)
        }
        Event::Start(Tag::Link {
            link_type: LinkType::Email,
            dest_url,
            ..
        }) => {
            // An email autolink (`<a@b.com>`) arrives as the bare address: the
            // HTML writer adds `mailto:` for `LinkType::Email`. It is not a path,
            // so it must not go through `transform_link` (which would prefix
            // `../` on non-index pages); record it with its scheme so link
            // tracking classifies it as external.
            state.in_link = true;
            state.current_link_dest = Some(format!("mailto:{dest_url}"));
            state.current_link_text.clear();
            (event.clone(), state)
        }
        // Track when we're inside a link (including autolinks like <http://...>)
        // and transform the link URL for trailing-slash URL convention
        // Also detect and transform tag links like [text](Tags:rust) -> [text](/tags/rust/)
        Event::Start(Tag::Link {
            link_type,
            dest_url,
            title,
            id,
        }) => {
            state.in_link = true;
            // Store the original destination URL for link tracking
            state.current_link_dest = Some(dest_url.to_string());
            state.current_link_text.clear();

            let is_wikilink = matches!(link_type, LinkType::WikiLink { .. });
            // Record namesake ambiguity separately from the resolution: a
            // same-folder link needs no rewrite yet can still have resolved
            // arbitrarily between two case-variant files, and a global-fallback
            // link that *did* rewrite may have had several candidates to
            // choose from.
            let ambiguous = if is_wikilink
                && !dest_url.contains('/')
                && parse_tag_link(dest_url, &state.valid_tag_sources).is_none()
            {
                state.wikilink_index.as_ref().and_then(|idx| {
                    idx.ambiguity_for(
                        dest_url,
                        &state.link_transform_config.current_page_url,
                        state.link_transform_config.is_index_file,
                    )
                })
            } else {
                None
            };
            if let Some(found) = ambiguous
                && !state.ambiguous_wikilinks.contains(&found)
            {
                state.ambiguous_wikilinks.push(found);
            }
            let LinkHref { href, global } = link_href(
                dest_url,
                is_wikilink,
                &state.link_transform_config,
                &state.valid_tag_sources,
                state.wikilink_index.as_deref(),
            );
            if let Some(abs) = global {
                // Override the recorded outbound target with the absolute
                // URL so link validation and backlinks resolve correctly
                // (its leading `/` makes `resolve_outbound_links` leave it
                // untouched, and the path resolver then finds it).
                state.current_link_dest = Some(abs);
            }
            let transformed_url = href;

            let new_event = Event::Start(Tag::Link {
                link_type: *link_type,
                dest_url: CowStr::from(transformed_url),
                title: title.clone(),
                id: id.clone(),
            });
            (new_event, state)
        }
        Event::End(TagEnd::Link) => {
            state.in_link = false;
            // Collect the outbound link
            if let Some(dest_url) = state.current_link_dest.take() {
                let (path, anchor) = split_url_anchor(&dest_url);
                let internal = is_internal_link(&dest_url);
                let link = OutboundLink {
                    to: path,
                    text: std::mem::take(&mut state.current_link_text),
                    anchor,
                    internal,
                    origin: None,
                };
                state.collected_links.push(link);
            }
            (event, state)
        }
        // Track code blocks to exclude from word count
        Event::Start(Tag::CodeBlock(_)) => {
            state.in_code_block = true;
            (event, state)
        }
        Event::End(TagEnd::CodeBlock) => {
            state.in_code_block = false;
            (event, state)
        }
        // Block boundaries for readability's sentence count: paragraphs,
        // headings, and list items whose last text did not end in `.!?` get
        // one implicit sentence credit. This avoids undercounting headings
        // ("Introduction") and terse bullet items ("Install Rust").
        Event::End(TagEnd::Paragraph | TagEnd::Heading(_) | TagEnd::Item) => {
            if state.block_needs_sentence_bump {
                state.sentence_count += 1;
                state.block_needs_sentence_bump = false;
            }
            (event, state)
        }
        Event::Text(text) => {
            // Accumulate link text when inside a link
            if state.in_link {
                state.current_link_text.push_str(text);
            }
            // Count words, sentences, and syllables in text content
            // (excluding metadata and code blocks).
            if !state.in_metadata && !state.in_code_block {
                for word in text.split_whitespace() {
                    state.word_count += 1;
                    state.syllable_count += crate::readability::count_syllables(word);
                }
                let (sentences_in_text, ends_with_terminator) = count_sentence_terminators(text);
                state.sentence_count += sentences_in_text;
                // Track whether the enclosing block still needs a sentence
                // bump at its End tag. Trailing whitespace is ignored: we
                // care whether the last non-space character is `.!?`.
                let trimmed = text.trim_end();
                if !trimmed.is_empty() {
                    state.block_needs_sentence_bump = !ends_with_terminator;
                }
            }
            if state.in_metadata {
                match crate::yaml_load::load_first_yaml_document(text) {
                    Ok(doc) => state.metadata_parsed = doc,
                    Err(e) => {
                        // Invalid YAML aborts the whole frontmatter block, so
                        // otherwise-valid fields (e.g. `style: slides`) are
                        // silently lost. Capture the error so it can be
                        // surfaced to the user instead of disappearing, and name
                        // the file — the error alone does not identify which of
                        // a repository's notes to go and fix.
                        tracing::warn!(
                            path = %state.file_path.display(),
                            "Failed to parse YAML frontmatter: {e}"
                        );
                        state.frontmatter_error = Some(e.to_string());
                    }
                }
                (event, state)
            } else if state.in_code_block {
                // Code blocks are verbatim: the vid shortcode and bare-URL
                // oembed rewrites below must never fire on sample code. Checked
                // after `in_metadata` (not folded into it) so we never run the
                // YAML loader over code text.
                (event, state)
            } else if !state.in_link && text.starts_with("http") && !text.contains(' ') {
                // Only process bare URLs that are NOT inside a link element.
                // URLs in <http://...> autolinks or [text](url) links are already
                // handled by markdown and shouldn't trigger oembed fetching.
                //
                // Look up the prefetched result instead of fetching inline.
                let url_str = text.to_string();
                let info = state
                    .prefetched_oembed
                    .get(&url_str)
                    .cloned()
                    .unwrap_or_else(|| PageInfo {
                        url: url_str,
                        ..Default::default()
                    });
                (Event::Html(info.html().into()), state)
            } else if text.trim_start().starts_with("{{") {
                if let Some(mut vid) = Vid::from_vid(text) {
                    vid.url = transform_asset_url(&vid.url, &state.link_transform_config);
                    (
                        Event::Html(
                            vid.to_html(false, state.server_mode, state.transcode_enabled)
                                .into(),
                        ),
                        state,
                    )
                } else {
                    (event, state)
                }
            } else {
                (event, state)
            }
        }
        // Raw HTML: relative `src`/`href`/`poster` values resolve like the
        // markdown image and link arms above. A rewrite, never an insert.
        Event::Html(html) | Event::InlineHtml(html) => {
            match transform_raw_html_urls(html, &state.link_transform_config) {
                Cow::Borrowed(_) => (event, state),
                Cow::Owned(rewritten) => {
                    let rewritten = CowStr::from(rewritten);
                    let new_event = if matches!(event, Event::Html(_)) {
                        Event::Html(rewritten)
                    } else {
                        Event::InlineHtml(rewritten)
                    };
                    (new_event, state)
                }
            }
        }
        _ => (event, state),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use tempfile::NamedTempFile;
    use yaml_rust2::YamlLoader;

    /// A labeled `aliases:` map is published once, as the flat list — not
    /// also as the generic flattening's `aliases.<label>` keys, which the info
    /// panel listed as duplicate rows.
    #[test]
    fn simplified_labeled_aliases_have_no_dot_keys() {
        let docs = YamlLoader::load_from_str(
            "title: Robert\naliases:\n  nickname: Bob\n  formal: Mr. Smith\n",
        )
        .unwrap();
        let hm = yaml_frontmatter_simplified(&docs.into_iter().next());
        assert_eq!(hm["aliases"], serde_json::json!(["Bob", "Mr. Smith"]));
        assert!(!hm.keys().any(|k| k.starts_with("aliases.")), "{hm:?}");
    }

    async fn render_markdown(content: &str) -> String {
        render_markdown_with_config(content, false, HashSet::new()).await
    }

    async fn render_markdown_with_tags(content: &str, tag_sources: HashSet<String>) -> String {
        render_markdown_with_config(content, false, tag_sources).await
    }

    /// Renders with an explicit `server_mode`, for asserting that output does
    /// *not* vary between a served page and a static build.
    async fn render_markdown_with_mode(content: &str, server_mode: bool) -> String {
        render_str_with_mode(content, server_mode).html
    }

    /// Options for an in-memory render rooted at `root`: no oembed, no review
    /// lines, no incomplete markers, no tag sources.
    fn plain_options(root: &Path, server_mode: bool) -> RenderOptions<'_> {
        RenderOptions {
            root_path: root,
            oembed_timeout_ms: 0,
            link_transform_config: LinkTransformConfig {
                markdown_extensions: vec!["md".to_string()],
                index_file: "index.md".to_string(),
                is_index_file: false,
                url_depth: None,
                current_page_url: String::new(),
                directory_url_probe: None,
                outside_links: None,
            },
            oembed_cache: None,
            server_mode,
            transcode_enabled: false,
            valid_tag_sources: HashSet::new(),
            review: ReviewLines::Omit,
            mark_incomplete: false,
            incomplete_markers: &[],
            wikilink_index: None,
            math_fences: true,
            data_fences: true,
            raw_html: crate::raw_html::RawHtmlPolicy::Passthrough,
            fences: crate::fences::FenceRules::NONE,
        }
    }

    /// Renders `content` without touching the filesystem.
    fn render_str_with_mode(content: &str, server_mode: bool) -> MarkdownRenderResult {
        let root = Path::new("/nonexistent-mbr-test-root");
        render_str(
            content,
            &root.join("note.md"),
            plain_options(root, server_mode),
        )
        .unwrap()
    }

    /// `frontmatter_value` keeps what the simplified map loses: nested maps,
    /// lists of maps, floats as numbers, nulls.
    #[test]
    fn frontmatter_value_is_lossless() {
        let result = render_str_with_mode(
            "---\ntitle: Invoice\nclient:\n  name: Acme\n  address: {city: Oslo}\n\
             items:\n  - {desc: Design, qty: 2, rate: 150.5}\n  - {desc: Build, qty: 1, rate: 99}\n\
             tax: 0.25\npaid: null\ntags: [a, 1, true]\n---\n\nBody\n",
            true,
        );
        assert_eq!(
            result.frontmatter_value,
            serde_json::json!({
                "title": "Invoice",
                "client": {"name": "Acme", "address": {"city": "Oslo"}},
                "items": [
                    {"desc": "Design", "qty": 2, "rate": 150.5},
                    {"desc": "Build", "qty": 1, "rate": 99},
                ],
                "tax": 0.25,
                "paid": null,
                "tags": ["a", 1, true],
            })
        );
        // The simplified map is unchanged: flattened, float as a string.
        assert_eq!(result.frontmatter.get("client.name"), Some(&"Acme".into()));
        assert_eq!(result.frontmatter.get("tax"), Some(&"0.25".into()));
    }

    #[test]
    fn frontmatter_value_is_an_empty_object_without_frontmatter() {
        let result = render_str_with_mode("# Just a body\n", true);
        assert_eq!(result.frontmatter_value, serde_json::json!({}));
    }

    #[test]
    fn render_str_strips_bom_before_frontmatter() {
        let result = render_str_with_mode("\u{feff}---\ntitle: Hi\n---\n\n# Body\n", false);
        assert_eq!(
            result.frontmatter.get("title").and_then(|v| v.as_str()),
            Some("Hi")
        );
        assert!(result.html.contains("Body"));
        assert!(!result.html.contains("title: Hi"));
    }

    /// `render_sync` is `render_str` plus a file read, and the async path
    /// shares every pass with it: all three must produce identical pages, with
    /// every optional table (review lines, incomplete markers, tag wikilinks)
    /// switched on.
    #[tokio::test]
    async fn render_str_matches_file_entry_points() {
        let content = "---\ntitle: T\ntags: [a]\n---\n\n# Head TODO: one\n\n\
            - [ ] task @due(2026-01-02)\n- item with [[Tags:rust]] and https://example.com/x.mp4\n\n\
            ```rust\nfn x() {}\n```\n\n--- {#s .c}\n\nTerm\n: def\n";
        let mut file = NamedTempFile::new().unwrap();
        file.write_all(content.as_bytes()).unwrap();
        let path = file.path().to_path_buf();
        let root = path.parent().unwrap().to_path_buf();
        let markers: Vec<String> = DEFAULT_MARKERS.iter().map(|m| m.to_string()).collect();
        let tags: HashSet<String> = ["tags".to_string()].into_iter().collect();
        let opts = || RenderOptions {
            review: ReviewLines::Emit,
            mark_incomplete: true,
            incomplete_markers: &markers,
            valid_tag_sources: tags.clone(),
            ..plain_options(&root, true)
        };

        let from_str = render_str(content, &path, opts()).unwrap();
        let o = opts();
        let from_sync = render_sync(
            path.clone(),
            o.root_path,
            o.oembed_timeout_ms,
            o.link_transform_config,
            o.oembed_cache,
            o.server_mode,
            o.transcode_enabled,
            o.valid_tag_sources,
            o.review,
            o.mark_incomplete,
            o.incomplete_markers,
            o.wikilink_index,
        )
        .unwrap();
        let o = opts();
        let from_async = render_with_cache(
            path.clone(),
            o.root_path,
            o.oembed_timeout_ms,
            o.link_transform_config,
            o.oembed_cache,
            o.server_mode,
            o.transcode_enabled,
            o.valid_tag_sources,
            o.review,
            o.mark_incomplete,
            o.incomplete_markers,
            o.wikilink_index,
        )
        .await
        .unwrap();

        assert!(from_str.html.contains("data-mbr-line"));
        assert!(from_str.html.contains("mbr-marker-"));
        assert_eq!(from_str.html, from_sync.html);
        assert_eq!(from_str.html, from_async.html);
        assert_eq!(from_str.frontmatter, from_sync.frontmatter);
        assert_eq!(from_str.outbound_links, from_async.outbound_links);
    }

    async fn render_markdown_with_config(
        content: &str,
        is_index_file: bool,
        tag_sources: HashSet<String>,
    ) -> String {
        let mut file = NamedTempFile::new().unwrap();
        file.write_all(content.as_bytes()).unwrap();
        let path = file.path().to_path_buf();
        let root = path.parent().unwrap().to_path_buf();
        let config = LinkTransformConfig {
            markdown_extensions: vec!["md".to_string()],
            index_file: "index.md".to_string(),
            is_index_file,
            url_depth: None,
            current_page_url: String::new(),
            directory_url_probe: None,
            outside_links: None,
        };
        // Tests run with server_mode=false, transcode_enabled=false, mark_incomplete=false
        let result = render(
            path,
            &root,
            100,
            config,
            false,
            false,
            tag_sources,
            ReviewLines::Omit,
            false,
            &[],
            None,
        )
        .await
        .unwrap();
        result.html
    }

    /// Render with `mark_incomplete = true` and the given marker list.
    async fn render_markdown_marked(content: &str, markers: &[&str]) -> String {
        render_result_marked(content, markers).await.html
    }

    /// As [`render_markdown_marked`], but keeps the headings and frontmatter
    /// alongside the HTML.
    async fn render_result_marked(content: &str, markers: &[&str]) -> MarkdownRenderResult {
        let mut file = NamedTempFile::new().unwrap();
        file.write_all(content.as_bytes()).unwrap();
        let path = file.path().to_path_buf();
        let root = path.parent().unwrap().to_path_buf();
        let config = LinkTransformConfig {
            markdown_extensions: vec!["md".to_string()],
            index_file: "index.md".to_string(),
            is_index_file: false,
            url_depth: None,
            current_page_url: String::new(),
            directory_url_probe: None,
            outside_links: None,
        };
        let owned: Vec<String> = markers.iter().map(|s| s.to_string()).collect();
        render(
            path,
            &root,
            0,
            config,
            false,
            false,
            HashSet::new(),
            ReviewLines::Omit,
            true,
            &owned,
            None,
        )
        .await
        .unwrap()
    }

    async fn render_result(content: &str) -> MarkdownRenderResult {
        let mut file = NamedTempFile::new().unwrap();
        file.write_all(content.as_bytes()).unwrap();
        let path = file.path().to_path_buf();
        let root = path.parent().unwrap().to_path_buf();
        let config = LinkTransformConfig {
            markdown_extensions: vec!["md".to_string()],
            index_file: "index.md".to_string(),
            is_index_file: false,
            url_depth: None,
            current_page_url: String::new(),
            directory_url_probe: None,
            outside_links: None,
        };
        render(
            path,
            &root,
            0,
            config,
            false,
            false,
            HashSet::new(),
            ReviewLines::Omit,
            false,
            &[],
            None,
        )
        .await
        .unwrap()
    }

    /// Renders `content` with an explicit current-page URL and wikilink index,
    /// for exercising Obsidian-style body-wikilink resolution.
    async fn render_with_wikilinks(
        content: &str,
        current_page_url: &str,
        url_depth: Option<usize>,
        wikilink_index: Option<Arc<WikilinkIndex>>,
    ) -> MarkdownRenderResult {
        let mut file = NamedTempFile::new().unwrap();
        file.write_all(content.as_bytes()).unwrap();
        let path = file.path().to_path_buf();
        let root = path.parent().unwrap().to_path_buf();
        let config = LinkTransformConfig {
            markdown_extensions: vec!["md".to_string()],
            index_file: "index.md".to_string(),
            is_index_file: false,
            url_depth,
            current_page_url: current_page_url.to_string(),
            directory_url_probe: None,
            outside_links: None,
        };
        render(
            path,
            &root,
            0,
            config,
            true, // server_mode
            false,
            HashSet::new(),
            ReviewLines::Omit,
            false,
            &[],
            wikilink_index,
        )
        .await
        .unwrap()
    }

    fn wikilink_note(url: &str, title: &str, stem: &str) -> crate::relationships::NoteRelInput {
        crate::relationships::NoteRelInput {
            url: url.to_string(),
            title: title.to_string(),
            stem: stem.to_string(),
            aliases: Vec::new(),
            is_index: false,
            relationships: Vec::new(),
        }
    }

    #[tokio::test]
    async fn wikilink_global_fallback_rewrites_href_and_records_absolute_target() {
        // `Patrick Walsh.md` lives in a *different* folder than the page that
        // references `[[Patrick Walsh]]`, so the global fallback rewrites the
        // href to the file's absolute URL and records that absolute target.
        let index = Arc::new(WikilinkIndex::new());
        index.rebuild(&[
            wikilink_note("/walsh/patrick-walsh/", "Patrick Walsh", "patrick-walsh"),
            wikilink_note("/notes/family/", "Family", "family"),
        ]);

        let result = render_with_wikilinks(
            "See [[Patrick Walsh]] here.",
            "/notes/family/",
            None, // server mode: absolute URL left as-is
            Some(index),
        )
        .await;

        assert!(
            result.html.contains(r#"href="/walsh/patrick-walsh/""#),
            "expected absolute href, got: {}",
            result.html
        );
        assert_eq!(
            result.outbound_links[0].to, "/walsh/patrick-walsh/",
            "outbound target should be the absolute URL for validation/backlinks"
        );
    }

    #[tokio::test]
    async fn wikilink_same_folder_keeps_default_transform() {
        // `patrick-walsh.md` is a same-folder sibling of the referencing page,
        // so the default relative transform is kept byte-for-byte (no absolute
        // rewrite, and the recorded target stays the raw relative name).
        let index = Arc::new(WikilinkIndex::new());
        index.rebuild(&[
            wikilink_note("/notes/patrick-walsh/", "Patrick Walsh", "patrick-walsh"),
            wikilink_note("/notes/family/", "Family", "family"),
        ]);

        let result = render_with_wikilinks(
            "See [[patrick-walsh]] here.",
            "/notes/family/",
            None,
            Some(index),
        )
        .await;

        assert!(
            !result.html.contains(r#"href="/notes/patrick-walsh/""#),
            "same-folder wikilink must not be rewritten to absolute: {}",
            result.html
        );
        assert!(
            result.html.contains(r#"href="../patrick-walsh""#),
            "expected default relative href, got: {}",
            result.html
        );
        assert_eq!(result.outbound_links[0].to, "patrick-walsh");
    }

    #[tokio::test]
    async fn invalid_yaml_frontmatter_is_captured_not_swallowed() {
        // Regression: this frontmatter uses `*` list markers with TAB
        // indentation (invalid YAML). yaml-rust2 aborts the whole document, so
        // the otherwise-valid `style: slides` field is silently discarded.
        // We must capture the parse error rather than swallow it.
        let content =
            "---\ntitle: \"Hi\"\nstyle: slides\ntags:\n\t* presentation\n\t* ai\n---\n# Heading\n";
        let result = render_result(content).await;

        assert!(
            result.frontmatter_error.is_some(),
            "expected a captured frontmatter parse error, got None"
        );
        // The valid `style` field is lost because the whole block failed to
        // parse — documents the failure mode the error report explains.
        assert!(
            !result.frontmatter.contains_key("style"),
            "expected style to be discarded when frontmatter fails to parse"
        );
    }

    #[tokio::test]
    async fn valid_yaml_frontmatter_has_no_error() {
        let content = "---\ntitle: \"Hi\"\nstyle: slides\n---\n# Heading\n";
        let result = render_result(content).await;
        assert!(result.frontmatter_error.is_none());
        assert!(result.frontmatter.contains_key("style"));
    }

    /// Every parse path goes through the contact hook: mixed `aliases` come out
    /// as a flat list of names, and a person's dates — legacy `born` included —
    /// as `dates.<label>` strings (the `site.json` contract).
    #[tokio::test]
    async fn simplified_frontmatter_normalizes_aliases_and_contact_dates() {
        let content = concat!(
            "---\n",
            "type: person\n",
            "title: Mary Doe\n",
            "born: 1898\n",
            "aliases:\n",
            "  - Mare\n",
            "  - maiden_name: Mary Smith\n",
            "dates:\n",
            "  anniversary: 06-10\n",
            "phones:\n",
            "  - mobile: \"555 0100\"\n",
            "---\n",
            "Body\n",
        );
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mary.md");
        std::fs::write(&path, content).unwrap();

        let scanned = extract_metadata_from_file(&path).unwrap().metadata;
        let rendered = render_result(content).await;
        let parsed = parse(&path).unwrap().frontmatter;
        for fm in [&scanned, &rendered.frontmatter, &parsed] {
            assert_eq!(fm["aliases"], serde_json::json!(["Mare", "Mary Smith"]));
            assert_eq!(fm["dates.birthday"], serde_json::json!("1898"));
            assert_eq!(fm["dates.anniversary"], serde_json::json!("--06-10"));
            assert_eq!(fm["born"], serde_json::json!(1898), "legacy key kept");
        }

        let contact = rendered.contact.expect("person → contact");
        assert_eq!(contact.phones[0].href.as_deref(), Some("tel:5550100"));
        assert_eq!(contact.alias_phrases, ["aka Mare", "née Mary Smith"]);
    }

    #[tokio::test]
    async fn contact_is_none_for_other_notes() {
        let result = render_result("---\ntype: event\n---\nBody\n").await;
        assert!(result.contact.is_none());
    }

    /// Frontmatter with two `to:` keys in one `relationships:` entry — the exact
    /// shape that cost a user their whole `person` frontmatter.
    const DUPLICATE_KEY_FRONTMATTER: &str = concat!(
        "---\n",
        "type: person\n",
        "aliases:\n",
        "  - Johnny Doe\n",
        "relationships:\n",
        "  - type: parent\n",
        "    to: \"[[Mary Doe]]\"\n",
        "    to: \"[[Sam Doe]]\"\n",
        "---\n",
        "# John Doe\n",
    );

    #[test]
    fn duplicate_frontmatter_key_warning_names_the_file() {
        // Regression: the repo-scan path discarded the parse error with `.ok()`
        // and logged nothing at all, so the note lost `type`, `aliases` and every
        // relationship with no way to tell which of hundreds of files was at
        // fault. The dropped `aliases` then produced a flood of "unresolved
        // relationship endpoint" warnings from *other* notes.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("john-doe.md");
        std::fs::write(&path, DUPLICATE_KEY_FRONTMATTER).unwrap();

        let (result, logs) =
            crate::test_support::capture_tracing(|| extract_metadata_from_file(&path));

        // Fallback behaviour is unchanged: still `Ok`, with empty metadata, so
        // the repo scan carries on.
        let meta = result.expect("extraction must still succeed");
        assert!(meta.relationships.is_empty());
        assert!(!meta.metadata.contains_key("type"));
        assert!(!meta.metadata.contains_key("aliases"));

        assert!(
            logs.contains("Failed to parse YAML frontmatter"),
            "expected a frontmatter warning, got: {logs}"
        );
        assert!(
            logs.contains("john-doe.md"),
            "the warning must name the file, got: {logs}"
        );
    }

    #[test]
    fn render_frontmatter_warning_names_the_file() {
        // The render path captured the error but logged it without the path, so
        // a page-load warning still could not be traced to a file. Driven on this
        // thread so `capture_tracing`'s thread-local subscriber sees it.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("broken-note.md");
        std::fs::write(&path, DUPLICATE_KEY_FRONTMATTER).unwrap();

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let (result, logs) = crate::test_support::capture_tracing(|| {
            runtime.block_on(render(
                path.clone(),
                dir.path(),
                0,
                LinkTransformConfig {
                    markdown_extensions: vec!["md".to_string()],
                    index_file: "index.md".to_string(),
                    is_index_file: false,
                    url_depth: None,
                    current_page_url: "/broken-note/".to_string(),
                    directory_url_probe: None,
                    outside_links: None,
                },
                true,
                false,
                HashSet::new(),
                ReviewLines::Omit,
                false,
                &[],
                None,
            ))
        });

        let result = result.expect("render must still succeed");
        assert!(result.frontmatter_error.is_some());
        assert!(
            logs.contains("Failed to parse YAML frontmatter"),
            "expected a frontmatter warning, got: {logs}"
        );
        assert!(
            logs.contains("broken-note.md"),
            "the warning must name the file, got: {logs}"
        );
    }

    #[tokio::test]
    async fn ambiguous_body_wikilink_is_reported_without_changing_resolution() {
        // Two notes titled "John Doe": the `[[John Doe]]` in the body resolves to
        // the smaller URL as always, and the arbitrary choice is now reported.
        let index = Arc::new(WikilinkIndex::new());
        index.rebuild(&[
            wikilink_note("/people/john-jr/", "John Doe", "john-jr"),
            wikilink_note("/people/john-sr/", "John Doe", "john-sr"),
        ]);

        let result = render_with_wikilinks(
            "His father was [[John Doe]], and also [[John Doe]] again.",
            "/notes/family/",
            None,
            Some(index),
        )
        .await;

        // Resolution unchanged.
        assert!(
            result.html.contains(r#"href="/people/john-jr/""#),
            "expected the first-wins target, got: {}",
            result.html
        );
        // Reported once, deduped across the two occurrences.
        assert_eq!(result.ambiguous_wikilinks.len(), 1);
        let found = &result.ambiguous_wikilinks[0];
        assert_eq!(found.raw, "[[John Doe]]");
        assert_eq!(found.resolved_to, "/people/john-jr/");
        assert_eq!(found.candidates, vec!["/people/john-sr/".to_string()]);
    }

    #[tokio::test]
    async fn unambiguous_body_wikilink_reports_nothing() {
        let index = Arc::new(WikilinkIndex::new());
        index.rebuild(&[
            wikilink_note("/people/john/", "John Doe", "john"),
            wikilink_note("/notes/family/", "Family", "family"),
        ]);

        let result = render_with_wikilinks(
            "See [[John Doe]] here.",
            "/notes/family/",
            None,
            Some(index),
        )
        .await;
        assert!(result.ambiguous_wikilinks.is_empty());
    }

    #[tokio::test]
    async fn wikilink_ambiguity_is_empty_without_an_index() {
        // CLI / QuickLook renders have no repo context at all.
        let result = render_result("See [[Anyone]] here.").await;
        assert!(result.ambiguous_wikilinks.is_empty());
    }

    #[test]
    fn extract_metadata_from_file_returns_relationships() {
        let mut file = NamedTempFile::new().unwrap();
        writeln!(
            file,
            "---\ntype: person\nborn: 1901-05-02\nrelationships:\n  - type: child\n    from: \"[[Sam Doe]]\"\n---\n# John\n"
        )
        .unwrap();
        let result = extract_metadata_from_file(file.path()).unwrap();
        assert_eq!(
            result.metadata.get("type"),
            Some(&serde_json::Value::String("person".to_string()))
        );
        assert_eq!(result.relationships.len(), 1);
        assert_eq!(result.relationships[0].rel_type, "child");
        assert_eq!(result.relationships[0].from.as_deref(), Some("[[Sam Doe]]"));
    }

    /// A note whose frontmatter is `lines` filler lines and then `last_key:
    /// here`, followed by a body with an H1.
    fn long_frontmatter_note(lines: usize) -> String {
        let filler: String = (0..lines)
            .map(|i| format!("field_{i:05}: some value for field {i}\n"))
            .collect();
        format!("---\n{filler}last_key: here\n---\n# Body Title\n\nText.\n")
    }

    /// The bytes [`read_frontmatter_bytes`] keeps for `text`, and the
    /// `max_len` of each read it made.
    fn frontmatter_reads(text: &str) -> (Vec<u8>, Vec<usize>) {
        let reads = std::cell::RefCell::new(Vec::new());
        let bytes = read_frontmatter_bytes(Path::new("n.md"), |max_len| {
            reads.borrow_mut().push(max_len);
            Ok::<_, std::io::Error>(text.as_bytes()[..text.len().min(max_len)].to_vec())
        })
        .unwrap();
        (bytes, reads.into_inner())
    }

    #[test]
    fn frontmatter_within_the_cap_is_one_short_read() {
        // A long body after a short frontmatter: the prefix holds the block.
        let note = format!("---\ntitle: T\n---\n{}", "body line\n".repeat(2000));
        assert!(note.len() > FRONTMATTER_MAX_BYTES);
        let (bytes, reads) = frontmatter_reads(&note);
        assert_eq!(reads, [FRONTMATTER_MAX_BYTES]);
        assert_eq!(bytes.len(), FRONTMATTER_MAX_BYTES);
        // A long file with no frontmatter, or starting with a thematic break
        // that is not an opener, is not read again either.
        for text in [
            "# Plain\n".repeat(2000),
            format!("----\n{}", "x\n".repeat(5000)),
        ] {
            assert_eq!(frontmatter_reads(&text).1, [FRONTMATTER_MAX_BYTES]);
        }
    }

    #[test]
    fn frontmatter_past_the_cap_is_read_whole() {
        let note = long_frontmatter_note(400);
        let fence = note.find("\n---\n").unwrap();
        assert!(fence > FRONTMATTER_MAX_BYTES, "the fence is past the cap");
        let (bytes, reads) = frontmatter_reads(&note);
        assert_eq!(reads, [FRONTMATTER_MAX_BYTES, FRONTMATTER_FULL_MAX_BYTES]);
        assert_eq!(bytes, note.as_bytes());

        let mut file = NamedTempFile::new().unwrap();
        file.write_all(note.as_bytes()).unwrap();
        let meta = extract_metadata_from_file(file.path()).unwrap().metadata;
        assert_eq!(meta.get("last_key"), Some(&serde_json::json!("here")));
        assert_eq!(
            meta.get("field_00000"),
            Some(&serde_json::json!("some value for field 0"))
        );
        // The body is found after the block: its H1 is the title fallback.
        assert_eq!(meta.get("title"), Some(&serde_json::json!("Body Title")));

        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("n.md"), &note).unwrap();
        let vault = crate::vault::LocalVault::new(dir.path());
        let path = crate::vault::VaultPath::new("n.md").unwrap();
        let from_vault = extract_metadata_from_vault(&vault, &path).unwrap().metadata;
        assert_eq!(from_vault, meta);
        let key = crate::vault::Vault::key(&vault, &path);
        let lossless = lossless_frontmatter_from_vault(&vault, &key).unwrap();
        assert_eq!(lossless["last_key"], "here");
    }

    #[test]
    fn frontmatter_that_never_closes_is_reported_not_truncated() {
        // Still open at the full-read limit: ignored, with a warning naming
        // the file, as any unclosed block is ignored.
        let lines = FRONTMATTER_FULL_MAX_BYTES / 25;
        let note = format!(
            "---\n{}",
            (0..lines)
                .map(|i| format!("field_{i:07}: value {i:07}\n"))
                .collect::<String>()
        );
        assert!(note.len() > FRONTMATTER_FULL_MAX_BYTES);
        let mut file = NamedTempFile::new().unwrap();
        file.write_all(note.as_bytes()).unwrap();
        let (meta, logs) =
            crate::test_support::capture_tracing(|| extract_metadata_from_file(file.path()));
        assert!(meta.unwrap().metadata.is_empty());
        assert!(
            logs.contains("Frontmatter does not close within the first"),
            "{logs}"
        );
    }

    #[test]
    fn sentence_terminator_basic_cases() {
        assert_eq!(count_sentence_terminators(""), (0, false));
        assert_eq!(count_sentence_terminators("Hello."), (1, true));
        assert_eq!(count_sentence_terminators("Hi! How are you?"), (2, true));
        // Ellipsis counts once.
        assert_eq!(count_sentence_terminators("Wait..."), (1, true));
        // Mid-sentence period not followed by whitespace shouldn't count.
        assert_eq!(count_sentence_terminators("v1.2.3 is out."), (1, true));
        // Missing trailing terminator.
        assert_eq!(count_sentence_terminators("No ending here"), (0, false));
    }

    #[tokio::test]
    async fn readability_counts_simple_paragraph() {
        let md = "The cat sat on the mat. The dog ran away.";
        let result = render_result(md).await;
        assert_eq!(result.word_count, 10);
        assert_eq!(result.sentence_count, 2);
        // Nine one-syllable words plus "away" (a-way, 2 syllables).
        assert_eq!(result.syllable_count, 11);
    }

    #[tokio::test]
    async fn readability_heading_without_terminator_bumps_sentence() {
        let md = "# Introduction\n\nHello world.";
        let result = render_result(md).await;
        assert_eq!(result.word_count, 3);
        // Heading ("Introduction") + "Hello world." = 2 sentences.
        assert_eq!(result.sentence_count, 2);
    }

    #[tokio::test]
    async fn readability_excludes_code_blocks() {
        let md = "Some prose here.\n\n```rust\nfn main() { println!(\"hi\"); }\n```\n";
        let result = render_result(md).await;
        assert_eq!(result.word_count, 3);
        assert_eq!(result.sentence_count, 1);
    }

    #[tokio::test]
    async fn readability_empty_document_has_zero_counts() {
        let result = render_result("").await;
        assert_eq!(result.word_count, 0);
        assert_eq!(result.sentence_count, 0);
        assert_eq!(result.syllable_count, 0);
    }

    // ---- task list rendering -------------------------------------------------

    /// The `<li>` body a task renders to, checkbox included, for exact-match
    /// assertions that stay readable.
    fn task_body(html: &str) -> String {
        let start = html.find("<li>").expect("a list item") + "<li>".len();
        let end = html.find("</li>").expect("a closed list item");
        html[start..end].to_string()
    }

    #[tokio::test]
    async fn canceled_marker_renders_a_checkbox_and_a_status_class() {
        // Replaces the old bare `<s>` hack: the class is what the theme styles,
        // and it sits on the text so a canceled parent does not strike out its
        // own subtasks.
        for md in ["- [-] canceled task", "* [-] canceled task"] {
            assert_eq!(
                task_body(&render_markdown(md).await),
                concat!(
                    r#"<input type="checkbox" class="mbr-task-check" id="mbr-task-1" "#,
                    r#"data-mbr-task-line="1" data-mbr-task-status="canceled" disabled>"#,
                    r#"<span class="mbr-task-text mbr-task-canceled">canceled task</span>"#
                ),
                "for {md:?}"
            );
        }
    }

    #[tokio::test]
    async fn moved_marker_is_canceled_and_shows_its_destination_date() {
        let html = render_markdown("- [>] moved along > 2026-08-04").await;
        assert_eq!(
            task_body(&html),
            concat!(
                r#"<input type="checkbox" class="mbr-task-check" id="mbr-task-1" "#,
                r#"data-mbr-task-line="1" data-mbr-task-status="canceled" disabled>"#,
                r#"<span class="mbr-task-text mbr-task-canceled">moved along</span>"#,
                r#" <time class="mbr-task-moved" datetime="2026-08-04">Aug 4</time>"#
            )
        );
    }

    #[tokio::test]
    async fn unchecked_and_checked_markers_carry_their_status() {
        let open = render_markdown("- [ ] unchecked item").await;
        assert!(
            open.contains(r#"data-mbr-task-status="open" disabled>"#),
            "{open}"
        );
        assert!(!open.contains(" checked"), "{open}");

        let done = render_markdown("- [x] checked item").await;
        assert!(
            done.contains(r#"data-mbr-task-status="done" checked disabled>"#),
            "{done}"
        );
    }

    #[tokio::test]
    async fn task_text_is_html_escaped() {
        let html = render_markdown("- [-] special chars: & < > \"").await;
        assert!(html.contains("special chars: &amp; &lt; &gt;"), "{html}");
    }

    #[tokio::test]
    async fn checkboxes_are_inert_in_every_mode() {
        // Interactivity is turned on by the frontend, not by the renderer, so
        // a static build and a served page emit identical markup.
        for server_mode in [false, true] {
            let html = render_markdown_with_mode("- [ ] a task", server_mode).await;
            assert!(html.contains(" disabled>"), "server_mode={server_mode}");
        }
    }

    #[tokio::test]
    async fn annotations_render_as_chips_instead_of_literal_text() {
        let html = render_markdown(
            "- [ ] write the report !!! #work @due(2026-08-05) @done(2026-08-04 12:11 PM)",
        )
        .await;
        assert_eq!(
            task_body(&html),
            concat!(
                r#"<input type="checkbox" class="mbr-task-check" id="mbr-task-1" "#,
                r#"data-mbr-task-line="1" data-mbr-task-status="open" disabled>"#,
                r#"<span class="mbr-task-text">write the report</span>"#,
                r#" <span class="mbr-task-pri mbr-task-pri-urgent" role="img" "#,
                r#"aria-label="Urgent priority" title="Urgent priority"></span>"#,
                r#" <span class="mbr-task-tag">#work</span>"#,
                r#" <time class="mbr-task-due" datetime="2026-08-05">Aug 5</time>"#,
                r#" <time class="mbr-task-completed" datetime="2026-08-04T12:11">Aug 4, 12:11 PM</time>"#
            )
        );
    }

    #[tokio::test]
    async fn obsidian_tasks_emoji_and_dataview_fields_render_as_chips() {
        let html = render_markdown(
            "- [x] ship it 🔺 📅 2026-10-31 ⏳ 2026-10-30 🛫 2026-10-01 ✅ 2026-11-01 [created:: 2026-09-01] ❌ 2026-11-02",
        )
        .await;
        assert_eq!(
            task_body(&html),
            concat!(
                r#"<input type="checkbox" class="mbr-task-check" id="mbr-task-1" "#,
                r#"data-mbr-task-line="1" data-mbr-task-status="done" checked disabled>"#,
                r#"<span class="mbr-task-text">ship it</span>"#,
                r#" <span class="mbr-task-pri mbr-task-pri-urgent" role="img" "#,
                r#"aria-label="Urgent priority" title="Urgent priority"></span>"#,
                r#" <time class="mbr-task-due" datetime="2026-10-31">Oct 31</time>"#,
                r#" <time class="mbr-task-scheduled" datetime="2026-10-30">Oct 30</time>"#,
                r#" <time class="mbr-task-completed" datetime="2026-11-01">Nov 1</time>"#,
                r#" <time class="mbr-task-canceled-on" datetime="2026-11-02">Nov 2</time>"#
            )
        );
        let dataview = render_markdown("- [ ] a [due:: 2026-10-31] (scheduled:: 2026-10-30)").await;
        assert!(
            dataview.contains(r#"<span class="mbr-task-text">a</span> <time class="mbr-task-due""#),
            "{dataview}"
        );
        assert!(dataview.contains("mbr-task-scheduled"), "{dataview}");
    }

    /// An org / Logseq planning line continues the task's paragraph; it
    /// becomes chips, and its text and line break leave the page.
    #[tokio::test]
    async fn org_planning_lines_render_as_chips_on_the_task() {
        let html = render_markdown(
            "- [ ] ship it\n  SCHEDULED: <2026-10-31 Sat>\n  DEADLINE: <2026-11-02 Mon 09:00 +1w>\n- [ ] next\n",
        )
        .await;
        assert!(!html.contains("SCHEDULED"), "{html}");
        assert!(!html.contains("DEADLINE"), "{html}");
        assert!(
            html.contains(concat!(
                r#"<span class="mbr-task-text">ship it</span>"#,
                r#" <time class="mbr-task-due" datetime="2026-11-02T09:00">Nov 2, 9:00 AM</time>"#,
                r#" <time class="mbr-task-scheduled" datetime="2026-10-31">Oct 31</time>"#
            )),
            "{html}"
        );
    }

    /// The renderer applies the scanner's rule: a planning line counts only
    /// directly after the task line, so the page and the task index agree.
    #[tokio::test]
    async fn a_planning_line_after_other_continuation_text_stays_prose() {
        let source = "- [ ] ship it\n  more words\n  SCHEDULED: <2026-10-31 Sat>\n";
        let html = render_markdown(source).await;
        assert!(html.contains("SCHEDULED: &lt;2026-10-31 Sat&gt;"), "{html}");
        assert!(!html.contains("mbr-task-scheduled"), "{html}");
        assert_eq!(crate::tasks::scan_source_tasks(source)[0].scheduled, None);
    }

    #[tokio::test]
    async fn a_task_with_no_annotations_emits_no_chips() {
        let html = render_markdown("- [ ] plain task").await;
        assert_eq!(
            task_body(&html),
            concat!(
                r#"<input type="checkbox" class="mbr-task-check" id="mbr-task-1" "#,
                r#"data-mbr-task-line="1" data-mbr-task-status="open" disabled>"#,
                r#"<span class="mbr-task-text">plain task</span>"#
            )
        );
    }

    /// The hard case: annotations arrive as text runs interleaved with inline
    /// formatting events, so they cannot be stripped from one flat string.
    #[tokio::test]
    async fn inline_formatting_survives_annotation_stripping() {
        let html = render_markdown("- [ ] fix **this** and *that* #bug").await;
        assert!(
            html.contains(
                r#"<span class="mbr-task-text">fix <strong>this</strong> and <em>that</em></span>"#
            ),
            "inline formatting and its spacing must survive: {html}"
        );
        assert!(
            html.contains(r#"<span class="mbr-task-tag">#bug</span>"#),
            "{html}"
        );
    }

    #[tokio::test]
    async fn links_inside_a_task_keep_working() {
        let html = render_markdown("- [ ] read [the guide](guide.md) !! @due(2026-08-05)").await;
        assert!(
            html.contains(r#"<a href="../guide/">the guide</a>"#),
            "{html}"
        );
        assert!(html.contains("mbr-task-pri-high"), "{html}");
        assert!(!html.contains("@due("), "{html}");
    }

    /// A trailing `< YYYY-MM-DD` says where a task came from. Nothing surfaces
    /// it, so it is stripped and dropped.
    #[tokio::test]
    async fn moved_from_marker_is_stripped_without_a_chip() {
        let html = render_markdown("- [ ] carried over < 2026-08-01").await;
        assert!(html.contains(">carried over</span>"), "{html}");
        assert!(!html.contains("2026-08-01"), "{html}");
    }

    #[tokio::test]
    async fn nested_subtasks_each_get_their_own_line_number() {
        let html = render_markdown("- [ ] parent\n\t- [ ] child one\n\t- [x] child two").await;
        for line in 1..=3 {
            assert!(
                html.contains(&format!(r#"data-mbr-task-line="{line}""#)),
                "missing line {line}: {html}"
            );
        }
        // The parent's text span must close before its subtask list, or the
        // chips would render underneath the children.
        assert!(
            html.contains("<span class=\"mbr-task-text\">parent</span>\n<ul>"),
            "the parent's text span must close before its subtask list: {html}"
        );
    }

    #[tokio::test]
    async fn a_marker_inside_a_fenced_code_block_is_left_alone() {
        let html = render_result("```\n- [-] not a checkbox\n- [ ] nor this\n```\n")
            .await
            .html;
        assert!(!html.contains("mbr-task-check"), "{html}");
        assert!(html.contains("- [-] not a checkbox"), "{html}");
        assert!(html.contains("- [ ] nor this"), "{html}");
    }

    #[tokio::test]
    async fn a_bracket_marker_outside_a_list_item_is_not_a_task() {
        // The old renderer turned any text starting with `[-] ` into a
        // checkbox, including ordinary prose.
        let html = render_result("[-] this is just a sentence\n").await.html;
        assert!(!html.contains("mbr-task-check"), "{html}");
        assert!(html.contains("[-] this is just a sentence"), "{html}");
    }

    // ---- task line numbers ---------------------------------------------------

    /// The 1-based lines advertised by the rendered checkboxes, in order.
    fn rendered_task_lines(html: &str) -> Vec<u32> {
        const ATTR: &str = "data-mbr-task-line=\"";
        html.match_indices(ATTR)
            .map(|(at, _)| {
                let rest = &html[at + ATTR.len()..];
                let end = rest.find('"').expect("unterminated attribute");
                rest[..end].parse().expect("numeric line")
            })
            .collect()
    }

    /// Line numbers must survive whatever sits between the tasks — headings,
    /// fences, blank lines, frontmatter — because they are derived from byte
    /// offsets rather than from counting events.
    #[tokio::test]
    async fn task_line_numbers_survive_intervening_blocks() {
        let md = concat!(
            "---\n",           // 1
            "title: T\n",      // 2
            "---\n",           // 3
            "\n",              // 4
            "# Heading\n",     // 5
            "\n",              // 6
            "- [ ] first\n",   // 7
            "\n",              // 8
            "```js\n",         // 9
            "// - [ ] fake\n", // 10
            "```\n",           // 11
            "\n",              // 12
            "Some prose.\n",   // 13
            "\n",              // 14
            "- [x] second\n",  // 15
            "- [-] third\n",   // 16
        );
        let html = render_result(md).await.html;
        assert_eq!(rendered_task_lines(&html), vec![7, 15, 16]);
        assert_eq!(
            rendered_task_lines(&html),
            crate::tasks::scan_source_tasks(md)
                .into_iter()
                .map(|task| task.line)
                .collect::<Vec<_>>(),
            "the renderer and the task index must agree about line numbers"
        );
    }

    #[tokio::test]
    async fn crlf_line_endings_do_not_shift_task_line_numbers() {
        let md = "- [ ] first\r\n\r\nprose\r\n\r\n- [x] second\r\n";
        let html = render_result(md).await.html;
        assert_eq!(rendered_task_lines(&html), vec![1, 5]);
    }

    /// The incomplete-block pass runs after the task rewrite, so it sees the
    /// annotation-stripped display text and must still wrap the item.
    #[tokio::test]
    async fn incomplete_markers_still_fire_inside_a_task() {
        let html = render_markdown_marked("- [ ] TODO: write it up #docs", &["TODO"]).await;
        assert!(html.contains(INCOMPLETE_SPAN_PREFIX), "{html}");
        assert!(html.contains("TODO: write it up"), "{html}");
        assert!(
            html.contains(r#"<span class="mbr-task-tag">#docs</span>"#),
            "{html}"
        );
        // One open, one close: the two passes must not interleave their spans
        // into overlapping tags.
        assert_eq!(incomplete_span_count(&html), 1, "{html}");
        // Both deep links exist for the same line, and they do not collide.
        assert!(html.contains(r#"id="mbr-task-1""#), "{html}");
        assert!(html.contains(r#"id="mbr-marker-1""#), "{html}");
    }

    /// The parser is handed the *wikilink-transformed* source, not the file on
    /// disk, so `transform_wikilinks` sits between the bytes on disk and the
    /// offsets the line numbers come from. For an ordinary single-line wikilink
    /// it rewrites within the line and the numbers are unaffected.
    #[tokio::test]
    async fn wikilinks_on_a_task_line_do_not_shift_its_line_number() {
        let sources: HashSet<String> = ["Tags".to_string()].into_iter().collect();
        let md = concat!(
            "- [ ] read about [[Tags:rust]] #study\n",
            "- [ ] and [[Tags:async]] too\n",
            "\n",
            "- [x] last one\n",
        );
        let html = render_markdown_with_tags(md, sources).await;
        assert_eq!(rendered_task_lines(&html), vec![1, 2, 4]);
        assert!(html.contains("href=\"/tags/rust/\""), "{html}");
        assert!(
            html.contains(r#"<span class="mbr-task-tag">#study</span>"#),
            "{html}"
        );
    }

    /// A `[[Source:value]]` whose brackets straddle a line break is not a
    /// wikilink, so the substitution cannot swallow the newline and the lines
    /// below keep their numbers.
    ///
    /// This used to be a pinned known limitation: the transformed source came
    /// out a line shorter than the file on disk, every later task advertised a
    /// line number one too small, and a line patch aimed at one of those numbers
    /// would have edited the wrong line.
    #[tokio::test]
    async fn a_multi_line_tag_wikilink_does_not_shift_later_line_numbers() {
        let sources: HashSet<String> = ["Tags".to_string()].into_iter().collect();
        let md = "- [ ] see [[Tags:\nrust]] here\n- [x] second\n";

        let expected: Vec<u32> = crate::tasks::scan_source_tasks(md)
            .into_iter()
            .map(|task| task.line)
            .collect();
        assert_eq!(expected, vec![1, 3]);

        let html = render_markdown_with_tags(md, sources).await;
        assert_eq!(
            rendered_task_lines(&html),
            expected,
            "the renderer and the task index must agree about line numbers"
        );
        // ...and it was not rewritten into a tag link on the way through.
        assert!(!html.contains("/tags/rust/"), "{html}");
    }

    #[test]
    fn line_index_maps_offsets_to_one_based_lines() {
        //             0123 456 78
        let index = LineIndex::build("ab\nc\n\nd");
        assert_eq!(index.line_of(0), 1);
        assert_eq!(index.line_of(2), 1); // the newline itself ends line 1
        assert_eq!(index.line_of(3), 2);
        assert_eq!(index.line_of(5), 3); // the empty line
        assert_eq!(index.line_of(6), 4);
        // Past the end is still the last line rather than a panic.
        assert_eq!(index.line_of(999), 4);

        assert_eq!(LineIndex::build("").line_of(0), 1);
    }

    #[test]
    fn split_extended_marker_requires_whitespace_after_the_box() {
        assert_eq!(
            split_extended_marker("[-] canceled"),
            Some((TaskStatus::Canceled, "canceled"))
        );
        assert_eq!(
            split_extended_marker("[>]\tmoved"),
            Some((TaskStatus::Canceled, "moved"))
        );
        assert_eq!(
            split_extended_marker("[-]"),
            Some((TaskStatus::Canceled, ""))
        );
        for text in ["[-]x", "[x] done", "[ ] open", "[?] what", "prose"] {
            assert_eq!(split_extended_marker(text), None, "for {text:?}");
        }
    }

    #[tokio::test]
    async fn test_yaml_frontmatter() {
        let md = "---\ntitle: Test Title\n---\n\n# Heading";
        let mut file = NamedTempFile::new().unwrap();
        file.write_all(md.as_bytes()).unwrap();
        let path = file.path().to_path_buf();
        let root = path.parent().unwrap().to_path_buf();
        let config = LinkTransformConfig {
            markdown_extensions: vec!["md".to_string()],
            index_file: "index.md".to_string(),
            is_index_file: false,
            url_depth: None,
            current_page_url: String::new(),
            directory_url_probe: None,
            outside_links: None,
        };
        let result = render(
            path,
            &root,
            100,
            config,
            false,
            false,
            HashSet::new(),
            ReviewLines::Omit,
            false,
            &[],
            None,
        )
        .await
        .unwrap();
        assert_eq!(
            result.frontmatter.get("title"),
            Some(&serde_json::Value::String("Test Title".to_string()))
        );
    }

    // H1 extraction tests
    #[test]
    fn test_extract_first_h1_basic() {
        let md = "# Hello World\n\nSome content";
        let result = extract_first_h1(md);
        assert_eq!(result, Some("Hello World".to_string()));
    }

    #[test]
    fn test_extract_first_h1_with_inline_formatting() {
        let md = "# Hello **World**\n\nSome content";
        let result = extract_first_h1(md);
        assert_eq!(result, Some("Hello World".to_string()));
    }

    #[test]
    fn test_extract_first_h1_none_when_no_h1() {
        let md = "## This is H2\n\nSome content";
        let result = extract_first_h1(md);
        assert_eq!(result, None);
    }

    #[test]
    fn test_extract_first_h1_returns_first_only() {
        let md = "# First H1\n\n# Second H1";
        let result = extract_first_h1(md);
        assert_eq!(result, Some("First H1".to_string()));
    }

    #[test]
    fn test_extract_first_h1_empty_doc() {
        let md = "";
        let result = extract_first_h1(md);
        assert_eq!(result, None);
    }

    #[tokio::test]
    async fn test_has_h1_true_when_first_heading_is_h1() {
        let md = "# Main Title\n\n## Subsection";
        let mut file = NamedTempFile::new().unwrap();
        file.write_all(md.as_bytes()).unwrap();
        let path = file.path().to_path_buf();
        let root = path.parent().unwrap().to_path_buf();
        let config = LinkTransformConfig {
            markdown_extensions: vec!["md".to_string()],
            index_file: "index.md".to_string(),
            is_index_file: false,
            url_depth: None,
            current_page_url: String::new(),
            directory_url_probe: None,
            outside_links: None,
        };
        let result = render(
            path,
            &root,
            100,
            config,
            false,
            false,
            HashSet::new(),
            ReviewLines::Omit,
            false,
            &[],
            None,
        )
        .await
        .unwrap();
        assert!(result.has_h1);
    }

    #[tokio::test]
    async fn test_has_h1_false_when_first_heading_is_h2() {
        let md = "## Subsection\n\n# Late H1";
        let mut file = NamedTempFile::new().unwrap();
        file.write_all(md.as_bytes()).unwrap();
        let path = file.path().to_path_buf();
        let root = path.parent().unwrap().to_path_buf();
        let config = LinkTransformConfig {
            markdown_extensions: vec!["md".to_string()],
            index_file: "index.md".to_string(),
            is_index_file: false,
            url_depth: None,
            current_page_url: String::new(),
            directory_url_probe: None,
            outside_links: None,
        };
        let result = render(
            path,
            &root,
            100,
            config,
            false,
            false,
            HashSet::new(),
            ReviewLines::Omit,
            false,
            &[],
            None,
        )
        .await
        .unwrap();
        assert!(!result.has_h1);
    }

    #[tokio::test]
    async fn test_title_fallback_from_h1() {
        // No frontmatter title, but has H1 - should extract title from H1
        let md = "# My Document Title\n\nSome content here.";
        let mut file = NamedTempFile::new().unwrap();
        file.write_all(md.as_bytes()).unwrap();
        let path = file.path().to_path_buf();
        let root = path.parent().unwrap().to_path_buf();
        let config = LinkTransformConfig {
            markdown_extensions: vec!["md".to_string()],
            index_file: "index.md".to_string(),
            is_index_file: false,
            url_depth: None,
            current_page_url: String::new(),
            directory_url_probe: None,
            outside_links: None,
        };
        let result = render(
            path,
            &root,
            100,
            config,
            false,
            false,
            HashSet::new(),
            ReviewLines::Omit,
            false,
            &[],
            None,
        )
        .await
        .unwrap();
        assert!(result.has_h1);
        assert_eq!(
            result.frontmatter.get("title"),
            Some(&serde_json::Value::String("My Document Title".to_string()))
        );
    }

    #[tokio::test]
    async fn test_frontmatter_title_takes_precedence() {
        // Frontmatter title should take precedence over H1
        let md = "---\ntitle: Frontmatter Title\n---\n\n# H1 Title";
        let mut file = NamedTempFile::new().unwrap();
        file.write_all(md.as_bytes()).unwrap();
        let path = file.path().to_path_buf();
        let root = path.parent().unwrap().to_path_buf();
        let config = LinkTransformConfig {
            markdown_extensions: vec!["md".to_string()],
            index_file: "index.md".to_string(),
            is_index_file: false,
            url_depth: None,
            current_page_url: String::new(),
            directory_url_probe: None,
            outside_links: None,
        };
        let result = render(
            path,
            &root,
            100,
            config,
            false,
            false,
            HashSet::new(),
            ReviewLines::Omit,
            false,
            &[],
            None,
        )
        .await
        .unwrap();
        assert!(result.has_h1);
        assert_eq!(
            result.frontmatter.get("title"),
            Some(&serde_json::Value::String("Frontmatter Title".to_string()))
        );
    }

    #[tokio::test]
    async fn test_no_title_when_no_frontmatter_and_no_h1() {
        // No frontmatter and no H1 - should have no title
        let md = "## Subsection\n\nSome content.";
        let mut file = NamedTempFile::new().unwrap();
        file.write_all(md.as_bytes()).unwrap();
        let path = file.path().to_path_buf();
        let root = path.parent().unwrap().to_path_buf();
        let config = LinkTransformConfig {
            markdown_extensions: vec!["md".to_string()],
            index_file: "index.md".to_string(),
            is_index_file: false,
            url_depth: None,
            current_page_url: String::new(),
            directory_url_probe: None,
            outside_links: None,
        };
        let result = render(
            path,
            &root,
            100,
            config,
            false,
            false,
            HashSet::new(),
            ReviewLines::Omit,
            false,
            &[],
            None,
        )
        .await
        .unwrap();
        assert!(!result.has_h1);
        assert_eq!(result.frontmatter.get("title"), None);
    }

    // Media embed tests
    #[tokio::test]
    async fn test_video_embed_from_image_syntax() {
        let md = "![My Video](video.mp4)";
        let html = render_markdown(md).await;
        assert!(html.contains("<video"));
        assert!(html.contains("video.mp4"));
        assert!(html.contains("<figcaption>"));
        assert!(html.contains("My Video"));
        assert!(html.contains("</figcaption></figure>"));
    }

    #[tokio::test]
    async fn test_vid_shortcode_apostrophe_path_not_curly_encoded() {
        // Smart punctuation curls the apostrophe; the path must be normalized back
        // to ASCII so the percent-encoded URL matches the real filename on disk.
        let html = render_markdown("{{ vid(path=\"World's Best.mp4\") }}").await;
        assert!(html.contains("World%27s%20Best.mp4"), "got: {html}");
        assert!(
            !html.contains("%E2%80%99"),
            "curly apostrophe leaked into URL: {html}"
        );
    }

    #[tokio::test]
    async fn test_audio_embed_from_image_syntax() {
        let md = "![Episode 1](podcast.mp3)";
        let html = render_markdown(md).await;
        assert!(html.contains("<audio"));
        assert!(html.contains("audio-embed"));
        assert!(html.contains("podcast.mp3"));
        assert!(html.contains("<figcaption>"));
        assert!(html.contains("Episode 1"));
        assert!(html.contains("</figcaption></figure>"));
    }

    #[tokio::test]
    async fn test_youtube_embed_from_image_syntax() {
        let md = "![Watch this](https://www.youtube-nocookie.com/watch?v=dQw4w9WgXcQ)";
        let html = render_markdown(md).await;
        assert!(html.contains("youtube-embed"));
        assert!(html.contains("youtube-nocookie.com/embed/dQw4w9WgXcQ"));
        assert!(html.contains("<figcaption>"));
        assert!(html.contains("Watch this"));
        assert!(html.contains("</figcaption></figure>"));
    }

    #[tokio::test]
    async fn test_youtube_short_url_embed() {
        let md = "![](https://youtu.be/dQw4w9WgXcQ)";
        let html = render_markdown(md).await;
        assert!(html.contains("youtube-embed"));
        assert!(html.contains("youtube-nocookie.com/embed/dQw4w9WgXcQ"));
    }

    #[tokio::test]
    async fn test_pdf_embed_from_image_syntax() {
        let md = "![Important Document](report.pdf)";
        let html = render_markdown(md).await;
        assert!(html.contains("pdf-embed"));
        // URL is transformed for trailing-slash convention (../report.pdf for non-index files)
        assert!(
            html.contains(r#"data="../report.pdf""#),
            "PDF URL should be transformed. Got: {}",
            html
        );
        assert!(html.contains(r#"type="application/pdf""#));
        assert!(html.contains("data-pdf-fallback"));
        assert!(html.contains("<figcaption>"));
        assert!(html.contains("Important Document"));
        assert!(html.contains("</figcaption></figure>"));
    }

    #[tokio::test]
    async fn test_pdf_embed_with_path() {
        let md = "![](docs/manual.pdf)";
        let html = render_markdown(md).await;
        assert!(html.contains("pdf-embed"));
        // URL is transformed for trailing-slash convention (../docs/manual.pdf for non-index files)
        assert!(
            html.contains(r#"data="../docs/manual.pdf""#),
            "PDF URL should be transformed. Got: {}",
            html
        );
    }

    #[tokio::test]
    async fn test_regular_image_not_converted() {
        let md = "![Alt text](photo.jpg)";
        let html = render_markdown(md).await;
        assert!(html.contains("<img"));
        assert!(html.contains("photo.jpg"));
        assert!(!html.contains("<video"));
        assert!(!html.contains("<audio"));
        assert!(!html.contains("pdf-embed"));
    }

    #[tokio::test]
    async fn test_multiple_media_types_in_document() {
        let md = r#"
# My Media

![Video](clip.mp4)

![Audio](song.mp3)

![PDF](doc.pdf)

![Image](photo.png)
"#;
        let html = render_markdown(md).await;
        assert!(html.contains("<video"));
        assert!(html.contains("<audio"));
        assert!(html.contains("pdf-embed"));
        assert!(html.contains("<img"));
    }

    #[tokio::test]
    async fn test_vid_shortcode() {
        let md = r#"{{ vid(path="test/video.mp4") }}"#;
        let html = render_markdown(md).await;
        println!("Output HTML: {}", html);
        assert!(html.contains("<video"), "Should contain video element");
        assert!(
            html.contains("/videos/test/video.mp4"),
            "Should contain video path"
        );
    }

    #[tokio::test]
    async fn test_vid_shortcode_with_spaces() {
        let md = r#"{{ vid(path="Eric Jones/Eric Jones - Metal 3.mp4")}}"#;
        let html = render_markdown(md).await;
        println!("Output HTML: {}", html);
        assert!(html.contains("<video"), "Should contain video element");
        assert!(
            html.contains("/videos/Eric%20Jones"),
            "Should contain URL-encoded path"
        );
    }

    // Link transformation tests
    #[tokio::test]
    async fn test_link_transformation_regular_markdown() {
        // Regular markdown file (not index) - links get ../ prefix
        let md = "[Other Doc](other.md)";
        let html = render_markdown_with_config(md, false, HashSet::new()).await;
        assert!(
            html.contains(r#"href="../other/""#),
            "Regular markdown should transform other.md to ../other/. Got: {}",
            html
        );
    }

    #[tokio::test]
    async fn test_link_transformation_index_file() {
        // Index file - links don't get ../ prefix
        let md = "[Other Doc](other.md)";
        let html = render_markdown_with_config(md, true, HashSet::new()).await;
        assert!(
            html.contains(r#"href="other/""#),
            "Index file should transform other.md to other/. Got: {}",
            html
        );
    }

    #[tokio::test]
    async fn test_link_transformation_preserves_absolute_urls() {
        let md = "[External](https://example.com)";
        let html = render_markdown(md).await;
        assert!(
            html.contains(r#"href="https://example.com""#),
            "Absolute URLs should remain unchanged"
        );
    }

    #[tokio::test]
    async fn test_link_transformation_with_anchor() {
        let md = "[Section](other.md#section)";
        let html = render_markdown_with_config(md, false, HashSet::new()).await;
        assert!(
            html.contains(r#"href="../other/#section""#),
            "Links with anchors should transform correctly. Got: {}",
            html
        );
    }

    #[tokio::test]
    async fn test_image_transformation_regular_markdown() {
        // Regular images (not media embeds) should also be transformed
        let md = "![Alt](images/photo.jpg)";
        let html = render_markdown_with_config(md, false, HashSet::new()).await;
        assert!(
            html.contains(r#"src="../images/photo.jpg""#),
            "Image URLs should be transformed. Got: {}",
            html
        );
    }

    #[tokio::test]
    async fn test_image_transformation_index_file() {
        let md = "![Alt](images/photo.jpg)";
        let html = render_markdown_with_config(md, true, HashSet::new()).await;
        assert!(
            html.contains(r#"src="images/photo.jpg""#),
            "Index file image URLs shouldn't get ../. Got: {}",
            html
        );
    }

    // Media embed URL transformation tests
    #[tokio::test]
    async fn test_video_embed_url_transformation() {
        // Video embeds in regular markdown files should get ../ prefix
        let md = "![My Video](video.mp4)";
        let html = render_markdown_with_config(md, false, HashSet::new()).await;
        assert!(
            html.contains("../video.mp4"),
            "Video URLs should be transformed with ../. Got: {}",
            html
        );
    }

    #[tokio::test]
    async fn test_video_embed_url_transformation_index_file() {
        // Video embeds in index files should NOT get ../ prefix
        let md = "![My Video](video.mp4)";
        let html = render_markdown_with_config(md, true, HashSet::new()).await;
        assert!(
            !html.contains("../video.mp4"),
            "Index file video URLs shouldn't get ../. Got: {}",
            html
        );
        assert!(
            html.contains("video.mp4"),
            "Video URL should be present. Got: {}",
            html
        );
    }

    #[tokio::test]
    async fn test_audio_embed_url_transformation() {
        // Audio embeds in regular markdown files should get ../ prefix
        let md = "![Podcast](episode.mp3)";
        let html = render_markdown_with_config(md, false, HashSet::new()).await;
        assert!(
            html.contains("../episode.mp3"),
            "Audio URLs should be transformed with ../. Got: {}",
            html
        );
    }

    #[tokio::test]
    async fn test_pdf_embed_url_transformation() {
        // PDF embeds in regular markdown files should get ../ prefix
        let md = "![Document](report.pdf)";
        let html = render_markdown_with_config(md, false, HashSet::new()).await;
        assert!(
            html.contains("../report.pdf"),
            "PDF URLs should be transformed with ../. Got: {}",
            html
        );
    }

    #[tokio::test]
    async fn test_pdf_embed_url_transformation_index_file() {
        // PDF embeds in index files should NOT get ../ prefix
        let md = "![Document](report.pdf)";
        let html = render_markdown_with_config(md, true, HashSet::new()).await;
        assert!(
            !html.contains("../report.pdf"),
            "Index file PDF URLs shouldn't get ../. Got: {}",
            html
        );
        assert!(
            html.contains("report.pdf"),
            "PDF URL should be present. Got: {}",
            html
        );
    }

    #[tokio::test]
    async fn test_media_embed_peer_file_transformation() {
        // Test the specific bug case: peer file in same folder as markdown
        // Markdown: docs/guide.md references peer-video.mp4 (docs/peer-video.mp4)
        // When served at /docs/guide/, browser sees ../peer-video.mp4 → /docs/peer-video.mp4 (correct!)
        let md = "![](peer-video.mp4)";
        let html = render_markdown_with_config(md, false, HashSet::new()).await;
        assert!(
            html.contains("../peer-video.mp4"),
            "Peer file video should get ../ prefix. Got: {}",
            html
        );
    }

    #[tokio::test]
    async fn test_media_embed_explicit_relative_path() {
        // Test ./file.mp4 syntax also gets transformed correctly
        let md = "![](./peer-video.mp4)";
        let html = render_markdown_with_config(md, false, HashSet::new()).await;
        assert!(
            html.contains("../peer-video.mp4"),
            "./peer-video.mp4 should transform to ../peer-video.mp4. Got: {}",
            html
        );
    }

    // Section attributes tests
    #[tokio::test]
    async fn test_section_attrs_with_id() {
        // Test that --- {#id} applies ID to the next section
        let md = "First section\n\n--- {#intro}\n\nSecond section";
        let html = render_markdown(md).await;
        assert!(
            html.contains(r#"<section id="intro">"#),
            "Section should have id='intro'. Got: {}",
            html
        );
    }

    #[tokio::test]
    async fn test_section_attrs_with_class() {
        // Test that --- {.highlight} applies class to the next section
        let md = "First section\n\n--- {.highlight}\n\nSecond section";
        let html = render_markdown(md).await;
        assert!(
            html.contains(r#"<section class="highlight">"#),
            "Section should have class='highlight'. Got: {}",
            html
        );
    }

    #[tokio::test]
    async fn test_section_attrs_with_multiple_classes() {
        // Test multiple classes
        let md = "First section\n\n--- {.slide .center}\n\nSecond section";
        let html = render_markdown(md).await;
        assert!(
            html.contains(r#"<section class="slide center">"#),
            "Section should have class='slide center'. Got: {}",
            html
        );
    }

    #[tokio::test]
    async fn test_section_attrs_with_data_attributes() {
        // Test data attributes
        let md = "First section\n\n--- {data-transition=\"slide\"}\n\nSecond section";
        let html = render_markdown(md).await;
        assert!(
            html.contains(r#"data-transition="slide""#),
            "Section should have data-transition='slide'. Got: {}",
            html
        );
    }

    #[tokio::test]
    async fn test_section_attrs_mixed() {
        // Test ID, class, and data attribute together
        let md = "First section\n\n--- {#main .highlight data-bg=\"blue\"}\n\nSecond section";
        let html = render_markdown(md).await;
        assert!(
            html.contains(r#"id="main""#),
            "Section should have id='main'. Got: {}",
            html
        );
        assert!(
            html.contains(r#"class="highlight""#),
            "Section should have class='highlight'. Got: {}",
            html
        );
        assert!(
            html.contains(r#"data-bg="blue""#),
            "Section should have data-bg='blue'. Got: {}",
            html
        );
    }

    #[tokio::test]
    async fn test_section_attrs_multiple_rules() {
        // Test multiple rules with attrs
        let md = "Section 0\n\n--- {#one}\n\nSection 1\n\n--- {#two}\n\nSection 2";
        let html = render_markdown(md).await;
        assert!(
            html.contains(r#"<section id="one">"#),
            "First rule section should have id='one'. Got: {}",
            html
        );
        assert!(
            html.contains(r#"<section id="two">"#),
            "Second rule section should have id='two'. Got: {}",
            html
        );
    }

    #[tokio::test]
    async fn test_plain_rule_still_works() {
        // Test that plain --- without attrs still creates a section
        let md = "First section\n\n---\n\nSecond section";
        let html = render_markdown(md).await;
        // Should have at least 2 sections (one before and one after the rule)
        let section_count = html.matches("<section>").count();
        assert!(
            section_count >= 1,
            "Plain rule should create sections. Got: {}",
            html
        );
        assert!(
            html.contains("<hr />"),
            "Should contain <hr /> divider. Got: {}",
            html
        );
    }

    #[tokio::test]
    async fn test_em_dash_with_non_attrs_text() {
        // Test that --- followed by text that isn't attrs is rendered normally
        // This becomes paragraph with em dash + text (not transformed to Rule)
        let md = "Some text\n\n--- not attrs\n\nMore text";
        let html = render_markdown(md).await;
        // Should NOT have a <hr /> since it's not a valid rule pattern
        // The em dash paragraph should be preserved as text
        assert!(
            html.contains("—"),
            "Em dash should be preserved. Got: {}",
            html
        );
    }

    #[tokio::test]
    async fn test_section_empty_attrs() {
        // Test that --- {} creates a section without any attributes
        let md = "First section\n\n--- {}\n\nSecond section";
        let html = render_markdown(md).await;
        // Should have a plain section (no id, class, or attrs)
        // The section should close and reopen with just <section>
        assert!(
            html.contains("<section>"),
            "Empty attrs should create plain section. Got: {}",
            html
        );
        assert!(
            html.contains("<hr />"),
            "Should contain <hr /> divider. Got: {}",
            html
        );
    }

    #[tokio::test]
    async fn test_section_attrs_with_whitespace() {
        // Test that whitespace inside braces is handled
        let md = "First section\n\n--- {  #intro  .highlight  }\n\nSecond section";
        let html = render_markdown(md).await;
        assert!(
            html.contains(r#"id="intro""#),
            "Whitespace should not affect ID parsing. Got: {}",
            html
        );
        assert!(
            html.contains(r#"class="highlight""#),
            "Whitespace should not affect class parsing. Got: {}",
            html
        );
    }

    #[tokio::test]
    async fn test_section_attrs_curly_quotes() {
        // Test curly quotes from smart punctuation (pulldown-cmark converts " to "")
        // Build the attrs string with explicit curly quotes
        let md = "First section\n\n--- {data-x=\u{201C}value\u{201D}}\n\nSecond section";
        let html = render_markdown(md).await;
        // The curly quotes should be normalized to straight quotes in output
        assert!(
            html.contains(r#"data-x="value""#),
            "Curly quotes should be normalized. Got: {}",
            html
        );
    }

    #[tokio::test]
    async fn test_section_attrs_html_escaping() {
        // Test that attribute values with HTML special chars are escaped
        // Note: Can't use <script> directly as pulldown-cmark interprets it as HTML
        // Use & and ' which need escaping but don't break markdown parsing
        let md = "First section\n\n--- {data-val=\"a & b\"}\n\nSecond section";
        let html = render_markdown(md).await;
        // The & should be escaped to &amp;
        assert!(
            html.contains("&amp;"),
            "HTML special chars should be escaped. Got: {}",
            html
        );
        assert!(
            html.contains(r#"data-val="a &amp; b""#),
            "Value should have escaped &. Got: {}",
            html
        );
    }

    // Section attributes are parsed from the source, not from the
    // smart-punctuated paragraph text (`--` → en dash, `'` → curly quote).

    #[tokio::test]
    async fn section_attrs_keep_double_dashes() {
        let md = "First\n\n--- {style=\"--pico-color:cyan;\"}\n\nSecond";
        let html = render_markdown(md).await;
        assert!(
            html.contains(r#"<section style="--pico-color:cyan;">"#),
            "`--` in a value must survive smart punctuation. Got: {html}"
        );
    }

    #[tokio::test]
    async fn section_attrs_accept_single_quotes() {
        let md = "First\n\n--- {data-x='a b'}\n\nSecond";
        let html = render_markdown(md).await;
        assert!(
            html.contains(r#"<section data-x="a b">"#),
            "single-quoted value with a space. Got: {html}"
        );
    }

    #[tokio::test]
    async fn section_attrs_mixed_quotes_dashes_and_ellipses() {
        let md = "First\n\n--- {#s .c title=\"it's -- fine...\" data-q='say \"hi\"' data-n=a--b...}\n\nSecond";
        let html = render_markdown(md).await;
        assert!(
            html.contains(
                r#"<section id="s" class="c" title="it's -- fine..." data-q="say &quot;hi&quot;" data-n="a--b...">"#
            ),
            "values must be the source text, escaped once. Got: {html}"
        );
    }

    #[test]
    fn section_attrs_from_source_in_render_str() {
        // The synchronous pipeline (QuickLook, render_sync) shares pass 1.
        let html = render_str_with_mode("A\n\n--- {style='--a:b'}\n\nB", false).html;
        assert!(html.contains(r#"<section style="--a:b">"#), "Got: {html}");
    }

    #[tokio::test]
    async fn section_attrs_from_source_after_nested_rule() {
        // A `--- {…}` inside a blockquote or list item is a plain `<hr />` (a
        // nested rule cannot close a section), but it still counts, so the next
        // top-level rule's attributes are the ones from *its* source line.
        let md = "A\n\n> --- {style=\"--q:1\"}\n\n- --- {style=\"--l:2\"}\n\n--- {style=\"--top:3\"}\n\nB";
        let html = render_markdown(md).await;
        assert!(html.contains(r#"<section style="--top:3">"#), "Got: {html}");
        assert!(
            !html.contains("--q:1") && !html.contains("--l:2"),
            "Got: {html}"
        );
    }

    #[tokio::test]
    async fn section_attrs_literal_em_dash_marker() {
        // `—` typed directly is the same rule; its attributes come from source too.
        let md = "A\n\n\u{2014} {style=\"--x:y\"}\n\nB";
        let html = render_markdown(md).await;
        assert!(html.contains(r#"<section style="--x:y">"#), "Got: {html}");
    }

    #[test]
    fn section_attrs_background_url_with_double_dash() {
        // The Reveal background rewrite sees the source value, so a file name
        // with `--` resolves instead of pointing at an en-dash name.
        let html = render_with_depth(
            "A\n\n--- {data-background-image=\"img--wide.png\"}\n\nB",
            Some(1),
        );
        assert!(
            html.contains(r#"data-background-image="../img--wide.png""#),
            "Got: {html}"
        );
    }

    #[test]
    fn section_attrs_keep_block_lines() {
        // The rule replaces the paragraph in place; later blocks keep their lines.
        let root = Path::new("/nonexistent-mbr-test-root");
        let opts = RenderOptions {
            review: ReviewLines::Emit,
            ..plain_options(root, true)
        };
        let html = render_str(
            "A\n\n--- {style=\"--x:y\" title='a...b'}\n\nB",
            &root.join("deck.md"),
            opts,
        )
        .unwrap()
        .html;
        assert!(
            html.contains(r#"<section style="--x:y" title="a...b">"#),
            "Got: {html}"
        );
        assert!(
            html.contains(r#"<p data-mbr-line="5">B</p>"#),
            "Got: {html}"
        );
    }

    /// A render with `data-mbr-line` on, for the leading-rule tests.
    fn render_with_lines(content: &str) -> String {
        let root = Path::new("/nonexistent-mbr-test-root");
        let opts = RenderOptions {
            review: ReviewLines::Emit,
            ..plain_options(root, true)
        };
        render_str(content, &root.join("deck.md"), opts)
            .unwrap()
            .html
    }

    #[test]
    fn leading_section_rule_styles_the_first_section() {
        let html = render_with_lines("--- {#title .dark}\n\n# Deck\n\nIntro\n");
        assert!(
            html.starts_with("<section id=\"title\" class=\"dark\">\n"),
            "Got: {html}"
        );
        assert_eq!(html.matches("<section").count(), 1, "Got: {html}");
        assert!(!html.contains("<hr"), "Got: {html}");
        assert!(!html.contains('\u{2014}'), "Got: {html}");
        // The dropped paragraph leaves later lines where they were.
        assert!(
            html.contains(r#"<h1 data-mbr-line="3" id="deck">"#),
            "Got: {html}"
        );
        assert!(
            html.contains(r#"<p data-mbr-line="5">Intro</p>"#),
            "Got: {html}"
        );
    }

    #[test]
    fn leading_section_rule_after_frontmatter_and_blank_lines() {
        let html = render_with_lines(
            "---\ntitle: Deck\nstyle: slides\n---\n\n\n\n--- {.cover}\n\nIntro\n",
        );
        assert!(
            html.starts_with("<section class=\"cover\">\n"),
            "Got: {html}"
        );
        assert_eq!(html.matches("<section").count(), 1, "Got: {html}");
        assert!(!html.contains("<hr"), "Got: {html}");
        assert!(
            html.contains(r#"<p data-mbr-line="10">Intro</p>"#),
            "Got: {html}"
        );
    }

    #[test]
    fn leading_section_rule_keeps_later_sections_numbered() {
        let html = render_str_with_mode(
            "--- {#one}\n\nA\n\n--- {#two}\n\nB\n\n---\n\nC\n\n--- {#four}\n\nD\n",
            false,
        )
        .html;
        let sections: Vec<&str> = html
            .split("<section")
            .skip(1)
            .map(|s| s.split('>').next().unwrap_or_default())
            .collect();
        assert_eq!(
            sections,
            [r#" id="one""#, r#" id="two""#, "", r#" id="four""#],
            "Got: {html}"
        );
        assert!(
            html.starts_with("<section id=\"one\">\n<p>A</p>"),
            "Got: {html}"
        );
    }

    #[test]
    fn leading_section_rule_background_is_rewritten() {
        let html = render_with_depth(
            "--- {data-background-image=\"bg--wide.jpg\"}\n\n# Title\n",
            Some(1),
        );
        assert!(
            html.starts_with("<section data-background-image=\"../bg--wide.jpg\">\n"),
            "Got: {html}"
        );
        assert_eq!(html.matches("<section").count(), 1, "Got: {html}");
    }

    #[tokio::test]
    async fn leading_section_rule_keeps_incomplete_markers_aligned() {
        let html = render_markdown_marked("--- {.cover}\n\nTODO: write it\n", &["TODO"]).await;
        assert!(html.starts_with("<section class=\"cover\">"), "Got: {html}");
        assert!(html.contains(r#"id="mbr-marker-3""#), "Got: {html}");
    }

    #[test]
    fn plain_leading_rule_is_unchanged() {
        let html = render_str_with_mode("---\n\nA\n", false).html;
        assert_eq!(
            html,
            "<section>\n</section>\n<hr />\n<section>\n<p>A</p>\n</section>\n"
        );
    }

    #[test]
    fn second_leading_section_rule_opens_a_section() {
        // The first section is styled once; another rule before any content is
        // the author asking for a new (empty) section.
        let html = render_str_with_mode("--- {#a}\n\n--- {#b}\n\nB\n", false).html;
        assert_eq!(
            html,
            "<section id=\"a\">\n</section>\n<hr />\n<section id=\"b\">\n<p>B</p>\n</section>\n"
        );
    }

    #[test]
    fn section_rule_after_content_is_unchanged() {
        for content in [
            "A\n\n--- {#x}\n\nB\n",
            "<!-- note -->\n\n--- {#x}\n\nB\n",
            "---\ntitle: T\n---\n\nA\n\n--- {#x}\n\nB\n",
        ] {
            let html = render_str_with_mode(content, false).html;
            assert!(html.starts_with("<section>\n"), "{content:?} → {html}");
            assert!(
                html.contains("</section>\n<hr />\n<section id=\"x\">\n<p>B</p>"),
                "{content:?} → {html}"
            );
        }
    }

    #[test]
    fn heading_attrs_are_not_smart_punctuated() {
        // pulldown-cmark parses heading attributes from the source itself.
        let html = render_str_with_mode("# Title {style=--x:y data-n=a...b}", false).html;
        assert!(
            html.contains(r#"style="--x:y""#) && html.contains(r#"data-n="a...b""#),
            "Got: {html}"
        );
    }

    #[test]
    fn section_rule_source_attrs_slices_the_block() {
        assert_eq!(
            section_rule_source_attrs("--- {style=\"--a\"}\n"),
            Some("{style=\"--a\"}")
        );
        assert_eq!(section_rule_source_attrs("&mdash; {a=b}"), Some("{a=b}"));
        assert_eq!(section_rule_source_attrs("--- &#123;a&#125;"), None);
    }

    // ============ Raw HTML policy tests ============

    /// `content` rendered in server mode under `policy`.
    fn render_with_policy(content: &str, policy: crate::raw_html::RawHtmlPolicy) -> String {
        let root = Path::new("/nonexistent-mbr-test-root");
        render_str(
            content,
            &root.join("note.md"),
            RenderOptions {
                raw_html: policy,
                ..plain_options(root, true)
            },
        )
        .expect("render")
        .html
    }

    /// A note exercising both author HTML and mbr's own markup: a section with
    /// attributes, a task, a wikilink, a media embed, a chat bubble and a math
    /// fence. None of mbr's markup may be touched by a raw-HTML policy.
    const MIXED_NOTE: &str = "\
# Title {onclick=alert(1) data-x=1}

Text <script>alert('inline')</script> and <kbd>Ctrl</kbd> <img src=x onerror=alert(2)>.

<div class=\"box\" onmouseover=\"alert(3)\">
<script>alert('block')</script>
<b>bold</b> <a href=\"javascript:alert(4)\">js</a>
</div>

--- {.intro onclick=alert(5) data-background-iframe=\"javascript:alert(6)\" data-transition=slide}

- [ ] a task

[[Some Note]]

![clip](media/clip.mp4)

```chat
{{Ann|hi <script>alert(7)</script> <b>there</b>|}}
```

```math
x < y
```

https://gist.github.com/rpinna/b97f8505940f255e8ebbd9a17c76f3ea
";

    #[test]
    fn raw_html_passthrough_is_unchanged() {
        use crate::raw_html::RawHtmlPolicy;
        let html = render_with_policy(MIXED_NOTE, RawHtmlPolicy::Passthrough);
        assert_eq!(html, render_str_with_mode(MIXED_NOTE, true).html);
        assert!(html.contains("<script>alert('block')</script>"), "{html}");
        assert!(html.contains("gist.github.com/rpinna/b97f8505940f255e8ebbd9a17c76f3ea.js"));
    }

    /// mbr's own markup on the page, whatever the policy.
    fn assert_mbr_markup_intact(html: &str) {
        assert!(html.contains("<section class=\"intro\""), "section: {html}");
        assert!(
            html.contains("data-transition=\"slide\""),
            "section attr: {html}"
        );
        assert!(html.contains("mbr-task-check"), "task: {html}");
        assert!(html.contains("<video"), "media embed: {html}");
        assert!(html.contains("class=\"mbr-chat"), "chat: {html}");
        assert!(html.contains("math math-display"), "math fence: {html}");
        assert!(html.contains("x &lt; y"), "math source: {html}");
        assert!(html.contains("data-x=\"1\""), "heading attr: {html}");
    }

    /// Nothing that runs script survives.
    fn assert_no_script(html: &str) {
        let lower = html.to_ascii_lowercase();
        assert!(!lower.contains("<script"), "script tag: {html}");
        assert!(!lower.contains("javascript:"), "script URL: {html}");
        for handler in ["onclick", "onerror", "onmouseover"] {
            assert!(!lower.contains(&format!("{handler}=")), "{handler}: {html}");
        }
    }

    #[test]
    fn raw_html_sanitize_strips_scripts_and_keeps_mbr_markup() {
        let html = render_with_policy(MIXED_NOTE, crate::raw_html::RawHtmlPolicy::Sanitize);
        assert_no_script(&html);
        assert_mbr_markup_intact(&html);
        // The author's formatting survives, split across events or not.
        assert!(html.contains("<kbd>Ctrl</kbd>"), "{html}");
        assert!(html.contains("<div class=\"box\">"), "{html}");
        assert!(html.contains("<b>bold</b>"), "{html}");
        assert!(html.contains("<b>there</b>"), "chat bubble: {html}");
        // Script content is dropped, not shown.
        assert!(!html.contains("alert('block')"), "{html}");
        // A bare gist URL is a plain link, not a third-party script.
        assert!(!html.contains(".js\""), "{html}");
    }

    #[test]
    fn raw_html_escape_shows_the_source_as_text() {
        let html = render_with_policy(MIXED_NOTE, crate::raw_html::RawHtmlPolicy::Escape);
        // The author's markup is text: no live tag, and no handler on the
        // elements mbr writes (heading, section).
        assert!(!html.contains("<script"), "{html}");
        assert!(!html.contains("<img src=x"), "{html}");
        let tags: Vec<&str> = html
            .split('<')
            .filter_map(|t| t.split('>').next())
            .filter(|t| t.starts_with("h1") || t.starts_with("section"))
            .collect();
        assert!(
            tags.iter()
                .all(|t| !t.contains("onclick") && !t.contains("javascript:")),
            "{tags:?}"
        );
        assert_mbr_markup_intact(&html);
        assert!(html.contains("&lt;kbd&gt;Ctrl&lt;/kbd&gt;"), "{html}");
        assert!(
            html.contains("&lt;script&gt;alert('block')&lt;/script&gt;"),
            "{html}"
        );
        assert!(!html.contains("<kbd>"), "{html}");
        assert!(!html.contains("<div class=\"box\""), "{html}");
    }

    #[test]
    fn raw_html_escape_hides_comments() {
        let html = render_with_policy(
            "a <!-- secret --> b\n\n<!-- block secret -->\n\nc\n",
            crate::raw_html::RawHtmlPolicy::Escape,
        );
        assert!(!html.contains("secret"), "{html}");
        assert!(html.contains("<p>c</p>"), "{html}");
    }

    #[test]
    fn raw_html_sanitize_keeps_details_across_blocks() {
        let html = render_with_policy(
            "<details>\n<summary>More</summary>\n\nInside **markdown**\n\n</details>\n",
            crate::raw_html::RawHtmlPolicy::Sanitize,
        );
        let open = html.find("<details>").expect("details open");
        let inner = html.find("<strong>markdown</strong>").expect("markdown");
        let close = html.find("</details>").expect("details close");
        assert!(open < inner && inner < close, "{html}");
    }

    // ============ Raw HTML URL tests ============

    /// The `href` a markdown link to `path` gets on a non-index page.
    fn link_href(path: &str, url_depth: Option<usize>) -> String {
        let html = render_with_depth(&format!("[x]({path})"), url_depth);
        let start = html.find("href=\"").expect("link href") + 6;
        let len = html[start..].find('"').expect("closing quote");
        html[start..start + len].to_string()
    }

    #[test]
    fn raw_html_block_img_src_resolves_like_a_markdown_image() {
        let md = "<p align=\"center\">\n    <img src=\"docs/images/x.png\" width=\"900\" alt=\"hero\">\n</p>\n";
        for depth in [None, Some(0), Some(2)] {
            let expected = image_src("docs/images/x.png", depth);
            let html = render_with_depth(md, depth);
            assert!(
                html.contains(&format!(r#"<img src="{expected}" width="900" alt="hero">"#)),
                "depth {depth:?}: expected src {expected}. Got: {html}"
            );
        }
        // Spelled out once, so the comparison cannot pass vacuously.
        assert!(render_with_depth(md, None).contains(r#"src="../docs/images/x.png""#));
    }

    #[test]
    fn raw_html_inline_img_in_a_paragraph() {
        let html = render_with_depth("Look: <img src=\"pic.png\" alt=\"p\"> here.", None);
        assert!(html.contains(r#"<img src="../pic.png" alt="p">"#), "{html}");
    }

    #[test]
    fn raw_html_anchor_href_resolves_like_a_markdown_link() {
        for depth in [None, Some(2)] {
            for path in ["other.md", "docs/guide.md", "/abs/page.md", "pic.png"] {
                let expected = link_href(path, depth);
                let html = render_with_depth(&format!("<a href=\"{path}\">x</a>"), depth);
                assert!(
                    html.contains(&format!(r#"<a href="{expected}">"#)),
                    "depth {depth:?}, {path} should become {expected}. Got: {html}"
                );
            }
        }
        assert!(
            render_with_depth("<a href=\"other.md\">x</a>", None).contains(r#"href="../other/""#)
        );
    }

    #[test]
    fn raw_html_single_quotes_and_poster() {
        let html = render_with_depth(
            "<video src='clip.mp4' poster='still.jpg' controls></video>\n",
            None,
        );
        assert!(
            html.contains("<video src='../clip.mp4' poster='../still.jpg' controls>"),
            "{html}"
        );
    }

    #[test]
    fn raw_html_entities_round_trip() {
        let html = render_with_depth("<a href=\"page.html?a=1&amp;b=2\">x</a>", None);
        assert!(
            html.contains(r#"href="../page.html?a=1&amp;b=2""#),
            "{html}"
        );
    }

    #[test]
    fn raw_html_left_alone_byte_for_byte() {
        for chunk in [
            "<img src=\"https://example.com/a.png\">",
            "<img src=\"//cdn.example.com/a.png\">",
            "<a href=\"#frag\">x</a>",
            "<a href=\"mailto:me@example.com\">x</a>",
            "<img src=\"data:image/png;base64,iVBORw0KGgo=\">",
            "<img data-src=\"x.png\">",
            "<use xlink:href=\"x.svg#a\"/>",
            "<img SRC = \"/root.png\">",
            "<a HREF=\"#x&amp;y\">x</a>",
        ] {
            let html = render_with_depth(chunk, None);
            assert!(
                html.contains(chunk),
                "{chunk} must survive verbatim. Got: {html}"
            );
        }
    }

    #[test]
    fn raw_html_index_page_gets_no_parent_prefix() {
        let root = Path::new("/nonexistent-mbr-test-root");
        let base = plain_options(root, true);
        let opts = RenderOptions {
            link_transform_config: LinkTransformConfig {
                is_index_file: true,
                ..base.link_transform_config.clone()
            },
            ..base
        };
        let html = render_str(
            "<img src=\"images/x.png\">\n\n<a href=\"other.md\">o</a>",
            &root.join("index.md"),
            opts,
        )
        .unwrap()
        .html;
        assert!(html.contains(r#"<img src="images/x.png">"#), "{html}");
        assert!(html.contains(r#"<a href="other/">"#), "{html}");
    }

    #[test]
    fn raw_html_in_code_is_untouched() {
        let html = render_with_depth(
            "```html\n<img src=\"x.png\">\n```\n\nInline `<img src=\"y.png\">` too.",
            None,
        );
        assert!(html.contains(r#"&lt;img src="x.png"&gt;"#), "{html}");
        assert!(html.contains(r#"&lt;img src="y.png"&gt;"#), "{html}");
        assert!(
            !html.contains("../x.png") && !html.contains("../y.png"),
            "{html}"
        );
    }

    #[test]
    fn transform_raw_html_urls_borrows_when_nothing_changes() {
        let config = plain_options(Path::new("/r"), true).link_transform_config;
        for chunk in [
            "<div>",
            "</p>\n",
            "<a href=\"https://x.y/\">",
            "<img data-src=\"a.png\">",
        ] {
            assert!(
                matches!(transform_raw_html_urls(chunk, &config), Cow::Borrowed(c) if c == chunk),
                "{chunk}"
            );
        }
        // Several attributes in one chunk, only the relative ones rewritten.
        let out = transform_raw_html_urls(
            "<a href=\"a.md\"><img src=\"https://x/y.png\"> <img src=\"b.png\"></a>",
            &config,
        );
        assert_eq!(
            out,
            "<a href=\"../a/\"><img src=\"https://x/y.png\"> <img src=\"../b.png\"></a>"
        );
    }

    /// The README's hero: a `<picture>` whose dark-mode `<source srcset>` must
    /// resolve like its `<img src>`, or dark mode loads
    /// `/README/docs/images/screens/hero-dark.png` and shows nothing.
    #[test]
    fn raw_html_picture_srcset_resolves_like_its_img() {
        let md = concat!(
            "<p align=\"center\">\n",
            "  <picture>\n",
            "    <source media=\"(prefers-color-scheme: dark)\" srcset=\"docs/images/screens/hero-dark.png\">\n",
            "    <img src=\"docs/images/screens/hero-light.png\" width=\"900\" alt=\"...\">\n",
            "  </picture>\n",
            "</p>\n",
        );
        let root = Path::new("/nonexistent-mbr-test-root");
        let html = render_str(md, &root.join("README.md"), plain_options(root, true))
            .unwrap()
            .html;
        assert!(
            html.contains(r#"srcset="../docs/images/screens/hero-dark.png""#),
            "{html}"
        );
        assert!(
            html.contains(r#"src="../docs/images/screens/hero-light.png""#),
            "{html}"
        );
    }

    #[test]
    fn raw_html_srcset_candidates_keep_descriptors_in_build_mode() {
        let a = image_src("img/a.png", Some(2));
        let b = image_src("img/b.png", Some(2));
        let html = render_with_depth(
            "<img srcset=\"img/a.png 480w,\n     img/b.png 800w\" src=\"img/a.png\">\n",
            Some(2),
        );
        assert!(
            html.contains(&format!("srcset=\"{a} 480w,\n     {b} 800w\" src=\"{a}\"")),
            "{html}"
        );
        assert!(a.starts_with("../"), "build depth must add a prefix: {a}");
    }

    #[test]
    fn raw_html_srcset_mixed_external_and_relative() {
        let html = render_with_depth(
            "<img srcset='https://cdn.example.com/a.png 1x, b.png 2x'>",
            None,
        );
        assert!(
            html.contains("srcset='https://cdn.example.com/a.png 1x, ../b.png 2x'"),
            "{html}"
        );
    }

    #[test]
    fn raw_html_srcset_left_alone_byte_for_byte() {
        for chunk in [
            "<img srcset=\"https://example.com/a.png 1x, https://example.com/b.png 2x\">",
            "<img srcset=\"//cdn.example.com/a.png 2x\">",
            "<img srcset=\"/root/a.png 1x,  /root/b.png 2x\">",
            "<img data-srcset=\"lazy.png 2x\">",
            "<img srcset=\"\">",
        ] {
            let html = render_with_depth(chunk, None);
            assert!(
                html.contains(chunk),
                "{chunk} must survive verbatim. Got: {html}"
            );
        }
    }

    #[test]
    fn raw_html_srcset_entities_round_trip() {
        let html = render_with_depth("<img srcset=\"a.png?x=1&amp;y=2 2x\">", None);
        assert!(
            html.contains(r#"srcset="../a.png?x=1&amp;y=2 2x""#),
            "{html}"
        );
    }

    /// Pass 1 injects `Event::Html` of its own (task checkbox and text spans,
    /// annotation chips, chat bubble wrappers, a bubble's `<hr />`) before
    /// pass 2 sees anything. None of it may carry a URL attribute the raw-HTML
    /// rewrite would touch.
    #[test]
    fn pass_one_injected_html_has_no_url_attributes() {
        let md = concat!(
            "- [ ] open task @due(2026-01-01) #tag !!\n",
            "- [x] done @done(2026-01-02 10:30)\n",
            "- [-] cancelled\n",
            "- [>] deferred\n\n",
            "```chat\n<\n[Alice|blue]\n{{Alice|hi there\n\n---\n\nmore|10:00}}\n>\n{{Bob|reply|10:01}}\n```\n",
        );
        let (events, _, _) = collect_events_and_headings(
            md,
            TaskMarkup::Render,
            &mut TextLines::recording(),
            &mut BlockLines::disabled(),
            crate::raw_html::RawHtmlPolicy::Passthrough,
        );
        let injected: Vec<&str> = events
            .iter()
            .filter_map(|e| match e {
                Event::Html(h) | Event::InlineHtml(h) => Some(h.as_ref()),
                _ => None,
            })
            .collect();
        assert!(
            injected.iter().any(|h| h.contains("mbr-chat")),
            "the fixture must inject chat wrappers: {injected:?}"
        );
        assert!(
            injected.iter().any(|h| h.contains("mbr-task")),
            "the fixture must inject task markup: {injected:?}"
        );
        for html in injected {
            assert!(
                !HTML_URL_ATTR.is_match(html),
                "pass-1 HTML would be rewritten by pass 2: {html}"
            );
        }
    }

    // ============ Section background URL tests (Reveal.js slides) ============

    /// Renders `content` as a non-index page with the given build-mode depth
    /// (`None` = server mode, root-relative URLs left alone).
    fn render_with_depth(content: &str, url_depth: Option<usize>) -> String {
        let root = Path::new("/nonexistent-mbr-test-root");
        let base = plain_options(root, url_depth.is_none());
        let opts = RenderOptions {
            link_transform_config: LinkTransformConfig {
                url_depth,
                ..base.link_transform_config.clone()
            },
            ..base
        };
        render_str(content, &root.join("deck.md"), opts)
            .unwrap()
            .html
    }

    /// The `src` an image with `path` gets on the same page.
    fn image_src(path: &str, url_depth: Option<usize>) -> String {
        let html = render_with_depth(&format!("![]({path})"), url_depth);
        let start = html.find("src=\"").expect("image src") + 5;
        let len = html[start..].find('"').expect("closing quote");
        html[start..start + len].to_string()
    }

    fn background_html(attr: &str, value: &str, url_depth: Option<usize>) -> String {
        render_with_depth(
            &format!("First\n\n--- {{{attr}=\"{value}\"}}\n\nSecond"),
            url_depth,
        )
    }

    #[test]
    fn section_background_image_is_rewritten_like_an_image_src() {
        for depth in [None, Some(0), Some(2)] {
            for path in [
                "images/x.png",
                "./images/x.png",
                "../shared/bg.jpg",
                "/images/x.png",
            ] {
                let expected = image_src(path, depth);
                let html = background_html("data-background-image", path, depth);
                assert!(
                    html.contains(&format!(r#"data-background-image="{expected}""#)),
                    "depth {depth:?}, {path} should become {expected}. Got: {html}"
                );
            }
        }
        // Spelled out once, so the comparison above cannot pass vacuously.
        assert!(
            background_html("data-background-image", "images/x.png", None)
                .contains(r#"data-background-image="../images/x.png""#)
        );
        assert!(
            background_html("data-background-image", "/images/x.png", Some(2))
                .contains(r#"data-background-image="../../images/x.png""#)
        );
    }

    #[test]
    fn section_background_on_a_nested_page() {
        // A page's own folder never enters the arithmetic: `notes/talks/deck.md`
        // is served at `/notes/talks/deck/`, one level below its folder, exactly
        // like a root-level page — what differs is the build-mode depth.
        let html = background_html("data-background-image", "img/bg.png", Some(3));
        assert!(
            html.contains(r#"data-background-image="../img/bg.png""#),
            "{html}"
        );
        let html = background_html("data-background-image", "/static/bg.png", Some(3));
        assert!(
            html.contains(r#"data-background-image="../../../static/bg.png""#),
            "{html}"
        );
    }

    /// The deck's default background from `slides.background_image`, as the
    /// render resolves it for a page with the given build-mode depth.
    fn deck_background(value: &str, url_depth: Option<usize>) -> Option<String> {
        let root = Path::new("/nonexistent-mbr-test-root");
        let base = plain_options(root, url_depth.is_none());
        let opts = RenderOptions {
            link_transform_config: LinkTransformConfig {
                url_depth,
                ..base.link_transform_config.clone()
            },
            ..base
        };
        let content =
            format!("---\ntype: slides\nslides:\n  background_image: \"{value}\"\n---\n\nA\n");
        render_str(&content, &root.join("deck.md"), opts)
            .unwrap()
            .slides
            .expect("a slides map")
            .settings
            .background_image
    }

    /// `slides.background_image` resolves against the note exactly like
    /// `![](…)` on the same page: server mode, a static build at any depth (a
    /// note three folders down), root-relative, and external URLs untouched.
    #[test]
    fn deck_background_frontmatter_is_rewritten_like_an_image_src() {
        for depth in [None, Some(0), Some(3)] {
            for path in [
                "images/x.png",
                "../shared/bg.jpg",
                "/images/x.png",
                "https://example.com/bg.png",
            ] {
                assert_eq!(
                    deck_background(path, depth),
                    Some(image_src(path, depth)),
                    "depth {depth:?}, {path}"
                );
            }
        }
        // Spelled out once, so the comparison above cannot pass vacuously.
        assert_eq!(
            deck_background("images/x.png", None).as_deref(),
            Some("../images/x.png")
        );
        assert_eq!(
            deck_background("/static/bg.png", Some(3)).as_deref(),
            Some("../../../static/bg.png")
        );
        assert_eq!(
            deck_background("https://example.com/bg.png", Some(3)).as_deref(),
            Some("https://example.com/bg.png")
        );
    }

    #[test]
    fn deck_settings_frontmatter_reports_bad_entries_and_keeps_good_ones() {
        let root = Path::new("/nonexistent-mbr-test-root");
        let result = render_str(
            "---\ntype: slides\nslides:\n  transition: spin\n  slide_number: c/t\n---\n\nA\n",
            &root.join("deck.md"),
            plain_options(root, true),
        )
        .unwrap();
        let slides = result.slides.expect("a slides map");
        assert_eq!(
            slides.settings.slide_number,
            Some(crate::slides::SlideNumber::CurrentOfTotal)
        );
        assert_eq!(slides.settings.transition, None);
        assert_eq!(slides.problems.len(), 1);
        assert_eq!(slides.problems[0].field, "slides.transition");
        // The page itself renders as always.
        assert!(result.html.contains("A"));
    }

    #[test]
    fn deck_settings_absent_without_a_slides_map() {
        let root = Path::new("/nonexistent-mbr-test-root");
        let result = render_str(
            "---\ntype: slides\n---\n\nA\n",
            &root.join("deck.md"),
            plain_options(root, true),
        )
        .unwrap();
        assert_eq!(result.slides, None);
    }

    #[test]
    fn section_background_index_page_gets_no_extra_parent() {
        let root = Path::new("/nonexistent-mbr-test-root");
        let base = plain_options(root, true);
        let opts = RenderOptions {
            link_transform_config: LinkTransformConfig {
                is_index_file: true,
                ..base.link_transform_config.clone()
            },
            ..base
        };
        let html = render_str(
            "A\n\n--- {data-background-image=\"images/x.png\"}\n\nB",
            &root.join("index.md"),
            opts,
        )
        .unwrap()
        .html;
        assert!(
            html.contains(r#"data-background-image="images/x.png""#),
            "{html}"
        );
    }

    #[test]
    fn section_background_external_urls_are_untouched() {
        for url in [
            "https://example.com/bg.png",
            "http://example.com/bg.png",
            "//cdn.example.com/bg.png",
            "data:image/png;base64,AAAA",
        ] {
            for attr in [
                "data-background-image",
                "data-background-video",
                "data-background-iframe",
                "data-background",
            ] {
                let html = background_html(attr, url, Some(2));
                assert!(
                    html.contains(&format!(r#"{attr}="{url}""#)),
                    "{attr}={url} should be unchanged. Got: {html}"
                );
            }
        }
    }

    #[test]
    fn section_background_shorthand_rewrites_paths_but_not_colours() {
        for colour in [
            "#336",
            "#ff0000",
            "red",
            "rgb(10, 20, 30)",
            "rgba(0,0,0,0.5)",
            "hsl(120, 50%, 50%)",
            "linear-gradient(to bottom, #283b95, #17b2c3)",
            "transparent",
        ] {
            let html = background_html("data-background", colour, None);
            assert!(
                html.contains(&format!(r#"data-background="{colour}""#)),
                "colour {colour} must not be rewritten. Got: {html}"
            );
        }
        for (path, expected) in [
            ("images/bg.png", "../images/bg.png"),
            ("bg.JPG", "../bg.JPG"),
            ("img/bg.svg?v=2", "../img/bg.svg?v=2"),
            ("img/bg.webp#frag", "../img/bg.webp#frag"),
        ] {
            let html = background_html("data-background", path, None);
            assert!(
                html.contains(&format!(r#"data-background="{expected}""#)),
                "{path} should become {expected}. Got: {html}"
            );
        }
    }

    #[test]
    fn section_background_video_list_is_rewritten_per_item() {
        let html = background_html(
            "data-background-video",
            "media/a.mp4, media/a.webm,https://x.example/a.ogv",
            None,
        );
        assert!(
            html.contains(
                r#"data-background-video="../media/a.mp4, ../media/a.webm,https://x.example/a.ogv""#
            ),
            "{html}"
        );
    }

    #[test]
    fn section_background_iframe_and_other_attrs() {
        let html = render_with_depth(
            "A\n\n--- {#s .c data-background-iframe=\"embeds/demo.html\" \
             data-transition=\"zoom\" data-background-size=\"cover\" \
             data-background-color=\"#336\"}\n\nB",
            None,
        );
        assert!(
            html.contains(r#"data-background-iframe="../embeds/demo.html""#),
            "{html}"
        );
        for untouched in [
            r#"id="s""#,
            r#"class="c""#,
            r#"data-transition="zoom""#,
            r#"data-background-size="cover""#,
            r##"data-background-color="#336""##,
        ] {
            assert!(html.contains(untouched), "{untouched} missing in {html}");
        }
    }

    #[test]
    fn reveal_background_url_detection_mirrors_reveal() {
        for url in [
            "http://x/y",
            "https://x/y",
            "file:///x",
            "//cdn/x",
            "a.png",
            "a.PNG",
            "a.jpeg?x",
            "a.gif#y",
            "a.bmp b",
        ] {
            assert!(is_reveal_background_url(url), "{url}");
        }
        for value in [
            "#336",
            "red",
            "rgb(0,0,0)",
            "linear-gradient(red, blue)",
            "a.pngx",
            "a.png-old",
            "",
        ] {
            assert!(!is_reveal_background_url(value), "{value}");
        }
    }

    // ==================== Incomplete-block marker tests ====================

    const DEFAULT_MARKERS: &[&str] = &["TK", "TODO", "FIXME", "XXX"];

    // What counts as a marker is tested against `MarkerRule` in `tasks.rs`; the
    // tests below cover only what this module adds — which blocks get wrapped,
    // which occurrences get wrapped, and which line each anchor claims.

    /// A highlight's opening tag up to but not including its optional anchor,
    /// so a structural assertion does not have to restate a line number.
    const INCOMPLETE_SPAN_PREFIX: &str = "<span class=\"mbr-incomplete\"";

    /// Number of highlights in `html`, anchored or not.
    fn incomplete_span_count(html: &str) -> usize {
        html.matches(INCOMPLETE_SPAN_PREFIX).count()
    }

    /// The lines claimed by every `#mbr-marker-N` anchor in `html`, in order.
    fn marker_anchor_lines(html: &str) -> Vec<u32> {
        const ATTR: &str = "id=\"mbr-marker-";
        html.match_indices(ATTR)
            .map(|(at, _)| {
                let rest = &html[at + ATTR.len()..];
                let end = rest.find('"').expect("unterminated attribute");
                rest[..end].parse().expect("numeric line")
            })
            .collect()
    }

    /// `html` with every marker anchor attribute deleted, so the surrounding
    /// markup can be asserted exactly. Anchors are checked separately with
    /// [`marker_anchor_lines`].
    fn without_marker_ids(html: &str) -> String {
        const ATTR: &str = " id=\"mbr-marker-";
        let mut out = String::with_capacity(html.len());
        let mut rest = html;
        while let Some(at) = rest.find(ATTR) {
            out.push_str(&rest[..at]);
            let tail = &rest[at + ATTR.len()..];
            let close = tail.find('"').expect("unterminated marker id");
            rest = &tail[close + 1..];
        }
        out.push_str(rest);
        out
    }

    #[tokio::test]
    async fn test_incomplete_paragraph() {
        let html = render_markdown_marked("TK rewrite this paragraph.", DEFAULT_MARKERS).await;
        assert!(
            without_marker_ids(&html).contains(r#"<p><span class="mbr-incomplete">"#),
            "Paragraph should have span as first child. Got: {html}"
        );
        assert!(html.contains("TK rewrite"), "TK text preserved: {html}");
        assert_eq!(marker_anchor_lines(&html), vec![1], "{html}");
    }

    #[tokio::test]
    async fn test_incomplete_heading() {
        let html = render_markdown_marked("## TODO finish this", DEFAULT_MARKERS).await;
        assert!(
            html.contains(INCOMPLETE_SPAN_PREFIX),
            "Span should be present in heading. Got: {html}"
        );
        // Span must be inside the <h2>, not wrapping it.
        assert!(html.contains("<h2"), "h2 element present: {html}");
        let h2_start = html.find("<h2").unwrap();
        let span_start = html.find(INCOMPLETE_SPAN_PREFIX).unwrap();
        assert!(span_start > h2_start, "span should be inside h2: {html}");
        assert_eq!(marker_anchor_lines(&html), vec![1], "{html}");
    }

    #[tokio::test]
    async fn test_incomplete_tight_list_item() {
        let html = render_markdown_marked("- TK item one\n- normal item", DEFAULT_MARKERS).await;
        assert!(
            without_marker_ids(&html).contains(r#"<li><span class="mbr-incomplete">"#),
            "Span should follow <li> for tight list: {html}"
        );
        // Only the TK item is wrapped.
        assert_eq!(
            incomplete_span_count(&html),
            1,
            "Only one span expected: {html}"
        );
        assert_eq!(marker_anchor_lines(&html), vec![1], "{html}");
    }

    #[tokio::test]
    async fn test_incomplete_loose_list_item() {
        // Blank line between items forces loose list — items wrap their content
        // in <p>. The inner <p> is the innermost block, so the span goes there.
        let md = "- TK draft this\n\n- finished item\n";
        let html = render_markdown_marked(md, DEFAULT_MARKERS).await;
        let bare = without_marker_ids(&html);
        assert!(
            bare.contains(r#"<p><span class="mbr-incomplete">"#),
            "Span should wrap inner <p> in loose list: {html}"
        );
        // The <li> itself should not have the span as a direct child.
        assert!(
            !bare.contains(r#"<li><span class="mbr-incomplete">"#),
            "Loose-list <li> should not have direct span child: {html}"
        );
        assert_eq!(marker_anchor_lines(&html), vec![1], "{html}");
    }

    #[tokio::test]
    async fn test_incomplete_table_cell() {
        let md = "| H |\n|---|\n| TK cell |\n";
        let html = render_markdown_marked(md, DEFAULT_MARKERS).await;
        assert!(
            without_marker_ids(&html).contains(r#"<td><span class="mbr-incomplete">"#),
            "Span should follow <td> for incomplete cell: {html}"
        );
        assert_eq!(marker_anchor_lines(&html), vec![3], "{html}");
    }

    #[tokio::test]
    async fn test_remark_hint_tip() {
        let html = render_markdown("!> tip").await;
        assert!(
            html.contains(r#"<blockquote class="markdown-alert-tip">"#),
            "Expected tip alert blockquote: {html}"
        );
        assert!(
            html.contains("<p>tip</p>"),
            "Marker should be stripped: {html}"
        );
        assert!(!html.contains("!&gt;"), "Escaped marker leaked: {html}");
        assert!(!html.contains("!>"), "Raw marker leaked: {html}");
    }

    #[tokio::test]
    async fn test_remark_hint_warning() {
        let html = render_markdown("?> warn").await;
        assert!(
            html.contains(r#"<blockquote class="markdown-alert-warning">"#),
            "Expected warning alert blockquote: {html}"
        );
        assert!(
            html.contains("<p>warn</p>"),
            "Marker should be stripped: {html}"
        );
    }

    #[tokio::test]
    async fn test_remark_hint_caution() {
        let html = render_markdown("x> caution").await;
        assert!(
            html.contains(r#"<blockquote class="markdown-alert-caution">"#),
            "Expected caution alert blockquote: {html}"
        );
        assert!(
            html.contains("<p>caution</p>"),
            "Marker should be stripped: {html}"
        );
    }

    #[tokio::test]
    async fn test_remark_hint_multiline() {
        // A soft-wrapped paragraph: marker stripped from the first line, the rest
        // of the paragraph stays inside the same alert.
        let html = render_markdown("!> line one\nline two").await;
        assert!(
            html.contains(r#"<blockquote class="markdown-alert-tip">"#),
            "Expected tip alert blockquote: {html}"
        );
        assert!(html.contains("line one"), "First line retained: {html}");
        assert!(html.contains("line two"), "Second line retained: {html}");
        assert!(!html.contains("!&gt;"), "Escaped marker leaked: {html}");
        assert!(!html.contains("!>"), "Raw marker leaked: {html}");
    }

    #[tokio::test]
    async fn test_remark_hint_requires_trailing_space() {
        // No space after the marker -> not a hint.
        let html = render_markdown("!>no-space").await;
        assert!(
            !html.contains("markdown-alert"),
            "Should not be converted without trailing space: {html}"
        );
    }

    #[tokio::test]
    async fn test_remark_hint_only_at_paragraph_start() {
        // Mid-paragraph occurrence is not a hint.
        let html = render_markdown("text !> more").await;
        assert!(
            !html.contains("markdown-alert"),
            "Mid-paragraph marker should not be converted: {html}"
        );
    }

    #[tokio::test]
    async fn test_remark_hint_ignored_in_code_block() {
        // A fenced code block containing a hint-like line must render verbatim.
        let html = render_markdown("```\n!> foo\n```").await;
        assert!(
            !html.contains("markdown-alert"),
            "Code block content should not be converted: {html}"
        );
        assert!(
            html.contains("!&gt; foo") || html.contains("!> foo"),
            "Code content should render verbatim: {html}"
        );
    }

    #[tokio::test]
    async fn test_native_github_alert_still_works() {
        // Regression: native pulldown-cmark GitHub alerts continue to render.
        let html = render_markdown("> [!TIP]\n> hello").await;
        assert!(
            html.contains(r#"<blockquote class="markdown-alert-tip">"#),
            "Native GitHub alert should still render: {html}"
        );
        assert!(html.contains("hello"), "Alert content retained: {html}");
    }

    #[tokio::test]
    async fn test_incomplete_blockquote_paragraph() {
        // Blockquote itself is not eligible; its inner Paragraph is.
        let html = render_markdown_marked("> TK quote me", DEFAULT_MARKERS).await;
        assert!(
            without_marker_ids(&html).contains(r#"<p><span class="mbr-incomplete">"#),
            "Inner <p> should carry the span, not <blockquote>: {html}"
        );
        assert!(
            !html.contains(r#"<blockquote><span"#),
            "Blockquote should not be span-wrapped: {html}"
        );
    }

    #[tokio::test]
    async fn test_incomplete_with_strong_emphasis() {
        // Span goes immediately after <p>, so it wraps the <strong>.
        let html = render_markdown_marked("**TK** finish later", DEFAULT_MARKERS).await;
        assert!(
            without_marker_ids(&html)
                .contains(r#"<p><span class="mbr-incomplete"><strong>TK</strong>"#),
            "Span should wrap <strong>TK</strong>: {html}"
        );
        assert_eq!(marker_anchor_lines(&html), vec![1], "{html}");
    }

    /// The block-initial wrap already covers the marker that opened it, so the
    /// per-occurrence pass must skip that occurrence. Without the skip range
    /// `**TK** and later TK` would emit a third span nested inside the first.
    #[tokio::test]
    async fn block_initial_marker_inside_strong_is_not_wrapped_twice() {
        let html = render_markdown_marked("**TK** and later TK", DEFAULT_MARKERS).await;
        assert_eq!(
            incomplete_span_count(&html),
            2,
            "block wrap plus one inline wrap, not three: {html}"
        );
        assert!(
            without_marker_ids(&html)
                .contains(r#"<p><span class="mbr-incomplete"><strong>TK</strong>"#),
            "the block wrap must still start at <strong>: {html}"
        );
    }

    #[tokio::test]
    async fn test_incomplete_with_link() {
        // A link starting the paragraph: span should wrap the <a>.
        let html =
            render_markdown_marked("[TK](https://example.com) check this", DEFAULT_MARKERS).await;
        assert!(
            without_marker_ids(&html).contains(r#"<p><span class="mbr-incomplete"><a "#),
            "Span should wrap the link: {html}"
        );
    }

    #[tokio::test]
    async fn test_incomplete_negative_tomato() {
        // Word starting with "T" but not a marker.
        let html = render_markdown_marked("Tomato is red.", DEFAULT_MARKERS).await;
        assert!(
            !html.contains("mbr-incomplete"),
            "'Tomato' should not match: {html}"
        );
    }

    #[tokio::test]
    async fn test_incomplete_negative_lowercase() {
        let html = render_markdown_marked("Tk lowercase ignored.", DEFAULT_MARKERS).await;
        assert!(
            !html.contains("mbr-incomplete"),
            "Mixed case 'Tk' should not match: {html}"
        );
        let html2 = render_markdown_marked("todo lowercase.", DEFAULT_MARKERS).await;
        assert!(
            !html2.contains("mbr-incomplete"),
            "lowercase 'todo' should not match: {html2}"
        );
    }

    #[tokio::test]
    async fn test_incomplete_negative_word_boundary() {
        // TKTK and TODOs must not match (no word boundary at marker end).
        let html = render_markdown_marked("TKTK shouldn't match.", DEFAULT_MARKERS).await;
        assert!(
            !html.contains("mbr-incomplete"),
            "TKTK should not match: {html}"
        );
        let html2 = render_markdown_marked("TODOs are plural.", DEFAULT_MARKERS).await;
        assert!(
            !html2.contains("mbr-incomplete"),
            "'TODOs' should not match: {html2}"
        );
    }

    /// Inverted deliberately: a marker anywhere in a line is now highlighted.
    /// Only the marker *word* is wrapped, though — the block-wide wash stays
    /// reserved for a block that opens with one.
    #[tokio::test]
    async fn incomplete_mid_paragraph_highlights_the_marker_word() {
        let html =
            render_markdown_marked("This paragraph mentions TK in the middle.", DEFAULT_MARKERS)
                .await;
        assert!(
            without_marker_ids(&html).contains(
                r#"This paragraph mentions <span class="mbr-incomplete">TK</span> in the middle."#
            ),
            "only the marker word should be wrapped: {html}"
        );
        assert!(
            !without_marker_ids(&html).contains(r#"<p><span class="mbr-incomplete">"#),
            "the block itself must not be wrapped: {html}"
        );
        assert_eq!(marker_anchor_lines(&html), vec![1], "{html}");
    }

    #[tokio::test]
    async fn test_incomplete_negative_code_block() {
        // Code blocks never push a frame, so the TK inside is ignored.
        let md = "```\nTK code lines\n```\n";
        let html = render_markdown_marked(md, DEFAULT_MARKERS).await;
        assert!(
            !html.contains("mbr-incomplete"),
            "TK in code block should not match: {html}"
        );
    }

    /// A code block *inside a list item* keeps the `Item` frame open with no
    /// text seen yet, so before the `code_depth` guard the block-initial test
    /// ran on the code's own text and wrapped the whole `<li>`. Both spellings
    /// of "code inside a list item" are covered: the fence and the five-space
    /// indent that CommonMark also reads as code.
    #[tokio::test]
    async fn marker_in_a_code_block_inside_a_list_item_is_not_highlighted() {
        let fenced = "- ```\n  TK not a task\n  ```\n";
        let html = render_markdown_marked(fenced, DEFAULT_MARKERS).await;
        assert!(
            !html.contains("mbr-incomplete"),
            "fenced code in a list item must not be highlighted: {html}"
        );

        let indented = "-     TK not a task\n";
        let html = render_markdown_marked(indented, DEFAULT_MARKERS).await;
        assert!(
            !html.contains("mbr-incomplete"),
            "indented code in a list item must not be highlighted: {html}"
        );
    }

    /// A math fence is still a code block in the event stream, so the
    /// incomplete-marker pass leaves its TeX alone and the review table gives
    /// its `<div>` the line the `<pre>` would have had — top level and inside
    /// a list item, where pass 3 shifts the table.
    #[test]
    fn math_fence_is_code_to_markers_and_keeps_its_review_line() {
        let root = Path::new("/nonexistent-mbr-test-root");
        let markers: Vec<String> = DEFAULT_MARKERS.iter().map(|m| m.to_string()).collect();
        let md =
            "TODO intro\n\n```latex\nTODO x\n\n- y\n```\n\n- item\n  ```asciimath\n  TK z\n  ```\n";
        let html = render_str(
            md,
            &root.join("note.md"),
            RenderOptions {
                review: ReviewLines::Emit,
                mark_incomplete: true,
                incomplete_markers: &markers,
                ..plain_options(root, true)
            },
        )
        .unwrap()
        .html;
        assert!(
            html.contains(
                "<div class=\"math math-display\" data-mbr-line=\"3\">TODO x\n\n- y\n</div>"
            ),
            "{html}"
        );
        assert!(
            html.contains(
                "<div class=\"math math-display math-asciimath\" data-mbr-line=\"10\">TK z\n</div>"
            ),
            "{html}"
        );
        // The prose marker is highlighted; neither fence's is.
        assert_eq!(html.matches("mbr-incomplete").count(), 1, "{html}");
    }

    fn render_plain(source: &str) -> String {
        let root = Path::new("/nonexistent-mbr-test-root");
        render_str(source, &root.join("note.md"), plain_options(root, true))
            .unwrap()
            .html
    }

    #[test]
    fn grid_template_lays_sections_out_in_area_order() {
        let html = render_plain(
            "---\ngrid-template: '\"head head\" \"left right\" / 1fr 2fr'\ngrid-gap: 1rem\n---\n\
             # Title\n\n---\n\nLeft\n\n---\n\nRight\n\n---\n\nExtra\n",
        );
        assert!(
            html.starts_with(
                "<div class=\"mbr-grid-container\"><div class=\"mbr-grid\" style=\"--mbr-grid-template: &quot;head head&quot; &quot;left right&quot; / 1fr 2fr; --mbr-grid-gap: 1rem\">\n\
                 <section style=\"--mbr-grid-area: head\">\n"
            ),
            "{html}"
        );
        assert!(
            html.contains("<section style=\"--mbr-grid-area: left\">\n<p>Left</p>"),
            "{html}"
        );
        assert!(
            html.contains("<section style=\"--mbr-grid-area: right\">\n<p>Right</p>"),
            "{html}"
        );
        // Out of names: placed automatically.
        assert!(html.contains("<section>\n<p>Extra</p>"), "{html}");
        assert!(html.ends_with("</section>\n</div></div>\n"), "{html}");
    }

    #[test]
    fn an_area_attribute_overrides_the_order_and_is_not_emitted() {
        let html = render_plain(
            "---\ngrid-template: '\"a b\" \"c c\"'\n---\nFirst\n\n--- {area=c .wide}\n\nSecond\n\n---\n\nThird\n",
        );
        assert!(
            html.contains("<section style=\"--mbr-grid-area: a\">\n<p>First</p>"),
            "{html}"
        );
        assert!(
            html.contains("<section class=\"wide\" style=\"--mbr-grid-area: c\">\n<p>Second</p>"),
            "{html}"
        );
        assert!(
            html.contains("<section style=\"--mbr-grid-area: b\">\n<p>Third</p>"),
            "{html}"
        );
        assert!(!html.contains("area=\""), "{html}");
    }

    #[test]
    fn an_author_style_keeps_its_declarations_beside_the_area() {
        let html = render_plain(
            "---\ngrid-template: '\"a\" \"b\"'\n---\nOne\n\n--- {style=\"color: red;\"}\n\nTwo\n",
        );
        assert!(
            html.contains("<section style=\"color: red; --mbr-grid-area: b\">"),
            "{html}"
        );
    }

    #[test]
    fn a_refused_grid_template_renders_as_without_one() {
        let plain = render_plain("# T\n\n--- {area=a}\n\nB\n");
        for template in [
            "'\"a\"; color: red'",
            "url(x)",
            "'\"a\" } body {'",
            "[1, 2]",
        ] {
            let html = render_plain(&format!(
                "---\ngrid-template: {template}\n---\n# T\n\n--- {{area=a}}\n\nB\n"
            ));
            assert!(!html.contains("mbr-grid"), "{template}: {html}");
            assert_eq!(html, plain, "{template}");
        }
        // Without a grid an `area=` attribute is an ordinary attribute, as before.
        assert!(plain.contains("<section area=\"a\">"), "{plain}");
    }

    #[test]
    fn a_narrow_template_adds_its_property_and_class() {
        let (html, logs) = crate::test_support::capture_tracing(|| {
            render_plain(
                "---\ngrid-template: '\"a b\" / 1fr 1fr'\ngrid-template-narrow: '\"a\" \"b\"'\n\
                 grid-gap: 1rem\n---\nOne\n\n---\n\nTwo\n",
            )
        });
        assert!(
            html.starts_with(
                "<div class=\"mbr-grid-container\"><div class=\"mbr-grid mbr-grid-has-narrow\" \
                 style=\"--mbr-grid-template: &quot;a b&quot; / 1fr 1fr; \
                 --mbr-grid-template-narrow: &quot;a&quot; &quot;b&quot;; --mbr-grid-gap: 1rem\">\n\
                 <section style=\"--mbr-grid-area: a\">\n"
            ),
            "{html}"
        );
        // Sections still take the wide template's areas.
        assert!(
            html.contains("<section style=\"--mbr-grid-area: b\">\n<p>Two</p>"),
            "{html}"
        );
        assert!(!logs.contains("WARN"), "{logs}");
    }

    #[test]
    fn without_a_narrow_template_the_grid_has_no_narrow_class() {
        let html = render_plain("---\ngrid-template: '\"a b\"'\n---\nOne\n\n---\n\nTwo\n");
        assert!(!html.contains("mbr-grid-has-narrow"), "{html}");
        assert!(!html.contains("--mbr-grid-template-narrow"), "{html}");
    }

    #[test]
    fn a_narrow_template_without_a_wide_one_is_ignored() {
        let plain = render_plain("One\n\n---\n\nTwo\n");
        let html =
            render_plain("---\ngrid-template-narrow: '\"a\" \"b\"'\n---\nOne\n\n---\n\nTwo\n");
        assert_eq!(html, plain);
    }

    #[test]
    fn a_refused_narrow_template_keeps_the_wide_grid() {
        let (html, logs) = crate::test_support::capture_tracing(|| {
            render_plain(
                "---\ngrid-template: '\"a b\"'\ngrid-template-narrow: '\"a\"; color: red'\n---\n\
                 One\n\n---\n\nTwo\n",
            )
        });
        assert!(
            html.starts_with(
                "<div class=\"mbr-grid-container\"><div class=\"mbr-grid\" \
                 style=\"--mbr-grid-template: &quot;a b&quot;\">"
            ),
            "{html}"
        );
        assert!(!html.contains("color: red"), "{html}");
        assert!(
            logs.contains("WARN")
                && logs.contains("note.md: narrow grid layout ignored: `grid-template-narrow` may not contain `;`"),
            "{logs}"
        );
    }

    #[test]
    fn a_narrow_template_with_other_areas_is_kept_with_a_warning() {
        let (html, logs) = crate::test_support::capture_tracing(|| {
            render_plain(
                "---\ngrid-template: '\"a b\" \"c c\"'\ngrid-template-narrow: '\"a\" \"b\"'\n---\n\
                 One\n\n---\n\nTwo\n\n---\n\nThree\n",
            )
        });
        assert!(html.contains("mbr-grid mbr-grid-has-narrow"), "{html}");
        assert!(
            logs.contains("WARN")
                && logs.contains(
                    "note.md: `grid-template-narrow` does not have the same areas as \
                     `grid-template`; missing: c"
                ),
            "{logs}"
        );
    }

    #[test]
    fn a_bad_area_name_is_dropped_and_the_section_placed_in_order() {
        let html =
            render_plain("---\ngrid-template: '\"a b\"'\n---\nOne\n\n--- {area=\"x;y\"}\n\nTwo\n");
        assert!(
            html.contains("<section style=\"--mbr-grid-area: b\">\n<p>Two</p>"),
            "{html}"
        );
        assert!(!html.contains("x;y"), "{html}");
    }

    /// Renders with the default collapsed regions (and no other rules).
    fn render_regions(source: &str, policy: crate::raw_html::RawHtmlPolicy) -> String {
        let root = Path::new("/nonexistent-mbr-test-root");
        render_str(
            source,
            &root.join("note.md"),
            RenderOptions {
                raw_html: policy,
                fences: crate::fences::FenceRules::NONE
                    .with_regions(&crate::fences::default_collapsed_regions()),
                ..plain_options(root, true)
            },
        )
        .unwrap()
        .html
    }

    /// The same source rendered with no region rules: what it rendered as
    /// before collapsed regions existed.
    fn render_without_regions(source: &str, policy: crate::raw_html::RawHtmlPolicy) -> String {
        let root = Path::new("/nonexistent-mbr-test-root");
        render_str(
            source,
            &root.join("note.md"),
            RenderOptions {
                raw_html: policy,
                ..plain_options(root, true)
            },
        )
        .unwrap()
        .html
    }

    const DATA_REGION: &str = "Spending by month.\n\n<!-- ledgeline-report:data -->\n| Month | Total |\n|---|---|\n| Jan | 10 |\n<!-- /ledgeline-report:data -->\n\n![chart](chart.svg)\n";

    #[test]
    fn a_data_region_on_a_report_note_is_collapsed() {
        use crate::raw_html::RawHtmlPolicy::*;
        for policy in [Passthrough, Sanitize, Escape] {
            let html = render_regions(&format!("---\ntype: report\n---\n{DATA_REGION}"), policy);
            let open = html
                .find("<details class=\"mbr-region-collapsed\"><summary>Show data</summary>\n")
                .unwrap_or_else(|| panic!("{policy:?}: {html}"));
            let close = html.find("</details>").expect("closed");
            let table = html.find("<table>").expect("the table");
            assert!(open < table && table < close, "{policy:?}: {html}");
            // The chart after it stays visible, and so does the prose before.
            assert!(html[close..].contains("<img"), "{policy:?}: {html}");
            assert!(html[..open].contains("Spending by month."));
            assert!(
                !html.contains("ledgeline-report:data"),
                "{policy:?}: {html}"
            );
        }
    }

    #[test]
    fn data_regions_render_as_before_where_they_do_not_apply() {
        use crate::raw_html::RawHtmlPolicy::*;
        let cases = [
            // Another note type, and no type at all.
            format!("---\ntype: note\n---\n{DATA_REGION}"),
            DATA_REGION.to_string(),
            // No end marker.
            "---\ntype: report\n---\n<!-- ledgeline-report:data -->\n| a |\n|---|\n| 1 |\n".to_string(),
            // A stray end marker.
            "---\ntype: report\n---\n| a |\n|---|\n| 1 |\n<!-- /ledgeline-report:data -->\n".to_string(),
            // Nested regions of the same kind: nothing collapses.
            "---\ntype: report\n---\n<!-- ledgeline-report:data -->\n\nA\n\n<!-- ledgeline-report:data -->\n\nB\n\n<!-- /ledgeline-report:data -->\n\nC\n\n<!-- /ledgeline-report:data -->\n".to_string(),
            // Across a section break.
            "---\ntype: report\n---\n<!-- ledgeline-report:data -->\n\nA\n\n---\n\nB\n\n<!-- /ledgeline-report:data -->\n".to_string(),
            // Markers at different levels (one inside a list).
            "---\ntype: report\n---\n- <!-- ledgeline-report:data -->\n\n  x\n\n<!-- /ledgeline-report:data -->\n".to_string(),
            // A table with no markers.
            "---\ntype: report\n---\n| a |\n|---|\n| 1 |\n".to_string(),
        ];
        for source in &cases {
            for policy in [Passthrough, Sanitize, Escape] {
                let html = render_regions(source, policy);
                assert!(
                    !html.contains("mbr-region-collapsed"),
                    "{policy:?} {source:?}: {html}"
                );
                assert_eq!(
                    html,
                    render_without_regions(source, policy),
                    "{policy:?} {source:?}"
                );
            }
        }
    }

    #[test]
    fn a_stray_marker_under_sanitize_or_escape_is_nothing_as_before() {
        use crate::raw_html::RawHtmlPolicy::*;
        // Before regions, these policies dropped a comment-only block whole.
        for policy in [Sanitize, Escape] {
            let with = render_regions("A\n\n<!-- /ledgeline-report:data -->\n\nB\n", policy);
            let without = render_regions("A\n\nB\n", policy);
            assert_eq!(with, without, "{policy:?}");
        }
        // Passthrough keeps the comment, as it always did.
        let kept = render_regions("A\n\n<!-- ledgeline-report:data -->\n\nB\n", Passthrough);
        assert!(kept.contains("<!-- ledgeline-report:data -->"), "{kept}");
    }

    #[test]
    fn two_regions_and_a_custom_summary() {
        let root = Path::new("/nonexistent-mbr-test-root");
        let regions = [crate::fences::CollapsedRegion {
            start: "raw".into(),
            end: "/raw".into(),
            summary: Some("Raw <numbers>".into()),
            note_types: vec![],
        }];
        let html = render_str(
            "<!-- raw -->\n\nOne\n\n<!-- /raw -->\n\nMiddle\n\n<!-- raw -->\n\nTwo\n\n<!-- /raw -->\n",
            &root.join("note.md"),
            RenderOptions {
                fences: crate::fences::FenceRules::NONE.with_regions(&regions),
                ..plain_options(root, true)
            },
        )
        .unwrap()
        .html;
        assert_eq!(
            html.matches(
                "<details class=\"mbr-region-collapsed\"><summary>Raw &lt;numbers&gt;</summary>"
            )
            .count(),
            2,
            "{html}"
        );
        let middle = html.find("Middle").unwrap();
        assert!(
            html[..middle].ends_with("</details>\n<p>") || html[..middle].contains("</details>")
        );
        assert!(!html[middle..html.find("Two").unwrap()].contains("</details>"));
    }

    #[test]
    fn collapsed_fences_follow_the_frontmatter_type() {
        let root = Path::new("/nonexistent-mbr-test-root");
        let fences =
            crate::fences::FenceRules::new(&[], &crate::fences::default_collapsed_fences());
        let render = |source: &str| {
            render_str(
                source,
                &root.join("note.md"),
                RenderOptions {
                    fences: fences.clone(),
                    ..plain_options(root, true)
                },
            )
            .unwrap()
            .html
        };
        let fence = "```ledgeline-report\nbalance\n```\n";
        for front in ["---\ntype: report\n---\n", "---\ntype: \" Report \"\n---\n"] {
            let html = render(&format!("{front}{fence}"));
            assert!(
                html.contains("<details class=\"mbr-fence-collapsed\">"),
                "{front}: {html}"
            );
        }
        for front in [
            "",
            "---\ntype: note\n---\n",
            "---\ntype: [report]\n---\n",
            "---\ntitle: x\n---\n",
        ] {
            let html = render(&format!("{front}{fence}"));
            assert!(!html.contains("<details"), "{front}: {html}");
        }
    }

    #[test]
    fn math_fences_off_render_code_blocks() {
        let root = Path::new("/nonexistent-mbr-test-root");
        let html = render_str(
            "```math\nx^2\n```\n",
            &root.join("note.md"),
            RenderOptions {
                math_fences: false,
                data_fences: true,
                raw_html: crate::raw_html::RawHtmlPolicy::Passthrough,
                ..plain_options(root, false)
            },
        )
        .unwrap()
        .html;
        assert!(
            html.contains("<pre><code class=\"language-math\">x^2\n</code></pre>"),
            "{html}"
        );
    }

    /// Through the whole pipeline: a data fence is a table carrying its
    /// source line, incomplete-marker highlighting leaves its cells alone (pass
    /// 3 skips code blocks, and the event stream still holds one), and with
    /// `data_fences` off it is the code block it always was.
    #[test]
    fn data_fences_through_the_pipeline() {
        let root = Path::new("/nonexistent-mbr-test-root");
        let source = "Intro.\n\n```csv\nitem,TODO\npen,3\n```\n\nAfter.\n";
        let markers = ["TODO".to_string()];
        let render = |data_fences: bool| {
            render_str(
                source,
                &root.join("note.md"),
                RenderOptions {
                    data_fences,
                    review: ReviewLines::Emit,
                    mark_incomplete: true,
                    incomplete_markers: &markers,
                    ..plain_options(root, true)
                },
            )
            .unwrap()
            .html
        };
        let html = render(true);
        assert!(
            html.contains(r#"<table class="mbr-data-table" data-mbr-line="3">"#),
            "{html}"
        );
        assert!(html.contains(r#"<th class="mbr-num">TODO</th>"#), "{html}");
        assert!(!html.contains("mbr-incomplete"), "{html}");
        assert!(
            html.contains(r#"<p data-mbr-line="8">After.</p>"#),
            "{html}"
        );
        let html = render(false);
        assert!(
            html.contains(r#"<pre data-mbr-line="3"><code class="language-csv">item,TODO"#),
            "{html}"
        );
    }

    #[tokio::test]
    async fn test_incomplete_negative_frontmatter() {
        let md = "---\ntitle: TK rename later\n---\n\nNormal paragraph.";
        let html = render_markdown_marked(md, DEFAULT_MARKERS).await;
        assert!(
            !html.contains("mbr-incomplete"),
            "TK in frontmatter should not match: {html}"
        );
    }

    #[tokio::test]
    async fn test_incomplete_disabled_no_span() {
        // mark_incomplete=false → never injects spans, even with markers present.
        let html = render_markdown("TK should not be highlighted.").await;
        assert!(
            !html.contains("mbr-incomplete"),
            "Disabled flag suppresses span: {html}"
        );
    }

    #[tokio::test]
    async fn test_incomplete_custom_markers() {
        let html = render_markdown_marked("NOTE this draft.", &["NOTE"]).await;
        assert!(
            without_marker_ids(&html).contains(r#"<p><span class="mbr-incomplete">"#),
            "Custom marker NOTE should match: {html}"
        );
        // TK is not in the custom marker list now.
        let html2 = render_markdown_marked("TK ignored under custom list.", &["NOTE"]).await;
        assert!(
            !html2.contains("mbr-incomplete"),
            "TK should not match when only NOTE configured: {html2}"
        );
    }

    #[tokio::test]
    async fn test_incomplete_empty_markers_no_op() {
        // Empty marker list short-circuits the pass: no spans injected.
        let html = render_markdown_marked("TK still here.", &[]).await;
        assert!(
            !html.contains("mbr-incomplete"),
            "Empty marker list should not inject spans: {html}"
        );
    }

    // ---- markers anywhere in a line -----------------------------------------

    /// The case the whole feature exists for: a marker buried in prose used to
    /// be invisible both on the page and to the task browser.
    #[tokio::test]
    async fn marker_embedded_in_prose_is_highlighted() {
        let html =
            render_markdown_marked("The market fell 10% (source: TK).", DEFAULT_MARKERS).await;
        assert_eq!(incomplete_span_count(&html), 1, "{html}");
        assert_eq!(marker_anchor_lines(&html), vec![1], "{html}");
    }

    #[tokio::test]
    async fn several_markers_in_one_run_each_get_a_span() {
        let html =
            render_markdown_marked("Fix TODO then FIXME then XXX later.", DEFAULT_MARKERS).await;
        assert_eq!(
            incomplete_span_count(&html),
            3,
            "one span per occurrence: {html}"
        );
    }

    /// The split must not drop, duplicate or re-escape the text around a marker.
    #[tokio::test]
    async fn text_before_and_after_a_marker_survives_intact() {
        let html =
            render_markdown_marked("The market fell 10% (source: TK).", DEFAULT_MARKERS).await;
        assert!(
            html.contains(concat!(
                r#"<p>The market fell 10% (source: "#,
                r#"<span class="mbr-incomplete" id="mbr-marker-1">TK</span>).</p>"#
            )),
            "{html}"
        );
    }

    /// Smart punctuation (`Options::all()`) rewrites `--` and `"` before pass 3
    /// sees the text, so text byte offsets no longer match source byte offsets.
    /// Anchors survive because they come from the run's *range*, never from an
    /// offset into the run.
    #[tokio::test]
    async fn smart_punctuation_does_not_shift_the_anchor_line() {
        let md = concat!(
            "An em -- dash and \"quotes\" on line one.\n",
            "\n",
            "More -- dashes and \"quotes\" here.\n",
            "\n",
            "Now a TK appears -- after more punctuation.\n",
        );
        let html = render_markdown_marked(md, DEFAULT_MARKERS).await;
        assert!(
            html.contains('\u{2013}'),
            "smart punctuation must actually have run: {html}"
        );
        assert_eq!(marker_anchor_lines(&html), vec![5], "{html}");
    }

    /// A `SoftBreak` terminates a text merge, so the second line is its own run
    /// and reports its own line.
    #[tokio::test]
    async fn marker_in_a_soft_wrapped_paragraph_gets_its_own_line() {
        let html = render_markdown_marked(
            "First line of prose.\nSecond line has TK here.",
            DEFAULT_MARKERS,
        )
        .await;
        assert_eq!(marker_anchor_lines(&html), vec![2], "{html}");
        assert!(
            !without_marker_ids(&html).contains(r#"<p><span class="mbr-incomplete">"#),
            "a mid-paragraph marker must not wash the block: {html}"
        );
    }

    #[tokio::test]
    async fn marker_after_a_hard_break_gets_its_own_line() {
        let html = render_markdown_marked("First line.\\\nTK second.", DEFAULT_MARKERS).await;
        assert_eq!(marker_anchor_lines(&html), vec![2], "{html}");
        assert!(html.contains("<br />"), "hard break expected: {html}");
    }

    /// Duplicate ids are invalid HTML and leave `getElementById` free to pick
    /// either one, so only the first highlight on a line is anchored.
    #[tokio::test]
    async fn two_markers_on_one_line_share_no_id() {
        let html = render_markdown_marked("See TK here and TK there.", DEFAULT_MARKERS).await;
        assert_eq!(incomplete_span_count(&html), 2, "{html}");
        assert_eq!(marker_anchor_lines(&html), vec![1], "{html}");
    }

    /// Table cells share a source line by construction, which is what made a
    /// per-line anchor budget necessary in the first place.
    #[tokio::test]
    async fn two_table_cells_on_one_line_share_no_id() {
        let md = "| A | B |\n|---|---|\n| TK a | TK b |\n";
        let html = render_markdown_marked(md, DEFAULT_MARKERS).await;
        assert_eq!(incomplete_span_count(&html), 2, "{html}");
        assert_eq!(marker_anchor_lines(&html), vec![3], "{html}");
    }

    // ---- what stays unhighlighted -------------------------------------------

    /// An inline code span is `Event::Code`, never `Event::Text`, so it never
    /// reaches the wrap.
    #[tokio::test]
    async fn marker_in_inline_code_is_not_highlighted() {
        let html = render_markdown_marked("Some `TODO` here.", DEFAULT_MARKERS).await;
        assert!(!html.contains("mbr-incomplete"), "{html}");
        assert!(html.contains("<code>TODO</code>"), "{html}");
    }

    /// Destinations and titles are attributes on the `Start` tag, not text.
    #[tokio::test]
    async fn marker_in_a_link_destination_is_not_highlighted() {
        let html = render_markdown_marked(
            r#"See [the notes](https://example.com/TODO-list "TODO later") for context."#,
            DEFAULT_MARKERS,
        )
        .await;
        assert!(!html.contains("mbr-incomplete"), "{html}");
        assert!(html.contains("TODO-list"), "destination preserved: {html}");
    }

    /// `html::raw_text` drops injected `Event::Html`, so a span inside alt text
    /// would vanish *and* consume the line's one anchor. The marker after the
    /// image must therefore still be the one that gets it.
    #[tokio::test]
    async fn marker_in_image_alt_text_is_not_highlighted() {
        let html = render_markdown_marked("![TK](x.png) and TK", DEFAULT_MARKERS).await;
        assert!(html.contains(r#"alt="TK""#), "alt text intact: {html}");
        assert_eq!(
            incomplete_span_count(&html),
            1,
            "only the marker outside the image is wrapped: {html}"
        );
        assert_eq!(marker_anchor_lines(&html), vec![1], "{html}");
    }

    // ---- anchors survive every pass-1 rewrite -------------------------------

    /// The `--- {attrs}` rewrite pops a *recorded* `Text` and reuses its slot
    /// for a `Rule`. If the text-line table were not truncated with the vector,
    /// a stale record could claim the slot a later run lands in and anchor the
    /// marker to the rule's line instead of its own.
    #[tokio::test]
    async fn rule_attrs_paragraph_does_not_orphan_a_text_line_record() {
        let md = "Intro prose.\n\n--- {#intro}\n\nTK draft this section.\n";
        let html = render_markdown_marked(md, DEFAULT_MARKERS).await;
        assert!(
            html.contains(r#"id="intro""#),
            "the rule attrs must still be applied: {html}"
        );
        assert_eq!(marker_anchor_lines(&html), vec![5], "{html}");
    }

    /// The hint rewrite pushes a *new* `Text` for the remainder of the line;
    /// it has to carry the line the original run came from.
    #[tokio::test]
    async fn remark_hint_paragraph_carries_its_marker_line() {
        let html = render_markdown_marked("Intro.\n\n!> TK check this\n", DEFAULT_MARKERS).await;
        assert!(html.contains("markdown-alert-tip"), "{html}");
        assert_eq!(marker_anchor_lines(&html), vec![3], "{html}");
    }

    /// `[-]` and `[>]` arrive glued to the display text, so pass 1 puts the
    /// remainder back as a fresh `Text` — which must keep the line too.
    #[tokio::test]
    async fn extended_task_marker_carries_its_marker_line() {
        let html = render_markdown_marked("Intro.\n\n- [-] TK abandoned\n", DEFAULT_MARKERS).await;
        assert!(html.contains(r#"data-mbr-task-line="3""#), "{html}");
        assert_eq!(marker_anchor_lines(&html), vec![3], "{html}");
    }

    #[tokio::test]
    async fn crlf_line_endings_do_not_shift_marker_anchors() {
        let html =
            render_markdown_marked("TK one\r\n\r\nprose\r\n\r\nTK two\r\n", DEFAULT_MARKERS).await;
        assert_eq!(marker_anchor_lines(&html), vec![1, 5], "{html}");
    }

    #[tokio::test]
    async fn frontmatter_does_not_shift_marker_anchors() {
        let md = "---\ntitle: TK rename later\n---\n\nTK here.\n";
        let html = render_markdown_marked(md, DEFAULT_MARKERS).await;
        assert_eq!(
            incomplete_span_count(&html),
            1,
            "the frontmatter marker is not highlighted: {html}"
        );
        assert_eq!(marker_anchor_lines(&html), vec![5], "{html}");
    }

    /// Heading labels are harvested in pass 1, long before pass 3 injects any
    /// markup, so the table of contents must stay plain text.
    #[tokio::test]
    async fn heading_toc_text_has_no_marker_markup() {
        let result = render_result_marked("# TODO write the intro\n", DEFAULT_MARKERS).await;
        assert_eq!(result.headings[0].text, "TODO write the intro");
        assert!(
            result.html.contains(INCOMPLETE_SPAN_PREFIX),
            "the heading itself is still highlighted: {}",
            result.html
        );
    }

    /// The async and rayon entry points duplicate the whole pipeline, so they
    /// have to be shown to agree rather than assumed to.
    #[tokio::test]
    async fn render_sync_and_render_agree_on_marker_anchors() {
        let md = concat!(
            "---\ntitle: T\n---\n\n",
            "# TODO heading\n\n",
            "Prose with a TK in the middle and another TK after it.\n",
            "A soft-wrapped TK line.\n\n",
            "- [ ] TODO: a task\n",
            "- plain item\n\n",
            "```\nTK in code\n```\n\n",
            "| A | B |\n|---|---|\n| TK a | TK b |\n",
        );
        let mut file = NamedTempFile::new().unwrap();
        file.write_all(md.as_bytes()).unwrap();
        let path = file.path().to_path_buf();
        let root = path.parent().unwrap().to_path_buf();
        let config = LinkTransformConfig {
            markdown_extensions: vec!["md".to_string()],
            index_file: "index.md".to_string(),
            is_index_file: false,
            url_depth: None,
            current_page_url: String::new(),
            directory_url_probe: None,
            outside_links: None,
        };
        let markers: Vec<String> = DEFAULT_MARKERS.iter().map(|m| m.to_string()).collect();

        let async_html = render(
            path.clone(),
            &root,
            0,
            config.clone(),
            false,
            false,
            HashSet::new(),
            ReviewLines::Omit,
            true,
            &markers,
            None,
        )
        .await
        .unwrap()
        .html;
        let sync_html = render_sync(
            path,
            &root,
            0,
            config,
            None,
            false,
            false,
            HashSet::new(),
            ReviewLines::Omit,
            true,
            &markers,
            None,
        )
        .unwrap()
        .html;

        assert_eq!(async_html, sync_html);
        assert!(!marker_anchor_lines(&async_html).is_empty(), "{async_html}");
    }

    /// `TextLines` addresses pass-3 events by their pass-1 index, which is only
    /// sound because pass 2 neither inserts nor drops.
    #[test]
    fn process_all_events_maps_one_event_to_one_event() {
        let md = concat!(
            "---\ntitle: T\n---\n\n",
            "# Heading\n\n",
            "Prose with a [link](other.md) and an image ![alt](pic.png).\n\n",
            "https://youtu.be/dQw4w9WgXcQ\n\n",
            "{{ vid(path=\"clip.mp4\") }}\n\n",
            "- [ ] a task @due(2026-01-01)\n",
            "- item with `code`\n\n",
            "```rust\nfn main() {}\n```\n\n",
            "| a | b |\n|---|---|\n| c | d |\n\n",
            "> quote\n\n",
            "--- {#id .cls}\n\n",
            "!> hint\n\n",
            "<p align=\"center\">\n<img src=\"docs/x.png\">\n</p>\n\n",
            "Inline <a href=\"other.md\">raw</a> link.\n",
        );
        let mut text_lines = TextLines::recording();
        let (events, _, _) = collect_events_and_headings(
            md,
            TaskMarkup::Render,
            &mut text_lines,
            &mut BlockLines::disabled(),
            crate::raw_html::RawHtmlPolicy::Passthrough,
        );
        let expected = events.len();
        let config = LinkTransformConfig {
            markdown_extensions: vec!["md".to_string()],
            index_file: "index.md".to_string(),
            is_index_file: false,
            url_depth: None,
            current_page_url: String::new(),
            directory_url_probe: None,
            outside_links: None,
        };
        let (processed, _state) = process_all_events(
            events,
            Path::new("/tmp"),
            Path::new("/tmp/note.md"),
            config,
            HashMap::new(),
            false,
            false,
            HashSet::new(),
            None,
        );
        assert_eq!(processed.len(), expected);
    }

    // Wikilink and tag link tests

    fn make_sources(sources: &[&str]) -> HashSet<String> {
        sources.iter().map(|s| s.to_string()).collect()
    }

    #[tokio::test]
    async fn test_wikilink_transformation() {
        // [[Tags:rust]] should become a link to /tags/rust/
        let sources = make_sources(&["tags"]);
        let md = "Check out [[Tags:rust]] for more info.";
        let html = render_markdown_with_tags(md, sources).await;
        assert!(
            html.contains(r#"href="/tags/rust/""#),
            "Wikilink should transform to tag URL. Got: {}",
            html
        );
        assert!(
            html.contains(">rust<"),
            "Link text should be the tag value. Got: {}",
            html
        );
    }

    #[tokio::test]
    async fn test_wikilink_with_spaces() {
        // [[performers:Joshua Jay]] should become a link to /performers/joshua_jay/
        let sources = make_sources(&["performers"]);
        let md = "Watch [[performers:Joshua Jay]] perform!";
        let html = render_markdown_with_tags(md, sources).await;
        assert!(
            html.contains(r#"href="/performers/joshua_jay/""#),
            "Wikilink with spaces should normalize URL. Got: {}",
            html
        );
        assert!(
            html.contains(">Joshua Jay<"),
            "Link text should preserve original case. Got: {}",
            html
        );
    }

    #[tokio::test]
    async fn test_wikilink_unknown_source_becomes_native_wikilink() {
        // [[category:books]] - category is not a valid tag source, so transform_wikilinks
        // leaves it alone. But pulldown-cmark's native wikilink support picks it up
        // and renders it as a link to "category:books".
        let sources = make_sources(&["tags"]);
        let md = "See [[category:books]] for more.";
        let html = render_markdown_with_tags(md, sources).await;
        // With native wikilink support, this becomes a link (not literal text)
        assert!(
            html.contains("<a"),
            "Wikilink should become a link via pulldown-cmark. Got: {}",
            html
        );
        // The link destination should be the wikilink content
        assert!(
            html.contains("category:books"),
            "Link should reference the wikilink content. Got: {}",
            html
        );
    }

    #[tokio::test]
    async fn test_markdown_tag_link() {
        // [text](Tags:rust) should become a link to /tags/rust/
        let sources = make_sources(&["tags"]);
        let md = "[Learn Rust](Tags:rust)";
        let html = render_markdown_with_tags(md, sources).await;
        assert!(
            html.contains(r#"href="/tags/rust/""#),
            "Tag link should transform to tag URL. Got: {}",
            html
        );
        assert!(
            html.contains(">Learn Rust<"),
            "Link text should be preserved. Got: {}",
            html
        );
    }

    #[tokio::test]
    async fn test_markdown_tag_link_normalized() {
        // [Great performer](performers:joshua_jay) -> /performers/joshua_jay/
        // Note: Markdown link destinations can't contain unescaped spaces,
        // so tag values in [text](Source:value) format must be pre-normalized.
        // Use [[Source:value with spaces]] wikilink format for values with spaces.
        let sources = make_sources(&["performers"]);
        let md = "[Great performer](performers:joshua_jay)";
        let html = render_markdown_with_tags(md, sources).await;
        assert!(
            html.contains(r#"href="/performers/joshua_jay/""#),
            "Tag link should transform to tag URL. Got: {}",
            html
        );
    }

    #[tokio::test]
    async fn test_url_scheme_not_treated_as_tag() {
        // [Example](https://example.com) should remain a regular URL
        let sources = make_sources(&["tags", "https"]); // Even if https is a source
        let md = "[Example](https://example.com)";
        let html = render_markdown_with_tags(md, sources).await;
        assert!(
            html.contains(r#"href="https://example.com""#),
            "URL schemes should not be treated as tag sources. Got: {}",
            html
        );
    }

    #[tokio::test]
    async fn test_multiple_wikilinks() {
        // Multiple wikilinks in one document
        let sources = make_sources(&["tags"]);
        let md = "Learn [[Tags:rust]] and [[Tags:python]] today!";
        let html = render_markdown_with_tags(md, sources).await;
        assert!(
            html.contains(r#"href="/tags/rust/""#),
            "First wikilink should work. Got: {}",
            html
        );
        assert!(
            html.contains(r#"href="/tags/python/""#),
            "Second wikilink should work. Got: {}",
            html
        );
    }

    #[tokio::test]
    async fn test_nested_tag_source() {
        // [[taxonomy.tags:rust]] for nested frontmatter fields
        let sources = make_sources(&["taxonomy.tags"]);
        let md = "See [[taxonomy.tags:rust]] for more.";
        let html = render_markdown_with_tags(md, sources).await;
        assert!(
            html.contains(r#"href="/taxonomy.tags/rust/""#),
            "Nested tag source should work. Got: {}",
            html
        );
    }

    #[tokio::test]
    async fn test_no_tag_sources_uses_native_wikilinks() {
        // When no tag sources configured, transform_wikilinks is skipped entirely.
        // pulldown-cmark's native wikilink support still applies, rendering
        // [[Tags:rust]] as a link to "Tags:rust".
        let sources = HashSet::new();
        let md = "See [[Tags:rust]] for more.";
        let html = render_markdown_with_tags(md, sources).await;
        // With native wikilink support, this becomes a link (not literal text)
        assert!(
            html.contains("<a"),
            "Wikilink should become a link via pulldown-cmark. Got: {}",
            html
        );
        assert!(
            html.contains("Tags:rust"),
            "Link should reference the wikilink content. Got: {}",
            html
        );
    }

    // Regression tests for plain wikilinks (no colon/source prefix)
    // These verify that pulldown-cmark's native wikilink support works correctly

    #[tokio::test]
    async fn test_plain_wikilink_works() {
        // Plain [[MyPage]] should become a link to MyPage
        let html = render_markdown("Check out [[MyPage]] for more.").await;
        assert!(
            html.contains("<a"),
            "Plain wikilink should become a link. Got: {}",
            html
        );
        assert!(
            html.contains("MyPage"),
            "Link should reference MyPage. Got: {}",
            html
        );
    }

    #[tokio::test]
    async fn test_plain_wikilink_with_spaces() {
        // [[My Page]] should work with spaces
        let html = render_markdown("See [[My Page]] here.").await;
        assert!(
            html.contains("<a"),
            "Wikilink with spaces should become a link. Got: {}",
            html
        );
        assert!(
            html.contains("My Page"),
            "Link should preserve the page name. Got: {}",
            html
        );
    }

    #[tokio::test]
    async fn test_tag_and_plain_wikilinks_together() {
        // Both tag-style and plain wikilinks should work in the same document
        let sources = make_sources(&["tags"]);
        let md = "See [[Tags:rust]] and also [[MyPage]] for info.";
        let html = render_markdown_with_tags(md, sources).await;
        // Tag wikilink should go to /tags/rust/
        assert!(
            html.contains(r#"href="/tags/rust/""#),
            "Tag wikilink should transform to /tags/rust/. Got: {}",
            html
        );
        // Plain wikilink should become a link to MyPage
        assert!(
            html.contains("MyPage"),
            "Plain wikilink should reference MyPage. Got: {}",
            html
        );
        // Should have two links
        let link_count = html.matches("<a").count();
        assert!(
            link_count >= 2,
            "Should have at least 2 links. Got {} in: {}",
            link_count,
            html
        );
    }

    #[tokio::test]
    async fn test_code_blocks_with_unsupported_language() {
        // Code blocks with unknown languages must still render valid HTML
        // so that hljs can gracefully skip them at runtime
        let md = "```unknownlang\nsome code\n```";
        let html = render_markdown(md).await;
        assert!(
            html.contains("<pre><code class=\"language-unknownlang\">"),
            "Unsupported language should still get a language class. Got: {}",
            html
        );
        assert!(html.contains("some code"));
    }

    #[tokio::test]
    async fn test_code_blocks_mixed_supported_and_unsupported_languages() {
        // When valid and invalid languages coexist, all blocks must render
        // with proper language classes so hljs can highlight what it can
        let md = concat!(
            "```rust\nfn main() {}\n```\n\n",
            "```garbage_lang_404\nfoo bar\n```\n\n",
            "```python\nprint(1)\n```",
        );
        let html = render_markdown(md).await;
        assert!(
            html.contains("language-rust"),
            "Rust block missing. Got: {}",
            html
        );
        assert!(
            html.contains("language-garbage_lang_404"),
            "Unsupported block missing. Got: {}",
            html
        );
        assert!(
            html.contains("language-python"),
            "Python block missing. Got: {}",
            html
        );
        assert!(html.contains("fn main"));
        assert!(html.contains("foo bar"));
        assert!(html.contains("print(1)"));
    }

    // ==================== Comment-only YAML frontmatter ====================

    #[test]
    fn yaml_loader_yields_no_documents_for_comment_only_frontmatter() {
        // Precondition for the two regressions below: yaml-rust2 parses a
        // comment-only block *successfully* but returns zero documents, so the
        // old `.map(|ys| ys[0].clone()).ok()` indexed out of bounds — and `.ok()`
        // cannot catch a panic. Release builds set `panic = 'abort'`, so one
        // user file with commented-out frontmatter SIGABRTed the process.
        assert!(
            YamlLoader::load_from_str("# tags: [draft]")
                .expect("comment-only YAML parses")
                .is_empty()
        );
        assert!(load_first_yaml_doc("# tags: [draft]").is_none());
    }

    #[test]
    fn parse_survives_comment_only_frontmatter() {
        let mut file = NamedTempFile::new().unwrap();
        file.write_all(b"---\n# tags: [draft]\n---\n\nBody text.\n")
            .unwrap();
        let doc = parse(file.path()).expect("parse must not panic");
        assert!(
            doc.frontmatter.is_empty(),
            "comment-only frontmatter yields no metadata, got: {:?}",
            doc.frontmatter
        );
    }

    #[test]
    fn extract_metadata_survives_comment_only_frontmatter() {
        let mut file = NamedTempFile::new().unwrap();
        file.write_all(b"---\n# tags: [draft]\n---\n\nBody text.\n")
            .unwrap();
        let meta = extract_metadata_from_file(file.path()).expect("must not panic");
        assert!(
            meta.metadata.is_empty(),
            "comment-only frontmatter yields no metadata, got: {:?}",
            meta.metadata
        );
        assert!(meta.relationships.is_empty());
    }

    // ==================== Frontmatter only at the top ====================
    use serde_json::json;
    //
    // pulldown-cmark reads a metadata block at any unindented `---` with a
    // non-blank line after it and a closing `---` further down. In a slides
    // deck that is every slide whose heading follows its rule directly, so the
    // slide disappeared, its `*` list was a YAML alias error, and its YAML
    // replaced the real frontmatter. Frontmatter is now only ever the block at
    // the very start (`crate::frontmatter`).

    const DECK: &str = "---\ntitle: Deck\nauthor: Ann\ntype: slides\n---\n\n# Deck\n\n\
        ---\n## Quick navigation\n\n* In-links (backlinks)\n* Out-links\n\n\
        ---\n## Flashcards\n---\n\nEnd.\n";

    #[test]
    fn mid_document_dashes_are_not_a_frontmatter_error() {
        let result = render_str_with_mode(DECK, false);
        assert_eq!(result.frontmatter_error, None);
    }

    #[test]
    fn mid_document_dashes_render_as_slides() {
        let html = render_str_with_mode(DECK, false).html;
        for text in [
            "Quick navigation",
            "In-links (backlinks)",
            "Out-links",
            "Flashcards",
            "End.",
        ] {
            assert!(html.contains(text), "{text:?} missing from {html}");
        }
        assert!(html.contains("<section"), "slides are sections: {html}");
    }

    #[test]
    fn a_later_dash_block_never_replaces_the_frontmatter() {
        let result = render_str_with_mode(DECK, false);
        let get = |key: &str| result.frontmatter.get(key).and_then(|v| v.as_str());
        assert_eq!(get("author"), Some("Ann"));
        assert_eq!(get("type"), Some("slides"));
        assert_eq!(get("title"), Some("Deck"));
    }

    #[test]
    fn scan_metadata_ignores_later_dash_blocks() {
        let meta = extract_metadata_from_bytes(Path::new("deck.md"), DECK.as_bytes());
        assert_eq!(meta.metadata.get("author"), Some(&json!("Ann")));
        assert_eq!(meta.metadata.get("type"), Some(&json!("slides")));

        // The H1 title fallback reads past a `---` block that is not at the top
        // (the old parse swallowed everything between the two rules).
        let source = "---\nauthor: Ann\n---\n\n---\n# Inside a slide\n---\n";
        let meta = extract_metadata_from_bytes(Path::new("deck.md"), source.as_bytes());
        assert_eq!(meta.metadata.get("title"), Some(&json!("Inside a slide")));
        assert_eq!(meta.metadata.get("author"), Some(&json!("Ann")));

        // A file starting with a rule and no frontmatter at all.
        let source = "---\n\n# Plain\n\n---\nx: y\n---\n";
        let meta = extract_metadata_from_bytes(Path::new("plain.md"), source.as_bytes());
        assert_eq!(meta.metadata.get("title"), Some(&json!("Plain")));
        assert!(!meta.metadata.contains_key("x"));
    }

    #[test]
    fn parse_ignores_later_dash_blocks() {
        let mut file = NamedTempFile::new().unwrap();
        file.write_all(DECK.as_bytes()).unwrap();
        let doc = parse(file.path()).unwrap();
        assert_eq!(doc.frontmatter.get("author"), Some(&json!("Ann")));
        assert!(doc.headings.iter().any(|h| h.text == "Quick navigation"));
        assert_eq!(
            doc.events()
                .filter(|e| matches!(e, Event::Start(Tag::MetadataBlock(_))))
                .count(),
            1
        );
    }

    #[tokio::test]
    async fn source_lines_after_frontmatter_are_unchanged() {
        // Line numbers count the frontmatter: the body is parsed on its own
        // but its offsets are shifted back into the file.
        let html = render_review(
            "---\ntitle: T\n---\n\nPara one.\n\n---\n## Slide\n\n* item\n",
            false,
        )
        .await;
        assert!(
            html.contains(r#"<p data-mbr-line="5">Para one.</p>"#),
            "{html}"
        );
        assert!(html.contains(r#"<h2 data-mbr-line="8""#), "{html}");
        assert!(html.contains(r#"<li data-mbr-line="10">"#), "{html}");
    }

    /// A "billion laughs" frontmatter block: nine levels of nine aliases,
    /// ~430 million nodes once expanded (an OOM kill before the bounded
    /// loader). Under 500 bytes.
    fn alias_bomb_note() -> String {
        let mut text = String::from("---\ntitle: Bomb\nl0: &l0 [x, x, x, x, x, x, x, x, x]\n");
        for level in 1..9 {
            let items = vec![format!("*l{}", level - 1); 9].join(", ");
            text.push_str(&format!("l{level}: &l{level} [{items}]\n"));
        }
        text.push_str("---\n# Still here\n\nBody text.\n");
        text
    }

    #[test]
    fn alias_bomb_frontmatter_is_refused_and_the_note_still_renders() {
        let started = std::time::Instant::now();
        let result = render_str_with_mode(&alias_bomb_note(), true);
        assert!(started.elapsed() < std::time::Duration::from_secs(1));
        let error = result.frontmatter_error.expect("refusal is reported");
        assert!(error.starts_with("frontmatter refused"), "{error}");
        // Ignored like malformed frontmatter: its `title: Bomb` is dropped
        // (the H1 stands in), the body is intact.
        assert_eq!(result.frontmatter.get("title"), Some(&json!("Still here")));
        assert!(result.html.contains("Body text."), "{}", result.html);
        assert_eq!(
            crate::page_errors::frontmatter_parse_errors(&Some(error.clone())).len(),
            1
        );
    }

    #[test]
    fn alias_bomb_frontmatter_is_refused_on_the_scan_path() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bomb.md");
        std::fs::write(&path, alias_bomb_note()).unwrap();
        let (result, logs) =
            crate::test_support::capture_tracing(|| extract_metadata_from_file(&path));
        let meta = result.expect("extraction must still succeed");
        // Frontmatter ignored; the H1 fallback still names the note.
        assert_eq!(meta.metadata.get("title"), Some(&json!("Still here")));
        assert!(logs.contains("frontmatter refused"), "{logs}");
        assert!(logs.contains("bomb.md"), "{logs}");
        assert!(parse_frontmatter_block(&alias_bomb_note()).yaml.is_none());
    }

    #[test]
    fn frontmatter_with_a_few_anchors_still_parses() {
        let result = render_str_with_mode(
            "---\ntitle: T\nbase: &b {lang: en}\npost: *b\ntags: &t [a, b]\nalso: *t\n---\nx\n",
            false,
        );
        assert_eq!(result.frontmatter_error, None);
        assert_eq!(result.frontmatter.get("title"), Some(&json!("T")));
        assert_eq!(result.frontmatter.get("tags"), Some(&json!(["a", "b"])));
    }

    #[test]
    fn leading_frontmatter_errors_are_still_reported() {
        let result = render_str_with_mode("---\ntags:\n\t* a\n---\n# H\n", false);
        assert!(result.frontmatter_error.is_some());
        // ...but only the leading block's.
        let result = render_str_with_mode("---\ntitle: T\n---\n\n---\n* a\n---\n", false);
        assert_eq!(result.frontmatter_error, None);
        assert_eq!(result.frontmatter.get("title"), Some(&json!("T")));
    }

    #[test]
    fn dots_closer_and_bom_with_later_dash_blocks() {
        let source = "\u{feff}---\ntitle: Dots\n...\n\n---\n## X\n---\n";
        let result = render_str_with_mode(source, false);
        assert_eq!(result.frontmatter.get("title"), Some(&json!("Dots")));
        assert!(result.html.contains("X"), "{}", result.html);
        let meta = extract_metadata_from_bytes(Path::new("d.md"), source.as_bytes());
        assert_eq!(meta.metadata.get("title"), Some(&json!("Dots")));
    }

    // ==================== UTF-8 BOM handling ====================

    const BOM_DOC: &str = "\u{feff}---\ntitle: My Page\ntags:\n  - alpha\n---\n\nBody text.\n";

    #[tokio::test]
    async fn bom_prefixed_frontmatter_still_renders_as_metadata() {
        let result = render_result(BOM_DOC).await;
        assert_eq!(
            result.frontmatter.get("title"),
            Some(&serde_json::Value::String("My Page".to_string())),
            "BOM suppressed the metadata block"
        );
        assert!(result.frontmatter.contains_key("tags"));
        assert!(
            !result.html.contains(EM_DASH),
            "frontmatter leaked into the body as an em-dash heading: {}",
            result.html
        );
    }

    #[test]
    fn bom_prefixed_frontmatter_extracts_metadata() {
        let mut file = NamedTempFile::new().unwrap();
        file.write_all(BOM_DOC.as_bytes()).unwrap();
        let meta = extract_metadata_from_file(file.path()).unwrap();
        assert_eq!(
            meta.metadata.get("title"),
            Some(&serde_json::Value::String("My Page".to_string()))
        );
        assert!(meta.metadata.contains_key("tags"));
    }

    #[test]
    fn bom_prefixed_frontmatter_parses() {
        let mut file = NamedTempFile::new().unwrap();
        file.write_all(BOM_DOC.as_bytes()).unwrap();
        let doc = parse(file.path()).unwrap();
        assert_eq!(
            doc.frontmatter.get("title"),
            Some(&serde_json::Value::String("My Page".to_string()))
        );
    }

    #[test]
    fn strip_bom_leaves_bom_less_input_alone() {
        assert_eq!(strip_bom("# Heading"), "# Heading");
        assert_eq!(strip_bom("\u{feff}# Heading"), "# Heading");
        let mut owned = String::from("\u{feff}---\n");
        strip_bom_in_place(&mut owned);
        assert_eq!(owned, "---\n");
        let mut untouched = String::from("plain");
        strip_bom_in_place(&mut untouched);
        assert_eq!(untouched, "plain");
    }

    // ==================== Code-block text transforms ====================

    #[tokio::test]
    async fn vid_shortcode_inside_code_fence_is_not_expanded() {
        let html = render_result("```\n{{ vid(path=\"demo.mp4\") }}\n```\n")
            .await
            .html;
        assert!(
            !html.contains("<video"),
            "vid shortcode expanded inside a fence: {html}"
        );
        assert!(
            html.contains("vid(path="),
            "shortcode should render literally: {html}"
        );
    }

    #[tokio::test]
    async fn bare_url_inside_code_fence_is_not_embedded() {
        let html = render_result("```\nhttps://example.com/in-code\n```\n")
            .await
            .html;
        // Assert on `<a href=` rather than the exact URL: the buggy path fed the
        // code text (trailing newline included) into `PageInfo::html()`, so the
        // emitted href was escaped and would not match the literal URL.
        assert!(
            !html.contains("<a href="),
            "bare URL linkified inside a fence: {html}"
        );
        assert!(
            html.contains("https://example.com/in-code"),
            "URL should render literally: {html}"
        );
    }

    #[tokio::test]
    async fn canceled_checkbox_marker_inside_code_fence_is_not_transformed() {
        let html = render_result("```\n[-] not a checkbox\n```\n").await.html;
        assert!(
            !html.contains("mbr-task-check"),
            "checkbox transform fired inside a fence: {html}"
        );
        assert!(
            html.contains("[-] not a checkbox"),
            "line should render literally: {html}"
        );
    }

    #[tokio::test]
    async fn text_transforms_still_apply_outside_code_fences() {
        let vid_html = render_result("{{ vid(path=\"demo.mp4\") }}").await.html;
        assert!(
            vid_html.contains("<video"),
            "vid shortcode outside a fence must expand: {vid_html}"
        );

        let url_html = render_result("https://example.com/outside").await.html;
        assert!(
            url_html.contains("<a href=\"https://example.com/outside\""),
            "bare URL outside a fence must still be linkified: {url_html}"
        );

        let todo_html = render_result("- [-] canceled task").await.html;
        assert!(
            todo_html.contains("mbr-task-check"),
            "checkbox transform must still work outside a fence: {todo_html}"
        );
    }

    #[test]
    fn collect_bare_urls_skips_code_blocks() {
        // A URL that only appears in a code sample must never trigger an
        // outbound HTTP request.
        let (fenced, _, _) = collect_events_and_headings(
            "```\nhttps://example.com/in-code\n```\n",
            TaskMarkup::Skip,
            &mut TextLines::disabled(),
            &mut BlockLines::disabled(),
            crate::raw_html::RawHtmlPolicy::Passthrough,
        );
        assert!(
            collect_bare_urls(&fenced).is_empty(),
            "code-block URLs must not be queued for fetching"
        );

        let (prose, _, _) = collect_events_and_headings(
            "https://example.com/outside\n",
            TaskMarkup::Skip,
            &mut TextLines::disabled(),
            &mut BlockLines::disabled(),
            crate::raw_html::RawHtmlPolicy::Passthrough,
        );
        assert_eq!(
            collect_bare_urls(&prose).len(),
            1,
            "prose URLs must still be queued"
        );
    }

    // ==================== Async/sync embed parity ====================

    #[tokio::test]
    async fn local_embeds_render_at_timeout_zero_in_both_paths() {
        // No-network embeds (YouTube here) must survive `oembed_timeout_ms = 0`;
        // QuickLook hardcodes 0 into the async path and builds default to it.
        let mut file = NamedTempFile::new().unwrap();
        file.write_all(b"https://youtu.be/dQw4w9WgXcQ\n").unwrap();
        let path = file.path().to_path_buf();
        let root = path.parent().unwrap().to_path_buf();
        let config = LinkTransformConfig {
            markdown_extensions: vec!["md".to_string()],
            index_file: "index.md".to_string(),
            is_index_file: false,
            url_depth: None,
            current_page_url: String::new(),
            directory_url_probe: None,
            outside_links: None,
        };

        let async_result = render_with_cache(
            path.clone(),
            &root,
            0,
            config.clone(),
            None,
            false,
            false,
            HashSet::new(),
            ReviewLines::Omit,
            false,
            &[],
            None,
        )
        .await
        .unwrap();
        let sync_result = render_sync(
            path,
            &root,
            0,
            config,
            None,
            false,
            false,
            HashSet::new(),
            ReviewLines::Omit,
            false,
            &[],
            None,
        )
        .unwrap();

        assert!(
            async_result.html.contains("youtube-embed"),
            "async path dropped the no-network embed: {}",
            async_result.html
        );
        assert_eq!(
            async_result.html, sync_result.html,
            "async and sync render paths must agree at oembed_timeout_ms = 0"
        );
    }

    // ==================== Heading text extraction ====================

    #[tokio::test]
    async fn heading_text_and_anchor_include_inline_code() {
        let result = render_result("## The `main` function\n").await;
        assert_eq!(result.headings[0].text, "The main function");
        assert_eq!(result.headings[0].id, "the-main-function");
    }

    #[test]
    fn extract_first_h1_includes_inline_code() {
        assert_eq!(
            extract_first_h1("# The `main` function\n"),
            Some("The main function".to_string())
        );
    }

    #[tokio::test]
    async fn heading_text_excludes_raw_inline_html() {
        // Deliberate: the raw `<kbd>` markup is not readable heading text, and
        // its inner text already arrives as a separate Text event.
        let result = render_result("## Press <kbd>Ctrl</kbd> now\n").await;
        assert_eq!(result.headings[0].text, "Press Ctrl now");
        assert_eq!(result.headings[0].id, "press-ctrl-now");
    }

    // ==================== Slugification ====================

    #[test]
    fn slugify_lowercases_and_separates_words() {
        assert_eq!(slugify("Hello World"), "hello-world");
        assert_eq!(slugify("Meeting Notes"), "meeting-notes");
        assert_eq!(slugify("Ünïcode Heading"), "ünïcode-heading");
        assert_eq!(slugify("already-slugged"), "already-slugged");
    }

    /// Trailing punctuation vanishes cleanly; punctuation *between* words
    /// yields a doubled dash. Pinned rather than endorsed: heading anchors in
    /// existing repositories link to these exact slugs.
    #[test]
    fn slugify_drops_punctuation() {
        assert_eq!(slugify("Field Note!"), "field-note");
        assert_eq!(slugify("Hello, World!"), "hello--world");
    }

    /// `slugify` itself has no fallback — that belongs to callers, and
    /// `generate_anchor_id`'s `heading` default must not leak into body classes.
    #[test]
    fn slugify_returns_empty_for_nothing_to_keep() {
        assert_eq!(slugify(""), "");
        assert_eq!(slugify("!!!"), "");
    }

    // ==================== Anchor id generation ====================

    #[test]
    fn generate_anchor_id_basic_slugification() {
        let mut anchor_ids = HashMap::new();
        assert_eq!(
            generate_anchor_id("Hello World", &mut anchor_ids),
            "hello-world"
        );
        assert_eq!(
            generate_anchor_id("Ünïcode Heading", &mut anchor_ids),
            "ünïcode-heading"
        );
        // Punctuation is dropped and can leave a doubled separator. Recorded as
        // the slugifier's current behavior, not endorsed as a good slug —
        // changing it would break every existing hand-written `#anchor` link.
        assert_eq!(
            generate_anchor_id("Hello, World!", &mut anchor_ids),
            "hello--world"
        );
    }

    #[test]
    fn generate_anchor_id_never_collides() {
        // Regression: the old per-base counter emitted `step-1-2` for both the
        // second "Step 1" and for "Step 1-2".
        let mut anchor_ids = HashMap::new();
        let headings = ["Step 1", "Step 1", "Step 1-2", "", "", "Ünïcode Ünïcode"];
        let ids: Vec<String> = headings
            .iter()
            .map(|h| generate_anchor_id(h, &mut anchor_ids))
            .collect();

        assert_eq!(
            ids.iter().collect::<HashSet<_>>().len(),
            ids.len(),
            "duplicate anchor ids: {ids:?}"
        );
        assert_eq!(ids[0], "step-1");
        assert_eq!(ids[1], "step-1-2");
        assert_eq!(ids[3], "heading");
        assert_eq!(ids[4], "heading-2");
    }

    // ==================== Bounded oembed fan-out ====================

    #[test]
    fn cap_fetch_list_limits_and_is_deterministic() {
        let urls: Vec<String> = (0..150)
            .map(|i| format!("https://example.com/{i:03}"))
            .collect();

        let mut expected = urls.clone();
        expected.sort_unstable();
        expected.truncate(MAX_OEMBED_FETCHES_PER_DOC);

        assert_eq!(
            cap_fetch_list(urls.clone()).len(),
            MAX_OEMBED_FETCHES_PER_DOC
        );
        assert_eq!(cap_fetch_list(urls.clone()), expected);

        // Truncation must not depend on iteration order (collect_bare_urls
        // returns a HashSet, whose order varies per process).
        let reversed: Vec<String> = urls.into_iter().rev().collect();
        assert_eq!(cap_fetch_list(reversed), expected);
    }

    #[test]
    fn cap_fetch_list_leaves_small_lists_untouched() {
        let urls = vec![
            "https://b.example".to_string(),
            "https://a.example".to_string(),
        ];
        assert_eq!(
            cap_fetch_list(urls.clone()),
            urls,
            "lists under the cap must be passed through unchanged"
        );
    }

    #[tokio::test]
    async fn prefetch_oembed_urls_resolves_local_embeds_without_network() {
        // Every URL here short-circuits in `PageInfo::new_from_url` via the
        // no-network embed path, so this exercises the bounded stream with no I/O.
        let md = "https://youtu.be/aaaaaaaaaaa\n\nhttps://youtu.be/bbbbbbbbbbb\n\nhttps://youtu.be/ccccccccccc\n";
        let (events, _, _) = collect_events_and_headings(
            md,
            TaskMarkup::Skip,
            &mut TextLines::disabled(),
            &mut BlockLines::disabled(),
            crate::raw_html::RawHtmlPolicy::Passthrough,
        );
        let results = prefetch_oembed_urls(&events, 500, &None).await;
        assert_eq!(results.len(), 3);
        assert!(results.values().all(|info| info.embed_html.is_some()));
    }

    // ---- data-mbr-line (review anchors) --------------------------------------

    /// Runs pass 1 only and returns the events plus the recorded
    /// `(event index, source line)` block pairs.
    ///
    /// Both tables record, which is the default server configuration
    /// (`review_enabled` and `mark_incomplete` are both on). It also matters for
    /// the rewrites: a synthesized block start inherits a line from an event
    /// it replaces, and a line is only computed when some table asks for it.
    /// [`render_review_with`] covers the configurations where only one does.
    fn pass_one<'a>(md: &'a str) -> (Vec<Event<'a>>, Vec<(u32, u32)>) {
        let mut block_lines = BlockLines::recording();
        let (events, _, _) = collect_events_and_headings(
            md,
            TaskMarkup::Render,
            &mut TextLines::recording(),
            &mut block_lines,
            crate::raw_html::RawHtmlPolicy::Passthrough,
        );
        let recorded = block_lines
            .into_entries()
            .into_iter()
            .map(|entry| (entry.at, entry.line))
            .collect();
        (events, recorded)
    }

    /// [`pass_one`], keeping only the block records.
    fn recorded_block_lines(md: &str) -> Vec<(u32, u32)> {
        pass_one(md).1
    }

    /// Renders `md` through the async entry point with `data-mbr-line` on, and
    /// optionally with incomplete-marker highlighting.
    async fn render_review(md: &str, mark_incomplete: bool) -> String {
        render_review_with(md, mark_incomplete, ReviewLines::Emit).await
    }

    /// [`render_review`] with an explicit [`ReviewLines`] mode.
    async fn render_review_with(md: &str, mark_incomplete: bool, review: ReviewLines) -> String {
        let mut file = NamedTempFile::new().unwrap();
        file.write_all(md.as_bytes()).unwrap();
        let path = file.path().to_path_buf();
        let root = path.parent().unwrap().to_path_buf();
        let markers: Vec<String> = DEFAULT_MARKERS.iter().map(|m| m.to_string()).collect();
        render(
            path,
            &root,
            0,
            LinkTransformConfig {
                markdown_extensions: vec!["md".to_string()],
                index_file: "index.md".to_string(),
                is_index_file: false,
                url_depth: None,
                current_page_url: String::new(),
                directory_url_probe: None,
                outside_links: None,
            },
            false,
            false,
            HashSet::new(),
            review,
            mark_incomplete,
            &markers,
            None,
        )
        .await
        .unwrap()
        .html
    }

    /// Every `data-mbr-line` value in `html`, in document order.
    fn emitted_block_lines(html: &str) -> Vec<u32> {
        const ATTR: &str = "data-mbr-line=\"";
        html.match_indices(ATTR)
            .map(|(at, _)| {
                let rest = &html[at + ATTR.len()..];
                rest[..rest.find('"').expect("unterminated data-mbr-line")]
                    .parse()
                    .expect("numeric line")
            })
            .collect()
    }

    /// The `data-mbr-line` on the first tag in `html` starting with `prefix`
    /// (e.g. `"<pre"`), or `None` if that tag carries none.
    fn block_line_of_tag(html: &str, prefix: &str) -> Option<u32> {
        let open = html
            .find(prefix)
            .unwrap_or_else(|| panic!("{prefix:?} not in: {html}"));
        let close = open + html[open..].find('>').expect("a closed tag");
        let tag = &html[open..close];
        const ATTR: &str = "data-mbr-line=\"";
        let value_at = tag.find(ATTR)? + ATTR.len();
        let rest = &tag[value_at..];
        Some(
            rest[..rest.find('"').expect("unterminated")]
                .parse()
                .expect("numeric line"),
        )
    }

    /// The `data-mbr-line` carried by the first element whose opening tag
    /// contains `needle`, or `None` if that element carries none.
    fn block_line_of(html: &str, needle: &str) -> Option<u32> {
        let at = html
            .find(needle)
            .unwrap_or_else(|| panic!("{needle:?} not in: {html}"));
        // Back up to the `<` that opens the tag `needle` sits in.
        let open = html[..at].rfind('<').expect("an opening tag");
        let close = open + html[open..].find('>').expect("a closed tag");
        let tag = &html[open..close];
        const ATTR: &str = "data-mbr-line=\"";
        let value_at = tag.find(ATTR)? + ATTR.len();
        let rest = &tag[value_at..];
        Some(
            rest[..rest.find('"').expect("unterminated")]
                .parse()
                .expect("numeric line"),
        )
    }

    #[test]
    fn block_lines_records_the_six_block_starts() {
        // Line-by-line, with the block starts each line produces:
        //   1  `# H`         Start(Heading)
        //   3  `Para.`       Start(Paragraph)
        //   5  `- item`      Start(List) — not recorded — then Start(Item)
        //   7  `> quote`     Start(BlockQuote), then its inner Start(Paragraph)
        //   9  ```` ``` ```` Start(CodeBlock)
        //   13 `| A |`       Start(Table); its Start(TableCell)s are not recorded
        let md = concat!(
            "# H\n\n",             // 1
            "Para.\n\n",           // 3
            "- item\n\n",          // 5
            "> quote\n\n",         // 7
            "```\ncode\n```\n\n",  // 9-11
            "| A |\n|---|\n| b |", // 13-15
        );
        let recorded = recorded_block_lines(md);
        let lines: Vec<u32> = recorded.iter().map(|(_, line)| *line).collect();
        assert_eq!(
            lines,
            vec![1, 3, 5, 7, 7, 9, 13],
            "heading, paragraph, item, blockquote + its inner paragraph, code \
             block, table: {recorded:?}"
        );

        // The exact slots, so a change in what pass 1 emits cannot go unnoticed.
        assert_eq!(
            recorded,
            vec![(0, 1), (3, 3), (7, 5), (11, 7), (12, 7), (16, 9), (19, 13)],
            "recorded (event index, source line) pairs"
        );

        // `<ul>` and `<td>` are deliberately not in the set.
        assert_eq!(
            recorded.len(),
            7,
            "no record for Tag::List or Tag::TableCell: {recorded:?}"
        );
    }

    /// Every `data-mbr-line` value on an opening `tag` (e.g. `"<dt"`), in
    /// document order.
    fn block_lines_on(html: &str, tag: &str) -> Vec<u32> {
        html.match_indices(tag)
            .filter_map(|(at, _)| block_line_of_tag(&html[at..], tag))
            .collect()
    }

    /// `<dt>`/`<dd>` carry their own source line — the flashcard writer
    /// addresses a card by its term's line, and the frontend reads it from the
    /// `<dt>`. Covers frontmatter (lines are file lines, not body lines), tight
    /// and loose lists, multiple answers, and an image in an earlier term: the
    /// writer's second event loop (`raw_text`, draining alt text) must not
    /// desynchronise the index for the terms after it.
    #[tokio::test]
    async fn block_lines_on_definition_terms_and_definitions() {
        let md = concat!(
            "---\n",                      // 1
            "type: flashcard\n",          // 2
            "---\n",                      // 3
            "\n",                         // 4
            "![a *styled* alt](x.png)\n", // 5  term with an image
            ": first answer\n",           // 6
            ": second answer\n",          // 7
            "\n",                         // 8
            "Loose term\n",               // 9
            "\n",                         // 10
            ": loose answer\n",           // 11
            "\n",                         // 12
            "Last term\n",                // 13
            ": last answer\n",            // 14
        );
        let html = render_review(md, false).await;
        assert_eq!(block_lines_on(&html, "<dt"), vec![5, 9, 13], "{html}");
        assert_eq!(block_lines_on(&html, "<dd"), vec![6, 7, 11, 14], "{html}");
        // The FAQ disclosure's `tabindex` survives alongside the attribute.
        assert!(
            html.contains(r#"<dt data-mbr-line="9" tabindex="0">"#),
            "{html}"
        );
    }

    /// A definition list inside a ```` ```chat ```` body is spliced into the
    /// page stream by `push_chat_markdown`, which consults the same
    /// `is_review_block_start`, so its `<dt>`/`<dd>` carry their real source
    /// lines too, and the table stays strictly ascending across the boundary
    /// between page events and chat-body events. (The deck still ignores such
    /// a list: `flashcards/dom.ts` treats `.mbr-chat` as nesting, matching the
    /// writer, which sees a code fence there and refuses the line.)
    #[tokio::test]
    async fn block_lines_on_definition_lists_inside_chat_bodies() {
        let md = concat!(
            "Before term\n",       // 1
            ": before answer\n",   // 2
            "\n",                  // 3
            "```chat\n",           // 4
            "{{Alice|Chat term\n", // 5
            ": chat answer\n",     // 6
            "|}}\n",               // 7
            "Between term\n",      // 8
            ": between answer\n",  // 9
            "```\n",               // 10
            "\n",                  // 11
            "After term\n",        // 12
            ": after answer\n",    // 13
        );
        let html = render_review(md, false).await;
        assert!(html.contains("<div class=\"mbr-chat\""), "{html}");
        assert_eq!(block_lines_on(&html, "<dt"), vec![1, 5, 8, 12], "{html}");
        assert_eq!(block_lines_on(&html, "<dd"), vec![2, 6, 9, 13], "{html}");

        let emitted = emitted_block_lines(&html);
        assert!(
            emitted.windows(2).all(|pair| pair[0] <= pair[1]),
            "data-mbr-line values follow document order: {emitted:?}"
        );

        let recorded = recorded_block_lines(md);
        assert!(
            recorded.windows(2).all(|pair| pair[0].0 < pair[1].0),
            "BlockLines records must be strictly ascending by event index: {recorded:?}"
        );
    }

    #[test]
    fn block_lines_disabled_records_nothing() {
        let md = "# H\n\nPara.\n\n- item\n\n> quote\n";
        let mut block_lines = BlockLines::disabled();
        let _ = collect_events_and_headings(
            md,
            TaskMarkup::Render,
            &mut TextLines::disabled(),
            &mut block_lines,
            crate::raw_html::RawHtmlPolicy::Passthrough,
        );
        assert!(block_lines.into_entries().is_empty());
    }

    /// Both pass-1 rewrites pop a *recorded* `Start(Tag::Paragraph)` and put
    /// something else in its slot. Without the truncation in `pop_event`, the
    /// remark-hint case re-records the vacated slot and trips
    /// `BlockLines::record`'s strictly-ascending assertion, while the rule-attrs
    /// case leaves a record addressing whatever later refills the slot.
    #[test]
    fn pop_event_truncates_block_lines() {
        // Rule-attrs: `--- {#intro}` reaches pass 1 as a paragraph and leaves as
        // an `Event::Rule`, which is not a recorded block at all.
        let (events, recorded) = pass_one("Before.\n\n--- {#intro}\n\nAfter.\n");
        assert!(
            events.iter().any(|e| matches!(e, Event::Rule)),
            "the rewrite really did fire"
        );
        assert_eq!(
            recorded.iter().map(|(_, l)| *l).collect::<Vec<_>>(),
            vec![1, 5],
            "only the two real paragraphs; the rule is not a recorded block: \
             {recorded:?}"
        );
        for (at, _) in &recorded {
            assert!(
                matches!(events[*at as usize], Event::Start(Tag::Paragraph)),
                "record {at} must still address a paragraph, not {:?}",
                events[*at as usize]
            );
        }

        // Remark hints: `!> tip` swaps the `Start(Paragraph)` for a
        // `Start(BlockQuote)` — another *recorded* block, reusing the same slot.
        // This is the case that would trip the ascending assertion.
        let (events, recorded) = pass_one("Intro.\n\n!> a tip\n\nAfter.\n");
        assert!(
            events
                .iter()
                .any(|e| matches!(e, Event::Start(Tag::BlockQuote(Some(_))))),
            "the rewrite really did fire"
        );
        assert_eq!(
            recorded.iter().map(|(_, l)| *l).collect::<Vec<_>>(),
            vec![1, 3, 3, 5],
            "intro paragraph, the hint's blockquote and its paragraph, after: \
             {recorded:?}"
        );
        for (at, _) in &recorded {
            assert!(
                is_review_block_start(&events[*at as usize]),
                "record {at} must address a block start, not {:?}",
                events[*at as usize]
            );
        }
    }

    /// The shape the remap was built for. `mark_incomplete_blocks` inserts a
    /// wash span behind already-emitted events, which shifts every output index
    /// recorded after the insert point.
    ///
    /// # Why this fixture
    ///
    /// A fenced code block in a **tight** list item is the one shape where a
    /// complete nested block sits between the frame's `Start` and its own first
    /// text: the item's first text arrives after `End(CodeBlock)`, with the item
    /// frame still text-less. The insert used to land at `start_idx + 1`, in
    /// front of the `<pre>` (wrapping it, and needing `shift_from` to keep the
    /// `<pre>`'s record). It now lands after `</pre>`, so the span covers only
    /// the item's own text and the `<pre>` keeps its line with nothing to shift.
    /// (A nested **list** cannot produce the shape: `- - inner` + an indented
    /// line makes the second line a lazy continuation of the inner item.)
    #[tokio::test]
    async fn block_lines_survive_pass_three_insertion() {
        let md = concat!(
            "- ```\n",           // 1  item + code fence open
            "  code\n",          // 2
            "  ```\n",           // 3
            "  TODO after\n\n",  // 4  the item's own first text
            "Later paragraph\n", // 6
        );
        let html = render_review(md, true).await;

        assert!(
            html.contains(INCOMPLETE_SPAN_PREFIX),
            "the insertion really did happen: {html}"
        );
        let pre_end = html.find("</pre>").expect("code block rendered");
        assert!(
            html.find(INCOMPLETE_SPAN_PREFIX)
                .is_some_and(|at| at > pre_end),
            "the wash opens after the code block, not around it: {html}"
        );
        // Recorded before the insert. Had the span gone in front of it, the
        // record would need the `+1` or it would address the span — an
        // `Event::Html`, which no writer arm asks for a line.
        assert_eq!(
            block_line_of_tag(&html, "<pre"),
            Some(1),
            "the code block opens on line 1: {html}"
        );
        assert_eq!(
            block_line_of_tag(&html, "<li"),
            Some(1),
            "the list item opens on line 1: {html}"
        );
        // Recorded after the insert, so it is right either way; it is here to
        // show `shift_from` does not over-correct.
        assert_eq!(
            block_line_of(&html, "Later paragraph"),
            Some(6),
            "the later paragraph is on line 6: {html}"
        );
    }

    /// The inner HTML of every incomplete-marker wash in `html`, outermost
    /// first, matching each opening `<span` to its `</span>` by depth.
    pub(super) fn wash_bodies(html: &str) -> Vec<&str> {
        html.match_indices(INCOMPLETE_SPAN_PREFIX)
            .map(|(at, _)| {
                let body_at = at + html[at..].find('>').expect("a closed tag") + 1;
                let mut depth = 1usize;
                let mut cursor = body_at;
                loop {
                    let rest = &html[cursor..];
                    let open = rest.find("<span");
                    let close = rest.find("</span>").expect("an unclosed wash span");
                    match open {
                        Some(o) if o < close => {
                            depth += 1;
                            cursor += o + "<span".len();
                        }
                        _ => {
                            depth -= 1;
                            if depth == 0 {
                                return &html[body_at..cursor + close];
                            }
                            cursor += close + "</span>".len();
                        }
                    }
                }
            })
            .collect()
    }

    /// Block-level tags a `<span>` may not contain.
    const BLOCK_TAGS: &[&str] = &[
        "<ul",
        "<ol",
        "<li",
        "<pre",
        "<blockquote",
        "<table",
        "<p>",
        "<p ",
        "<div",
        "<hr",
        "<h1",
        "<h2",
        "<h3",
        "<h4",
        "<h5",
        "<h6",
        "<dl",
        "<section",
    ];

    /// Whether `html`'s elements nest properly: every close tag closes the most
    /// recently opened element. Void elements are skipped.
    pub(super) fn is_well_nested(html: &str) -> bool {
        const VOID: &[&str] = &["input", "br", "hr", "img", "meta", "source", "wbr", "col"];
        let mut stack: Vec<&str> = Vec::new();
        let mut rest = html;
        while let Some(at) = rest.find('<') {
            let tag_end = match rest[at..].find('>') {
                Some(end) => at + end,
                None => return false,
            };
            let tag = &rest[at + 1..tag_end];
            rest = &rest[tag_end + 1..];
            if tag.starts_with('!') || tag.ends_with('/') {
                continue;
            }
            if let Some(name) = tag.strip_prefix('/') {
                if stack.pop() != Some(name.trim()) {
                    return false;
                }
                continue;
            }
            let name = tag.split([' ', '\n', '\t']).next().unwrap_or_default();
            if !VOID.contains(&name) {
                stack.push(name);
            }
        }
        stack.is_empty()
    }

    /// The wash on a list item covers only the item's own inline content and
    /// closes before any nested block (#bug: `<ul>` inside an inline `<span>`
    /// painted a stray wash around the nested list). Also checks that every
    /// `data-mbr-line` is what the render without highlighting gives, and that
    /// each anchor still names its marker's line.
    #[tokio::test]
    async fn wash_closes_before_a_nested_block() {
        struct Case {
            name: &'static str,
            md: &'static str,
            /// Each wash's inner HTML, in document order (anchors stripped).
            washes: &'static [&'static str],
            anchors: &'static [u32],
        }
        let cases = [
            Case {
                name: "tight item over a nested list (the kanban card)",
                md: concat!(
                    "* TODO: card title marker\n",
                    "  * first content line\n",
                    "  * [ ] a task\n",
                    "* Normal card\n",
                    "  * TODO: content marker\n",
                ),
                washes: &["TODO: card title marker", "TODO: content marker"],
                anchors: &[1, 5],
            },
            Case {
                name: "tight item over a fenced code block",
                md: "- TODO: fix\n  ```\n  TODO in code\n  ```\n",
                washes: &["TODO: fix"],
                anchors: &[1],
            },
            Case {
                name: "tight item over a blockquote",
                md: "- TODO: quote\n  > quoted\n",
                washes: &["TODO: quote"],
                anchors: &[1],
            },
            Case {
                name: "loose item",
                md: "- TODO: loose\n\n  - nested\n",
                washes: &["TODO: loose"],
                anchors: &[1],
            },
            Case {
                name: "marker only in the nested item",
                md: "- parent\n  - TODO: child\n",
                washes: &["TODO: child"],
                anchors: &[2],
            },
            Case {
                name: "marker at two levels",
                md: "- TODO: one\n  - TODO: two\n    - three\n",
                washes: &["TODO: one", "TODO: two"],
                anchors: &[1, 2],
            },
            Case {
                name: "inline markup before the marker",
                md: "- **TODO** bold\n  - child\n",
                washes: &["<strong>TODO</strong> bold"],
                anchors: &[1],
            },
        ];
        for case in cases {
            let html = render_review(case.md, true).await;
            let bodies: Vec<String> = wash_bodies(&html)
                .into_iter()
                .map(without_marker_ids)
                .collect();
            assert_eq!(bodies, case.washes, "{}: {html}", case.name);
            assert!(is_well_nested(&html), "{}: badly nested: {html}", case.name);
            assert_eq!(
                marker_anchor_lines(&html),
                case.anchors,
                "{}: {html}",
                case.name
            );
            assert_eq!(
                emitted_block_lines(&html),
                emitted_block_lines(&render_review(case.md, false).await),
                "{}: data-mbr-line must not move: {html}",
                case.name
            );
        }
    }

    /// A task item's wash keeps its checkbox (the historical whole-item wash)
    /// and still stops at the nested list.
    #[tokio::test]
    async fn task_item_wash_stops_at_its_children() {
        let md = "* [ ] TODO: x\n  * child\n";
        let html = render_review(md, true).await;
        let bodies = wash_bodies(&html);
        assert_eq!(bodies.len(), 1, "{html}");
        assert!(bodies[0].contains("TODO: x"), "{html}");
        assert!(
            !BLOCK_TAGS.iter().any(|tag| bodies[0].contains(tag)),
            "{html}"
        );
        assert!(is_well_nested(&html), "{html}");
        assert!(
            html.contains("<li data-mbr-line=\"2\">child</li>"),
            "{html}"
        );
    }

    /// The other, far commoner pass-3 shape: `push_marked_text` turns one text
    /// run into three events. Those are pushes, not inserts, so nothing needs
    /// shifting — but the remap has to key off `output.len()` for that to hold.
    #[tokio::test]
    async fn block_lines_survive_pass_three_span_pushes() {
        let md = concat!(
            "Alpha with a TK mid-run and another TK too.\n\n", // 1
            "Beta with a FIXME mid-run.\n\n",                  // 3
            "# Gamma has an XXX in it\n\n",                    // 5
            "Delta is plain.\n",                               // 7
        );
        let html = render_review(md, true).await;
        assert_eq!(
            emitted_block_lines(&html),
            vec![1, 3, 5, 7],
            "one attribute per block, at its true line: {html}"
        );
        assert_eq!(block_line_of(&html, "Delta is plain."), Some(7), "{html}");
    }

    /// `--no-review` with editing on: the flashcard writer still needs every
    /// term's line, and nothing else may be numbered. The fixture has every
    /// other recorded block kind, a ```` ```chat ```` block (whose container
    /// carries a line of its own under [`ReviewLines::Emit`]) and markers in a
    /// definition and an item, so pass 3's remap runs over a terms-only table.
    #[tokio::test]
    async fn terms_only_numbers_definition_terms_and_nothing_else() {
        let md = concat!(
            "# Heading\n\n",         // 1
            "A paragraph.\n\n",      // 3
            "- TODO an item\n\n",    // 5
            "> a quote\n\n",         // 7
            "First term\n",          // 9
            ": TODO first answer\n", // 10
            "\n",                    // 11
            "Loose term\n\n",        // 12
            ": loose answer\n\n",    // 14
            "```chat\n",             // 16
            "{{Alice|Chat term\n",   // 17
            ": chat answer\n",       // 18
            "|}}\n",                 // 19
            "```\n\n",               // 20
            "```\ncode\n```\n",      // 22
        );
        for mark_incomplete in [false, true] {
            let html = render_review_with(md, mark_incomplete, ReviewLines::TermsOnly).await;
            assert_eq!(block_lines_on(&html, "<dt"), vec![9, 12, 17], "{html}");
            assert_eq!(
                emitted_block_lines(&html),
                vec![9, 12, 17],
                "terms only, mark_incomplete={mark_incomplete}: {html}"
            );
            if mark_incomplete {
                assert!(html.contains(INCOMPLETE_SPAN_PREFIX), "{html}");
            }
        }
    }

    /// A terms-only render of a page with no definition list is the
    /// feature-off render, byte for byte; with one, it differs only by the
    /// terms' attributes.
    #[tokio::test]
    async fn terms_only_differs_from_omit_only_on_terms() {
        let plain = "# H\n\nA TODO paragraph.\n\n- item\n";
        assert_eq!(
            render_review_with(plain, true, ReviewLines::TermsOnly).await,
            render_review_with(plain, true, ReviewLines::Omit).await,
        );

        let deck = "Term\n: answer\n\nOther\n: TODO other answer\n";
        let terms = render_review_with(deck, true, ReviewLines::TermsOnly).await;
        let omit = render_review_with(deck, true, ReviewLines::Omit).await;
        assert_eq!(
            terms
                .replace(" data-mbr-line=\"1\"", "")
                .replace(" data-mbr-line=\"4\"", ""),
            omit,
        );
    }

    #[test]
    fn review_lines_for_server_modes() {
        assert_eq!(ReviewLines::for_server(true, false), ReviewLines::Emit);
        assert_eq!(ReviewLines::for_server(true, true), ReviewLines::Emit);
        assert_eq!(ReviewLines::for_server(false, true), ReviewLines::TermsOnly);
        assert_eq!(ReviewLines::for_server(false, false), ReviewLines::Omit);
    }

    /// Regression: a remark-hint alert took its block lines from the hint
    /// `Text` event's line, which is computed only when `TextLines` records —
    /// so with `--no-mark-incomplete` and review on, both the alert's
    /// `<blockquote>` and its `<p>` lost `data-mbr-line` and review notes could
    /// not anchor inside tips, warnings or cautions. The two gates must stay
    /// independent: the output is the same whether markers are on or off.
    #[tokio::test]
    async fn remark_hint_lines_survive_no_mark_incomplete() {
        for (prefix, class) in [
            ("!>", "markdown-alert-tip"),
            ("?>", "markdown-alert-warning"),
            ("x>", "markdown-alert-caution"),
        ] {
            let md = format!("Intro.\n\n{prefix} an alert here\n\nAfter.\n");
            let review = ReviewLines::for_server(true, false);
            let off = render_review_with(&md, false, review).await;
            let on = render_review_with(&md, true, review).await;
            let expected = format!(
                r#"<blockquote class="{class}" data-mbr-line="3">
<p data-mbr-line="3">"#
            );
            assert!(
                off.contains(&expected),
                "{prefix} with markers off: expected {expected} in {off}"
            );
            assert!(
                on.contains(&expected),
                "{prefix} with markers on: expected {expected} in {on}"
            );
            assert_eq!(emitted_block_lines(&off), vec![1, 3, 3, 5], "{off}");
            assert_eq!(off, on, "markers must not change review numbering");
        }
    }

    /// The hint fix reads the replaced paragraph's record, and a terms-only
    /// table never records a paragraph — so the alert stays unnumbered there,
    /// in either marker mode, exactly like the `Omit` render.
    #[tokio::test]
    async fn remark_hint_terms_only_numbers_nothing() {
        let md = "Intro.\n\n!> a tip\n\nTerm\n: answer\n";
        for mark_incomplete in [false, true] {
            let terms = render_review_with(md, mark_incomplete, ReviewLines::TermsOnly).await;
            let omit = render_review_with(md, mark_incomplete, ReviewLines::Omit).await;
            assert_eq!(emitted_block_lines(&terms), vec![5], "{terms}");
            assert_eq!(terms.replace(" data-mbr-line=\"5\"", ""), omit);
        }
    }

    /// With the feature off the writer must produce exactly the bytes it
    /// produced before `data-mbr-line` existed.
    #[tokio::test]
    async fn review_off_is_byte_identical() {
        let md = concat!(
            "---\ntitle: Fixture\n---\n\n",
            "# Heading {#custom}\n\n",
            "A paragraph with *emphasis*, `code` and a [link](other.md).\n\n",
            "> A quote\n>\n> with two paragraphs.\n\n",
            "- one\n- two\n  - nested\n\n",
            "1. first\n2. second\n\n",
            "- [ ] a task @due(2026-08-05)\n\n",
            "```rust\nfn main() {}\n```\n\n",
            "```mermaid\ngraph TD\n```\n\n",
            "    indented code\n\n",
            "| A | B |\n|---|---|\n| 1 | 2 |\n\n",
            "![alt with *markup*](img.png)\n\n",
            "--- {#sec .highlight}\n\n",
            "!> a tip\n\n",
            "Term\n: Definition\n\n",
            "Final paragraph.\n",
        );
        let with = render_review(md, false).await;
        let without = {
            let mut file = NamedTempFile::new().unwrap();
            file.write_all(md.as_bytes()).unwrap();
            let path = file.path().to_path_buf();
            let root = path.parent().unwrap().to_path_buf();
            render(
                path,
                &root,
                0,
                LinkTransformConfig {
                    markdown_extensions: vec!["md".to_string()],
                    index_file: "index.md".to_string(),
                    is_index_file: false,
                    url_depth: None,
                    current_page_url: String::new(),
                    directory_url_probe: None,
                    outside_links: None,
                },
                false,
                false,
                HashSet::new(),
                ReviewLines::Omit,
                false,
                &[],
                None,
            )
            .await
            .unwrap()
            .html
        };

        assert!(
            with.contains("data-mbr-line="),
            "the Emit render really did emit some: {with}"
        );
        let stripped = strip_block_line_attrs(&with);
        assert_eq!(
            stripped, without,
            "stripping the attribute must recover the Omit output exactly"
        );
    }

    /// Removes every ` data-mbr-line="N"` occurrence, the regex-free equivalent
    /// of `/ data-mbr-line="\d+"/g`.
    fn strip_block_line_attrs(html: &str) -> String {
        const ATTR: &str = " data-mbr-line=\"";
        let mut out = String::with_capacity(html.len());
        let mut rest = html;
        while let Some(at) = rest.find(ATTR) {
            out.push_str(&rest[..at]);
            let after = &rest[at + ATTR.len()..];
            let end = after.find('"').expect("unterminated data-mbr-line");
            assert!(
                after[..end].chars().all(|c| c.is_ascii_digit()),
                "data-mbr-line must hold digits only, got {:?}",
                &after[..end]
            );
            rest = &after[end + 1..];
        }
        out.push_str(rest);
        out
    }

    /// The two entry points duplicate the whole pipeline, so they have to be
    /// shown to agree rather than assumed to — as with marker anchors.
    #[tokio::test]
    async fn sync_and_async_agree_with_review_on() {
        let md = concat!(
            "---\ntitle: T\n---\n\n",
            "# TODO heading\n\n",
            "Prose with a TK in the middle.\n\n",
            "- [ ] TODO: a task\n",
            "- - inner\n  TODO outer\n\n",
            "> quoted TK\n\n",
            "```\nTK in code\n```\n\n",
            "| A | B |\n|---|---|\n| TK a | TK b |\n",
        );
        let mut file = NamedTempFile::new().unwrap();
        file.write_all(md.as_bytes()).unwrap();
        let path = file.path().to_path_buf();
        let root = path.parent().unwrap().to_path_buf();
        let config = LinkTransformConfig {
            markdown_extensions: vec!["md".to_string()],
            index_file: "index.md".to_string(),
            is_index_file: false,
            url_depth: None,
            current_page_url: String::new(),
            directory_url_probe: None,
            outside_links: None,
        };
        let markers: Vec<String> = DEFAULT_MARKERS.iter().map(|m| m.to_string()).collect();

        let async_html = render(
            path.clone(),
            &root,
            0,
            config.clone(),
            false,
            false,
            HashSet::new(),
            ReviewLines::Emit,
            true,
            &markers,
            None,
        )
        .await
        .unwrap()
        .html;
        let sync_html = render_sync(
            path,
            &root,
            0,
            config,
            None,
            false,
            false,
            HashSet::new(),
            ReviewLines::Emit,
            true,
            &markers,
            None,
        )
        .unwrap()
        .html;

        assert_eq!(async_html, sync_html);
        assert!(
            !emitted_block_lines(&async_html).is_empty(),
            "the fixture really does carry attributes: {async_html}"
        );
    }

    #[tokio::test]
    async fn every_emitted_line_is_in_range() {
        let md = concat!(
            "---\ntitle: T\n---\n\n",
            "# Heading\n\n",
            "Paragraph one.\n\n",
            "> quote\n\n",
            "- item\n- item two\n\n",
            "```\ncode\n```\n\n",
            "| A |\n|---|\n| b |\n\n",
            "Last paragraph.\n",
        );
        let line_count = md.lines().count() as u32;
        let html = render_review(md, true).await;
        let emitted = emitted_block_lines(&html);
        assert!(!emitted.is_empty(), "{html}");
        for line in emitted {
            assert!(
                (1..=line_count).contains(&line),
                "line {line} outside 1..={line_count}: {html}"
            );
        }
    }

    // --- ```chat blocks ---

    /// The part of `html` from the chat block to the `## After` heading.
    fn chat_part(html: &str) -> &str {
        let start = html
            .find("<div class=\"mbr-chat\"")
            .unwrap_or_else(|| panic!("no chat block in: {html}"));
        let end = html
            .find("After</h2>")
            .and_then(|at| html[..at].rfind("<h2"))
            .unwrap_or(html.len());
        &html[start..end]
    }

    const CHAT_PAGE: &str = concat!(
        "# Page\n",                                              // 1
        "\n",                                                    // 2
        "```chat\n",                                             // 3
        "> Bob\n",                                               // 4
        "Between [bubbles](other.md).\n",                        // 5
        "{{Alice|See [rel](other.md) and [[Other]]|5:42 PM}}\n", // 6
        "{{Bob|first\n",                                         // 7
        "\n",                                                    // 8
        "## Body heading\n",                                     // 9
        "\n",                                                    // 10
        "---\n",                                                 // 11
        "\n",                                                    // 12
        "TODO: later\n",                                         // 13
        "|}}\n",                                                 // 14
        "...\n",                                                 // 15
        "# A note with [a link](other.md)\n",                    // 16
        "```\n",                                                 // 17
        "\n",                                                    // 18
        "## After\n",                                            // 19
    );

    #[tokio::test]
    async fn chat_block_renders_bubbles_with_page_link_transform() {
        let result = render_with_wikilinks(CHAT_PAGE, "/sub/page/", None, None).await;
        let chat = chat_part(&result.html);

        assert!(chat.contains("role=\"log\""), "{chat}");
        assert!(
            chat.contains("mbr-chat-msg mbr-chat-left mbr-chat-c"),
            "Alice is on the left: {chat}"
        );
        assert!(
            chat.contains("mbr-chat-msg mbr-chat-right mbr-chat-c"),
            "Bob is on the right: {chat}"
        );
        assert!(chat.contains("<div class=\"mbr-chat-name\">Alice</div>"));
        assert!(chat.contains("<div class=\"mbr-chat-meta\">5:42 PM</div>"));
        assert!(chat.contains("mbr-chat-delim"));
        assert!(chat.contains("<div class=\"mbr-chat-comment\">"));
        assert!(chat.contains("<div class=\"mbr-chat-md\">"));
        // Every relative link — in a body, in a comment and between bubbles —
        // gets the same trailing-slash transform as the rest of the page.
        assert_eq!(
            chat.matches("href=\"../other/\"").count(),
            3,
            "three relative links transformed: {chat}"
        );
        // A wikilink in a body resolves exactly as one outside the block does.
        let outside = render_with_wikilinks("[[Other]]", "/sub/page/", None, None)
            .await
            .html;
        let href_at = outside.find("href=\"").expect("a link") + "href=\"".len();
        let href = &outside[href_at..href_at + outside[href_at..].find('"').expect("closed")];
        assert!(
            chat.contains(&format!("href=\"{href}\">Other</a>")),
            "expected {href}: {chat}"
        );
        // Not a code block any more.
        assert!(!chat.contains("<pre"), "{chat}");
        assert!(!chat.contains("{{"), "{chat}");
    }

    #[tokio::test]
    async fn chat_body_headings_stay_out_of_the_toc_and_rules_do_not_split_sections() {
        let result = render_with_wikilinks(CHAT_PAGE, "/sub/page/", None, None).await;
        let ids: Vec<&str> = result.headings.iter().map(|h| h.id.as_str()).collect();
        assert_eq!(ids, ["page", "after"], "body heading excluded from TOC");

        let chat = chat_part(&result.html);
        assert!(chat.contains("<h2>Body heading</h2>"), "{chat}");
        assert!(chat.contains("<hr />"), "{chat}");
        assert!(
            !chat.contains("<section") && !chat.contains("</section>"),
            "a body rule must not split sections inside the bubble: {chat}"
        );
    }

    /// Footnotes are off inside a chat block: every body is parsed on its own,
    /// so a `[^1]` there duplicated the ids of the page's own `[^1]`.
    #[tokio::test]
    async fn chat_bodies_do_not_emit_footnotes() {
        let md = concat!(
            "Page note[^1].\n\n",
            "[^1]: The page's footnote.\n\n",
            "```chat\n",
            "{{A|One[^1]\n\n[^1]: in a bubble|}}\n",
            "{{B|Two[^1]\n\n[^1]: in another|}}\n",
            "```\n",
        );
        let html = render_markdown(md).await;
        let chat = chat_part(&html);
        assert!(!chat.contains("footnote"), "{chat}");
        assert!(chat.contains("One[^1]"), "{chat}");
        // The page's own footnote still renders, once.
        assert!(html.contains("footnote."), "{html}");
        assert_eq!(html.matches("id=\"1\"").count(), 1, "{html}");
        assert_eq!(html.matches("href=\"#1\"").count(), 1, "{html}");
    }

    #[tokio::test]
    async fn chat_body_rule_does_not_shift_section_attrs() {
        let md = "```chat\n{{A|x\n\n---\n\ny|}}\n```\n\n--- {#after .tail}\n\nTail\n";
        let html = render_markdown(md).await;
        assert!(
            html.contains("<section id=\"after\" class=\"tail\">"),
            "the attrs of the first real rule land on its section: {html}"
        );
    }

    #[tokio::test]
    async fn chat_bodies_carry_their_real_source_lines() {
        let html = render_review(CHAT_PAGE, true).await;
        let chat = chat_part(&html);
        assert_eq!(block_line_of_tag(chat, "<div class=\"mbr-chat\""), Some(3));
        assert_eq!(block_line_of(chat, "Between "), Some(5));
        assert_eq!(block_line_of(chat, "See "), Some(6));
        assert_eq!(block_line_of_tag(chat, "<h2"), Some(9));
        assert_eq!(block_line_of(chat, "A note with"), Some(16));
        assert!(
            chat.contains("id=\"mbr-marker-13\""),
            "the TODO in the body anchors to its own line: {chat}"
        );
        // And nothing after the block is thrown off.
        assert_eq!(block_line_of(&html, ">After<"), Some(19));
    }

    #[tokio::test]
    async fn chat_block_inside_a_list_item_keeps_lines() {
        let md = concat!(
            "- item\n",       // 1
            "  ```chat\n",    // 2
            "  {{A|one|}}\n", // 3
            "  {{B|two|}}\n", // 4
            "  ```\n",        // 5
        );
        let html = render_review(md, false).await;
        assert_eq!(block_line_of(&html, "two"), Some(4), "{html}");
    }

    #[tokio::test]
    async fn chat_block_links_are_outbound_links() {
        let result = render_with_wikilinks(CHAT_PAGE, "/sub/page/", None, None).await;
        assert!(
            result
                .outbound_links
                .iter()
                .any(|link| link.to.contains("other")),
            "{:?}",
            result.outbound_links
        );
    }

    /// Regression: pulldown-cmark hands an email autolink (`<a@b.com>`) over
    /// with no scheme (`LinkType::Email`, `dest_url` = the bare address; the
    /// writer adds `mailto:`). Run through `transform_link` it was taken for a
    /// relative file and got `../` on every non-index page, producing
    /// `mailto:../someone@gmail.com`, and was recorded as an internal link.
    #[tokio::test]
    async fn email_autolink_is_not_rewritten_on_non_index_pages() {
        // Server mode, non-index page; then a static build at depth 2.
        for url_depth in [None, Some(2)] {
            let result =
                render_with_wikilinks("Mail <someone@gmail.com>.\n", "/sub/page/", url_depth, None)
                    .await;
            assert!(
                result
                    .html
                    .contains(r#"<a href="mailto:someone@gmail.com">someone@gmail.com</a>"#),
                "{url_depth:?}: {}",
                result.html
            );
            assert!(
                !result.html.contains("mailto:."),
                "{url_depth:?}: {}",
                result.html
            );
            let [link] = result.outbound_links.as_slice() else {
                panic!("{url_depth:?}: {:?}", result.outbound_links);
            };
            assert_eq!(link.to, "mailto:someone@gmail.com", "{url_depth:?}");
            assert!(!link.internal, "{url_depth:?}: {link:?}");
        }
    }

    #[tokio::test]
    async fn non_chat_fences_are_untouched() {
        for info in ["chat-old", "rust", ""] {
            let md = format!("```{info}\n{{{{A|b|c}}}}\n```\n");
            let html = render_markdown(&md).await;
            assert!(!html.contains("mbr-chat"), "{info}: {html}");
            assert!(html.contains("{{A|b|c}}"), "{info}: {html}");
        }
    }

    #[tokio::test]
    async fn chat_header_and_subtext_are_escaped() {
        let html = render_markdown("```chat\n{{<img src=x onerror=alert(1)>|hi|<b>}}\n```\n").await;
        assert!(!html.contains("<img src=x"), "{html}");
        assert!(html.contains("&lt;img src=x"), "{html}");
        assert!(html.contains("&lt;b&gt;"), "{html}");
    }

    // ---- reading through a vault --------------------------------------------

    fn mem_vault() -> std::sync::Arc<crate::vault::MemVault> {
        std::sync::Arc::new(
            crate::vault::MemVault::new()
                .with_file(
                    "docs/page.md",
                    "---\ntitle: Vault Page\n---\n\n# Hello\n\nSee [other](other.md).\n",
                )
                .with_file("docs/other.md", "# Other\n"),
        )
    }

    fn key(vault: &crate::vault::MemVault, rel: &str) -> PathBuf {
        use crate::vault::Vault;
        vault.key(&crate::vault::VaultPath::new(rel).unwrap())
    }

    /// The sync render reads through the vault (no filesystem behind it) and
    /// produces the same page the text alone would.
    #[test]
    fn render_sync_from_vault_matches_render_str() {
        let vault = mem_vault();
        let file = key(&vault, "docs/page.md");
        let root = PathBuf::from(crate::vault::MemVault::DEFAULT_ROOT);
        let from_vault = render_sync_from_vault(
            vault.as_ref(),
            file.clone(),
            &root,
            0,
            LinkTransformConfig::default(),
            None,
            false,
            false,
            HashSet::new(),
            ReviewLines::Omit,
            false,
            &[],
            None,
            crate::raw_html::RawHtmlPolicy::Passthrough,
            &crate::fences::FenceRules::NONE,
        )
        .expect("render through the vault");
        let source = String::from_utf8(vault.contents("docs/page.md").unwrap()).unwrap();
        let from_text = render_str(
            &source,
            &file,
            RenderOptions {
                root_path: &root,
                oembed_timeout_ms: 0,
                link_transform_config: LinkTransformConfig::default(),
                oembed_cache: None,
                server_mode: false,
                transcode_enabled: false,
                valid_tag_sources: HashSet::new(),
                review: ReviewLines::Omit,
                mark_incomplete: false,
                incomplete_markers: &[],
                wikilink_index: None,
                math_fences: true,
                data_fences: true,
                raw_html: crate::raw_html::RawHtmlPolicy::Passthrough,
                fences: crate::fences::FenceRules::NONE,
            },
        )
        .unwrap();
        assert_eq!(from_vault.html, from_text.html);
        assert!(from_vault.html.contains("Hello"));
    }

    #[tokio::test]
    async fn render_from_vault_with_cache_reads_through_the_vault() {
        let vault = mem_vault();
        let root = PathBuf::from(crate::vault::MemVault::DEFAULT_ROOT);
        let rendered = render_from_vault_with_cache(
            vault.clone(),
            key(&vault, "docs/page.md"),
            &root,
            0,
            LinkTransformConfig::default(),
            None,
            true,
            false,
            HashSet::new(),
            ReviewLines::Omit,
            false,
            &[],
            None,
        )
        .await
        .expect("render");
        assert!(rendered.html.contains("Hello"), "{}", rendered.html);
        assert_eq!(
            rendered.frontmatter.get("title").and_then(|v| v.as_str()),
            Some("Vault Page")
        );

        // A missing file is a `ReadFailed` naming the key, still `NotFound`.
        let missing = key(&vault, "docs/missing.md");
        let err = render_from_vault_with_cache(
            vault.clone(),
            missing.clone(),
            &root,
            0,
            LinkTransformConfig::default(),
            None,
            true,
            false,
            HashSet::new(),
            ReviewLines::Omit,
            false,
            &[],
            None,
        )
        .await
        .expect_err("missing file");
        match err {
            MarkdownError::ReadFailed { path, source } => {
                assert_eq!(path, missing);
                assert_eq!(source.kind(), std::io::ErrorKind::NotFound);
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn extract_outbound_links_from_vault_matches_the_text() {
        let vault = mem_vault();
        let file = key(&vault, "docs/page.md");
        let root = PathBuf::from(crate::vault::MemVault::DEFAULT_ROOT);
        let links = extract_outbound_links_from_vault(
            vault.as_ref(),
            &file,
            &root,
            LinkTransformConfig::default(),
            true,
            HashSet::new(),
            None,
        )
        .expect("links");
        let targets: Vec<&str> = links.iter().map(|l| l.to.as_str()).collect();
        assert_eq!(targets, vec!["other.md"]);
        // A key outside the vault is refused, not read from disk.
        assert!(
            read_source(vault.as_ref(), Path::new("/etc/hosts")).is_err(),
            "keys outside the vault must not be readable"
        );
    }

    #[test]
    fn frontmatter_links_lead_the_outbound_links_in_both_entry_points() {
        let dir = tempfile::TempDir::new().unwrap();
        let source = concat!(
            "---\n",
            "customer: \"[[Acme|ACME]]\"\n",
            "contract: ./msa.pdf\n",
            "note: \"see [[Acme]]\"\n",
            "---\n",
            "Body [[Acme]] and [x](other.md).\n"
        );
        let file = dir.path().join("inv.md");
        fs::write(&file, source).unwrap();
        let config = LinkTransformConfig {
            current_page_url: "/inv/".to_string(),
            ..LinkTransformConfig::default()
        };
        let rendered = render_sync(
            file.clone(),
            dir.path(),
            0,
            config.clone(),
            None,
            true,
            false,
            HashSet::new(),
            ReviewLines::Omit,
            false,
            &[],
            None,
        )
        .unwrap();
        let summary: Vec<(&str, Option<&crate::link_index::LinkOrigin>)> = rendered
            .outbound_links
            .iter()
            .map(|l| (l.to.as_str(), l.origin.as_ref()))
            .collect();
        let frontmatter = |key: &str| crate::link_index::LinkOrigin::Frontmatter {
            key: key.to_string(),
        };
        // Frontmatter first; the body's `[[Acme]]` names the same target and
        // is deduplicated away; `note` is text.
        assert_eq!(
            summary,
            vec![
                ("Acme", Some(&frontmatter("customer"))),
                ("./msa.pdf", Some(&frontmatter("contract"))),
                ("other.md", None),
            ]
        );
        assert_eq!(rendered.outbound_links[0].text, "ACME");
        assert_eq!(rendered.frontmatter_links.len(), 2);
        assert_eq!(rendered.frontmatter_links[1].target, "/msa.pdf");

        let extracted = extract_outbound_links_from_str(
            source,
            &file,
            dir.path(),
            config,
            true,
            HashSet::new(),
            None,
        );
        assert_eq!(extracted, rendered.outbound_links);
    }
}

#[cfg(test)]
mod proptests {
    use super::*;
    use proptest::prelude::*;

    /// One generated list line: nesting depth (clamped to one more than the
    /// previous line's), whether it starts with a marker, and what follows it.
    fn nested_list_source(lines: &[(usize, bool, u8)], loose: bool) -> String {
        let mut md = String::new();
        let mut previous_depth = 0usize;
        for (n, &(depth, marked, child)) in lines.iter().enumerate() {
            let depth = if n == 0 {
                0
            } else {
                depth.min(previous_depth + 1)
            };
            previous_depth = depth;
            let indent = "  ".repeat(depth);
            let text = if marked { "TODO: item" } else { "item" };
            let task = if child == 4 { "[ ] " } else { "" };
            md.push_str(&format!("{indent}- {task}{text} {n}\n"));
            let inner = format!("{indent}  ");
            match child {
                1 => md.push_str(&format!("{inner}```\n{inner}TODO code\n{inner}```\n")),
                2 => md.push_str(&format!("{inner}> TK quoted\n")),
                3 => md.push_str(&format!("{inner}| A |\n{inner}|---|\n{inner}| TK |\n")),
                _ => {}
            }
            if loose {
                md.push('\n');
            }
        }
        md
    }

    fn render_marked(md: &str, mark_incomplete: bool) -> String {
        let root = Path::new("/nonexistent-mbr-test-root");
        let markers: Vec<String> = ["TK", "TODO", "FIXME", "XXX"]
            .iter()
            .map(|m| m.to_string())
            .collect();
        let options = RenderOptions {
            root_path: root,
            oembed_timeout_ms: 0,
            link_transform_config: crate::link_transform::LinkTransformConfig::default(),
            oembed_cache: None,
            server_mode: true,
            transcode_enabled: false,
            valid_tag_sources: HashSet::new(),
            review: ReviewLines::Emit,
            mark_incomplete,
            incomplete_markers: &markers,
            wikilink_index: None,
            math_fences: true,
            data_fences: true,
            raw_html: crate::raw_html::RawHtmlPolicy::Passthrough,
            fences: crate::fences::FenceRules::NONE,
        };
        render_str(md, &root.join("note.md"), options).unwrap().html
    }

    fn block_line_values(html: &str) -> Vec<&str> {
        const ATTR: &str = "data-mbr-line=\"";
        html.match_indices(ATTR)
            .map(|(at, _)| {
                let rest = &html[at + ATTR.len()..];
                &rest[..rest.find('"').expect("unterminated")]
            })
            .collect()
    }

    proptest! {
        /// For any nested list with markers at any level and block children
        /// (fences, quotes, tables) under any item: no wash wraps a block
        /// element, the page stays well nested, every `data-mbr-line` is what
        /// the render without highlighting gives, and no anchor id repeats.
        #[test]
        fn a_wash_never_wraps_a_block(
            lines in proptest::collection::vec((0usize..4, any::<bool>(), 0u8..5), 1..10),
            loose in any::<bool>(),
        ) {
            let md = nested_list_source(&lines, loose);
            let html = render_marked(&md, true);
            prop_assert!(super::tests::is_well_nested(&html), "badly nested:\n{}\n{}", md, html);
            for body in super::tests::wash_bodies(&html) {
                for tag in ["<ul", "<ol", "<li", "<pre", "<blockquote", "<table", "<p>", "<p ", "<div"] {
                    prop_assert!(!body.contains(tag), "{} in a wash:\n{}\n{}", tag, md, html);
                }
            }
            let plain = render_marked(&md, false);
            prop_assert_eq!(block_line_values(&html), block_line_values(&plain), "{}", md);
            let ids: Vec<&str> = html.match_indices("id=\"mbr-marker-").map(|(at, _)| {
                let rest = &html[at..];
                &rest[..rest[4..].find('"').expect("unterminated") + 5]
            }).collect();
            let unique: HashSet<&&str> = ids.iter().collect();
            prop_assert_eq!(unique.len(), ids.len(), "{}", html);
        }
    }

    proptest! {
        /// A `---`-delimited block anywhere below the top never changes the
        /// frontmatter, never reports a frontmatter error, and never hides
        /// its own lines — in the render and in the repository scan alike.
        #[test]
        fn a_mid_body_block_never_touches_the_frontmatter(
            key in "[a-z]{1,6}",
            value in "[a-z*&!|> ]{0,8}",
            blank_before in any::<bool>(),
        ) {
            let base = "---\ntitle: T\nauthor: A\n---\n\n# H\n";
            let gap = if blank_before { "\n" } else { "" };
            let source = format!("{base}{gap}\n---\n{key}: {value}\n---\n");
            let root = Path::new("/nonexistent-mbr-test-root");
            let options = || RenderOptions {
                root_path: root,
                oembed_timeout_ms: 0,
                link_transform_config: crate::link_transform::LinkTransformConfig::default(),
                oembed_cache: None,
                server_mode: false,
                transcode_enabled: false,
                valid_tag_sources: HashSet::new(),
                review: ReviewLines::Omit,
                mark_incomplete: false,
                incomplete_markers: &[],
                wikilink_index: None,
                math_fences: true,
                data_fences: true,
                raw_html: crate::raw_html::RawHtmlPolicy::Passthrough,
                fences: crate::fences::FenceRules::NONE,
            };
            let file = root.join("note.md");
            let before = render_str(base, &file, options()).unwrap();
            let after = render_str(&source, &file, options()).unwrap();
            prop_assert_eq!(&after.frontmatter, &before.frontmatter);
            prop_assert_eq!(after.frontmatter_error, None);
            prop_assert!(after.html.contains(key.as_str()), "{}", after.html);
            let scanned = extract_metadata_from_bytes(&file, source.as_bytes());
            prop_assert_eq!(scanned.metadata, extract_metadata_from_bytes(&file, base.as_bytes()).metadata);
        }
    }

    proptest! {
        /// Anchor ids must be unique for any sequence of heading texts —
        /// duplicates silently break in-page TOC links and permalinks.
        #[test]
        fn anchor_ids_are_always_unique(
            headings in proptest::collection::vec(any::<String>(), 0..30)
        ) {
            let mut anchor_ids = HashMap::new();
            let ids: Vec<String> = headings
                .iter()
                .map(|h| generate_anchor_id(h, &mut anchor_ids))
                .collect();
            let unique: HashSet<&String> = ids.iter().collect();
            prop_assert_eq!(unique.len(), ids.len());
        }
    }

    proptest! {
        /// A section attribute value made of characters that form no inline
        /// markdown reaches the HTML exactly as written — in particular `--`,
        /// `...` and quotes, which smart punctuation would otherwise rewrite.
        #[test]
        fn section_attr_values_reach_html_verbatim(
            double in "[A-Za-z0-9 .,:;#()/%+'-]{0,30}",
            single in "[A-Za-z0-9 .,:;#()/%+\"-]{0,30}",
        ) {
            let md = format!("A\n\n--- {{data-d=\"{double}\" data-s='{single}'}}\n\nB");
            let html = render_str(
                &md,
                Path::new("/nonexistent/deck.md"),
                RenderOptions {
                    root_path: Path::new("/nonexistent"),
                    oembed_timeout_ms: 0,
                    link_transform_config: LinkTransformConfig {
                        markdown_extensions: vec!["md".to_string()],
                        index_file: "index.md".to_string(),
                        is_index_file: false,
                        url_depth: None,
                        current_page_url: String::new(),
                        directory_url_probe: None,
                        outside_links: None,
                    },
                    oembed_cache: None,
                    server_mode: true,
                    transcode_enabled: false,
                    valid_tag_sources: HashSet::new(),
                    review: ReviewLines::Omit,
                    mark_incomplete: false,
                    incomplete_markers: &[],
                    wikilink_index: None,
                    math_fences: true,
                    data_fences: true,
                    raw_html: crate::raw_html::RawHtmlPolicy::Passthrough,
                    fences: crate::fences::FenceRules::NONE,
                },
            )
            .unwrap()
            .html;
            let expected = format!(
                "<section data-d=\"{}\" data-s=\"{}\">",
                double,
                single.replace('"', "&quot;")
            );
            prop_assert!(html.contains(&expected), "expected {expected} in {html}");
        }
    }

    // ---- incomplete-marker invariants ----------------------------------------

    const PROP_MARKERS: &[&str] = &["TK", "TODO", "FIXME", "XXX"];

    /// One markdown line, drawn from the constructs the marker pass has to cope
    /// with: block-initial and mid-line markers, tables (several cells per
    /// source line), code fences, images, inline code, tasks, hints and the
    /// `--- {attrs}` rewrite.
    fn line_fragment() -> impl Strategy<Value = &'static str> {
        prop_oneof![
            Just("TK"),
            Just("TODO: fix this up"),
            Just("plain prose with nothing in it"),
            Just("some TK buried in the middle of a line"),
            Just("two TK on one TK line"),
            Just("- [ ] TK a task"),
            Just("- [-] TODO abandoned"),
            Just("# TODO heading"),
            Just("> TK quoted"),
            Just("| TK a | TK b |"),
            Just("|---|---|"),
            Just("```"),
            Just("![TK](x.png) and TK"),
            Just("`TK` in code and TK outside"),
            Just("[TK](https://example.com/TODO) trailing XXX"),
            Just("--- {#sec}"),
            Just("!> TK hint"),
            Just("FIXME -- with \"smart\" punctuation"),
            Just(""),
        ]
    }

    fn document() -> impl Strategy<Value = String> {
        proptest::collection::vec(line_fragment(), 0..25).prop_map(|lines| {
            let mut doc = lines.join("\n");
            doc.push('\n');
            doc
        })
    }

    /// Runs passes 1 and 3 over `md`, returning the events before and after the
    /// marker pass. Pass 2 is skipped: it is a strict 1:1 map (pinned by
    /// `process_all_events_maps_one_event_to_one_event`), so it cannot change
    /// which slot a text run occupies.
    fn marked_events(md: &str) -> (Vec<Event<'_>>, Vec<Event<'_>>) {
        let owned: Vec<String> = PROP_MARKERS.iter().map(|m| m.to_string()).collect();
        let rule = MarkerRule::new(&owned).expect("a non-empty marker list compiles");
        let mut text_lines = TextLines::recording();
        let (events, _headings, _attrs) = collect_events_and_headings(
            md,
            TaskMarkup::Render,
            &mut text_lines,
            &mut BlockLines::disabled(),
            crate::raw_html::RawHtmlPolicy::Passthrough,
        );
        let marked = mark_incomplete_blocks(
            events.clone(),
            &rule,
            &text_lines,
            &mut BlockLines::disabled(),
        );
        (events, marked)
    }

    fn incomplete_opens(events: &[Event<'_>]) -> usize {
        events
            .iter()
            .filter(|event| {
                matches!(event, Event::Html(html) if html.starts_with("<span class=\"mbr-incomplete\""))
            })
            .count()
    }

    fn span_closes(events: &[Event<'_>]) -> usize {
        events
            .iter()
            .filter(|event| matches!(event, Event::Html(html) if html.as_ref() == INCOMPLETE_SPAN_CLOSE))
            .count()
    }

    proptest! {
        /// Every highlight the pass opens must be closed, whatever the document
        /// does. An unbalanced span leaks the wash over the rest of the page.
        #[test]
        fn marker_spans_are_always_balanced(md in document()) {
            let (before, after) = marked_events(&md);
            let opened = incomplete_opens(&after);
            // Pass 1 emits `</span>` of its own for task text, so only the
            // *growth* in closes belongs to this pass.
            let closed = span_closes(&after) - span_closes(&before);
            prop_assert_eq!(opened, closed);
        }

        /// Duplicate ids are invalid HTML and make `getElementById` pick an
        /// arbitrary element, so every `mbr-` anchor in a document must be
        /// unique — marker anchors and task anchors share one namespace and are
        /// both deep-link targets.
        ///
        /// Author-supplied ids are deliberately out of scope: two `--- {#sec}`
        /// rules really do emit two `<section id="sec">`, which is a
        /// pre-existing property of section attributes and no business of this
        /// pass.
        #[test]
        fn no_duplicate_ids(md in document()) {
            let owned: Vec<String> = PROP_MARKERS.iter().map(|m| m.to_string()).collect();
            let rule = MarkerRule::new(&owned).expect("a non-empty marker list compiles");
            let mut text_lines = TextLines::recording();
            let (events, _headings, section_attrs) =
                collect_events_and_headings(
                &md,
                TaskMarkup::Render,
                &mut text_lines,
                &mut BlockLines::disabled(),
                crate::raw_html::RawHtmlPolicy::Passthrough,
            );
            let marked = mark_incomplete_blocks(events, &rule, &text_lines, &mut BlockLines::disabled());
            let mut html = String::new();
            crate::html::push_html_mbr_with_attrs(&mut html, marked.into_iter(), section_attrs);

            const ATTR: &str = "id=\"mbr-";
            let ids: Vec<&str> = html
                .match_indices(ATTR)
                .map(|(at, _)| {
                    let rest = &html[at + ATTR.len()..];
                    &rest[..rest.find('"').expect("unterminated id")]
                })
                .collect();
            let unique: HashSet<&&str> = ids.iter().collect();
            prop_assert_eq!(unique.len(), ids.len(), "duplicate id in: {}", html);
        }
    }
}
