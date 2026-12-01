//! The optimize pipeline shared by the CLI and the GitHub Action:
//! select files → consult config + manifest → optimize → structured results.
//! Writing files and saving the manifest is left to the caller.

use crate::codecs::{self, Lossless};
use crate::config::{Config, Overrides, Settings};
use crate::meta::Support;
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

/// Optimize one file, given its content (`data`, as read from `path`).
pub fn optimize_one(path: &Path, data: Vec<u8>, st: &Settings) -> Result<(FileReport, Option<Vec<u8>>)> {
    let t0 = std::time::Instant::now();
    let src = Source::from_bytes(data)?;
    let (px, fmt, orig, meta) = (&src.pixels, src.format, &src.data, &src.meta);
    let lossless_only = match meta.support(fmt) {
        Support::Unsupported(why) => bail!("{why}"),
        Support::LosslessOnly(_) => true,
        Support::Full => st.lossless_only,
    };
    let dpr = st.dpr_for(path);
    let c = Constraints { target: st.target, full_res_floor: st.full_res_floor, butteraugli_max: st.butteraugli_max };
    let reference = Reference::for_source(&src, dpr, st.butteraugli_max.is_some())?;
    let out_meta = meta.for_output();
    let meta = &out_meta;

    let mut candidates = Vec::new();
    // (codec, q, bytes, scores)
    let mut pool: Pool = Vec::new();

    let lossless_last = codecs::lossless_runs_last(fmt);
    if !lossless_last {
        try_lossless(fmt, px, orig, meta, None, &mut candidates, &mut pool)?;
    }
    let lossy = if lossless_only { vec![] } else { codecs::lossy_for(fmt, px, st.avif_speed, st.png_lossy) };
    // An encoder that failed at every setting says nothing about the file:
    // with no other candidate, report the error instead of recording "kept".
    let mut failure = None;
    for codec in lossy {
        let o = search::search(codec.as_ref(), px, meta, &reference, &c, st.max_iters)?;
        if failure.is_none() {
            failure = o.all_failed().map(|e| format!("{}: {e}", o.codec));
        }
        let (best_q, best_bytes) = match &o.best {
            Some((i, d)) => (Some(o.probes[*i].q), Some(d.len())),
            None => (None, None),
        };
        if let Some((i, d)) = o.best {
            pool.push((o.codec, Some(o.probes[i].q), d, o.probes[i].scores));
        }
        candidates.push(CandidateReport { codec: o.codec, probes: o.probes, best_q, best_bytes, millis: o.millis });
    }
    if lossless_last {
        let best_lossy = pool.iter().map(|(_, _, d, _)| d.len()).min();
        try_lossless(fmt, px, orig, meta, best_lossy, &mut candidates, &mut pool)?;
    }
    if pool.is_empty()
        && let Some(e) = failure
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
    best_lossy: Option<usize>,
    candidates: &mut Vec<CandidateReport>,
    pool: &mut Pool,
) -> Result<()> {
    // The encode runs inside `codecs::lossless`, so time the whole call.
    let t = std::time::Instant::now();
    let row = |codec, bytes, millis| CandidateReport { codec, probes: vec![], best_q: None, best_bytes: Some(bytes), millis };
    match codecs::lossless(fmt, px, orig, meta, best_lossy)? {
        Lossless::Encoded(data) => {
            candidates.push(row("lossless", data.len(), t.elapsed().as_millis()));
            pool.push(("lossless", None, data, Scores { eff: 100.0, full: 100.0, butteraugli: Some(0.0) }));
        }
        Lossless::Skipped { estimate } => {
            candidates.push(row("lossless (skipped: fast estimate too large)", estimate, 0));
        }
        Lossless::NotApplicable => {}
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
    /// Written (bytes in `data`, whose SHA-256 is `sha256`).
    Optimized { report: Box<FileReport>, data: Vec<u8>, sha256: String },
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

/// What to do with a file before any image work.
pub enum Triage {
    Ignored,
    SkippedByConfig,
    Final(Status),
    Copy { from: String, entry: Entry },
    /// Optimize it with these settings; `data` is its content.
    Process { st: Settings, data: Vec<u8>, sha256: String },
}

/// Consult config and manifest for one file. `overrides` (command-line
/// settings) apply on top of the config; files outside the repository
/// (`in_repo` false) are never ignored by pattern nor looked up; `force`
/// processes files the manifest calls final.
pub fn triage(
    path: &Path,
    key: &str,
    in_repo: bool,
    cfg: &Config,
    manifest: &Manifest,
    overrides: &Overrides,
    force: bool,
) -> Result<Triage> {
    if in_repo && cfg.is_ignored(key) {
        return Ok(Triage::Ignored);
    }
    let mut st = cfg.resolve(key);
    overrides.apply(&mut st);
    if st.skip {
        return Ok(Triage::SkippedByConfig);
    }
    let data = std::fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    let sha256 = manifest::sha256_hex(&data);
    if !force && in_repo {
        match manifest.decide(key, &sha256) {
            Decision::Unchanged(s) => return Ok(Triage::Final(s)),
            Decision::CopyOf(from, entry) => return Ok(Triage::Copy { from, entry }),
            Decision::Process => {}
        }
    }
    Ok(Triage::Process { st, data, sha256 })
}

/// Run the pipeline over `files`. `overrides` (command-line settings) apply
/// on top of the config for each file.
pub fn process(
    files: &[PathBuf],
    root: &Path,
    cfg: &Config,
    manifest: &Manifest,
    overrides: &Overrides,
    force: bool,
) -> Vec<FileResult> {
    files
        .par_iter()
        .map(|f| {
            let rel = manifest::key(root, f).ok();
            let in_repo = rel.is_some();
            let key = rel.unwrap_or_else(|| f.display().to_string());
            let item = (|| -> Result<Item> {
                Ok(match triage(f, &key, in_repo, cfg, manifest, overrides, force)? {
                    Triage::Ignored => Item::Ignored,
                    Triage::SkippedByConfig => Item::SkippedByConfig,
                    Triage::Final(s) => Item::Final(s),
                    Triage::Copy { from, entry } => Item::Copy { from, entry },
                    Triage::Process { st, data, sha256 } => match optimize_one(f, data, &st)? {
                        (report, Some(data)) if report.chosen.is_some() => {
                            let sha256 = manifest::sha256_hex(&data);
                            Item::Optimized { report: Box::new(report), data, sha256 }
                        }
                        (report, _) => Item::Kept { report: Box::new(report), sha256 },
                    },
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
            Item::Optimized { report, data, sha256 } => {
                let c = report.chosen.as_ref().expect("optimized implies chosen");
                manifest.files.insert(
                    r.key.clone(),
                    Entry {
                        codec: Some(c.codec.to_string()),
                        q: c.q,
                        target: Some(report.constraints.target),
                        dpr: Some(report.dpr),
                        score: Some((c.scores.eff * 10.0).round() / 10.0),
                        original_bytes: Some(report.orig_bytes as u64),
                        ..Entry::new(sha256.clone(), data.len() as u64, Status::Optimized)
                    },
                );
            }
            Item::Kept { report, sha256 } => {
                manifest.files.insert(
                    r.key.clone(),
                    Entry {
                        target: Some(report.constraints.target),
                        dpr: Some(report.dpr),
                        ..Entry::new(sha256.clone(), report.orig_bytes as u64, Status::Kept)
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
                Item::Optimized { report, data, .. } => {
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

    /// "N optimized, N kept, N already final, N not processed"
    pub fn counts(&self) -> String {
        format!(
            "{} optimized, {} kept, {} already final, {} not processed",
            self.optimized, self.kept, self.already_final, self.failed
        )
    }

    pub fn saved(&self) -> u64 {
        self.bytes_before.saturating_sub(self.bytes_after)
    }
}
