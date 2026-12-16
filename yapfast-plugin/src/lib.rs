//! Deck Bridge — exposes YapFast mute/deafen to OpenDeck over loopback.
//!
//! YapFast keeps the Discord token, rate limiter and your server permissions.
//! This plugin only asks YapFast to do what its own Mute/Deafen buttons do
//! (`voice.set { muted, deafened }`) and to report `voice.state`.
//!
//! Transport is the powerful tier's `net.listen` on 127.0.0.1 (see
//! `yapfast-plugin.json` `listen-port`). Every HTTP request needs YapFast's
//! own bearer token (`Authorization: Bearer …`), checked by the parent before
//! this guest hears of it — a wrong token is a 401 the guest never sees.
//!
//! API:
//! - `GET /health` → `{ ok: true, plugin: "com.yapfast.deck-bridge" }`
//! - `GET /state` → `{ in_call, muted, deafened, room, room_name }`
//! - `POST /mute { muted?: bool }` → toggles when omitted
//! - `POST /deafen { deafened?: bool }` → toggles when omitted
//! - `GET /servers` → `[{ id, name, icon?, unread?, mentions? }]`
//! - `GET /channels?server=<id>` → `{ server, rooms: [<room id>] }`
//! - `POST /open { room?, server? }` → opens it when a user gesture is around,
//!   else arms it (`{ armed: true }`) for the `open_pending` keybind.

use yapfast_pdk::json::{json, Value};
use yapfast_pdk::prelude::*;

/// Companion version, from Cargo.toml. Reported by GET /health so a 404 on a
/// newer route can be told apart from a stale install.
const BRIDGE_VERSION: &str = env!("CARGO_PKG_VERSION");

fn health_json() -> String {
    json!({
        "ok": true,
        "plugin": "com.yapfast.deck-bridge",
        "version": BRIDGE_VERSION,
        "api": 1,
        "routes": ["GET /health", "GET /state", "POST /mute", "POST /deafen",
                   "GET /servers", "GET /channels", "POST /open"],
    })
    .to_string()
}
/// Storage keys. Fields are a cache; anything crossing an eviction lives here.
const KEY_PENDING_OPEN: &str = "deck.pending_open";
const KEY_LAST_ROOMS: &str = "deck.last_rooms";
/// Sidebar snapshots per server: `{ <server>: [{ id, name }] }`, refreshed on
/// every room change from `rooms.list` (which carries real channel names).
const KEY_SIDEBAR_ROOMS: &str = "deck.sidebar_rooms";
/// A pending open stays valid this long; the Deck button fires the keybind at once.
const PENDING_OPEN_MS: u64 = 60_000;

#[derive(Default)]
struct DeckBridge {
    /// The `net.listen` call whose later answers are HTTP requests.
    listen_call: Option<u64>,
    /// HTTP requests waiting on a deferred host answer, by its call id.
    /// A plugin holding a request in flight isn't idle, so the instance
    /// survives until the answer lands in `answered`.
    pending_http: Vec<PendingHttp>,
}

/// One HTTP request parked until its deferred host call answers.
#[derive(Debug, Clone)]
struct PendingHttp {
    call: u64,
    request: Value,
    at_ms: u64,
    kind: PendingKind,
}

#[derive(Debug, Clone)]
enum PendingKind {
    Servers,
    Channels {
        server: String,
    },
    Open {
        room: String,
    },
    /// A `rooms.list` refresh with no HTTP request behind it: just feed the
    /// sidebar cache when the answer lands. `server` is the sidebar's server,
    /// for entries carrying bare channel ids.
    SidebarRefresh {
        server: Option<String>,
    },
}

/// Deferred answers older than this are dropped; the Deck retries hourly.
const PENDING_HTTP_MS: u64 = 30_000;

fn prune_pending_http(pending: &mut Vec<PendingHttp>) {
    let now = now_ms();
    pending.retain(|p| now.saturating_sub(p.at_ms) < PENDING_HTTP_MS);
}

fn strip_query(path: &str) -> &str {
    path.split(['?', '#']).next().unwrap_or(path)
}

/// Route key: `METHOD + " " + path-without-query`, upper-cased method.
fn route_key(method: &str, path: &str) -> String {
    format!("{} {}", method.to_ascii_uppercase(), strip_query(path))
}

fn json_body(text: &str) -> Value {
    serde_json::from_str(text).unwrap_or(Value::Null)
}

/// Decode an optional `body_base64` request body to text.
fn decode_body(value: &Value) -> Option<String> {
    let b64 = value.get("body_base64")?.as_str()?;
    if b64.is_empty() {
        return None;
    }
    use base64::Engine as _;
    let raw = base64::engine::general_purpose::STANDARD.decode(b64).ok()?;
    String::from_utf8(raw).ok()
}

/// Minimal percent-decoding for query values (`%40` → `@`). The bridge's
/// loopback clients URL-encode `@me`; without this the `@me` DM scope never
/// matches and the request falls through to a guild lookup.
fn percent_decode(s: &str) -> String {
    fn hex(b: u8) -> Option<u8> {
        match b {
            b'0'..=b'9' => Some(b - b'0'),
            b'a'..=b'f' => Some(b - b'a' + 10),
            b'A'..=b'F' => Some(b - b'A' + 10),
            _ => None,
        }
    }
    let bytes = s.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(h), Some(l)) = (hex(bytes[i + 1]), hex(bytes[i + 2])) {
                out.push(h << 4 | l);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// `?server=…` (or any key) from a request path, percent-decoded.
fn query_param(path: &str, key: &str) -> Option<String> {
    let query = path.split_once('?')?.1.split_once('#').map_or_else(
        || path.split_once('?').map(|(_, q)| q).unwrap_or(""),
        |(q, _)| q,
    );
    query.split('&').find_map(|pair| {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        (k == key).then(|| percent_decode(v))
    })
}

/// A server/channel the Deck asked to open, waiting for a user gesture.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct PendingOpen {
    room: String,
    at_ms: u64,
}

fn now_ms() -> u64 {
    app::now_ms().unwrap_or(0)
}

/// The server part of `discord:<server>:<channel>`; none for DMs and junk.
fn server_of_room(room: &str) -> Option<String> {
    let rest = room.strip_prefix("discord:")?;
    let (server, _) = rest.split_once(':')?;
    (!server.is_empty() && server != "@me").then(|| server.to_string())
}

/// The room to open for a `POST /open`: a room id directly, or the server's
/// last-opened room remembered from `room_selected` events.
fn resolve_open_room(body: &Value, last_rooms: &Value) -> Result<String, String> {
    if let Some(room) = body.get("room").and_then(Value::as_str) {
        let room = room.trim();
        if room.is_empty() {
            return Err("empty room".to_string());
        }
        return Ok(room.to_string());
    }
    if let Some(server) = body.get("server").and_then(Value::as_str) {
        let server = server.trim();
        if let Some(room) = last_rooms
            .get(server)
            .and_then(Value::as_str)
            .map(str::to_owned)
        {
            return Ok(room);
        }
        return Err("no remembered channel for that server: open one of its channels once in YapFast, or send a full room id".to_string());
    }
    Err("send { room } or { server }".to_string())
}

/// A Discord snowflake: digits only, real ones 17-20 digits; 5+ keeps out
/// counts and bitrates while accepting short test ids.
fn is_snowflake(s: &str) -> bool {
    s.len() >= 5 && s.bytes().all(|b| b.is_ascii_digit())
}

/// A full room id, `discord:<server>:<channel>`.
fn is_room_id(s: &str) -> bool {
    let Some(rest) = s.strip_prefix("discord:") else {
        return false;
    };
    matches!(rest.split_once(':'), Some((srv, ch)) if !srv.is_empty() && is_snowflake(ch))
}

/// Keys whose scalar value names one channel (never a list).
const ID_KEYS: [&str; 5] = ["room", "id", "channel", "channel_id", "channelId"];

/// Whether `map` nests more channels (a category/folder shape): a `*channel*`
/// or `threads` key holding an array or object. Such an object names a
/// container, never a channel, so its own id must not compose.
fn is_channel_container(map: &serde_json::Map<String, Value>) -> bool {
    map.iter().any(|(k, v)| {
        let kl = k.to_lowercase();
        (kl.contains("channel") || kl == "threads")
            && !ID_KEYS.contains(&kl.as_str())
            && (v.is_array() || v.is_object())
    })
}
fn push_unique(out: &mut Vec<(String, Option<String>)>, id: String, name: Option<String>) {
    if !out.iter().any(|(have, _)| *have == id) {
        out.push((id, name));
    }
}

/// Best-effort `(id, name, server)` for the open room from a `room_selected`
/// event: the envelope's room (or the payload's id), the payload's name and
/// server when it carries them. The caller fills gaps with `rooms.get`;
/// anything still missing means the event named nothing usable.
fn selected_room_info(
    room: Option<&str>,
    payload: &Value,
) -> Option<(String, Option<String>, Option<String>)> {
    let id = room
        .map(str::to_owned)
        .or_else(|| payload.get("id").and_then(Value::as_str).map(str::to_owned))?;
    if id.is_empty() {
        return None;
    }
    let name = payload
        .get("name")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let server = payload
        .get("server")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .or_else(|| server_of_room(&id))
        .or_else(|| id.strip_prefix("discord:@me:").map(|_| "@me".to_string()));
    Some((id, name, server))
}

/// Cache one visited room directly (id, optional name, server) in the sidebar
/// map. Never clobbers a known name with an empty one.
fn cache_sidebar_room(server: &str, id: &str, name: Option<&str>) {
    let mut map = read_sidebar_rooms();
    if !map.is_object() {
        map = json!({});
    }
    let entry = json!({ "id": id, "name": name.unwrap_or("") });
    let mut merged = false;
    if let Some(Value::Array(list)) = map.get_mut(server) {
        if let Some(pos) = list
            .iter()
            .position(|e| e.get("id").and_then(Value::as_str) == Some(id))
        {
            let known = list[pos].get("name").and_then(Value::as_str).unwrap_or("");
            if !entry["name"].as_str().unwrap_or("").is_empty() || known.is_empty() {
                list[pos] = entry.clone();
            }
            merged = true;
        } else if list.len() < 500 {
            list.push(entry.clone());
            merged = true;
        }
    }
    if !merged {
        map[server] = json!([entry]);
    }
    // Cap servers so one account's list can't grow storage forever.
    if let Some(obj) = map.as_object() {
        if obj.len() > 100 {
            let keys: Vec<String> = obj.keys().take(obj.len() - 100).cloned().collect();
            for k in keys {
                map.as_object_mut().and_then(|o| o.remove(&k));
            }
        }
    }
    let _ = storage::set(KEY_SIDEBAR_ROOMS, &map);
}

/// Best-effort room out of one `servers.details` channel entry, whatever shape
/// it is: a full room id, a bare channel snowflake (composed with `server`),
/// or an object carrying one under `room`/`id`/`channel`/`channel_id` with an
/// optional `name`/`title`/`label`. Numbers count as snowflakes too.
fn channel_entry_in(server: &str, entry: &Value) -> Option<(String, Option<String>)> {
    if let Some(s) = entry.as_str() {
        if is_room_id(s) {
            return Some((s.to_string(), None));
        }
        if is_snowflake(s) {
            return Some((format!("discord:{server}:{s}"), None));
        }
        return None;
    }
    if let Some(n) = entry.as_u64() {
        let s = n.to_string();
        if is_snowflake(&s) {
            return Some((format!("discord:{server}:{s}"), None));
        }
        return None;
    }
    if !entry.is_object() {
        return None;
    }
    let id = ID_KEYS.iter().find_map(|k| entry.get(*k)).and_then(|v| {
        v.as_str()
            .map(str::to_owned)
            .or_else(|| v.as_u64().map(|n| n.to_string()))
    })?;
    let full = if is_room_id(&id) {
        id
    } else if is_snowflake(&id) {
        format!("discord:{server}:{id}")
    } else {
        return None;
    };
    let name = ["name", "title", "label"]
        .iter()
        .find_map(|k| entry.get(*k))
        .and_then(Value::as_str)
        .map(str::to_owned);
    Some((full, name))
}

