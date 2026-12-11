# glibc 动态引擎构建（基线 Debian 10 / glibc 2.28）

## 为什么需要

musl 静态二进制不能 `dlopen` `libpdfium.so`（见 AGENTS.md），插件端（如揽册
Librapture）消费该引擎时，扫描/文字型 PDF 会静默退化为 text-only。本脚本产出
**glibc 动态链接**的 anydoc，运行时 dlopen pdfium 正常。

- 构建脚本：`scripts/build-glibc-dynamic.sh`
- 与 V4 线（`build-glibc223.sh`，glibc 2.23）并存，互不替代；musl 静态构建保留给见字。

## 产物布局

```
engine-<arch>-glibc28/
  bin/anydoc            # glibc 动态链接，GLIBC 符号上限 2.28
  lib/libpdfium.so      # 运行时 dlopen（PDFIUM_LIB_PATH 或同目录/系统候选）
  models/               # pp-ocrv6 tiny det/rec/dict
  engine-commit.txt     # 源码提交/build_id/自检结果
```

## 用法

```sh
# aarch64 宿主（如麒麟 VM）构建 arm64：
scripts/build-glibc-dynamic.sh --arch arm64 --commit 6616abe

# x86_64 buster 容器构建 amd64（推荐，见下）：
scripts/build-glibc-dynamic.sh --arch amd64 --commit 6616abe
```

要求：gcc、readelf（binutils）、curl（可离线：手工放 deb 到 `--work/debs/`）。

## 实测记录（2026-12-11，源码 6616abe）

- arm64：UTM 麒麟 V10 SP1 aarch64（gcc 9.3 / glibc 2.31 宿主 + buster sysroot 链接）。
  `file` 动态链接；GLIBC 上限 2.28；扫描 PDF（nuaa_tupian.pdf）tiny OCR 成功（83KB md），
  文字型 PDF（gjb9001c_wenzi.pdf）文字层通路成功（85KB md），日志无 dlopen/pdfium 错误。
- amd64：NAS Docker `debian:buster-slim`（gcc 8.3 / glibc 2.28 原生）。
  同两份语料全通过；文字型输出与 arm64 逐字节一致（85801B）。
- pdfium：arm64 用揽册已装库（NEEDED 仅 libc/libm/libpthread/libgcc_s）；amd64 用
  `sightread_0.8.2_amd64.deb` 内的 libpdfium.so（GLIBC 上限 2.16）。

## 坑位（都是实测踩过）

1. **libgcc_s.so 断链脚本**：deb 里是指向 `/lib/...` 的 GNU ld 脚本，lld/bfd 都无法
   解析 → 用 libgcc1 的实体 `.so.1` 复制为 `usr/lib/gcc/<triple>/8/libgcc_s.so`。
2. **pthread 系只有 `.so.N` 没有 `.so` 链接名**：`-lpthread` 会退到静态 `.a`，静态
   成员引用 `__pause_nocancel@GLIBC_PRIVATE` 等运行期无法解析 → 造 `.so` 实体副本，
   并把 `libpthread.a/libdl.a/librt.a/libutil.a/libc.a/libm.a` 移出搜索路径。
3. **不要用 `--sysroot`**：bfd 对 ld 脚本内的路径会再 root 化一次（"cannot find
   ... inside sysroot"）；rustc 的 `--sysroot` 会破坏 std 查找（E0463）。只用 `-L` +
   链接器包装。
4. **rust-lld 不可用**：lld（Mac 交叉或 VM）+ buster sysroot 链出的二进制一律在
   `prlimit64` 后 `SIGSEGV_ACCERR`（IFUNC/weak 处理问题），必须用 GNU ld（gcc）。
5. **libc_nonshared.a**：amd64 的 `stat64/fstat64` 封装在其中，但 arm64 链接时带上
   它会拉进 `__pause_nocancel` 引用链；本次方案用 libc 实体 + 移出静态库，stat 封装
   由 rust std 的 libc crate 直接走 `statx@2.28`/弱符号解决（实测 GLIBC 上限 2.28 达标）。

## 运行环境

```sh
export PDFIUM_LIB_PATH=<交付目录>/lib/libpdfium.so
export ANYDOC_MODELS=<交付目录>/models   # 或 --models-dir
anydoc --ocr-tier tiny -o out.md scan.pdf
```
