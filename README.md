# YapFast Deck Bridge — mute & deafen from your Stream Deck

Controls YapFast voice mute/deafen from OpenDeck (Elgato Stream Deck compatible)
on Linux.

Two halves, one bridge:

- `yapfast-plugin/` — tiny YapFast QuickJS companion (`com.yapfast.deck-bridge`,
  API 2; the old Rust/WASM build is archived in `yapfast-plugin/legacy-wasm/`).
  Holds `voice.read` + `voice.control` and exposes them on loopback via the
  powerful tier's `net.listen` (`GET /state`, `POST /mute`, `POST /deafen`).
  YapFast keeps the Discord token, rate limiter and your server permissions —
  the plugin only asks YapFast to flip its own Mute/Deafen buttons.
- `opendeck-plugin/` — real OpenDeck plugin (`com.yapfast.deck`), Rust single
  binary (no Node/Wine). Keys: **Toggle Mute**, **Toggle Deafen** (live on/off
  icons), **Open Server** (jumps to a Discord server/channel, shows the
  server's icon), **Open DM** (jumps to a DM / group DM; per-key avatar, or a
  Custom image override).

```
[Stream Deck] <-> [OpenDeck plugin] --HTTP 127.0.0.1:17843 + Bearer token--> [YapFast companion] --voice.set--> YapFast call
```

## Quick start (Linux)

```sh
git clone https://github.com/drakosoldier298/yapfast-deck.git
cd yapfast-deck
```

Prebuilt binaries are committed (the OpenDeck binary inside the `.sdPlugin`
bundle; the companion is plain `plugin.js`, nothing to compile), so rebuilding
is optional — `./update.sh` rebuilds the OpenDeck half when you change code.

1. YapFast side (needs an API 2 / QuickJS build, e.g. a current 0.6 nightly):
   ```sh
   cd yapfast-plugin
   ./build.sh   # syntax + manifest check only
   ```
   In YapFast: Plugins → Add → from folder → pick `yapfast-plugin/`.
   Turn on **Allow powerful plugins** (Settings → Plugins → Advanced),
   approve the red dialog, **Copy token** on the plugin row.
2. Deck side:
   ```sh
   cd opendeck-plugin
   cargo build --release
   cp -r com.yapfast.deck.sdPlugin ~/.config/opendeck/plugins/
   cp target/release/oyapfast-x86_64-unknown-linux-gnu \
      ~/.config/opendeck/plugins/com.yapfast.deck.sdPlugin/
   ```
   Restart OpenDeck. Drop **YapFast: Toggle Mute** / **Toggle Deafen** on keys.
   In the Property Inspector set host `127.0.0.1`, port `17843`, paste the token.
   For server jumps, drop **YapFast: Open Server**, paste the token, then
   **Load servers** → pick a server → **Load channels** → pick a channel.
   Keep the `open_pending` keybind (`Ctrl+Alt+Y`) bound in YapFast.

**If Load servers / Load channels does nothing**, work down this list —
the picker fetches from the companion live inside YapFast, so silence means
the fetch failed (the status line under the buttons says what):
1. Press **Test connection** first. It hits `GET /health`; a clear error
   beats guessing.
2. Token pasted? Empty token can't even try — the picker tells you.
   Re-copy it in YapFast → Plugins → Deck Bridge → Copy token (revoking
   or reinstalling the companion changes it).
3. Host/port match the companion? Default `127.0.0.1:17843` =
   `listen-port` in `yapfast-plugin.json`.
4. Companion actually running? YapFast → Settings → Plugins → Deck Bridge
   must be enabled, **Allow powerful plugins** on, red dialog approved.
   Quick check outside OpenDeck:
   `curl -H "Authorization: Bearer $TOKEN" localhost:17843/health`
   should print `{"ok":true}`.
