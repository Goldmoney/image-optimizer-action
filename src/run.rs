//! The optimize pipeline shared by the CLI and the GitHub Action:
//! select files → consult config + manifest → optimize → structured results.
//! Writing files and saving the manifest is left to the caller.

use crate::codecs;
use crate::config::{Config, Settings};
use crate::manifest::{self, Decision, Entry, Manifest, Status};
use crate::metric::{Reference, Scores};
use crate::pixels::{Format, Source};
use crate::search::{self, Constraints, Probe};
use anyhow::{Context, Result, bail};
use rayon::prelude::*;
use std::path::{Path, PathBuf};

#[derive(serde::Serialize, Clone)]
pub struct CandidateReport {
    pub codec: &'static str,
    pub probes: Vec<Probe>,
    pub best_q: Option<f32>,
    pub best_bytes: Option<usize>,
    pub millis: u128,
}

#[derive(serde::Serialize, Clone)]
pub struct FileReport {
    pub path: String,
    pub format: Format,
    pub width: usize,
    pub height: usize,
    pub dpr: f32,
    pub constraints: Constraints,
    pub orig_bytes: usize,
    /// Winner (None → keep original).
    pub chosen: Option<Chosen>,
    pub candidates: Vec<CandidateReport>,
    pub millis: u128,
}

#[derive(serde::Serialize, Clone)]
pub struct Chosen {
    pub codec: &'static str,
    pub q: Option<f32>,
    pub bytes: usize,
    pub savings_pct: f64,
    pub scores: Scores,
}

/// DPR from a density suffix in the file name: `@2x`, `_2x`, `@1.5x`, also
/// when followed by a bundler hash (`name@2x-BWxbY6T8.png`). Last match wins.
pub fn dpr_from_name(p: &Path) -> f32 {
    let name = p.file_name().and_then(|s| s.to_str()).unwrap_or("");
    let b = name.as_bytes();
    let mut found = 1.0;
    for (i, &c) in b.iter().enumerate() {
        if c != b'@' && c != b'_' {
            continue;
        }
        let rest = &name[i + 1..];
        let num_len = rest.bytes().take_while(|c| c.is_ascii_digit() || *c == b'.').count();
        if num_len == 0 || rest.as_bytes().get(num_len) != Some(&b'x') {
            continue;
        }
        let after = rest.as_bytes().get(num_len + 1);
        if !after.is_none_or(|c| matches!(c, b'.' | b'-' | b'_' | b'@')) {
            continue;
        }
        if let Ok(v) = rest[..num_len].parse::<f32>()
            && (1.0..=4.0).contains(&v)
        {
            found = v;
        }
    }
    found
}

