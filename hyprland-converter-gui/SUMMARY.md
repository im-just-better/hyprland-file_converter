# Hyprland Converter - Project Summary

## Overview

A tray-resident, wheel-only file converter for Wayland desktops, built with
`eframe`/`egui`. There is no full converter window. The app runs as a
background daemon with a StatusNotifier tray icon, and all interaction happens
through radial wheels:

- **Hold Alt** with a file selected in any graphical file manager: radial format wheel
- **Double-tap Alt** anywhere: YouTube link downloader wheel
- **Drag a file** onto the link wheel: switches to the format ring for that file
- **Tray menu**: open the link wheel, pick a file, or quit

It ships as a self-contained AppImage.

<img src="assets/wheel.png" alt="Format wheel for an image" width="360">

## Features

1. **Tray daemon**
   - No-argument launch starts the daemon and registers a tray icon
   - Left-click opens the YouTube link wheel
   - Right-click offers *Open YouTube link wheel*, *Convert a file…*, *Quit*
   - Optional XDG autostart entry, plus start hooks for Hyprland, Sway and labwc
   - Exits cleanly on *Quit* or `--uninstall`

2. **Alt format wheel**
   - Captures the focused file manager's selection via `text/uri-list`
   - Radial format ring at the cursor, with the file name in the center
   - Only valid target formats for the input kind
   - Safe output naming (`_converted` suffix, never overwrites existing files)
   - GIF length chooser for video → GIF
   - Live ffmpeg progress in the center
   - `Esc` closes the wheel and cancels a running conversion

3. **YouTube link wheel**
   - Double-tap Alt; a clipboard URL is filled in automatically
   - Downloads MP3, MP4 (up to 1080p) or MP4 720p with `yt-dlp`
   - Files land in the user's download folder as `<title> [<video-id>].<ext>`
   - Live download progress
   - Dropping a file switches the same window to the format wheel

4. **Conversions**
   - Images through the `image` crate
   - Audio/video through the system `ffmpeg`
   - Video → GIF and video → audio extraction
   - 3D models through pure-Rust crates (OBJ/STL/PLY/glTF/GLB)
   - Conversions and downloads run on worker threads

5. **Presentation**
   - Light, frameless, transparent window: white backdrop with a soft shadow and
     grey ring and center surfaces
   - Monochrome theme with anti-aliased rounded ring segments, progress bar and
     status messages
   - Bundled icon used for the tray and the desktop entry

## Technical implementation

### Dependencies
- `eframe` / `egui` 0.24: wheel window, UI and theming
- `image` 0.25: image decoding and conversion
- `ksni` 0.3: KDE/freedesktop StatusNotifier tray icon (blocking API,
  `async-io` runtime)
- `rfd` 0.12: file picker for the tray's *Convert a file…* item
- `anyhow`: error reporting
- `tobj`, `stl_io`, `ply-rs`, `gltf`, `serde_json`: 3D model loading/writing
- `ffmpeg` (system binary): audio and video conversion
- `yt-dlp` (system binary): YouTube link downloads

- `wayland-client`, `wayland-protocols-wlr`, `wayland-protocols-misc`: focused
  window and virtual keyboard on wlroots-style compositors
- `zbus`: KWin scripts on KDE Plasma
- `evdev`, `nix`: Alt gestures from `/dev/input`, Ctrl+C through `/dev/uinput`

### Source layout

| File | Purpose |
|---|---|
| `main.rs` | command line, X11/Wayland backend choice |
| `daemon.rs`, `tray.rs` | background process, socket, tray icon |
| `desktop.rs` | everything that differs between desktops |
| `wayland.rs`, `kwin.rs`, `input.rs` | protocol, KWin and evdev/uinput backends |
| `capture.rs`, `filemanager.rs` | reading the selected file |
| `wheel.rs`, `ring.rs` | the two wheels and their drawing |
| `convert.rs`, `mesh.rs`, `youtube.rs` | conversions and downloads |
| `job.rs` | running ffmpeg and yt-dlp: progress, errors, cancelling |

### Desktop backends

| Desktop | Focus | Ctrl+C | Placement |
|---|---|---|---|
| Hyprland | IPC socket | IPC socket | IPC socket |
| Sway | wlr-foreign-toplevel | virtual-keyboard | `swaymsg` |
| niri | wlr-foreign-toplevel | virtual-keyboard | layer-shell overlay, IPC socket |
| labwc, Wayfire, river, … | wlr-foreign-toplevel | virtual-keyboard | layer-shell overlay, X11 |
| KDE Plasma | KWin script | uinput | KWin script |
| GNOME, COSMIC, others | unknown | not attempted | compositor |

When the focus is unknown nothing is typed, because Ctrl+C would interrupt a
focused terminal. The wheel then uses a file the user has copied.

### Key design decisions

1. **Tray-only process.** Opening the app with no arguments runs
   `--daemon`; there is no code path that opens a full converter window. A file
   argument opens the wheel instead. `--pick` spawns a short-lived picker
   process and then a fresh wheel process, so GTK and winit state never mix.
2. **StatusNotifier tray.** `ksni` registers the icon on the session bus. The
   embedded PNG is resized to 64×64 and converted to ARGB32, so the icon works
   even if the icon theme does not know the app. The tray handle is held for the
   daemon's lifetime; if no tray host is present, the daemon still serves the
   hotkey socket.
