#!/usr/bin/env bash
set -euo pipefail

cd "$(dirname "$0")/.."
target="${CARGO_TARGET_DIR:-$PWD/target}"
export CARGO_TARGET_DIR="$target/web-build"
# GPUI's wasm_thread dependency currently uses an unstable wasm intrinsic.
export RUSTC_BOOTSTRAP=wasm_thread
profile=release
if [[ ${1:-} == --debug ]]; then profile=dev; shift; fi
if (($#)); then echo 'usage: build-chat-web.sh [--debug]' >&2; exit 2; fi
cargo build --locked --manifest-path web/Cargo.toml --target wasm32-unknown-unknown --profile "$profile"
if [[ $profile == dev ]]; then profile=debug; fi
out="$target/share/miniflow/chat-web"
mkdir -p "$out"
wasm-bindgen --target web --out-dir "$out" --out-name chat --no-typescript \
  "$CARGO_TARGET_DIR/wasm32-unknown-unknown/$profile/miniflow_chat_ui.wasm"
cp web/index.html web/boot.js "$out/"
printf 'Chat assets: %s
' "$out"