pub fn optimize_one(path: &Path, st: &Settings) -> Result<(FileReport, Option<Vec<u8>>)> {
    let t0 = std::time::Instant::now();
    let src = Source::load(path)?;
    let (px, fmt, orig, meta) = (&src.pixels, src.format, &src.data, &src.meta);
    if fmt == Format::Gif {
        bail!("GIF is not supported yet");
    }
    if meta.cmyk {
        bail!("CMYK JPEG is not supported (re-encoding to RGB would change its colors)");
    }
    // HDR AVIF is decoded to 8-bit code values that the metric reads as sRGB,
    // so its scores would mean nothing; leave it alone.
    if let Some([_, transfer @ (16 | 18), _]) = meta.cicp {
        bail!("HDR AVIF (transfer characteristics {transfer}, PQ/HLG) is not supported");
    }
    if meta.gain_map {
        bail!("{fmt:?} with an HDR gain map is not supported (re-encoding would drop the HDR version)");
    }
    // A gray (or other non-RGB) profile can't tag the RGB images the lossy
    // encoders write: browsers ignore it there and the tones shift, while the
    // metric only color-manages RGB profiles and sees nothing. PNG can still
    // be recompressed losslessly (oxipng keeps the color type and profile).
    let non_rgb_icc = meta.icc.as_deref().is_some_and(crate::metric::icc_is_non_rgb);
    if non_rgb_icc && fmt != Format::Png {
        bail!("{fmt:?} with a non-RGB (e.g. grayscale) ICC profile is not supported");
    }
    // Only the first frame is decoded, so lossy paths would drop animation.
    // Animated PNG can still be recompressed losslessly; others are skipped.
    if meta.animated && fmt != Format::Png {
        bail!("animated {fmt:?} is not supported yet");
    }
    let dpr = st.dpr.unwrap_or_else(|| dpr_from_name(path));
    let c = Constraints { target: st.target, full_res_floor: st.full_res_floor, butteraugli_max: st.butteraugli_max };
    let reference = Reference::new(px, dpr, st.butteraugli_max.is_some(), meta.icc.as_deref())?;
    let out_meta = meta.for_output();
    let meta = &out_meta;

    let mut candidates = Vec::new();
    // (codec, q, bytes, scores)
    let mut pool: Pool = Vec::new();

    // WebP lossless at full effort takes minutes on large photos and never
    // wins there, so for WebP it runs after the lossy search, and only if a
    // fast lossless estimate says it could beat the best lossy result.
    let lossless_after = fmt == Format::Webp;
    if !lossless_after {
        try_lossless(fmt, px, orig, meta, &mut candidates, &mut pool)?;
    }
    let lossy = if meta.animated || st.lossless_only || non_rgb_icc {
        vec![]
    } else {
        codecs::lossy_for(fmt, px, st.avif_speed, st.png_lossy)
    };
    for codec in lossy {
        let o = search::search(codec.as_ref(), px, meta, &reference, &c, st.max_iters)?;
        let (best_q, best_bytes) = match &o.best {
            Some((i, d)) => (Some(o.probes[*i].q), Some(d.len())),
            None => (None, None),
        };
        if let Some((i, d)) = o.best {
            pool.push((o.codec, Some(o.probes[i].q), d, o.probes[i].scores));
        }
        candidates.push(CandidateReport { codec: o.codec, probes: o.probes, best_q, best_bytes, millis: o.millis });
    }
    if lossless_after && codecs::webp::is_lossless(orig) {
        let best_lossy = pool.iter().map(|(_, _, d, _)| d.len()).min();
        let estimate = codecs::webp::lossless_estimate(px)?;
        // Full effort typically lands 10-20% under the fastest-effort size.
        if best_lossy.is_none_or(|b| (estimate as f64) * 0.8 < b as f64) {
            try_lossless(fmt, px, orig, meta, &mut candidates, &mut pool)?;
        } else {
            candidates.push(CandidateReport {
                codec: "lossless (skipped: fast estimate too large)",
                probes: vec![],
                best_q: None,
                best_bytes: Some(estimate),
                millis: 0,
            });
        }
    }

    // An encoder that failed at every setting says nothing about the file:
    // with no other candidate, report the error instead of recording "kept".
    if pool.is_empty()
        && let Some(e) = candidates
            .iter()
            .filter(|c| !c.probes.is_empty() && c.probes.iter().all(|p| p.error.is_some()))
            .find_map(|c| c.probes[0].error.as_ref().map(|e| format!("{}: {e}", c.codec)))
    {
        bail!("{e}");
    }

    pool.sort_by_key(|(_, _, d, _)| d.len());
    let mut out = None;
    let chosen = pool.into_iter().next().and_then(|(codec, q, data, scores)| {
        let savings_pct = 100.0 * (1.0 - data.len() as f64 / orig.len() as f64);
        let saved_bytes = orig.len() as i64 - data.len() as i64;
        (savings_pct >= st.min_savings_pct && saved_bytes >= st.min_savings_bytes as i64).then(|| {
            let ch = Chosen { codec, q, bytes: data.len(), savings_pct, scores };
            out = Some(data);
            ch
        })
    });
    Ok((
        FileReport {
            path: path.display().to_string(),
            format: fmt,
            width: px.width,
            height: px.height,
            dpr,
            constraints: c,
            orig_bytes: orig.len(),
            chosen,
            candidates,
            millis: t0.elapsed().as_millis(),
        },
        out,
    ))
}