/// Recurse one channel subtree (a `text_channels`-style list or anything under
/// a `*channel*` key), collecting room ids. Objects that yield an id are not
/// descended into, so a channel's own numbers (bitrate, limits) never compose.
fn collect_channel_subtree(
    server: &str,
    value: &Value,
    out: &mut Vec<(String, Option<String>)>,
    depth: u8,
) {
    if depth > 8 {
        return;
    }
    match value {
        Value::Array(items) => {
            for item in items {
                collect_channel_subtree(server, item, out, depth + 1);
            }
        }
        Value::Object(map) => {
            if is_channel_container(map) {
                // A category/folder shape: its own id is not a channel.
                // Recurse only into nested channel lists.
                for (k, v) in map {
                    let kl = k.to_lowercase();
                    if (kl.contains("channel") || kl == "threads")
                        && (v.is_array() || v.is_object())
                    {
                        collect_channel_subtree(server, v, out, depth + 1);
                    }
                }
            } else if let Some((id, name)) = channel_entry_in(server, value) {
                push_unique(out, id, name);
            } else {
                for v in map.values() {
                    collect_channel_subtree(server, v, out, depth + 1);
                }
            }
        }
        Value::String(_) | Value::Number(_) => {
            if let Some((id, name)) = channel_entry_in(server, value) {
                push_unique(out, id, name);
            }
        }
        _ => {}
    }
}

/// Descend looking for `*channel*`/`threads` keys (roles, emojis and stickers
/// live elsewhere, so their snowflakes can never leak in as channels).
fn collect_under_channel_keys(
    server: &str,
    value: &Value,
    out: &mut Vec<(String, Option<String>)>,
    depth: u8,
) {
    if depth > 8 {
        return;
    }
    match value {
        Value::Object(map) => {
            for (k, v) in map {
                let kl = k.to_lowercase();
                if kl.contains("channel") || kl == "threads" {
                    collect_channel_subtree(server, v, out, depth + 1);
                } else if v.is_object() || v.is_array() {
                    collect_under_channel_keys(server, v, out, depth + 1);
                }
            }
        }
        Value::Array(items) => {
            for item in items {
                collect_under_channel_keys(server, item, out, depth + 1);
            }
        }
        _ => {}
    }
}

/// Room ids for one server: the documented `text_channels`/`voice_channels`
/// first, then a fallback scan of every `*channel*` subtree for builds whose
/// details shape differs.
fn rooms_from_details(server: &str, details: &Value) -> Vec<(String, Option<String>)> {
    let mut out: Vec<(String, Option<String>)> = Vec::new();
    for key in ["text_channels", "voice_channels"] {
        if let Some(list) = details.get(key).and_then(Value::as_array) {
            for entry in list {
                if let Some((id, name)) = channel_entry_in(server, entry) {
                    push_unique(&mut out, id, name);
                }
            }
        }
    }
    if out.is_empty() {
        collect_under_channel_keys(server, details, &mut out, 0);
    }
    out
}

fn read_last_rooms() -> Value {
    storage::get::<Value>(KEY_LAST_ROOMS)
        .unwrap_or(None)
        .unwrap_or_else(|| json!({}))
}

/// Every room id seen per server (`{ server: [room, …] }`), accumulated from
/// `room_selected` events. With `servers.details` returning counts only, this
/// is how visited channels become pickable — and nameable — later.
const KEY_SEEN_ROOMS: &str = "deck.seen_rooms";

fn seen_rooms_for(server: &str) -> Vec<String> {
    storage::get::<Value>(KEY_SEEN_ROOMS)
        .unwrap_or(None)
        .and_then(|map| map.get(server).cloned())
        .and_then(|v| {
            v.as_array().map(|list| {
                list.iter()
                    .filter_map(|e| e.as_str().map(str::to_owned))
                    .collect()
            })
        })
        .unwrap_or_default()
}

