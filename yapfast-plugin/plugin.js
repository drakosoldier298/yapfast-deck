// Deck Bridge (API 2 / QuickJS) — exposes YapFast mute/deafen to OpenDeck
// over loopback. Port of the API 1 Rust companion (see ./legacy-wasm/).
//
// YapFast keeps the Discord token, rate limiter and your server permissions.
// This plugin only asks YapFast to flip its own Mute/Deafen buttons
// (`voice.set`) and to report `voice.state`.
//
// Transport is the powerful tier's `net.listen` on 127.0.0.1 (see
// `yapfast-plugin.json` `listen-port`). Every HTTP request needs YapFast's
// own bearer token (`Authorization: Bearer …`), checked by the parent before
// this guest hears of it — a wrong token is a 401 the guest never sees.
//
// API:
// - `GET /health` → `{ ok: true, plugin: "com.yapfast.deck-bridge" }`
// - `GET /state` → `{ in_call, muted, deafened, room, room_name }`
// - `POST /mute { muted?: bool }` → toggles when omitted
// - `POST /deafen { deafened?: bool }` → toggles when omitted
// - `GET /servers` → `[{ id, name, icon?, unread?, mentions? }]`
// - `GET /channels?server=<id>` → `{ server, rooms: [<room id>] }`
// - `POST /open { room?, server? }` → opens it when a user gesture is around,
//   else arms it (`{ armed: true }`) for the `open_pending` keybind.

const BRIDGE_VERSION = "0.3.0";

const KEY_PENDING_OPEN = "deck.pending_open";
const KEY_LAST_ROOMS = "deck.last_rooms";
const KEY_SIDEBAR_ROOMS = "deck.sidebar_rooms";
const KEY_SEEN_ROOMS = "deck.seen_rooms";
const KEY_AVATARS = "deck.avatars";
const KEY_AVATAR_STATUS = "deck.avatar_status";
const KEY_SIDEBAR_STATUS = "deck.sidebar_status";
const KEY_ROOM_NAMES = "deck.room_names";
const PENDING_OPEN_MS = 60000;
const PENDING_HTTP_MS = 30000;

const ID_KEYS = ["room", "id", "channel", "channel_id", "channelId"];

// The `net.listen` call whose later answers are HTTP requests.
let listenCall = null;
// HTTP requests waiting on a deferred host answer, by its call id.
let pendingHttp = [];

function logInfo(_message) {
  // This build gives plugins no console and no log host call; outcomes are
  // surfaced in storage (`deck.avatar_status` etc.) via GET /channels.
}
function logError(_message) {
  // See logInfo.
}

function isObj(v) {
  return v !== null && typeof v === "object" && !Array.isArray(v);
}

function nowMs() {
  const a = yapfast.call("app.now");
  if (a !== "unsupported" && a && "ok" in a && typeof a.ok === "number") return a.ok;
  return typeof Date !== "undefined" ? Date.now() : 0;
}

// --- storage ---------------------------------------------------------------

function storeGet(key) {
  const a = yapfast.call("storage.get", { key });
  if (a !== "unsupported" && a && "ok" in a) return a.ok;
  return null;
}
function storeSet(key, value) {
  yapfast.call("storage.set", { key, value });
}
function storeDelete(key) {
  yapfast.call("storage.delete", { key });
}
function readMap(key) {
  const v = storeGet(key);
  return isObj(v) ? v : {};
}

// One host call: its `ok` value, or undefined for unsupported/denied/pending/error.
function tryHost(method, payload) {
  const a = yapfast.call(method, payload);
  if (a !== "unsupported" && a && "ok" in a) return a.ok;
  logInfo(`${method} answered ${JSON.stringify(a)}`);
  return undefined;
}

// --- small helpers ----------------------------------------------------------

function healthJson() {
  return JSON.stringify({
    ok: true,
    plugin: "com.yapfast.deck-bridge",
    version: BRIDGE_VERSION,
    api: 2,
    routes: [
      "GET /health",
      "GET /state",
      "POST /mute",
      "POST /deafen",
      "GET /servers",
      "GET /channels",
      "POST /open",
    ],
  });
}

function prunePendingHttp() {
  const now = nowMs();
  pendingHttp = pendingHttp.filter((p) => now - p.atMs < PENDING_HTTP_MS);
}

