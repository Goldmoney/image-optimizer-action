use super::LossyCodec;
use crate::meta::Metadata;
use crate::pixels::Pixels;
use anyhow::{Result, bail};
use libwebp_sys as w;
use std::sync::Mutex;

/// Lossy WebP (method 5, sharp YUV). The sharp RGB -> YUV conversion doesn't
/// depend on the quality and is about half of each encode, so it runs once per
/// image and every probe encodes a copy of the converted picture (byte-identical
/// to converting each time). An instance is meant for one image: the cached
/// picture is reused only while `encode` gets the same pixel buffer.
#[derive(Default)]
pub struct WebpLossy {
    yuv: Mutex<Option<Yuv>>,
}

/// The source converted to YUVA, and the identity of the pixels it came from.
struct Yuv {
    pic: w::WebPPicture,
    src: (*const u8, usize, usize, usize),
}

// SAFETY: the picture owns its buffers and is only used under the mutex.
unsafe impl Send for Yuv {}

impl Drop for Yuv {
    fn drop(&mut self) {
        unsafe { w::WebPPictureFree(&mut self.pic) }
    }
}

fn source_id(img: &Pixels) -> (*const u8, usize, usize, usize) {
    (img.rgba.as_ptr(), img.rgba.len(), img.width, img.height)
}

/// Import 8-bit RGBA as ARGB, so the YUV conversion happens inside libwebp and
/// honors sharp YUV (importing straight to YUV silently ignores it).
unsafe fn import(img: &Pixels) -> Result<w::WebPPicture> {
    unsafe {
        let Ok(mut pic) = w::WebPPicture::new() else { bail!("WebPPictureInit failed") };
        pic.use_argb = 1;
        pic.width = img.width as i32;
        pic.height = img.height as i32;
        if w::WebPPictureImportRGBA(&mut pic, img.rgba.as_ptr(), (img.width * 4) as i32) == 0 {
            w::WebPPictureFree(&mut pic);
            bail!("WebPPictureImportRGBA failed");
        }
        Ok(pic)
    }
}

/// Encode `pic` (consumed: freed before returning).
unsafe fn encode_picture(mut pic: w::WebPPicture, configure: impl FnOnce(&mut w::WebPConfig)) -> Result<Vec<u8>> {
    unsafe {
        let cfg = w::WebPConfig::new().ok().map(|mut c| {
            configure(&mut c);
            c
        });
        let Some(cfg) = cfg.filter(|c| w::WebPValidateConfig(c) != 0) else {
            w::WebPPictureFree(&mut pic);
            bail!("invalid WebP config");
        };
        let mut wr = std::mem::MaybeUninit::<w::WebPMemoryWriter>::uninit();
        w::WebPMemoryWriterInit(wr.as_mut_ptr());
        let mut wr = wr.assume_init();
        pic.writer = Some(w::WebPMemoryWrite);
        pic.custom_ptr = &mut wr as *mut _ as *mut _;
        let ok = w::WebPEncode(&cfg, &mut pic);
        w::WebPPictureFree(&mut pic);
        if ok == 0 {
            w::WebPMemoryWriterClear(&mut wr);
            bail!("WebPEncode failed (error {:?})", pic.error_code);
        }
        let out = std::slice::from_raw_parts(wr.mem, wr.size).to_vec();
        w::WebPMemoryWriterClear(&mut wr);
        Ok(out)
    }
}

fn encode(img: &Pixels, configure: impl FnOnce(&mut w::WebPConfig)) -> Result<Vec<u8>> {
    unsafe { encode_picture(import(img)?, configure) }
}

fn lossy_config(c: &mut w::WebPConfig, q: f32) {
    c.quality = q;
    // method 5 beat 4 at equal score; sharp YUV saves ~9% on 1× photos
    // (A/B on a corpus of real original uploads).
    c.method = 5;
    c.use_sharp_yuv = 1;
    c.alpha_quality = 100;
}

impl LossyCodec for WebpLossy {
    fn name(&self) -> &'static str {
        "webp"
    }
    fn range(&self) -> (f32, f32) {
        (0.0, 100.0)
    }
    fn start(&self) -> f32 {
        75.0
    }
    fn encode(&self, img: &Pixels, q: f32, meta: &Metadata) -> Result<Vec<u8>> {
        let mut cache = self.yuv.lock().unwrap_or_else(|e| e.into_inner());
        if cache.as_ref().is_none_or(|y| y.src != source_id(img)) {
            *cache = None;
            unsafe {
                let mut pic = import(img)?;
                // What WebPEncode does first with use_sharp_yuv = 1.
                if w::WebPPictureSharpARGBToYUVA(&mut pic) == 0 {
                    w::WebPPictureFree(&mut pic);
                    bail!("WebPPictureSharpARGBToYUVA failed");
                }
                *cache = Some(Yuv { pic, src: source_id(img) });
            }
        }
        let yuv = cache.as_ref().expect("filled above");
        let data = unsafe {
            // WebPEncode modifies its input (transparent-area cleanup): encode a copy.
            let Ok(mut pic) = w::WebPPicture::new() else { bail!("WebPPictureInit failed") };
            if w::WebPPictureCopy(&yuv.pic, &mut pic) == 0 {
                bail!("WebPPictureCopy failed");
            }
            encode_picture(pic, |c| lossy_config(c, q))?
        };
        mux(data, meta)
    }
}

