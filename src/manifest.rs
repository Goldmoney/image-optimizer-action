//! `.image-optimizer.lock.json`: which files are already in their final form.
//!
//! Lossy re-encoding is not idempotent: compressing an already-compressed
//! image against itself loses quality every time (a production site's
//! history showed scores falling from ~80 to ~50 after 3+ Calibre passes). The
//! manifest records the content hash of every file we produced or decided
//! to keep, so a file is only processed again when a human changes it.
//!
//! Format: sorted by path, one entry per line, so concurrent PRs touching
//! different images merge cleanly in git.

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::path::{Component, Path};

pub const DEFAULT_PATH: &str = ".image-optimizer.lock.json";
const VERSION: u32 = 1;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    /// We wrote this file.
    Optimized,
    /// We analyzed it and left it unchanged (savings below the threshold).
    Kept,
    /// Recorded as-is by `manifest init` without analysis.
    Adopted,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Entry {
    /// SHA-256 of the file content as committed.
    pub sha256: String,
    pub bytes: u64,
    pub status: Status,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub codec: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub q: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub target: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub dpr: Option<f32>,
    /// SSIMULACRA2 (display scale) of the written file vs the original.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub score: Option<f64>,
    /// Size of the human-committed original this entry was produced from.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub original_bytes: Option<u64>,
}

