use super::LossyCodec;
use crate::meta::{self, Metadata, PNG_COLOR_CHUNKS};
use crate::pixels::Pixels;
use anyhow::{Result, anyhow};
use oxipng::{BitDepth, ColorType, Options, RawImage, StripChunks};
use std::sync::OnceLock;

fn oxi_opts(meta: &Metadata) -> Options {
    let mut o = Options::from_preset(4);
    // Keep chunks that affect rendering (color + APNG animation + pixel
    // density); drop text, time, EXIF (re-added minimal) and the rest.
    // oxipng's own `Safe` set would drop gAMA and cHRM.
    let mut keep: oxipng::IndexSet<[u8; 4]> = PNG_COLOR_CHUNKS.into_iter().collect();
    keep.extend([*b"pHYs", *b"acTL", *b"fcTL", *b"fdAT"]);
    if let Some(icc) = &meta.icc {
        keep.insert(*b"iCCP");
        // With an sRGB chunk also kept, oxipng drops the iCCP ("files aren't
        // supposed to have both"), but viewers give the profile precedence
        // (PNG 3rd ed. §4.3). For a real (non-sRGB) profile, drop the sRGB
        // chunk instead. (An sRGB-like profile may still become an sRGB chunk.)
        let has_srgb = meta.png_color_chunks.iter().any(|(t, _)| t == b"sRGB");
        if has_srgb && !crate::metric::icc_is_srgb_equivalent(icc) {
            keep.shift_remove(b"sRGB");
        }
    }
    o.strip = StripChunks::Keep(keep);
    o
}

/// Add the orientation (as a minimal eXIf chunk) to an optimized PNG.
fn finish_png(png: Vec<u8>, meta: &Metadata) -> Vec<u8> {
    match meta.orientation_exif() {
        Some(e) => meta::png_insert_before_idat(&png, &[meta::png_chunk(b"eXIf", &e)]),
        None => png,
    }
}

/// Pixel-exact recompression of the original file (APNG frames included).
pub fn lossless(original: &[u8], meta: &Metadata) -> Result<Vec<u8>> {
    let png = oxipng::optimize_from_memory(original, &oxi_opts(meta)).map_err(|e| anyhow!("oxipng: {e}"))?;
    Ok(finish_png(png, meta))
}

/// Palette quantization with libimagequant, then oxipng. The knob is
/// libimagequant's target quality (0-100). An instance is meant for one
/// image: the oxipng options are derived from the first call's metadata.
pub struct Palette {
    dither: bool,
    opts: OnceLock<Options>,
}

impl Palette {
    pub fn new(dither: bool) -> Palette {
        Palette { dither, opts: OnceLock::new() }
    }
}

impl LossyCodec for Palette {
    fn name(&self) -> &'static str {
        if self.dither { "png-palette-dither" } else { "png-palette" }
    }
    fn range(&self) -> (f32, f32) {
        (0.0, 100.0)
    }
    fn start(&self) -> f32 {
        80.0
    }
    fn encode(&self, img: &Pixels, q: f32, meta: &Metadata) -> Result<Vec<u8>> {
        let mut attr = imagequant::new();
        attr.set_quality(0, q.round().clamp(0.0, 100.0) as u8)?;
        attr.set_speed(3)?;
        let px: Vec<imagequant::RGBA> = img
            .rgba
            .chunks_exact(4)
            .map(|p| imagequant::RGBA::new(p[0], p[1], p[2], p[3]))
            .collect();
        let mut image = attr.new_image(px, img.width, img.height, 0.0)?;
        let mut res = attr.quantize(&mut image)?;
        res.set_dithering_level(if self.dither { 1.0 } else { 0.0 })?;
        let (palette, indices) = res.remapped(&mut image)?;
        let palette = palette.iter().map(|c| rgb::RGBA8::new(c.r, c.g, c.b, c.a)).collect();
        let mut raw = RawImage::new(
            img.width as u32,
            img.height as u32,
            ColorType::Indexed { palette },
            BitDepth::Eight,
            indices,
        )
        .map_err(|e| anyhow!("oxipng raw: {e}"))?;
        if let Some(icc) = &meta.icc {
            raw.add_icc_profile(icc);
        }
        for (ty, body) in &meta.png_color_chunks {
            raw.add_png_chunk(*ty, body.clone());
        }
        let opts = self.opts.get_or_init(|| oxi_opts(meta));
        let png = raw.create_optimized_png(opts).map_err(|e| anyhow!("oxipng: {e}"))?;
        Ok(finish_png(png, meta))
    }
}