5. Empty server list with HTTP 200 = YapFast account not signed in.
6. Load channels finds nothing or shows raw ids: channel names come from
   YapFast's sidebar snapshot (refreshed every time you switch channels), so
   open a channel on each server once in YapFast first. Avatars are verified
   against the person's user id before caching, and each cached avatar records
   who it was attributed to (`avatar_of` + `avatar_uid` in the debug output).
   If the list is still wrong, open the picker Debug section (below the status
   line), press Copy debug info, and paste it — it shows the exact shapes the
   bridge returned. `/deck-forget-avatars` clears cached avatars (optionally
   one room) so they re-resolve; `/deck-avatar-refresh` re-resolves the open
   DM immediately without reopening it. You can also right-click a user, their
   profile, or a DM/group-DM row → **Refresh DM avatar**.
3. Join a voice channel, press the keys. Icons + titles follow
   `voice.state` (`muted`, `deafened`). Outside a call the keys show
   `No call` and `showAlert` on failure.

## API (loopback, token-gated by YapFast)

- `GET /state` → `{ in_call, muted, deafened, room, room_name }`
- `POST /mute { muted?: bool }` → toggles when omitted → `{ muted, deafened }`
- `POST /deafen { deafened?: bool }` → toggles when omitted
- `GET /servers` → `[{ id, name, icon?, unread?, mentions? }]`
- `GET /channels?server=<id>` → `{ server, rooms: [<room id>], details }`
- `POST /open { room?, server? }` → `{ opened: true, room }` at once, or
  `{ armed: true, room }` when no user gesture is around (see below)
- `GET /health` → `{ ok: true }`

Auth is YapFast's own: `Authorization: Bearer <token>`, `Host` must be
loopback. Wrong token → `401` and the plugin never hears of it.

## Why a companion is needed

OpenDeck plugins speak the Elgato/OpenAction websocket; they cannot call the
YapFast guest ABI (`yf_call`) directly. Keybind-only control
(`Ctrl+Shift+M/D`) has no state back. The companion is the thinnest thing that
gives state: `voice.state` for polling + `voice.set { muted, deafened }` for
toggling, both already-gated YapFast actions.

## Safety

- No token ever leaves YapFast. The companion never sees Discord traffic and
  runs WASM-sandboxed in `yapfast-plugins` (Landlock + seccomp on Linux).
- Powerful-tier red install box + first-use dialog + one-click Revoke apply.
  Revoking `net.listen` stops the endpoint at once.
- `voice.set` out of a call changes how the next call starts (same as the
  buttons) — matched to YapFast's built-in `Ctrl+Shift+M/D` behaviour.

## Open Server button (needs a user gesture)

YapFast only opens rooms on a user gesture (typed command, menu row, keybind).
A loopback `POST /open` alone is *not* one, so the flow is two-step:

1. The Deck button `POST /open {room|server}` arms the target (and opens at
   once if you just clicked something in YapFast).
2. The Deck binary fires the companion's `open_pending` keybind
   (`Ctrl+Alt+Y` — keep it bound in YapFast → Settings → Keybinds), which is
   the gesture, and the companion opens the armed room. Key emission uses
   `wtype` (Wayland) → `ydotool` → `xdotool` (X11); if none exists the key
   shows “Press Ctrl+Alt+Y” — press it once.

Setup per key: drop **YapFast: Open Server**, open its Property Inspector,
paste the token, **Load servers** → pick a server → **Load channels** → pick
a channel (or paste a `discord:<server>:<channel>` room id). The companion
also remembers each server's last-opened channel, so `{ server }` alone works
after you've opened one of its channels once in YapFast. `/deck-open <room>`
in the composer opens immediately (typing *is* a gesture) — handy for testing.

## Layout

```
yapfast-plugin/
  yapfast-plugin.json   manifest (api 2, voice.read/control + net.listen + servers.read + keybinds)
  plugin.js             net.listen loop + voice.set + /open + /deck-* commands (QuickJS, no build)
  legacy-wasm/          the old API 1 Rust companion (src/lib.rs), kept for reference
opendeck-plugin/
  Cargo.toml            openaction 2.8, tokio, reqwest, serde
  src/main.rs           ToggleMute / ToggleDeafen + 2s poll loop + OpenServer
  com.yapfast.deck.sdPlugin/
    manifest.json       3 actions, Linux, CodePath binary
    pi/settings.html    host/port/token/poll settings (mute/deafen)
    pi/deck-open.html   host/port/token + server/channel pickers
    actions/*.svg       mic on/off, deafen on/off, open
    icon.svg
```
