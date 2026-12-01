//! `.github/image-optimizer.yml`: defaults plus per-path rules.
//!
//! ```yaml
//! target: 80              # SSIMULACRA2 at display size
//! fullResFloor: 60        # full-resolution minimum for @2x/@3x assets
//! minSavings: { percent: 5, bytes: 1024 }
//! png: { lossy: true }    # palette quantization when it passes
//! ignore: ["**/fixtures/**"]
//! rules:                  # every matching rule applies, later ones win
//!   - paths: ["src/**/hero/**"]
//!     target: 75
//!   - paths: ["shopify-files/**"]   # resized and re-encoded by a CDN
//!     losslessOnly: true
//! ```
//!
//! Precedence: built-in defaults < top-level settings < matching rules (in
//! order) < command-line flags.

use anyhow::{Context, Result, bail};
use globset::{GlobSet, GlobSetBuilder};
use serde::Deserialize;
use std::ops::RangeInclusive;
use std::path::{Path, PathBuf};

pub const DEFAULT_PATH: &str = ".github/image-optimizer.yml";

/// Accepted values, wherever a setting comes from (config file, command
/// line, action inputs).
pub const TARGET_RANGE: RangeInclusive<f64> = 30.0..=100.0;
pub const FLOOR_RANGE: RangeInclusive<f64> = 0.0..=100.0;
pub const BUTTERAUGLI_RANGE: RangeInclusive<f64> = 0.1..=20.0;
pub const DPR_RANGE: RangeInclusive<f32> = 1.0..=4.0;
/// Config file only: the command line also accepts negative values.
pub const MIN_SAVINGS_PCT_RANGE: RangeInclusive<f64> = 0.0..=99.0;
pub const AVIF_SPEED_RANGE: RangeInclusive<i32> = 0..=10;
pub const MAX_ITERS_RANGE: RangeInclusive<usize> = 1..=100;

/// Parse a target given on the command line or as an action input.
pub fn parse_target(s: &str) -> Result<f64> {
    let v: f64 = s.trim().parse().with_context(|| format!("target is not a number: {s:?}"))?;
    if !TARGET_RANGE.contains(&v) {
        bail!("target must be between {} and {}, got {s}", TARGET_RANGE.start(), TARGET_RANGE.end());
    }
    Ok(v)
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
            && DPR_RANGE.contains(&v)
        {
            found = v;
        }
    }
    found
}

/// Fully resolved settings for one file.
#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub struct Settings {
    pub target: f64,
    pub full_res_floor: f64,
    /// None = from the file name (`@2x`, `_2x`), else 1.
    pub dpr: Option<f32>,
    pub butteraugli_max: Option<f64>,
    pub min_savings_pct: f64,
    pub min_savings_bytes: u64,
    pub max_iters: usize,
    pub avif_speed: i32,
    pub png_lossy: bool,
    pub lossless_only: bool,
    pub skip: bool,
    /// Delivered-quality target for CDN `quality` maps (vs the committed file).
    pub cdn_target: f64,
    /// DPR the CDN output is viewed at; None = from the file name.
    pub cdn_dpr: Option<f32>,
}

impl Settings {
    /// DPR the file is viewed at: the configured one, else from its name.
    pub fn dpr_for(&self, path: &Path) -> f32 {
        self.dpr.unwrap_or_else(|| dpr_from_name(path))
    }

    /// DPR the CDN's output is viewed at.
    pub fn cdn_dpr_for(&self, path: &Path) -> f32 {
        self.cdn_dpr.unwrap_or_else(|| dpr_from_name(path))
    }
}

impl Default for Settings {
    fn default() -> Settings {
        Settings {
            target: 80.0,
            full_res_floor: 60.0,
            dpr: None,
            butteraugli_max: None,
            min_savings_pct: 5.0,
            min_savings_bytes: 1024,
            max_iters: 8,
            avif_speed: 6,
            png_lossy: true,
            lossless_only: false,
            skip: false,
            cdn_target: 80.0,
            cdn_dpr: None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Deserialize)]
#[serde(untagged)]
pub enum Dpr {
    Number(f32),
    Auto(AutoWord),
}

#[derive(Clone, Copy, Debug, PartialEq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AutoWord {
    Auto,
}

