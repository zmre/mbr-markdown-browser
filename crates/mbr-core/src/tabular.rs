//! Data fences: ```` ```csv ````, `tsv`, `psv` and `ssv` code blocks rendered
//! as an HTML table (`HtmlConfig::enable_data_fences`).
//!
//! Display only: no sorting, filtering or script. Every cell is escaped text,
//! never markdown.
//!
//! # Memory
//!
//! There is deliberately no size cap. The fence body is already in memory (it
//! is part of the note), and the table is written in two streaming passes over
//! it with one reused record: [`analyze`] finds the column count, the row count
//! and which columns are numeric, then [`write_table`] reads the records again
//! and writes each one straight to the output. Nothing holds every record at
//! once, so memory stays in the order of the note plus its HTML.
//!
//! # Dialects
//!
//! | Language | Delimiter | Quoting |
//! |----------|-----------|---------|
//! | `csv` | `,` | RFC 4180 `"…"`, `""` for a quote |
//! | `tsv` | tab | **none**: a `"` is a literal character |
//! | `psv` | `\|` | as csv |
//! | `ssv` | `;` | as csv |
//!
//! TSV has no quoting because the format (IANA `text/tab-separated-values`)
//! has none: a field cannot contain a tab or a newline, and a quote is data.
//! Exports from spreadsheets that do quote TSV still read correctly unless a
//! quoted field holds a tab or newline.
//!
//! Rows may be ragged; short rows are padded with empty cells to the widest
//! row. Blank lines are skipped. A body with no records, or one the reader
//! refuses, is not a table: the caller falls back to an ordinary code block,
//! so no content is ever lost.

use pulldown_cmark_escape::{StrWrite, escape_html};

/// How a data fence is read and laid out, from its info string.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TabularFence {
    /// The field delimiter byte.
    pub delimiter: u8,
    /// Whether `"` quotes fields (false for TSV).
    pub quoting: bool,
    /// Whether the first record is the header row (`<thead>`). On unless the
    /// info string says `header=false`.
    pub header: bool,
}

impl TabularFence {
    /// The fence a code block's info string asks for, or `None` when its
    /// language (the first space-separated word, as `html.rs` reads it) is not
    /// a data language.
    ///
    /// The language is matched ASCII-case-insensitively, like
    /// [`crate::html::math_fence_class`]. Later words may be `header=false` or
    /// `header=true` (value case-insensitive); anything else is ignored, so an
    /// info string written for another tool (`csv title="x"`) still renders.
    #[must_use]
    pub fn from_info(info: &str) -> Option<Self> {
        let mut words = info.split(' ');
        let lang = words.next().unwrap_or_default();
        let (delimiter, quoting) = dialect_for_language(lang)?;
        let header = words
            .filter_map(|word| word.split_once('='))
            .filter(|(key, _)| key.eq_ignore_ascii_case("header"))
            .fold(true, |header, (_, value)| {
                if value.eq_ignore_ascii_case("false") {
                    false
                } else if value.eq_ignore_ascii_case("true") {
                    true
                } else {
                    header
                }
            });
        Some(Self {
            delimiter,
            quoting,
            header,
        })
    }

    fn reader<'b>(&self, body: &'b str) -> csv::Reader<&'b [u8]> {
        csv::ReaderBuilder::new()
            .delimiter(self.delimiter)
            .quoting(self.quoting)
            .has_headers(false)
            .flexible(true)
            .from_reader(body.as_bytes())
    }
}

/// `(delimiter, quoting)` for a data language, matched ASCII-case-insensitively.
fn dialect_for_language(lang: &str) -> Option<(u8, bool)> {
    const DIALECTS: [(&str, u8, bool); 4] = [
        ("csv", b',', true),
        ("tsv", b'\t', false),
        ("psv", b'|', true),
        ("ssv", b';', true),
    ];
    DIALECTS
        .iter()
        .find(|(name, _, _)| lang.eq_ignore_ascii_case(name))
        .map(|&(_, delimiter, quoting)| (delimiter, quoting))
}

