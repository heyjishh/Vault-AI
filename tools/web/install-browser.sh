#!/bin/bash
# Install the Chromium builds the sidecar needs, without
# `playwright install` — its Node downloader fails through this
# sandbox's egress proxy ("Download failure, code=1") while curl
# works fine. Downloads Chrome for Testing (the exact builds
# Playwright 1.65 expects, chromium v1254) and places them in
# ~/.cache/ms-playwright with the layout Playwright looks for:
#   chromium-1254/chrome-linux64/chrome
#   chromium_headless_shell-1254/chrome-headless-shell-linux64/chrome-headless-shell
# The cache lives in $HOME, so it survives VM replacements; the
# system libraries Chromium needs are already on the box (ldd
# shows no missing libs), so no apt step is required.
# Usage: tools/web/install-browser.sh
set -euo pipefail
VERSION="158.0.8127.18"
BASE="https://storage.googleapis.com/chrome-for-testing-public/${VERSION}/linux64"
DEST="${PLAYWRIGHT_BROWSERS_PATH:-$HOME/.cache/ms-playwright}"
TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT

dl() { # $1 = file, $2 = dest dir name
  echo "downloading $1 ..."
  curl -fsSL --max-time 300 -o "$TMP/$1" "$BASE/$1"
  mkdir -p "$DEST/$2"
  unzip -q -o "$TMP/$1" -d "$TMP/$2-tmp"
  # The zips extract to chrome-linux64/ and
  # chrome-headless-shell-linux64/ respectively — exactly the
  # directory names Playwright 1.65 expects.
  mv "$TMP/$2-tmp"/* "$DEST/$2/"
  rmdir "$TMP/$2-tmp"
}

dl "chrome-linux64.zip" "chromium-1254"
dl "chrome-headless-shell-linux64.zip" "chromium_headless_shell-1254"

chmod +x "$DEST/chromium-1254/chrome-linux64/chrome"
chmod +x "$DEST/chromium_headless_shell-1254/chrome-headless-shell-linux64/chrome-headless-shell"
echo "installed:"
ls -la "$DEST/chromium-1254/chrome-linux64/chrome" \
       "$DEST/chromium_headless_shell-1254/chrome-headless-shell-linux64/chrome-headless-shell"