3. **Warm daemon.** `--daemon` binds a Unix socket in `XDG_RUNTIME_DIR` and
   spawns wheel children, so login-start stays cheap and wheels open fast. The
   daemon keeps the AppImage mounted. `--trigger` and `--links` start the daemon
   on demand if it is not already running.
4. **Selection capture via clipboard.** A long Alt press runs `--trigger`, which
   asks the focused file manager for Ctrl+C, reads `text/uri-list`, and sends the
   wheel request to the daemon. Clipboard polling is tight (~25 ms) so the wheel
   opens as soon as the selection is copied.
5. **XWayland for drag and drop.** `winit` 0.28 (used by eframe 0.24) only
   emits file-drop events on X11. On a Wayland session with `DISPLAY` set, wheel
   processes force `WINIT_UNIX_BACKEND=x11`. `HYPR_CONVERTER_NATIVE_WAYLAND=1`
   opts out, and the wheel retries on native Wayland if the X11 backend fails.
6. **Wheel placement.** The wheel is a frameless, translucent, always-on-top
   window; once mapped, `desktop::place_wheel` centers it on the cursor where the
   desktop has an interface for that. niri and wlroots-style compositors do not
   share the cursor position, so `wayland::cursor` covers every output with an
   invisible layer-shell surface until the pointer enters one. niri then moves the
   wheel over IPC; elsewhere the wheel requests its position through XWayland.
   Without either, the compositor chooses the position.
7. **Progress reporting.** ffmpeg runs with `-progress pipe:1`; the wheel parses
   `out_time_ms` against the clip length or ffprobe duration and draws a real
   progress bar (falling back to a travelling segment until data arrives).
8. **Tap/hold detection.** The daemon reads the keyboards in `/dev/input` and
   turns Alt events into gestures (`input.rs`). Other keys cancel, and so does a
   mouse button held at the 450 ms mark, so Alt+drag opens nothing. On Hyprland
   with a Lua config the compositor does this instead and needs no permissions:
   Alt is bound as the raw `Alt_L` keysym (a
   modifier key does not trigger `ALT + ALT_L` binds). The press handler starts
   a 450 ms `hl.timer`; its release handler opens the link wheel when the
   previous tap is still inside that window, and otherwise arms the next tap.
   Holding the key past 450 ms opens the file-format wheel instead. Alt combos
   such as Alt+Tab call `hyprland_converter_cancel_alt`, which clears pending
   timers so no wheel pops up during window switching.
9. **Link downloads.** `--links` opens a variant of the wheel with a text field.
   The URL is normalized to a `youtu.be` video id, then `yt-dlp` runs on a worker
   thread with `--print-to-file` for the final path and progress-template output
   parsed into the center bar. Dropped files are validated by
   `first_convertible_file`; the link wheel then hands the window over to a
   `WheelApp` in place.
10. **AppImage packaging.** `build-appimage.sh` runs `linuxdeploy` with its GTK
    plugin and then `appimagetool`. GTK is bundled; `ffmpeg` and `yt-dlp` are
    intentionally left as system dependencies.

## Usage

```bash
# AppImage
./HyprlandConverter-x86_64.AppImage            # tray only
./HyprlandConverter-x86_64.AppImage photo.png  # wheel for a file

# From source
cargo build --release
./target/release/hyprland_converter_gui
```

## Supported conversions

### Image formats
PNG, JPG/JPEG, BMP, GIF, WebP, TIFF (any direction supported by the `image`
crate)

### Audio formats
MP3, WAV, FLAC, AAC, OGG, M4A, WMA

### Video formats
MP4, MOV, AVI, MKV, WMV, WebM, FLV, MPG, MPEG
- Video → GIF (choose 3–60 seconds, palette-optimized)
- Video → audio (first audio track)

### 3D model formats
- Read: OBJ, STL, PLY, glTF, GLB
- Write: OBJ, STL, PLY, GLB (geometry only)

## Usage modes

```bash
hyprland_converter_gui                     # tray daemon, no window
hyprland_converter_gui file.png            # wheel for a file
hyprland_converter_gui --wheel file.png
hyprland_converter_gui --trigger           # Alt long-press entry point
hyprland_converter_gui --links             # Alt double-tap YouTube wheel
hyprland_converter_gui --pick              # choose a file, then open the wheel
hyprland_converter_gui --daemon            # login autostart helper
```

## Build instructions

### Binary
```bash
cargo build --release
# target/release/hyprland_converter_gui
```

### AppImage
```bash
./build-appimage.sh
# dist/HyprlandConverter-x86_64.AppImage
```

The AppImage build script caches `linuxdeploy`, its GTK plugin and
`appimagetool` in `.appimage-tools/`. It also patches the GTK plugin to stop it
from scanning nested library directories, which avoids picking up stray system
copies such as `/usr/lib/vmware/lib/libgdk_pixbuf-2.0.so.0/`.

## Tests

`cargo test` covers file type detection, image conversion (every pixel type to
every format, transparency, camera rotation), unusual videos and songs, 3D round-trips (OBJ → OBJ/STL/PLY/GLB), video → GIF, video → audio,
URI-list parsing, wheel format/output naming, YouTube URL normalization,
yt-dlp progress parsing, link action definitions, wheel hit-testing, Alt gesture
recognition, and monitor and Sway tree geometry. Tests
that need `ffmpeg` skip automatically when it is absent; the real-network
yt-dlp download test and the tests that create virtual input devices are marked
`#[ignore]` (run with `--ignored`).
