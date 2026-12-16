use openaction::*;
use serde::{Deserialize, Serialize};
use std::sync::LazyLock;
use std::time::Duration;

// ---------------------------------------------------------------------------
// Action UUIDs (must match manifest.json)
// ---------------------------------------------------------------------------
const MUTE_UUID: &str = "com.yapfast.deck.mute";
const DEAFEN_UUID: &str = "com.yapfast.deck.deafen";
const OPEN_UUID: &str = "com.yapfast.deck.open";
const OPEN_DM_UUID: &str = "com.yapfast.deck.open_dm";
/// YapFast keybind the companion's `open_pending` action is bound to.
/// Keep this combo bound in YapFast → Settings → Keybinds.
const OPEN_KEYBIND: &str = "Ctrl+Alt+Y";

// ---------------------------------------------------------------------------
// Settings (per-button, edited in the Property Inspector)
// ---------------------------------------------------------------------------
#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(default)]
struct DeckSettings {
    host: String,
    port: u16,
    token: String,
    poll_ms: u64,
}

impl Default for DeckSettings {
    fn default() -> Self {
        Self {
            host: "127.0.0.1".to_string(),
            port: 17843,
            token: String::new(),
            poll_ms: 2000,
        }
    }
}

impl DeckSettings {
    fn base_url(&self) -> String {
        format!("http://{}:{}", self.host.trim(), self.port)
    }
    fn poll_interval(&self) -> Duration {
        Duration::from_millis(self.poll_ms.clamp(500, 10_000))
    }
}

// ---------------------------------------------------------------------------
// Open Server action settings. `room` is the full YapFast room id
// (`discord:<server>:<channel>`); the PI fills it from the server/channel
// pickers, or it can be pasted by hand.
// ---------------------------------------------------------------------------
#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(default)]
struct OpenSettings {
    host: String,
    port: u16,
    token: String,
    server_id: String,
    server_name: String,
    server_icon: String,
    custom_icon: String,
    room: String,
}

impl Default for OpenSettings {
    fn default() -> Self {
        Self {
            host: "127.0.0.1".to_string(),
            port: 17843,
            token: String::new(),
            server_id: String::new(),
            server_name: String::new(),
            server_icon: String::new(),
            custom_icon: String::new(),
            room: String::new(),
        }
    }
}

impl OpenSettings {
    fn base_url(&self) -> String {
        format!("http://{}:{}", self.host.trim(), self.port)
    }
    /// What POST /open should carry: a full room id when known, else the server.
    fn open_target(&self) -> Result<serde_json::Value, String> {
        let room = self.room.trim();
        if !room.is_empty() {
            return Ok(serde_json::json!({ "room": room }));
        }
        let server = self.server_id.trim();
        if !server.is_empty() {
            return Ok(serde_json::json!({ "server": server }));
        }
        Err("pick a server (or paste a room id) in the Property Inspector".to_string())
    }
    fn key_label(&self) -> String {
        if !self.server_name.trim().is_empty() {
            self.server_name.trim().to_string()
        } else if self.server_id.trim() == "@me" {
            "DM".to_string()
        } else if !self.server_id.trim().is_empty() {
            format!("Server {}", self.server_id.trim())
        } else {
            "Pick target".to_string()
        }
    }
}

/// Key art: an explicit custom image wins over the auto-fetched icon.
fn key_image(settings: &OpenSettings) -> &str {
    let custom = settings.custom_icon.trim();
    if custom.is_empty() {
        &settings.server_icon
    } else {
        custom
    }
}

/// Server icons, cached by URL: small Discord CDN pictures shown on keys.
static ICON_CACHE: LazyLock<dashmap::DashMap<String, String>> =
    LazyLock::new(dashmap::DashMap::new);

/// Mime sniffing for the image formats OpenDeck keys accept, by magic bytes.
fn sniff_image_mime(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]) {
        Some("image/png")
    } else if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some("image/jpeg")
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some("image/gif")
    } else if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some("image/webp")
    } else {
        None
    }
}

