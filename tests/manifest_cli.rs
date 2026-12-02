//! End-to-end: the manifest makes repeated runs idempotent.

mod common;

use common::write_photo;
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

#[test]
fn config_rules_ignore_and_cli_precedence() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    std::fs::create_dir_all(root.join(".github")).unwrap();
    std::fs::write(
        root.join(".github/image-optimizer.yml"),
        r#"
target: 80
ignore: ["vendor/**"]
rules:
  - paths: ["img/hero/**"]
    target: 75
  - paths: ["img/cdn/**"]
    losslessOnly: true
  - paths: ["img/legal/**"]
    skip: true
"#,
    )
    .unwrap();
    for (p, seed) in [("img/a.jpg", 1), ("img/hero/h.jpg", 2), ("img/cdn/c.jpg", 3), ("img/legal/l.jpg", 4), ("vendor/v.jpg", 5)] {
        write_photo(&root.join(p), seed);
    }
    let untouched: Vec<_> = ["img/cdn/c.jpg", "img/legal/l.jpg", "vendor/v.jpg"].iter().map(|p| read(&root.join(p))).collect();

    let (out, err) = imgopt(root, &["optimize", "--in-place", "img", "vendor"]);
    assert!(err.contains("2 optimized, 1 kept") && err.contains("1 ignored"), "{err}\n{out}");
    assert!(out.contains("img/legal/l.jpg  skipped by config"), "{out}");
    for (p, before) in ["img/cdn/c.jpg", "img/legal/l.jpg", "vendor/v.jpg"].iter().zip(&untouched) {
        assert_eq!(&read(&root.join(p)), before, "{p} should be untouched");
    }
    let m = std::fs::read_to_string(root.join(".image-optimizer.lock.json")).unwrap();
    let line = |k: &str| m.lines().find(|l| l.contains(&format!("\"{k}\""))).unwrap_or_else(|| panic!("{k} missing:\n{m}")).to_string();
    assert!(line("img/a.jpg").contains("\"target\":80.0"), "{m}");
    assert!(line("img/hero/h.jpg").contains("\"target\":75.0"), "{m}");
    assert!(line("img/cdn/c.jpg").contains("\"status\":\"kept\""), "{m}");
    assert!(!m.contains("vendor/") && !m.contains("img/legal/"), "{m}");

    // Command-line flags beat the config.
    write_photo(&root.join("img/hero/h2.jpg"), 6);
    imgopt(root, &["optimize", "--in-place", "--target", "85", "img/hero/h2.jpg"]);
    let m = std::fs::read_to_string(root.join(".image-optimizer.lock.json")).unwrap();
    assert!(m.lines().any(|l| l.contains("\"img/hero/h2.jpg\"") && l.contains("\"target\":85.0")), "{m}");

    // A broken config stops the run with a pointed message.
    std::fs::write(root.join(".github/image-optimizer.yml"), "rules:\n  - paths: ['a/**']\n    taget: 70\n").unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_imgopt")).current_dir(root).args(["optimize", "img"]).output().unwrap();
    assert!(!out.status.success());
    let e = String::from_utf8_lossy(&out.stderr);
    assert!(e.contains("image-optimizer.yml") && e.contains("taget"), "{e}");
}

#[test]
fn files_outside_root_are_optimized_but_not_recorded() {
    let repo = tempfile::tempdir().unwrap();
    let elsewhere = tempfile::tempdir().unwrap();
    let f = elsewhere.path().join("x.jpg");
    write_photo(&f, 11);
    let (_, err) = imgopt(repo.path(), &["optimize", f.to_str().unwrap()]);
    assert!(err.contains("1 optimized"), "{err}");
    let (_, err) = imgopt(repo.path(), &["optimize", "--in-place", f.to_str().unwrap()]);
    assert!(err.contains("1 optimized") && err.contains("not recorded in the manifest"), "{err}");
    let m = std::fs::read_to_string(repo.path().join(".image-optimizer.lock.json")).unwrap();
    assert!(!m.contains("x.jpg"), "{m}");
}

#[test]
fn moved_file_keeps_its_entry_when_a_new_file_takes_its_old_path() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write_photo(&root.join("img/hero.jpg"), 1);
    imgopt(root, &["optimize", "--in-place", "img"]);
    // Move the optimized file away and put a new photo at the old path.
    std::fs::rename(root.join("img/hero.jpg"), root.join("img/hero2.jpg")).unwrap();
    write_photo(&root.join("img/hero.jpg"), 2);
    let (out, err) = imgopt(root, &["optimize", "--in-place", "img"]);
    assert!(err.contains("1 optimized") && out.contains("img/hero2.jpg  same content as img/hero.jpg"), "{err}\n{out}");
    // Nothing is left to do: the moved file was recorded with its own content.
    let (out, err) = imgopt(root, &["optimize", "--in-place", "img"]);
    assert!(err.contains("0 optimized") && err.contains("2 already final"), "{err}\n{out}");
}

#[test]
fn directories_named_target_are_scanned() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write_photo(&root.join("public/target/a.jpg"), 1);
    let (_, err) = imgopt(root, &["manifest", "init", "."]);
    assert!(err.contains("adopted 1 files"), "{err}");
}

#[test]
fn out_dir_holds_every_input_not_just_the_optimized_ones() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write_photo(&root.join("img/a.jpg"), 1);
    write_photo(&root.join("img/b.jpg"), 2);
    let out = root.join("out");

    // A stale file from an earlier run, at a path this run keeps as it is.
    std::fs::create_dir_all(out.join("img")).unwrap();
    std::fs::write(out.join("img/b.jpg"), b"stale").unwrap();

    // Demanding savings no encode reaches: both are kept, and must still be mirrored.
    let (_, err) = imgopt(root, &["optimize", "--out-dir", "out", "--min-savings-pct", "99", "img"]);
    assert!(err.contains("2 kept"), "{err}");
    assert_eq!(read(&out.join("img/a.jpg")), read(&root.join("img/a.jpg")));
    assert_eq!(read(&out.join("img/b.jpg")), read(&root.join("img/b.jpg")));
}
