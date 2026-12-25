#!/usr/bin/env bash
# Installs the Alt format wheel + login autostart integration for a built
# Hyprland Converter binary or AppImage, on any Wayland desktop.
#
# Run it inside the desktop you want to set up: desktops that ignore XDG
# autostart entries get a start line in their own config.
#
#   ./install-integration.sh [PATH-TO-EXECUTABLE]
#   ./install-integration.sh --uninstall
#
# Without an argument it uses dist/HyprlandConverter-x86_64.AppImage, then
# target/release/hyprland_converter_gui.
set -euo pipefail

WRAPPER="$HOME/.local/bin/hyprland-converter"
# The wrapper as one word for a shell, which reads most of the lines below.
RUN="$WRAPPER"
if [[ "$RUN" == *[!A-Za-z0-9/._+@-]* ]]; then
    RUN="'$RUN'"
fi
CONFIG_DIR="${XDG_CONFIG_HOME:-$HOME/.config}"
AUTOSTART="$CONFIG_DIR/autostart/hyprland-converter.desktop"
LAUNCHER="$HOME/.local/share/applications/hyprland-converter.desktop"
ICON="$HOME/.local/share/icons/hicolor/512x512/apps/hyprland-converter.png"
SNIPPET="$CONFIG_DIR/hypr/hyprland-converter.lua"
HYPR_LUA="$CONFIG_DIR/hypr/hyprland.lua"
HYPR_CONF="$CONFIG_DIR/hypr/hyprland.conf"
SWAY_CONF="$CONFIG_DIR/sway/config"
LABWC_AUTOSTART="$CONFIG_DIR/labwc/autostart"
NIRI_CONF="$CONFIG_DIR/niri/config.kdl"
SCRIPT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
MARK_START="-- >>> hyprland-converter (auto-installed) START"
MARK_END="-- <<< hyprland-converter (auto-installed) END"
# The same markers for config files with # comments.
HASH_START="# >>> hyprland-converter (auto-installed) START"
HASH_END="# <<< hyprland-converter (auto-installed) END"
SLASH_START="// >>> hyprland-converter (auto-installed) START"
SLASH_END="// <<< hyprland-converter (auto-installed) END"
# niri paints borders as a solid square behind windows, which shows through the
# transparent corners of the wheel.
NIRI_RULE='window-rule {
    match app-id="^hyprland-converter-wheel$"
    open-floating true
    draw-border-with-background false
    focus-ring { off; }
    border { off; }
    shadow { off; }
}'

# Prints hyprland, niri, sway, labwc, kde, gnome, the lowercase name of another
# desktop, or nothing outside a graphical session.
detect_desktop() {
    local names=":${XDG_CURRENT_DESKTOP:-}:"
    names="${names,,}"
    if [ -n "${HYPRLAND_INSTANCE_SIGNATURE:-}" ]; then
        echo hyprland
    elif [ -n "${NIRI_SOCKET:-}" ]; then
        echo niri
    elif [ -n "${SWAYSOCK:-}" ]; then
        echo sway
    elif [ -n "${LABWC_PID:-}" ] || [[ "$names" == *:labwc:* ]]; then
        echo labwc
    elif [[ "$names" == *:kde:* ]]; then
        echo kde
    elif [[ "$names" == *:gnome:* ]]; then
        echo gnome
    else
        names="${names#:}"
        echo "${names%%:*}"
    fi
}

backup() {
    cp "$1" "$1.bak.$(date +%Y%m%d%H%M%S)"
}

# add_block FILE START END TEXT: appends a marked block once.
add_block() {
    local file="$1" start="$2" end="$3" line="$4"
    if [ -f "$file" ]; then
        grep -qF -- "$start" "$file" && return 0
        backup "$file"
    fi
    printf '\n%s\n%s\n%s\n' "$start" "$line" "$end" >> "$file"
}