fn image_data_uri(mime: &str, bytes: &[u8]) -> String {
    use base64::Engine as _;
    format!(
        "data:{mime};base64,{}",
        base64::engine::general_purpose::STANDARD.encode(bytes)
    )
}

/// Paint the key with the server's icon (best-effort and silent: the key keeps
/// its manifest art when the icon can't be fetched or sniffed).
async fn paint_server_icon(instance: &Instance, url: &str) {
    let url = url.trim();
    if url.is_empty() {
        return;
    }
    if let Some(uri) = ICON_CACHE.get(url).map(|v| v.clone()) {
        let _ = instance.set_image(Some(uri), None).await;
        return;
    }
    let bytes = match http_client().get(url).send().await {
        Ok(resp) if resp.status().is_success() => match resp.bytes().await {
            Ok(b) if b.len() <= 512 * 1024 => b.to_vec(),
            _ => return,
        },
        _ => return,
    };
    let Some(mime) = sniff_image_mime(&bytes) else {
        return;
    };
    let uri = image_data_uri(mime, &bytes);
    ICON_CACHE.insert(url.to_string(), uri.clone());
    let _ = instance.set_image(Some(uri), None).await;
}

// Per-instance settings cache so the poll loop knows where to fetch from.
static SETTINGS_CACHE: LazyLock<dashmap::DashMap<String, DeckSettings>> =
    LazyLock::new(dashmap::DashMap::new);

fn remember(instance: &Instance, settings: &DeckSettings) {
    SETTINGS_CACHE.insert(instance.instance_id.clone(), settings.clone());
}

fn forget(instance: &Instance) {
    SETTINGS_CACHE.remove(&instance.instance_id);
}

fn active_settings() -> DeckSettings {
    SETTINGS_CACHE
        .iter()
        .next()
        .map(|e| e.value().clone())
        .unwrap_or_default()
}

// ---------------------------------------------------------------------------
// Deck Bridge HTTP contract (served by the YapFast companion)
// ---------------------------------------------------------------------------
#[derive(Deserialize, Debug, Clone, Default)]
#[allow(dead_code)]
struct BridgeState {
    #[serde(default)]
    in_call: bool,
    #[serde(default)]
    muted: bool,
    #[serde(default)]
    deafened: bool,
    #[serde(default)]
    room_name: Option<String>,
}

fn http_client() -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(3))
        .build()
        .expect("reqwest client builds")
}

async fn get_state(settings: &DeckSettings) -> Result<BridgeState, String> {
    let url = format!("{}/state", settings.base_url());
    let resp = http_client()
        .get(&url)
        .bearer_auth(&settings.token)
        .send()
        .await
        .map_err(|e| format!("GET /state: {e}"))?;
    if resp.status() == reqwest::StatusCode::UNAUTHORIZED {
        return Err("401: token rejected — Copy token again in YapFast".to_string());
    }
    if !resp.status().is_success() {
        return Err(format!("GET /state: http {}", resp.status()));
    }
    resp.json::<BridgeState>()
        .await
        .map_err(|e| format!("GET /state decode: {e}"))
}

async fn post_toggle(settings: &DeckSettings, path: &str) -> Result<BridgeState, String> {
    let url = format!("{}{}", settings.base_url(), path);
    let resp = http_client()
        .post(&url)
        .bearer_auth(&settings.token)
        .header("Content-Type", "application/json")
        .body("{}")
        .send()
        .await
        .map_err(|e| format!("POST {path}: {e}"))?;
    if resp.status() == reqwest::StatusCode::UNAUTHORIZED {
        return Err("401: token rejected — Copy token again in YapFast".to_string());
    }
    if !resp.status().is_success() {
        return Err(format!("POST {path}: http {}", resp.status()));
    }
    resp.json::<BridgeState>()
        .await
        .map_err(|e| format!("POST {path} decode: {e}"))
}

/// What POST /open answers: opened at once (a gesture was around) or armed
/// for the `open_pending` keybind.
#[derive(Deserialize, Debug, Clone, Default)]
#[allow(dead_code)]
struct OpenResult {
    #[serde(default)]
    ok: bool,
    #[serde(default)]
    opened: bool,
    #[serde(default)]
    armed: bool,
    #[serde(default)]
    room: Option<String>,
    #[serde(default)]
    error: Option<String>,
}

