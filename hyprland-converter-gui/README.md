# Hyprland Converter

A tray-resident, wheel-only file converter for Wayland desktops built with
`egui`. There is no full converter window: the app starts in the
system tray, and its only UI is the radial wheel.

<p align="center">
  <img src="assets/wheel.png" alt="Format wheel for an image" width="380">
  <img src="assets/wheel-link.png" alt="YouTube link wheel" width="380">
</p>

## How it works

- Opening the app (the AppImage, the wrapper or the launcher) with no arguments
  starts a lightweight background daemon and adds a **system tray icon**. No
  window appears.
- **Hold Alt** while a file is selected in any graphical file manager to
  open the radial **format wheel** for that file.
- **Double-tap Alt** anywhere to open the **YouTube link wheel**.
- The tray menu can also open the link wheel, pick a file to convert, or quit.

## Features

- **Alt format wheel**: select a file in your file manager and hold **Alt** for
  450 ms to get a radial format picker, with the file name in the center
- **YouTube link wheel**: double-tap **Alt**, paste a link, and download it as
  MP3, MP4 (up to 1080p) or MP4 720p with `yt-dlp`
- **File drops on the wheel**: dropping a file onto the link wheel switches it to
  the format ring for that file
- **GIF length menu**: picking GIF for a video turns the ring into the clip
  lengths (3 seconds to 1 minute) before converting
- **Upscaling**: the last segment for pictures and videos makes them 2× or 4×
  larger with a neural network on the graphics card (Vulkan), and the job can go
  on in the background with a desktop notification
- **Live progress**: the wheel center shows a progress bar for conversions and
  downloads; **Esc** cancels a conversion and removes the unfinished file
- **Clean light theme**: a white backdrop with layered grey surfaces, smoothly
  rounded segments and a charcoal hover, so it stays calm over any wallpaper
- **Fast**: the wheel is drawn without OpenGL and opens within a couple of
  frames, conversions use all cores, and videos are copied instead of encoded
  again when the new format allows it (MP4 ↔ MKV is instant and lossless)
- **Safe output naming**: outputs never overwrite existing files; taken names
  get a `_converted` suffix
- **Tray icon**: runs headless in the background, starts at login via the
  optional installer, and keeps the wheels opening instantly
- Accepts a file path on the command line, so it also works as a file manager custom
  action (`%F`)
- Ships as a single **AppImage** of about 18 MB, with the upscaling engine inside

## Supported desktops

| Desktop | Selected file | Wheel opens |
|---|---|---|
| Hyprland | read automatically | at the cursor |
| Sway | read automatically | at the cursor |
| KDE Plasma | read automatically, needs `/dev/uinput` access | at the cursor |
| niri | read automatically | at the cursor |
| labwc, Wayfire, river and other wlroots-style compositors | read automatically | at the cursor, needs XWayland |
| GNOME, COSMIC, others | copy the file with **Ctrl+C** first, then hold Alt | where the compositor puts it |

