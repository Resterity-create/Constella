//! Cross-platform playback backend (Windows / macOS) using the official Spotify Web API (Connect).
//! Exposes the same `MprisHandle` API as the Linux MPRIS2 backend in `mpris.rs`.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use tokio::sync::mpsc;

use crate::model::{PlaybackStatus, PlayerSnapshot, TransportCmd};
use crate::spotify_api;

pub struct MprisHandle {
    pub snapshot: Arc<Mutex<PlayerSnapshot>>,
    pub cmd_tx: mpsc::UnboundedSender<TransportCmd>,
}

pub fn spawn_mpris_watcher(start_instant: Instant, _spotify_only: bool) -> MprisHandle {
    let snapshot = Arc::new(Mutex::new(PlayerSnapshot {
        link_label: "Connect Spotify in Aa settings".into(),
        ..Default::default()
    }));
    let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel::<TransportCmd>();
    let snap_bg = Arc::clone(&snapshot);

    std::thread::Builder::new()
        .name("constella-connect".into())
        .spawn(move || {
            let mut sp_cfg = spotify_api::load_config();
            let mut sp_mtime: Option<SystemTime> = spotify_api::config_mtime();
            let mut last_cfg_check = start_instant.elapsed().as_secs_f64();
            let mut last_poll = -10.0f64;
            let mut was_playing = false;
            let mut cur_shuffle: Option<bool> = None;
            let mut cur_loop = String::new();

            loop {
                while let Ok(cmd) = cmd_rx.try_recv() {
                    match cmd {
                        TransportCmd::FocusOrLaunchSpotify => {
                            spotify_api::open_url("spotify:");
                        }
                        TransportCmd::SelectPlayer(_) => {}
                        other => {
                            if sp_cfg.is_connected() {
                                spotify_api::send_cmd(
                                    &mut sp_cfg,
                                    &other,
                                    was_playing,
                                    cur_shuffle,
                                    &cur_loop,
                                );
                                sp_mtime = spotify_api::config_mtime();
                                last_poll = -10.0;
                            }
                        }
                    }
                }

                let now = start_instant.elapsed().as_secs_f64();
                if now - last_cfg_check >= 3.0 {
                    last_cfg_check = now;
                    let mt = spotify_api::config_mtime();
                    if mt != sp_mtime {
                        sp_mtime = mt;
                        sp_cfg = spotify_api::load_config();
                        last_poll = -10.0;
                    }
                }

                if sp_cfg.is_connected() {
                    if now - last_poll >= 1.2 {
                        last_poll = now;
                        if let Some(snap) = spotify_api::poll_playback(&mut sp_cfg, start_instant) {
                            was_playing = snap.status == PlaybackStatus::Playing;
                            cur_shuffle = snap.shuffle;
                            cur_loop = snap.loop_status.clone();
                            sp_mtime = spotify_api::config_mtime();
                            if let Ok(mut g) = snap_bg.lock() {
                                *g = snap;
                            }
                        } else {
                            was_playing = false;
                            if let Ok(mut g) = snap_bg.lock() {
                                g.status = PlaybackStatus::Stopped;
                                g.link_label = "Spotify Connect · idle".into();
                            }
                        }
                    }
                } else if let Ok(mut g) = snap_bg.lock() {
                    if g.track.is_some() || g.link_label.is_empty() {
                        *g = PlayerSnapshot {
                            link_label: "Connect Spotify in Aa settings".into(),
                            ..Default::default()
                        };
                    }
                    was_playing = false;
                }

                std::thread::sleep(Duration::from_millis(80));
            }
        })
        .ok();

    MprisHandle { snapshot, cmd_tx }
}
