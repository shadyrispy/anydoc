#!/usr/bin/env bash
# MNN follow-up measurements: stage breakdown, thread matrix and the
# seal/watermark regression matrix, using the prebuilt probes.
#
# Run on an aarch64 Linux host (P20 Kylin container or FT-2000):
#   scripts/mnn-followup-bench.sh \
#     --engine /path/engine-mnn-fp16 \
#     --tools  /path/tools \
#     --pages  /path/pages \
#     --corpus /path/regression-pages \
#     --fp32-models /path/models-fp32 \
#     --out    /path/out
#
# `--tools` must contain `profile_ocr` and `profile_qppocr` built for this
# host; the probes read the engine's models/ and link libMNN via
# LD_LIBRARY_PATH. The fp32 models dir is optional.
set -euo pipefail

ENGINE=""
TOOLS=""
PAGES=""
CORPUS=""
FP32=""
OUT=""
THREADS="1 2 4"
ITERS=3
while [ $# -gt 0 ]; do
  case "$1" in
    --engine) ENGINE=$2; shift 2 ;;
    --tools) TOOLS=$2; shift 2 ;;
    --pages) PAGES=$2; shift 2 ;;
    --corpus) CORPUS=$2; shift 2 ;;
    --fp32-models) FP32=$2; shift 2 ;;
    --out) OUT=$2; shift 2 ;;
    --threads) THREADS=$2; shift 2 ;;
    --iters) ITERS=$2; shift 2 ;;
    -h|--help) sed -n '2,20p' "$0"; exit 0 ;;
    *) echo "unknown option $1" >&2; exit 2 ;;
  esac
done
[ -n "$ENGINE" ] && [ -n "$TOOLS" ] && [ -n "$PAGES" ] && [ -n "$OUT" ] || {
  echo "--engine --tools --pages --out are required" >&2; exit 2; }
[ -x "$TOOLS/profile_ocr" ] && [ -x "$TOOLS/profile_qppocr" ] || {
  echo "missing profile_ocr/profile_qppocr in $TOOLS" >&2; exit 2; }

mkdir -p "$OUT/stage" "$OUT/threads" "$OUT/regress"
CPU_FEATURES=$(grep -m1 '^Features' /proc/cpuinfo 2>/dev/null || true)
echo "CPU: $CPU_FEATURES"
case "$CPU_FEATURES" in
  *fp16*|*asimdhp*|*asimddp*)
    echo "WARNING: CPU advertises FP16/dotprod; this is not an ARMv8.0 baseline device." ;;
esac
export LD_LIBRARY_PATH="$ENGINE/lib:${LD_LIBRARY_PATH:-}"
export PDFIUM_LIB_PATH="$ENGINE/lib/libpdfium.so"
export ANYDOC_MNN_LIB="$ENGINE/lib/libanydoc_mnn.so"
mapfile -t PAGE_LIST < <(find "$PAGES" -maxdepth 1 -name '*.png' | sort)

echo "== stage breakdown =="
for tier in tiny small; do
  "$TOOLS/profile_ocr" --models "$ENGINE/models" --tier "$tier" --threads 4 \
    --iters "$ITERS" --out "$OUT/stage/ocr-$tier.csv" "${PAGE_LIST[@]}"
  "$TOOLS/profile_qppocr" --models "$ENGINE/models" --tier "$tier" --threads 4 \
    --iters "$ITERS" --out "$OUT/stage/qppocr-$tier.csv" "${PAGE_LIST[@]}"
done
python3 - "$OUT/stage" "$OUT/stage-summary.csv" <<'PY'
import csv,glob,statistics,sys,collections
rows=collections.defaultdict(list)
for path in glob.glob(sys.argv[1]+"/*.csv"):
    engine = "ocr" if "/ocr-" in path else "qppocr"
    for r in csv.DictReader(open(path)):
        key=(engine, r.get("tier","").lower(), r.get("page",""))
        rows[key].append(r)
