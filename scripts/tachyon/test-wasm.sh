#!/usr/bin/env bash
set -euo pipefail
root=$(CDPATH='' cd -- "$(dirname -- "$0")/../.." && pwd)
cd "$root"
rustup target add wasm32-unknown-unknown
cargo build --locked -p tachyon-frontend --target wasm32-unknown-unknown --release
xmas=${XMAS_BIN:-$root/../Xmas.JS/target/debug/xmas}
"$xmas" scripts/tachyon/wasm-probe.mjs
