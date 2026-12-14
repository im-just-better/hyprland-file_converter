# Hyprland Converter GUI - Usage Guide

## Getting Started

### Option A: AppImage (no install)

```bash
chmod +x HyprlandConverter-x86_64.AppImage
./HyprlandConverter-x86_64.AppImage
```

Or open a file directly:

```bash
./HyprlandConverter-x86_64.AppImage ~/Pictures/photo.png
```

The AppImage includes the app's libraries and GTK. Install `ffmpeg` separately
to convert audio and video.

### Option B: Build and run

```bash
cargo build --release
./target/release/hyprland_converter_gui ~/Pictures/photo.png
```

## Alt Format Wheel (fastest workflow)

1. Select a file in Thunar (or any supported file manager).
2. **Hold Alt** until the radial wheel appears around the mouse cursor.
3. The file name is in the center; formats are arranged in a ring.
4. Click a format to convert. The wheel shows a progress bar and closes when the
   file is saved.
5. For a video, clicking **GIF** first asks for the clip length (3–60 seconds).
   Press **Esc** to go back to the ring.

If no supported file is selected (or the focused window is not a file
manager), nothing happens. The wheel converts
with sensible defaults (next to the input file, never overwriting it).

## YouTube Link Wheel

1. **Double-tap Alt** anywhere (a quick second press within 450 ms).
2. A link that is already in the clipboard is filled in automatically. Otherwise
   paste with **Ctrl+V** or click **Paste**.
3. Pick a ring format: **MP3** (audio), **MP4** (up to 1080p), or **MP4 720p**.
4. The center shows download progress. Finished files go to `~/Downloads` as
   `<title> [<video-id>].<ext>`.

You can also **drag a file from Thunar onto the link wheel**. It switches to the
normal format ring for that file, so double-tap Alt works for both files and
links.

Downloads use [`yt-dlp`](https://github.com/yt-dlp/yt-dlp); install it from your
package manager. If it is missing, the wheel shows an error instead of starting.
**Esc** closes the wheel, but it stays open while a download is running.

Holding Alt still opens the file format wheel. The installer sets up both binds
automatically.

To enable the login autostart and the Hyprland hotkey:

```bash
./install-integration.sh          # after building the AppImage
./install-integration.sh --uninstall
```

You can also launch the pieces manually:

```bash
hyprland-converter --wheel photo.png   # wheel for one file
hyprland-converter --trigger           # capture the file manager selection
hyprland-converter --links             # YouTube link downloader wheel
hyprland-converter --daemon            # background helper (autostart)
```

## Interface Overview

### 1. Header

Shows the app name and a status badge:

- **Drag & drop ready** — the window can receive file drops.
- **Native Wayland · use the picker** — drag and drop is unavailable in this
  session; use **Choose file** instead.

### 2. Drop Zone

- Drop a single file anywhere in the window (or click the zone to browse).
- The zone highlights and shows the file name while you drag over it.
- Only the first file of a multi-file drop is loaded.

### 3. Buttons

- **Open Thunar**: opens Thunar in the input file's folder (or your home folder
  if no file is selected). On Wayland this is an X11 Thunar so dragging from it
  into this app works.
- **Choose file**: opens the normal file picker and loads the selected file.
  This also works when drag and drop is unavailable.
- **Clear**: forgets the current input file.
- **Change**: chooses a different destination path.

### 4. File Card

Shows the file name, folder, type (Image / Audio / Video), size and extension.
Image inputs also get an inline preview.

### 5. Output Settings

- **Output format** pills: only formats valid for the input type are shown.
- **Destination**: the path that will be written. Converting to the same
  extension appends `_converted` to avoid overwriting the source.
- **Overwrite existing**: required before an existing target file is replaced.
- **Convert now**: starts the conversion on a background thread.

### 6. Status

A banner reports progress, the saved path, or a detailed error message.

### 7. Keyboard shortcuts

| Shortcut | Action |
| --- | --- |
| `Ctrl+O` | Open the file picker |
| `Ctrl+Enter` | Start conversion |

## Step-by-Step Usage

### Step 1: Select an input file

Use one of:

1. Drag a file from Thunar into the window.
2. Click **Open Thunar**, then drag the file from the Thunar window that opens.
3. Click **Choose file** and select a file in the dialog.
4. Start the app with a path: `hyprland_converter_gui photo.png`.

### Step 2: Configure output

1. Pick an output format pill.
2. Optionally click **Change** to choose a different destination.
3. Enable **Overwrite existing** if the target already exists.

