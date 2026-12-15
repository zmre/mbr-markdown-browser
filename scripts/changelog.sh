#!/usr/bin/env bash
# docs/changelog.md is the one source of mbr's release notes. This script reads
# it for a release.
#
#   scripts/changelog.sh check X.Y.Z    fail if X.Y.Z's entry is not ready to publish
#   scripts/changelog.sh check unreleased   fail on <!-- check --> notes in Unreleased
#   scripts/changelog.sh notes X.Y.Z    print the GitHub Release body for X.Y.Z
#
# A leading `v` is accepted (`v0.9.0`). A prerelease version (anything with a
# `-`, e.g. 0.9.1-rc.1) has no section of its own: it publishes the
# `## Unreleased` section, and `check` only looks for `<!-- check` notes there
# (an empty Unreleased is fine for an rc).
#
# `check` for a stable version fails when:
#   - there is no `## X.Y.Z` section,
#   - the section has no bullet (an entry with nothing in it),
#   - the section still has a `<!-- check: … -->` note.
# A missing `Released YYYY-MM-DD.` line is only a warning.
#
# `notes` runs the same check and refuses on any problem, then prints:
#   1. the section, with relative doc links (`features/calendar.md#x`) turned
#      into docs-site URLs (`<site>features/calendar/#x`), so they work on
#      GitHub;
#   2. the downloads and installation text (the one copy; release.yml used to
#      hold it in a heredoc);
#   3. a compare link from the previous stable tag, found the way release.yml's
#      old generate-notes step found its base: the highest tag without a `-`
#      below this version, so v0.9.1's notes compare against v0.9.0, never
#      against v0.9.1-rc.1. Omitted when there is no earlier stable tag (or no
#      git).
#
# Needs bash, coreutils, grep and awk only, so it runs the same on a macOS
# laptop and an ubuntu runner. See docs/reference/releasing.md.
set -euo pipefail

repo_root=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
cd "$repo_root"

# CHANGELOG_FILE overrides the file (for testing this script).
CHANGELOG="${CHANGELOG_FILE:-docs/changelog.md}"
# The docs site (GitHub Pages, project page). docs.yml builds it with
# MBR_BASE_URL=/mbr-markdown-browser/.
DOCS_URL="https://zmre.github.io/mbr-markdown-browser/"
REPO_URL="https://github.com/zmre/mbr-markdown-browser"

die() {
    echo "error: $*" >&2
    exit 1
}

usage() {
    cat >&2 <<'USAGE'
usage: scripts/changelog.sh <command> <version>

  check X.Y.Z   fail if docs/changelog.md's entry for X.Y.Z cannot be published
                (missing, empty, or holding <!-- check --> notes)
  check unreleased
                fail if "## Unreleased" holds <!-- check --> notes
  notes X.Y.Z   print the GitHub Release body for X.Y.Z

A prerelease (X.Y.Z-rc.N) uses the "## Unreleased" section.
USAGE
    exit 2
}

# Strip a leading `v` and insist on semver, so a typo can't select the wrong
# section (or none) silently.
normalize_version() {
    local version="${1#v}"
    [[ "$version" =~ ^[0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z.-]+)?$ ]] \
        || die "'$1' is not a version (expected X.Y.Z or X.Y.Z-pre)"
    printf '%s\n' "$version"
}

is_prerelease() {
    [[ "$1" == *-* ]]
}

# The changelog heading a version publishes.
section_name() {
    if is_prerelease "$1"; then
        echo "Unreleased"
    else
        echo "$1"
    fi
}

# Does the `## $1` heading exist? (`## 0.9.0` or `## 0.9.0 anything`.)
has_section() {
    awk -v name="$1" '
        index($0, "## " name) == 1 {
            rest = substr($0, length("## " name) + 1)
            if (rest == "" || rest ~ /^[ \t]/) { found = 1; exit }
        }
        END { exit found ? 0 : 1 }
    ' "$CHANGELOG"
}

# The lines under `## $1`, up to the next `## ` heading, without leading or
# trailing blank lines. Prints nothing if the section is absent.
read_section() {
    awk -v name="$1" '
        /^## / {
            if (in_section) exit
            if (index($0, "## " name) == 1) {
                rest = substr($0, length("## " name) + 1)
                if (rest == "" || rest ~ /^[ \t]/) { in_section = 1; next }
            }
        }
        in_section { lines[++n] = $0 }
        END {
            first = 1
            while (first <= n && lines[first] ~ /^[ \t]*$/) first++
            last = n
            while (last >= first && lines[last] ~ /^[ \t]*$/) last--
            for (i = first; i <= last; i++) print lines[i]
        }
    ' "$CHANGELOG"
}

