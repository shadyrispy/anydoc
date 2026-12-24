#!/usr/bin/env python3
"""Run the 170-file corpus (main+supp) for one config; append runs.tsv."""
import argparse
import hashlib
import os
import subprocess
import sys
import time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import bench


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--config", required=True)
    ap.add_argument("--out", required=True)
    ap.add_argument("--timeout", type=int, default=1800)
    args = ap.parse_args()
    cfg = bench.CONFIGS[args.config]
    files = []
    for sub in ("main", "supp"):
        root = os.path.join(bench.SRC, sub)
        for name in sorted(os.listdir(root)):
            path = os.path.join(root, name)
            if os.path.isfile(path):
                files.append(path)
    os.makedirs(args.out, exist_ok=True)
    tsv = os.path.join(args.out, "runs.tsv")
    done = set()
    if os.path.exists(tsv):
        done = {line.split("\t")[0] for line in open(tsv)}
    env = bench.base_env()
    env.update({k: v for k, v in cfg.items() if k != "threads"})
    with open(tsv, "a") as out:
        for path in files:
            rel = path[len(bench.SRC) + 1:].replace("/", "__")
            key = f"qppocr:{rel}"
            if key in done:
                continue
            md = os.path.join(args.out, rel + f".{args.config}.md")
            cmd = [bench.BIN, path, "-o", md, "--engine", "qppocr",
                   "--ocr-tier", "tiny", "--ocr-dpi", "300", "--threads", cfg["threads"]]
            try:
                started = time.monotonic()
                proc = subprocess.run(cmd, env=env, capture_output=True, text=True,
                                      timeout=args.timeout)
                rc = proc.returncode
                log = proc.stderr
            except subprocess.TimeoutExpired:
                rc = 124
                log = ""
            wall = round((time.monotonic() - started) * 1000, 1)
            data = open(md, "rb").read() if os.path.exists(md) else b""
            with open(md + ".log", "w") as f:
                f.write(log)
            out.write("\t".join([key, str(rc), str(wall), str(len(data)),
                                 hashlib.sha256(data).hexdigest()]) + "\n")
            out.flush()
    print("done", tsv)


if __name__ == "__main__":
    main()
