#!/usr/bin/env bash
# 在 aarch64 glibc 构建机（麒麟 V10 / buster sysroot）上产出带 MNN 的 anydoc 引擎包。
#
# 产物（--out，默认 <repo>/dist-g28/engine-arm64-glibc28-mnn）：
#   bin/anydoc                  glibc 动态，启用 mnn 特性，GLIBC 上限 2.28
#   lib/libpdfium.so            运行时 dlopen
#   lib/libMNN.so               本脚本用 gitee MNN 3.6.2 源码自编（不用预编译包）
#   lib/libanydoc_mnn.so        ocr-rs 桥接 cdylib（链接上面的 libMNN.so）
#   models/                     tiny/small 的 ONNX + .mnn + dict
#
# 依赖：cmake、Rust（rustup toolchain，默认 1.98.1）、g++、wget/curl、
#       libclang（ocr-rs 的 build.rs 用 bindgen；无系统 libclang 时设置
#       LIBCLANG_PATH 指向含 libclang.so 的目录，例如 PyPI libclang wheel 解包后）。
# MNN 源码默认取 $MNN_SRC（可用 gitee.com/mirrors/MNN 3.6.2 的 clone；
# 本工作区从 Mac 上 `git clone --depth 1 --branch 3.6.2` 后推到构建机）。
#
# 用法：
#   MNN_SRC=/tmp/mnn-build/MNN MODELS_SRC=/tmp/mnn-build/models \
#     scripts/build-mnn-engine.sh --precision fp16 --arch arm64
#
# 选项：--precision fp16|fp32（默认 fp16；fp32 用不带 --fp16 的 MNNConvert）
#       --models-src DIR --pdfium PATH --commit SHA --out DIR --work DIR --build-work DIR --jobs N --arch arm64
#       --skip-mnn-build（复用 $MNN_PREFIX） --skip-convert（复用已有 .mnn）
set -euo pipefail

REPO_ROOT=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
WORK=${WORK:-/tmp/mnn-build}
# sysroot/deb cache/cc wrapper work dir for build-glibc-dynamic.sh (separate
# from the MNN source/build tree).
BUILD_WORK=${BUILD_WORK:-}
MNN_SRC=${MNN_SRC:-}
MNN_PREFIX=${MNN_PREFIX:-}
MODELS_SRC=${MODELS_SRC:-}
PDFIUM=${PDFIUM:-}
COMMIT=${COMMIT:-}
JOBS=${JOBS:-4}
ARCH=arm64
PRECISION=fp16
SKIP_MNN_BUILD=0
SKIP_CONVERT=0
OUT=""
CMAKE=${CMAKE:-cmake}
TOOLCHAIN=${TOOLCHAIN:-1.98.1}

while [ $# -gt 0 ]; do
  case "$1" in
    --precision) PRECISION=$2; shift 2 ;;
    --pdfium) PDFIUM=$2; shift 2 ;;
    --commit) COMMIT=$2; shift 2 ;;
    --models-src) MODELS_SRC=$2; shift 2 ;;
    --work) WORK=$2; shift 2 ;;
    --build-work) BUILD_WORK=$2; shift 2 ;;
    --out) OUT=$2; shift 2 ;;
    --jobs) JOBS=$2; shift 2 ;;
    --arch) ARCH=$2; shift 2 ;;
    --skip-mnn-build) SKIP_MNN_BUILD=1; shift ;;
    --skip-convert) SKIP_CONVERT=1; shift ;;
    -h|--help) sed -n '2,28p' "$0"; exit 0 ;;
    *) echo "未知选项: $1" >&2; exit 2 ;;
  esac
done

log() { echo "==> $*" >&2; }
die() { echo "错误：$*" >&2; exit 1; }

[ "$PRECISION" = fp16 ] || [ "$PRECISION" = fp32 ] || die "--precision 只能是 fp16 或 fp32"
MNN_SRC=${MNN_SRC:-$WORK/MNN}
MNN_PREFIX=${MNN_PREFIX:-$WORK/mnn-install}
MODELS_SRC=${MODELS_SRC:-$WORK/models}
BUILD_WORK=${BUILD_WORK:-$WORK/anydoc-g28}
OUT=${OUT:-$REPO_ROOT/dist-g28/engine-$ARCH-glibc28-mnn}
MODELS_OUT="$WORK/models-$PRECISION"
[ -d "$MNN_SRC" ] || die "MNN 源码目录不存在: $MNN_SRC"
[ -d "$MODELS_SRC" ] || die "模型目录不存在: $MODELS_SRC"

