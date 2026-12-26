---
title: Review notes improvements (plan)
---

# Review notes improvements (plan)

Status: approved 2026-12-24, implemented 2026-12-26 (as one PR, not three).

This plan covers three problems: Delete does nothing on a note's inline card,
notes on deleted files pile up, and copying takes every file's notes when you
want one file's. The choices made in review are in
[Decisions](#decisions).

## What you will see

| Problem            | Today                                            | After                                                                       |
|--------------------|--------------------------------------------------|-----------------------------------------------------------------------------|
| Inline delete      | Nothing happens in the Mac app                   | The card's Delete button becomes **Really delete?** / **Cancel**             |
| Notes on lost files | You delete them one at a time                   | One line in the panel offers to delete all of them                          |
| Copying            | Always every note in every file                  | The panel opens on **This file**, and Copy takes what the panel is showing  |

## 1. Inline delete

### Cause

The card calls `window.confirm()`
(`components/src/mbr-review.ts:670`). The macOS webview only shows that dialog
if the host app supplies it. wry 0.58.2 does not, so macOS answers "no" without
showing anything, and the note stays. We confirmed the answer by running a
script in the same webview through `mbr --pdf`. In Chromium, a "no" leaves the
card and the note exactly as reported, and a "yes" deletes the note.

### Fix

Use the same two steps the panel's cards already use. Clicking **Delete** swaps
the two buttons for **Really delete?** and **Cancel**.

- Clicking Delete pins the card, so it cannot disappear while you move the mouse.
- Esc, Cancel or a click elsewhere backs out.
- Focus moves to **Cancel**, so a stray Enter does not delete anything.

In the panel, Esc currently closes the whole panel when a card is waiting for
its confirmation. It will cancel the confirmation first, as it already does for
Clear all.

### The same fault elsewhere

Four other places use native dialogs, and all of them fail in the Mac app:

| Where                                             | Effect in the Mac app today                                      |
|---------------------------------------------------|------------------------------------------------------------------|
| Editor: a save that must rewrite the whole note   | The save is always refused with "Not saved."                     |
| Task or flashcard changed on disk                 | The offer to reload never appears                                |
| Task checkbox write failed                        | No message                                                       |
| New note could not be created                     | No message                                                       |

The editor one matters most, because it can block a save. I propose one small
in-page dialog helper that replaces all of these calls, plus a test that fails
if `window.confirm`, `alert` or `prompt` is used in `components/src` again. This
would be a separate PR.

## 2. This file or all files

The panel gets two tabs under its title. The list, **Copy**, **Clear** and "Show
markdown" all act on the selected tab, so you copy exactly what you see.

```text
┌──────────────────────────────────────────────────────┐
│ Review notes                     [Copy] [Clear]   ✕  │
│ [ This file  3 ]  [ All files  12 ]                  │
├──────────────────────────────────────────────────────┤
│ docs/guide.md                                     3  │
│   ISSUE     :14   "the quoted text"   Edit  Delete   │
│   ...                                                │
└──────────────────────────────────────────────────────┘
```

- The panel opens on **This file** when the current page has notes. Otherwise it
  opens on **All files**. On pages that are not notes, such as folder listings,
  the tabs are hidden and the panel shows all files.
- Copying the current file's notes is `R` then `c`.
- `a` switches tabs. `c` copies the selected tab.
- After a copy, the status line names what was copied: "Copied 3 notes from
  guide.md" or "Copied 12 notes from 5 files".
- In **All files**, each file heading gets a small copy button for that file.
- **Clear** follows the tab too, and its confirmation says so: "Delete 3 notes in
  guide.md?" or "Delete all 12 notes in 5 files?". The confirmation gets its own
  full-width row. On a phone-width window it currently pushes the close button
  out of place.

The export format does not change. `formatReview()` already accepts any subset
of notes and numbers it from 1. The floating button's badge keeps counting all
files.

I considered two copy buttons ("Copy this file" and "Copy all") instead of tabs.
That is less work, but the list, "Show markdown" and Clear would still cover all
files, so the buttons and the list would disagree.

## 3. Notes on files that are gone

**All files** shows one line above the list when there is something to clean up:

```text
┌──────────────────────────────────────────────────────┐
│ 3 notes are on 2 files that no longer exist. [Delete…]│
├──────────────────────────────────────────────────────┤
│ docs/old-plan.md      file not found              2  │
```

- **Delete…** asks for confirmation and lists the file names. Copying first is
  still possible from each heading.
- Each missing file's heading has a "file not found" label.
- When **This file** is selected, the **All files** tab shows a small dot if
  missing files exist.
- mbr never deletes these notes by itself. A file can be missing for a short time
  because you switched git branches or unmounted a drive.
- Notes whose quoted text is gone from a file that still exists are not included.
  They keep their current "stale" label.

### How mbr decides a file is gone

The page index (`site.json`) is not reliable enough on its own. Files in ignored
folders open normally but are not listed. Renamed files stay listed until mbr
restarts, because of the bug below.

When the panel opens, it will ask the server about each file that has notes, a
few at a time, with a `HEAD` request for its page. A 404 means gone. Any other
answer, including a network error or a 503 for a note still downloading from
iCloud, means "don't know", and mbr offers nothing for that file. The request
uses the address in the index when the file is listed there, and otherwise the
address derived from its path.

mbr checks again right before deleting. It deletes by note id, so a note you add
in another window during the confirmation survives.

A renamed file's notes appear as missing. mbr has no record linking the old name
to the new one, so it cannot move them.

One case needs a guard. When the iOS app opens a single file, every other file
looks missing. The cleanup line stays hidden there.

### Index bug to fix alongside

Renaming a note, or moving it out of the repository, leaves the old name in
`site.json` until mbr restarts. We reproduced it. The file watcher reports a
rename as "modified", and the index ignores a modified file it cannot find
(`crates/mbr-core/src/repo.rs`, the `Modified` arm of `index_file_change`).
Everything that reads `site.json` can show the dead entry, not only review notes.

The fix treats "modified, but no longer there" as deleted. A file that exists but
has not downloaded must not count as deleted. Folder renames also need every
entry under the old folder removed. This would be its own PR with regression
tests.

## Work breakdown

| PR | Contents                                              | Main files                                                                                 |
|----|-------------------------------------------------------|--------------------------------------------------------------------------------------------|
| 1  | Inline delete, tabs, scoped copy and clear, cleanup line | `mbr-review.ts`, `review/mbr-review-panel.ts`, `review/file-url.ts`, `review-store.ts`, `theme.css` |
| 2  | Renamed and moved files leave the index               | `repo.rs`, `watcher.rs`                                                                    |
| 3  | Replace the remaining native dialogs                  | a new dialog helper, `stale-note.ts`, `editor-crepe.ts`, `mbr-task-doc.ts`                 |

PR 1 does not depend on PR 2, because it asks the server instead of trusting the
index.

Implementation notes for PR 1:

- `review-store.ts` gains `removeMany(ids)`: one storage write and one redraw,
  with the same re-read-before-write rule as `remove`.
- The review chunk may not import `shared.ts` or `review-store.ts`. The file check
  is therefore a service that `<mbr-review>` passes in as a property, as it
  already does for `resolveHref`.
- `site.json` entries do carry `raw_path`, the source path. The comment in
  `file-url.ts` says they do not, and needs correcting.

## Tests and docs

- **Inline card:** Delete arms, the second click deletes, and Cancel and Esc back
  out. No current test covers this button. One test makes `window.confirm` return
  `false`, as the Mac app does.
- **Tabs:** the default tab with and without notes on the page, and that copy,
  Show markdown and clear all follow the tab.
- **Missing files:** 404, 200 for an unlisted file, 503 and a network error, plus a
  note added in another window during the confirmation.
- **By hand:** the Mac app, and a 390px-wide window in light and dark.
- **Docs:** `docs/features/review.md`, `docs/reference/keyboard-shortcuts.md`, the
  `?` help list and the changelog.

## Decisions

Settled in review on 2026-12-24.

1. **Tabs**, not two copy buttons.
2. **The panel opens on This file** when the current page has notes. Copying
   everything takes one more key.
3. **All three PRs are included.**
