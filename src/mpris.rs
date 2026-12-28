use std::collections::HashMap;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use tokio::sync::mpsc;
use zbus::export::futures_core::Stream;
use zbus::proxy::SignalStream;
use zbus::zvariant::{OwnedValue, Value};
use zbus::{Connection, Proxy};

use crate::model::{PlaybackStatus, PlayerSnapshot, TrackInfo, TransportCmd};
use crate::spotify_api;

async fn next_signal<S: Stream + Unpin>(stream: &mut S) -> Option<S::Item> {
    std::future::poll_fn(|cx| Pin::new(&mut *stream).poll_next(cx)).await
}

pub struct MprisHandle {
    pub snapshot: Arc<Mutex<PlayerSnapshot>>,
    pub cmd_tx: mpsc::UnboundedSender<TransportCmd>,
}

pub fn spawn_mpris_watcher(start_instant: Instant, spotify_only: bool) -> MprisHandle {
    let snapshot = Arc::new(Mutex::new(PlayerSnapshot::default()));
    let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel::<TransportCmd>();
    let snap_bg = Arc::clone(&snapshot);

    std::thread::Builder::new()
        .name("constella-mpris".into())
        .spawn(move || {
            let rt = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(rt) => rt,
                Err(_) => return,
            };

            rt.block_on(async move {
                let conn = match Connection::session().await {
                    Ok(c) => c,
                    Err(_) => return,
                };

                let mut preferred_bus: Option<String> = None;
                let mut active_bus: Option<String> = None;
                let mut watched_bus: Option<String> = None;
                let mut prop_stream: Option<SignalStream<'static>> = None;
                let mut seek_stream: Option<SignalStream<'static>> = None;
                let mut identity_cache: HashMap<String, String> = HashMap::new();
                let mut was_playing = false;
                let mut last_sample_ms: u64 = 0;
                let mut last_sample_sec: f64 = 0.0;
                let mut last_track_id = String::new();
                let mut cur_shuffle: Option<bool> = None;
                let mut cur_loop = String::new();
                let mut cur_via_connect = false;
                let mut sleep_dur = Duration::from_millis(850);
                let mut audio_latency_ms: u64 = detect_audio_latency_ms();
                let mut last_latency_check_sec: f64 = start_instant.elapsed().as_secs_f64();

                // Hot-loaded official Spotify Connect config (never polled unless connected).
                let mut sp_cfg = spotify_api::load_config();
                let mut sp_mtime: Option<SystemTime> = spotify_api::config_mtime();
                let mut last_sp_cfg_check: f64 = last_latency_check_sec;
                let mut last_sp_poll: f64 = -10.0;
                let mut cached_connect_snap: Option<PlayerSnapshot> = None;

                let mut refresh_now = true;

                loop {
                    if !refresh_now {
                        tokio::select! {
                            Some(cmd) = cmd_rx.recv() => {
                                match cmd {
                                    TransportCmd::SelectPlayer(bus) => {
                                        preferred_bus = bus;
                                    }
                                    TransportCmd::FocusOrLaunchSpotify => {
                                        focus_or_launch_spotify();
                                    }
                                    other => {
                                        if cur_via_connect && sp_cfg.is_connected() {
                                            let mut cfg_copy = sp_cfg.clone();
                                            let loop_copy = cur_loop.clone();
                                            let playing_copy = was_playing;
                                            let shuf_copy = cur_shuffle;
                                            let res = tokio::task::spawn_blocking(move || {
                                                spotify_api::send_cmd(&mut cfg_copy, &other, playing_copy, shuf_copy, &loop_copy);
                                                cfg_copy
                                            }).await;
                                            if let Ok(updated) = res {
                                                sp_cfg = updated;
                                                sp_mtime = spotify_api::config_mtime();
                                            }
                                            last_sp_poll = -10.0;
                                        } else if let Some(ref bus) = active_bus {
                                            dispatch_mpris_cmd(&conn, bus, &other, cur_shuffle, &cur_loop).await;
                                        }
                                    }
                                }
                            }
                            sig = async {
                                if let Some(ref mut s) = prop_stream {
                                    next_signal(s).await
                                } else {
                                    std::future::pending().await
                                }
                            } => {
                                if sig.is_none() {
                                    prop_stream = None;
                                    watched_bus = None;
                                }
                            }
                            sig = async {
                                if let Some(ref mut s) = seek_stream {
                                    next_signal(s).await
                                } else {
                                    std::future::pending().await
                                }
                            } => {
                                if sig.is_none() {
                                    seek_stream = None;
                                    watched_bus = None;
                                }
                            }
                            _ = tokio::time::sleep(sleep_dur) => {}
                        }
                    }
                    refresh_now = false;

                    let now_tick = start_instant.elapsed().as_secs_f64();
                    if now_tick - last_latency_check_sec >= 6.0 {
                        last_latency_check_sec = now_tick;
                        audio_latency_ms = detect_audio_latency_ms();
                    }
                    if now_tick - last_sp_cfg_check >= 4.0 {
                        last_sp_cfg_check = now_tick;
                        let mt = spotify_api::config_mtime();
                        if mt != sp_mtime {
                            sp_mtime = mt;
                            sp_cfg = spotify_api::load_config();
                            cached_connect_snap = None;
                            last_sp_poll = -10.0;
                        }
                    }

                    let mut snap = poll_players(&conn, preferred_bus.as_deref(), spotify_only, &mut identity_cache, start_instant).await;
                    let mpris_bus_now = snap.track.as_ref().map(|t| t.player_bus.clone());
                    let mpris_playing = snap.track.is_some() && snap.status == PlaybackStatus::Playing;
                    let mpris_has_track = snap.track.is_some();

                    // Re-attach D-Bus PropertiesChanged / Seeked signal streams whenever the active MPRIS bus changes.
                    if mpris_bus_now != watched_bus {
                        watched_bus = mpris_bus_now.clone();
                        prop_stream = None;
                        seek_stream = None;
                        if let Some(ref bus) = watched_bus {
                            if let Ok(props_proxy) = Proxy::new(
                                &conn,
                                bus.clone(),
                                "/org/mpris/MediaPlayer2",
                                "org.freedesktop.DBus.Properties",
                            )
                            .await
                            {
                                prop_stream = props_proxy
                                    .receive_signal_with_args("PropertiesChanged", &[(0, "org.mpris.MediaPlayer2.Player")])
                                    .await
                                    .ok();
                            }
                            if let Ok(player_proxy) = Proxy::new(
                                &conn,
                                bus.clone(),
                                "/org/mpris/MediaPlayer2",
                                "org.mpris.MediaPlayer2.Player",
                            )
                            .await
                            {
                                seek_stream = player_proxy.receive_signal("Seeked").await.ok();
                            }
                        }
                    }

                    // Fall back to official Spotify Web API (Connect) when local MPRIS has no active Spotify playback.
                    if sp_cfg.is_connected() && !mpris_playing && (!mpris_has_track || preferred_bus.as_deref() == Some("spotify-connect")) {
                        if now_tick - last_sp_poll >= 1.5 {
                            last_sp_poll = now_tick;
                            let mut cfg_copy = sp_cfg.clone();
                            let polled = tokio::task::spawn_blocking(move || {
                                let res = spotify_api::poll_playback(&mut cfg_copy, start_instant);
                                (cfg_copy, res)
                            })
                            .await;
                            if let Ok((updated_cfg, res)) = polled {
                                sp_cfg = updated_cfg;
                                sp_mtime = spotify_api::config_mtime();
                                cached_connect_snap = res;
                            }
                        }
                        if let Some(ref cs) = cached_connect_snap {
                            let avail = snap.available_players;
                            snap = cs.clone();
                            snap.available_players = avail;
                            snap.audio_latency_ms = 0;
                        }
                    } else if mpris_has_track {
                        snap.audio_latency_ms = audio_latency_ms;
                        snap.link_label = if prop_stream.is_some() {
                            format!("{} · MPRIS live signals", snap.track.as_ref().map(|t| t.player_name.as_str()).unwrap_or("Player"))
                        } else {
                            format!("{} · MPRIS poll", snap.track.as_ref().map(|t| t.player_name.as_str()).unwrap_or("Player"))
                        };
                    }

                    active_bus = if snap.via_connect {
                        None
                    } else {
                        snap.track.as_ref().map(|t| t.player_bus.clone())
                    };
                    cur_via_connect = snap.via_connect;
                    cur_shuffle = snap.shuffle;
                    cur_loop = snap.loop_status.clone();

                    let cur_id = snap.track.as_ref().map(|t| t.track_id.clone()).unwrap_or_default();
                    let now_sec = snap.sampled_at_sec;
                    // Native Spotify MPRIS Position is sub-ms accurate; smooth only jittery non-Spotify players.
                    let is_native_spotify = snap
                        .track
                        .as_ref()
                        .is_some_and(|t| t.player_bus.to_lowercase().contains("spotify"));
                    if !is_native_spotify
                        && !snap.via_connect
                        && snap.status == PlaybackStatus::Playing
                        && was_playing
                        && cur_id == last_track_id
                    {
                        let predicted = last_sample_ms.saturating_add(((now_sec - last_sample_sec).max(0.0) * 1000.0) as u64);
                        let drift = (snap.position_ms as i64 - predicted as i64).abs();
                        if drift < 45 {
                            snap.position_ms = predicted;
                        }
                    }
                    last_sample_ms = snap.position_ms;
                    last_sample_sec = now_sec;
                    last_track_id = cur_id;
                    was_playing = snap.status == PlaybackStatus::Playing;
                    sleep_dur = if was_playing {
                        if prop_stream.is_some() {
                            Duration::from_millis(350)
                        } else {
                            Duration::from_millis(120)
                        }
                    } else if sp_cfg.is_connected() {
                        Duration::from_millis(1500)
                    } else {
                        Duration::from_millis(900)
                    };
                    if let Ok(mut g) = snap_bg.lock() {
                        *g = snap;
                    }
                }
            });
        })
        .ok();

    MprisHandle { snapshot, cmd_tx }
}

