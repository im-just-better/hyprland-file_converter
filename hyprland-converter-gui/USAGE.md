# Hyprland Converter - Usage Guide

## Getting started

### Option A: AppImage (no install)

```bash
chmod +x HyprlandConverter-x86_64.AppImage
./HyprlandConverter-x86_64.AppImage
```

The app starts in the **system tray**. No window opens. Use the Alt gestures or
the tray menu from there.

Open a file directly in the wheel:

```bash
./HyprlandConverter-x86_64.AppImage ~/Pictures/photo.png
```

The AppImage includes the app's libraries and GTK. Install `ffmpeg` separately
to convert audio and video.

### Option B: build and run

```bash
cargo build --release
./target/release/hyprland_converter_gui              # tray only
./target/release/hyprland_converter_gui photo.png    # wheel for a file
```

## Tray icon

The tray icon is the app's home base. A StatusNotifier host such as Waybar is
required for it to be visible.

- **Left-click**: open the YouTube link wheel
- **Right-click**:
  - **Open YouTube link wheel** — same as a double-tap Alt
  - **Convert a file…** — choose a file, then open the format wheel for it
  - **Quit** — stop the background daemon and remove the tray icon

Starting the app again with no arguments while the daemon is already running
does nothing; the tray icon is already there.

## Alt format wheel

