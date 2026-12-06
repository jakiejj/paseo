#!/usr/bin/env bash
set -euo pipefail

if [[ $# != 3 ]]; then
    echo "Usage: $0 <ET Tunnel SDK Git checkout> <libsodium-sys-0.2.7.crate> <output.xcframework>" >&2
    exit 2
fi

module_dir=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
sdk_repo=$(cd -- "$1" && pwd)
sodium_archive=$(cd -- "$(dirname -- "$2")" && pwd)/$(basename -- "$2")
output=$3
sdk_revision=25a1b4ca22854bd35c8540c2467a556aafd3b067
sodium_hash=6b779387cd56adfbc02ea4a668e704f729be8d6a6abd2c27ca5ee537849a92fd
[[ ! -e "$output" ]] || { echo "Output already exists: $output" >&2; exit 1; }
[[ $(shasum -a 256 < "$sodium_archive" | awk '{print $1}') == "$sodium_hash" ]] ||
    { echo 'libsodium source checksum mismatch' >&2; exit 1; }

work=$(mktemp -d "${TMPDIR:-/tmp}/paseo-et-rust.XXXXXXXX")
trap 'rm -rf "$work"' EXIT
mkdir -p "$work/sdk" "$work/adapter" "$work/consumer"
git -C "$sdk_repo" archive "$sdk_revision" -- Cargo.toml src examples | tar xf - -C "$work/sdk"
cp -R "$module_dir/src" "$module_dir/Cargo.toml" "$work/adapter/"
cp -R "$module_dir/native/src" "$module_dir/native/include" "$module_dir/native/Cargo.lock" "$work/consumer/"
cp "$module_dir/native/Cargo.toml.in" "$work/consumer/Cargo.toml"
tar xf "$sodium_archive" -C "$work"

unset SODIUM_SHARED SODIUM_USE_PKG_CONFIG
export IPHONEOS_DEPLOYMENT_TARGET=16.0
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$work/target}"
cat > "$work/check-link.c" <<'C'
#include "PaseoEtNative.h"
int main(void) {
    PaseoEtNativeSocket *socket = paseo_et_new();
    paseo_et_close(socket);
    paseo_et_free(socket);
    return 0;
}
C

args=()
for sdk in iphoneos iphonesimulator; do
    triple=aarch64-apple-ios
    target=arm64-apple-ios16.0
    if [[ $sdk == iphonesimulator ]]; then
        triple+=-sim
        target+=-simulator
    fi
    export SDKROOT
    SDKROOT=$(xcrun --sdk "$sdk" --show-sdk-path)
    sodium="$work/sodium-$sdk"
    mkdir -p "$sodium"
    (
        cd "$sodium"
        clang=$(xcrun --sdk "$sdk" --find clang)
        CC="$clang" CFLAGS="-O2 -target $target -isysroot $SDKROOT" \
            "$work/libsodium-sys-0.2.7/libsodium/configure" --host=aarch64-apple-darwin \
            --enable-static --disable-shared --with-pic --prefix="$sodium/install"
        make -j4
        make install
    ) > "$sodium/build.log" 2>&1 || { tail -30 "$sodium/build.log" >&2; exit 1; }

    SODIUM_LIB_DIR="$sodium/install/lib" cargo build --locked --release \
        --manifest-path "$work/consumer/Cargo.toml" --target "$triple"
    lib="$CARGO_TARGET_DIR/$triple/release/libpaseo_et_native.a"
    xcrun lipo "$lib" -verify_arch arm64
    xcrun --sdk "$sdk" clang -target "$target" -isysroot "$SDKROOT" \
        -I "$work/consumer/include" "$work/check-link.c" "$lib" -lz -o "$work/check-link-$sdk"
    args+=(-library "$lib" -headers "$work/consumer/include")
done

xcodebuild -create-xcframework "${args[@]}" -output "$work/PaseoEtNative.xcframework"
mkdir -p -- "$(dirname -- "$output")"
mv "$work/PaseoEtNative.xcframework" "$output"
