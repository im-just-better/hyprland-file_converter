# Hyprland Converter

A good-looking, GUI-only file converter for Hyprland, written in Rust with
`egui`/`eframe` and GTK. It converts images, audio, video, and 3D models from a
drag-and-drop window or a radial wheel that opens at the mouse cursor.

![Hyprland Converter](hyprland-converter-gui/assets/screenshot.png)

## Highlights

- **Drag and drop** a file onto the window, or pick one with the file chooser
- **Hold Alt** with a file selected in Thunar to open the radial format wheel
- **Double-tap Alt** anywhere to download a YouTube link as MP3/MP4 via `yt-dlp`
- Image preview, format pills, destination and overwrite control
- Background conversion with live progress and a GIF length chooser
- 3D model preview and conversion (OBJ, STL, PLY, GLB)
- Lightweight background daemon and optional login autostart, so wheels open
  instantly
- Ships as a self-contained AppImage with bundled GTK

## Quick start

```bash
cd hyprland-converter-gui

# Portable AppImage (recommended)
./build-appimage.sh
./dist/HyprlandConverter-x86_64.AppImage

# Or build and run from source
cargo run --release -- path/to/file.png
```

Install the Alt hotkeys and the login autostart:

```bash
./install-integration.sh
```

The installer writes a wrapper in `~/.local/bin`, a desktop launcher, an
autostart entry, and a `hyprland-converter.lua` snippet sourced by
`~/.config/hypr/hyprland.lua`.

## Documentation

- [GUI README](hyprland-converter-gui/README.md) — features, build and packaging
- [Usage](hyprland-converter-gui/USAGE.md) — every gesture, supported formats,
  troubleshooting
- [Architecture](hyprland-converter-gui/SUMMARY.md) — how the daemon, wheels and
  converters fit together

## Runtime requirements

- `ffmpeg` for audio and video conversion
- `yt-dlp` for YouTube downloads
- A Wayland compositor (Hyprland). XWayland is used for drag and drop when
  available; without working XWayland the app falls back to native Wayland and
  drag and drop is unavailable.
