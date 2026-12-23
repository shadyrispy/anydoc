#!/bin/sh
set -eu

export PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin

BASE=/sdcard/Download/anydoc-v4p20
PKG="$BASE/anydoc-v4p20-20261223.tar.gz"
E=/root/engines/engine-0.2.15-reccopy-glibc223
W=/root/v4p20-bench

echo "=== package hash ==="
echo "cf9aba3d0ab0a916dfbb8df31ef8d52db8de47c4bd2b7dabc68872ffe69a03ce  $PKG" | sha256sum -c -

mkdir -p /root/engines /root/real-corpus-2026-12-22/main "$W/out"
tar -xzf "$PKG" -C /root/engines

cp -f "$BASE/005-multipage.pdf" /root/real-corpus-2026-12-22/main/005-multipage.pdf
cp -f "$BASE/103-nuaa_tupian.pdf" /root/real-corpus-2026-12-22/main/103-nuaa_tupian.pdf
cp -f "$BASE/page-text.png" /root/page-text.png

echo "=== input hashes ==="
(
    cd /
    sha256sum -c - <<'EOF'
79a6ebc1a8a8de138a562aeb5d5b2a32e164db4db582c0a5b6567de5d8c6ec9f  /root/real-corpus-2026-12-22/main/005-multipage.pdf
3f0891bb80e981ef7a70b3f6fc1ca126a142fc0d2e359c0c74803fe2f4c10936  /root/real-corpus-2026-12-22/main/103-nuaa_tupian.pdf
72cddc84d2e3138b28ad9312550db3be4e93e99e3bf4829138ec074d7358c7cb  /root/page-text.png
EOF
)

echo "=== engine manifest ==="
(cd "$E" && sha256sum -c SHA256SUMS)
cat "$E/BUILD-INFO.txt"

echo "=== target environment ==="
{
    date -u
    uname -a
    cat /etc/os-release
    ldd --version | head -1
    nproc
    grep -m1 '^Hardware' /proc/cpuinfo
    grep -m1 '^Processor' /proc/cpuinfo
    lscpu
    free -m
    uptime
    cat /proc/loadavg
    test -s /tmp/kylin-test.lock && echo "container lock: present"
} | tee "$W/target-env.txt"

echo "=== ELF checks ==="
{
    for f in "$E/bin/anydoc" "$E/lib/libanydoc_mnn.so" "$E/lib/libMNN.so" "$E/lib/libpdfium.so"; do
        echo "--- $f"
        echo "GLIBC=$(readelf --version-info "$f" | grep -o 'GLIBC_[0-9.]*' | sort -Vu | tail -1)"
        echo "GLIBCXX=$(readelf --version-info "$f" | grep -o 'GLIBCXX_[0-9.]*' | sort -Vu | tail -1)"
        readelf -d "$f" | grep -E 'NEEDED|RPATH|RUNPATH|SONAME' || true
    done
    echo "--- bridge ldd"
    LD_LIBRARY_PATH="$E/lib" ldd "$E/lib/libanydoc_mnn.so"
} | tee "$W/elf-check.txt"

echo "=== version smoke ==="
env \
    LD_LIBRARY_PATH="$E/lib" \
    ANYDOC_MODELS="$E/models" \
    ANYDOC_MNN_LIB="$E/lib/libanydoc_mnn.so" \
    PDFIUM_LIB_PATH="$E/lib/libpdfium.so" \
    "$E/bin/anydoc" --version

echo "=== setup complete ==="
