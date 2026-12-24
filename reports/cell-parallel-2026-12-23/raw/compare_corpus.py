#!/usr/bin/env python3
"""Compare two corpus runs.tsv files; 103 may use the historical accepted set."""
import os
import sys

HIST = "/root/cellopt-v10/raw"


def load(path):
    rows = {}
    for line in open(path):
        parts = line.rstrip("\n").split("\t")
        if len(parts) >= 5:
            rows[parts[0]] = {"rc": parts[1], "wall": parts[2],
                              "size": parts[3], "sha": parts[4]}
    return rows


def prior_103():
    found = set()
    for name in os.listdir(HIST) if os.path.isdir(HIST) else []:
        if not os.path.isdir(f"{HIST}/{name}"):
            continue
        path = f"{HIST}/{name}/runs.tsv"
        if os.path.isfile(path):
            for line in open(path):
                parts = line.rstrip("\n").split("\t")
                if len(parts) >= 5 and "103-nuaa_tupian" in parts[0]:
                    found.add(parts[4])
    return found


def main():
    base = load(sys.argv[1])
    cand = load(sys.argv[2])
    allowed103 = prior_103() | {r["sha"] for k, r in base.items() if "103-nuaa_tupian" in k}
    only_a = sorted(set(base) - set(cand))
    only_b = sorted(set(cand) - set(base))
    diffs = []
    for k in sorted(set(base) & set(cand)):
        if base[k]["sha"] != cand[k]["sha"] or base[k]["rc"] != cand[k]["rc"]:
            if "103-nuaa_tupian" in k and cand[k]["sha"] in allowed103:
                continue
            diffs.append((k, base[k], cand[k]))
    print(f"common={len(set(base) & set(cand))} only_base={len(only_a)} "
          f"only_cand={len(only_b)} diffs={len(diffs)}")
    for k in only_a:
        print("ONLY_BASE", k)
    for k in only_b:
        print("ONLY_CAND", k)
    for k, a, b in diffs:
        print("DIFF", k, a, b)
    print("allowed_103", sorted(allowed103))
    print("PASS" if not only_a and not only_b and not diffs else "FAIL")


if __name__ == "__main__":
    main()
