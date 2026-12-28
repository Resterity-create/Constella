use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Instant, SystemTime};

use chrono::Local;
use eframe::egui::{
    self, Align2, Color32, ColorImage, CornerRadius, FontData, FontDefinitions, FontFamily,
    FontId, Pos2, Rect, Shape, Stroke, TextureHandle, TextureOptions, Vec2,
};

use crate::artwork::{demo_artwork, fetch_artwork};
use crate::audio::AudioMonitor;
use crate::layout::{build_constellations, ConstellationCluster};
use crate::lyrics::{
    custom_lyrics_mtime, delete_custom_lyrics, demo_lyrics, fetch_lyrics_cached, has_custom_lyrics,
    interpolate_words, local_lyrics_dir, rebalance_line_holds, save_custom_lyrics,
};
use crate::model::{
    AppSettings, ColorMode, DecodedArtwork, LyricLine, LyricTrack, LyricWord, PlaybackStatus,
    PlayerSnapshot, TimingPrecision, TrackInfo, TransportCmd,
};
use crate::mpris::{spawn_mpris_watcher, MprisHandle};
use crate::shader::{make_paint_callback, BackdropGl, BackdropUniforms};
use crate::spotify_api;

enum BgEvent {
    LyricsLoaded { key: String, lyrics: Option<LyricTrack> },
    ArtworkLoaded { art: DecodedArtwork },
    SpotifyAuthDone(Result<spotify_api::SpotifyConfig, String>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TapSyncMode {
    Line,
    Word,
}

struct TapSyncSession {
    track: TrackInfo,
    mode: TapSyncMode,
    /// Raw lyric lines (non-empty).
    lines: Vec<String>,
    /// Flattened `(line_idx, word_text)` items when `mode == TapSyncMode::Word`.
    words: Vec<(usize, String)>,
    /// Recorded timestamps in song ms (`synced_ms`) matching `lines` (Line) or `words` (Word).
    stamps_ms: Vec<u64>,
}

impl TapSyncSession {
    fn total(&self) -> usize {
        match self.mode {
            TapSyncMode::Line => self.lines.len(),
            TapSyncMode::Word => self.words.len(),
        }
    }

    fn current_label(&self) -> Option<&str> {
        let i = self.stamps_ms.len();
        match self.mode {
            TapSyncMode::Line => self.lines.get(i).map(|s| s.as_str()),
            TapSyncMode::Word => self.words.get(i).map(|(_, w)| w.as_str()),
        }
    }

    fn next_label(&self) -> Option<&str> {
        let i = self.stamps_ms.len() + 1;
        match self.mode {
            TapSyncMode::Line => self.lines.get(i).map(|s| s.as_str()),
            TapSyncMode::Word => self.words.get(i).map(|(_, w)| w.as_str()),
        }
    }

    fn context_line(&self) -> Option<&str> {
        if self.mode != TapSyncMode::Word {
            return None;
        }
        let (li, _) = self.words.get(self.stamps_ms.len())?;
        self.lines.get(*li).map(|s| s.as_str())
    }

    fn build_track(&self) -> Option<LyricTrack> {
        if self.stamps_ms.is_empty() {
            return None;
        }
        let total_dur = self.track.duration_ms.max(self.stamps_ms.last().copied().unwrap_or(0) + 2500);
        match self.mode {
            TapSyncMode::Line => {
                let n = self.stamps_ms.len().min(self.lines.len());
                let mut out = Vec::with_capacity(n);
                for i in 0..n {
                    let s = self.stamps_ms[i];
                    let next_s = self.stamps_ms.get(i + 1).copied().unwrap_or(total_dur);
                    let raw_span = next_s.saturating_sub(s).saturating_sub(60);
                    let wc = self.lines[i].split_whitespace().count().max(1) as u64;
                    let cap = (wc * 480 + 900).clamp(900, 6200);
                    let end = s + raw_span.clamp(500, cap);
                    let words = interpolate_words(&self.lines[i], s, end, true);
                    if !words.is_empty() {
                        out.push(LyricLine {
                            start_ms: s,
                            end_ms: end,
                            words,
                        });
                    }
                }
                if out.is_empty() {
                    return None;
                }
                rebalance_line_holds(&mut out);
                Some(LyricTrack {
                    source: "Custom Tap-Sync (Line)".into(),
                    precision: TimingPrecision::LineInterpolated,
                    instrumental: false,
                    lines: out,
                })
            }
            TapSyncMode::Word => {
                let n = self.stamps_ms.len().min(self.words.len());
                let mut grouped: Vec<(usize, Vec<LyricWord>)> = Vec::new();
                for i in 0..n {
                    let (li, ref txt) = self.words[i];
                    let s = self.stamps_ms[i];
                    let next_s = self.stamps_ms.get(i + 1).copied().unwrap_or(total_dur.min(s + 1800));
                    let end = next_s.max(s + 90).min(s + 4500);
                    let lw = LyricWord {
                        text: txt.clone(),
                        start_ms: s,
                        end_ms: end,
                    };
                    if let Some(last) = grouped.last_mut().filter(|g| g.0 == li) {
                        last.1.push(lw);
                    } else {
                        grouped.push((li, vec![lw]));
                    }
                }
                let out: Vec<LyricLine> = grouped
                    .into_iter()
                    .filter(|(_, ws)| !ws.is_empty())
                    .map(|(_, ws)| LyricLine {
                        start_ms: ws[0].start_ms,
                        end_ms: ws.last().unwrap().end_ms,
                        words: ws,
                    })
                    .collect();
                if out.is_empty() {
                    return None;
                }
                Some(LyricTrack {
                    source: "Custom Tap-Sync (Word)".into(),
                    precision: TimingPrecision::Word,
                    instrumental: false,
                    lines: out,
                })
            }
        }
    }
}

pub struct ConstellaApp {
    start_instant: Instant,
    last_frame_sec: f64,
    last_settings_reload: f64,
    mpris: MprisHandle,
    audio: Option<AudioMonitor>,
    gl_backdrop: Option<Arc<Mutex<BackdropGl>>>,
    wallpaper_mode: bool,

    bg_tx: Sender<BgEvent>,
    bg_rx: Receiver<BgEvent>,

    settings: AppSettings,
    show_settings: bool,
    force_card: bool,
    is_fullscreen: bool,
    demo_mode: bool,

    // Active track state
    active_key: String,
    active_track: Option<TrackInfo>,
    active_art_url: String,
    current_lyrics: Option<LyricTrack>,
    custom_lyrics_mtime: Option<SystemTime>,
    lyrics_loading: bool,
    clusters: Vec<ConstellationCluster>,
    prev_cluster: Option<(ConstellationCluster, f64)>,
    last_cluster_idx: Option<usize>,

    // Official Spotify Connect (OAuth PKCE) & Tap-Sync UI state
    spotify_client_id: String,
    spotify_connected: bool,
    spotify_auth_busy: bool,
    spotify_auth_status: String,
    tap_sync: Option<TapSyncSession>,
    tap_show_paste: bool,
    tap_paste_text: String,

    // Artwork state
    current_art: Option<Arc<DecodedArtwork>>,
    art_tex: Option<TextureHandle>,
    art_tex_url: String,
    pending_gl_art: Option<Arc<DecodedArtwork>>,
    smooth_mood: [f32; 3],

    // Spring-animated crosshair reticle (in normalized [0..1] viewport space)
    reticle_pos: [f32; 2],
    reticle_vel: [f32; 2],
    reticle_alpha: f32,
    active_word_pop: f32,
    cluster_enter: f32,
    cluster_started_at: f64,
    last_word_key: (usize, usize),

    // Card fade & idle HUD state
    card_blend: f32,
    last_mouse_pos: Option<Pos2>,
    last_mouse_move_sec: f64,
    vinyl_angle: f32,
    selected_player_bus: Option<String>,
    toast: Option<(String, f64)>,

    // Demo playback clock
    demo_playing: bool,
    demo_pos_ms: u64,
    demo_art: Arc<DecodedArtwork>,
    demo_clusters: Vec<ConstellationCluster>,

    // Sub-millisecond phase-locked playback clock (eliminates integer ms / MPRIS sample micro-jitter)
    smooth_clock_ms: f64,
    smooth_clock_key: String,
    smooth_clock_init: bool,
}

impl ConstellaApp {
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        let gl_backdrop = cc
            .gl
            .as_ref()
            .map(|gl| Arc::new(Mutex::new(BackdropGl::new(gl))));
        let mut app = Self::build_inner(&cc.egui_ctx, false, false);
        app.gl_backdrop = gl_backdrop;
        app
    }

    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub fn new_headless(egui_ctx: &egui::Context, spotify_only: bool) -> Self {
        Self::build_inner(egui_ctx, spotify_only, true)
    }

    fn build_inner(egui_ctx: &egui::Context, spotify_only: bool, wallpaper_mode: bool) -> Self {
        install_fonts(egui_ctx);

        let start_instant = Instant::now();
        let mpris = spawn_mpris_watcher(start_instant, spotify_only);
        let audio = if wallpaper_mode {
            None
        } else {
            Some(AudioMonitor::start())
        };

        let (bg_tx, bg_rx) = mpsc::channel();
        let settings = load_settings();
        let sp_cfg = spotify_api::load_config();
        let spotify_connected = sp_cfg.is_connected();
        let spotify_client_id = sp_cfg.client_id;

        let demo_art = Arc::new(demo_artwork());
        let demo_lyr = demo_lyrics();
        let demo_clusters = build_constellations("demo::midnight", &demo_lyr);

        let mut app = Self {
            start_instant,
            last_frame_sec: 0.0,
            last_settings_reload: 0.0,
            mpris,
            audio,
            gl_backdrop: None,
            wallpaper_mode,
            bg_tx,
            bg_rx,
            settings,
            show_settings: false,
            force_card: false,
            is_fullscreen: false,
            demo_mode: false,
            active_key: String::new(),
            active_track: None,
            active_art_url: String::new(),
            current_lyrics: None,
            custom_lyrics_mtime: None,
            lyrics_loading: false,
            clusters: Vec::new(),
            prev_cluster: None,
            last_cluster_idx: None,
            spotify_client_id,
            spotify_connected,
            spotify_auth_busy: false,
            spotify_auth_status: String::new(),
            tap_sync: None,
            tap_show_paste: false,
            tap_paste_text: String::new(),
            current_art: None,
            art_tex: None,
            art_tex_url: String::new(),
            pending_gl_art: None,
            smooth_mood: [0.64, 0.04, 0.07],
            reticle_pos: [0.5, 0.54],
            reticle_vel: [0.0, 0.0],
            reticle_alpha: 0.0,
            active_word_pop: 1.0,
            cluster_enter: 1.0,
            cluster_started_at: -10.0,
            last_word_key: (usize::MAX, usize::MAX),
            card_blend: 1.0,
            last_mouse_pos: None,
            last_mouse_move_sec: 0.0,
            vinyl_angle: 0.0,
            selected_player_bus: None,
            toast: None,
            demo_playing: true,
            demo_pos_ms: 4_200,
            demo_art,
            demo_clusters,
            smooth_clock_ms: 0.0,
            smooth_clock_key: String::new(),
            smooth_clock_init: false,
        };
        app.pending_gl_art = Some(Arc::clone(&app.demo_art));
        app
    }

    pub fn elapsed_sec(&self) -> f64 {
        self.start_instant.elapsed().as_secs_f64()
    }

    pub fn poll_background(&mut self, ctx: &egui::Context) {
        let now = self.elapsed_sec();
        if now - self.last_settings_reload > 1.2 {
            self.last_settings_reload = now;
            self.settings = load_settings();
            if let Some(ref tr) = self.active_track.clone() {
                let mt = custom_lyrics_mtime(tr);
                if mt != self.custom_lyrics_mtime {
                    self.custom_lyrics_mtime = mt;
                    let key = tr.cache_key();
                    let track_clone = tr.clone();
                    let tx = self.bg_tx.clone();
                    std::thread::Builder::new()
                        .name("constella-lyrics-reload".into())
                        .spawn(move || {
                            let lyrics = fetch_lyrics_cached(&track_clone);
                            let _ = tx.send(BgEvent::LyricsLoaded { key, lyrics });
                        })
                        .ok();
                }
            }
        }
        self.drain_bg(ctx);
        let snap = self.mpris.snapshot.lock().map(|g| g.clone()).unwrap_or_default();
        let playing = self.demo_mode
            || (snap.status == PlaybackStatus::Playing
                && snap.track.as_ref().is_some_and(|t| !self.wallpaper_mode || t.is_spotify()));

        // Pre-fetch lyrics & album art as soon as Spotify starts playing so the home screen is instant.
        if !self.demo_mode {
            if let Some(ref tr) = snap.track {
                if !self.wallpaper_mode || tr.is_spotify() {
                    self.request_track_assets(tr);
                }
            }
        }

        // Keep `cava` alive only while audio is actually playing (0% audio monitor overhead when idle).
        if playing && self.settings.audio_reactive {
            if self.audio.is_none() {
                self.audio = Some(AudioMonitor::start());
            }
        } else if self.wallpaper_mode && self.audio.is_some() {
            self.audio = None;
        }
    }

    pub fn is_active_for_wallpaper(&self) -> bool {
        if self.demo_mode {
            return true;
        }
        let Ok(g) = self.mpris.snapshot.lock() else {
            return false;
        };
        g.status == PlaybackStatus::Playing && g.track.as_ref().is_some_and(TrackInfo::is_spotify)
    }

    pub fn render_wallpaper_overlay(
        &mut self,
        ctx: &egui::Context,
        global_alpha: f32,
    ) -> (BackdropUniforms, Option<Arc<DecodedArtwork>>) {
        let now = self.elapsed_sec();
        let dt = (now - self.last_frame_sec).clamp(0.001, 0.08) as f32;
        self.last_frame_sec = now;

        let snap: PlayerSnapshot = self.mpris.snapshot.lock().map(|g| g.clone()).unwrap_or_default();
        let (title, artist, duration_ms, pos_ms, status, _can_seek, using_demo) =
            self.resolve_playback(ctx, &snap, now, dt);
        let raw_synced_f64 = (if using_demo {
            pos_ms as f64
        } else {
            let delta_ms = if status == PlaybackStatus::Playing {
                (now - snap.sampled_at_sec).max(0.0) * 1000.0
            } else {
                0.0
            };
            let live = snap.position_ms as f64 + delta_ms;
            if duration_ms > 0 { live.min(duration_ms as f64) } else { live }
        } - snap.audio_latency_ms as f64 + self.settings.lyric_offset_ms as f64)
            .max(0.0);
        let clock_key = if using_demo { "demo" } else { self.active_key.as_str() }.to_string();
        let synced_ms_f64 = self.advance_smooth_clock(&clock_key, raw_synced_f64, status, dt);
        let synced_ms = synced_ms_f64.round() as u64;
        let (bass, beat) = self.sample_audio(now, status);
        let is_unsynced_plain = !using_demo
            && self
                .current_lyrics
                .as_ref()
                .is_some_and(|l| l.precision == TimingPrecision::Plain);

        let (active_lookup, active_cluster_owned, cluster_is_empty, in_break) = {
            let active_clusters = if using_demo {
                &self.demo_clusters
            } else {
                &self.clusters
            };
            let lookup = if is_unsynced_plain {
                None
            } else {
                find_active_cluster_and_word(active_clusters, synced_ms)
            };
            let owned = lookup.and_then(|(ci, _)| active_clusters.get(ci).cloned());
            let is_empty = active_clusters.is_empty() || is_unsynced_plain;
            let brk = is_instrumental_break(active_clusters, synced_ms);
            (lookup, owned, is_empty, brk)
        };
        let has_active_lyrics = !cluster_is_empty && active_lookup.is_some();
        let active_slide = active_lookup
            .zip(active_cluster_owned.as_ref())
            .and_then(|((_, wi), cl)| compute_active_slide(cl, wi, synced_ms_f64));

        let show_card_target = self.force_card
            || status != PlaybackStatus::Playing
            || cluster_is_empty
            || in_break;
        let card_rate = (dt * 4.2).min(1.0);
        self.card_blend += ((if show_card_target { 1.0 } else { 0.0 }) - self.card_blend) * card_rate;
        let lyrics_alpha = (1.0 - self.card_blend).clamp(0.0, 1.0);

        self.advance_stage_motion(active_lookup, &active_cluster_owned, active_slide, using_demo, now, dt, has_active_lyrics, lyrics_alpha, status);

        let rect = ctx.screen_rect();
        let pending = self.pending_gl_art.take();
        let uniforms = BackdropUniforms {
            time: now as f32,
            resolution: [rect.width(), rect.height()],
            focus_uv: self.reticle_pos,
            focus_strength: self.reticle_alpha,
            mood_rgb: self.smooth_mood,
            color_mode: self.settings.color_mode,
            blur_amount: self.settings.blur_amount,
            border_glow: self.settings.border_glow,
            bass,
            beat,
            show_border: true,
            lyrics_mode: lyrics_alpha > 0.35,
            global_alpha,
        };

        egui::CentralPanel::default()
            .frame(egui::Frame::NONE)
            .show(ctx, |ui| {
                let painter = ui.painter_at(rect);

                if self.settings.show_clock {
                    paint_clock(&painter, rect, global_alpha, 26.0);
                }

                let mut clear_prev = false;
                if let Some((ref prev, died_at)) = self.prev_cluster {
                    let age = (now - died_at) as f32;
                    const FADE_SEC: f32 = 0.16;
                    if age < FADE_SEC {
                        let t = (age / FADE_SEC).clamp(0.0, 1.0);
                        // Text & lines evaporate rapidly (0.09s) while faint stars linger to 0.16s — zero messy overlap!
                        let text_t = (age / 0.09).clamp(0.0, 1.0);
                        let star_fade = (1.0 - t).powi(2) * lyrics_alpha * global_alpha;
                        let text_fade = (1.0 - text_t).powi(2) * lyrics_alpha * global_alpha;
                        paint_constellation_cluster_ex(
                            &painter,
                            rect,
                            prev,
                            prev.nodes.len(),
                            text_fade,
                            star_fade,
                            now as f32,
                            beat,
                            self.settings.show_constellation_links,
                            self.settings.word_scale,
                            0.0,
                            10.0,
                            -6.0 * t,
                            1.0,
                            None,
                        );
                    } else {
                        clear_prev = true;
                    }
                }
                if clear_prev {
                    self.prev_cluster = None;
                }

                if let (Some((_, w_idx)), Some(ref cluster)) = (active_lookup, &active_cluster_owned) {
                    // Curtain delay is baked into `cluster_started_at` so clearing `prev_cluster` never jumps `cluster_age`.
                    let cluster_age = (now - self.cluster_started_at) as f32;
                    let enter_ease = cubic_ease_out((cluster_age / 0.16).clamp(0.0, 1.0));
                    let focus_scale = 1.0 + 0.36 * (1.0 - cubic_ease_out((cluster_age / 0.22).clamp(0.0, 1.0)));
                    let cur_alpha = lyrics_alpha * global_alpha;
                    if cur_alpha > 0.01 && cluster_age >= 0.0 {
                        let pop_ease = cubic_ease_out(self.active_word_pop);
                        paint_constellation_cluster_ex(
                            &painter,
                            rect,
                            cluster,
                            w_idx,
                            cur_alpha,
                            cur_alpha,
                            now as f32,
                            beat,
                            self.settings.show_constellation_links,
                            self.settings.word_scale,
                            pop_ease,
                            cluster_age,
                            0.0,
                            1.0,
                            active_slide,
                        );
                        paint_crosshair_reticle(
                            &painter,
                            rect,
                            self.reticle_pos,
                            self.reticle_alpha * global_alpha * enter_ease,
                            now as f32,
                            beat,
                            focus_scale,
                            active_slide.map(|s| s.speed).unwrap_or(0.0),
                        );
                    }
                }

                if self.card_blend * global_alpha > 0.02 {
                    self.paint_player_card(
                        ui,
                        &painter,
                        rect,
                        &title,
                        &artist,
                        duration_ms,
                        pos_ms,
                        status,
                        false,
                        self.card_blend * global_alpha,
                        using_demo,
                    );
                }
            });

        (uniforms, pending)
    }

    fn resolve_playback(
        &mut self,
        ctx: &egui::Context,
        snap: &PlayerSnapshot,
        now: f64,
        dt: f32,
    ) -> (String, String, u64, u64, PlaybackStatus, bool, bool) {
        if self.demo_mode {
            if self.demo_playing {
                self.demo_pos_ms = (self.demo_pos_ms + (dt * 1000.0) as u64) % 44_000;
            }
            self.upload_art_texture(ctx, &Arc::clone(&self.demo_art));
            self.pending_gl_art = Some(Arc::clone(&self.demo_art));
            (
                "Midnight Signals".to_string(),
                "Constella Demo".to_string(),
                44_000u64,
                self.demo_pos_ms,
                if self.demo_playing {
                    PlaybackStatus::Playing
                } else {
                    PlaybackStatus::Paused
                },
                false,
                true,
            )
        } else if let Some(ref tr) = snap.track {
            self.request_track_assets(tr);
            let live_ms = if snap.status == PlaybackStatus::Playing {
                let delta = ((now - snap.sampled_at_sec).max(0.0) * 1000.0) as u64;
                snap.position_ms.saturating_add(delta)
            } else {
                snap.position_ms
            };
            let clamped_ms = if tr.duration_ms > 0 {
                live_ms.min(tr.duration_ms)
            } else {
                live_ms
            };
            (
                tr.title.clone(),
                if tr.artist.is_empty() {
                    tr.player_name.clone()
                } else {
                    tr.artist.clone()
                },
                tr.duration_ms,
                clamped_ms,
                snap.status,
                snap.can_seek,
                false,
            )
        } else {
            self.pending_gl_art = Some(Arc::clone(&self.demo_art));
            (
                "Nothing Playing".to_string(),
                "Play Spotify or press D for demo".to_string(),
                0u64,
                0u64,
                PlaybackStatus::Stopped,
                false,
                false,
            )
        }
    }

    fn advance_smooth_clock(&mut self, key: &str, raw_ms: f64, status: PlaybackStatus, dt: f32) -> f64 {
        if !self.smooth_clock_init || self.smooth_clock_key != key || status != PlaybackStatus::Playing {
            self.smooth_clock_ms = raw_ms;
            self.smooth_clock_key = key.to_string();
            self.smooth_clock_init = true;
            return raw_ms;
        }
        self.smooth_clock_ms += dt as f64 * 1000.0;
        let err = raw_ms - self.smooth_clock_ms;
        if err.abs() >= 90.0 {
            self.smooth_clock_ms = raw_ms;
        } else {
            self.smooth_clock_ms += err * (dt as f64 * 6.5).min(0.45);
        }
        self.smooth_clock_ms.max(0.0)
    }

    fn sample_audio(&self, now: f64, status: PlaybackStatus) -> (f32, f32) {
        let raw_audio = if self.settings.audio_reactive {
            self.audio.as_ref().map(AudioMonitor::sample).unwrap_or_default()
        } else {
            Default::default()
        };
        if raw_audio.active {
            (raw_audio.bass, raw_audio.beat)
        } else if status == PlaybackStatus::Playing {
            let t = now as f32;
            (0.18 + 0.08 * (t * 2.1).sin(), 0.0)
        } else {
            (0.05, 0.0)
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn advance_stage_motion(
        &mut self,
        active_lookup: Option<(usize, usize)>,
        active_cluster_owned: &Option<ConstellationCluster>,
        active_slide: Option<SlideState>,
        using_demo: bool,
        now: f64,
        dt: f32,
        has_active_lyrics: bool,
        lyrics_alpha: f32,
        status: PlaybackStatus,
    ) {
        let mut snapped_new_cluster = false;
        let active_clusters_ref = if using_demo {
            &self.demo_clusters
        } else {
            &self.clusters
        };
        if let Some((c_idx, w_idx)) = active_lookup {
            if self.last_cluster_idx != Some(c_idx) {
                if let Some(prev_i) = self.last_cluster_idx {
                    if let Some(prev) = active_clusters_ref.get(prev_i) {
                        self.prev_cluster = Some((prev.clone(), now));
                    }
                }
                self.last_cluster_idx = Some(c_idx);
                self.cluster_enter = 0.0;
                // Bake the curtain delay into `cluster_started_at` only while old text is still fading (< 0.09s)
                // so `cluster_age` increases monotonically with zero 1-frame jump when `prev_cluster` clears.
                let curtain = if self.prev_cluster.as_ref().is_some_and(|(_, d)| now - d < 0.09) {
                    0.055
                } else {
                    0.0
                };
                self.cluster_started_at = now + curtain;
                snapped_new_cluster = true;
            }
            if self.last_word_key != (c_idx, w_idx) {
                self.last_word_key = (c_idx, w_idx);
                self.active_word_pop = 0.0;
            }
        } else if let Some(prev_i) = self.last_cluster_idx.take() {
            // Smoothly dissolve the last cluster when entering a gap instead of vanishing in 1 frame!
            if let Some(prev) = active_clusters_ref.get(prev_i) {
                self.prev_cluster = Some((prev.clone(), now));
            }
        }
        self.cluster_enter = (self.cluster_enter + dt * 4.2).min(1.0);
        self.active_word_pop = (self.active_word_pop + dt * 7.2).min(1.0);

        let target_reticle = if let Some(s) = active_slide {
            s.curr_norm
        } else if let (Some((_, w_idx)), Some(ref cl)) = (active_lookup, active_cluster_owned) {
            let n = &cl.nodes[w_idx];
            [n.nx, n.ny]
        } else {
            self.reticle_pos
        };
        if active_slide.is_some() || snapped_new_cluster {
            // Lock reticle directly onto the timeline-synced star slide (zero drift from beam tip or spotlight).
            self.reticle_pos = target_reticle;
            self.reticle_vel = [0.0, 0.0];
        } else {
            // Critically damped optical spring: snaps cleanly in ~100 ms, zero lag, zero bounce.
            let stiffness = 380.0f32;
            let damping = 36.0f32;
            for ax in 0..2 {
                let disp = target_reticle[ax] - self.reticle_pos[ax];
                let acc = disp * stiffness - self.reticle_vel[ax] * damping;
                self.reticle_vel[ax] += acc * dt;
                self.reticle_pos[ax] += self.reticle_vel[ax] * dt;
            }
        }
        let target_ret_alpha = if has_active_lyrics { lyrics_alpha } else { 0.0 };
        self.reticle_alpha += (target_ret_alpha - self.reticle_alpha) * (dt * 9.0).min(1.0);

        let target_mood = if using_demo {
            self.demo_art.mood_rgb
        } else if let Some(ref art) = self.current_art {
            art.mood_rgb
        } else {
            [0.48, 0.04, 0.07]
        };
        for c in 0..3 {
            self.smooth_mood[c] += (target_mood[c] - self.smooth_mood[c]) * (dt * 2.5).min(1.0);
        }

        if status == PlaybackStatus::Playing {
            self.vinyl_angle = (self.vinyl_angle + dt * 1.15) % std::f32::consts::TAU;
        }
    }

    pub fn enable_demo(&mut self) {
        self.demo_mode = true;
        self.demo_playing = true;
        self.demo_pos_ms = 5_200;
    }

    fn show_toast(&mut self, msg: impl Into<String>, now: f64) {
        self.toast = Some((msg.into(), now + 2.0));
    }

    fn drain_bg(&mut self, ctx: &egui::Context) {
        while let Ok(ev) = self.bg_rx.try_recv() {
            match ev {
                BgEvent::LyricsLoaded { key, lyrics } => {
                    if key == self.active_key {
                        self.lyrics_loading = false;
                        self.clusters = lyrics
                            .as_ref()
                            .map(|l| build_constellations(&key, l))
                            .unwrap_or_default();
                        self.current_lyrics = lyrics;
                        self.last_cluster_idx = None;
                        self.prev_cluster = None;
                    }
                }
                BgEvent::ArtworkLoaded { art } => {
                    if art.art_url == self.active_art_url && !self.demo_mode {
                        let arc = Arc::new(art);
                        self.upload_art_texture(ctx, &arc);
                        self.pending_gl_art = Some(Arc::clone(&arc));
                        self.current_art = Some(arc);
                    }
                }
                BgEvent::SpotifyAuthDone(res) => {
                    self.spotify_auth_busy = false;
                    let now = self.elapsed_sec();
                    match res {
                        Ok(cfg) => {
                            self.spotify_connected = cfg.is_connected();
                            self.spotify_client_id = cfg.client_id;
                            self.spotify_auth_status = "Connected to Spotify!".into();
                            self.show_toast("Spotify Connected", now);
                        }
                        Err(e) => {
                            self.spotify_auth_status = e.clone();
                            self.show_toast("Spotify Auth Failed", now);
                        }
                    }
                }
            }
        }
    }

    fn upload_art_texture(&mut self, ctx: &egui::Context, art: &Arc<DecodedArtwork>) {
        if self.art_tex_url == art.art_url {
            return;
        }
        let img = ColorImage::from_rgba_unmultiplied(
            [art.crisp_w as usize, art.crisp_h as usize],
            &art.crisp_rgba,
        );
        self.art_tex = Some(ctx.load_texture("album_art", img, TextureOptions::LINEAR));
        self.art_tex_url = art.art_url.clone();
    }

    fn request_track_assets(&mut self, track: &TrackInfo) {
        let key = track.cache_key();
        if key != self.active_key {
            self.active_key = key.clone();
            self.active_track = Some(track.clone());
            self.custom_lyrics_mtime = custom_lyrics_mtime(track);
            self.current_lyrics = None;
            self.clusters.clear();
            self.prev_cluster = None;
            self.last_cluster_idx = None;
            self.lyrics_loading = true;
            self.tap_sync = None;

            let tx = self.bg_tx.clone();
            let track_clone = track.clone();
            std::thread::Builder::new()
                .name("constella-lyrics".into())
                .spawn(move || {
                    let lyrics = fetch_lyrics_cached(&track_clone);
                    let _ = tx.send(BgEvent::LyricsLoaded { key, lyrics });
                })
                .ok();
        }

        if track.art_url != self.active_art_url {
            self.active_art_url = track.art_url.clone();
            if !track.art_url.is_empty() {
                let tx = self.bg_tx.clone();
                let url = track.art_url.clone();
                std::thread::Builder::new()
                    .name("constella-art".into())
                    .spawn(move || {
                        if let Some(art) = fetch_artwork(&url) {
                            let _ = tx.send(BgEvent::ArtworkLoaded { art });
                        }
                    })
                    .ok();
            } else {
                self.current_art = None;
                self.art_tex = None;
                self.art_tex_url.clear();
            }
        }
    }

    fn handle_shortcuts(&mut self, ctx: &egui::Context, now: f64, synced_ms: u64) {
        if ctx.wants_keyboard_input() {
            return;
        }
        // When Tap-Sync is active, Space stamps the current target line/word, Backspace undoes, Esc cancels.
        if self.tap_sync.is_some() {
            let (tap_now, undo, cancel) = ctx.input(|i| {
                (
                    i.key_pressed(egui::Key::Space),
                    i.key_pressed(egui::Key::Backspace),
                    i.key_pressed(egui::Key::Escape),
                )
            });
            if cancel {
                self.tap_sync = None;
                self.show_toast("Tap-Sync Cancelled", now);
            } else if undo {
                if let Some(ref mut s) = self.tap_sync {
                    s.stamps_ms.pop();
                }
            } else if tap_now {
                self.record_tap_sync(synced_ms, now);
            }
            return;
        }
        let mut toggle_fs = false;
        ctx.input(|i| {
            if i.key_pressed(egui::Key::F) || i.key_pressed(egui::Key::F11) {
                toggle_fs = true;
            }
            if i.key_pressed(egui::Key::Escape) {
                if self.show_settings {
                    self.show_settings = false;
                } else if self.is_fullscreen {
                    toggle_fs = true;
                }
            }
            if i.key_pressed(egui::Key::Space) {
                if self.demo_mode {
                    self.demo_playing = !self.demo_playing;
                } else {
                    let _ = self.mpris.cmd_tx.send(TransportCmd::PlayPause);
                }
            }
            if i.key_pressed(egui::Key::ArrowRight) && !self.demo_mode {
                let _ = self.mpris.cmd_tx.send(TransportCmd::Next);
            }
            if i.key_pressed(egui::Key::ArrowLeft) && !self.demo_mode {
                let _ = self.mpris.cmd_tx.send(TransportCmd::Previous);
            }
            if i.key_pressed(egui::Key::C) {
                self.force_card = !self.force_card;
                self.show_toast(if self.force_card { "Player Card" } else { "Auto Lyrics" }, now);
            }
            if i.key_pressed(egui::Key::M) {
                self.settings.color_mode = self.settings.color_mode.next();
                save_settings(&self.settings);
                self.show_toast(self.settings.color_mode.label(), now);
            }
            if i.key_pressed(egui::Key::D) {
                self.demo_mode = !self.demo_mode;
                self.demo_pos_ms = 4_200;
                self.demo_playing = true;
                self.last_cluster_idx = None;
                self.prev_cluster = None;
                self.show_toast(if self.demo_mode { "Demo Mode" } else { "Live MPRIS" }, now);
            }
            if i.key_pressed(egui::Key::A) {
                self.show_settings = !self.show_settings;
            }
            if i.key_pressed(egui::Key::OpenBracket) {
                self.settings.lyric_offset_ms = (self.settings.lyric_offset_ms - 50).clamp(-5000, 5000);
                save_settings(&self.settings);
                self.show_toast(format!("Sync {:+.2}s", self.settings.lyric_offset_ms as f32 / 1000.0), now);
            }
            if i.key_pressed(egui::Key::CloseBracket) {
                self.settings.lyric_offset_ms = (self.settings.lyric_offset_ms + 50).clamp(-5000, 5000);
                save_settings(&self.settings);
                self.show_toast(format!("Sync {:+.2}s", self.settings.lyric_offset_ms as f32 / 1000.0), now);
            }
        });
        if toggle_fs {
            self.is_fullscreen = !self.is_fullscreen;
            ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(self.is_fullscreen));
        }
    }
}

impl eframe::App for ConstellaApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        let now = self.start_instant.elapsed().as_secs_f64();
        let dt = (now - self.last_frame_sec).clamp(0.001, 0.08) as f32;
        self.last_frame_sec = now;

        // Track mouse movement for subtle auto-hide.
        if let Some(pos) = ctx.input(|i| i.pointer.hover_pos()) {
            if self.last_mouse_pos.is_none_or(|p| (p - pos).length_sq() > 2.0) {
                self.last_mouse_pos = Some(pos);
                self.last_mouse_move_sec = now;
            }
        }
        let ui_active = self.show_settings || (now - self.last_mouse_move_sec) < 3.2;

        self.drain_bg(ctx);

        let snap: PlayerSnapshot = self.mpris.snapshot.lock().map(|g| g.clone()).unwrap_or_default();

        // Advance demo mode if enabled (or keep demo backdrop ready when nothing is playing).
        let (title, artist, duration_ms, pos_ms, status, can_seek, using_demo) =
            if self.demo_mode {
                if self.demo_playing {
                    self.demo_pos_ms = (self.demo_pos_ms + (dt * 1000.0) as u64) % 44_000;
                }
                self.upload_art_texture(ctx, &Arc::clone(&self.demo_art));
                self.pending_gl_art = Some(Arc::clone(&self.demo_art));
                (
                    "Midnight Signals".to_string(),
                    "Constella Demo".to_string(),
                    44_000u64,
                    self.demo_pos_ms,
                    if self.demo_playing {
                        PlaybackStatus::Playing
                    } else {
                        PlaybackStatus::Paused
                    },
                    false,
                    true,
                )
            } else if let Some(ref tr) = snap.track {
                self.request_track_assets(tr);
                let live_ms = if snap.status == PlaybackStatus::Playing {
                    let delta = ((now - snap.sampled_at_sec).max(0.0) * 1000.0) as u64;
                    snap.position_ms.saturating_add(delta)
                } else {
                    snap.position_ms
                };
                let clamped_ms = if tr.duration_ms > 0 {
                    live_ms.min(tr.duration_ms)
                } else {
                    live_ms
                };
                (
                    tr.title.clone(),
                    if tr.artist.is_empty() {
                        tr.player_name.clone()
                    } else {
                        tr.artist.clone()
                    },
                    tr.duration_ms,
                    clamped_ms,
                    snap.status,
                    snap.can_seek,
                    false,
                )
            } else {
                // Idle state: show demo atmospheric backdrop + clean standby player prompt.
                self.pending_gl_art = Some(Arc::clone(&self.demo_art));
                (
                    "Nothing Playing".to_string(),
                    "Play Spotify or press D for demo".to_string(),
                    0u64,
                    0u64,
                    PlaybackStatus::Stopped,
                    false,
                    false,
                )
            };

        let raw_synced_f64 = (if using_demo {
            pos_ms as f64
        } else {
            let delta_ms = if status == PlaybackStatus::Playing {
                (now - snap.sampled_at_sec).max(0.0) * 1000.0
            } else {
                0.0
            };
            let live = snap.position_ms as f64 + delta_ms;
            if duration_ms > 0 { live.min(duration_ms as f64) } else { live }
        } - snap.audio_latency_ms as f64 + self.settings.lyric_offset_ms as f64)
            .max(0.0);
        let clock_key = if using_demo { "demo" } else { self.active_key.as_str() }.to_string();
        let synced_ms_f64 = self.advance_smooth_clock(&clock_key, raw_synced_f64, status, dt);
        let synced_ms = synced_ms_f64.round() as u64;
        self.handle_shortcuts(ctx, now, synced_ms);

        // Sample audio monitor (graceful breathing fallback if silent / disabled).
        let (bass, beat) = self.sample_audio(now, status);
        let is_unsynced_plain = !using_demo
            && self
                .current_lyrics
                .as_ref()
                .is_some_and(|l| l.precision == TimingPrecision::Plain);

        // Determine active constellation cluster and word without holding a borrow on `self`.
        let (active_lookup, active_cluster_owned, cluster_is_empty, in_break) = {
            let active_clusters = if using_demo {
                &self.demo_clusters
            } else {
                &self.clusters
            };
            let lookup = if is_unsynced_plain {
                None
            } else {
                find_active_cluster_and_word(active_clusters, synced_ms)
            };
            let owned = lookup.and_then(|(ci, _)| active_clusters.get(ci).cloned());
            let is_empty = active_clusters.is_empty() || is_unsynced_plain;
            let brk = is_instrumental_break(active_clusters, synced_ms);
            (lookup, owned, is_empty, brk)
        };
        let has_active_lyrics = !cluster_is_empty && active_lookup.is_some();
        let active_slide = active_lookup
            .zip(active_cluster_owned.as_ref())
            .and_then(|((_, wi), cl)| compute_active_slide(cl, wi, synced_ms_f64));

        // Smooth transition into/out of intro player card.
        let show_card_target = self.force_card
            || status != PlaybackStatus::Playing
            || cluster_is_empty
            || in_break;
        let card_rate = (dt * 4.2).min(1.0);
        self.card_blend += ((if show_card_target { 1.0 } else { 0.0 }) - self.card_blend) * card_rate;
        let lyrics_alpha = (1.0 - self.card_blend).clamp(0.0, 1.0);

        // Remember outgoing cluster for crisp fade-out and snap reticle onto new cluster start.
        let mut snapped_new_cluster = false;
        let active_clusters_ref = if using_demo {
            &self.demo_clusters
        } else {
            &self.clusters
        };
        if let Some((c_idx, w_idx)) = active_lookup {
            if self.last_cluster_idx != Some(c_idx) {
                if let Some(prev_i) = self.last_cluster_idx {
                    if let Some(prev) = active_clusters_ref.get(prev_i) {
                        self.prev_cluster = Some((prev.clone(), now));
                    }
                }
                self.last_cluster_idx = Some(c_idx);
                self.cluster_enter = 0.0;
                // Bake the curtain delay into `cluster_started_at` only while old text is still fading (< 0.09s)
                // so `cluster_age` increases monotonically with zero 1-frame jump when `prev_cluster` clears.
                let curtain = if self.prev_cluster.as_ref().is_some_and(|(_, d)| now - d < 0.09) {
                    0.055
                } else {
                    0.0
                };
                self.cluster_started_at = now + curtain;
                snapped_new_cluster = true;
            }
            if self.last_word_key != (c_idx, w_idx) {
                self.last_word_key = (c_idx, w_idx);
                self.active_word_pop = 0.0;
            }
        } else if let Some(prev_i) = self.last_cluster_idx.take() {
            // Smoothly dissolve the last cluster when entering a gap instead of vanishing in 1 frame!
            if let Some(prev) = active_clusters_ref.get(prev_i) {
                self.prev_cluster = Some((prev.clone(), now));
            }
        }
        self.cluster_enter = (self.cluster_enter + dt * 4.2).min(1.0);
        self.active_word_pop = (self.active_word_pop + dt * 7.2).min(1.0);

        // Lock reticle onto the duration-scaled star slide (falls back to optical spring when idle).
        let target_reticle = if let Some(s) = active_slide {
            s.curr_norm
        } else if let (Some((_, w_idx)), Some(ref cl)) = (active_lookup, &active_cluster_owned) {
            let n = &cl.nodes[w_idx];
            [n.nx, n.ny]
        } else {
            self.reticle_pos
        };
        if active_slide.is_some() || snapped_new_cluster {
            self.reticle_pos = target_reticle;
            self.reticle_vel = [0.0, 0.0];
        } else {
            let stiffness = 380.0f32;
            let damping = 36.0f32;
            for ax in 0..2 {
                let disp = target_reticle[ax] - self.reticle_pos[ax];
                let acc = disp * stiffness - self.reticle_vel[ax] * damping;
                self.reticle_vel[ax] += acc * dt;
                self.reticle_pos[ax] += self.reticle_vel[ax] * dt;
            }
        }
        let target_ret_alpha = if has_active_lyrics { lyrics_alpha } else { 0.0 };
        self.reticle_alpha += (target_ret_alpha - self.reticle_alpha) * (dt * 9.0).min(1.0);

        // Smoothly transition extracted album mood color.
        let target_mood = if using_demo {
            self.demo_art.mood_rgb
        } else if let Some(ref art) = self.current_art {
            art.mood_rgb
        } else {
            [0.48, 0.04, 0.07]
        };
        for c in 0..3 {
            self.smooth_mood[c] += (target_mood[c] - self.smooth_mood[c]) * (dt * 2.5).min(1.0);
        }

        if status == PlaybackStatus::Playing {
            self.vinyl_angle = (self.vinyl_angle + dt * 1.15) % std::f32::consts::TAU;
        }

        // Paint fullscreen stage.
        egui::CentralPanel::default()
            .frame(egui::Frame::NONE)
            .show(ctx, |ui| {
                let rect = ui.max_rect();
                let painter = ui.painter_at(rect);
                let pending = self.pending_gl_art.take();

                // 1. OpenGL GLSL blurred drifting backdrop + crisp glowing white border.
                if let Some(ref gl_state) = self.gl_backdrop {
                    let uniforms = BackdropUniforms {
                        time: now as f32,
                        resolution: [rect.width(), rect.height()],
                        focus_uv: self.reticle_pos,
                        focus_strength: self.reticle_alpha,
                        mood_rgb: self.smooth_mood,
                        color_mode: self.settings.color_mode,
                        blur_amount: self.settings.blur_amount,
                        border_glow: self.settings.border_glow,
                        bass,
                        beat,
                        show_border: true,
                        lyrics_mode: lyrics_alpha > 0.35,
                        global_alpha: 1.0,
                    };
                    painter.add(make_paint_callback(rect, Arc::clone(gl_state), pending, uniforms));
                } else {
                    painter.rect_filled(rect, 0.0, Color32::from_rgb(35, 6, 10));
                }

                // 2. Top-center editorial serif date & clock.
                if self.settings.show_clock {
                    paint_clock(&painter, rect, 1.0, 0.0);
                }

                // 3. Outgoing constellation cluster (text clears in 0.09s, stars evaporate in 0.16s).
                let mut clear_prev = false;
                if let Some((ref prev, died_at)) = self.prev_cluster {
                    let age = (now - died_at) as f32;
                    const FADE_SEC: f32 = 0.16;
                    if age < FADE_SEC {
                        let t = (age / FADE_SEC).clamp(0.0, 1.0);
                        let text_t = (age / 0.09).clamp(0.0, 1.0);
                        let star_fade = (1.0 - t).powi(2) * lyrics_alpha;
                        let text_fade = (1.0 - text_t).powi(2) * lyrics_alpha;
                        paint_constellation_cluster_ex(
                            &painter,
                            rect,
                            prev,
                            prev.nodes.len(),
                            text_fade,
                            star_fade,
                            now as f32,
                            beat,
                            self.settings.show_constellation_links,
                            self.settings.word_scale,
                            0.0,
                            10.0,
                            -6.0 * t,
                            1.0,
                            None,
                        );
                    } else {
                        clear_prev = true;
                    }
                }
                if clear_prev {
                    self.prev_cluster = None;
                }

                // 4. Current constellation cluster (curtain delay baked into `cluster_started_at` — zero jump at 0.16s).
                if let (Some((_, w_idx)), Some(ref cluster)) = (active_lookup, &active_cluster_owned) {
                    let cluster_age = (now - self.cluster_started_at) as f32;
                    let enter_ease = cubic_ease_out((cluster_age / 0.16).clamp(0.0, 1.0));
                    let focus_scale = 1.0 + 0.36 * (1.0 - cubic_ease_out((cluster_age / 0.22).clamp(0.0, 1.0)));
                    let cur_alpha = lyrics_alpha;
                    if cur_alpha > 0.01 && cluster_age >= 0.0 {
                        let pop_ease = cubic_ease_out(self.active_word_pop);
                        paint_constellation_cluster_ex(
                            &painter,
                            rect,
                            cluster,
                            w_idx,
                            cur_alpha,
                            cur_alpha,
                            now as f32,
                            beat,
                            self.settings.show_constellation_links,
                            self.settings.word_scale,
                            pop_ease,
                            cluster_age,
                            0.0,
                            1.0,
                            active_slide,
                        );
                        paint_crosshair_reticle(
                            &painter,
                            rect,
                            self.reticle_pos,
                            self.reticle_alpha * enter_ease,
                            now as f32,
                            beat,
                            focus_scale,
                            active_slide.map(|s| s.speed).unwrap_or(0.0),
                        );
                    }
                }

                // 5. Centered album cover + frosted player capsule card (matches frame_00!).
                if self.card_blend > 0.02 {
                    self.paint_player_card(
                        ui,
                        &painter,
                        rect,
                        &title,
                        &artist,
                        duration_ms,
                        pos_ms,
                        status,
                        can_seek,
                        self.card_blend,
                        using_demo,
                    );
                }

                // 6. Subtle bottom-right mini cover thumbnail + circular Aa pill (matches video!).
                self.paint_corner_controls(ui, &painter, rect, ui_active, &snap, using_demo);

                // 7. Subtle toast message on shortcut change.
                if let Some((ref msg, until)) = self.toast {
                    if now < until {
                        let fade = ((until - now) as f32 / 0.4).min(1.0);
                        let p = Pos2::new(rect.center().x, rect.bottom() - 46.0);
                        let font = FontId::new(13.0, FontFamily::Name("inter_semibold".into()));
                        let galley = painter.layout_no_wrap(msg.clone(), font, Color32::PLACEHOLDER);
                        let pad = Vec2::new(14.0, 6.0);
                        let pill = Rect::from_center_size(p, galley.size() + pad * 2.0);
                        painter.rect_filled(
                            pill,
                            CornerRadius::same(14),
                            Color32::from_rgba_unmultiplied(12, 12, 16, (170.0 * fade) as u8),
                        );
                        painter.galley(
                            pill.center() - galley.size() * 0.5,
                            galley,
                            Color32::from_rgba_unmultiplied(255, 255, 255, (240.0 * fade) as u8),
                        );
                    }
                }
            });

        // 8. Frosted settings popover when Aa is open.
        if self.show_settings {
            self.paint_settings_popover(ctx, &snap, now);
        }

        // 9. Tap-Sync interactive recorder window (when active).
        if self.tap_sync.is_some() {
            self.paint_tap_sync_window(ctx, synced_ms, can_seek, now);
        }

        // Keep rendering silky-smooth at 60 fps while visible.
        ctx.request_repaint();
    }
}

