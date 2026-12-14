# Hyprland Converter GUI

A small, good-looking GUI file converter for Hyprland built with `egui`/`eframe`.
It converts images, audio, video and 3D models, and it is designed around drag
and drop from Thunar.

![Hyprland Converter screenshot](assets/screenshot.png)

## Features

- **Drag and drop**: drop a file anywhere in the window to load it
- **Open Thunar**: opens a Thunar window in the file's folder (X11 mode on
  Wayland, so dragging back into the app works)
- **Choose file**: opens a normal file picker and loads the selected path
- **Image preview** for image inputs, plus type, size and extension badges
- **Format pills**: only output formats that fit the input type are offered;
  photos get a dedicated **Single-frame GIF** option
- **Animated GIF flattening**: converting a GIF photo writes its first frame as
  a normal single-frame GIF
- **Destination control**: change the output path or keep the suggested one
- **Background conversion**: the window stays responsive with live status
- **Overwrite control** and safe defaults (never silently replaces files)
- **Keyboard shortcuts**: `Ctrl+O` to browse, `Ctrl+Enter` to convert
- **Alt format wheel**: select a file in Thunar and hold **Alt** to get a radial
  format picker around the mouse cursor, with the file name in the center
- **YouTube link wheel**: double-tap **Alt** anywhere, paste a link, and download
  it as MP3 or MP4 with `yt-dlp`
- **GIF length chooser**: picking GIF for a video asks for a 3–60 second clip
  before converting
- **Live progress**: the wheel center shows an ffmpeg progress bar for long
  conversions
- **Starts at login** (optional installer) as a lightweight background daemon so
  the wheel opens instantly
- Accepts a file path on the command line, so it also works as a Thunar custom
  action (`%F`)
- Ships as a self-contained **AppImage** with bundled GTK

## Supported conversions

### Images (via the `image` crate)
PNG, JPG/JPEG, BMP, GIF, WebP, TIFF

Photos can be saved as a normal single-frame **GIF**. GIF inputs can also target
GIF to flatten an animation to its first frame; the output is a still GIF.

### Audio and video (via `ffmpeg`)
- Audio: MP3, WAV, FLAC, AAC, OGG, M4A, WMA
- Video: MP4, MOV, AVI, MKV, WMV, WebM, FLV, MPG, MPEG
- **Video → GIF**: choose a 3, 5, 10, 15, 30 or 60 second clip in the wheel; the
  GUI also exposes seconds, frame rate and width
- **Video → audio**: extracts the first audio track to MP3 or another audio format

### 3D models (pure Rust, geometry only)
- Read: OBJ, STL, PLY, glTF, GLB
- Write: OBJ, STL, PLY, GLB
- A lightweight wireframe preview is rendered before conversion

## Alt format wheel

![Alt format wheel](assets/wheel.png)

Select one or more files in Thunar (or another file manager), then **hold Alt**
until the wheel appears around the mouse cursor. The selected file's name is in
the center, and the target formats are arranged in a ring. Click a format to
convert immediately; the wheel closes when the file is saved.

Clicking **GIF** for a video opens a small length chooser in the center (3, 5,
10, 15, 30 or 60 seconds) before the conversion starts. Press **Esc** to go back
to the ring without converting. Long conversions show a progress bar in the
center; short ones switch straight to the saved file name.

Under the hood the hotkey asks the focused file manager to copy its selection,
reads the `text/uri-list` clipboard entry, and sends the wheel request to the
warm background daemon (starting it on demand if needed). If no supported file
is selected (or the focused window is not a file manager), nothing happens — a
stray Alt press never opens a window. Use the app launcher (or run the wrapper
without arguments) for the full GUI.

### YouTube link wheel

**Double-tap Alt** anywhere to open the link wheel. A link already in the
clipboard is filled in automatically; otherwise paste one with **Ctrl+V** or the
**Paste** button. Pick **MP3**, **MP4** (up to 1080p), or **MP4 720p** in the
ring to download. The center shows live progress, and finished files are saved
to `~/Downloads` as `<title> [<video-id>].<ext>`.

Drop a file onto this wheel instead of pasting a link and it switches to the
normal format ring for that file, so the same shortcut handles both files and
YouTube links.

