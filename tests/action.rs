//! `imgopt action` against a mock GitHub API.

use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};

#[derive(Default)]
struct State {
    /// (method, url, body)
    log: Vec<(String, String, Value)>,
    blobs: HashMap<String, Vec<u8>>,
    /// path → blob sha of the last tree created
    tree: HashMap<String, String>,
    /// PR files API response
    pr_files: Vec<Value>,
    /// manifest content at the PR head (None → 404)
    head_manifest: Option<Vec<u8>>,
    comments: Vec<Value>,
    comment_status: u16,
    refs: HashMap<String, String>,
    pulls: Vec<Value>,
    ref_patch_status: u16,
}

fn respond(st: &mut State, method: &str, url: &str, body: &Value, base: &str) -> (u16, Value, Option<String>) {
    let path = url.split('?').next().unwrap();
    let q = url.split_once('?').map(|x| x.1).unwrap_or("");
    let r = "/repos/acme/site";
    match (method, path) {
        ("GET", p) if p == format!("{r}/pulls/1/files") => {
            // Two pages, to exercise pagination.
            let (a, b) = st.pr_files.split_at(st.pr_files.len() / 2);
            if q.contains("page=2") {
                (200, json!(b), None)
            } else {
                (200, json!(a), Some(format!("<{base}{r}/pulls/1/files?per_page=100&page=2>; rel=\"next\"")))
            }
        }
        ("GET", p) if p.starts_with(&format!("{r}/contents/")) => match &st.head_manifest {
            Some(m) => (200, json!({ "sha": "m1", "content": B64.encode(m) }), None),
            None => (404, json!({ "message": "Not Found" }), None),
        },
        ("POST", p) if p == format!("{r}/git/blobs") => {
            let sha = format!("blob{}", st.blobs.len());
            st.blobs.insert(sha.clone(), B64.decode(body["content"].as_str().unwrap()).unwrap());
            (201, json!({ "sha": sha }), None)
        }
        ("GET", p) if p.starts_with(&format!("{r}/git/commits/")) => (200, json!({ "tree": { "sha": "basetree" } }), None),
        ("POST", p) if p == format!("{r}/git/trees") => {
            assert_eq!(body["base_tree"], "basetree");
            st.tree = body["tree"]
                .as_array()
                .unwrap()
                .iter()
                .map(|e| (e["path"].as_str().unwrap().to_string(), e["sha"].as_str().unwrap().to_string()))
                .collect();
            (201, json!({ "sha": "newtree" }), None)
        }
        ("POST", p) if p == format!("{r}/git/commits") => {
            assert_eq!(body["tree"], "newtree");
            (201, json!({ "sha": "c0ffee0000000000000000000000000000000000" }), None)
        }
        ("PATCH", p) if p.starts_with(&format!("{r}/git/refs/heads/")) => {
            let name = p.trim_start_matches(&format!("{r}/git/refs/heads/")).to_string();
            if st.ref_patch_status != 200 {
                return (st.ref_patch_status, json!({ "message": "Update is not a fast forward" }), None);
            }
            st.refs.insert(name, body["sha"].as_str().unwrap().to_string());
            (200, json!({}), None)
        }
        ("GET", p) if p.starts_with(&format!("{r}/git/ref/heads/")) => {
            let name = p.trim_start_matches(&format!("{r}/git/ref/heads/"));
            match st.refs.get(name) {
                Some(s) => (200, json!({ "object": { "sha": s } }), None),
                None => (404, json!({ "message": "Not Found" }), None),
            }
        }
        ("POST", p) if p == format!("{r}/git/refs") => {
            let name = body["ref"].as_str().unwrap().trim_start_matches("refs/heads/").to_string();
            st.refs.insert(name, body["sha"].as_str().unwrap().to_string());
            (201, json!({}), None)
        }
        ("GET", p) if p == format!("{r}/pulls") => (200, json!(st.pulls), None),
        ("POST", p) if p == format!("{r}/pulls") => {
            let pr = json!({ "number": 7, "html_url": "https://github.com/acme/site/pull/7", "body": body["body"] });
            st.pulls.push(pr.clone());
            (201, pr, None)
        }
        ("PATCH", p) if p == format!("{r}/pulls/7") => (200, json!({ "number": 7, "html_url": "https://github.com/acme/site/pull/7" }), None),
        ("GET", p) if p == format!("{r}/issues/1/comments") => (200, json!(st.comments), None),
        ("POST", p) if p == format!("{r}/issues/1/comments") => {
            if st.comment_status != 200 {
                return (st.comment_status, json!({ "message": "Resource not accessible by integration" }), None);
            }
            let c = json!({ "id": 100 + st.comments.len(), "body": body["body"] });
            st.comments.push(c.clone());
            (201, c, None)
        }
        ("PATCH", p) if p.starts_with(&format!("{r}/issues/comments/")) => {
            let id: u64 = p.rsplit('/').next().unwrap().parse().unwrap();
            for c in st.comments.iter_mut() {
                if c["id"].as_u64() == Some(id) {
                    c["body"] = body["body"].clone();
                }
            }
            (200, json!({ "id": id }), None)
        }
        _ => panic!("unexpected request {method} {url}"),
    }
}

