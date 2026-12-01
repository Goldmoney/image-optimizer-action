//! Helpers shared by the integration tests.
#![allow(dead_code)] // each test crate uses a subset

use std::path::Path;

/// A high-quality JPEG with enough texture that re-encoding at target 80 saves bytes.
pub fn write_photo(path: &Path, seed: u32) {
    let (w, h) = (320u32, 240u32);
    let img = image::RgbImage::from_fn(w, h, |x, y| {
        let n = (x.wrapping_mul(73856093) ^ y.wrapping_mul(19349663) ^ seed.wrapping_mul(83492791)) % 23;
        image::Rgb([(x * 255 / w) as u8 + n as u8, (y * 255 / h) as u8, ((x + y + seed) % 200) as u8 + n as u8])
    });
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut buf = Vec::new();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut buf, 98).encode_image(&img).unwrap();
    std::fs::write(path, buf).unwrap();
}

/// Git's blob id for this content.
pub fn blob_sha(data: &[u8]) -> String {
    use sha1::{Digest, Sha1};
    let mut h = Sha1::new();
    h.update(format!("blob {}\0", data.len()).as_bytes());
    h.update(data);
    h.finalize().iter().map(|b| format!("{b:02x}")).collect()
}
