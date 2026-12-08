//! Fenced code blocks a host application handles itself, or that render
//! folded away.
//!
//! - **Claimed languages** (`claimed_languages` in config, or
//!   `ServerConfig::claimed_languages`): a fence in one of them renders as
//!   `<pre data-mbr-claimed="LANG"><code class="language-LANG">`, and mbr's
//!   own enhancements leave it alone — no syntax highlighting (which would
//!   otherwise try to load a highlighter for the language), no mermaid, no
//!   display math. An embedding app finds the blocks by the attribute and
//!   replaces or decorates them.
//! - **Collapsed fences** (`[[collapsed_fences]]`): a fence in `language` on
//!   a note whose `type:` is one of `note_types` renders inside
//!   `<details class="mbr-fence-collapsed"><summary>Show query</summary>…
//!   </details>`, closed. Whatever follows the fence is untouched. The
//!   default folds `ledgeline-report` fences on `type: report` notes.
//!
//! - **Collapsed regions** (`[[collapsed_regions]]`): the blocks between two
//!   marker comments, `<!-- START -->` and `<!-- END -->` each alone on its
//!   line, on a note whose `type:` is one of `note_types`, render inside
//!   `<details class="mbr-region-collapsed"><summary>Show data</summary>…
//!   </details>`, closed. The default folds
//!   `ledgeline-report:data` … `/ledgeline-report:data` on `type: report`
//!   notes. A marker without its partner, a region inside another of the same
//!   kind, or a pair that does not enclose whole blocks at one level (or
//!   crosses a `---` section break) is left exactly as it renders without the
//!   rule: nothing is ever hidden that is not properly enclosed.
//!
//! Fences are matched on the fence's language: the first word of its info
//! string, compared exactly; markers on the comment's text, trimmed, exactly.
//! Note types compare trimmed and ignoring ASCII case, so `type: Report`
//! matches `report`.

use std::sync::Arc;

use serde::{Deserialize, Serialize};

/// The `<summary>` text of a collapsed fence that names none.
pub const DEFAULT_COLLAPSED_SUMMARY: &str = "Show query";

/// One `[[collapsed_fences]]` entry of the configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CollapsedFence {
    /// The fence language to fold (the first word of the info string).
    pub language: String,
    /// The note `type:` values it applies to. Empty: every note.
    #[serde(default)]
    pub note_types: Vec<String>,
    /// The text of the `<summary>` that opens it. Default:
    /// [`DEFAULT_COLLAPSED_SUMMARY`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
}

impl CollapsedFence {
    /// Whether this entry folds a `language` fence on a note of `note_type`.
    fn applies(&self, language: &str, note_type: Option<&str>) -> bool {
        self.language == language && note_type_matches(&self.note_types, note_type)
    }
}

/// Whether a rule for `note_types` (empty: every note) applies to a note of
/// `note_type`, compared trimmed and ignoring ASCII case.
fn note_type_matches(note_types: &[String], note_type: Option<&str>) -> bool {
    note_types.is_empty()
        || note_type.is_some_and(|note_type| {
            let note_type = note_type.trim();
            note_types
                .iter()
                .any(|wanted| wanted.trim().eq_ignore_ascii_case(note_type))
        })
}

/// The `<summary>` text of a collapsed region that names none.
pub const DEFAULT_REGION_SUMMARY: &str = "Show data";

/// One `[[collapsed_regions]]` entry of the configuration: the blocks between
/// the comments `<!-- start -->` and `<!-- end -->`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CollapsedRegion {
    /// The text of the opening marker comment (`ledgeline-report:data` for
    /// `<!-- ledgeline-report:data -->`).
    pub start: String,
    /// The text of the closing marker comment.
    pub end: String,
    /// The text of the `<summary>` that opens it. Default:
    /// [`DEFAULT_REGION_SUMMARY`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    /// The note `type:` values it applies to. Empty: every note.
    #[serde(default)]
    pub note_types: Vec<String>,
}

impl CollapsedRegion {
    /// The `<summary>` text.
    pub fn summary_text(&self) -> &str {
        self.summary.as_deref().unwrap_or(DEFAULT_REGION_SUMMARY)
    }
}

