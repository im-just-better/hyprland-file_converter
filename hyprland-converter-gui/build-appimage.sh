#!/usr/bin/env bash
# Build a self-contained AppImage of Hyprland Converter.
#
# Usage:
#   ./build-appimage.sh            # build release + package
#   ./build-appimage.sh --skip-build
#
# Output: dist/HyprlandConverter-x86_64.AppImage
#
# Requirements (build host):
#   cargo, patchelf, gdk-pixbuf-query-loaders, gtk-update-icon-cache,
#   update-desktop-database, curl/wget, and FUSE (or APPIMAGE_EXTRACT_AND_RUN=1).
# Runtime: ffmpeg is NOT bundled; install it on the target machine for audio/video.

set -euo pipefail

ROOT="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
cd "$ROOT"

TOOLS_DIR="$ROOT/.appimage-tools"
APPDIR="$ROOT/build/appimage"
DIST_DIR="$ROOT/dist"
OUTPUT="$DIST_DIR/HyprlandConverter-x86_64.AppImage"
ARCH="${ARCH:-x86_64}"

skip_build=false
for arg in "$@"; do
    case "$arg" in
        --skip-build) skip_build=true ;;
        -h|--help)
            sed -n '2,16p' "$0" | sed 's/^# \{0,1\}//'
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

for tool in cargo curl patchelf; do
    command -v "$tool" >/dev/null 2>&1 || die "missing build tool: $tool"
done

# ---------------------------------------------------------------------------
# 1. Release build
# ---------------------------------------------------------------------------
if [[ "$skip_build" == false ]]; then
    log "Building release binary"
    cargo build --release
fi

BINARY="$ROOT/target/release/hyprland_converter_gui"
[[ -x "$BINARY" ]] || die "release binary not found at $BINARY"

# ---------------------------------------------------------------------------
# 2. Fetch packaging tools (cached in .appimage-tools)
# ---------------------------------------------------------------------------
mkdir -p "$TOOLS_DIR"
LINUXDEPLOY="$TOOLS_DIR/linuxdeploy-$ARCH.AppImage"
APPIMAGETOOL="$TOOLS_DIR/appimagetool-$ARCH.AppImage"
GTK_PLUGIN="$TOOLS_DIR/linuxdeploy-plugin-gtk.sh"

fetch() {
    local url="$1" dest="$2"
    [[ -s "$dest" ]] && return 0
    log "Downloading $(basename "$dest")"
    curl -fL --retry 3 -o "$dest" "$url"
    chmod +x "$dest"
}

fetch "https://github.com/linuxdeploy/linuxdeploy/releases/download/continuous/linuxdeploy-$ARCH.AppImage" "$LINUXDEPLOY"
fetch "https://github.com/AppImage/appimagetool/releases/download/continuous/appimagetool-$ARCH.AppImage" "$APPIMAGETOOL"
fetch "https://raw.githubusercontent.com/linuxdeploy/linuxdeploy-plugin-gtk/master/linuxdeploy-plugin-gtk.sh" "$GTK_PLUGIN"

# Some distros ship stray copies of GTK libraries in nested directories (for
# example /usr/lib/vmware/lib/libgdk_pixbuf-2.0.so.0/). The GTK plugin scans
# library directories recursively and can pick those up, then fails on their
# missing dependencies. Restrict its scan to the top level of each libdir.
if ! grep -q 'maxdepth 1' "$GTK_PLUGIN"; then
    log "Patching GTK plugin to avoid nested library decoys"
    sed -i 's|done < <(find "$directory" \\( -type l -o -type f \\) -name "$library" -print0)|done < <(find "$directory" -maxdepth 1 \\( -type l -o -type f \\) -name "$library" -print0)|' "$GTK_PLUGIN"
    sed -i 's|done < <(find "$directory" -name '\''\*.so'\'' -print0)|done < <(find "$directory" -maxdepth 1 -name '\''*.so'\'' -print0)|' "$GTK_PLUGIN"
fi

export PATH="$TOOLS_DIR:$PATH"
export ARCH
# Build tools are more reliable when extracted instead of mounted via FUSE.
export APPIMAGE_EXTRACT_AND_RUN=1

# Keep the packaged icon in sync with the source artwork.
if command -v rsvg-convert >/dev/null 2>&1 && [[ -f assets/icon.svg ]]; then
    rsvg-convert -w 512 -h 512 assets/icon.svg -o assets/hyprland-converter.png
elif [[ ! -f assets/hyprland-converter.png ]]; then
    die "assets/hyprland-converter.png is missing and rsvg-convert is unavailable"
fi

# ---------------------------------------------------------------------------
# 3. Assemble AppDir
# ---------------------------------------------------------------------------
log "Staging AppDir"
rm -rf "$APPDIR"
mkdir -p "$APPDIR/bin"
cp "$BINARY" "$APPDIR/bin/hyprland-converter"

log "Deploying dependencies (GTK plugin)"
"$LINUXDEPLOY" \
    --appdir "$APPDIR" \
    --executable "$APPDIR/bin/hyprland-converter" \
    --desktop-file assets/hyprland-converter.desktop \
    --icon-file assets/hyprland-converter.png \
    --plugin gtk

# ---------------------------------------------------------------------------
# 4. Package
# ---------------------------------------------------------------------------
log "Packing AppImage"
mkdir -p "$DIST_DIR"
rm -f "$OUTPUT"
"$APPIMAGETOOL" "$APPDIR" "$OUTPUT"

log "Done: $OUTPUT ($(du -h "$OUTPUT" | cut -f1))"
echo "Run it with: $OUTPUT"
