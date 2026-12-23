#!/bin/sh
set -u

export PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin
export LC_ALL=C
export TZ=UTC

E=/root/engines/engine-0.2.15-reccopy-glibc223
W=/root/v4p20-bench
OUT="$W/out/mnn"
R="$W/mnn-page-results.tsv"

test -s /tmp/kylin-test.lock || exit 1
printf 'run\tkind\twall_s\tbb_elapsed\trss_kb\trc\tsha256\n' > "$R"

for run in 1 2 3 4; do
    kind=hot
    if [ "$run" -eq 1 ]; then
        kind=cold
        sync
        dd if=/root/page-text.png of=/dev/null iflag=nocache status=none 2>/dev/null || true
        for f in "$E"/lib/*.so "$E"/models/*; do
            dd if="$f" of=/dev/null iflag=nocache status=none 2>/dev/null || true
        done
    fi
    out="$OUT/page-text.png-run${run}.md"
    log="$OUT/page-text.png-run${run}.log"
    start=$(date +%s%N)
    busybox time -v env \
        LD_LIBRARY_PATH="$E/lib" \
        ANYDOC_MODELS="$E/models" \
        ANYDOC_MNN_LIB="$E/lib/libanydoc_mnn.so" \
        PDFIUM_LIB_PATH="$E/lib/libpdfium.so" \
        "$E/bin/anydoc" /root/page-text.png \
        --output "$out" --engine mnn --ocr-tier tiny --ocr-dpi 300 \
        >/dev/null 2>"$log"
    rc=$?
    end=$(date +%s%N)
    wall=$(awk -v ns=$((end - start)) 'BEGIN { printf "%.3f", ns / 1000000000 }')
    bb=$(sed -n 's/.*Elapsed (wall clock) time (h:mm:ss or m:ss): //p' "$log" | tail -1)
    rss=$(awk -F': ' '/Maximum resident set size/ { print $2 }' "$log" | tail -1)
    sha=$(sha256sum "$out" 2>/dev/null | awk '{ print $1 }')
    printf '%s\t%s\t%s\t%s\t%s\t%s\t%s\n' "$run" "$kind" "$wall" "$bb" "$rss" "$rc" "$sha" >> "$R"
    echo "page-text run=$run kind=$kind rc=$rc wall_s=$wall rss_kb=$rss sha=$sha"
done

cat "$R"
