#!/usr/bin/env bash
# update.sh — refresh + rebuild + reinstall both YapFast Deck Bridge plugins.
#
# What it does:
#   1. Refreshes the vendored yapfast-pdk from the feat/plugins branch
#      (unless --no-pdk), so ABI changes on the branch get picked up.
#   2. Rebuilds yapfast-plugin/plugin.wasm (YapFast folder-install picks the
#      save up automatically — no reinstall step needed there).
#   3. Rebuilds the OpenDeck release binary, copies it into the .sdPlugin
#      bundle, and installs the bundle to OpenDeck's plugins dir
#      (unless --no-install).
#
# Usage:
#   ./update.sh [--no-pdk] [--no-install] [--restart]
#
# Env overrides:
#   YAPFAST_PLUGINS_REPO   (default: https://github.com/blockgameentity/yapfast.git)
#   YAPFAST_PLUGINS_BRANCH (default: feat/plugins)
#   OPENDECK_PLUGINS_DIR   (default: ~/.config/opendeck/plugins)
set -euo pipefail

ROOT="$(cd "$(dirname "$0")" && pwd)"
REPO="${YAPFAST_PLUGINS_REPO:-https://github.com/blockgameentity/yapfast.git}"
BRANCH="${YAPFAST_PLUGINS_BRANCH:-feat/plugins}"
DEST_BASE="${OPENDECK_PLUGINS_DIR:-$HOME/.config/opendeck/plugins}"

REFRESH_PDK=1
INSTALL=1
RESTART=0
for arg in "$@"; do
  case "$arg" in
    --no-pdk) REFRESH_PDK=0 ;;
    --no-install) INSTALL=0 ;;
    --restart) RESTART=1 ;;
    -h|--help)
      sed -n '2,20p' "$0"
      exit 0 ;;
    *) echo "update.sh: unknown flag $arg (see --help)" >&2; exit 2 ;;
  esac
done

step() { printf '\n==> %s\n' "$*"; }

# --- 0. Prerequisites -------------------------------------------------------
command -v cargo >/dev/null || { echo "missing: cargo (install rustup)" >&2; exit 1; }
command -v python3 >/dev/null || { echo "missing: python3 (for JSON checks)" >&2; exit 1; }

# --- 1. Refresh the PDK ------------------------------------------------------
if [ "$REFRESH_PDK" -eq 1 ]; then
  step "Refreshing yapfast-pdk from $BRANCH"
  rm -rf "$ROOT/.pdk-tmp"
  git clone --depth 1 --branch "$BRANCH" --filter=blob:none --sparse "$REPO" "$ROOT/.pdk-tmp"
  git -C "$ROOT/.pdk-tmp" sparse-checkout set pdk/rust
  mkdir -p "$ROOT/pdk"
  rm -rf "$ROOT/pdk/rust"
  mv "$ROOT/.pdk-tmp/pdk/rust" "$ROOT/pdk/rust"
  rm -rf "$ROOT/.pdk-tmp"
else
  step "Skipping PDK refresh (--no-pdk)"
  [ -d "$ROOT/pdk/rust/src" ] || { echo "no vendored PDK at pdk/rust — rerun without --no-pdk" >&2; exit 1; }
fi

# --- 2. YapFast companion -----------------------------------------------------
step "Building YapFast companion (plugin.wasm)"
rustup target add wasm32-unknown-unknown >/dev/null
(
  cd "$ROOT/yapfast-plugin"
  cargo build --release --target wasm32-unknown-unknown
  cp target/wasm32-unknown-unknown/release/yapfast_deck_bridge.wasm plugin.wasm
  if command -v wasm-opt >/dev/null 2>&1; then
    wasm-opt -Oz plugin.wasm -o plugin.wasm
    echo "wasm-opt -Oz applied."
  fi
)
python3 -c "import json; json.load(open('$ROOT/yapfast-plugin/yapfast-plugin.json')); print('manifest JSON OK')"
ls -lh "$ROOT/yapfast-plugin/plugin.wasm"
echo "YapFast picks the new plugin.wasm up on save (folder install). Recheck the Deck Bridge row for faults / new consent."

# --- 3. OpenDeck plugin --------------------------------------------------------
step "Building OpenDeck plugin"
(
  cd "$ROOT/opendeck-plugin"
  cargo test 2>&1 | tail -n 3
  cargo build --release
  cp -f target/release/oyapfast-x86_64-unknown-linux-gnu com.yapfast.deck.sdPlugin/
)
python3 -c "import json; d=json.load(open('$ROOT/opendeck-plugin/com.yapfast.deck.sdPlugin/manifest.json')); print('actions:', [a['UUID'] for a in d['Actions']])"

# --- 4. Install into OpenDeck ---------------------------------------------------
if [ "$INSTALL" -eq 1 ]; then
  step "Installing to $DEST_BASE/com.yapfast.deck.sdPlugin"
  mkdir -p "$DEST_BASE"
  rm -rf "$DEST_BASE/com.yapfast.deck.sdPlugin"
  cp -r "$ROOT/opendeck-plugin/com.yapfast.deck.sdPlugin" "$DEST_BASE/"
  echo "Installed. Restart OpenDeck to load it."
else
  step "Skipping install (--no-install)"
fi

# --- 5. Optional restart ---------------------------------------------------------
if [ "$RESTART" -eq 1 ]; then
  step "Restarting OpenDeck"
  pkill -x opendeck 2>/dev/null || pkill -f 'opendeck' 2>/dev/null || true
  sleep 1
  if command -v opendeck >/dev/null 2>&1; then
    nohup opendeck >/dev/null 2>&1 &
    echo "OpenDeck relaunched (pid $!)."
  else
    echo "OpenDeck stopped (was it running?). Launch it from your app menu — 'opendeck' is not on PATH."
  fi
fi

step "Done"