async fn dispatch_mpris_cmd(
    conn: &Connection,
    bus: &str,
    cmd: &TransportCmd,
    cur_shuffle: Option<bool>,
    cur_loop: &str,
) {
    match cmd {
        TransportCmd::PlayPause => call_method(conn, bus, "PlayPause").await,
        TransportCmd::Next => call_method(conn, bus, "Next").await,
        TransportCmd::Previous => call_method(conn, bus, "Previous").await,
        TransportCmd::SeekToMs(ms) => seek_to(conn, bus, *ms).await,
        TransportCmd::ToggleShuffle => {
            if let Ok(proxy) = Proxy::new(
                conn,
                bus,
                "/org/mpris/MediaPlayer2",
                "org.mpris.MediaPlayer2.Player",
            )
            .await
            {
                let next = !cur_shuffle.unwrap_or(false);
                let _: Result<(), _> = proxy.set_property("Shuffle", next).await;
            }
        }
        TransportCmd::CycleLoop => {
            if let Ok(proxy) = Proxy::new(
                conn,
                bus,
                "/org/mpris/MediaPlayer2",
                "org.mpris.MediaPlayer2.Player",
            )
            .await
            {
                let next = match cur_loop {
                    "None" => "Playlist",
                    "Playlist" => "Track",
                    _ => "None",
                };
                let _: Result<(), _> = proxy.set_property("LoopStatus", next).await;
            }
        }
        TransportCmd::SetVolume(vol) => {
            if let Ok(proxy) = Proxy::new(
                conn,
                bus,
                "/org/mpris/MediaPlayer2",
                "org.mpris.MediaPlayer2.Player",
            )
            .await
            {
                let _: Result<(), _> = proxy.set_property("Volume", vol.clamp(0.0, 1.0)).await;
            }
        }
        TransportCmd::SelectPlayer(_) | TransportCmd::FocusOrLaunchSpotify => {}
    }
}

