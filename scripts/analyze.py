#!/usr/bin/env python3
"""Summarize `imgopt bench` JSONL output.

Usage: python3 -I scripts/analyze.py bench.jsonl [manifest.json]
"""
import json
import os
import statistics as st
import sys
from collections import defaultdict


def saved(a, b):
    return 100.0 * (1 - a / b) if b else 0.0


def q(xs, p):
    xs = sorted(x for x in xs if x is not None and x == x)
    if not xs:
        return float("nan")
    return xs[min(len(xs) - 1, int(p * (len(xs) - 1) + 0.5))]


def spread(xs):
    return f"{q(xs,.1):.0f} / {q(xs,.5):.0f} / {q(xs,.9):.0f}"


rows = [json.loads(l) for l in open(sys.argv[1])]
passes = {}
if len(sys.argv) > 2:
    for m in json.load(open(sys.argv[2])):
        passes[os.path.basename(m["file"])] = m["passes"]


def kind(r):
    rep = r["report"]
    return f"{rep['format']}{' @2x' if rep['dpr'] > 1 else ''}"


def out_bytes(r):
    return (r["report"]["chosen"] or {}).get("bytes", r["report"]["orig_bytes"])


per_file = {}
for r in rows:
    per_file.setdefault(r["report"]["path"], r)
kinds = sorted({kind(r) for r in rows})
bnames = [b["name"] for b in next(iter(per_file.values()))["baselines"]]

print("## Baselines: what the third-party optimizer actually produced (scored vs original)\n")
print("| set | n | " + " | ".join(f"{b}: saved | {b}: SSIM2 p10/p50/p90" for b in bnames) + " |")
print("|---|---|" + "---|---|" * len(bnames))
for k in kinds:
    fs = [r for r in per_file.values() if kind(r) == k]
    orig = sum(r["report"]["orig_bytes"] for r in fs)
    cells = []
    for i, _ in enumerate(bnames):
        b = [r["baselines"][i] for r in fs]
        cells += [f"{saved(sum(x['bytes'] for x in b), orig):.1f}%", spread([x["scores"]["eff"] for x in b])]
    print(f"| {k} | {len(fs)} | " + " | ".join(cells) + " |")

if passes and "calibre_final" in bnames and "calibre_1" in bnames:
    i1, iF = bnames.index("calibre_1"), bnames.index("calibre_final")
    print("\n## Generation loss from repeated optimization (files with > 1 pass)\n")
    print("| passes | n | SSIM2 after 1st pass (p50) | after last pass (p50) | worst drop | extra bytes saved |")
    print("|---|---|---|---|---|---|")
    groups = defaultdict(list)
    for r in per_file.values():
        p = passes.get(os.path.basename(r["report"]["path"]), 1)
        if p > 1:
            groups["2" if p == 2 else "3+"].append(r)
    for g, fs in sorted(groups.items()):
        a = [r["baselines"][i1]["scores"]["eff"] for r in fs]
        b = [r["baselines"][iF]["scores"]["eff"] for r in fs]
        drop = max(x - y for x, y in zip(a, b))
        extra = saved(sum(r["baselines"][iF]["bytes"] for r in fs), sum(r["baselines"][i1]["bytes"] for r in fs))
        print(f"| {g} | {len(fs)} | {q(a,.5):.1f} | {q(b,.5):.1f} | {drop:.1f} | {extra:.1f}% |")

print("\n## Ours at fixed perceptual targets\n")
print("| set | target | n | saved vs original | changed | chosen q p10/p50/p90 | codecs | median ms |")
print("|---|---|---|---|---|---|---|---|")
by = defaultdict(list)
for r in rows:
    if not r.get("matched"):
        by[(kind(r), r["target"])].append(r)
for (k, t), rs in sorted(by.items()):
    orig = sum(r["report"]["orig_bytes"] for r in rs)
    qs = [r["report"]["chosen"]["q"] for r in rs if r["report"]["chosen"] and r["report"]["chosen"]["q"] is not None]
    cod = defaultdict(int)
    for r in rs:
        cod[(r["report"]["chosen"] or {}).get("codec", "kept")] += 1
    print(
        f"| {k} | {t:g} | {len(rs)} | {saved(sum(map(out_bytes, rs)), orig):.1f}% | "
        f"{sum(1 for r in rs if r['report']['chosen'])}/{len(rs)} | {spread(qs)} | "
        f"{', '.join(f'{a}:{b}' for a, b in sorted(cod.items()))} | {st.median(r['report']['millis'] for r in rs):.0f} |"
    )

matched = [r for r in rows if r.get("matched")]
if matched:
    m = matched[0]["matched"]
    mi = bnames.index(m)
    print(f"\n## Equal quality: ours targeting exactly the SSIM2 that `{m}` achieved per file\n")
    print(f"| set | n | {m} bytes | ours bytes | ours vs {m} | per-file ratio p10/p50/p90 | files where ours smaller |")
    print("|---|---|---|---|---|---|---|")
    for k in kinds:
        rs = [r for r in matched if kind(r) == k]
        if not rs:
            continue
        cb = sum(r["baselines"][mi]["bytes"] for r in rs)
        ob = sum(map(out_bytes, rs))
        ratio = [out_bytes(r) / r["baselines"][mi]["bytes"] for r in rs]
        win = sum(1 for x in ratio if x < 1)
        print(
            f"| {k} | {len(rs)} | {cb/1024:.0f} KB | {ob/1024:.0f} KB | {100*(ob/cb-1):+.1f}% | "
            f"{q(ratio,.1):.2f} / {q(ratio,.5):.2f} / {q(ratio,.9):.2f} | {win}/{len(rs)} |"
        )

print("\n## Search monotonicity (a passing probe below a failing one)\n")
viol = sum(
    1
    for r in rows
    for c in r["report"]["candidates"]
    if any(a["pass"] and not b["pass"] and a["q"] < b["q"] for a in c["probes"] for b in c["probes"])
)
print(f"{viol}/{sum(len(r['report']['candidates']) for r in rows)} searches")
