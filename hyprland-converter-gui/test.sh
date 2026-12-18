#!/bin/bash

# Test script for Hyprland Converter GUI
echo "Testing Hyprland Converter GUI build..."

# Check if cargo is available
if ! command -v cargo &> /dev/null; then
    echo "Error: Cargo is not installed. Please install Rust first."
    exit 1
fi

echo "Checking project structure..."
if [ ! -f "Cargo.toml" ]; then
    echo "Error: Cargo.toml not found"
    exit 1
fi

echo "Running cargo check..."
cargo check

if [ $? -eq 0 ]; then
    echo "✓ Project compiles successfully"
else
    echo "✗ Project failed to compile"
    exit 1
fi

echo "Running Hyprland gesture test..."
if command -v lua &> /dev/null; then
    if lua tests/hyprland_gestures.lua; then
        echo "✓ Hyprland gesture test passed"
    else
        echo "✗ Hyprland gesture test failed"
        exit 1
    fi
else
    echo "Skipped: lua is not installed"
fi

echo "Build test completed successfully!"