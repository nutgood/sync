#!/usr/bin/env bash
# Rasterize the same Drive mark used by the web and Mac clients.
set -euo pipefail
cd "$(dirname "$0")/../.."
{
    cat <<'EOF'
<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 1024 1024">
  <defs>
    <linearGradient id="sky" x1="0%" y1="0%" x2="25%" y2="100%">
      <stop stop-color="#FFFFFF"/>
      <stop offset="1" stop-color="#C9DFFF"/>
    </linearGradient>
  </defs>
  <rect width="1024" height="1024" fill="url(#sky)"/>
  <g transform="translate(99 150) scale(20.5)">
EOF
    sed '1d;$d' drive/src/art/mark.svg
    echo '</g></svg>'
} | rsvg-convert -w 1024 -h 1024 -o iOS/Resources/Assets.xcassets/AppIcon.appiconset/Drive.png