with open(sys.argv[2],"w",newline="") as f:
    w=csv.writer(f); w.writerow(["engine","tier","page","total_ms","det_ms","rec_ms","decode_ms","det_in_w","det_in_h","rec_in_w","boxes","lines"])
    for key in sorted(rows):
        vals=rows[key]
        def med(field):
            xs=[float(v[field]) for v in vals if v.get(field) not in (None,"")]
            return round(statistics.median(xs),1) if xs else ""
        if key[0]=="qppocr":
            total=med("total_ms"); det=round(med("det_pre_ms")+med("det_infer_ms")+med("det_post_ms"),1)
            rec=round(med("rec_pre_ms")+med("rec_infer_ms")+med("rec_post_ms"),1)
            w.writerow([*key,total,det,rec,med("decode_ms"),vals[0].get("det_input_w"),vals[0].get("det_input_h"),vals[0].get("rec_in_w_max"),vals[0].get("num_boxes"),vals[0].get("num_lines")])
        else:
            det=med("det_total_ms"); rec=med("rec_total_ms")
            w.writerow([*key,med("engine_total_ms"),det,rec,med("decode_ms"),vals[0].get("det_in_w"),vals[0].get("det_in_h"),vals[0].get("rec_in_w"),vals[0].get("num_boxes"),vals[0].get("num_lines")])
PY

echo "== thread matrix =="
for th in $THREADS; do
  "$TOOLS/profile_ocr" --models "$ENGINE/models" --tier tiny --threads "$th" \
    --iters 1 --out "$OUT/threads/ocr-t$th.csv" "${PAGE_LIST[@]}"
  "$TOOLS/profile_qppocr" --models "$ENGINE/models" --tier tiny --threads "$th" \
    --iters 1 --out "$OUT/threads/qppocr-t$th.csv" "${PAGE_LIST[@]}"
done
python3 - "$OUT/threads" "$OUT/thread-summary.csv" <<'PY'
import csv,glob,statistics,sys,collections
groups=collections.defaultdict(list)
for path in glob.glob(sys.argv[1]+"/*.csv"):
    base=path.rsplit("/",1)[-1]
    parts=base.split("-t"); engine="ocr" if parts[0]=="ocr" else "qppocr"
    th=parts[1].split(".")[0]
    for r in csv.DictReader(open(path)):
        field="engine_total_ms" if engine=="ocr" else "total_ms"
        groups[(engine,th)].append(float(r[field]))
with open(sys.argv[2],"w",newline="") as f:
    w=csv.writer(f); w.writerow(["engine","threads","median_ms","n"])
    for k in sorted(groups): w.writerow([*k,round(statistics.median(groups[k]),1),len(groups[k])])
PY

if [ -n "$CORPUS" ] && [ -d "$CORPUS" ]; then
  echo "== seal/watermark regression matrix =="
  for page in seal-1 watermark-1; do
    [ -f "$CORPUS/$page.png" ] || continue
    "$TOOLS/profile_qppocr" --models "$ENGINE/models" --tier small --threads 4 \
      --iters 1 --out "$OUT/regress/qppocr-$page.csv" \
      --dump-text "$OUT/regress/qppocr-$page.txt" "$CORPUS/$page.png" >/dev/null
    run(){ name=$1; models=$2; shift 2; "$TOOLS/profile_ocr" --models "$models" --tier small \
      --threads 4 --iters 1 --out "$OUT/regress/$name-$page.csv" \
      --dump-text "$OUT/regress/$name-$page.txt" "$@" "$CORPUS/$page.png" >/dev/null; }
    run base "$ENGINE/models"
    run u17 "$ENGINE/models" --unclip 1.7
    run u20 "$ENGINE/models" --unclip 2.0
    run ms960 "$ENGINE/models" --max-side 960
    run ms960u20 "$ENGINE/models" --max-side 960 --unclip 2.0
    if [ -n "$FP32" ]; then
      run fp32 "$FP32"
      run fp32u20 "$FP32" --unclip 2.0
    fi
  done
  python3 - "$OUT/regress" "$OUT/regress-summary.csv" <<'PY'
import csv,glob,difflib,sys
need={"seal-1":"专用章","watermark-1":"2026-01-01"}
rows=[]
for page,key in need.items():
    q=open(f"{sys.argv[1]}/qppocr-{page}.txt",encoding="utf-8",errors="replace").read()
    for path in sorted(glob.glob(f"{sys.argv[1]}/*-{page}.txt")):
        name=path.rsplit("/",1)[-1].replace(f"-{page}.txt","")
        if name=="qppocr": continue
        t=open(path,encoding="utf-8",errors="replace").read()
        text="".join(t.split())
        rows.append([page,name,"yes" if key in text else "NO",round(difflib.SequenceMatcher(None,"".join(q.split()),text).ratio(),4)])
with open(sys.argv[2],"w",newline="") as f:
    w=csv.writer(f); w.writerow(["page","config","key_ok","text_ratio"]); w.writerows(rows)
PY
fi

echo "DONE $OUT"
