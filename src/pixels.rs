//! Decoded image buffer shared by all codecs and metrics.

use anyhow::{Context, Result, bail};
use std::path::Path;

/// 8-bit sRGB RGBA, non-premultiplied.
#[derive(Clone)]
pub struct Pixels {
    pub width: usize,
    pub height: usize,
    pub rgba: Vec<u8>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Format {
    Jpeg,
    Png,
    Webp,
    Avif,
    Gif,
}

impl Format {
    pub fn sniff(data: &[u8]) -> Option<Format> {
        match data {
            [0xFF, 0xD8, 0xFF, ..] => Some(Format::Jpeg),
            [0x89, b'P', b'N', b'G', ..] => Some(Format::Png),
            [b'G', b'I', b'F', b'8', ..] => Some(Format::Gif),
            [b'R', b'I', b'F', b'F', _, _, _, _, b'W', b'E', b'B', b'P', ..] => Some(Format::Webp),
            [_, _, _, _, b'f', b't', b'y', b'p', b'a', b'v', b'i', b'f' | b's', ..] => {
                Some(Format::Avif)
            }
            _ => None,
        }
    }
}

impl Pixels {
    pub fn has_alpha(&self) -> bool {
        self.rgba.chunks_exact(4).any(|p| p[3] != 255)
    }

    /// Number of distinct RGBA colors, counting at most `limit + 1`.
    pub fn count_colors(&self, limit: usize) -> usize {
        let mut seen = std::collections::HashSet::with_capacity(limit + 1);
        for p in self.rgba.chunks_exact(4) {
            seen.insert(u32::from_le_bytes([p[0], p[1], p[2], p[3]]));
            if seen.len() > limit {
                break;
            }
        }
        seen.len()
    }

    pub fn decode(data: &[u8]) -> Result<(Pixels, Format)> {
        let fmt = Format::sniff(data).context("unrecognized image format")?;
        let px = match fmt {
            Format::Avif => crate::codecs::avif::decode(data)?,
            _ => {
                let img = image::load_from_memory(data).context("decode failed")?;
                if let image::DynamicImage::ImageRgba16(_) | image::DynamicImage::ImageRgb16(_) = img {
                    // 16-bit inputs are flattened to 8-bit for the spike.
                }
                let rgba = img.to_rgba8();
                Pixels {
                    width: rgba.width() as usize,
                    height: rgba.height() as usize,
                    rgba: rgba.into_raw(),
                }
            }
        };
        if px.width < 8 || px.height < 8 {
            bail!("image too small for perceptual metrics ({}x{})", px.width, px.height);
        }
        Ok((px, fmt))
    }

    pub fn load(path: &Path) -> Result<(Pixels, Format, Vec<u8>)> {
        let data = std::fs::read(path).with_context(|| format!("reading {}", path.display()))?;
        let (px, fmt) = Pixels::decode(&data)?;
        Ok((px, fmt, data))
    }
}