/// Whether a cell reads as a number, for right-aligning its column.
///
/// Surrounding whitespace is ignored. Accepted: an optional sign, an optional
/// currency symbol (`$`, `€`, `£`, `¥`) before or after the sign, digits that
/// are either plain or grouped by `,` in threes (`1,234,567`), an optional
/// decimal part (`.5` alone too), an optional exponent (`1e5`, `2.5E-3`) and
/// an optional trailing `%`. An empty cell is not a number (callers skip
/// empty cells rather than counting them against a column).
#[must_use]
pub fn is_numeric_cell(cell: &str) -> bool {
    let s = cell.trim();
    let s = s.strip_suffix('%').unwrap_or(s);
    let (signed, s) = strip_sign(s);
    let s = strip_currency(s);
    let s = if signed { s } else { strip_sign(s).1 };
    is_plain_number(s.as_bytes())
}

fn strip_sign(s: &str) -> (bool, &str) {
    match s.strip_prefix(['+', '-', '\u{2212}']) {
        Some(rest) => (true, rest),
        None => (false, s),
    }
}

fn strip_currency(s: &str) -> &str {
    s.strip_prefix(['$', '€', '£', '¥']).unwrap_or(s)
}

/// `digits [. digits] [e [sign] digits]`, where `digits` before the point may
/// be comma-grouped and may be absent only when a fraction follows.
fn is_plain_number(s: &[u8]) -> bool {
    let (integer_len, rest) = integer_part(s);
    let (fraction_len, rest) = match rest.split_first() {
        Some((b'.', after)) => {
            let n = leading_digits(after);
            if n == 0 {
                return false;
            }
            (n, &after[n..])
        }
        _ => (0, rest),
    };
    if integer_len == 0 && fraction_len == 0 {
        return false;
    }
    match rest.split_first() {
        None => true,
        Some((b'e' | b'E', after)) => {
            let after = match after.split_first() {
                Some((b'+' | b'-', digits)) => digits,
                _ => after,
            };
            !after.is_empty() && leading_digits(after) == after.len()
        }
        Some(_) => false,
    }
}

/// The length of the integer part (0 when there is none or its grouping is
/// wrong, in which case `rest` is unusable and the caller fails on it) and
/// what follows it.
fn integer_part(s: &[u8]) -> (usize, &[u8]) {
    let first = leading_digits(s);
    let mut rest = &s[first..];
    if first == 0 || rest.first() != Some(&b',') {
        return (first, rest);
    }
    if first > 3 {
        return (0, s);
    }
    let mut len = first;
    while let Some((b',', after)) = rest.split_first() {
        if leading_digits(after) != 3 || after.get(3).is_some_and(u8::is_ascii_digit) {
            return (0, s);
        }
        len += 4;
        rest = &after[3..];
    }
    (len, rest)
}

fn leading_digits(s: &[u8]) -> usize {
    s.iter().take_while(|b| b.is_ascii_digit()).count()
}

/// What [`write_table`] needs to know before writing the first row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TableLayout {
    /// The widest record's field count; every row is padded to it.
    pub columns: usize,
    /// Records in the body (the header record excluded).
    pub body_rows: usize,
    /// Per column: every non-empty body cell is numeric, and there is at
    /// least one.
    pub numeric: Vec<bool>,
}

/// A column's numeric verdict so far.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ColumnKind {
    /// Only empty cells seen.
    Unknown,
    Numeric,
    Text,
}

/// Pass 1: reads every record once (reusing one record buffer) to size the
/// table. `None` when the body has no records or the reader refuses it, i.e.
/// when the block should stay a code block.
#[must_use]
pub fn analyze(body: &str, fence: TabularFence) -> Option<TableLayout> {
    let mut reader = fence.reader(body);
    let mut record = csv::StringRecord::new();
    let mut columns = 0usize;
    let mut records = 0usize;
    let mut kinds: Vec<ColumnKind> = Vec::new();
    loop {
        match reader.read_record(&mut record) {
            Ok(true) => {}
            Ok(false) => break,
            Err(_) => return None,
        }
        let is_header = fence.header && records == 0;
        records += 1;
        columns = columns.max(record.len());
        if is_header {
            continue;
        }
        if kinds.len() < record.len() {
            kinds.resize(record.len(), ColumnKind::Unknown);
        }
        for (kind, cell) in kinds.iter_mut().zip(record.iter()) {
            if *kind == ColumnKind::Text || cell.trim().is_empty() {
                continue;
            }
            *kind = if is_numeric_cell(cell) {
                ColumnKind::Numeric
            } else {
                ColumnKind::Text
            };
        }
    }
    if records == 0 {
        return None;
    }
    let numeric = (0..columns)
        .map(|i| kinds.get(i) == Some(&ColumnKind::Numeric))
        .collect();
    Some(TableLayout {
        columns,
        body_rows: records - usize::from(fence.header),
        numeric,
    })
}

