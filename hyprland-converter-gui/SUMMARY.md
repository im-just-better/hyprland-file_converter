# Hyprland Converter - Project Summary

## Overview

A tray-resident, wheel-only file converter for Wayland desktops, built with
`egui`. There is no full converter window. The app runs as a
background daemon with a StatusNotifier tray icon, and all interaction happens
through radial wheels:

- **Hold Alt** with a file selected in any graphical file manager: radial format wheel
- **Double-tap Alt** anywhere: YouTube link downloader wheel
- **Drag a file** onto the link wheel: switches to the format ring for that file
- **Tray menu**: open the link wheel, pick a file, or quit

It ships as a self-contained AppImage.

<img src="assets/wheel.png" alt="Format wheel for an image" width="360">

## Features

1. **Tray daemon**
   - No-argument launch starts the daemon and registers a tray icon
   - Left-click opens the YouTube link wheel
   - Right-click offers *Open YouTube link wheel*, *Convert a file…*, *Quit*
   - Optional XDG autostart entry, plus start hooks for Hyprland, Sway and labwc
   - Exits cleanly on *Quit* or `--uninstall`

2. **Alt format wheel**
   - Captures the focused file manager's selection via `text/uri-list`
   - Radial format ring at the cursor, with the file name in the center
   - Only valid target formats for the input kind
   - Safe output naming (`_converted` suffix, never overwrites existing files,
     also not when two wheels convert at the same time)
   - GIF length menu for video → GIF: the ring itself becomes the six lengths
   - **UPSCALE** segment for pictures and videos: the ring becomes a 2× (left) and
     a 4× (right) half with the resulting sizes, progress with the time left,
     and a button that lets the job go on in the background (notification with progress and *Cancel*)
   - Live ffmpeg progress in the center
   - `Esc` closes the wheel and cancels a running conversion at once, also what
     ffmpeg or yt-dlp started; no output file is left, not even for pictures

3. **YouTube link wheel**
   - Double-tap Alt; a clipboard URL is filled in automatically
   - Downloads MP3, MP4 (up to 1080p) or MP4 720p with `yt-dlp`
   - Files land in the user's download folder as `<title> [<video-id>].<ext>`
   - Live download progress
   - Cancelled or failed downloads leave nothing behind (no `.part` files)
   - Dropping a file switches the same window to the format wheel

4. **Conversions**
   - Images through the `image` crate; ICC color profiles are kept (PNG, TIFF,
     WebP, JPEG) when they fit the pixels
   - JPEG → WebP is lossy (quality 85), because lossless would be several times
     larger; every other source stays lossless
   - Audio/video through the system `ffmpeg`
   - Video → GIF (with the proportions that are shown) and video → audio extraction
   - 3D models: own fast readers for OBJ, STL (text and binary, several solids)
     and PLY, the `gltf` crate for glTF/GLB; vertices with NaN lose their triangles
   - Conversions and downloads run on worker threads

5. **Presentation**
   - Light, frameless, transparent window: white backdrop with a soft shadow and
     grey ring and center surfaces
   - Monochrome theme with anti-aliased rounded ring segments, progress bar and
     status messages
   - Bundled icon used for the tray and the desktop entry

## Technical implementation

### Dependencies
- `egui` 0.24, `egui-winit`, `winit` 0.28: layout, input and the wheel window
- `x11rb`, `wayland-client` 0.29: showing the drawn image
- `image` 0.25, `jpeg-encoder`: image decoding and conversion
- `gif`, `color_quant`, `rayon`: GIF encoding on all cores
- `ksni` 0.3: KDE/freedesktop StatusNotifier tray icon (blocking API,
  `async-io` runtime)
- `libloading`: loads the upscaling engine, ncnn, at run time
- `ncnn` (bundled in the AppImage, loaded when first needed, Vulkan): runs the
  upscaling networks; the two models are embedded in the program
