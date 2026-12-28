use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use directories::ProjectDirs;
use reqwest::blocking::Client;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::model::{PlaybackStatus, PlayerSnapshot, TrackInfo, TransportCmd};

pub const REDIRECT_URI: &str = "http://127.0.0.1:43821/callback";
const SCOPES: &str = "user-read-playback-state user-modify-playback-state user-read-currently-playing";

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SpotifyConfig {
    #[serde(default)]
    pub client_id: String,
    #[serde(default)]
    pub access_token: String,
    #[serde(default)]
    pub refresh_token: String,
    #[serde(default)]
    pub expires_at_unix: u64,
}

impl SpotifyConfig {
    pub fn is_connected(&self) -> bool {
        !self.client_id.trim().is_empty() && !self.refresh_token.trim().is_empty()
    }
}

pub fn config_path() -> Option<PathBuf> {
    let dirs = ProjectDirs::from("xyz", "constella", "constella")?;
    Some(dirs.config_dir().join("spotify.json"))
}

pub fn config_mtime() -> Option<SystemTime> {
    let p = config_path()?;
    std::fs::metadata(p).ok()?.modified().ok()
}

pub fn load_config() -> SpotifyConfig {
    let Some(p) = config_path() else {
        return SpotifyConfig::default();
    };
    let Ok(raw) = std::fs::read_to_string(p) else {
        return SpotifyConfig::default();
    };
    serde_json::from_str(&raw).unwrap_or_default()
}

pub fn save_config(cfg: &SpotifyConfig) -> Result<(), String> {
    let p = config_path().ok_or_else(|| "Could not resolve config directory".to_string())?;
    if let Some(parent) = p.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("mkdir failed: {e}"))?;
    }
    let json = serde_json::to_string_pretty(cfg).map_err(|e| format!("serialize failed: {e}"))?;
    let tmp = p.with_extension("json.tmp");
    std::fs::write(&tmp, json).map_err(|e| format!("write failed: {e}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
    }
    std::fs::rename(&tmp, &p).map_err(|e| format!("rename failed: {e}"))?;
    Ok(())
}

pub fn disconnect_clear_tokens() -> Result<(), String> {
    let mut cfg = load_config();
    cfg.access_token.clear();
    cfg.refresh_token.clear();
    cfg.expires_at_unix = 0;
    save_config(&cfg)
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn random_bytes(len: usize) -> Vec<u8> {
    let mut buf = vec![0u8; len];
    #[cfg(unix)]
    if let Ok(mut f) = std::fs::File::open("/dev/urandom") {
        if f.read_exact(&mut buf).is_ok() {
            return buf;
        }
    }
    let seed = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(1);
    let pid = std::process::id() as u64;
    let addr = buf.as_ptr() as usize as u64;
    let mono = Instant::now();
    for (i, b) in buf.iter_mut().enumerate() {
        let mut h = Sha256::new();
        h.update(seed.to_le_bytes());
        h.update(pid.to_le_bytes());
        h.update(addr.to_le_bytes());
        h.update((mono.elapsed().as_nanos() as u64).to_le_bytes());
        h.update((i as u64).to_le_bytes());
        *b = h.finalize()[0];
    }
    buf
}

pub fn open_url(url: &str) {
    #[cfg(target_os = "linux")]
    let _ = std::process::Command::new("xdg-open").arg(url).spawn();
    #[cfg(target_os = "macos")]
    let _ = std::process::Command::new("open").arg(url).spawn();
    #[cfg(target_os = "windows")]
    let _ = std::process::Command::new("rundll32")
        .args(["url.dll,FileProtocolHandler", url])
        .spawn();
}

pub fn open_folder(dir: &std::path::Path) {
    #[cfg(target_os = "linux")]
    let _ = std::process::Command::new("xdg-open").arg(dir).spawn();
    #[cfg(target_os = "macos")]
    let _ = std::process::Command::new("open").arg(dir).spawn();
    #[cfg(target_os = "windows")]
    let _ = std::process::Command::new("explorer").arg(dir).spawn();
}

fn b64url_nopad(input: &[u8]) -> String {
    const TBL: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::with_capacity((input.len() * 4 + 2) / 3);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TBL[((n >> 18) & 63) as usize] as char);
        out.push(TBL[((n >> 12) & 63) as usize] as char);
        if chunk.len() > 1 {
            out.push(TBL[((n >> 6) & 63) as usize] as char);
        }
        if chunk.len() > 2 {
            out.push(TBL[(n & 63) as usize] as char);
        }
    }
    out
}