fn focus_or_launch_spotify() {
    if let Ok(out) = std::process::Command::new("niri")
        .args(["msg", "-j", "windows"])
        .output()
    {
        if out.status.success() {
            if let Ok(windows) = serde_json::from_slice::<Vec<serde_json::Value>>(&out.stdout) {
                if let Some(id) = windows.iter().find_map(|w| {
                    let app_id = w.get("app_id").and_then(|v| v.as_str()).unwrap_or("");
                    if app_id.to_lowercase().contains("spotify") {
                        w.get("id").and_then(|v| v.as_u64())
                    } else {
                        None
                    }
                }) {
                    let _ = std::process::Command::new("niri")
                        .args(["msg", "action", "focus-window", "--id", &id.to_string()])
                        .spawn();
                    return;
                }
            }
        }
    }
    let _ = std::process::Command::new("spotify")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
}

async fn call_method(conn: &Connection, bus: &str, method: &str) {
    if let Ok(proxy) = Proxy::new(
        conn,
        bus,
        "/org/mpris/MediaPlayer2",
        "org.mpris.MediaPlayer2.Player",
    )
    .await
    {
        let _: Result<(), _> = proxy.call(method, &()).await;
    }
}

async fn seek_to(conn: &Connection, bus: &str, target_ms: u64) {
    let Ok(proxy) = Proxy::new(
        conn,
        bus,
        "/org/mpris/MediaPlayer2",
        "org.mpris.MediaPlayer2.Player",
    )
    .await
    else {
        return;
    };
    let meta: HashMap<String, OwnedValue> = match proxy.get_property("Metadata").await {
        Ok(m) => m,
        Err(_) => return,
    };
    let track_path = meta
        .get("mpris:trackid")
        .and_then(|v| match &**v {
            Value::ObjectPath(p) => Some(p.clone()),
            Value::Str(s) => zbus::zvariant::ObjectPath::try_from(s.as_str()).ok(),
            _ => None,
        });
    if let Some(path) = track_path {
        let pos_us = (target_ms as i64) * 1000;
        let _: Result<(), _> = proxy.call("SetPosition", &(path, pos_us)).await;
    }
}

