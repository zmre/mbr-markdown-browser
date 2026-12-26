---
title: Updating Ledgeline Reports
description: A button on Ledgeline reports that refreshes their charts and tables with ledgeline-reporter, from the mbr app window
order: 18
---

# Updating Ledgeline Reports

**Works in:** GUI, with editing on. Not in server mode (`mbr -s`), static builds, QuickLook, the iOS app or applications that embed mbr.

A [Ledgeline Reporter](https://github.com/zmre/ledgeline) report is a note with
`type: report` in its frontmatter and `ledgeline-report` code blocks. The blocks
hold queries; `ledgeline-reporter` runs them and writes the resulting charts and
tables into the note. mbr shows those charts and tables, and hides the queries
([collapsed code blocks](../markdown/code.md#collapsed-code-blocks)).

When `ledgeline-reporter` is installed, a report also gets a refresh button in
the header, beside the one for slides and flashcards: **Update charts and
tables**. Press it and mbr runs `ledgeline-reporter embed` on that one note, then
shows the new version. There is no keyboard shortcut.

| What happened | What you see |
|---------------|--------------|
| The note was updated | The page reloads and says "Report updated" |
| Nothing changed | "Report is already up to date" |
| Some blocks failed | The page reloads, and a dialog shows the tool's messages |
| The update failed | A dialog shows the tool's messages; the note is as it was |

mbr waits up to two minutes. While the tool runs, saving the same note from
mbr's editor waits for it. If another program changes the note in the meantime,
mbr tries once more before it tells you.

## When the button is there

All of these must be true:

- The page is in the mbr app window, and editing is on (it is by default; see
  [In-Browser Editing](editing.md)).
- The note has `type: report` and at least one `ledgeline-report` block.
- mbr found `ledgeline-reporter`.

mbr needs no other program for anything else, and nothing changes if you do not
have this one: the button is not there.

## Allowing a folder

The first time you press the button in a folder, a system dialog asks:

> **Let mbr update reports in "finance-notes"?**
>
> mbr will run ledgeline-reporter on reports in this folder. A report can read
> any ledger file your account can read and copy its data into the note. Only
> allow this for folders whose notes you trust.

Nothing runs until you choose **Allow**. mbr remembers that answer for the
folder you opened, and only that one: another folder, or a folder inside it that
you open by itself, is asked about separately. **Cancel** is not remembered, but
mbr waits ten seconds before it asks again, and after three times it stops
asking until you restart it. (A page can press the button too, so mbr does not
let one ask over and over.)

On Windows and Linux the buttons are Yes and No.

To take an answer back, remove the folder from `approved_folders` in your
[global config file](../reference/configuration.md#ledgeline-reporter). If that
file is turned off or cannot be changed, mbr remembers your answer until you quit
it, and the dialog says so.

## Where mbr looks for the tool

1. The `path` you set, if any: see
   [`[ledgeline_reporter]`](../reference/configuration.md#ledgeline-reporter).
2. The folders in `PATH`.
3. The usual folders for Nix, Homebrew and Cargo. A Mac app started from the Dock
   does not get the `PATH` your terminal has, so this is how it finds the tool.

A copy inside the folder you have open is never used, since it would come from
the notes and not from you. mbr looks when it opens a folder and again when you
press `Cmd+R` (`Ctrl+R`), so after installing the tool press that.

`ledgeline-reporter` needs `hledger`, and looks for it in the same places.

## If it does not work

- **No button.** Check the three conditions above. `mbr -g -v` logs
  where it found `ledgeline-reporter`, or that it did not.
- **"Operation not permitted" on a Mac.** macOS asks before an app reads
  Documents, Desktop, Downloads or iCloud Drive, and the tool counts as mbr. If
  you said no earlier, allow it in System Settings, Privacy & Security, Files and
  Folders.
- **"Another program changed the note".** Something else, such as a sync program,
  wrote the note twice while it was being updated. Try again.