type Pool = Vec<(&'static str, Option<f32>, Vec<u8>, Scores)>;

fn try_lossless(
    fmt: Format,
    px: &crate::pixels::Pixels,
    orig: &[u8],
    meta: &crate::meta::Metadata,
    candidates: &mut Vec<CandidateReport>,
    pool: &mut Pool,
) -> Result<()> {
    // The encode runs inside `codecs::lossless`, so time the whole call.
    let t = std::time::Instant::now();
    if let Some(r) = codecs::lossless(fmt, px, orig, meta) {
        let data = r?;
        candidates.push(CandidateReport {
            codec: "lossless",
            probes: vec![],
            best_q: None,
            best_bytes: Some(data.len()),
            millis: t.elapsed().as_millis(),
        });
        pool.push(("lossless", None, data, Scores { eff: 100.0, full: 100.0, butteraugli: Some(0.0) }));
    }
    Ok(())
}

pub fn is_image_path(p: &Path) -> bool {
    matches!(
        p.extension().and_then(|e| e.to_str()).map(|e| e.to_ascii_lowercase()).as_deref(),
        Some("jpg" | "jpeg" | "png" | "webp" | "avif" | "gif")
    )
}

/// Recursively collect image files, skipping hidden directories and node_modules.
/// Symlinks are skipped: following them visits files twice (or endlessly, for
/// a link cycle), and writing an optimized file through one would replace the
/// link with a regular file.
pub fn collect_images(dir: &Path, out: &mut Vec<PathBuf>) -> Result<()> {
    for e in std::fs::read_dir(dir)? {
        let e = e?;
        let p = e.path();
        let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
        let ft = e.file_type()?;
        if ft.is_dir() {
            if !name.starts_with('.') && name != "node_modules" {
                collect_images(&p, out)?;
            }
        } else if ft.is_file() && is_image_path(&p) {
            out.push(p);
        }
    }
    Ok(())
}

/// A regular file, not a symlink (see `collect_images`).
pub fn is_regular_file(p: &Path) -> bool {
    std::fs::symlink_metadata(p).is_ok_and(|m| m.is_file())
}

/// Expand arguments: files as given, directories scanned recursively.
pub fn expand(paths: &[PathBuf]) -> Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    for p in paths {
        if p.is_dir() {
            collect_images(p, &mut out)?;
        } else {
            out.push(p.clone());
        }
    }
    out.sort();
    out.dedup();
    Ok(out)
}

pub enum Item {
    /// Matched an `ignore` pattern: not reported, not recorded.
    Ignored,
    /// `skip: true` in a matching rule.
    SkippedByConfig,
    /// Below 8×8 pixels (placeholders, spacers): left as is.
    TooSmall(String),
    /// Manifest says the content is already final.
    Final(Status),
    /// Same content as an already-final file elsewhere (its manifest entry).
    Copy { from: String, entry: Entry },
    /// Written (bytes in `data`).
    Optimized { report: Box<FileReport>, data: Vec<u8> },
    /// Analyzed; not worth changing.
    Kept { report: Box<FileReport>, sha256: String },
    Failed(String),
}

pub struct FileResult {
    pub path: PathBuf,
    /// Repo-relative path (or the path as given if it is outside the root).
    pub key: String,
    /// False for files outside the root: optimized, but never looked up in
    /// or recorded into the manifest.
    pub in_repo: bool,
    pub item: Item,
}

/// Run the pipeline over `files`. `overrides` applies command-line settings
/// on top of the config for each file.
pub fn process(
    files: &[PathBuf],
    root: &Path,
    cfg: &Config,
    manifest: &Manifest,
    overrides: &(dyn Fn(&mut Settings) + Sync),
    force: bool,
) -> Vec<FileResult> {
    files
        .par_iter()
        .map(|f| {
            let rel = manifest::key(root, f).ok();
            let in_repo = rel.is_some();
            let key = rel.unwrap_or_else(|| f.display().to_string());
            let item = (|| -> Result<Item> {
                let key = key.as_str();
                if in_repo && cfg.is_ignored(key) {
                    return Ok(Item::Ignored);
                }
                let mut st = cfg.resolve(key);
                overrides(&mut st);
                if st.skip {
                    return Ok(Item::SkippedByConfig);
                }
                let data = std::fs::read(f).with_context(|| format!("reading {}", f.display()))?;
                let sha = manifest::sha256_hex(&data);
                if !force && in_repo {
                    match manifest.decide(key, &sha) {
                        Decision::Unchanged(s) => return Ok(Item::Final(s)),
                        Decision::CopyOf(from, entry) => return Ok(Item::Copy { from, entry }),
                        Decision::Process => {}
                    }
                }
                let (report, out) = optimize_one(f, &st)?;
                Ok(match (out, report.chosen.is_some()) {
                    (Some(data), true) => Item::Optimized { report: Box::new(report), data },
                    _ => Item::Kept { report: Box::new(report), sha256: sha },
                })
            })()
            .unwrap_or_else(|e| match e.downcast_ref::<crate::pixels::TooSmall>() {
                Some(t) => Item::TooSmall(t.to_string()),
                None => Item::Failed(format!("{e:#}")),
            });
            FileResult { path: f.clone(), key, in_repo, item }
        })
        .collect()
}

