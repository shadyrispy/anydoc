#!/usr/bin/env bash
# 构建可 dlopen pdfium 的 glibc 动态 anydoc（基线 Debian 10 / glibc 2.28）。
#
# 背景：musl 静态二进制不能 dlopen libpdfium.so，插件端 PDF/OCR 通路静默退化。
# 本脚本产出的二进制是 glibc 动态链接（GLIBC 符号上限 2.28），运行时 dlopen pdfium 正常。
#
# 做法：从镜像取 buster 的 libc6/libc6-dev/libgcc1/libgcc-8-dev deb 展开成 sysroot，
# 修断链、把 GNU ld 脚本与 libgcc_s.so 换成实体副本，再用一个 gcc 包装器（-L 指
# sysroot + -dynamic-linker）作为 rustc 的链接器。在 aarch64 宿主构建 arm64，
# 在 x86_64 宿主（或 buster 容器）构建 amd64。
#
# 与 build-glibc223.sh 的差异：
#   - 基线 2.28（Debian 10）而非 2.23（麒麟 V4）；
#   - libgcc1/libgcc-8-dev 一并进 sysroot（2.28 的 libgcc_s.so 是断链脚本，lld/bfd 都需要实体）；
#   - 不用 --sysroot（bfd 会对 ld 脚本里的绝对路径再 root 化一次而失败），只用 -L；
#   - 交付目录布局 bin/anydoc + lib/libpdfium.so + models/（与助手 deb 内嵌目录对应）。
#
# 用法: scripts/build-glibc-dynamic.sh [--arch arm64|amd64] [选项]
#   --arch      目标架构（默认与宿主一致）
#   --sysroot DIR  展开的 sysroot（默认 /tmp/anydoc-g28/sysroot-<arch|amd64|arm64>）
#   --work DIR     工作目录：deb 缓存、链接器包装（默认 /tmp/anydoc-g28）
#   --out DIR      交付目录（默认 <repo>/dist-g28/engine-<arch>-glibc28）
#   --pdfium PATH  随包分发的 libpdfium.so（默认 <repo>/dist-g28/libpdfium-<arch>.so）
#   --models DIR   随包分发的模型目录（tiny det/rec/dict；默认 <repo>/../librapture/models）
#   --build-id ID  ANYDOC_BUILD_ID（默认 0.2.16-glibc-dynamic-<commit7>）
#   --commit SHA   记录到 engine-commit.txt 的源码提交
#   --features LIST 传给 cargo 的可选特性（如 mnn；默认无）
#   --extra-lib PATH 额外随包库（可重复；复制到 lib/，如 libMNN.so、libanydoc_mnn.so）
#   --bridge-manifest PATH 用同一个 sysroot/链接器构建 MNN 桥接 cdylib（mnn-bridge/Cargo.toml），
#                  并把产物加入 lib/。需要 MNN_LIB_DIR / MNN_INCLUDE_DIR 指向自编 MNN。
#   --copy-all-models 把 --models 目录下所有文件复制进 models/（默认只复制 tiny ONNX）
#   --toolchain NAME rustup 工具链名（默认 1.98.1）
#   --force        重做 sysroot
set -euo pipefail

REPO_ROOT=$(cd "$(dirname "$0")/.." && pwd)
ARCH=$(uname -m); case "$ARCH" in
  aarch64) ARCH=arm64 ;;
  x86_64) ARCH=amd64 ;;
esac
WORK=/tmp/anydoc-g28
SYSROOT=""
OUT=""
PDFIUM=""
MODELS="$REPO_ROOT/../librapture/models"
BUILD_ID=""
COMMIT=$(git -C "$REPO_ROOT" rev-parse --short=7 HEAD 2>/dev/null || echo unknown)
FEATURES=""
EXTRA_LIBS=()
BRIDGE_MANIFEST=""
COPY_ALL_MODELS=0
TOOLCHAIN=${TOOLCHAIN:-1.98.1}
FORCE=0

usage() { sed -n '/^# 用法:/,/^set -euo/p' "$0" | sed 's/^# \{0,1\}//' | sed '$d'; }
die() { echo "error: $*" >&2; exit 1; }
log() { echo "==> $*"; }

