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
    /// AVIF color signaling (nclx): primaries, transfer characteristics,
    /// matrix coefficients, as stored in the source.
    pub cicp: Option<[u16; 3]>,
    /// HDR gain map (Ultra HDR / ISO 21496-1 JPEG, AVIF `tmap`): only the SDR
    /// base image is decoded, so re-encoding would drop the HDR rendition.
    pub gain_map: bool,
    /// HDR AVIF: its PQ (16) or HLG (18) transfer characteristics.
    pub hdr_transfer: Option<u16>,
}

/// What imgopt can do with a source, given its format and metadata.
#[derive(Debug, PartialEq)]
pub enum Support {
    Full,
    /// Lossless recompression only (the reason is for readers of the code).
    LosslessOnly(&'static str),
    /// Leave the file alone, with this message.
    Unsupported(String),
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

    /// Every check that keeps a source from being (lossily) re-encoded.
    pub fn support(&self, fmt: Format) -> Support {
        use Support::*;
        if fmt == Format::Gif {
            return Unsupported("GIF is not supported yet".into());
        }
        if self.cmyk {
            return Unsupported("CMYK JPEG is not supported (re-encoding to RGB would change its colors)".into());
        }
        // HDR AVIF is decoded to 8-bit code values that the metric reads as
        // sRGB, so its scores would mean nothing; leave it alone.
        if let Some(transfer) = self.hdr_transfer {
            return Unsupported(format!("HDR AVIF (transfer characteristics {transfer}, PQ/HLG) is not supported"));
        }
        if self.gain_map {
            return Unsupported(format!(
                "{fmt:?} with an HDR gain map is not supported (re-encoding would drop the HDR version)"
            ));
        }
        // A gray (or other non-RGB) profile can't tag the RGB images the lossy
        // encoders write: browsers ignore it there and the tones shift, while
        // the metric only color-manages RGB profiles and sees nothing. PNG can
        // still be recompressed losslessly (oxipng keeps the color type and
        // profile).
        let non_rgb_icc = self.icc.as_deref().is_some_and(crate::metric::icc_is_non_rgb);
        if non_rgb_icc && fmt != Format::Png {
            return Unsupported(format!("{fmt:?} with a non-RGB (e.g. grayscale) ICC profile is not supported"));
        }
        // Only the first frame is decoded, so lossy paths would drop
        // animation. Animated PNG can still be recompressed losslessly.
        if self.animated && fmt != Format::Png {
            return Unsupported(format!("animated {fmt:?} is not supported yet"));
        }
        if self.animated {
            LosslessOnly("animated")
        } else if non_rgb_icc {
            LosslessOnly("non-RGB ICC profile")
        } else {
            Full
        }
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
    png_chunks_at(data).map(|(_, ty, body)| (ty, body))
}

/// PNG chunks as (offset of the chunk's length field, type, data).
fn png_chunks_at(data: &[u8]) -> impl Iterator<Item = (usize, [u8; 4], &[u8])> {
    let mut i = 8;
    std::iter::from_fn(move || {
        if i + 12 > data.len() {
            return None;
        }
        let at = i;
        let len = u32::from_be_bytes(data[i..i + 4].try_into().unwrap()) as usize;
        let ty: [u8; 4] = data[i + 4..i + 8].try_into().unwrap();
        let body = data.get(i + 8..i + 8 + len)?;
        i += 12 + len;
        Some((at, ty, body))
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

/// JPEG marker segments before the first scan, as (marker, payload after
/// the length field). Stops at SOS or at anything that isn't a marker.
pub(crate) fn jpeg_segments(data: &[u8]) -> impl Iterator<Item = (u8, &[u8])> {
    let mut i = 2;
    std::iter::from_fn(move || {
        while i + 4 <= data.len() {
            let m = data[i + 1];
            if data[i] != 0xFF || m == 0xDA {
                break;
            }
            if m == 0xFF {
                i += 1;
                continue;
            }
            let len = u16::from_be_bytes([data[i + 2], data[i + 3]]) as usize;
            let body = data.get(i + 4..(i + 2 + len).min(data.len())).unwrap_or_default();
            i += 2 + len;
            return Some((m, body));
        }
        i = data.len();
        None
    })
}

/// Number of components in the first JPEG SOF segment.
pub(crate) fn jpeg_components(data: &[u8]) -> Option<u8> {
    // SOF0..SOF15 except DHT (C4), JPG (C8), DAC (CC)
    jpeg_segments(data)
        .find(|(m, _)| (0xC0..=0xCF).contains(m) && !matches!(m, 0xC4 | 0xC8 | 0xCC))
        .and_then(|(_, body)| body.get(5).copied())
}

/// True if the JPEG's primary image announces an HDR gain map: an ISO 21496-1
/// APP2 block, or Adobe/Ultra HDR `hdrgm` XMP. (A bare MPF directory is not
/// enough: cameras use it for previews.)
pub(crate) fn jpeg_has_gain_map(data: &[u8]) -> bool {
    const ISO: &[u8] = b"urn:iso:std:iso:ts:21496:-1\0";
    const XMP: &[u8] = b"http://ns.adobe.com/xap/1.0/\0";
    const HDRGM: &[u8] = b"http://ns.adobe.com/hdr-gain-map/1.0/";
    jpeg_segments(data).any(|(m, body)| {
        (m == 0xE2 && body.starts_with(ISO))
            || (m == 0xE1 && body.starts_with(XMP) && body.windows(HDRGM.len()).any(|w| w == HDRGM))
    })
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
        Format::Jpeg => {
            m.cmyk = jpeg_components(data) == Some(4);
            m.gain_map = jpeg_has_gain_map(data);
        }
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

/// Any irot/imir combination (not only the 8 canonical ones above) as an
/// EXIF orientation, as libavif's avifImageIrotImirToExifOrientation does.
pub fn irot_imir_to_orientation(irot: Option<u8>, imir: Option<u8>) -> u8 {
    match (irot.unwrap_or(0) & 3, imir) {
        (0, None) => 1,
        (0, Some(0)) => 4,
        (0, Some(_)) => 2,
        (1, None) => 8,
        (1, Some(0)) => 5,
        (1, Some(_)) => 7,
        (2, None) => 3,
        (2, Some(0)) => 2,
        (2, Some(_)) => 4,
        (_, None) => 6,
        (_, Some(0)) => 7,
        (_, Some(_)) => 5,
    }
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
    let idat = png_chunks_at(png).find(|(_, ty, _)| ty == b"IDAT").map(|(at, _, _)| at);
    match idat {
        Some(i) if !chunks.is_empty() => {
            let mut out = Vec::with_capacity(png.len() + chunks.iter().map(Vec::len).sum::<usize>());
            out.extend_from_slice(&png[..i]);
            chunks.iter().for_each(|c| out.extend_from_slice(c));
            out.extend_from_slice(&png[i..]);
            out
        }
        _ => png.to_vec(),
    }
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
        // Non-canonical but valid combinations (other encoders write them).
        assert_eq!(irot_imir_to_orientation(Some(1), Some(1)), 7);
        assert_eq!(irot_imir_to_orientation(Some(3), Some(1)), 5);
        assert_eq!(irot_imir_to_orientation(Some(2), Some(0)), 2);
        assert_eq!(irot_imir_to_orientation(Some(0), Some(0)), 4);
    }

    #[test]
    fn detects_jpeg_gain_maps() {
        let seg = |marker: u8, body: &[u8]| {
            let mut v = vec![0xFF, marker];
            v.extend_from_slice(&((body.len() + 2) as u16).to_be_bytes());
            v.extend_from_slice(body);
            v
        };
        let jpeg = |segs: &[Vec<u8>]| [vec![0xFF, 0xD8], segs.concat(), vec![0xFF, 0xDA, 0, 2]].concat();
        let xmp = |s: &str| [b"http://ns.adobe.com/xap/1.0/\0".as_slice(), s.as_bytes()].concat();
        let ultra = xmp(r#"<rdf:Description xmlns:hdrgm="http://ns.adobe.com/hdr-gain-map/1.0/" hdrgm:Version="1.0"/>"#);
        assert!(jpeg_has_gain_map(&jpeg(&[seg(0xE1, &ultra)])));
        assert!(jpeg_has_gain_map(&jpeg(&[seg(0xE0, b"JFIF\0"), seg(0xE2, b"urn:iso:std:iso:ts:21496:-1\0\0\0\0\0")])));
        assert!(!jpeg_has_gain_map(&jpeg(&[seg(0xE1, &xmp("<x:xmpmeta/>")), seg(0xE2, b"MPF\0II*\0")])));
    }

    #[test]
    fn png_chunk_crc_matches_png_crate() {
        // IEND has a well-known CRC.
        assert_eq!(png_chunk(b"IEND", &[]), [0, 0, 0, 0, b'I', b'E', b'N', b'D', 0xAE, 0x42, 0x60, 0x82]);
    }
}