async fn post_open(settings: &OpenSettings) -> Result<OpenResult, String> {
    let target = settings.open_target()?;
    let url = format!("{}/open", settings.base_url());
    let resp = http_client()
        .post(&url)
        .bearer_auth(&settings.token)
        .header("Content-Type", "application/json")
        .body(target.to_string())
        .send()
        .await
        .map_err(|e| format!("POST /open: {e}"))?;
    if resp.status() == reqwest::StatusCode::UNAUTHORIZED {
        return Err("401: token rejected — Copy token again in YapFast".to_string());
    }
    if !resp.status().is_success() {
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        return Err(format!("POST /open: http {status}: {text}"));
    }
    resp.json::<OpenResult>()
        .await
        .map_err(|e| format!("POST /open decode: {e}"))
}

/// Fire the companion's `open_pending` keybind so an armed open gets the user
/// gesture YapFast requires. Best-effort across Linux input stacks:
/// `wtype` (Wayland) → `ydotool` → `xdotool` (X11). Returns true when a tool ran.
async fn emit_open_keybind() -> bool {
    // Wayland-native first; xdotool only reaches X11 clients.
    let attempts: Vec<(&str, Vec<&str>)> = if std::env::var_os("WAYLAND_DISPLAY").is_some() {
        vec![
            (
                "wtype",
                vec!["-M", "ctrl", "-M", "alt", "y", "-m", "alt", "-m", "ctrl"],
            ),
            (
                "ydotool",
                vec!["key", "29:1", "56:1", "21:1", "21:0", "56:0", "29:0"],
            ),
            ("xdotool", vec!["key", "ctrl+alt+y"]),
        ]
    } else {
        vec![
            ("xdotool", vec!["key", "ctrl+alt+y"]),
            (
                "ydotool",
                vec!["key", "29:1", "56:1", "21:1", "21:0", "56:0", "29:0"],
            ),
        ]
    };
    for (bin, args) in attempts {
        let run = tokio::process::Command::new(bin)
            .args(&args)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
        match tokio::time::timeout(Duration::from_secs(3), run).await {
            Ok(Ok(status)) if status.success() => return true,
            _ => continue,
        }
    }
    false
}

// ---------------------------------------------------------------------------
// Key display
// ---------------------------------------------------------------------------
fn mute_title(s: &BridgeState) -> String {
    if !s.in_call {
        return "No call".to_string();
    }
    if s.muted {
        "Muted".to_string()
    } else {
        "Mic on".to_string()
    }
}

fn deafen_title(s: &BridgeState) -> String {
    if !s.in_call {
        return "No call".to_string();
    }
    if s.deafened {
        "Deafened".to_string()
    } else {
        "Sound on".to_string()
    }
}

async fn paint_mute(instance: &std::sync::Arc<Instance>, st: &Option<BridgeState>) {
    match st {
        Some(s) => {
            let _ = instance.set_state(if s.muted { 1 } else { 0 }).await;
            let _ = instance.set_title(Some(mute_title(s)), None).await;
        }
        None => {
            let _ = instance.set_title(Some("Deck?".to_string()), None).await;
        }
    }
}

async fn paint_deafen(instance: &std::sync::Arc<Instance>, st: &Option<BridgeState>) {
    match st {
        Some(s) => {
            let _ = instance.set_state(if s.deafened { 1 } else { 0 }).await;
            let _ = instance.set_title(Some(deafen_title(s)), None).await;
        }
        None => {
            let _ = instance.set_title(Some("Deck?".to_string()), None).await;
        }
    }
}

/// Fetch once, paint every visible key of both actions.
async fn refresh_all() {
    let settings = active_settings();
    if settings.token.trim().is_empty() {
        for inst in visible_instances(MUTE_UUID).await {
            let _ = inst.set_title(Some("Set token".to_string()), None).await;
        }
        for inst in visible_instances(DEAFEN_UUID).await {
            let _ = inst.set_title(Some("Set token".to_string()), None).await;
        }
        return;
    }
    let state = get_state(&settings).await.ok();
    for inst in visible_instances(MUTE_UUID).await {
        paint_mute(&inst, &state).await;
    }
    for inst in visible_instances(DEAFEN_UUID).await {
        paint_deafen(&inst, &state).await;
    }
}

