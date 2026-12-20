#!/bin/bash
# Install Frame Display on the Steam Frame (user-local; nothing outside $HOME).
#   ./packaging/frame/install.sh              build (if needed) and install
#   ./packaging/frame/install.sh --uninstall  remove it (keeps your saved screen layout)
#   ./packaging/frame/install.sh --uninstall --purge   ...and the layout too
# Options: --steam-library adds it to the Steam library without asking (restarts Steam),
#          --no-steam-library never asks. Without either it asks, if run in a terminal.
#          --autostart: start it with SteamVR. Off for a new install; an update keeps the
#          setting (Settings → Start with SteamVR in its menu switches it).
# The dashboard's "+" menu entry "Frame Display" opens it or brings its menu to you.
set -euo pipefail
repo="$(cd "$(dirname "$0")/../.." && pwd)"
data="$HOME/.local/share/frame-mac-display"
bin="$data/bin/frame-display"
apps="$HOME/.local/share/applications"
icons="$HOME/.local/share/icons/hicolor"
unit_dir="$HOME/.config/systemd/user"
unit=frame-display.service
# The user's own systemd, even from a shell without a session bus set.
export XDG_RUNTIME_DIR="/run/user/$(id -u)"
export DBUS_SESSION_BUS_ADDRESS="unix:path=$XDG_RUNTIME_DIR/bus"
say() { printf '\033[1m==> %s\033[0m\n' "$*"; }

library=ask
autostart=keep
uninstall=false purge=false
for a in "$@"; do
    case "$a" in
        --uninstall) uninstall=true ;;
        --purge) purge=true ;;
        --steam-library) library=yes ;;
        --no-steam-library) library=no ;;
        --autostart) autostart=yes ;;
        *) echo "Unknown option: $a"; exit 2 ;;
    esac
done