- `anyhow`: error reporting
- `gltf`, `serde_json`: glTF/GLB loading and writing
- `ffmpeg` (system binary): audio and video conversion
- `yt-dlp` (system binary): YouTube link downloads

- `wayland-client`, `wayland-protocols-wlr`, `wayland-protocols-misc`: focused
  window and virtual keyboard on wlroots-style compositors
- `zbus`: KWin scripts on KDE Plasma, and the portal's file picker
- `evdev`, `nix`: Alt gestures from `/dev/input`, Ctrl+C through `/dev/uinput`

### Source layout

| File | Purpose |
|---|---|
| `main.rs` | command line |
| `daemon.rs`, `tray.rs` | background process, socket, tray icon |
| `desktop.rs` | everything that differs between desktops |
| `wayland.rs`, `kwin.rs`, `input.rs` | protocol, KWin and evdev/uinput backends |
| `capture.rs`, `filemanager.rs` | reading the selected file |
| `clipboard.rs` | saving, restoring and watching the Wayland clipboard |
| `wheel.rs`, `ring.rs` | the two wheels and their drawing |
| `window.rs`, `raster.rs` | the window, and drawing it on the CPU |
| `picker.rs` | the *Convert a file…* dialog |
| `convert.rs`, `gif.rs`, `mesh.rs`, `obj.rs`, `ply.rs`, `stl.rs`, `youtube.rs` | conversions and downloads |
| `job.rs` | running ffmpeg and yt-dlp: progress, errors, cancelling, several programs at once |
| `ncnn.rs` | the thin wrapper around the ncnn library: graphics instance, network, one run |
| `tuning.rs` | finds the fastest settings that are right on this graphics card |
| `graphics.rs` | cards and drivers of the system, hints, `--graphics` |
| `worker.rs` | the process that upscaling runs in, and what to do when it crashes |
| `upscale.rs` | tiles, borders, number formats, recovery from a lost graphics card, changed areas |
| `upscale_image.rs` | upscaling picture files and GIF animations |
| `upscale_video.rs` | upscaling video: decoder, workers, encoder |
| `notify.rs` | desktop notifications, also for a job without a window |

### Upscaling

- **Engine.** Two small SRVGGNetCompact networks (CC-BY-4.0, in
  `assets/models/`, see its README): `2xNomosUni_compact_multijpg` for 2× and
  `4xLSDIRCompactC3` for 4×. They are a few megabytes each and fast enough for
  video; other models of the same families were compared while developing, and
  larger ones are slower. ncnn runs them on any Vulkan
  card; it is loaded with `dlopen` (`ncnn.rs`), so the program starts and converts
  without it, and the AppImage carries it in `usr/lib`.
- **Tiles.** A picture is cut into near-equal tiles of at most 1920 × 1088 pixels
  (512 × 512 on the processor), also limited so that the
  tiles in flight use at most half of the graphics memory. Each tile gets `PAD` = 14 pixels of real neighbours, or
  `EDGE` = 6 where it only repeats the edge of the picture, which is cut off again.
  A tile that fails is tried in quarters down to 64 pixels, and when the quarters
  work (too little memory) the tiles after it are smaller at once.
- **One run at a time.** Two runs on the card at once made the graphics driver
  fail now and then; the second thread only prepares the next tile. It costs
  10 to 15% of the speed. A lock on `$XDG_RUNTIME_DIR/hyprland-converter.card`
  makes other wheels take turns too.
- **A process of its own** (`worker.rs`). A driver that crashes takes its process
  with it, so upscaling runs in `--upscale-worker`, which reports its progress, the
  notes and what it is doing on the card, a line each. A crash in a test skips that
  setting, the first crash at work tries the card once more, and the next one, or one
  while the driver starts, goes to the processor, where no driver is loaded at all.
  A watchdog ends a worker whose driver does not answer (30 s to start, 120 s to load,
  60 s for a run). The worker and its ffmpegs share a process group and die with the
  wheel, whatever ends it. `--graphics` works the same way.