fn friendly_player_name(bus: &str) -> String {
    let short = bus
        .strip_prefix("org.mpris.MediaPlayer2.")
        .unwrap_or(bus)
        .split('.')
        .next()
        .unwrap_or(bus);
    match short.to_lowercase().as_str() {
        "spotify" => "Spotify".into(),
        "chromium" | "opera" | "opera-gx" => "Browser".into(),
        "vlc" => "VLC".into(),
        "mpv" => "mpv".into(),
        other => {
            let mut chars = other.chars();
            match chars.next() {
                Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
                None => "Player".into(),
            }
        }
    }
}

async fn poll_players(
    conn: &Connection,
    preferred: Option<&str>,
    spotify_only: bool,
    identity_cache: &mut HashMap<String, String>,
    start_instant: Instant,
) -> PlayerSnapshot {
    let dbus_proxy = match Proxy::new(
        conn,
        "org.freedesktop.DBus",
        "/org/freedesktop/DBus",
        "org.freedesktop.DBus",
    )
    .await
    {
        Ok(p) => p,
        Err(_) => return PlayerSnapshot::default(),
    };

    let names: Vec<String> = dbus_proxy.call("ListNames", &()).await.unwrap_or_default();
    let mpris_buses: Vec<String> = names
        .into_iter()
        .filter(|n| n.starts_with("org.mpris.MediaPlayer2."))
        .collect();

    if mpris_buses.is_empty() {
        return PlayerSnapshot::default();
    }

    let mut available = Vec::with_capacity(mpris_buses.len());
    let mut best_playing: Option<PlayerSnapshot> = None;
    let mut best_paused: Option<PlayerSnapshot> = None;
    let mut preferred_snap: Option<PlayerSnapshot> = None;

    for bus in mpris_buses {
        let identity = if let Some(cached) = identity_cache.get(&bus) {
            cached.clone()
        } else if let Ok(root_proxy) = Proxy::new(
            conn,
            bus.as_str(),
            "/org/mpris/MediaPlayer2",
            "org.mpris.MediaPlayer2",
        )
        .await
        {
            let id: String = root_proxy.get_property("Identity").await.unwrap_or_default();
            identity_cache.insert(bus.clone(), id.clone());
            id
        } else {
            continue;
        };

        let Ok(proxy) = Proxy::new(
            conn,
            bus.as_str(),
            "/org/mpris/MediaPlayer2",
            "org.mpris.MediaPlayer2.Player",
        )
        .await
        else {
            continue;
        };

        let status_str: String = proxy.get_property("PlaybackStatus").await.unwrap_or_default();
        let status = match status_str.as_str() {
            "Playing" => PlaybackStatus::Playing,
            "Paused" => PlaybackStatus::Paused,
            _ => PlaybackStatus::Stopped,
        };

        let meta: HashMap<String, OwnedValue> = proxy.get_property("Metadata").await.unwrap_or_default();
        let title = get_str(&meta, "xesam:title");
        let track_url = get_str(&meta, "xesam:url");
        let art_url = get_str(&meta, "mpris:artUrl");

        let pname = friendly_player_name(&bus);
        let track = TrackInfo {
            player_bus: bus.clone(),
            player_name: pname.clone(),
            player_identity: identity,
            track_url,
            track_id: get_str(&meta, "mpris:trackid"),
            title: title.clone(),
            artist: get_artists(&meta),
            album: get_str(&meta, "xesam:album"),
            art_url,
            duration_ms: (get_i64_or_u64(&meta, "mpris:length").max(0) / 1000) as u64,
        };

        if spotify_only && !track.is_spotify() {
            continue;
        }
        available.push((bus.clone(), pname, status));

        if title.is_empty() && status == PlaybackStatus::Stopped {
            continue;
        }
        let pos_us: i64 = proxy.get_property("Position").await.unwrap_or(0);
        let can_seek: bool = proxy.get_property("CanSeek").await.unwrap_or(false);
        let shuffle: Option<bool> = proxy.get_property("Shuffle").await.ok();
        let loop_status: String = proxy.get_property("LoopStatus").await.unwrap_or_default();
        let volume: Option<f64> = proxy.get_property("Volume").await.ok().map(|v: f64| v.clamp(0.0, 1.0));

        let snap = PlayerSnapshot {
            available_players: Vec::new(),
            track: Some(track),
            status,
            position_ms: (pos_us.max(0) / 1000) as u64,
            sampled_at_sec: start_instant.elapsed().as_secs_f64(),
            can_seek,
            audio_latency_ms: 0,
            link_label: String::new(),
            device_name: "This PC".into(),
            shuffle,
            loop_status,
            volume,
            via_connect: false,
        };

        if preferred.is_some_and(|p| p == bus) {
            preferred_snap = Some(snap);
        } else if status == PlaybackStatus::Playing {
            let is_spotify_desktop = bus.to_lowercase().contains("spotify");
            if best_playing.is_none() || is_spotify_desktop {
                best_playing = Some(snap);
            }
        } else if status == PlaybackStatus::Paused && best_paused.is_none() {
            best_paused = Some(snap);
        }
    }

    let mut chosen = preferred_snap
        .or(best_playing)
        .or(best_paused)
        .unwrap_or_default();
    chosen.available_players = available;
    chosen
}