# Steam library entry: stopping Steam kills this terminal on the Frame (it runs inside Steam),
# so it's done by add-to-steam.sh in a unit of its own.
steam_library() {
    systemctl --user reset-failed frame-display-steam-library 2>/dev/null || true
    systemd-run --user --quiet --unit=frame-display-steam-library \
        "$data/add-to-steam.sh" "$@" >/dev/null \
        && say "Steam restarts in a moment (VR goes away for about a minute). Log: $data/steam-library.log"
}
in_library() { grep -qs "Frame Display" "$HOME"/.local/share/Steam/userdata/*/config/shortcuts.vdf; }

if $uninstall; then
    say "Removing Frame Display"
    if in_library; then
        echo "The Steam library entry stays until you remove it in Steam (Manage > Remove"
        echo "non-Steam game from your library)."
    fi
    systemctl --user disable --now "$unit" 2>/dev/null || true
    rm -f "$unit_dir/$unit" "$apps/frame-display.desktop"
    for size in 48 128 256 512; do rm -f "$icons/${size}x${size}/apps/frame-display.png"; done
    systemctl --user daemon-reload
    rm -rf "$data"
    $purge && rm -rf "$HOME/.config/frame-mac-display"
    say "Done."
    exit 0
fi

[[ "$(uname -m)" == aarch64 ]] || { echo "This installs the Steam Frame side (aarch64 Linux)."; exit 1; }

# A prebuilt binary next to this script (release tarball), else build from source.
if [[ -x "$repo/frame-display" ]]; then
    src="$repo/frame-display"
else
    say "Building (release)"
    cargo="$(command -v cargo || echo "$HOME/.cargo/bin/cargo")"
    [[ -x "$cargo" ]] || { echo "Rust is needed to build: https://rustup.rs"; exit 1; }
    (cd "$repo" && "$cargo" build --release -p frame-display)
    src="$repo/target/release/frame-display"
fi

say "Program"
was_running=false
systemctl --user is-active --quiet "$unit" && { was_running=true; systemctl --user stop "$unit"; }
install -Dm755 "$src" "$bin.tmp" && mv "$bin.tmp" "$bin"

# The camera helper (window zones). Replaced only when it changed: replacing it loses the
# permission camera-permission.sh gives it.
helper="$data/bin/frame-display-camgrab"
if [[ -x "$repo/frame-display-camgrab" ]]; then
    camgrab="$repo/frame-display-camgrab"
elif [[ -x "$repo/frame/camgrab/build.sh" ]] && command -v cc >/dev/null; then
    camgrab="$("$repo/frame/camgrab/build.sh" | tail -1)"
    camgrab="$repo/frame/camgrab/$camgrab"
else
    camgrab=""
fi
# kept with the program: a release is unpacked to a temporary folder
install -Dm755 "$repo/packaging/frame/camera-permission.sh" "$data/camera-permission.sh"
if [[ -n $camgrab ]]; then
    if ! cmp -s "$camgrab" "$helper"; then
        install -Dm755 "$camgrab" "$helper.tmp" && mv "$helper.tmp" "$helper"
    fi
    if ! getcap "$helper" 2>/dev/null | grep -q cap_sys_ptrace; then
        say "Window zones need the camera permission once: $data/camera-permission.sh"
    fi
fi

say "SteamVR dashboard entry (+ > Frame Display) and icons"
icon="$repo/packaging/icon/icon_1024.png"
py="$(command -v python3)"
for size in 48 128 256 512; do
    mkdir -p "$icons/${size}x${size}/apps"
    "$py" - "$icon" "$icons/${size}x${size}/apps/frame-display.png" "$size" <<'PY' 2>/dev/null \
        || install -Dm644 "$repo/packaging/icon/frame-display.png" "$icons/${size}x${size}/apps/frame-display.png"
import sys
from PIL import Image
Image.open(sys.argv[1]).resize((int(sys.argv[3]),) * 2, Image.LANCZOS).save(sys.argv[2])
PY
done
mkdir -p "$apps"
sed "s|@BINARY@|$bin|" "$repo/packaging/frame/frame-display.desktop" > "$apps/frame-display.desktop.tmp"
chmod 644 "$apps/frame-display.desktop.tmp"; mv "$apps/frame-display.desktop.tmp" "$apps/frame-display.desktop"
command -v update-desktop-database >/dev/null && update-desktop-database "$apps" || true
command -v gtk-update-icon-cache >/dev/null && [[ -f "$icons/index.theme" ]] && gtk-update-icon-cache -q "$icons" || true

say "Steam library artwork"
# drawn by packaging/icon/make_steam_art.py (committed, so no Pillow needed here)
mkdir -p "$data/steam-art"
install -m644 "$repo"/packaging/icon/steam/*.png "$data/steam-art/"
install -m644 "$repo/packaging/frame/steam_shortcut.py" "$data/steam_shortcut.py"
install -m755 "$repo/packaging/frame/add-to-steam.sh" "$data/add-to-steam.sh"
# the menu's Update button runs this (latest release, checksum checked)
install -m755 "$repo/packaging/frame/get.sh" "$data/get.sh"

say "Service (started from the dashboard entry; runs outside Steam)"
mkdir -p "$unit_dir"
sed "s|@BINARY@|$bin|" "$repo/packaging/frame/$unit" > "$unit_dir/$unit"
systemctl --user daemon-reload
# start with SteamVR only if asked to (--autostart) or it did before (an update keeps it); now,
# if SteamVR is running
if [[ $autostart == yes ]]; then
    systemctl --user enable "$unit" 2>/dev/null
fi
if systemctl --user is-enabled --quiet "$unit" 2>/dev/null; then
    starts="It starts by itself whenever SteamVR starts and shows its menu in front of you."
else
    starts="Open it from the SteamVR dashboard: press + and pick \"Frame Display\". To have it
    start with SteamVR, turn on Settings → Start with SteamVR in its menu."
fi
if $was_running || systemctl --user is-active --quiet steamvr.service; then
    systemctl --user start "$unit"
fi

cat <<EOF

Frame Display is installed.
  * $starts
  * On the Mac: install Frame Display from the .dmg, run it (menu bar) and tick "Open at Login".
  * Lost the menu? SteamVR dashboard, press +, pick "Frame Display": it comes to you. The ×
    next to Connect in the menu closes the app.
  * Logs: journalctl --user -u frame-display
  * Remove: bash this installer again with --uninstall
EOF

if [[ $library == ask ]]; then
    if in_library; then
        library=no   # already there (it launches the program installed just now)
    elif [[ -t 0 ]]; then
        echo
        read -r -p "Add Frame Display to your Steam library? Steam restarts (VR goes away for about a minute) [y/N] " reply
        [[ $reply == [yY]* ]] && library=yes
    fi
fi
[[ $library == yes ]] && steam_library
exit 0
