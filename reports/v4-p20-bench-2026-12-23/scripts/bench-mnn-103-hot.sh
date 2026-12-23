#!/bin/sh
set -u

export PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin
export LC_ALL=C
export TZ=UTC

E=/root/engines/engine-0.2.15-reccopy-glibc223
W=/root/v4p20-bench
OUT="$W/out/mnn"
INPUT=/root/real-corpus-2026-12-22/main/103-nuaa_tupian.pdf

test -s /tmp/kylin-test.lock || exit 1

for run in 2 3; do
    out="$OUT/103-nuaa_tupian.pdf-timeout-run${run}.md"
    log="$OUT/103-nuaa_tupian.pdf-timeout-run${run}.log"
    start=$(date +%s%N)
    timeout -k 10 900 busybox time -v env \
        LD_LIBRARY_PATH="$E/lib" \
        ANYDOC_MODELS="$E/models" \
        ANYDOC_MNN_LIB="$E/lib/libanydoc_mnn.so" \
        PDFIUM_LIB_PATH="$E/lib/libpdfium.so" \
        "$E/bin/anydoc" "$INPUT" \
        --output "$out" \
        --engine mnn --ocr-tier tiny --ocr-dpi 300 \
        >/dev/null 2>"$log"
    rc=$?
    end=$(date +%s%N)
    wall=$(awk -v ns=$((end - start)) 'BEGIN { printf "%.3f", ns / 1000000000 }')
    bb=$(sed -n 's/.*Elapsed (wall clock) time (h:mm:ss or m:ss): //p' "$log" | tail -1)
    rss=$(awk -F': ' '/Maximum resident set size/ { print $2 }' "$log" | tail -1)
    sha=$(sha256sum "$out" 2>/dev/null | awk '{ print $1 }')
    printf '103-nuaa_tupian.pdf\t%s\thot\t%s\t%s\t%s\t%s\t%s\n' \
        "$run" "$wall" "$bb" "$rss" "$rc" "$sha" >> "$W/mnn-103-result.tsv"
    echo "103 run=$run rc=$rc wall_s=$wall rss_kb=$rss sha=$sha"
done

cat "$W/mnn-103-result.tsv"
