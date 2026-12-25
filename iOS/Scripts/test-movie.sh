#!/bin/bash
# Optional, synthetic, silent fixture. Set DRIVE_IOS_MEDIA to the resulting
# file before running test.sh. Keep it outside the app and the source tree.
set -euo pipefail
output=${1:?Pass an unused path for the generated test movie}
dir=$(mktemp -d)
trap 'rm -f "$dir/part.mp4"; rmdir "$dir"' EXIT
ffmpeg -nostdin -v error -f lavfi -i 'testsrc2=duration=6:size=960x540:rate=24' \
    -an -c:v libx264 -threads 4 -preset ultrafast -profile:v baseline -b:v 3500k -g 24 "$dir/part.mp4"
ffmpeg -nostdin -v error -n -stream_loop 29 -i "$dir/part.mp4" \
    -an -map 0:v -c:v copy -movflags +faststart "$output"
