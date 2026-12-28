# Constella

A lightweight, pure-Rust constellation synced-lyrics visualizer and Wayland desktop wallpaper. Every lyric phrase grows organically across the sky behind a sliding, light-emitting Gemini star with curved Bézier motion, smooth comet ribbons, and live millisecond sync.

## Features

- **Organic Live-Drawn Constellations** — Free-flowing, unscripted left-to-right star layouts with curved Bézier arcs, tapered dual-layer comet ribbons, glowing passed stars, and a ringless light-emitting Gemini star.
- **High-Precision Automatic Sync**
  1. Local overrides: Tap-Sync custom files (`~/.config/constella/custom_lyrics/`) and drop-in `.ttml` / `.lrc` files (`~/.config/constella/lyrics/`).
  2. **BetterLyrics** (Word & Line TTML, with `hi-Latn` Romanized Hindi preference).
  3. **Binilyrics (`lrc.red`)** TTML fallback.
  4. **LRCLIB** (`hasWordSync` + `lyricsfile` YAML word-by-word sync, `[offset:]` LRC parsing, strict duration matching, and track-median vocal-hum/hold rebalancing).
- **Zero-Drift Timing** — Sub-millisecond phase-locked playback clock, D-Bus `PropertiesChanged` / `Seeked` signals on Linux, and automatic Bluetooth A2DP latency compensation (`pactl`).
- **Built-in Tap-Sync Mode** — For rare acoustic/unplugged/reel versions with no public timestamps, tap `Space` line-by-line or word-by-word once and save permanently.
- **Official Spotify Connect (OAuth 2.0 PKCE)** — Follow and control playback on phone, web player, speakers, Windows, or macOS without private cookies or secrets.
- **Multiple Visual Modes** — `HomeWallpaper` (transparent live-wallpaper overlay on Wayland layer-shell), `AlbumTint`, `RawCover`, `Crimson`, and `Monochrome`.

## Platform Compatibility

| Platform | Window Mode (`--window`) | Wallpaper Mode (`--wallpaper`) | Playback Link | Beat Reactivity |
| --- | --- | --- | --- | --- |
| **Linux (Niri)** | Yes | Yes (auto-hides behind open apps) | MPRIS2 live signals + Spotify Connect | Optional `cava` |
| **Linux (Hyprland / Sway / River / wlroots)** | Yes | Yes (`zwlr_layer_shell_v1` bottom layer) | MPRIS2 live signals + Spotify Connect | Optional `cava` |
| **Linux (GNOME / X11)** | Yes | Falls back to window mode | MPRIS2 live signals + Spotify Connect | Optional `cava` |
| **Windows 10 / 11** | Yes | Not yet (use `F`/`F11` fullscreen) | Official Spotify Connect (OAuth PKCE) | Ambient fallback |
| **macOS** | Yes | Not yet (use `F`/`F11` fullscreen) | Official Spotify Connect (OAuth PKCE) | Ambient fallback |

## Install

### Option 1 — Prebuilt Apps (GitHub Releases)

Download the archive for your OS from the **Releases** page (built automatically by GitHub Actions on every `v*` tag):

- **Windows (`constella-windows-x86_64.zip`)**: Extract and run `constella.exe`.
- **Linux (`constella-linux-x86_64.tar.gz`)**:
  ```bash
  tar -xzf constella-linux-x86_64.tar.gz
  ./install.sh
  # Or on Niri Wayland, also enable the auto-starting wallpaper daemon:
  ./install.sh --enable-niri-service
  ```
- **macOS (`constella-macos-arm64.tar.gz`)**: Extract and run `./constella`.

### Option 2 — Build from Source (Rust 1.81+)

```bash
git clone <your-repo-url>
cd constella
cargo build --release
```

On **Linux**, you can install the desktop launcher and icon right away with:

```bash
./packaging/linux/install.sh
# Add --enable-niri-service if you use Niri Wayland
```

Optional Linux runtime tools: `cava` (PipeWire beat reactivity), `pactl` (Bluetooth A2DP delay detection). On **Windows** and **macOS**, double-click the compiled binary in `target/release/`.