fn url_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(b as char),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

fn url_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
                if let Ok(v) = u8::from_str_radix(hex, 16) {
                    out.push(v);
                    i += 3;
                    continue;
                }
            }
        } else if bytes[i] == b'+' {
            out.push(b' ');
            i += 1;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).to_string()
}

fn parse_query_param(query: &str, key: &str) -> Option<String> {
    for pair in query.split('&') {
        if let Some((k, v)) = pair.split_once('=') {
            if k == key {
                return Some(url_decode(v));
            }
        }
    }
    None
}

#[derive(Debug, Deserialize)]
struct TokenResp {
    access_token: String,
    #[serde(default)]
    refresh_token: Option<String>,
    #[serde(default)]
    expires_in: u64,
}

pub fn start_oauth_pkce(client_id: String) -> Result<SpotifyConfig, String> {
    let cid = client_id.trim().to_string();
    if cid.is_empty() {
        return Err("Enter your Spotify Developer Client ID first".into());
    }

    let verifier = b64url_nopad(&random_bytes(48));
    let state = b64url_nopad(&random_bytes(24));
    let mut hasher = Sha256::new();
    hasher.update(verifier.as_bytes());
    let challenge = b64url_nopad(&hasher.finalize());

    let listener = TcpListener::bind("127.0.0.1:43821")
        .map_err(|e| format!("Could not bind callback port 43821: {e}"))?;
    listener
        .set_nonblocking(true)
        .map_err(|e| format!("set_nonblocking failed: {e}"))?;

    let auth_url = format!(
        "https://accounts.spotify.com/authorize?client_id={}&response_type=code&redirect_uri={}&code_challenge_method=S256&code_challenge={}&state={}&scope={}",
        url_encode(&cid),
        url_encode(REDIRECT_URI),
        url_encode(&challenge),
        url_encode(&state),
        url_encode(SCOPES),
    );

    open_url(&auth_url);

    let deadline = Instant::now() + Duration::from_secs(180);
    let mut code_opt: Option<String> = None;
    let mut err_opt: Option<String> = None;

    while Instant::now() < deadline {
        match listener.accept() {
            Ok((mut stream, _)) => {
                let mut buf = [0u8; 4096];
                let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
                let n = stream.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let first_line = req.lines().next().unwrap_or("");
                let target = first_line.split_whitespace().nth(1).unwrap_or("");
                if let Some((_, q)) = target.split_once('?') {
                    if let Some(e) = parse_query_param(q, "error") {
                        err_opt = Some(format!("Spotify auth cancelled/denied: {e}"));
                    } else if parse_query_param(q, "state").as_deref() != Some(state.as_str()) {
                        err_opt = Some("OAuth state mismatch — please try again".into());
                    } else {
                        code_opt = parse_query_param(q, "code");
                    }
                }
                let (status, msg) = if code_opt.is_some() {
                    ("200 OK", "Connected to Constella. You can close this tab.")
                } else {
                    ("400 Bad Request", "Authorization failed. Return to Constella and try again.")
                };
                let html = format!(
                    "<!doctype html><html><body style='background:#0b0b0f;color:#fff;font-family:sans-serif;display:grid;place-items:center;height:100vh;margin:0'><div><h2>{msg}</h2></div></body></html>"
                );
                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{html}",
                    html.len()
                );
                let _ = stream.write_all(resp.as_bytes());
                let _ = stream.flush();
                break;
            }
            Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(120));
            }
            Err(e) => return Err(format!("Callback accept error: {e}")),
        }
    }

    if let Some(e) = err_opt {
        return Err(e);
    }
    let code = code_opt.ok_or_else(|| "Timed out waiting for Spotify callback".to_string())?;

    let client = Client::builder()
        .timeout(Duration::from_secs(10))
        .build()
        .map_err(|e| format!("HTTP client error: {e}"))?;
    let resp = client
        .post("https://accounts.spotify.com/api/token")
        .form(&[
            ("client_id", cid.as_str()),
            ("grant_type", "authorization_code"),
            ("code", code.as_str()),
            ("redirect_uri", REDIRECT_URI),
            ("code_verifier", verifier.as_str()),
        ])
        .send()
        .map_err(|e| format!("Token exchange failed: {e}"))?;

    if !resp.status().is_success() {
        return Err(format!("Spotify token exchange returned HTTP {}", resp.status().as_u16()));
    }
    let tok: TokenResp = resp.json().map_err(|e| format!("Invalid token response: {e}"))?;
    let cfg = SpotifyConfig {
        client_id: cid,
        access_token: tok.access_token,
        refresh_token: tok.refresh_token.unwrap_or_default(),
        expires_at_unix: unix_now().saturating_add(tok.expires_in.max(300)),
    };
    save_config(&cfg)?;
    Ok(cfg)
}

