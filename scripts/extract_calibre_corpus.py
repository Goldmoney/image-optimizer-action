#!/usr/bin/env python3
"""Build a benchmark corpus of *original* uploads from a repo that has been
running calibreapp/image-actions, together with Calibre's real outputs.

For every "Optimised images with calibre/image-actions" commit C and every
image P it modified:   blob(C^:P) --calibre--> blob(C:P)

Calibre may run on its own output again later (re-optimization), so the
blob before a Calibre commit can itself be a Calibre output. We follow those
chains back to the first blob that no Calibre commit produced: that is the
original upload. Per original we keep:
  * original          – what the human committed
  * calibre_1         – Calibre's first pass on it
  * calibre_final     – end of the re-optimization chain (== calibre_1 if 1 pass)
  * passes            – chain length

Usage:
  python3 -I scripts/extract_calibre_corpus.py REPO OUT_DIR [--per-format 40] [--seed 1]
Writes OUT_DIR/{original,calibre_1,calibre_final}/<fmt>/<name> and OUT_DIR/manifest.json.
"""
import argparse
import json
import os
import random
import subprocess
from collections import defaultdict

MSG = "Optimised images with calibre/image-actions"
EXT = {".jpg": "jpeg", ".jpeg": "jpeg", ".png": "png", ".webp": "webp", ".avif": "avif", ".gif": "gif"}


def git(repo, *args, binary=False):
    out = subprocess.run(["git", "-C", repo, *args], check=True, capture_output=True).stdout
    return out if binary else out.decode()


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("repo")
    ap.add_argument("out")
    ap.add_argument("--per-format", type=int, default=40)
    ap.add_argument("--seed", type=int, default=1)
    ap.add_argument("--min-bytes", type=int, default=4096)
    a = ap.parse_args()

    commits = git(a.repo, "log", "--all", "--format=%H", f"--grep={MSG}", "--fixed-strings").split()
    # output blob -> (input blob, path, commit)
    produced = {}
    for c in commits:
        # -z: NUL-separated, robust to odd file names. Raw format gives both blob ids.
        raw = git(a.repo, "diff-tree", "-r", "-z", "--no-commit-id", "--raw", f"{c}^", c)
        parts = raw.split("\0")
        i = 0
        while i + 1 < len(parts):
            meta, path = parts[i], parts[i + 1]
            i += 2
            if not meta.startswith(":"):
                continue
            _, _, src, dst, status = meta[1:].split(" ")
            if status != "M" or os.path.splitext(path)[1].lower() not in EXT:
                continue
            if dst not in produced:
                produced[dst] = (src, path, c)

    # Walk chains back to the original.
    originals = {}  # original blob -> record
    for dst in produced:
        chain = [dst]
        src = produced[dst][0]
        while src in produced and src not in chain:
            chain.append(src)
            src = produced[src][0]
        orig = src
        first_out = chain[-1]
        rec = originals.setdefault(
            orig,
            {
                "original": orig,
                "path": produced[first_out][1],
                "calibre_1": first_out,
                "calibre_final": dst,
                "passes": len(chain),
            },
        )
        if len(chain) > rec["passes"]:
            rec["passes"] = len(chain)
            rec["calibre_final"] = dst

    print("calibre commits:", len(commits), " optimized blobs:", len(produced), " distinct originals:", len(originals))

    # Partial (blobless) clones don't have historical blobs locally. Pick an
    # oversampled random pool per format (half re-optimized chains when
    # available) and fetch just those blobs in a few batched requests.
    rng = random.Random(a.seed)
    pool = defaultdict(list)
    for r in originals.values():
        r["format"] = EXT[os.path.splitext(r["path"])[1].lower()]
        pool[r["format"]].append(r)
    candidates = []
    for f, rs in sorted(pool.items()):
        rs.sort(key=lambda r: r["original"])
        n = 3 * a.per_format
        multi = [r for r in rs if r["passes"] > 1]
        take = rng.sample(multi, min(len(multi), n // 2))
        rest = [r for r in rs if r["passes"] == 1]
        take += rng.sample(rest, min(len(rest), n - len(take)))
        candidates += take
        print(f"  {f}: {len(rs)} originals ({len(multi)} re-optimized, max passes {max(r['passes'] for r in rs)}); pool {len(take)}")
    blobs = sorted({b for r in candidates for b in (r["original"], r["calibre_1"], r["calibre_final"])})
    env = dict(os.environ, GIT_TERMINAL_PROMPT="0", GIT_NO_LAZY_FETCH="1")
    for i in range(0, len(blobs), 250):
        subprocess.run(
            ["git", "-C", a.repo, "-c", "fetch.negotiationAlgorithm=noop", "fetch", "--no-tags",
             "--no-write-fetch-head", "--recurse-submodules=no", "--filter=blob:none", "origin", *blobs[i:i + 250]],
            check=True, env=env, capture_output=True,
        )
        print(f"  fetched {min(i + 250, len(blobs))}/{len(blobs)} blobs", flush=True)

    sizes = {}
    batch = subprocess.run(
        ["git", "-C", a.repo, "cat-file", "--batch-check=%(objectname) %(objectsize)"],
        input="\n".join(blobs).encode(), capture_output=True, check=True, env=env,
    ).stdout.decode()
    for line in batch.splitlines():
        oid, size = line.split()[:2]
        if size.isdigit():
            sizes[oid] = int(size)

    by_fmt = defaultdict(list)
    for r in candidates:
        if not all(r[k] in sizes for k in ("original", "calibre_1", "calibre_final")):
            continue
        r["orig_bytes"] = sizes[r["original"]]
        r["calibre_1_bytes"] = sizes[r["calibre_1"]]
        r["calibre_final_bytes"] = sizes[r["calibre_final"]]
        if r["orig_bytes"] >= a.min_bytes:
            by_fmt[r["format"]].append(r)

    # Stratified sample by original size: equal draws from size quantile bins,
    # oversampling re-optimized chains so generation loss is measurable.
    picked = []
    for f, rs in sorted(by_fmt.items()):
        rs = sorted(rs, key=lambda r: r["orig_bytes"])
        n = min(a.per_format, len(rs))
        bins = 4
        for b in range(bins):
            chunk = rs[b * len(rs) // bins : (b + 1) * len(rs) // bins]
            multi = [r for r in chunk if r["passes"] > 1]
            single = [r for r in chunk if r["passes"] == 1]
            want = n // bins + (1 if b < n % bins else 0)
            take = rng.sample(multi, min(len(multi), want // 3))
            take += rng.sample(single, min(len(single), want - len(take)))
            if len(take) < want:
                rest = [r for r in chunk if r not in take]
                take += rng.sample(rest, min(len(rest), want - len(take)))
            picked += take

    manifest = []
    names = set()
    for r in picked:
        base = os.path.basename(r["path"])
        stem, ext = os.path.splitext(base)
        name = f"{stem}__{r['original'][:8]}{ext}"
        assert name not in names
        names.add(name)
        r["file"] = f"{r['format']}/{name}"
        for kind in ("original", "calibre_1", "calibre_final"):
            d = os.path.join(a.out, kind, r["format"])
            os.makedirs(d, exist_ok=True)
            with open(os.path.join(d, name), "wb") as fh:
                fh.write(git(a.repo, "cat-file", "blob", r[kind], binary=True))
        manifest.append(r)
    with open(os.path.join(a.out, "manifest.json"), "w") as fh:
        json.dump(manifest, fh, indent=1)
    print("sampled:", {f: sum(1 for r in manifest if r["format"] == f) for f in by_fmt})


if __name__ == "__main__":
    main()
