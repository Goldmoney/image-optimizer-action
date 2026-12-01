//! Dev helpers for building CDN test images.
//!
//!   cargo run --release --example testset_tools -- jpegli IN OUT QUALITY
//!   cargo run --release --example testset_tools -- p3 IN OUT
//!   cargo run --release --example testset_tools -- exif6 IN OUT
//!
//! `p3`: converts sRGB pixels to Display P3 and tags them with a P3 profile,
//! so the image looks identical when color-managed and shifts if the profile
//! is stripped. `exif6`: stores the image rotated 90° counter-clockwise with
//! EXIF orientation 6, so it looks upright only if orientation is honored.

use moxcms::{ColorProfile, Layout, TransformOptions};

fn jpegli(rgb: &[u8], w: usize, h: usize, q: f32, icc: Option<&[u8]>, app1: Option<&[u8]>) -> Vec<u8> {
    let mut c = jpegli::Compress::new(jpegli::ColorSpace::JCS_RGB);
    c.set_size(w, h);
    c.set_quality(q);
    c.set_chroma_sampling_pixel_sizes((1, 1), (1, 1));
    c.set_progressive_mode();
    c.set_optimize_coding(true);
    let mut s = c.start_compress(Vec::new()).unwrap();
    if let Some(a) = app1 {
        s.write_marker(jpegli::Marker::APP(1), a);
    }
    if let Some(p) = icc {
        s.write_icc_profile(p);
    }
    s.write_scanlines(rgb).unwrap();
    s.finish().unwrap()
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let img = image::open(&args[2]).expect("input").to_rgb8();
    let (w, h) = (img.width() as usize, img.height() as usize);
    let out = match args[1].as_str() {
        "jpegli" => jpegli(img.as_raw(), w, h, args[4].parse().unwrap(), None, None),
        "p3" => {
            let p3 = ColorProfile::new_display_p3();
            let t = ColorProfile::new_srgb()
                .create_transform_8bit(Layout::Rgb, &p3, Layout::Rgb, TransformOptions::default())
                .unwrap();
            let mut dst = vec![0u8; img.as_raw().len()];
            t.transform(img.as_raw(), &mut dst).unwrap();
            jpegli(&dst, w, h, 95.0, Some(&p3.encode().unwrap()), None)
        }
        "exif6" => {
            // Stored 90° CCW; orientation 6 ("rotate 90° CW to display") restores it.
            let stored = image::imageops::rotate270(&img);
            let mut exif = b"Exif\0\0".to_vec();
            exif.extend_from_slice(b"II\x2a\x00\x08\x00\x00\x00\x01\x00\x12\x01\x03\x00\x01\x00\x00\x00\x06\x00\x00\x00\x00\x00\x00\x00");
            jpegli(stored.as_raw(), stored.width() as usize, stored.height() as usize, 92.0, None, Some(&exif))
        }
        other => panic!("unknown command {other}"),
    };
    std::fs::write(&args[3], out).unwrap();
}