impl ConstellaApp {
    #[allow(clippy::too_many_arguments)]
    fn paint_player_card(
        &mut self,
        ui: &mut egui::Ui,
        painter: &egui::Painter,
        rect: Rect,
        title: &str,
        artist: &str,
        duration_ms: u64,
        pos_ms: u64,
        status: PlaybackStatus,
        can_seek: bool,
        alpha: f32,
        using_demo: bool,
    ) {
        let a = |v: f32| (v * alpha).clamp(0.0, 255.0) as u8;
        let cover_size = (rect.height() * 0.29).clamp(170.0, 240.0);
        let center_x = rect.center().x;
        let cover_top = rect.center().y - cover_size * 0.70;
        let cover_rect = Rect::from_min_size(
            Pos2::new(center_x - cover_size * 0.5, cover_top),
            Vec2::splat(cover_size),
        );

        // Soft layered ambient drop shadow behind album cover.
        for i in 1..=3 {
            let expand = i as f32 * 9.0;
            painter.rect_filled(
                cover_rect.expand(expand).translate(Vec2::new(0.0, 8.0)),
                CornerRadius::same(24),
                Color32::from_rgba_unmultiplied(0, 0, 0, a(26.0 / i as f32)),
            );
        }

        // True rounded-corner album artwork (zero sharp corners poking past the rounded rim!).
        if let Some(ref tex) = self.art_tex {
            ui.put(
                cover_rect,
                egui::Image::from_texture(tex)
                    .fit_to_exact_size(Vec2::splat(cover_size))
                    .corner_radius(CornerRadius::same(18))
                    .tint(Color32::from_rgba_unmultiplied(255, 255, 255, a(255.0))),
            );
        } else {
            let tint = Color32::from_rgba_unmultiplied(
                (self.smooth_mood[0] * 255.0) as u8,
                (self.smooth_mood[1] * 255.0) as u8,
                (self.smooth_mood[2] * 255.0) as u8,
                a(210.0),
            );
            painter.rect_filled(cover_rect, CornerRadius::same(18), tint);
            draw_four_point_star(
                painter,
                cover_rect.center(),
                26.0,
                Color32::from_rgba_unmultiplied(255, 255, 255, a(190.0)),
            );
        }
        painter.rect_stroke(
            cover_rect,
            CornerRadius::same(18),
            Stroke::new(1.0_f32, Color32::from_rgba_unmultiplied(255, 255, 255, a(46.0))),
            egui::StrokeKind::Inside,
        );

        // Frosted glass capsule player bar right below the cover.
        let card_w = (cover_size * 1.24).clamp(245.0, 320.0);
        let card_h = 104.0;
        let card_rect = Rect::from_min_size(
            Pos2::new(center_x - card_w * 0.5, cover_rect.bottom() + 18.0),
            Vec2::new(card_w, card_h),
        );
        painter.rect_filled(
            card_rect,
            CornerRadius::same(18),
            Color32::from_rgba_unmultiplied(14, 12, 18, a(178.0)),
        );
        painter.rect_stroke(
            card_rect,
            CornerRadius::same(18),
            Stroke::new(1.0_f32, Color32::from_rgba_unmultiplied(255, 255, 255, a(62.0))),
            egui::StrokeKind::Inside,
        );

        // Mini spinning circular vinyl disc on top-left inside capsule.
        let disc_center = Pos2::new(card_rect.left() + 30.0, card_rect.top() + 30.0);
        let disc_r = 16.0;
        painter.circle_filled(
            disc_center,
            disc_r,
            Color32::from_rgba_unmultiplied(12, 12, 16, a(235.0)),
        );
        painter.circle_stroke(
            disc_center,
            disc_r * 0.72,
            Stroke::new(1.0_f32, Color32::from_rgba_unmultiplied(255, 255, 255, a(45.0))),
        );
        let groove_p = Pos2::new(
            disc_center.x + self.vinyl_angle.cos() * 7.5,
            disc_center.y + self.vinyl_angle.sin() * 7.5,
        );
        painter.circle_filled(
            groove_p,
            2.2,
            Color32::from_rgba_unmultiplied(255, 255, 255, a(160.0)),
        );
        painter.circle_filled(
            disc_center,
            4.6,
            Color32::from_rgba_unmultiplied(
                (self.smooth_mood[0] * 255.0).max(90.0) as u8,
                (self.smooth_mood[1] * 255.0).max(30.0) as u8,
                (self.smooth_mood[2] * 255.0).max(40.0) as u8,
                a(245.0),
            ),
        );

        // Track title + artist.
        let text_left = card_rect.left() + 56.0;
        let max_text_w = card_rect.width() - 68.0;
        let t_short = ellipsize(title, 26);
        let a_short = ellipsize(artist, 30);
        painter.text(
            Pos2::new(text_left, card_rect.top() + 22.0),
            Align2::LEFT_CENTER,
            t_short,
            FontId::new(13.5, FontFamily::Name("inter_semibold".into())),
            Color32::from_rgba_unmultiplied(255, 255, 255, a(246.0)),
        );
        let sub_text = if self.lyrics_loading {
            "Fetching synced lyrics…".to_string()
        } else if using_demo {
            "Demo track · press D for live".to_string()
        } else if self
            .current_lyrics
            .as_ref()
            .is_some_and(|l| l.precision == TimingPrecision::Plain && !l.instrumental)
        {
            format!("{a_short} · no synced lyrics")
        } else {
            a_short
        };
        let _ = max_text_w;
        painter.text(
            Pos2::new(text_left, card_rect.top() + 38.0),
            Align2::LEFT_CENTER,
            sub_text,
            FontId::new(11.5, FontFamily::Name("inter_reg".into())),
            Color32::from_rgba_unmultiplied(230, 230, 235, a(188.0)),
        );

        // Interactive progress bar.
        let bar_y = card_rect.top() + 60.0;
        let bar_rect = Rect::from_min_max(
            Pos2::new(card_rect.left() + 42.0, bar_y - 2.0),
            Pos2::new(card_rect.right() - 48.0, bar_y + 2.0),
        );
        let frac = if duration_ms > 0 {
            (pos_ms as f32 / duration_ms as f32).clamp(0.0, 1.0)
        } else {
            0.0
        };
        painter.rect_filled(
            bar_rect,
            CornerRadius::same(2),
            Color32::from_rgba_unmultiplied(255, 255, 255, a(58.0)),
        );
        let fill_rect = Rect::from_min_max(
            bar_rect.min,
            Pos2::new(bar_rect.left() + bar_rect.width() * frac, bar_rect.bottom()),
        );
        painter.rect_filled(
            fill_rect,
            CornerRadius::same(2),
            Color32::from_rgba_unmultiplied(255, 255, 255, a(235.0)),
        );

        if alpha > 0.5 && can_seek && duration_ms > 0 {
            let hit = bar_rect.expand2(Vec2::new(0.0, 6.0));
            let resp = ui.interact(hit, ui.id().with("seek_bar"), egui::Sense::click());
            if resp.clicked() {
                if let Some(p) = resp.interact_pointer_pos() {
                    let f = ((p.x - bar_rect.left()) / bar_rect.width()).clamp(0.0, 1.0);
                    let target = (f * duration_ms as f32) as u64;
                    let _ = self.mpris.cmd_tx.send(TransportCmd::SeekToMs(target));
                }
            }
        }

        // Elapsed & remaining timestamps.
        painter.text(
            Pos2::new(card_rect.left() + 14.0, bar_y),
            Align2::LEFT_CENTER,
            fmt_mmss(pos_ms),
            FontId::new(9.5, FontFamily::Name("inter_reg".into())),
            Color32::from_rgba_unmultiplied(245, 245, 248, a(175.0)),
        );
        let rem_str = if duration_ms >= pos_ms && duration_ms > 0 {
            format!("-{}", fmt_mmss(duration_ms - pos_ms))
        } else {
            "--:--".into()
        };
        painter.text(
            Pos2::new(card_rect.right() - 14.0, bar_y),
            Align2::RIGHT_CENTER,
            rem_str,
            FontId::new(9.5, FontFamily::Name("inter_reg".into())),
            Color32::from_rgba_unmultiplied(245, 245, 248, a(175.0)),
        );

        // Transport controls (Prev / Play-Pause / Next) + lyric button.
        let btn_y = card_rect.top() + 83.0;
        let prev_c = Pos2::new(center_x - 38.0, btn_y);
        let play_c = Pos2::new(center_x, btn_y);
        let next_c = Pos2::new(center_x + 38.0, btn_y);
        let col_btn = Color32::from_rgba_unmultiplied(255, 255, 255, a(235.0));

        // Prev icon
        draw_skip_icon(painter, prev_c, -1.0, col_btn);
        // Play / Pause icon
        if status == PlaybackStatus::Playing {
            let bw = 3.2;
            let bh = 11.0;
            painter.rect_filled(
                Rect::from_center_size(play_c - Vec2::new(3.8, 0.0), Vec2::new(bw, bh)),
                CornerRadius::same(1),
                col_btn,
            );
            painter.rect_filled(
                Rect::from_center_size(play_c + Vec2::new(3.8, 0.0), Vec2::new(bw, bh)),
                CornerRadius::same(1),
                col_btn,
            );
        } else {
            painter.add(Shape::convex_polygon(
                vec![
                    Pos2::new(play_c.x - 4.0, play_c.y - 6.0),
                    Pos2::new(play_c.x + 6.0, play_c.y),
                    Pos2::new(play_c.x - 4.0, play_c.y + 6.0),
                ],
                col_btn,
                Stroke::NONE,
            ));
        }
        // Next icon
        draw_skip_icon(painter, next_c, 1.0, col_btn);

        if alpha > 0.5 {
            if ui
                .interact(
                    Rect::from_center_size(prev_c, Vec2::splat(26.0)),
                    ui.id().with("btn_prev"),
                    egui::Sense::click(),
                )
                .clicked()
                && !self.demo_mode
            {
                let _ = self.mpris.cmd_tx.send(TransportCmd::Previous);
            }
            if ui
                .interact(
                    Rect::from_center_size(play_c, Vec2::splat(28.0)),
                    ui.id().with("btn_play"),
                    egui::Sense::click(),
                )
                .clicked()
            {
                if self.demo_mode {
                    self.demo_playing = !self.demo_playing;
                } else {
                    let _ = self.mpris.cmd_tx.send(TransportCmd::PlayPause);
                }
            }
            if ui
                .interact(
                    Rect::from_center_size(next_c, Vec2::splat(26.0)),
                    ui.id().with("btn_next"),
                    egui::Sense::click(),
                )
                .clicked()
                && !self.demo_mode
            {
                let _ = self.mpris.cmd_tx.send(TransportCmd::Next);
            }
        }
    }

