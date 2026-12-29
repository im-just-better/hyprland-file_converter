# Hyprland Converter - Project Summary

## Overview

A tray-resident, wheel-only file converter for Wayland desktops, built with
`egui`. There is no full converter window. The app runs as a
background daemon with a StatusNotifier tray icon, and all interaction happens
through radial wheels:

- **Hold Alt** with a file selected in any graphical file manager, or a file copied in any
  other window: radial format wheel
- **Double-tap Alt** anywhere: YouTube link downloader wheel
- **Drag a file** onto the link wheel: switches to the format ring for that file
- **Click outside** a wheel: closes it, unless a job runs
- **Tray menu**: open the link wheel, pick a file, set up the Alt gestures, or quit

It ships as a self-contained AppImage.

<img src="assets/wheel.png" alt="Format wheel for an image" width="360">

## Features

1. **Tray daemon**
   - No-argument launch starts the daemon and registers a tray icon
   - Left-click opens the YouTube link wheel
   - Right-click offers *Open YouTube link wheel*, *Convert a file…*, *Set up the Alt gestures…*
     (only while a permission is missing), *Quit*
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
- `x11rb`, `wayland-client` 0.29: showing the drawn image; on KDE also the Alt keys (XInput2)
- `image` 0.25, `jpeg-encoder`: image decoding and conversion
- `gif`, `color_quant`, `rayon`: GIF encoding on all cores
- `ksni` 0.3: KDE/freedesktop StatusNotifier tray icon (blocking API,
  `async-io` runtime)
- `ash`: Vulkan, for our own upscaling engine; the driver is loaded at run time
- `ncnn` (bundled in the AppImage, loaded with `libloading` when it is needed): runs the
  upscaling networks on graphics cards without matrix cores; the two models are embedded
  in the program
- `anyhow`: error reporting
- `gltf`, `serde_json`: glTF/GLB loading and writing
- `ffmpeg` (system binary): audio and video conversion
- `yt-dlp` (system binary): YouTube link downloads

- `wayland-client`, `wayland-protocols-wlr`, `wayland-protocols-misc`: focused
  window and virtual keyboard on wlroots-style compositors
- `zbus`: KWin scripts on KDE Plasma, and the portal's file picker
- `evdev`, `nix`: Alt gestures and mouse clicks from `/dev/input`, Ctrl+C through `/dev/uinput`

### Source layout

| File | Purpose |
|---|---|
| `main.rs` | command line |
| `daemon.rs`, `tray.rs` | background process, socket, tray icon |
| `desktop.rs` | everything that differs between desktops |
| `wayland.rs`, `kwin.rs`, `input.rs` | protocol, KWin and evdev/uinput backends |
| `xkeys.rs` | Alt through XWayland on KDE (XInput2 raw keys), no permission needed |
| `access.rs` | the tray item that sets the udev rules up with `pkexec`, and what is missing |
| `outside.rs` | the clicks outside a wheel: timing rules without a window |
| `capture.rs`, `filemanager.rs` | reading the selected file |
| `clipboard.rs` | saving, restoring and watching the Wayland clipboard |
| `wheel.rs`, `ring.rs` | the two wheels and their drawing |
| `window.rs`, `raster.rs` | the window, and drawing it on the CPU |
| `picker.rs` | the *Convert a file…* dialog |
| `convert.rs`, `gif.rs`, `mesh.rs`, `obj.rs`, `ply.rs`, `stl.rs`, `youtube.rs` | conversions and downloads |
| `webp_decode.rs`, `lzw.rs`, `bits.rs` | WebP pictures by libwebp, the compression of still GIFs |
| `dedupe.rs`, `number.rs`, `polygon.rs` | 3D models: merging equal vertices, reading numbers, cutting polygons |
| `job.rs` | running ffmpeg and yt-dlp: progress, errors, cancelling, several programs at once |
| `gpu.rs` | what is known of a graphics card, which one to use, and the turn on it |
| `vulkan.rs`, `assets/shaders/` | our own upscaling engine for cards with matrix cores |
| `ncnn.rs` | the thin wrapper around the ncnn library, for the other cards |
| `upscale_cpu.rs` | our own upscaling kernel for the processor |
| `model.rs` | reads the numbers of the networks from the embedded files |
| `tuning.rs` | finds the fastest way that is right on this graphics card |
| `graphics.rs` | cards and drivers of the system, hints, `--graphics` |
| `worker.rs` | the process that upscaling runs in, and what to do when it crashes |
| `upscale.rs` | tiles, borders, number formats, recovery from a lost graphics card, changed areas |
| `upscale_image.rs` | upscaling picture files and GIF animations |
| `upscale_video.rs` | upscaling video: decoder, workers, encoder |
| `notify.rs` | desktop notifications, also for a job without a window |

