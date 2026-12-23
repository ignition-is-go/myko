#!/bin/sh
# Builds the native binary and the browser bundle (www/pkg, not committed).
set -e
cd "$(dirname "$0")"
cargo build --release -p spike-native
cargo build --release -p spike-web --target wasm32-unknown-unknown
wasm-bindgen --target web --out-dir www/pkg \
  "${CARGO_TARGET_DIR:-target}/wasm32-unknown-unknown/release/spike_web.wasm"