    fn paint_corner_controls(
        &mut self,
        ui: &mut egui::Ui,
        painter: &egui::Painter,
        rect: Rect,
        ui_active: bool,
        snap: &PlayerSnapshot,
        using_demo: bool,
    ) {
        let hud_alpha = if ui_active { 1.0 } else { 0.42 };
        let aa_center = Pos2::new(rect.right() - 34.0, rect.bottom() - 34.0);
        let aa_rect = Rect::from_center_size(aa_center, Vec2::splat(30.0));

        // Circular frosted `Aa` pill (matches reference video bottom-right!).
        painter.circle_filled(
            aa_center,
            15.0,
            Color32::from_rgba_unmultiplied(255, 255, 255, (205.0 * hud_alpha) as u8),
        );
        painter.text(
            aa_center,
            Align2::CENTER_CENTER,
            "Aa",
            FontId::new(11.5, FontFamily::Name("inter_semibold".into())),
            Color32::from_rgba_unmultiplied(24, 14, 18, (235.0 * hud_alpha) as u8),
        );
        if ui
            .interact(aa_rect, ui.id().with("btn_aa"), egui::Sense::click())
            .clicked()
        {
            self.show_settings = !self.show_settings;
        }

        // Tiny floating album-art thumbnail slightly left & above (matches video!).
        if self.card_blend < 0.8 && (self.art_tex.is_some() || using_demo) {
            let thumb_rect = Rect::from_center_size(
                Pos2::new(rect.right() - 104.0, rect.bottom() - 94.0),
                Vec2::splat(38.0),
            );
            let t_alpha = ((1.0 - self.card_blend) * (if ui_active { 235.0 } else { 195.0 })) as u8;
            if let Some(ref tex) = self.art_tex {
                egui::Image::from_texture((tex.id(), thumb_rect.size()))
                    .corner_radius(CornerRadius::same(7))
                    .tint(Color32::from_rgba_unmultiplied(255, 255, 255, t_alpha))
                    .paint_at(ui, thumb_rect);
                painter.rect_stroke(
                    thumb_rect,
                    CornerRadius::same(7),
                    Stroke::new(1.0_f32, Color32::from_rgba_unmultiplied(255, 255, 255, t_alpha / 3)),
                    egui::StrokeKind::Inside,
                );
            }
            if ui
                .interact(thumb_rect, ui.id().with("mini_art"), egui::Sense::click())
                .clicked()
            {
                self.force_card = !self.force_card;
            }
        }

        // Faint status hint on bottom-left only when hovering/active.
        if ui_active {
            let src_label = if using_demo {
                "Demo · D live · F fullscreen · C card · M mode"
            } else if snap.track.is_some() {
                "Space play/pause · [ ] sync · C card · M mode · F fullscreen"
            } else {
                "No MPRIS player · Start Spotify or press D for demo"
            };
            painter.text(
                Pos2::new(rect.left() + 26.0, rect.bottom() - 28.0),
                Align2::LEFT_CENTER,
                src_label,
                FontId::new(10.5, FontFamily::Name("inter_reg".into())),
                Color32::from_rgba_unmultiplied(255, 255, 255, 130),
            );
        }
    }

