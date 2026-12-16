# Changelog, global config, and the opt-in update check

Status: decided 2026-12-15. Inspiration: `github:zmre/ledgeline` (`docs/changelog.md`,
`.claude/skills/release-notes`, `scripts/release-notes-input.sh`, `scripts/release.sh notes|check`,
`crates/ledgeline-shell/src/update_check.rs`, `docs/settings/updates.md`). Our own design below;
where it differs from ledgeline, the reason is given.

## 1. Changelog

### Goal

`docs/changelog.md` is the one source of release notes: part of the manual (so it is on the docs
site and in the iOS sample vault), kept current as PRs land, and published verbatim as each GitHub
Release body.

### Shape

```markdown
---
title: Changelog
description: …
order: …
---

# Changelog

What changed in each release of mbr, newest first. Downloads: GitHub releases page. Releases
before 0.7.0: GitHub releases page.

## Unreleased

### Upgrading
### New
### Changed
### Fixed

## 0.9.0

Released 2026-12-xx.

### …
```

- Subsections in that order, each only if it has entries. **Upgrading** = anything a user must know
  or do (breaking changes, changed defaults, dropped platforms, files written differently).
  **Fixed** = bugs a user could have hit in the *previous release* (not bugs introduced and fixed
  within the same cycle).
- One bullet per user-visible change; big ones lead with a bold name and a full stop. Plain,
  matter-of-fact, no marketing. mbr's own names for things (menu paths with →, keys as `<kbd>`,
  flags and config keys in backticks). Link the doc page that explains it (relative link from
  `docs/`, checked by `tests/docs_anchors.rs`) and end main items with the PR link.
- Leave out CI, tests, benches, refactors, dependency bumps without user-visible effect, internal
  design IDs, docs-only changes (unless a whole new guide appears).
- `<!-- check: question -->` after a bullet the author (usually the AI) is unsure of. A release
  refuses to ship while any remain.
- Backfilled through **0.7.0** (0.7.0–0.7.5, 0.8.0, 0.8.1, 0.9.0). Older: link to GitHub releases.

### Keeping it current (differs from ledgeline)

Ledgeline drafts the whole entry at release time. We keep `## Unreleased` current continuously:

1. CLAUDE.md rule: a PR with a user-visible change adds its bullet under `## Unreleased`.
2. Project skill `.claude/skills/changelog/SKILL.md`, two modes:
   - **sync** (default): run `scripts/changelog-input.sh`, which lists every PR on main's
     first-parent line since the newest stable `v*` tag — mbr mostly **squash-merges** (subject ends
     `(#416)`) but has occasional merge commits (`Merge pull request #406 …`), so both are parsed —
     with title, body, commit subjects, and whether `#N` is already cited in the changelog. The AI
     verifies each uncited PR against the code/docs (PR text goes stale) and drafts the missing
     bullets, merging into the maintainer's edits.
   - **release X.Y.Z**: run sync, then rename `## Unreleased` → `## X.Y.Z`, add
     `Released YYYY-MM-DD.`, insert a fresh empty `## Unreleased`, and list remaining `check` notes.
     Never tags, pushes or publishes.

### Publishing

`scripts/changelog.sh` (bash, no deps beyond coreutils/awk):

