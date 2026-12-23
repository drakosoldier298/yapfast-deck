#!/usr/bin/env bash
# Deck Bridge is a QuickJS (API 2) plugin: plugin.js is the source, there is
# nothing to compile. This checks syntax and the manifest, then reminds how
# to install. YapFast folder-installs watch this directory.
set -euo pipefail
cd "$(dirname "$0")"
node --check plugin.js
python3 -c "import json; d=json.load(open('yapfast-plugin.json')); assert d['api']==2 and d['script']=='plugin.js'; print('manifest OK:', d['version'])"
echo "Install: YapFast → Plugins → Add → from folder → pick this directory."
echo "(The old Rust/WASM build is archived in legacy-wasm/.)"
