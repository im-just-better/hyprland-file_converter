# Hyprland Converter

A tray-resident, wheel-only file converter for Hyprland built with
`egui`/`eframe`. There is no full converter window: the app starts in the
system tray, and its only UI is the radial wheel around the mouse cursor.

![Alt format wheel](assets/wheel.png)

## How it works

- Opening the app (the AppImage, the wrapper or the launcher) with no arguments
  starts a lightweight background daemon and adds a **system tray icon**. No
  window appears.
- **Hold Alt** while a file is selected in any graphical file manager to
  open the radial **format wheel** for that file.
- **Double-tap Alt** anywhere to open the **YouTube link wheel**.
- The tray menu can also open the link wheel, pick a file to convert, or quit.

## Features

- **Alt format wheel**: select a file in your file manager and hold **Alt** for 450 ms to
  get a radial format picker around the cursor, with the file name in the center
- **YouTube link wheel**: double-tap **Alt**, paste a link, and download it as
  MP3, MP4 (up to 1080p) or MP4 720p with `yt-dlp`
- **File drops on the wheel**: dropping a file onto the link wheel switches it to
  the format ring for that file
- **GIF length chooser**: picking GIF for a video asks for a 3–60 second clip
  before converting
- **Live progress**: the wheel center shows a progress bar for conversions and
  downloads
- **Clean light theme**: a white backdrop with layered grey surfaces, smoothly
  rounded segments and a charcoal hover, so it stays calm over any wallpaper
- **Safe output naming**: outputs never overwrite the input; byte-identical
  names get a `_converted` suffix
- **Tray icon**: runs headless in the background, starts at login via the
  optional installer, and keeps the wheels opening instantly
- Accepts a file path on the command line, so it also works as a file manager custom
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
- **Video → GIF**: choose a 3, 5, 10, 15, 30 or 60 second clip in the wheel
- **Video → audio**: extracts the first audio track to MP3 or another audio
  format

### 3D models (pure Rust, geometry only)
- Read: OBJ, STL, PLY, glTF, GLB
- Write: OBJ, STL, PLY, GLB

## Alt format wheel

![Alt format wheel](assets/wheel.png)

Select a file in any graphical file manager, then **hold Alt** until the
wheel appears around the mouse cursor. The selected file's name is in the
center, and the target formats are arranged in a ring. Click a format to
convert immediately; the wheel closes when the file is saved.

Clicking **GIF** for a video opens a small length chooser in the center (3, 5,
10, 15, 30 or 60 seconds) before the conversion starts. Press **Esc** to go back
to the ring without converting. Long conversions show a progress bar in the
center; short ones switch straight to the saved file name.

Under the hood the hotkey asks the focused file manager to copy its selection,
reads the `text/uri-list` clipboard entry, and sends the wheel request to the
warm background daemon (starting it on demand if needed). If no supported file
is selected (or the focused window is not a file manager), nothing happens — a
stray Alt press never opens a window.

## YouTube link wheel

**Double-tap Alt** anywhere to open the link wheel. A link already in the
clipboard is filled in automatically; otherwise paste one with **Ctrl+V** or the
**Paste** button. Pick **MP3**, **MP4** (up to 1080p), or **MP4 720p** in the
ring to download. The center shows live progress, and finished files are saved
to `~/Downloads` as `<title> [<video-id>].<ext>`.

Drop a file onto this wheel instead of pasting a link and it switches to the
format ring for that file, so the same shortcut handles both files and YouTube
links.

Downloads need [`yt-dlp`](https://github.com/yt-dlp/yt-dlp) on `PATH`; the wheel
shows a clear error when it is missing. `Esc` closes the wheel, and the window
stays open while a download is running.

The generated Hyprland snippet uses a 450 ms window for both gestures: the
second quick tap opens the link wheel, while keeping Alt held opens the format
wheel for the selected file.

## Tray icon

Opening the app without arguments starts the daemon and registers a
StatusNotifier tray icon. A tray host such as Waybar is required for the icon to
be visible.

- **Left-click** the icon: open the YouTube link wheel
- **Right-click**: *Open YouTube link wheel*, *Convert a file…*, *Quit*

*Convert a file…* opens a normal file picker and then the format wheel for the
chosen file. *Quit* stops the background daemon and removes the tray icon until
the app is started again or you log in.

The tray icon is drawn from the bundled app artwork, so it does not depend on
the installed icon theme.

## Install autostart and the Hyprland hotkey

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

It then reloads Hyprland and starts the daemon (which adds the tray icon).
Remove everything with:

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
./HyprlandConverter-x86_64.AppImage            # tray only, no window
./HyprlandConverter-x86_64.AppImage photo.png  # wheel for one file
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

## Command-line modes

```bash
hyprland_converter_gui                     # tray daemon (no window)
hyprland_converter_gui photo.png           # wheel for a file
hyprland_converter_gui --wheel photo.png   # radial format wheel
hyprland_converter_gui --trigger           # capture the file manager selection
hyprland_converter_gui --links             # YouTube link downloader wheel
hyprland_converter_gui --pick              # choose a file, then open the wheel
hyprland_converter_gui --daemon            # background tray helper (autostart)
hyprland_converter_gui --help
```

With no arguments — or with `--daemon` — the process stays in the background
with a tray icon. If the daemon is already running, starting it again simply
exits without opening anything.

### Thunar custom action

You can add a Thunar custom action (Edit → Configure custom actions):

- **Name**: Convert with Hyprland Converter
- **Command**: `/absolute/path/to/hyprland_converter_gui %F`
- **Appearance conditions**: your media file types

Then right-click a file in Thunar → *Convert with Hyprland Converter* opens the
format wheel for that file.

## Wayland / Hyprland note

`winit` 0.28/0.30 (used by current stable `eframe`) only emits file-drop events
on X11, not on native Wayland. To make dropping a file onto the link wheel work,
the wheel starts through XWayland when both `WAYLAND_DISPLAY` and `DISPLAY` are
set. Hyprland provides XWayland by default.

- To keep native Wayland (drag and drop will not work, but pasting a link still
  does), set `HYPR_CONVERTER_NATIVE_WAYLAND=1`.
- To force a backend yourself, set `WINIT_UNIX_BACKEND=wayland` or `x11`.
- If the X11 backend cannot create a GL surface, the wheel automatically
  restarts on native Wayland.
- The tray daemon itself does not open a window and is unaffected.

## Requirements

- Rust 1.85+ (built and tested with a current stable toolchain)
- `ffmpeg` for audio/video (images work without it)
- `yt-dlp` for YouTube downloads from the double-tap link wheel
- A StatusNotifier tray host (Waybar, etc.) for the tray icon
- XWayland for drag-and-drop on Wayland (optional; pasting links works without
  it)

## License

This project is licensed under the MIT License.
