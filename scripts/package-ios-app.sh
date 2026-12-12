#!/usr/bin/env bash
# Package a built ios-demo binary as IOSDemo.app for the iOS simulator.
#
# Usage: scripts/package-ios-app.sh <path-to-ios-demo-binary> [output-dir]
# Requires macOS with Xcode (codesign) — run on a macOS runner or dev machine.
set -euo pipefail

binary="$(cd "$(dirname "$1")" && pwd)/$(basename "$1")"
[[ -f "$binary" ]] || { echo "binary not found: $binary" >&2; exit 1; }

repo_root="$(cd "$(dirname "$0")/.." && pwd)"
out_dir="${2:-$repo_root/target/ios-demo-app}"
app_dir="$out_dir/IOSDemo.app"

mkdir -p "$app_dir"
cp "$binary" "$app_dir/IOSDemo"
cp "$repo_root/mobile/ios-demo/Info.plist" "$app_dir/Info.plist"
codesign --force --sign - "$app_dir"
echo "packaged: $app_dir"