/// Update the manifest from results (optimized, kept, moved/copied files).
pub fn record(manifest: &mut Manifest, results: &[FileResult]) {
    for r in results.iter().filter(|r| r.in_repo) {
        match &r.item {
            Item::Optimized { report, data } => {
                let c = report.chosen.as_ref().expect("optimized implies chosen");
                manifest.files.insert(
                    r.key.clone(),
                    Entry {
                        sha256: manifest::sha256_hex(data),
                        bytes: data.len() as u64,
                        status: Status::Optimized,
                        codec: Some(c.codec.to_string()),
                        q: c.q,
                        target: Some(report.constraints.target),
                        dpr: Some(report.dpr),
                        score: Some((c.scores.eff * 10.0).round() / 10.0),
                        original_bytes: Some(report.orig_bytes as u64),
                    },
                );
            }
            Item::Kept { report, sha256 } => {
                manifest.files.insert(
                    r.key.clone(),
                    Entry {
                        sha256: sha256.clone(),
                        bytes: report.orig_bytes as u64,
                        status: Status::Kept,
                        target: Some(report.constraints.target),
                        dpr: Some(report.dpr),
                        ..Entry::adopted(b"")
                    },
                );
            }
            // The entry found when deciding: `from` may have been re-recorded
            // above (or be absent from a delta manifest).
            Item::Copy { entry, .. } => {
                manifest.files.insert(r.key.clone(), entry.clone());
            }
            _ => {}
        }
    }
}

#[derive(Default, Debug, PartialEq, serde::Serialize)]
pub struct Totals {
    pub optimized: usize,
    pub kept: usize,
    pub already_final: usize,
    pub skipped: usize,
    pub failed: usize,
    pub ignored: usize,
    /// Bytes of analyzed files before and after (kept files count as unchanged).
    pub bytes_before: u64,
    pub bytes_after: u64,
}

impl Totals {
    pub fn of(results: &[FileResult]) -> Totals {
        let mut t = Totals::default();
        for r in results {
            match &r.item {
                Item::Ignored => t.ignored += 1,
                Item::SkippedByConfig | Item::TooSmall(_) => t.skipped += 1,
                Item::Final(_) | Item::Copy { .. } => t.already_final += 1,
                Item::Failed(_) => t.failed += 1,
                Item::Optimized { report, data } => {
                    t.optimized += 1;
                    t.bytes_before += report.orig_bytes as u64;
                    t.bytes_after += data.len() as u64;
                }
                Item::Kept { report, .. } => {
                    t.kept += 1;
                    t.bytes_before += report.orig_bytes as u64;
                    t.bytes_after += report.orig_bytes as u64;
                }
            }
        }
        t
    }

    pub fn saved(&self) -> u64 {
        self.bytes_before.saturating_sub(self.bytes_after)
    }
}

#[cfg(test)]
mod tests {
    use super::dpr_from_name;
    use std::path::Path;

    #[test]
    fn dpr_suffixes() {
        for (name, dpr) in [
            ("hero.png", 1.0),
            ("hero@2x.png", 2.0),
            ("hero@3x.webp", 3.0),
            ("hero@1.5x.jpg", 1.5),
            ("hero_2x.webp", 2.0),
            ("banner--wide_2x.webp", 2.0),
            ("card-img-3@2x-BWxbY6T8.jpg", 2.0),
            ("name@2x__f1e52981.png", 2.0),
            ("box_2xl.png", 1.0),
            ("ratio_16x9.png", 1.0),
            ("icon@10x.png", 1.0),
            ("user@example.png", 1.0),
        ] {
            assert_eq!(dpr_from_name(Path::new(name)), dpr, "{name}");
        }
    }
}
