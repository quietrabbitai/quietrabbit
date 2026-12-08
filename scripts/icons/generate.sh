#!/usr/bin/env bash
# Regenerate the application icons from src-tauri/icons/app-icon.svg
# (items.id=654). Needs the Tauri CLI that CI pins (TAURI_CLI_VERSION).
#
# Only the files that bundle.icon lists are kept: `cargo tauri icon` also writes
# Android, iOS and Windows Store files, which no target uses.
#
# icon.icns alone has a margin: macOS before 26 does not mask an icon, and its
# grid is an 824 px shape on a 1024 px canvas. Only the viewBox changes, so the
# mark is the same. icon.icns differs in bytes between runs (the CLI writes its
# entries in no fixed order), so commit it only when the source changed.
set -euo pipefail

repo=$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)
icons=$repo/src-tauri/icons
source=$icons/app-icon.svg
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

# 56 * 1024 / 824 = 69.5922, centred.
plain='viewBox="0 0 56 56"'
margin='viewBox="-6.7961 -6.7961 69.5922 69.5922"'
grep -qF "$plain" "$source" || {
  echo "error: $source has no $plain, so no macOS margin can be made" >&2
  exit 1
}
sed "s/$plain/$margin/" "$source" >"$work/macos.svg"

cargo tauri icon "$source" --output "$work/set"
cargo tauri icon "$source" --png 256 --output "$work/set"
cargo tauri icon "$work/macos.svg" --output "$work/macos"

for name in 32x32.png 64x64.png 128x128.png 256x256.png icon.png icon.ico; do
  cp "$work/set/$name" "$icons/$name"
done
cp "$work/macos/icon.icns" "$icons/icon.icns"
