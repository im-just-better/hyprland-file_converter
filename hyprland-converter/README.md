# Hyprland Converter

A file format converter designed for Hyprland that can convert between various image formats.

## Features

- Convert between common image formats (JPG, PNG, BMP, GIF)
- Cross-format conversions (e.g., JPG to PNG, PNG to BMP)
- Command-line interface with clear usage instructions
- Force overwrite option for existing files
- Error handling for invalid inputs and unsupported conversions

## Supported Conversions

### Image Formats
- JPG/JPEG → PNG, BMP, GIF
- PNG → JPG/JPEG, BMP, GIF  
- BMP → JPG/JPEG, PNG, GIF
- GIF → JPG/JPEG, PNG, BMP

## Installation

1. Install Rust (https://rustup.rs/)
2. Clone this repository
3. Navigate to the `hyprland-converter` directory
4. Build the project:
   ```bash
   cargo build --release
   ```

The binary will be available at `target/release/hyprland_converter`.

## Usage

```bash
# Convert JPG to PNG
hyprland_converter -i input.jpg -o output.png

# Convert PNG to JPG with force overwrite
hyprland_converter -i input.png -o output.jpg --force

# Convert BMP to GIF
hyprland_converter -i input.bmp -o output.gif
```

## Command Line Options

- `-i, --input <INPUT>`: Input file path (required)
- `-o, --output <OUTPUT>`: Output file path (required)
- `-f, --force`: Force overwrite existing files (optional)

## Requirements

- Rust 1.70+
- Standard system libraries for image processing

## License

This project is licensed under the MIT License.