fn mock() -> (String, Arc<Mutex<State>>) {
    let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
    let base = format!("http://127.0.0.1:{}", server.server_addr().to_ip().unwrap().port());
    let st = Arc::new(Mutex::new(State { comment_status: 200, ref_patch_status: 200, ..Default::default() }));
    let (st2, base2) = (st.clone(), base.clone());
    std::thread::spawn(move || {
        for mut req in server.incoming_requests() {
            let mut text = String::new();
            req.as_reader().read_to_string(&mut text).unwrap();
            let body: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
            let (method, url) = (req.method().to_string(), req.url().to_string());
            assert_eq!(req.headers().iter().find(|h| h.field.equiv("Authorization")).unwrap().value, "Bearer t0ken");
            let (code, out, link) = {
                let mut s = st2.lock().unwrap();
                s.log.push((method.clone(), url.clone(), body.clone()));
                respond(&mut s, &method, &url, &body, &base2)
            };
            let mut resp = tiny_http::Response::from_string(out.to_string())
                .with_status_code(code)
                .with_header(tiny_http::Header::from_bytes("Content-Type", "application/json").unwrap());
            if let Some(l) = link {
                resp = resp.with_header(tiny_http::Header::from_bytes("Link", l).unwrap());
            }
            let _ = req.respond(resp);
        }
    });
    (base, st)
}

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

struct Run {
    stdout: String,
    summary: String,
    outputs: String,
}

fn run_action(ws: &Path, api: &str, event_name: &str, event: Value, extra: &[(&str, &str)]) -> Run {
    let dir = ws.parent().unwrap();
    let ev = dir.join("event.json");
    std::fs::write(&ev, event.to_string()).unwrap();
    let (summary, outputs) = (dir.join("summary.md"), dir.join("outputs.txt"));
    let _ = std::fs::remove_file(&summary);
    let _ = std::fs::remove_file(&outputs);
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_imgopt"));
    cmd.arg("action")
        .current_dir(ws)
        .env_clear()
        .env("GITHUB_WORKSPACE", ws)
        .env("GITHUB_EVENT_NAME", event_name)
        .env("GITHUB_EVENT_PATH", &ev)
        .env("GITHUB_REPOSITORY", "acme/site")
        .env("GITHUB_API_URL", api)
        .env("GITHUB_SHA", "basesha")
        .env("GITHUB_REF", "refs/heads/main")
        .env("GITHUB_STEP_SUMMARY", &summary)
        .env("GITHUB_OUTPUT", &outputs)
        .env("INPUT_GITHUB-TOKEN", "t0ken");
    for (k, v) in extra {
        cmd.env(k, v);
    }
    let out = cmd.output().unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(out.status.success(), "action failed:\n{stdout}\n{}", String::from_utf8_lossy(&out.stderr));
    Run {
        stdout,
        summary: std::fs::read_to_string(&summary).unwrap_or_default(),
        outputs: std::fs::read_to_string(&outputs).unwrap_or_default(),
    }
}

