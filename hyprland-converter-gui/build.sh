#!/bin/bash

# Build script for Hyprland Converter GUI
echo "Building Hyprland Converter GUI..."

# Check if cargo is available
if ! command -v cargo &> /dev/null; then
    echo "Error: Cargo is not installed. Please install Rust first."
    exit 1
fi

# Build the project
echo "Building release version..."
cargo build --release

if [ $? -eq 0 ]; then
    echo "Build successful!"
    echo "Binary location: ./target/release/hyprland_converter_gui"
    echo ""
    echo "Run with:"
    echo "  ./target/release/hyprland_converter_gui"
    echo ""
    echo "To build a portable AppImage instead, run:"
    echo "  ./build-appimage.sh"
else
    echo "Build failed!"
    exit 1
fi