mod action;
mod cdn;
mod codecs;
mod config;
mod crops;
mod github;
mod manifest;
mod meta;
mod metric;
mod pixels;
mod report;
mod run;
mod search;
mod ssim2;

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use metric::{Reference, Scores};
use pixels::{Format, Source};
use rayon::prelude::*;
use config::{Config, Overrides, Settings, dpr_from_name};
use run::{FileReport, Item, collect_images, expand, optimize_one};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

#[derive(Parser)]
#[command(name = "imgopt", version, about = "Perceptually-targeted image optimizer")]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(clap::Args, Clone)]
/// Command-line overrides; anything unset comes from the config file
/// (then built-in defaults: target 80, floor 60, min savings 5% / 1 KB).
struct Opts {
    /// SSIMULACRA2 target at effective display scale.
    #[arg(long, value_parser = target_arg)]
    target: Option<f64>,
    /// Minimum full-resolution SSIMULACRA2 (only used when DPR > 1).
    #[arg(long, value_parser = |s: &str| ranged(s, config::FLOOR_RANGE))]
    full_res_floor: Option<f64>,
    /// Device pixel ratio; default: from @2x/_2x filename suffix, else 1.
    #[arg(long, value_parser = |s: &str| ranged(s, config::DPR_RANGE))]
    dpr: Option<f32>,
    /// Also require Butteraugli max-norm ≤ this (at effective scale).
    #[arg(long)]
    butteraugli_max: Option<f64>,
    /// Keep the original unless we save at least this many percent.
    #[arg(long, allow_negative_numbers = true)]
    min_savings_pct: Option<f64>,
    /// ... and at least this many bytes.
    #[arg(long)]
    min_savings_bytes: Option<u64>,
    #[arg(long, value_parser = |s: &str| ranged(s, config::MAX_ITERS_RANGE))]
    max_iters: Option<usize>,
    /// libaom speed (0 slowest/best .. 10 fastest).
    #[arg(long, value_parser = |s: &str| ranged(s, config::AVIF_SPEED_RANGE))]
    avif_speed: Option<i32>,
    /// Only lossless recompression (e.g. for files a CDN re-encodes anyway).
    #[arg(long)]
    lossless_only: bool,
}

impl Opts {
    /// The flags as config overrides, checked against the config file's
    /// ranges (a typo would otherwise be recorded in the manifest as a final
    /// decision). One exception: `--min-savings-pct` may be negative (accept
    /// results up to that much larger than the original, for experiments),
    /// which the config file doesn't allow.
    fn overrides(&self) -> Result<Overrides> {
        let mut o = Overrides {
            target: self.target,
            full_res_floor: self.full_res_floor,
            dpr: self.dpr.map(config::Dpr::Number),
            butteraugli_max: self.butteraugli_max,
            min_savings: self.min_savings_bytes.map(|b| config::MinSavings { percent: None, bytes: Some(b) }),
            avif: self.avif_speed.map(|s| config::AvifOpts { speed: Some(s) }),
            lossless_only: self.lossless_only.then_some(true),
            max_iters: self.max_iters,
            ..Default::default()
        };
        o.validate("command line")?;
        if let Some(p) = self.min_savings_pct {
            o.min_savings.get_or_insert_with(Default::default).percent = Some(p);
        }
        Ok(o)
    }

    /// Settings without a config file (bench, crops).
    fn settings(&self) -> Result<Settings> {
        let mut s = Settings::default();
        self.overrides()?.apply(&mut s);
        Ok(s)
    }
}

#[derive(clap::Args, Clone)]
struct ManifestArgs {
    /// Manifest path, relative to --root [default: from config, else .image-optimizer.lock.json].
    #[arg(long)]
    manifest: Option<PathBuf>,
    /// Config file, relative to --root [default: .github/image-optimizer.yml if present].
    #[arg(long)]
    config: Option<PathBuf>,
    /// Repository root; manifest keys and config patterns are paths relative to it.
    #[arg(long, default_value = ".")]
    root: PathBuf,
}

impl ManifestArgs {
    fn config(&self) -> Result<Config> {
        Config::load_in(&self.root, self.config.as_deref())
    }