### Upscaling

- **Networks.** Two small SRVGGNetCompact networks (CC-BY-4.0, in
  `assets/models/`, see its README): `2xNomosUni_compact_multijpg` for 2× and
  `4xLSDIRCompactC3` for 4×. They are 18 convolutions of 3×3 with 64 channels, a few
  megabytes each and fast enough for video; other models of the same families were
  compared while developing, and larger ones are slower.
- **Three ways to run them.** They make the same picture, within 1 to 3 of 255:

  | Way | Where | One run, for a pixel of the source, 2× / 4× |
  |---|---|---|
  | our own engine, `vulkan.rs` | cards with matrix cores: NVIDIA RTX, AMD RX 7000 and newer with RADV | 27 / 31 ns (RTX 3060) |
  | ncnn, `ncnn.rs` | the other cards with Vulkan | 86 / 111 ns (RTX 3060) |
  | our own kernel, `upscale_cpu.rs` | no card, or one that fails | about 600 ns (8 cores, AVX-512) |

- **The engine** (`vulkan.rs`, shaders in `assets/shaders/`) uses
  `VK_KHR_cooperative_matrix` with matrices of 16×16 in 16 bits. The 16 middle layers
  are one pass each, convolution and PReLU together, and a subgroup makes 16×8 pixels
  at once (16×4 on AMD, whose compiler runs out of registers with 8 rows). The first and
  last passes read and write the packed samples of the picture, so nothing is converted
  on the processor. The order of the loops in `middle.comp` is what NVIDIA's compiler fits
  in registers: change it and the pass takes three times as long. Only a card that lists
  exactly the matrices, limits and features that the shaders use gets it (`fit`), so an
  unknown one keeps ncnn. The SPIR-V is committed; `assets/shaders/build.sh` makes it again
  (needs glslc), and a test fails when that was forgotten. A pipeline takes 0.7 to 3 s to
  compile, so the compiled ones are kept in
  `~/.cache/hyprland-converter/pipelines-<card>.bin`.
- **The processor's kernel** (`upscale_cpu.rs`) is Winograd F(4×4, 3×3) in AVX-512, AVX2
  or plain Rust, chosen at run time. Each thread takes a rectangle through all the layers in
  bands of four rows, which stay in the cache. It is six times as fast as ncnn on the
  processor, needs no library, and is the judge of the cards: their results are compared
  with its result.
- **ncnn** is loaded with `dlopen` when a card needs it, so the program starts and
  converts without it, and the AppImage carries it in `usr/lib`. The layers after the last
  convolution have `31=1` in the `.param` files, which keeps them at 32 bits: coordinates
  in 16 bits drew stripes. (The engine has its own shaders for that part and calculates it
  in 32 bits.)
- **Tiles.** A picture is cut into near-equal tiles of at most 1920 × 1088 pixels, also
  limited so that they use at most half of the graphics memory. Each tile gets `PAD` = 14
  pixels of real neighbours, or `EDGE` = 6 where it only repeats the edge of the picture,
  which is cut off again. The engine's shaders need multiples of 16 × 8, so its tiles get
  more where that is missing, always from inside one fixed area of the whole frame (`sides`
  in `vulkan.rs`): what the network sees at an edge must not depend on the tile, or the edge
  of a video would flicker. A tile that fails is tried in quarters down to 64 pixels, and
  when the quarters work (too little memory) the tiles after it are smaller at once.