fn pr_event(head_repo: &str) -> Value {
    json!({ "pull_request": {
        "number": 1,
        "head": { "sha": "headsha", "ref": "feature/new-hero", "repo": { "full_name": head_repo } },
        "base": { "repo": { "full_name": "acme/site" } }
    }})
}

fn workspace() -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path().join("ws");
    write_photo(&ws.join("img/hero@2x.jpg"), 1);
    write_photo(&ws.join("img/other.jpg"), 2); // not part of the PR
    std::fs::write(ws.join("README.md"), "hi").unwrap();
    (dir, ws)
}

fn pr_files() -> Vec<Value> {
    vec![
        json!({ "filename": "img/hero@2x.jpg", "status": "added" }),
        json!({ "filename": "README.md", "status": "modified" }),
        json!({ "filename": "img/deleted.png", "status": "removed" }),
        json!({ "filename": "img/missing-in-checkout.png", "status": "added" }),
    ]
}

#[test]
fn same_repo_pr_commits_once_then_is_idempotent() {
    let (_d, ws) = workspace();
    let (api, st) = mock();
    st.lock().unwrap().pr_files = pr_files();
    let before = std::fs::read(ws.join("img/hero@2x.jpg")).unwrap();

    let r = run_action(&ws, &api, "pull_request", pr_event("acme/site"), &[]);
    if std::env::var_os("SHOW_REPORT").is_some() {
        println!("===== summary (same-repo PR) =====\n{}\n===== stdout =====\n{}", r.summary, r.stdout);
    }
    let (tree, blobs, refs) = {
        let s = st.lock().unwrap();
        (s.tree.clone(), s.blobs.clone(), s.refs.clone())
    };
    // Only the PR's image and the manifest are committed.
    let mut paths: Vec<_> = tree.keys().cloned().collect();
    paths.sort();
    assert_eq!(paths, [".image-optimizer.lock.json", "img/hero@2x.jpg"]);
    let optimized = &blobs[&tree["img/hero@2x.jpg"]];
    assert!(optimized.len() < before.len() && optimized.starts_with(&[0xFF, 0xD8]));
    let manifest = String::from_utf8(blobs[&tree[".image-optimizer.lock.json"]].clone()).unwrap();
    assert!(manifest.contains("\"img/hero@2x.jpg\"") && manifest.contains("\"status\":\"optimized\""), "{manifest}");
    assert!(!manifest.contains("other.jpg"), "files outside the PR must not be touched");
    assert_eq!(refs["feature/new-hero"], "c0ffee0000000000000000000000000000000000");
    // The checkout itself is not modified (the commit goes through the API).
    assert_eq!(std::fs::read(ws.join("img/hero@2x.jpg")).unwrap(), before);

    assert!(r.outputs.contains("optimized=1") && r.outputs.contains("committed=true"), "{}", r.outputs);
    assert!(r.summary.contains("Optimized **1** image:"), "{}", r.summary);
    assert!(r.summary.contains("| `img/hero@2x.jpg` |") && r.summary.contains("Committed the optimized files to `feature/new-hero`"), "{}", r.summary);
    let comment = st.lock().unwrap().comments[0]["body"].as_str().unwrap().to_string();
    assert!(comment.starts_with("<!-- image-optimizer-action -->") && comment.contains("img/hero@2x.jpg"));

    // Next run on the new head: the checkout now has the optimized file and
    // manifest. Nothing to commit, and the same comment is updated.
    std::fs::write(ws.join("img/hero@2x.jpg"), optimized).unwrap();
    std::fs::write(ws.join(".image-optimizer.lock.json"), &manifest).unwrap();
    st.lock().unwrap().head_manifest = Some(manifest.into_bytes());
    let n_before = st.lock().unwrap().log.len();
    let r = run_action(&ws, &api, "pull_request", pr_event("acme/site"), &[]);
    let s = st.lock().unwrap();
    let writes: Vec<_> = s.log[n_before..].iter().filter(|(m, u, _)| m != "GET" && !u.contains("/issues/")).collect();
    assert!(writes.is_empty(), "second run must not commit: {writes:?}");
    assert_eq!(s.comments.len(), 1, "comment must be updated, not duplicated");
    assert!(s.comments[0]["body"].as_str().unwrap().contains("already optimized"));
    assert!(r.outputs.contains("optimized=0") && r.outputs.contains("committed=false"));
}

