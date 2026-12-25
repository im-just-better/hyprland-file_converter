# Hyprland Converter

A wheel-only file converter for Wayland desktops, written in Rust with `egui`.
It runs quietly in the system tray and opens a radial format wheel when you ask
for one. It started on Hyprland and also supports Sway, KDE Plasma, niri, labwc,
Wayfire, river and, with one extra step, GNOME and COSMIC.

<p align="center">
  <img src="hyprland-converter-gui/assets/wheel.png" alt="Format wheel for an image" width="380">
  <img src="hyprland-converter-gui/assets/wheel-link.png" alt="YouTube link wheel" width="380">
</p>

## Highlights

- **Tray-first**: launching the app with no arguments adds a tray icon and opens
  no window
- **Hold Alt** with a file selected in any graphical file manager to open the
  radial format wheel
- **Double-tap Alt** anywhere to open the YouTube link wheel (MP3/MP4 via
  `yt-dlp`)
- **Drag a file** onto the link wheel to switch it to the format ring
- Opens right at the mouse cursor on Hyprland, Sway, KDE Plasma, niri, labwc and
  Wayfire
- Clean light wheel: white backdrop, grey rounded segments and a charcoal hover
- GIF length menu on the ring (3 seconds to 1 minute) and live progress in the
  wheel center; **Esc** cancels a conversion
- Image, audio, video and 3D-model conversion
- **Upscaling** of pictures and videos, 2× or 4×, on the graphics card
- Lightweight background daemon and optional login autostart, so wheels open
  instantly
- Ships as a single AppImage of about 18 MB, upscaler included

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

Download `HyprlandConverter-x86_64.AppImage` from the
[releases](https://github.com/im-just-better/hyprland-file_converter/releases):

```bash
chmod +x HyprlandConverter-x86_64.AppImage
./HyprlandConverter-x86_64.AppImage        # adds a tray icon
```

Install the Alt hotkeys, the tray autostart and the app launcher with the script of this
repository. The AppImage must stay where it is afterwards:

```bash
git clone https://github.com/im-just-better/hyprland-file_converter.git
cd hyprland-file_converter/hyprland-converter-gui
./install-integration.sh /path/to/HyprlandConverter-x86_64.AppImage
```

Or build it yourself:

```bash
cd hyprland-converter-gui
./build-appimage.sh                        # dist/HyprlandConverter-x86_64.AppImage
./install-integration.sh

cargo run --release                        # or run it from source: tray only
cargo run --release -- path/to/file.png    # wheel for one file
```

Run it inside the desktop you want to set up. It writes a wrapper in
`~/.local/bin`, a desktop launcher and an autostart entry. It also adds a start
line to the Hyprland, Sway or labwc config or a window rule to the niri config,
and lists anything left for you to do.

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

- glibc 2.35 or newer (Ubuntu 22.04, Debian 12, Fedora 36) for the AppImage
- `ffmpeg` for audio and video conversion
- `yt-dlp` for YouTube downloads
- `wl-clipboard`, only where the compositor has no data-control protocol (GNOME):
  everywhere else the clipboard is read directly
- Membership of the `input` group for the Alt gestures, except on Hyprland with a
  Lua config
- A Wayland desktop with a StatusNotifier tray host such as Waybar or Plasma
  (GNOME needs the AppIndicator extension)
- A desktop portal with a file chooser, or `zenity` or `kdialog`, for *Convert a
  file…*
- XWayland (optional) for drag and drop, and for opening at the cursor on labwc,
  Wayfire and river. Without it the wheels use native Wayland.

## License

[MIT](LICENSE)
