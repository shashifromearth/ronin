#!/bin/sh
# Installs ronin from a GitHub release on Linux or macOS.
#
#   curl -fsSL https://raw.githubusercontent.com/shashifromearth/ronin/main/install.sh | sh
#   sh install.sh [--version v0.2.0] [--dir ~/bin] [--no-setup]
#
# Picks the build for this OS and CPU, checks its SHA-256 against the release's SHA256SUMS
# (and refuses to install on a mismatch), and copies one binary into ~/.local/bin. No sudo, no
# other changes: uninstall by deleting that file (and `ronin secrets delete …`, your config).
# At a terminal it then starts `ronin setup`: one screen that finds your repository, sign-ins
# and keys, and proposes a config (--no-setup skips it).
#
# Environment: RONIN_REPO (owner/name hosting the releases), RONIN_VERSION, RONIN_INSTALL_DIR,
# RONIN_NO_SETUP=1, RONIN_TARGET (override the detected build), RONIN_DOWNLOAD_BASE (a mirror
# holding the files).
set -eu

REPO="${RONIN_REPO:-shashifromearth/ronin}"
VERSION="${RONIN_VERSION:-latest}"
DIR="${RONIN_INSTALL_DIR:-$HOME/.local/bin}"
BASE="${RONIN_DOWNLOAD_BASE:-}"
TARGET="${RONIN_TARGET:-}"
NO_SETUP="${RONIN_NO_SETUP:-}"

say() { printf '%s\n' "$*" >&2; }
die() { say "error: $*"; exit 1; }

while [ $# -gt 0 ]; do
  case "$1" in
    --version) [ $# -ge 2 ] || die "--version needs a value"; VERSION="$2"; shift 2 ;;
    --dir) [ $# -ge 2 ] || die "--dir needs a value"; DIR="$2"; shift 2 ;;
    --no-setup) NO_SETUP=1; shift ;;
    -h|--help) sed -n '2,15p' "$0" 2>/dev/null | sed 's/^# \{0,1\}//'; exit 0 ;;
    *) die "unknown argument: $1 (try --help)" ;;
  esac
done

if [ -z "$TARGET" ]; then
  os="$(uname -s)"; arch="$(uname -m)"
  case "$arch" in
    x86_64|amd64) arch=x86_64 ;;
    aarch64|arm64) arch=aarch64 ;;
    *) die "no prebuilt ronin for CPU '$arch'; build from source: cargo install --path crates/ronin-cli" ;;
  esac
  case "$os" in
    Linux) TARGET="$arch-unknown-linux-gnu" ;;
    Darwin) TARGET="$arch-apple-darwin" ;;
    MINGW*|MSYS*|CYGWIN*) die "on Windows, use install.ps1 (PowerShell)" ;;
    *) die "no prebuilt ronin for '$os'; build from source: cargo install --path crates/ronin-cli" ;;
  esac
fi

case "$VERSION" in
  latest|v[0-9]*) ;;
  [0-9]*) VERSION="v$VERSION" ;;
  *) die "--version: expected latest or a tag like v0.2.0, got '$VERSION'" ;;
esac
if [ -z "$BASE" ]; then
  case "$REPO" in */*) ;; *) die "RONIN_REPO must be owner/name" ;; esac
  if [ "$VERSION" = latest ]; then
    BASE="https://github.com/$REPO/releases/latest/download"
  else
    BASE="https://github.com/$REPO/releases/download/$VERSION"
  fi
fi

ARCHIVE="ronin-$TARGET.tar.gz"
TMP="$(mktemp -d 2>/dev/null || mktemp -d -t ronin)"
trap 'rm -rf "$TMP"' EXIT INT TERM

fetch() {
  if command -v curl >/dev/null 2>&1; then
    curl -fsSL --proto '=https,http' --retry 2 -o "$2" "$1"
  elif command -v wget >/dev/null 2>&1; then
    wget -q -O "$2" "$1"
  else
    die "needs curl or wget"
  fi
}

sha256() {
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum "$1" | cut -d' ' -f1
  elif command -v shasum >/dev/null 2>&1; then
    shasum -a 256 "$1" | cut -d' ' -f1
  else
    die "needs sha256sum or shasum to verify the download"
  fi
}

say "Downloading $ARCHIVE ($VERSION)…"
fetch "$BASE/$ARCHIVE" "$TMP/$ARCHIVE" || die "could not download $BASE/$ARCHIVE"
fetch "$BASE/SHA256SUMS" "$TMP/SHA256SUMS" || die "could not download $BASE/SHA256SUMS"

want="$(awk -v f="$ARCHIVE" '{ n = $2; sub(/^\*/, "", n); if (n == f) print $1 }' "$TMP/SHA256SUMS" | head -n 1)"
[ -n "$want" ] || die "SHA256SUMS lists no $ARCHIVE"
got="$(sha256 "$TMP/$ARCHIVE")"
if [ "$got" != "$want" ]; then
  die "checksum mismatch for $ARCHIVE (expected $want, got $got); nothing was installed"
fi
say "Checksum OK."

tar -xzf "$TMP/$ARCHIVE" -C "$TMP" || die "could not unpack $ARCHIVE"
BIN="$TMP/ronin-$TARGET/ronin"
[ -f "$BIN" ] || die "$ARCHIVE holds no ronin-$TARGET/ronin"

mkdir -p "$DIR"
cp "$BIN" "$DIR/ronin.tmp"
chmod 755 "$DIR/ronin.tmp"
mv -f "$DIR/ronin.tmp" "$DIR/ronin"
"$DIR/ronin" --version >/dev/null 2>&1 || die "installed $DIR/ronin, but it does not run on this machine"
say "Installed $("$DIR/ronin" --version) to $DIR/ronin"

case ":$PATH:" in
  *":$DIR:"*) ;;
  *) say ""; say "$DIR is not on your PATH. Add it, e.g.:"; say "  echo 'export PATH=\"$DIR:\$PATH\"' >> ~/.profile" ;;
esac
say ""
# `curl … | sh` gives the script a pipe for stdin, so setup reads the terminal directly.
if [ -z "$NO_SETUP" ] && [ -t 1 ] && (exec </dev/tty) 2>/dev/null; then
  say "Starting ronin setup (one screen; Enter accepts). Skip it next time with --no-setup."
  "$DIR/ronin" setup </dev/tty || say "Setup did not finish. Run it again any time: ronin setup"
else
  say "Next: ronin setup      # one screen: finds your repo, sign-ins and keys, then a working config"
fi
