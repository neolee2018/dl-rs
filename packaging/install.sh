#!/bin/sh
# Register the native messaging host for Chrome / Chromium / Edge / Brave / Firefox.
set -e
cd "$(dirname "$0")"
# stop a daemon left running by an older version; it restarts on demand
./dl stop >/dev/null 2>&1 || true
./dl-nmhost install
echo
echo "Next: open chrome://extensions, enable Developer mode, 'Load unpacked' -> the extension folder here."