### Step 3: Convert

1. Click **Convert now** (or press `Ctrl+Enter`).
2. Wait for the spinner to finish.
3. The status banner shows either the saved path or the error.

## Supported File Types

### Images
- JPG/JPEG, PNG, BMP, GIF, WebP, TIFF
- **To GIF**: photos become a single-frame GIF; a GIF input is flattened to its
  first frame

### Audio
- MP3, WAV, FLAC, AAC, OGG, M4A, WMA

### Video
- MP4, MOV, AVI, MKV, WMV, WebM, FLV, MPG, MPEG
- **To GIF**: choose a 3–60 second clip in the wheel; the GUI also exposes
  seconds, frame rate and width
- **To audio**: extracts the first audio track (MP3, WAV, FLAC, ...)

### 3D models
- Read: OBJ, STL, PLY, glTF, GLB
- Write: OBJ, STL, PLY, GLB
- Geometry only (materials and textures are not carried over)

## Alt Wheel Troubleshooting

### Holding Alt does nothing

- Run `./install-integration.sh` and make sure Hyprland reloaded without errors
  (`hyprctl configerrors`).
- Make sure the file manager window is focused when you hold Alt.
- Confirm the daemon is running: `pgrep -f 'hyprland-converter --daemon'`.
- Test the wheel directly: `hyprland-converter --trigger`.

### Double-tap Alt does nothing

- Re-run `./install-integration.sh` and check `hyprctl configerrors`.
- Confirm both binds exist: `hyprctl binds | grep -i Converter`. One entry should
  be a normal `Alt_L` bind and the other its `release` counterpart.
- Double-tap within 450 ms. Test the window directly with
  `hyprland-converter --links`.
- If that prints `X11 backend failed ... restarting with native Wayland` and the
  window still does not appear, check that `WAYLAND_DISPLAY` is set.

### The link wheel says yt-dlp is not installed

Install `yt-dlp` with your package manager (or `pipx install yt-dlp`) and make
sure `yt-dlp --version` works from a terminal.

### The wheel shows the wrong file

The focused file manager did not expose a fresh `text/uri-list` selection. Click
the file once (or press Ctrl+A), then hold Alt again.

### The wheel opens but the GUI was expected

The wheel is the quick path for a selected file. For the full GUI use the app
launcher, or run `hyprland-converter` without arguments.

## Thunar Custom Action (optional)

To convert a file directly from Thunar's context menu:

1. Open Thunar → **Edit** → **Configure custom actions...**
2. Add a new action:
   - **Name**: `Convert with Hyprland Converter`
   - **Command**: `/absolute/path/to/hyprland_converter_gui %F`
   - **Appearance conditions**: select the file types you want
3. Right-click a file → **Convert with Hyprland Converter**.

## Troubleshooting

### Dragging a file does nothing

On native Wayland, `winit` cannot deliver drop events yet. The app normally
starts through XWayland automatically. Check:

```bash
echo "$WAYLAND_DISPLAY" "$DISPLAY"
```

- If `DISPLAY` is empty, XWayland is not available.
- Make sure `HYPR_CONVERTER_NATIVE_WAYLAND` is not set.
- Dragging from an already-running native Wayland Thunar into an XWayland window
  is unreliable on Hyprland. Use **Open Thunar** (which opens an X11 Thunar) or
  **Choose file** instead.

If the badge says **Native Wayland**, the app was started with
`HYPR_CONVERTER_NATIVE_WAYLAND=1` or without XWayland.

### The AppImage does not start

- Make it executable: `chmod +x HyprlandConverter-x86_64.AppImage`.
- If FUSE is unavailable, run it with
  `APPIMAGE_EXTRACT_AND_RUN=1 ./HyprlandConverter-x86_64.AppImage`.
- If XWayland has no working GLX (`GLXBadFBConfig`), the app now restarts
  itself on native Wayland automatically. Drag and drop is unavailable in that
  mode until XWayland is fixed.

### "ffmpeg is not installed"

Install `ffmpeg`; audio and video conversion needs it. Image conversion does not.
The AppImage does not bundle `ffmpeg`.

### "Unsupported file type"

Only files with a known media extension are accepted. See the list above.

### Conversion fails

Check the status message (it contains ffmpeg's error), that the output folder
exists, and that you have write permission there.

## Requirements

- Rust 1.70+ (only when building from source)
- `ffmpeg` for audio/video
- XWayland for drag-and-drop on Wayland (optional; the file picker works without it)