/// The default `collapsed_regions`: a Ledgeline report's data table, between
/// `<!-- ledgeline-report:data -->` and `<!-- /ledgeline-report:data -->`,
/// on `type: report` notes.
pub fn default_collapsed_regions() -> Vec<CollapsedRegion> {
    vec![CollapsedRegion {
        start: "ledgeline-report:data".to_string(),
        end: "/ledgeline-report:data".to_string(),
        summary: Some(DEFAULT_REGION_SUMMARY.to_string()),
        note_types: vec!["report".to_string()],
    }]
}

/// The name in a marker comment: an HTML block that is exactly one comment,
/// `<!--`, optional spaces, a name of ASCII letters, digits and `:/_.-`, optional
/// spaces, `-->` (then only whitespace). `None` for anything else.
pub(crate) fn marker_name(html: &str) -> Option<&str> {
    let name = html
        .trim()
        .strip_prefix("<!--")?
        .strip_suffix("-->")?
        .trim_matches([' ', '\t']);
    let valid = !name.is_empty()
        && name.len() <= 128
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"/:_.-".contains(&b))
        && !name.contains("--");
    valid.then_some(name)
}

/// The default `collapsed_fences`: `ledgeline-report` fences on
/// `type: report` notes.
pub fn default_collapsed_fences() -> Vec<CollapsedFence> {
    vec![CollapsedFence {
        language: "ledgeline-report".to_string(),
        note_types: vec!["report".to_string()],
        summary: None,
    }]
}

/// The claimed languages and collapsed fences a render applies. Cheap to
/// clone (one `Arc`); [`FenceRules::NONE`] changes nothing.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FenceRules {
    inner: Option<Arc<Rules>>,
}

#[derive(Debug, PartialEq, Eq)]
struct Rules {
    claimed: Vec<String>,
    collapsed: Vec<CollapsedFence>,
    regions: Vec<CollapsedRegion>,
}

impl FenceRules {
    /// No claimed languages and no collapsed fences: every fence renders as
    /// it always has.
    pub const NONE: Self = Self { inner: None };

    /// Rules for `claimed` languages and `collapsed` fences. Empty language
    /// names are dropped (they could never match a fence that has a
    /// language).
    pub fn new(claimed: &[String], collapsed: &[CollapsedFence]) -> Self {
        let claimed: Vec<String> = claimed
            .iter()
            .map(|language| language.trim())
            .filter(|language| !language.is_empty())
            .map(str::to_string)
            .collect();
        let collapsed: Vec<CollapsedFence> = collapsed
            .iter()
            .filter(|fence| !fence.language.trim().is_empty())
            .map(|fence| CollapsedFence {
                language: fence.language.trim().to_string(),
                ..fence.clone()
            })
            .collect();
        if claimed.is_empty() && collapsed.is_empty() {
            return Self::NONE;
        }
        Self {
            inner: Some(Arc::new(Rules {
                claimed,
                collapsed,
                regions: Vec::new(),
            })),
        }
    }

    /// These rules plus `regions` (`collapsed_regions`). Entries with an
    /// empty or equal start and end are dropped.
    pub fn with_regions(self, regions: &[CollapsedRegion]) -> Self {
        let regions: Vec<CollapsedRegion> = regions
            .iter()
            .map(|region| CollapsedRegion {
                start: region.start.trim().to_string(),
                end: region.end.trim().to_string(),
                ..region.clone()
            })
            .filter(|region| {
                !region.start.is_empty() && !region.end.is_empty() && region.start != region.end
            })
            .collect();
        if regions.is_empty() {
            return self;
        }
        let (claimed, collapsed) = match self.inner {
            Some(rules) => (rules.claimed.clone(), rules.collapsed.clone()),
            None => (Vec::new(), Vec::new()),
        };
        Self {
            inner: Some(Arc::new(Rules {
                claimed,
                collapsed,
                regions,
            })),
        }
    }

