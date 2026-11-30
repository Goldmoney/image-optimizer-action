use super::LossyCodec;
use crate::pixels::Pixels;
use anyhow::{Result, anyhow};
use oxipng::{BitDepth, ColorType, Options, RawImage, StripChunks};

fn oxi_opts() -> Options {
    let mut o = Options::from_preset(4);
    // Drop text/time/EXIF chunks but keep color-relevant ones (iCCP, sRGB, gAMA, cHRM).
    o.strip = StripChunks::Safe;
    o
}

/// Pixel-exact recompression of the original file.
pub fn lossless(original: &[u8]) -> Result<Vec<u8>> {
    oxipng::optimize_from_memory(original, &oxi_opts()).map_err(|e| anyhow!("oxipng: {e}"))
}

/// Palette quantization with libimagequant, then oxipng. The knob is
/// libimagequant's target quality (0-100).
pub struct Palette {
    pub dither: bool,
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
    fn encode(&self, img: &Pixels, q: f32) -> Result<Vec<u8>> {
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
        let raw = RawImage::new(
            img.width as u32,
            img.height as u32,
            ColorType::Indexed { palette },
            BitDepth::Eight,
            indices,
        )
        .map_err(|e| anyhow!("oxipng raw: {e}"))?;
        raw.create_optimized_png(&oxi_opts()).map_err(|e| anyhow!("oxipng: {e}"))
    }
}
