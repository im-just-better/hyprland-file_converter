# Hyprland Converter GUI - Project Summary

## Overview

A graphical file converter for Hyprland, built with `eframe`/`egui`. It supports
drag and drop from Thunar, automatic file type detection, image and 3D previews,
format selection, and conversions for images, audio, video and 3D models. It
ships as a self-contained AppImage.

It also runs as a login-time background daemon: select a file in Thunar, hold
**Alt**, and a radial format wheel opens around the mouse cursor. Double-tap
**Alt** anywhere for a second wheel that turns a pasted YouTube link into an MP3
or MP4 download via `yt-dlp`.

## Features

1. **Input**
   - Drag and drop anywhere in the window, with hover feedback and file names
   - **Open Thunar** button that launches an X11 Thunar in the file's folder
   - **Choose file** native file picker (works without drag and drop)
   - Command-line file argument (usable as a Thunar custom action)
   - **Alt format wheel**: radial picker around the cursor for the selection in
     the focused file manager
   - **YouTube link wheel**: double-tap Alt, paste a link, download MP3/MP4;
     dropping a file switches to the normal format ring

2. **File handling**
   - Detects image / audio / video / 3D model from the extension
   - Shows type, size and extension badges
   - Renders an inline thumbnail for images and a wireframe for models
   - Rejects folders and unsupported file types with a clear message

3. **Output**
   - Format pills limited to formats valid for the input type
   - Photos get a dedicated **Single-frame GIF** group; GIF inputs can be
     flattened to their first frame
   - Suggested destination that never overwrites the source
   - **Change** picker for a custom output path
   - Explicit **Overwrite existing** opt-in

4. **Conversion**
   - Images through the `image` crate
   - Audio/video through the system `ffmpeg`
   - Video → GIF (selectable 3–60 second clip) and video → audio extraction
   - 3D models through pure-Rust crates (OBJ/STL/PLY/glTF/GLB)
   - YouTube downloads through `yt-dlp` (MP3, MP4 up to 1080p, MP4 720p)
   - Conversion runs on a worker thread; the UI stays responsive
   - Spinner/status banner plus an ffmpeg/yt-dlp-backed progress bar
   - Keyboard shortcuts: `Ctrl+O` (browse), `Ctrl+Enter` (convert)

5. **Login integration**
   - `install-integration.sh` installs a wrapper, an app launcher entry, an XDG
     autostart entry and a guarded Hyprland Lua bind
   - `--daemon` keeps the AppImage mounted and opens the wheel/GUI on demand
   - `--trigger` only acts inside a focused file manager with a supported
     selection, so a stray Alt press does nothing
   - Uninstall support with config backups

6. **Presentation**
   - Dark, card-based layout with a gradient background and accent colors
   - Radial wheel with per-kind colors, a GIF length chooser, and a live
     progress/status center
   - App icon embedded in the window and shipped with the desktop entry
   - Responsive centered content column with sensible minimum sizes

## Technical Implementation

### Dependencies
- `eframe` / `egui` 0.24: window, UI and theming
- `image` 0.24: image decoding, previews and image conversion
- `rfd` 0.12: native open/save dialogs
- `anyhow`: error reporting
- `tobj`, `stl_io`, `ply-rs`, `gltf`, `serde_json`: 3D model loading/writing
- `ffmpeg` (system binary): audio and video conversion
- `yt-dlp` (system binary): YouTube link downloads

### Key design decisions

1. **XWayland for drag and drop.** `winit` 0.28/0.30 (used by eframe 0.24) only
   emits file-drop events on X11. On a Wayland session with `DISPLAY` set, the
   app forces `WINIT_UNIX_BACKEND=x11`. `HYPR_CONVERTER_NATIVE_WAYLAND=1` opts
   out, and the app retries on native Wayland if the X11 backend fails.
2. **X11 Thunar in a private D-Bus session.** Hyprland's Wayland → XWayland drop
   bridge is unreliable, so **Open Thunar** starts `thunar` with
   `GDK_BACKEND=x11` under `dbus-run-session` to keep it separate from any
   already-running Wayland Thunar.