    fn paint_settings_popover(
        &mut self,
        ctx: &egui::Context,
        snap: &PlayerSnapshot,
        now: f64,
    ) {
        let mut dirty = false;
        let sync_badge = match self.current_lyrics.as_ref() {
            Some(l) if l.instrumental => "Instrumental".to_string(),
            Some(l) => l.source.clone(),
            None if self.lyrics_loading => "Fetching…".to_string(),
            None => "No lyrics loaded".to_string(),
        };
        let link_badge = if !snap.link_label.is_empty() {
            snap.link_label.clone()
        } else if self.demo_mode {
            "Demo".to_string()
        } else {
            "Disconnected".to_string()
        };

        egui::Window::new("constella_settings")
            .title_bar(false)
            .resizable(false)
            .collapsible(false)
            .anchor(Align2::RIGHT_BOTTOM, Vec2::new(-22.0, -60.0))
            .frame(
                egui::Frame::NONE
                    .fill(Color32::from_rgba_unmultiplied(16, 12, 16, 232))
                    .stroke(Stroke::new(1.0_f32, Color32::from_rgba_unmultiplied(255, 255, 255, 48)))
                    .corner_radius(CornerRadius::same(16))
                    .inner_margin(egui::Margin::same(14)),
            )
            .show(ctx, |ui| {
                ui.set_min_width(290.0);
                ui.set_max_width(320.0);
                egui::ScrollArea::vertical().max_height(500.0).show(ui, |ui| {
                    ui.spacing_mut().item_spacing.y = 7.0;

                    // Live connection & lyrics precision badge.
                    ui.label(
                        egui::RichText::new(format!("{link_badge}  ·  {sync_badge}"))
                            .font(FontId::new(10.5, FontFamily::Name("inter_medium".into())))
                            .color(Color32::from_gray(205)),
                    );
                    if snap.audio_latency_ms > 0 {
                        ui.label(
                            egui::RichText::new(format!("Bluetooth A2DP delay compensated: -{} ms", snap.audio_latency_ms))
                                .font(FontId::new(9.5, FontFamily::Name("inter_reg".into())))
                                .color(Color32::from_gray(160)),
                        );
                    }

                    ui.separator();
                    ui.label(
                        egui::RichText::new("Appearance")
                            .font(FontId::new(12.5, FontFamily::Name("inter_semibold".into())))
                            .color(Color32::WHITE),
                    );
                    ui.horizontal_wrapped(|ui| {
                        for mode in [
                            ColorMode::HomeWallpaper,
                            ColorMode::AlbumTint,
                            ColorMode::RawCover,
                            ColorMode::Crimson,
                            ColorMode::Monochrome,
                        ] {
                            let sel = self.settings.color_mode == mode;
                            if ui.selectable_label(sel, mode.label()).clicked() {
                                self.settings.color_mode = mode;
                                dirty = true;
                            }
                        }
                    });

                    dirty |= ui
                        .add(egui::Slider::new(&mut self.settings.blur_amount, 0.0..=1.0).text("Backdrop dim/blur"))
                        .changed();
                    dirty |= ui
                        .add(egui::Slider::new(&mut self.settings.border_glow, 0.0..=1.5).text("Edge glow"))
                        .changed();
                    dirty |= ui
                        .add(egui::Slider::new(&mut self.settings.word_scale, 0.75..=1.35).text("Word size"))
                        .changed();

                    ui.horizontal(|ui| {
                        dirty |= ui.checkbox(&mut self.settings.show_clock, "Clock").changed();
                        dirty |= ui.checkbox(&mut self.settings.show_constellation_links, "Links").changed();
                        dirty |= ui.checkbox(&mut self.settings.audio_reactive, "Beat").changed();
                    });

                    ui.separator();
                    ui.horizontal(|ui| {
                        ui.label(format!("Sync {:+.2}s", self.settings.lyric_offset_ms as f32 / 1000.0));
                        if ui.small_button("-0.2").clicked() {
                            self.settings.lyric_offset_ms = (self.settings.lyric_offset_ms - 200).clamp(-5000, 5000);
                            dirty = true;
                        }
                        if ui.small_button("-0.05").clicked() {
                            self.settings.lyric_offset_ms = (self.settings.lyric_offset_ms - 50).clamp(-5000, 5000);
                            dirty = true;
                        }
                        if ui.small_button("0").clicked() {
                            self.settings.lyric_offset_ms = 0;
                            dirty = true;
                        }
                        if ui.small_button("+0.05").clicked() {
                            self.settings.lyric_offset_ms = (self.settings.lyric_offset_ms + 50).clamp(-5000, 5000);
                            dirty = true;
                        }
                        if ui.small_button("+0.2").clicked() {
                            self.settings.lyric_offset_ms = (self.settings.lyric_offset_ms + 200).clamp(-5000, 5000);
                            dirty = true;
                        }
                    });

                    // Local & Connect Spotify playback controls.
                    ui.separator();
                    ui.label(
                        egui::RichText::new("Spotify Controls")
                            .font(FontId::new(11.5, FontFamily::Name("inter_semibold".into())))
                            .color(Color32::from_gray(225)),
                    );
                    ui.horizontal_wrapped(|ui| {
                        let shuf_lbl = if snap.shuffle == Some(true) { "Shuffle: On" } else { "Shuffle" };
                        if ui.selectable_label(snap.shuffle == Some(true), shuf_lbl).clicked() {
                            let _ = self.mpris.cmd_tx.send(TransportCmd::ToggleShuffle);
                        }
                        let loop_lbl = match snap.loop_status.as_str() {
                            "Track" => "Loop: One",
                            "Playlist" => "Loop: All",
                            _ => "Loop: Off",
                        };
                        if ui.small_button(loop_lbl).clicked() {
                            let _ = self.mpris.cmd_tx.send(TransportCmd::CycleLoop);
                        }
                        if ui.small_button("Open Spotify").clicked() {
                            let _ = self.mpris.cmd_tx.send(TransportCmd::FocusOrLaunchSpotify);
                        }
                    });
                    if let Some(vol) = snap.volume {
                        let mut pct = (vol * 100.0).round() as f32;
                        if ui.add(egui::Slider::new(&mut pct, 0.0..=100.0).suffix("%").text("Volume")).changed() {
                            let _ = self.mpris.cmd_tx.send(TransportCmd::SetVolume((pct / 100.0) as f64));
                        }
                    }

                    // Official Spotify Web API (OAuth PKCE) for remote Connect devices.
                    ui.separator();
                    ui.label(
                        egui::RichText::new("Spotify Connect (OAuth PKCE)")
                            .font(FontId::new(11.5, FontFamily::Name("inter_semibold".into())))
                            .color(Color32::from_gray(225)),
                    );
                    ui.add(
                        egui::TextEdit::singleline(&mut self.spotify_client_id)
                            .hint_text("Spotify Developer Client ID")
                            .desired_width(f32::INFINITY),
                    );
                    ui.horizontal(|ui| {
                        if self.spotify_auth_busy {
                            ui.label("Waiting for browser…");
                        } else if ui.small_button(if self.spotify_connected { "Reconnect" } else { "Connect Spotify" }).clicked() {
                            let cid = self.spotify_client_id.trim().to_string();
                            if cid.is_empty() {
                                self.spotify_auth_status = "Enter your Client ID first.".into();
                            } else {
                                self.spotify_auth_busy = true;
                                self.spotify_auth_status = "Opening browser…".into();
                                let tx = self.bg_tx.clone();
                                std::thread::Builder::new()
                                    .name("constella-oauth".into())
                                    .spawn(move || {
                                        let res = spotify_api::start_oauth_pkce(cid);
                                        let _ = tx.send(BgEvent::SpotifyAuthDone(res));
                                    })
                                    .ok();
                            }
                        }
                        if self.spotify_connected && ui.small_button("Disconnect").clicked() {
                            let _ = spotify_api::disconnect_clear_tokens();
                            self.spotify_connected = false;
                            self.spotify_auth_status = "Disconnected.".into();
                            self.show_toast("Spotify Disconnected", now);
                        }
                    });
                    if !self.spotify_auth_status.is_empty() {
                        ui.label(
                            egui::RichText::new(&self.spotify_auth_status)
                                .font(FontId::new(9.5, FontFamily::Name("inter_reg".into())))
                                .color(Color32::from_gray(180)),
                        );
                    }
                    ui.label(
                        egui::RichText::new(format!("Redirect URI: {}", spotify_api::REDIRECT_URI))
                            .font(FontId::new(9.0, FontFamily::Name("inter_reg".into())))
                            .color(Color32::from_gray(140)),
                    );

                    // Tap-Sync & local .lrc/.ttml override folder.
                    ui.separator();
                    ui.label(
                        egui::RichText::new("Custom Lyrics & Tap-Sync")
                            .font(FontId::new(11.5, FontFamily::Name("inter_semibold".into())))
                            .color(Color32::from_gray(225)),
                    );
                    let has_track = self.active_track.is_some() && !self.demo_mode;
                    ui.horizontal_wrapped(|ui| {
                        if ui.add_enabled(has_track, egui::Button::new("Tap Line")).clicked() {
                            self.start_tap_sync(TapSyncMode::Line, now);
                        }
                        if ui.add_enabled(has_track, egui::Button::new("Tap Word")).clicked() {
                            self.start_tap_sync(TapSyncMode::Word, now);
                        }
                        if ui.small_button("Paste").clicked() {
                            self.tap_show_paste = !self.tap_show_paste;
                        }
                        if ui.small_button("Open Folder").clicked() {
                            if let Some(dir) = local_lyrics_dir() {
                                let _ = std::fs::create_dir_all(&dir);
                                spotify_api::open_folder(&dir);
                            }
                        }
                        if self.active_track.as_ref().is_some_and(has_custom_lyrics)
                            && ui.small_button("Delete Custom").clicked()
                        {
                            if let Some(tr) = self.active_track.clone() {
                                let _ = delete_custom_lyrics(&tr);
                                self.custom_lyrics_mtime = None;
                                self.current_lyrics = None;
                                self.clusters.clear();
                                self.lyrics_loading = true;
                                let key = tr.cache_key();
                                let tx = self.bg_tx.clone();
                                std::thread::Builder::new()
                                    .name("constella-lyrics-reset".into())
                                    .spawn(move || {
                                        let lyrics = fetch_lyrics_cached(&tr);
                                        let _ = tx.send(BgEvent::LyricsLoaded { key, lyrics });
                                    })
                                    .ok();
                                self.show_toast("Reverted to online lyrics", now);
                            }
                        }
                    });
                    if self.tap_show_paste {
                        ui.add(
                            egui::TextEdit::multiline(&mut self.tap_paste_text)
                                .hint_text("Paste plain lyric lines here (optional)")
                                .desired_rows(4)
                                .desired_width(f32::INFINITY),
                        );
                    }

                    if !snap.available_players.is_empty() {
                        ui.separator();
                        ui.label(
                            egui::RichText::new("Player")
                                .font(FontId::new(11.5, FontFamily::Name("inter_semibold".into())))
                                .color(Color32::from_gray(215)),
                        );
                        ui.horizontal_wrapped(|ui| {
                            if ui
                                .selectable_label(self.selected_player_bus.is_none(), "Auto")
                                .clicked()
                            {
                                self.selected_player_bus = None;
                                let _ = self.mpris.cmd_tx.send(TransportCmd::SelectPlayer(None));
                            }
                            for (bus, name, _st) in &snap.available_players {
                                let sel = self.selected_player_bus.as_deref() == Some(bus.as_str());
                                if ui.selectable_label(sel, name).clicked() {
                                    self.selected_player_bus = Some(bus.clone());
                                    let _ = self
                                        .mpris
                                        .cmd_tx
                                        .send(TransportCmd::SelectPlayer(Some(bus.clone())));
                                }
                            }
                        });
                    }

                    ui.separator();
                    ui.horizontal(|ui| {
                        if ui.button(if self.demo_mode { "Exit Demo" } else { "Demo Mode" }).clicked() {
                            self.demo_mode = !self.demo_mode;
                            self.demo_pos_ms = 4_200;
                            self.show_toast(if self.demo_mode { "Demo Mode" } else { "Live MPRIS" }, now);
                        }
                        if ui.button(if self.force_card { "Lyrics" } else { "Card" }).clicked() {
                            self.force_card = !self.force_card;
                        }
                        if ui.button(if self.is_fullscreen { "Window" } else { "Fullscreen" }).clicked() {
                            self.is_fullscreen = !self.is_fullscreen;
                            ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(self.is_fullscreen));
                        }
                    });
                });
            });