1. Select a file in your file manager (see [Supported file managers](#supported-file-managers)).
2. **Hold Alt** until the radial wheel appears around the mouse cursor.
3. The file name is in the center; formats are arranged in a ring.
4. Click a format to convert. The wheel shows a progress bar and closes when the
   file is saved.
5. For a video, clicking **GIF** first asks for the clip length (3–60 seconds).
   Press **Esc** to go back to the ring.

If no supported file is selected (or the focused window is not a file manager),
nothing happens. The wheel converts with sensible defaults (next to the input
file, never overwriting it).

## Supported file managers

Holding Alt works in every graphical file manager that copies files with
**Ctrl+C**. Two checks decide whether the focused window is one:

- a built-in list: Thunar, Nautilus, Nemo, Dolphin, Caja, PCManFM, PCManFM-Qt,
  COSMIC Files, elementary Files, Krusader, Double Commander, SpaceFM, Peony and
  Deepin File Manager;
- any other installed app whose `.desktop` entry has the `FileManager` category.

If yours is still not recognised, find its class with `hyprctl activewindow` and
add it (comma-separated) to your Hyprland config, then log in again:

```lua
hl.env("HYPR_CONVERTER_FILE_MANAGERS", "my-file-manager")
```

### Terminal file managers

Ctrl+C means quit or interrupt in a terminal, so holding Alt deliberately does
nothing there. Bind a key that passes the file to the converter instead:

```toml
# yazi: ~/.config/yazi/keymap.toml
[[mgr.prepend_keymap]]
on = [ "c", "v" ]
run = "shell --orphan -- hyprland-converter %h"
desc = "Convert file"
```

```
# lf: ~/.config/lf/lfrc
map C &hyprland-converter "$f"

# ranger: ~/.config/ranger/rc.conf
map C shell -f hyprland-converter %f
```

## YouTube link wheel

1. **Double-tap Alt** anywhere (a quick second press within 450 ms).
2. A link that is already in the clipboard is filled in automatically. Otherwise
   paste with **Ctrl+V** or click **Paste**.
3. Pick a ring format: **MP3** (audio), **MP4** (up to 1080p), or **MP4 720p**.
4. The center shows download progress. Finished files go to `~/Downloads` as
   `<title> [<video-id>].<ext>`.

You can also **drag a file from Thunar onto the link wheel**. It switches to the
format ring for that file, so double-tap Alt works for both files and links.

Downloads use [`yt-dlp`](https://github.com/yt-dlp/yt-dlp); install it from your
package manager. If it is missing, the wheel shows an error instead of starting.
**Esc** closes the wheel, but it stays open while a download is running.

Holding Alt still opens the file format wheel. The installer sets up both binds
automatically.

## Install the hotkeys and autostart

```bash
./install-integration.sh          # after building the AppImage
./install-integration.sh --uninstall
```

The installer starts the daemon immediately, so the tray icon appears without
logging out.

You can also launch the pieces manually:

```bash
hyprland-converter --wheel photo.png   # wheel for one file
hyprland-converter --trigger           # capture the file manager selection
hyprland-converter --links             # YouTube link downloader wheel
hyprland-converter --pick              # choose a file, then open the wheel
hyprland-converter --daemon            # background tray daemon (autostart)
```

## Supported file types

### Images
- JPG/JPEG, PNG, BMP, GIF, WebP, TIFF
- **To GIF**: photos become a single-frame GIF; a GIF input is flattened to its
  first frame

### Audio
- MP3, WAV, FLAC, AAC, OGG, M4A, WMA

### Video
- MP4, MOV, AVI, MKV, WMV, WebM, FLV, MPG, MPEG
- **To GIF**: choose a 3–60 second clip in the wheel
- **To audio**: extracts the first audio track (MP3, WAV, FLAC, ...)

### 3D models
- Read: OBJ, STL, PLY, glTF, GLB
- Write: OBJ, STL, PLY, GLB
- Geometry only (materials and textures are not carried over)

## Troubleshooting

### No tray icon appears

- Make sure a StatusNotifier host is running. Waybar provides one.
- Check the daemon is alive: `pgrep -f 'hyprland-converter.*--daemon'`.
- Start it manually and watch the output:
  `hyprland-converter --daemon`.
- If the tray host was started after the daemon, restart the daemon:
  `pkill -f 'hyprland-converter.*--daemon'` and start it again.

### Holding Alt does nothing

- Run `./install-integration.sh` and make sure Hyprland reloaded without errors
  (`hyprctl configerrors`).
- Make sure the file manager window is focused when you hold Alt.
- Confirm the daemon is running: `pgrep -f 'hyprland-converter.*--daemon'`.
- Test the wheel directly: `hyprland-converter --trigger`.

### Double-tap Alt does nothing

- Re-run `./install-integration.sh` and check `hyprctl configerrors`.
- Confirm both binds exist: `hyprctl binds | grep -i Converter`. One entry should
  be a normal `Alt_L` bind and the other its `release` counterpart.
- Double-tap within 450 ms. Test the wheel directly with
  `hyprland-converter --links`.
- If that prints `X11 backend failed ... restarting with native Wayland` and the
  wheel still does not appear, check that `WAYLAND_DISPLAY` is set.

### The link wheel says yt-dlp is not installed

Install `yt-dlp` with your package manager (or `pipx install yt-dlp`) and make
sure `yt-dlp --version` works from a terminal.

### The wheel shows the wrong file

The focused file manager did not copy the selection to the clipboard. Click
the file once (or press Ctrl+A), then hold Alt again.

### Dragging a file onto the wheel does nothing

On native Wayland, `winit` cannot deliver drop events yet. The wheel normally
starts through XWayland automatically. Check:

```bash
echo "$WAYLAND_DISPLAY" "$DISPLAY"
```

- If `DISPLAY` is empty, XWayland is not available.
- Make sure `HYPR_CONVERTER_NATIVE_WAYLAND` is not set.
- Dragging from an already-running native Wayland Thunar into an XWayland window
  is unreliable on Hyprland. Use the tray's **Convert a file…** item or hold Alt
  in the file manager instead.
- If XWayland has no working GLX (`GLXBadFBConfig`), the wheel restarts itself
  on native Wayland automatically, where drag and drop is unavailable.

### The AppImage does not start

- Make it executable: `chmod +x HyprlandConverter-x86_64.AppImage`.
- If FUSE is unavailable, run it with
  `APPIMAGE_EXTRACT_AND_RUN=1 ./HyprlandConverter-x86_64.AppImage`.
- The AppImage starts silently in the tray; there is no main window by design.

### "ffmpeg is not installed"

Install `ffmpeg`; audio and video conversion needs it. Image conversion does not.
The AppImage does not bundle `ffmpeg`.

### "Unsupported file type"

Only files with a known media extension are accepted. See the list above.

### Conversion fails

Check the status message (it contains ffmpeg's error), that the output folder
exists, and that you have write permission there.

## Thunar custom action (optional)

To convert a file directly from Thunar's context menu:

1. Open Thunar → **Edit** → **Configure custom actions...**
2. Add a new action:
   - **Name**: `Convert with Hyprland Converter`
   - **Command**: `/absolute/path/to/hyprland_converter_gui %F`
   - **Appearance conditions**: select the file types you want
3. Right-click a file → **Convert with Hyprland Converter**.

The wheel for that file opens around the cursor.

## Requirements

- Rust 1.85+ (only when building from source)
- `ffmpeg` for audio/video
- `yt-dlp` for YouTube downloads
- A StatusNotifier tray host such as Waybar for the tray icon
- XWayland for drag-and-drop on Wayland (optional; pasting links and the tray
  picker work without it)
