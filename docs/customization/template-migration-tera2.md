---
title: Upgrading templates to Tera 2
description: What changed for .mbr/ overrides and page templates when mbr moved from Tera 1 to Tera 2
order: 10
---

# Upgrading templates to Tera 2

mbr renders its pages with [Tera](https://keats.github.io/tera/). It moved
from Tera 1 to Tera 2, a rewrite of the engine with a slightly different
template language. mbr's own templates have been converted. If you wrote
templates of your own — overrides in `.mbr/`, or a note's
[page template](../features/custom-page-templates.md) — read the checklist
below. Most templates need no change at all: `{{ }}`, `{% if %}`,
`{% for %}`, `{% include %}`, `{% extends %}`/`{% block %}`, `{% set %}`,
`{% set_global %}`, `loop.*`, `| safe`, `| default(value=…)` and mbr's own
`url()`, `icon()`, `host_head()` and `humandate` work as before.

There is no compatibility mode: every template is read as Tera 2.

## What changed: a checklist

Search your templates for each of these.

- [ ] **A field of a missing variable is an error.** `{% if client.name %}`
  fails when `client` is not defined at all (it used to be false). Write
  `{% if client?.name %}`. A missing field of a variable that *is* defined
  (`{% if client.vat %}` with no `vat`) is still just false.
- [ ] **`list.0` is now `list[0]`.** Dot-number indexing is a syntax error.
  Negative indexes and slices are new: `list[-1]`, `list[1:]`, `name[:3]`.
- [ ] **Macros are gone.** `{% macro %}`, `{% import %}` and `self::` do not
  exist; use an `{% include %}` or a Tera 2
  [component](https://keats.github.io/tera/docs/#components).
- [ ] **`{% include "x.html" ignore missing %}` is gone.** Include only files
  that exist.
- [ ] **Renamed filters and tests** (see the table below).
- [ ] **Removed filters**: `addslashes`, `spaceless`, `striptags`,
  `filesizeformat`, `map`, `filter`, `concat`, `slice`, `get_env`. mbr adds
  back `date`, `now()`, `json_encode`, `slugify` and `urlencode` (see below).
- [ ] **`null` prints as nothing.** A frontmatter value of `null` renders as
  an empty string, and `default` does not replace it (the variable exists).
  In a `<script>` or JSON block, write `{{ value | json_encode | safe }}`.
- [ ] **Whole-number floats keep their `.0`.** `{{ 2 * 150.5 }}` prints
  `301.0`, and `{{ 301.0 }}` no longer prints `301`. Use `| int` for a whole
  number, or `| round(precision=2)` (which still prints `301.0`, not
  `301.00`).
- [ ] **`/` is no longer escaped.** Autoescaping writes `&`, `<`, `>`, `"`
  and `'` (now `&#39;`) as entities, and leaves `/` alone (Tera 1 wrote
  `&#x2F;`). `| safe` after `relative_root | default(value="/")` is no
  longer needed, though it does no harm.
- [ ] **Unknown names fail when the template loads, not when it renders.** A
  template that calls a filter, test or function that does not exist, or
  includes or extends a file that is not there, does not load. A `.mbr/`
  override that does not load is skipped with a warning and mbr's built-in
  template is used; a page template that does not load is an error page.
- [ ] **Error messages are longer.** They name the file, line and column and
  show the template line with a caret under the problem. Error pages show the
  whole report; log lines keep only its first line.

### Renamed and changed filters

| Tera 1 | Tera 2 |
|--------|--------|
| `as_str` | `str` |
| `linebreaksbr` | `newlines_to_br` |
| `escape` | `escape` (unchanged) or `escape_html`; `escape_xml` is new |
| `divisibleby` test | `divisible_by` |
| `object` test | `map` |
| `trim_start_matches(pat=…)` / `trim_end_matches(pat=…)` | `trim_start(pat=…)` / `trim_end(pat=…)` |
| `truncate` (255 by default) | `truncate(length=…)`: `length` is required |
| `int(default=…)`, `float(default=…)` | `int`, `float`: no `default` |
| `round(method="common")` | `round`: leave `method` out (`ceil`/`floor` remain) |
| `indent(prefix=…)` | `indent(width=…)` |
| `unique(…)` | `unique`: no arguments |
| `first`, `last`, `nth` on an empty list: `""` | `none` |
| `date(locale=…)` | No `locale` (see [Dates](#dates)) |
| `concat(with=…)` | `[...a, ...b]` |
| `slice(start=…, end=…)` | `list[start:end]` |
| `map(attribute=…)` | `[x.attr for x in list]` |
| `filter(attribute=…, value=…)` | `[x for x in list if x.attr == value]` |

Tests take keyword arguments: `{% if n is divisible_by(divisor=3) %}`.

## What is new

Some of these replace patterns that needed workarounds in Tera 1:

- **`or` fallbacks**: `{{ title or current_dir_name or "Untitled" }}`.
  A chain of `default(value=…)` filters did not do this.
- **Optional chaining**: `{{ frontmatter?.client?.name or "—" }}`,
  `frontmatter?['client']`.
- **Ternaries**: `{{ "paid" if paid else "due" }}`.
- **Map and list literals, spread and list comprehensions**:
  `{% set totals = [i.qty * i.rate for i in frontmatter.items] %}`.
- **`set` blocks**: `{% set footer %}…{% endset %}`, with filters.
- **Components** in place of macros.

See the [Tera documentation](https://keats.github.io/tera/docs/) for all of
it.

## Dates

Tera 2 no longer has `date` or `now()`. mbr registers its own, with Tera 1's
arguments.

`date` formats a date or date-time:

```html
{{ date | date }}                                       {# 2026-11-30 #}
{{ date | date(format="%B %-d, %Y") }}                  {# November 30, 2026 #}
{{ due | date(format="%a %-d %b %H:%M %Z", timezone="Europe/Paris") }}
```

It reads:

| Input | Example | Shown in |
|-------|---------|----------|
| A date | `2026-11-30` | As written |
| A date and time | `2026-11-30T14:05:00`, `2026-11-30 14:05` | As written |
| With an offset | `2026-11-30T14:05:00+01:00`, `…Z` | That offset |
| With a time zone | `2026-11-30T14:05:00+01:00[Europe/Paris]` | That zone |
| A unix timestamp (seconds, integer or decimal) | `1796047500` | UTC |

With `timezone="<IANA name>"` the time is converted to that zone; an input
without an offset is taken as UTC first, as Tera 1 did. Zone names come from the system's time zone database
(`/usr/share/zoneinfo` on macOS and Linux, a bundled copy on Windows); where
there is none, `timezone=` is an error and a `[Zone]` suffix falls back to the
offset written before it. Anything else — text
that is not a date, a boolean, a list — is an error naming the value.

`format` is a strftime string, interpreted by
[jiff](https://docs.rs/jiff/latest/jiff/fmt/strtime/index.html); the default
is `%Y-%m-%d`. The common directives are the ones you know: `%Y` `%m` `%d`
`%H` `%M` `%S` `%B` (`November`) `%b` (`Nov`) `%A` (`Monday`) `%a` (`Mon`)
`%e` `%j` `%p` `%I` `%z` (`+0100`) `%:z` (`+01:00`) `%Z` (`CET`) `%.3f`
(milliseconds), and `-` drops padding (`%-d`, `%-m`, `%-H`). `%z` and `%Z`
fail on a value with no offset or zone. Names are English: Tera 1's `locale`
argument is gone.

`now()` is the current time:

| Call | Example |
|------|---------|
| `now()` | `2026-11-30T14:05:00.123456789+01:00` (local time) |
| `now(utc=true)` | `2026-11-30T13:05:00.123456789+00:00` |
| `now(timestamp=true)` | `1796043900` |

`{{ now() | date(format="%Y") }}` writes the current year. In a static build,
`now()` is the time of the build.

For a contact's birthday or other partial dates (`--03-19`, `1898`), keep
using mbr's `humandate` filter.

## Other helpers mbr adds back

- `json_encode` writes a value as JSON, `json_encode(pretty=true)` indented.
  It is escaped like any other output; add `| safe` inside a `<script>` block
  only for data whose strings cannot contain `</script>`.
- `slugify` gives the slug mbr uses for heading `id`s, so
  `{{ heading | slugify }}` is the `id` of a heading with that text. It differs
  from Tera 1's `slugify` for some text: punctuation becomes `-` rather than
  being dropped (`Hello, World!` → `hello--world`).
- `urlencode` percent-encodes everything but ASCII letters, digits and
  `/-_.~`, as before. `urlencode_strict` is gone.
