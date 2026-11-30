use super::LossyCodec;
use crate::pixels::Pixels;
use anyhow::{Result, bail};
use libavif_sys as a;
use std::ffi::CString;

/// libavif + libaom with `tune=iq` (aom's still-image tune, optimized for
/// SSIMULACRA2). 8-bit 4:4:4 so text/UI edges aren't chroma-smeared; the
/// search will tell us whether 4:2:0 would be cheaper at equal score.
pub struct Avif {
    pub speed: i32,
}

struct Guard<T>(*mut T, unsafe extern "C" fn(*mut T));
impl<T> Drop for Guard<T> {
    fn drop(&mut self) {
        unsafe { (self.1)(self.0) }
    }
}

fn check(r: a::avifResult, what: &str) -> Result<()> {
    if r != a::AVIF_RESULT_OK {
        bail!("{what} failed (avifResult {r})");
    }
    Ok(())
}

impl LossyCodec for Avif {
    fn name(&self) -> &'static str {
        "avif-aom"
    }
    fn range(&self) -> (f32, f32) {
        // q=100 switches libavif to lossless, which rejects tune=iq and is
        // never competitive for photos anyway.
        (0.0, 99.0)
    }
    fn start(&self) -> f32 {
        65.0
    }
    fn encode(&self, img: &Pixels, q: f32) -> Result<Vec<u8>> {
        unsafe {
            let image = Guard(
                a::avifImageCreate(img.width as u32, img.height as u32, 8, a::AVIF_PIXEL_FORMAT_YUV444),
                a::avifImageDestroy,
            );
            let mut rgb: a::avifRGBImage = std::mem::zeroed();
            a::avifRGBImageSetDefaults(&mut rgb, image.0);
            rgb.format = a::AVIF_RGB_FORMAT_RGBA;
            rgb.pixels = img.rgba.as_ptr() as *mut u8;
            rgb.rowBytes = (img.width * 4) as u32;
            check(a::avifImageRGBToYUV(image.0, &rgb), "RGBToYUV")?;

            let enc = Guard(a::avifEncoderCreate(), a::avifEncoderDestroy);
            let e = &mut *enc.0;
            e.codecChoice = a::AVIF_CODEC_CHOICE_AOM;
            e.speed = self.speed;
            e.quality = q.round() as i32;
            e.qualityAlpha = 100;
            e.maxThreads = 1; // parallelism comes from processing images concurrently
            let (k, v) = (CString::new("tune")?, CString::new("iq")?);
            check(a::avifEncoderSetCodecSpecificOption(enc.0, k.as_ptr(), v.as_ptr()), "tune=iq")?;

            let mut out: a::avifRWData = std::mem::zeroed();
            let r = a::avifEncoderWrite(enc.0, image.0, &mut out);
            if r != a::AVIF_RESULT_OK {
                a::avifRWDataFree(&mut out);
                check(r, "avifEncoderWrite")?;
            }
            let v = std::slice::from_raw_parts(out.data, out.size).to_vec();
            a::avifRWDataFree(&mut out);
            Ok(v)
        }
    }
}

pub fn decode(data: &[u8]) -> Result<Pixels> {
    unsafe {
        let dec = Guard(a::avifDecoderCreate(), a::avifDecoderDestroy);
        (*dec.0).codecChoice = a::AVIF_CODEC_CHOICE_AOM;
        let image = Guard(a::avifImageCreateEmpty(), a::avifImageDestroy);
        check(a::avifDecoderReadMemory(dec.0, image.0, data.as_ptr(), data.len()), "avif decode")?;
        let mut rgb: a::avifRGBImage = std::mem::zeroed();
        a::avifRGBImageSetDefaults(&mut rgb, image.0);
        rgb.format = a::AVIF_RGB_FORMAT_RGBA;
        rgb.depth = 8;
        check(a::avifRGBImageAllocatePixels(&mut rgb), "alloc")?;
        let r = a::avifImageYUVToRGB(image.0, &mut rgb);
        let (w, h) = (rgb.width as usize, rgb.height as usize);
        let mut px = Vec::with_capacity(w * h * 4);
        if r == a::AVIF_RESULT_OK {
            for y in 0..h {
                let row = std::slice::from_raw_parts(rgb.pixels.add(y * rgb.rowBytes as usize), w * 4);
                px.extend_from_slice(row);
            }
        }
        a::avifRGBImageFreePixels(&mut rgb);
        check(r, "YUVToRGB")?;
        Ok(Pixels { width: w, height: h, rgba: px })
    }
}