See [Desktop support](USAGE.md#desktop-support) for the permissions and the
reasons behind the differences.

## Supported conversions

### Images (via the `image` crate)
PNG, JPG/JPEG, BMP, GIF, WebP, TIFF

Photos can be saved as a normal single-frame **GIF**. GIF inputs can also target
GIF to flatten an animation to its first frame; the output is a still GIF.
Transparent areas become white in JPG, photos keep the rotation set by the camera,
and images with a wrong extension are still recognised.

### Audio and video (via `ffmpeg`)
- Audio: MP3, WAV, FLAC, AAC, OGG, M4A, WMA
- Video: MP4, MOV, AVI, MKV, WMV, WebM, FLV, MPG, MPEG
- **Video → GIF**: choose a 3, 5, 10, 15, 30 or 60 second clip in the wheel; the
  GIF is at most 480 pixels wide
- **Cover art** is kept in MP3 and FLAC and left out of other audio formats
- **Video → audio**: extracts the first audio track to MP3 or another audio
  format

### 3D models (pure Rust, geometry only)
- Read: OBJ, STL, PLY, glTF, GLB
- Write: OBJ, STL, PLY, GLB

## Alt format wheel

Select a file in any graphical file manager, then **hold Alt** until the
wheel appears. The selected file's name is in the
center, and the target formats are arranged in a ring. Click a format to
convert immediately; the wheel closes when the file is saved.

Clicking **GIF** for a video turns the ring into the clip lengths (3, 5, 10, 15,
30 seconds or 1 minute) before the conversion starts. Click the center or press
**Esc** to go back to the formats without converting. During a conversion
**Esc** cancels it and removes the unfinished file. Long conversions show a
progress bar in the center; short ones switch straight to the saved file name.

<p align="center">
  <img src="assets/wheel-gif.png" alt="Choosing the GIF length" width="320">
  <img src="assets/wheel-progress.png" alt="A running conversion" width="320">
  <img src="assets/wheel-upscale.png" alt="Choosing how much larger" width="320">
</p>

Under the hood the gesture asks the focused file manager to copy its selection,
reads the `text/uri-list` clipboard entry, puts the clipboard you had back (through
the background daemon), and opens the wheel. The window is
set up meanwhile, and the background daemon is started if it is not running. If no supported file
is selected (or the focused window is not a file manager), nothing happens — a
stray Alt press never opens a window.

## YouTube link wheel

**Double-tap Alt** anywhere to open the link wheel. A link already in the
clipboard is filled in automatically; otherwise paste one with **Ctrl+V**. Pick
**MP3**, **MP4** (up to 1080p), or **MP4 720p** in the ring to download. The center
shows live progress, and finished files are saved to your download folder as `<title> [<video-id>].<ext>`.

Drop a file onto this wheel instead of pasting a link and it switches to the
format ring for that file, so the same shortcut handles both files and YouTube
links.

Downloads need [`yt-dlp`](https://github.com/yt-dlp/yt-dlp) on `PATH`; the wheel
shows a clear error when it is missing. `Esc` closes the wheel, and the window
stays open while a download is running.

Both gestures use a 450 ms window: the second quick tap opens the link wheel, while
keeping Alt held opens the format wheel for the selected file.

## Tray icon

Opening the app without arguments starts the daemon and registers a
StatusNotifier tray icon. It needs a tray host such as Waybar or Plasma; GNOME
needs the AppIndicator extension.

- **Left-click** the icon: open the YouTube link wheel
- **Right-click**: *Open YouTube link wheel*, *Convert a file…*, *Quit*

*Convert a file…* opens the desktop's file picker and then the format wheel for the
chosen file. *Quit* stops the background daemon and removes the tray icon until
the app is started again or you log in.

The tray icon is drawn from the bundled app artwork, so it does not depend on
the installed icon theme.

## Install autostart and the Alt gestures

```bash
./install-integration.sh                       # uses dist/*.AppImage
./install-integration.sh /path/to/executable   # or an explicit binary
```

Run the installer inside the desktop you want to set up. It always writes:

- `~/.local/bin/hyprland-converter` — wrapper around the AppImage/binary
- `~/.local/share/applications/hyprland-converter.desktop` — app launcher entry
- `~/.config/autostart/hyprland-converter.desktop` — starts `--daemon` at login

Some desktops ignore XDG autostart entries, so it also adds a marked block to
their config (after a backup):

- **Hyprland, Lua config**: `~/.config/hypr/hyprland.lua` loads
  `~/.config/hypr/hyprland-converter.lua`, which holds the Alt binds
- **Hyprland, `hyprland.conf`**: an `exec-once` line
- **Sway**: an `exec` line in `~/.config/sway/config`
- **labwc**: a line in `~/.config/labwc/autostart`
- **niri**: a window rule in `~/.config/niri/config.kdl` that hides the border
  around the wheel

For river, Wayfire and a manually started niri it prints the line to add. It
also reports missing permissions and tools, but never runs `sudo` itself. Then it
starts the daemon, which adds the tray icon. Remove everything with:

```bash
./install-integration.sh --uninstall
```

Outside Hyprland's Lua config, the daemon recognises the Alt gestures itself by
reading the keyboard, which needs membership of the `input` group. To avoid
that, bind two keys of your choice to `hyprland-converter --trigger` and
`hyprland-converter --links`.

## Quick start (AppImage)

A prebuilt AppImage is produced at `dist/HyprlandConverter-x86_64.AppImage`:

```bash
chmod +x HyprlandConverter-x86_64.AppImage
./HyprlandConverter-x86_64.AppImage            # tray only, no window
./HyprlandConverter-x86_64.AppImage photo.png  # wheel for one file
```

`ffmpeg` and `yt-dlp` are **not** bundled; install them on the target machine for audio/video conversion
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

The script needs `cargo` and `curl`, and downloads `appimagetool` into
`.appimage-tools/` once. The app and tray icon is
`assets/hyprland-converter.png`.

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

## XWayland note

`winit` 0.28 only emits file-drop events
on X11, not on native Wayland. To make dropping a file onto the link wheel work,
the wheel starts through XWayland when both `WAYLAND_DISPLAY` and `DISPLAY` are
set. Most compositors provide XWayland by default; niri needs
`xwayland-satellite`.

- To keep native Wayland (drag and drop will not work, but pasting a link still
  does), set `HYPR_CONVERTER_NATIVE_WAYLAND=1`.
- To force a backend yourself, set `WINIT_UNIX_BACKEND=wayland` or `x11`.
- If the X server cannot be reached, the wheel uses native Wayland.
- The tray daemon itself does not open a window and is unaffected.

## Requirements

- Rust 1.89+ (built and tested with a current stable toolchain)
- `ffmpeg` for audio/video (images work without it)
- `yt-dlp` for YouTube downloads from the double-tap link wheel
- `wl-clipboard` to read the selected file and copied links
- Membership of the `input` group for the Alt gestures (not needed on Hyprland
  with a Lua config)
- A StatusNotifier tray host (Waybar, etc.) for the tray icon
- `xdg-desktop-portal` with a file chooser, or `zenity` or `kdialog`, for *Convert a
  file…* in the tray menu (most desktops have one)
- XWayland (optional) for drag and drop, and for opening at the cursor on labwc,
  Wayfire and river

## License

The source code is licensed under the [MIT License](../LICENSE).
