---
title: Data Tables (CSV, TSV)
description: "Fenced csv, tsv, psv and ssv blocks rendered as tables"
order: 15
---

# Data Tables (CSV, TSV)

A fenced code block in a data language renders as a table. Paste an export from
a spreadsheet or a database as it is, with no `|` pipes to line up.

````markdown
```csv
Region,Units,Revenue,Change
North,1204,"$18,060.00",4.5%
South,987,"$14,805.00",-2.1%
"East, coastal",1530,"$22,950.00",12%
```
````

```csv
Region,Units,Revenue,Change
North,1204,"$18,060.00",4.5%
South,987,"$14,805.00",-2.1%
"East, coastal",1530,"$22,950.00",12%
```

The table is display only: no sorting, filtering or script. It works in every
mode, QuickLook previews included, and scrolls sideways by itself when it is
wider than the page, like any other table.

## Languages

| Fence | Separator | Quoting |
|-------|-----------|---------|
| ```` ```csv ```` | comma `,` | `"…"` |
| ```` ```tsv ```` | tab | none |
| ```` ```psv ```` | pipe `\|` | `"…"` |
| ```` ```ssv ```` | semicolon `;` | `"…"` |

The language is matched ignoring case, so ```` ```CSV ```` works too.

## Header row

The first row is the header. Write `header=false` after the language when the
data has none, and every row is a body row:

````markdown
```ssv header=false
Monday;9:00;Standup
Tuesday;14:00;Review
```
````

```ssv header=false
Monday;9:00;Standup
Tuesday;14:00;Review
```

`header=true` is the default spelled out. Other words after the language are
ignored, so an info string written for another tool still renders.

## Quoting

In `csv`, `psv` and `ssv`, a field in double quotes may hold the separator and
line breaks, and `""` stands for one quote character:

````markdown
```csv
Name,Note
Ada,"Wrote ""the first program"""
Grace,"Two lines,
one cell"
```
````

```csv
Name,Note
Ada,"Wrote ""the first program"""
Grace,"Two lines,
one cell"
```

`tsv` has no quoting, as the format defines it: a field cannot hold a tab or a
line break, and a `"` is an ordinary character. A spreadsheet export that does
quote its TSV still reads correctly unless a quoted field holds a tab or a line
break.

Cells are plain text: `**bold**` or `[a link](x.md)` in a cell is shown as
written, not rendered.

## Rows of different lengths

A row with fewer fields than the widest row gets empty cells at the end. Blank
lines are skipped.

## Number columns

A column is right-aligned, in figures of equal width, when every non-empty cell
below the header is a number: digits with an optional sign, `,` grouping in
threes (`1,234,567`), a decimal part, an exponent (`1e5`), a currency sign in
front (`$`, `€`, `£`, `¥`) or a `%` after. One cell of text (`n/a`, `—`) makes
the column text. Empty cells do not count either way, and a column that is all
empty stays left-aligned.

A comma decimal (`1,5`) is not read as a number, so in a European-style `ssv`
export such a column stays left-aligned.

## When it stays a code block

An empty fence, or one with only blank lines, renders as an ordinary code block
showing what it holds. Nothing in a fence is ever dropped.

A site that claims one of these languages for its own renderer
(`claimed_languages`, see [Code Blocks](code/#code-an-app-renders-itself)) gets its fence as a code block
marked for that renderer instead. A [collapsed fence](code/#collapsed-code-blocks)
of a data language folds the table into its toggle.

## Styling

The table is

```html
<div class="mbr-table-scroll"><table class="mbr-data-table">…</table></div>
```

with `class="mbr-num"` on every cell of a number column. Override
`.mbr-data-table` in `.mbr/user.css` to change its look.