        if dirty {
            save_settings(&self.settings);
        }
    }

    fn start_tap_sync(&mut self, mode: TapSyncMode, now: f64) {
        let Some(track) = self.active_track.clone() else {
            self.show_toast("Play a Spotify track first", now);
            return;
        };
        let raw_lines: Vec<String> = if !self.tap_paste_text.trim().is_empty() {
            self.tap_paste_text
                .lines()
                .map(|l| l.trim().to_string())
                .filter(|l| !l.is_empty())
                .collect()
        } else if let Some(ref lyr) = self.current_lyrics {
            lyr.lines
                .iter()
                .map(|l| {
                    l.words
                        .iter()
                        .map(|w| w.text.as_str())
                        .collect::<Vec<_>>()
                        .join(" ")
                })
                .filter(|s| !s.trim().is_empty())
                .collect()
        } else {
            Vec::new()
        };
        if raw_lines.is_empty() {
            self.tap_show_paste = true;
            self.show_toast("Paste lyrics first", now);
            return;
        }
        let words: Vec<(usize, String)> = raw_lines
            .iter()
            .enumerate()
            .flat_map(|(li, ln)| ln.split_whitespace().map(move |w| (li, w.to_string())))
            .collect();
        if mode == TapSyncMode::Word && words.is_empty() {
            self.show_toast("No words found to sync", now);
            return;
        }
        self.tap_sync = Some(TapSyncSession {
            track,
            mode,
            lines: raw_lines,
            words,
            stamps_ms: Vec::new(),
        });
        let _ = self.mpris.cmd_tx.send(TransportCmd::SeekToMs(0));
        self.show_settings = false;
        self.show_toast("Tap Space on each beat!", now);
    }

    fn record_tap_sync(&mut self, synced_ms: u64, now: f64) {
        let mut finish = false;
        if let Some(ref mut s) = self.tap_sync {
            let clamped = s
                .stamps_ms
                .last()
                .map(|&prev| synced_ms.max(prev + 40))
                .unwrap_or(synced_ms);
            if s.stamps_ms.len() < s.total() {
                s.stamps_ms.push(clamped);
            }
            if s.stamps_ms.len() >= s.total() {
                finish = true;
            }
        }
        if finish {
            self.save_tap_sync(now);
        }
    }

    fn save_tap_sync(&mut self, now: f64) {
        let Some(session) = self.tap_sync.take() else {
            return;
        };
        let Some(lyric) = session.build_track() else {
            self.show_toast("No taps recorded", now);
            return;
        };
        match save_custom_lyrics(&session.track, &lyric) {
            Ok(_) => {
                let key = session.track.cache_key();
                self.custom_lyrics_mtime = custom_lyrics_mtime(&session.track);
                self.clusters = build_constellations(&key, &lyric);
                self.current_lyrics = Some(lyric);
                self.last_cluster_idx = None;
                self.prev_cluster = None;
                self.show_toast("Saved custom sync!", now);
            }
            Err(e) => self.show_toast(format!("Save failed: {e}"), now),
        }
    }

    fn paint_tap_sync_window(
        &mut self,
        ctx: &egui::Context,
        synced_ms: u64,
        can_seek: bool,
        now: f64,
    ) {
        let (mode_label, done, total, cur, next, ctx_line) = match self.tap_sync.as_ref() {
            Some(s) => (
                match s.mode {
                    TapSyncMode::Line => "Line Tap-Sync",
                    TapSyncMode::Word => "Word Tap-Sync",
                },
                s.stamps_ms.len(),
                s.total(),
                s.current_label().unwrap_or("Done!").to_string(),
                s.next_label().unwrap_or("").to_string(),
                s.context_line().unwrap_or("").to_string(),
            ),
            None => return,
        };

        let mut do_tap = false;
        let mut do_undo = false;
        let mut do_restart = false;
        let mut do_save = false;
        let mut do_cancel = false;

        egui::Window::new("constella_tap_sync")
            .title_bar(false)
            .resizable(false)
            .collapsible(false)
            .anchor(Align2::CENTER_BOTTOM, Vec2::new(0.0, -34.0))
            .frame(
                egui::Frame::NONE
                    .fill(Color32::from_rgba_unmultiplied(12, 10, 16, 238))
                    .stroke(Stroke::new(1.0_f32, Color32::from_rgba_unmultiplied(255, 255, 255, 64)))
                    .corner_radius(CornerRadius::same(16))
                    .inner_margin(egui::Margin::same(16)),
            )
            .show(ctx, |ui| {
                ui.set_min_width(440.0);
                ui.vertical_centered(|ui| {
                    ui.label(
                        egui::RichText::new(format!(
                            "{mode_label}  ·  {done}/{total}  ·  {}.{:03}s",
                            synced_ms / 1000,
                            synced_ms % 1000
                        ))
                        .font(FontId::new(11.5, FontFamily::Name("inter_medium".into())))
                        .color(Color32::from_gray(195)),
                    );
                    if !ctx_line.is_empty() {
                        ui.label(
                            egui::RichText::new(ctx_line)
                                .font(FontId::new(11.5, FontFamily::Name("inter_reg".into())))
                                .color(Color32::from_gray(155)),
                        );
                    }
                    ui.add_space(6.0);
                    ui.label(
                        egui::RichText::new(cur)
                            .font(FontId::new(22.0, FontFamily::Name("inter_black".into())))
                            .color(Color32::WHITE),
                    );
                    if !next.is_empty() {
                        ui.label(
                            egui::RichText::new(format!("next: {next}"))
                                .font(FontId::new(12.0, FontFamily::Name("inter_reg".into())))
                                .color(Color32::from_gray(145)),
                        );
                    }
                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        if ui.button("Tap (Space)").clicked() {
                            do_tap = true;
                        }
                        if ui.add_enabled(done > 0, egui::Button::new("Undo")).clicked() {
                            do_undo = true;
                        }
                        if ui.add_enabled(can_seek, egui::Button::new("Restart 0:00")).clicked() {
                            do_restart = true;
                        }
                        if ui.add_enabled(done > 0, egui::Button::new("Save")).clicked() {
                            do_save = true;
                        }
                        if ui.button("Cancel").clicked() {
                            do_cancel = true;
                        }
                    });
                });
            });

        if do_cancel {
            self.tap_sync = None;
            self.show_toast("Tap-Sync Cancelled", now);
        } else if do_save {
            self.save_tap_sync(now);
        } else if do_undo {
            if let Some(ref mut s) = self.tap_sync {
                s.stamps_ms.pop();
            }
        } else if do_restart {
            if let Some(ref mut s) = self.tap_sync {
                s.stamps_ms.clear();
            }
            let _ = self.mpris.cmd_tx.send(TransportCmd::SeekToMs(0));
        } else if do_tap {
            self.record_tap_sync(synced_ms, now);
        }
    }
}

