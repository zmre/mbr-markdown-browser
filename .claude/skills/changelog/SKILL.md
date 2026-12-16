---
name: changelog
description: Keep docs/changelog.md current. "sync" (the default) drafts bullets under `## Unreleased` for every PR merged since the last stable release that the changelog doesn't cite yet; "release X.Y.Z" turns `## Unreleased` into the version's entry before the version bump. Use when a PR with a user-visible change lands, when asked to update the changelog or release notes, or when preparing an mbr release.
---

# Keeping the changelog

`docs/changelog.md` is the one source of mbr's release notes. It is a page of the manual (so it is on the docs site and in the iOS sample vault), and the release workflow publishes a version's section verbatim as the GitHub Release body: `scripts/changelog.sh notes X.Y.Z` prints exactly what will be published. The whole flow is in `docs/reference/releasing.md`.

`## Unreleased` at the top is kept current as PRs land, not written all at once at release time. You draft; the maintainer reviews and edits. **Never tag, push, publish or create a GitHub release as part of this skill**, and never bump the version (that is `scripts/bump-version.sh`, which the maintainer runs).

## Mode: sync (default)

1. **Gather the input.**

   ```sh
   scripts/changelog-input.sh > /tmp/changelog-input.md             # newest stable v* tag..HEAD
   scripts/changelog-input.sh --uncited > /tmp/changelog-input.md   # only PRs not cited yet
   scripts/changelog-input.sh v0.8.1 v0.9.0 > /tmp/changelog-input.md
   ```

   It lists every PR on main's first-parent line in the range (squash merges ending `(#N)` and `Merge pull request #N` commits both count), with its title, description and commit subjects, and marks each **cited** (the changelog already links `#N`), **UNCITED**, or a release bump (no entry needed). It needs `gh` for PR descriptions; without it you get the commit messages, which are usually enough.

2. **For each UNCITED PR, check the change itself, not just its description.** PR text goes stale: a "still to do" list may be done by merge time, a later PR may undo or rename an earlier one, a description may list things that were dropped. Read the commit bodies (`git log -1 --format=%B <sha>`), the diff where it matters, and the docs page it touched. Confirm option names, defaults, keys and menu paths against the code or `docs/reference/`. Describe what a user upgrading from the last release gets, not the history of how it got there.

3. **Decide whether it gets a bullet at all** (see "What goes in"). Many PRs don't: CI, dependency rounds without a visible effect, refactors. A PR can also be folded into an existing bullet, with its link added beside the other.

4. **Merge into `## Unreleased`**, under the right subsection, keeping everything the maintainer already wrote there. Don't reword their bullets; add to them only to fix a fact, and say so in your report.

5. **Check the result.**

   ```sh
   scripts/changelog.sh check unreleased     # fails on <!-- check --> notes
   cargo test --test docs_anchors           # every #fragment link lands on a real heading
   ```

   Also make sure every linked page exists (the test checks fragments, not files).

6. **Report**: the bullets you added, each `<!-- check: … -->` note you left, and the PRs you deliberately left out, so the maintainer can disagree.

## Mode: release X.Y.Z

Run before `scripts/bump-version.sh X.Y.Z`, which refuses until this entry is ready.

1. Run **sync** first, so nothing merged is missing.
2. Rename `## Unreleased` to `## X.Y.Z`, add `Released YYYY-MM-DD.` (today's date, or the date the maintainer names) as its first line, and insert a fresh, empty `## Unreleased` above it.
3. Re-read the whole entry as one release: drop a **Fixed** bullet for a bug that was introduced and fixed within this same cycle (it never reached a user), merge bullets that describe one feature from several PRs, and put upgrade steps under **Upgrading**.
4. Run `scripts/changelog.sh check X.Y.Z` and `scripts/changelog.sh notes X.Y.Z | head -60` (the published body). List every remaining `<!-- check -->` note: the check, and so the release, refuses while any remain. Resolving them is the maintainer's call unless you can verify the answer in the code.
5. Stop there. Committing, the version bump, tagging and pushing are the maintainer's.

A prerelease (`X.Y.Z-rc.N`) needs no rename: it publishes `## Unreleased` as it stands.

## What goes in

Subsections, in this order, each only if it has entries:

- `### Upgrading`: anything a user must know or do when upgrading: breaking changes, changed defaults, dropped platforms, files written differently, template or config changes that need action, a higher Rust version for `cargo install`, API changes for apps that embed mbr.
- `### New`: features, new settings, flags and pages.
- `### Changed`: behaviour that differs and isn't a fix.
- `### Fixed`: bugs a user could have hit **in the previous release**. A bug introduced and fixed within this cycle is not a fix; leave it out.

Leave out: CI, tests, benches, fixtures, refactors, formatting, dependency bumps with no user-visible effect, internal design or work-package IDs (`M14`, `MD5`, `D9`), docs-only changes (unless a whole new guide appears), and internal wire shapes. Developer-facing changes do count when they reach people outside this repo: CLI flags, config keys, the published crates' API, the embedding contract (tao/wry versions), the MSRV.

## Style

- Plain and matter-of-fact: what changed and where to find it. No marketing ("powerful", "seamless", "we're excited"), no exclamation marks.
- One bullet per user-visible change. A big one starts with a bold name and a full stop (`- **PDF export.** …`) and runs one to three sentences; small ones need no bold lead.
- mbr's own names: menu paths with → (**File → Save as PDF…**), keys as `<kbd>c</kbd>` (`<kbd>Cmd</kbd>+<kbd>R</kbd>`), flags, config keys, frontmatter fields and file names in backticks (`--pdf`, `[calendar]`, `template:`, `.mbr/user.css`). Say when something is GUI-, iOS-, Windows- or server-only, or only for apps that embed mbr.
- Link the page that explains it, relative from `docs/` with the `.md` extension (`[Calendar](features/calendar.md#the-calendar-overlay)`). `changelog.sh notes` turns these into docs-site URLs for GitHub. Use the heading's real id: `slugify` keeps doubled dashes (`Concentric (FSRS)` → `#concentric--fsrs`), which `cargo test --test docs_anchors` catches.
- End a main item with its PR link: `([#386](https://github.com/zmre/mbr-markdown-browser/pull/386))`; several PRs go together, comma-separated. Small follow-ups may omit it.
- Keep it short. A busy release fits in ten to twenty bullets.
- After a bullet you couldn't confirm (behaviour you couldn't verify, whether something is breaking), put `<!-- check: the question -->` on the same or the next line. Never leave one in a released section on purpose: the release refuses to ship while any remain.