    fn path_with(&self, cfg: &Config) -> PathBuf {
        cfg.manifest_path(&self.root, self.manifest.as_deref())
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
        /// Write the result here, mirroring paths: optimized files, and a copy of every
        /// other input as it is, so the directory is what the repository would hold
        /// afterwards. Originals are never touched.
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
    /// Per-asset `quality` for an image CDN that re-encodes on the fly
    /// (Shopify/Oxygen), simulated locally. Prints JSON lines; with --map,
    /// also writes a { "file-name.ext": quality } map for the app.
    CdnQuality {
        /// Files, or directories to scan recursively.
        files: Vec<PathBuf>,
        #[command(flatten)]
        m: ManifestArgs,
        /// Score at this fixed quality instead of searching (validation).
        #[arg(long, conflicts_with = "at_map")]
        at: Option<f32>,
        /// Score each file at the quality a previously written --map gives it.
        #[arg(long)]
        at_map: Option<PathBuf>,
        /// Override cdn.target from the config.
        #[arg(long, value_parser = target_arg)]
        target: Option<f64>,
        #[arg(long)]
        map: Option<PathBuf>,
        /// Score against the file at the same relative path under this
        /// directory (e.g. originals) instead of the committed file itself.
        #[arg(long)]
        reference_root: Option<PathBuf>,
    },
    /// GitHub Action entry point (reads INPUT_* and GITHUB_* variables).
    Action,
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
        #[arg(long = "variant", value_parser = pair_arg)]
        variants: Vec<(String, PathBuf)>,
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
        #[arg(long = "baseline", value_parser = pair_arg)]
        baselines: Vec<(String, PathBuf)>,
        /// Also run one search per file whose target is the effective score
        /// this baseline achieved (bytes at equal quality).
        #[arg(long)]
        match_baseline: Option<String>,
    },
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
    let overrides = opts.overrides()?;
    let files = expand(&files)?;
    let cfg = m.config()?;
    let mpath = m.path_with(&cfg);
    let manifest = manifest::Manifest::load(&mpath)?;
    let results = run::process(&files, &m.root, &cfg, &manifest, &overrides, force);

    // Write everything and save the manifest before printing: a failed write
    // or a closed stdout (`| head` makes println! panic) must not leave
    // replaced files unrecorded, or the next run would recompress them.
    let mut write_error = None;
    for r in &results {
        let data = match &r.item {
            Item::Optimized { data, .. } => Some(data),
            _ if in_place => continue,
            // Everything else stays as it is: copy it, so a file kept now is
            // never left behind as an earlier run's output.
            _ => None,
        };
        let written = if in_place {
            manifest::write_atomic(&r.path, data.expect("optimized"))
        } else if let Some(dir) = &out_dir {
            // Mirror the path relative to --root (files outside it: name only).
            let rel = if r.in_repo { Some(PathBuf::from(&r.key)) } else { r.path.file_name().map(PathBuf::from) };
            match rel {
                Some(rel) => {
                    let dst = dir.join(rel);
                    dst.parent()
                        .map_or(Ok(()), std::fs::create_dir_all)
                        .and_then(|_| match data {
                            Some(d) => std::fs::write(&dst, d),
                            None => std::fs::copy(&r.path, &dst).map(|_| ()),
                        })
                        .with_context(|| format!("writing {}", dst.display()))
                }
                None => Err(anyhow::anyhow!("no file name")),
            }
        } else {
            Ok(())
        };
        if let Err(e) = written {
            eprintln!("{}: {e:#}", r.path.display());
            write_error.get_or_insert(e);
        }
    }
    if in_place {
        // Record into the manifest as it is now on disk: another run (e.g. a
        // parallel pre-commit hook) may have saved its own entries meanwhile.
        let mut current = manifest::Manifest::load(&mpath)?;
        run::record(&mut current, &results);
        current.save(&mpath)?;
    }

