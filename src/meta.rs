//! Metadata that must survive re-encoding.
//!
//! Policy: keep what changes how the image *looks* (ICC profile, orientation,
//! PNG color chunks); drop everything else (camera EXIF, GPS, XMP, comments).
//! Pixels are never rotated: orientation is carried over as a one-tag EXIF
//! block (AVIF: irot/imir boxes), so dimensions and browser behavior are
//! identical to the original.

use crate::pixels::Format;
use anyhow::{Context, Result};
use image::ImageDecoder;
use std::io::Cursor;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Metadata {
    /// Embedded ICC profile, verbatim.
    pub icc: Option<Vec<u8>>,
    /// EXIF orientation 1..=8 (1 = none).
    pub orientation: u8,
    /// PNG chunks that affect color rendering, other than iCCP (sRGB, gAMA,
    /// cHRM, cICP), as (type, data) in file order.
    pub png_color_chunks: Vec<([u8; 4], Vec<u8>)>,
    /// More than one frame (APNG, animated WebP/AVIF/GIF).
    pub animated: bool,
    /// JPEG with 4 components (CMYK/YCCK).
    pub cmyk: bool,
}

pub const PNG_COLOR_CHUNKS: [[u8; 4]; 4] = [*b"sRGB", *b"gAMA", *b"cHRM", *b"cICP"];

impl Metadata {
    /// What to write into optimized output: an sRGB-equivalent ICC profile is
    /// dropped (untagged = sRGB in browsers), anything else is kept verbatim.
    pub fn for_output(&self) -> Metadata {
        let mut m = self.clone();
        // In PNG an iCCP overrides gAMA/cHRM; removing it would let those
        // take effect, so keep the profile whenever they are present.
        let png_overrides = m.png_color_chunks.iter().any(|(t, _)| t == b"gAMA" || t == b"cHRM");
        if !png_overrides && m.icc.as_deref().is_some_and(crate::metric::icc_is_srgb_equivalent) {
            m.icc = None;
        }
        m
    }

    pub fn orientation_exif(&self) -> Option<Vec<u8>> {
        (self.orientation > 1).then(|| minimal_exif(self.orientation))
    }
}

/// A little-endian TIFF block with a single IFD0 entry: Orientation (0x0112).
pub fn minimal_exif(orientation: u8) -> Vec<u8> {
    let mut v = Vec::with_capacity(26);
    v.extend_from_slice(b"II\x2a\x00");
    v.extend_from_slice(&8u32.to_le_bytes()); // IFD0 offset
    v.extend_from_slice(&1u16.to_le_bytes()); // one entry
    v.extend_from_slice(&0x0112u16.to_le_bytes()); // tag
    v.extend_from_slice(&3u16.to_le_bytes()); // SHORT
    v.extend_from_slice(&1u32.to_le_bytes()); // count
    v.extend_from_slice(&(orientation as u16).to_le_bytes());
    v.extend_from_slice(&[0, 0]); // value padding
    v.extend_from_slice(&0u32.to_le_bytes()); // no next IFD
    v
}

/// Iterate PNG chunks as (type, data) up to and including IEND.
pub fn png_chunks(data: &[u8]) -> impl Iterator<Item = ([u8; 4], &[u8])> {
    let mut i = 8;
    std::iter::from_fn(move || {
        if i + 12 > data.len() {
            return None;
        }
        let len = u32::from_be_bytes(data[i..i + 4].try_into().unwrap()) as usize;
        let ty: [u8; 4] = data[i + 4..i + 8].try_into().unwrap();
        let body = data.get(i + 8..i + 8 + len)?;
        i += 12 + len;
        Some((ty, body))
    })
}

/// Iterate RIFF/WebP chunks as (fourcc, data).
pub fn riff_chunks(data: &[u8]) -> impl Iterator<Item = ([u8; 4], &[u8])> {
    let mut i = 12;
    std::iter::from_fn(move || {
        if i + 8 > data.len() {
            return None;
        }
        let ty: [u8; 4] = data[i..i + 4].try_into().unwrap();
        let len = u32::from_le_bytes(data[i + 4..i + 8].try_into().unwrap()) as usize;
        let body = data.get(i + 8..i + 8 + len)?;
        i += 8 + len + (len & 1);
        Some((ty, body))
    })
}

/// Number of components in the first JPEG SOF segment.
pub(crate) fn jpeg_components(data: &[u8]) -> Option<u8> {
    let mut i = 2;
    while i + 4 <= data.len() {
        if data[i] != 0xFF {
            return None;
        }
        let m = data[i + 1];
        if m == 0xFF {
            i += 1;
            continue;
        }
        let len = u16::from_be_bytes([data[i + 2], data[i + 3]]) as usize;
        // SOF0..SOF15 except DHT (C4), JPG (C8), DAC (CC)
        if (0xC0..=0xCF).contains(&m) && !matches!(m, 0xC4 | 0xC8 | 0xCC) {
            return data.get(i + 9).copied();
        }
        if m == 0xDA {
            return None;
        }
        i += 2 + len;
    }
    None
}

