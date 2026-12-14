#!/bin/bash

# Simple test script for the converter
echo "Testing Hyprland Converter..."

# Check if cargo is available
if ! command -v cargo &> /dev/null; then
    echo "Error: Cargo is not installed"
    exit 1
fi

# Build the project
echo "Building project..."
cargo build --release

if [ $? -eq 0 ]; then
    echo "Build successful!"
    echo "Usage examples:"
    echo "  ./target/release/hyprland_converter -i input.mp4 -o output.mp3"
    echo "  ./target/release/hyprland_converter -i input.jpg -o output.png"
else
    echo "Build failed!"
    exit 1
fi