#!/bin/bash

# Build script for Hyprland Converter
echo "Building Hyprland Converter..."

# Check if cargo is available
if ! command -v cargo &> /dev/null; then
    echo "Error: Cargo is not installed. Please install Rust first."
    exit 1
fi

# Check if FFmpeg libraries are available
echo "Checking for FFmpeg libraries..."
if ! pkg-config --exists libavformat libavcodec libavutil; then
    echo "Warning: FFmpeg libraries not found. Audio conversion may not work properly."
    echo "Install FFmpeg development libraries:"
    echo "  Ubuntu/Debian: sudo apt install libavformat-dev libavcodec-dev libavutil-dev"
    echo "  Fedora: sudo dnf install ffmpeg-devel"
    echo "  Arch Linux: sudo pacman -S ffmpeg"
fi

# Build the project
echo "Building release version..."
cargo build --release

if [ $? -eq 0 ]; then
    echo "Build successful!"
    echo "Binary location: ./target/release/hyprland_converter"
    echo ""
    echo "Usage examples:"
    echo "  ./target/release/hyprland_converter -i input.mp4 -o output.mp3"
    echo "  ./target/release/hyprland_converter -i input.jpg -o output.png"
else
    echo "Build failed!"
    exit 1
fi