- `notes X.Y.Z` prints the GitHub Release body: the `## X.Y.Z` section with relative doc links
  rewritten to absolute docs-site URLs (anchors kept), followed by mbr's existing downloads table and
  install text (moved out of release.yml's heredoc into the footer this script prints or keeps in the
  workflow — implementer's choice, one copy only), plus a compare link to the previous tag.
- `check X.Y.Z` fails on: no `## X.Y.Z` section, an empty section, unresolved `<!-- check` notes.
- Prerelease tags (`-rc.N`): publish the `## Unreleased` section (checked for `check` notes only).

`release.yml`: replace the "Generate release notes" step (GitHub's generate-notes API) with
`scripts/changelog.sh notes`; run `check` before any build job so a bad entry fails fast.
`scripts/bump-version.sh` runs `check` (warning, or refusal for a stable version — implementer's
choice, documented). `docs/reference/releasing.md` documents the flow.

## 2. Global (user-level) config

### Why

mbr's config was per repository only. We add a real user layer, below the repository's file.

### Location

First match wins:

| Source                                     | Path                                              |
|--------------------------------------------|---------------------------------------------------|
| `MBR_GLOBAL_CONFIG` env                    | that path; `off`/empty → no global layer          |
| `--no-global-config` flag                  | no global layer (process-wide, like `--no-edit`)  |
| Windows portable copy (`<exe>\data` usable) | `<exe>\data\config.toml` (see `webview_data.rs`)  |
| Windows                                    | `%APPDATA%\mbr\config.toml`                       |
| macOS, Linux                               | `$XDG_CONFIG_HOME/mbr/config.toml`, else `~/.config/mbr/config.toml` |

macOS uses `~/.config` rather than `~/Library/Application Support` because mbr is CLI-first and
dotfile managers (home-manager) expect it there.

### Precedence

Lowest first: compiled defaults (or `gui_defaults`) → **global `config.toml`** → repository
`.mbr/config.toml` → `MBR_*` env → CLI flags.

- The global file is **operator-trusted**, like env: anything the code trusts only from the operator
  (e.g. `reject_repo_supplied_absolute_static_folder`) accepts the global layer.
- An explicit `edit_enabled` in the global file counts as explicit.
- Not read by `Config::read_at_root` (iOS: outside the sandbox grant), QuickLook (sandboxed appex),
  or library embedders that pass their own `Config`.
- Reloaded with the rest by `LiveServer::reload` (Cmd/Ctrl+R); following the global file's changes
  with the watcher is optional.
- Hermetic tests: a process-wide switch (`disable_global_config_for_process`) and/or
  `MBR_GLOBAL_CONFIG=off` for spawned binaries, so a developer's own global config cannot change
  test outcomes.

### App-only tables

`[updates]` lives in the global file only. `Config` ignores it (it is not a repo setting); a
repository's `.mbr/config.toml` or `MBR_UPDATES__*` can never set it (WARN once if a repo file has
one). It is read and written by the update check directly.

```toml
[updates]
check_on_startup = true     # absent = not asked yet
skipped_version = "0.9.2"   # optional
```

Writes go through `toml_edit` (comments and the user's other keys preserved), atomically, creating
the folder if needed.

## 3. Opt-in update check

### When it runs

| Situation                                              | Behaviour                                         |
|--------------------------------------------------------|---------------------------------------------------|
| GUI, `check_on_startup` absent                         | Ask once (native dialog) after the first page shows |
| GUI, `true`                                            | Check in the background on each launch            |
| `-s`, `true`                                           | Check in the background; print one line if newer  |
| `-s`, absent/false                                     | Nothing (never asks)                              |
| `-b`, `--pdf`, `--check-links-only`, `-o`, QuickLook, iOS | Never                                          |
| Executable (canonical) under `/nix/store`              | Never; no question, no menu items                 |
| `MBR_NO_UPDATE_CHECK` set truthy                       | Never (fail closed on an unparsable value, like `MBR_NO_SYMLINK_MOUNTS`) |
| Built without the `update-check` feature               | Never (the flake builds without it)               |

### The request

`GET https://api.github.com/repos/zmre/mbr-markdown-browser/releases/latest` (never drafts or
prereleases): reqwest + rustls, https only, no redirects followed off GitHub, `User-Agent: mbr` (no
version), no auth/cookies/query, 10 s timeout, body capped at 1 MiB. Off the event loop / startup
path entirely. Failure (offline, rate limit) is silent (DEBUG log) and retried next launch.

Newer = semver-greater than `CARGO_PKG_VERSION` and not a prerelease; skipped if
`<= skipped_version`. The page opened is the API's `html_url` only if it starts with
`https://github.com/zmre/mbr-markdown-browser/releases/` (no `..`, query or fragment), else
`…/releases/latest`.

### Install channel

| Channel   | Detection (canonical `current_exe`)                     | Extra text in the dialog               |
|-----------|---------------------------------------------------------|----------------------------------------|
| Nix       | under `/nix/store`                                      | (never checks)                         |
| Homebrew  | a `Caskroom/mbr` folder under `/opt/homebrew` or `/usr/local` and the exe inside `MBR.app` | "Upgrade with `brew upgrade --cask mbr`." |
| Cargo     | under `$CARGO_HOME/bin` (else `~/.cargo/bin`)           | "Upgrade with `cargo install mbr-markdown-browser --locked`." |
| Packaged  | anything else (DMG, MSI, zip, tarball)                  | —                                      |

### GUI

- **First launch** (no answer): native `rfd` dialog, "Check for new versions of mbr at startup?" /
  "mbr asks GitHub for the latest version number. Nothing about you or your notes is sent."
  Buttons **Yes, check** / **No**; closing = No. The answer is written to `[updates]`. Shown after
  the first page has loaded, never blocking startup.
- **Newer version**: native dialog "mbr X.Y.Z is available (you have A.B.C)." + channel hint.
  Buttons **Open release page** (via `external_open`), **Not now**, **Skip this version** (writes
  `skipped_version`).
- **Menu**: **Check for Updates…** (runs now even when startup checks are off; also reports "You're
  up to date" and failures) and a **Check for Updates at Startup** check item, in the app menu on
  macOS and the Help menu elsewhere. Absent on Nix / feature-off builds.

### Server

With `check_on_startup = true`: one line printed beside the startup banner when a newer, unskipped
version exists, e.g. `mbr 0.9.2 is available (you have 0.9.1): <url>`. Never asks, never writes.

### Docs and tests

- `docs/features/updates.md` (with the `**Works in:**` line), rows in `features/index.md`;
  `docs/reference/configuration.md` (global config file, `[updates]`, `MBR_GLOBAL_CONFIG`,
  `MBR_NO_UPDATE_CHECK`); `docs/reference/cli.md` (`--no-global-config`).
- Unit tests for channel detection (pure `channel_for(exe, cargo_home, caskroom_exists, env_off)`),
  version compare/skip, release parse, URL check, the global-path resolution (pure, per platform),
  layer precedence, `[updates]` read/write preserving comments, and that a repo file cannot set
  `[updates]`. Proptests where they fit (URL check, version compare).
