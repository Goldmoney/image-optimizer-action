//! Dev tool: how far an ICC profile is from sRGB. `cargo run --example icc_check -- FILE.icc`
use moxcms::{ColorProfile, Layout, TransformOptions};
fn main() {
    let icc = std::fs::read(std::env::args().nth(1).expect("icc file")).unwrap();
    let p = ColorProfile::new_from_slice(&icc).unwrap();
    println!("class {:?} space {:?} pcs {:?} intent {:?}", p.profile_class, p.color_space, p.pcs, p.rendering_intent);
    println!("r {:?}\ng {:?}\nb {:?}\nwp {:?}", p.red_colorant, p.green_colorant, p.blue_colorant, p.white_point);
    println!("trc {:?}", p.red_trc);
    let s = ColorProfile::new_srgb();
    println!("srgb r {:?}\nsrgb g {:?}\nsrgb b {:?}", s.red_colorant, s.green_colorant, s.blue_colorant);
    let t = p.create_transform_16bit(Layout::Rgba, &s, Layout::Rgba, TransformOptions::default()).unwrap();
    let steps = [0u16, 4096, 16384, 32768, 49152, 61440, 65535];
    let (mut worst, mut at) = (0u16, [0u16; 3]);
    for r in steps { for g in steps { for b in steps {
        let src = [r, g, b, 65535];
        let mut dst = [0u16; 4];
        t.transform(&src, &mut dst).unwrap();
        for c in 0..3 { let d = src[c].abs_diff(dst[c]); if d > worst { worst = d; at = [r, g, b]; } }
    }}}
    println!("max deviation {worst}/65535 = {:.2} 8-bit steps at {at:?}", worst as f32 / 257.0);
}
