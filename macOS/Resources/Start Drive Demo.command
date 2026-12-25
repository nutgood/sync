#!/bin/bash
# Run the optional demo in the foreground with its own data and settings.
set -euo pipefail
umask 077
cd "$(dirname "$0")"
data="$HOME/Library/Application Support/org.fsync.drive.mac.demo"
printf '%s\n' \
    'Drive demo for this Mac only' \
    '' \
    'First run: open the private setup link below in a browser on this Mac.' \
    'In Drive.app, connect to http://127.0.0.1:47421 and use your demo account.' \
    'Press Control-C here to stop the server. Your demo files stay on this Mac.' \
    ''
# A developer shell may have FSYNC_* or DRIVE_* settings for a real server.
exec /usr/bin/env -i PATH=/usr/bin:/bin HOME="$HOME" \
    ./drive --listen 127.0.0.1:47421 --data "$data"
