//! Encoders. Every lossy encoder exposes a single scalar "quality knob" where a
//! higher value means higher fidelity; the search treats it as roughly
//! monotonic but never trusts that without scoring.

pub mod avif;
pub mod jpeg;
pub mod png;
pub mod webp;

use crate::pixels::{Format, Pixels};
use anyhow::Result;

pub trait LossyCodec: Sync {
    /// Short identifier used in reports, e.g. "jpegli".
    fn name(&self) -> &'static str;
    /// Inclusive range of the quality knob.
    fn range(&self) -> (f32, f32);
    /// Where the search starts; a decent prior saves iterations.
    fn start(&self) -> f32;
    /// Granularity of the knob (search stops when the bracket is this narrow).
    fn step(&self) -> f32 {
        1.0
    }
    fn encode(&self, img: &Pixels, q: f32) -> Result<Vec<u8>>;
    fn decode(&self, data: &[u8]) -> Result<Pixels> {
        Ok(Pixels::decode(data)?.0)
    }
}

/// A lossless re-encode in the same format (score is by definition 100).
pub fn lossless(fmt: Format, img: &Pixels, original: &[u8]) -> Option<Result<Vec<u8>>> {
    match fmt {
        Format::Png => Some(png::lossless(original)),
        // Lossless WebP of a photo is huge and slow; only try it when the
        // source was lossless (VP8L) to begin with.
        Format::Webp if webp::is_lossless(original) => Some(webp::encode_lossless(img)),
        _ => None,
    }
}

/// The lossy strategies to try for a given input format.
pub fn lossy_for(fmt: Format, img: &Pixels, avif_speed: i32) -> Vec<Box<dyn LossyCodec>> {
    match fmt {
        Format::Jpeg => vec![Box::new(jpeg::Jpegli)],
        Format::Webp => vec![Box::new(webp::WebpLossy)],
        Format::Avif => vec![Box::new(avif::Avif { speed: avif_speed })],
        Format::Png => {
            // Images that already fit a palette gain nothing from quantization
            // except risk; tiny images aren't worth it either.
            if img.count_colors(256) <= 256 || img.width * img.height < 64 * 64 {
                vec![]
            } else {
                vec![Box::new(png::Palette { dither: true }), Box::new(png::Palette { dither: false })]
            }
        }
        Format::Gif => vec![],
    }
}

/// Calibre image-actions defaults, used as the benchmark baseline.
pub fn calibre_baseline(fmt: Format, img: &Pixels, avif_speed: i32) -> Option<(Box<dyn LossyCodec>, f32)> {
    match fmt {
        Format::Jpeg => Some((Box::new(jpeg::Jpegli), 85.0)),
        Format::Webp => Some((Box::new(webp::WebpLossy), 85.0)),
        Format::Avif => Some((Box::new(avif::Avif { speed: avif_speed }), 75.0)),
        Format::Png if img.count_colors(256) > 256 => Some((Box::new(png::Palette { dither: true }), 80.0)),
        _ => None,
    }
}
