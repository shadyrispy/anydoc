#!/usr/bin/env python3
"""Cell-parallel gate + threads sweep for the V10 container.

Runs the four fixed inputs under every config, with and without --timing,
records output hashes + table timings + peak RSS, and prints a sweep table.
"""
import argparse
import hashlib
import json
import os
import re
import subprocess
import sys
import time

ENGINE_DIR = os.environ.get("ENGINE_DIR", "/root/engines/engine-0.2.15-cellpar")
BIN = f"{ENGINE_DIR}/bin/anydoc"
SRC = "/root/real-corpus-2026-12-22"
CONTRACT = open("/root/cellpar-v10/contract.txt").read().splitlines()[0]

CORE = {
    "contract": CONTRACT,
    "103": f"{SRC}/main/103-nuaa_tupian.pdf",
    "005": f"{SRC}/main/005-multipage.pdf",
    "page-text": "/root/page-text.png",
}

CONFIGS = {
    "B_t8_serial": {"threads": "8", "ANYDOC_TABLE_CELL_PARALLEL": "0"},
    "t4_serial": {"threads": "4", "ANYDOC_TABLE_CELL_PARALLEL": "0"},
    "t2_serial": {"threads": "2", "ANYDOC_TABLE_CELL_PARALLEL": "0"},
    "t1_serial": {"threads": "1", "ANYDOC_TABLE_CELL_PARALLEL": "0"},
    "t8_par2": {"threads": "8", "ANYDOC_TABLE_CELL_PARALLEL": "2"},
    "t8_par4": {"threads": "8", "ANYDOC_TABLE_CELL_PARALLEL": "4"},
    "t8_par8": {"threads": "8", "ANYDOC_TABLE_CELL_PARALLEL": "8"},
    # Diagnostics only: re-run every parallel batch serially and compare reads.
    "t8_par8_verify": {"threads": "8", "ANYDOC_TABLE_CELL_PARALLEL": "8",
                       "ANYDOC_TABLE_CELL_PARALLEL_VERIFY": "1"},
}

TBL_RE = re.compile(r"table=(?P<table>[\d.]+)ms table_ocr=(?P<table_ocr>[\d.]+)ms")
CROP_RE = re.compile(r"table: .*?(\d+) cell crop")
SAMPLE_RE = re.compile(
    r"cell sample (?P<w>\d+)x(?P<h>\d+) ocr=(?P<ocr>[\d.]+)ms "
    r"det=Some\((?P<det>[\d.]+)\) rec=Some\((?P<rec>[\d.]+)\)")
RSS_RE = re.compile(r"Maximum resident set size \(kbytes\): (?P<rss>\d+)")


def base_env():
    return {
        "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
        "HOME": "/root",
        "LD_LIBRARY_PATH": f"{ENGINE_DIR}/lib",
        "ANYDOC_MODELS": f"{ENGINE_DIR}/models",
        "PDFIUM_LIB_PATH": f"{ENGINE_DIR}/lib/libpdfium.so",
        "ANYDOC_CELL_TIMING_SAMPLE": "40",
    }


def sha256(path):
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


def run_one(src, cfg, out_md, timing, timeout=3600):
    env = base_env()
    env.update({k: v for k, v in cfg.items() if k != "threads"})
    cmd = [
        "/usr/bin/time", "-v", BIN, src, "-o", out_md,
        "--engine", "qppocr", "--ocr-tier", "tiny", "--ocr-dpi", "300",
        "--threads", cfg["threads"],
    ]
    if timing:
        cmd.append("--timing")
    started = time.monotonic()
    proc = subprocess.run(cmd, env=env, capture_output=True, text=True, timeout=timeout)
    wall = time.monotonic() - started
    with open(out_md + ".log", "w") as f:
        f.write(proc.stderr)
    tables = [{"table_ms": float(m.group("table")), "table_ocr_ms": float(m.group("table_ocr"))}
              for m in (TBL_RE.search(line) for line in proc.stderr.splitlines()) if m]
    crops = [int(m.group(1)) for m in (CROP_RE.search(line) for line in proc.stderr.splitlines()) if m]
    samples = [{"w": int(m.group("w")), "h": int(m.group("h")), "ocr": float(m.group("ocr")),
                "det": float(m.group("det")), "rec": float(m.group("rec"))}
               for m in (SAMPLE_RE.search(line) for line in proc.stderr.splitlines()) if m]
    rss = [int(m.group("rss")) for m in (RSS_RE.search(line) for line in proc.stderr.splitlines()) if m]
    md = os.path.exists(out_md)
    return {
        "rc": proc.returncode,
        "wall_s": round(wall, 3),
        "sha256": sha256(out_md) if md else None,
        "table_ms": round(sum(t["table_ms"] for t in tables), 3) if tables else None,
        "table_ocr_ms": round(sum(t["table_ocr_ms"] for t in tables), 3) if tables else None,
        "pages": tables,
        "cell_calls": sum(crops),
        "cell_samples": samples,
        "maxrss_kb": max(rss) if rss else None,
    }