while [ $# -gt 0 ]; do
  case "$1" in
    --arch) ARCH=$2; shift 2 ;;
    --sysroot) SYSROOT=$2; shift 2 ;;
    --work) WORK=$2; shift 2 ;;
    --out) OUT=$2; shift 2 ;;
    --pdfium) PDFIUM=$2; shift 2 ;;
    --models) MODELS=$2; shift 2 ;;
    --build-id) BUILD_ID=$2; shift 2 ;;
    --commit) COMMIT=$2; shift 2 ;;
    --features) FEATURES=$2; shift 2 ;;
    --extra-lib) EXTRA_LIBS+=("$2"); shift 2 ;;
    --bridge-manifest) BRIDGE_MANIFEST=$2; shift 2 ;;
    --copy-all-models) COPY_ALL_MODELS=1; shift ;;
    --toolchain) TOOLCHAIN=$2; shift 2 ;;
    --force) FORCE=1 ;;
    -h|--help) usage; exit 0 ;;
    *) die "未知参数: $1（--help 查看用法）" ;;
  esac
done

case "$ARCH" in
  arm64)  TRIPLE=aarch64-linux-gnu;  GNU_TRIPLE=aarch64-unknown-linux-gnu;  DEB_ARCH=arm64;  DL=/lib/ld-linux-aarch64.so.1;  GCCDIR=8 ;;
  amd64)  TRIPLE=x86_64-linux-gnu;   GNU_TRIPLE=x86_64-unknown-linux-gnu;   DEB_ARCH=amd64; DL=/lib64/ld-linux-x86-64.so.2; GCCDIR=8 ;;
  *) die "不支持架构: $ARCH（arm64/amd64）" ;;
esac

SYSROOT=${SYSROOT:-$WORK/sysroot-$ARCH}
OUT=${OUT:-$REPO_ROOT/dist-g28/engine-$ARCH-glibc28}
PDFIUM=${PDFIUM:-$REPO_ROOT/dist-g28/libpdfium-$ARCH.so}
BUILD_ID=${BUILD_ID:-0.2.16-glibc-dynamic-${COMMIT}}

GCC=$(command -v gcc || command -v cc) || die "需要 gcc"
dpkg-deb --version >/dev/null 2>&1 || true
command -v readelf >/dev/null || die "需要 readelf（binutils）"

