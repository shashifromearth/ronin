#!/usr/bin/env bash
# Packages a built ronin binary as a release archive, the layout install.sh and install.ps1 expect:
#
#   ronin-<target>.tar.gz (or .zip for Windows targets)
#     ronin-<target>/ronin[.exe]  README.md  SAFETY.md
#
# usage: scripts/package.sh <target> <path to the built binary> [out dir, default dist]
# Archive names carry no version, so `releases/latest/download/<name>` always works.
set -euo pipefail

target="${1:?usage: package.sh <target> <binary> [out dir]}"
bin="${2:?usage: package.sh <target> <binary> [out dir]}"
out="${3:-dist}"
root="$(cd "$(dirname "$0")/.." && pwd)"

[ -f "$bin" ] || { echo "error: no binary at $bin" >&2; exit 1; }
mkdir -p "$out"
out="$(cd "$out" && pwd)"
stage="$(mktemp -d)"
trap 'rm -rf "$stage"' EXIT

name="ronin-$target"
mkdir -p "$stage/$name"
case "$target" in
  *windows*) exe="ronin.exe" ;;
  *) exe="ronin" ;;
esac
cp "$bin" "$stage/$name/$exe"
chmod 755 "$stage/$name/$exe"
cp "$root/README.md" "$root/SAFETY.md" "$stage/$name/"

case "$target" in
  *windows*)
    archive="$out/$name.zip"
    rm -f "$archive"
    if command -v 7z >/dev/null 2>&1; then
      (cd "$stage" && 7z a -tzip -bso0 "$archive" "$name" >/dev/null)
    else
      win_stage="$(cygpath -w "$stage/$name" 2>/dev/null || echo "$stage/$name")"
      win_archive="$(cygpath -w "$archive" 2>/dev/null || echo "$archive")"
      powershell -NoProfile -Command "Compress-Archive -Path '$win_stage' -DestinationPath '$win_archive' -Force"
    fi
    ;;
  *)
    archive="$out/$name.tar.gz"
    tar -czf "$archive" -C "$stage" "$name"
    ;;
esac
echo "$archive"
