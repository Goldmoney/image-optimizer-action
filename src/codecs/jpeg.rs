use super::LossyCodec;
use crate::meta::Metadata;
use crate::pixels::Pixels;
use anyhow::{Result, anyhow};

/// libjxl's jpegli (BSD-3) via the `jpegli` crate: progressive, optimized
/// Huffman, adaptive quantization. Output is a baseline-compatible JPEG.
pub struct Jpegli {
    /// 4:2:0 chroma subsampling (else 4:4:4).
    pub subsample: bool,
}

impl LossyCodec for Jpegli {
    fn name(&self) -> &'static str {
        if self.subsample { "jpegli-420" } else { "jpegli" }
    }
    fn range(&self) -> (f32, f32) {
        (10.0, 100.0)
    }
    fn start(&self) -> f32 {
        80.0
    }
    fn encode(&self, img: &Pixels, q: f32, meta: &Metadata) -> Result<Vec<u8>> {
        // JPEG has no alpha; callers only send opaque images here.
        let rgb: Vec<u8> = img.rgba.chunks_exact(4).flat_map(|p| [p[0], p[1], p[2]]).collect();
        let (w, h) = (img.width, img.height);
        let subsample = self.subsample;
        std::panic::catch_unwind(move || -> std::io::Result<Vec<u8>> {
            let mut c = jpegli::Compress::new(jpegli::ColorSpace::JCS_RGB);
            c.set_size(w, h);
            c.set_quality(q);
            if subsample {
                c.set_chroma_sampling_pixel_sizes((2, 2), (2, 2));
            } else {
                c.set_chroma_sampling_pixel_sizes((1, 1), (1, 1));
            }
            c.set_progressive_mode();
            c.set_optimize_coding(true);
            let mut s = c.start_compress(Vec::new())?;
            if let Some(exif) = meta.orientation_exif() {
                s.write_marker(jpegli::Marker::APP(1), &[b"Exif\0\0".as_slice(), &exif].concat());
            }
            if let Some(icc) = &meta.icc {
                s.write_icc_profile(icc);
            }
            s.write_scanlines(&rgb)?;
            s.finish()
        })
        .map_err(|_| anyhow!("jpegli panicked"))?
        .map_err(Into::into)
    }
}
