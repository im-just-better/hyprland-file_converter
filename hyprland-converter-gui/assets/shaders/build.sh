#!/usr/bin/env bash
# Compiles every variant of the shaders to spirv/<name>.spv, which is committed, so
# that building the program needs no glslc. A test (`vulkan::tests`) fails when a
# source changed and this was not run: spirv/sources.sha256 says which they were.
set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")"

command -v glslc >/dev/null || { echo "Error: glslc is not installed." >&2; exit 1; }

# name  source  defines...
variants() {
    echo "ring ring.comp"
    for bits in 8 16; do
        echo "first-$bits first.comp BITS=$bits"
    done
    for rows in 8 4; do
        echo "middle-$rows middle.comp ROWS=$rows"
    done
    echo "last-2 last.comp BLOCKS=1"
    echo "last-4 last.comp BLOCKS=3"
    for scale in 2 4; do
        echo "error-$scale error.comp SCALE=$scale"
        for bits in 8 16; do
            echo "compose-$scale-$bits compose.comp SCALE=$scale BITS=$bits"
        done
    done
}

rm -f spirv/*.spv
variants | while read -r name source defines; do
    flags=()
    for define in $defines; do flags+=("-D$define"); done
    glslc --target-env=vulkan1.3 -O "${flags[@]}" "$source" -o "spirv/$name.spv"
    if command -v spirv-val >/dev/null; then
        spirv-val --target-env vulkan1.3 --scalar-block-layout "spirv/$name.spv"
    fi
done

sha256sum build.sh ./*.comp ./*.glsl | sed 's| \./| |' >spirv/sources.sha256
echo "Compiled $(ls spirv/*.spv | wc -l) shaders."