3. **Background conversion.** A worker thread plus an `mpsc` channel keeps the
   UI responsive and reports results back without blocking paint.
4. **Safe output defaults.** Same-extension conversions get a `_converted`
   suffix, the input file can never be the output, and existing files require an
   explicit overwrite.
5. **AppImage packaging.** `build-appimage.sh` runs `linuxdeploy` with its GTK
   plugin and then `appimagetool`. GTK is bundled; `ffmpeg` is intentionally
   left as a system dependency.
6. **Selection capture via clipboard.** A long Alt press runs `--trigger`, which
   asks the focused file manager for Ctrl+C, reads `text/uri-list`, and sends the
   wheel request to the daemon. Clipboard polling is tight (~25 ms) so the wheel
   opens as soon as the selection is copied.
7. **Wheel placement.** The wheel is a frameless, translucent, always-on-top
   window; once mapped, `place_wheel_window` makes it float and centers it on
   the cursor using `hyprctl` dispatchers.
8. **Warm daemon.** `--daemon` binds a Unix socket in `XDG_RUNTIME_DIR` and
   spawns wheel/GUI children, so login-start stays cheap and windows open fast.
   `--trigger` starts the daemon on demand if it is not already running.
9. **Progress reporting.** ffmpeg runs with `-progress pipe:1`; the wheel parses
   `out_time_ms` against the clip length or ffprobe duration and draws a real
   progress bar (falling back to a travelling segment until data arrives).
10. **Tap/hold detection in Lua.** Alt is bound as the raw `Alt_L` keysym (a
    modifier key does not trigger `ALT + ALT_L` binds). The press handler starts
    a 450 ms `hl.timer`; its release handler opens the link wheel when the
    previous tap is still inside that window, and otherwise arms the next tap.
    Holding the key past 450 ms opens the file-format wheel instead. Alt combos
    such as Alt+Tab call `hyprland_converter_cancel_alt`, which clears pending
    timers so no wheel pops up during window switching.
11. **Link downloads.** `--links` opens a variant of the wheel with a text field.
    The URL is normalized to a `youtu.be` video id, then `yt-dlp` runs on a worker
    thread with `--print-to-file` for the final path and progress-template output
    parsed into the center bar. Files land in `~/Downloads`. Dropped files are
    validated by `first_convertible_file`; the link wheel then hands the window
    over to a `WheelApp` in place, so both paths share the same shortcut.

## Usage

```bash
# AppImage
./HyprlandConverter-x86_64.AppImage

# From source
cargo build --release
./target/release/hyprland_converter_gui
```

Workflow: load a file (drop, Thunar, picker, or argv) → pick a format → adjust
the destination if needed → **Convert now**.

## Supported Conversions

### Image Formats
PNG, JPG/JPEG, BMP, GIF, WebP, TIFF (any direction supported by the `image`
crate)

### Audio Formats
MP3, WAV, FLAC, AAC, OGG, M4A, WMA

### Video Formats
MP4, MOV, AVI, MKV, WMV, WebM, FLV, MPG, MPEG
- Video → GIF (choose 3–60 seconds, palette-optimized)
- Video → audio (first audio track)

### 3D Model Formats
- Read: OBJ, STL, PLY, glTF, GLB
- Write: OBJ, STL, PLY, GLB (geometry only)

## Usage Modes

```bash
hyprland_converter_gui                 # GUI
hyprland_converter_gui file.png        # GUI with a file
hyprland_converter_gui --wheel file.png
hyprland_converter_gui --trigger       # Alt long-press entry point
hyprland_converter_gui --links         # Alt double-tap YouTube wheel
hyprland_converter_gui --daemon        # login autostart helper
```

## Build Instructions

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

`cargo test` covers file type detection, output path rules, image conversion
(PNG with alpha → JPEG/WebP), 3D round-trips (OBJ → OBJ/STL/PLY/GLB), video →
GIF, video → audio, URI-list parsing, wheel format/output naming, YouTube URL
normalization, yt-dlp progress parsing and link action definitions. Tests that
need `ffmpeg` skip automatically when it is absent; the real-network yt-dlp
download test is marked `#[ignore]` (run with `--ignored`).
