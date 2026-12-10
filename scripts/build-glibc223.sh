#!/usr/bin/env bash
# 构建可在 glibc 2.23（Ubuntu 16.04 基线，银河麒麟 V4）上运行的 aarch64 anydoc。
#
# 做法：从清华 ubuntu-ports 取 glibc 2.23 的 arm64 deb，展开成 sysroot；修好
# deb 里的绝对/断链符号链接后，用一个带 --sysroot 的 gcc 包装器作为 rustc 的
# 链接器，显式交叉到 aarch64-unknown-linux-gnu（宿主本身就是 aarch64）。
#
# 用法: scripts/build-glibc223.sh [选项]
#   --sysroot DIR   展开的 sysroot（默认 /tmp/anydoc-v4/sysroot223）
#   --work DIR      工作目录：deb 缓存、链接器包装、readelf 报告
#                   （默认 /tmp/anydoc-v4）
#   --out DIR       交付目录（默认 <repo>/dist-v4/engine-aarch64-glibc223）
#   --pdfium PATH   随包分发的 libpdfium.so（默认 /usr/lib/librapture/libpdfium.so）
#   --build-id ID   写进二进制的 ANYDOC_BUILD_ID（默认 v4-glibc223-<日期>）
#   --commit SHA    记录到 engine-commit.txt（默认 git rev-parse HEAD）
#   --force         重新下载并展开 sysroot（默认复用已准备好的）
#   -h, --help      显示帮助
#
# 要求：aarch64 Linux 宿主；gcc、dpkg-deb、readelf、curl/wget、rustup cargo；
# 已安装 aarch64-unknown-linux-gnu target（缺了脚本会尝试 rustup target add）。
set -euo pipefail

REPO_ROOT=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
MIRROR=${MIRROR:-https://mirrors.tuna.tsinghua.edu.cn/ubuntu-ports}
GLIBC_DEB_VERSION=${GLIBC_DEB_VERSION:-2.23-0ubuntu11.3}
SYSROOT=${SYSROOT:-/tmp/anydoc-v4/sysroot223}
WORK=${WORK:-/tmp/anydoc-v4}
OUT=${OUT:-$REPO_ROOT/dist-v4/engine-aarch64-glibc223}
PDFIUM=${PDFIUM:-/usr/lib/librapture/libpdfium.so}
BUILD_ID=${ANYDOC_BUILD_ID:-v4-glibc223-$(date +%Y%m%d)}
COMMIT=""
FORCE=0

usage() {
  sed -n '/^# 用法:/,/^set -euo/p' "$0" | sed 's/^# \{0,1\}//' | sed '$d'
}
die() { echo "error: $*" >&2; exit 1; }
log() { echo "==> $*"; }

while [ $# -gt 0 ]; do
  case "$1" in
    --sysroot) SYSROOT=$2; shift 2 ;;
    --work) WORK=$2; shift 2 ;;
    --out) OUT=$2; shift 2 ;;
    --pdfium) PDFIUM=$2; shift 2 ;;
    --build-id) BUILD_ID=$2; shift 2 ;;
    --commit) COMMIT=$2; shift 2 ;;
    --force) FORCE=1; shift ;;
    -h|--help) usage; exit 0 ;;
    *) die "未知参数: $1（--help 查看用法）" ;;
  esac
done

# 空格/制表符会破坏生成的链接器包装器与 Makefile 风格路径。
case "$SYSROOT$WORK$OUT" in
  *[[:space:]]*) die "路径不能包含空白字符" ;;
esac

[ "$(uname -m)" = "aarch64" ] || die "本脚本要在 aarch64 Linux 宿主上运行（当前 $(uname -m)）"
for tool in gcc dpkg-deb readelf; do
  command -v "$tool" >/dev/null || die "缺少工具: $tool"
done
if command -v curl >/dev/null; then
  fetch() { curl -fL --retry 3 --connect-timeout 15 -o "$2" "$1" || { rm -f "$2"; return 1; }; }
elif command -v wget >/dev/null; then
  fetch() { wget -q -O "$2" "$1" || { rm -f "$2"; return 1; }; }
else
  die "需要 curl 或 wget 下载 glibc deb"
fi

export PATH="$HOME/.cargo/bin:$PATH"
command -v cargo >/dev/null || die "cargo 不在 PATH（rustup 默认在 ~/.cargo/bin）"
command -v rustup >/dev/null || die "缺少 rustup（需要它确保 aarch64 target 已安装）"
if ! rustup target list --installed 2>/dev/null | grep -qx aarch64-unknown-linux-gnu; then
  log "安装 rust target aarch64-unknown-linux-gnu"
  rustup target add aarch64-unknown-linux-gnu
fi

if [ -z "$COMMIT" ]; then
  COMMIT=$(git -C "$REPO_ROOT" rev-parse HEAD 2>/dev/null || echo unknown)
fi

DEB_DIR="$WORK/debs"
MARKER="$SYSROOT/.anydoc-v4-prepared"
mkdir -p "$WORK" "$DEB_DIR" "$OUT/bin" "$OUT/lib"

