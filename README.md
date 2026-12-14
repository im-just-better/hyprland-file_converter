# Hyprland Converter Suite

This project provides two implementations of a file converter for Hyprland
environments:

## 1. Command-Line Converter (`hyprland-converter`)

A lightweight, fast command-line tool focused on image format conversion with:
- Simple CLI interface with `-i` (input) and `-o` (output) flags
- Error handling for invalid inputs and unsupported conversions
- Cross-platform compatibility using standard Rust dependencies
- Fast build times without complex dependencies

## 2. GUI Converter (`hyprland-converter-gui`)

A graphical user interface built with `egui` that provides:
- Drag-and-drop file support with hover feedback
- Automatic file type recognition (images, audio, video)
- Inline image preview plus type/size/extension badges
- Thunar launcher and native file picker
- Format pills limited to valid output types
- Background conversion with progress and clear success/error messages
- A self-contained AppImage build

## Features

Both versions support conversions between:
- **Images**: JPG/JPEG, PNG, BMP, GIF, WebP, TIFF
- **Audio**: MP3, WAV, FLAC, AAC, OGG, M4A, WMA
- **Video**: MP4, MOV, AVI, MKV, WMV, WebM, FLV, MPG, MPEG

## Usage

### Command-Line Version:
```bash
# Build the project
cargo build --release

# Convert files
hyprland_converter -i input.jpg -o output.png
hyprland_converter -i input.mp4 -o output.mp3 --force
```

### GUI Version:
```bash
# Build and run
cargo build --release
./target/release/hyprland_converter_gui

# Or use the AppImage
./dist/HyprlandConverter-x86_64.AppImage
```
Then drag a file onto the interface (or use **Choose file**) to begin conversion.

### AppImage

Build a portable AppImage with:

```bash
cd hyprland-converter-gui
./build-appimage.sh
```

The result is `hyprland-converter-gui/dist/HyprlandConverter-x86_64.AppImage`.
GTK is bundled; install `ffmpeg` on the target machine for audio/video
conversion.

## Implementation Notes

Both versions are functional. The GUI supports drag and drop, a Thunar launcher,
a native file picker, format selection, background conversion, and ffmpeg-based
audio/video conversion.

On Wayland, `winit` (the windowing layer used by `eframe`) cannot receive file
drops yet, so the GUI starts through XWayland and opens Thunar in X11 mode. This
makes drag and drop from Thunar work on Hyprland. Setting
`HYPR_CONVERTER_NATIVE_WAYLAND=1` keeps the app on native Wayland, in which case
use the **Choose file** picker instead of drag and drop.

Both implementations are designed specifically for Hyprland environments,
balancing performance with functionality while maintaining a clean, user-friendly
experience.
