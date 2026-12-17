#!/bin/bash
set -euo pipefail
module=$(cd "$(dirname "$0")/.." && pwd)
cd "$module/../../../../rust"
export IPHONEOS_DEPLOYMENT_TARGET=16.4
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$PWD/target}"
args=()
for target in aarch64-apple-ios aarch64-apple-ios-sim; do
  cargo build --locked --release -p paseo-lan --target "$target"
  args+=(-library "$CARGO_TARGET_DIR/$target/release/libpaseo_lan.a")
done
vendor="$module/ios/vendor"
mkdir -p "$vendor"
work=$(mktemp -d "$vendor/.lan.XXXXXXXX")
xcodebuild -create-xcframework "${args[@]}" -output "$work/PaseoLan.xcframework"
if [[ -d "$vendor/PaseoLan.xcframework" ]]; then
  mv "$vendor/PaseoLan.xcframework" "$work/previous"
fi
mv "$work/PaseoLan.xcframework" "$vendor/"
find "$work" -depth -delete
