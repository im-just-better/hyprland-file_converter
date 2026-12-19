#!/usr/bin/env bash
# Checks formatting and lints, runs the tests, and the Hyprland gesture test.
set -euo pipefail

cd "$(dirname "${BASH_SOURCE[0]}")"

command -v cargo >/dev/null || { echo "Error: cargo is not installed." >&2; exit 1; }

cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test

if command -v lua >/dev/null; then
    lua tests/hyprland_gestures.lua
else
    echo "Skipped the Lua test: lua is not installed"
fi

echo "All tests passed"