# remove_block FILE START END: undoes add_block.
remove_block() {
    local file="$1" start="$2" end="$3"
    [ -f "$file" ] && grep -qF -- "$start" "$file" || return 0
    backup "$file"
    python3 - "$file" "$start" "$end" <<'PY'
import sys
path, start, end = sys.argv[1:4]
with open(path, encoding="utf-8") as handle:
    text = handle.read()
while start in text:
    before, _, rest = text.partition(start)
    _, found, after = rest.partition(end)
    if not found:
        sys.exit(f"{path}: the end marker is missing; remove the block by hand")
    text = before.rstrip() + "\n" + after.lstrip("\n")
with open(path, "w", encoding="utf-8") as handle:
    handle.write(text.strip("\n") + "\n")
print(f"Removed the Hyprland Converter block from {path}")
PY
}

reload_hyprland() {
    if [ -n "${HYPRLAND_INSTANCE_SIGNATURE:-}" ] && command -v hyprctl >/dev/null 2>&1; then
        hyprctl reload >/dev/null 2>&1 || true
        sleep 0.4
        local errors
        errors="$(hyprctl configerrors 2>/dev/null || true)"
        if [ -n "$errors" ]; then
            echo "Hyprland reported config errors:" >&2
            echo "$errors" >&2
        else
            echo "Hyprland config reloaded with no errors."
        fi
    fi
}

stop_daemon() {
    local socket="${XDG_RUNTIME_DIR:-/tmp}/hyprland-converter.sock"
    if [ -S "$socket" ]; then
        python3 - "$socket" <<'PY' 2>/dev/null || true
import socket, sys
s = socket.socket(socket.AF_UNIX)
s.connect(sys.argv[1])
s.sendall(b"quit")
s.shutdown(socket.SHUT_WR)
s.close()
PY
        # The daemon removes its socket when it exits. Wait for that, so it
        # cannot delete the socket of a newly started daemon.
        for _ in $(seq 20); do
            [ -S "$socket" ] || return 0
            sleep 0.05
        done
        rm -f "$socket"
    fi
}

if [ "${1:-}" = "--uninstall" ]; then
    stop_daemon
    rm -f "$WRAPPER" "$AUTOSTART" "$LAUNCHER" "$ICON" "$SNIPPET"
    remove_block "$HYPR_LUA" "$MARK_START" "$MARK_END"
    for config in "$HYPR_CONF" "$SWAY_CONF" "$LABWC_AUTOSTART"; do
        remove_block "$config" "$HASH_START" "$HASH_END"
    done
    remove_block "$NIRI_CONF" "$SLASH_START" "$SLASH_END"
    reload_hyprland
    echo "Hyprland Converter integration removed."
    exit 0
fi

APP="${1:-}"
if [ -z "$APP" ]; then
    if [ -x "$SCRIPT_DIR/dist/HyprlandConverter-x86_64.AppImage" ]; then
        APP="$SCRIPT_DIR/dist/HyprlandConverter-x86_64.AppImage"
    elif [ -x "$SCRIPT_DIR/target/release/hyprland_converter_gui" ]; then
        APP="$SCRIPT_DIR/target/release/hyprland_converter_gui"
    fi
fi

if [ -z "$APP" ] || [ ! -x "$APP" ]; then
    echo "Usage: $0 [PATH-TO-EXECUTABLE]" >&2
    echo "Build the app first (./build-appimage.sh)." >&2
    exit 1
fi

APP="$(readlink -f "$APP")"
mkdir -p "$(dirname "$WRAPPER")" "$(dirname "$AUTOSTART")" \
    "$(dirname "$LAUNCHER")" "$(dirname "$ICON")"

ICON_NAME="applications-graphics"
if [ -f "$SCRIPT_DIR/assets/hyprland-converter.png" ]; then
    cp "$SCRIPT_DIR/assets/hyprland-converter.png" "$ICON"
    ICON_NAME="hyprland-converter"
fi

cat > "$WRAPPER" <<EOF
#!/bin/sh
# The running daemon links to its unpacked program, which starts much faster
# than the AppImage.
running="\${XDG_RUNTIME_DIR:-/tmp}/hyprland-converter.run"
[ "\$1" != --daemon ] && [ -x "\$running" ] && exec "\$running" "\$@"
exec "$APP" "\$@"
EOF
chmod +x "$WRAPPER"

