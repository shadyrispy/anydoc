#!/bin/sh
set -u

export PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin
export LC_ALL=C
export TZ=UTC

E=/root/engines/engine-0.2.15-reccopy-glibc223
W=/root/v4p20-bench
OUT="$W/out"
RESULTS="$W/results.tsv"
LOADS="$W/load.tsv"

mkdir -p "$OUT/mnn" "$OUT/qppocr"
if [ -e "$RESULTS" ]; then
    mv "$RESULTS" "$RESULTS.bak-$(date +%Y%m%dT%H%M%S)"
fi
if [ -e "$LOADS" ]; then
    mv "$LOADS" "$LOADS.bak-$(date +%Y%m%dT%H%M%S)"
fi

printf 'engine\tfile\trun\tkind\twall_s\tbb_elapsed\tcpu_pct\trss_kb\trc\tout_sha256\tout_bytes\n' > "$RESULTS"
printf 'utc\tcase\tloadavg\tuptime\n' > "$LOADS"

test -s /tmp/kylin-test.lock || {
    echo "container lock missing" >&2
    exit 1
}

flush_case() {
    engine="$1"
    input="$2"
    sync
    for f in "$input" "$E/bin/anydoc" "$E"/lib/*.so "$E"/models/*; do
        if [ -f "$f" ]; then
            dd if="$f" of=/dev/null iflag=nocache status=none 2>/dev/null || true
        fi
    done
}

wall_seconds() {
    awk '{
        total = 0
        for (i = 1; i <= NF; i++) {
            if ($i ~ /^[0-9.]+h$/) total += substr($i, 1, length($i) - 1) * 3600
            else if ($i ~ /^[0-9.]+m$/) total += substr($i, 1, length($i) - 1) * 60
            else if ($i ~ /^[0-9.]+s$/) total += substr($i, 1, length($i) - 1)
        }
        printf "%.2f\n", total
    }'
}

run_one() {
    engine="$1"
    file="$2"
    run="$3"
    kind="$4"
    input="$5"
    stem=$(basename "$input")
    case_name="${engine}/${stem}-run${run}"
    out="$OUT/$engine/${stem}-run${run}.md"
    log="$OUT/$engine/${stem}-run${run}.log"

    if [ "$kind" = "cold" ]; then
        flush_case "$engine" "$input"
    fi

    printf '%s\t%s\t%s\t%s\n' \
        "$(date -u +%Y-%m-%dT%H:%M:%SZ)" "$case_name" \
        "$(cat /proc/loadavg)" "$(uptime)" >> "$LOADS"

    start_ns=$(date +%s%N)
    busybox time -v env \
        LD_LIBRARY_PATH="$E/lib" \
        ANYDOC_MODELS="$E/models" \
        ANYDOC_MNN_LIB="$E/lib/libanydoc_mnn.so" \
        PDFIUM_LIB_PATH="$E/lib/libpdfium.so" \
        "$E/bin/anydoc" "$input" \
        --output "$out" \
        --engine "$engine" \
        --ocr-tier tiny \
        --ocr-dpi 300 \
        >/dev/null 2>"$log"
    rc=$?
    end_ns=$(date +%s%N)
    wall_ms=$(( (end_ns - start_ns) / 1000000 ))
    wall_s=$(awk -v ms="$wall_ms" 'BEGIN { printf "%.3f", ms / 1000 }')

    bb_elapsed=$(sed -n 's/.*Elapsed (wall clock) time (h:mm:ss or m:ss): //p' "$log" | tail -1)
    cpu_pct=$(awk -F': ' '/Percent of CPU this job got/ { print $2 }' "$log" | tail -1)
    rss_kb=$(awk -F': ' '/Maximum resident set size/ { print $2 }' "$log" | tail -1)
    time_rc=$(awk -F': ' '/Exit status/ { print $2 }' "$log" | tail -1)
    if [ -z "$cpu_pct" ]; then cpu_pct=NA; fi
    if [ -z "$rss_kb" ]; then rss_kb=NA; fi
    if [ -z "$time_rc" ]; then time_rc=NA; fi

    if [ -f "$out" ]; then
        out_sha=$(sha256sum "$out" | awk '{ print $1 }')
        out_bytes=$(wc -c < "$out" | tr -d ' ')
    else
        out_sha=NA
        out_bytes=NA
    fi

    printf '%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\n' \
        "$engine" "$stem" "$run" "$kind" "$wall_s" "$bb_elapsed" \
        "$cpu_pct" "$rss_kb" "$rc" "$out_sha" "$out_bytes" >> "$RESULTS"

    echo "$case_name rc=$rc wall_ms=$wall_ms rss_kb=$rss_kb sha=$out_sha"
    [ "$rc" -eq 0 ]
}

set +e

for engine in mnn qppocr; do
    run_one "$engine" 005-multipage 1 cold /root/real-corpus-2026-12-22/main/005-multipage.pdf
    run_one "$engine" 005-multipage 2 hot  /root/real-corpus-2026-12-22/main/005-multipage.pdf
    run_one "$engine" 005-multipage 3 hot  /root/real-corpus-2026-12-22/main/005-multipage.pdf

    run_one "$engine" 103-nuaa_tupian 1 cold /root/real-corpus-2026-12-22/main/103-nuaa_tupian.pdf
    run_one "$engine" 103-nuaa_tupian 2 hot  /root/real-corpus-2026-12-22/main/103-nuaa_tupian.pdf
    run_one "$engine" 103-nuaa_tupian 3 hot  /root/real-corpus-2026-12-22/main/103-nuaa_tupian.pdf

    run_one "$engine" page-text 1 cold /root/page-text.png
    run_one "$engine" page-text 2 hot  /root/page-text.png
    run_one "$engine" page-text 3 hot  /root/page-text.png
    run_one "$engine" page-text 4 hot  /root/page-text.png
done

echo "=== results ==="
cat "$RESULTS"
echo "=== output hashes ==="
sha256sum "$OUT"/mnn/*.md "$OUT"/qppocr/*.md | sort
echo "=== system after ==="
{
    date -u
    uptime
    cat /proc/loadavg
    free -m
} | tee "$W/system-after.txt"
