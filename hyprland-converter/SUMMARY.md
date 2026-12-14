# Hyprland Converter - Project Summary

## Overview

This is a Rust-based file converter specifically designed for Hyprland that can convert between various image formats. The tool focuses on image conversion capabilities, providing a simple yet effective solution for format transformations.

## Features Implemented

1. **Cross-Format Image Conversion**:
   - JPG/JPEG → PNG, BMP, GIF
   - PNG → JPG/JPEG, BMP, GIF  
   - BMP → JPG/JPEG, PNG, GIF
   - GIF → JPG/JPEG, PNG, BMP

2. **Command-Line Interface**:
   - Input and output file specification with `-i` and `-o` flags
   - Force overwrite option with `--force` flag
   - Help command for usage information

3. **Error Handling**:
   - Checks for input file existence
   - Prevents overwriting existing files without force flag
   - Provides clear error messages for unsupported conversions

4. **Build System**:
   - Cargo-based project structure
   - Release build optimization
   - Dependency management with `image` and `clap` crates

## Technical Implementation

### Dependencies Used
- `image`: For image reading and writing in multiple formats
- `clap`: For command-line argument parsing
- `anyhow`: For error handling

### Key Design Decisions
1. Focused on image conversion only to avoid complex FFmpeg dependencies
2. Used the standard `image` crate which supports most common image formats
3. Simple command-line interface for ease of use in Hyprland environment
4. Proper error handling and validation

## Usage Examples

```bash
# Convert JPG to PNG
hyprland_converter -i input.jpg -o output.png

# Convert PNG to BMP with force overwrite
hyprland_converter -i input.png -o output.bmp --force

# Convert BMP to GIF
hyprland_converter -i input.bmp -o output.gif
```

## Build Instructions

1. Install Rust (https://rustup.rs/)
2. Navigate to the project directory
3. Run `cargo build --release`
4. Binary will be available at `target/release/hyprland_converter`

The converter is lightweight and efficient, designed specifically for use in the Hyprland environment where simplicity and performance are valued.