- **Settings per card** (`tuning.rs`). Which way of calculating is fast and right
  depends on the card and driver, so each one that the card claims to support is tried
  on it at the first use: `safe` (Winograd, 32 bits), `half` (Winograd, 16 bits) and
  `matrix` (no Winograd, 16 bits, on the matrix cores of NVIDIA RTX and AMD RX 7000
  and newer). The result is compared with the processor's, far from the origin where
  errors of coordinates show. The fastest right one is kept in
  `~/.cache/hyprland-converter/graphics.json` until the driver, ncnn or the test
  changes. Nothing right means the next card, if there is one, and then the processor. A
  card that needs more than 1000 ns a pixel is compared with the processor, which is
  taken when it is 1.3 times faster. A small first run makes the test picture fit slow
  cards. A setting that crashed the driver in the test, or twice at work, is skipped.
- **`31=1`.** The layers after the last convolution have it in the `.param` files,
  which keeps them at 32 bits: coordinates in 16 bits drew stripes.
- **Time limit.** The measured speed also limits the tile, so that one run takes
  at most 0.4 s: amdgpu resets a card that is busy for too long.
- **Drivers** (`ncnn.rs`, `graphics.rs`). Of several drivers for one AMD card RADV is
  taken, then AMDVLK, then AMDGPU-PRO. Software drivers are never used. The cards in `/sys/bus/pci/devices` are compared
  with those that Vulkan shows, which tells what is missing: the wheel and the
  notification name the package to install, or say that the user may not open the
  card (group `render`). `--graphics` prints all of it.
- **NVIDIA series.** Nothing depends on the number of the driver: it is part of the
  key of the test, so every version is tested afresh. The number only matters for
  the hints: Kepler needs 470, Maxwell to Volta 580, Turing and newer the current
  one, and a loaded module of another version than the libraries needs a restart.
- **Testing without the card.** Mesa's `amdgpu_noop_drm_shim` (`-Dtools=drm-shim`,
  `AMDGPU_GPU_ID=navi31`) lets the real RADV run without an AMD card. It compiles the
  shaders but calculates nothing. Intel's is `intel_noop_drm_shim` (`INTEL_STUB_GPU_PLATFORM=dg2`). llvmpipe
  calculates, with `HYPRLAND_CONVERTER_SOFTWARE_CARD=1` in a debug build.
- **Breaking it on purpose** (debug builds). `--upscale 2|4 <file>` does what the
  wheel does, and `HYPRLAND_CONVERTER_BREAK` is one of `start`, `test-half`,
  `test-matrix`, `run:N`, `once:run:N` (with a new file in
  `HYPRLAND_CONVERTER_BREAK_ONCE`), `lost:N` and `hang` (with
  `HYPRLAND_CONVERTER_WATCHDOG=4`). Set `XDG_CACHE_HOME` too, or your real card is
  marked as crashing.
- **Reused memory.** The input is written straight into memory of ncnn, which a pool
  keeps for the next frame. New pages cost 10 ms per 1080p frame at 2×, 35 ms at 4×.
- **What is left.** The card is busy for about 90% of a video's time, nearly all of
  it in the convolutions. `bench_upscale` in `upscale_video.rs` measures whole files.
- **A lost card** (suspend, driver reset): when even the smallest tile fails, the
  network and the graphics instance are destroyed and loaded again after a pause
  of 1, 3 and 10 seconds, at most three times without a tile that worked. After that the processor does the rest, from the same frame on.
- **Color.** 8 and 16 bit samples; alpha is made larger as a gray picture after
  the hidden color of transparent pixels was spread to its neighbours; GIFs keep
  the palette of the original frames and dither each frame as soon as it is made.
- **Video.** ffmpeg decodes to PPM (colors converted to RGB with the right
  matrix, at a steady rate), two workers enlarge the frames, a writer puts them
  in order and a second ffmpeg encodes, copying sound, subtitles and chapters
  from the source. Only the rectangle of a frame that differs from the one before
  is made again. Nothing goes through a file, the queues are short, and the
  memory stays flat.
