# Hyprland Converter

A wheel-only file converter for Hyprland, written in Rust with `egui`/`eframe`.
It runs quietly in the system tray and opens a radial format wheel around the
mouse cursor when you ask for one.

![Alt format wheel](hyprland-converter-gui/assets/wheel.png)

## Highlights

- **Tray-first**: launching the app with no arguments adds a tray icon and opens
  no window
- **Hold Alt** with a file selected in any graphical file manager to open the radial format wheel
- **Double-tap Alt** anywhere to open the YouTube link wheel (MP3/MP4 via
  `yt-dlp`)
- **Drag a file** onto the link wheel to switch it to the format ring
- Clean light wheel: white backdrop, three grey surface shades, rounded
  segments and a charcoal hover
- GIF length chooser (3–60 seconds) and live progress in the wheel center
- Image, audio, video and 3D-model conversion
- Lightweight background daemon and optional login autostart, so wheels open
  instantly
- Ships as a self-contained AppImage with bundled GTK

## Quick start

```bash
cd hyprland-converter-gui

# Portable AppImage (recommended)
./build-appimage.sh
./dist/HyprlandConverter-x86_64.AppImage   # adds a tray icon

# Or build and run from source
cargo run --release                        # tray only
cargo run --release -- path/to/file.png    # wheel for one file
```

Install the Alt hotkeys, the tray autostart and the app launcher:

```bash
./install-integration.sh
```

The installer writes a wrapper in `~/.local/bin`, a desktop launcher, an
autostart entry, and a `hyprland-converter.lua` snippet sourced by
`~/.config/hypr/hyprland.lua`.

## Tray menu

- **Left-click** the tray icon: open the YouTube link wheel
- **Right-click**: *Open YouTube link wheel*, *Convert a file…*, *Quit*

## Documentation

- [README](hyprland-converter-gui/README.md) — features, build and packaging
- [Usage](hyprland-converter-gui/USAGE.md) — every gesture, supported formats,
  troubleshooting
- [Architecture](hyprland-converter-gui/SUMMARY.md) — how the daemon, tray,
  wheels and converters fit together

## Runtime requirements

- `ffmpeg` for audio and video conversion
- `yt-dlp` for YouTube downloads
- A Wayland compositor (Hyprland) with a StatusNotifier tray host such as
  Waybar. XWayland is used for drag and drop when available; without working
  XWayland the wheels fall back to native Wayland and drag and drop is
  unavailable.