#[test]
fn fork_pr_reports_without_writing() {
    let (_d, ws) = workspace();
    let (api, st) = mock();
    {
        let mut s = st.lock().unwrap();
        s.pr_files = pr_files();
        s.comment_status = 403; // read-only token on fork PRs
    }
    let r = run_action(&ws, &api, "pull_request", pr_event("someone/site"), &[]);
    if std::env::var_os("SHOW_REPORT").is_some() {
        println!("===== summary (fork PR) =====\n{}", r.summary);
    }
    let s = st.lock().unwrap();
    assert!(s.log.iter().all(|(m, u, _)| m == "GET" || u.contains("/issues/1/comments")), "no git writes on forks: {:?}", s.log);
    assert!(r.summary.contains("**1** image can be optimized") && !r.summary.contains("Optimized **"), "{}", r.summary);
    assert!(r.summary.contains("comes from a fork") && r.summary.contains("imgopt optimize --in-place img/hero@2x.jpg"), "{}", r.summary);
    assert!(r.stdout.contains("::warning::Could not update the pull request comment (expected for pull requests from forks"), "{}", r.stdout);
    assert!(r.outputs.contains("committed=false"));
}

#[test]
fn branch_moved_during_run_is_not_an_error() {
    let (_d, ws) = workspace();
    let (api, st) = mock();
    {
        let mut s = st.lock().unwrap();
        s.pr_files = pr_files();
        s.ref_patch_status = 422;
    }
    let r = run_action(&ws, &api, "pull_request", pr_event("acme/site"), &[]);
    assert!(r.summary.contains("The branch moved while the action was running"), "{}", r.summary);
    assert!(r.outputs.contains("committed=false"));
}

#[test]
fn manual_run_scans_everything_and_opens_a_pull_request() {
    let (_d, ws) = workspace();
    let (api, st) = mock();
    let r = run_action(&ws, &api, "workflow_dispatch", json!({ "repository": { "default_branch": "main" } }), &[]);
    {
        let s = st.lock().unwrap();
        let mut paths: Vec<_> = s.tree.keys().cloned().collect();
        paths.sort();
        assert_eq!(paths, [".image-optimizer.lock.json", "img/hero@2x.jpg", "img/other.jpg"]);
        assert_eq!(s.refs["image-optimizer/optimize"], "c0ffee0000000000000000000000000000000000");
        let pr_post = s.log.iter().find(|(m, u, _)| m == "POST" && u.ends_with("/pulls")).expect("PR created");
        assert_eq!(pr_post.2["base"], "main");
        assert_eq!(pr_post.2["head"], "image-optimizer/optimize");
        assert!(pr_post.2["body"].as_str().unwrap().contains("Optimized **2** images"));
    }
    assert!(r.outputs.contains("pull-request-url=https://github.com/acme/site/pull/7"), "{}", r.outputs);

    // A second manual run before merging force-updates the same branch and PR.
    let r = run_action(&ws, &api, "workflow_dispatch", json!({ "repository": { "default_branch": "main" } }), &[]);
    let s = st.lock().unwrap();
    assert_eq!(s.pulls.len(), 1, "existing PR is reused");
    assert!(s.log.iter().any(|(m, u, b)| m == "PATCH" && u.ends_with("/git/refs/heads/image-optimizer/optimize") && b["force"] == true));
    assert!(r.outputs.contains("committed=true"));
}

#[test]
fn bad_inputs_fail_with_a_clear_message() {
    let (_d, ws) = workspace();
    let out = Command::new(env!("CARGO_BIN_EXE_imgopt"))
        .arg("action")
        .env_clear()
        .env("GITHUB_WORKSPACE", &ws)
        .env("INPUT_GITHUB-TOKEN", "x")
        .env("INPUT_SCOPE", "everything")
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("input `scope` must be auto, changed or all"));
}