fn ensure_valid_token(client: &Client, cfg: &mut SpotifyConfig) -> Option<String> {
    if !cfg.is_connected() {
        return None;
    }
    if !cfg.access_token.is_empty() && cfg.expires_at_unix > unix_now().saturating_add(60) {
        return Some(cfg.access_token.clone());
    }
    let resp = client
        .post("https://accounts.spotify.com/api/token")
        .form(&[
            ("client_id", cfg.client_id.as_str()),
            ("grant_type", "refresh_token"),
            ("refresh_token", cfg.refresh_token.as_str()),
        ])
        .send()
        .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let tok: TokenResp = resp.json().ok()?;
    cfg.access_token = tok.access_token;
    if let Some(rt) = tok.refresh_token {
        if !rt.is_empty() {
            cfg.refresh_token = rt;
        }
    }
    cfg.expires_at_unix = unix_now().saturating_add(tok.expires_in.max(300));
    let _ = save_config(cfg);
    Some(cfg.access_token.clone())
}

#[derive(Debug, Deserialize)]
struct SpotifyPlayerResp {
    #[serde(default)]
    is_playing: bool,
    #[serde(default)]
    progress_ms: Option<u64>,
    #[serde(default)]
    shuffle_state: Option<bool>,
    #[serde(default)]
    repeat_state: Option<String>,
    #[serde(default)]
    device: Option<SpotifyDevice>,
    #[serde(default)]
    item: Option<SpotifyItem>,
}