fn paint_clock(painter: &egui::Painter, rect: Rect, alpha: f32, top_pad_extra: f32) {
    let now_local = Local::now();
    let date_str = now_local.format("%a %-d %b").to_string();
    let time_str = now_local.format("%H:%M").to_string();
    let scale = (rect.height() / 720.0).clamp(0.75, 1.55);

    let cx = rect.center().x;
    let date_y = rect.top() + (58.0 + top_pad_extra) * scale;
    let time_y = date_y + 48.0 * scale;

    let date_font = FontId::new(19.0 * scale, FontFamily::Name("serif_clock".into()));
    let time_font = FontId::new(78.0 * scale, FontFamily::Name("serif_clock".into()));

    paint_shadowed_text(
        painter,
        Pos2::new(cx, date_y),
        &date_str,
        date_font,
        alpha * 0.96,
        scale,
        1.0,
    );

    paint_shadowed_text(
        painter,
        Pos2::new(cx, time_y),
        &time_str,
        time_font,
        alpha * 0.95,
        scale,
        1.9,
    );
}

fn paint_shadowed_text(
    painter: &egui::Painter,
    pos: Pos2,
    text: &str,
    font: FontId,
    alpha: f32,
    scale: f32,
    depth: f32,
) {
    let galley = painter.layout_no_wrap(text.to_string(), font, Color32::PLACEHOLDER);
    paint_galley_shadow(painter, pos, galley, alpha, scale, depth);
}

fn paint_galley_shadow(
    painter: &egui::Painter,
    pos: Pos2,
    galley: Arc<egui::Galley>,
    alpha: f32,
    scale: f32,
    depth: f32,
) {
    let top_left = pos - galley.size() * 0.5;
    let deep_a = (138.0 * alpha).clamp(0.0, 255.0) as u8;
    let ambient_a = (52.0 * alpha).clamp(0.0, 255.0) as u8;
    let mid_a = (205.0 * alpha).clamp(0.0, 255.0) as u8;
    let side_a = (92.0 * alpha).clamp(0.0, 255.0) as u8;
    let fg_a = (alpha * 255.0).clamp(0.0, 255.0) as u8;

    let far_y = (3.4 + 3.4 * depth) * scale;
    let wide_x = (2.8 + 1.4 * depth) * scale;
    let mid_y = (1.6 + 1.1 * depth) * scale;
    let sx = (1.4 + 0.6 * depth) * scale;

    painter.galley(
        top_left + Vec2::new(-wide_x, far_y * 0.9),
        Arc::clone(&galley),
        Color32::from_rgba_unmultiplied(0, 0, 0, ambient_a),
    );
    painter.galley(
        top_left + Vec2::new(wide_x, far_y * 0.9),
        Arc::clone(&galley),
        Color32::from_rgba_unmultiplied(0, 0, 0, ambient_a),
    );
    painter.galley(
        top_left + Vec2::new(0.0, far_y),
        Arc::clone(&galley),
        Color32::from_rgba_unmultiplied(0, 0, 0, deep_a),
    );
    painter.galley(
        top_left + Vec2::new(-sx, mid_y),
        Arc::clone(&galley),
        Color32::from_rgba_unmultiplied(0, 0, 0, side_a),
    );
    painter.galley(
        top_left + Vec2::new(sx, mid_y),
        Arc::clone(&galley),
        Color32::from_rgba_unmultiplied(0, 0, 0, side_a),
    );
    painter.galley(
        top_left + Vec2::new(0.0, mid_y),
        Arc::clone(&galley),
        Color32::from_rgba_unmultiplied(0, 0, 0, mid_a),
    );
    painter.galley(
        top_left,
        galley,
        Color32::from_rgba_unmultiplied(255, 255, 255, fg_a),
    );
}

#[derive(Debug, Clone, Copy)]
struct SlideState {
    p0: [f32; 2],
    cp1: [f32; 2],
    cp2: [f32; 2],
    p3: [f32; 2],
    curr_norm: [f32; 2],
    /// Normalized progress `0..=1` through the note's pace-scaled slide window.
    raw_t: f32,
    /// `C²`-continuous eased progress `0..=1`.
    ease_t: f32,
    /// Instantaneous normalized glide speed `0..=1` (0 at rest, peaks smoothly mid-flight).
    speed: f32,
    /// Trail/slide intensity scaled by transition pace (`0.42` rapid -> `1.0` held).
    trail_factor: f32,
}

fn eval_cubic_bezier(p0: [f32; 2], cp1: [f32; 2], cp2: [f32; 2], p3: [f32; 2], t: f32) -> [f32; 2] {
    let u = t.clamp(0.0, 1.0);
    let inv = 1.0 - u;
    let b0 = inv * inv * inv;
    let b1 = 3.0 * inv * inv * u;
    let b2 = 3.0 * inv * u * u;
    let b3 = u * u * u;
    [
        b0 * p0[0] + b1 * cp1[0] + b2 * cp2[0] + b3 * p3[0],
        b0 * p0[1] + b1 * cp1[1] + b2 * cp2[1] + b3 * p3[1],
    ]
}

fn segment_bezier_ctrl(
    nodes: &[crate::layout::StarNode],
    seg_idx: usize,
) -> ([f32; 2], [f32; 2], [f32; 2], [f32; 2]) {
    let p0 = [nodes[seg_idx].nx, nodes[seg_idx].ny];
    let p3 = [nodes[seg_idx + 1].nx, nodes[seg_idx + 1].ny];
    let p_prev = if seg_idx >= 1 {
        [nodes[seg_idx - 1].nx, nodes[seg_idx - 1].ny]
    } else {
        [2.0 * p0[0] - p3[0], 2.0 * p0[1] - p3[1]]
    };
    let p_next = if let Some(n) = nodes.get(seg_idx + 2) {
        [n.nx, n.ny]
    } else {
        [2.0 * p3[0] - p0[0], 2.0 * p3[1] - p0[1]]
    };
    let raw_c1 = [p0[0] + (p3[0] - p_prev[0]) * 0.16, p0[1] + (p3[1] - p_prev[1]) * 0.16];
    let raw_c2 = [p3[0] - (p_next[0] - p0[0]) * 0.16, p3[1] - (p_next[1] - p0[1]) * 0.16];
    (
        p0,
        clamp_bezier_handle(p0, p3, raw_c1, 0.14),
        clamp_bezier_handle(p0, p3, raw_c2, 0.14),
        p3,
    )
}

impl SlideState {
    fn eval(&self, t: f32) -> [f32; 2] {
        eval_cubic_bezier(self.p0, self.cp1, self.cp2, self.p3, t)
    }
}

fn clamp_bezier_handle(p0: [f32; 2], p3: [f32; 2], handle: [f32; 2], max_perp_frac: f32) -> [f32; 2] {
    let dx = p3[0] - p0[0];
    let dy = p3[1] - p0[1];
    let len2 = dx * dx + dy * dy;
    if len2 < 1e-6 {
        return p0;
    }
    let len = len2.sqrt();
    let nx = -dy / len;
    let ny = dx / len;
    let vx = handle[0] - p0[0];
    let vy = handle[1] - p0[1];
    let along = (vx * dx + vy * dy) / len;
    let perp = (vx * nx + vy * ny).clamp(-len * max_perp_frac, len * max_perp_frac);
    let along_c = along.clamp(len * 0.08, len * 0.92);
    [
        p0[0] + (dx / len) * along_c + nx * perp,
        p0[1] + (dy / len) * along_c + ny * perp,
    ]
}

fn quintic_in_out(t: f32) -> f32 {
    let u = t.clamp(0.0, 1.0);
    u * u * u * (u * (u * 6.0 - 15.0) + 10.0)
}

fn quintic_out(t: f32) -> f32 {
    let inv = 1.0 - t.clamp(0.0, 1.0);
    1.0 - inv * inv * inv * inv * inv
}

