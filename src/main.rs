mod codecs;
mod crops;
mod manifest;
mod meta;
mod metric;
mod pixels;
mod search;

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use metric::{Reference, Scores};
use pixels::{Format, Pixels, Source};
use rayon::prelude::*;
use search::{Constraints, Probe};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

#[derive(Parser)]
#[command(name = "imgopt", about = "Perceptually-targeted image optimizer (spike)")]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(clap::Args, Clone)]
struct Opts {
    /// SSIMULACRA2 target at effective display scale.
    #[arg(long, default_value_t = 80.0)]
    target: f64,
    /// Minimum full-resolution SSIMULACRA2 (only used when DPR > 1).
    #[arg(long, default_value_t = 60.0)]
    full_res_floor: f64,
    /// Device pixel ratio; default: from @2x/@3x filename suffix, else 1.
    #[arg(long)]
    dpr: Option<f32>,
    /// Also require Butteraugli max-norm ≤ this (at effective scale).
    #[arg(long)]
    butteraugli_max: Option<f64>,
    /// Keep the original unless we save at least this many percent.
    #[arg(long, default_value_t = 5.0)]
    min_savings_pct: f64,
    #[arg(long, default_value_t = 8)]
    max_iters: usize,
    /// libaom speed (0 slowest/best .. 9 fastest).
    #[arg(long, default_value_t = 6)]
    avif_speed: i32,
}

#[derive(clap::Args, Clone)]
struct ManifestArgs {
    /// Manifest path (relative paths are resolved against --root).
    #[arg(long, default_value = manifest::DEFAULT_PATH)]
    manifest: PathBuf,
    /// Repository root; manifest keys are paths relative to it.
    #[arg(long, default_value = ".")]
    root: PathBuf,
}

impl ManifestArgs {
    fn path(&self) -> PathBuf {
        if self.manifest.is_absolute() { self.manifest.clone() } else { self.root.join(&self.manifest) }
    }
}

#[derive(Subcommand)]
enum ManifestCmd {
    /// Record files as final without touching them (use once when adopting
    /// imgopt in a repo whose images were already compressed elsewhere).
    Init {
        paths: Vec<PathBuf>,
        #[command(flatten)]
        m: ManifestArgs,
    },
    /// Remove entries for files that no longer exist.
    Prune {
        #[command(flatten)]
        m: ManifestArgs,
    },
    /// Show what `optimize` would do with each file.
    Status {
        paths: Vec<PathBuf>,
        #[command(flatten)]
        m: ManifestArgs,
    },
}

#[derive(Subcommand)]
enum Cmd {
    /// Score a distorted image against an original.
    Score {
        original: PathBuf,
        distorted: PathBuf,
        #[arg(long, default_value_t = 1.0)]
        dpr: f32,
        #[arg(long)]
        butteraugli: bool,
    },
    /// Optimize files; dry run unless --out-dir is given.
    Optimize {
        /// Files, or directories to scan recursively.
        files: Vec<PathBuf>,
        #[command(flatten)]
        opts: Opts,
        /// Write optimized files here (mirroring file names). Originals are never touched.
        #[arg(long, conflicts_with = "in_place")]
        out_dir: Option<PathBuf>,
        /// Replace files in place and update the manifest.
        #[arg(long)]
        in_place: bool,
        #[command(flatten)]
        m: ManifestArgs,
        /// Process files even if the manifest says they are already final.
        #[arg(long)]
        force: bool,
        #[arg(long)]
        json: bool,
    },
    /// Manage the manifest of already-final files.
    Manifest {
        #[command(subcommand)]
        cmd: ManifestCmd,
    },
    /// Print the metadata imgopt reads from (and would preserve in) each file.
    Meta { files: Vec<PathBuf> },
    /// Export pixel-exact crops (worst region of the guide variant) for visual comparison.
    Crops {
        #[arg(long)]
        original: PathBuf,
        /// LABEL=PATH, repeatable.
        #[arg(long = "variant")]
        variants: Vec<String>,
        /// Variant whose difference from the original picks the crop.
        #[arg(long)]
        guide: String,
        /// Crop size in CSS pixels (image pixels = CSS × DPR).
        #[arg(long, default_value_t = 360)]
        css_width: usize,
        #[arg(long, default_value_t = 240)]
        css_height: usize,
        #[arg(long)]
        dpr: Option<f32>,
        #[arg(long)]
        out: PathBuf,
    },
    /// Run the search over a corpus for several targets and compare with
    /// calibre/image-actions fixed-quality defaults.
    Bench {
        dir: PathBuf,
        #[arg(long, value_delimiter = ',', default_value = "70,75,80,85,90")]
        targets: Vec<f64>,
        #[command(flatten)]
        opts: Opts,
        /// JSONL output, one row per (file, target).
        #[arg(long, default_value = "bench.jsonl")]
        out: PathBuf,
        /// Real third-party outputs to compare against, as NAME=DIR. DIR must
        /// mirror the corpus layout (same relative paths). Repeatable.
        /// Without it, calibre defaults are emulated with our encoders.
        #[arg(long = "baseline")]
        baselines: Vec<String>,
        /// Also run one search per file whose target is the effective score
        /// this baseline achieved (bytes at equal quality).
        #[arg(long)]
        match_baseline: Option<String>,
    },
}

