#!/usr/bin/env bash
# Build the Deck Bridge YapFast companion to plugin.wasm
set -euo pipefail
cd "$(dirname "$0")"

if [ ! -d "../pdk/rust/src" ]; then
  echo "Fetching yapfast-pdk from feat/plugins (sparse, pdk/rust only)…"
  rm -rf .pdk-tmp
  git clone --depth 1 --branch feat/plugins --filter=blob:none --sparse \
    https://github.com/blockgameentity/yapfast.git .pdk-tmp
  git -C .pdk-tmp sparse-checkout set pdk/rust
  mkdir -p ../pdk
  rm -rf ../pdk/rust
  mv .pdk-tmp/pdk/rust ../pdk/rust
  rm -rf .pdk-tmp
fi

rustup target add wasm32-unknown-unknown
cargo build --release --target wasm32-unknown-unknown
cp target/wasm32-unknown-unknown/release/yapfast_deck_bridge.wasm plugin.wasm
ls -lh plugin.wasm
echo "Install: YapFast → Plugins → Add → from folder → pick this directory."

if command -v wasm-opt >/dev/null 2>&1; then
  wasm-opt -Oz plugin.wasm -o plugin.wasm
  echo "wasm-opt -Oz applied."
fi