/// Pass 2: writes the table for `body`, which [`analyze`] accepted with the
/// same `fence` and returned `layout` for:
///
/// `<div class="mbr-table-scroll"><table class="mbr-data-table"[ data-mbr-line="N"]>`
/// `<thead><tr><th>…</th></tr></thead><tbody><tr><td>…</td></tr>…</tbody></table></div>`
///
/// with `class="mbr-num"` on every cell of a numeric column. No trailing
/// newline (the code block's end writes it).
///
/// The reader is deterministic, so a body pass 1 accepted reads the same way
/// here; should a record fail anyway, the rows so far are kept and the table
/// is closed, so the output stays balanced.
pub fn write_table<W: StrWrite>(
    w: &mut W,
    body: &str,
    fence: TabularFence,
    layout: &TableLayout,
    line: Option<u32>,
) -> Result<(), W::Error> {
    w.write_str(crate::html::TABLE_SCROLL_OPEN)?;
    w.write_str("<table class=\"mbr-data-table\"")?;
    if let Some(line) = line {
        write!(w, " data-mbr-line=\"{line}\"")?;
    }
    w.write_str(">\n")?;

    let mut reader = fence.reader(body);
    let mut record = csv::StringRecord::new();
    if fence.header && matches!(reader.read_record(&mut record), Ok(true)) {
        w.write_str("<thead><tr>")?;
        write_cells(w, &record, layout, "th")?;
        w.write_str("</tr></thead>\n")?;
    }
    if layout.body_rows > 0 {
        w.write_str("<tbody>\n")?;
        while let Ok(true) = reader.read_record(&mut record) {
            w.write_str("<tr>")?;
            write_cells(w, &record, layout, "td")?;
            w.write_str("</tr>\n")?;
        }
        w.write_str("</tbody>")?;
    }
    w.write_str("</table></div>")
}

