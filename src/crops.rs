//! Visual comparison helper: pick the crop where a "guide" variant differs most
//! from the original and export pixel-exact (lossless WebP) crops of every
//! variant, plus a small context thumbnail and full-image scores.

use crate::codecs::webp;
use crate::metric::{Reference, Scores, resample_area, to_linear};
use crate::pixels::Pixels;
use anyhow::{Result, bail};
use std::path::{Path, PathBuf};

#[derive(serde::Serialize)]
pub struct VariantMeta {
    label: String,
    file: String,
    bytes: usize,
    scores: Scores,
}

#[derive(serde::Serialize)]
pub struct CropMeta {
    width: usize,
    height: usize,
    dpr: f32,
    original_bytes: usize,
    /// Crop rectangle in image pixels.
    crop: [usize; 4],
    thumb: String,
    thumb_scale: f32,
    original: String,
    variants: Vec<VariantMeta>,
}

fn crop(px: &Pixels, x: usize, y: usize, w: usize, h: usize) -> Pixels {
    let mut rgba = Vec::with_capacity(w * h * 4);
    for row in y..y + h {
        let s = (row * px.width + x) * 4;
        rgba.extend_from_slice(&px.rgba[s..s + w * 4]);
    }
    Pixels::new(w, h, rgba)
}

/// Window (w×h) with the largest summed |Δ| between a and b, on a 4px grid.
fn worst_window(a: &Pixels, b: &Pixels, w: usize, h: usize) -> (usize, usize) {
    let (iw, ih) = (a.width, a.height);
    // Summed-area table of per-pixel max-channel absolute difference.
    let mut sat = vec![0u64; (iw + 1) * (ih + 1)];
    for y in 0..ih {
        let mut row = 0u64;
        for x in 0..iw {
            let i = (y * iw + x) * 4;
            let d = (0..3).map(|c| a.rgba[i + c].abs_diff(b.rgba[i + c])).max().unwrap() as u64;
            row += d;
            sat[(y + 1) * (iw + 1) + x + 1] = sat[y * (iw + 1) + x + 1] + row;
        }
    }
    let sum = |x: usize, y: usize| {
        let (x1, y1) = (x + w, y + h);
        sat[y1 * (iw + 1) + x1] + sat[y * (iw + 1) + x] - sat[y * (iw + 1) + x1] - sat[y1 * (iw + 1) + x]
    };
    let mut best = (0, 0, 0u64);
    for y in (0..=ih - h).step_by(4) {
        for x in (0..=iw - w).step_by(4) {
            let s = sum(x, y);
            if s > best.2 {
                best = (x, y, s);
            }
        }
    }
    (best.0, best.1)
}

fn thumbnail(px: &Pixels, max_w: usize) -> (Pixels, f32) {
    let scale = (max_w as f32 / px.width as f32).min(1.0);
    let (ow, oh) = (((px.width as f32) * scale).round() as usize, ((px.height as f32) * scale).round() as usize);
    let lin = resample_area(&to_linear(px, 1.0), px.width, px.height, ow, oh);
    let enc = |v: f32| {
        let v = v.clamp(0.0, 1.0);
        let s = if v <= 0.0031308 { v * 12.92 } else { 1.055 * v.powf(1.0 / 2.4) - 0.055 };
        (s * 255.0 + 0.5) as u8
    };
    let rgba = lin.iter().flat_map(|p| [enc(p[0]), enc(p[1]), enc(p[2]), 255]).collect();
    (Pixels::new(ow, oh, rgba), scale)
}

pub fn run(
    original: &Path,
    variants: &[(String, PathBuf)],
    guide: &str,
    css_w: usize,
    css_h: usize,
    dpr: f32,
    out: &Path,
) -> Result<()> {
    std::fs::create_dir_all(out)?;
    let src = crate::pixels::Source::load(original)?;
    let (orig, orig_data) = (&src.pixels, &src.data);
    let reference = Reference::new(orig, dpr, false, src.meta.icc.as_deref())?;
    let loaded: Vec<(String, Pixels, usize, Option<Vec<u8>>)> = variants
        .iter()
        .map(|(l, p)| {
            let s = crate::pixels::Source::load(p)?;
            if s.pixels.width != orig.width || s.pixels.height != orig.height {
                bail!("{l}: dimensions differ from original");
            }
            Ok((l.clone(), s.pixels, s.data.len(), s.meta.icc))
        })
        .collect::<Result<_>>()?;

    let w = ((css_w as f32 * dpr) as usize).min(orig.width);
    let h = ((css_h as f32 * dpr) as usize).min(orig.height);
    let g = loaded.iter().find(|v| v.0 == guide).map(|v| &v.1).unwrap_or(&loaded[0].1);
    let (x, y) = worst_window(orig, g, w, h);

    let save = |name: &str, px: &Pixels| -> Result<String> {
        std::fs::write(out.join(name), webp::encode_lossless(px, &Default::default())?)?;
        Ok(name.to_string())
    };
    let original_crop = save("original.webp", &crop(orig, x, y, w, h))?;
    let (th, scale) = thumbnail(orig, 640);
    let thumb = format!("thumb.webp");
    std::fs::write(out.join(&thumb), crate::codecs::LossyCodec::encode(&webp::WebpLossy::default(), &th, 82.0, &Default::default())?)?;

    let mut metas = Vec::new();
    for (label, px, bytes, icc) in &loaded {
        let scores = reference.score_foreign(px, icc.as_deref(), None)?;
        let file = save(&format!("{label}.webp"), &crop(px, x, y, w, h))?;
        metas.push(VariantMeta { label: label.clone(), file, bytes: *bytes, scores });
    }
    let meta = CropMeta {
        width: orig.width,
        height: orig.height,
        dpr,
        original_bytes: orig_data.len(),
        crop: [x, y, w, h],
        thumb,
        thumb_scale: scale,
        original: original_crop,
        variants: metas,
    };
    std::fs::write(out.join("meta.json"), serde_json::to_string_pretty(&meta)?)?;
    Ok(())
}
