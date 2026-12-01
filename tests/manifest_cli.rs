//! End-to-end: the manifest makes repeated runs idempotent.

use std::path::Path;
use std::process::Command;

fn imgopt(root: &Path, args: &[&str]) -> (String, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_imgopt"))
        .current_dir(root)
        .args(args)
        .output()
        .expect("run imgopt");
    let (o, e) = (String::from_utf8_lossy(&out.stdout).into_owned(), String::from_utf8_lossy(&out.stderr).into_owned());
    assert!(out.status.success(), "imgopt {args:?} failed:\n{o}\n{e}");
    (o, e)
}

/// A high-quality JPEG with enough texture that re-encoding at target 80 saves bytes.
fn write_photo(path: &Path, seed: u32) {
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

fn read(p: &Path) -> Vec<u8> {
    std::fs::read(p).unwrap()
}

#[test]
fn repeated_runs_do_not_recompress() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let a = root.join("img/a.jpg");
    let b = root.join("img/sub/b@2x.jpg");
    write_photo(&a, 1);
    write_photo(&b, 2);
    let a0 = read(&a);

    // First run: optimizes both, writes the manifest.
    let (_, err) = imgopt(root, &["optimize", "--in-place", "img"]);
    assert!(err.contains("2 optimized"), "{err}");
    let a1 = read(&a);
    assert!(a1.len() < a0.len());
    let m1 = std::fs::read_to_string(root.join(".image-optimizer.lock.json")).unwrap();
    assert!(m1.contains("\"img/a.jpg\"") && m1.contains("\"img/sub/b@2x.jpg\""), "{m1}");
    assert!(m1.contains("\"dpr\":2.0"), "DPR from file name should be recorded: {m1}");

    // Second run: nothing changes, byte for byte.
    let (out, err) = imgopt(root, &["optimize", "--in-place", "img"]);
    assert!(err.contains("0 optimized") && err.contains("2 already final"), "{err}");
    assert!(out.contains("unchanged since optimized"), "{out}");
    assert_eq!(read(&a), a1);
    assert_eq!(std::fs::read_to_string(root.join(".image-optimizer.lock.json")).unwrap(), m1);

    // Moving a file is recognized by content; prune drops the old path.
    std::fs::rename(&a, root.join("img/moved.jpg")).unwrap();
    let (out, _) = imgopt(root, &["optimize", "--in-place", "img"]);
    assert!(out.contains("same content as img/a.jpg"), "{out}");
    assert_eq!(read(&root.join("img/moved.jpg")), a1);
    let (out, _) = imgopt(root, &["manifest", "prune"]);
    assert!(out.contains("removed img/a.jpg"), "{out}");

    // A human edit makes the file eligible again.
    write_photo(&b, 3);
    let (out, _) = imgopt(root, &["manifest", "status", "img"]);
    assert!(out.contains("img/sub/b@2x.jpg  will be optimized"), "{out}");
    assert!(out.contains("img/moved.jpg  final (optimized)"), "{out}");
    let (_, err) = imgopt(root, &["optimize", "--in-place", "img"]);
    assert!(err.contains("1 optimized") && err.contains("1 already final"), "{err}");
}

#[test]
fn init_adopts_existing_files_untouched() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let a = root.join("assets/hero.jpg");
    write_photo(&a, 7);
    let before = read(&a);
    // node_modules and hidden directories are not scanned.
    write_photo(&root.join("node_modules/x/y.jpg"), 8);
    write_photo(&root.join(".cache/z.jpg"), 9);

    let (_, err) = imgopt(root, &["manifest", "init", "."]);
    assert!(err.contains("adopted 1 files"), "{err}");
    let (_, err) = imgopt(root, &["optimize", "--in-place", "."]);
    assert!(err.contains("0 optimized") && err.contains("1 already final"), "{err}");
    assert_eq!(read(&a), before);

    // --force overrides the manifest.
    let (_, err) = imgopt(root, &["optimize", "--in-place", "--force", "assets/hero.jpg"]);
    assert!(err.contains("1 optimized"), "{err}");
    assert_ne!(read(&a), before);
}

#[test]
fn dry_run_does_not_touch_files_or_manifest() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let a = root.join("a.jpg");
    write_photo(&a, 4);
    let before = read(&a);
    let (_, err) = imgopt(root, &["optimize", "a.jpg"]);
    assert!(err.contains("1 optimized") && err.contains("dry run"), "{err}");
    assert_eq!(read(&a), before);
    assert!(!root.join(".image-optimizer.lock.json").exists());
}