if [ "$FORCE" = 1 ] || [ ! -f "$MARKER" ]; then
  rm -rf "$SYSROOT"
  mkdir -p "$SYSROOT"
  for deb in "libc6_${GLIBC_DEB_VERSION}_arm64.deb" "libc6-dev_${GLIBC_DEB_VERSION}_arm64.deb"; do
    url="$MIRROR/pool/main/g/glibc/$deb"
    if [ ! -s "$DEB_DIR/$deb" ]; then
      log "下载 $deb"
      fetch "$url" "$DEB_DIR/$deb" || die "下载失败: $url"
    fi
  done
  for deb in "$DEB_DIR"/libc6_"${GLIBC_DEB_VERSION}"_arm64.deb \
             "$DEB_DIR"/libc6-dev_"${GLIBC_DEB_VERSION}"_arm64.deb; do
    log "展开 $(basename "$deb")"
    dpkg-deb -x "$deb" "$SYSROOT"
  done

  # 坑①：deb 里的 usr/lib/aarch64-linux-gnu/*.so 含指向构建机的绝对符号链接，
  # 链接器会顺着它们解析到宿主的 2.31 libm（表现：log2@GLIBC_2.29）。改成实体副本。
  while IFS= read -r link; do
    target=$(readlink "$link")
    case "$target" in
      /*)
        src="$SYSROOT$target"
        if [ -f "$src" ]; then
          cp -f --remove-destination "$src" "$link"
        else
          rm -f "$link"
        fi
        ;;
    esac
  done < <(find "$SYSROOT" -type l)

  # 坑②：libdl.so 等相对链接指向 libxxx-2.23.so，在分目录 sysroot 里是断链；
  # 按 basename 在 sysroot 内找到实体文件后复制成普通文件。
  while IFS= read -r link; do
    [ -e "$link" ] && continue
    base=$(basename "$(readlink "$link")")
    src=$(find "$SYSROOT/lib" "$SYSROOT/usr/lib" -type f -name "$base" 2>/dev/null | head -n1 || true)
    if [ -n "$src" ]; then
      cp -f --remove-destination "$src" "$link"
    fi
  done < <(find "$SYSROOT" -type l)

  # 仍然悬空的链接（文档、locale 等）删掉，避免链接器搜索时踩到。
  find "$SYSROOT" -xtype l -delete
  touch "$MARKER"
else
  log "复用已准备的 sysroot: $SYSROOT（--force 可重做）"
fi

# 坑③：libdl 的 _dl_catch_error@GLIBC_PRIVATE 在链接期无法解析，运行时由
# 2.23 libc 的 libdl 提供；--allow-shlib-undefined 放过它。
CC_WRAPPER="$WORK/cc223"
GCC=$(command -v gcc)
cat > "$CC_WRAPPER" <<EOF
#!/bin/sh
exec "$GCC" --sysroot=$SYSROOT \\
  -L$SYSROOT/usr/lib/aarch64-linux-gnu \\
  -Wl,--sysroot=$SYSROOT -Wl,--allow-shlib-undefined "\$@"
EOF
chmod +x "$CC_WRAPPER"

log "构建 anydoc（commit $COMMIT, build id $BUILD_ID）"
cd "$REPO_ROOT"
RUSTFLAGS="-C linker=$CC_WRAPPER" \
ANYDOC_BUILD_ID="$BUILD_ID" \
  cargo build --release --target aarch64-unknown-linux-gnu --bin anydoc

TARGET_ROOT=${CARGO_TARGET_DIR:-$REPO_ROOT/target}
BIN="$TARGET_ROOT/aarch64-unknown-linux-gnu/release/anydoc"
[ -x "$BIN" ] || die "构建产物不存在: $BIN"

# 自检：二进制引用的最高 GLIBC 符号版本必须 ≤ 2.23。
readelf --version-info "$BIN" > "$WORK/version-info.txt"
MAX_GLIBC=$(grep -o 'GLIBC_[0-9][0-9.]*' "$WORK/version-info.txt" | sed 's/GLIBC_//' | sort -V | tail -n1 || true)
[ -n "$MAX_GLIBC" ] || die "readelf 没有读到 GLIBC 版本符号"
NEWEST=$(printf '%s\n2.23\n' "$MAX_GLIBC" | sort -V | tail -n1)
if [ "$MAX_GLIBC" != "2.23" ] && [ "$NEWEST" = "$MAX_GLIBC" ]; then
  die "二进制要求 GLIBC_$MAX_GLIBC，高于 2.23；检查 sysroot 链接是否被宿主库污染"
fi
log "最高 GLIBC 符号版本: $MAX_GLIBC"

install -m 0755 "$BIN" "$OUT/bin/anydoc"
if [ -f "$PDFIUM" ]; then
  install -m 0644 "$PDFIUM" "$OUT/lib/libpdfium.so"
  PDFIUM_SHA=$(sha256sum "$OUT/lib/libpdfium.so" | cut -d' ' -f1)
else
  log "警告：未找到 $PDFIUM，交付目录缺 lib/libpdfium.so"
  PDFIUM_SHA="missing"
fi
cat > "$OUT/engine-commit.txt" <<EOF
source_commit=$COMMIT
build_time_utc=$(date -u +%Y-%m-%dT%H:%M:%SZ)
build_id=$BUILD_ID
target=aarch64-unknown-linux-gnu
max_glibc=$MAX_GLIBC
rustc=$(rustc --version)
cargo=$(cargo --version)
glibc_sysroot=$GLIBC_DEB_VERSION
pdfium_sha256=$PDFIUM_SHA
EOF

log "完成"
echo "  二进制: $OUT/bin/anydoc"
echo "  pdfium: $OUT/lib/libpdfium.so"
echo "  元数据: $OUT/engine-commit.txt"
echo "  自检:   max GLIBC = $MAX_GLIBC"