fn compute_active_slide(
    cluster: &ConstellationCluster,
    w_idx: usize,
    synced_ms: f64,
) -> Option<SlideState> {
    let active = cluster.nodes.get(w_idx)?;
    let own_dur = active.end_ms.saturating_sub(active.start_ms).max(110);
    // Measure how quickly the current lyric must hand off to the next word (or end if last in cluster).
    let next_span = cluster
        .nodes
        .get(w_idx + 1)
        .map(|n| n.start_ms.saturating_sub(active.start_ms))
        .filter(|&d| d > 0)
        .unwrap_or(own_dur);
    // Never stretch over long silences, and never lag behind a tight upcoming word.
    let window_ms = if next_span < own_dur {
        next_span.max(95)
    } else {
        next_span.min(own_dur.saturating_add(240))
    };

    // Slightly fuller travel fraction keeps motion continuously fluid instead of stop-and-go.
    let prev_gap_ms = if w_idx > 0 {
        active.start_ms.saturating_sub(cluster.nodes[w_idx - 1].end_ms)
    } else {
        0
    };
    let handoff_mul = if prev_gap_ms <= 60 {
        0.84
    } else if prev_gap_ms <= 260 {
        0.78
    } else {
        0.70
    };
    let slide_ms = (window_ms as f64 * handoff_mul).clamp(80.0, 2200.0);
    let trail_factor = (((slide_ms as f32) - 80.0) / 420.0).clamp(0.42, 1.0);
    let p3 = [active.nx, active.ny];

    // Every word glides along a gentle curved arc — including word 0 entering along the phrase tangent.
    let (p0, cp1, cp2) = if w_idx > 0 {
        let (p0, cp1, cp2, _) = segment_bezier_ctrl(&cluster.nodes, w_idx - 1);
        (p0, cp1, cp2)
    } else {
        let (dx, dy) = if let Some(next) = cluster.nodes.get(1) {
            let vx = next.nx - active.nx;
            let vy = next.ny - active.ny;
            let len = (vx * vx + vy * vy).sqrt().max(1e-4);
            (vx / len, vy / len)
        } else {
            (1.0, 0.0)
        };
        let off = 0.022 + 0.024 * trail_factor;
        let p0 = [
            (active.nx - dx * off).clamp(0.03, 0.97),
            (active.ny - dy * off + 0.008 * trail_factor).clamp(0.08, 0.92),
        ];
        let c1 = [p0[0] + (p3[0] - p0[0]) * 0.35, p0[1] + (p3[1] - p0[1]) * 0.18];
        let c2 = [p0[0] + (p3[0] - p0[0]) * 0.72, p0[1] + (p3[1] - p0[1]) * 0.92];
        (p0, c1, c2)
    };

    let elapsed_ms = (synced_ms - active.start_ms as f64).max(0.0);
    let raw_t = (elapsed_ms / slide_ms).clamp(0.0, 1.0) as f32;
    let smooth_blend = (((slide_ms as f32) - 140.0) / 300.0).clamp(0.0, 1.0);
    let fast_ease = quintic_out(raw_t);
    let long_ease = quintic_in_out(raw_t);
    let ease_t = fast_ease + (long_ease - fast_ease) * smooth_blend;
    let speed = if raw_t >= 0.999 {
        0.0
    } else {
        (raw_t * std::f32::consts::PI).sin().powf(0.85)
    };

    let mut st = SlideState {
        p0,
        cp1,
        cp2,
        p3,
        curr_norm: p3,
        raw_t,
        ease_t,
        speed,
        trail_factor,
    };
    st.curr_norm = st.eval(ease_t);
    Some(st)
}

/// Smooth tapered dual-layer comet ribbon mesh following the exact curved trajectory of the star.
fn draw_comet_ribbon(
    painter: &egui::Painter,
    map_norm: &impl Fn([f32; 2]) -> Pos2,
    slide: SlideState,
    start_t: f32,
    end_t: f32,
    strength: f32,
    scale: f32,
) {
    if strength <= 0.01 || end_t <= start_t + 0.008 {
        return;
    }
    const SEG: usize = 14;
    let span = end_t - start_t;
    let samples: Vec<Pos2> = (0..=SEG)
        .map(|k| map_norm(slide.eval(start_t + span * (k as f32 / SEG as f32))))
        .collect();

    for (max_hw, peak_a, pow_a) in [(6.8 * scale, 0.20 * strength, 2.2_f32), (2.1 * scale, 0.90 * strength, 1.6_f32)] {
        let mut mesh = egui::Mesh::default();
        for k in 0..=SEG {
            let frac = k as f32 / SEG as f32;
            let p = samples[k];
            let p_prev = if k > 0 { samples[k - 1] } else { samples[0] };
            let p_next = if k < SEG { samples[k + 1] } else { samples[SEG] };
            let vx = p_next.x - p_prev.x;
            let vy = p_next.y - p_prev.y;
            let len = (vx * vx + vy * vy).sqrt().max(1e-4);
            let nx = -vy / len;
            let ny = vx / len;
            let hw = max_hw * frac.powf(0.82);
            let a = (peak_a * frac.powf(pow_a)).clamp(0.0, 1.0);
            let col = Color32::from_rgba_unmultiplied(255, 255, 255, (a * 255.0) as u8);
            mesh.colored_vertex(Pos2::new(p.x - nx * hw, p.y - ny * hw), col);
            mesh.colored_vertex(Pos2::new(p.x + nx * hw, p.y + ny * hw), col);
        }
        for k in 0..(SEG as u32) {
            let i = k * 2;
            mesh.add_triangle(i, i + 1, i + 3);
            mesh.add_triangle(i, i + 3, i + 2);
        }
        painter.add(Shape::mesh(mesh));
    }
}

#[allow(clippy::too_many_arguments)]
fn paint_constellation_cluster_ex(
    painter: &egui::Painter,
    rect: Rect,
    cluster: &ConstellationCluster,
    active_idx: usize,
    text_alpha: f32,
    star_alpha: f32,
    time: f32,
    _beat: f32,
    show_links: bool,
    word_scale: f32,
    pop_ease: f32,
    cluster_age: f32,
    drift_y: f32,
    cluster_scale: f32,
    slide: Option<SlideState>,
) {
    let nodes = &cluster.nodes;
    if nodes.is_empty() || (text_alpha <= 0.01 && star_alpha <= 0.01) {
        return;
    }

    let center = rect.center();
    let scale = (rect.height() / 720.0).clamp(0.72, 1.45);
    let map_norm = |norm: [f32; 2]| -> Pos2 {
        let raw = Pos2::new(rect.left() + norm[0] * rect.width(), rect.top() + norm[1] * rect.height());
        Pos2::new(
            center.x + (raw.x - center.x) * cluster_scale,
            center.y + (raw.y - center.y) * cluster_scale + drift_y * scale,
        )
    };
    let pts: Vec<Pos2> = nodes.iter().map(|n| map_norm([n.nx, n.ny])).collect();

    // Sequential star-birth timing helper (word 0 immediate, each next vertex +22 ms).
    let node_birth = |idx: usize| -> f32 {
        let start = idx as f32 * 0.022;
        cubic_ease_out(((cluster_age - start) / 0.17).clamp(0.0, 1.0))
    };

    // 1. Extra non-sequential constellation triangulation edges (only between already-passed stars).
    if show_links && text_alpha > 0.01 {
        for &(i, j) in &cluster.cross_edges {
            if i >= active_idx || j >= active_idx {
                continue;
            }
            let born = node_birth(i).min(node_birth(j));
            if born <= 0.01 {
                continue;
            }
            let edge_alpha = 0.34 * text_alpha * born;
            painter.line_segment(
                [pts[i], pts[j]],
                Stroke::new(
                    0.95_f32,
                    Color32::from_rgba_unmultiplied(255, 255, 255, (edge_alpha * 255.0) as u8),
                ),
            );
        }
    }

    // 2. Constellation path draws itself live: ONLY passed segments and the currently passing arc are visible.
    if text_alpha > 0.01 {
        const BEAM_SEG: usize = 10;
        for i in 0..pts.len().saturating_sub(1) {
            if i >= active_idx {
                continue;
            }
            if let (true, Some(s)) = (i + 1 == active_idx, slide) {
                let travel_t = s.ease_t.clamp(0.0, 1.0);
                // Active growing beam along the exact smooth Bézier curve (no dim guide line ahead).
                if travel_t > 0.01 {
                    let mut beam_pts: Vec<Pos2> = Vec::with_capacity(BEAM_SEG + 1);
                    for k in 0..=BEAM_SEG {
                        beam_pts.push(map_norm(s.eval(travel_t * (k as f32 / BEAM_SEG as f32))));
                    }
                    painter.add(Shape::line(
                        beam_pts.clone(),
                        Stroke::new(
                            6.4 * scale,
                            Color32::from_rgba_unmultiplied(255, 255, 255, (0.055 * text_alpha * 255.0) as u8),
                        ),
                    ));
                    painter.add(Shape::line(
                        beam_pts.clone(),
                        Stroke::new(
                            2.8 * scale,
                            Color32::from_rgba_unmultiplied(255, 255, 255, (0.14 * text_alpha * 255.0) as u8),
                        ),
                    ));
                    painter.add(Shape::line(
                        beam_pts,
                        Stroke::new(
                            1.15 * scale,
                            Color32::from_rgba_unmultiplied(255, 255, 255, (0.88 * text_alpha * 255.0) as u8),
                        ),
                    ));
                }
                if s.raw_t < 0.995 {
                    let tail_len = (0.28 + 0.24 * s.trail_factor) * (1.0 - s.raw_t * 0.36);
                    let wake_start = (travel_t - tail_len).max(0.0);
                    let wake_strength = text_alpha * (0.65 + 0.35 * s.trail_factor) * (0.45 + 0.55 * s.speed.max(1.0 - s.raw_t));
                    draw_comet_ribbon(painter, &map_norm, s, wake_start, travel_t, wake_strength, scale);
                }
                continue;
            }
            // Already-passed segment: keep the exact curved Bézier arc the star traced with smooth 3-layer glow.
            let (p0, cp1, cp2, p3) = segment_bezier_ctrl(nodes, i);
            let mut curve_pts: Vec<Pos2> = Vec::with_capacity(BEAM_SEG + 1);
            for k in 0..=BEAM_SEG {
                curve_pts.push(map_norm(eval_cubic_bezier(p0, cp1, cp2, p3, k as f32 / BEAM_SEG as f32)));
            }
            painter.add(Shape::line(
                curve_pts.clone(),
                Stroke::new(
                    6.0 * scale,
                    Color32::from_rgba_unmultiplied(255, 255, 255, (0.052 * text_alpha * 255.0) as u8),
                ),
            ));
            painter.add(Shape::line(
                curve_pts.clone(),
                Stroke::new(
                    2.6 * scale,
                    Color32::from_rgba_unmultiplied(255, 255, 255, (0.14 * text_alpha * 255.0) as u8),
                ),
            ));
            painter.add(Shape::line(
                curve_pts,
                Stroke::new(
                    1.15 * scale,
                    Color32::from_rgba_unmultiplied(255, 255, 255, (0.86 * text_alpha * 255.0) as u8),
                ),
            ));
        }
        // Smooth curved comet ribbon on every cluster's opening word as the star glides in.
        if let (0, Some(s)) = (active_idx, slide) {
            if s.raw_t < 0.995 {
                let wake_start = (s.ease_t - 0.62).max(0.0);
                let wake_strength = text_alpha * (0.65 + 0.35 * s.trail_factor) * (0.45 + 0.55 * s.speed.max(1.0 - s.raw_t));
                draw_comet_ribbon(painter, &map_norm, s, wake_start, s.ease_t, wake_strength, scale);
            }
        }
    }

    // 3. Stretched Gemini 4-point stars: passed stars are larger and emit smooth starlight too.
    if star_alpha > 0.01 {
        for (i, n) in nodes.iter().enumerate() {
            if i >= active_idx {
                continue;
            }
            let born = node_birth(i);
            if born <= 0.01 {
                continue;
            }
            let twinkle = 0.86 + 0.14 * (time * 2.6 + n.twinkle_phase).sin();
            let birth_scale = 0.35 + 0.65 * born;
            let base_r = 9.4 * scale * n.size_mul * twinkle * birth_scale;
            let sa = 0.92 * star_alpha * born;
            let glow_a = 0.26 * star_alpha * born * twinkle;
            draw_radial_light(painter, pts[i], base_r * 3.5, glow_a);
            draw_light_flare_diamond(painter, pts[i], base_r * 0.34, base_r * 2.35, glow_a * 0.62);
            draw_light_flare_diamond(painter, pts[i], base_r * 1.48, base_r * 0.28, glow_a * 0.36);
            draw_four_point_star(
                painter,
                pts[i],
                base_r,
                Color32::from_rgba_unmultiplied(255, 255, 255, (sa * 255.0) as u8),
            );
        }
    }

    if text_alpha <= 0.01 {
        return;
    }

    // 4. Passed word labels only (future words remain hidden until the star passes them).
    let small_font = FontId::new(12.4 * scale * word_scale.sqrt(), FontFamily::Name("inter_medium".into()));
    for (i, n) in nodes.iter().enumerate() {
        if i >= active_idx {
            continue;
        }
        let born = node_birth(i);
        if born <= 0.02 {
            continue;
        }
        let wa = 0.84 * text_alpha * born;
        let dy = if n.label_above { -21.5 * scale } else { 21.5 * scale };
        let rise = (1.0 - born) * 6.0 * scale * if n.label_above { 1.0 } else { -1.0 };
        let pos = Pos2::new(pts[i].x, pts[i].y + dy + rise);

        paint_shadowed_text(painter, pos, &n.text, small_font.clone(), wa, scale, 0.88);
    }

    // 5. Soft edgeless arrival starlight pulse (no circle ring) as the star lands on each word.
    if let Some(p_active) = pts.get(active_idx) {
        let pulse_p = if let Some(s) = slide {
            if s.raw_t >= 0.84 {
                ((s.raw_t - 0.84) / 0.16).clamp(0.0, 1.0)
            } else {
                1.0
            }
        } else {
            pop_ease
        };
        if pulse_p < 0.99 {
            let pr = (30.0 + 38.0 * pulse_p) * scale;
            let pa = 0.24 * (1.0 - pulse_p).powi(2) * text_alpha;
            draw_radial_light(painter, *p_active, pr, pa);
        }
    }

    // 6. Active word: single-layout Inter Bold (20% smaller), gliding smoothly with the star.
    if let Some(active) = nodes.get(active_idx) {
        let p = pts[active_idx];
        let (slide_ox, slide_oy, sustain_swell, word_reveal) = if let Some(s) = slide {
            let from_pt = map_norm(s.p0);
            let vx = from_pt.x - p.x;
            let vy = from_pt.y - p.y;
            let len = (vx * vx + vy * vy).sqrt().max(1e-3);
            let mag = (22.0 * scale).min(len * 0.28) * s.trail_factor * (1.0 - s.ease_t);
            let swell = 0.035 * s.trail_factor * s.speed;
            let reveal = 0.35 + 0.65 * quintic_out((s.raw_t / 0.24).clamp(0.0, 1.0));
            (vx / len * mag, vy / len * mag, swell, reveal)
        } else {
            (0.0, 0.0, 0.0, 1.0)
        };
        let font_px = (38.4 * scale * word_scale * (0.91 + 0.09 * pop_ease + sustain_swell)).clamp(22.0, 70.0);
        let big_font = FontId::new(font_px, FontFamily::Name("inter_black".into()));
        let dy = if active.label_above {
            -52.0 * scale
        } else {
            52.0 * scale
        };
        let galley = painter.layout_no_wrap(active.text.clone(), big_font, Color32::PLACEHOLDER);
        let half_w = galley.size().x * 0.5;
        let clamped_x = (p.x + slide_ox).clamp(rect.left() + half_w + 14.0, rect.right() - half_w - 14.0);
        let clamped_y = (p.y + dy + slide_oy).clamp(rect.top() + 30.0 * scale, rect.bottom() - 32.0 * scale);
        let pos = Pos2::new(clamped_x, clamped_y);

        paint_galley_shadow(painter, pos, galley, text_alpha * word_reveal, scale, 1.82);
    }
}