impl Dpr {
    fn check(self, at: &str, name: &str) -> Result<()> {
        if let Dpr::Number(d) = self
            && !DPR_RANGE.contains(&d)
        {
            bail!("{at}: {name} must be between {} and {} (or \"auto\"), got {d}", DPR_RANGE.start(), DPR_RANGE.end());
        }
        Ok(())
    }

    /// The fixed DPR, or None for "from the file name".
    fn resolve(self) -> Option<f32> {
        match self {
            Dpr::Number(d) => Some(d),
            Dpr::Auto(_) => None,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MinSavings {
    pub percent: Option<f64>,
    pub bytes: Option<u64>,
}

#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PngOpts {
    pub lossy: Option<bool>,
}

#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CdnOpts {
    pub target: Option<f64>,
    pub dpr: Option<Dpr>,
}

#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AvifOpts {
    pub speed: Option<i32>,
}

/// Settings that can appear at top level and in rules.
#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Overrides {
    pub target: Option<f64>,
    pub full_res_floor: Option<f64>,
    pub dpr: Option<Dpr>,
    pub butteraugli_max: Option<f64>,
    pub min_savings: Option<MinSavings>,
    pub png: Option<PngOpts>,
    pub avif: Option<AvifOpts>,
    pub lossless_only: Option<bool>,
    pub skip: Option<bool>,
    pub cdn: Option<CdnOpts>,
    /// Command line only (`--max-iters`); not a config key.
    #[serde(skip)]
    pub max_iters: Option<usize>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawRule {
    paths: Vec<String>,
    #[serde(flatten)]
    set: Overrides,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct RawConfig {
    #[serde(flatten)]
    top: Overrides,
    #[serde(default)]
    ignore: Vec<String>,
    manifest: Option<String>,
    #[serde(default)]
    rules: Vec<RawRule>,
}

struct Rule {
    globs: GlobSet,
    set: Overrides,
}

pub struct Config {
    top: Overrides,
    ignore: GlobSet,
    rules: Vec<Rule>,
    manifest: Option<String>,
}

fn globset(patterns: &[String], what: &str) -> Result<GlobSet> {
    let mut b = GlobSetBuilder::new();
    for p in patterns {
        // `literal_separator`: `*` stays within one path segment, `**` crosses them.
        let g = globset::GlobBuilder::new(p)
            .literal_separator(true)
            .build()
            .with_context(|| format!("{what}: invalid pattern {p:?}"))?;
        b.add(g);
    }
    Ok(b.build()?)
}

fn check_range<T: PartialOrd + std::fmt::Display>(at: &str, name: &str, v: Option<T>, r: &RangeInclusive<T>) -> Result<()> {
    if let Some(v) = v
        && !r.contains(&v)
    {
        bail!("{at}: {name} must be between {} and {}, got {v}", r.start(), r.end());
    }
    Ok(())
}

impl Overrides {
    /// Check value ranges; `at` names the source in error messages.
    pub fn validate(&self, at: &str) -> Result<()> {
        check_range(at, "target", self.target, &TARGET_RANGE)?;
        check_range(at, "fullResFloor", self.full_res_floor, &FLOOR_RANGE)?;
        check_range(at, "butteraugliMax", self.butteraugli_max, &BUTTERAUGLI_RANGE)?;
        if let Some(d) = self.dpr {
            d.check(at, "dpr")?;
        }
        if let Some(m) = &self.min_savings {
            check_range(at, "minSavings.percent", m.percent, &MIN_SAVINGS_PCT_RANGE)?;
        }
        check_range(at, "avif.speed", self.avif.as_ref().and_then(|a| a.speed), &AVIF_SPEED_RANGE)?;
        check_range(at, "maxIters", self.max_iters, &MAX_ITERS_RANGE)?;
        if let Some(c) = &self.cdn {
            check_range(at, "cdn.target", c.target, &TARGET_RANGE)?;
            if let Some(d) = c.dpr {
                d.check(at, "cdn.dpr")?;
            }
        }
        Ok(())
    }

    /// Apply the settings that are set on top of `s`.
    pub fn apply(&self, s: &mut Settings) {
        if let Some(v) = self.target {
            s.target = v;
        }
        if let Some(v) = self.full_res_floor {
            s.full_res_floor = v;
        }
        if let Some(d) = self.dpr {
            s.dpr = d.resolve();
        }
        if let Some(v) = self.butteraugli_max {
            s.butteraugli_max = Some(v);
        }
        if let Some(m) = &self.min_savings {
            if let Some(p) = m.percent {
                s.min_savings_pct = p;
            }
            if let Some(b) = m.bytes {
                s.min_savings_bytes = b;
            }
        }
        if let Some(v) = self.png.as_ref().and_then(|p| p.lossy) {
            s.png_lossy = v;
        }
        if let Some(v) = self.avif.as_ref().and_then(|a| a.speed) {
            s.avif_speed = v;
        }
        if let Some(v) = self.lossless_only {
            s.lossless_only = v;
        }
        if let Some(v) = self.skip {
            s.skip = v;
        }
        if let Some(v) = self.max_iters {
            s.max_iters = v;
        }
        if let Some(c) = &self.cdn {
            if let Some(t) = c.target {
                s.cdn_target = t;
            }
            if let Some(d) = c.dpr {
                s.cdn_dpr = d.resolve();
            }
        }
    }
}

impl Config {
    pub fn empty() -> Config {
        Config { top: Overrides::default(), ignore: GlobSet::empty(), rules: vec![], manifest: None }
    }

    pub fn parse(text: &str, origin: &str) -> Result<Config> {
        let raw: RawConfig = if text.trim().is_empty() {
            RawConfig::default()
        } else {
            serde_yaml_ng::from_str(text).with_context(|| format!("{origin}: invalid configuration"))?
        };
        raw.top.validate(origin)?;
        let mut rules = Vec::new();
        for (i, r) in raw.rules.into_iter().enumerate() {
            let at = format!("{origin}: rules[{i}]");
            if r.paths.is_empty() {
                bail!("{at}: `paths` must list at least one pattern");
            }
            r.set.validate(&at)?;
            rules.push(Rule { globs: globset(&r.paths, &at)?, set: r.set });
        }
        Ok(Config {
            top: raw.top,
            ignore: globset(&raw.ignore, &format!("{origin}: ignore"))?,
            rules,
            manifest: raw.manifest,
        })
    }

    /// Load `path`; a missing file at the default location means "no config".
    pub fn load(path: &Path, required: bool) -> Result<Config> {
        match std::fs::read_to_string(path) {
            Ok(t) => Config::parse(&t, &path.display().to_string()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound && !required => Ok(Config::empty()),
            Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
        }
    }

    /// The config for a repository: `explicit` (relative to `root`) must
    /// exist; without it the default location is optional.
    pub fn load_in(root: &Path, explicit: Option<&Path>) -> Result<Config> {
        match explicit {
            Some(p) => Config::load(&root.join(p), true),
            None => Config::load(&root.join(DEFAULT_PATH), false),
        }
    }

    /// Repository-relative manifest path: from the config, else the default.
    pub fn manifest_rel(&self) -> &str {
        self.manifest.as_deref().unwrap_or(crate::manifest::DEFAULT_PATH)
    }

    /// Manifest location: `explicit` (relative to `root`), else `manifest_rel`.
    pub fn manifest_path(&self, root: &Path, explicit: Option<&Path>) -> PathBuf {
        root.join(explicit.unwrap_or(Path::new(self.manifest_rel())))
    }

    pub fn is_ignored(&self, key: &str) -> bool {
        self.ignore.is_match(key)
    }

    /// Settings for a repo-relative path: defaults, top level, matching rules.
    pub fn resolve(&self, key: &str) -> Settings {
        let mut s = Settings::default();
        self.top.apply(&mut s);
        for r in &self.rules {
            if r.globs.is_match(key) {
                r.set.apply(&mut s);
            }
        }
        s
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"
target: 80
minSavings: { percent: 3, bytes: 2048 }
ignore: ["**/fixtures/**", "legacy/*.png"]
rules:
  - paths: ["src/**/hero/**"]
    target: 75
  - paths: ["shopify-files/**"]
    losslessOnly: true
    dpr: 1
  - paths: ["src/**/hero/special.jpg"]
    target: 85
    png: { lossy: false }
  - paths: ["**/*.gif"]
    skip: true
"#;

    #[test]
    fn rules_apply_in_order_later_wins() {
        let c = Config::parse(SAMPLE, "test").unwrap();
        let plain = c.resolve("src/components/a.jpg");
        assert_eq!((plain.target, plain.min_savings_pct, plain.min_savings_bytes), (80.0, 3.0, 2048));
        assert_eq!(c.resolve("src/home/hero/a.jpg").target, 75.0);
        let special = c.resolve("src/home/hero/special.jpg");
        assert_eq!((special.target, special.png_lossy), (85.0, false));
        let cdn = c.resolve("shopify-files/products/x@2x.png");
        assert!(cdn.lossless_only);
        assert_eq!(cdn.dpr, Some(1.0));
        assert!(c.resolve("a/b.gif").skip);
    }

    #[test]
    fn cdn_settings_are_separate_from_source_settings() {
        let c = Config::parse("rules:\n  - paths: ['**/*.webp']\n    target: 85\n    dpr: 1\n    cdn: { target: 78 }\n", "t").unwrap();
        let s = c.resolve("a/h@2x.webp");
        assert_eq!((s.target, s.dpr, s.cdn_target, s.cdn_dpr), (85.0, Some(1.0), 78.0, None));
        assert!(format!("{:#}", Config::parse("cdn: { taget: 80 }", "t").err().unwrap()).contains("unknown field"));
    }

    #[test]
    fn ignore_patterns() {
        let c = Config::parse(SAMPLE, "test").unwrap();
        assert!(c.is_ignored("test/fixtures/a.png"));
        assert!(c.is_ignored("legacy/a.png"));
        // `*` does not cross directories.
        assert!(!c.is_ignored("legacy/sub/a.png"));
        assert!(!c.is_ignored("src/a.png"));
    }

    #[test]
    fn dpr_auto_resets_a_number() {
        let c = Config::parse("dpr: 2\nrules:\n  - paths: ['x/**']\n    dpr: auto\n", "t").unwrap();
        assert_eq!(c.resolve("a.png").dpr, Some(2.0));
        assert_eq!(c.resolve("x/a.png").dpr, None);
    }

    #[test]
    fn typos_and_bad_values_are_errors() {
        let err = |s: &str| format!("{:#}", Config::parse(s, "cfg").err().expect("should fail"));
        assert!(err("taget: 80").contains("unknown field `taget`"));
        assert!(err("target: 120").contains("target must be between"));
        assert!(err("rules:\n  - paths: ['a/**']\n    fullresfloor: 50").contains("unknown field"));
        assert!(err("rules:\n  - paths: []\n    target: 70").contains("at least one pattern"));
        assert!(err("dpr: 9").contains("dpr must be between"));
        assert!(err("dpr: maybe").contains("invalid"));
        assert!(err("cdn: { dpr: 0.5 }").contains("cdn.dpr must be between 1 and 4"));
        // Command-line only.
        assert!(err("maxIters: 4").contains("unknown field"));
        assert!(err("rules:\n  - paths: ['a/[']").contains("invalid pattern"));
    }

    #[test]
    fn empty_or_missing_config_means_defaults() {
        assert_eq!(Config::parse("", "t").unwrap().resolve("a.png"), Settings::default());
        let c = Config::load(Path::new("/nonexistent/image-optimizer.yml"), false).unwrap();
        assert_eq!(c.resolve("a.png"), Settings::default());
        assert!(Config::load(Path::new("/nonexistent/image-optimizer.yml"), true).is_err());
    }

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
