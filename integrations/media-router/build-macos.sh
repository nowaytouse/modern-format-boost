#!/usr/bin/env bash
set -euo pipefail
HERE=$(cd "$(dirname "$0")" && pwd)
OUT=${1:?Pass the destination binary path}
ARCHS=${ARCHS:-"arm64 x86_64"}
inputs=()
for arch in $ARCHS; do
  case "$arch" in
    arm64) triple=aarch64-apple-darwin; minimum=11.0 ;;
    x86_64) triple=x86_64-apple-darwin; minimum=10.15.7 ;;
    *) echo "unsupported architecture: $arch" >&2; exit 2 ;;
  esac
  MACOSX_DEPLOYMENT_TARGET=$minimum cargo build --locked --release --manifest-path "$HERE/Cargo.toml" --target-dir "$HERE/target" --target "$triple" -p pemia-media-router
  inputs+=("$HERE/target/$triple/release/pemia-media-router")
done
if [ ${#inputs[@]} -gt 1 ]; then
  lipo -create "${inputs[@]}" -output "$OUT"
else
  install -m 755 "${inputs[0]}" "$OUT"
fi
lipo -verify_arch $ARCHS "$OUT"
shasum -a 256 "$OUT"