/// Size of a fastest-effort lossless encode: a cheap upper bound used to
/// decide whether the (slow, method 6) real lossless encode is worth trying.
pub fn lossless_estimate(img: &Pixels) -> Result<usize> {
    Ok(encode(img, |c| {
        c.lossless = 1;
        c.quality = 0.0;
        c.method = 0;
        c.exact = 0;
    })?
    .len())
}

/// Stand-in for the Shopify/Oxygen image CDN's WebP output: libwebp at its
/// defaults (method 4, no sharp YUV, alpha kept), no metadata. Measured on
/// production assets it matches the CDN within a few % in bytes and ~1 point
/// of SSIMULACRA2; the knob is the CDN's `quality` URL parameter.
pub struct CdnWebp;

impl LossyCodec for CdnWebp {
    fn name(&self) -> &'static str {
        "cdn-webp"
    }
    fn range(&self) -> (f32, f32) {
        (20.0, 95.0)
    }
    fn start(&self) -> f32 {
        70.0
    }
    fn encode(&self, img: &Pixels, q: f32, _meta: &Metadata) -> Result<Vec<u8>> {
        encode(img, |c| {
            c.quality = q.round();
            c.method = 4;
            c.use_sharp_yuv = 0;
        })
    }
}

pub fn encode_lossless(img: &Pixels, meta: &Metadata) -> Result<Vec<u8>> {
    mux(
        encode(img, |c| {
            c.lossless = 1;
            c.quality = 100.0;
            c.method = 6;
            c.exact = 0;
        })?,
        meta,
    )
}

/// Wrap a bare WebP into an extended (VP8X) container with ICCP / EXIF chunks.
fn mux(webp: Vec<u8>, meta: &Metadata) -> Result<Vec<u8>> {
    let exif = meta.orientation_exif();
    if meta.icc.is_none() && exif.is_none() {
        return Ok(webp);
    }
    unsafe {
        let m = w::WebPMuxNew();
        if m.is_null() {
            bail!("WebPMuxNew failed");
        }
        let data = |v: &[u8]| w::WebPData { bytes: v.as_ptr(), size: v.len() };
        let mut ok = w::WebPMuxSetImage(m, &data(&webp), 1) == w::WebPMuxError::WEBP_MUX_OK;
        if let Some(icc) = &meta.icc {
            ok &= w::WebPMuxSetChunk(m, c"ICCP".as_ptr(), &data(icc), 1) == w::WebPMuxError::WEBP_MUX_OK;
        }
        if let Some(e) = &exif {
            ok &= w::WebPMuxSetChunk(m, c"EXIF".as_ptr(), &data(e), 1) == w::WebPMuxError::WEBP_MUX_OK;
        }
        let mut out = w::WebPData { bytes: std::ptr::null(), size: 0 };
        ok &= w::WebPMuxAssemble(m, &mut out) == w::WebPMuxError::WEBP_MUX_OK;
        let result = ok.then(|| std::slice::from_raw_parts(out.bytes, out.size).to_vec());
        w::WebPDataClear(&mut out);
        w::WebPMuxDelete(m);
        result.ok_or_else(|| anyhow::anyhow!("WebP mux failed"))
    }
}

/// True if the RIFF container holds a VP8L (lossless) bitstream.
pub fn is_lossless(data: &[u8]) -> bool {
    let mut i = 12;
    while i + 8 <= data.len() {
        let fourcc = &data[i..i + 4];
        if fourcc == b"VP8L" {
            return true;
        }
        if fourcc == b"VP8 " {
            return false;
        }
        let len = u32::from_le_bytes(data[i + 4..i + 8].try_into().unwrap()) as usize;
        i += 8 + len + (len & 1);
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    fn image(alpha: bool) -> Pixels {
        let (w, h) = (97, 61);
        let mut v = Vec::with_capacity(w * h * 4);
        for y in 0..h {
            for x in 0..w {
                let a = if alpha && (x + y) % 7 == 0 { (x * 3) as u8 } else { 255 };
                v.extend_from_slice(&[(x * 255 / w) as u8, (y * 255 / h) as u8, ((x ^ y) * 4) as u8, a]);
            }
        }
        Pixels::new(w, h, v)
    }

    #[test]
    fn cached_conversion_is_byte_identical() {
        for alpha in [false, true] {
            let img = image(alpha);
            let codec = WebpLossy::default();
            for q in [75.0, 30.0, 90.0, 52.0] {
                let fresh = encode(&img, |c| lossy_config(c, q)).unwrap();
                assert_eq!(codec.encode(&img, q, &Default::default()).unwrap(), fresh, "alpha={alpha} q={q}");
            }
            // A different image through the same instance is converted afresh.
            let other = image(!alpha);
            let fresh = encode(&other, |c| lossy_config(c, 75.0)).unwrap();
            assert_eq!(codec.encode(&other, 75.0, &Default::default()).unwrap(), fresh);
        }
    }
}
