#!/usr/bin/env bash
# 生成 anydoc 独立引擎 deb —— 通用文档转换基座（见字/揽册等助手均依赖本包）。
#
# 用法: package-deb.sh --arch arm64|amd64 --bin-dir <anydoc+libpdfium.so> \
#          --models <模型目录> [--version 0.2.16] [--out dist] \
#          [--depends "libc6 (>= 2.23)"] [--extra-lib <so> ...]
#
# 布局:
#   /usr/lib/anydoc/anydoc            引擎 ELF
#   /usr/lib/anydoc/libpdfium.so      私有 so（引擎搜二进制同目录）
#   /usr/lib/anydoc/*.so              --extra-lib 额外库（MNN 引擎需 libMNN.so/libanydoc_mnn.so）
#   /usr/share/anydoc/oar-home/       PP-OCRv6 tiny/small 模型（含 --models 里的 .mnn）
#   /usr/bin/anydoc                   包装器（固定环境变量）
#
# 版本判断：由 apt 完成（`sudo apt install ./anydoc_<ver>_<arch>.deb`）——
# 未装安装 / 低版本升级 / 同版本跳过 / 更高版本拒绝降级。本包不带 postinst 迁移：
# 旧 sightread/librapture 内嵌引擎副本由助手自己的 postinst 清理。
set -euo pipefail
umask 022

ARCH=""; BIN=""; MODELS=""; VERSION="0.2.16"; OUT="."; DEPENDS=""; EXTRA_LIBS=()
while [ $# -gt 0 ]; do
  case "$1" in
    --arch) ARCH="$2"; shift 2 ;;
    --bin-dir) BIN="$2"; shift 2 ;;
    --models) MODELS="$2"; shift 2 ;;
    --version) VERSION="$2"; shift 2 ;;
    --out) OUT="$2"; shift 2 ;;
    --depends) DEPENDS="$2"; shift 2 ;;
    --extra-lib) EXTRA_LIBS+=("$2"); shift 2 ;;
    *) echo "未知参数: $1" >&2; exit 1 ;;
  esac
done
case "$ARCH" in
  arm64|aarch64) DEB_ARCH=arm64 ;;
  amd64|x86_64) DEB_ARCH=amd64 ;;
  *) echo "--arch 需 arm64/amd64" >&2; exit 1 ;;
esac
TINY_FILES="pp-ocrv6_tiny_det.onnx pp-ocrv6_tiny_rec.onnx ppocrv6_tiny_dict.txt"
SMALL_FILES="pp-ocrv6_small_det.onnx pp-ocrv6_small_rec.onnx ppocrv6_dict.txt"
for f in "$BIN/anydoc" "$BIN/libpdfium.so" "$MODELS/pp-ocrv6_tiny_det.onnx" \
         "$MODELS/pp-ocrv6_tiny_rec.onnx" "$MODELS/ppocrv6_tiny_dict.txt"; do
  [ -f "$f" ] || { echo "缺少打包文件: $f" >&2; exit 1; }
done
if command -v file >/dev/null 2>&1; then
  want=$([ "$DEB_ARCH" = amd64 ] && echo x86-64 || echo aarch64)
  file "$BIN/anydoc" | grep -q "$want" || { echo "anydoc 架构不符（需 $want）" >&2; exit 1; }
fi

ROOT="/tmp/anydoc-deb-$DEB_ARCH"
rm -rf "$ROOT"
mkdir -p "$ROOT/DEBIAN" "$ROOT/usr/bin" "$ROOT/usr/lib/anydoc" \
         "$ROOT/usr/share/anydoc/oar-home"
# 容器里常是 umask 000，/tmp 下新目录会变 777；dpkg-deb 只接受 <=0775。
chmod 0755 "$ROOT" "$ROOT/DEBIAN"

install -m 0755 "$BIN/anydoc" "$ROOT/usr/lib/anydoc/anydoc"
install -m 0644 "$BIN/libpdfium.so" "$ROOT/usr/lib/anydoc/libpdfium.so"
for lib in ${EXTRA_LIBS[@]+"${EXTRA_LIBS[@]}"}; do
  [ -f "$lib" ] || { echo "缺少额外库: $lib" >&2; exit 1; }
  install -m 0644 "$lib" "$ROOT/usr/lib/anydoc/$(basename "$lib")"
done
for f in $TINY_FILES $SMALL_FILES; do
  [ -f "$MODELS/$f" ] && install -m 0644 "$MODELS/$f" "$ROOT/usr/share/anydoc/oar-home/$f"
done
# MNN tier 的 .mnn 模型与 ONNX 同目录；有就一并装，供 `--engine mnn` /
# `--engine auto` 使用（缺省 qppocr 不需要它们）。
for f in "$MODELS"/*.mnn; do
  [ -f "$f" ] && install -m 0644 "$f" "$ROOT/usr/share/anydoc/oar-home/$(basename "$f")"
done

cat > "$ROOT/usr/bin/anydoc" <<'EOF'
#!/usr/bin/env bash
# 通用文档转换引擎包装器。模型与渲染库路径固定，CLI 直跑无需环境配置。
export ANYDOC_MODELS="/usr/share/anydoc/oar-home"
export OAR_HOME="/usr/share/anydoc/oar-home"
export PDFIUM_LIB_PATH="/usr/lib/anydoc/libpdfium.so"
export LD_LIBRARY_PATH="/usr/lib/anydoc${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"
exec /usr/lib/anydoc/anydoc "$@"
EOF
chmod 0755 "$ROOT/usr/bin/anydoc"

SIZE_KB=$(du -sk "$ROOT" | cut -f1)
if [ -n "$DEPENDS" ]; then
  DEPS="$DEPENDS"
elif [ "$DEB_ARCH" = arm64 ]; then
  DEPS="libc6 (>= 2.30)"
else
  DEPS=""
fi
CONTROL="$ROOT/DEBIAN/control"
cat > "$CONTROL" <<EOF
Package: anydoc
Version: $VERSION
Section: utils
Priority: optional
Architecture: $DEB_ARCH
Installed-Size: $SIZE_KB
${DEPS:+Depends: $DEPS}
Maintainer: shadyrispy <144605632+shadyrispy@users.noreply.github.com>
Description: anydoc 通用文档转换引擎（PP-OCRv6 OCR，离线）
 把 PDF、OFD、Word、PPT、Excel、图片等文档转换成 GitHub-Flavored Markdown。
 扫描件与图片页用本地 PP-OCRv6 模型识别（默认 tiny，可切 small），全程不联网。
 通用基座包：见字·读屏助手、揽册·入库助手等助手依赖本包提供的 anydoc 命令。
EOF
# Depends 占位可能产生空行，dpkg 解析报 several package info entries —— 清掉
sed -i '/^[[:space:]]*$/d' "$CONTROL"

mkdir -p "$ROOT/usr/share/doc/anydoc"
[ -f README.md ] && install -m 0644 README.md "$ROOT/usr/share/doc/anydoc/README.md"

mkdir -p "$OUT"
# 麒麟 V4 的 dpkg-deb 1.18 没有 --root-owner-group，支持时才用。
OWNER_GROUP=()
if dpkg-deb --help 2>&1 | grep -q -- '--root-owner-group'; then
  OWNER_GROUP=(--root-owner-group)
fi
dpkg-deb --build ${OWNER_GROUP[@]+"${OWNER_GROUP[@]}"} "$ROOT" "$OUT/anydoc_${VERSION}_${DEB_ARCH}.deb"
echo "==> $(ls -la "$OUT/anydoc_${VERSION}_${DEB_ARCH}.deb")"