#[derive(Debug, Deserialize)]
struct SpotifyDevice {
    #[serde(default)]
    name: String,
    #[serde(default)]
    volume_percent: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct SpotifyItem {
    #[serde(default)]
    id: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    duration_ms: u64,
    #[serde(default)]
    uri: String,
    #[serde(default)]
    artists: Vec<SpotifyArtist>,
    #[serde(default)]
    album: Option<SpotifyAlbum>,
    #[serde(default)]
    external_urls: Option<SpotifyExtUrls>,
}

#[derive(Debug, Deserialize)]
struct SpotifyArtist {
    #[serde(default)]
    name: String,
}

#[derive(Debug, Deserialize)]
struct SpotifyAlbum {
    #[serde(default)]
    name: String,
    #[serde(default)]
    images: Vec<SpotifyImage>,
}

#[derive(Debug, Deserialize)]
struct SpotifyImage {
    #[serde(default)]
    url: String,
}

#[derive(Debug, Deserialize)]
struct SpotifyExtUrls {
    #[serde(default)]
    spotify: String,
}

pub fn poll_playback(
    cfg: &mut SpotifyConfig,
    start_instant: Instant,
) -> Option<PlayerSnapshot> {
    let client = Client::builder().timeout(Duration::from_secs(5)).build().ok()?;
    let token = ensure_valid_token(&client, cfg)?;
    let resp = client
        .get("https://api.spotify.com/v1/me/player")
        .bearer_auth(&token)
        .send()
        .ok()?;
    if resp.status().as_u16() == 204 || !resp.status().is_success() {
        return None;
    }
    let body: SpotifyPlayerResp = resp.json().ok()?;
    let item = body.item?;
    if item.name.trim().is_empty() {
        return None;
    }
    let artist = item
        .artists
        .iter()
        .map(|a| a.name.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    let album = item.album.as_ref().map(|a| a.name.clone()).unwrap_or_default();
    let art_url = item
        .album
        .as_ref()
        .and_then(|a| a.images.first())
        .map(|i| i.url.clone())
        .unwrap_or_default();
    let track_url = item
        .external_urls
        .as_ref()
        .map(|u| u.spotify.clone())
        .filter(|s| !s.is_empty())
        .unwrap_or(item.uri);
    let device_name = body.device.as_ref().map(|d| d.name.clone()).unwrap_or_default();
    let volume = body
        .device
        .as_ref()
        .and_then(|d| d.volume_percent)
        .map(|v| (v as f64 / 100.0).clamp(0.0, 1.0));
    let loop_status = match body.repeat_state.as_deref().unwrap_or("off") {
        "track" => "Track".to_string(),
        "context" => "Playlist".to_string(),
        _ => "None".to_string(),
    };

    Some(PlayerSnapshot {
        available_players: Vec::new(),
        track: Some(TrackInfo {
            player_bus: "spotify-connect".into(),
            player_name: "Spotify Connect".into(),
            player_identity: "Spotify".into(),
            track_url,
            track_id: item.id,
            title: item.name,
            artist,
            album,
            art_url,
            duration_ms: item.duration_ms,
        }),
        status: if body.is_playing {
            PlaybackStatus::Playing
        } else {
            PlaybackStatus::Paused
        },
        position_ms: body.progress_ms.unwrap_or(0),
        sampled_at_sec: start_instant.elapsed().as_secs_f64(),
        can_seek: true,
        audio_latency_ms: 0,
        link_label: if device_name.is_empty() {
            "Spotify Connect".into()
        } else {
            format!("Spotify Connect · {device_name}")
        },
        device_name,
        shuffle: body.shuffle_state,
        loop_status,
        volume,
        via_connect: true,
    })
}

pub fn send_cmd(
    cfg: &mut SpotifyConfig,
    cmd: &TransportCmd,
    is_playing: bool,
    cur_shuffle: Option<bool>,
    cur_loop: &str,
) {
    let Ok(client) = Client::builder().timeout(Duration::from_secs(5)).build() else {
        return;
    };
    let Some(token) = ensure_valid_token(&client, cfg) else {
        return;
    };
    let base = "https://api.spotify.com/v1/me/player";
    let _ = match cmd {
        TransportCmd::PlayPause => {
            let path = if is_playing { "pause" } else { "play" };
            client.put(format!("{base}/{path}")).bearer_auth(&token).send()
        }
        TransportCmd::Next => client.post(format!("{base}/next")).bearer_auth(&token).send(),
        TransportCmd::Previous => client.post(format!("{base}/previous")).bearer_auth(&token).send(),
        TransportCmd::SeekToMs(ms) => client
            .put(format!("{base}/seek"))
            .query(&[("position_ms", ms.to_string())])
            .bearer_auth(&token)
            .send(),
        TransportCmd::ToggleShuffle => {
            let next = !cur_shuffle.unwrap_or(false);
            client
                .put(format!("{base}/shuffle"))
                .query(&[("state", if next { "true" } else { "false" })])
                .bearer_auth(&token)
                .send()
        }
        TransportCmd::CycleLoop => {
            let next = match cur_loop {
                "None" => "context",
                "Playlist" => "track",
                _ => "off",
            };
            client
                .put(format!("{base}/repeat"))
                .query(&[("state", next)])
                .bearer_auth(&token)
                .send()
        }
        TransportCmd::SetVolume(vol) => {
            let pct = (vol.clamp(0.0, 1.0) * 100.0).round() as u64;
            client
                .put(format!("{base}/volume"))
                .query(&[("volume_percent", pct.to_string())])
                .bearer_auth(&token)
                .send()
        }
        TransportCmd::SelectPlayer(_) | TransportCmd::FocusOrLaunchSpotify => return,
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn b64url_and_query_roundtrip() {
        assert_eq!(b64url_nopad(b"hello?world"), "aGVsbG8_d29ybGQ");
        assert_eq!(
            parse_query_param("code=abc%2Bdef&state=xyz", "code").as_deref(),
            Some("abc+def")
        );
        assert_eq!(parse_query_param("code=abc&state=xyz", "state").as_deref(), Some("xyz"));
    }
}