cat > "$LAUNCHER" <<EOF
[Desktop Entry]
Type=Application
Name=Hyprland Converter
Comment=Convert images, audio, video and 3D models
Exec="$WRAPPER"
Icon=$ICON_NAME
Terminal=false
Categories=Utility;Graphics;AudioVideo;
StartupWMClass=hyprland-converter-wheel
EOF

cat > "$AUTOSTART" <<EOF
[Desktop Entry]
Type=Application
Name=Hyprland Converter Daemon
Comment=Keeps the Alt wheels ready and adds a tray icon
Exec="$WRAPPER" --daemon
Terminal=false
NoDisplay=true
X-GNOME-Autostart-enabled=true
EOF

# Hyprland with a Lua config handles the Alt gestures itself. The daemon stops
# watching the keyboard when this snippet exists, so only write it where it is
# going to be loaded.
install_hyprland_lua() {
cat > "$SNIPPET" <<EOF
-- Hyprland Converter integration (generated by install-integration.sh).
-- Hold Alt while a file is selected in any graphical file manager, or after
-- copying a file anywhere, to open the radial format wheel around the mouse
-- cursor. Double-tap Alt to open the YouTube downloader wheel instead.
local converter = "$RUN"

-- Keep the wheel floating so it stays centered on the cursor instead of tiling.
hl.window_rule({
    name = "hyprland-converter-wheel",
    match = { class = "^(hyprland-converter-wheel)$" },
    float = true,
    no_anim = true,
})

-- Holding Alt for 450 ms opens the format wheel, a double tap opens the link
-- wheel. Any other key, mouse button or scroll while Alt is down cancels the
-- gesture, so Alt+Tab, Alt+drag and the like open nothing.
local HOLD_MS = 450
local TAP_MS = 450

local hold_timer = nil
local tap_timer = nil
local last_code = nil -- keycode of the latest key press
local alt_code = nil -- keycode that produces Alt_L in this layout
local held_buttons = {}

local function cancel_alt()
    if hold_timer then
        hold_timer:set_enabled(false)
        hold_timer = nil
    end
    if tap_timer then
        tap_timer:set_enabled(false)
        tap_timer = nil
    end
end

local function alt_press()
    -- The key event runs before the bind, so the latest key is Alt itself.
    -- Learning it from there also works on remapped keyboards.
    alt_code = last_code
    if hold_timer then
        return
    end
    if next(held_buttons) then
        cancel_alt() -- already dragging
        return
    end
    hold_timer = hl.timer(function()
        hold_timer = nil
        cancel_alt() -- a hold is never half of a double tap
        hl.exec_cmd(converter .. " --trigger")
    end, { timeout = HOLD_MS, type = "oneshot" })
end

local function alt_release()
    -- No pending hold means it already fired or was cancelled. This also
    -- ignores duplicate releases from input methods.
    if not hold_timer then
        return
    end
    hold_timer:set_enabled(false)
    hold_timer = nil
    if tap_timer then
        tap_timer:set_enabled(false)
        tap_timer = nil
        hl.exec_cmd(converter .. " --links")
    else
        tap_timer = hl.timer(function()
            tap_timer = nil
        end, { timeout = TAP_MS, type = "oneshot" })
    end
end

-- Alt is bound as a raw keysym instead of a modifier: Hyprland only delivers
-- bind events for modifier keys that way. The press bind only fires with no
-- other modifier held, which is what we want.
hl.bind("Alt_L", alt_press, {
    non_consuming = true,
    description = "Converter: hold or double-tap Alt to open a wheel",
})

if hl.is_key_down then
    -- The release comes from the key event, not from a release bind: Hyprland
    -- drops the release bind once another bind used a key during the hold,
    -- which would leave the gesture state stuck. The key event is never
    -- shadowed and also sees every other key, so those cancel the gesture.
    hl.on("input.keyboard.key", function(code, _, state)
        if state == 1 then
            last_code = code
            if code ~= alt_code then
                cancel_alt()
            end
        elseif code == alt_code then
            alt_release()
        end
    end)
else
    -- Hyprland 0.55 has no key event; other keys cannot cancel there unless
    -- their binds call hyprland_converter_cancel_alt.
    hl.bind("Alt_L", alt_release, {
        release = true,
        non_consuming = true,
        description = "Converter: Alt released",
    })
end

-- A wheel that is open closes when the click is outside it, but a program
-- cannot see a click that goes to another window. So every wheel gets SIGURG
-- at each press (it does nothing to a wheel of an older version), and works out
-- whether the press was its own. Nothing is started while no wheel is open.
local WHEEL_CLASS = "hyprland-converter-wheel"

local function tell_wheels_about_click()
    if not hl.get_windows then
        return
    end
    pcall(function()
        -- The filter may match more than the class, so compare it again.
        for _, window in ipairs(hl.get_windows({ class = WHEEL_CLASS })) do
            local pid = tonumber(window.pid)
            if window.class == WHEEL_CLASS and pid and pid > 0 then
                hl.exec_cmd(string.format("kill -URG %d", pid))
            end
        end
    end)
end

-- There is no Lua mouse event. Passive binds see every click without
-- swallowing it; locked and dont_inhibit make sure a release is not missed.
for _, button in ipairs({ "mouse:272", "mouse:273", "mouse:274" }) do
    hl.bind(button, function()
        held_buttons[button] = true
        cancel_alt()
        tell_wheels_about_click()
    end, {
        non_consuming = true,
        ignore_mods = true,
        locked = true,
        dont_inhibit = true,
        description = "Converter: mouse button cancels the Alt gesture",
    })
    hl.bind(button, function()
        held_buttons[button] = nil
    end, {
        release = true,
        non_consuming = true,
        ignore_mods = true,
        locked = true,
        dont_inhibit = true,
        description = "Converter: mouse button released",
    })
end
for _, wheel in ipairs({ "mouse_up", "mouse_down" }) do
    hl.bind("ALT + " .. wheel, cancel_alt, {
        non_consuming = true,
        description = "Converter: scrolling cancels the Alt gesture",
    })
end

-- Existing configs call this from their own Alt binds; keep the name.
_G.hyprland_converter_cancel_alt = cancel_alt

-- Keep a warm background process so the wheel opens without a cold start.
hl.on("hyprland.start", function()
    hl.exec_cmd(converter .. " --daemon >/dev/null 2>&1")
end)
EOF

if [ "$CONFIG_DIR" = "$HOME/.config" ]; then
    LOAD_SNIPPET='pcall(dofile, os.getenv("HOME") .. "/.config/hypr/hyprland-converter.lua")'
else
    LOAD_SNIPPET="pcall(dofile, \"$SNIPPET\")"
fi
add_block "$HYPR_LUA" "$MARK_START" "$MARK_END" "$LOAD_SNIPPET"
}

