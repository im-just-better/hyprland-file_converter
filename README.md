# Hyprland Converter

A wheel-only file converter for Wayland desktops, written in Rust with `egui`/`eframe`.
It runs quietly in the system tray and opens a radial format wheel when you ask
for one. It started on Hyprland and also supports Sway, KDE Plasma, niri, labwc,
Wayfire, river and, with one extra step, GNOME and COSMIC.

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

## Supported desktops

| Desktop | Selected file | Wheel opens |
|---|---|---|
| Hyprland | read automatically | at the cursor |
| Sway | read automatically | at the cursor |
| KDE Plasma | read automatically, needs `/dev/uinput` access | at the cursor |
| niri | read automatically | at the cursor |
| labwc, Wayfire, river and other wlroots-style compositors | read automatically | at the cursor, needs XWayland |
| GNOME, COSMIC, others | copy the file with **Ctrl+C** first, then hold Alt | where the compositor puts it |

Details are in the [usage guide](hyprland-converter-gui/USAGE.md#desktop-support).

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

Run it inside the desktop you want to set up. It writes a wrapper in
`~/.local/bin`, a desktop launcher and an autostart entry, adds a start line to
the Hyprland, Sway or labwc config and a window rule to the niri config, and lists anything left for you to do.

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
- `wl-clipboard` to read the selected file and copied links
- Membership of the `input` group for the Alt gestures, except on Hyprland with a
  Lua config
- A Wayland desktop with a StatusNotifier tray host such as Waybar or Plasma
  (GNOME needs the AppIndicator extension). XWayland is used for drag and drop when available; without working
  XWayland the wheels fall back to native Wayland and drag and drop is
  unavailable.
