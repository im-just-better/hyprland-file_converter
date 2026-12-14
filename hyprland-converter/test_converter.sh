#!/bin/bash

# Test script for Hyprland Converter
echo "Testing Hyprland Converter..."

# Check if binary exists
if [ ! -f "target/release/hyprland_converter" ]; then
    echo "Error: Binary not found. Please build the project first with 'cargo build --release'"
    exit 1
fi

echo "Binary found. Running tests..."

# Test 1: Help command
echo "Test 1: Help command"
./target/release/hyprland_converter --help

# Test 2: Invalid input file
echo -e "\nTest 2: Invalid input file"
./target/release/hyprland_converter -i nonexistent.jpg -o output.png

# Test 3: Valid usage example (if we had sample images)
echo -e "\nTest 3: Valid conversion (will fail if no input)"
./target/release/hyprland_converter -i input.jpg -o output.png

echo "Tests completed."