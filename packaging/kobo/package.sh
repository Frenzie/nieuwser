#!/usr/bin/env bash
# Cross-compile the e-ink build of Nieuwser and package it for Kobo e-readers:
#
#   $DIST/nieuwser-<version>-kobo.zip
#
# The archive is extracted at the top of the reader's storage. It holds the app in
# .adds/nieuwser/ and a NickelMenu entry in .adds/nm/nieuwser.
#
# Usage: packaging/kobo/package.sh [--skip-build]
#
# The cross-compiler is downloaded at a verified pin into .eink/ (override: KOBO_TOOLCHAIN_ROOT).
# NIEUWSER_FONTS names the directory with the Noto Sans TTF files to ship (Debian/Ubuntu:
# fonts-noto-core).
set -euo pipefail
# shellcheck source=../env.sh
. "$(dirname "${BASH_SOURCE[0]}")/../env.sh"
HERE="$ROOT/packaging/kobo"

SKIP_BUILD=0
while [ $# -gt 0 ]; do
  case "$1" in
    --skip-build) SKIP_BUILD=1; shift ;;
    -h | --help) sed -n '2,13p' "$0"; exit 0 ;;
    *) echo "unknown argument: $1" >&2; exit 2 ;;
  esac
done

# koxtoolchain's "kobo" toolchain: glibc 2.15, which every Kobo firmware can run.
TC=arm-kobo-linux-gnueabihf
TC_URL=https://github.com/koreader/koxtoolchain/releases/download/2026.08/kobo.tar.zst
TC_SHA256=326dd2a2a5ca371073c4ebc783d578f93f4122d83c46b84ec85b9e3ed5ff2305
TC_ROOT="${KOBO_TOOLCHAIN_ROOT:-$ROOT/.eink}"
TARGET=armv7-unknown-linux-gnueabihf
FONTS="${NIEUWSER_FONTS:-/usr/share/fonts/truetype/noto}"

echo "==> Nieuwser $VERSION for Kobo"

if [ "$SKIP_BUILD" = 0 ]; then
  if [ ! -x "$TC_ROOT/x-tools/$TC/bin/$TC-gcc" ]; then
    mkdir -p "$TC_ROOT"
    curl -fL --retry 3 -o "$TC_ROOT/kobo.tar.zst" "$TC_URL"
    got="$(sha256_of "$TC_ROOT/kobo.tar.zst")"
    if [ "$got" != "$TC_SHA256" ]; then
      echo "error: checksum mismatch for $TC_URL: got $got" >&2
      exit 1
    fi
    tar --zstd -xf "$TC_ROOT/kobo.tar.zst" -C "$TC_ROOT"
    rm "$TC_ROOT/kobo.tar.zst"
  fi
  (
    cd "$ROOT"
    export PATH="$TC_ROOT/x-tools/$TC/bin:$PATH"
    export CC_armv7_unknown_linux_gnueabihf=$TC-gcc
    export CXX_armv7_unknown_linux_gnueabihf=$TC-g++
    export AR_armv7_unknown_linux_gnueabihf=$TC-ar
    export CARGO_TARGET_ARMV7_UNKNOWN_LINUX_GNUEABIHF_LINKER=$TC-gcc
    cargo build --release --locked -p nieuwser --no-default-features --features eink \
      --target "$TARGET"
  )
fi

WORK="$CARGO_TARGET_DIR/kobo-package"
STAGE="$WORK/root"
APP="$STAGE/.adds/nieuwser"
rm -rf "$WORK"

install -Dm755 "$CARGO_TARGET_DIR/$TARGET/release/nieuwser" "$APP/nieuwser"
install -Dm755 "$HERE/nieuwser.sh" "$APP/nieuwser.sh"
install -Dm644 "$HERE/nickelmenu" "$STAGE/.adds/nm/nieuwser"
mkdir -p "$APP/fonts"
for style in Regular Bold Italic BoldItalic; do
  install -m644 "$FONTS/NotoSans-$style.ttf" "$APP/fonts/"
done
# The fonts' licence (OFL) asks to travel with them.
if [ -f /usr/share/doc/fonts-noto-core/copyright ]; then
  install -m644 /usr/share/doc/fonts-noto-core/copyright "$APP/fonts/LICENSE.txt"
fi
copy_docs "$APP"
find "$STAGE" -exec touch -h -d "@$SOURCE_DATE_EPOCH" {} +

OUT="$DIST/nieuwser-$VERSION-kobo.zip"
rm -f "$OUT"
(cd "$STAGE" && zip -qrX "$OUT" .adds)
echo "==> $OUT"
