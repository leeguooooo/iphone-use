#!/bin/sh
set -eu
umask 077
case "$(uname -s)" in Darwin) ;; *) echo 'browser-use-bridge currently supports macOS.' >&2; exit 1;; esac
version="${IPU_BROWSER_BRIDGE_VERSION:-latest}"
base=https://github.com/leeguooooo/iphone-use/releases/latest/download
if [ "$version" != latest ]; then
  case "$version" in *[!A-Za-z0-9._-]*) echo 'Invalid version' >&2; exit 1;; esac
  base="https://github.com/leeguooooo/iphone-use/releases/download/$version"
fi
stage="$(mktemp -d)"
trap 'rm -rf "$stage"' EXIT HUP INT TERM
asset=browser-use-bridge-macos-universal.tar.gz
curl -fL --retry 2 "$base/$asset" -o "$stage/$asset"
curl -fL --retry 2 "$base/$asset.sha256" -o "$stage/$asset.sha256"
expected=$(awk -v name="$asset" '
  NR != 1 || NF != 2 || length($1) != 64 || $1 ~ /[^0-9a-fA-F]/ || ($2 != name && $2 != "*" name) {exit 1}
  {print tolower($1)}
  END {if (NR != 1) exit 1}
' "$stage/$asset.sha256") || { echo "Invalid SHA-256 record for $asset" >&2; exit 1; }
result=$(shasum -a 256 "$stage/$asset") || { echo "SHA-256 verification failed for $asset" >&2; exit 1; }
[ "${result%% *}" = "$expected" ] || { echo "SHA-256 mismatch for $asset" >&2; exit 1; }
test "$(tar -tzf "$stage/$asset")" = browser-use-bridge
if tar -tvzf "$stage/$asset" | awk '{print substr($0,1,1)}' | grep -E '[lh]' >/dev/null; then exit 1; fi
tar -xzf "$stage/$asset" -C "$stage"
codesign --verify "$stage/browser-use-bridge"
mkdir -p "$HOME/.local/bin"
install -m 755 "$stage/browser-use-bridge" "$HOME/.local/bin/browser-use-bridge"
echo "Installed $HOME/.local/bin/browser-use-bridge"
