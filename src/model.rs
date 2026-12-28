use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrackInfo {
    pub player_bus: String,
    pub player_name: String,
    pub player_identity: String,
    pub track_url: String,
    pub track_id: String,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub art_url: String,
    pub duration_ms: u64,
}

impl TrackInfo {
    pub fn cache_key(&self) -> String {
        format!(
            "{}::{}::{}",
            self.artist.to_lowercase().trim(),
            self.title.to_lowercase().trim(),
            self.duration_ms / 1000
        )
    }

    pub fn is_spotify(&self) -> bool {
        let bus = self.player_bus.to_lowercase();
        let ident = self.player_identity.to_lowercase();
        let url = self.track_url.to_lowercase();
        let art = self.art_url.to_lowercase();
        bus.contains("spotify")
            || ident == "spotify"
            || url.contains("open.spotify.com")
            || art.contains("scdn.co")
            || art.contains("spotifycdn.com")
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlaybackStatus {
    Playing,
    Paused,
    Stopped,
}

#[derive(Debug, Clone)]
pub struct PlayerSnapshot {
    pub available_players: Vec<(String, String, PlaybackStatus)>,
    pub track: Option<TrackInfo>,
    pub status: PlaybackStatus,
    pub position_ms: u64,
    /// Instant monotonic epoch (seconds since app start) when position_ms was sampled.
    pub sampled_at_sec: f64,
    pub can_seek: bool,
    /// Estimated audio sink output delay (e.g. ~180 ms on Bluetooth A2DP) to keep visuals locked to heard audio.
    pub audio_latency_ms: u64,
    /// Human-readable active link badge (e.g. "MPRIS · live signals" or "Spotify Connect").
    pub link_label: String,
    #[allow(dead_code)]
    pub device_name: String,
    pub shuffle: Option<bool>,
    pub loop_status: String,
    pub volume: Option<f64>,
    pub via_connect: bool,
}

impl Default for PlayerSnapshot {
    fn default() -> Self {
        Self {
            available_players: Vec::new(),
            track: None,
            status: PlaybackStatus::Stopped,
            position_ms: 0,
            sampled_at_sec: 0.0,
            can_seek: false,
            audio_latency_ms: 0,
            link_label: String::new(),
            device_name: String::new(),
            shuffle: None,
            loop_status: String::new(),
            volume: None,
            via_connect: false,
        }
    }
}

#[derive(Debug, Clone)]
pub enum TransportCmd {
    PlayPause,
    Next,
    Previous,
    SeekToMs(u64),
    SelectPlayer(Option<String>),
    ToggleShuffle,
    CycleLoop,
    SetVolume(f64),
    FocusOrLaunchSpotify,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LyricWord {
    pub text: String,
    pub start_ms: u64,
    pub end_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LyricLine {
    pub start_ms: u64,
    pub end_ms: u64,
    pub words: Vec<LyricWord>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TimingPrecision {
    Word,
    LineInterpolated,
    Plain,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LyricTrack {
    pub source: String,
    pub precision: TimingPrecision,
    pub instrumental: bool,
    pub lines: Vec<LyricLine>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ColorMode {
    HomeWallpaper,
    AlbumTint,
    RawCover,
    Crimson,
    Monochrome,
}

impl ColorMode {
    pub fn label(self) -> &'static str {
        match self {
            ColorMode::HomeWallpaper => "Home Wallpaper",
            ColorMode::AlbumTint => "Album Tint",
            ColorMode::RawCover => "Raw Cover",
            ColorMode::Crimson => "Crimson",
            ColorMode::Monochrome => "Monochrome",
        }
    }

    pub fn next(self) -> Self {
        match self {
            ColorMode::HomeWallpaper => ColorMode::AlbumTint,
            ColorMode::AlbumTint => ColorMode::RawCover,
            ColorMode::RawCover => ColorMode::Crimson,
            ColorMode::Crimson => ColorMode::Monochrome,
            ColorMode::Monochrome => ColorMode::HomeWallpaper,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AppSettings {
    pub color_mode: ColorMode,
    pub blur_amount: f32,
    pub border_glow: f32,
    pub show_clock: bool,
    pub show_constellation_links: bool,
    pub lyric_offset_ms: i64,
    pub audio_reactive: bool,
    pub word_scale: f32,
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            color_mode: ColorMode::HomeWallpaper,
            blur_amount: 0.45,
            border_glow: 1.0,
            show_clock: true,
            show_constellation_links: true,
            lyric_offset_ms: 0,
            audio_reactive: true,
            word_scale: 1.0,
        }
    }
}

#[derive(Debug, Clone)]
pub struct DecodedArtwork {
    pub art_url: String,
    /// Full-resolution (clamped <= 512px) RGBA for the crisp card & corner thumbnail.
    pub crisp_rgba: Vec<u8>,
    pub crisp_w: u32,
    pub crisp_h: u32,
    /// Pre-blurred RGBA (~160px wide) for silky-smooth shader backdrop without heavy per-pixel taps.
    pub blur_rgba: Vec<u8>,
    pub blur_w: u32,
    pub blur_h: u32,
    /// Rich mood tint extracted from album cover (RGB 0..1).
    pub mood_rgb: [f32; 3],
    /// Bright accent extracted from album cover (RGB 0..1).
    pub accent_rgb: [f32; 3],
}

#[derive(Debug, Clone, Copy, Default)]
pub struct AudioLevels {
    pub bass: f32,
    pub mid: f32,
    pub treble: f32,
    pub beat: f32,
    pub active: bool,
}