# ---- 1) 自编 MNN（共享库 + MNNConvert） ----
if [ "$SKIP_MNN_BUILD" = 0 ]; then
  log "配置 MNN 3.6.2（shared + converter）"
  "$CMAKE" -S "$MNN_SRC" -B "$WORK/build" \
    -DCMAKE_BUILD_TYPE=Release \
    -DCMAKE_INSTALL_PREFIX="$MNN_PREFIX" \
    -DMNN_BUILD_SHARED_LIBS=ON -DMNN_BUILD_CONVERTER=ON -DMNN_BUILD_PROTOBUFFER=ON \
    -DMNN_BUILD_TEST=OFF -DMNN_BUILD_DEMO=OFF -DMNN_BUILD_TOOLS=OFF \
    -DMNN_BUILD_QUANTOOLS=OFF -DMNN_BUILD_TRAIN=OFF -DMNN_USE_THREAD_POOL=ON
  log "编译 MNN（-j$JOBS）"
  "$CMAKE" --build "$WORK/build" -j"$JOBS"
  "$CMAKE" --install "$WORK/build"
fi
[ -f "$MNN_PREFIX/lib/libMNN.so" ] || die "libMNN.so 未安装到 $MNN_PREFIX/lib"

MNN_CONVERT=$(find "$WORK/build" "$MNN_PREFIX" -maxdepth 6 -type f -name MNNConvert 2>/dev/null | head -1)
[ -n "$MNN_CONVERT" ] || die "找不到 MNNConvert（MNN_BUILD_CONVERTER=ON 才会构建）"
export LD_LIBRARY_PATH="$MNN_PREFIX/lib:$WORK/build/3rd_party/protobuf:${LD_LIBRARY_PATH:-}"

# ---- 2) ONNX → .mnn ----
mkdir -p "$MODELS_OUT"
if [ "$SKIP_CONVERT" = 0 ]; then
  for tier in tiny small; do
    for stage in det rec; do
      src="$MODELS_SRC/pp-ocrv6_${tier}_${stage}.onnx"
      dst="$MODELS_OUT/pp-ocrv6_${tier}_${stage}.mnn"
      [ -f "$src" ] || die "缺少 ONNX: $src"
      log "转换 $tier/$stage（$PRECISION）"
      args=(-f ONNX --modelFile "$src" --MNNModel "$dst" --bizCode anydoc)
      [ "$PRECISION" = fp16 ] && args+=(--fp16)
      "$MNN_CONVERT" "${args[@]}"
    done
  done
fi
# 交付目录同时放 ONNX（qppocr 回退）与 dict。
for tier in tiny small; do
  for f in "pp-ocrv6_${tier}_det.onnx" "pp-ocrv6_${tier}_rec.onnx"; do
    [ -f "$MODELS_SRC/$f" ] && cp -f "$MODELS_SRC/$f" "$MODELS_OUT/"
  done
done
for f in ppocrv6_dict.txt ppocrv6_tiny_dict.txt; do
  [ -f "$MODELS_SRC/$f" ] && cp -f "$MODELS_SRC/$f" "$MODELS_OUT/"
done

# ---- 3) anydoc + 桥接 cdylib（buster 2.28 sysroot） ----
log "构建 anydoc（features=mnn）与桥接库"
MNN_LIB_DIR="$MNN_PREFIX/lib" MNN_INCLUDE_DIR="$MNN_SRC/include" \
"$REPO_ROOT/scripts/build-glibc-dynamic.sh" \
  --arch "$ARCH" \
  --work "$BUILD_WORK" \
  --out "$OUT" \
  ${PDFIUM:+--pdfium "$PDFIUM"} \
  --models "$MODELS_OUT" \
  --copy-all-models \
  --features mnn \
  --extra-lib "$MNN_PREFIX/lib/libMNN.so" \
  --bridge-manifest "$REPO_ROOT/mnn-bridge/Cargo.toml" \
  --toolchain "$TOOLCHAIN" \
  ${COMMIT:+--commit "$COMMIT"} \
  --build-id "0.2.16-mnn-$PRECISION-${COMMIT:-$(git -C "$REPO_ROOT" rev-parse --short=7 HEAD 2>/dev/null || echo unknown)}"

log "完成"
echo "  目录: $OUT"
echo "  引擎: $PRECISION"
echo "  自检: objdump -T $OUT/bin/anydoc | grep -o 'GLIBC_[0-9.]*' | sort -u"
