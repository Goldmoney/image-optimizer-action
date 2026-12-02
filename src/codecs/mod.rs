//! Encoders. Every lossy encoder exposes a single scalar "quality knob" where a
//! higher value means higher fidelity; the search treats it as roughly
//! monotonic but never trusts that without scoring.

pub mod avif;
pub mod jpeg;
pub mod png;
pub mod webp;

use crate::meta::Metadata;
use crate::pixels::{Format, Pixels};
use anyhow::Result;

pub trait LossyCodec: Sync {
    /// Short identifier used in reports, e.g. "jpegli".
    fn name(&self) -> &'static str;
    /// Inclusive range of the quality knob.
    fn range(&self) -> (f32, f32);
    /// Where the search starts; a decent prior saves iterations.
    fn start(&self) -> f32;
    /// Encode `img` at knob value `q`, writing `meta` (ICC, orientation,
    /// color chunks) into the output.
    fn encode(&self, img: &Pixels, q: f32, meta: &Metadata) -> Result<Vec<u8>>;
}

pub enum Lossless {
    Encoded(Vec<u8>),
    /// Not tried: a fast estimate (this many bytes) says it can't win.
    Skipped { estimate: usize },
    NotApplicable,
}

/// WebP lossless at full effort takes minutes on large photos and never wins
/// there, so for WebP it runs after the lossy search, gated on its result.
pub fn lossless_runs_last(fmt: Format) -> bool {
    fmt == Format::Webp
}

/// A lossless re-encode in the same format (score is by definition 100).
/// `best_lossy`: size of the best lossy result so far (see `lossless_runs_last`).
pub fn lossless(fmt: Format, img: &Pixels, original: &[u8], meta: &Metadata, best_lossy: Option<usize>) -> Result<Lossless> {
    Ok(match fmt {
        Format::Png => Lossless::Encoded(png::lossless(original, meta)?),
        // Lossless WebP of a photo is huge and slow; only try it when the
        // source was lossless (VP8L) to begin with, and only if a fast
        // lossless estimate says it could beat the best lossy result.
        Format::Webp if webp::is_lossless(original) => {
            let estimate = webp::lossless_estimate(img)?;
            // Full effort typically lands 10-20% under the fastest-effort size.
            if best_lossy.is_none_or(|b| (estimate as f64) * 0.8 < b as f64) {
                Lossless::Encoded(webp::encode_lossless(img, meta)?)
            } else {
                Lossless::Skipped { estimate }
            }
        }
        _ => Lossless::NotApplicable,
    })
}

/// The lossy strategies to try for a given input format.
pub fn lossy_for(fmt: Format, img: &Pixels, avif_speed: i32, png_lossy: bool) -> Vec<Box<dyn LossyCodec>> {
    match fmt {
        // 4:4:4 only: on a corpus of real original uploads jpegli at 4:2:0 lost on 30/39
        // images at target 80 (up to 1.8x larger); trying both saved 1.0% for
        // +64% search time.
        Format::Jpeg => vec![Box::new(jpeg::Jpegli { subsample: false })],
        Format::Webp => vec![Box::new(webp::WebpLossy::default())],
        Format::Avif => vec![Box::new(avif::Avif { speed: avif_speed })],
        Format::Png => {
            // Also for images that already fit a palette: libimagequant uses the
            // fewest colors that meet the quality, so a 254-color image can drop
            // to far fewer (measured, 11.1 KB lossless vs 4.3 KB at a score of
            // 90). The target keeps it honest. Tiny images aren't worth it.
            if !png_lossy || img.width * img.height < 64 * 64 {
                vec![]
            } else {
                vec![Box::new(png::Palette::new(true)), Box::new(png::Palette::new(false))]
            }
        }
        Format::Gif => vec![],
    }
}