impl Entry {
    pub fn adopted(data: &[u8]) -> Entry {
        Entry {
            sha256: sha256_hex(data),
            bytes: data.len() as u64,
            status: Status::Adopted,
            codec: None,
            q: None,
            target: None,
            dpr: None,
            score: None,
            original_bytes: None,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Manifest {
    pub files: BTreeMap<String, Entry>,
}

#[derive(Debug, PartialEq)]
pub enum Decision {
    /// Content unchanged since we recorded it.
    Unchanged(Status),
    /// Same content is recorded under another path (moved or copied).
    CopyOf(String),
    /// New or edited by a human: optimize it.
    Process,
}

pub fn sha256_hex(data: &[u8]) -> String {
    let d = Sha256::digest(data);
    d.iter().map(|b| format!("{b:02x}")).collect()
}

/// Repo-relative path with forward slashes; rejects paths outside `root`.
pub fn key(root: &Path, path: &Path) -> Result<String> {
    let abs = std::path::absolute(path)?;
    let root = std::path::absolute(root)?;
    let rel = abs.strip_prefix(&root).with_context(|| format!("{} is outside {}", path.display(), root.display()))?;
    let mut parts = Vec::new();
    for c in rel.components() {
        match c {
            Component::Normal(s) => parts.push(s.to_str().context("non-UTF-8 path")?.to_string()),
            Component::CurDir => {}
            Component::ParentDir => {
                if parts.pop().is_none() {
                    bail!("{} is outside the repository", path.display());
                }
            }
            _ => bail!("unexpected path component in {}", path.display()),
        }
    }
    Ok(parts.join("/"))
}

#[derive(Serialize, Deserialize)]
struct OnDisk {
    version: u32,
    files: BTreeMap<String, Entry>,
}

impl Manifest {
    pub fn load(path: &Path) -> Result<Manifest> {
        let text = match std::fs::read_to_string(path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Manifest::default()),
            Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
        };
        Manifest::parse(&text, &path.display().to_string())
    }

    pub fn parse(text: &str, origin: &str) -> Result<Manifest> {
        let d: OnDisk =
            serde_json::from_str(text).with_context(|| format!("{origin} is not a valid manifest (merge conflict?)"))?;
        if d.version != VERSION {
            bail!("{origin}: unsupported manifest version {}", d.version);
        }
        Ok(Manifest { files: d.files })
    }

    /// Stable, merge-friendly JSON: one entry per line, sorted by path.
    pub fn to_string(&self) -> String {
        let mut s = format!("{{\n  \"version\": {VERSION},\n  \"files\": {{");
        for (i, (k, v)) in self.files.iter().enumerate() {
            s.push_str(if i == 0 { "\n" } else { ",\n" });
            s.push_str("    ");
            s.push_str(&serde_json::to_string(k).unwrap());
            s.push_str(": ");
            s.push_str(&serde_json::to_string(v).unwrap());
        }
        s.push_str(if self.files.is_empty() { "}\n}\n" } else { "\n  }\n}\n" });
        s
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        write_atomic(path, self.to_string().as_bytes())
    }

    pub fn decide(&self, key: &str, sha256: &str) -> Decision {
        if let Some(e) = self.files.get(key)
            && e.sha256 == sha256
        {
            return Decision::Unchanged(e.status);
        }
        match self.files.iter().find(|(_, e)| e.sha256 == sha256) {
            Some((other, _)) => Decision::CopyOf(other.clone()),
            None => Decision::Process,
        }
    }

    /// Record a moved/copied file under its new path with the same entry.
    pub fn record_copy(&mut self, key: &str, from: &str) {
        if let Some(e) = self.files.get(from).cloned() {
            self.files.insert(key.to_string(), e);
        }
    }

    /// Drop entries whose file no longer exists under `root`.
    pub fn prune(&mut self, root: &Path) -> Vec<String> {
        let gone: Vec<String> = self.files.keys().filter(|k| !root.join(k).is_file()).cloned().collect();
        for k in &gone {
            self.files.remove(k);
        }
        gone
    }
}

/// Write via a temp file in the same directory + rename, so a crash never
/// leaves a half-written image or manifest.
pub fn write_atomic(path: &Path, data: &[u8]) -> Result<()> {
    let dir = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    let name = path.file_name().context("no file name")?.to_string_lossy();
    let tmp = dir.join(format!(".{name}.imgopt-tmp"));
    std::fs::write(&tmp, data).with_context(|| format!("writing {}", tmp.display()))?;
    std::fs::rename(&tmp, path).with_context(|| format!("replacing {}", path.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(sha: &str, status: Status) -> Entry {
        Entry { sha256: sha.into(), status, ..Entry::adopted(b"") }
    }

    #[test]
    fn format_is_one_entry_per_line_and_round_trips() {
        let mut m = Manifest::default();
        m.files.insert("b/z.png".into(), entry("bb", Status::Kept));
        m.files.insert("a/x.jpg".into(), Entry { codec: Some("jpegli".into()), q: Some(57.0), ..entry("aa", Status::Optimized) });
        let s = m.to_string();
        let lines: Vec<&str> = s.lines().collect();
        assert!(lines[3].starts_with("    \"a/x.jpg\": {") && lines[3].ends_with("},"), "{s}");
        assert!(lines[4].starts_with("    \"b/z.png\": {") && lines[4].ends_with('}'), "{s}");
        let d: OnDisk = serde_json::from_str(&s).unwrap();
        assert_eq!(Manifest { files: d.files }, m);
        assert_eq!(Manifest::default().to_string(), "{\n  \"version\": 1,\n  \"files\": {}\n}\n");
    }

    #[test]
    fn decisions() {
        let mut m = Manifest::default();
        m.files.insert("img/a.png".into(), entry("h1", Status::Optimized));
        assert_eq!(m.decide("img/a.png", "h1"), Decision::Unchanged(Status::Optimized));
        assert_eq!(m.decide("img/a.png", "h2"), Decision::Process); // edited
        assert_eq!(m.decide("img/moved.png", "h1"), Decision::CopyOf("img/a.png".into()));
        assert_eq!(m.decide("img/new.png", "h3"), Decision::Process);
        m.record_copy("img/moved.png", "img/a.png");
        assert_eq!(m.decide("img/moved.png", "h1"), Decision::Unchanged(Status::Optimized));
    }

    #[test]
    fn keys_are_repo_relative_with_forward_slashes() {
        let root = Path::new("/repo");
        assert_eq!(key(root, Path::new("/repo/a/b.png")).unwrap(), "a/b.png");
        assert_eq!(key(root, Path::new("/repo/a/../c.png")).unwrap(), "c.png");
        assert!(key(root, Path::new("/elsewhere/c.png")).is_err());
        assert!(key(root, Path::new("/repo/../c.png")).is_err());
    }

    #[test]
    fn missing_manifest_is_empty_and_garbage_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(Manifest::load(&dir.path().join("none.json")).unwrap(), Manifest::default());
        let p = dir.path().join("bad.json");
        std::fs::write(&p, "<<<<<<< HEAD\n").unwrap();
        assert!(format!("{:#}", Manifest::load(&p).unwrap_err()).contains("merge conflict"));
    }
}
