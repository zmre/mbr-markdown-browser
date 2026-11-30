#!/usr/bin/env bash
# Regenerate windows/mbr.ico — the icon embedded in mbr.exe (build.rs) and
# shown by the MSI's shortcut, file types and Add/Remove Programs entry —
# from the macOS iconset that scripts/gen-app-icons.sh renders, so the
# Windows icon matches the Mac and iPhone ones. gen-app-icons.sh runs this
# at its end; it can also be run alone, on any system with nix.
#
# Sizes: 16, 24, 32, 48, 64, 128, 256. 24 and 48 have no iconset entry and
# are downscaled from the 64px render. 16..128 are stored as 32-bit BMP (what
# every Windows icon reader takes); 256 as PNG (Vista and later), reduced to
# 8 bits per channel first: ictool renders 16-bit PNGs, and the 256px one
# alone was 200 kB.
#
# Tools: ImageMagick and icoutils' icotool, taken from PATH or else run
# through `nix-shell -p imagemagick icoutils` (never installed globally).

set -euo pipefail

PROJECT_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
ICONSET="$PROJECT_ROOT/macos/AppIcon.iconset"
ICO="$PROJECT_ROOT/windows/mbr.ico"

if ! command -v magick >/dev/null || ! command -v icotool >/dev/null; then
    if [[ -n "${MBR_GEN_WINDOWS_ICON_NIX:-}" ]]; then
        echo "error: magick or icotool missing even inside nix-shell" >&2
        exit 1
    fi
    exec env MBR_GEN_WINDOWS_ICON_NIX=1 nix-shell -p imagemagick icoutils \
        --run "bash '${BASH_SOURCE[0]}'"
fi

for size in 16x16 32x32 32x32@2x 128x128 256x256; do
    [[ -f "$ICONSET/icon_$size.png" ]] || {
        echo "error: $ICONSET/icon_$size.png is missing; run scripts/gen-app-icons.sh" >&2
        exit 1
    }
done

WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT

magick "$ICONSET/icon_32x32@2x.png" -filter Lanczos -resize 24x24 "PNG32:$WORK/24.png"
magick "$ICONSET/icon_32x32@2x.png" -filter Lanczos -resize 48x48 "PNG32:$WORK/48.png"
magick "$ICONSET/icon_256x256.png" -depth 8 -strip \
    -define png:compression-level=9 "PNG32:$WORK/256.png"

mkdir -p "$(dirname "$ICO")"
icotool -c -o "$ICO" \
    "$ICONSET/icon_16x16.png" \
    "$WORK/24.png" \
    "$ICONSET/icon_32x32.png" \
    "$WORK/48.png" \
    "$ICONSET/icon_32x32@2x.png" \
    "$ICONSET/icon_128x128.png" \
    --raw="$WORK/256.png"

echo "Wrote $ICO:"
icotool -l "$ICO"