async fn poll_loop() {
    loop {
        tokio::time::sleep(active_settings().poll_interval()).await;
        refresh_all().await;
    }
}

// ---------------------------------------------------------------------------
// Actions
// ---------------------------------------------------------------------------
struct MuteAction;
#[async_trait]
impl Action for MuteAction {
    const UUID: ActionUuid = MUTE_UUID;
    type Settings = DeckSettings;

    async fn key_up(&self, instance: &Instance, settings: &Self::Settings) -> OpenActionResult<()> {
        remember(instance, settings);
        if settings.token.trim().is_empty() {
            instance.show_alert().await?;
            return Ok(());
        }
        match post_toggle(settings, "/mute").await {
            Ok(s) => {
                let _ = instance.set_state(if s.muted { 1 } else { 0 }).await;
                let _ = instance.set_title(Some(mute_title(&s)), None).await;
                Ok(())
            }
            Err(e) => {
                eprintln!("deck mute: {e}");
                instance.show_alert().await?;
                Ok(())
            }
        }
    }

    async fn will_appear(
        &self,
        instance: &Instance,
        settings: &Self::Settings,
    ) -> OpenActionResult<()> {
        remember(instance, settings);
        refresh_all().await;
        Ok(())
    }

    async fn will_disappear(
        &self,
        instance: &Instance,
        _s: &Self::Settings,
    ) -> OpenActionResult<()> {
        forget(instance);
        Ok(())
    }

    async fn did_receive_settings(
        &self,
        instance: &Instance,
        settings: &Self::Settings,
    ) -> OpenActionResult<()> {
        remember(instance, settings);
        refresh_all().await;
        Ok(())
    }
}

struct DeafenAction;
#[async_trait]
impl Action for DeafenAction {
    const UUID: ActionUuid = DEAFEN_UUID;
    type Settings = DeckSettings;

    async fn key_up(&self, instance: &Instance, settings: &Self::Settings) -> OpenActionResult<()> {
        remember(instance, settings);
        if settings.token.trim().is_empty() {
            instance.show_alert().await?;
            return Ok(());
        }
        match post_toggle(settings, "/deafen").await {
            Ok(s) => {
                let _ = instance.set_state(if s.deafened { 1 } else { 0 }).await;
                let _ = instance.set_title(Some(deafen_title(&s)), None).await;
                Ok(())
            }
            Err(e) => {
                eprintln!("deck deafen: {e}");
                instance.show_alert().await?;
                Ok(())
            }
        }
    }

    async fn will_appear(
        &self,
        instance: &Instance,
        settings: &Self::Settings,
    ) -> OpenActionResult<()> {
        remember(instance, settings);
        refresh_all().await;
        Ok(())
    }

    async fn will_disappear(
        &self,
        instance: &Instance,
        _s: &Self::Settings,
    ) -> OpenActionResult<()> {
        forget(instance);
        Ok(())
    }

