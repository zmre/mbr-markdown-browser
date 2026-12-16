#!/usr/bin/env bash
# Gather the raw material for docs/changelog.md: every PR that landed on main's
# first-parent line in a range, with its title, description and commit
# subjects, plus any commit pushed to main directly. Each PR is marked "cited"
# or "UNCITED" according to whether docs/changelog.md already links `#N`.
# Prints Markdown on stdout. No judgement happens here; the changelog skill
# (.claude/skills/changelog) turns this into bullets.
#
#   scripts/changelog-input.sh                   since the newest stable v* tag, to HEAD
#   scripts/changelog-input.sh v0.8.1            since v0.8.1, to HEAD
#   scripts/changelog-input.sh v0.8.1 v0.9.0     between two refs
#   scripts/changelog-input.sh --uncited ...     only the PRs the changelog does not cite
#
# PRs are found from main's first-parent history, not from a date search, so the
# list is exactly what the range contains. mbr mostly squash-merges (the subject
# ends in "(#416)"), with the occasional merge commit ("Merge pull request #406
# from …"); both are recognised. A first-parent commit that is neither is listed
# as pushed directly.
#
# PR descriptions come from `gh`. Without it (not installed, not logged in,
# offline) the script still prints every PR: the title is taken from the commit
# (the squash subject, or a merge commit's second line) and the description is
# replaced by the squash commit's body, which GitHub fills with the PR's commits.
#
# "Stable" excludes prerelease tags (a '-' in the version, e.g. v0.9.1-rc.1), so
# the default range after an rc still covers everything since the last real
# release — the same rule release.yml uses for its compare link.
set -euo pipefail

repo_root=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
cd "$repo_root"

CHANGELOG="docs/changelog.md"
REPO_URL="https://github.com/zmre/mbr-markdown-browser"

uncited_only=0
if [ "${1:-}" = "--uncited" ]; then
    uncited_only=1
    shift
fi

newest_stable_tag() {
    git tag --list 'v[0-9]*' --merged HEAD | { grep -v -- '-' || true; } | sort -V | tail -n1
}

since="${1:-$(newest_stable_tag)}"
until="${2:-HEAD}"
[ -n "$since" ] || { echo "error: no stable v* tag found; pass a starting ref" >&2; exit 1; }
git rev-parse --verify --quiet "$since^{commit}" >/dev/null || { echo "error: unknown ref '$since'" >&2; exit 1; }
git rev-parse --verify --quiet "$until^{commit}" >/dev/null || { echo "error: unknown ref '$until'" >&2; exit 1; }

have_gh=0
if command -v gh >/dev/null 2>&1 && command -v jq >/dev/null 2>&1 && gh auth status >/dev/null 2>&1; then
    have_gh=1
fi

# Is PR $1 linked from the changelog? Matches the PR URL or a bare `#N` link
# text, never a longer number (#41 must not match #416).
is_cited() {
    [ -f "$CHANGELOG" ] || return 1
    grep -Eq "(/pull/$1([^0-9]|\$)|\[#$1\])" "$CHANGELOG"
}

echo "# Changes $since..$until"
echo
echo "Generated $(date +%Y-%m-%d) by scripts/changelog-input.sh."
[ "$have_gh" = 1 ] || echo "gh (or jq) unavailable: PR descriptions omitted, commit bodies shown instead."
echo

direct=()
total=0
uncited=0
while IFS=$'\t' read -r sha parents subject; do
    pr=""
    merge=0
    # A merge commit has two parents (first-parent walk, so the second is the PR branch).
    if [ "$(wc -w <<<"$parents")" -gt 1 ]; then
        merge=1
        pr=$(sed -n -E 's/^Merge pull request #([0-9]+) .*/\1/p' <<<"$subject")
    else
        pr=$(sed -n -E 's/.*\(#([0-9]+)\)$/\1/p' <<<"$subject")
    fi
    if [ -z "$pr" ]; then
        direct+=("$sha $subject")
        continue
    fi
    total=$((total + 1))

    # The title from the commit alone: the squash subject without its "(#N)",
    # or a merge commit's second line. gh's title, when there is one, wins below.
    if [ "$merge" = 1 ]; then
        commit_title=$(git log -1 --format=%b "$sha" | head -n1)
    else
        commit_title=$(sed -E 's/ \(#[0-9]+\)$//' <<<"$subject")
    fi

    if is_cited "$pr"; then
        status="cited"
    elif grep -Eqi '^(bump version|release:? v?[0-9])' <<<"$commit_title"; then
        # A version-bump PR changes nothing a user sees; it needs no entry.
        status="release bump, no entry needed"
    else
        status="UNCITED"
        uncited=$((uncited + 1))
    fi
    [ "$uncited_only" = 0 ] || [ "$status" = UNCITED ] || continue

    title=""
    body=""
    if [ "$have_gh" = 1 ]; then
        json=$(gh pr view "$pr" --json title,body 2>/dev/null || true)
        if [ -n "$json" ]; then
            title=$(jq -r '.title' <<<"$json")
            body=$(jq -r '.body // ""' <<<"$json")
        fi
    fi
    [ -n "$title" ] || title="$commit_title"

    echo "## PR #$pr: $title"
    echo
    echo "- Changelog: **$status**"
    echo "- Link: $REPO_URL/pull/$pr"
    echo "- Commit: $sha ($(git log -1 --format=%cs "$sha"))"
    echo
    if [ -n "$body" ]; then
        echo "### Description"
        echo
        # Demote the description's own headings below this PR's.
        printf '%s\n' "$body" | tr -d '\r' | sed -E 's/^(#{1,4}) /\1### /'
        echo
    fi
    if [ "$merge" = 1 ]; then
        echo "### Commits"
        echo
        git log --no-merges --reverse --format='- %s' "$sha^1..$sha^2"
    elif [ -n "$body" ]; then
        # GitHub writes a squash commit's body as the PR's commit subjects,
        # one "* subject" per commit (a single-commit PR gets its message).
        echo "### Commits"
        echo
        commits=$(git log -1 --format=%b "$sha" | sed -n -E 's/^\* (.*)/- \1/p')
        if [ -n "$commits" ]; then
            printf '%s\n' "$commits"
        else
            echo "- $commit_title"
        fi
    else
        # Without gh the squash commit's message is all there is to go on.
        echo "### Squash commit message"
        echo
        git log -1 --format=%b "$sha" | tr -d '\r' | sed -E 's/^(#{1,4}) /\1### /'
    fi
    echo
done < <(git log --first-parent --reverse --format=$'%h\t%p\t%s' "$since..$until")

if [ "${#direct[@]}" -gt 0 ]; then
    echo "## Commits pushed to main directly"
    echo
    for line in "${direct[@]}"; do
        echo "- ${line#* }"
    done
    echo
fi

echo "---"
echo
echo "$total PR(s) in range; $uncited not cited in $CHANGELOG."