- **Background.** The window is destroyed, the process waits for the job and
  updates one notification (at most every 2 seconds) that has a *Cancel*
  action.
- **Termination.** SIGTERM, SIGHUP and SIGINT cancel any running job, with or
  without a window, so that ffmpeg ends and the unfinished file is removed. The
  AppImage's own process ends at the same moment, so everything loaded from it is
  read into memory beforehand (`keep_program_in_memory`); else SIGBUS ends the cleanup.

### Desktop backends

| Desktop | Focus | Ctrl+C | Placement |
|---|---|---|---|
| Hyprland | IPC socket | IPC socket | IPC socket |
| Sway | wlr-foreign-toplevel | virtual-keyboard | `swaymsg` |
| niri | wlr-foreign-toplevel | virtual-keyboard | layer-shell overlay, IPC socket |
| labwc, Wayfire, river, … | wlr-foreign-toplevel | virtual-keyboard | layer-shell overlay, X11 |
| KDE Plasma | KWin script | uinput | KWin script |
| GNOME, COSMIC, others | unknown | not attempted | compositor |

When the focus is unknown nothing is typed, because Ctrl+C would interrupt a
focused terminal. The wheel then uses a file the user has copied.

### Key design decisions

1. **Tray-only process.** Opening the app with no arguments runs
   `--daemon`; there is no code path that opens a full converter window. A file
   argument opens the wheel instead. `--pick` asks for a file first, through
   the desktop portal.
2. **StatusNotifier tray.** `ksni` registers the icon on the session bus. The
   embedded PNG is resized to 64×64 and converted to ARGB32, so the icon works
   even if the icon theme does not know the app. The tray handle is held for the
   daemon's lifetime; if no tray host is present, the daemon still serves the
   hotkey socket.
3. **Warm daemon.** `--daemon` binds a Unix socket in `XDG_RUNTIME_DIR` (`quit`
   ends the daemon; a request starting with `clipboard\0` carries a clipboard to
   offer, see 4) and spawns wheel children, so login-start stays cheap and wheels open fast. The
   daemon keeps the AppImage mounted and links to the program inside it
   (`hyprland-converter.run`), which the installed wrapper runs directly: that
   takes about 1 ms instead of 6. Because those wheels depend on the mount, a
   daemon that quits while one still works replaces itself with `--hold-mount`,
   which does nothing but keep the mount until the last of them has ended.
   `--trigger` and `--links` start the daemon
   on demand if it is not already running.
4. **Selection capture via clipboard.** A long Alt press runs `--trigger`, which
   asks the focused file manager for Ctrl+C, and reads `text/uri-list` while the
   window is being set up in parallel. `clipboard.rs` is a native client of
   `ext-data-control` (or `wlr-data-control`): it notices the copy as soon as it
   happens, so the wheel opens at once. Before the copy it saves every format of
   the clipboard (all read at the same time, at most 800 ms and 64 MiB), and
   afterwards it gives them back. Wayland data lives only as long as its owner, so
   the daemon takes over: the trigger writes the saved formats to the daemon's
   socket and the daemon offers them until something else is copied. Quitting the
   tray app therefore drops a restored clipboard. A clipboard marked with
   `x-kde-passwordManagerHint` is never saved, because the password manager clears
   its own copy later and ours would stay. Without a data-control protocol the
   clipboard is read with `wl-paste` and not restored.
5. **XWayland for drag and drop.** `winit` 0.28 only emits file-drop events
   on X11, so wheels use XWayland when it can be reached. `HYPR_CONVERTER_NATIVE_WAYLAND=1`
   opts out.
6. **Wheel placement.** The wheel is a frameless, translucent, always-on-top
   window; once mapped, `desktop::place_wheel` centers it on the cursor where the
   desktop has an interface for that. It looks at the process id, so a second wheel
   does not move one that is still converting. niri and wlroots-style compositors do not
   share the cursor position, so `wayland::cursor` covers every output with an
   invisible layer-shell surface until the pointer enters one. niri then moves the
   wheel over IPC; elsewhere the wheel requests its position through XWayland.
   Without either, the compositor chooses the position.