- **One run at a time.** Two runs on the card at once made the graphics driver
  fail now and then; the second thread only prepares the next tile. The card still works
  96 to 99% of the time. A lock on `$XDG_RUNTIME_DIR/hyprland-converter.card`
  makes other wheels take turns too, and whoever waits holds `hyprland-converter.next`, so
  that a long video cannot take the card again and again before a picture gets it.
- **A process of its own** (`worker.rs`). A driver that crashes takes its process
  with it, so upscaling runs in `--upscale-worker`, which reports its progress, the
  notes and what it is doing on the card, a line each. A crash in a test skips that
  way. A crash at work is tried once more; when the engine crashes a second time, ncnn takes
  over on the card, and when that does, or when the driver crashes while it starts, the
  processor, where no driver is loaded at all.
  A watchdog ends a worker whose driver does not answer (30 s to start, 120 s to load,
  60 s for a run). The worker and its ffmpegs share a process group and die with the
  wheel, whatever ends it. `--graphics` works the same way.
- **Ways per card** (`tuning.rs`). What is fast and right depends on the card and driver, so
  each way that the card claims to support is tried on it at the first use: the engine
  and ncnn's `safe` (Winograd, 32 bits), `half` (Winograd, 16 bits) and `matrix` (no
  Winograd, 16 bits, on matrix cores). The result is compared with the processor's, and
  the engine's also with itself. The fastest right one is kept in
  `~/.cache/hyprland-converter/graphics.json` until the driver, ncnn, the shaders or the test
  change. With NVIDIA's driver the engine is tried first and taken at once when it is right,
  as nothing of ncnn comes near it; with the others it comes last and has to win. An error
  (a game has all the memory) is not remembered until it came twice in a row. Nothing right
  means the next card, if there is one, and then the processor. A card that needs more than
  400 ns a pixel is compared with the processor, which is taken when it is 1.3 times faster.
  A small first run makes the test picture fit slow cards. A way that crashed the driver in
  the test, or twice at work, is skipped.
- **NVIDIA's shader analysis.** The driver analyses a hot shader that it finds in its own disk
  cache in the background, and for five runs ours works with counters in it, up to 29 times
  as slow: every job longer than 5 s lost 1.2 (360p) to 4.5 s (1080p). So while the engine
  is in use the worker gets `__GL_SHADER_DISK_CACHE=0`, unless you have set it yourself.
- **Time limit.** The measured speed also limits the tile, so that one run takes
  at most 0.4 s: amdgpu resets a card that is busy for too long.
- **Drivers** (`gpu.rs`, `graphics.rs`). Of several drivers for one AMD card RADV is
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
  calculates, with `HYPRLAND_CONVERTER_SOFTWARE_CARD=1` in a debug build, but only ncnn's ways.
- **Breaking it on purpose** (debug builds). `--upscale 2|4 <file>` does what the
  wheel does, and `HYPRLAND_CONVERTER_BREAK` is one of `start`, `test-engine`, `test-half`,
  `test-matrix`, `run:N`, `once:run:N` (with a new file in
  `HYPRLAND_CONVERTER_BREAK_ONCE`), `lost:N` and `hang` (with
  `HYPRLAND_CONVERTER_WATCHDOG=4`). Set `XDG_CACHE_HOME` too, or your real card is
  marked as crashing.
- **What is left.** The card is busy all the time, nearly all of it in the 16 middle layers,
  and at 170 W the RTX 3060 lowers its clock from 1980 to about 1780 MHz. Winograd on
  the matrix cores, other shapes of matrices and more passes at once were tried and are
  not faster. `bench_upscale` in `upscale_video.rs` measures whole files.
- **A lost card** (suspend, driver reset): when even the smallest tile fails, the
  network and the graphics instance are made again after a pause
  of 1, 3 and 10 seconds, at most three times without a tile that worked. After that the processor does the rest, from the same frame on.
  A card that is lost is never cleaned up, as the driver may hang in it.
- **Color.** 8 and 16 bit samples; alpha is made larger as a gray picture after
  the hidden color of transparent pixels was spread to its neighbours; GIFs keep
  the palette of the original frames and dither each frame as soon as it is made.
