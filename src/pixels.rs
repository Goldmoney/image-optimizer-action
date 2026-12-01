//! Decoded image buffer shared by all codecs and metrics.

use crate::meta::{self, Metadata};
use anyhow::{Context, Result};
use std::path::Path;

/// 8-bit RGBA (non-premultiplied) in the file's own color space, plus the
/// full-precision samples when the source had more than 8 bits per channel.
#[derive(Clone)]
pub struct Pixels {
    pub width: usize,
    pub height: usize,
    pub rgba: Vec<u8>,
    /// 16-bit RGBA, only for high-bit-depth sources (used as the scoring
    /// reference so 16→8 bit rounding isn't counted as encoder error).
    pub rgba16: Option<Vec<u16>>,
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

/// The image is below the 8×8 minimum the perceptual metrics need (e.g. a
/// 1×1 placeholder). Not an error worth reporting: there is nothing to gain.
#[derive(Debug)]
pub struct TooSmall {
    pub width: usize,
    pub height: usize,
}

impl std::fmt::Display for TooSmall {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "too small to optimize ({}x{})", self.width, self.height)
    }
}

impl std::error::Error for TooSmall {}

/// A source image ready for optimization.
pub struct Source {
    pub pixels: Pixels,
    pub format: Format,
    pub meta: Metadata,
    pub data: Vec<u8>,
}

impl Pixels {
    pub fn new(width: usize, height: usize, rgba: Vec<u8>) -> Pixels {
        Pixels { width, height, rgba, rgba16: None }
    }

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

    /// Decode pixels only (used for candidates, whose metadata we wrote).
    pub fn decode(data: &[u8]) -> Result<(Pixels, Format)> {
        let fmt = Format::sniff(data).context("unrecognized image format")?;
        let px = match fmt {
            Format::Avif => crate::codecs::avif::decode(data)?,
            _ => {
                let img = image::load_from_memory(data).context("decode failed")?;
                let hi = matches!(
                    img.color(),
                    image::ColorType::L16 | image::ColorType::La16 | image::ColorType::Rgb16 | image::ColorType::Rgba16
                );
                let rgba16 = hi.then(|| img.to_rgba16().into_raw());
                let rgba = img.to_rgba8();
                Pixels {
                    width: rgba.width() as usize,
                    height: rgba.height() as usize,
                    rgba: rgba.into_raw(),
                    rgba16,
                }
            }
        };
        if px.width < 8 || px.height < 8 {
            return Err(TooSmall { width: px.width, height: px.height }.into());
        }
        Ok((px, fmt))
    }

    pub fn load(path: &Path) -> Result<(Pixels, Format, Vec<u8>)> {
        let data = std::fs::read(path).with_context(|| format!("reading {}", path.display()))?;
        let (px, fmt) = Pixels::decode(&data)?;
        Ok((px, fmt, data))
    }
}

impl Source {
    pub fn from_bytes(data: Vec<u8>) -> Result<Source> {
        let (pixels, format) = Pixels::decode(&data)?;
        let meta = meta::extract(&data, format)?;
        Ok(Source { pixels, format, meta, data })
    }

    pub fn load(path: &Path) -> Result<Source> {
        let data = std::fs::read(path).with_context(|| format!("reading {}", path.display()))?;
        Source::from_bytes(data)
    }
}