def historical_103():
    found = set()
    hist = "/root/cellopt-v10/raw"
    for name in os.listdir(hist) if os.path.isdir(hist) else []:
        path = os.path.join(hist, name, "runs.tsv")
        if not os.path.exists(path):
            continue
        for line in open(path):
            parts = line.rstrip("\n").split("\t")
            if len(parts) >= 5 and "103-nuaa_tupian" in parts[0]:
                found.add(parts[4])
    return sorted(found)


def median(values):
    values = sorted(values)
    if not values:
        return None
    n = len(values)
    return values[n // 2] if n % 2 else (values[n // 2 - 1] + values[n // 2]) / 2


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--out", required=True)
    ap.add_argument("--inputs", default="contract,103,005,page-text")
    ap.add_argument("--configs", default=",".join(CONFIGS))
    args = ap.parse_args()
    os.makedirs(args.out, exist_ok=True)
    inputs = [x.strip() for x in args.inputs.split(",") if x.strip()]
    configs = [x.strip() for x in args.configs.split(",") if x.strip()]
    hist103 = historical_103()
    print("historical_103", hist103, flush=True)
    rows = []
    for name in inputs:
        src = CORE[name]
        for config in configs:
            cfg = CONFIGS[config]
            for timing in (True, False):
                tag = f"{name}.{config}.{'t' if timing else 'n'}"
                out_md = os.path.join(args.out, tag + ".md")
                r = run_one(src, cfg, out_md, timing)
                row = {"input": name, "config": config, "timing": timing,
                       "threads": int(cfg["threads"]),
                       "parallel": int(cfg["ANYDOC_TABLE_CELL_PARALLEL"]),
                       "md": out_md, **r}
                rows.append(row)
                print(f"{tag}\trc={r['rc']}\t{r['wall_s']}s\ttable={r['table_ms']}"
                      f" table_ocr={r['table_ocr_ms']} rss={r['maxrss_kb']}\t{r['sha256']}",
                      flush=True)

    # Gate: each config must match B_t8_serial byte-for-byte. 103 may only
    # land in the historical accepted set (paragraph-split nondeterminism).
    verdict = []
    for name in inputs:
        for config in configs:
            for timing in (True, False):
                def get(c):
                    return next(r for r in rows if r["input"] == name
                                and r["config"] == c and r["timing"] == timing)
                base = get("B_t8_serial")
                cand = get(config)
                run_ok = base["rc"] == 0 and cand["rc"] == 0 and base["sha256"] and cand["sha256"]
                if name == "103":
                    allowed = set(hist103) | {base["sha256"]}
                    ok = bool(run_ok) and cand["sha256"] in allowed
                else:
                    ok = bool(run_ok) and cand["sha256"] == base["sha256"]
                verdict.append({"input": name, "config": config, "timing": timing,
                                "identical": ok, "rc": cand["rc"]})

    # Sweep: the contract, timing on, all configs.
    sweep = []
    for config in configs:
        row = next((r for r in rows if r["input"] == "contract"
                    and r["config"] == config and r["timing"]), None)
        if row is None:
            continue
        sweep.append({
            "config": config, "threads": row["threads"], "parallel": row["parallel"],
            "wall_s": row["wall_s"], "table_ms": row["table_ms"],
            "table_ocr_ms": row["table_ocr_ms"], "cell_calls": row["cell_calls"],
            "cell_avg_ms": round(row["table_ocr_ms"] / row["cell_calls"], 3)
            if row["cell_calls"] else None,
            "maxrss_kb": row["maxrss_kb"],
            "sample_cell_median_ms": median([s["ocr"] for s in row["cell_samples"]]),
            "sample_det_median_ms": median([s["det"] for s in row["cell_samples"]]),
            "sample_rec_median_ms": median([s["rec"] for s in row["cell_samples"]]),
        })

    result = {"engine_dir": ENGINE_DIR, "inputs": inputs, "configs": CONFIGS,
              "historical_103": hist103, "rows": rows, "verdict": verdict,
              "sweep": sweep,
              "all_pass": all(v["identical"] for v in verdict)}
    with open(os.path.join(args.out, "gate.json"), "w") as f:
        json.dump(result, f, ensure_ascii=False, indent=2)
    print("\n== sweep (contract) ==")
    for row in sweep:
        print(json.dumps(row))
    print("\n== verdict ==")
    for v in verdict:
        if not v["identical"]:
            print("FAIL", v)
    print("ALL_PASS", result["all_pass"])


if __name__ == "__main__":
    main()
