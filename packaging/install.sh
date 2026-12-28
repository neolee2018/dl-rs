#!/bin/sh
# Register the native messaging host for Chrome / Chromium / Edge / Brave / Firefox.
set -e
cd "$(dirname "$0")"
./dl-nmhost install
echo
echo "Next: open chrome://extensions, enable Developer mode, 'Load unpacked' -> the extension folder here."