/// Silky 4-stop Gaussian-like radial light mesh fading strictly to zero alpha (zero rings or banding).
fn draw_radial_light(painter: &egui::Painter, center: Pos2, radius: f32, peak_alpha: f32) {
    if peak_alpha <= 0.004 || radius <= 0.5 {
        return;
    }
    const SEG: usize = 40;
    let stops = [
        (0.26_f32, 0.56_f32),
        (0.56_f32, 0.20_f32),
        (1.00_f32, 0.00_f32),
    ];
    let mut mesh = egui::Mesh::default();
    let to_col = |k: f32| Color32::from_rgba_unmultiplied(255, 255, 255, ((peak_alpha * k).clamp(0.0, 1.0) * 255.0) as u8);
    mesh.colored_vertex(center, to_col(1.0));
    for &(rf, af) in &stops {
        let r = radius * rf;
        let col = to_col(af);
        for i in 0..SEG {
            let th = (i as f32 / SEG as f32) * std::f32::consts::TAU;
            let (sy, cx) = th.sin_cos();
            mesh.colored_vertex(Pos2::new(center.x + cx * r, center.y + sy * r), col);
        }
    }
    let s = SEG as u32;
    for i in 0..s {
        let next = (i + 1) % s;
        mesh.add_triangle(0, 1 + i, 1 + next);
        for ring in 0..2u32 {
            let inner = 1 + ring * s;
            let outer = inner + s;
            mesh.add_triangle(inner + i, outer + i, outer + next);
            mesh.add_triangle(inner + i, outer + next, inner + next);
        }
    }
    painter.add(Shape::mesh(mesh));
}

/// Smooth two-stop anisotropic light beam diamond emanating from star tips, fading exponentially to zero.
fn draw_light_flare_diamond(
    painter: &egui::Painter,
    center: Pos2,
    half_w: f32,
    half_h: f32,
    peak_alpha: f32,
) {
    if peak_alpha <= 0.004 {
        return;
    }
    let mut mesh = egui::Mesh::default();
    let to_col = |k: f32| Color32::from_rgba_unmultiplied(255, 255, 255, ((peak_alpha * k).clamp(0.0, 1.0) * 255.0) as u8);
    let cc = to_col(1.0);
    let cm = to_col(0.36);
    let cz = to_col(0.0);
    let m = 0.42_f32;
    mesh.colored_vertex(center, cc);
    // Inner ring (indices 1..=4)
    mesh.colored_vertex(Pos2::new(center.x, center.y - half_h * m), cm);
    mesh.colored_vertex(Pos2::new(center.x + half_w * m, center.y), cm);
    mesh.colored_vertex(Pos2::new(center.x, center.y + half_h * m), cm);
    mesh.colored_vertex(Pos2::new(center.x - half_w * m, center.y), cm);
    // Outer ring (indices 5..=8)
    mesh.colored_vertex(Pos2::new(center.x, center.y - half_h), cz);
    mesh.colored_vertex(Pos2::new(center.x + half_w, center.y), cz);
    mesh.colored_vertex(Pos2::new(center.x, center.y + half_h), cz);
    mesh.colored_vertex(Pos2::new(center.x - half_w, center.y), cz);
    for i in 0..4u32 {
        let next = (i + 1) % 4;
        let in0 = 1 + i;
        let in1 = 1 + next;
        let out0 = 5 + i;
        let out1 = 5 + next;
        mesh.add_triangle(0, in0, in1);
        mesh.add_triangle(in0, out0, out1);
        mesh.add_triangle(in0, out1, in1);
    }
    painter.add(Shape::mesh(mesh));
}

fn paint_crosshair_reticle(
    painter: &egui::Painter,
    rect: Rect,
    norm_pos: [f32; 2],
    alpha: f32,
    time: f32,
    beat: f32,
    focus_scale: f32,
    slide_speed: f32,
) {
    if alpha <= 0.01 {
        return;
    }
    let scale = (rect.height() / 720.0).clamp(0.72, 1.45);
    let c = Pos2::new(
        rect.left() + norm_pos[0] * rect.width(),
        rect.top() + norm_pos[1] * rect.height(),
    );
    let motion_boost = 1.0 + slide_speed * 0.28;
    let breathe = 1.0 + (time * 3.0).sin() * 0.025 + beat * 0.16;
    let star_r = (23.8 + beat * 3.8 + slide_speed * 2.4) * scale * focus_scale.clamp(0.92, 1.24);

    // Smooth ringless emitted starlight: flares brighter mid-glide and settles softly on arrival.
    draw_radial_light(painter, c, 66.0 * scale * breathe * (0.96 + 0.12 * slide_speed), 0.20 * alpha * motion_boost.min(1.25));
    draw_radial_light(painter, c, 32.0 * scale * breathe * (0.96 + 0.10 * slide_speed), 0.44 * alpha * motion_boost.min(1.22));
    draw_light_flare_diamond(painter, c, 6.2 * scale * breathe, 64.0 * scale * breathe * motion_boost, 0.32 * alpha * motion_boost.min(1.25));
    draw_light_flare_diamond(painter, c, 38.0 * scale * breathe * motion_boost, 5.2 * scale * breathe, 0.20 * alpha * motion_boost.min(1.25));

    // Larger razor-crisp stretched-vertical Gemini star glowing cleanly with no ring around it.
    draw_four_point_star(
        painter,
        c,
        star_r,
        Color32::from_rgba_unmultiplied(255, 255, 255, (254.0 * alpha) as u8),
    );
}

fn draw_four_point_star(painter: &egui::Painter, center: Pos2, radius: f32, color: Color32) {
    if color.a() == 0 || radius <= 0.2 {
        return;
    }
    let a = color.a() as f32;
    // Iconic Gemini-style 4-point star with taller stretched top/bottom needles and curved concave arcs (no halo circle).
    let rx = radius * 0.72;
    let ry = radius * 1.46;
    const TOTAL: usize = 32;
    let mut mesh = egui::Mesh::default();
    mesh.colored_vertex(center, color);
    let tip_col = Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), (a * 0.80) as u8);
    for i in 0..TOTAL {
        let theta = (i as f32 / TOTAL as f32) * std::f32::consts::TAU;
        let ct = theta.cos();
        let st = theta.sin();
        // Superellipse/astroid pinch (`p = 4.2`) forms smooth inward-sweeping Gemini sparkle curves.
        let p = 4.2_f32;
        let x = ct.signum() * ct.abs().powf(p) * rx;
        let y = st.signum() * st.abs().powf(p) * ry;
        let near_tip = ct.abs().max(st.abs()).powi(6);
        let col = if near_tip > 0.45 { tip_col } else { color };
        mesh.colored_vertex(Pos2::new(center.x + x, center.y + y), col);
    }
    for i in 0..(TOTAL as u32) {
        mesh.add_triangle(0, 1 + i, 1 + ((i + 1) % TOTAL as u32));
    }
    painter.add(Shape::mesh(mesh));
    // Crisp pinpoint hot core dot.
    painter.circle_filled(
        center,
        (radius * 0.12).max(0.95),
        Color32::from_rgba_unmultiplied(255, 255, 255, (a.min(255.0)) as u8),
    );
}

fn draw_skip_icon(painter: &egui::Painter, c: Pos2, dir: f32, color: Color32) {
    // Double chevron triangle like Apple Music / macOS player capsule.
    for offset in [-3.5f32, 2.5f32] {
        let ox = offset * dir;
        painter.add(Shape::convex_polygon(
            vec![
                Pos2::new(c.x + ox - 3.0 * dir, c.y - 4.5),
                Pos2::new(c.x + ox + 3.0 * dir, c.y),
                Pos2::new(c.x + ox - 3.0 * dir, c.y + 4.5),
            ],
            color,
            Stroke::NONE,
        ));
    }
}

fn find_active_cluster_and_word(
    clusters: &[ConstellationCluster],
    ms: u64,
) -> Option<(usize, usize)> {
    // Always hand off promptly to the latest cluster that has started (tight 60 ms visual lead so intros never jump early).
    let mut chosen: Option<(usize, usize)> = None;
    for (ci, cl) in clusters.iter().enumerate() {
        let lead = cl.start_ms.saturating_sub(60);
        let tail = cl.end_ms.saturating_add(1600);
        if ms >= lead && ms <= tail {
            let mut wi = 0usize;
            for (i, n) in cl.nodes.iter().enumerate() {
                if ms >= n.start_ms {
                    wi = i;
                }
            }
            chosen = Some((ci, wi));
        }
    }
    chosen
}

fn is_instrumental_break(clusters: &[ConstellationCluster], ms: u64) -> bool {
    let Some(first) = clusters.first() else {
        return true;
    };
    if ms + 3200 < first.start_ms {
        return true;
    }
    for w in clusters.windows(2) {
        let gap = w[1].start_ms.saturating_sub(w[0].end_ms);
        if gap > 3800 && ms > w[0].end_ms + 900 && ms + 900 < w[1].start_ms {
            return true;
        }
    }
    false
}

fn cubic_ease_out(t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    1.0 - (1.0 - t).powi(3)
}

fn fmt_mmss(ms: u64) -> String {
    let s = ms / 1000;
    format!("{}:{:02}", s / 60, s % 60)
}

fn ellipsize(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        s.to_string()
    } else {
        s.chars().take(max_chars.saturating_sub(1)).collect::<String>() + "…"
    }
}

fn font_search_dirs() -> Vec<std::path::PathBuf> {
    let mut dirs = Vec::new();
    if let Some(base) = directories::BaseDirs::new() {
        let data = base.data_local_dir();
        dirs.push(data.join("fonts").join("inter"));
        dirs.push(data.join("fonts"));
        #[cfg(target_os = "macos")]
        dirs.push(base.home_dir().join("Library").join("Fonts"));
        #[cfg(target_os = "windows")]
        dirs.push(data.join("Microsoft").join("Windows").join("Fonts"));
    }
    #[cfg(target_os = "linux")]
    {
        dirs.push("/usr/share/fonts/truetype/inter".into());
        dirs.push("/usr/share/fonts/opentype/inter".into());
        dirs.push("/usr/share/fonts/inter".into());
        dirs.push("/usr/share/fonts/truetype/noto".into());
        dirs.push("/usr/share/fonts/noto".into());
    }
    #[cfg(target_os = "macos")]
    {
        dirs.push("/Library/Fonts".into());
        dirs.push("/System/Library/Fonts/Supplemental".into());
    }
    #[cfg(target_os = "windows")]
    dirs.push("C:\\Windows\\Fonts".into());
    dirs
}

fn find_font_bytes(dirs: &[std::path::PathBuf], filenames: &[&str]) -> Option<Vec<u8>> {
    for name in filenames {
        for dir in dirs {
            let path = dir.join(name);
            if let Ok(bytes) = std::fs::read(path) {
                return Some(bytes);
            }
        }
    }
    None
}

fn install_fonts(ctx: &egui::Context) {
    let mut fonts = FontDefinitions::default();
    let dirs = font_search_dirs();

    let candidates: &[(&str, &[&str])] = &[
        (
            "inter_black",
            &[
                "Inter-Bold.otf",
                "Inter-ExtraBold.otf",
                "Inter-Black.otf",
                "Inter-Bold.ttf",
                "segoeuib.ttf",
                "Arial Bold.ttf",
                "arialbd.ttf",
            ],
        ),
        (
            "inter_medium",
            &[
                "Inter-Medium.otf",
                "Inter-SemiBold.otf",
                "Inter-Medium.ttf",
                "seguisb.ttf",
                "segoeui.ttf",
                "Arial.ttf",
                "arial.ttf",
            ],
        ),
        (
            "inter_semibold",
            &[
                "Inter-SemiBold.otf",
                "Inter-Bold.otf",
                "Inter-SemiBold.ttf",
                "seguisb.ttf",
                "segoeuib.ttf",
                "Arial Bold.ttf",
                "arialbd.ttf",
            ],
        ),
        (
            "inter_reg",
            &["Inter-Regular.otf", "Inter-Regular.ttf", "segoeui.ttf", "Arial.ttf", "arial.ttf"],
        ),
        (
            "serif_clock",
            &[
                "NotoSerifDisplay-CondensedMedium.ttf",
                "NotoSerifDisplay-CondensedSemiBold.ttf",
                "NotoSerifDisplay-Condensed.ttf",
                "NotoSerif-Regular.ttf",
                "georgia.ttf",
                "Georgia.ttf",
            ],
        ),
    ];

    for (name, filenames) in candidates {
        if let Some(bytes) = find_font_bytes(&dirs, filenames) {
            fonts.font_data.insert((*name).to_string(), Arc::new(FontData::from_owned(bytes)));
            fonts
                .families
                .entry(FontFamily::Name((*name).into()))
                .or_default()
                .insert(0, (*name).to_string());
        } else {
            fonts
                .families
                .entry(FontFamily::Name((*name).into()))
                .or_default()
                .push("Ubuntu-Light".to_string());
        }
    }

    if fonts.font_data.contains_key("inter_reg") {
        fonts
            .families
            .entry(FontFamily::Proportional)
            .or_default()
            .insert(0, "inter_reg".to_string());
    }

    // Add Devanagari fallback so Hindi songs never render as tofu boxes on Linux or Windows.
    let fallbacks: &[(&str, &[&str], &[&str])] = &[
        (
            "deva_bold",
            &["NotoSansDevanagari-Bold.ttf", "NirmalaB.ttf", "Nirmala.ttf"],
            &["inter_black"],
        ),
        (
            "deva_semibold",
            &["NotoSansDevanagari-SemiBold.ttf", "NirmalaB.ttf", "Nirmala.ttf"],
            &["inter_semibold", "inter_medium"],
        ),
        (
            "deva_reg",
            &["NotoSansDevanagari-Regular.ttf", "Nirmala.ttf"],
            &["inter_reg"],
        ),
    ];
    for (fname, filenames, targets) in fallbacks {
        if let Some(bytes) = find_font_bytes(&dirs, filenames) {
            fonts.font_data.insert((*fname).to_string(), Arc::new(FontData::from_owned(bytes)));
            for fam in *targets {
                fonts
                    .families
                    .entry(FontFamily::Name((*fam).into()))
                    .or_default()
                    .push((*fname).to_string());
            }
            if *fname == "deva_reg" {
                fonts
                    .families
                    .entry(FontFamily::Proportional)
                    .or_default()
                    .push((*fname).to_string());
            }
        }
    }

    ctx.set_fonts(fonts);
}

fn settings_path() -> Option<std::path::PathBuf> {
    let dirs = directories::ProjectDirs::from("xyz", "constella", "constella")?;
    Some(dirs.config_dir().join("settings.json"))
}

fn load_settings() -> AppSettings {
    settings_path()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_default()
}

fn save_settings(s: &AppSettings) {
    if let Some(p) = settings_path() {
        if let Some(parent) = p.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Ok(raw) = serde_json::to_string_pretty(s) {
            let _ = std::fs::write(p, raw);
        }
    }
}