/// GIF frame count (image descriptors), stopping at 2.
fn gif_is_animated(data: &[u8]) -> bool {
    image::codecs::gif::GifDecoder::new(Cursor::new(data))
        .map(|d| image::AnimationDecoder::into_frames(d).take(2).count() > 1)
        .unwrap_or(false)
}

pub fn extract(data: &[u8], fmt: Format) -> Result<Metadata> {
    let mut m = Metadata { orientation: 1, ..Default::default() };
    if fmt == Format::Avif {
        return crate::codecs::avif::metadata(data);
    }
    let mut dec = image::ImageReader::new(Cursor::new(data))
        .with_guessed_format()?
        .into_decoder()
        .context("reading metadata")?;
    m.icc = dec.icc_profile().ok().flatten().filter(|p| !p.is_empty());
    m.orientation = dec.orientation().map(|o| o.to_exif()).unwrap_or(1);
    match fmt {
        Format::Jpeg => m.cmyk = jpeg_components(data) == Some(4),
        Format::Png => {
            for (ty, body) in png_chunks(data) {
                if &ty == b"IDAT" {
                    break;
                }
                if &ty == b"acTL" {
                    m.animated = true;
                }
                if PNG_COLOR_CHUNKS.contains(&ty) {
                    m.png_color_chunks.push((ty, body.to_vec()));
                }
            }
        }
        Format::Webp => m.animated = riff_chunks(data).any(|(t, _)| &t == b"ANIM"),
        Format::Gif => m.animated = gif_is_animated(data),
        Format::Avif => unreachable!(),
    }
    Ok(m)
}

/// EXIF orientation → AVIF (transformFlags bits, irot angle, imir axis),
/// mirroring libavif's avifImageExtractExifOrientationToIrotImir.
pub fn orientation_to_irot_imir(o: u8) -> (bool, u8, bool, u8) {
    // (irot?, angle, imir?, axis)
    match o {
        2 => (false, 0, true, 1),
        3 => (true, 2, false, 0),
        4 => (false, 0, true, 0),
        5 => (true, 1, true, 0),
        6 => (true, 3, false, 0),
        7 => (true, 3, true, 0),
        8 => (true, 1, false, 0),
        _ => (false, 0, false, 0),
    }
}

pub fn irot_imir_to_orientation(irot: Option<u8>, imir: Option<u8>) -> u8 {
    (1..=8)
        .find(|&o| {
            let (r, a, m, x) = orientation_to_irot_imir(o);
            (if r { Some(a) } else { None }) == irot && (if m { Some(x) } else { None }) == imir
        })
        .unwrap_or(1)
}

/// Write a PNG chunk (length, type, data, CRC).
pub fn png_chunk(ty: &[u8; 4], body: &[u8]) -> Vec<u8> {
    let mut v = Vec::with_capacity(body.len() + 12);
    v.extend_from_slice(&(body.len() as u32).to_be_bytes());
    v.extend_from_slice(ty);
    v.extend_from_slice(body);
    let mut h = crc32fast::Hasher::new();
    h.update(ty);
    h.update(body);
    v.extend_from_slice(&h.finalize().to_be_bytes());
    v
}

/// Insert chunks right before the first IDAT.
pub fn png_insert_before_idat(png: &[u8], chunks: &[Vec<u8>]) -> Vec<u8> {
    if chunks.is_empty() {
        return png.to_vec();
    }
    let mut i = 8;
    while i + 8 <= png.len() {
        let len = u32::from_be_bytes(png[i..i + 4].try_into().unwrap()) as usize;
        if &png[i + 4..i + 8] == b"IDAT" {
            let mut out = Vec::with_capacity(png.len() + chunks.iter().map(Vec::len).sum::<usize>());
            out.extend_from_slice(&png[..i]);
            chunks.iter().for_each(|c| out.extend_from_slice(c));
            out.extend_from_slice(&png[i..]);
            return out;
        }
        i += 12 + len;
    }
    png.to_vec()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn minimal_exif_round_trips_through_image_crate() {
        for o in 1..=8u8 {
            let parsed = image::metadata::Orientation::from_exif_chunk(&minimal_exif(o)).unwrap();
            assert_eq!(parsed.to_exif(), o);
        }
    }

    #[test]
    fn avif_orientation_mapping_is_a_bijection() {
        for o in 1..=8u8 {
            let (r, a, m, x) = orientation_to_irot_imir(o);
            let back = irot_imir_to_orientation(r.then_some(a), m.then_some(x));
            assert_eq!(back, o);
        }
    }

    #[test]
    fn png_chunk_crc_matches_png_crate() {
        // IEND has a well-known CRC.
        assert_eq!(png_chunk(b"IEND", &[]), [0, 0, 0, 0, b'I', b'E', b'N', b'D', 0xAE, 0x42, 0x60, 0x82]);
    }
}