fn note_seen_room(server: &str, room: &str) {
    if server.is_empty() || room.is_empty() {
        return;
    }
    let mut map: Value = storage::get::<Value>(KEY_SEEN_ROOMS)
        .unwrap_or(None)
        .unwrap_or_else(|| json!({}));
    if !map.is_object() {
        map = json!({});
    }
    let mut list: Vec<String> = map
        .get(server)
        .and_then(|v| v.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|e| e.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default();
    if !list.iter().any(|r| r == room) {
        list.push(room.to_string());
        if list.len() > 200 {
            list.drain(..list.len() - 200);
        }
        map[server] = Value::Array(list.into_iter().map(Value::String).collect());
        let _ = storage::set(KEY_SEEN_ROOMS, &map);
    }
}

/// Merge visited rooms into the picker's `(id, name?)` list.
fn merge_seen(extra: &mut Vec<(String, Option<String>)>, seen: &[String]) {
    for room in seen {
        if !extra.iter().any(|(id, _)| id == room) {
            extra.push((room.clone(), None));
        }
    }
}

/// Sidebar room names cached per server: `{ <server>: [{ id, name }] }`.
fn read_sidebar_rooms() -> Value {
    storage::get::<Value>(KEY_SIDEBAR_ROOMS)
        .unwrap_or(None)
        .unwrap_or_else(|| json!({}))
}

/// Avatar URLs by room id: `{ room: "https://…" }`. Discord CDN addresses an
/// OpenDeck key can show as-is. Filled from room payloads and, for DMs, the
/// open conversation's member list; capped so it can't grow forever.
const KEY_AVATARS: &str = "deck.avatars";

/// A picture URL out of any avatar/icon-ish field of a room- or person-shaped
/// payload. Only `http(s)` addresses — never `discord://` media references,
/// which resolve inside YapFast's own picture store, not on the public CDN.
fn harvest_avatar(value: &Value) -> Option<String> {
    ["avatar", "icon", "picture", "avatar_url", "icon_url"]
        .iter()
        .find_map(|k| value.get(*k))
        .and_then(Value::as_str)
        .filter(|u| u.starts_with("https://") || u.starts_with("http://"))
        .map(str::to_owned)
}

/// A person's display name out of a person-shaped payload, for attribution.
fn harvest_person_name(value: &Value) -> Option<String> {
    ["display_name", "name", "username", "global_name"]
        .iter()
        .find_map(|k| value.get(*k))
        .and_then(Value::as_str)
        .map(str::to_owned)
        .filter(|s| !s.is_empty())
}

/// A person's user id out of a person-shaped payload. Avatar URLs embed this
/// id (`/avatars/<id>/…`, `/users/<id>/…`), which is what makes an avatar
/// attributable to a person rather than to a guess.
fn harvest_person_id(value: &Value) -> Option<String> {
    value
        .get("id")
        .and_then(Value::as_str)
        .filter(|s| is_snowflake(s))
        .map(str::to_owned)
}

/// How well a member name identifies a DM room: 3 for an exact match ignoring
/// case, 2 for containment either way, 1 for the same leading word, 0 for
/// nothing. Best-match wins over first-match so a bystander whose name merely
/// contains the DM's doesn't steal it from an exact hit.
fn match_rank(room_name: &str, person_name: &str) -> u8 {
    fn words(s: &str) -> Vec<String> {
        s.to_lowercase()
            .split(|c: char| !c.is_alphanumeric())
            .filter(|w| !w.is_empty())
            .map(str::to_owned)
            .collect()
    }
    let (a, b) = (room_name.to_lowercase(), person_name.to_lowercase());
    if a.is_empty() || b.is_empty() {
        return 0;
    }
    if a == b {
        return 3;
    }
    if a.contains(&b) || b.contains(&a) {
        return 2;
    }
    match (words(room_name).first(), words(person_name).first()) {
        (Some(x), Some(y)) if x == y && x.len() > 1 => 1,
        _ => 0,
    }
}

fn first_token(s: &str) -> String {
    s.to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(str::to_owned)
        .next()
        .unwrap_or_default()
}

/// Whether two attributions name the same person: equal user ids, equal names
/// ignoring case, or equal leading words (so "Alice" and "Alice 🤍 PVFM"
/// count as one person). Lenient on purpose — its job is letting a better
/// sighting heal a record, never identifying a stranger.
fn same_person(old_name: Option<&str>, old_pid: Option<&str>, claim: &AvatarClaim) -> bool {
    if let (Some(a), Some(b)) = (&old_pid, &claim.person_id) {
        return a == b;
    }
    match (&old_name, &claim.person) {
        (Some(a), Some(b)) => {
            a.to_lowercase() == b.to_lowercase()
                || (!first_token(a).is_empty() && first_token(a) == first_token(b))
        }
        _ => false,
    }
}

/// Whether the avatar picture belongs to this person: CDN avatar URLs carry
/// the owner's user id as a path segment. Empty ids verify nothing.
fn avatar_belongs_to(url: &str, person_id: &str) -> bool {
    !person_id.is_empty()
        && (url.contains(&format!("/{person_id}/")) || url.contains(&format!("/{person_id}.")))
}

/// One avatar sighting, attributed as far as the evidence reaches.
#[derive(Debug, Clone, Default)]
struct AvatarClaim {
    url: String,
    person: Option<String>,
    person_id: Option<String>,
    /// Structural certainty: the person is the open room's sole partner, or
    /// the URL names them. Certain sightings may correct a conflicting record;
    /// hunches may only fill unattributed ones.
    certain: bool,
}

/// Merge one avatar sighting into the stored value. Returns the value to store,
/// or `None` to keep what's there:
///
/// - identical URL: store only to add missing attribution, else keep;
/// - unattributed new sighting: fills an empty slot, never touches a named one;
/// - named sighting, empty slot: store;
/// - named sighting vs a *different* named record: store only when certain
///   (an open room's sole partner, or a URL carrying their own user id);
/// - a URL that doesn't belong to its claimed person is refused outright.
fn merge_avatar(existing: Option<&Value>, claim: &AvatarClaim) -> Option<Value> {
    if claim.url.is_empty() {
        return None;
    }
    if let Some(pid) = claim.person_id.as_deref() {
        if !avatar_belongs_to(&claim.url, pid) {
            return None;
        }
    }
    let (old_url, old_person, old_pid) = match existing {
        Some(Value::String(u)) => (Some(u.as_str()), None, None),
        Some(v) if v.is_object() => (
            v.get("url").and_then(Value::as_str),
            v.get("person").and_then(Value::as_str),
            v.get("person_id").and_then(Value::as_str),
        ),
        _ => (None, None, None),
    };
    let same_url = old_url == Some(claim.url.as_str());
    let same_person = same_person(old_person, old_pid, claim);
    if same_url {
        let fills_attribution = old_person.is_none() && claim.person.is_some();
        let fills_id = old_pid.is_none() && claim.person_id.is_some();
        if fills_attribution || fills_id {
            return Some(avatar_json(claim));
        }
        return None;
    }
    match (&old_person, &claim.person) {
        // Named record stands, unless this sighting is certain about another.
        (Some(_), Some(_)) if !same_person && !claim.certain => None,
        // Unattributed new sighting never touches a named record.
        (Some(_), None) => None,
        _ => Some(avatar_json(claim)),
    }
}

fn avatar_json(claim: &AvatarClaim) -> Value {
    json!({ "url": claim.url, "person": claim.person, "person_id": claim.person_id })
}

fn note_avatar(room: &str, claim: &AvatarClaim) {
    if room.is_empty() || !(claim.url.starts_with("https://") || claim.url.starts_with("http://")) {
        return;
    }
    let mut map: Value = storage::get::<Value>(KEY_AVATARS)
        .unwrap_or(None)
        .unwrap_or_else(|| json!({}));
    if !map.is_object() {
        map = json!({});
    }
    if let Some(next) = merge_avatar(map.get(room), claim) {
        map[room] = next;
        if let Some(obj) = map.as_object() {
            if obj.len() > 2000 {
                let keys: Vec<String> = obj.keys().take(obj.len() - 2000).cloned().collect();
                for k in keys {
                    map.as_object_mut().and_then(|o| o.remove(&k));
                }
            }
        }
        let _ = storage::set(KEY_AVATARS, &map);
    }
}

fn avatar_entry(room: &str) -> Option<AvatarInfo> {
    let map: Value = storage::get::<Value>(KEY_AVATARS)
        .unwrap_or(None)
        .unwrap_or_else(|| json!({}));
    match map.get(room) {
        // Back-compat: 0.2.6 stored bare URL strings.
        Some(Value::String(url)) => Some(AvatarInfo {
            url: url.clone(),
            person: None,
            person_id: None,
        }),
        Some(v) if v.is_object() => v.get("url").and_then(Value::as_str).map(|url| AvatarInfo {
            url: url.to_string(),
            person: v.get("person").and_then(Value::as_str).map(str::to_owned),
            person_id: v
                .get("person_id")
                .and_then(Value::as_str)
                .map(str::to_owned),
        }),
        _ => None,
    }
}

/// Attribution-carrying avatar record for one room.
#[derive(Debug, Clone, Default)]
struct AvatarInfo {
    url: String,
    person: Option<String>,
    person_id: Option<String>,
}

fn avatar_map(ids: &[String]) -> std::collections::HashMap<String, AvatarInfo> {
    ids.iter()
        .filter_map(|id| avatar_entry(id).map(|entry| (id.clone(), entry)))
        .collect()
}

/// Best-effort avatar for the open DM, attributed so a wrong answer can't
/// stick. The event payload's own picture is trusted outright; a member-list
/// picture is cached only under the name of the person it came from, and only
/// when that name matches the DM — otherwise it may belong to a stale list and
/// is dropped with a log line. Poisoned entries (URL, no person) heal on the
/// next visit with a named match.
/// Last avatar-resolution outcome, surfaced in `/channels` for debugging.
const KEY_AVATAR_STATUS: &str = "deck.avatar_status";

fn set_avatar_status(status: &str) {
    let _ = storage::set(KEY_AVATAR_STATUS, &status.to_string());
}

fn avatar_status() -> Option<String> {
    storage::get::<String>(KEY_AVATAR_STATUS).unwrap_or(None)
}

/// Non-own members of the open conversation: the people list plus why it's
/// empty when it is (denied / deferred / genuinely nobody else here).
fn open_members() -> (Vec<Value>, Option<String>) {
    match call::send(method::PEOPLE_MEMBERS, json!({})) {
        Ok(HostReturn::Ok(v)) => {
            let members: Vec<Value> = v
                .as_array()
                .map(|list| {
                    list.iter()
                        .filter(|p| p.get("own").and_then(Value::as_bool) != Some(true))
                        .cloned()
                        .collect()
                })
                .unwrap_or_default();
            let note = if members.is_empty() {
                Some("member list came back empty".to_string())
            } else {
                None
            };
            (members, note)
        }
        Ok(other) => {
            let note = format!("members deferred/unsupported: {other:?}");
            set_avatar_status(&note);
            (vec![], Some(note))
        }
        Err(e) => {
            let note = format!("members lookup failed: {e}");
            set_avatar_status(&note);
            (vec![], Some(note))
        }
    }
}

fn enrich_room_avatar(room: &str, room_name: Option<&str>, payload: &Value, open: bool) {
    if let Some(url) = harvest_avatar(payload) {
        note_avatar(
            room,
            &AvatarClaim {
                url,
                person: None,
                person_id: None,
                certain: false,
            },
        );
    }
    let (members, members_note) = open_members();
    if let Some(note) = members_note {
        log::info(format!("deck-bridge: avatar lookup {note}"));
    }
    resolve_members(room, room_name, &members, open);
}

/// Best verified claim for one room from one member list. `open` means the
/// members are known to be this room's own (viewing it now, or re-checked
/// after a switch): then the sole partner counts as certain. Otherwise only
/// a name match counts, best rank wins — a stale list never attributes a
/// stranger on its own. Every returned claim passed URL↔id verification.
fn pick_avatar(members: &[Value], room_name: Option<&str>, open: bool) -> Option<AvatarClaim> {
    let mut best: Option<(u8, AvatarClaim)> = None;
    let others: Vec<&Value> = members
        .iter()
        .filter(|p| p.get("own") != Some(&Value::Bool(true)))
        .collect();
    for person in others.iter() {
        let url = match harvest_avatar(person) {
            Some(u) => u,
            None => continue,
        };
        let name = harvest_person_name(person);
        let pid = harvest_person_id(person);
        if let Some(id) = pid.as_deref() {
            if !avatar_belongs_to(&url, id) {
                continue;
            }
        }
        let rank = room_name
            .map(|rn| name.as_deref().map(|n| match_rank(rn, n)).unwrap_or(0))
            .unwrap_or(0);
        // Certain only for the open room's sole verified partner; everywhere
        // else the claim stands on its name match alone.
        let certain = open && others.len() == 1;
        if rank == 0 && !certain {
            continue;
        }
        let score = rank * 2 + certain as u8;
        let claim = AvatarClaim {
            url,
            person: name,
            person_id: pid,
            certain,
        };
        match &best {
            Some((bs, _)) if *bs >= score => {}
            _ => best = Some((score, claim)),
        }
    }
    best.map(|(_, c)| c)
}

/// Match open-conversation members against one room and cache the avatar.
/// Records the outcome.
fn resolve_members(room: &str, room_name: Option<&str>, members: &[Value], open: bool) {
    if let Some(claim) = pick_avatar(members, room_name, open) {
        let label = claim
            .person
            .clone()
            .unwrap_or_else(|| "lone partner".to_string());
        note_avatar(room, &claim);
        let status = format!("matched {label}");
        set_avatar_status(&status);
        log::info(format!("deck-bridge: avatar for a DM cached ({status})"));
        return;
    }
    let status = format!(
        "no member match ({} candidates)",
        members
            .iter()
            .filter(|p| p.get("own") != Some(&Value::Bool(true)))
            .count()
    );
    set_avatar_status(&status);
    log::info(format!("deck-bridge: avatar skipped, {status}"));
}

/// Resolve avatars for known rooms against the currently open conversation.
/// Runs at request time so no room switch is needed: whoever you're looking at
/// right now gets matched by name, with URL↔id verification.
fn resolve_open_conversation(ids: &[(String, Option<String>)], open_room: Option<&str>) {
    let mut todo: Vec<(&String, &String)> = ids
        .iter()
        .filter_map(|(id, name)| name.as_ref().map(|n| (id, n)))
        .collect();
    if todo.is_empty() {
        return;
    }
    let (members, members_note) = open_members();
    if let Some(note) = members_note {
        set_avatar_status(&format!("request-time: {note}"));
        log::info(format!("deck-bridge: avatar request-time: {note}"));
        if members.is_empty() {
            return;
        }
    }
    // Whoever is on screen gets matched by name (best rank wins); the open
    // room itself also accepts its sole partner structurally, since that list
    // is known to be its own.
    let before = todo.len();
    todo.retain(|(id, room_name)| {
        let open = open_room == Some(id);
        if let Some(claim) = pick_avatar(&members, Some(room_name), open) {
            note_avatar(id, &claim);
            return false;
        }
        true
    });
    let status = format!(
        "request-time: matched {}/{} via members (open conversation has {} other {})",
        before - todo.len(),
        before,
        members.len(),
        if members.len() == 1 {
            "person"
        } else {
            "people"
        }
    );
    set_avatar_status(&status);
    log::info(format!("deck-bridge: avatar {status}"));
}

/// Find a cached name for a room id across all servers (sidebar cache first).
fn sidebar_name_for(room: &str) -> Option<String> {
    let map = read_sidebar_rooms();
    map.as_object().and_then(|obj| {
        obj.values().find_map(|list| {
            list.as_array().and_then(|items| {
                items.iter().find_map(|e| {
                    (e.get("id").and_then(Value::as_str) == Some(room))
                        .then(|| e.get("name").and_then(Value::as_str).map(str::to_owned))
                        .flatten()
                })
            })
        })
    })
}

/// A person id as the menu system hands it: a bare snowflake, `discord:<id>`
/// or a mention. Anything else (a room id, a Matrix id) comes back as-is so
/// the caller can tell it apart from a user.
fn menu_person_id(target: &str) -> String {
    let t = target.trim();
    if let Some(inner) = t.strip_prefix("<@").and_then(|r| r.strip_suffix('>')) {
        let inner = inner.strip_prefix('!').unwrap_or(inner);
        if is_snowflake(inner) {
            return inner.to_string();
        }
    }
    if let Some(bare) = t.strip_prefix("discord:") {
        if is_snowflake(bare) {
            return bare.to_string();
        }
    }
    t.to_string()
}

/// Try one host call, returning its `Ok` value or `None` for
/// unsupported/denied/pending/error.
fn try_host(method_name: &str, payload: Value) -> Option<Value> {
    match call::send(method_name, payload) {
        Ok(HostReturn::Ok(v)) => Some(v),
        Ok(other) => {
            log::info(format!("deck-bridge: {method_name} answered {other:?}"));
            None
        }
        Err(e) => {
            log::info(format!("deck-bridge: {method_name} failed: {e}"));
            None
        }
    }
}

/// Pull a person-shaped value out of a profile-ish answer: the value itself,
/// or its `person`/`user`/`profile` child.
fn person_shape(value: &Value) -> &Value {
    for key in ["person", "user", "profile", "member"] {
        if let Some(inner) = value.get(key) {
            if inner.is_object() {
                return inner;
            }
        }
    }
    value
}

/// Fetch one person's avatar + name as an explicit, certain claim.
///
/// The click on their row is the attribution: no name matching needed. Tries
/// `people.profile` then `people.get` with the common payload shapes; the
/// first answer carrying an https avatar wins.
fn fetch_person_claim(pid: &str) -> Option<AvatarClaim> {
    if !is_snowflake(pid) {
        return None;
    }
    let payloads = [
        json!({ "person": pid }),
        json!({ "id": pid }),
        json!({ "user": pid }),
    ];
    for method_name in [method::PEOPLE_PROFILE, method::PEOPLE_GET] {
        for payload in payloads.iter() {
            let answer = match try_host(method_name, payload.clone()) {
                Some(v) => v,
                None => continue,
            };
            // The answer may be one object or a list containing it.
            let mut candidates: Vec<&Value> = Vec::new();
            if let Some(list) = answer.as_array() {
                candidates.extend(list.iter());
            } else {
                candidates.push(&answer);
            }
            for candidate in candidates {
                let shape = person_shape(candidate);
                let url = match harvest_avatar(shape) {
                    Some(u) => u,
                    None => continue,
                };
                let name = harvest_person_name(shape);
                // Trust the answer only when it names this person: the URL
                // carries their id, or its id field matches.
                let answer_pid = harvest_person_id(shape);
                if answer_pid.as_deref() != Some(pid) && !avatar_belongs_to(&url, pid) {
                    continue;
                }
                return Some(AvatarClaim {
                    url,
                    person: name,
                    person_id: Some(pid.to_string()),
                    certain: true,
                });
            }
        }
    }
    log::info(format!("deck-bridge: no profile avatar for person {pid}"));
    None
}

/// Every DM room id we know about: sidebar cache + seen rooms + avatar map.
fn known_dm_rooms() -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for (id, _) in sidebar_for("@me") {
        if id.starts_with("discord:@me:") && !out.contains(&id) {
            out.push(id);
        }
    }
    for id in seen_rooms_for("@me") {
        if id.starts_with("discord:@me:") && !out.contains(&id) {
            out.push(id);
        }
    }
    if let Some(map) = storage::get::<Value>(KEY_AVATARS).unwrap_or(None) {
        if let Some(obj) = map.as_object() {
            for key in obj.keys() {
                if key.starts_with("discord:@me:") && !out.contains(key) {
                    out.push(key.clone());
                }
            }
        }
    }
    out
}

/// The DM room(s) belonging to one person, best evidence first:
///
/// 1. `rooms.list`: a DM whose `members` names them (authoritative);
/// 2. our avatar map: a room already attributed to their id;
/// 3. sidebar name match against their profile name.
fn dm_rooms_for_person(pid: &str, profile_name: Option<&str>) -> Vec<String> {
    // 1. Authoritative: rooms.list members.
    if let Some(list) = try_host(method::ROOMS_LIST, json!({ "limit": 200 })) {
        if let Some(items) = list.as_array() {
            let mut hits: Vec<String> = Vec::new();
            for room in items {
                let id = match room.get("id").and_then(Value::as_str) {
                    Some(id) => id,
                    None => continue,
                };
                if !id.starts_with("discord:@me:") {
                    continue;
                }
                let dm = room.get("dm").and_then(Value::as_bool).unwrap_or(false);
                let members = room.get("members");
                let mut names: Vec<String> = Vec::new();
                if let Some(arr) = members.and_then(Value::as_array) {
                    for m in arr {
                        if let Some(s) = m.as_str() {
                            names.push(menu_person_id(s));
                        } else if m.is_object() {
                            if let Some(mid) = harvest_person_id(m) {
                                names.push(mid);
                            }
                        }
                    }
                }
                if (dm || !names.is_empty()) && names.iter().any(|m| m == pid) {
                    hits.push(id.to_string());
                }
            }
            if !hits.is_empty() {
                return hits;
            }
        }
    }
    // 2. Already attributed here.
    if let Some(map) = storage::get::<Value>(KEY_AVATARS).unwrap_or(None) {
        if let Some(obj) = map.as_object() {
            let mut hits: Vec<String> = Vec::new();
            for (room, entry) in obj {
                if !room.starts_with("discord:@me:") {
                    continue;
                }
                let entry_pid = entry.get("person_id").and_then(Value::as_str);
                if entry_pid == Some(pid) {
                    hits.push(room.clone());
                }
            }
            if !hits.is_empty() {
                return hits;
            }
        }
    }
    // 3. Sidebar name match.
    if let Some(want) = profile_name {
        let mut best: Vec<(u8, String)> = Vec::new();
        for id in known_dm_rooms() {
            if let Some(room_name) = sidebar_name_for(&id) {
                let rank = match_rank(&room_name, want);
                if rank > 0 {
                    best.push((rank, id));
                }
            }
        }
        best.sort_by_key(|a| std::cmp::Reverse(a.0));
        return best.into_iter().map(|(_, id)| id).collect();
    }
    Vec::new()
}