/// One row's cells, padded with empty ones to `layout.columns`.
fn write_cells<W: StrWrite>(
    w: &mut W,
    record: &csv::StringRecord,
    layout: &TableLayout,
    tag: &str,
) -> Result<(), W::Error> {
    for (i, numeric) in layout.numeric.iter().enumerate() {
        w.write_str("<")?;
        w.write_str(tag)?;
        if *numeric {
            w.write_str(" class=\"mbr-num\"")?;
        }
        w.write_str(">")?;
        if let Some(cell) = record.get(i) {
            escape_html(&mut *w, cell)?;
        }
        w.write_str("</")?;
        w.write_str(tag)?;
        w.write_str(">")?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn fence(info: &str) -> TabularFence {
        TabularFence::from_info(info).expect("a data language")
    }

    /// The table for `body`, or `None` where it falls back to a code block.
    fn render(info: &str, body: &str) -> Option<String> {
        let fence = fence(info);
        let layout = analyze(body, fence)?;
        let mut out = String::new();
        write_table(&mut out, body, fence, &layout, None).expect("String writes");
        Some(out)
    }

    fn count(haystack: &str, needle: &str) -> usize {
        haystack.matches(needle).count()
    }

    #[test]
    fn each_language_has_its_delimiter() {
        assert_eq!(fence("csv").delimiter, b',');
        assert_eq!(fence("tsv").delimiter, b'\t');
        assert_eq!(fence("psv").delimiter, b'|');
        assert_eq!(fence("ssv").delimiter, b';');
        assert!(!fence("tsv").quoting);
        assert!(fence("csv").quoting && fence("psv").quoting && fence("ssv").quoting);
    }

    #[test]
    fn language_is_case_insensitive_and_other_languages_are_not_data() {
        assert!(TabularFence::from_info("CSV").is_some());
        assert!(TabularFence::from_info("Tsv").is_some());
        for lang in ["", "rust", "csvx", "text", "dsv"] {
            assert_eq!(TabularFence::from_info(lang), None, "{lang}");
        }
    }

    #[test]
    fn header_option() {
        assert!(fence("csv").header);
        assert!(!fence("csv header=false").header);
        assert!(!fence("csv HEADER=False").header);
        assert!(fence("csv header=true").header);
        assert!(fence("csv header=maybe title=\"x\" wide").header);
        assert!(!fence("csv  header=false").header, "double space");
    }

    #[test]
    fn renders_each_delimiter() {
        for (info, body) in [
            ("csv", "a,b\n1,2\n"),
            ("tsv", "a\tb\n1\t2\n"),
            ("psv", "a|b\n1|2\n"),
            ("ssv", "a;b\n1;2\n"),
        ] {
            let html = render(info, body).expect(info);
            assert_eq!(
                html,
                "<div class=\"mbr-table-scroll\"><table class=\"mbr-data-table\">\n\
                 <thead><tr><th class=\"mbr-num\">a</th><th class=\"mbr-num\">b</th></tr></thead>\n\
                 <tbody>\n<tr><td class=\"mbr-num\">1</td><td class=\"mbr-num\">2</td></tr>\n\
                 </tbody></table></div>",
                "{info}"
            );
        }
    }

    #[test]
    fn header_cells_of_numeric_columns_are_marked() {
        let html = render("csv", "name,qty\nx,3\n").unwrap();
        assert!(html.contains("<th>name</th><th class=\"mbr-num\">qty</th>"));
    }

    #[test]
    fn quoted_fields_keep_delimiters_newlines_and_quotes() {
        let html = render("csv", "h\n\"a,b\"\n\"line1\nline2\"\n\"say \"\"hi\"\"\"\n").unwrap();
        assert!(html.contains("<td>a,b</td>"));
        assert!(html.contains("<td>line1\nline2</td>"));
        assert!(html.contains("<td>say &quot;hi&quot;</td>"));
    }

    #[test]
    fn tsv_quotes_are_literal() {
        let html = render("tsv", "h\tk\n\"a\tb\n").unwrap();
        assert!(html.contains("<td>&quot;a</td><td>b</td>"));
    }

    #[test]
    fn crlf_line_endings() {
        let html = render("csv", "a,b\r\n1,x\r\n").unwrap();
        assert!(html.contains("<td class=\"mbr-num\">1</td><td>x</td>"));
        assert!(!html.contains('\r'));
    }

    #[test]
    fn ragged_rows_are_padded() {
        let html = render("csv", "a\n1,2,3\n4\n").unwrap();
        assert!(html.contains("<thead><tr><th class=\"mbr-num\">a</th><th class=\"mbr-num\"></th><th class=\"mbr-num\"></th></tr></thead>"));
        assert!(html.contains("<tr><td class=\"mbr-num\">4</td><td class=\"mbr-num\"></td><td class=\"mbr-num\"></td></tr>"));
        assert_eq!(count(&html, "<td"), 6);
    }

    #[test]
    fn header_false_makes_every_row_a_body_row() {
        let html = render("csv header=false", "a,b\nc,d\n").unwrap();
        assert!(!html.contains("<thead>"));
        assert_eq!(count(&html, "<tr>"), 2);
        assert_eq!(count(&html, "<td>"), 4);
    }

    #[test]
    fn header_only_has_no_tbody() {
        let html = render("csv", "a,b\n").unwrap();
        assert!(html.contains("<thead>"));
        assert!(!html.contains("<tbody>"));
        assert!(!html.contains("mbr-num"), "no body cells, nothing numeric");
    }

    #[test]
    fn empty_body_falls_back() {
        assert_eq!(render("csv", ""), None);
        assert_eq!(render("csv", "\n\n"), None);
        assert_eq!(render("tsv", "\r\n"), None);
    }

    #[test]
    fn cells_are_escaped_never_markdown() {
        let html = render("csv header=false", "\"<b>&'\"\"\",**x**\n").unwrap();
        assert!(html.contains("<td>&lt;b&gt;&amp;&#39;&quot;</td><td>**x**</td>"));
        assert!(!html.contains("<b>"));
    }

    #[test]
    fn line_goes_on_the_table() {
        let fence = fence("csv");
        let body = "a\n1\n";
        let layout = analyze(body, fence).unwrap();
        let mut out = String::new();
        write_table(&mut out, body, fence, &layout, Some(7)).unwrap();
        assert!(out.contains("<table class=\"mbr-data-table\" data-mbr-line=\"7\">"));
    }

    #[test]
    fn numeric_cells() {
        for yes in [
            "0",
            "-3",
            "+3",
            "1,234.5",
            "1,234,567",
            "1e5",
            "2.5E-3",
            "12%",
            "$4.00",
            "-$4.00",
            "$-4",
            "€1,000",
            "£3",
            "¥500",
            ".5",
            " 42 ",
            "−7",
            "1.5%",
            "123456",
        ] {
            assert!(is_numeric_cell(yes), "{yes:?}");
        }
        for no in [
            "",
            " ",
            "-",
            "$",
            "%",
            "abc",
            "1,23",
            "12,34,567",
            "1234,567",
            "1.",
            "1.2.3",
            "1e",
            "1e+",
            "e5",
            "1 000",
            "4$",
            "N/A",
            "0x1F",
            "1,234,5678",
            "--1",
            "12%%",
        ] {
            assert!(!is_numeric_cell(no), "{no:?}");
        }
    }

    #[test]
    fn numeric_columns() {
        let layout = analyze("n,m,e,t\n1,2,,a\n3,x,,4\n,5,,\n", fence("csv")).unwrap();
        assert_eq!(layout.numeric, vec![true, false, false, false]);
        assert_eq!(layout.columns, 4);
        assert_eq!(layout.body_rows, 3);
    }

    #[test]
    fn header_false_counts_the_first_row_for_numbers() {
        assert_eq!(
            analyze("x\n1\n", fence("csv header=false"))
                .unwrap()
                .numeric,
            vec![false]
        );
        assert_eq!(analyze("x\n1\n", fence("csv")).unwrap().numeric, vec![true]);
    }

    fn arb_cell() -> impl Strategy<Value = String> {
        prop_oneof![
            "[a-z ]{0,6}",
            "-?[0-9]{1,6}(\\.[0-9]{1,3})?",
            "[,;|\"\n\t<>&' a-z]{0,8}",
        ]
    }

    proptest! {
        #[test]
        fn written_records_render_with_matching_counts(
            records in prop::collection::vec(prop::collection::vec(arb_cell(), 1..5), 1..8),
            delimiter in prop::sample::select(vec![b',', b'|', b';']),
            header in any::<bool>(),
        ) {
            let mut writer = csv::WriterBuilder::new()
                .delimiter(delimiter)
                .flexible(true)
                .quote_style(csv::QuoteStyle::Always)
                .from_writer(Vec::new());
            for record in &records {
                writer.write_record(record).unwrap();
            }
            let body = String::from_utf8(writer.into_inner().unwrap()).unwrap();
            let lang = match delimiter { b',' => "csv", b'|' => "psv", _ => "ssv" };
            let info = if header { lang.to_string() } else { format!("{lang} header=false") };
            let html = render(&info, &body).expect("written records are a table");
            let columns = records.iter().map(Vec::len).max().unwrap();
            prop_assert_eq!(count(&html, "<tr>"), records.len());
            prop_assert_eq!(count(&html, "<tr>"), count(&html, "</tr>"));
            let header_cells = if header { columns } else { 0 };
            prop_assert_eq!(count(&html, "<th>") + count(&html, "<th "), header_cells);
            prop_assert_eq!(count(&html, "</th>"), header_cells);
            prop_assert_eq!(count(&html, "<td"), (records.len() - usize::from(header)) * columns);
            prop_assert_eq!(count(&html, "<td"), count(&html, "</td>"));
            prop_assert_eq!(count(&html, "<table"), 1);
            prop_assert!(html.ends_with("</table></div>"));
            // Cell text never opens a tag of its own.
            prop_assert_eq!(count(&html, "<"), count(&html, ">"));
        }

        #[test]
        fn garbage_never_panics(body in "\\PC{0,200}", lang in prop::sample::select(vec!["csv", "tsv", "psv", "ssv"])) {
            if let Some(html) = render(lang, &body) {
                prop_assert_eq!(count(&html, "<tr>"), count(&html, "</tr>"));
                prop_assert!(html.ends_with("</table></div>"));
            }
        }
    }
}
