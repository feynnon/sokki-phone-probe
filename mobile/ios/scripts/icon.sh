#!/bin/bash
# Renders the iPhone app icon (App/AppIcon.svg, the one Sokki logo:
# docs/design/logo.md) into the asset catalogue: 1024 px, no transparency,
# as the App Store wants it. Needs rsvg-convert (brew install librsvg).
set -euo pipefail
cd "$(dirname "$0")/.."
OUT=App/Assets.xcassets/AppIcon.appiconset/icon.png
rsvg-convert -w 1024 -h 1024 --background-color='#141518' App/AppIcon.svg -o "$OUT.tmp.png"
# Drop the alpha channel: iOS refuses app icons with one.
sips -s format jpeg "$OUT.tmp.png" --out "$OUT.tmp.jpg" >/dev/null
sips -s format png "$OUT.tmp.jpg" --out "$OUT" >/dev/null
rm -f "$OUT.tmp.png" "$OUT.tmp.jpg"
