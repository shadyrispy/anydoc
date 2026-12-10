# glibc 2.23（V4 基线）aarch64 构建

银河麒麟桌面 V4 的 glibc 是 2.23（Ubuntu 16.04 基线）。Kylin V10 自带 2.31，
直接在 V10 上 native 构建的 anydoc 会引用 `GLIBC_2.29`（如 `log2`）等符号，V4 上无法启动。
本目录下的 `scripts/build-glibc223.sh` 用 2.23 sysroot 交叉链接出兼容二进制。

## 快速开始

在 aarch64 Linux 宿主（如 Kylin V10，需 gcc、dpkg-deb、readelf、rustup）执行：

```sh
# 在 anydoc 仓库根目录：
scripts/build-glibc223.sh

# 产物：dist-v4/engine-aarch64-glibc223/
#   bin/anydoc
#   lib/libpdfium.so
#   engine-commit.txt
```

首次运行会从清华 ubuntu-ports 下载 `libc6`/`libc6-dev` 2.23 arm64 deb 并展开到
`/tmp/anydoc-v4/sysroot223`；之后复用（`--force` 重做）。所有目录都可参数化：

```sh
scripts/build-glibc223.sh \
  --sysroot /tmp/v4/sysroot --work /tmp/v4 --out /tmp/v4/out \
  --pdfium /usr/lib/librapture/libpdfium.so \
  --commit "$(git rev-parse HEAD)" --build-id v4-glibc223-20261211
```

## 原理与三个坑

1. **绝对路径符号链接**：deb 的 `usr/lib/aarch64-linux-gnu/*.so` 里有指向构建机的绝对链接，
   链接器会顺着解析到宿主的 2.31 libm（症状：`log2@GLIBC_2.29`、`powf@GLIBC_2.27`）。
   脚本把所有绝对符号链接替换成 sysroot 内的实体副本。
2. **相对断链**：`libdl.so` 等指向 `libxxx-2.23.so`，在分目录 sysroot 里找不到。
   脚本按 basename 在 sysroot 内找到实体文件并复制成普通文件，最后清掉仍悬空的链接。
3. **`GLIBC_PRIVATE`**：libdl 的 `_dl_catch_error@GLIBC_PRIVATE` 链接期不可解析，运行时由
   2.23 libc 的 libdl 提供，因此包装器加 `-Wl,--allow-shlib-undefined`。

链接器包装器（脚本生成）等价于：

```sh
#!/bin/sh
exec gcc --sysroot="$SYSROOT" -L"$SYSROOT/usr/lib/aarch64-linux-gnu" \
  -Wl,--sysroot="$SYSROOT" -Wl,--allow-shlib-undefined "$@"
```

构建命令必须显式指定 target 并用 `RUSTFLAGS`（native build 的
`CARGO_TARGET_*_LINKER` 实测不生效）：

```sh
RUSTFLAGS="-C linker=/tmp/anydoc-v4/cc223" \
ANYDOC_BUILD_ID=v4-glibc223-20261211 \
  cargo build --release --target aarch64-unknown-linux-gnu --bin anydoc
```

## 验证

```sh
BIN=dist-v4/engine-aarch64-glibc223/bin/anydoc

# 1) 符号版本（应 ≤ 2.23）
readelf --version-info "$BIN" | grep -o 'GLIBC_[0-9.]*' | sort -Vu | tail

# 2) 用 2.23 loader 直接运行
LD=/tmp/glibc223/root/lib/aarch64-linux-gnu/ld-2.23.so
LIBPATH=/tmp/glibc223/root/lib/aarch64-linux-gnu:/tmp/anydoc-v4/sysroot223/lib/aarch64-linux-gnu:/tmp/anydoc-v4/sysroot223/usr/lib/aarch64-linux-gnu
"$LD" --library-path "$LIBPATH" "$BIN" --version

# 3) 样本回归（运行时也要指向 pdfium 与模型）
export PDFIUM_LIB_PATH=/usr/lib/librapture/libpdfium.so
export ANYDOC_MODELS=/home/esc/dist-vm/oar-home
"$LD" --library-path "$LIBPATH" "$BIN" sample.pdf --ocr-tier tiny -o out.md
```

回归要求：与宿主（glibc 2.31）native 构建在同一输入、同一档位下输出逐字节一致，
并覆盖 tiny、small 两档。

## 运行时注意

- `libpdfium.so` 单独分发在交付目录 `lib/`，运行时用 `PDFIUM_LIB_PATH` 指过去（或
  放在二进制同目录）。该 pdfium 只要求 GLIBC ≤ 2.17，可继续使用。
- OCR 模型目录用 `ANYDOC_MODELS`（tiny/small 与 dict 文件齐全）。
- 不改变 CLI/`--serve` 协议，不单独发 anydoc deb：引擎由四个助手包内嵌，postinst 装到
  `/usr/lib/anydoc/`。
