---
title: Update reports from mbr (plan)
---

# Update reports from mbr (plan)

Status: approved 2026-12-24, implemented 2026-12-26.

A button in the page header runs `ledgeline-reporter embed <file>` on the report
you are reading, which adds or refreshes its charts and tables. The choices made
in review are in [Decisions](#decisions).

## What you will see

The button sits beside the slides and flashcards buttons, with a refresh icon and
the tooltip "Update charts and tables". It appears when all of these are true:

- You are in the mbr app window, and editing is on.
- The note is `type: report` and has a `ledgeline-report` block. The tool refuses
  any other note type.
- mbr found `ledgeline-reporter`.

Pressing it shows a spinner, and then one of these:

| Result                                | What mbr does                                                          |
|---------------------------------------|------------------------------------------------------------------------|
| Updated                               | Reloads the page and shows "Report updated"                            |
| Nothing changed                       | Shows "Report is already up to date"                                   |
| Updated, but some blocks failed       | Reloads the page and shows the tool's messages in a dialog             |
| Failed                                | Shows the tool's messages in a dialog                                  |
| The note changed while the tool ran   | Tries once more, then reports it                                       |

In our tests a small journal took about 0.04 seconds, and 50,000 transactions with
10 blocks took about a second.

There is no keyboard shortcut in the first version. `p` means "play", and this
button writes to your file.

## The main risk

A note chooses which ledger the tool reads. We tested a note containing
`journal: ~/2026.journal`, and the tool copied that file's data into the note. So
a report in someone else's repository can name your books.

A button press alone does not protect you. By default mbr runs scripts that a note
contains, and a script could trigger the update without a click, read the result
and send it somewhere.

The plan handles this in two ways.

### It works only in the app window

The page asks the app through the same private channel that "reveal in Finder" uses
(`mbr:reveal:`), not through a web address. `mbr -s` therefore gains nothing that
someone on the network could call. mbr's code already states this rule: a process
answering web requests must never be induced to start applications on its host
(`src/errors.rs`).

### You approve each folder once

The first time you press the button in a repository, mbr shows a system dialog:

> **Let mbr update reports in "finance-notes"?**
>
> mbr will run ledgeline-reporter on reports in this folder. A report can read any
> ledger file your account can read and copy its data into the note. Only allow
> this for folders whose notes you trust.
>
> [Allow] [Cancel]

A script cannot press a button in a system dialog. mbr remembers **Allow** for that
folder. **Cancel** is not remembered.

I ruled out limiting reports to journals inside the repository, because keeping
notes in one folder and the books in another is a normal setup.

### macOS may ask as well

You do not need to locate any files. The mbr app is not sandboxed, so it and the
tools it starts can open files by path. macOS does protect some places, such as
Documents, Desktop, Downloads, iCloud Drive and external drives. If your ledger is
in one of them, macOS may show its own "MBR would like to access files in..."
prompt the first time. It may ask again after an mbr update, because the app is not
signed with a developer certificate.

If you refuse that prompt, the tool cannot read the ledger. When the failure
message says the operation is not permitted, mbr's dialog adds where to allow it:
System Settings, Privacy & Security, Files and Folders.

## Finding the tool

mbr looks in this order:

1. A path you set, either `path` in the `[ledgeline_reporter]` table of
   `~/.config/mbr/config.toml` or `MBR_LEDGELINE_REPORTER`. Setting it to `off`
   disables the feature.
2. `PATH`.
3. The usual install folders: your Nix profiles, Homebrew and `~/.cargo/bin`.

Step 3 is needed because an app opened from Finder or the Dock normally gets a
short `PATH` without those folders. With a copy in a Nix profile, for example, the
button could otherwise be missing there and present when you start mbr from a
terminal.

A repository's own `.mbr/config.toml` cannot set the path. If it tries, mbr ignores
the setting and logs a warning, as it does for `[updates]`. mbr also skips relative
`PATH` entries and any copy of the tool inside the repository itself.

## How it works

1. The page sends `mbr:update-report:` and the note's path within the repository.
2. The app checks that editing is on, then applies the checks "reveal in Finder"
   uses: the path is inside the repository, not hidden, and a real file. It also
   refuses read-only symlinked folders and anything that is not a markdown note.
3. If the folder is not approved yet, the app shows the dialog.
4. It runs `ledgeline-reporter embed <absolute path>` directly, without a shell. It
   gives the tool no input, limits how much output it keeps, allows one run at a
   time, and stops the tool after two minutes.
5. It holds mbr's write lock for that note while the tool runs, so a checkbox click
   or an editor save waits instead of colliding. The tool also refuses to write if
   another program changed the note in the meantime.
6. The app reloads the page and then shows the result. The result comes from the
   app, not the page, so a live reload partway through cannot lose it.

The tool uses exit code 1 both for "failed" and for "updated, but a block failed".
mbr tells them apart by reading the tool's `<path>: updated (...)` line.

### What changes in your note

The tool rewrites only its own marked regions and the `modified:` date. Images go
inline or into a `<note>.snapshots/` folder, following your existing setting. mbr
does not pass `--images`, `--prune` or `--root`, so the result matches what you get
in a terminal.

## Changes to ledgeline-reporter

None are required for the first version. These would help, most useful first:

1. **`--json` output**, with whether the note was written, each block's error and
   any files read from outside the folder. mbr could then stop reading message text.
2. **Separate exit codes** for "updated with failed blocks" and "note changed while
   running".
3. **A notice when `embed` reads outside the folder.** `query` already prints one.
4. **`--inside-only`**, which refuses journals outside the folder. This has to exist
   before `mbr -s` could offer the button.

`reporter/MBR-CHANGES.md` says mbr never runs Ledgeline, so it needs updating.

## Work breakdown

| Step | Contents                                                       | Main files                                                             |
|------|----------------------------------------------------------------|------------------------------------------------------------------------|
| 1    | Find the tool, read the setting, remember approved folders     | new `src/report_update.rs`, `global_config.rs`, `config.rs`            |
| 2    | Request check, dialog, running the tool, reload and result     | `src/browser.rs`, `src/report_update.rs`, a lock method in `mbr-server` |
| 3    | The button, its icon and the page flag                         | new `components/src/mbr-report.ts`, `_nav.html`, `_head.html`, `server.rs` |
| 4    | Docs and changelog                                             | a new `docs/features/` page, `configuration.md`, `gui.md`, `CLAUDE.md` |

All of it can go in one PR. Notes for whoever builds it:

- The code belongs to the root package's `gui` feature. The render core, server,
  static builds, QuickLook and iOS app gain no code that starts a process.
- This is the first place mbr runs another program. `CLAUDE.md` and four other
  places say it never does. They need to say that mbr needs no other program, and
  runs this one only when you ask.
- Approved folders are saved in the global config file, as `[updates]` is. If that
  file is read-only, for example because Nix manages it, the approval lasts until
  mbr quits, and the dialog says so.
- In a window under 600px wide, the button stays in the header instead of becoming
  a floating button. That avoids a third button stacked in the corner.
- Host apps that embed mbr do not get the button.
- On Windows, start the tool without a console window.

### A small bug to fix alongside

mbr's code highlighter reads a language name only up to the first hyphen, so on a
report it sees `ledgeline`. It then asks a public CDN for a highlighter with that
name, as it does for any language it does not know. I found this by reading
`components/src/mbr-hljs.ts`, and have not watched the request happen.

The name `ledgeline-report` stays as it is. Removing the hyphen or using an
underscore would not help, because mbr would ask the CDN for the new name instead.
It would also break existing reports, and the name appears in more than 100 files
in the ledgeline repository. Hyphens are normal in language names, for example
`python-repl`.

The fix has two parts. mbr reads the whole name, which also corrects names like
`python-repl`, and it never looks for a highlighter for `ledgeline-report`.

## Tests

- **Fake tool:** a stand-in executable covers updated, unchanged, updated with
  errors, failed, changed during the run, too much output, and a run that never ends.
- **Request check:** paths outside the repository, hidden paths, read-only folders,
  notes with editing off, and requests with no app window.
- **Settings:** the lookup order, and a repository config that tries to set the path.
- **Approval:** nothing runs before Allow, Cancel is not saved, and one folder's
  approval does not cover another.
- **Button:** shown and hidden for each condition above, and beside the slides button.
- **By hand:** the Mac app opened from the Dock, with the real tool and invented
  ledger data.

## Decisions

Settled in review on 2026-12-24.

1. **App window only.** `mbr -s` does not get the button.
2. **Approve each folder once**, in a system dialog.
3. **Build against the current `ledgeline-reporter`.** Its improvements are in
   progress separately, and mbr does not wait for them.
4. **Keep the name `ledgeline-report`**, and fix mbr's highlighter instead.