DESKTOP="$(detect_desktop)"
# Outside a session, set up Hyprland when it is configured.
if [ -z "$DESKTOP" ] && { [ -f "$HYPR_LUA" ] || [ -f "$HYPR_CONF" ]; }; then
    DESKTOP=hyprland
fi

CONFIG="" # the desktop's own config, when it was changed
NOTES=()
GESTURES=daemon
case "$DESKTOP" in
    hyprland)
        if [ -f "$HYPR_LUA" ]; then
            install_hyprland_lua
            CONFIG="$HYPR_LUA (sources $SNIPPET)"
            GESTURES=compositor
        else
            rm -f "$SNIPPET"
            if [ -f "$HYPR_CONF" ]; then
                add_block "$HYPR_CONF" "$HASH_START" "$HASH_END" "exec-once = $RUN --daemon"
                CONFIG="$HYPR_CONF"
            else
                NOTES+=("No Hyprland config found; start \"$RUN --daemon\" from yours.")
            fi
        fi
        reload_hyprland
        ;;
    sway)
        if [ -f "$SWAY_CONF" ]; then
            add_block "$SWAY_CONF" "$HASH_START" "$HASH_END" "exec $RUN --daemon"
            CONFIG="$SWAY_CONF"
        else
            # A new file would replace the system-wide config.
            NOTES+=("Add this line to your Sway config: exec $RUN --daemon")
        fi
        ;;
    labwc)
        mkdir -p "$(dirname "$LABWC_AUTOSTART")"
        # The user's file replaces the system-wide one, so start from a copy.
        if [ ! -e "$LABWC_AUTOSTART" ] && [ -f /etc/xdg/labwc/autostart ]; then
            cp /etc/xdg/labwc/autostart "$LABWC_AUTOSTART"
        fi
        add_block "$LABWC_AUTOSTART" "$HASH_START" "$HASH_END" "$RUN --daemon >/dev/null 2>&1 &"
        CONFIG="$LABWC_AUTOSTART"
        ;;
    river)
        NOTES+=("Add this line to $CONFIG_DIR/river/init: $RUN --daemon &")
        ;;
    wayfire)
        NOTES+=("Add this line to [autostart] in $CONFIG_DIR/wayfire.ini: converter = $RUN --daemon")
        ;;
    niri)
        if [ -f "$NIRI_CONF" ]; then
            add_block "$NIRI_CONF" "$SLASH_START" "$SLASH_END" "$NIRI_RULE"
            CONFIG="$NIRI_CONF"
        else
            NOTES+=("Add this to your niri config to hide the border around the wheel:
$NIRI_RULE")
        fi
        NOTES+=("If you start niri without niri-session, add to $CONFIG_DIR/niri/config.kdl: spawn-at-startup \"$WRAPPER\" \"--daemon\"")
        ;;
    gnome)
        NOTES+=("GNOME hides the focused window: copy a file with Ctrl+C before holding Alt.")
        NOTES+=("The tray icon needs the AppIndicator extension.")
        ;;
