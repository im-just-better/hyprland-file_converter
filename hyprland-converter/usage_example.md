# Hyprland Converter Usage Examples

The Hyprland Converter is a command-line tool that can convert between various image file formats.

## Basic Usage

```bash
# Convert JPG to PNG
hyprland_converter -i input.jpg -o output.png

# Convert PNG to JPG with force overwrite
hyprland_converter -i input.png -o output.jpg --force

# Convert BMP to GIF
hyprland_converter -i input.bmp -o output.gif
```

## Supported Conversions

### Image Format Conversions
- JPG/JPEG → PNG, BMP, GIF
- PNG → JPG/JPEG, BMP, GIF  
- BMP → JPG/JPEG, PNG, GIF
- GIF → JPG/JPEG, PNG, BMP

## Command Line Options

- `-i, --input <INPUT>`: Input file path (required)
- `-o, --output <OUTPUT>`: Output file path (required)
- `-f, --force`: Force overwrite existing files (optional)

## Building from Source

To build the converter from source:

1. Install Rust (https://rustup.rs/)
2. Clone this repository
3. Navigate to the hyprland-converter directory
4. Run `cargo build --release`

The binary will be available at `target/release/hyprland_converter`.