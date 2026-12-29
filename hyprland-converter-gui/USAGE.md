# Hyprland Converter - Usage Guide

## Getting started

### Option A: AppImage (no install)

Download it from the
[releases](https://github.com/im-just-better/hyprland-file_converter/releases), or
build it with `./build-appimage.sh`.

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

Install `ffmpeg` separately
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
  - **Set up the Alt gestures…** — only shown while the gestures lack a permission, see
    [Permission for the Alt gestures](#permission-for-the-alt-gestures)
  - **Quit** — stop the background daemon and remove the tray icon. Conversions and
    upscales that are still running finish normally.

Starting the app again with no arguments while the daemon is already running
does nothing; the tray icon is already there.

## Alt format wheel

<img src="assets/wheel.png" alt="Format wheel for an image" width="360">

1. Select a file in your file manager (see [Supported file managers](#supported-file-managers)),
   or copy a file with **Ctrl+C** in any other program.
2. **Hold Alt** until the radial wheel appears at the mouse cursor.
3. The file name is in the center; formats are arranged in a ring.
4. Click a format to convert. The wheel shows a progress bar and closes when the
   file is saved.
5. For a video, clicking **GIF** first asks for the clip length (3–60 seconds).
   The ring turns into the six lengths. Click the center or press **Esc** to go
   back to the formats.
6. Press **Esc** during a conversion to cancel it. No file is left behind, also
   for pictures and 3D models, which finish first and are then removed.
7. Pictures and videos have one more segment, **UPSCALE**, which makes them
   larger; see [Upscaling](#upscaling).

<img src="assets/wheel-gif.png" alt="Choosing the GIF length" width="300">
<img src="assets/wheel-progress.png" alt="A running conversion" width="300">

On some desktops the wheel opens in the middle of the screen instead, or needs the
file to be copied first; see [Desktop support](#desktop-support).

Holding Alt in a file manager copies the selection, so what you had copied before is put back
afterwards (not when it came from a password manager). The daemon holds it, because
Wayland data lives only as long as its owner: if you quit the tray app, a clipboard
that was put back is gone.

In any window that is not a file manager nothing is typed (Ctrl+C would interrupt a
program in a terminal): the wheel opens for the file that you copied last, if the
clipboard holds a supported file. The same goes for a file manager in which nothing is
selected. If a folder or something else was copied, or the file is not supported,
nothing happens. The wheel converts with sensible defaults (next to the input file,
never overwriting it).

**Only one wheel is open at a time.** While there is one, also one that is still
converting, holding or double-tapping Alt opens nothing. An upscale that you let go on
in the background does not count.

**A click outside the wheel closes it**, also on its transparent corners, as **Esc**
does. It does not while a conversion, an upscale or a download runs: that takes **Esc**,
or *Keep going in the background*. Clicks on the wheel itself never close it. On
Hyprland (with the config from `install-integration.sh`) the config tells the wheel
about every click; on Sway and niri the wheel reads the mice, which needs the access
that the Alt gestures need. Touchpad taps do not show in `/dev/input`, so there only
the physical click of a touchpad closes the wheel.

## Upscaling

<img src="assets/wheel-upscale.png" alt="Choosing how much larger" width="300">

**UPSCALE** is the last segment of the ring for pictures and videos. Clicking it
turns the ring into two halves, **2×** on the left and **4×** on the right, with
the size that each would make under it (for example 3840 × 2160). A result that
would be too large (more than 8192 pixels on the long side of a video, 400
million pixels or the limit of the format for a picture) is dimmed and marked
*too large*. Click the center or press **Esc** to go back to the formats.
Clicks are ignored for a moment after the halves appear, so a double click
cannot start an upscale by accident.

A neural network invents the missing detail, which looks much better than just
stretching the picture. The result is saved next to the original as
`photo_upscaled-2x.jpg` (then `photo_upscaled-2x-1.jpg`, and so on); the
original is never touched.

- **Pictures** keep their format (PNG, JPG, WebP, BMP, GIF, TIFF), color
  profile, transparency, gray and 16 bits per color. JPEG and lossy WebP
  files are written at quality 92. An animated GIF is made larger frame by
  frame, with its timing and loops. Animated PNG and WebP, and TIFF files with
  several pages, are refused, because only the first frame or page would be
  left.
- **Videos** become MP4 (MKV and WebM become MKV), with the sound, the subtitles
  and the chapters of the original. They are encoded again (H.264, or HEVC
  above 4096 pixels and for 10-bit video, which stays 10-bit with its HDR
  tags), by the processor, or by the encoder of an NVIDIA card where the processor
  would be the slower one. Those files are up to 1.6 times as large, and look at least
  as good. Variable frame rates and pictures that are stored sideways are
  handled; only the part of a frame that changed is made again.
- **Speed.** The graphics card does the work. On an RTX 3060, 2× makes about
  124 frames per second of a 640 × 360 video, 34 of 1280 × 720 and 16 of
  1920 × 1080, so a ten-minute 1080p clip at 30 frames per second takes about
  20 minutes; a picture of 12 megapixels takes about 0.6 s. 4× is a little slower
  (103, 30 and 13).
- **Graphics cards.** AMD, NVIDIA and Intel cards work, with their Vulkan
  driver. The fastest are those with matrix (AI) cores: NVIDIA RTX, and AMD RX 7000 and
  newer. The first upscale of each size takes a few seconds longer, because the
  card is tested for the fastest way that gives a correct picture; a driver
  update tests it again. If a driver is missing the wheel names the package,
  such as `vulkan-radeon` (Arch) or `mesa-vulkan-drivers` (Debian, Ubuntu,
  Fedora) for AMD. For NVIDIA it is the series that your card needs. `hyprland-converter --graphics`
  shows your card, its driver and how fast it is.
- **When the card does not work.** The upscale goes on with the processor, and the
  wheel and the notification say that it will be slow and why: no card or driver, a driver that crashes,
  hangs or gives wrong pictures, no access to the card, or an NVIDIA update that
  needs a restart. The processor is slow: about 1.5 s for a 1080p picture with eight
  cores, and for every frame of a 1080p video, so a minute of it takes about 45 minutes;
  the wheel shows the time left, and you can let it go on in the background. A slow integrated card
  is announced too. A card that only stopped for a moment, as
  after suspend, is tried again first.
- **Progress and time.** The center shows the percentage, and once a few
  seconds are done, the time left ("12% · 4 min left").
- **In the background.** Click *Keep going in the background* and the wheel
  closes, while the job goes on. A desktop notification shows the progress
  with a *Cancel* button, and in the end says *Saved clip_upscaled-2x.mp4* or
  why it failed. Closing the wheel in any other way, including **Esc**, cancels
  the job. Logging out also cancels it and removes the unfinished file.
  Dismissing the notification does not stop the job; the result is still
  announced. Without a notification service the job just finishes quietly.

## Desktop support

| Desktop | Selected file | Wheel opens |
|---|---|---|
| Hyprland | read automatically | at the cursor |
| Sway | read automatically | at the cursor |
| KDE Plasma | read automatically, needs `/dev/uinput` access (the tray sets it up) | at the cursor |
| niri | read automatically | at the cursor |
| labwc, Wayfire, river and other wlroots-style compositors | read automatically | at the cursor, needs XWayland |
| GNOME, COSMIC, others | copy the file with **Ctrl+C** first, then hold Alt | where the compositor puts it |

Wayland has no common way to find the focused window, type into it or place a
window at the cursor, so each desktop needs its own approach. GNOME and COSMIC do
not tell which window is focused. Typing Ctrl+C blindly could interrupt a program
in a terminal, so there the wheel uses the file you copied yourself.

On labwc, Wayfire and river only XWayland windows can position themselves. Without
XWayland, or with `HYPR_CONVERTER_NATIVE_WAYLAND=1`, the compositor chooses the
position, usually the center.

### Permission for the Alt gestures

Only Hyprland's Lua config can bind "hold Alt" and "double-tap Alt". Everywhere
else the daemon sees the keys itself:

- **KDE Plasma 6.1 and newer** needs **nothing**. KWin passes Alt, and the keys pressed
  while it is down, on to XWayland, which the daemon reads. Plain keys are not passed.
  It stops working when `XwaylandEavesdrops=None` is set in the `[Xwayland]` group of
  `~/.config/kwinrc`. Mouse buttons are not passed on either, so holding Alt while
  you drag with the mouse can open the wheel when a supported file is copied.
- **Plasma before 6.1, and every other desktop**, reads the keyboard and the mice from
  `/dev/input`.

When the daemon cannot see the keys it says so in a notification (*The Alt gestures
are off*), and the tray menu has **Set up the Alt gestures…**. It asks what is
allowed, then for your password (`pkexec` is needed), and writes a udev rule. The
keyboards are picked up at once, without a restart. The same by hand:

```bash
sudo tee /etc/udev/rules.d/60-hyprland-converter.rules <<'EOF'
KERNEL=="event*", SUBSYSTEM=="input", ENV{ID_INPUT_KEYBOARD}=="1", TAG+="uaccess"
KERNEL=="event*", SUBSYSTEM=="input", ENV{ID_INPUT_MOUSE}=="1", TAG+="uaccess"
EOF
sudo udevadm control --reload
sudo udevadm trigger --action=change --subsystem-match=input
```

or the older way, followed by a new login: `sudo usermod -aG input "$USER"`.

To undo it, remove the file (`sudo rm /etc/udev/rules.d/60-hyprland-converter.rules`) and
run the two `udevadm` commands again.

The daemon only looks at Alt; other keys and held mouse buttons cancel the gesture, and
nothing is stored. Every program you run gets the same access, though. If you do
not want that, skip it and bind two keys in your desktop's settings:

- `hyprland-converter --trigger` — wheel for the selected file
- `hyprland-converter --links` — YouTube link wheel

### Permission for KDE Plasma

Plasma only accepts typed keys from a virtual input device, and the daemon types
Ctrl+C that way into a file manager. The tray item **Set up the Alt gestures…**
also adds this (a rule for `/dev/uinput`, and the `uinput` module); by hand:

```bash
echo 'KERNEL=="uinput", SUBSYSTEM=="misc", TAG+="uaccess", OPTIONS+="static_node=uinput"' |
  sudo tee -a /etc/udev/rules.d/60-hyprland-converter.rules
echo uinput | sudo tee /etc/modules-load.d/hyprland-converter.conf   # then restart
```

All the rules may be in the one file: the tray item adds to it, and keeps what it
wrote before. Steam's udev rules already include the `uinput` one. Without it, copy
the file with **Ctrl+C** before holding Alt. To undo it, also remove
`/etc/modules-load.d/hyprland-converter.conf`. Plasma reads the selection once you
release Alt.

## Supported file managers

Holding Alt works in every graphical file manager that copies files with
**Ctrl+C**. Two checks decide whether the focused window is one:

- a built-in list: Thunar, Nautilus, Nemo, Dolphin, Caja, PCManFM, PCManFM-Qt,
  COSMIC Files, elementary Files, Krusader, Double Commander, SpaceFM, Peony and
  Deepin File Manager;
- any other installed app whose `.desktop` entry has the `FileManager` category.

If yours is still not recognised, find its window class or app id (for example with
`hyprctl activewindow`, `swaymsg -t get_tree` or `niri msg windows`) and set it,
comma-separated, in the environment of your session. Then log in again:

```bash
# ~/.config/environment.d/hyprland-converter.conf
HYPR_CONVERTER_FILE_MANAGERS=my-file-manager
```

If your session does not read `environment.d`, set it in the compositor config, such
as `hl.env("HYPR_CONVERTER_FILE_MANAGERS", "my-file-manager")` on Hyprland.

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

<img src="assets/wheel-link.png" alt="YouTube link wheel" width="360">

1. **Double-tap Alt** anywhere (a quick second press within 450 ms).
2. A link that is already in the clipboard is filled in automatically. Otherwise
   paste with **Ctrl+V**.
3. Pick a ring format: **MP3** (audio), **MP4** (up to 1080p), or **MP4 720p**.
4. The center shows download progress. Finished files go to your
   download folder (`XDG_DOWNLOAD_DIR`, usually `~/Downloads`) as
   `<title> [<video-id>].<ext>`. A file that has the name already is left alone:
   the new one gets `-1`, `-2` and so on.

You can also **drag a file from Thunar onto the link wheel**. It switches to the
format ring for that file, so double-tap Alt works for both files and links.

A **click outside the wheel closes it**. The exception is that drag: pressing on a file in a
file manager is a click outside, so the link wheel looks at which window has the
focus. It stays open when that is a file manager, and looks again every second while the
wheel has no focus. Where the desktop does not tell the focus (GNOME) it closes after
2 seconds. While a file hovers over the wheel it never closes.

Downloads use [`yt-dlp`](https://github.com/yt-dlp/yt-dlp); install it from your
package manager. If it is missing, the wheel shows an error instead of starting.
**Esc** closes the wheel, but it stays open while a download is running.
Cancelled or failed downloads leave nothing behind, no `.part` files.

Holding Alt still opens the file format wheel.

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
- JPG/JPEG, PNG, BMP, GIF, WebP, TIFF (all of them can be upscaled)
- **JPEG to WebP** is lossy (quality 85); lossless would be several times larger.
  Other sources become lossless WebP.
- **Color profiles** (ICC) are kept in PNG, TIFF, WebP and JPEG, so photos from
  phones keep their colors. A profile that does not fit (CMYK) is dropped.
- **To GIF**: photos become a single-frame GIF; a GIF input is flattened to its
  first frame

### Audio
- MP3, WAV, FLAC, AAC, OGG, M4A, WMA

### Video
- MP4, MOV, AVI, MKV, WMV, WebM, FLV, MPG, MPEG
- **To GIF**: choose a 3–60 second clip in the wheel
- **To MP4 and MKV**: long or large videos are encoded by an NVIDIA graphics card when
  there is one and it is free, two to three times as fast; otherwise by the processor
- **To WebM**: 10-bit videos become 8-bit, which plays everywhere; HDR stays as it is
- **To audio**: extracts the first audio track (MP3, WAV, FLAC, ...)

### 3D models
- Read: OBJ, STL, PLY, glTF, GLB
- Write: OBJ, STL, PLY, GLB
- Geometry only (materials and textures are not carried over)
- Faces with more than three corners become triangles, also when they are not convex

## Troubleshooting

### No tray icon appears

- Make sure a StatusNotifier host is running. Waybar and Plasma provide one; GNOME
  needs the AppIndicator extension.
- Check the daemon is alive: `pgrep -f 'hyprland-converter.*--daemon'`.
- Start it manually and watch the output:
  `hyprland-converter --daemon`.
- The icon appears by itself when the tray host starts later than the daemon.

### Holding Alt does nothing

- Run `./install-integration.sh` inside the desktop you use and follow its notes.
  On Hyprland, check `hyprctl configerrors`.
- In a window that is not a file manager, copy the file first.
- Run `hyprland-converter --daemon` in a terminal after quitting the tray app. If it
  prints `no readable keyboard`, see
  [Permission for the Alt gestures](#permission-for-the-alt-gestures).
- On GNOME and COSMIC, copy the file first. On Plasma, see
  [Permission for KDE Plasma](#permission-for-kde-plasma).
- On GNOME, make sure `wl-clipboard` is installed.
- Make sure the file manager window is focused when you hold Alt.
- Confirm the daemon is running: `pgrep -f 'hyprland-converter.*--daemon'`.
- Test the wheel itself: `hyprland-converter --wheel photo.png`.

### Double-tap Alt does nothing

- Check the keyboard permission as described above, and the tray menu for
  **Set up the Alt gestures…**.
- On Hyprland, re-run `./install-integration.sh` (also needed after an upgrade to
  update the gestures), check `hyprctl configerrors` and confirm the binds exist:
  `hyprctl binds | grep -i Converter`. There should be an `Alt_L` bind, plus mouse
  button and scroll binds that cancel the gesture (on Hyprland 0.55 also an
  `Alt_L` `release` bind).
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

### The AppImage does not start

- Make it executable: `chmod +x HyprlandConverter-x86_64.AppImage`.
- If FUSE is unavailable, run it with
  `APPIMAGE_EXTRACT_AND_RUN=1 ./HyprlandConverter-x86_64.AppImage`.
- The AppImage starts silently in the tray; there is no main window by design.
- ``version `GLIBC_2.35' not found``: the system is too old. It needs glibc 2.35 or
  newer (Ubuntu 22.04, Debian 12, Fedora 36). A line that says *weak version* is
  harmless.

### "ffmpeg is not installed"

Install `ffmpeg`; audio and video conversion needs it. Image conversion does not.
The AppImage does not bundle `ffmpeg`.

### "Unsupported file type"

Only files with a known media extension are accepted. See
[Supported file types](#supported-file-types). An unsupported file chosen in the
**Convert a file…** dialog shows a desktop notification with the reason.

### `hyprland-converter: photo.png: no such file`

A file you pass on the command line (or from a file manager action) cannot be
converted: it does not exist, is a folder, is not a supported type, or cannot be
read. The message goes to the terminal; without one it also shows as a desktop
notification. With several files the first convertible one is used, and the message
names the first file. An unknown option prints the help and exits with code 2.
Starting the app while it already runs in the tray prints
`hyprland-converter is already running in the tray`.

### Conversion fails

Check the status message (it names the cause that ffmpeg reported), that the output folder
exists, and that you have write permission there.

## Thunar custom action (optional)

To convert a file directly from Thunar's context menu:

1. Open Thunar → **Edit** → **Configure custom actions...**
2. Add a new action:
   - **Name**: `Convert with Hyprland Converter`
   - **Command**: `/absolute/path/to/hyprland_converter_gui %F`
   - **Appearance conditions**: select the file types you want
3. Right-click a file → **Convert with Hyprland Converter**.

The wheel for that file opens.

## Requirements

- Rust 1.89+ (only when building from source)
- `ffmpeg` for audio/video
- `yt-dlp` for YouTube downloads
- `wl-clipboard`, only where the compositor has no data-control protocol (GNOME):
  everywhere else the clipboard is read directly
- Access to the keyboard for the Alt gestures. Not needed on Hyprland with a Lua config,
  nor on Plasma 6.1 and newer; elsewhere the tray item sets it up
- A StatusNotifier tray host such as Waybar for the tray icon
- XWayland (optional) for drag and drop, and for opening at the cursor on labwc,
  Wayfire and river
