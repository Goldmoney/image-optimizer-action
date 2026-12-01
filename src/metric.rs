//! Perceptual scoring of a candidate against the original.
//!
//! * SSIMULACRA2 at the *effective* display scale (downscaled by 1/DPR in linear
//!   light) is the primary score; at DPR 1 it is simply the full-res score.
//! * When DPR > 1 a full-resolution SSIMULACRA2 score is computed as well, for
//!   the `full_res_floor` safety net.
//! * Images with transparency are composited on black and on white and the
//!   worse of the two is reported, so errors hidden in either the color or the
//!   alpha channel are caught.
//! * Optionally, Butteraugli max-norm at the effective scale catches small
//!   localized artifacts that SSIMULACRA2's averaging can miss.
//! * Pixels are converted to sRGB through the embedded ICC profile (if any)
//!   before scoring; candidates carry the same profile, so the same transform
//!   applies. 16-bit sources are scored from their 16-bit samples.

use crate::pixels::{Pixels, Source};
use anyhow::{Result, anyhow};
use moxcms::{ColorProfile, DataColorSpace, Layout, Transform16BitExecutor, TransformOptions};
use std::sync::{Arc, Mutex, OnceLock};
use butteraugli::{ButteraugliParams, ButteraugliReference};
use crate::ssim2::{LinearRgb, Ssim2Reference};

#[derive(Clone, Copy, Debug, Default, serde::Serialize)]
pub struct Scores {
    /// SSIMULACRA2 at effective (display) scale.
    pub eff: f64,
    /// SSIMULACRA2 at full resolution (== eff when DPR is 1).
    pub full: f64,
    /// Butteraugli max-norm at effective scale (if enabled).
    pub butteraugli: Option<f64>,
}

struct Variant {
    bg: f32,
    /// Precomputed SSIMULACRA2 source side at display scale.
    eff_ref: Ssim2Reference,
    /// Full-resolution linear pixels, kept only when DPR > 1 until the
    /// full-resolution reference is built from them on first use (floor checks).
    full: Mutex<Option<Vec<[f32; 3]>>>,
    full_ref: OnceLock<Ssim2Reference>,
    butter: Option<ButteraugliReference>,
}

pub struct Reference {
    width: usize,
    height: usize,
    eff_w: usize,
    eff_h: usize,
    dpr: f32,
    variants: Vec<Variant>,
    cm: Option<Arc<Transform16BitExecutor>>,
}

/// File color space → sRGB, from an embedded ICC profile. None when there is
/// no profile, it isn't an RGB profile, or it can't be parsed (then pixels
/// are treated as sRGB, which is what browsers do for untagged images).
pub fn icc_to_srgb(icc: Option<&[u8]>) -> Option<Arc<Transform16BitExecutor>> {
    let src = ColorProfile::new_from_slice(icc?).ok()?;
    if src.color_space != DataColorSpace::Rgb {
        return None;
    }
    src.create_transform_16bit(Layout::Rgba, &ColorProfile::new_srgb(), Layout::Rgba, TransformOptions::default())
        .ok()
}

/// True if the profile maps colors to sRGB within 1.5 8-bit steps (compact
/// sRGB profiles quantize their primaries and deviate by ~0.7 steps; wide
/// gamut profiles deviate by tens of steps), i.e.
/// dropping it (browsers assume sRGB for untagged images) changes nothing.
pub fn icc_is_srgb_equivalent(icc: &[u8]) -> bool {
    let Ok(p) = ColorProfile::new_from_slice(icc) else { return false };
    if p.color_space != DataColorSpace::Rgb {
        return false;
    }
    let Some(t) = icc_to_srgb(Some(icc)) else { return false };
    let steps = [0u16, 4096, 16384, 32768, 49152, 61440, 65535];
    let mut src = Vec::new();
    for r in steps {
        for g in steps {
            for b in steps {
                src.extend_from_slice(&[r, g, b, 65535]);
            }
        }
    }
    let mut dst = vec![0u16; src.len()];
    if t.transform(&src, &mut dst).is_err() {
        return false;
    }
    src.iter().zip(&dst).all(|(a, b)| a.abs_diff(*b) <= 385)
}

/// True if the profile parses and describes something other than RGB (e.g. a
/// grayscale profile such as Photoshop's "Dot Gain 20%").
pub fn icc_is_non_rgb(icc: &[u8]) -> bool {
    ColorProfile::new_from_slice(icc).is_ok_and(|p| p.color_space != DataColorSpace::Rgb)
}

