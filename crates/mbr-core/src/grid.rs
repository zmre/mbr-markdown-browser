//! Grid layout from frontmatter: a note's sections laid out as a CSS grid.
//!
//! ```yaml
//! ---
//! grid-template: '"summary summary" "income spending" / 1fr 1fr'
//! grid-gap: 1rem 2rem
//! ---
//! ```
//!
//! With a valid `grid-template` (the value of the CSS `grid-template`
//! shorthand) the rendered body is wrapped in
//! `<div class="mbr-grid-container"><div class="mbr-grid" style="--mbr-grid-template: …">`
//! and every top-level `<section>` is a grid item. The named areas of the
//! template go to the sections in the order each name first appears in it;
//! `--- {area=name}` puts the section after that rule in `name` instead (and
//! takes `name` out of the automatic order). A section left over when the
//! names run out is placed automatically. `theme.css` does the layout: it
//! reads the custom properties, stacks the sections in source order below a
//! container width (`@container mbr-grid`), and prints one column.
//!
//! **Validation.** The value becomes part of a `style` attribute, so it is
//! held to the grid grammar: quoted strings of area names and `.`, idents,
//! numbers with units, `/`, `,`, `[line names]`, and the functions
//! `repeat()`, `minmax()`, `fit-content()`, `calc()`, `min()`, `max()`,
//! `clamp()` and `var()`. Anything else — `;`, `url(`, braces, `\`, `!`,
//! comments, `<`, `>`, other functions — refuses the whole value, and the
//! note renders as it would without it (a WARN names the problem).

use std::collections::HashMap;

/// The longest `grid-template` or `grid-gap` value accepted, in bytes.
pub const MAX_GRID_VALUE_BYTES: usize = 2048;

/// Functions a grid value may call.
const ALLOWED_FUNCTIONS: [&str; 8] = [
    "repeat",
    "minmax",
    "fit-content",
    "calc",
    "min",
    "max",
    "clamp",
    "var",
];

