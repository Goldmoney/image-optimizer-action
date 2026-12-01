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
    /// Granularity of the knob (search stops when the bracket is this narrow).
    fn step(&self) -> f32 {
        1.0
    }
    /// Encode `img` at knob value `q`, writing `meta` (ICC, orientation,
    /// color chunks) into the output.
    fn encode(&self, img: &Pixels, q: f32, meta: &Metadata) -> Result<Vec<u8>>;
    fn decode(&self, data: &[u8]) -> Result<Pixels> {
        Ok(Pixels::decode(data)?.0)
    }
}

/// A lossless re-encode in the same format (score is by definition 100).
pub fn lossless(fmt: Format, img: &Pixels, original: &[u8], meta: &Metadata) -> Option<Result<Vec<u8>>> {
    match fmt {
        Format::Png => Some(png::lossless(original, meta)),
        // Lossless WebP of a photo is huge and slow; only try it when the
        // source was lossless (VP8L) to begin with.
        Format::Webp if webp::is_lossless(original) => Some(webp::encode_lossless(img, meta)),
        _ => None,
    }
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
            // Images that already fit a palette gain nothing from quantization
            // except risk; tiny images aren't worth it either.
            if !png_lossy || img.count_colors(256) <= 256 || img.width * img.height < 64 * 64 {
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
        Format::Jpeg => Some((Box::new(jpeg::Jpegli { subsample: true }), 85.0)),
        Format::Webp => Some((Box::new(webp::WebpLossy::default()), 85.0)),
        Format::Avif => Some((Box::new(avif::Avif { speed: avif_speed }), 75.0)),
        Format::Png if img.count_colors(256) > 256 => Some((Box::new(png::Palette { dither: true }), 80.0)),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::meta::{self, Metadata};

    fn test_image(alpha: bool) -> Pixels {
        let (w, h) = (96, 64);
        let mut v = Vec::with_capacity(w * h * 4);
        for y in 0..h {
            for x in 0..w {
                let a = if alpha && x < 16 { 128 } else { 255 };
                v.extend_from_slice(&[(x * 255 / w) as u8, (y * 255 / h) as u8, ((x ^ y) * 4) as u8, a]);
            }
        }
        Pixels::new(w, h, v)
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
                Box::new(png::Palette { dither: true }),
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
        // SOF0/SOF2 component specs: (id, sampling byte, table) after 8 header bytes.
        fn sampling(jpg: &[u8]) -> Vec<u8> {
            let i = jpg.windows(2).position(|w| w == [0xFF, 0xC2] || w == [0xFF, 0xC0]).unwrap();
            let n = jpg[i + 9] as usize;
            (0..n).map(|c| jpg[i + 11 + 3 * c]).collect()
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
        let out = png::Palette { dither: false }.encode(&img, 90.0, &m).unwrap();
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

