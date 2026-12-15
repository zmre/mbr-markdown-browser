---
title: Code Blocks
description: Fenced code blocks with syntax highlighting
order: 6
---

# Code Blocks

Code blocks are highlighted using highlight.js:

## Live Examples

```rust
fn main() {
    let message = "Hello from mbr!";
    println!("{}", message);
}
```

```python
def greet(name: str) -> str:
    """Return a friendly greeting."""
    return f"Hello, {name}!"
```

```javascript
const render = async (markdown) => {
  const html = await mbr.parse(markdown);
  document.body.innerHTML = html;
};
```

## Supported Languages

`bash`, `javascript`, `typescript`, `python`, `ruby`, `rust`, `go`, `java`, `json`, `yaml`, `toml`, `html`, `css`, `sql`, `markdown`, and many more.

## Collapsed code blocks

Some fences are source you rarely need to read: the query behind a report, say,
whose result follows it. `collapsed_fences` in `.mbr/config.toml` folds fences
of a given language, on notes of given types, into a closed toggle:

```toml
# .mbr/config.toml
[[collapsed_fences]]
language = "sql"
note_types = ["report", "dashboard"]   # omit, or [], for every note
summary = "Show SQL"                   # default "Show query"
```

Such a fence renders as

```html
<details class="mbr-fence-collapsed"><summary>Show query</summary><pre>…</pre></details>
```

closed until the reader opens it (click, or Tab to the toggle and press Enter or
Space). Everything after the fence stays as it is. A collapsed fence left
closed is not printed or exported to PDF; one the reader opened prints without
its toggle.

The note type is the note's `type:` frontmatter, compared ignoring case. The
default folds `ledgeline-report` fences on `type: report` notes;
`collapsed_fences = []` turns that off.

## Collapsed regions

The same toggle can fold any run of blocks, marked by two HTML comments each on
a line of its own. `collapsed_regions` in `.mbr/config.toml` names the markers:

```toml
# .mbr/config.toml (this entry is the default)
[[collapsed_regions]]
start = "ledgeline-report:data"
end = "/ledgeline-report:data"
summary = "Show data"        # the toggle's text; default "Show data"
note_types = ["report"]      # omit, or [], for every note
```

```markdown
<!-- ledgeline-report:data -->
| Month | Total |
|-------|-------|
| Jan   | 10    |
<!-- /ledgeline-report:data -->
```

On a matching note the table renders inside
`<details class="mbr-region-collapsed"><summary>Show data</summary>…</details>`,
closed; what is outside the markers (a chart image after it, say) stays
visible. As with fences, a region left closed is not printed or exported to
PDF. Other markdown viewers ignore the comments and show the table.

A region is folded only when it is whole: a start marker with its end marker,
both at the same level (not one inside a list or quote and the other outside),
with no `---` section break between them and no second region of the same
kind inside. Anything else — an end marker missing, nested markers, a note of
another type — renders exactly as it would without the setting; content is
never hidden by a marker that is out of place. `collapsed_regions = []` turns
the default off.

## Code an app renders itself

An app that embeds mbr can claim a fence language (`claimed_languages` in
`.mbr/config.toml`, or `ServerConfig::claimed_languages`; see
[Embedding mbr](../reference/embedding/#claimed-fence-languages)). Those
fences get no highlighting, mermaid, math or [data table](data-tables/) from
mbr; the app draws them.