/// Apply one explicit profile claim to one DM room and report what happened.
fn apply_profile_claim(room: &str, claim: &AvatarClaim) {
    note_avatar(room, claim);
    let status = format!(
        "menu: refreshed {} as {}",
        room,
        claim.person.as_deref().unwrap_or("profile")
    );
    set_avatar_status(&status);
    log::info(format!("deck-bridge: avatar {status}"));
}

/// Refresh one room row (group DM / DM channel menu): read its members, fetch
/// each member's profile, and resolve exactly that room's members against it.
/// A row click is a user gesture, so its member list counts as the room's own.
fn refresh_room_row(room: &str) {
    let name = sidebar_name_for(room);
    let detail = try_host(method::ROOMS_GET, json!({ "room": room }));
    let mut member_ids: Vec<String> = Vec::new();
    if let Some(detail) = detail.as_ref() {
        let shape = detail.get("room").unwrap_or(detail);
        if let Some(arr) = shape.get("members").and_then(Value::as_array) {
            for m in arr {
                if let Some(s) = m.as_str() {
                    let pid = menu_person_id(s);
                    if is_snowflake(&pid) {
                        member_ids.push(pid);
                    }
                } else if m.is_object() {
                    if let Some(pid) = harvest_person_id(m) {
                        member_ids.push(pid);
                    }
                }
            }
        }
    }
    if member_ids.is_empty() {
        // No member list: fall back to the open conversation's members when
        // this room is on screen, else leave the record alone.
        let open_here = match call::send(method::ROOMS_SELECTED, json!({})) {
            Ok(HostReturn::Ok(v)) => match &v {
                Value::String(s) => s == room,
                Value::Object(_) => v.get("id").and_then(Value::as_str) == Some(room),
                _ => false,
            },
            _ => false,
        };
        enrich_room_avatar(room, name.as_deref(), &json!({}), open_here);
        let status = format!("menu: no member list for {room}; fallback (open={open_here})");
        set_avatar_status(&status);
        log::info(format!("deck-bridge: avatar {status}"));
        return;
    }
    let mut members: Vec<Value> = Vec::new();
    for pid in &member_ids {
        match fetch_person_claim(pid) {
            Some(claim) => members.push(json!({
                "id": pid,
                "name": claim.person.clone().unwrap_or_default(),
                "avatar": claim.url.clone(),
            })),
            None => members.push(json!({ "id": pid })),
        }
    }
    resolve_members(room, name.as_deref(), &members, true);
}

/// One-shot timer tag carrying the room to (re)try avatar resolution for.
fn avatar_timer_tag(room: &str) -> String {
    format!("avatar:{room}")
}

fn parse_avatar_timer(tag: &str) -> Option<&str> {
    tag.strip_prefix("avatar:")
}

/// Pull one `(id, name, server)` triple out of a RoomView-ish object: the
/// sidebar list's shape. `server` comes from its field, the room id, or the
/// `hint` — the sidebar's server (bare channel ids carry no server of their
/// own). DMs live under the `@me` scope; anything else without a guild server
/// is skipped.
fn room_triple(room: &Value, hint: Option<&str>) -> Option<(String, String, String)> {
    let raw_id = room.get("id")?.as_str()?;
    let name = room.get("name")?.as_str()?;
    let server = room
        .get("server")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .or_else(|| server_of_room(raw_id))
        .or_else(|| {
            if raw_id.starts_with("discord:@me:") {
                Some("@me".to_string())
            } else {
                None
            }
        })
        .or_else(|| {
            if is_snowflake(raw_id) {
                hint.map(str::to_owned)
            } else {
                None
            }
        })?;
    let full_id = if is_room_id(raw_id) || raw_id.starts_with("discord:@me:") {
        raw_id.to_string()
    } else {
        format!("discord:{server}:{raw_id}")
    };
    Some((full_id, name.to_string(), server))
}

/// Merge sidebar triples into the stored `{ server: [{ id, name }] }` map.
fn merge_sidebar_map(map: &mut Value, entries: &[(String, String, String)]) {
    if !map.is_object() {
        *map = json!({});
    }
    for (id, name, server) in entries {
        let entry = json!({ "id": id, "name": name });
        match map.get_mut(server) {
            Some(Value::Array(list)) => {
                if let Some(pos) = list
                    .iter()
                    .position(|e| e.get("id").and_then(Value::as_str) == Some(id))
                {
                    list[pos] = entry;
                } else if list.len() < 500 {
                    list.push(entry);
                }
            }
            _ => {
                map[server] = json!([entry]);
            }
        }
    }
    // Cap servers so one account's list can't grow storage forever.
    if let Some(obj) = map.as_object() {
        if obj.len() > 100 {
            let keys: Vec<String> = obj.keys().take(obj.len() - 100).cloned().collect();
            for k in keys {
                map.as_object_mut().and_then(|o| o.remove(&k));
            }
        }
    }
}

/// Store one `rooms.list` answer (an array of RoomView-ish objects) in the
/// sidebar cache. `hint` is the server whose sidebar this is, for entries
/// carrying bare channel ids. Returns `(stored, raw)`.
fn store_sidebar_rooms(value: &Value, hint: Option<&str>) -> (usize, usize) {
    let raw = value.as_array().map(|a| a.len()).unwrap_or(0);
    let entries: Vec<(String, String, String)> = value
        .as_array()
        .map(|list| list.iter().filter_map(|r| room_triple(r, hint)).collect())
        .unwrap_or_default();
    if entries.is_empty() {
        return (0, raw);
    }
    let mut map = read_sidebar_rooms();
    merge_sidebar_map(&mut map, &entries);
    let _ = storage::set(KEY_SIDEBAR_ROOMS, &map);
    (entries.len(), raw)
}

/// Last sidebar refresh outcome, for the picker's debug readout.
const KEY_SIDEBAR_STATUS: &str = "deck.sidebar_status";

fn set_sidebar_status(status: &str) {
    let _ = storage::set(KEY_SIDEBAR_STATUS, &status.to_string());
}

fn sidebar_status() -> Option<String> {
    storage::get::<String>(KEY_SIDEBAR_STATUS).unwrap_or(None)
}

/// Refresh the sidebar cache from `rooms.list` (the sidebar's own list, with
/// real channel names). `hint` is the server currently on screen, for entries
/// carrying bare channel ids. Answers immediately or parks until YapFast
/// replies — either way the picker sees names next time it asks.
fn kick_sidebar_refresh(bridge: &mut DeckBridge, hint: Option<&str>) {
    let hint_owned = hint.map(str::to_owned);
    match call::send(method::ROOMS_LIST, json!({ "limit": 200 })) {
        Ok(HostReturn::Ok(v)) => {
            let (n, raw) = store_sidebar_rooms(&v, hint_owned.as_deref());
            let status = format!("ok:{n} stored from {raw} raw");
            set_sidebar_status(&status);
            log::info(format!("deck-bridge: sidebar cache refreshed ({status})"));
        }
        Ok(HostReturn::Pending { tag }) => {
            set_sidebar_status("pending");
            if let Ok(call) = tag.parse::<u64>() {
                prune_pending_http(&mut bridge.pending_http);
                bridge.pending_http.push(PendingHttp {
                    call,
                    request: Value::Null,
                    at_ms: now_ms(),
                    kind: PendingKind::SidebarRefresh { server: hint_owned },
                });
            }
        }
        Ok(other) => {
            let status = format!("skipped:{other:?}");
            set_sidebar_status(&status);
            log::info(format!("deck-bridge: sidebar refresh {status}"));
        }
        Err(e) => {
            let status = format!("skipped:{e}");
            set_sidebar_status(&status);
            log::info(format!("deck-bridge: sidebar refresh {status}"));
        }
    }
}

fn remember_last_room(server: &str, room: &str) {
    if server.is_empty() || room.is_empty() {
        return;
    }
    let mut map = read_last_rooms();
    if !map.is_object() {
        map = json!({});
    }
    map[server] = Value::String(room.to_string());
    // Cap the map so one account's server list can't grow storage forever.
    if let Some(obj) = map.as_object() {
        if obj.len() > 200 {
            let keys: Vec<String> = obj.keys().take(obj.len() - 200).cloned().collect();
            for k in keys {
                map.as_object_mut().and_then(|o| o.remove(&k));
            }
        }
    }
    let _ = storage::set(KEY_LAST_ROOMS, &map);
}

/// Open a room as a sidebar click does. Needs a recent user gesture
/// (typed command, menu row, keybind); without one YapFast answers `denied`.
fn open_room_now(room: &str) -> Result<(), String> {
    let answer = call::send(method::DISCORD_OPEN_ROOM, json!({ "room": room }))
        .map_err(|e| format!("discord.open_room failed: {e}"))?;
    match answer {
        HostReturn::Ok(_) => Ok(()),
        HostReturn::Denied { reason } => Err(format!("denied: {reason}")),
        HostReturn::Unsupported => Err("this YapFast has no discord.open_room".to_string()),
        HostReturn::Pending { tag } => Err(format!("deferred under {tag}; ask again")),
        HostReturn::Error { message } => Err(message),
    }
}

#[derive(Debug, Clone, Default)]
struct VoiceSnapshot {
    in_call: bool,
    muted: bool,
    deafened: bool,
    room: Option<String>,
    room_name: Option<String>,
}

fn snapshot_from_state(v: &Value) -> VoiceSnapshot {
    if v.is_null() {
        return VoiceSnapshot::default();
    }
    VoiceSnapshot {
        in_call: true,
        muted: v.get("muted").and_then(Value::as_bool).unwrap_or(false),
        deafened: v.get("deafened").and_then(Value::as_bool).unwrap_or(false),
        room: v.get("room").and_then(Value::as_str).map(str::to_owned),
        room_name: v
            .get("room_name")
            .or_else(|| v.get("name"))
            .and_then(Value::as_str)
            .map(str::to_owned),
    }
}

fn state_json(snap: &VoiceSnapshot) -> String {
    json!({
        "in_call": snap.in_call,
        "muted": snap.muted,
        "deafened": snap.deafened,
        "room": snap.room,
        "room_name": snap.room_name,
    })
    .to_string()
}

fn read_snapshot() -> Result<VoiceSnapshot, String> {
    let answer = call::send(method::VOICE_STATE, json!({}))
        .map_err(|e| format!("voice.state failed: {e}"))?;
    match answer {
        HostReturn::Ok(v) => Ok(snapshot_from_state(&v)),
        HostReturn::Unsupported => Err("this YapFast has no voice.state".to_string()),
        HostReturn::Denied { reason } => Err(format!("voice.state refused: {reason}")),
        HostReturn::Pending { tag } => Err(format!("voice.state deferred under {tag}; ask again")),
        HostReturn::Error { message } => Err(format!("voice.state failed: {message}")),
    }
}

fn respond(request: &Value, status: u16, body: &str) {
    let req_id = request.clone();
    let payload = json!({
        "request": req_id,
        "status": status,
        "headers": [
            ["Content-Type", "application/json"],
            ["Cache-Control", "no-store"],
            ["Access-Control-Allow-Origin", "*"],
            ["Access-Control-Allow-Headers", "authorization, content-type"],
            ["Access-Control-Allow-Methods", "GET, POST, OPTIONS"],
        ],
        "text": body,
    });
    if let Err(e) = call::send(method::NET_RESPOND, payload) {
        log::error(format!("net.respond failed: {e}"));
    }
}

fn respond_text(request: &Value, status: u16, body: &str) {
    respond(
        request,
        status,
        &json!({ "ok": status < 400, "message": body }).to_string(),
    );
}