    for r in &results {
        let f = r.path.display();
        match &r.item {
            Item::Ignored => {}
            Item::Failed(e) => eprintln!("{f}: not processed: {e}"),
            Item::SkippedByConfig if !json => println!("{f}  skipped by config"),
            Item::TooSmall(why) if !json => println!("{f}  {why}"),
            Item::Final(st) if !json => println!("{f}  unchanged since {}", format!("{st:?}").to_lowercase()),
            Item::Copy { from, .. } if !json => println!("{f}  same content as {from}"),
            Item::SkippedByConfig | Item::TooSmall(_) | Item::Final(_) | Item::Copy { .. } => {}
            Item::Optimized { report, .. } | Item::Kept { report, .. } => {
                if json {
                    println!("{}", serde_json::to_string(report)?);
                } else {
                    print_report(report);
                }
            }
        }
    }
    let outside = results.iter().filter(|r| !r.in_repo).count();
    if in_place && outside > 0 {
        eprintln!("note: {outside} file(s) outside --root {} are not recorded in the manifest", m.root.display());
    }
    let t = run::Totals::of(&results);
    let extra = |n: usize, what: &str| if n > 0 { format!(", {n} {what}") } else { String::new() };
    eprintln!(
        "{}{}{}; {:.1} KB → {:.1} KB{}",
        t.counts(),
        extra(t.skipped, "skipped"),
        extra(t.ignored, "ignored"),
        t.bytes_before as f64 / 1024.0,
        t.bytes_after as f64 / 1024.0,
        match (&out_dir, in_place) {
            (_, true) => format!("; manifest: {}", mpath.display()),
            (Some(d), false) => format!("; written to {}", d.display()),
            (None, false) => " (dry run)".into(),
        }
    );
    match write_error {
        Some(e) => Err(e.context("some optimized files could not be written")),
        None => Ok(()),
    }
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
fn baselines(path: &Path, rel: &Path, dirs: &[(String, PathBuf)], st: &Settings) -> Result<Vec<Baseline>> {
    let src = Source::load(path)?;
    let (px, fmt) = (&src.pixels, src.format);
    let r = Reference::for_source(&src, st.dpr_for(path), st.butteraugli_max.is_some())?;
    let mut out = Vec::new();
    if dirs.is_empty() {
        if let Some((codec, q)) = codecs::calibre_baseline(fmt, px, st.avif_speed) {
            let (data, scores, _, _) = search::evaluate(codec.as_ref(), px, &src.meta, &r, q, None)?;
            out.push(Baseline { name: format!("emulated-calibre({} q{q})", codec.name()), bytes: data.len(), scores });
        }
    }
    for (name, dir) in dirs {
        let b = Source::load(&dir.join(rel))?;
        let scores = r.score_foreign(&b.pixels, b.meta.icc.as_deref(), None)?;
        out.push(Baseline { name: name.clone(), bytes: b.data.len(), scores });
    }
    Ok(out)
}

fn main() -> Result<()> {
    match Cli::parse().cmd {
        Cmd::Score { original, distorted, dpr, butteraugli } => {
            let a = Source::load(&original)?;
            let b = Source::load(&distorted)?;
            let r = Reference::for_source(&a, dpr, butteraugli)?;
            let s = r.score_foreign(&b.pixels, b.meta.icc.as_deref(), None)?;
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
                        "cicp": m.cicp,
                        "gain_map": m.gain_map,
                    })
                );
            }
        }
        Cmd::Crops { original, variants, guide, css_width, css_height, dpr, out } => {
            let dpr = dpr.unwrap_or_else(|| dpr_from_name(&original));
            crops::run(&original, &variants, &guide, css_width, css_height, dpr, &out)?;
        }
        Cmd::Action => action::run()?,
        Cmd::CdnQuality { files, m, at, at_map, target, map, reference_root } => {
            let cfg = m.config()?;
            let fixed: Option<std::collections::BTreeMap<String, u32>> = match &at_map {
                Some(p) => Some(serde_json::from_str(&std::fs::read_to_string(p)?)?),
                None => None,
            };
            let files = expand(&files)?;
            let results: Vec<_> = files
                .par_iter()
                .map(|f| {
                    let key = manifest::key(&m.root, f).unwrap_or_else(|_| f.display().to_string());
                    if cfg.is_ignored(&key) {
                        return None;
                    }
                    let mut st = cfg.resolve(&key);
                    if let Some(t) = target {
                        st.cdn_target = t;
                    }
                    let reference = reference_root.as_ref().map(|r| r.join(&key));
                    let name = key.rsplit('/').next().unwrap_or(&key).to_string();
                    let q = match &fixed {
                        Some(m) => Some(m.get(&name).copied().unwrap_or(86) as f32),
                        None => at,
                    };
                    let r = cdn::quality_for(&key, f, &st, q, reference.as_deref());
                    Some((key, name, r))
                })
                .collect();
            let mut out = std::collections::BTreeMap::<String, u32>::new();
            for (key, name, r) in results.into_iter().flatten() {
                match r {
                    Ok(q) => {
                        println!("{}", serde_json::to_string(&q)?);
                        let v = q.quality.unwrap_or(MAX_CDN_QUALITY);
                        // Same file name in several places: keep the higher quality.
                        let e = out.entry(name).or_insert(v);
                        *e = (*e).max(v);
                    }
                    Err(e) if e.downcast_ref::<pixels::TooSmall>().is_some() => {}
                    Err(e) => eprintln!("{key}: {e:#}"),
                }
            }
            if let Some(p) = map {
                manifest::write_atomic(&p, format!("{}\n", serde_json::to_string_pretty(&out)?).as_bytes())?;
                eprintln!("wrote {} entries to {}", out.len(), p.display());
            }
        }
        Cmd::Optimize { files, opts, out_dir, in_place, m, force, json } => {
            if files.is_empty() {
                bail!("no files or directories given");
            }
            run_optimize(files, &opts, out_dir, in_place, &m, force, json)?;
        }
        Cmd::Manifest { cmd } => match cmd {
            ManifestCmd::Init { paths, m } => {
                let cfg = m.config()?;
                let mpath = m.path_with(&cfg);
                let mut man = manifest::Manifest::load(&mpath)?;
                let (mut added, mut present) = (0, 0);
                for f in expand(&paths)? {
                    let key = manifest::key(&m.root, &f)?;
                    if cfg.is_ignored(&key) {
                        continue;
                    }
                    if man.files.contains_key(&key) {
                        present += 1;
                        continue;
                    }
                    man.files.insert(key, manifest::Entry::adopted(&std::fs::read(&f)?));
                    added += 1;
                }
                man.save(&mpath)?;
                eprintln!("adopted {added} files ({present} already recorded); manifest: {}", mpath.display());
            }
            ManifestCmd::Prune { m } => {
                let mpath = m.path_with(&m.config()?);
                let mut man = manifest::Manifest::load(&mpath)?;
                let gone = man.prune(&m.root);
                for k in &gone {
                    println!("removed {k}");
                }
                man.save(&mpath)?;
                eprintln!("{} entries removed", gone.len());
            }
            ManifestCmd::Status { paths, m } => {
                let cfg = m.config()?;
                let man = manifest::Manifest::load(&m.path_with(&cfg))?;
                for f in expand(&paths)? {
                    let key = manifest::key(&m.root, &f)?;
                    let s = match run::triage(&f, &key, true, &cfg, &man, &Overrides::default(), false)? {
                        run::Triage::Ignored => "ignored by config".into(),
                        run::Triage::SkippedByConfig => "skipped by config".into(),
                        run::Triage::Final(st) => format!("final ({st:?})").to_lowercase(),
                        run::Triage::Copy { from, .. } => format!("final (copy of {from})"),
                        run::Triage::Process { .. } => "will be optimized".into(),
                    };
                    println!("{key}  {s}");
                }
            }
        },
        Cmd::Bench { dir, targets, opts, out, baselines: dirs, match_baseline } => {
            let st = opts.settings()?;
            let mut files = Vec::new();
            collect_images(&dir, &mut files)?;
            files.sort();
            let total = files.len();
            let done = AtomicUsize::new(0);
            let rows: Vec<BenchRow> = files
                .par_iter()
                .flat_map_iter(|f| {
                    let rel = f.strip_prefix(&dir).unwrap_or(f);
                    let base = baselines(f, rel, &dirs, &st).unwrap_or_else(|e| {
                        eprintln!("{}: baseline failed: {e:#}", f.display());
                        vec![]
                    });
                    let mut jobs: Vec<(f64, Option<String>)> = targets.iter().map(|&t| (t, None)).collect();
                    if let Some(m) = &match_baseline
                        && let Some(b) = base.iter().find(|b| &b.name == m)
                    {
                        jobs.push((b.scores.eff.clamp(30.0, 99.0), Some(m.clone())));
                    }
                    let data = std::fs::read(f).with_context(|| format!("reading {}", f.display()));
                    let rows: Vec<BenchRow> = jobs
                        .into_iter()
                        .filter_map(|(t, matched)| {
                            let st = Settings { target: t, ..st.clone() };
                            let r = match &data {
                                Ok(d) => optimize_one(f, d.clone(), &st),
                                Err(e) => Err(anyhow::anyhow!("{e:#}")),
                            };
                            match r {
                                Ok((report, _)) => Some(BenchRow { target: t, matched, report, baselines: base.clone() }),
                                Err(e) => {
                                    eprintln!("{}: {e:#}", f.display());
                                    None
                                }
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

fn target_arg(s: &str) -> std::result::Result<f64, String> {
    config::parse_target(s).map_err(|e| e.to_string())
}

/// Clap parser for a value in one of the config file's ranges.
fn ranged<T>(s: &str, r: std::ops::RangeInclusive<T>) -> std::result::Result<T, String>
where
    T: std::str::FromStr + PartialOrd + std::fmt::Display,
{
    match s.trim().parse::<T>() {
        Ok(v) if r.contains(&v) => Ok(v),
        _ => Err(format!("must be a number between {} and {}", r.start(), r.end())),
    }
}

/// Clap parser for NAME=PATH.
fn pair_arg(s: &str) -> std::result::Result<(String, PathBuf), String> {
    match s.split_once('=') {
        Some((n, p)) => Ok((n.to_string(), PathBuf::from(p))),
        None => Err(format!("expected NAME=PATH, got {s}")),
    }
}

/// Quality recorded for assets that can't reach the target at any setting.
const MAX_CDN_QUALITY: u32 = 95;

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
