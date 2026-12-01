#!/usr/bin/env python3
"""Recover the original upload of every image currently in a repository whose
images were re-encoded by bots or by hand after they were committed.

For each image tracked at REF, walk backwards from the current blob through
*re-encode commits* (default: calibre/image-actions' "Optimised images with
calibre/image-actions" and "Compress Images") to the first blob that no
re-encode produced: the version a person uploaded. Every other commit that
changes an image counts as a new upload and ends the walk.

`--final-commit SHA` marks commits that re-encoded images from sources outside
the repository (e.g. lossless masters): their output is the best version in
git, so the walk stops there and the file is marked `final`.

Writes, at the files' repository paths:
  OUT/original/<path>   what a person committed
  OUT/head/<path>       what REF has now
  OUT/manifest.json     one record per file (blobs, passes, sizes)

Usage: python3 -I scripts/extract_active_originals.py REPO OUT [--ref origin/master]
         [--reencode-grep REGEX ...] [--final-commit SHA ...]
Works on blobless partial clones: only the needed blobs are fetched.
"""
import argparse
import json
import os
import subprocess
from collections import Counter

DEFAULT_REENCODE = [r"^Optimised images with calibre/image-actions", r"^Compress Images$"]
# Add patterns for any manual re-encode commits too, e.g. r"^perf: re-encode" — as long as
# they re-encoded from an earlier version in git history, walking back through them is correct.
EXTS = (".jpg", ".jpeg", ".png", ".webp", ".avif", ".gif")


def git(repo, *args, binary=False, env=None):
    r = subprocess.run(["git", "-C", repo, *args], check=True, capture_output=True, env=env)
    return r.stdout if binary else r.stdout.decode()


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("repo")
    ap.add_argument("out")
    ap.add_argument("--ref", default="origin/master")
    ap.add_argument("--reencode-grep", action="append", help="regex for re-encode commit subjects (repeatable)")
    ap.add_argument("--final-commit", action="append", default=[], help="commit whose output is final (repeatable)")
    a = ap.parse_args()
    patterns = a.reencode_grep or DEFAULT_REENCODE
    env = dict(os.environ, GIT_TERMINAL_PROMPT="0", GIT_NO_LAZY_FETCH="1")

    ref_sha = git(a.repo, "rev-parse", a.ref).strip()
    files = []
    for line in git(a.repo, "ls-tree", "-r", "-z", "--format=%(objectname) %(path)", ref_sha).split("\0"):
        if line and line.lower().endswith(EXTS):
            blob, path = line.split(" ", 1)
            files.append((path, blob))

    def changes(c):
        parts = git(a.repo, "diff-tree", "-r", "-z", "--no-commit-id", "--raw", f"{c}^", c).split("\0")
        for meta, path in zip(parts[0::2], parts[1::2]):
            if meta.startswith(":"):
                _, _, src, dst, status = meta[1:].split(" ")
                if status == "M" and path.lower().endswith(EXTS):
                    yield src, dst

    # Every blob a re-encode commit produced → (blob it replaced, commit subject).
    produced = {}
    reencode = set()
    for pat in patterns:
        reencode |= set(git(a.repo, "log", "--all", "--format=%H", "-E", f"--grep={pat}").split())
    for c in sorted(reencode):  # deterministic labels when two commits produced the same blob
        subject = git(a.repo, "log", "-1", "--format=%s", c).strip()
        for src, dst in changes(c):
            produced.setdefault(dst, (src, subject))
    final = {}
    for c in a.final_commit:
        full = git(a.repo, "rev-parse", c).strip()
        for _, dst in changes(full):
            final[dst] = full[:9]

    records = []
    for path, head in files:
        chain, steps = [head], []
        while chain[-1] not in final and chain[-1] in produced and produced[chain[-1]][0] not in chain:
            src, subject = produced[chain[-1]]
            steps.append(subject)
            chain.append(src)
        records.append({
            "path": path, "head": head, "original": chain[-1], "passes": len(steps),
            "reencoded_by": sorted(set(steps)), "final": final.get(chain[-1]),
        })

    # Fetch whatever isn't local yet, in a few batched requests.
    blobs = sorted({r["head"] for r in records} | {r["original"] for r in records})
    have = subprocess.run(
        ["git", "-C", a.repo, "cat-file", "--batch-check=%(objectname) %(objecttype) %(objectsize)"],
        input="\n".join(blobs).encode(), capture_output=True, env=env,
    ).stdout.decode()
    sizes = {}
    for line in have.splitlines():
        p = line.split()
        if len(p) == 3 and p[1] == "blob":
            sizes[p[0]] = int(p[2])
    missing = [b for b in blobs if b not in sizes]
    for i in range(0, len(missing), 250):
        git(a.repo, "-c", "fetch.negotiationAlgorithm=noop", "fetch", "--no-tags", "--no-write-fetch-head",
            "--recurse-submodules=no", "--filter=blob:none", "origin", *missing[i:i + 250], env=env)
        print(f"fetched {min(i + 250, len(missing))}/{len(missing)} blobs", flush=True)
    out = subprocess.run(
        ["git", "-C", a.repo, "cat-file", "--batch-check=%(objectname) %(objectsize)"],
        input="\n".join(blobs).encode(), capture_output=True, check=True, env=env,
    ).stdout.decode()
    sizes = {o: int(s) for o, s in (l.split() for l in out.splitlines())}

    for r in records:
        r["head_bytes"] = sizes[r["head"]]
        r["original_bytes"] = sizes[r["original"]]
        for kind in ("original", "head"):
            dst = os.path.join(a.out, kind, r["path"])
            os.makedirs(os.path.dirname(dst), exist_ok=True)
            with open(dst, "wb") as fh:
                fh.write(git(a.repo, "cat-file", "blob", r[kind], binary=True, env=env))
    with open(os.path.join(a.out, "manifest.json"), "w") as fh:
        json.dump({"repo_ref": ref_sha, "files": records}, fh, indent=1)

    print(f"{len(reencode)} re-encode commits matched {patterns}; {len(final)} final blobs from {a.final_commit}")
    by_pass = Counter(min(r["passes"], 3) for r in records)
    ext = lambda p: os.path.splitext(p)[1].lower().lstrip(".").replace("jpeg", "jpg")
    print(f"{len(records)} images at {a.ref} ({ref_sha[:9]})")
    print("  re-encode passes: " + ", ".join(f"{k if k < 3 else '3+'}: {v}" for k, v in sorted(by_pass.items())))
    for e in sorted({ext(r["path"]) for r in records}):
        rs = [r for r in records if ext(r["path"]) == e]
        o, h = sum(r["original_bytes"] for r in rs), sum(r["head_bytes"] for r in rs)
        traced = sum(1 for r in rs if r["passes"])
        fin = sum(1 for r in rs if r["final"])
        print(f"  {e}: {len(rs)} files, {traced} traced back through re-encodes, {fin} final; "
              f"originals {o / 2**20:.1f} MB, current {h / 2**20:.1f} MB")
    by_kind = Counter(k for r in records for k in r["reencoded_by"])
    for k, v in by_kind.most_common():
        print(f"  files re-encoded at least once by {k!r}: {v}")


if __name__ == "__main__":
    main()