/// `GET /channels` body for one server's rooms: ids plus names. Sources, in
/// rising priority: `servers.details` shapes, the cached sidebar list, then
/// individually resolved room names. Sidebar-only and resolved rooms fill in
/// when the details shape yields nothing.
fn format_channels(
    server: &str,
    details: &Value,
    remembered: Option<String>,
    extra_names: &[(String, Option<String>)],
    avatars: &std::collections::HashMap<String, AvatarInfo>,
) -> String {
    let mut rooms: Vec<String> = Vec::new();
    let mut names: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    for (id, name) in rooms_from_details(server, details) {
        if !rooms.contains(&id) {
            rooms.push(id.clone());
            if let Some(name) = name {
                names.insert(id, name);
            }
        }
    }
    // Later sources win: sidebar first, then individually resolved names.
    for (id, name) in extra_names {
        if !rooms.contains(id) {
            rooms.push(id.clone());
        }
        if let Some(name) = name {
            names.insert(id.clone(), name.clone());
        }
    }
    if let Some(remembered) = remembered.as_deref() {
        if !rooms.contains(&remembered.to_string()) {
            rooms.push(remembered.to_string());
        }
    }
    let channels: Vec<Value> = rooms
        .iter()
        .map(|id| {
            let mut cell = json!({ "id": id, "name": names.get(id) });
            if let Some(info) = avatars.get(id) {
                cell["avatar"] = Value::String(info.url.clone());
                if let Some(person) = &info.person {
                    cell["avatar_of"] = Value::String(person.clone());
                }
                if let Some(pid) = &info.person_id {
                    cell["avatar_uid"] = Value::String(pid.clone());
                }
            }
            cell
        })
        .collect();
    json!({ "server": server, "rooms": rooms, "channels": channels, "remembered": remembered, "details": details })
        .to_string()
}

/// Remove cached avatars: one room, or everything. Returns the count removed.
fn forget_avatar(map: &mut Value, room: Option<&str>) -> usize {
    match room {
        Some(room) => {
            if map.get(room).is_some() {
                map.as_object_mut().and_then(|o| o.remove(room));
                1
            } else {
                0
            }
        }
        None => {
            let n = map.as_object().map(|o| o.len()).unwrap_or(0);
            *map = json!({});
            n
        }
    }
}