    /// The collapsed regions that apply to a note of `note_type`.
    pub fn regions_for<'r>(
        &'r self,
        note_type: Option<&'r str>,
    ) -> impl Iterator<Item = &'r CollapsedRegion> + 'r {
        self.inner
            .iter()
            .flat_map(|rules| rules.regions.iter())
            .filter(move |region| note_type_matches(&region.note_types, note_type))
    }

    /// Whether a host claimed fences in `language`.
    pub fn is_claimed(&self, language: &str) -> bool {
        self.inner
            .as_ref()
            .is_some_and(|rules| rules.claimed.iter().any(|claimed| claimed == language))
    }

    /// The `<summary>` text when a `language` fence on a note of
    /// `note_type` renders collapsed, or `None` when it renders open. The
    /// first matching entry wins.
    pub fn collapsed_summary(&self, language: &str, note_type: Option<&str>) -> Option<&str> {
        self.inner.as_ref().and_then(|rules| {
            rules
                .collapsed
                .iter()
                .find(|fence| fence.applies(language, note_type))
                .map(|fence| {
                    fence
                        .summary
                        .as_deref()
                        .unwrap_or(DEFAULT_COLLAPSED_SUMMARY)
                })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strings(values: &[&str]) -> Vec<String> {
        values.iter().map(|v| v.to_string()).collect()
    }

    #[test]
    fn marker_names() {
        assert_eq!(
            marker_name("<!-- ledgeline-report:data -->\n"),
            Some("ledgeline-report:data")
        );
        assert_eq!(
            marker_name("<!--/ledgeline-report:data-->"),
            Some("/ledgeline-report:data")
        );
        for html in [
            "<!-- -->",
            "<!-- two words -->",
            "<!-- a --> <b>x</b>",
            "<p><!-- a --></p>",
            "<!-- a -- b -->",
            "<!-- a\nb -->",
            "<!-- <script> -->",
            "<!-- a",
        ] {
            assert_eq!(marker_name(html), None, "{html:?}");
        }
    }

    #[test]
    fn regions_by_note_type() {
        let rules = FenceRules::NONE.with_regions(&default_collapsed_regions());
        assert_ne!(rules, FenceRules::NONE);
        assert_eq!(rules.regions_for(Some("Report")).count(), 1);
        assert_eq!(rules.regions_for(Some("note")).count(), 0);
        assert_eq!(rules.regions_for(None).count(), 0);
        let region = rules.regions_for(Some("report")).next().unwrap();
        assert_eq!(region.summary_text(), "Show data");
        // Claimed languages survive adding regions.
        let both =
            FenceRules::new(&["x".to_string()], &[]).with_regions(&default_collapsed_regions());
        assert!(both.is_claimed("x"));
        // Degenerate entries are dropped.
        let none = FenceRules::NONE.with_regions(&[CollapsedRegion {
            start: "a".into(),
            end: " a ".into(),
            summary: None,
            note_types: vec![],
        }]);
        assert_eq!(none, FenceRules::NONE);
    }

    #[test]
    fn none_changes_nothing() {
        assert!(!FenceRules::NONE.is_claimed("rust"));
        assert_eq!(FenceRules::NONE.collapsed_summary("rust", None), None);
        assert_eq!(FenceRules::new(&[], &[]), FenceRules::NONE);
        assert_eq!(FenceRules::default(), FenceRules::NONE);
    }

    #[test]
    fn claimed_languages_match_exactly() {
        let rules = FenceRules::new(&strings(&["ledgeline-report", " chart ", ""]), &[]);
        assert!(rules.is_claimed("ledgeline-report"));
        assert!(rules.is_claimed("chart"));
        assert!(!rules.is_claimed("ledgeline"));
        assert!(!rules.is_claimed("Ledgeline-Report"));
        assert!(!rules.is_claimed(""));
    }

    #[test]
    fn the_default_folds_ledgeline_report_on_reports_only() {
        let rules = FenceRules::new(&[], &default_collapsed_fences());
        assert_eq!(
            rules.collapsed_summary("ledgeline-report", Some("report")),
            Some("Show query")
        );
        assert_eq!(
            rules.collapsed_summary("ledgeline-report", Some(" Report ")),
            Some("Show query")
        );
        assert_eq!(
            rules.collapsed_summary("ledgeline-report", Some("note")),
            None
        );
        assert_eq!(rules.collapsed_summary("ledgeline-report", None), None);
        assert_eq!(rules.collapsed_summary("rust", Some("report")), None);
    }

    #[test]
    fn no_note_types_folds_on_every_note_and_the_first_entry_wins() {
        let rules = FenceRules::new(
            &[],
            &[
                CollapsedFence {
                    language: "sql".to_string(),
                    note_types: vec![],
                    summary: Some("Show SQL".to_string()),
                },
                CollapsedFence {
                    language: "sql".to_string(),
                    note_types: vec!["report".to_string()],
                    summary: Some("never".to_string()),
                },
            ],
        );
        assert_eq!(rules.collapsed_summary("sql", None), Some("Show SQL"));
        assert_eq!(
            rules.collapsed_summary("sql", Some("report")),
            Some("Show SQL")
        );
    }
}