function stripQuery(path) {
  const cut = path.search(/[?#]/);
  return cut === -1 ? path : path.slice(0, cut);
}

function routeKey(method, path) {
  return `${String(method).toUpperCase()} ${stripQuery(path)}`;
}

const B64 = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
function decodeBase64ToBytes(text) {
  const clean = String(text).replace(/[^A-Za-z0-9+/=]/g, "");
  const bytes = [];
  let acc = 0;
  let bits = 0;
  for (const ch of clean) {
    if (ch === "=") break;
    const v = B64.indexOf(ch);
    if (v === -1) continue;
    acc = (acc << 6) | v;
    bits += 6;
    if (bits >= 8) {
      bits -= 8;
      bytes.push((acc >> bits) & 0xff);
    }
  }
  return new Uint8Array(bytes);
}

function decodeBody(req) {
  const b64 = req && req.body_base64;
  if (typeof b64 !== "string" || b64 === "") return undefined;
  const bytes = decodeBase64ToBytes(b64);
  if (typeof yapfast.decodeUtf8 === "function") {
    return yapfast.decodeUtf8(bytes);
  }
  let text = "";
  for (const b of bytes) text += String.fromCharCode(b);
  return text;
}

function jsonBody(text) {
  try {
    return JSON.parse(text);
  } catch {
    return null;
  }
}

function percentDecode(s) {
  const raw = yapfast.encodeUtf8(s);
  const bytes = [];
  const hex = (b) =>
    b >= 0x30 && b <= 0x39
      ? b - 0x30
      : b >= 0x41 && b <= 0x46
        ? b - 0x41 + 10
        : b >= 0x61 && b <= 0x66
          ? b - 0x61 + 10
          : null;
  let i = 0;
  while (i < raw.length) {
    if (raw[i] === 0x25 && i + 2 < raw.length) {
      const hi = hex(raw[i + 1]);
      const lo = hex(raw[i + 2]);
      if (hi !== null && lo !== null) {
        bytes.push((hi << 4) | lo);
        i += 3;
        continue;
      }
    }
    bytes.push(raw[i]);
    i += 1;
  }
  return yapfast.decodeUtf8(new Uint8Array(bytes), true) ?? "";
}

function queryParam(path, key) {
  const q = path.indexOf("?");
  if (q === -1) return undefined;
  let query = path.slice(q + 1);
  const hash = query.indexOf("#");
  if (hash !== -1) query = query.slice(0, hash);
  for (const pair of query.split("&")) {
    const eq = pair.indexOf("=");
    const k = eq === -1 ? pair : pair.slice(0, eq);
    const v = eq === -1 ? "" : pair.slice(eq + 1);
    if (k === key) return percentDecode(v);
  }
  return undefined;
}

function isSnowflake(s) {
  return typeof s === "string" && s.length >= 5 && /^[0-9]+$/.test(s);
}

function isRoomId(s) {
  if (typeof s !== "string") return false;
  const rest = s.startsWith("discord:") ? s.slice("discord:".length) : null;
  if (rest === null) return false;
  const cut = rest.indexOf(":");
  if (cut <= 0) return false;
  return isSnowflake(rest.slice(cut + 1));
}

function serverOfRoom(room) {
  if (typeof room !== "string" || !room.startsWith("discord:")) return null;
  const rest = room.slice("discord:".length);
  const cut = rest.indexOf(":");
  if (cut === -1) return null;
  const server = rest.slice(0, cut);
  return server !== "" && server !== "@me" ? server : null;
}

// --- rooms / sidebar cache --------------------------------------------------

function readLastRooms() {
  return readMap(KEY_LAST_ROOMS);
}

function resolveOpenRoom(body, lastRooms) {
  if (isObj(body) && typeof body.room === "string") {
    const room = body.room.trim();
    if (room === "") throw new Error("empty room");
    return room;
  }
  if (isObj(body) && typeof body.server === "string") {
    const server = body.server.trim();
    const room = isObj(lastRooms) ? lastRooms[server] : undefined;
    if (typeof room === "string") return room;
    throw new Error(
      "no remembered channel for that server: open one of its channels once in YapFast, or send a full room id",
    );
  }
  throw new Error("send { room } or { server }");
}

function isChannelContainer(map) {
  return Object.entries(map).some(([k, v]) => {
    const kl = k.toLowerCase();
    return (
      (kl.includes("channel") || kl === "threads") &&
      !ID_KEYS.includes(kl) &&
      (Array.isArray(v) || isObj(v))
    );
  });
}

function pushUnique(out, id, name) {
  if (!out.some(([have]) => have === id)) out.push([id, name ?? null]);
}

function selectedRoomInfo(room, payload) {
  const p = isObj(payload) ? payload : {};
  let id = typeof room === "string" && room !== "" ? room : undefined;
  if (id === undefined && typeof p.id === "string") id = p.id;
  if (id === undefined || id === "") return null;
  const name = typeof p.name === "string" ? p.name : null;
  let server = typeof p.server === "string" ? p.server : null;
  if (server === null) server = serverOfRoom(id);
  if (server === null && id.startsWith("discord:@me:")) server = "@me";
  return [id, name, server];
}

function cacheSidebarRoom(server, id, name) {
  const map = readSidebarRooms();
  const entry = { id, name: name ?? "" };
  const list = Array.isArray(map[server]) ? map[server] : null;
  if (list) {
    const pos = list.findIndex((e) => isObj(e) && e.id === id);
    if (pos !== -1) {
      const known = typeof list[pos].name === "string" ? list[pos].name : "";
      if (entry.name !== "" || known === "") list[pos] = entry;
    } else if (list.length < 500) {
      list.push(entry);
    } else {
      map[server] = [entry];
    }
  } else {
    map[server] = [entry];
  }
  const keys = Object.keys(map);
  if (keys.length > 100) {
    for (const k of keys.slice(0, keys.length - 100)) delete map[k];
  }
  storeSet(KEY_SIDEBAR_ROOMS, map);
}

function channelEntryIn(server, entry) {
  if (typeof entry === "string") {
    if (isRoomId(entry)) return [entry, null];
    if (isSnowflake(entry)) return [`discord:${server}:${entry}`, null];
    return null;
  }
  if (typeof entry === "number") {
    const s = String(entry);
    if (isSnowflake(s)) return [`discord:${server}:${s}`, null];
    return null;
  }
  if (!isObj(entry)) return null;
  let id = null;
  for (const k of ID_KEYS) {
    const v = entry[k];
    if (typeof v === "string") {
      id = v;
      break;
    }
    if (typeof v === "number") {
      id = String(v);
      break;
    }
  }
  if (id === null) return null;
  let full;
  if (isRoomId(id)) full = id;
  else if (isSnowflake(id)) full = `discord:${server}:${id}`;
  else return null;
  let name = null;
  for (const k of ["name", "title", "label"]) {
    if (typeof entry[k] === "string") {
      name = entry[k];
      break;
    }
  }
  return [full, name];
}

function collectChannelSubtree(server, value, out, depth) {
  if (depth > 8) return;
  if (Array.isArray(value)) {
    for (const item of value) collectChannelSubtree(server, item, out, depth + 1);
    return;
  }
  if (isObj(value)) {
    if (isChannelContainer(value)) {
      for (const [k, v] of Object.entries(value)) {
        const kl = k.toLowerCase();
        if ((kl.includes("channel") || kl === "threads") && (Array.isArray(v) || isObj(v))) {
          collectChannelSubtree(server, v, out, depth + 1);
        }
      }
    } else {
      const hit = channelEntryIn(server, value);
      if (hit) pushUnique(out, hit[0], hit[1]);
      else for (const v of Object.values(value)) collectChannelSubtree(server, v, out, depth + 1);
    }
    return;
  }
  if (typeof value === "string" || typeof value === "number") {
    const hit = channelEntryIn(server, value);
    if (hit) pushUnique(out, hit[0], hit[1]);
  }
}

function collectUnderChannelKeys(server, value, out, depth) {
  if (depth > 8) return;
  if (isObj(value)) {
    for (const [k, v] of Object.entries(value)) {
      const kl = k.toLowerCase();
      if (kl.includes("channel") || kl === "threads") {
        collectChannelSubtree(server, v, out, depth + 1);
      } else if (isObj(v) || Array.isArray(v)) {
        collectUnderChannelKeys(server, v, out, depth + 1);
      }
    }
    return;
  }
  if (Array.isArray(value)) {
    for (const item of value) collectUnderChannelKeys(server, item, out, depth + 1);
  }
}

function roomsFromDetails(server, details) {
  const out = [];
  if (isObj(details)) {
    for (const key of ["text_channels", "voice_channels"]) {
      const list = details[key];
      if (Array.isArray(list)) {
        for (const entry of list) {
          const hit = channelEntryIn(server, entry);
          if (hit) pushUnique(out, hit[0], hit[1]);
        }
      }
    }
    if (out.length === 0) collectUnderChannelKeys(server, details, out, 0);
  }
  return out;
}

function seenRoomsFor(server) {
  const map = storeGet(KEY_SEEN_ROOMS);
  if (!isObj(map) || !Array.isArray(map[server])) return [];
  return map[server].filter((r) => typeof r === "string");
}

function noteSeenRoom(server, room) {
  if (!server || !room) return;
  const map = readMap(KEY_SEEN_ROOMS);
  let list = Array.isArray(map[server]) ? map[server].filter((r) => typeof r === "string") : [];
  if (!list.includes(room)) {
    list.push(room);
    if (list.length > 200) list = list.slice(list.length - 200);
    map[server] = list;
    storeSet(KEY_SEEN_ROOMS, map);
  }
}

function mergeSeen(extra, seen) {
  for (const room of seen) {
    if (!extra.some(([id]) => id === room)) extra.push([room, null]);
  }
}

function readSidebarRooms() {
  return readMap(KEY_SIDEBAR_ROOMS);
}

function sidebarFor(server) {
  const map = readSidebarRooms();
  const list = map[server];
  if (!Array.isArray(list)) return [];
  const out = [];
  for (const e of list) {
    if (isObj(e) && typeof e.id === "string" && typeof e.name === "string") {
      out.push([e.id, e.name]);
    }
  }
  return out;
}

function sidebarNameFor(room) {
  const map = readSidebarRooms();
  for (const list of Object.values(map)) {
    if (!Array.isArray(list)) continue;
    for (const e of list) {
      if (isObj(e) && e.id === room && typeof e.name === "string" && e.name !== "") {
        return e.name;
      }
    }
  }
  return null;
}

function roomTriple(room, hint) {
  if (!isObj(room) || typeof room.id !== "string") return null;
  const rawId = room.id;
  if (typeof room.name !== "string") return null;
  let server = typeof room.server === "string" ? room.server : null;
  if (server === null) server = serverOfRoom(rawId);
  if (server === null && rawId.startsWith("discord:@me:")) server = "@me";
  if (server === null && isSnowflake(rawId) && typeof hint === "string") server = hint;
  if (server === null) return null;
  const fullId =
    isRoomId(rawId) || rawId.startsWith("discord:@me:") ? rawId : `discord:${server}:${rawId}`;
  return [fullId, room.name, server];
}

function mergeSidebarMap(map, entries) {
  for (const [id, name, server] of entries) {
    const entry = { id, name };
    const list = map[server];
    if (Array.isArray(list)) {
      const pos = list.findIndex((e) => isObj(e) && e.id === id);
      if (pos !== -1) list[pos] = entry;
      else if (list.length < 500) list.push(entry);
    } else {
      map[server] = [entry];
    }
  }
  const keys = Object.keys(map);
  if (keys.length > 100) {
    for (const k of keys.slice(0, keys.length - 100)) delete map[k];
  }
}

function storeSidebarRooms(value, hint) {
  const raw = Array.isArray(value) ? value.length : 0;
  const entries = Array.isArray(value)
    ? value.map((r) => roomTriple(r, hint)).filter((e) => e !== null)
    : [];
  if (entries.length === 0) return [0, raw];
  const map = readSidebarRooms();
  mergeSidebarMap(map, entries);
  storeSet(KEY_SIDEBAR_ROOMS, map);
  return [entries.length, raw];
}

function setSidebarStatus(status) {
  storeSet(KEY_SIDEBAR_STATUS, status);
}
function sidebarStatus() {
  const v = storeGet(KEY_SIDEBAR_STATUS);
  return typeof v === "string" ? v : null;
}

function kickSidebarRefresh(hint) {
  const a = yapfast.call("rooms.list", { limit: 200 });
  if (a !== "unsupported" && a && "ok" in a) {
    const [n, raw] = storeSidebarRooms(a.ok, hint ?? null);
    const status = `ok:${n} stored from ${raw} raw`;
    setSidebarStatus(status);
    logInfo(`sidebar cache refreshed (${status})`);
    return;
  }
  if (a !== "unsupported" && a && "pending" in a) {
    setSidebarStatus("pending");
    const call = Number(a.pending.tag);
    if (!Number.isNaN(call)) {
      prunePendingHttp();
      pendingHttp.push({
        call,
        request: null,
        atMs: nowMs(),
        kind: "sidebar",
        server: hint ?? null,
      });
    }
    return;
  }
  const status = `skipped:${JSON.stringify(a)}`;
  setSidebarStatus(status);
  logInfo(`sidebar refresh ${status}`);
}

function rememberLastRoom(server, room) {
  if (!server || !room) return;
  const map = readLastRooms();
  map[server] = room;
  const keys = Object.keys(map);
  if (keys.length > 200) {
    for (const k of keys.slice(0, keys.length - 200)) delete map[k];
  }
  storeSet(KEY_LAST_ROOMS, map);
}

// --- avatars ----------------------------------------------------------------

function harvestAvatar(value) {
  if (!isObj(value)) return null;
  for (const k of ["avatar", "icon", "picture", "avatar_url", "icon_url"]) {
    if (k in value) {
      const u = value[k];
      return typeof u === "string" && (u.startsWith("https://") || u.startsWith("http://"))
        ? u
        : null;
    }
  }
  return null;
}

function harvestPersonName(value) {
  if (!isObj(value)) return null;
  for (const k of ["display_name", "name", "username", "global_name"]) {
    if (k in value) {
      const s = value[k];
      return typeof s === "string" && s !== "" ? s : null;
    }
  }
  return null;
}

function harvestPersonId(value) {
  if (!isObj(value)) return null;
  const id = value.person ?? value.id;
  return isSnowflake(id) ? id : null;
}

function wordsOf(s) {
  return String(s)
    .toLowerCase()
    .split(/[^\p{L}\p{N}]+/u)
    .filter((w) => w !== "");
}

function matchRank(roomName, personName) {
  const a = String(roomName).toLowerCase();
  const b = String(personName).toLowerCase();
  if (a === "" || b === "") return 0;
  if (a === b) return 3;
  if (a.includes(b) || b.includes(a)) return 2;
  const x = wordsOf(roomName)[0];
  const y = wordsOf(personName)[0];
  return x !== undefined && x === y && x.length > 1 ? 1 : 0;
}

function firstToken(s) {
  return wordsOf(s)[0] ?? "";
}

function samePerson(oldName, oldPid, claim) {
  if (oldPid != null && claim.person_id != null) return oldPid === claim.person_id;
  if (oldName != null && claim.person != null) {
    return (
      oldName.toLowerCase() === claim.person.toLowerCase() ||
      (firstToken(oldName) !== "" && firstToken(oldName) === firstToken(claim.person))
    );
  }
  return false;
}

function avatarBelongsTo(url, personId) {
  return (
    typeof personId === "string" &&
    personId !== "" &&
    (url.includes(`/${personId}/`) || url.includes(`/${personId}.`))
  );
}

function avatarJson(claim) {
  return { url: claim.url, person: claim.person ?? null, person_id: claim.person_id ?? null };
}

function mergeAvatar(existing, claim) {
  if (!claim.url) return null;
  if (claim.person_id != null && !avatarBelongsTo(claim.url, claim.person_id)) return null;
  let oldUrl = null;
  let oldPerson = null;
  let oldPid = null;
  if (typeof existing === "string") {
    oldUrl = existing;
  } else if (isObj(existing)) {
    oldUrl = typeof existing.url === "string" ? existing.url : null;
    oldPerson = typeof existing.person === "string" ? existing.person : null;
    oldPid = typeof existing.person_id === "string" ? existing.person_id : null;
  }
  if (oldUrl === claim.url) {
    const fillsAttribution = oldPerson === null && claim.person != null;
    const fillsId = oldPid === null && claim.person_id != null;
    return fillsAttribution || fillsId ? avatarJson(claim) : null;
  }
  if (oldPerson !== null && claim.person !== null && !samePerson(oldPerson, oldPid, claim) && !claim.certain) {
    return null;
  }
  if (oldPerson !== null && claim.person === null) return null;
  return avatarJson(claim);
}

function noteAvatar(room, claim) {
  if (
    !room ||
    !(claim.url.startsWith("https://") || claim.url.startsWith("http://"))
  ) {
    return;
  }
  const map = readMap(KEY_AVATARS);
  const next = mergeAvatar(map[room], claim);
  if (next !== null) {
    map[room] = next;
    const keys = Object.keys(map);
    if (keys.length > 2000) {
      for (const k of keys.slice(0, keys.length - 2000)) delete map[k];
    }
    storeSet(KEY_AVATARS, map);
  }
}

function avatarEntry(room) {
  const map = readMap(KEY_AVATARS);
  const v = map[room];
  if (typeof v === "string") return { url: v, person: null, person_id: null };
  if (isObj(v) && typeof v.url === "string") {
    return {
      url: v.url,
      person: typeof v.person === "string" ? v.person : null,
      person_id: typeof v.person_id === "string" ? v.person_id : null,
    };
  }
  return null;
}

function avatarMap(ids) {
  const out = {};
  for (const id of ids) {
    const entry = avatarEntry(id);
    if (entry) out[id] = entry;
  }
  return out;
}

function setAvatarStatus(status) {
  storeSet(KEY_AVATAR_STATUS, status);
}
function avatarStatus() {
  const v = storeGet(KEY_AVATAR_STATUS);
  return typeof v === "string" ? v : null;
}

function openMembers() {
  const a = yapfast.call("people.members", {});
  if (a !== "unsupported" && a && "ok" in a) {
    const list = Array.isArray(a.ok) ? a.ok : [];
    const members = list.filter((p) => isObj(p) && p.own !== true);
    const note = members.length === 0 ? "member list came back empty" : null;
    return [members, note];
  }
  const note = `members deferred/unsupported: ${JSON.stringify(a)}`;
  setAvatarStatus(note);
  return [[], note];
}

function pickAvatar(members, roomName, open) {
  let best = null;
  const others = members.filter((p) => isObj(p) && p.own !== true);
  for (const person of others) {
    const url = harvestAvatar(person);
    if (url === null) continue;
    const name = harvestPersonName(person);
    const pid = harvestPersonId(person);
    if (pid !== null && !avatarBelongsTo(url, pid)) continue;
    const rank = roomName != null && name != null ? matchRank(roomName, name) : 0;
    const certain = open && others.length === 1;
    if (rank === 0 && !certain) continue;
    const score = rank * 2 + (certain ? 1 : 0);
    const claim = { url, person: name, person_id: pid, certain };
    if (best === null || score > best.score) best = { score, claim };
  }
  return best ? best.claim : null;
}

function resolveMembers(room, roomName, members, open) {
  const claim = pickAvatar(members, roomName, open);
  if (claim) {
    const label = claim.person ?? "lone partner";
    noteAvatar(room, claim);
    const status = `matched ${label}`;
    setAvatarStatus(status);
    logInfo(`avatar for a DM cached (${status})`);
    return;
  }
  const count = members.filter((p) => isObj(p) && p.own !== true).length;
  const status = `no member match (${count} candidates)`;
  setAvatarStatus(status);
  logInfo(`avatar skipped, ${status}`);
}

function enrichRoomAvatar(room, roomName, payload, open) {
  const url = harvestAvatar(payload);
  if (url !== null) {
    noteAvatar(room, { url, person: null, person_id: null, certain: false });
  }
  const [members, membersNote] = openMembers();
  if (membersNote) logInfo(`avatar lookup ${membersNote}`);
  resolveMembers(room, roomName, members, open);
}

function resolveOpenConversation(ids, openRoom) {
  let todo = ids.filter(([, name]) => name != null);
  if (todo.length === 0) return;
  const [members, membersNote] = openMembers();
  if (membersNote) {
    setAvatarStatus(`request-time: ${membersNote}`);
    logInfo(`avatar request-time: ${membersNote}`);
    if (members.length === 0) return;
  }
  const before = todo.length;
  todo = todo.filter(([id, roomName]) => {
    const open = openRoom === id;
    const claim = pickAvatar(members, roomName, open);
    if (claim) {
      noteAvatar(id, claim);
      return false;
    }
    return true;
  });
  const status = `request-time: matched ${before - todo.length}/${before} via members (open conversation has ${members.length} other ${members.length === 1 ? "person" : "people"})`;
  setAvatarStatus(status);
  logInfo(`avatar ${status}`);
}

function menuPersonId(target) {
  const t = String(target).trim();
  if (t.startsWith("<@") && t.endsWith(">")) {
    let inner = t.slice(2, -1);
    if (inner.startsWith("!")) inner = inner.slice(1);
    if (isSnowflake(inner)) return inner;
  }
  if (t.startsWith("discord:")) {
    const bare = t.slice("discord:".length);
    if (isSnowflake(bare)) return bare;
  }
  return t;
}

function personShape(value) {
  if (isObj(value)) {
    for (const key of ["person", "user", "profile", "member"]) {
      if (isObj(value[key])) return value[key];
    }
  }
  return value;
}

function claimFromPersonShape(shape, pid) {
  const url = harvestAvatar(shape);
  if (url === null) return null;
  const answerPid = harvestPersonId(shape);
  if (answerPid !== pid && !avatarBelongsTo(url, pid)) return null;
  return {
    url,
    person: harvestPersonName(shape),
    person_id: pid,
    certain: true,
  };
}

// Fetch one person's avatar + name as an explicit, certain claim. The click
// on their row is the attribution: no name matching needed. API 2:
// `people.get` answers a PersonView (with avatar) at once; `people.profile`
// answers later and carries no avatar, so it is only a fallback.
function fetchPersonClaim(pid) {
  if (!isSnowflake(pid)) return null;
  const attempts = [
    ["people.get", { person: pid }],
    ["people.profile", { person: pid }],
  ];
  for (const [method, payload] of attempts) {
    const answer = tryHost(method, payload);
    if (answer === undefined) continue;
    const candidates = Array.isArray(answer) ? answer : [answer];
    for (const candidate of candidates) {
      const claim = claimFromPersonShape(personShape(candidate), pid);
      if (claim) return claim;
    }
  }
  logInfo(`no profile avatar for person ${pid}`);
  return null;
}

function knownDmRooms() {
  const out = [];
  const add = (id) => {
    if (typeof id === "string" && id.startsWith("discord:@me:") && !out.includes(id)) {
      out.push(id);
    }
  };
  for (const [id] of sidebarFor("@me")) add(id);
  for (const id of seenRoomsFor("@me")) add(id);
  for (const key of Object.keys(readMap(KEY_AVATARS))) add(key);
  return out;
}

function dmRoomsForPerson(pid, profileName) {
  const list = tryHost("rooms.list", { limit: 200 });
  if (Array.isArray(list)) {
    const hits = [];
    for (const room of list) {
      if (!isObj(room) || typeof room.id !== "string") continue;
      if (!room.id.startsWith("discord:@me:")) continue;
      const ids = [];
      if (Array.isArray(room.members)) {
        for (const m of room.members) {
          if (typeof m === "string") ids.push(menuPersonId(m));
          else if (isObj(m)) {
            const mid = harvestPersonId(m);
            if (mid) ids.push(mid);
          }
        }
      }
      if ((room.dm === true || ids.length > 0) && ids.includes(pid)) hits.push(room.id);
    }
    if (hits.length > 0) return hits;
  }
  const map = readMap(KEY_AVATARS);
  const attributed = Object.entries(map)
    .filter(
      ([room, entry]) =>
        room.startsWith("discord:@me:") && isObj(entry) && entry.person_id === pid,
    )
    .map(([room]) => room);
  if (attributed.length > 0) return attributed;
  if (profileName != null) {
    const ranked = [];
    for (const id of knownDmRooms()) {
      const roomName = sidebarNameFor(id);
      if (roomName === null) continue;
      const rank = matchRank(roomName, profileName);
      if (rank > 0) ranked.push([rank, id]);
    }
    ranked.sort((a, b) => b[0] - a[0]);
    return ranked.map(([, id]) => id);
  }
  return [];
}

function applyProfileClaim(room, claim) {
  noteAvatar(room, claim);
  const status = `menu: refreshed ${room} as ${claim.person ?? "profile"}`;
  setAvatarStatus(status);
  logInfo(`avatar ${status}`);
}

function selectedRoomId() {
  const a = yapfast.call("rooms.selected", {});
  if (a === "unsupported" || !a || !("ok" in a)) return null;
  const v = a.ok;
  if (typeof v === "string") return v;
  if (isObj(v) && typeof v.id === "string") return v.id;
  return null;
}

function refreshRoomRow(room) {
  const name = sidebarNameFor(room);
  const detail = tryHost("rooms.get", { room });
  const memberIds = [];
  if (isObj(detail)) {
    const shape = isObj(detail.room) ? detail.room : detail;
    if (Array.isArray(shape.members)) {
      for (const m of shape.members) {
        if (typeof m === "string") {
          const pid = menuPersonId(m);
          if (isSnowflake(pid)) memberIds.push(pid);
        } else if (isObj(m)) {
          const pid = harvestPersonId(m);
          if (pid) memberIds.push(pid);
        }
      }
    }
  }
  if (memberIds.length === 0) {
    const openHere = selectedRoomId() === room;
    enrichRoomAvatar(room, name, {}, openHere);
    const status = `menu: no member list for ${room}; fallback (open=${openHere})`;
    setAvatarStatus(status);
    logInfo(`avatar ${status}`);
    return;
  }
  const members = memberIds.map((pid) => {
    const claim = fetchPersonClaim(pid);
    return claim
      ? { id: pid, name: claim.person ?? "", avatar: claim.url }
      : { id: pid };
  });
  resolveMembers(room, name, members, true);
}

function avatarTimerTag(room) {
  return `avatar:${room}`;
}

// --- voice / open ------------------------------------------------------------

function snapshotFromState(v) {
  if (v == null) {
    return { in_call: false, muted: false, deafened: false, room: null, room_name: null };
  }
  return {
    in_call: true,
    muted: v.muted === true,
    deafened: v.deafened === true,
    room: typeof v.room === "string" ? v.room : null,
    room_name: typeof v.room_name === "string" ? v.room_name : typeof v.name === "string" ? v.name : null,
  };
}

function stateJson(snap) {
  return JSON.stringify({
    in_call: snap.in_call,
    muted: snap.muted,
    deafened: snap.deafened,
    room: snap.room,
    room_name: snap.room_name,
  });
}

function readSnapshot() {
  const a = yapfast.call("voice.state", {});
  if (a === "unsupported") throw new Error("this YapFast has no voice.state");
  if (a && "ok" in a) return snapshotFromState(a.ok);
  if (a && "denied" in a) throw new Error(`voice.state refused: ${a.denied.reason}`);
  if (a && "pending" in a) throw new Error(`voice.state deferred under ${a.pending.tag}; ask again`);
  if (a && "error" in a) throw new Error(a.error.message);
  throw new Error("voice.state failed");
}

function voiceSet(payload) {
  const a = yapfast.call("voice.set", payload);
  if (a !== "unsupported" && a && "ok" in a) return null;
  if (a === "unsupported") return "this YapFast has no voice.set";
  if (a && "denied" in a) return a.denied.reason;
  if (a && "error" in a) return a.error.message;
  if (a && "pending" in a) return `deferred under ${a.pending.tag}; ask again`;
  return "voice.set failed";
}

function openRoomNow(room) {
  const a = yapfast.call("discord.open_room", { room });
  if (a !== "unsupported" && a && "ok" in a) return {};
  if (a === "unsupported") return { error: "this YapFast has no discord.open_room" };
  if (a && "denied" in a) return { error: `denied: ${a.denied.reason}` };
  if (a && "pending" in a) return { error: `deferred under ${a.pending.tag}; ask again` };
  if (a && "error" in a) return { error: a.error.message };
  return { error: "discord.open_room failed" };
}

// --- HTTP bridge --------------------------------------------------------------

function respond(request, status, body) {
  const a = yapfast.call("net.respond", {
    request,
    status,
    headers: [
      ["Content-Type", "application/json"],
      ["Cache-Control", "no-store"],
      ["Access-Control-Allow-Origin", "*"],
      ["Access-Control-Allow-Headers", "authorization, content-type"],
      ["Access-Control-Allow-Methods", "GET, POST, OPTIONS"],
    ],
    text: body,
  });
  if (a === "unsupported" || !a || !("ok" in a)) {
    logError(`net.respond failed: ${JSON.stringify(a)}`);
  }
}

function respondText(request, status, body) {
  respond(request, status, JSON.stringify({ ok: status < 400, message: body }));
}

function forgetAvatar(map, room) {
  if (room != null) {
    if (room in map) {
      delete map[room];
      return 1;
    }
    return 0;
  }
  const n = Object.keys(map).length;
  for (const k of Object.keys(map)) delete map[k];
  return n;
}

function resolveRoomNames(ids) {
  const map = readMap(KEY_ROOM_NAMES);
  let changed = false;
  for (const id of ids) {
    if (id in map) continue;
    const a = yapfast.call("rooms.get", { room: id });
    if (a !== "unsupported" && a && "ok" in a && isObj(a.ok) && typeof a.ok.name === "string") {
      map[id] = a.ok.name;
      changed = true;
    }
  }
  if (changed) storeSet(KEY_ROOM_NAMES, map);
}

function resolvedNames(ids) {
  const map = readMap(KEY_ROOM_NAMES);
  const out = [];
  for (const id of ids) {
    if (typeof map[id] === "string") out.push([id, map[id]]);
  }
  return out;
}

function formatChannels(server, details, remembered, extraNames, avatars) {
  const rooms = [];
  const names = {};
  for (const [id, name] of roomsFromDetails(server, details)) {
    if (!rooms.includes(id)) {
      rooms.push(id);
      if (name != null) names[id] = name;
    }
  }
  for (const [id, name] of extraNames) {
    if (!rooms.includes(id)) rooms.push(id);
    if (name != null) names[id] = name;
  }
  if (remembered != null && !rooms.includes(remembered)) rooms.push(remembered);
  const channels = rooms.map((id) => {
    const cell = { id, name: names[id] ?? null };
    const info = avatars[id];
    if (info) {
      cell.avatar = info.url;
      if (info.person != null) cell.avatar_of = info.person;
      if (info.person_id != null) cell.avatar_uid = info.person_id;
    }
    return cell;
  });
  return { server, rooms, channels, remembered: remembered ?? null, details: details ?? null };
}

function respondChannels(rid, server, details) {
  const last = readLastRooms();
  const remembered = typeof last[server] === "string" ? last[server] : null;
  const viewing = selectedRoomId();
  if (viewing !== null && (server === "@me") === viewing.startsWith("discord:@me:")) {
    const name = sidebarNameFor(viewing);
    cacheSidebarRoom(server, viewing, name);
    enrichRoomAvatar(viewing, name, {}, true);
  }
  let extra = sidebarFor(server);
  mergeSeen(extra, seenRoomsFor(server));
  logInfo(
    `channels for ${server}: sidebar cache holds ${sidebarFor(server).length}, seen ${seenRoomsFor(server).length}`,
  );
  const ids = roomsFromDetails(server, details).map(([id]) => id);
  for (const [id] of extra) {
    if (!ids.includes(id)) ids.push(id);
  }
  if (remembered !== null && !ids.includes(remembered)) ids.push(remembered);
  resolveRoomNames(ids);
  extra = extra.concat(resolvedNames(ids));
  const named = ids.map((id) => {
    const hit = extra.find(([eid]) => eid === id);
    return [id, hit ? hit[1] : null];
  });
  resolveOpenConversation(named, viewing);
  const avatars = avatarMap(ids);
  const body = formatChannels(server, details, remembered, extra, avatars);
  body.sidebar_cached = sidebarFor(server).length;
  body.sidebar_status = sidebarStatus() ?? "never refreshed";
  body.avatar_status = avatarStatus() ?? "never attempted";
  body.avatar_cached = Object.keys(avatars).length;
  body.viewing = viewing;
  body.bridge = BRIDGE_VERSION;
  respond(rid, 200, JSON.stringify(body));
}

function parkPending(tag, rid, kind, extra) {
  const call = Number(tag);
  if (Number.isNaN(call)) {
    respond(
      rid,
      500,
      JSON.stringify({ ok: false, error: `deferred under an unparseable tag: ${tag}` }),
    );
    return;
  }
  prunePendingHttp();
  pendingHttp.push({ call, request: rid, atMs: nowMs(), kind, ...(extra ?? {}) });
  logInfo("read deferred, answering when YapFast replies");
}

function handleHttp(req) {
  const method = typeof req.method === "string" ? req.method : "GET";
  const path = typeof req.path === "string" ? req.path : "/";
  const rid = req.request ?? null;
  if (method.toUpperCase() === "OPTIONS") {
    respond(rid, 204, "");
    return;
  }
  const route = routeKey(method, path);
  if (route === "GET /health") {
    respond(rid, 200, healthJson());
    return;
  }
  if (route === "GET /state") {
    try {
      respond(rid, 200, stateJson(readSnapshot()));
    } catch (e) {
      respond(rid, 500, JSON.stringify({ ok: false, error: String(e.message ?? e) }));
    }
    return;
  }
  if (route === "POST /mute" || route === "POST /deafen") {
    const isMute = route === "POST /mute";
    const key = isMute ? "muted" : "deafened";
    const text = decodeBody(req);
    const body = text !== undefined ? jsonBody(text) : null;
    let target;
    if (isObj(body) && typeof body[key] === "boolean") {
      target = body[key];
    } else {
      try {
        const snap = readSnapshot();
        target = isMute ? !snap.muted : !snap.deafened;
      } catch (e) {
        respond(rid, 500, JSON.stringify({ ok: false, error: String(e.message ?? e) }));
        return;
      }
    }
    const err = voiceSet(isMute ? { muted: target } : { deafened: target });
    if (err !== null) {
      respond(rid, 500, JSON.stringify({ ok: false, error: err }));
      return;
    }
    try {
      respond(rid, 200, stateJson(readSnapshot()));
    } catch {
      respond(rid, 200, JSON.stringify({ ok: true, [key]: target }));
    }
    return;
  }
  if (route === "GET /servers") {
    const a = yapfast.call("servers.list", {});
    if (a !== "unsupported" && a && "ok" in a) {
      respond(rid, 200, JSON.stringify(a.ok));
    } else if (a !== "unsupported" && a && "pending" in a) {
      parkPending(a.pending.tag, rid, "servers", {});
    } else {
      respond(
        rid,
        500,
        JSON.stringify({ ok: false, error: `servers.list: ${JSON.stringify(a)}` }),
      );
    }
    return;
  }
  if (route === "GET /channels") {
    const server = queryParam(path, "server");
    if (server === undefined || server === "") {
      respond(rid, 400, JSON.stringify({ ok: false, error: "send ?server=<id>" }));
      return;
    }
    kickSidebarRefresh(null);
    if (server === "@me") {
      respondChannels(rid, server, {});
      return;
    }
    const a = yapfast.call("servers.details", { server });
    if (a !== "unsupported" && a && "ok" in a) {
      respondChannels(rid, server, a.ok);
    } else if (a !== "unsupported" && a && "pending" in a) {
      parkPending(a.pending.tag, rid, "channels", { server });
    } else {
      respond(
        rid,
        500,
        JSON.stringify({ ok: false, error: `servers.details: ${JSON.stringify(a)}` }),
      );
    }
    return;
  }
  if (route === "POST /open") {
    const text = decodeBody(req);
    const body = text !== undefined ? jsonBody(text) : null;
    let room;
    try {
      room = resolveOpenRoom(body, readLastRooms());
    } catch (e) {
      respond(rid, 400, JSON.stringify({ ok: false, error: String(e.message ?? e) }));
      return;
    }
    storeSet(KEY_PENDING_OPEN, { room, at_ms: nowMs() });
    const a = yapfast.call("discord.open_room", { room });
    if (a !== "unsupported" && a && "ok" in a) {
      storeDelete(KEY_PENDING_OPEN);
      respond(rid, 200, JSON.stringify({ ok: true, opened: true, room }));
    } else if (a !== "unsupported" && a && "pending" in a) {
      parkPending(a.pending.tag, rid, "open", { room });
    } else if (a !== "unsupported" && a && "denied" in a) {
      respond(
        rid,
        200,
        JSON.stringify({
          ok: true,
          opened: false,
          armed: true,
          room,
          hint: "no user gesture right now: the Deck fires the open_pending keybind (Ctrl+Alt+Y) next",
        }),
      );
    } else {
      respond(
        rid,
        500,
        JSON.stringify({ ok: false, error: `discord.open_room: ${JSON.stringify(a)}` }),
      );
    }
    return;
  }
  respondText(rid, 404, "unknown path; try GET /state, GET /servers, POST /mute, POST /deafen, POST /open");
}

function answerPending(p, answer) {
  const okValue = answer !== "unsupported" && answer && "ok" in answer ? answer.ok : undefined;
  if (p.kind === "servers") {
    if (okValue !== undefined) respond(p.request, 200, JSON.stringify(okValue));
    else {
      respond(
        p.request,
        500,
        JSON.stringify({ ok: false, error: `servers.list: ${JSON.stringify(answer)}` }),
      );
    }
    return;
  }
  if (p.kind === "channels") {
    if (okValue !== undefined) respondChannels(p.request, p.server, okValue);
    else {
      respond(
        p.request,
        500,
        JSON.stringify({ ok: false, error: `servers.details: ${JSON.stringify(answer)}` }),
      );
    }
    return;
  }
  if (p.kind === "sidebar") {
    if (okValue !== undefined) {
      const [n, raw] = storeSidebarRooms(okValue, p.server ?? null);
      const status = `ok:${n} stored from ${raw} raw (deferred)`;
      setSidebarStatus(status);
      logInfo(`sidebar cache refreshed (${status})`);
    }
    return;
  }
  if (p.kind === "open") {
    if (okValue !== undefined) {
      storeDelete(KEY_PENDING_OPEN);
      respond(p.request, 200, JSON.stringify({ ok: true, opened: true, room: p.room }));
    } else if (answer !== "unsupported" && answer && "denied" in answer) {
      respond(
        p.request,
        200,
        JSON.stringify({
          ok: true,
          opened: false,
          armed: true,
          room: p.room,
          hint: "no user gesture right now: the Deck fires the open_pending keybind (Ctrl+Alt+Y) next",
        }),
      );
    } else {
      respond(
        p.request,
        500,
        JSON.stringify({ ok: false, error: `discord.open_room: ${JSON.stringify(answer)}` }),
      );
    }
  }
}

function startListening() {
  const a = yapfast.call("net.listen", {});
  if (a !== "unsupported" && a && "pending" in a) {
    const call = Number(a.pending.tag);
    if (Number.isNaN(call)) {
      logError(`net.listen pending tag was not a call id: ${a.pending.tag}`);
    } else {
      listenCall = call;
      logInfo("waiting for loopback (approve the red dialog if asked)");
    }
    return;
  }
  if (a !== "unsupported" && a && "ok" in a) {
    logInfo(`listening: ${JSON.stringify(a.ok)}`);
    return;
  }
  logError(`net.listen refused: ${JSON.stringify(a)}`);
}

// --- entry points -------------------------------------------------------------

function handleRoomSelected(envelope) {
  const info = selectedRoomInfo(envelope.room, envelope.payload);
  if (info === null) return;
  let [room, name, server] = info;
  if (name === null || server === null) {
    const v = tryHost("rooms.get", { room });
    if (isObj(v)) {
      if (name === null && typeof v.name === "string") name = v.name;
      if (server === null) {
        if (typeof v.server === "string") server = v.server;
        else if (v.dm === true || v.group === true) server = "@me";
      }
      if (typeof v.id === "string" && v.id !== "") room = v.id;
    }
  }
  if (server !== null) {
    rememberLastRoom(server, room);
    noteSeenRoom(server, room);
    cacheSidebarRoom(server, room, name);
    if (server === "@me") {
      enrichRoomAvatar(room, name, isObj(envelope.payload) ? envelope.payload : {}, false);
      yapfast.call("timers.after", { interval_ms: 2500, tag: avatarTimerTag(room) });
    }
  }
  kickSidebarRefresh(server);
}

function handleTimer(tag) {
  if (typeof tag !== "string" || !tag.startsWith("avatar:")) return;
  const room = tag.slice("avatar:".length);
  if (selectedRoomId() !== room) return;
  enrichRoomAvatar(room, sidebarNameFor(room), {}, true);
}

function handleResults(results) {
  if (pendingHttp.length > 0) {
    prunePendingHttp();
    const ready = [];
    pendingHttp = pendingHttp.filter((p) => {
      const hit = results.some((r) => r.call === p.call);
      if (hit) ready.push(p);
      return !hit;
    });
    for (const p of ready) {
      const result = results.find((r) => r.call === p.call);
      if (result) answerPending(p, result.answer);
    }
  }
  if (listenCall === null) return;
  for (const result of results.filter((r) => r.call === listenCall)) {
    const answer = result.answer;
    if (answer === "unsupported" || !answer || !("ok" in answer)) {
      logError(`listen answered: ${JSON.stringify(answer)}`);
      continue;
    }
    const value = answer.ok;
    if (isObj(value) && value.listening === true) {
      logInfo(
        `on ${typeof value.url === "string" ? value.url : "loopback"} (open OpenDeck settings with this port + token)`,
      );
      continue;
    }
    if (isObj(value) && "request" in value) {
      handleHttp(value);
    }
  }
}

yapfast.register({
  activate() {
    if (listenCall === null) startListening();
  },

  event(batch) {
    if (Array.isArray(batch.results) && batch.results.length > 0) {
      handleResults(batch.results);
    }
    if (Array.isArray(batch.events)) {
      for (const event of batch.events) {
        if (event.kind === "room_selected") handleRoomSelected(event);
      }
    }
    if (Array.isArray(batch.timers)) {
      for (const tag of batch.timers) handleTimer(tag);
    }
  },

  command(command) {
    const name = command.name;
    const options = isObj(command.options) ? command.options : {};
    if (name === "deck-state") {
      try {
        const s = readSnapshot();
        return {
          notice: {
            text: s.in_call ? `muted=${s.muted} deafened=${s.deafened}` : "not in a call",
          },
        };
      } catch (e) {
        return { failed: { message: String(e.message ?? e) } };
      }
    }
    if (name === "deck-mute" || name === "deck-deafen") {
      const isMute = name === "deck-mute";
      let cur;
      try {
        cur = readSnapshot();
      } catch (e) {
        return { failed: { message: String(e.message ?? e) } };
      }
      const err = voiceSet(isMute ? { muted: !cur.muted } : { deafened: !cur.deafened });
      if (err !== null) return { failed: { message: err } };
      return {
        notice: {
          text: isMute
            ? `mute ${!cur.muted ? "on" : "off"}`
            : `deafen ${!cur.deafened ? "on" : "off"}`,
        },
      };
    }
    if (name === "deck-open") {
      const room = typeof options.room === "string" ? options.room : "";
      const r = openRoomNow(room);
      if (r.error) return { failed: { message: r.error } };
      return { notice: { text: `opened ${room}` } };
    }
    if (name === "deck-forget-avatars") {
      const room = typeof options.room === "string" ? options.room : null;
      const map = readMap(KEY_AVATARS);
      const removed = forgetAvatar(map, room);
      storeSet(KEY_AVATARS, map);
      return {
        notice: {
          text:
            removed === 0
              ? "no cached avatars matched"
              : `forgot ${removed} cached avatar(s) — reopen the DM to re-resolve`,
        },
      };
    }
    if (name === "deck-avatar-refresh") {
      const arg = typeof options.room === "string" ? options.room : null;
      let room = arg !== null && arg.trim() !== "" ? arg.trim() : selectedRoomId();
      if (room === null) {
        return { failed: { message: "no room given and no open conversation" } };
      }
      if (!room.startsWith("discord:@me:")) {
        return {
          failed: {
            message: "not a DM room — open a DM first, or pass its room id",
          },
        };
      }
      const openHere = selectedRoomId() === room;
      enrichRoomAvatar(room, sidebarNameFor(room), {}, openHere);
      return {
        notice: {
          text: openHere
            ? `re-resolving avatar for ${room}`
            : `${room} is not the open conversation — open it first, then retry`,
        },
      };
    }
    return { failed: { message: `unknown command ${name}` } };
  },

  input(input) {
    if (input.kind === "menu" && input.action === "refresh_avatar") {
      const target = typeof input.target === "string" ? input.target : "";
      if (isRoomId(target) || target.startsWith("discord:@me:")) {
        refreshRoomRow(target);
        return;
      }
      const pid = menuPersonId(target);
      if (!isSnowflake(pid)) {
        const status = `menu: cannot tell who ${target} is`;
        setAvatarStatus(status);
        logInfo(`avatar ${status}`);
        return;
      }
      const claim = fetchPersonClaim(pid);
      if (claim === null) {
        const status = `menu: no profile avatar for ${pid}`;
        setAvatarStatus(status);
        logInfo(`avatar ${status}`);
        return;
      }
      const open = typeof input.room === "string" ? input.room : null;
      if (open !== null && open.startsWith("discord:@me:")) {
        applyProfileClaim(open, claim);
        return;
      }
      const rooms = dmRoomsForPerson(pid, claim.person);
      if (rooms.length === 0) {
        const status = `menu: no DM found for ${claim.person ?? pid}`;
        setAvatarStatus(status);
        logInfo(`avatar ${status}`);
        return;
      }
      for (const room of rooms) applyProfileClaim(room, claim);
      return;
    }
    if (input.kind !== "keybind") return;
    const action = input.action;
    if (action === "toggle_mute" || action === "toggle_deafen") {
      let snap;
      try {
        snap = readSnapshot();
      } catch (e) {
        logError(`keybind ${action}: state failed: ${e.message ?? e}`);
        return;
      }
      const err =
        action === "toggle_mute"
          ? voiceSet({ muted: !snap.muted })
          : voiceSet({ deafened: !snap.deafened });
      if (err !== null) logError(`keybind ${action} failed: ${err}`);
      return;
    }
    if (action === "open_pending") {
      const pending = storeGet(KEY_PENDING_OPEN);
      const fresh =
        isObj(pending) &&
        typeof pending.room === "string" &&
        typeof pending.at_ms === "number" &&
        nowMs() - pending.at_ms < PENDING_OPEN_MS;
      if (!fresh) {
        logInfo("open_pending: nothing armed (POST /open first)");
        return;
      }
      const r = openRoomNow(pending.room);
      if (r.error) {
        logError(`open_pending failed: ${r.error}`);
      } else {
        storeDelete(KEY_PENDING_OPEN);
        logInfo(`opened ${pending.room}`);
      }
    }
  },
});