# Problems with a version's entry, one per line on stdout; nothing when ready.
problems() {
    local version="$1" name body
    name=$(section_name "$version")
    [ -f "$CHANGELOG" ] || { echo "$CHANGELOG does not exist"; return; }
    if ! has_section "$name"; then
        echo "$CHANGELOG has no '## $name' section"
        return
    fi
    body=$(read_section "$name")
    if ! is_prerelease "$version" && ! grep -Eq '^[[:space:]]*[-*] ' <<<"$body"; then
        echo "$CHANGELOG's '## $name' section is empty (no bullets)"
    fi
    if grep -q '<!-- check' <<<"$body"; then
        echo "$CHANGELOG's '## $name' section has unresolved <!-- check --> notes:"
        grep -n '<!-- check' <<<"$body" | sed 's/^/    /'
    fi
}

warnings() {
    local version="$1" body
    is_prerelease "$version" && return 0
    body=$(read_section "$version")
    if [ -n "$body" ] && ! grep -Eq '^Released [0-9]{4}-[0-9]{2}-[0-9]{2}\.$' <<<"$body"; then
        echo "warning: '## $version' has no 'Released YYYY-MM-DD.' line" >&2
    fi
    return 0
}

# Relative links in the changelog point at pages beside it in docs/. In a GitHub
# Release they need the site's address: `features/calendar.md#x` becomes
# `<site>features/calendar/#x`, `getting-started/index.md` becomes
# `<site>getting-started/`. URLs with a scheme, `#anchors` and `/rooted` links
# are left alone, as is anything inside a code span or a fenced block.
absolutize_links() {
    awk -v base="$DOCS_URL" '
        function convert(url,   path, anchor, hash) {
            if (url ~ /^[A-Za-z][A-Za-z0-9+.-]*:/ || url ~ /^#/ || url ~ /^\// || url ~ /[[:space:]]/ || url == "")
                return url
            hash = index(url, "#")
            if (hash > 0) { path = substr(url, 1, hash - 1); anchor = substr(url, hash) }
            else { path = url; anchor = "" }
            sub(/^\.\//, "", path)
            sub(/\.md$/, "", path)
            if (path == "index") path = ""
            sub(/\/index$/, "/", path)
            if (path != "" && path !~ /\/$/) path = path "/"
            return base path anchor
        }
        function rewrite(text,   out, i, j) {
            out = ""
            while ((i = index(text, "](")) > 0) {
                out = out substr(text, 1, i + 1)
                text = substr(text, i + 2)
                j = index(text, ")")
                if (j == 0) break
                out = out convert(substr(text, 1, j - 1))
                text = substr(text, j)
            }
            return out text
        }
        /^[ \t]*(```|~~~)/ { fenced = !fenced; print; next }
        fenced { print; next }
        {
            # Outside backticks only: split on ` and rewrite the even pieces.
            n = split($0, parts, "`")
            line = ""
            for (k = 1; k <= n; k++) {
                piece = (k % 2 == 1) ? rewrite(parts[k]) : parts[k]
                line = line (k > 1 ? "`" : "") piece
            }
            print line
        }
    '
}

# The highest stable tag below v$1, or nothing.
previous_stable_tag() {
    local current="v$1" prev
    command -v git >/dev/null 2>&1 || return 0
    git rev-parse --git-dir >/dev/null 2>&1 || return 0
    prev=$(
        { git tag --list 'v[0-9]*' | { grep -v -- '-' || true; }; echo "$current"; } \
            | sort -V -u \
            | grep -B1 -Fx -- "$current" \
            | head -n1
    )
    [ "$prev" = "$current" ] || printf '%s\n' "$prev"
}

# Downloads and installation, the same for every release. Quoted heredoc: no
# expansion, so backticks and `$` are literal.
print_footer() {
    cat <<'EOF'
### Downloads

| Platform | Architecture | Download |
|----------|--------------|----------|
| macOS (app) | ARM64 (Apple Silicon) | `mbr-macos-arm64.dmg` |
| macOS (app) | ARM64 (Apple Silicon) | `mbr-macos-arm64.tar.gz` |
| macOS (CLI) | ARM64 (Apple Silicon) | `mbr-cli-macos-arm64.tar.gz` |
| Linux | x86_64 | `mbr-linux-x86_64.tar.gz` |
| Linux | ARM64 (aarch64) | `mbr-linux-arm64.tar.gz` |
| Windows (installer) | x86_64 | `mbr-windows-x86_64.msi` |
| Windows (installer) | ARM64 | `mbr-windows-aarch64.msi` |
| Windows (portable) | x86_64 | `mbr-windows-x86_64.zip` |
| Windows (portable) | ARM64 | `mbr-windows-aarch64.zip` |

> **Apple Silicon only.** There are no x86_64 macOS builds (since 0.6.0) —
> the DMG and tarballs are Apple Silicon only.
> Intel users can still build from source (`cargo install --git ...`, or
> `nix build .#mbr`, both of which work on x86_64-darwin).

### Installation

**macOS (Homebrew):**
```bash
brew tap zmre/mbr https://github.com/zmre/mbr-markdown-browser
brew install --cask zmre/mbr/mbr
```

This installs the same notarized `MBR.app` as the DMG and puts `mbr`
on your PATH. Later releases arrive with `brew upgrade`.

**macOS (DMG):** download `mbr-macos-arm64.dmg`, open it, and drag
`MBR.app` to the Applications folder. This DMG is signed with a
Developer ID certificate and notarized by Apple, so it opens
normally — no Gatekeeper workaround needed.

**macOS (tarball):**
```bash
tar xzf mbr-macos-arm64.tar.gz
cp -r MBR.app /Applications/
```

The tarball's `MBR.app` is only ad-hoc signed (not notarized), so its
first launch is blocked by Gatekeeper. Right-click `MBR.app` →
**Open** → **Open**, or run:

```bash
xattr -dr com.apple.quarantine /Applications/MBR.app
```

Prefer the DMG above if you'd rather skip that step.

**Linux:** pick the tarball matching `uname -m` — `x86_64` or `aarch64`.
```bash
tar xzf mbr-linux-x86_64.tar.gz   # or mbr-linux-arm64.tar.gz
sudo mv mbr /usr/local/bin/
```

**Windows (installer):** download `mbr-windows-x86_64.msi` (or
`mbr-windows-aarch64.msi` on ARM64) and open it: **Next**,
**Install**, then **Finish** (with **Launch mbr** checked, mbr
starts). It installs mbr into Program Files with a Start Menu entry, adds mbr to **Open with** for
`.md` files, and adds **Open in mbr** to folders' right-click menu
(under **Show more options** on Windows 11). Starting mbr from the
Start Menu asks which folder or file to open.

The installer is **not code-signed**, so Windows SmartScreen warns
when you open it ("Windows protected your PC"): click **More info**,
then **Run anyway**. Uninstall from **Settings → Apps → Installed
apps**. Installing a newer release replaces the old one.

**Windows (portable):** unzip `mbr-windows-x86_64.zip` (or
`mbr-windows-aarch64.zip`) and double-click `mbr.exe`; nothing is
installed. Its `data` folder keeps mbr's browser data (review notes,
preferences) beside `mbr.exe`, so the folder can move between
machines; delete `data` to use `%LOCALAPPDATA%` instead. Unsigned
too, so SmartScreen may warn the same way.

Both need no Visual C++ Redistributable (the C runtime is linked
statically) and use the Microsoft Edge WebView2 runtime, preinstalled
on Windows 11 and current Windows 10 (without it, mbr says so and
links the download). `mbr.exe` is a windowed program:
run from a terminal it still prints its output there, but the prompt
returns before it does — use `start /wait mbr …` (cmd) or
`Start-Process -Wait mbr …` (PowerShell) to wait for it and read its
exit code. Windows builds do not include video metadata/transcoding or
PDF cover extraction.

### Verification

Verify downloads using the SHA256SUMS file:
```bash
sha256sum -c SHA256SUMS
```
EOF
}

cmd_check() {
    local version found
    # `check unreleased`: the Unreleased section's notes, as an rc would be
    # checked (what the changelog skill runs after a sync).
    if [[ "${1:-}" == [Uu]nreleased ]]; then
        version="0.0.0-unreleased"
    else
        version=$(normalize_version "${1:-}")
    fi
    found=$(problems "$version")
    if [ -n "$found" ]; then
        printf '%s\n' "$found" >&2
        exit 1
    fi
    warnings "$version"
    if [ "$version" = "0.0.0-unreleased" ]; then
        echo "$CHANGELOG: '## Unreleased' has no unresolved check notes."
    else
        echo "$CHANGELOG: '## $(section_name "$version")' is ready for v$version."
    fi
}

cmd_notes() {
    local version found prev body
    version=$(normalize_version "${1:-}")
    found=$(problems "$version")
    [ -z "$found" ] || die "$found"
    warnings "$version"

    body=$(read_section "$(section_name "$version")")
    if [ -n "$body" ]; then
        printf '%s\n' "$body" | absolutize_links
        echo
        echo "---"
        echo
    fi
    print_footer
    echo
    prev=$(previous_stable_tag "$version")
    if [ -n "$prev" ]; then
        echo "**Full diff**: $REPO_URL/compare/$prev...v$version"
        echo
    fi
    echo "Every release's notes are in the [changelog](${DOCS_URL}changelog/)."
}

case "${1:-}" in
    check) shift; [ $# -eq 1 ] || usage; cmd_check "$1" ;;
    notes) shift; [ $# -eq 1 ] || usage; cmd_notes "$1" ;;
    *) usage ;;
esac