#[derive(serde::Serialize, Clone)]
struct CandidateReport {
    codec: &'static str,
    probes: Vec<Probe>,
    best_q: Option<f32>,
    best_bytes: Option<usize>,
    millis: u128,
}

#[derive(serde::Serialize, Clone)]
struct FileReport {
    path: String,
    format: Format,
    width: usize,
    height: usize,
    dpr: f32,
    constraints: Constraints,
    orig_bytes: usize,
    /// Winner (None → keep original).
    chosen: Option<Chosen>,
    candidates: Vec<CandidateReport>,
    millis: u128,
}

#[derive(serde::Serialize, Clone)]
struct Chosen {
    codec: &'static str,
    q: Option<f32>,
    bytes: usize,
    savings_pct: f64,
    scores: Scores,
}

/// DPR from a density suffix in the file name: `@2x`, `_2x`, `@1.5x`, also
/// when followed by a bundler hash (`name@2x-BWxbY6T8.png`). Last match wins.
fn dpr_from_name(p: &Path) -> f32 {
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

fn optimize_one(path: &Path, opts: &Opts, target: f64) -> Result<(FileReport, Option<Vec<u8>>)> {
    let t0 = std::time::Instant::now();
    let src = Source::load(path)?;
    let (px, fmt, orig, meta) = (&src.pixels, src.format, &src.data, &src.meta);
    if fmt == Format::Gif {
        bail!("GIF is not supported yet");
    }
    if meta.cmyk {
        bail!("CMYK JPEG is not supported (re-encoding to RGB would change its colors)");
    }
    // Only the first frame is decoded, so lossy paths would drop animation.
    // Animated PNG can still be recompressed losslessly; others are skipped.
    if meta.animated && fmt != Format::Png {
        bail!("animated {fmt:?} is not supported yet");
    }
    let dpr = opts.dpr.unwrap_or_else(|| dpr_from_name(path));
    let c = Constraints {
        target,
        full_res_floor: opts.full_res_floor,
        butteraugli_max: opts.butteraugli_max,
    };
    let reference = Reference::new(px, dpr, opts.butteraugli_max.is_some(), meta.icc.as_deref())?;
    let out_meta = meta.for_output();
    let meta = &out_meta;

    let mut candidates = Vec::new();
    // (codec, q, bytes, scores)
    let mut pool: Vec<(&'static str, Option<f32>, Vec<u8>, Scores)> = Vec::new();

    if let Some(r) = codecs::lossless(fmt, px, orig, meta) {
        let data = r?;
        let s = Scores { eff: 100.0, full: 100.0, butteraugli: Some(0.0) };
        candidates.push(CandidateReport {
            codec: "lossless",
            probes: vec![],
            best_q: None,
            best_bytes: Some(data.len()),
            millis: 0,
        });
        pool.push(("lossless", None, data, s));
    }
    let lossy = if meta.animated { vec![] } else { codecs::lossy_for(fmt, px, opts.avif_speed) };
    for codec in lossy {
        let o = search::search(codec.as_ref(), px, meta, &reference, &c, opts.max_iters)?;
        let (best_q, best_bytes) = match &o.best {
            Some((i, d)) => (Some(o.probes[*i].q), Some(d.len())),
            None => (None, None),
        };
        if let Some((i, d)) = o.best {
            pool.push((o.codec, Some(o.probes[i].q), d, o.probes[i].scores));
        }
        candidates.push(CandidateReport { codec: o.codec, probes: o.probes, best_q, best_bytes, millis: o.millis });
    }

    pool.sort_by_key(|(_, _, d, _)| d.len());
    let mut out = None;
    let chosen = pool.into_iter().next().and_then(|(codec, q, data, scores)| {
        let savings_pct = 100.0 * (1.0 - data.len() as f64 / orig.len() as f64);
        (savings_pct >= opts.min_savings_pct).then(|| {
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

fn is_image_path(p: &Path) -> bool {
    matches!(
        p.extension().and_then(|e| e.to_str()).map(|e| e.to_ascii_lowercase()).as_deref(),
        Some("jpg" | "jpeg" | "png" | "webp" | "avif" | "gif")
    )
}

/// Recursively collect image files, skipping hidden directories and node_modules.
fn collect_images(dir: &Path, out: &mut Vec<PathBuf>) -> Result<()> {
    for e in std::fs::read_dir(dir)? {
        let p = e?.path();
        let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if p.is_dir() {
            if !name.starts_with('.') && name != "node_modules" && name != "target" {
                collect_images(&p, out)?;
            }
        } else if is_image_path(&p) {
            out.push(p);
        }
    }
    Ok(())
}

/// Expand arguments: files as given, directories scanned recursively.
fn expand(paths: &[PathBuf]) -> Result<Vec<PathBuf>> {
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

enum Outcome {
    Skipped(String),
    Copy { key: String, from: String },
    Done { key: String, report: Box<FileReport>, data: Option<Vec<u8>> },
}

fn run_optimize(
    files: Vec<PathBuf>,
    opts: &Opts,
    out_dir: Option<PathBuf>,
    in_place: bool,
    m: &ManifestArgs,
    force: bool,
    json: bool,
) -> Result<()> {
    let files = expand(&files)?;
    let mpath = m.path();
    let mut manifest = manifest::Manifest::load(&mpath)?;
    let outcomes: Vec<(PathBuf, Result<Outcome>)> = files
        .par_iter()
        .map(|f| {
            let r = (|| {
                let key = manifest::key(&m.root, f)?;
                let data = std::fs::read(f).with_context(|| format!("reading {}", f.display()))?;
                if !force {
                    match manifest.decide(&key, &manifest::sha256_hex(&data)) {
                        manifest::Decision::Unchanged(st) => {
                            return Ok(Outcome::Skipped(format!("unchanged since {st:?}").to_lowercase()));
                        }
                        manifest::Decision::CopyOf(from) => return Ok(Outcome::Copy { key, from }),
                        manifest::Decision::Process => {}
                    }
                }
                let (report, data) = optimize_one(f, opts, opts.target)?;
                Ok(Outcome::Done { key, report: Box::new(report), data })
            })();
            (f.clone(), r)
        })
        .collect();

    let (mut written, mut kept, mut skipped, mut failed) = (0, 0, 0, 0);
    let (mut before, mut after) = (0u64, 0u64);
    for (f, r) in outcomes {
        match r {
            Err(e) => {
                failed += 1;
                eprintln!("{}: not processed: {e:#}", f.display());
            }
            Ok(Outcome::Skipped(why)) => {
                skipped += 1;
                if !json {
                    println!("{}  {why}", f.display());
                }
            }
            Ok(Outcome::Copy { key, from }) => {
                skipped += 1;
                if !json {
                    println!("{}  same content as {from}", f.display());
                }
                manifest.record_copy(&key, &from);
            }
            Ok(Outcome::Done { key, report, data }) => {
                if json {
                    println!("{}", serde_json::to_string(&report)?);
                } else {
                    print_report(&report);
                }
                before += report.orig_bytes as u64;
                let entry = match (&report.chosen, &data) {
                    (Some(c), Some(d)) => {
                        written += 1;
                        after += d.len() as u64;
                        if in_place {
                            manifest::write_atomic(&f, d)?;
                        } else if let Some(dir) = &out_dir {
                            std::fs::create_dir_all(dir)?;
                            std::fs::write(dir.join(f.file_name().unwrap()), d)?;
                        }
                        manifest::Entry {
                            sha256: manifest::sha256_hex(d),
                            bytes: d.len() as u64,
                            status: manifest::Status::Optimized,
                            codec: Some(c.codec.to_string()),
                            q: c.q,
                            target: Some(report.constraints.target),
                            dpr: Some(report.dpr),
                            score: Some((c.scores.eff * 10.0).round() / 10.0),
                            original_bytes: Some(report.orig_bytes as u64),
                        }
                    }
                    _ => {
                        kept += 1;
                        after += report.orig_bytes as u64;
                        let orig = std::fs::read(&f)?;
                        manifest::Entry {
                            target: Some(report.constraints.target),
                            dpr: Some(report.dpr),
                            status: manifest::Status::Kept,
                            ..manifest::Entry::adopted(&orig)
                        }
                    }
                };
                manifest.files.insert(key, entry);
            }
        }
    }
    if in_place {
        manifest.save(&mpath)?;
    }
    eprintln!(
        "{written} optimized, {kept} kept, {skipped} already final, {failed} not processed; {:.1} KB → {:.1} KB{}",
        before as f64 / 1024.0,
        after as f64 / 1024.0,
        if in_place { format!("; manifest: {}", mpath.display()) } else { " (dry run)".into() }
    );
    Ok(())
}

#[derive(serde::Serialize)]
struct BenchRow {
    target: f64,
    /// Set when `target` was taken from this baseline's score.
    matched: Option<String>,
    report: FileReport,
    baselines: Vec<Baseline>,
}

#[derive(serde::Serialize, Clone)]
struct Baseline {
    name: String,
    bytes: usize,
    scores: Scores,
}

/// Score third-party outputs (or, with no dirs, our emulation of calibre's
/// fixed-quality defaults) against the original.
fn baselines(path: &Path, rel: &Path, dirs: &[(String, PathBuf)], opts: &Opts) -> Result<Vec<Baseline>> {
    let src = Source::load(path)?;
    let (px, fmt) = (&src.pixels, src.format);
    let dpr = opts.dpr.unwrap_or_else(|| dpr_from_name(path));
    let r = Reference::new(px, dpr, opts.butteraugli_max.is_some(), src.meta.icc.as_deref())?;
    let mut out = Vec::new();
    if dirs.is_empty() {
        if let Some((codec, q)) = codecs::calibre_baseline(fmt, px, opts.avif_speed) {
            let (data, scores, _, _) = search::evaluate(codec.as_ref(), px, &src.meta, &r, q, None)?;
            out.push(Baseline { name: format!("emulated-calibre({} q{q})", codec.name()), bytes: data.len(), scores });
        }
    }
    for (name, dir) in dirs {
        let (b, _, data) = Pixels::load(&dir.join(rel))?;
        out.push(Baseline { name: name.clone(), bytes: data.len(), scores: r.score(&b, None)? });
    }
    Ok(out)
}

fn main() -> Result<()> {
    match Cli::parse().cmd {
        Cmd::Score { original, distorted, dpr, butteraugli } => {
            let a = Source::load(&original)?;
            let (b, _, _) = Pixels::load(&distorted)?;
            let s = Reference::new(&a.pixels, dpr, butteraugli, a.meta.icc.as_deref())?.score(&b, None)?;
            println!("{}", serde_json::to_string_pretty(&s)?);
        }
        Cmd::Meta { files } => {
            for f in files {
                let data = std::fs::read(&f)?;
                let Some(fmt) = Format::sniff(&data) else {
                    eprintln!("{}: not an image", f.display());
                    continue;
                };
                let m = meta::extract(&data, fmt)?;
                println!(
                    "{}",
                    serde_json::json!({
                        "file": f.display().to_string(),
                        "format": fmt,
                        "icc_bytes": m.icc.as_ref().map(Vec::len),
                        "icc_srgb_equivalent": m.icc.as_deref().map(metric::icc_is_srgb_equivalent),
                        "orientation": m.orientation,
                        "png_color_chunks": m.png_color_chunks.iter().map(|(t, _)| String::from_utf8_lossy(t).into_owned()).collect::<Vec<_>>(),
                        "animated": m.animated,
                        "cmyk": m.cmyk,
                    })
                );
            }
        }
        Cmd::Crops { original, variants, guide, css_width, css_height, dpr, out } => {
            let vs: Vec<(String, PathBuf)> = variants
                .iter()
                .map(|s| match s.split_once('=') {
                    Some((l, p)) => Ok((l.to_string(), PathBuf::from(p))),
                    None => bail!("--variant expects LABEL=PATH"),
                })
                .collect::<Result<_>>()?;
            let dpr = dpr.unwrap_or_else(|| dpr_from_name(&original));
            crops::run(&original, &vs, &guide, css_width, css_height, dpr, &out)?;
        }
        Cmd::Optimize { files, opts, out_dir, in_place, m, force, json } => {
            run_optimize(files, &opts, out_dir, in_place, &m, force, json)?;
        }
        Cmd::Manifest { cmd } => match cmd {
            ManifestCmd::Init { paths, m } => {
                let mut man = manifest::Manifest::load(&m.path())?;
                let (mut added, mut present) = (0, 0);
                for f in expand(&paths)? {
                    let key = manifest::key(&m.root, &f)?;
                    if man.files.contains_key(&key) {
                        present += 1;
                        continue;
                    }
                    man.files.insert(key, manifest::Entry::adopted(&std::fs::read(&f)?));
                    added += 1;
                }
                man.save(&m.path())?;
                eprintln!("adopted {added} files ({present} already recorded); manifest: {}", m.path().display());
            }
            ManifestCmd::Prune { m } => {
                let mut man = manifest::Manifest::load(&m.path())?;
                let gone = man.prune(&m.root);
                for k in &gone {
                    println!("removed {k}");
                }
                man.save(&m.path())?;
                eprintln!("{} entries removed", gone.len());
            }
            ManifestCmd::Status { paths, m } => {
                let man = manifest::Manifest::load(&m.path())?;
                for f in expand(&paths)? {
                    let key = manifest::key(&m.root, &f)?;
                    let d = man.decide(&key, &manifest::sha256_hex(&std::fs::read(&f)?));
                    let s = match d {
                        manifest::Decision::Unchanged(st) => format!("final ({st:?})").to_lowercase(),
                        manifest::Decision::CopyOf(from) => format!("final (copy of {from})"),
                        manifest::Decision::Process => "will be optimized".into(),
                    };
                    println!("{key}  {s}");
                }
            }
        },
        Cmd::Bench { dir, targets, opts, out, baselines: bl, match_baseline } => {
            let dirs: Vec<(String, PathBuf)> = bl
                .iter()
                .map(|s| match s.split_once('=') {
                    Some((n, d)) => Ok((n.to_string(), PathBuf::from(d))),
                    None => bail!("--baseline expects NAME=DIR, got {s}"),
                })
                .collect::<Result<_>>()?;
            let mut files = Vec::new();
            collect_images(&dir, &mut files)?;
            files.sort();
            let total = files.len();
            let done = AtomicUsize::new(0);
            let rows: Vec<BenchRow> = files
                .par_iter()
                .flat_map_iter(|f| {
                    let rel = f.strip_prefix(&dir).unwrap_or(f);
                    let base = baselines(f, rel, &dirs, &opts).unwrap_or_else(|e| {
                        eprintln!("{}: baseline failed: {e:#}", f.display());
                        vec![]
                    });
                    let mut jobs: Vec<(f64, Option<String>)> = targets.iter().map(|&t| (t, None)).collect();
                    if let Some(m) = &match_baseline
                        && let Some(b) = base.iter().find(|b| &b.name == m)
                    {
                        jobs.push((b.scores.eff.clamp(30.0, 99.0), Some(m.clone())));
                    }
                    let rows: Vec<BenchRow> = jobs
                        .into_iter()
                        .filter_map(|(t, matched)| match optimize_one(f, &opts, t) {
                            Ok((report, _)) => Some(BenchRow { target: t, matched, report, baselines: base.clone() }),
                            Err(e) => {
                                eprintln!("{}: {e:#}", f.display());
                                None
                            }
                        })
                        .collect();
                    let n = done.fetch_add(1, Ordering::Relaxed) + 1;
                    eprintln!("[{n}/{total}] {}", f.display());
                    rows
                })
                .collect();
            let mut w = std::io::BufWriter::new(std::fs::File::create(&out)?);
            for r in &rows {
                use std::io::Write;
                writeln!(w, "{}", serde_json::to_string(r)?)?;
            }
            eprintln!("wrote {} rows to {}", rows.len(), out.display());
        }
    }
    Ok(())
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

fn print_report(r: &FileReport) {
    let kb = |b: usize| b as f64 / 1024.0;
    match &r.chosen {
        Some(c) => println!(
            "{}  {:.1}KB → {:.1}KB (−{:.1}%)  {} q={}  ssim2 eff={:.1} full={:.1}{}  dpr={}  {}ms",
            r.path,
            kb(r.orig_bytes),
            kb(c.bytes),
            c.savings_pct,
            c.codec,
            c.q.map_or("-".into(), |q| format!("{q}")),
            c.scores.eff,
            c.scores.full,
            c.scores.butteraugli.map_or(String::new(), |b| format!(" ba={b:.2}")),
            r.dpr,
            r.millis
        ),
        None => println!("{}  {:.1}KB  kept original  {}ms", r.path, kb(r.orig_bytes), r.millis),
    }
}
