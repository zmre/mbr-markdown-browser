---
title: Grid Layout
description: Lay a note's sections out as a grid, dashboard-style, from frontmatter
order: 12
---

# Grid Layout

A note whose frontmatter has `grid-template` lays its
[sections](sections/) out as a CSS grid instead of one after another: a
dashboard, a one-page summary, a cheat sheet.

```markdown
---
grid-template: '"summary summary" "income spending" / 1fr 1fr'
grid-gap: 1rem 2rem
---
# This month

Totals for the month.

---

## Income

…

---

## Spending

…
```

`summary` spans the top row; `Income` and `Spending` sit side by side under it.

- **`grid-template`** is the value of the CSS
  [`grid-template`](https://developer.mozilla.org/en-US/docs/Web/CSS/grid-template)
  property: rows of quoted area names, optionally `/` and the column sizes.
  Without area names (`1fr 1fr / repeat(3, 1fr)`) the sections fill the cells
  in order.
- **`grid-gap`** (optional) is the space between cells, as the CSS `gap`
  property. Default: the theme's spacing.
- **`grid-template-narrow`** (optional) is the template for narrower widths,
  in the same form as `grid-template`; see
  [Narrow windows and printing](#narrow-windows-and-printing).

Write the value in single quotes in YAML, so the double quotes around the area
names stay part of it.

## Which section goes where

Each `---` starts a section ([Section Attributes](sections/)). The area names
go to the sections in the order each name **first appears** in the template:
above, `summary` is first, so the first section takes it, then `income`, then
`spending`.

To put a section somewhere else, name its area on the rule above it:

```markdown
--- {area=spending}

## Spending (comes first in the file, but sits on the right)
```

A named section is taken out of the automatic order, and the others still fill
the remaining names in order. A section left over when the names run out is
placed in the next free cell. `area=` works only on a note with a
`grid-template`; elsewhere it is an ordinary attribute, as before.

## Narrow windows and printing

Widths here are the note's own width, not the window's.

Without `grid-template-narrow`, the grid keeps its layout down to 40rem and
becomes one column with the sections in file order below that.

With `grid-template-narrow`, the grid switches to that template below 62.5rem
(about 1000 pixels) and keeps it at every narrower width; it never drops to the
one-column stack. Use it to go from three columns to two, say:

```yaml
grid-template: '"summary summary summary" "income spending savings" / 1fr 1fr 1fr'
grid-template-narrow: '"summary summary" "income spending" "savings savings" / 1fr 1fr'
```

Sections still get their areas from `grid-template`, so the narrow template
should use the same area names. If it leaves one out (or adds one),
the server logs a warning, and a section whose area is missing goes in the next
free cell. A `grid-template-narrow` without a `grid-template` does nothing, and
one that is refused (see below) is dropped with a warning while the wide grid
still applies.

Printing and [PDF export](../features/pdf-export/) always use one column, and
avoid page breaks inside a section where they can.

## What a value may contain

The value goes into the page's HTML, so it is checked first. It may hold
quoted strings of area names and `.` (an empty cell), names, numbers with units
(`1fr`, `12rem`, `30%`), `/`, `,`, `[line names]`, and the functions
`repeat()`, `minmax()`, `fit-content()`, `calc()`, `min()`, `max()`, `clamp()`
and `var()`. Anything else — `;`, `url(`, braces, `\`, `!`, comments, other
functions — refuses the whole value: the note renders without a grid and
the server logs a warning naming it.

## Styling the grid

The layout lives in `theme.css` and reads custom properties, so `user.css` can
change it:

| Element | Carries |
|---------|---------|
| `.mbr-grid-container` | the container the narrow layout measures (`container: mbr-grid`) |
| `.mbr-grid` | `--mbr-grid-template`, `--mbr-grid-template-narrow`, `--mbr-grid-gap`; class `mbr-grid-has-narrow` when the note has a `grid-template-narrow` |
| `.mbr-grid > section` | `--mbr-grid-area` |

```css
/* .mbr/user.css: stack below 50rem instead (grids without a narrow template) */
@container mbr-grid (width < 50rem) {
  .mbr-grid:not(.mbr-grid-has-narrow) { display: block; }
}
```