/// Why a grid value was refused.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum GridError {
    #[error("`{key}` is empty")]
    Empty { key: &'static str },
    #[error("`{key}` is longer than {MAX_GRID_VALUE_BYTES} bytes")]
    TooLong { key: &'static str },
    #[error("`{key}` may not contain {what}")]
    Forbidden { key: &'static str, what: String },
    #[error("`{key}` calls `{name}()`, which is not a grid function")]
    Function { key: &'static str, name: String },
    #[error("`{key}` has unbalanced {what}")]
    Unbalanced {
        key: &'static str,
        what: &'static str,
    },
    #[error("`{key}` has an area string with something other than names and `.`: {string:?}")]
    AreaString { key: &'static str, string: String },
    #[error("`{key}` may not contain area strings")]
    NoStrings { key: &'static str },
    #[error("`area={name}` is not a grid area name")]
    AreaName { name: String },
}

/// A note's validated grid: the values for the container and the area names
/// of the template in first-appearance order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GridLayout {
    template: String,
    gap: Option<String>,
    areas: Vec<String>,
}

impl GridLayout {
    /// Validates a note's `grid-template` and optional `grid-gap`.
    ///
    /// # Errors
    ///
    /// [`GridError`] for the first problem found.
    pub fn new(template: &str, gap: Option<&str>) -> Result<Self, GridError> {
        let template = normalize(template);
        check_value("grid-template", &template, true)?;
        let gap = gap
            .map(normalize)
            .map(|gap| check_value("grid-gap", &gap, false).map(|()| gap))
            .transpose()?;
        let areas = template_areas(&template);
        Ok(Self {
            template,
            gap,
            areas,
        })
    }

    /// The named areas, in the order each first appears in the template.
    pub fn areas(&self) -> &[String] {
        &self.areas
    }

    /// The grid container's `style` value (not yet HTML-escaped).
    pub fn container_style(&self) -> String {
        match &self.gap {
            Some(gap) => format!(
                "--mbr-grid-template: {}; --mbr-grid-gap: {gap}",
                self.template
            ),
            None => format!("--mbr-grid-template: {}", self.template),
        }
    }

    /// The area of each top-level section, given the areas some sections
    /// named themselves (`--- {area=x}`, by section index): those keep
    /// theirs, and the rest take the template's remaining names in order.
    pub fn section_areas(&self, explicit: &HashMap<usize, String>) -> SectionAreas {
        let claimed: Vec<&String> = explicit.values().collect();
        let queue = self
            .areas
            .iter()
            .filter(|area| !claimed.contains(area))
            .cloned()
            .collect();
        SectionAreas {
            explicit: explicit.clone(),
            queue,
        }
    }
}

/// The areas sections get, as the HTML writer opens them
/// ([`SectionAreas::next`]).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SectionAreas {
    explicit: HashMap<usize, String>,
    queue: Vec<String>,
}

impl SectionAreas {
    /// The area of the section with index `index` (its own `area=`, else the
    /// next unclaimed template name), or `None` when the names have run out.
    /// `next_auto` is the writer's cursor into the automatic names.
    pub fn area_for(&self, index: usize, next_auto: &mut usize) -> Option<&str> {
        if let Some(area) = self.explicit.get(&index) {
            return Some(area);
        }
        let area = self.queue.get(*next_auto)?;
        *next_auto += 1;
        Some(area)
    }
}

/// Whether `name` may be a grid area name (`--- {area=name}`): a CSS ident of
/// ASCII letters, digits, `-` and `_`, not starting with a digit or `--`.
pub fn is_area_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    !bytes.is_empty()
        && name.len() <= 128
        && bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || *b == b'-' || *b == b'_')
        && !bytes[0].is_ascii_digit()
        && !name.starts_with("--")
        && !(bytes[0] == b'-' && bytes.get(1).is_some_and(u8::is_ascii_digit))
}

/// Folds every run of whitespace (YAML block scalars bring newlines) into one
/// space and trims.
fn normalize(value: &str) -> String {
    value.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The area names in the template's strings, in first-appearance order.
fn template_areas(template: &str) -> Vec<String> {
    let mut areas: Vec<String> = Vec::new();
    let mut rest = template;
    while let Some(open) = rest.find(['"', '\'']) {
        let quote = rest[open..].chars().next().unwrap_or('"');
        let after = &rest[open + 1..];
        let Some(close) = after.find(quote) else {
            break;
        };
        for name in after[..close].split_whitespace() {
            if !name.chars().all(|c| c == '.') && !areas.iter().any(|a| a == name) {
                areas.push(name.to_string());
            }
        }
        rest = &after[close + 1..];
    }
    areas
}

/// Holds `value` to the grid grammar (see the module docs). `strings`:
/// whether area strings may appear (`grid-template`, not `grid-gap`).
fn check_value(key: &'static str, value: &str, strings: bool) -> Result<(), GridError> {
    let forbidden = |what: &str| {
        Err(GridError::Forbidden {
            key,
            what: what.to_string(),
        })
    };
    if value.is_empty() {
        return Err(GridError::Empty { key });
    }
    if value.len() > MAX_GRID_VALUE_BYTES {
        return Err(GridError::TooLong { key });
    }
    if value.contains("/*") || value.contains("*/") {
        return forbidden("a comment");
    }
    let mut chars = value.char_indices().peekable();
    let mut parens: usize = 0;
    let mut in_brackets = false;
    let mut word = String::new();
    while let Some((at, c)) = chars.next() {
        match c {
            '"' | '\'' => {
                if !strings {
                    return Err(GridError::NoStrings { key });
                }
                if parens > 0 || in_brackets {
                    return forbidden("a string inside a function or line names");
                }
                let body: String = chars
                    .by_ref()
                    .map(|(_, c)| c)
                    .take_while(|&d| d != c)
                    .collect();
                let closed = value[at + 1..].contains(c);
                if !closed {
                    return Err(GridError::Unbalanced {
                        key,
                        what: "quotes",
                    });
                }
                let valid = body
                    .split_whitespace()
                    .all(|name| name.chars().all(|c| c == '.') || is_area_name(name));
                if !valid {
                    return Err(GridError::AreaString { key, string: body });
                }
                word.clear();
            }
            '(' => {
                let name = word.to_ascii_lowercase();
                if !ALLOWED_FUNCTIONS.contains(&name.as_str()) {
                    return Err(GridError::Function { key, name });
                }
                parens += 1;
                word.clear();
            }
            ')' => {
                parens = parens.checked_sub(1).ok_or(GridError::Unbalanced {
                    key,
                    what: "parentheses",
                })?;
                word.clear();
            }
            '[' => {
                if in_brackets {
                    return Err(GridError::Unbalanced {
                        key,
                        what: "brackets",
                    });
                }
                in_brackets = true;
                word.clear();
            }
            ']' => {
                if !in_brackets {
                    return Err(GridError::Unbalanced {
                        key,
                        what: "brackets",
                    });
                }
                in_brackets = false;
                word.clear();
            }
            c if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '%') => word.push(c),
            ' ' | '/' | ',' | '+' | '*' => word.clear(),
            ';' => return forbidden("`;`"),
            '{' | '}' => return forbidden("braces"),
            '\\' => return forbidden("`\\`"),
            '!' => return forbidden("`!`"),
            '<' | '>' => return forbidden("`<` or `>`"),
            other => return forbidden(&format!("{other:?}")),
        }
    }
    if parens != 0 {
        return Err(GridError::Unbalanced {
            key,
            what: "parentheses",
        });
    }
    if in_brackets {
        return Err(GridError::Unbalanced {
            key,
            what: "brackets",
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn accepted_templates() {
        for value in [
            "\"a b\" \"c c\"",
            "'head head' 'side main' / 1fr 3fr",
            "\"a a .\" 200px \"b c c\" minmax(10rem, 1fr) / repeat(3, 1fr)",
            "[top] \"a\" auto [bottom] / [left] 50% [right]",
            "auto 1fr / repeat(auto-fit, minmax(12rem, 1fr))",
            "\"a\" calc(100% - 2rem) / fit-content(40ch) var(--side, 1fr)",
            "none",
            "\"a b\"\n  \"c d\"",
        ] {
            assert!(GridLayout::new(value, None).is_ok(), "{value}");
        }
    }

    #[test]
    fn refused_templates() {
        for value in [
            "",
            "  ",
            "\"a\"; background: red",
            "url(x.png)",
            "\"a\" / url('x')",
            "image(\"x\")",
            "expression(alert(1))",
            "\"a\" } body { color: red",
            "\"a\" \\3b",
            "\"a\" !important",
            "\"a\" /* hi */",
            "\"a<b\"",
            "\"a\" 1fr)",
            "repeat(2, 1fr",
            "\"a b",
            "\"a; b\"",
            "\"a\" [x [y]]",
            "\"a\" \"b\" @import",
            "minmax(\"a\", 1fr)",
            &format!("\"{}\"", "a ".repeat(MAX_GRID_VALUE_BYTES)),
        ] {
            assert!(GridLayout::new(value, None).is_err(), "{value:?}");
        }
    }

    #[test]
    fn gaps() {
        assert!(GridLayout::new("\"a\"", Some("1rem")).is_ok());
        assert!(GridLayout::new("\"a\"", Some("1rem calc(2% + 4px)")).is_ok());
        assert_eq!(
            GridLayout::new("\"a\"", Some("\"x\"")),
            Err(GridError::NoStrings { key: "grid-gap" })
        );
        assert!(GridLayout::new("\"a\"", Some("1rem; color: red")).is_err());
        assert!(GridLayout::new("\"a\"", Some("")).is_err());
    }

    #[test]
    fn areas_in_first_appearance_order() {
        let grid = GridLayout::new(
            "\"head head\" 'side main' \". main\" \"foot foot\" / 1fr 3fr",
            None,
        )
        .unwrap();
        assert_eq!(grid.areas(), ["head", "side", "main", "foot"]);
        assert!(
            GridLayout::new("1fr / 1fr", None)
                .unwrap()
                .areas()
                .is_empty()
        );
    }

    #[test]
    fn container_style() {
        let grid = GridLayout::new("\"a b\"\n\"c d\"  / 1fr 1fr", Some(" 1rem ")).unwrap();
        assert_eq!(
            grid.container_style(),
            "--mbr-grid-template: \"a b\" \"c d\" / 1fr 1fr; --mbr-grid-gap: 1rem"
        );
        let grid = GridLayout::new("\"a\"", None).unwrap();
        assert_eq!(grid.container_style(), "--mbr-grid-template: \"a\"");
    }

    #[test]
    fn explicit_areas_win_and_leave_the_automatic_order() {
        let grid = GridLayout::new("\"a b\" \"c d\"", None).unwrap();
        let explicit = HashMap::from([(1, "c".to_string()), (3, "elsewhere".to_string())]);
        let areas = grid.section_areas(&explicit);
        let mut next = 0;
        let assigned: Vec<Option<String>> = (0..6)
            .map(|index| areas.area_for(index, &mut next).map(str::to_string))
            .collect();
        assert_eq!(
            assigned,
            [
                Some("a".to_string()),
                Some("c".to_string()),
                Some("b".to_string()),
                Some("elsewhere".to_string()),
                Some("d".to_string()),
                None,
            ]
        );
    }

    #[test]
    fn area_names() {
        for name in ["a", "income", "side-bar", "_x", "-x", "a1"] {
            assert!(is_area_name(name), "{name}");
        }
        for name in ["", "1a", "--x", "-1", "a b", "a;", "é", "a\"", "a.b"] {
            assert!(!is_area_name(name), "{name}");
        }
    }

    proptest! {
        /// Whatever a note says, an accepted value has nothing that could end
        /// the declaration, the rule, the attribute or load a resource.
        #[test]
        fn an_accepted_value_never_breaks_out(template in "[ -~]{0,60}", gap in "[ -~]{0,20}") {
            if let Ok(grid) = GridLayout::new(&template, Some(&gap)) {
                let style = grid.container_style();
                prop_assert!(!style.contains(['{', '}', '<', '>', '\\', '!']), "{style}");
                prop_assert_eq!(style.matches(';').count(), 1, "{}", style);
                prop_assert!(!style.to_ascii_lowercase().contains("url("));
                prop_assert!(!style.contains("/*"));
            }
        }
    }
}
