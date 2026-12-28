#!/usr/bin/env bash
set -euo pipefail

ENABLE_NIRI_SERVICE=0
for arg in "$@"; do
  case "$arg" in
    --enable-niri-service) ENABLE_NIRI_SERVICE=1 ;;
    -h|--help)
      echo "Usage: $0 [--enable-niri-service]"
      echo "Installs Constella into ~/.local/bin, ~/.local/share/applications, and ~/.local/share/icons."
      echo "Pass --enable-niri-service to install and enable the Niri Wayland wallpaper user unit."
      exit 0
      ;;
  esac
done

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"

if [[ -f "$SCRIPT_DIR/constella" ]]; then
  BIN_SRC="$SCRIPT_DIR/constella"
  ICON_SRC="$SCRIPT_DIR/constella.svg"
else
  REPO_ROOT="$(cd "$SCRIPT_DIR/../.." && pwd)"
  cargo build --release --manifest-path "$REPO_ROOT/Cargo.toml"
  BIN_SRC="$REPO_ROOT/target/release/constella"
  ICON_SRC="$REPO_ROOT/assets/constella.svg"
fi

install -Dm755 "$BIN_SRC" "$HOME/.local/bin/constella"
install -Dm644 "$ICON_SRC" "$HOME/.local/share/icons/hicolor/scalable/apps/constella.svg"

mkdir -p "$HOME/.local/share/applications"
cat > "$HOME/.local/share/applications/constella.desktop" <<EOF
[Desktop Entry]
Type=Application
Name=Constella
Comment=Constellation synced lyrics visualizer and wallpaper
Exec=$HOME/.local/bin/constella --window
Icon=constella
Terminal=false
Categories=AudioVideo;Audio;Player;
StartupWMClass=xyz.constella.App
EOF

if command -v update-desktop-database >/dev/null 2>&1; then
  update-desktop-database "$HOME/.local/share/applications" >/dev/null 2>&1 || true
fi

if [[ "$ENABLE_NIRI_SERVICE" -eq 1 ]]; then
  mkdir -p "$HOME/.config/systemd/user"
  cat > "$HOME/.config/systemd/user/constella.service" <<'EOF'
[Unit]
Description=Constella Spotify Home-Screen Lyrics Wallpaper (Niri only)
ConditionEnvironment=XDG_CURRENT_DESKTOP=niri
After=graphical-session.target niri.service
PartOf=graphical-session.target

[Service]
Type=simple
ExecStart=%h/.local/bin/constella --wallpaper
Restart=on-failure
RestartSec=2

[Install]
WantedBy=niri.service
EOF
  systemctl --user daemon-reload
  systemctl --user enable --now constella.service
  echo "Enabled constella.service for Niri."
fi

echo "Installed Constella to $HOME/.local/bin/constella"
echo "Launch from your app menu, or run: constella --window (or constella --wallpaper on Wayland layer-shell)."