/// Calibre image-actions defaults, used as the benchmark baseline.
pub fn calibre_baseline(fmt: Format, img: &Pixels, avif_speed: i32) -> Option<(Box<dyn LossyCodec>, f32)> {
    match fmt {
        Format::Jpeg => Some((Box::new(jpeg::Jpegli { subsample: true }), 85.0)),
        Format::Webp => Some((Box::new(webp::WebpLossy::default()), 85.0)),
        Format::Avif => Some((Box::new(avif::Avif { speed: avif_speed }), 75.0)),
        Format::Png if img.count_colors(256) > 256 => Some((Box::new(png::Palette::new(true)), 80.0)),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::meta::{self, Metadata};

    fn test_image(alpha: bool) -> Pixels {
        crate::pixels::test_image(96, 64, |x, _| if alpha && x < 16 { 128 } else { 255 })
    }

    fn p3_meta(orientation: u8) -> Metadata {
        Metadata {
            icc: Some(moxcms::ColorProfile::new_display_p3().encode().unwrap()),
            orientation,
            ..Default::default()
        }
    }

    fn assert_meta_survives(name: &str, out: &[u8], want: &Metadata) {
        let fmt = Format::sniff(out).unwrap_or_else(|| panic!("{name}: not an image"));
        let got = meta::extract(out, fmt).unwrap_or_else(|e| panic!("{name}: {e:#}"));
        assert_eq!(got.icc, want.icc, "{name}: ICC profile lost or changed");
        assert_eq!(got.orientation, want.orientation, "{name}: orientation lost");
        // And the pixels still decode at the stored (unrotated) size.
        let (px, _) = Pixels::decode(out).unwrap();
        assert_eq!((px.width, px.height), (96, 64), "{name}: dimensions changed");
    }

    #[test]
    fn lossy_encoders_keep_icc_and_orientation() {
        let img = test_image(false);
        for o in [1u8, 6, 3] {
            let m = p3_meta(o);
            let codecs: Vec<Box<dyn LossyCodec>> = vec![
                Box::new(jpeg::Jpegli { subsample: false }),
                Box::new(jpeg::Jpegli { subsample: true }),
                Box::new(webp::WebpLossy::default()),
                Box::new(avif::Avif { speed: 9 }),
                Box::new(png::Palette::new(true)),
            ];
            for c in codecs {
                let out = c.encode(&img, 80.0, &m).unwrap();
                assert_meta_survives(&format!("{} o={o}", c.name()), &out, &m);
            }
        }
    }

    #[test]
    fn avif_encodes_transparency() {
        let img = test_image(true);
        let out = avif::Avif { speed: 9 }.encode(&img, 70.0, &Default::default()).expect("AVIF with alpha");
        let back = avif::decode(&out).unwrap();
        assert!(back.has_alpha());
        // Alpha is coded losslessly.
        assert!(back.rgba.chunks_exact(4).zip(img.rgba.chunks_exact(4)).all(|(a, b)| a[3] == b[3]));
    }

    #[test]
    fn avif_keeps_color_signaling() {
        let m = Metadata { cicp: Some([12, 13, 6]), ..Default::default() }; // Display P3, sRGB transfer
        let out = avif::Avif { speed: 9 }.encode(&test_image(false), 80.0, &m).unwrap();
        let got = meta::extract(&out, Format::Avif).unwrap().cicp.unwrap();
        assert_eq!((got[0], got[1]), (12, 13), "primaries/transfer lost: {got:?}");
        let plain = avif::Avif { speed: 9 }.encode(&test_image(false), 80.0, &Default::default()).unwrap();
        assert_eq!(meta::extract(&plain, Format::Avif).unwrap().cicp.map(|c| (c[0], c[1])), Some((2, 2)));
    }

    #[test]
    fn jpegli_chroma_subsampling_is_applied() {
        // SOF0/SOF2 component specs: (id, sampling byte, table) after 6 header bytes.
        fn sampling(jpg: &[u8]) -> Vec<u8> {
            let (_, sof) = meta::jpeg_segments(jpg).find(|(m, _)| matches!(m, 0xC0 | 0xC2)).unwrap();
            let n = sof[5] as usize;
            (0..n).map(|c| sof[7 + 3 * c]).collect()
        }
        let img = test_image(false);
        let full = jpeg::Jpegli { subsample: false }.encode(&img, 80.0, &Default::default()).unwrap();
        let sub = jpeg::Jpegli { subsample: true }.encode(&img, 80.0, &Default::default()).unwrap();
        assert_eq!(sampling(&full), [0x11, 0x11, 0x11]);
        assert_eq!(sampling(&sub), [0x22, 0x11, 0x11]);
    }

    #[test]
    fn webp_with_alpha_keeps_metadata() {
        let m = p3_meta(8);
        let out = webp::WebpLossy::default().encode(&test_image(true), 80.0, &m).unwrap();
        assert_meta_survives("webp+alpha", &out, &m);
        assert!(Pixels::decode(&out).unwrap().0.has_alpha());
        let out = webp::encode_lossless(&test_image(true), &m).unwrap();
        assert_meta_survives("webp lossless+alpha", &out, &m);
    }

    #[test]
    fn png_lossless_keeps_color_chunks_and_drops_text() {
        // Build a PNG with gAMA, cHRM, tEXt and an EXIF orientation of 6.
        let img = test_image(false);
        let mut src = Vec::new();
        {
            let mut enc = ::png::Encoder::new(&mut src, 96, 64);
            enc.set_color(::png::ColorType::Rgba);
            enc.set_depth(::png::BitDepth::Eight);
            enc.set_source_gamma(::png::ScaledFloat::new(1.0 / 2.2));
            enc.add_text_chunk("Comment".into(), "secret".into()).unwrap();
            let mut w = enc.write_header().unwrap();
            w.write_chunk(::png::chunk::ChunkType(*b"cHRM"), &[0u8; 32]).unwrap();
            w.write_chunk(::png::chunk::ChunkType(*b"eXIf"), &meta::minimal_exif(6)).unwrap();
            w.write_image_data(&img.rgba).unwrap();
        }
        let m = meta::extract(&src, Format::Png).unwrap();
        assert_eq!(m.orientation, 6);
        let kinds: Vec<_> = m.png_color_chunks.iter().map(|(t, _)| t).collect();
        assert_eq!(kinds, [b"gAMA", b"cHRM"]);

        let out = png::lossless(&src, &m).unwrap();
        let chunks: Vec<[u8; 4]> = meta::png_chunks(&out).map(|(t, _)| t).collect();
        assert!(chunks.contains(b"gAMA") && chunks.contains(b"cHRM"), "{chunks:?}");
        assert!(!chunks.contains(b"tEXt"), "text chunk should be stripped");
        assert_eq!(meta::extract(&out, Format::Png).unwrap().orientation, 6);

        // Palette path writes the same color chunks.
        let out = png::Palette::new(false).encode(&img, 90.0, &m).unwrap();
        let got = meta::extract(&out, Format::Png).unwrap();
        assert_eq!(got.png_color_chunks, m.png_color_chunks);
        assert_eq!(got.orientation, 6);
    }

    #[test]
    fn detects_animation_and_cmyk() {
        // APNG: acTL before IDAT.
        let mut apng = Vec::new();
        {
            let mut enc = ::png::Encoder::new(&mut apng, 8, 8);
            enc.set_color(::png::ColorType::Rgba);
            enc.set_animated(2, 0).unwrap();
            let mut w = enc.write_header().unwrap();
            w.write_image_data(&[0u8; 8 * 8 * 4]).unwrap();
            w.write_image_data(&[255u8; 8 * 8 * 4]).unwrap();
        }
        let m = meta::extract(&apng, Format::Png).unwrap();
        assert!(m.animated);
        // Lossless recompression keeps it animated (acTL/fcTL/fdAT kept).
        let out = png::lossless(&apng, &m).unwrap();
        assert!(meta::extract(&out, Format::Png).unwrap().animated, "APNG lost its animation");

        // CMYK JPEG: SOF0 with 4 components; a 3-component one is not CMYK.
        let sof = |n: u8| {
            let mut j = vec![0xFF, 0xD8, 0xFF, 0xC0, 0x00, 8 + 3 * n, 8, 0, 8, 0, 8, n];
            for c in 1..=n {
                j.extend_from_slice(&[c, 0x11, 0]);
            }
            j
        };
        assert_eq!(meta::jpeg_components(&sof(4)), Some(4));
        assert_eq!(meta::jpeg_components(&sof(3)), Some(3));
        // A real encoder output is RGB/YCbCr.
        let jpg = jpeg::Jpegli { subsample: false }.encode(&test_image(false), 80.0, &Default::default()).unwrap();
        assert!(!meta::extract(&jpg, Format::Jpeg).unwrap().cmyk);
    }
}

