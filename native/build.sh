#!/usr/bin/env bash
# Builds the Rust-native libcanvas_stream for the current OS/arch into <output-dir>/<os>-<arch>/.
# Usage: native/build.sh <output-dir>
set -euo pipefail

ROOT=$(cd "$(dirname "$0")" && pwd)
OUT=${1:?usage: native/build.sh <output-dir>}
mkdir -p "$OUT"

if [ -n "${FORGE_BIN:-}" ]; then
  FORGE=$FORGE_BIN
elif command -v forge >/dev/null 2>&1; then
  FORGE=$(command -v forge)
elif [ -x "$HOME/.forge/bin/forge" ]; then
  FORGE="$HOME/.forge/bin/forge"
else
  echo "native/build.sh: forge not found (install Forge or set FORGE_BIN)" >&2
  exit 1
fi

uname_s=$(uname -s)
uname_m=$(uname -m)
case "$uname_s" in
  Linux)  os=linux ;;
  Darwin) os=macos ;;
  MINGW*|MSYS*|CYGWIN*) os=windows ;;
  *) echo "native/build.sh: unsupported OS: $uname_s" >&2; exit 1 ;;
esac
case "$uname_m" in
  x86_64|amd64) arch=x64 ;;
  aarch64|arm64) arch=arm64 ;;
  *) echo "native/build.sh: unsupported arch: $uname_m" >&2; exit 1 ;;
esac

if [ "$os" = "windows" ]; then
  LIB=canvas_stream.dll
elif [ "$os" = "macos" ]; then
  LIB=libcanvas_stream.dylib
else
  LIB=libcanvas_stream.so
fi

DEST="$OUT/$os-$arch"
mkdir -p "$DEST"
cd "$ROOT"
"$FORGE" build --release
SRC="$ROOT/target/release/$LIB"
if [ ! -f "$SRC" ]; then
  echo "native/build.sh: expected build artifact $SRC" >&2
  exit 1
fi
cp -f "$SRC" "$DEST/$LIB"
echo "Built $DEST/$LIB (Rust/Forge)"