/// That server's cached sidebar rooms as `(id, Some(name))` pairs.
fn sidebar_for(server: &str) -> Vec<(String, Option<String>)> {
    read_sidebar_rooms()
        .get(server)
        .and_then(Value::as_array)
        .map(|list| {
            list.iter()
                .filter_map(|e| {
                    Some((
                        e.get("id")?.as_str()?.to_string(),
                        Some(e.get("name")?.as_str()?.to_string()),
                    ))
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Cached `id -> channel name` resolutions from single-room reads.
const KEY_ROOM_NAMES: &str = "deck.room_names";

/// Best-effort names for known room ids via `rooms.get`, cached forever.
/// Sync answers only — a deferred read is skipped and retried next time.
fn resolve_room_names(ids: &[String]) {
    let mut map: Value = storage::get::<Value>(KEY_ROOM_NAMES)
        .unwrap_or(None)
        .unwrap_or_else(|| json!({}));
    if !map.is_object() {
        map = json!({});
    }
    let mut changed = false;
    for id in ids {
        if map.get(id).is_some() {
            continue;
        }
        let answer = call::send(method::ROOMS_GET, json!({ "room": id }));
        if let Ok(HostReturn::Ok(v)) = answer {
            if let Some(name) = v.get("name").and_then(Value::as_str) {
                map[id] = Value::String(name.to_string());
                changed = true;
            }
        }
    }
    if changed {
        let _ = storage::set(KEY_ROOM_NAMES, &map);
    }
}

fn resolved_name(id: &str) -> Option<String> {
    storage::get::<Value>(KEY_ROOM_NAMES)
        .unwrap_or(None)
        .and_then(|map| map.get(id).and_then(Value::as_str).map(str::to_owned))
}

fn resolved_names(ids: &[String]) -> Vec<(String, Option<String>)> {
    ids.iter()
        .filter_map(|id| resolved_name(id).map(|name| (id.clone(), Some(name))))
        .collect()
}
/// Build and send one `GET /channels` answer from a details payload.
/// `remembered`, sidebar names, seen rooms and resolved names all merge in,
/// so DMs (`@me`, no details call) and thin details shapes still list.
fn respond_channels(rid: &Value, server: &str, details: &Value) {
    let last = read_last_rooms();
    let remembered = last.get(server).and_then(Value::as_str).map(str::to_owned);
    // Which conversation is on screen right now? Reported back so the picker
    // can say what a match would even mean.
    let viewing: Option<String> = match call::send(method::ROOMS_SELECTED, json!({})) {
        Ok(HostReturn::Ok(v)) => match &v {
            Value::String(s) => Some(s.clone()),
            Value::Object(_) => v.get("id").and_then(Value::as_str).map(str::to_owned),
            _ => None,
        },
        _ => None,
    };
    // If YapFast names the open conversation, resolve it straight away: this
    // covers the DM on screen with no room switch needed.
    if let Some(id) = viewing.clone() {
        if (server == "@me") == id.starts_with("discord:@me:") {
            let name = sidebar_name_for(&id);
            cache_sidebar_room(server, &id, name.as_deref());
            enrich_room_avatar(&id, name.as_deref(), &json!({}), true);
        }
    }
    let mut extra = sidebar_for(server);
    merge_seen(&mut extra, &seen_rooms_for(server));
    log::info(format!(
        "deck-bridge: channels for {server}: sidebar cache holds {}, seen {}",
        sidebar_for(server).len(),
        seen_rooms_for(server).len()
    ));
    // Name every room id we are about to report, then answer.
    let mut ids: Vec<String> = rooms_from_details(server, details)
        .into_iter()
        .map(|(id, _)| id)
        .collect();
    for (id, _) in &extra {
        if !ids.contains(id) {
            ids.push(id.clone());
        }
    }
    if let Some(remembered) = remembered.as_deref() {
        if !ids.contains(&remembered.to_string()) {
            ids.push(remembered.to_string());
        }
    }
    resolve_room_names(&ids);
    extra.extend(resolved_names(&ids));
    // Match the open conversation's members against rooms still lacking
    // avatars, so no room switch is needed — whoever is on screen resolves.
    let named: Vec<(String, Option<String>)> = ids
        .iter()
        .map(|id| {
            (
                id.clone(),
                extra
                    .iter()
                    .find(|(eid, _)| eid == id)
                    .and_then(|(_, n)| n.clone()),
            )
        })
        .collect();
    resolve_open_conversation(&named, viewing.as_deref());
    let avatars = avatar_map(&ids);
    let mut body = serde_json::from_str::<Value>(&format_channels(
        server, details, remembered, &extra, &avatars,
    ))
    .unwrap_or(json!({}));
    body["sidebar_cached"] = sidebar_for(server).len().into();
    body["sidebar_status"] = sidebar_status()
        .unwrap_or_else(|| "never refreshed".to_string())
        .into();
    body["avatar_status"] = avatar_status()
        .unwrap_or_else(|| "never attempted".to_string())
        .into();
    body["avatar_cached"] = avatars.len().into();
    body["viewing"] = viewing.into();
    body["bridge"] = BRIDGE_VERSION.into();
    respond(rid, 200, &body.to_string());
}
/// Park an HTTP request until its deferred host call answers. Answers arrive
/// in a later `answered` batch under the pending tag's call id; holding the
/// request keeps the instance alive until then.
fn park_pending(bridge: &mut DeckBridge, tag: &str, rid: &Value, kind: PendingKind) {
    match tag.parse::<u64>() {
        Ok(call) => {
            prune_pending_http(&mut bridge.pending_http);
            bridge.pending_http.push(PendingHttp {
                call,
                request: rid.clone(),
                at_ms: now_ms(),
                kind,
            });
            log::info("deck-bridge: read deferred, answering when YapFast replies");
        }
        Err(_) => respond(
            rid,
            500,
            &json!({ "ok": false, "error": format!("deferred under an unparseable tag: {tag}") })
                .to_string(),
        ),
    }
}

fn handle_http(bridge: &mut DeckBridge, req: &Value) {
    let method = req.get("method").and_then(Value::as_str).unwrap_or("GET");
    let path = req.get("path").and_then(Value::as_str).unwrap_or("/");
    // CORS preflight from the Property Inspector's browser fetch.
    if method.eq_ignore_ascii_case("OPTIONS") {
        respond(req.get("request").unwrap_or(&Value::Null), 204, "");
        return;
    }
    match route_key(method, path).as_str() {
        "GET /health" => respond(
            req.get("request").unwrap_or(&Value::Null),
            200,
            &health_json(),
        ),
        "GET /state" => {
            let rid = req.get("request").unwrap_or(&Value::Null);
            match read_snapshot() {
                Ok(snap) => respond(rid, 200, &state_json(&snap)),
                Err(e) => respond(rid, 500, &json!({ "ok": false, "error": e }).to_string()),
            }
        }
        "POST /mute" => {
            let rid = req.get("request").unwrap_or(&Value::Null).clone();
            let want: Option<bool> = decode_body(req)
                .as_deref()
                .map(json_body)
                .and_then(|b| b.get("muted").and_then(Value::as_bool));
            let target = match want {
                Some(m) => m,
                None => match read_snapshot() {
                    Ok(s) => !s.muted,
                    Err(e) => {
                        respond(&rid, 500, &json!({ "ok": false, "error": e }).to_string());
                        return;
                    }
                },
            };
            if let Err(e) = voice::set_muted(target) {
                respond(
                    &rid,
                    500,
                    &json!({ "ok": false, "error": e.to_string() }).to_string(),
                );
                return;
            }
            match read_snapshot() {
                Ok(s) => respond(&rid, 200, &state_json(&s)),
                Err(_) => respond(
                    &rid,
                    200,
                    &json!({ "ok": true, "muted": target }).to_string(),
                ),
            }
        }
        "POST /deafen" => {
            let rid = req.get("request").unwrap_or(&Value::Null).clone();
            let want: Option<bool> = decode_body(req)
                .as_deref()
                .map(json_body)
                .and_then(|b| b.get("deafened").and_then(Value::as_bool));
            let target = match want {
                Some(d) => d,
                None => match read_snapshot() {
                    Ok(s) => !s.deafened,
                    Err(e) => {
                        respond(&rid, 500, &json!({ "ok": false, "error": e }).to_string());
                        return;
                    }
                },
            };
            if let Err(e) = voice::set_deafened(target) {
                respond(
                    &rid,
                    500,
                    &json!({ "ok": false, "error": e.to_string() }).to_string(),
                );
                return;
            }
            match read_snapshot() {
                Ok(s) => respond(&rid, 200, &state_json(&s)),
                Err(_) => respond(
                    &rid,
                    200,
                    &json!({ "ok": true, "deafened": target }).to_string(),
                ),
            }
        }
        "GET /servers" => {
            let rid = req.get("request").unwrap_or(&Value::Null);
            match call::send(method::SERVERS_LIST, json!({})) {
                Ok(HostReturn::Ok(v)) => respond(rid, 200, &v.to_string()),
                Ok(HostReturn::Pending { tag }) => {
                    park_pending(bridge, &tag, rid, PendingKind::Servers)
                }
                Ok(other) => respond(
                    rid,
                    500,
                    &json!({ "ok": false, "error": format!("servers.list: {other:?}") })
                        .to_string(),
                ),
                Err(e) => respond(
                    rid,
                    500,
                    &json!({ "ok": false, "error": e.to_string() }).to_string(),
                ),
            }
        }
        "GET /channels" => {
            let rid = req.get("request").unwrap_or(&Value::Null);
            let Some(server) = query_param(path, "server").filter(|s| !s.is_empty()) else {
                respond(
                    rid,
                    400,
                    &json!({ "ok": false, "error": "send ?server=<id>" }).to_string(),
                );
                return;
            };
            // Refresh the sidebar cache for next time (fire-and-forget: the
            // answer lands in `answered` and only touches the cache). No
            // server hint: entries must stand on their own here.
            kick_sidebar_refresh(bridge, None);
            // DMs live under no guild: skip servers.details (which needs a
            // server) and answer from cache + seen + remembered rooms.
            if server == "@me" {
                respond_channels(rid, &server, &json!({}));
                return;
            }
            match call::send(method::SERVERS_DETAILS, json!({ "server": server })) {
                Ok(HostReturn::Ok(details)) => {
                    respond_channels(rid, &server, &details);
                }
                Ok(HostReturn::Pending { tag }) => {
                    park_pending(bridge, &tag, rid, PendingKind::Channels { server });
                }
                Ok(other) => respond(
                    rid,
                    500,
                    &json!({ "ok": false, "error": format!("servers.details: {other:?}") })
                        .to_string(),
                ),
                Err(e) => respond(
                    rid,
                    500,
                    &json!({ "ok": false, "error": e.to_string() }).to_string(),
                ),
            }
        }
        "POST /open" => {
            let rid = req.get("request").unwrap_or(&Value::Null).clone();
            let body = decode_body(req)
                .map(|t| json_body(&t))
                .unwrap_or(Value::Null);
            let room = match resolve_open_room(&body, &read_last_rooms()) {
                Ok(room) => room,
                Err(e) => {
                    respond(&rid, 400, &json!({ "ok": false, "error": e }).to_string());
                    return;
                }
            };
            // Remember the target for the open_pending keybind: opening needs
            // a user gesture, which a loopback request is not.
            let _ = storage::set(
                KEY_PENDING_OPEN,
                &json!({ "room": room, "at_ms": now_ms() }),
            );
            match call::send(method::DISCORD_OPEN_ROOM, json!({ "room": room })) {
                Ok(HostReturn::Ok(_)) => {
                    let _ = storage::delete(KEY_PENDING_OPEN);
                    respond(
                        &rid,
                        200,
                        &json!({ "ok": true, "opened": true, "room": room }).to_string(),
                    );
                }
                Ok(HostReturn::Pending { tag }) => {
                    // Answered later: the Deck gets `opened` then, or `armed`
                    // (and fires the keybind) if the gesture is still missing.
                    park_pending(bridge, &tag, &rid, PendingKind::Open { room });
                }
                Ok(HostReturn::Denied { .. }) => respond(
                    &rid,
                    200,
                    &json!({ "ok": true, "opened": false, "armed": true, "room": room, "hint": "no user gesture right now: the Deck fires the open_pending keybind (Ctrl+Alt+Y) next" })
                        .to_string(),
                ),
                Ok(other) => respond(
                    &rid,
                    500,
                    &json!({ "ok": false, "error": format!("discord.open_room: {other:?}") })
                        .to_string(),
                ),
                Err(e) => respond(
                    &rid,
                    500,
                    &json!({ "ok": false, "error": e.to_string() }).to_string(),
                ),
            }
        }
        _ => respond_text(
            req.get("request").unwrap_or(&Value::Null),
            404,
            "unknown path; try GET /state, GET /servers, POST /mute, POST /deafen, POST /open",
        ),
    }
}

/// Answer one parked HTTP request with its deferred host answer.
fn answer_pending(p: &PendingHttp, answer: &HostReturn) {
    match &p.kind {
        PendingKind::Servers => match answer {
            HostReturn::Ok(v) => respond(&p.request, 200, &v.to_string()),
            other => respond(
                &p.request,
                500,
                &json!({ "ok": false, "error": format!("servers.list: {other:?}") }).to_string(),
            ),
        },
        PendingKind::Channels { server } => match answer {
            HostReturn::Ok(details) => {
                respond_channels(&p.request, server, details);
            }
            other => respond(
                &p.request,
                500,
                &json!({ "ok": false, "error": format!("servers.details: {other:?}") }).to_string(),
            ),
        },
        PendingKind::SidebarRefresh { server } => {
            if let HostReturn::Ok(v) = answer {
                let (n, raw) = store_sidebar_rooms(v, server.as_deref());
                let status = format!("ok:{n} stored from {raw} raw (deferred)");
                set_sidebar_status(&status);
                log::info(format!("deck-bridge: sidebar cache refreshed ({status})"));
            }
        }
        PendingKind::Open { room } => match answer {
            HostReturn::Ok(_) => {
                let _ = storage::delete(KEY_PENDING_OPEN);
                respond(
                    &p.request,
                    200,
                    &json!({ "ok": true, "opened": true, "room": room }).to_string(),
                );
            }
            HostReturn::Denied { .. } => respond(
                &p.request,
                200,
                &json!({ "ok": true, "opened": false, "armed": true, "room": room, "hint": "no user gesture right now: the Deck fires the open_pending keybind (Ctrl+Alt+Y) next" })
                    .to_string(),
            ),
            other => respond(
                &p.request,
                500,
                &json!({ "ok": false, "error": format!("discord.open_room: {other:?}") }).to_string(),
            ),
        },
    }
}

fn start_listening(bridge: &mut DeckBridge) {
    match call::send(method::NET_LISTEN, json!({})) {
        Ok(HostReturn::Pending { tag }) => {
            bridge.listen_call = tag.parse::<u64>().ok();
            if bridge.listen_call.is_none() {
                log::error(format!("net.listen pending tag was not a call id: {tag}"));
            } else {
                log::info("deck-bridge: waiting for loopback (approve the red dialog if asked)");
            }
        }
        Ok(HostReturn::Ok(v)) => {
            // Some builds answer the endpoint immediately.
            log::info(format!("deck-bridge listening: {v}"));
        }
        Ok(other) => log::error(format!("net.listen refused: {other:?}")),
        Err(e) => log::error(format!("net.listen failed: {e}")),
    }
}

impl Plugin for DeckBridge {
    fn activate(&mut self, _ctx: &Context<'_>, _a: Activation) -> Result<()> {
        if self.listen_call.is_none() {
            start_listening(self);
        }
        Ok(())
    }

    fn answered(&mut self, ctx: &Context<'_>) {
        // Answers to parked HTTP reads: respond now that YapFast replied.
        if !self.pending_http.is_empty() {
            let mut ready: Vec<PendingHttp> = Vec::new();
            self.pending_http.retain(|p| {
                let hit = ctx.results().iter().any(|r| r.call == p.call);
                if hit {
                    ready.push(p.clone());
                }
                !hit
            });
            for p in &ready {
                if let Some(result) = ctx.results().iter().find(|r| r.call == p.call) {
                    answer_pending(p, &result.answer);
                }
            }
        }
        let Some(waiting) = self.listen_call else {
            return;
        };
        for result in ctx.results().iter().filter(|r| r.call == waiting) {
            let HostReturn::Ok(value) = &result.answer else {
                log::error(format!("deck-bridge listen answered: {:?}", result.answer));
                continue;
            };
            if value.get("listening").and_then(Value::as_bool) == Some(true) {
                log::info(format!(
                    "deck-bridge: on {} (open OpenDeck settings with this port + token)",
                    value
                        .get("url")
                        .and_then(Value::as_str)
                        .unwrap_or("loopback")
                ));
                continue;
            }
            if value.get("request").is_some() {
                handle_http(self, value);
            }
        }
    }

    fn event(&mut self, _ctx: &Context<'_>, event: Event) -> Result<()> {
        // Poll-driven: OpenDeck GETs /state every ~2s, so nothing to push.
        // Keep the listener alive across evictions; a fresh activate re-listens.
        // Remember each server's last-opened room so POST /open { server }
        // can resolve it later.
        if let Event::RoomSelected(envelope) = &event {
            let (mut room, mut name, mut server) =
                match selected_room_info(envelope.room.as_deref(), &envelope.payload) {
                    Some(info) => info,
                    None => return Ok(()),
                };
            // Fill gaps straight from the room itself: name, server and the
            // DM flag. A deferred answer just means the sidebar refresh below
            // picks it up instead.
            if name.is_none() || server.is_none() {
                if let Ok(HostReturn::Ok(v)) =
                    call::send(method::ROOMS_GET, json!({ "room": room }))
                {
                    if name.is_none() {
                        name = v.get("name").and_then(Value::as_str).map(str::to_owned);
                    }
                    if server.is_none() {
                        server = v
                            .get("server")
                            .and_then(Value::as_str)
                            .map(str::to_owned)
                            .or_else(|| {
                                (v.get("dm").and_then(Value::as_bool) == Some(true)
                                    || v.get("group").and_then(Value::as_bool) == Some(true))
                                .then(|| "@me".to_string())
                            });
                    }
                    if let Some(canonical) = v.get("id").and_then(Value::as_str) {
                        if !canonical.is_empty() {
                            room = canonical.to_string();
                        }
                    }
                }
            }
            if let Some(server) = server.as_deref() {
                remember_last_room(server, &room);
                note_seen_room(server, &room);
                cache_sidebar_room(server, &room, name.as_deref());
                if server == "@me" {
                    // Uncertain here: the member list may still show the
                    // previous room at event time. The timer retries fresh.
                    enrich_room_avatar(&room, name.as_deref(), &envelope.payload, false);
                    // Always arm the retry timer for @me rooms: the handler
                    // verifies the room is still open before doing anything,
                    // and merge logic keeps correct entries untouched, so this
                    // also heals poisoned entries on next open.
                    let _ = timers::after(2500, &avatar_timer_tag(&room));
                }
            }
            // Seed real channel names for the picker: the sidebar list carries
            // them, whatever shape servers.details comes in. The open room's
            // server is the hint for entries with bare channel ids.
            kick_sidebar_refresh(self, server.as_deref());
        }
        Ok(())
    }

    fn timer(&mut self, _ctx: &Context<'_>, tag: &str) -> Result<()> {
        // Deferred avatar pass: only meaningful if the member list belongs to
        // this room — otherwise a stale list would attribute a stranger.
        // Skipping when the user moved on is safe: the new room's own events
        // and requests carry their own retries.
        // Note: no is_none() gate here — poisoned entries must re-resolve too;
        // merge logic keeps correct entries untouched.
        if let Some(room) = parse_avatar_timer(tag) {
            let open_here = match call::send(method::ROOMS_SELECTED, json!({})) {
                Ok(HostReturn::Ok(v)) => match &v {
                    Value::String(s) => s == room,
                    Value::Object(_) => v.get("id").and_then(Value::as_str) == Some(room),
                    _ => false,
                },
                _ => false,
            };
            if open_here {
                let name = sidebar_name_for(room);
                enrich_room_avatar(room, name.as_deref(), &json!({}), true);
            }
        }
        Ok(())
    }

    fn command(&mut self, _ctx: &Context<'_>, command: Command) -> Result<Reply> {
        match command.name.as_str() {
            "deck-state" => match read_snapshot() {
                Ok(s) if s.in_call => Ok(Reply::notice(format!(
                    "muted={} deafened={}",
                    s.muted, s.deafened
                ))),
                Ok(_) => Ok(Reply::notice("not in a call".to_string())),
                Err(e) => Ok(Reply::failed(e)),
            },
            "deck-mute" => {
                let cur = read_snapshot().map_err(Error::msg)?;
                voice::set_muted(!cur.muted).map_err(|e| Error::msg(e.to_string()))?;
                Ok(Reply::notice(format!(
                    "mute {}",
                    if !cur.muted { "on" } else { "off" }
                )))
            }
            "deck-deafen" => {
                let cur = read_snapshot().map_err(Error::msg)?;
                voice::set_deafened(!cur.deafened).map_err(|e| Error::msg(e.to_string()))?;
                Ok(Reply::notice(format!(
                    "deafen {}",
                    if !cur.deafened { "on" } else { "off" }
                )))
            }
            "deck-open" => {
                let room = command.required_string("room").map_err(Error::msg)?;
                match open_room_now(room) {
                    Ok(()) => Ok(Reply::notice(format!("opened {room}"))),
                    Err(e) => Ok(Reply::failed(e)),
                }
            }
            "deck-forget-avatars" => {
                let room = command.string("room").map(str::to_owned);
                let mut map: Value = storage::get::<Value>(KEY_AVATARS)
                    .unwrap_or(None)
                    .unwrap_or_else(|| json!({}));
                let removed = forget_avatar(&mut map, room.as_deref());
                let _ = storage::set(KEY_AVATARS, &map);
                Ok(Reply::notice(if removed == 0 {
                    "no cached avatars matched".to_string()
                } else {
                    format!("forgot {removed} cached avatar(s) — reopen the DM to re-resolve")
                }))
            }
            "deck-avatar-refresh" => {
                // Manual trigger: re-resolve avatars now instead of waiting
                // for a room switch. Defaults to the open conversation.
                let arg = command.string("room").map(str::to_owned);
                let target: Option<String> = match arg {
                    Some(r) if !r.trim().is_empty() => Some(r.trim().to_string()),
                    _ => match call::send(method::ROOMS_SELECTED, json!({})) {
                        Ok(HostReturn::Ok(Value::String(s))) => Some(s),
                        Ok(HostReturn::Ok(v)) => v.get("id").and_then(Value::as_str).map(str::to_owned),
                        _ => None,
                    },
                };
                let room = match target {
                    Some(r) => r,
                    None => return Ok(Reply::failed("no room given and no open conversation".to_string())),
                };
                // Only DM/group-DM rooms have per-person avatars to fetch.
                // (Server channels keep their icon; nothing to do.)
                if !room.starts_with("discord:@me:") {
                    return Ok(Reply::failed("not a DM room — open a DM first, or pass its room id".to_string()));
                }
                // Verify the room is the one on screen before treating the
                // members list as authoritative — same guard as the timer.
                let open_here = match call::send(method::ROOMS_SELECTED, json!({})) {
                    Ok(HostReturn::Ok(v)) => match &v {
                        Value::String(s) => s == &room,
                        Value::Object(_) => v.get("id").and_then(Value::as_str) == Some(room.as_str()),
                        _ => false,
                    },
                    _ => false,
                };
                let name = sidebar_name_for(&room);
                enrich_room_avatar(&room, name.as_deref(), &json!({}), open_here);
                Ok(Reply::notice(if open_here {
                    format!("re-resolving avatar for {room}")
                } else {
                    format!("{room} is not the open conversation — open it first, then retry")
                }))
            }
            other => Ok(Reply::failed(format!("unknown command {other}"))),
        }
    }

    fn input(&mut self, ctx: &Context<'_>, input: Input) {
        // Manifest keybinds: "toggle_mute" / "toggle_deafen" / "open_pending".
        // Manifest menus: "refresh_avatar" on user / user_profile / group_dm /
        // DM channel rows — a right-click escape hatch for a wrong picture.
        if let Input::Menu { action, target } = &input {
            if action == "refresh_avatar" {
                let open_room = ctx.room().map(str::to_owned);
                if is_room_id(target) || target.starts_with("discord:@me:") {
                    refresh_room_row(target);
                    return;
                }
                let pid = menu_person_id(target);
                if !is_snowflake(&pid) {
                    let status = format!("menu: cannot tell who {target} is");
                    set_avatar_status(&status);
                    log::info(format!("deck-bridge: avatar {status}"));
                    return;
                }
                let claim = match fetch_person_claim(&pid) {
                    Some(c) => c,
                    None => {
                        let status = format!("menu: no profile avatar for {pid}");
                        set_avatar_status(&status);
                        log::info(format!("deck-bridge: avatar {status}"));
                        return;
                    }
                };
                // The open DM is the usual case: right-clicked one of its
                // people while looking at it.
                if let Some(open) = open_room.as_deref() {
                    if open.starts_with("discord:@me:") {
                        apply_profile_claim(open, &claim);
                        return;
                    }
                }
                let rooms = dm_rooms_for_person(&pid, claim.person.as_deref());
                if rooms.is_empty() {
                    let status = format!("menu: no DM found for {}", claim.person.as_deref().unwrap_or(&pid));
                    set_avatar_status(&status);
                    log::info(format!("deck-bridge: avatar {status}"));
                    return;
                }
                for room in &rooms {
                    apply_profile_claim(room, &claim);
                }
                return;
            }
            return;
        }
        let action = match input {
            Input::Keybind { action } => action,
            _ => return,
        };
        let snapshot = read_snapshot();
        match (action.as_str(), snapshot) {
            ("toggle_mute", Ok(s)) => {
                if let Err(e) = voice::set_muted(!s.muted) {
                    log::error(format!("keybind mute failed: {e}"));
                }
            }
            ("toggle_deafen", Ok(s)) => {
                if let Err(e) = voice::set_deafened(!s.deafened) {
                    log::error(format!("keybind deafen failed: {e}"));
                }
            }
            ("open_pending", _) => {
                // A keybind is the person's gesture, so opens from here stick.
                // The Deck button arms the target with POST /open just before
                // firing this keybind (default Ctrl+Alt+Y).
                let pending: Option<PendingOpen> = storage::get(KEY_PENDING_OPEN)
                    .unwrap_or(None)
                    .filter(|p: &PendingOpen| now_ms().saturating_sub(p.at_ms) < PENDING_OPEN_MS);
                match pending {
                    Some(p) => match open_room_now(&p.room) {
                        Ok(()) => {
                            let _ = storage::delete(KEY_PENDING_OPEN);
                            log::info(format!("deck opened {}", p.room));
                        }
                        Err(e) => log::error(format!("open_pending failed: {e}")),
                    },
                    None => log::info("open_pending: nothing armed (POST /open first)"),
                }
            }
            (a, Err(e)) => log::error(format!("keybind {a}: state failed: {e}")),
            _ => {}
        }
    }
}

yapfast_plugin!(DeckBridge);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn health_reports_version_and_routes() {
        let v: Value = serde_json::from_str(&health_json()).unwrap();
        assert_eq!(v["ok"], true);
        assert_eq!(v["plugin"], "com.yapfast.deck-bridge");
        assert!(v["version"].as_str().is_some());
        let routes = v["routes"].as_array().unwrap();
        assert!(routes.iter().any(|r| r == "GET /servers"));
    }

    #[test]
    fn routes_ignore_query() {
        assert_eq!(route_key("get", "/state?x=1"), "GET /state");
        assert_eq!(route_key("POST", "/mute"), "POST /mute");
        assert_eq!(route_key("post", "/deafen#frag"), "POST /deafen");
    }

    #[test]
    fn null_state_means_no_call() {
        let s = snapshot_from_state(&Value::Null);
        assert!(!s.in_call && !s.muted && !s.deafened);
    }

    #[test]
    fn state_shape_matches_voice_state() {
        let v = json!({ "muted": true, "deafened": false, "room": "discord:1:2" });
        let s = snapshot_from_state(&v);
        assert!(s.in_call && s.muted && !s.deafened);
        let out: Value = serde_json::from_str(&state_json(&s)).unwrap();
        assert_eq!(out["muted"], true);
    }

    #[test]
    fn query_params_parse() {
        assert_eq!(
            query_param("/channels?server=123&x=1", "server").as_deref(),
            Some("123")
        );
        // Loopback clients encode `@me`; the DM scope depends on decoding it.
        assert_eq!(
            query_param("/channels?server=%40me", "server").as_deref(),
            Some("@me")
        );
        assert_eq!(
            query_param("/channels?server=%40me&x=%2Fy", "x").as_deref(),
            Some("/y")
        );
        // A stray `%` is kept literally, never panics or truncates.
        assert_eq!(
            query_param("/channels?server=100%&x=1", "server").as_deref(),
            Some("100%")
        );
        assert_eq!(query_param("/channels", "server"), None);
        assert_eq!(query_param("/channels?x=1", "server"), None);
    }

    #[test]
    fn server_part_parses() {
        assert_eq!(server_of_room("discord:111:222").as_deref(), Some("111"));
        assert_eq!(server_of_room("discord:@me:222"), None);
        assert_eq!(server_of_room("junk"), None);
    }

    #[test]
    fn menu_targets_sort_people_from_rooms() {
        assert_eq!(menu_person_id("123456789012345678"), "123456789012345678");
        assert_eq!(menu_person_id("discord:123456789012345678"), "123456789012345678");
        assert_eq!(menu_person_id("<@123456789012345678>"), "123456789012345678");
        assert_eq!(menu_person_id("<@!123456789012345678>"), "123456789012345678");
        // Rooms pass through untouched so the caller can route them.
        assert_eq!(menu_person_id("discord:@me:222222222222222222"), "discord:@me:222222222222222222");
        assert!(is_room_id("discord:@me:222222222222222222") || "discord:@me:222222222222222222".starts_with("discord:@me:"));
        assert!(!is_snowflake("discord:@me:222222222222222222"));
    }

    #[test]
    fn open_target_resolves() {
        // Direct room wins.
        let got = resolve_open_room(
            &json!({ "room": "discord:1:2", "server": "9" }),
            &json!({ "9": "discord:9:8" }),
        )
        .unwrap();
        assert_eq!(got, "discord:1:2");
        // Server falls back to the remembered room.
        let got =
            resolve_open_room(&json!({ "server": "9" }), &json!({ "9": "discord:9:8" })).unwrap();
        assert_eq!(got, "discord:9:8");
        // Unknown server explains itself.
        assert!(resolve_open_room(&json!({ "server": "7" }), &json!({})).is_err());
        assert!(resolve_open_room(&json!({}), &json!({})).is_err());
    }

    #[test]
    fn channel_entries_yield_room_ids() {
        // Realistic snowflakes (17-20 digits; short counters never compose).
        assert_eq!(
            channel_entry_in("99", &json!("discord:111:1206166457415639041"))
                .map(|(id, _)| id)
                .as_deref(),
            Some("discord:111:1206166457415639041")
        );
        assert_eq!(
            channel_entry_in("99", &json!({ "room": "discord:111:175928847299117063" }))
                .map(|(id, _)| id)
                .as_deref(),
            Some("discord:111:175928847299117063")
        );
        // Bare snowflakes compose with the server.
        assert_eq!(
            channel_entry_in("99", &json!("1206166457415639041"))
                .map(|(id, _)| id)
                .as_deref(),
            Some("discord:99:1206166457415639041")
        );
        assert_eq!(
            channel_entry_in("99", &json!({ "channel_id": 175928847299117063u64 }))
                .map(|(id, _)| id)
                .as_deref(),
            Some("discord:99:175928847299117063")
        );
        // Junk never composes: no role id or counter becomes a channel.
        assert_eq!(channel_entry_in("99", &json!({ "x": 1 })), None);
        assert_eq!(channel_entry_in("99", &json!("nope")), None);
        assert_eq!(channel_entry_in("99", &json!(42u64)), None);
    }

    #[test]
    fn channel_entries_carry_names_when_there() {
        assert_eq!(
            channel_entry_in(
                "111",
                &json!({ "id": "discord:111:1206166457415639041", "name": "general" })
            ),
            Some((
                "discord:111:1206166457415639041".to_string(),
                Some("general".to_string())
            ))
        );
        assert_eq!(
            channel_entry_in("111", &json!("discord:111:175928847299117063")),
            Some(("discord:111:175928847299117063".to_string(), None))
        );
    }

    #[test]
    fn channels_format_lists_rooms_once_with_names() {
        let details = json!({
            "text_channels": ["discord:111:1206166457415639041", { "id": "discord:111:175928847299117063", "name": "random" }],
            "voice_channels": ["discord:111:1206166457415639041", { "room": "discord:111:175928847299117064" }],
        });
        let out: Value = serde_json::from_str(&format_channels(
            "111",
            &details,
            Some("discord:111:1206166457415639041".to_string()),
            &[],
            &std::collections::HashMap::new(),
        ))
        .unwrap();
        assert_eq!(out["server"], "111");
        let rooms: Vec<&str> = out["rooms"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        assert_eq!(
            rooms,
            [
                "discord:111:1206166457415639041",
                "discord:111:175928847299117063",
                "discord:111:175928847299117064"
            ]
        );
        assert_eq!(
            out["channels"][1],
            json!({ "id": "discord:111:175928847299117063", "name": "random" })
        );
        assert_eq!(out["remembered"], "discord:111:1206166457415639041");
    }

    #[test]
    fn channels_fallback_scans_channel_keys() {
        // A details shape without text_/voice_channels: nested under categories.
        let details = json!({
            "roles": [{ "id": "81384788765712384", "name": "admin" }],
            "categories": [{ "id": "91474664756189586", "name": "Lobby", "channels": [{ "channel_id": "1206166457415639041", "title": "lobby" }] }],
        });
        let out: Value = serde_json::from_str(&format_channels(
            "99",
            &details,
            None,
            &[],
            &std::collections::HashMap::new(),
        ))
        .unwrap();
        let rooms: Vec<&str> = out["rooms"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        // Role id and category id must NOT leak in; the nested channel composes.
        assert_eq!(rooms, ["discord:99:1206166457415639041"]);
        assert_eq!(
            out["channels"][0],
            json!({ "id": "discord:99:1206166457415639041", "name": "lobby" })
        );
    }

    #[test]
    fn selected_room_info_reads_payload_first() {
        // Full event shape: everything comes from the payload.
        assert_eq!(
            selected_room_info(
                Some("discord:1:2"),
                &json!({ "id": "discord:1:2", "name": "general", "server": "1" })
            ),
            Some((
                "discord:1:2".to_string(),
                Some("general".to_string()),
                Some("1".to_string())
            ))
        );
        // Bare DM id with no server anywhere: id known, server unknown (the
        // handler asks rooms.get next).
        assert_eq!(
            selected_room_info(Some("1206166457415639041"), &json!({})),
            Some(("1206166457415639041".to_string(), None, None))
        );
        // Nothing usable at all.
        assert_eq!(selected_room_info(None, &json!({})), None);
        assert_eq!(selected_room_info(Some(""), &json!({})), None);
    }

    #[test]
    fn avatar_timer_tag_round_trips_room() {
        let tag = avatar_timer_tag("discord:@me:123");
        assert_eq!(parse_avatar_timer(&tag), Some("discord:@me:123"));
        assert_eq!(parse_avatar_timer("other"), None);
    }

    #[test]
    fn forget_avatar_clears_one_or_all() {
        let mut map =
            json!({ "a": { "url": "https://x/1.png" }, "b": { "url": "https://x/2.png" } });
        assert_eq!(forget_avatar(&mut map, Some("a")), 1);
        assert!(map.get("a").is_none());
        assert_eq!(forget_avatar(&mut map, Some("missing")), 0);
        assert_eq!(forget_avatar(&mut map, None), 1);
        assert_eq!(map, json!({}));
        let mut not_map = json!([]);
        assert_eq!(forget_avatar(&mut not_map, None), 0);
    }

    #[test]
    fn avatar_harvest_takes_only_plain_https_pictures() {
        assert_eq!(
            harvest_avatar(&json!({ "avatar": "https://cdn.discordapp.com/avatars/1/a.png" }))
                .as_deref(),
            Some("https://cdn.discordapp.com/avatars/1/a.png")
        );
        assert_eq!(
            harvest_avatar(&json!({ "icon": "http://example.com/i.jpg" })).as_deref(),
            Some("http://example.com/i.jpg")
        );
        // Internal references and junk are never treated as pictures.
        assert_eq!(harvest_avatar(&json!({ "avatar": "discord://x" })), None);
        assert_eq!(harvest_avatar(&json!({ "avatar": 42 })), None);
        assert_eq!(harvest_avatar(&json!({})), None);
    }

    #[test]
    fn sidebar_triples_skip_dms_and_junk() {
        assert_eq!(
            room_triple(
                &json!({ "id": "discord:99:1206166457415639041", "name": "general", "server": "99" }),
                None
            ),
            Some((
                "discord:99:1206166457415639041".to_string(),
                "general".to_string(),
                "99".to_string()
            ))
        );
        // Server derived from the room id when the field is absent.
        assert_eq!(
            room_triple(
                &json!({ "id": "discord:99:175928847299117063", "name": "x" }),
                None
            )
            .map(|t| t.2)
            .as_deref(),
            Some("99")
        );
        // Bare channel id composed with the sidebar's server hint...
        assert_eq!(
            room_triple(
                &json!({ "id": "175928847299117063", "name": "y" }),
                Some("99")
            )
            .map(|t| t.0)
            .as_deref(),
            Some("discord:99:175928847299117063")
        );
        // ...but never without it: no misattributed rooms.
        assert_eq!(
            room_triple(&json!({ "id": "175928847299117063", "name": "y" }), None),
            None
        );
        // DMs live under @me now: full id or explicit server, hint not needed.
        assert_eq!(
            room_triple(
                &json!({ "id": "discord:@me:175928847299117063", "name": "Ann" }),
                None
            )
            .map(|t| (t.0, t.2)),
            Some((
                "discord:@me:175928847299117063".to_string(),
                "@me".to_string()
            ))
        );
        assert_eq!(room_triple(&json!({ "id": "99" }), None), None);
        assert_eq!(
            room_triple(&json!({ "id": "nope", "name": "n" }), None),
            None
        );
    }

    #[test]
    fn seen_rooms_merge_without_dupes() {
        let mut extra = vec![("discord:1:1".to_string(), None)];
        merge_seen(
            &mut extra,
            &["discord:1:1".to_string(), "discord:1:2".to_string()],
        );
        assert_eq!(
            extra,
            [
                ("discord:1:1".to_string(), None),
                ("discord:1:2".to_string(), None)
            ]
        );
    }

    #[test]
    fn sidebar_map_merges_storage_shape() {
        let mut map = json!({});
        merge_sidebar_map(
            &mut map,
            &[("discord:1:1".to_string(), "a".to_string(), "1".to_string())],
        );
        merge_sidebar_map(
            &mut map,
            &[
                (
                    "discord:1:1".to_string(),
                    "a-renamed".to_string(),
                    "1".to_string(),
                ),
                ("discord:1:2".to_string(), "b".to_string(), "1".to_string()),
            ],
        );
        assert_eq!(map["1"].as_array().unwrap().len(), 2);
        assert_eq!(map["1"][0]["name"], "a-renamed");
    }

    fn claim(url: &str, person: Option<&str>, pid: Option<&str>, certain: bool) -> AvatarClaim {
        AvatarClaim {
            url: url.to_string(),
            person: person.map(str::to_owned),
            person_id: pid.map(str::to_owned),
            certain,
        }
    }

    #[test]
    fn avatar_url_must_carry_its_person() {
        assert!(avatar_belongs_to(
            "https://cdn.discordapp.com/avatars/123/a.png",
            "123"
        ));
        assert!(avatar_belongs_to(
            "https://cdn.discordapp.com/guilds/1/users/123/avatars/a.png",
            "123"
        ));
        assert!(!avatar_belongs_to(
            "https://cdn.discordapp.com/avatars/123/a.png",
            "456"
        ));
        assert!(!avatar_belongs_to(
            "https://cdn.discordapp.com/avatars/123/a.png",
            ""
        ));
    }

    #[test]
    fn match_rank_prefers_exact_over_contains_over_first_word() {
        assert_eq!(match_rank("Alice", "alice"), 3);
        assert_eq!(match_rank("Alice", "Alice 🤍 PVFM"), 2);
        assert_eq!(match_rank("Alice 🤍 PVFM", "Alice"), 2);
        assert_eq!(match_rank("General Chat", "General Discussion"), 1);
        assert_eq!(match_rank("Alice", "Carol"), 0);
        assert_eq!(match_rank("", "Ann"), 0);
        assert_eq!(match_rank("Ann", ""), 0);
    }

    #[test]
    fn same_person_survives_server_tags() {
        let decorated = claim("https://x/a.png", Some("Alice 🤍 PVFM"), None, false);
        // Bare vs decorated counts as the same person: heals, doesn't fork.
        assert!(same_person(Some("Alice"), None, &decorated));
        // Nothing to compare against means "unknown", not "same".
        assert!(!same_person(None, None, &decorated));
        // ...but genuinely different people never merge without certainty.
        assert!(!same_person(Some("Carol"), None, &decorated));
        // Exact user ids decide outright either way.
        assert!(same_person(
            Some("Nobody"),
            Some("123"),
            &claim("https://x/a.png", Some("Alice"), Some("123"), false)
        ));
        assert!(!same_person(
            Some("Alice"),
            Some("123"),
            &claim("https://x/a.png", Some("Alice"), Some("456"), false)
        ));
    }

    #[test]
    fn avatar_merge_never_mismatches_people() {
        fn u(id: &str) -> String {
            format!("https://cdn.discordapp.com/avatars/{id}/a.png")
        }
        // Empty store takes anything with a URL.
        assert_eq!(
            merge_avatar(None, &claim(&u("111"), Some("Ann"), None, false)),
            Some(json!({ "url": u("111"), "person": "Ann", "person_id": Value::Null }))
        );
        // Same URL again is a no-op (returns None = keep).
        assert_eq!(
            merge_avatar(
                Some(&json!({ "url": u("111"), "person": "Ann" })),
                &claim(&u("111"), Some("Ann"), None, false),
            ),
            None
        );
        // A named match heals an unattributed (possibly stale-list) entry.
        assert_eq!(
            merge_avatar(
                Some(&json!({ "url": "https://x/old.png" })),
                &claim(&u("111"), Some("Ann"), None, false),
            ),
            Some(json!({ "url": u("111"), "person": "Ann", "person_id": Value::Null }))
        );
        // A URL that doesn't belong to its claimed person is refused outright.
        assert_eq!(
            merge_avatar(
                None,
                &claim(
                    "https://cdn.discordapp.com/avatars/111/a.png",
                    Some("Ann"),
                    Some("222"),
                    false
                )
            ),
            None
        );
        // ...but a *different* named person never overwrites a named one,
        // unless the sighting is certain (open room's sole partner).
        assert_eq!(
            merge_avatar(
                Some(&json!({ "url": u("111"), "person": "Ann", "person_id": "111" })),
                &claim(&u("222"), Some("Bob"), Some("222"), false),
            ),
            None
        );
        assert_eq!(
            merge_avatar(
                Some(&json!({ "url": u("111"), "person": "Ann", "person_id": "111" })),
                &claim(&u("222"), Some("Bob"), Some("222"), true),
            ),
            Some(json!({ "url": u("222"), "person": "Bob", "person_id": "222" }))
        );
        // An unnamed sighting never replaces a named record.
        assert_eq!(
            merge_avatar(
                Some(&json!({ "url": u("111"), "person": "Ann" })),
                &claim(&u("111"), None, None, false),
            ),
            None
        );
        // Back-compat: old bare-string entries read as unattributed.
        assert_eq!(
            merge_avatar(
                Some(&json!("https://x/a.png")),
                &claim(&u("222"), Some("Ann"), None, false),
            ),
            Some(json!({ "url": u("222"), "person": "Ann", "person_id": Value::Null }))
        );
        // Regression test for poisoned entries: a wrong-person record heals
        // when a certain sighting names the right person, even though the
        // names differ (this is the "Alice shows Bob's avatar" bug).
        assert_eq!(
            merge_avatar(
                Some(&json!({ "url": "https://cdn.discordapp.com/avatars/111111111111111111/x.png", "person": "Bob" })),
                &claim("https://cdn.discordapp.com/avatars/123456789012345678/y.png", Some("Alice"), Some("123456789012345678"), true),
            ),
            Some(json!({ "url": "https://cdn.discordapp.com/avatars/123456789012345678/y.png", "person": "Alice", "person_id": "123456789012345678" }))
        );
    }

    #[test]
    fn avatar_matching_ranks_exact_over_contains() {
        // Ranked: exact beats contains beats leading word beats nothing.
        assert_eq!(match_rank("Alice", "alice"), 3);
        assert_eq!(match_rank("Alice", "Alice 🤍 PVFM"), 2);
        assert_eq!(match_rank("Alice 🤍 PVFM", "Alice"), 2);
        assert_eq!(match_rank("General Chat", "General Discussion"), 1);
        assert_eq!(match_rank("Alice", "Carol"), 0);
        assert_eq!(match_rank("", "Ann"), 0);
        assert_eq!(match_rank("Ann", ""), 0);
    }

    #[test]
    fn channels_carry_verifiable_avatar_attribution() {
        let details = json!({ "text_channels": ["discord:99:1206166457415639041"] });
        let mut avatars = std::collections::HashMap::new();
        avatars.insert(
            "discord:99:1206166457415639041".to_string(),
            AvatarInfo {
                url: "https://cdn.discordapp.com/avatars/1206166457415639041/a.png".to_string(),
                person: Some("Alice".to_string()),
                person_id: Some("1206166457415639041".to_string()),
            },
        );
        let out: Value =
            serde_json::from_str(&format_channels("99", &details, None, &[], &avatars)).unwrap();
        assert_eq!(
            out["channels"][0],
            json!({
                "id": "discord:99:1206166457415639041",
                "name": Value::Null,
                "avatar": "https://cdn.discordapp.com/avatars/1206166457415639041/a.png",
                "avatar_of": "Alice",
                "avatar_uid": "1206166457415639041",
            })
        );
    }

    #[test]
    fn sidebar_names_win_and_fill_gaps() {
        // Details yield one nameless room; the sidebar cache names it and
        // contributes rooms the details missed entirely.
        let details = json!({ "text_channels": ["discord:99:1206166457415639041"] });
        let sidebar = vec![
            (
                "discord:99:1206166457415639041".to_string(),
                Some("general".to_string()),
            ),
            (
                "discord:99:175928847299117063".to_string(),
                Some("random".to_string()),
            ),
        ];
        let out: Value = serde_json::from_str(&format_channels(
            "99",
            &details,
            None,
            &sidebar,
            &std::collections::HashMap::new(),
        ))
        .unwrap();
        let rooms: Vec<&str> = out["rooms"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        assert_eq!(
            rooms,
            [
                "discord:99:1206166457415639041",
                "discord:99:175928847299117063"
            ]
        );
        assert_eq!(
            out["channels"][0],
            json!({ "id": "discord:99:1206166457415639041", "name": "general" })
        );
    }
}
