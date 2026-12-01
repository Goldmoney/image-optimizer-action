use super::LossyCodec;
use crate::meta::Metadata;
use crate::pixels::Pixels;
use anyhow::{Result, bail};
use libwebp_sys as w;

pub struct WebpLossy;

fn encode(img: &Pixels, configure: impl FnOnce(&mut w::WebPConfig)) -> Result<Vec<u8>> {
    unsafe {
        let Ok(mut cfg) = w::WebPConfig::new() else { bail!("WebPConfigInit failed") };
        configure(&mut cfg);
        if w::WebPValidateConfig(&cfg) == 0 {
            bail!("invalid WebP config");
        }
        let Ok(mut pic) = w::WebPPicture::new() else { bail!("WebPPictureInit failed") };
        // ARGB import so the YUV conversion happens inside WebPEncode and honors
        // config.use_sharp_yuv (importing straight to YUV silently ignores it).
        pic.use_argb = 1;
        pic.width = img.width as i32;
        pic.height = img.height as i32;
        if w::WebPPictureImportRGBA(&mut pic, img.rgba.as_ptr(), (img.width * 4) as i32) == 0 {
            bail!("WebPPictureImportRGBA failed");
        }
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
        mux(encode(img, |c| {
            c.quality = q;
            // method 5 beat 4 at equal score; sharp YUV saves ~9% on 1× photos
            // (A/B on a corpus of real original uploads).
            c.method = 5;
            c.use_sharp_yuv = 1;
            c.alpha_quality = 100;
        })?, meta)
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
