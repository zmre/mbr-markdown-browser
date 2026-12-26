---
title: Changelog
description: "What changed in each mbr release: upgrade notes, new features and fixes, newest first"
order: 8
---

# Changelog

What changed in each release of mbr, newest first. Downloads are on the
[GitHub releases page](https://github.com/zmre/mbr-markdown-browser/releases),
and [Installation](getting-started/index.md) has instructions for each system.
This list starts at 0.7.0; earlier releases are described on the GitHub
releases page.

## Unreleased

### Upgrading

- **Apps that embed mbr:** `ServerConfig` gained `report_updates`, so code that builds it field by field must add it (`Default::default()`, which leaves the new button off). See [Embedding mbr in an App](reference/embedding.md). ([#423](https://github.com/zmre/mbr-markdown-browser/pull/423))

### New

- **Copy or clear just this file's review notes.** The review list (`R`) now has two tabs, **This file** and **All files**, and opens on the file you are reading. **Copy** (`c`), **Clear** and the list all work on the tab you are looking at, so `R` then `c` copies this file's notes, and `a` switches to all of them. In **All files**, each file also has a copy button of its own. See [The review panel](features/review.md#the-review-panel). ([#423](https://github.com/zmre/mbr-markdown-browser/pull/423))
- **Clean up review notes on files that no longer exist.** When notes are left on deleted or renamed files, **All files** marks those files and offers to delete the notes together, after listing the files. See [Notes on files that no longer exist](features/review.md#notes-on-files-that-no-longer-exist). ([#423](https://github.com/zmre/mbr-markdown-browser/pull/423))
- **Update a Ledgeline report from mbr.** On a `type: report` note with `ledgeline-report` blocks, the app window shows a refresh button in the header. It runs [Ledgeline Reporter](https://github.com/zmre/ledgeline) on the note and shows the new charts and tables. It appears when editing is on and mbr finds `ledgeline-reporter`; a dialog asks before the first run in each folder. The app only: `mbr -s` and static sites never start another program. See [Updating Ledgeline Reports](features/report-updates.md). ([#423](https://github.com/zmre/mbr-markdown-browser/pull/423))

### Changed

- **An additional permission for app stores.** mbr stays GPL-3.0-or-later, and now adds a permission under the license's section 7: anyone, forks included, may distribute it through an app store whose terms the GPL alone wouldn't allow, as long as the source of each version they ship stays available under the GPL outside the store. Contributions come in under the same terms, with a `Signed-off-by:` line. The README's License section said MIT, left over from before the move to the GPL; it now says GPL-3.0-or-later. See [APP_STORE_PERMISSION.md](https://github.com/zmre/mbr-markdown-browser/blob/main/APP_STORE_PERMISSION.md) and [CONTRIBUTING.md](https://github.com/zmre/mbr-markdown-browser/blob/main/CONTRIBUTING.md).

### Fixed

- Renaming a note, a folder or an attachment while mbr is running, or moving one out of the repository (to the Trash, for example), now removes the old path from the sidebar, search, backlinks, tags, tasks and the calendar. The old entry used to stay until mbr was restarted, although its page already returned 404, and the notes in a renamed or moved folder didn't show up under their new path. ([#423](https://github.com/zmre/mbr-markdown-browser/pull/423))
- Mac app: **Delete** in a review note's popover did nothing. It relied on a browser confirmation box, which the app never shows. The popover now asks in place. See [Review Notes](features/review.md). ([#423](https://github.com/zmre/mbr-markdown-browser/pull/423))
- Mac app: messages that used the browser's own boxes never appeared: a checkbox or flashcard review that could not be saved because the note had changed on disk, a failed new note, and the question before a save that has to rewrite the whole note, which was silently answered "no". They are now mbr's own dialogs. ([#423](https://github.com/zmre/mbr-markdown-browser/pull/423))
- A review note on a file whose name contains `#`, `?` or `%` now links to that file from the review list. ([#423](https://github.com/zmre/mbr-markdown-browser/pull/423))
- After going **Back** or **Forward** to a page, the review list and its button could leave out notes written on the pages visited in between, until that page was reloaded. They now show them. ([#423](https://github.com/zmre/mbr-markdown-browser/pull/423))
- A code fence with a hyphen in its name is now looked up by its whole name for highlighting. Only the part before the hyphen was used, so ```` ```ledgeline-report ```` was treated as `ledgeline`, and the page asked the CDN for a grammar that does not exist. Ledgeline queries are now left unhighlighted, with no request. See [Code Blocks](markdown/code.md#supported-languages). ([#423](https://github.com/zmre/mbr-markdown-browser/pull/423))

## 0.10.0

Released 2026-12-18.

### Upgrading

- **Apps that embed mbr: `Config::read` now reads the user's global config file**, under the repository's `.mbr/config.toml`. `Config::read_without_global` reads only the repository's file and `MBR_*`, as `Config::read` did before. `RenderOptions` gained `data_fences`, `HtmlConfig` gained `enable_data_fences` and `GridSections` gained `has_narrow`, so code that builds them field by field must add them. See [Embedding mbr in an App](reference/embedding.md) and [Global Config File](reference/configuration.md#global-config-file). ([#417](https://github.com/zmre/mbr-markdown-browser/pull/417), [#418](https://github.com/zmre/mbr-markdown-browser/pull/418), [#420](https://github.com/zmre/mbr-markdown-browser/pull/420))

### New

- **Data tables.** A fenced ```` ```csv ````, ```` ```tsv ````, ```` ```psv ```` (pipe) or ```` ```ssv ```` (semicolon) block renders as a table, so a spreadsheet or database export can be pasted as it is. The first row is the header unless the fence says `header=false`, and columns of numbers are right-aligned. See [Data Tables](markdown/data-tables.md). ([#417](https://github.com/zmre/mbr-markdown-browser/pull/417))
- **A global config file.** Settings in `~/.config/mbr/config.toml` (`%APPDATA%\mbr\config.toml` on Windows, `data\config.toml` beside a portable copy) apply to every repository, under each repository's own `.mbr/config.toml`. `MBR_GLOBAL_CONFIG` points at another file or turns it off, and `--no-global-config` ignores it for one run. See [Global Config File](reference/configuration.md#global-config-file). ([#418](https://github.com/zmre/mbr-markdown-browser/pull/418))
- **Optional check for a newer version.** The first time the GUI opens, mbr asks whether to check GitHub for a newer release at startup. With checking on, a dialog names the new version and offers **Open release page**, **Not now** and **Skip this version**; nothing is downloaded. **Check for Updates…** and **Check for Updates at Startup** are in the app menu (Help on Windows and Linux). `mbr -s` prints one line when a newer version is out, if you said yes. Nix installs never check, and `MBR_NO_UPDATE_CHECK=1` turns it off. See [Checking for updates](features/updates.md). ([#418](https://github.com/zmre/mbr-markdown-browser/pull/418))
- **A changelog.** This page. Each GitHub release now publishes its section here as the release notes. ([#418](https://github.com/zmre/mbr-markdown-browser/pull/418))
- **Highlighting for accounting journals.** Fenced ```` ```ledger ```` (also `hledger`, `journal`, `ldg`) and ```` ```beancount ```` (also `bean`) blocks are syntax highlighted: dates, payees, accounts, amounts, directives, comments and tags. The grammars are built in, so they work offline and in static builds. See [Plain-text accounting](markdown/code.md#plain-text-accounting). ([#419](https://github.com/zmre/mbr-markdown-browser/pull/419))
- **A narrow grid template.** Frontmatter `grid-template-narrow` gives a [grid layout](markdown/grid-layout.md#narrow-windows-and-printing) a second template, used below a note width of 62.5rem (about 1000 pixels) and kept at every narrower width. Without it nothing changes: the grid keeps its layout down to 40rem and becomes one column below that. See [Grid Layout](markdown/grid-layout.md). ([#420](https://github.com/zmre/mbr-markdown-browser/pull/420))

### Fixed

- A code fence named by a short alias (```` ```js ````, ```` ```yml ````, ```` ```html ````, ```` ```sh ````, …) no longer makes the page request a nonexistent grammar file from the CDN, which failed offline and logged a warning; the built-in grammar is used. Languages built into highlight.js are no longer downloaded again either. See [Code Blocks](markdown/code.md#supported-languages). ([#419](https://github.com/zmre/mbr-markdown-browser/pull/419))

## 0.9.0

Released 2026-12-08.

### Upgrading

- **Building from source needs Rust 1.96.** `cargo install mbr-markdown-browser` used to need 1.92. ([#415](https://github.com/zmre/mbr-markdown-browser/pull/415))
- **Apps that embed mbr: the host theme now comes before `user.css`.** A host's theme variables are written before a repository's `user.css`, so a `user.css` rule marked `!important` now beats a host variable. `RenderOptions`, `HtmlConfig` and `ServerConfig` gained fields, and `render_sync_from_vault` takes a `&FenceRules`, so code that builds them field by field must add them. See [Embedding mbr in an App](reference/embedding.md). ([#414](https://github.com/zmre/mbr-markdown-browser/pull/414))

### New

- **Grid layout.** Frontmatter `grid-template` (and `grid-gap`) lays a note's sections out as a CSS grid, and `--- {area=name}` puts a section in a named area. The grid becomes one column in narrow windows and in print. See [Grid Layout](markdown/grid-layout.md). ([#414](https://github.com/zmre/mbr-markdown-browser/pull/414))
- **Collapsed code blocks and regions.** `[[collapsed_fences]]` folds fenced blocks of a language under a summary line, and `[[collapsed_regions]]` folds everything between two marker comments; either can be limited to note types. The defaults fold Ledgeline Reporter's `ledgeline-report` blocks and data regions on `type: report` notes; set either to `[]` to turn that off. A closed region is left out of print. See [Collapsed code blocks](markdown/code.md#collapsed-code-blocks) and [Collapsed regions](markdown/code.md#collapsed-regions). ([#414](https://github.com/zmre/mbr-markdown-browser/pull/414))
- **`page_templates_disabled_for`** lists note types whose `template:` is ignored (`"*"` for every note). See [Turning templates off for some notes](features/custom-page-templates.md#turning-templates-off-for-some-notes). ([#414](https://github.com/zmre/mbr-markdown-browser/pull/414))
- **For apps that embed mbr:** `claimed_languages` names fence languages the host renders itself (mbr leaves them unhighlighted), a switch turns off mbr's page-level keyboard shortcuts, and `LiveServer` keeps a host's settings across configuration reloads and can rebuild with them. See [Claimed fence languages](reference/embedding.md#claimed-fence-languages), [Page shortcuts](reference/embedding.md#page-shortcuts) and [Keeping host settings across configuration reloads](reference/embedding.md#keeping-host-settings-across-configuration-reloads). ([#414](https://github.com/zmre/mbr-markdown-browser/pull/414))

### Changed

- In the editor, text typed at the end of a link now goes after the link instead of into its text. ([#415](https://github.com/zmre/mbr-markdown-browser/pull/415))

## 0.8.1

Released 2026-12-03.

### New

- **Portable copies on Windows.** A `data` folder beside `mbr.exe` keeps mbr's browser data (review notes, video positions, preferences) there instead of in `%LOCALAPPDATA%`, so the folder can move between machines. The release zip now includes one. See [Portable copies](modes/gui.md#portable-copies). ([#411](https://github.com/zmre/mbr-markdown-browser/pull/411))
- Windows: when the Microsoft Edge WebView2 runtime is missing, mbr says so at startup and links the download; `mbr --pdf` refuses with exit code 2. ([#411](https://github.com/zmre/mbr-markdown-browser/pull/411))
- **iOS: the newest notes download ahead.** After opening a vault and after every refresh, the app asks iCloud for the newest notes that aren't on the device yet, so a note just edited on another computer is ready to read and search. `[mobile] prefetch_recent_notes` sets how many (default 10, `0` turns it off). See [Mobile Settings](reference/configuration.md#mobile-settings). ([#412](https://github.com/zmre/mbr-markdown-browser/pull/412))
- iOS: the vault list shows mbr's icon and name. ([#410](https://github.com/zmre/mbr-markdown-browser/pull/410))

### Changed

- The sidebar's Recent list ranks notes by the later of your last visit on this device and the note's modified time, so a note just edited elsewhere is near the top. ([#412](https://github.com/zmre/mbr-markdown-browser/pull/412))

## 0.8.0

Released 2026-12-01.

### Upgrading

- **Custom templates move to Tera 2.** A `.mbr/` template written for Tera 1 may stop loading: undefined fields are errors (`a?.b` reads a field that may be missing), `list.0` is `list[0]`, macros are gone, several filters are renamed, and an unknown filter or a missing include is reported when the template loads. A template that fails to load is skipped with a warning and the built-in one is used. mbr keeps `date`, `now()`, `json_encode`, `slugify` and `urlencode`. See [Upgrading templates to Tera 2](customization/template-migration-tera2.md). ([#404](https://github.com/zmre/mbr-markdown-browser/pull/404))
- **Spaced-repetition intervals change.** Flashcards schedule with FSRS-7, so the due dates of cards you already know move; new and forgotten cards still come back within the session. Nothing needs migrating: the schedule is worked out from each card's review history in the note. See [Spaced repetition (FSRS)](features/flashcards.md#spaced-repetition--fsrs). ([#403](https://github.com/zmre/mbr-markdown-browser/pull/403))
- **`.markdown` files are notes by default.** `markdown_extensions` now defaults to `["md", "markdown"]`. If two notes differ only by extension, the `.md` one wins and mbr logs a warning. ([#405](https://github.com/zmre/mbr-markdown-browser/pull/405))
- **Apps that embed mbr move to tao 0.38 and wry 0.58**, and mbr's library API uses jiff's date types instead of chrono's. ([#400](https://github.com/zmre/mbr-markdown-browser/pull/400), [#402](https://github.com/zmre/mbr-markdown-browser/pull/402))

### New

- **Windows installer.** Releases ship an `.msi` that installs mbr into Program Files with a Start Menu entry, adds mbr to **Open with** for `.md` and `.markdown` files (without making it the default app) and adds **Open in mbr** to folders, plus a portable `.zip`. Neither is code-signed, so SmartScreen asks before the first run. The executable has its icon and version information. See [Windows](getting-started/index.md#windows). ([#405](https://github.com/zmre/mbr-markdown-browser/pull/405))

### Fixed

- **The Windows app starts again.** 0.7.5 quit at launch because WebView2 could not write beside `mbr.exe`; its data now lives in `%LOCALAPPDATA%\mbr\WebView2`. No console window opens beside the app, a startup error is shown in a dialog, and launching mbr from the drive root, the Windows or Program Files folders, or its own folder opens the folder picker. ([#405](https://github.com/zmre/mbr-markdown-browser/pull/405))

## 0.7.5

Released 2026-11-25.

### Upgrading

- Templates can no longer call `get_env()` to read environment variables. ([#399](https://github.com/zmre/mbr-markdown-browser/pull/399))

### New

- **Settings for serving notes you didn't write.** All off by default: `[content_security_policy]` sends a Content-Security-Policy for pages, user files and mbr's own assets, and `raw_html = "sanitize"` or `"escape"` cleans or escapes the HTML inside notes. mbr's built-in templates no longer use inline scripts, so a strict `script-src` works with them. See [Serving notes written by someone else](reference/embedding.md#serving-notes-written-by-someone-else) and [Content Security Policy](reference/configuration.md#content-security-policy). ([#399](https://github.com/zmre/mbr-markdown-browser/pull/399))

### Fixed

- **A hostile note or template can no longer exhaust memory.** A YAML alias bomb in frontmatter is refused (the note still renders and the problem is reported), a template's `range` is bounded, and a rendered page is capped at 16 MiB (`MBR_TEMPLATE_OUTPUT_MAX_BYTES`). ([#399](https://github.com/zmre/mbr-markdown-browser/pull/399))
- PDF export: the hidden export view only navigates within the exported page's site and refuses downloads and new windows, so a script in a note can't send what it reads elsewhere. ([#399](https://github.com/zmre/mbr-markdown-browser/pull/399))

## 0.7.4

Released 2026-11-23.

### New

- **PDF export.** **File → Save as PDF…** (<kbd>Cmd</kbd>+<kbd>Shift</kbd>+<kbd>P</kbd> on macOS, <kbd>Ctrl</kbd>+<kbd>Alt</kbd>+<kbd>P</kbd> elsewhere) and `mbr --pdf note.md` save a note as a paginated PDF that looks like the page: diagrams drawn, math typeset, code highlighted, images loaded. Paper, orientation, margins, page numbers and a base URL for internal links are set with `--pdf-*` flags or the `[pdf]` table; a page's own `@page` size and margins win. See [PDF Export](features/pdf-export.md). ([#386](https://github.com/zmre/mbr-markdown-browser/pull/386), [#390](https://github.com/zmre/mbr-markdown-browser/pull/390))
- **A note can have its own page template.** `template: invoice.html` in frontmatter renders the note through that file instead of `index.html`, with the whole frontmatter (nested maps and lists included) available as `frontmatter` and a `url()` helper for links that work in static builds. The template file itself is not published. See [Custom Page Templates](features/custom-page-templates.md). ([#387](https://github.com/zmre/mbr-markdown-browser/pull/387))
- **Links in frontmatter.** A frontmatter value that is a whole `[[wikilink]]`, or a path starting with `/`, `./` or `../`, is now a link: it appears in the target's backlinks and the info panel, a missing target is reported as a broken link, and templates get it as `frontmatter_links`. A person's `company: "[[Acme]]"` now lists them in Acme's backlinks. See [Links in frontmatter](markdown/frontmatter.md#links-in-frontmatter). ([#391](https://github.com/zmre/mbr-markdown-browser/pull/391))
- **Markdown source mode in the editor.** The **Markdown** toggle in the editor's footer (or ⋯ → Markdown source) edits the whole file, frontmatter included, as plain text. Unsaved edits carry across, and the choice is remembered on each device. See [Editing the markdown source](features/editing.md#editing-the-markdown-source). ([#383](https://github.com/zmre/mbr-markdown-browser/pull/383))
- **Tasks in the calendar overlay.** The overlay's options menu (<kbd>o</kbd>) holds Scope, Plot by and a Tasks choice (None, Due, Due & done), and chips show what is narrowing the view. See [The calendar overlay](features/calendar.md#the-calendar-overlay). ([#395](https://github.com/zmre/mbr-markdown-browser/pull/395))
- **For apps that embed mbr:** `<mbr-markdown-field>`, mbr's editor as a form field ([Embeddable Markdown Field](customization/markdown-field.md)); `mbr_core::Site`, the note index as a library, with `GET /.mbr/notes` and `GET /.mbr/fields/{key}/values` ([Library API](reference/library-api.md)); rendering a note, or an unsaved page template, from a string; and host theme variables ([Embedding mbr in an App](reference/embedding.md)). ([#388](https://github.com/zmre/mbr-markdown-browser/pull/388), [#392](https://github.com/zmre/mbr-markdown-browser/pull/392), [#389](https://github.com/zmre/mbr-markdown-browser/pull/389), [#394](https://github.com/zmre/mbr-markdown-browser/pull/394))

### Changed

- **Kanban boards are laid out as a grid.** Each heading stays above its cards in WebKit (the macOS app, QuickLook, Safari). A heading with no list gets its own empty column, the board is as tall as its tallest column, and it scrolls sideways when the columns don't fit. See [How the Board Lays Out](features/kanban.md#how-the-board-lays-out). ([#385](https://github.com/zmre/mbr-markdown-browser/pull/385))
- The editor downloads about 1 MB less (1.57 MB → 542 kB compressed). ([#388](https://github.com/zmre/mbr-markdown-browser/pull/388))

### Fixed

- **The editor no longer writes HTML into notes.** Empty paragraphs were saved as `<br />` and leading spaces as `&#x20;`; a new line break now follows the note's own style. ([#383](https://github.com/zmre/mbr-markdown-browser/pull/383))
- Frontmatter longer than 8 KB was ignored without a message. It is now read whole, up to 1 MiB. See [Long frontmatter](markdown/frontmatter.md#long-frontmatter). ([#394](https://github.com/zmre/mbr-markdown-browser/pull/394))
- Calendar overlay: "This folder", the filter and Plot by changed the count but not the Month and Week grids. ([#395](https://github.com/zmre/mbr-markdown-browser/pull/395))
- iOS: relationship charts and the contact card's relationships were empty for notes iCloud had not downloaded when the vault was scanned. ([#383](https://github.com/zmre/mbr-markdown-browser/pull/383))
- Static sites deployed under a sub-path (`base_url`): the tag pages' buttons pointed at the wrong place, and the link check flagged the 404 page's Home link. ([#384](https://github.com/zmre/mbr-markdown-browser/pull/384))

## 0.7.3

Released 2026-11-14.

### New

- **`mbr --check-links-only`** checks every note and reports broken links, media and wikilinks with their line numbers and suggested replacements, as markdown or with `--format json`, without building anything. It exits 0 when clean, 1 when it found problems and 2 when the check failed. See [Checking links](reference/cli.md#checking-links). ([#379](https://github.com/zmre/mbr-markdown-browser/pull/379))
- **Copy as markdown or rich text.** Selecting text in a note shows a toolbar with **Copy markdown** and **Copy rich**; the info panel copies the whole page; the GUI adds **Edit → Copy Page as Markdown** and **Copy Page as Rich Text**. See [Copying](features/copying.md). ([#381](https://github.com/zmre/mbr-markdown-browser/pull/381))
- **Info panel.** <kbd>j</kbd>, <kbd>k</kbd> and the paging keys scroll it, its sections start expanded, and in the GUI a button beside **File** shows the note in Finder, Explorer or your file manager. <kbd>Ctrl</kbd>+<kbd>Shift</kbd>+<kbd>G</kbd> opens the full link graph. See [Finding a Note on Disk](modes/gui.md#finding-a-note-on-disk). ([#381](https://github.com/zmre/mbr-markdown-browser/pull/381))
- <kbd>[</kbd> and <kbd>]</kbd> jump to the previous and next heading on notes that are not periodic notes. ([#381](https://github.com/zmre/mbr-markdown-browser/pull/381))
- Folder listings have a **+** button for a new note when editing is on. ([#380](https://github.com/zmre/mbr-markdown-browser/pull/380))

### Changed

- **Live reload reloads less.** A page reloads only when its own note's content changes, its templates change, or (for a folder listing) its folder's contents change, and one save reloads it once. Edits to CSS and JavaScript in `.mbr/` now reload pages. ([#381](https://github.com/zmre/mbr-markdown-browser/pull/381))
- On large repositories the media browser fills in as files are scanned instead of staying empty, image sizes are read without ffmpeg, and PDFs are read once instead of twice. ([#380](https://github.com/zmre/mbr-markdown-browser/pull/380))

### Fixed

- **Security:** a person note's `image:` or title could inject script into the family chart. ([#380](https://github.com/zmre/mbr-markdown-browser/pull/380))
- A task toggle in a note with old Mac line endings (a lone carriage return) could tick the wrong box. Task toggles and flashcard reviews now refuse such notes and ask you to convert them to LF. ([#380](https://github.com/zmre/mbr-markdown-browser/pull/380))
- Unticking a done task in the task browser did nothing. ([#381](https://github.com/zmre/mbr-markdown-browser/pull/381))
- The `type:` search facet matched partial names; it now matches exactly. ([#380](https://github.com/zmre/mbr-markdown-browser/pull/380))
- Contact keys such as `Type:`, `Dates:`, `Born:` and `Died:` are recognised in any letter case. ([#380](https://github.com/zmre/mbr-markdown-browser/pull/380))
- `sidebar_max_items` had no effect. ([#380](https://github.com/zmre/mbr-markdown-browser/pull/380))

## 0.7.2

Released 2026-11-12.

### Upgrading

- **Frontmatter is read only at the top of a note.** A later `---` followed by text used to be taken as more frontmatter, which made whole slides vanish; that text now renders. ([#366](https://github.com/zmre/mbr-markdown-browser/pull/366))
- A `__` in an `MBR_*` environment variable now separates nested keys (`MBR_SLIDES__TRANSITION` is `[slides] transition`). ([#366](https://github.com/zmre/mbr-markdown-browser/pull/366))
- Section attributes (`--- {…}`) are read exactly as written: smart punctuation no longer changes them, and escapes and entities inside them are not decoded. ([#366](https://github.com/zmre/mbr-markdown-browser/pull/366))

### New

- **Calendar.** Notes get a date from their file name, frontmatter or creation time. Daily, weekly, monthly, quarterly and yearly notes get a previous/next bar (<kbd>[</kbd> and <kbd>]</kbd>), and <kbd>d</kbd> opens today's note. The day companion (<kbd>C</kbd>) shows a mini month, a timeline of the day's time-stamped bullets and that day's notes; the calendar overlay (<kbd>c</kbd>) shows any set of notes by month, week or list. Search takes `date:`, `created:`, `modified:` and `when:` with values such as `last-week` or `-7d`, the task browser's By Due view gains Week and Month grids, and QuickLook shows a dated note's agenda. Settings are in `[calendar]`. See [Calendar](features/calendar.md), [Day Agenda Entries](markdown/agenda.md) and [Search by date](features/search.md#search-by-date). ([#367](https://github.com/zmre/mbr-markdown-browser/pull/367), [#368](https://github.com/zmre/mbr-markdown-browser/pull/368))
- **Configuration reloads while mbr runs.** Saving `.mbr/config.toml` applies it without a relaunch, and <kbd>Cmd</kbd>/<kbd>Ctrl</kbd>+<kbd>R</kbd> in the GUI reloads configuration and templates, then the page on screen. A broken file keeps the last good configuration and is reported in the page's problems panel. `host`, `port` and `gui_menu_bar` still need a relaunch. See [Reloading Configuration](reference/configuration.md#reloading-configuration). ([#369](https://github.com/zmre/mbr-markdown-browser/pull/369))
- **Fenced math.** Code blocks tagged `math`, `latex`, `katex` or `asciimath` render as display math, so multi-line equations can contain blank lines and lines starting with `-` or `#`. See [Multi-line math with fenced blocks](markdown/math.md#multi-line-math-with-fenced-blocks). ([#364](https://github.com/zmre/mbr-markdown-browser/pull/364))
- **Deck settings.** `[slides]` in `.mbr/config.toml` and a `slides:` map in a deck's frontmatter set the transition, slide numbers, controls, progress bar and a default background image. The `.media-float-left` and `.media-float-right` section classes float media beside the text. See [Deck Settings](features/slides.md#deck-settings). ([#366](https://github.com/zmre/mbr-markdown-browser/pull/366))
- **Smoother slides.** Play starts on the section on screen, and <kbd>q</kbd> or the ✕ button returns to the slide you were on; <kbd>?</kbd> shows the slide keys while playing; text shrinks and images are capped so a slide fits; reloading keeps you on the same slide; a leading `--- {…}` styles the first slide instead of adding an empty one. See [Playing the Slides](features/slides.md#playing-the-slides). ([#366](https://github.com/zmre/mbr-markdown-browser/pull/366), [#375](https://github.com/zmre/mbr-markdown-browser/pull/375))
- **Finding moved pages.** A 404 page suggests where the page probably went, and the problems panel offers "Did you mean" for broken links. A new `base_url` setting serves a static site's `404.html` correctly under a sub-path such as a GitHub project page. See [When a page is not found](features/links.md#when-a-page-is-not-found) and [Deployment Path](reference/configuration.md#deployment-path). ([#374](https://github.com/zmre/mbr-markdown-browser/pull/374))
- **Links that leave the repository.** `~/…` links and `../` links that climb above the root are no longer reported as broken. They lead to a page that names the target and copies its path, and in the GUI **Open…** opens a file panel there. Internet and outside links get a small icon. See [Links outside the folder](features/links.md#links-outside-the-folder). ([#376](https://github.com/zmre/mbr-markdown-browser/pull/376))
- **Your own links in the header, footer and sidebar** by overriding `_page_header_links.html`, `_page_footer_links.html` or `_browse_footer.html`. See [Adding Your Own Links](customization/templates.md#adding-your-own-links). ([#373](https://github.com/zmre/mbr-markdown-browser/pull/373))
- **Relationships written as a map** (`relationships: {reports_to: "[[Ana]]"}`) are read like the list form. See [The short form](features/relationships.md#the-short-form). ([#377](https://github.com/zmre/mbr-markdown-browser/pull/377))
- Review notes: hovering a reviewed passage shows its note, and a tap pins it on touch screens. ([#366](https://github.com/zmre/mbr-markdown-browser/pull/366))

### Changed

- Task checkboxes sit in the bullet's place, so task text lines up with plain bullets. ([#369](https://github.com/zmre/mbr-markdown-browser/pull/369))
- New app icon, drawn as a Liquid Glass icon on macOS 26 and iOS. ([#358](https://github.com/zmre/mbr-markdown-browser/pull/358))

### Fixed

- Root-relative links such as `[x](/notes/abc)` and folder links got no trailing slash: the problems panel flagged them, static builds broke them, and they were missing from backlinks. ([#369](https://github.com/zmre/mbr-markdown-browser/pull/369))
- Tooltips on `mailto:` links showed a stray `../`. ([#365](https://github.com/zmre/mbr-markdown-browser/pull/365))
- The highlight on a `TODO:` list item spilled over its nested lists. ([#366](https://github.com/zmre/mbr-markdown-browser/pull/366))
- Slides swallowed keys typed into the review form. ([#366](https://github.com/zmre/mbr-markdown-browser/pull/366))

## 0.7.1

Released 2026-10-29.

### New

- **Properties editor.** The editor's frontmatter is a form with a YAML tab: a type picker, tags with suggestions, note-link pickers, a relationship builder, contact fields and fields from the OKF spec. Saves change only the value you edited, so comments, quoting and key order are kept. See [Editing Properties](features/editing-properties.md). ([#351](https://github.com/zmre/mbr-markdown-browser/pull/351))
- **Relationships on the contact card**, and contact cards in QuickLook previews. See [Relationships on the card](features/contacts.md#relationships-on-the-card) and [Contacts in QuickLook](modes/quicklook.md#contacts). ([#352](https://github.com/zmre/mbr-markdown-browser/pull/352))

### Changed

- **Concentric flashcards flow continuously.** A card rated Again comes back after at least 3 others, Hard or Good after at least 4; new cards join after any rating once 70% of the stack is known (there are no more passes); a card rated Easy twice in a row is set aside; a short note beside the counter says what changed. See [Concentric (FSRS)](features/flashcards.md#concentric--fsrs). ([#353](https://github.com/zmre/mbr-markdown-browser/pull/353))

### Fixed

- Link cards for web pages with relative favicon or image addresses showed broken images. ([#354](https://github.com/zmre/mbr-markdown-browser/pull/354))
- QuickLook did not show images from a static folder outside the repository (`static_folder = "../../static"`). ([#354](https://github.com/zmre/mbr-markdown-browser/pull/354))
- Static sites under a sub-path: <kbd>f</kbd> listed no links on the home page, and the info panel and graph pointed at wrong pages. ([#354](https://github.com/zmre/mbr-markdown-browser/pull/354))

## 0.7.0

Released 2026-10-20.

### Upgrading

- **Hidden files are never served or published.** A path with a segment starting with `.` (except `.well-known`) is a 404, and static builds no longer copy such files from the static folder. Before, the server answered `GET /.env` or `/.git/config`. See [Hidden files](reference/configuration.md#hidden-files). ([#340](https://github.com/zmre/mbr-markdown-browser/pull/340))
- **Editing is on by default in the GUI** and off for the server; `--no-edit` turns it off. On a non-loopback host without an edit token, editing that was only on by default is turned off with a warning; before, `mbr -s --host 0.0.0.0` with `edit_enabled = true` allowed unauthenticated edits. See [Enabling editing](features/editing.md#enabling-editing). ([#348](https://github.com/zmre/mbr-markdown-browser/pull/348))
- A page opened through a host name the edit endpoints refuse (a Tailscale name or a proxy) without an edit token is now read-only instead of offering edits that fail. Set `edit_token_hash` to edit that way. ([#336](https://github.com/zmre/mbr-markdown-browser/pull/336))

### New

- **iPhone and iPad app (in development).** Browse an iCloud, Dropbox or local folder with the same engine and pages, with native search, edge swipes for the browser and info panels, and a **+** for new notes. It is not on the App Store yet; developers can build it from `apple/ios`. See [iPhone and iPad](modes/ios.md). ([#341](https://github.com/zmre/mbr-markdown-browser/pull/341), [#342](https://github.com/zmre/mbr-markdown-browser/pull/342), [#343](https://github.com/zmre/mbr-markdown-browser/pull/343), [#344](https://github.com/zmre/mbr-markdown-browser/pull/344))
- **The editor keeps mbr's markdown.** Definition lists (flashcards), `[-]` and `[>]` tasks, alerts, section and heading attributes, wikilinks and math survive a save, a save rewrites only the blocks you edited, and a notice names any lines the editor would write differently. See [mbr syntax in the editor](features/editing.md#mbr-syntax-in-the-editor) and [What a save writes](features/editing.md#what-a-save-writes). ([#344](https://github.com/zmre/mbr-markdown-browser/pull/344))
- **Read-only symlink mounts.** A symlink to a folder outside the repository is served, indexed and published read-only, unless it points at the filesystem root, your home folder or a folder containing the repository. `--no-symlink-mounts` turns this off. See [Read-only symlink mounts](reference/configuration.md#read-only-symlink-mounts). ([#340](https://github.com/zmre/mbr-markdown-browser/pull/340))
- **QuickLook thumbnails.** Finder's icon and gallery views show a picture of the note, or its `cover:` or `image:`, instead of raw text. Log out and back in after installing. See [Thumbnails](modes/quicklook.md#thumbnails). ([#347](https://github.com/zmre/mbr-markdown-browser/pull/347))
- **Phones.** Pages no longer scroll sideways (wide tables scroll on their own), slides and flashcards get a floating play button, slides scale like on the desktop, the editor has Cancel and Save buttons sized for touch, and search stays above the keyboard. ([#343](https://github.com/zmre/mbr-markdown-browser/pull/343), [#344](https://github.com/zmre/mbr-markdown-browser/pull/344))

### Changed

- **One set of icons.** Buttons use Lucide outline icons with soft hover fills and 44px touch targets, replacing emoji and text glyphs. ([#348](https://github.com/zmre/mbr-markdown-browser/pull/348))
- mbr is published as five crates (`mbr-core`, `mbr-server`, `mbr-ssg` and `mbr-ffi` beside `mbr-markdown-browser`); `cargo install mbr-markdown-browser` is unchanged. ([#338](https://github.com/zmre/mbr-markdown-browser/pull/338))

### Fixed

- **Security:** moving a note could rewrite links in notes outside the repository through a symlinked folder. ([#339](https://github.com/zmre/mbr-markdown-browser/pull/339))
- QuickLook did not show relative images (`![](img/a.png)`, `![[Pasted image 1.png]]`, raw `<img>`). ([#349](https://github.com/zmre/mbr-markdown-browser/pull/349))
- `src`, `href` and `poster` in raw HTML now resolve like markdown links, so a root `README.md`'s `<img src="docs/…">` shows. ([#349](https://github.com/zmre/mbr-markdown-browser/pull/349))
- The editor deleted images without a title, replaced a standalone image's alt text, dropped code-fence info such as `title="x"`, and lost links' edge spaces. ([#344](https://github.com/zmre/mbr-markdown-browser/pull/344))
- Flashcards showed "Editing is not enabled" again after every rating when mbr was opened through a Tailscale name or a proxy. ([#336](https://github.com/zmre/mbr-markdown-browser/pull/336))
- The static build's link check reported links to media viewer pages (`/.mbr/videos?path=…`) as broken. ([#346](https://github.com/zmre/mbr-markdown-browser/pull/346))
- Pages scrolled sideways at 1280px with the sidebar docked, or with wide margin notes. ([#345](https://github.com/zmre/mbr-markdown-browser/pull/345))
- `mbr --version` and `--help` said `mbr-markdown-browser`. ([#333](https://github.com/zmre/mbr-markdown-browser/pull/333))
