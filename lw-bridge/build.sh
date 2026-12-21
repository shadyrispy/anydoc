#!/bin/sh
# Builds liblw_anydoc.so: the Rust-facing shim (lw_anydoc_shim.c) linked with
# the lw.PPOCR.C static runtime, for one target.
#
# Usage: LW_SRC=/path/to/lw.PPOCR.C [CC=...] ./build.sh [outdir]
#
# LW_SRC must contain include/lw_infer.h and a CMake build of the runtime
# (`-DLW_RUNTIME_ONLY=ON`), i.e. build-v4/liblw_ppocr_c_static.a. Set CC to a
# cross compiler (e.g. `zig cc -target aarch64-linux-gnu.2.23`) when the host
# differs from the target.
set -eu
here=$(cd "$(dirname "$0")" && pwd)
src=${LW_SRC:?set LW_SRC to the lw.PPOCR.C source tree}
out=${1:-$here/out}
cc=${CC:-cc}
lib=$(find "$src" -name liblw_ppocr_c_static.a | head -n 1)
[ -n "$lib" ] || { echo "no liblw_ppocr_c_static.a under $src" >&2; exit 1; }
mkdir -p "$out"
# shellcheck disable=SC2086
$cc -O2 -fPIC -shared -I"$src/include" "$here/lw_anydoc_shim.c" "$lib" \
    -lpthread -lm -o "$out/liblw_anydoc.so"
echo "$out/liblw_anydoc.so"
