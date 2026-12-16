#!/usr/bin/env bash
# Bump version in Cargo.toml and update Cargo.lock
#
# Usage: ./scripts/bump-version.sh <new_version>
# Example: ./scripts/bump-version.sh 0.4.0
#
# This script updates only the root Cargo.toml: the workspace version every
# crate inherits, and the internal crate pins. flake.nix reads the version from it.

set -euo pipefail

if [[ $# -ne 1 ]]; then
    echo "Usage: $0 <new_version>"
    echo "Example: $0 0.4.0"
    exit 1
fi

NEW_VERSION="$1"
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
PROJECT_DIR="$(dirname "$SCRIPT_DIR")"

# Validate version format (semver-ish)
if ! [[ "$NEW_VERSION" =~ ^[0-9]+\.[0-9]+\.[0-9]+(-[a-zA-Z0-9.]+)?$ ]]; then
    echo "Error: Invalid version format. Use semver (e.g., 0.4.0 or 0.4.0-beta.1)"
    exit 1
fi

# The release notes must be ready before anything else happens: release.yml
# publishes docs/changelog.md's `## X.Y.Z` section (`## Unreleased` for an rc)
# and refuses a missing or empty one, or one still holding `<!-- check -->`
# notes. Refusing here, before the benchmarks, finds that out in a second
# rather than after the tag is pushed. Write the entry first with the changelog
# skill's release mode (.claude/skills/changelog), which renames
# `## Unreleased` to `## X.Y.Z`. SKIP_CHANGELOG_CHECK=1 bumps anyway (e.g. to
# try a version locally); the release workflow still checks.
if [[ "${SKIP_CHANGELOG_CHECK:-}" == "1" ]]; then
    echo "Skipping the changelog check (SKIP_CHANGELOG_CHECK=1); release.yml will still run it."
elif ! "$SCRIPT_DIR/changelog.sh" check "$NEW_VERSION"; then
    echo ""
    echo "Error: docs/changelog.md is not ready for $NEW_VERSION (see above)."
    echo "Finish the entry (changelog skill, release mode), or set SKIP_CHANGELOG_CHECK=1."
    exit 1
fi

# Run benchmarks for this release
if [[ "${SKIP_BENCHMARKS:-}" != "1" ]]; then
    echo "Running benchmarks for v$NEW_VERSION..."
    "$SCRIPT_DIR/save-benchmarks.sh" "$NEW_VERSION"
else
    echo "Skipping benchmarks (SKIP_BENCHMARKS=1)"
fi

# Get current version
CURRENT_VERSION=$(grep '^version' "$PROJECT_DIR/Cargo.toml" | head -1 | sed 's/.*"\(.*\)"/\1/')
echo "Current version: $CURRENT_VERSION"
echo "New version: $NEW_VERSION"
echo ""

if [[ "$CURRENT_VERSION" == "$NEW_VERSION" ]]; then
    echo "Error: New version is same as current version"
    exit 1
fi

# Update Cargo.toml: `[workspace.package]`'s version, which every crate in the
# workspace inherits, and the exact `=X.Y.Z` pins on the internal crates in
# `[workspace.dependencies]` (crates.io records those, so they must match).
echo "Updating Cargo.toml..."
sed -i.bak \
    -e "s/^version = \".*\"/version = \"$NEW_VERSION\"/" \
    -e "s/^\(mbr-[a-z]* = { path = \"crates\/mbr-[a-z]*\", version = \"=\)[^\"]*\"/\1$NEW_VERSION\"/" \
    "$PROJECT_DIR/Cargo.toml"
rm -f "$PROJECT_DIR/Cargo.toml.bak"

# Build and place components (required for cargo check)
echo "Building frontend components..."
cd "$PROJECT_DIR"
nix build .#mbr-components
mkdir -p crates/mbr-core/templates/components-js
cp -r result/* crates/mbr-core/templates/components-js/

# Update Cargo.lock by running cargo check
echo "Updating Cargo.lock..."
cargo check --quiet 2>/dev/null || cargo check

echo ""
echo "Version updated to $NEW_VERSION"
echo ""
echo "Next steps:"
echo "  1. Review changes:  git diff"
echo "  2. Commit:          git commit -am 'Bump version to $NEW_VERSION'"
echo "  3. Tag:             git tag v$NEW_VERSION"
echo "  4. Push:            git push && git push --tags"
echo ""
echo "Note: flake.nix automatically reads version from Cargo.toml, no manual update needed."
