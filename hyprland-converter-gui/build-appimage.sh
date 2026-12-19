#!/usr/bin/env bash
# Build an AppImage of Hyprland Converter.
#
# Usage:
#   ./build-appimage.sh            # build release + package
#   ./build-appimage.sh --skip-build
#
# Output: dist/HyprlandConverter-x86_64.AppImage
#
# Requirements: cargo, curl and unzip.
# ffmpeg and yt-dlp are not bundled; install them on the target machine. The
# upscaling engine (ncnn) is, as a library next to the program.

set -euo pipefail

ROOT="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
cd "$ROOT"

ARCH="${ARCH:-x86_64}"
TOOLS_DIR="$ROOT/.appimage-tools"
APPDIR="$ROOT/build/appimage"
OUTPUT="$ROOT/dist/HyprlandConverter-$ARCH.AppImage"
BINARY="$ROOT/target/release/hyprland_converter_gui"
APPIMAGETOOL="$TOOLS_DIR/appimagetool-$ARCH.AppImage"
NCNN_VERSION="20261020"
NCNN_ZIP_SHA256="d3152bf1bc0003b41f7cc8f50636df4fa28c87e63afaa21122e5f4bf759f50ca"
NCNN_LIB="$TOOLS_DIR/ncnn/libncnn.so.1"
NCNN_LICENSE="$TOOLS_DIR/ncnn/LICENSE.txt"
NCNN_STAMP="$TOOLS_DIR/ncnn/version"

skip_build=false
for arg in "$@"; do
    case "$arg" in
        --skip-build) skip_build=true ;;
        -h|--help)
            sed -n '2,13p' "$0" | sed 's/^# \{0,1\}//'
            exit 0
            ;;
        *)
            echo "Unknown option: $arg" >&2
            exit 2
            ;;
    esac
done

log() { printf '\n\033[1;36m==> %s\033[0m\n' "$*"; }
die() { printf '\033[1;31merror:\033[0m %s\n' "$*" >&2; exit 1; }

for tool in cargo curl unzip sha256sum; do
    command -v "$tool" >/dev/null 2>&1 || die "missing build tool: $tool"
done

if [[ "$skip_build" == false ]]; then
    log "Building release binary"
    cargo build --release
fi
[[ -x "$BINARY" ]] || die "release binary not found at $BINARY"

if [[ ! -s "$APPIMAGETOOL" ]]; then
    log "Downloading appimagetool"
    mkdir -p "$TOOLS_DIR"
    curl -fL --retry 3 -o "$APPIMAGETOOL.part" \
        "https://github.com/AppImage/appimagetool/releases/download/continuous/appimagetool-$ARCH.AppImage"
    chmod +x "$APPIMAGETOOL.part"
    mv "$APPIMAGETOOL.part" "$APPIMAGETOOL"
fi

# The upscaler is ncnn. It is loaded at run time, so the program starts without
# it, but the AppImage carries it in usr/lib, where the program looks.
# The version is stored after the download, so that raising it fetches the new
# library. One without a stored version is fetched once more.
if [[ ! -s "$NCNN_LIB" || "$(cat "$NCNN_STAMP" 2>/dev/null || true)" != "$NCNN_VERSION" ]]; then
    log "Downloading ncnn $NCNN_VERSION"
    mkdir -p "$TOOLS_DIR/ncnn"
    # The license belongs to the version as well.
    rm -f "$NCNN_LICENSE" "$NCNN_STAMP"
    zip="$TOOLS_DIR/ncnn-$NCNN_VERSION.zip"
    curl -fL --retry 3 -o "$zip.part" \
        "https://github.com/Tencent/ncnn/releases/download/$NCNN_VERSION/ncnn-$NCNN_VERSION-ubuntu-2204-shared.zip"
    echo "$NCNN_ZIP_SHA256  $zip.part" | sha256sum --check --quiet \
        || { rm -f "$zip.part"; die "the ncnn download does not match its checksum"; }
    mv "$zip.part" "$zip"
    # libncnn.so.1 in the archive is a link; the real file has the full version.
    unzip -p "$zip" "*/lib/libncnn.so.1.0.$NCNN_VERSION" > "$NCNN_LIB.part"
    mv "$NCNN_LIB.part" "$NCNN_LIB"
    echo "$NCNN_VERSION" > "$NCNN_STAMP"
fi
if [[ ! -s "$NCNN_LICENSE" ]]; then
    curl -fL --retry 3 -o "$NCNN_LICENSE.part" \
        "https://raw.githubusercontent.com/Tencent/ncnn/$NCNN_VERSION/LICENSE.txt"
    mv "$NCNN_LICENSE.part" "$NCNN_LICENSE"
fi

log "Packing AppImage"
rm -rf "$APPDIR"
mkdir -p "$APPDIR/usr/bin" "$APPDIR/usr/lib" "$(dirname "$OUTPUT")"
mkdir -p "$APPDIR/usr/share/doc/hyprland-converter"
# AppRun can be the program itself instead of a script.
cp "$BINARY" "$APPDIR/usr/bin/hyprland-converter"
cp "$NCNN_LIB" "$APPDIR/usr/lib/libncnn.so.1"
if command -v strip >/dev/null 2>&1; then
    strip --strip-unneeded "$APPDIR/usr/lib/libncnn.so.1" || true
fi
cp assets/models/README.md "$APPDIR/usr/share/doc/hyprland-converter/models-README.md"
cp "$NCNN_LICENSE" "$APPDIR/usr/share/doc/hyprland-converter/ncnn-LICENSE.txt"
cp assets/hyprland-converter.desktop assets/hyprland-converter.png "$APPDIR/"
ln -s hyprland-converter.png "$APPDIR/.DirIcon"
ln -s usr/bin/hyprland-converter "$APPDIR/AppRun"
rm -f "$OUTPUT"
# Extracting the tool also works where FUSE is missing. Small blocks take less
# memory while the daemon keeps the AppImage mounted.
ARCH="$ARCH" APPIMAGE_EXTRACT_AND_RUN=1 "$APPIMAGETOOL" \
    --mksquashfs-opt -b --mksquashfs-opt 32K "$APPDIR" "$OUTPUT"

log "Done: $OUTPUT ($(du -h "$OUTPUT" | cut -f1))"
echo "Run it with: $OUTPUT"