    async fn did_receive_settings(
        &self,
        instance: &Instance,
        settings: &Self::Settings,
    ) -> OpenActionResult<()> {
        remember(instance, settings);
        refresh_all().await;
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Open Server action: POST /open, then fire the companion's open_pending
// keybind so the armed target gets the user gesture YapFast requires.
// ---------------------------------------------------------------------------
static OPEN_CACHE: LazyLock<dashmap::DashMap<String, OpenSettings>> =
    LazyLock::new(dashmap::DashMap::new);

fn remember_open(instance: &Instance, settings: &OpenSettings) {
    OPEN_CACHE.insert(instance.instance_id.clone(), settings.clone());
}

fn forget_open(instance: &Instance) {
    OPEN_CACHE.remove(&instance.instance_id);
}

/// Shared press flow for the Open Server / Open DM keys: POST /open, then
/// fire the companion's `open_pending` keybind so the armed target gets the
/// user gesture YapFast requires.
async fn press_open(
    instance: &Instance,
    settings: &OpenSettings,
    nothing_title: &str,
) -> OpenActionResult<()> {
    remember_open(instance, settings);
    if settings.token.trim().is_empty() {
        let _ = instance
            .set_title(Some("Set token".to_string()), None)
            .await;
        instance.show_alert().await?;
        return Ok(());
    }
    if let Err(e) = settings.open_target() {
        let _ = instance
            .set_title(Some(nothing_title.to_string()), None)
            .await;
        eprintln!("deck open: {e}");
        instance.show_alert().await?;
        return Ok(());
    }
    match post_open(settings).await {
        Ok(r) if r.opened => {
            let _ = instance.set_title(Some(settings.key_label()), None).await;
            Ok(())
        }
        Ok(r) if r.armed => {
            // The target is armed; the keybind press is the gesture.
            let _ = instance.set_title(Some("Opening…".to_string()), None).await;
            if emit_open_keybind().await {
                Ok(())
            } else {
                eprintln!("deck open: no key tool (wtype/ydotool/xdotool); press {OPEN_KEYBIND} in YapFast");
                let _ = instance
                    .set_title(Some(format!("Press {OPEN_KEYBIND}")), None)
                    .await;
                instance.show_alert().await?;
                Ok(())
            }
        }
        Ok(r) => {
            eprintln!(
                "deck open refused: {}",
                r.error.as_deref().unwrap_or("unknown")
            );
            instance.show_alert().await?;
            Ok(())
        }
        Err(e) => {
            eprintln!("deck open: {e}");
            instance.show_alert().await?;
            Ok(())
        }
    }
}

struct OpenServerAction;
#[async_trait]
impl Action for OpenServerAction {
    const UUID: ActionUuid = OPEN_UUID;
    type Settings = OpenSettings;

    async fn key_up(&self, instance: &Instance, settings: &Self::Settings) -> OpenActionResult<()> {
        press_open(instance, settings, "Pick server").await
    }

    async fn will_appear(
        &self,
        instance: &Instance,
        settings: &Self::Settings,
    ) -> OpenActionResult<()> {
        remember_open(instance, settings);
        let _ = instance.set_title(Some(settings.key_label()), None).await;
        paint_server_icon(instance, key_image(settings)).await;
        Ok(())
    }

    async fn will_disappear(
        &self,
        instance: &Instance,
        _s: &Self::Settings,
    ) -> OpenActionResult<()> {
        forget_open(instance);
        Ok(())
    }

    async fn did_receive_settings(
        &self,
        instance: &Instance,
        settings: &Self::Settings,
    ) -> OpenActionResult<()> {
        remember_open(instance, settings);
        let _ = instance.set_title(Some(settings.key_label()), None).await;
        paint_server_icon(instance, key_image(settings)).await;
        Ok(())
    }
}

struct OpenDmAction;
#[async_trait]
impl Action for OpenDmAction {
    const UUID: ActionUuid = OPEN_DM_UUID;
    type Settings = OpenSettings;

    async fn key_up(&self, instance: &Instance, settings: &Self::Settings) -> OpenActionResult<()> {
        press_open(instance, settings, "Pick DM").await
    }

    async fn will_appear(
        &self,
        instance: &Instance,
        settings: &Self::Settings,
    ) -> OpenActionResult<()> {
        remember_open(instance, settings);
        let _ = instance.set_title(Some(settings.key_label()), None).await;
        paint_server_icon(instance, key_image(settings)).await;
        Ok(())
    }

    async fn will_disappear(
        &self,
        instance: &Instance,
        _s: &Self::Settings,
    ) -> OpenActionResult<()> {
        forget_open(instance);
        Ok(())
    }

    async fn did_receive_settings(
        &self,
        instance: &Instance,
        settings: &Self::Settings,
    ) -> OpenActionResult<()> {
        remember_open(instance, settings);
        let _ = instance.set_title(Some(settings.key_label()), None).await;
        paint_server_icon(instance, key_image(settings)).await;
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Entry point
// ---------------------------------------------------------------------------
#[tokio::main]
async fn main() -> OpenActionResult<()> {
    eprintln!("oyapfast: YapFast mute/deafen bridge starting");

    register_action(MuteAction).await;
    register_action(DeafenAction).await;
    register_action(OpenServerAction).await;
    register_action(OpenDmAction).await;

    tokio::spawn(poll_loop());

    run(std::env::args().collect()).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base_url_trims_host() {
        let s = DeckSettings {
            host: " 127.0.0.1 ".to_string(),
            port: 17843,
            ..Default::default()
        };
        assert_eq!(s.base_url(), "http://127.0.0.1:17843");
    }

    #[test]
    fn poll_interval_is_clamped() {
        let s = DeckSettings {
            poll_ms: 50,
            ..Default::default()
        };
        assert_eq!(s.poll_interval(), Duration::from_millis(500));
        let s = DeckSettings {
            poll_ms: 99_000,
            ..Default::default()
        };
        assert_eq!(s.poll_interval(), Duration::from_millis(10_000));
    }

    #[test]
    fn titles_cover_all_states() {
        let no_call = BridgeState::default();
        assert_eq!(mute_title(&no_call), "No call");
        assert_eq!(deafen_title(&no_call), "No call");
        let muted = BridgeState {
            in_call: true,
            muted: true,
            ..Default::default()
        };
        assert_eq!(mute_title(&muted), "Muted");
        let deaf = BridgeState {
            in_call: true,
            deafened: true,
            ..Default::default()
        };
        assert_eq!(deafen_title(&deaf), "Deafened");
        let live = BridgeState {
            in_call: true,
            ..Default::default()
        };
        assert_eq!(mute_title(&live), "Mic on");
        assert_eq!(deafen_title(&live), "Sound on");
    }

    #[test]
    fn image_magic_sniffs_formats() {
        assert_eq!(
            sniff_image_mime(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0x00]),
            Some("image/png")
        );
        assert_eq!(
            sniff_image_mime(&[0xFF, 0xD8, 0xFF, 0x00]),
            Some("image/jpeg")
        );
        assert_eq!(sniff_image_mime(b"GIF89a123"), Some("image/gif"));
        let mut webp = b"RIFF....WEBP".to_vec();
        webp[4..8].copy_from_slice(&[1, 2, 3, 4]);
        assert_eq!(sniff_image_mime(&webp), Some("image/webp"));
        assert_eq!(sniff_image_mime(b"not an image"), None);
        assert_eq!(sniff_image_mime(&[]), None);
        let uri = image_data_uri("image/png", &[1, 2, 3]);
        assert!(uri.starts_with("data:image/png;base64,"));
    }

    #[test]
    fn custom_icon_wins_over_server_icon() {
        let mut s = OpenSettings::default();
        assert_eq!(key_image(&s), "");
        s.server_icon = "https://x/s.png".to_string();
        assert_eq!(key_image(&s), "https://x/s.png");
        s.custom_icon = "https://x/c.png".to_string();
        assert_eq!(key_image(&s), "https://x/c.png");
    }

    #[test]
    fn open_target_prefers_full_room() {
        let s = OpenSettings {
            room: "discord:1:2".to_string(),
            server_id: "9".to_string(),
            ..Default::default()
        };
        assert_eq!(
            s.open_target().unwrap(),
            serde_json::json!({ "room": "discord:1:2" })
        );
        let s = OpenSettings {
            server_id: "9".to_string(),
            ..Default::default()
        };
        assert_eq!(
            s.open_target().unwrap(),
            serde_json::json!({ "server": "9" })
        );
        assert!(OpenSettings::default().open_target().is_err());
    }

    #[test]
    fn open_key_label_names_the_server() {
        let s = OpenSettings {
            server_name: "Friends".to_string(),
            ..Default::default()
        };
        assert_eq!(s.key_label(), "Friends");
        let s = OpenSettings {
            server_id: "123".to_string(),
            ..Default::default()
        };
        assert_eq!(s.key_label(), "Server 123");
        let s = OpenSettings {
            server_id: "@me".to_string(),
            ..Default::default()
        };
        assert_eq!(s.key_label(), "DM");
        assert_eq!(OpenSettings::default().key_label(), "Pick target");
    }
}
