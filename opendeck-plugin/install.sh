#!/usr/bin/env bash
# Install the built OpenDeck plugin into OpenDeck's config dir (Linux).
set -euo pipefail
cd "$(dirname "$0")"
cargo build --release
SRC="com.yapfast.deck.sdPlugin"
BIN="target/release/oyapfast-x86_64-unknown-linux-gnu"
cp -f "$BIN" "$SRC/"
DEST="${OPENDECK_PLUGINS_DIR:-$HOME/.config/opendeck/plugins}/com.yapfast.deck.sdPlugin"
mkdir -p "$(dirname "$DEST")"
rm -rf "$DEST"
cp -r "$SRC" "$DEST"
echo "Installed to $DEST — restart OpenDeck."
