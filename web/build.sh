#!/bin/sh
# Builds web/pkg (the engine in WebAssembly) and web/sample.zip (a world to try).
# Then serve web/ with anything, for example: python3 -m http.server -d web
set -eu
cd "$(dirname "$0")/.."
target="${CARGO_TARGET_DIR:-target}"

cargo build --release --target wasm32-unknown-unknown -p untoast-wasm
wasm-bindgen --target web --no-typescript --out-dir web/pkg \
  "$target/wasm32-unknown-unknown/release/untoast_wasm.wasm"
# Optional, a little smaller.
if command -v wasm-opt >/dev/null; then
  wasm-opt -O3 -o web/pkg/untoast_wasm_bg.wasm web/pkg/untoast_wasm_bg.wasm
fi

rm -rf "$target/sample" web/sample.zip
cargo run -p untoast-core --example sample -- "$target/sample"
(cd "$target/sample" && zip -qr - .) > web/sample.zip