- **Video.** ffmpeg decodes to PPM (colors converted to RGB with the right
  matrix, at a steady rate), two workers enlarge the frames, a writer puts them
  in order and a second ffmpeg encodes, copying sound, subtitles and chapters
  from the source. Only the rectangle of a frame that differs from the one before
  is made again. Nothing goes through a file, the queues are short, and the
  memory stays flat.
- **Encoders.** The card is so fast that the encoder can hold it up. x264 `faster` crf 18 and
  x265 `superfast` crf 18 are used where the processor keeps up (`holds_up`, from the
  measured speed of the card and the number of threads), and NVIDIA's encoder where it would
  not: at 4×, and at 2× with fewer threads. Its constant QP 21 (H.264) and 23 (HEVC) give at
  least the quality of the processor's (VMAF, SSIM), in files up to 1.6 times as large. HDR10
  always goes to x265, which writes its numbers. If the card's encoder fails, the video starts
  again with the processor's.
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

Ctrl+C is only typed into a known file manager. In any other window, with no focus, or
when the focus is unknown, nothing is typed (Ctrl+C would interrupt a focused terminal) and
the wheel uses a file the user has copied. Holding Alt over a wheel opens nothing.

| Desktop | Alt gestures without Hyprland's config | Click outside a wheel |
|---|---|---|
| Hyprland | its Lua config | SIGURG from the config, and mice |
| Sway, niri | `/dev/input` | mice (no touchpad taps), SIGURG |
| KDE Plasma 6.1+ | XWayland (`xkeys.rs`), no permission | focus lost (click to focus) |
| KDE Plasma older | `/dev/input` | focus lost |
| GNOME, others | `/dev/input` | focus lost |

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
   clipboard is read with `wl-paste` and not restored. When the copy changed nothing
   (nothing selected), or the focus is not a file manager, the file that was already
   in the clipboard is used; when something unsupported was copied (a folder), nothing
   (`capture::plan`, `after_copy`).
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
   call `hyprland_converter_cancel_alt`, which stays as a hook. On KDE Plasma 6.1 and
   newer KWin passes Alt, and the keys pressed while Alt is down, to XWayland (default
   setting `XwaylandEavesdrops`, not `None` in `kwinrc`), also when a native window has
   the focus. The daemon reads them as XInput2 raw keys on the root window (keycode is the
   evdev code plus 8), unless a keyboard in `/dev/input` is read already, or every key
   would count twice. Whether KWin does this is told by its version (D-Bus
   `supportInformation`) and the setting; it is asked in the background, as KWin may start
   later than the daemon. Without any way to see Alt the daemon says so in a
   notification and the tray offers *Set up the Alt gestures…*: a question, then `pkexec`
   runs a script of constants that adds udev rules (`uaccess` for keyboards and mice, and
   for `/dev/uinput`), keeping rules from an earlier run. Typing Ctrl+C waits for Alt
   to be up with the same sources; if none can tell, nothing is typed.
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
    about the same. A picture without times (H.264 in WMV or AVI) is never copied:
    the copy plays B-frames in stored order. WebM from 10-bit or 4:4:4 sources
    becomes 8-bit 4:2:0 at CRF 36 (profile 0 plays everywhere, and is faster), except
    HDR, which would show bands. Where
    NVIDIA's driver is loaded and the card is free (`gpu::try_lock_card`, without
    waiting), MP4 and Matroska of 4 seconds of 1080p or more are encoded with
    `h264_nvenc` (`p1`, constant QP 26): 2.5 to 3 times as fast on long videos,
    the size within 20% either way; if ffmpeg fails, x264 does it again.
12. **GIF colors.** `gif.rs` picks 255 colors from a sample of the pixels and looks
    up the closest one in a 64×64×64 table. ffmpeg only decodes and shrinks the
    clip.
13. **AppImage packaging.** The program only needs the C library, so the AppImage
    contains just the binary, ncnn in `usr/lib`, the icon and the desktop entry. `ffmpeg` and
    `yt-dlp` are intentionally left as system dependencies. It starts with glibc 2.35 and
    newer (Ubuntu 22.04, Debian 12): `old_glibc.rs` has the two functions that a newer glibc
    would ask for, and `build-appimage.sh` warns when another one comes.