fn linear_lut16() -> &'static [f32] {
    static LUT: OnceLock<Vec<f32>> = OnceLock::new();
    LUT.get_or_init(|| {
        (0..=65535u32)
            .map(|i| {
                let c = i as f32 / 65535.0;
                if c <= 0.04045 { c / 12.92 } else { ((c + 0.055) / 1.055).powf(2.4) }
            })
            .collect()
    })
}

/// 16-bit RGBA in sRGB: from the 16-bit samples if present, else widened 8-bit,
/// passed through the ICC transform when there is one.
fn to_srgb16(px: &Pixels, cm: Option<&Transform16BitExecutor>) -> Vec<u16> {
    let src: Vec<u16> = match &px.rgba16 {
        Some(v) => v.clone(),
        None => px.rgba.iter().map(|&v| v as u16 * 257).collect(),
    };
    match cm {
        Some(t) => {
            let mut dst = vec![0u16; src.len()];
            match t.transform(&src, &mut dst) {
                Ok(()) => dst,
                Err(_) => src,
            }
        }
        None => src,
    }
}

/// Composite 16-bit sRGB RGBA onto a uniform background (in linear light).
fn composite(srgb16: &[u16], bg: f32) -> Vec<[f32; 3]> {
    let lut = linear_lut16();
    srgb16
        .chunks_exact(4)
        .map(|p| {
            let a = p[3] as f32 / 65535.0;
            let c = |v: u16| lut[v as usize] * a + bg * (1.0 - a);
            [c(p[0]), c(p[1]), c(p[2])]
        })
        .collect()
}

/// Linear RGB composited onto `bg`, through the ICC transform when there is
/// one (None: pixels are treated as sRGB).
pub fn linearize(px: &Pixels, bg: f32, cm: Option<&Transform16BitExecutor>) -> Vec<[f32; 3]> {
    composite(&to_srgb16(px, cm), bg)
}

/// Area-average resample (exact box filter for integer factors, correct
/// fractional coverage otherwise). Operates in linear light.
pub fn resample_area(src: &[[f32; 3]], w: usize, h: usize, ow: usize, oh: usize) -> Vec<[f32; 3]> {
    if ow == w && oh == h {
        return src.to_vec();
    }
    // Precompute per-axis (index, weight) spans.
    fn spans(n: usize, on: usize) -> Vec<Vec<(usize, f32)>> {
        let s = n as f64 / on as f64;
        (0..on)
            .map(|o| {
                let (a, b) = (o as f64 * s, (o + 1) as f64 * s);
                let mut v = Vec::new();
                let mut i = a.floor() as usize;
                while (i as f64) < b && i < n {
                    let cov = (b.min(i as f64 + 1.0) - a.max(i as f64)) / s;
                    if cov > 0.0 {
                        v.push((i, cov as f32));
                    }
                    i += 1;
                }
                v
            })
            .collect()
    }
    let xs = spans(w, ow);
    let ys = spans(h, oh);
    // Horizontal pass.
    let mut tmp = vec![[0f32; 3]; ow * h];
    for y in 0..h {
        let row = &src[y * w..(y + 1) * w];
        for (ox, span) in xs.iter().enumerate() {
            let mut acc = [0f32; 3];
            for &(i, wt) in span {
                for c in 0..3 {
                    acc[c] += row[i][c] * wt;
                }
            }
            tmp[y * ow + ox] = acc;
        }
    }
    // Vertical pass.
    let mut out = vec![[0f32; 3]; ow * oh];
    for (oy, span) in ys.iter().enumerate() {
        for &(i, wt) in span {
            let row = &tmp[i * ow..(i + 1) * ow];
            let orow = &mut out[oy * ow..(oy + 1) * ow];
            for x in 0..ow {
                for c in 0..3 {
                    orow[x][c] += row[x][c] * wt;
                }
            }
        }
    }
    out
}

fn linear(px: Vec<[f32; 3]>, w: usize, h: usize) -> Result<LinearRgb> {
    LinearRgb::new(px, w, h).map_err(|e| anyhow!("{e:?}"))
}

fn ssim2_error(e: impl std::fmt::Debug) -> anyhow::Error {
    anyhow!("ssimulacra2: {e:?}")
}

fn reference(px: Vec<[f32; 3]>, w: usize, h: usize) -> Result<Ssim2Reference> {
    Ssim2Reference::new(linear(px, w, h)?).map_err(ssim2_error)
}

fn compare(r: &Ssim2Reference, px: Vec<[f32; 3]>, w: usize, h: usize) -> Result<f64> {
    r.compare(linear(px, w, h)?).map_err(ssim2_error)
}