fn get_str(meta: &HashMap<String, OwnedValue>, key: &str) -> String {
    let Some(val) = meta.get(key) else {
        return String::new();
    };
    match &**val {
        Value::Str(s) => s.as_str().to_string(),
        Value::ObjectPath(p) => p.as_str().to_string(),
        _ => String::new(),
    }
}

fn get_artists(meta: &HashMap<String, OwnedValue>) -> String {
    let Some(val) = meta.get("xesam:artist") else {
        return String::new();
    };
    match &**val {
        Value::Array(arr) => arr
            .iter()
            .filter_map(|v| match v {
                Value::Str(s) => Some(s.as_str().to_string()),
                _ => None,
            })
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join(", "),
        Value::Str(s) => s.as_str().to_string(),
        _ => String::new(),
    }
}

fn get_i64_or_u64(meta: &HashMap<String, OwnedValue>, key: &str) -> i64 {
    let Some(val) = meta.get(key) else {
        return 0;
    };
    match &**val {
        Value::I64(v) => *v,
        Value::U64(v) => *v as i64,
        Value::I32(v) => *v as i64,
        Value::U32(v) => *v as i64,
        _ => 0,
    }
}

/// Detects Bluetooth A2DP output sinks (`bluez_output.*`) via `pactl` so lyrics wait for wireless audio delay.
fn detect_audio_latency_ms() -> u64 {
    let Ok(out) = std::process::Command::new("pactl")
        .arg("get-default-sink")
        .output()
    else {
        return 0;
    };
    if !out.status.success() {
        return 0;
    }
    let sink = String::from_utf8_lossy(&out.stdout);
    if sink.trim().starts_with("bluez_output.") {
        180
    } else {
        0
    }
}
