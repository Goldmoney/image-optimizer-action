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
            [_, _, _, _, b'f', b't', b'y', b'p', ..] if ftyp_has_avif_brand(data) => Some(Format::Avif),
            _ => None,
        }
    }
}

/// `avif`/`avis` as the ftyp box's major brand or among its compatible brands
/// (MIAF files may use `mif1` or `miaf` as the major brand).
fn ftyp_has_avif_brand(data: &[u8]) -> bool {
    let size = u32::from_be_bytes([data[0], data[1], data[2], data[3]]) as usize;
    let Some(ftyp) = data.get(8..size.min(data.len())) else { return false };
    // major brand, minor version, then compatible brands
    let major = ftyp.get(..4).into_iter();
    let compatible = ftyp.get(8..).unwrap_or_default().chunks_exact(4);
    major.chain(compatible).any(|b| b == b"avif" || b == b"avis")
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
                let rgba = img.into_rgba8();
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

/// Test image: horizontal and vertical gradients plus an XOR pattern, with
/// alpha from `alpha(x, y)`.
#[cfg(test)]
pub(crate) fn test_image(w: usize, h: usize, alpha: impl Fn(usize, usize) -> u8) -> Pixels {
    let mut v = Vec::with_capacity(w * h * 4);
    for y in 0..h {
        for x in 0..w {
            v.extend_from_slice(&[(x * 255 / w) as u8, (y * 255 / h) as u8, ((x ^ y) * 4) as u8, alpha(x, y)]);
        }
    }
    Pixels::new(w, h, v)
}

#[cfg(test)]
mod tests {
    use super::Format;

    #[test]
    fn sniffs_avif_by_compatible_brand() {
        let ftyp = |major: &[u8; 4], compat: &[&[u8; 4]]| {
            let mut v = ((16 + 4 * compat.len()) as u32).to_be_bytes().to_vec();
            v.extend_from_slice(b"ftyp");
            v.extend_from_slice(major);
            v.extend_from_slice(&[0, 0, 0, 0]);
            compat.iter().for_each(|b| v.extend_from_slice(*b));
            v
        };
        assert_eq!(Format::sniff(&ftyp(b"avif", &[b"mif1"])), Some(Format::Avif));
        assert_eq!(Format::sniff(&ftyp(b"mif1", &[b"avif", b"miaf"])), Some(Format::Avif));
        assert_eq!(Format::sniff(&ftyp(b"heic", &[b"mif1", b"heic"])), None);
        assert_eq!(Format::sniff(&ftyp(b"mif1", &[])), None);
    }
}
