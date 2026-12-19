#!/usr/bin/env bash
# Builds the release binary.
set -euo pipefail

cd "$(dirname "${BASH_SOURCE[0]}")"

command -v cargo >/dev/null || { echo "Error: cargo is not installed." >&2; exit 1; }

cargo build --release

echo "Built: $PWD/target/release/hyprland_converter_gui"
echo "For a portable AppImage run ./build-appimage.sh"
