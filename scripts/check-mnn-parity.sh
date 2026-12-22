#!/usr/bin/env bash
# Regression check for the MNN backend:
#   1. the row-parallel engines decode every page exactly like one engine;
#   2. an image-only PDF is recognized exactly like the PNG of its first page.
#
# Both used to fail together: the cross-page pipeline recognized uncleaned
# pixels (so the watermark survived and lines merged) and the parallel engines
# padded rows differently from the serial recognizer.
#
# Requires a build with `--features mnn`, the MNN models, and the bridge cdylib.
# Everything is read from the environment so it can run on macOS and Kylin V10:
#
#   ANYDOC_BIN=target/release/anydoc \
#   ANYDOC_MODELS=/path/to/models \
#   ANYDOC_MNN_LIB=/path/to/libanydoc_mnn.{so,dylib} \
#   PDFIUM_LIB_PATH=/path/to/libpdfium.{so,dylib} \
#   scripts/check-mnn-parity.sh [variant ...]
#
# `variant` names a directory under $FIXTURES (default v10-dense). The script
# exits non-zero on the first mismatch and writes its outputs under $WORK.
set -euo pipefail

: "${ANYDOC_BIN:?set ANYDOC_BIN to the anydoc binary}"
: "${ANYDOC_MODELS:?set ANYDOC_MODELS to the model directory}"
: "${ANYDOC_MNN_LIB:?set ANYDOC_MNN_LIB to the MNN bridge cdylib}"
: "${PDFIUM_LIB_PATH:?set PDFIUM_LIB_PATH to libpdfium}"
: "${FIXTURES:?set FIXTURES to the postprocess-batch fixture directory}"

WORK=${WORK:-$(mktemp -d /tmp/anydoc-mnn-parity.XXXXXX)}
TIER=${TIER:-tiny}
DPI=${DPI:-300}
VARIANTS=("$@")
if [ ${#VARIANTS[@]} -eq 0 ]; then
  VARIANTS=(v10-dense)
fi

mkdir -p "$WORK"
status=0

run() {
  local engines=$1 input=$2 output=$3
  ANYDOC_ENGINE=mnn ANYDOC_MNN_ENGINES="$engines" \
    "$ANYDOC_BIN" "$input" -o "$output" \
      --ocr-tier "$TIER" --ocr-dpi "$DPI" --engine mnn 2>"$output.err"
}

for variant in "${VARIANTS[@]}"; do
  dir="$FIXTURES/$variant"
  pdf="$dir/sample-image.pdf"
  png="$dir/pages/page-1.png"
  if [ ! -f "$pdf" ] || [ ! -f "$png" ]; then
    echo "skip $variant: missing $pdf or $png" >&2
    continue
  fi

  run 8 "$pdf" "$WORK/$variant.pdf.8eng.md"
  run 1 "$pdf" "$WORK/$variant.pdf.1eng.md"
  if cmp -s "$WORK/$variant.pdf.8eng.md" "$WORK/$variant.pdf.1eng.md"; then
    echo "ok   $variant: 8 engines == 1 engine (PDF, byte for byte)"
  else
    echo "FAIL $variant: 8 engines differ from 1 engine (PDF)" >&2
    diff -u "$WORK/$variant.pdf.1eng.md" "$WORK/$variant.pdf.8eng.md" | head -40 >&2
    status=1
  fi

  run 8 "$png" "$WORK/$variant.png.8eng.md"
  # The PNG is one page, so its markdown must be a byte prefix of the PDF's
  # (multi-page furniture/paragraph decisions can still touch later pages).
  size=$(wc -c <"$WORK/$variant.png.8eng.md")
  head -c "$size" "$WORK/$variant.pdf.8eng.md" >"$WORK/$variant.pdf.page1.md"
  if cmp -s "$WORK/$variant.png.8eng.md" "$WORK/$variant.pdf.page1.md"; then
    echo "ok   $variant: PDF first page == PNG"
  else
    echo "FAIL $variant: PDF first page differs from PNG" >&2
    diff -u "$WORK/$variant.png.8eng.md" "$WORK/$variant.pdf.page1.md" | head -40 >&2
    status=1
  fi
done

echo "outputs: $WORK"
exit "$status"