14. **Click outside closes the wheel.** `window.rs` only passes events on; `outside.rs`
    decides, with times as arguments (tested without a window). Never while a job runs
    (`App::reaction`), and never through `CloseRequested`, which cancels a job. Where the
    focus moves only with clicks (KDE with click to focus, others) a focus lost for 100 ms
    after it was had is the click. Where the mouse also moves it (Hyprland, Sway, niri) it
    means nothing: the click is a press from the mice or a SIGURG (default action: none, so
    older wheels survive it; Hyprland's Lua sends it to every window of class
    `hyprland-converter-wheel`) that the window itself did not get from 50 ms before to
    150 ms after. A press on the transparent corners (outside the ring's outer radius)
    counts too. The link wheel takes files dragged from a file manager, and pressing on the
    file is a click outside: it asks `desktop::focus()` off the event loop; a file manager
    keeps it open (asked again every second while the wheel has no focus), another window
    closes it, an unknown focus (GNOME) closes after 2 s, and a hovering file blocks all of
    it.
15. **One wheel at a time.** Every gesture starts a process, so a wheel holds a lock on
    `$XDG_RUNTIME_DIR/hyprland-converter.wheel` (`daemon::only_wheel`) from the moment its
    file is known until its window is gone; the kernel frees it when the process dies. A
    gesture that finds it taken does nothing, a file from the command line or the dialog
    says so. Not held while looking for the file, nor by work in the background.
16. **Pictures.** WebP is read by libwebp, which is linked for writing anyway and gives the
    same pixels as `image` up to three times as fast; `image` still reads animations and
    says what is wrong with damaged files. A still GIF is compressed in strips of a million
    pixels at once, joined by clear codes. TIFF with transparency is written with the tag
    that says so, or other programs show it opaque. Tried and left out: our own parallel PNG
    writer (30 ms less for 12 megapixels, 500 lines), libwebp for lossless files (4 to 15
    times slower), fewer samples for the GIF colors (worse).
17. **3D models.** Text is cut into pieces that all cores read, and equal vertices are merged
    in shards by hash (`dedupe.rs`), numbered as a single table would. Plain PLY files have
    quick readers; anything unusual goes the slow way, which also finds the errors.
    A polygon that is not convex is cut by ears, because a fan would cover the wrong area.
18. **Sound is not cut into pieces.** Encoding a long track in pieces at once was 5 to 7 times
    as fast, but MP3 then needs a hand-made LAME header and both formats lose about 0.1 to
    0.2 dB, and nobody tried it with another ffmpeg or other players.

## Building and using

See the [README](README.md) for the formats, the command line and the build, and
the [usage guide](USAGE.md) for everything else.

## Tests

`cargo test` covers upscaling (sizes, formats, 16 bits, transparency, GIFs, seams
between tiles, a lost card, video with sound, subtitles, HDR and rotation,
cancelling), the processor's kernels against the plain calculation, the engine against
the processor (only where a card can run it), what a card must be able to do (with
descriptions of cards that nobody here has), crashes of the worker (with a script in its place), the notifications against a private bus with a fake service, the
texts and buttons of the wheel, and file type detection, image conversion (every pixel type to
every format, transparency, camera rotation), unusual videos and songs, 3D round-trips (OBJ → OBJ/STL/PLY/GLB), video → GIF, video → audio,
URI-list parsing, wheel format/output naming, YouTube URL normalization,
yt-dlp progress parsing, link action definitions, wheel hit-testing, Alt gesture
recognition (also from XWayland keys), kwinrc and KWin version parsing, the udev rules and their
union, which clipboard file a hold of Alt uses, clicks outside a wheel (timing, the drag exception,
corners), and monitor and Sway tree geometry. Tests
that need `ffmpeg` skip automatically when it is absent; the real-network
yt-dlp download test, a conversion benchmark and the tests that create virtual
input devices are marked
`#[ignore]` (run with `--ignored`).
