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

## Code an app renders itself

An app that embeds mbr can claim a fence language (`claimed_languages` in
`.mbr/config.toml`, or `ServerConfig::claimed_languages`; see
[Embedding mbr](../reference/embedding/#claimed-fence-languages)). Those
fences get no highlighting, mermaid or math from mbr; the app draws them.

