#!/usr/bin/env bash
# Builds the photos node core for device, simulator and the Mac app, generates its Swift bindings, and packs an XCFramework
# into Generated/. Safe to rerun: cargo is incremental and Generated/ is rebuilt in place.
set -euo pipefail

script_dir="$(cd "$(dirname "$0")" && pwd)"
repo_dir="$(cd "$script_dir/../../.." && pwd)"
generated_dir="$script_dir/Generated"
staging_dir="$generated_dir/.staging"
crate=myko-photos-mobile
lib=libmyko_photos_mobile

export IPHONEOS_DEPLOYMENT_TARGET=17.0
# NOTE(ts): C objects built by dependencies do not inherit Cargo's iOS minimum; without these the linker warns
# that archive members target a newer iOS than the app.
export CFLAGS_aarch64_apple_ios="--target=arm64-apple-ios17.0"
export CFLAGS_aarch64_apple_ios_sim="--target=arm64-apple-ios17.0-simulator"
export MACOSX_DEPLOYMENT_TARGET=14.0

for target in aarch64-apple-ios aarch64-apple-ios-sim aarch64-apple-darwin; do
    if ! rustup target list --installed | grep -qx "$target"; then
        echo "missing Rust target $target: rustup target add $target" >&2
        exit 1
    fi
done

cd "$repo_dir"
target_dir="$(cargo metadata --format-version 1 --no-deps | python3 -c 'import json,sys; print(json.load(sys.stdin)["target_directory"])')"
cargo build --release -p "$crate" --target aarch64-apple-ios
cargo build --release -p "$crate" --target aarch64-apple-ios-sim
cargo build --release -p "$crate" --target aarch64-apple-darwin
cargo build -p "$crate" --features bindgen-cli

rm -rf "$staging_dir"
mkdir -p "$staging_dir/bindings" "$staging_dir/headers"
"$target_dir/debug/uniffi-bindgen-swift" \
    --swift-sources --headers --modulemap \
    --module-name MykoPhotosMobileFFI \
    --modulemap-filename module.modulemap \
    --config "$script_dir/uniffi.toml" \
    "$target_dir/debug/$lib.dylib" \
    "$staging_dir/bindings"

cp "$staging_dir/bindings/myko_photos_mobileFFI.h" "$staging_dir/bindings/module.modulemap" "$staging_dir/headers/"
cp "$staging_dir/bindings/myko_photos_mobile.swift" "$generated_dir/"

framework="$generated_dir/MykoPhotosMobileFFI.xcframework"
rm -rf "$framework"
xcodebuild -create-xcframework \
    -library "$target_dir/aarch64-apple-ios/release/$lib.a" -headers "$staging_dir/headers" \
    -library "$target_dir/aarch64-apple-ios-sim/release/$lib.a" -headers "$staging_dir/headers" \
    -library "$target_dir/aarch64-apple-darwin/release/$lib.a" -headers "$staging_dir/headers" \
    -output "$framework" >/dev/null
rm -rf "$staging_dir"

# NOTE(ts): project.yml references this git-ignored file for DEVELOPMENT_TEAM; an empty one keeps generation working.
if [ ! -f "$script_dir/Local.xcconfig" ]; then
    printf '// Set DEVELOPMENT_TEAM = <team id> here for device builds.\n' > "$script_dir/Local.xcconfig"
fi

if command -v xcodegen >/dev/null 2>&1; then
    (cd "$script_dir" && xcodegen generate --quiet)
fi
echo "built $framework"
