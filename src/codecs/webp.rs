use super::LossyCodec;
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
    fn encode(&self, img: &Pixels, q: f32) -> Result<Vec<u8>> {
        encode(img, |c| {
            c.quality = q;
            // Spike knobs for A/B runs (IMGOPT_WEBP_METHOD, IMGOPT_WEBP_SHARP_YUV).
            c.method = std::env::var("IMGOPT_WEBP_METHOD").ok().and_then(|v| v.parse().ok()).unwrap_or(5);
            c.use_sharp_yuv = std::env::var("IMGOPT_WEBP_SHARP_YUV").ok().and_then(|v| v.parse().ok()).unwrap_or(1);
            c.alpha_quality = 100;
        })
    }
}

pub fn encode_lossless(img: &Pixels) -> Result<Vec<u8>> {
    encode(img, |c| {
        c.lossless = 1;
        c.quality = 100.0;
        c.method = 6;
        c.exact = 0;
    })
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
