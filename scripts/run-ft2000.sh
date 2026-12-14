#!/usr/bin/env bash
# FT-2000/4 measurement runner for the MNN follow-up kit.
#
# Expects this script inside <kit>/scripts with:
#   <kit>/engine-mnn-fp32-v8a/  tools/  pages/  corpus/
# First prints the CPU Features line so the operator can confirm the device
# has no fp16/asimdhp/asimddp, then runs the stage/thread/regression bench.
set -euo pipefail
ROOT=$(cd "$(dirname "$0")/.." && pwd)
FEATURES=$(grep -m1 '^Features' /proc/cpuinfo 2>/dev/null || true)
echo "CPU: $FEATURES"
case "$FEATURES" in
  *fp16*|*asimdhp*|*asimddp*)
    echo "WARNING: this CPU advertises FP16/dotprod; it is not the ARMv8.0 FT-2000/4 baseline." ;;
esac
bash "$ROOT/scripts/mnn-followup-bench.sh" \
  --engine "$ROOT/engine-mnn-fp32-v8a" \
  --tools "$ROOT/tools" \
  --pages "$ROOT/pages" \
  --corpus "$ROOT/corpus" \
  --fp32-models "$ROOT/engine-mnn-fp32-v8a/models" \
  --out "$ROOT/out"