impl Reference {
    /// Reference for a loaded source, through its own ICC profile.
    pub fn for_source(src: &Source, dpr: f32, use_butteraugli: bool) -> Result<Reference> {
        Reference::new(&src.pixels, dpr, use_butteraugli, src.meta.icc.as_deref())
    }

    pub fn new(orig: &Pixels, dpr: f32, use_butteraugli: bool, icc: Option<&[u8]>) -> Result<Reference> {
        let cm = icc_to_srgb(icc);
        let dpr = dpr.max(1.0);
        let (w, h) = (orig.width, orig.height);
        let eff_w = ((w as f32 / dpr).round() as usize).max(8);
        let eff_h = ((h as f32 / dpr).round() as usize).max(8);
        let scaled = eff_w != w || eff_h != h;
        let bgs: &[f32] = if orig.has_alpha() { &[0.0, 1.0] } else { &[0.0] };
        let srgb = to_srgb16(orig, cm.as_deref());
        let mut variants = Vec::new();
        for &bg in bgs {
            let full = composite(&srgb, bg);
            let (eff, full) = if scaled { (resample_area(&full, w, h, eff_w, eff_h), Some(full)) } else { (full, None) };
            let butter = if use_butteraugli {
                Some(
                    ButteraugliReference::new_linear(eff.as_flattened(), eff_w, eff_h, ButteraugliParams::new())
                        .map_err(|e| anyhow!("butteraugli: {e:?}"))?,
                )
            } else {
                None
            };
            variants.push(Variant {
                bg,
                eff_ref: reference(eff, eff_w, eff_h)?,
                full: Mutex::new(full),
                full_ref: OnceLock::new(),
                butter,
            });
        }
        Ok(Reference { width: w, height: h, eff_w, eff_h, dpr, variants, cm })
    }

    pub fn dpr(&self) -> f32 {
        self.dpr
    }

    fn scaled(&self) -> bool {
        self.eff_w != self.width || self.eff_h != self.height
    }