esac

if [ "$DESKTOP" = kde ]; then
    NOTES+=("Plasma 6.1 and newer need no permission for the Alt gestures. If they do not work, or to read the selection, right-click the tray icon and choose \"Set up the Alt gestures…\": it asks once for your password.")
elif [ "$GESTURES" = daemon ] && [ "$(id -u)" != 0 ] && ! id -nG | tr ' ' '\n' | grep -qx input; then
    NOTES+=("The Alt gestures need read access to the keyboard. Right-click the tray icon and choose
    \"Set up the Alt gestures…\", or run this and log in again:
      sudo usermod -aG input $(id -un)
    Any program you run can then read the keyboard. To avoid that, bind keys to
    \"$RUN --trigger\" and \"$RUN --links\" in your desktop's settings.")
fi
command -v wl-paste >/dev/null 2>&1 ||
    NOTES+=("Install wl-clipboard: the wheels read the selected file and links from the clipboard.")
command -v ffmpeg >/dev/null 2>&1 || NOTES+=("Install ffmpeg to convert audio and video.")
command -v yt-dlp >/dev/null 2>&1 || NOTES+=("Install yt-dlp to download YouTube links.")

stop_daemon
setsid "$WRAPPER" --daemon >/dev/null 2>&1 < /dev/null &

echo
echo "Installed for ${DESKTOP:-an unknown desktop}:"
echo "  wrapper:    $WRAPPER -> $APP"
echo "  launcher:   $LAUNCHER"
echo "  autostart:  $AUTOSTART"
[ -z "$CONFIG" ] || echo "  config:     $CONFIG"
if [ "${#NOTES[@]}" -gt 0 ]; then
    echo
    echo "Still to do or know:"
    printf '  - %s\n' "${NOTES[@]}"
fi
echo
echo "Usage: select a file in your file manager (or copy one anywhere), then hold Alt"
echo "       until the wheel appears."
echo "       Or double-tap Alt anywhere to download a YouTube link."
echo "The app now lives in your system tray. Left-click the tray icon for the"
echo "YouTube wheel; right-click it for Convert a file… or Quit."
echo "Remove with: $0 --uninstall"