7. **Progress reporting.** ffmpeg runs with `-progress pipe:1`; the wheel parses
   `out_time_ms` against the clip length or ffprobe duration and draws a real
   progress bar (falling back to a travelling segment until data arrives).
8. **Tap/hold detection.** The daemon reads the keyboards in `/dev/input` and
   turns Alt events into gestures (`input.rs`). Other keys cancel, and so does a
   mouse button held at the 450 ms mark, so Alt+drag opens nothing. On Hyprland
   with a Lua config the compositor does this instead and needs no permissions:
   Alt is bound as the raw `Alt_L` keysym (a modifier key does not trigger
   `ALT + ALT_L` binds). That press bind starts a 450 ms `hl.timer`. The release
   and every other key come from Hyprland's `input.keyboard.key` event, because
   Hyprland drops the `Alt_L` release bind once another bind used a key during
   the hold. A release inside the window of the previous tap opens the link
   wheel, otherwise it arms the next tap; holding past 450 ms opens the
   file-format wheel. Any other key, and mouse buttons and scrolling (passive
   binds), cancel the gesture. Hyprland 0.55 has no key event and falls back to
   an `Alt_L` release bind, where other keys cancel only if the user's own binds
   call `hyprland_converter_cancel_alt`, which stays as a hook.
9. **Link downloads.** `--links` opens a variant of the wheel with a text field.
   The URL is normalized to a `youtu.be` video id, then `yt-dlp` runs on a worker
   thread with `--print-to-file` for the final path and progress-template output
   parsed into the center bar. Dropped files are validated by
   `first_convertible_file`; the link wheel then hands the window over to a
   `WheelApp` in place.
10. **No OpenGL.** Loading a graphics driver took longer than everything else
    together. `raster.rs` draws egui's triangles on a few cores, redraws only
    what changed, and gives the same picture. The first frame is drawn while the
    display connection is still being made. On X11 the image is the window
    background, so the server repaints it by itself.
11. **Copy before encoding.** `convert.rs` asks ffprobe for the codecs and copies
    streams that fit the new container. Rotated, trimmed and very old files are
    encoded, and so is a copy whose length is off. WebM uses VP9's real-time mode
    and H.264 the `veryfast` preset with a lower CRF: measured quality stays
    about the same.
12. **GIF colors.** `gif.rs` picks 255 colors from a sample of the pixels and looks
    up the closest one in a 64×64×64 table. ffmpeg only decodes and shrinks the
    clip.
13. **AppImage packaging.** The program only needs the C library, so the AppImage
    contains just the binary, ncnn in `usr/lib`, the icon and the desktop entry. `ffmpeg` and
    `yt-dlp` are intentionally left as system dependencies.

## Building and using

See the [README](README.md) for the formats, the command line and the build, and
the [usage guide](USAGE.md) for everything else.

## Tests

`cargo test` covers upscaling (sizes, formats, 16 bits, transparency, GIFs, seams
between tiles, a lost card, video with sound, subtitles, HDR and rotation,
cancelling), crashes of the worker (with a script in its place), the notifications against a private bus with a fake service, the
texts and buttons of the wheel, and file type detection, image conversion (every pixel type to
every format, transparency, camera rotation), unusual videos and songs, 3D round-trips (OBJ → OBJ/STL/PLY/GLB), video → GIF, video → audio,
URI-list parsing, wheel format/output naming, YouTube URL normalization,
yt-dlp progress parsing, link action definitions, wheel hit-testing, Alt gesture
recognition, and monitor and Sway tree geometry. Tests
that need `ffmpeg` skip automatically when it is absent; the real-network
yt-dlp download test, a conversion benchmark and the tests that create virtual
input devices are marked
`#[ignore]` (run with `--ignored`).