    /// The full-resolution reference, built on first use (from the kept
    /// pixels, which are then no longer needed).
    fn full_ref<'a>(&self, v: &'a Variant) -> Result<&'a Ssim2Reference> {
        if let Some(r) = v.full_ref.get() {
            return Ok(r);
        }
        let mut full = v.full.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(r) = v.full_ref.get() {
            return Ok(r);
        }
        let px = full.take().ok_or_else(|| anyhow!("full-resolution reference unavailable"))?;
        let built = reference(px, self.width, self.height)?;
        Ok(v.full_ref.get_or_init(|| built))
    }

    /// The full-resolution score alone, for a candidate whose display-scale
    /// scores are already known (the search's floor check). Same value as
    /// `score(cand, None).full`.
    pub fn full_score(&self, cand: &Pixels) -> Result<f64> {
        if !self.scaled() {
            return Ok(self.score(cand, None)?.full);
        }
        if cand.width != self.width || cand.height != self.height {
            return Err(anyhow!("candidate dimensions differ from original"));
        }
        let srgb = to_srgb16(cand, self.cm.as_deref());
        let mut full = f64::INFINITY;
        for v in &self.variants {
            let f = compare(self.full_ref(v)?, composite(&srgb, v.bg), self.width, self.height)?;
            full = full.min(f);
        }
        Ok(full)
    }

    /// `full_gate`: only compute the (expensive) full-res score if the
    /// effective score reaches this value; otherwise `full` is NaN. Pass None
    /// to always compute it. The candidate is assumed to carry the original's
    /// ICC profile (true for everything imgopt encodes).
    pub fn score(&self, cand: &Pixels, full_gate: Option<f64>) -> Result<Scores> {
        self.score_with(cand, self.cm.as_deref(), full_gate)
    }

    /// Score a file written by another tool, through its own ICC profile
    /// (`None`: untagged, i.e. sRGB) rather than the original's: a converted
    /// and stripped copy must not be pushed through the original's profile.
    pub fn score_foreign(&self, cand: &Pixels, cand_icc: Option<&[u8]>, full_gate: Option<f64>) -> Result<Scores> {
        let cm = icc_to_srgb(cand_icc);
        self.score_with(cand, cm.as_deref(), full_gate)
    }

    fn score_with(&self, cand: &Pixels, cm: Option<&Transform16BitExecutor>, full_gate: Option<f64>) -> Result<Scores> {
        if cand.width != self.width || cand.height != self.height {
            return Err(anyhow!("candidate dimensions differ from original"));
        }
        let mut s = Scores { eff: f64::INFINITY, full: f64::INFINITY, butteraugli: None };
        let scaled = self.scaled();
        let srgb = to_srgb16(cand, cm);
        let mut fulls = Vec::new();
        for v in &self.variants {
            let full = composite(&srgb, v.bg);
            let eff = if scaled {
                let eff = resample_area(&full, self.width, self.height, self.eff_w, self.eff_h);
                fulls.push((v, full));
                eff
            } else {
                full
            };
            if let Some(b) = &v.butter {
                let r = b.compare_linear(eff.as_flattened()).map_err(|e| anyhow!("butteraugli: {e:?}"))?;
                let m = r.max_norm();
                s.butteraugli = Some(s.butteraugli.map_or(m, |x: f64| x.max(m)));
            }
            s.eff = s.eff.min(compare(&v.eff_ref, eff, self.eff_w, self.eff_h)?);
        }
        if !scaled {
            s.full = s.eff;
        } else if full_gate.is_none_or(|g| s.eff >= g) {
            for (v, full) in fulls {
                s.full = s.full.min(compare(self.full_ref(v)?, full, self.width, self.height)?);
            }
        } else {
            s.full = f64::NAN;
        }
        Ok(s)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn area_resample_integer_factor_is_box_average() {
        let src = vec![[0.0, 0.0, 0.0], [1.0, 1.0, 1.0], [0.5, 0.5, 0.5], [0.5, 0.5, 0.5]];
        let out = resample_area(&src, 2, 2, 1, 1);
        assert!((out[0][0] - 0.5).abs() < 1e-6);
    }

    #[test]
    fn full_score_matches_score() {
        let orig = gradient(48, 40);
        let mut cand = orig.clone();
        for (i, v) in cand.rgba.iter_mut().enumerate() {
            if i % 4 != 3 && i % 13 == 0 {
                *v = v.saturating_add(9);
            }
        }
        for dpr in [1.0, 2.0] {
            let r = Reference::new(&orig, dpr, false, None).unwrap();
            assert_eq!(r.full_score(&cand).unwrap().to_bits(), r.score(&cand, None).unwrap().full.to_bits(), "dpr {dpr}");
        }
    }

    #[test]
    fn identical_images_score_100() {
        let px = Pixels::new(32, 32, (0..32 * 32 * 4).map(|i| (i * 7 % 251) as u8).collect());
        let r = Reference::new(&px, 2.0, false, None).unwrap();
        let s = r.score(&px, None).unwrap();
        assert!(s.eff > 99.9 && s.full > 99.9, "{s:?}");
    }

    fn gradient(w: usize, h: usize) -> Pixels {
        crate::pixels::test_image(w, h, |_, _| 255)
    }

    #[test]
    fn display_p3_profile_changes_linear_values() {
        let px = gradient(16, 16);
        let p3 = ColorProfile::new_display_p3().encode().unwrap();
        let cm = icc_to_srgb(Some(&p3)).expect("P3 → sRGB transform");
        let a = linearize(&px, 0.0, None);
        let b = linearize(&px, 0.0, Some(&*cm));
        // Saturated P3 red is out of sRGB gamut, so values must differ.
        let diff: f32 = a.iter().zip(&b).map(|(x, y)| (x[0] - y[0]).abs()).sum();
        assert!(diff > 0.1, "transform had no effect");
        // And an identical candidate still scores 100 with the profile applied.
        let r = Reference::new(&gradient(32, 32), 1.0, false, Some(&p3)).unwrap();
        assert!(r.score(&gradient(32, 32), None).unwrap().eff > 99.9);
    }

    #[test]
    fn srgb_equivalence() {
        assert!(icc_is_srgb_equivalent(&ColorProfile::new_srgb().encode().unwrap()));
        assert!(!icc_is_srgb_equivalent(&ColorProfile::new_display_p3().encode().unwrap()));
        assert!(!icc_is_srgb_equivalent(&ColorProfile::new_adobe_rgb().encode().unwrap()));
        assert!(!icc_is_srgb_equivalent(b"not a profile"));
    }

    #[test]
    fn sixteen_bit_reference_is_used() {
        let mut px = gradient(32, 32);
        // 16-bit samples that differ from the 8-bit ones by sub-8-bit amounts.
        px.rgba16 = Some(px.rgba.iter().map(|&v| v as u16 * 257 + 100).collect());
        let a = linearize(&px, 0.0, None);
        let b = linearize(&Pixels::new(32, 32, px.rgba.clone()), 0.0, None);
        assert!(a.iter().zip(&b).any(|(x, y)| x[0] != y[0]));
    }
}
