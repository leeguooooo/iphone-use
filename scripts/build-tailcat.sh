#!/usr/bin/env bash
# The phone's side of tailcat (tailnet/phone) as a static library for the
# iPhone app: apps/ios/SessionLibraries/<platform>/libipu_tailcat.a
set -euo pipefail
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
case "${1:-device}" in
  device) SDK=iphoneos; MIN=-miphoneos-version-min=15.0 ;;
  simulator) SDK=iphonesimulator; MIN=-mios-simulator-version-min=15.0 ;;
  *) echo "Usage: build-tailcat.sh device|simulator" >&2; exit 2 ;;
esac
OUT="$ROOT/apps/ios/SessionLibraries/$SDK"
FLAGS="-isysroot $(xcrun --sdk "$SDK" --show-sdk-path) -arch arm64 $MIN"
TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT
cd "$ROOT/tailnet"
# The tags leave out what tailcat does not use (its own build-tags.txt).
CGO_ENABLED=1 GOOS=ios GOARCH=arm64 CC="$(xcrun --sdk "$SDK" --find clang)" \
  CGO_CFLAGS="$FLAGS" CGO_LDFLAGS="$FLAGS" \
  go build -trimpath -tags "$(tr -d '\n' < phone/build-tags.txt)" -ldflags "-s -w" \
  -buildmode=c-archive -o "$TMP/libipu_tailcat.a" ./phone
mkdir -p "$OUT"
cp "$TMP/libipu_tailcat.a" "$OUT/"
echo "$OUT/libipu_tailcat.a"
