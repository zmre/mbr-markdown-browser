---
title: GUI Mode
description: Native browser window with mbr -g
order: 1
---

# GUI Mode

GUI mode launches a native desktop window with an embedded web view, providing a dedicated markdown browsing experience.

## Launching

```bash
mbr -g /path/to/notes
```

If no path is provided, mbr uses the current directory.

### Windows

On Windows, start mbr from the Start Menu (after installing the `.msi`, whose
last page can also start it) or by double-clicking `mbr.exe`: each asks which
folder or markdown file to open. With the installer, **Open with → mbr** on a `.md` file opens that note
(`mbr.exe -g "<file>"`), and **Open in mbr** on a folder's right-click menu
opens the folder. See [Installation](../getting-started/index.md#windows).

`mbr.exe` is a windowed program, so no console window appears beside it.
Started from a terminal it attaches to that terminal: output and errors still
print there, and redirected output (`mbr --pdf note.md --output - > note.pdf`)
still goes where it was sent. The shell does not wait for a windowed program,
though, so the prompt returns before mbr's output; use `start /wait mbr …` (cmd)
or `Start-Process -Wait mbr …` (PowerShell) to wait for it and see its exit
code. If the window cannot start, the error is also shown in a dialog.

The window needs the Microsoft Edge WebView2 Runtime, which ships with
Windows 11 and current Windows 10. Where it is missing, mbr shows a dialog
saying so instead of a window (and `mbr --pdf` refuses with the same message,
exit code 2); install the **Evergreen** runtime from
[Microsoft](https://developer.microsoft.com/microsoft-edge/webview2/) and start
mbr again.

The window's browser data (WebView2's profile: page storage such as review
notes and preferences, caches) is kept per user in
`%LOCALAPPDATA%\mbr\WebView2`, never beside `mbr.exe`, so mbr runs from
Program Files or any other read-only folder — unless the copy is portable.

#### Portable copies

A folder named `data` beside `mbr.exe` makes that copy portable: its browser
data goes to `data\WebView2` instead, so it travels with the folder (a USB
stick, a synced tools folder). The portable zip ships with one; the installer
never creates one. To stop, delete the `data` folder (its browser data goes
with it).

* If `data` cannot be written to (the zip unpacked into Program Files, a
  read-only share), mbr logs a warning and uses `%LOCALAPPDATA%\mbr\WebView2`
  as an installed copy would.
* Only browser data lives there. Your notes, and each notes folder's
  `.mbr\config.toml`, stay in the notes folder either way.
* An installed copy and a portable one keep **separate** browser data, so
  review notes and preferences made in one do not appear in the other.
* WebView2 reads and writes its profile constantly; keep the folder on a local
  disk or a reasonably fast USB drive rather than a network share.

## Features

### Native Menu Bar

mbr provides platform-appropriate menus:

**macOS:**
- **mbr** menu: About, Preferences, Quit (Cmd+Q)
- **File**: Open… (Cmd+O), Print… (Cmd+P), Save as PDF… (Shift+Cmd+P)
- **Edit**: Copy, Paste, Select All, Copy Page as Rich Text, Copy Page as Markdown, Find… (Cmd+F), Find Next (Cmd+G), Find Previous (Shift+Cmd+G)
- **View**: Reload (Cmd+R), Toggle DevTools (Cmd+Option+I)
- **History**: Back (Cmd+[), Forward (Cmd+])
- **Window**: Minimize, Zoom, Close (Cmd+W)

**Windows/Linux:**
- **File**: Open… (Ctrl+O), Print… (Ctrl+Shift+P), Save as PDF… (Ctrl+Alt+P), Exit
- **Edit**: Copy, Paste, Select All, Copy Page as Rich Text, Copy Page as Markdown, Find… (Ctrl+F), Find Next (F3), Find Previous (Shift+F3)
- **View**: Reload, Toggle DevTools
- **History**: Back, Forward

### Find in Page

GUI mode has no browser chrome, so Cmd+F/Ctrl+F has nothing to open — the webview
underneath (WKWebView, WebView2 or WebKitGTK) ships no find bar of its own, and wry
exposes no find API. mbr therefore provides its own, opened from the **Edit** menu.

It highlights every match, shows a "3 of 17" counter, and supports case-sensitive
matching. `Enter`/`Shift+Enter` step through matches while the bar is focused, and `Esc`
closes it. Multi-word queries match across soft-wrapped lines but never across a
paragraph or other block boundary.

This bar exists **only** in GUI mode. Server mode (`mbr -s`) and static builds never
include it, so your browser's native find is left untouched.

### Keyboard Shortcuts

**Window Controls:**

| Action | macOS | Windows/Linux |
|--------|-------|---------------|
| Open folder or file | Cmd+O | Ctrl+O |
| Reload settings and page | Cmd+R | Ctrl+R |
| Print… | Cmd+P | Ctrl+Shift+P |
| Save as PDF… | Shift+Cmd+P | Ctrl+Alt+P |
| Go Back | Cmd+[ | Alt+Left |
| Go Forward | Cmd+] | Alt+Right |
| Close Window | Cmd+W | Ctrl+W |
| Quit | Cmd+Q | Alt+F4 |
| Developer Tools | Cmd+Option+I | Ctrl+Shift+I |

**In-Page Navigation:**

| Key | Action |
|-----|--------|
| `-` | Open file browser sidebar |
| `/` | Open search dialog |
| `Escape` | Close sidebar or search |
| `↑` / `↓` | Navigate items |
| `Enter` | Open selected |

See [Server Mode: File Browser Sidebar](../features/browsing.md#file-browser-sidebar) for full details on the browser panel.

### Live Reload

When files change on disk, the GUI automatically reloads the current page. This enables a smooth writing workflow:

1. Open your notes in mbr GUI
2. Edit files in your preferred editor
3. See changes instantly in mbr

Saving `.mbr/config.toml` applies the new settings too, without restarting
mbr. **Cmd+R** (Ctrl+R on Windows and Linux) reloads the configuration and
templates, then the page you are on. See
[Reloading Configuration](../reference/configuration.md#reloading-configuration).

### In-Browser Editing

Editing is **on by default** in the GUI: the pencil button (or `e`) opens the editor,
task checkboxes write through, and flashcard reviews are recorded. The window
talks to mbr on 127.0.0.1, so no token is needed (writes are still CSRF- and
Host-checked).

To browse read-only, set `edit_enabled = false` in the repository's
`.mbr/config.toml`, set `MBR_EDIT_ENABLED=false`, or launch with `--no-edit`.
The default and `--no-edit` apply to every folder you open in the window, not
just the first. If the GUI is bound to a non-loopback `--host` without an
`edit_token_hash`, editing stays off. See [In-Browser Editing](../features/editing.md).

### Save as PDF

**File → Save as PDF…** writes the page on screen to a PDF file without a print
dialog: pick a name (the page title is suggested), and mbr renders the page in
a hidden view of its own — the window you are reading is left alone — waits for
diagrams, math, highlighting and images, and saves. A toast reports "Saved
*name*.pdf"; a failure opens a dialog naming the cause. The item is greyed out
while the in-browser editor is open, since the export reads the note from disk
and unsaved edits would be missing. Paper, margins and page numbers come from
the repository's [`[pdf]` settings](../reference/configuration.md#pdf-export-settings).
The same export runs from the command line as `mbr --pdf note.md`. See
[PDF Export](../features/pdf-export.md).

### Switching Directories or Opening a File

Use **File → Open…** (Cmd+O) to switch to a different markdown repository, or open a
single markdown file, without restarting mbr.

On macOS this shows one dialog that accepts either a folder or a markdown file — the
same combined picker Xcode's own Open dialog uses. On Windows and Linux, where the
native file picker cannot offer both at once, a short prompt asks which kind of dialog
to open first. Picking a file opens directly to that file's rendered page rather than
the repository root it belongs to.

A link in a note to a file outside the open folder (`~/src/app/TODO.md`, or a
`../` path above the folder's root) leads to a page with an **Open…** button,
which shows this same dialog starting in that file's folder; see
[Links outside the folder](../features/links.md#links-outside-the-folder).

### Finding a Note on Disk

When something else launched mbr on a note (an editor, a script, an AI tool),
the window may be the only place you can see it. In the info panel (`Ctrl+G`),
the **File** label under Document Info has a folder button beside it that shows
the file selected in your file manager:

| Platform | What the button does |
|----------|----------------------|
| macOS | Reveals the file in **Finder** (`NSWorkspace`) |
| Windows | Opens its folder in **Explorer** with the file selected (`SHOpenFolderAndSelectItems`) |
| Linux | Asks the file manager to show it (`org.freedesktop.FileManager1`, which Nautilus, Dolphin, Nemo, Caja and Thunar implement); without one, opens the containing folder with your default handler |

On any other platform it is a copy button instead, and copies the note's full
path on disk (the row itself shows the path inside the folder). Like the external-link
hand-off it calls the platform directly and never runs a command.

The button exists only in the GUI. A page served by `mbr -s` or written by a build
never includes the full path, so publishing or sharing notes does not reveal
where they live on your disk. The button sends the window only the note's path
*inside* the open folder; mbr resolves it there and refuses anything outside
the folder (a link out of it, a hidden file), so a note's own scripts cannot use
it to open other places on your machine.

### External Links

The mbr window is a viewer for your notes, not a web browser, so it only ever
displays pages from mbr's own local server. Anything else is handed to the
system, exactly as if you had clicked it in another native app:

| Link | What happens |
|------|--------------|
| `docs/guide.md`, `/notes/`, `#section` | Navigates inside the mbr window |
| `https://example.com` | Opens in your **default browser** |
| `mailto:`, `tel:`, `message:`, `zoommtg:`, `x-devonthink-item:`, … | Opens in the application registered for that scheme |
| `javascript:`, `vbscript:`, `data:` | Refused — neither followed nor handed to the system |

Application schemes are recognised by *shape*, not from a list, so a scheme mbr
has never heard of works as long as something on your machine claims it. The URL
reaches the system byte for byte: a `message:` link addresses a message by its
`Message-ID`, whose angle brackets arrive percent-encoded as `%3C`/`%3E`, and
re-encoding or decoding them would hand your mail client an ID it cannot find.

`target="_blank"` links and `window.open()` follow the same rule: same-origin
popups open a linked mbr window (this is what Reveal.js speaker notes need),
while external ones go to your browser rather than opening a second mbr window
around somebody else's site.

**Embedded content is unaffected.** A YouTube embed, or any other `<iframe>`,
keeps loading in place — embeds are not links and are never handed to the
system. This is not incidental: the webview's navigation callback cannot tell an
`<iframe>` load from a click, so mbr splits the work. Application schemes are
decided there (no frame can ever load a `mailto:`), while ordinary `http`/`https`
links are recognised in the page itself, where a click is unmistakably a click.
`src/external_open.rs` carries the full reasoning.

The hand-off is built in. mbr does not shell out to `open`, `xdg-open` or
`rundll32`; it calls `NSWorkspace` on macOS, `ShellExecuteW` on Windows and gio's
default-application launcher on Linux.

#### The one program mbr starts

mbr needs no other program, and starts one in a single case: when you press
**Update charts and tables** on a Ledgeline report, the app window runs
`ledgeline-reporter` on that note, after asking once per folder. See [Updating
Ledgeline Reports](../features/report-updates.md). A server never does.

#### Launching applications is GUI-only, by design

**Only the GUI window ever hands a URL to the operating system.** Server mode
(`mbr -s`) and static builds deliberately do nothing with external links: they
delegate to the browser you are visiting with, which already opens `https://`
itself and hands `mailto:`, `message:` and friends to your own machine's
registered applications.

That is a security boundary, not a missing feature. Launching an application is
something an interactive window does on behalf of the person sitting in front of
it. A process answering HTTP has no such person, and **a server must never be
induced to launch applications on its host** — a shared or remote `mbr -s` would
otherwise let anyone who can reach the page start programs on the machine
running it.

mbr enforces this in three independent places, so no single mistake re-opens it:

| Layer | What it does |
|-------|--------------|
| Runtime guard | The launcher refuses unless a GUI window is actually running in the process, and refuses *before* touching the OS. Because the GUI is compiled in by default, a server-mode binary still contains the launcher; this is what keeps it inert regardless of who calls it. Refusals are logged at `warn`. |
| Templates | The in-page click handler is emitted only on GUI pages. Server and static pages never load it. |
| The component itself | Checks the mode again at runtime and does nothing outside GUI mode — because `.mbr/` template overrides mean your repository's own templates, not mbr's, may decide what gets mounted. |

If you see `Refusing to open … : handing URLs to the operating system is
GUI-only` in a server log, nothing was launched; something asked a windowless
process to start an application and was turned down.

## macOS App Bundle

The macOS release includes `MBR.app`, a proper application bundle that:

- Appears in Spotlight search
- Has a dock icon
- Integrates with the system menu bar
- Includes the QuickLook extension

### Installing the App Bundle

1. Download the macOS release from GitHub
2. Move `MBR.app` to `/Applications`
3. Double-click to launch, or run from Terminal:

```bash
open -a MBR /path/to/notes
```

Homebrew does steps 1 and 2 and also puts `mbr` on your `PATH`; see
[Installation](../getting-started/).

### Opening a Markdown File from Finder

`MBR.app` registers as a viewer for markdown files, so right-click → **Open
With → MBR**, or a plain double-click once MBR is the default handler,
launches straight into that file's rendered page — the same result as
running `mbr /path/to/file.md` from a terminal. It does not show the folder
picker.

Each Finder-initiated launch starts its own independent mbr process on its own
port, exactly like separate CLI invocations. mbr does not consolidate these
into a single window: opening a second file while one is already open opens a
second window backed by a second process, and closing either one leaves the
other untouched.

### Command-Line Access

Even with the app bundle installed, you can use the command-line interface:

```bash
# Use the binary inside the app bundle
/Applications/MBR.app/Contents/MacOS/mbr -s ~/notes
```

Or add an alias to your shell:

```bash
alias mbr="/Applications/MBR.app/Contents/MacOS/mbr"
```

## Developer Tools

Press **Cmd+Option+I** (macOS) or **Ctrl+Shift+I** (Windows/Linux) to open developer tools. This is useful for:

- Debugging custom CSS
- Inspecting component behavior
- Viewing network requests
- Checking console errors

## Window Behavior

- **Persistence**: Window size and position are remembered between sessions
- **Focus**: Uses the system's native window management
- **Multi-window**: Each mbr instance opens its own window

## Troubleshooting

### Window Won't Open

If the GUI window fails to open:

1. Check if a server is already running on port 5200
2. Try with verbose logging: `mbr -g -vv ~/notes`
3. Ensure your system allows the app (macOS Gatekeeper)

### Slow Performance

If rendering is slow:

1. Check file count in the repository
2. Ensure fast storage (SSD recommended for large repos)
3. Consider using server mode for very large repositories

### macOS Gatekeeper

If macOS blocks the app:

```bash
# Remove quarantine flag
xattr -dr com.apple.quarantine /Applications/MBR.app
```

Or right-click the app and select "Open" to bypass Gatekeeper once.