> **Note:** On Windows/macOS, the GLSL backdrop uses `#version 300 es` (supported by modern OpenGL 4.3+ drivers with `ARB_ES3_compatibility`). Install the [Inter](https://rsms.me/inter/) font for the sharpest typography; otherwise Constella automatically falls back to your system sans font (Segoe UI / Arial / Noto / bundled font).

## Spotify Connect Setup (Optional on Linux, Required on Windows / macOS)

Constella uses the official Spotify Web API with **OAuth 2.0 PKCE** — no client secret is needed or bundled:

1. Create a free app in the [Spotify Developer Dashboard](https://developer.spotify.com/dashboard).
2. Add this exact **Redirect URI**:
   ```
   http://127.0.0.1:43821/callback
   ```
3. Open Constella (`Aa` button in the bottom-right corner) → **Spotify Connect (OAuth PKCE)**.
4. Paste your **Client ID** and click **Connect Spotify**.

Tokens are stored locally on your machine with `0600` permissions (on Linux: `~/.config/constella/spotify.json`). Spotify's official API does not provide lyrics, so lyrics always come from BetterLyrics / Binilyrics / LRCLIB / local files. Remote playback control requires Spotify Premium.

## Custom Sync & Local Lyrics

- **Tap-Sync**: Open `Aa` → **Tap Line** or **Tap Word**, press `Space` as each line/word is sung (`Backspace` to undo, `Esc` to cancel). Saved to your config's `custom_lyrics/` folder and hot-reloaded live onto the wallpaper daemon.
- **Drop-in `.lrc` / `.ttml`**: Click `Aa` → **Open Folder** (`~/.config/constella/lyrics/` on Linux) and drop `<SpotifyTrackID>.ttml`, `<Artist> - <Title>.lrc`, or `<Title>.lrc`.

## Keyboard Shortcuts (Window Mode)

| Key | Action |
| --- | --- |
| `Space` | Play / Pause (or stamp beat during Tap-Sync) |
| `←` / `→` | Previous / Next track |
| `[` / `]` | Adjust lyric sync offset (`±50 ms`) |
| `A` | Toggle Settings (`Aa`) popover |
| `C` | Toggle Album Card / Auto Lyrics |
| `M` | Cycle visual mode |
| `D` | Toggle built-in Demo Mode |
| `F` / `F11` | Toggle Fullscreen |
| `Esc` | Close popover / exit fullscreen / cancel Tap-Sync |

## Project Structure

```text
constella/
├── .github/
│   └── workflows/
│       └── release.yml        # Automated CI & Linux/Windows/macOS release builds
├── .gitignore
├── Cargo.toml                 # Cross-platform dependencies & target gates
├── Cargo.lock
├── LICENSE                    # MIT license
├── README.md
├── assets/
│   └── constella.svg          # Vector application icon
├── packaging/
│   └── linux/
│       └── install.sh         # Installs binary, icon, desktop entry & optional Niri unit
└── src/
    ├── main.rs                # Entrypoint (Linux wallpaper vs. cross-platform window)
    ├── app.rs                 # Shared renderer, animations, settings popover & Tap-Sync UI
    ├── artwork.rs             # Album cover fetching, blur & mood palette extraction
    ├── audio.rs               # Optional Linux `cava` beat monitor (ambient fallback elsewhere)
    ├── layout.rs              # Organic free-flowing constellation vertex generator
    ├── lyrics.rs              # Local overrides, BetterLyrics, Binilyrics & LRCLIB word sync
    ├── model.rs               # Shared track, lyric, settings & playback snapshot types
    ├── mpris.rs               # Linux D-Bus/MPRIS2 live signals + Bluetooth delay detection
    ├── niri.rs                # Niri IPC listener (auto-hide wallpaper behind open apps)
    ├── player_cross.rs        # Windows/macOS playback backend (Spotify Connect)
    ├── shader.rs              # OpenGL ES 3.0 backdrop veil, spotlight halo & rounded border
    ├── spotify_api.rs         # Official Spotify Web API OAuth 2.0 PKCE + Connect controls
    └── wallpaper.rs           # Linux Wayland `zwlr_layer_shell_v1` + EGL surface host
```

## License

[MIT](LICENSE)
