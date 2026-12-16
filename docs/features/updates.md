---
title: Checking for Updates
description: The opt-in check for a newer release of mbr — asked once, off until you say yes, and nothing about you or your notes is sent
order: 18
---

# Checking for Updates

**Works in:** GUI · server (`mbr -s`, only once turned on). Not in static builds, `mbr -o`, `mbr --pdf`, `--check-links-only`, QuickLook or the iOS app, and never in a copy installed with Nix.

mbr can tell you when a newer release is out. It is **off until you say
yes**: the first time the GUI window opens, mbr asks once whether to check at
startup, and does nothing until you answer.

## What is sent

One request to GitHub for the version number of the latest release
(`api.github.com/repos/zmre/mbr-markdown-browser/releases/latest`). It
carries no account, cookie, query or version of mbr — only the address any
connection has and the time. Nothing about you, your notes or your folders
is sent. Drafts and prereleases are never offered.

The check runs in the background after the window (or server) is up, so it
never slows a launch. If it fails — offline, or GitHub rate-limiting — nothing
is shown and it tries again next launch.

## In the GUI

**The first launch** asks "Check for new versions of mbr at startup?" after
the first page has loaded. **Yes, check** checks now and at every launch;
**No** (or closing the dialog) never checks on its own. Either answer is
remembered.

**When a newer version exists**, a dialog says so — "mbr 0.9.2 is available
(you have 0.9.1)" — with how to upgrade if mbr knows how you installed it
(`brew upgrade --cask mbr` for the Homebrew cask, `cargo install
mbr-markdown-browser --locked` for a `cargo install`). Its buttons:

| Button | What it does |
|--------|--------------|
| **Open release page** | Opens the release on GitHub in your browser |
| **Not now** | Reminds you next launch |
| **Skip this version** | No reminder for this version (or older); the next release asks again |

On Windows and Linux the dialog shows Yes / No / Cancel and says which is
which: Yes opens the release page, No skips this version, Cancel is "not now".

**Two menu items** — in the **mbr** menu on macOS, the **Help** menu on
Windows and Linux:

- **Check for Updates…** checks now, whether or not startup checks are on,
  and says "You're up to date" or why the check failed. It also shows a
  version you skipped.
- **Check for Updates at Startup** turns the startup check on or off.

## In server mode

`mbr -s` never asks. When you have turned the check on (from the GUI, or by
editing the file below), the server checks at startup and prints one line
beside its banner if a newer version exists:

```text
mbr 0.9.2 is available (you have 0.9.1): https://github.com/zmre/mbr-markdown-browser/releases/tag/v0.9.2
```

## Where the answer is kept

In the `[updates]` table of your [global config file](../reference/configuration.md#global-config-file)
(`~/.config/mbr/config.toml` on macOS and Linux, `%APPDATA%\mbr\config.toml`
on Windows):

```toml
[updates]
check_on_startup = true
skipped_version = "0.9.2"
```

Edit it by hand if you like; mbr keeps your comments and other settings when
it writes. A repository's own `.mbr/config.toml` cannot turn the check on or
off. Without a global file to keep the answer in (`--no-global-config`,
`MBR_GLOBAL_CONFIG=off`), mbr never asks or checks at startup; **Check for
Updates…** still works.

## When mbr never checks

- **Installed with Nix** (the program runs from `/nix/store`): Nix manages the
  version, so there is no question, no check and no menu items.
- **`MBR_NO_UPDATE_CHECK=1`** in the environment: the same, for packagers and
  managed machines. Any value other than `0`, `false`, `no`, `off` or empty
  counts.
- **A build without the `update-check` feature** (a library build for a host
  application, or a custom `cargo build --no-default-features`).
