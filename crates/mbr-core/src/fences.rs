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
//! Both are matched on the fence's language: the first word of its info
//! string, compared exactly. Note types compare trimmed and ignoring ASCII
//! case, so `type: Report` matches `report`.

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
        self.language == language
            && (self.note_types.is_empty()
                || note_type.is_some_and(|note_type| {
                    let note_type = note_type.trim();
                    self.note_types
                        .iter()
                        .any(|wanted| wanted.trim().eq_ignore_ascii_case(note_type))
                }))
    }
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
            inner: Some(Arc::new(Rules { claimed, collapsed })),
        }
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
