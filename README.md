# imgopt — perceptual image optimizer

Instead of a fixed encoder quality, `imgopt` searches per image for the
**smallest file whose SSIMULACRA2 score meets a target**, measured at the size
the image is actually displayed (`@2x`/`@3x` assets are scored after a
linear-light downscale by their DPR, with a full-resolution floor as a safety
net).

Status: CLI and GitHub Action, with metadata handling, manifest and config.
GIF files are not optimized yet.

## Pipeline per file

1. Decode → 8-bit sRGB RGBA.
2. Build a reference: linear RGB (composited on black *and* white when the
   image has alpha), plus the 1/DPR area-downscaled version.
3. Candidates in the *same format* (paths in code don't change):
   | format | lossless candidate | lossy search knob |
   |---|---|---|
   | JPEG | – | jpegli quality (progressive, optimized Huffman) |
   | PNG | oxipng | libimagequant quality, with and without dithering (skipped if ≤256 colors or < 64×64) |
   | WebP | lossless WebP, only if the source is VP8L | libwebp quality (`method 5`, sharp YUV) |
   | AVIF | – | libavif+aom quality, `tune=iq`, 4:4:4 |
4. Search: secant/bisection on the constraint margin
   `min(eff − target, full − floor, …)`, ≤ 8 encodes, keeps the smallest
   encode that was actually scored and passed.
5. Keep the original unless the best candidate saves ≥ `--min-savings-pct`.

## Metadata

Kept: what changes how the image looks. Dropped: everything else.

| | kept | dropped |
|---|---|---|
| ICC profile | verbatim, unless it is sRGB-equivalent (≤ 1.5 8-bit steps from sRGB on a test grid), since untagged = sRGB in browsers. In PNG it is kept anyway when gAMA/cHRM are present, because iCCP overrides them | – |
| Orientation | as a one-tag EXIF block (JPEG APP1, PNG eXIf, WebP EXIF); AVIF uses irot/imir. Pixels are never rotated, so dimensions don't change | all other EXIF (camera, GPS, timestamps) |
| PNG | sRGB, gAMA, cHRM, cICP, pHYs, APNG chunks | tEXt/zTXt/iTXt, tIME, others |
| WebP / AVIF | ICC, orientation; AVIF also its color signaling (nclx primaries and transfer, e.g. Display P3) | XMP |

Scoring converts both images to sRGB through the ICC profile, and 16-bit
PNGs are scored from their 16-bit samples.

Skipped with a reason: CMYK JPEG (re-encoding to RGB changes colors),
animated WebP/AVIF/GIF, HDR AVIF (PQ/HLG transfer), images with an HDR gain
map (Ultra HDR / ISO 21496-1 JPEG, AVIF), and JPEG/WebP/AVIF with a non-RGB
(e.g. grayscale) ICC profile, which the RGB re-encode can't carry. Animated
PNG, and PNG with a grayscale profile, get lossless recompression only.
Symbolic links are not followed when scanning directories.

`imgopt meta FILE...` prints what is read from each file.

## GitHub Action

```yaml
# .github/workflows/optimize-images.yml (full example: docs/example-workflow.yml)
on:
  pull_request:
    paths: ["**.jpg", "**.jpeg", "**.png", "**.webp", "**.avif", "**.gif"]
  workflow_dispatch:
permissions:
  contents: write
  pull-requests: write
jobs:
  optimize:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v7
      - uses: Goldmoney/image-optimizer-action@v1
```

| event | images | result |
|---|---|---|
| pull request from the same repo | the PR's added/modified/renamed images | one commit on the PR branch + one PR comment, updated on every run |
| pull request from a fork | same | report only (job summary; comment if the token allows) |
| `workflow_dispatch`, `schedule`, `push` | everything under `paths` | commit to `image-optimizer/optimize` (force-updated) and open/update a PR |

Commits go through the Git Data API on top of the PR head (or the triggering
commit), so the default `actions/checkout` (which checks out a merge commit on
pull requests) works, and commits made with `GITHUB_TOKEN` are signed by
GitHub and don't trigger new workflow runs. If the branch moves during a run,
nothing is committed and the next run picks the files up. Only files whose
checkout content is the version committed at the PR head (or the triggering
commit) are processed: untracked or generated files, symlinks and Git LFS
files are skipped with a note, and so are files the checkout holds in another
version (e.g. the base branch's, under `pull_request_target`). `scope: all` on
a pull request scans everything under `paths` and commits to the PR branch.

The `branch` of non-pull-request runs is force-updated, so it must not be the
branch being optimized, and a run on another branch fails while that branch
has an open pull request into a different base (use another `branch` per base).

Inputs: `github-token`, `config`, `paths`, `scope` (auto/changed/all),
`commit`, `comment`, `branch`, `commit-message`, `target`. Outputs:
`optimized`, `bytes-saved`, `committed`, `commit-sha`, `pull-request-url`.
See [`action.yml`](action.yml).

Pull requests opened by `GITHUB_TOKEN` don't run other workflows (CI); pass a
token from a GitHub App or a PAT in `github-token` if they should. Opening
pull requests also needs "Allow GitHub Actions to create and approve pull
requests" in the repository's Actions settings.

## Configuration (`.github/image-optimizer.yml`)

All keys are optional; see [`image-optimizer.example.yml`](image-optimizer.example.yml)
for every option with comments. Precedence: built-in defaults < top-level
settings < matching `rules` (in order, later wins) < command-line flags.

| key | default | meaning |
|---|---|---|
| `target` | 80 | SSIMULACRA2 to keep, at display size |
| `fullResFloor` | 60 | minimum full-resolution score for @2x/@3x assets |
| `dpr` | `auto` | number, or `auto` (@2x / _2x / @3x in the file name, else 1) |
| `minSavings` | 5% and 1024 bytes | keep the original unless both are met |
| `png.lossy` | true | allow palette quantization (never for images already ≤ 256 colors) |
| `avif.speed` | 6 | libaom speed |
| `butteraugliMax` | – | also require Butteraugli max-norm ≤ this |
| `losslessOnly` | false | only lossless recompression (CDN sources) |
| `skip` | false | leave matching files alone |
| `ignore` | – | globs never touched nor recorded |
| `manifest` | `.image-optimizer.lock.json` | manifest path |
| `rules` | – | list of `{ paths: [globs], <any key above except ignore/manifest> }` |

Typos and out-of-range values stop the run with the file, rule and line:
`rules[0]: unknown field `taget` at line 3 column 5`.

## Manifest (`.image-optimizer.lock.json`)

Lossy re-encoding is not idempotent: each pass is "≥ target relative to the
previous version", so error accumulates. Forcing 5 passes over real
originals took scores from ~80 to 55–73 (Calibre's history shows the same).

The manifest stores the SHA-256 of every file imgopt wrote or decided to
keep. A file is processed only if its content is not recorded:

| situation | result |
|---|---|
| content matches the entry for its path | skipped ("already final") |
| content matches another path's entry (moved/copied) | skipped, new path recorded |
| new file, or edited by a human | optimized (or recorded as kept) |

One entry per line, sorted by path, so PRs touching different images merge
cleanly. A conflicted manifest fails loudly instead of being guessed at.

The action keeps the manifest free of deleted images: a pull request run
drops the entries for files the PR deletes or renames (in the same commit
as its results), and a full run drops every entry whose file is not in the
commit it optimizes. Locally, `manifest prune` does the same.

```sh
imgopt optimize --in-place assets/          # optimize + update manifest
imgopt manifest init .                      # adopt a repo's existing images as-is
imgopt manifest status assets/              # what would be processed
imgopt manifest prune                       # drop entries for deleted files
imgopt optimize --in-place --force a.png    # ignore the manifest for these files
```

When adopting imgopt in a repo whose images were already compressed (e.g.
by calibre/image-actions), run `manifest init` first so existing images
are not recompressed again.

## Usage

On FreeBSD 15.x, download `imgopt-freebsd-15-amd64.tar.gz` or
`imgopt-freebsd-15-arm64.tar.gz` and its matching `.sha256` file from
[Releases](https://github.com/Goldmoney/image-optimizer-action/releases).

```sh
dir="imgopt-freebsd-15-$(uname -m)"
sha256sum -c "$dir.tar.gz.sha256"
tar -xzf "$dir.tar.gz"
"./$dir/imgopt" --help
```

To build from source on FreeBSD, run `pkg install rust cmake-core ninja gmake perl5`
first. On amd64, also install `nasm`.

```sh
cargo build --release    # needs cmake, ninja and (on x86_64) nasm for libaom and libavif
./target/release/imgopt optimize img/*.jpg --target 80            # dry run
./target/release/imgopt optimize img/*.jpg --out-dir /tmp/out     # write the result (unchanged files copied)
./target/release/imgopt score original.png candidate.jpg --dpr 2
./target/release/imgopt bench corpus --targets 70,75,80,85,90 --out bench.jsonl
python3 -I scripts/analyze.py bench.jsonl
```

### Benchmark corpus from a repo that ran calibre/image-actions

```sh
# originals = the blob a human committed before the first Calibre pass
# (re-optimization chains are followed back); also extracts Calibre's
# first-pass and final outputs. Works on blobless partial clones by
# batch-fetching only the sampled blobs.
python3 -I scripts/extract_calibre_corpus.py ../your-site corpus --per-format 40
./target/release/imgopt bench corpus/original --targets 75,80,85,90 \
  --baseline calibre_1=corpus/calibre_1 --baseline calibre_final=corpus/calibre_final \
  --match-baseline calibre_1 --out bench-originals.jsonl
python3 -I scripts/analyze.py bench-originals.jsonl corpus/manifest.json
```

## Vendored code

`src/ssim2/` is the `ssimulacra2` crate 0.5.1 (BSD-2-Clause, license kept
alongside) with two additions: `Ssim2Reference` precomputes the original's
side of the metric (XYB pyramid, its blur and the blur of its square), so a
search scoring several candidates against one original does that work once,
and the hot loops (blur passes, SSIM map, XYB offset) are also compiled with
FMA enabled and picked at run time when the CPU has it: `mul_add` otherwise
becomes a library call that blocks vectorization (2–3× slower scoring). Both
are bit-identical to the upstream function (tested; FMA is exactly rounded
either way).

## License

GPL-3.0-or-later (see LICENSE), because `imagequant` (libimagequant), linked
for lossy PNG, is GPL-3.0-or-later. Everything else linked is permissive
(jpegli BSD-3, libwebp BSD-3, libavif BSD-2, libaom BSD-2, oxipng MIT,
ssimulacra2 BSD-2, butteraugli BSD-3). Images processed with imgopt carry no
license terms from it.