Downloads need [`yt-dlp`](https://github.com/yt-dlp/yt-dlp) on `PATH`; the wheel
shows a clear error when it is missing. `Esc` closes the wheel, and the window
stays open while a download is running.

The generated Hyprland snippet uses a 450 ms window for both gestures: the
second quick tap opens the link wheel, while keeping Alt held opens the format
wheel for the selected file.

### Install autostart and the Hyprland hotkey

```bash
./install-integration.sh                       # uses dist/*.AppImage
./install-integration.sh /path/to/executable   # or an explicit binary
```

The installer writes:

- `~/.local/bin/hyprland-converter` — wrapper around the AppImage/binary
- `~/.local/share/applications/hyprland-converter.desktop` — app launcher entry
- `~/.config/autostart/hyprland-converter.desktop` — starts `--daemon` at login
- `~/.config/hypr/hyprland-converter.lua` — the Alt tap/hold binds
- a guarded `dofile(...)` block in `~/.config/hypr/hyprland.lua` (backed up)

It then reloads Hyprland and starts the daemon. Remove everything with:

```bash
./install-integration.sh --uninstall
```

If your Hyprland config is not Lua, bind Alt (on release or long press,
depending on your version) to `hyprland-converter --trigger`, and a separate
double-tap-friendly key to `hyprland-converter --links`.

## Quick start (AppImage)

A prebuilt AppImage is produced at `dist/HyprlandConverter-x86_64.AppImage`:

```bash
chmod +x HyprlandConverter-x86_64.AppImage
./HyprlandConverter-x86_64.AppImage            # open empty
./HyprlandConverter-x86_64.AppImage photo.png  # open with a file
```

The AppImage bundles GTK and the app's libraries. `ffmpeg` and `yt-dlp` are
**not** bundled; install them on the target machine for audio/video conversion
and YouTube downloads.

## Build from source

1. Install Rust (https://rustup.rs/)
2. Install `ffmpeg` for audio/video conversion:
   ```bash
   sudo pacman -S ffmpeg     # Arch
   sudo apt install ffmpeg   # Debian/Ubuntu
   ```
3. Build:
   ```bash
   cargo build --release
   ```

The binary is `target/release/hyprland_converter_gui`.

## Build the AppImage

```bash
./build-appimage.sh              # build release + package
./build-appimage.sh --skip-build # package the existing release binary
```

Output: `dist/HyprlandConverter-x86_64.AppImage`.

The script downloads `linuxdeploy`, its GTK plugin, and `appimagetool` into
`.appimage-tools/` (cached between runs). Build-host requirements: `cargo`,
`curl`, `patchelf`, `gdk-pixbuf-query-loaders`, `gtk-update-icon-cache`,
`update-desktop-database`, and `rsvg-convert` (optional, to regenerate the icon
from `assets/icon.svg`).

## Usage

Run the app with no arguments:

```bash
./target/release/hyprland_converter_gui
```

or open it directly with a file:

```bash
./target/release/hyprland_converter_gui ~/Pictures/photo.png
```

Then:

1. Drop a file into the window, click **Open Thunar** and drag from that window,
   or click **Choose file**
2. Pick the output format
3. Adjust the destination if needed (**Change**)
4. Click **Convert now**

### Command-line modes

```bash
hyprland_converter_gui                 # normal GUI
hyprland_converter_gui photo.png       # GUI with a file loaded
hyprland_converter_gui --wheel photo.png   # radial format wheel
hyprland_converter_gui --trigger       # capture the file manager selection
hyprland_converter_gui --links         # YouTube link downloader wheel
hyprland_converter_gui --daemon        # background helper (autostart)
hyprland_converter_gui --help
```

### Thunar integration

The **Open Thunar** button opens a Thunar window in X11 mode inside a private
D-Bus session. This is intentional: this app runs through XWayland on Wayland
(see below), and on Hyprland the Wayland → XWayland drag-and-drop bridge is
unreliable. An X11 Thunar dragging into an X11 app uses the well-tested XDND
protocol instead, and the private session keeps this instance separate from a
Thunar you already have open.

You can also add a Thunar custom action (Edit → Configure custom actions):

- **Name**: Convert with Hyprland Converter
- **Command**: `/absolute/path/to/hyprland_converter_gui %F`
- **Appearance conditions**: your media file types

Then right-click a file in Thunar → *Convert with Hyprland Converter*.

## Wayland / Hyprland note

`winit` 0.28/0.30 (used by current stable `eframe`) only emits file-drop events
on X11, not on native Wayland. To make dropping from Thunar work, this app
starts itself through XWayland when both `WAYLAND_DISPLAY` and `DISPLAY` are
set. Hyprland provides XWayland by default.

- To keep native Wayland (drag and drop will not work, but **Choose file**
  still does), set `HYPR_CONVERTER_NATIVE_WAYLAND=1`.
- To force a backend yourself, set `WINIT_UNIX_BACKEND=wayland` or `x11`.
- If XWayland is unavailable, the app automatically retries on native Wayland.

Because the window is an XWayland client, it may look slightly pixelated on
fractional scaling. That is a driver/compositor limitation, not a bug in the
converter.

## Requirements

- Rust 1.70+ (built and tested with a current stable toolchain)
- `ffmpeg` for audio/video (images work without it)
- `yt-dlp` for YouTube downloads from the double-tap link wheel
- XWayland for drag-and-drop on Wayland (optional when using the file picker)

## License

This project is licensed under the MIT License.
