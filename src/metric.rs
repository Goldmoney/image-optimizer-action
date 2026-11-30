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

use crate::pixels::Pixels;
use anyhow::{Result, anyhow};
use butteraugli::{ButteraugliParams, ButteraugliReference};
use ssimulacra2::{LinearRgb, compute_frame_ssimulacra2};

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
    full: Vec<[f32; 3]>,
    eff: Vec<[f32; 3]>,
    butter: Option<ButteraugliReference>,
}

pub struct Reference {
    width: usize,
    height: usize,
    eff_w: usize,
    eff_h: usize,
    dpr: f32,
    variants: Vec<Variant>,
}

fn srgb_to_linear_lut() -> [f32; 256] {
    let mut lut = [0f32; 256];
    for (i, v) in lut.iter_mut().enumerate() {
        let c = i as f32 / 255.0;
        *v = if c <= 0.04045 { c / 12.92 } else { ((c + 0.055) / 1.055).powf(2.4) };
    }
    lut
}

/// Composite onto a uniform background (in linear light) and return linear RGB.
pub fn to_linear(px: &Pixels, bg: f32) -> Vec<[f32; 3]> {
    let lut = srgb_to_linear_lut();
    px.rgba
        .chunks_exact(4)
        .map(|p| {
            let a = p[3] as f32 / 255.0;
            let c = |v: u8| lut[v as usize] * a + bg * (1.0 - a);
            [c(p[0]), c(p[1]), c(p[2])]
        })
        .collect()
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

fn ssim2(a: &[[f32; 3]], b: &[[f32; 3]], w: usize, h: usize) -> Result<f64> {
    let la = LinearRgb::new(a.to_vec(), w, h).map_err(|e| anyhow!("{e:?}"))?;
    let lb = LinearRgb::new(b.to_vec(), w, h).map_err(|e| anyhow!("{e:?}"))?;
    compute_frame_ssimulacra2(la, lb).map_err(|e| anyhow!("ssimulacra2: {e:?}"))
}

impl Reference {
    pub fn new(orig: &Pixels, dpr: f32, use_butteraugli: bool) -> Result<Reference> {
        let dpr = dpr.max(1.0);
        let (w, h) = (orig.width, orig.height);
        let eff_w = ((w as f32 / dpr).round() as usize).max(8);
        let eff_h = ((h as f32 / dpr).round() as usize).max(8);
        let bgs: &[f32] = if orig.has_alpha() { &[0.0, 1.0] } else { &[0.0] };
        let mut variants = Vec::new();
        for &bg in bgs {
            let full = to_linear(orig, bg);
            let eff = resample_area(&full, w, h, eff_w, eff_h);
            let butter = if use_butteraugli {
                let flat: Vec<f32> = eff.iter().flatten().copied().collect();
                Some(
                    ButteraugliReference::new_linear(&flat, eff_w, eff_h, ButteraugliParams::new())
                        .map_err(|e| anyhow!("butteraugli: {e:?}"))?,
                )
            } else {
                None
            };
            variants.push(Variant { bg, full, eff, butter });
        }
        Ok(Reference { width: w, height: h, eff_w, eff_h, dpr, variants })
    }

    pub fn dpr(&self) -> f32 {
        self.dpr
    }

    /// `full_gate`: only compute the (expensive) full-res score if the
    /// effective score reaches this value; otherwise `full` is NaN. Pass None
    /// to always compute it.
    pub fn score(&self, cand: &Pixels, full_gate: Option<f64>) -> Result<Scores> {
        if cand.width != self.width || cand.height != self.height {
            return Err(anyhow!("candidate dimensions differ from original"));
        }
        let mut s = Scores { eff: f64::INFINITY, full: f64::INFINITY, butteraugli: None };
        let scaled = self.eff_w != self.width || self.eff_h != self.height;
        let mut fulls = Vec::new();
        for v in &self.variants {
            let full = to_linear(cand, v.bg);
            let eff = resample_area(&full, self.width, self.height, self.eff_w, self.eff_h);
            let e = ssim2(&v.eff, &eff, self.eff_w, self.eff_h)?;
            s.eff = s.eff.min(e);
            if scaled {
                fulls.push((v, full));
            }
            if let Some(b) = &v.butter {
                let flat: Vec<f32> = eff.iter().flatten().copied().collect();
                let r = b.compare_linear(&flat).map_err(|e| anyhow!("butteraugli: {e:?}"))?;
                let m = r.max_norm();
                s.butteraugli = Some(s.butteraugli.map_or(m, |x: f64| x.max(m)));
            }
        }
        if !scaled {
            s.full = s.eff;
        } else if full_gate.is_none_or(|g| s.eff >= g) {
            for (v, full) in fulls {
                s.full = s.full.min(ssim2(&v.full, &full, self.width, self.height)?);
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
    fn identical_images_score_100() {
        let px = Pixels {
            width: 32,
            height: 32,
            rgba: (0..32 * 32 * 4).map(|i| (i * 7 % 251) as u8).collect(),
        };
        let r = Reference::new(&px, 2.0, false).unwrap();
        let s = r.score(&px, None).unwrap();
        assert!(s.eff > 99.9 && s.full > 99.9, "{s:?}");
    }
}