# ---- 1) sysroot：buster libc6/libc6-dev/libgcc1/libgcc-8-dev ----
MIRROR=${MIRROR:-https://mirror.nju.edu.cn/debian-archive/debian/pool/main}
MARKER="$WORK/.sysroot-$ARCH-ready"
mkdir -p "$WORK/debs" "$SYSROOT"
if [ ! -f "$MARKER" ] || [ "$FORCE" = 1 ]; then
  log "准备 $ARCH sysroot（buster 2.28）：$SYSROOT"
  rm -rf "$SYSROOT"; mkdir -p "$SYSROOT"
  for p in "g/glibc libc6_2.28-10+deb10u1_${DEB_ARCH}.deb" \
           "g/glibc libc6-dev_2.28-10+deb10u1_${DEB_ARCH}.deb" \
           "g/gcc-8 libgcc1_8.3.0-6_${DEB_ARCH}.deb" \
           "g/gcc-8 libgcc-8-dev_8.3.0-6_${DEB_ARCH}.deb"; do
    set -- $p; dir=$1; deb=$2
    f="$WORK/debs/$deb"
    [ -s "$f" ] || curl -fL --retry 3 --connect-timeout 15 -o "$f" "$MIRROR/$dir/$deb" \
      || die "下载失败: $deb（离线环境请手工放置到 $WORK/debs/）"
    # `dpkg-deb -x` extracts data.tar.* portably; Kylin's tar lacks `--include`.
    dpkg-deb -x "$f" "$SYSROOT"
  done
  # 坑①：deb 内绝对/相对断链 → 实体副本（macOS 用 rm+cp，Linux 用 cp -f）
  find "$SYSROOT" -type l | while IFS= read -r link; do
    t=$(readlink "$link")
    case "$t" in
      /*) src="$SYSROOT$t" ;;
      *) src="$SYSROOT/$(dirname "${link#$SYSROOT/}")/$t" ;;
    esac
    [ -f "$src" ] || src=$(find "$SYSROOT/lib" "$SYSROOT/usr/lib" -type f -name "$(basename "$t")" 2>/dev/null | head -1)
    if [ -n "$src" ] && [ -f "$src" ]; then rm -f "$link"; cp "$src" "$link"; else rm -f "$link"; fi
  done
  find "$SYSROOT" -xtype l -delete 2>/dev/null || true
  # 坑②：libgcc_s.so 是指向 /lib/... 的断链脚本 → 换实体副本
  cp -f "$SYSROOT/lib/$TRIPLE/libgcc_s.so.1" "$SYSROOT/usr/lib/gcc/$TRIPLE/$GCCDIR/libgcc_s.so"
  # 坑③：pthread/dl/rt/util 等只有 .so.N 无 .so 链接名，-lpthread 会退到静态 .a（内嵌
  # PRIVATE 符号引用 → 运行时 symbol lookup error）→ 造 .so 实体副本保证动态链接
  for lib in pthread dl rt util crypt resolv nsl m; do
    ent=$(ls "$SYSROOT/lib/$TRIPLE/lib${lib}-2.28.so" 2>/dev/null | head -1 || true)
    [ -z "$ent" ] && ent=$(ls "$SYSROOT/lib/$TRIPLE/lib${lib}.so.1" "$SYSROOT/lib/$TRIPLE/lib${lib}.so.2" 2>/dev/null | head -1 || true)
    if [ -n "$ent" ] && [ ! -f "$SYSROOT/lib/$TRIPLE/lib${lib}.so" ]; then
      cp -f "$ent" "$SYSROOT/lib/$TRIPLE/lib${lib}.so"
    fi
  done
  # libc.so/libm.so：GNU ld 脚本（带绝对路径）→ 换成实体副本 + nonshared（stat 封装）
  rm -f "$SYSROOT/usr/lib/$TRIPLE/libc.so"
  cp -f "$SYSROOT/lib/$TRIPLE/libc-2.28.so" "$SYSROOT/usr/lib/$TRIPLE/libc.so"
  rm -f "$SYSROOT/usr/lib/$TRIPLE/libm.so"
  cp -f "$SYSROOT/lib/$TRIPLE/libm-2.28.so" "$SYSROOT/usr/lib/$TRIPLE/libm.so" 2>/dev/null || true
  # 坑④：静态 .a 会被 -l 语义意外提取（libpthread.a 等），移出搜索路径
  mkdir -p "$WORK/removed-a-$ARCH"
  for a in libpthread.a libdl.a librt.a libutil.a libc.a libm.a; do
    [ -f "$SYSROOT/usr/lib/$TRIPLE/$a" ] && mv "$SYSROOT/usr/lib/$TRIPLE/$a" "$WORK/removed-a-$ARCH/"
  done
  touch "$MARKER"
else
  log "复用 sysroot: $SYSROOT（--force 重做）"
fi

# ---- 2) gcc 包装器：rustc 的 linker，显式 -L sysroot + dynamic-linker ----
CC_WRAPPER="$WORK/cc228-$ARCH"
cat > "$CC_WRAPPER" <<EOF
#!/bin/sh
exec "$GCC" \\
  -L$SYSROOT/lib/$TRIPLE \\
  -L$SYSROOT/usr/lib/$TRIPLE \\
  -L$SYSROOT/usr/lib/gcc/$TRIPLE/$GCCDIR \\
  -Wl,--allow-shlib-undefined \\
  -Wl,-dynamic-linker,$DL "\$@" \\
  $SYSROOT/usr/lib/$TRIPLE/libc_nonshared.a
EOF
chmod +x "$CC_WRAPPER"

# ---- 3) 构建 ----
# 可选：MNN 桥接 cdylib 与 anydoc 用同一个 buster sysroot/链接器，运行时靠
# $ORIGIN 找同目录的 libMNN.so；缺省引擎是 qppocr，显式 `--engine auto`
# 在 MNN 不可用时也会回退 qppocr。
if [ -n "$BRIDGE_MANIFEST" ]; then
  [ -n "${MNN_LIB_DIR:-}" ] && [ -n "${MNN_INCLUDE_DIR:-}" ] \
    || die "构建桥接库需要 MNN_LIB_DIR 与 MNN_INCLUDE_DIR"
  log "构建 MNN 桥接库（$BRIDGE_MANIFEST）"
  BRIDGE_TARGET_DIR="$WORK/cargo-bridge"
  MNN_LIB_DIR="$MNN_LIB_DIR" MNN_INCLUDE_DIR="$MNN_INCLUDE_DIR" \
  CARGO_TARGET_DIR="$BRIDGE_TARGET_DIR" \
  RUSTFLAGS="-C linker=$CC_WRAPPER -C link-arg=-Wl,-rpath,\$ORIGIN" \
    cargo +"$TOOLCHAIN" build --manifest-path "$BRIDGE_MANIFEST" \
      --release --target "$GNU_TRIPLE"
  BRIDGE_SO="$BRIDGE_TARGET_DIR/$GNU_TRIPLE/release/libanydoc_mnn.so"
  [ -f "$BRIDGE_SO" ] || die "桥接库产物不存在: $BRIDGE_SO"
  EXTRA_LIBS+=("$BRIDGE_SO")
fi

log "构建 anydoc（arch=$ARCH, commit $COMMIT, build id $BUILD_ID）"
cd "$REPO_ROOT"
RUSTFLAGS="-C linker=$CC_WRAPPER" \
ANYDOC_BUILD_ID="$BUILD_ID" \
  cargo +"$TOOLCHAIN" build --release --target "$GNU_TRIPLE" \
    ${FEATURES:+--features "$FEATURES"} --bin anydoc

BIN=${CARGO_TARGET_DIR:-$REPO_ROOT/target}/$GNU_TRIPLE/release/anydoc
[ -x "$BIN" ] || die "构建产物不存在: $BIN"

# ---- 4) 自检：动态链接 + GLIBC 上限 ≤ 2.28 ----
file "$BIN" | grep -q "dynamically linked" || die "产物不是动态链接"
readelf --version-info "$BIN" > "$WORK/version-info-$ARCH.txt"
MAX_GLIBC=$(grep -o 'GLIBC_[0-9][0-9.]*' "$WORK/version-info-$ARCH.txt" | sed 's/GLIBC_//' | sort -V | tail -n1 || true)
[ -n "$MAX_GLIBC" ] || die "readelf 没有读到 GLIBC 版本符号"
NEWEST=$(printf '%s\n2.28\n' "$MAX_GLIBC" | sort -V | tail -n1)
if [ "$MAX_GLIBC" != "2.28" ] && [ "$NEWEST" = "$MAX_GLIBC" ]; then
  die "二进制要求 GLIBC_$MAX_GLIBC，高于 2.28；检查 sysroot 链接是否被宿主库污染"
fi
log "最高 GLIBC 符号版本: $MAX_GLIBC"

# ---- 5) 交付目录 ----
mkdir -p "$OUT/bin" "$OUT/lib" "$OUT/models"
install -m 0755 "$BIN" "$OUT/bin/anydoc"
if [ -f "$PDFIUM" ]; then
  install -m 0644 "$PDFIUM" "$OUT/lib/libpdfium.so"
  PDFIUM_SHA=$(sha256sum "$OUT/lib/libpdfium.so" | cut -d' ' -f1)
else
  log "警告：未找到 $PDFIUM，交付目录缺 lib/libpdfium.so"
  PDFIUM_SHA="missing"
fi
for lib in ${EXTRA_LIBS[@]+"${EXTRA_LIBS[@]}"}; do
  [ -f "$lib" ] || die "额外库不存在: $lib"
  install -m 0644 "$lib" "$OUT/lib/$(basename "$lib")"
done
if [ -d "$MODELS" ]; then
  if [ "$COPY_ALL_MODELS" = 1 ]; then
    find "$MODELS" -maxdepth 1 -type f -exec install -m 0644 {} "$OUT/models/" \;
  else
    for m in pp-ocrv6_tiny_det.onnx pp-ocrv6_tiny_rec.onnx ppocrv6_tiny_dict.txt; do
      [ -f "$MODELS/$m" ] && install -m 0644 "$MODELS/$m" "$OUT/models/$m"
    done
  fi
else
  log "警告：模型目录不存在: $MODELS"
fi
cat > "$OUT/engine-commit.txt" <<EOF
source_commit=$COMMIT
build_time_utc=$(date -u +%Y-%m-%dT%H:%M:%SZ)
build_id=$BUILD_ID
arch=$ARCH
linking=glibc-dynamic (buster 2.28 sysroot, gcc wrapper)
max_glibc=$MAX_GLIBC
pdfium_sha256=$PDFIUM_SHA
EOF

log "完成"
echo "  二进制: $OUT/bin/anydoc"
echo "  pdfium: $OUT/lib/libpdfium.so"
echo "  模型:   $OUT/models/"
echo "  元数据: $OUT/engine-commit.txt"
echo "  自检:   max GLIBC = $MAX_GLIBC"
