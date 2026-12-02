//! `imgopt action` against a mock GitHub API.

mod common;

use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};

use common::{blob_sha, write_photo};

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
    /// Blob uploads to fail with a 502 before they start succeeding.
    blob_failures: u32,
    /// The checkout; the commit's tree listing is computed from it (the
    /// default checkout is the commit), with `tree_override` on top.
    ws: PathBuf,
    /// path → blob sha (or None: absent) where the commit differs from the checkout.
    tree_override: HashMap<String, Option<String>>,
}

/// Recursive tree listing of the workspace, as GET /git/trees?recursive=1.
fn listing(st: &State) -> Vec<Value> {
    fn walk(dir: &Path, root: &Path, out: &mut Vec<(String, String)>) {
        for e in std::fs::read_dir(dir).unwrap() {
            let p = e.unwrap().path();
            if p.is_dir() {
                walk(&p, root, out);
            } else {
                let key = p.strip_prefix(root).unwrap().to_str().unwrap().to_string();
                out.push((key, blob_sha(&std::fs::read(&p).unwrap())));
            }
        }
    }
    let mut files = Vec::new();
    walk(&st.ws, &st.ws, &mut files);
    let mut map: HashMap<String, String> = files.into_iter().collect();
    for (k, v) in &st.tree_override {
        match v {
            Some(sha) => map.insert(k.clone(), sha.clone()),
            None => map.remove(k),
        };
    }
    map.into_iter().map(|(path, sha)| json!({ "path": path, "mode": "100644", "type": "blob", "sha": sha })).collect()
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
            if st.blob_failures > 0 {
                st.blob_failures -= 1;
                return (502, json!({ "message": "Server Error" }), None);
            }
            let sha = format!("blob{}", st.blobs.len());
            st.blobs.insert(sha.clone(), B64.decode(body["content"].as_str().unwrap()).unwrap());
            (201, json!({ "sha": sha }), None)
        }
        ("GET", p) if p.starts_with(&format!("{r}/git/commits/")) => (200, json!({ "tree": { "sha": "basetree" } }), None),
        ("GET", p) if p == format!("{r}/git/trees/basetree") => {
            assert!(q.contains("recursive=1"));
            (200, json!({ "sha": "basetree", "tree": listing(st), "truncated": false }), None)
        }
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
            let pr = json!({
                "number": 7,
                "html_url": "https://github.com/acme/site/pull/7",
                "body": body["body"],
                "base": { "ref": body["base"] }
            });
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

fn mock(ws: &Path) -> (String, Arc<Mutex<State>>) {
    let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
    let base = format!("http://127.0.0.1:{}", server.server_addr().to_ip().unwrap().port());
    let st = Arc::new(Mutex::new(State { comment_status: 200, ref_patch_status: 200, ws: ws.to_path_buf(), ..Default::default() }));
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

struct Run {
    stdout: String,
    summary: String,
    outputs: String,
}

/// `imgopt action` in `ws` with a minimal GitHub environment and `event` as
/// the payload.
fn action_cmd(ws: &Path, api: &str, event_name: &str, event: Value) -> Command {
    let ev = ws.parent().unwrap().join("event.json");
    std::fs::write(&ev, event.to_string()).unwrap();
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
        .env("INPUT_GITHUB-TOKEN", "t0ken");
    cmd
}

fn run_action(ws: &Path, api: &str, event_name: &str, event: Value, extra: &[(&str, &str)]) -> Run {
    let dir = ws.parent().unwrap();
    let (summary, outputs) = (dir.join("summary.md"), dir.join("outputs.txt"));
    let _ = std::fs::remove_file(&summary);
    let _ = std::fs::remove_file(&outputs);
    let out = action_cmd(ws, api, event_name, event)
        .env("GITHUB_REF", "refs/heads/main")
        .env("GITHUB_STEP_SUMMARY", &summary)
        .env("GITHUB_OUTPUT", &outputs)
        .envs(extra.iter().copied())
        .output()
        .unwrap();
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

fn pr_files(ws: &Path) -> Vec<Value> {
    let hero = blob_sha(&std::fs::read(ws.join("img/hero@2x.jpg")).unwrap());
    vec![
        json!({ "filename": "img/hero@2x.jpg", "status": "added", "sha": hero }),
        json!({ "filename": "README.md", "status": "modified", "sha": blob_sha(b"hi") }),
        json!({ "filename": "img/deleted.png", "status": "removed", "sha": null }),
        json!({ "filename": "img/missing-in-checkout.png", "status": "added", "sha": "0123" }),
    ]
}

/// The PR branch as the event saw it; its tree also has a file the checkout lacks.
fn pr_head(st: &Arc<Mutex<State>>) {
    let mut s = st.lock().unwrap();
    s.refs.insert("feature/new-hero".into(), "headsha".into());
    s.tree_override.insert("img/missing-in-checkout.png".into(), Some("0123".into()));
}

#[test]
fn same_repo_pr_commits_once_then_is_idempotent() {
    let (_d, ws) = workspace();
    let (api, st) = mock(&ws);
    st.lock().unwrap().pr_files = pr_files(&ws);
    pr_head(&st);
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
    st.lock().unwrap().pr_files = pr_files(&ws); // the head now has the optimized blob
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
    let (api, st) = mock(&ws);
    {
        let mut s = st.lock().unwrap();
        s.pr_files = pr_files(&ws);
        s.refs.insert("feature/new-hero".into(), "headsha".into());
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
    let (api, st) = mock(&ws);
    {
        let mut s = st.lock().unwrap();
        s.pr_files = pr_files(&ws);
        s.refs.insert("feature/new-hero".into(), "headsha".into());
        s.ref_patch_status = 422;
    }
    let r = run_action(&ws, &api, "pull_request", pr_event("acme/site"), &[]);
    assert!(r.summary.contains("The branch moved while the action was running"), "{}", r.summary);
    assert!(r.outputs.contains("committed=false"));
}

#[test]
fn manual_run_scans_everything_and_opens_a_pull_request() {
    let (_d, ws) = workspace();
    let (api, st) = mock(&ws);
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

#[test]
fn renamed_image_in_pr_is_recorded_under_its_new_path() {
    let (_d, ws) = workspace();
    let (api, st) = mock(&ws);
    st.lock().unwrap().pr_files = pr_files(&ws);
    pr_head(&st);
    // First run optimizes img/hero@2x.jpg and records it.
    run_action(&ws, &api, "pull_request", pr_event("acme/site"), &[]);
    let (manifest, optimized) = {
        let s = st.lock().unwrap();
        let m = s.blobs[&s.tree[".image-optimizer.lock.json"]].clone();
        (String::from_utf8(m).unwrap(), s.blobs[&s.tree["img/hero@2x.jpg"]].clone())
    };
    // A later PR only renames the (already optimized) file.
    std::fs::remove_file(ws.join("img/hero@2x.jpg")).unwrap();
    std::fs::write(ws.join("img/renamed@2x.jpg"), &optimized).unwrap();
    std::fs::write(ws.join(".image-optimizer.lock.json"), &manifest).unwrap();
    {
        let mut s = st.lock().unwrap();
        s.head_manifest = Some(manifest.clone().into_bytes());
        s.pr_files = vec![json!({ "filename": "img/renamed@2x.jpg", "status": "renamed", "previous_filename": "img/hero@2x.jpg" })];
        s.tree.clear();
    }
    let r = run_action(&ws, &api, "pull_request", pr_event("acme/site"), &[]);
    let s = st.lock().unwrap();
    assert_eq!(s.tree.keys().collect::<Vec<_>>(), [".image-optimizer.lock.json"], "only the manifest changes: {}", r.summary);
    let m = String::from_utf8(s.blobs[&s.tree[".image-optimizer.lock.json"]].clone()).unwrap();
    let line = |m: &str, k: &str| m.lines().find(|l| l.contains(&format!("\"{k}\""))).map(|l| l.split_once(": ").unwrap().1.trim_end_matches(',').to_string());
    assert_eq!(line(&m, "img/renamed@2x.jpg"), line(&manifest, "img/hero@2x.jpg"), "{m}");
    assert!(line(&m, "img/renamed@2x.jpg").is_some(), "{m}");
    assert!(line(&m, "img/hero@2x.jpg").is_none(), "the old path's entry goes with the rename: {m}");
}

#[test]
fn pr_that_only_deletes_an_image_drops_its_manifest_entry() {
    let (_d, ws) = workspace();
    let (api, st) = mock(&ws);
    // A full run records both images.
    run_action(&ws, &api, "workflow_dispatch", json!({ "repository": { "default_branch": "main" } }), &[]);
    let manifest = {
        let s = st.lock().unwrap();
        String::from_utf8(s.blobs[&s.tree[".image-optimizer.lock.json"]].clone()).unwrap()
    };
    assert!(manifest.contains("\"img/other.jpg\""), "{manifest}");
    // A PR deletes img/other.jpg and nothing else.
    std::fs::remove_file(ws.join("img/other.jpg")).unwrap();
    std::fs::write(ws.join(".image-optimizer.lock.json"), &manifest).unwrap();
    {
        let mut s = st.lock().unwrap();
        s.head_manifest = Some(manifest.clone().into_bytes());
        s.pr_files = vec![json!({ "filename": "img/other.jpg", "status": "removed" })];
        s.tree.clear();
        s.refs.insert("feature/new-hero".into(), "headsha".into());
    }
    let r = run_action(&ws, &api, "pull_request", pr_event("acme/site"), &[]);
    let s = st.lock().unwrap();
    assert_eq!(s.tree.keys().collect::<Vec<_>>(), [".image-optimizer.lock.json"], "{}", r.stdout);
    let m = String::from_utf8(s.blobs[&s.tree[".image-optimizer.lock.json"]].clone()).unwrap();
    assert!(!m.contains("\"img/other.jpg\"") && m.contains("\"img/hero@2x.jpg\""), "{m}");
    assert!(r.outputs.contains("committed=true"), "{}", r.outputs);
}

#[test]
fn full_run_drops_entries_for_images_no_longer_in_the_repository() {
    let (_d, ws) = workspace();
    let (api, st) = mock(&ws);
    run_action(&ws, &api, "workflow_dispatch", json!({ "repository": { "default_branch": "main" } }), &[]);
    // Merge the bot's PR into the checkout, then delete an image without the action.
    {
        let s = st.lock().unwrap();
        for (path, sha) in &s.tree {
            std::fs::write(ws.join(path), &s.blobs[sha]).unwrap();
        }
    }
    std::fs::remove_file(ws.join("img/other.jpg")).unwrap();
    st.lock().unwrap().tree.clear();
    let r = run_action(&ws, &api, "workflow_dispatch", json!({ "repository": { "default_branch": "main" } }), &[]);
    let s = st.lock().unwrap();
    assert_eq!(s.tree.keys().collect::<Vec<_>>(), [".image-optimizer.lock.json"], "{}", r.stdout);
    let m = String::from_utf8(s.blobs[&s.tree[".image-optimizer.lock.json"]].clone()).unwrap();
    assert!(!m.contains("\"img/other.jpg\"") && m.contains("\"img/hero@2x.jpg\""), "{m}");
    assert!(r.summary.contains("drops 1 manifest entry for images no longer in the repository"), "{}", r.summary);
}

#[test]
fn scope_all_on_a_pull_request_commits_to_the_pr_branch() {
    let (_d, ws) = workspace();
    let (api, st) = mock(&ws);
    st.lock().unwrap().pr_files = pr_files(&ws);
    pr_head(&st);
    let r = run_action(&ws, &api, "pull_request", pr_event("acme/site"), &[("INPUT_SCOPE", "all")]);
    let s = st.lock().unwrap();
    let mut paths: Vec<_> = s.tree.keys().cloned().collect();
    paths.sort();
    assert_eq!(paths, [".image-optimizer.lock.json", "img/hero@2x.jpg", "img/other.jpg"]);
    assert_eq!(s.refs.get("feature/new-hero").map(String::as_str), Some("c0ffee0000000000000000000000000000000000"));
    assert!(!s.refs.contains_key("image-optimizer/optimize"), "must not push the merge checkout to the bot branch");
    assert!(s.log.iter().all(|(m, u, _)| !(m == "POST" && u.ends_with("/pulls"))), "no pull request is opened");
    assert!(s.log.iter().any(|(m, u, _)| m == "GET" && u.contains("/git/commits/headsha")), "parent is the PR head");
    assert!(r.outputs.contains("committed=true"), "{}", r.outputs);
}

#[test]
fn transient_api_errors_are_retried() {
    let (_d, ws) = workspace();
    let (api, st) = mock(&ws);
    st.lock().unwrap().blob_failures = 1;
    let r = run_action(&ws, &api, "workflow_dispatch", json!({ "repository": { "default_branch": "main" } }), &[]);
    assert!(r.stdout.contains("retrying in 1s"), "{}", r.stdout);
    assert!(r.outputs.contains("committed=true"), "{}", r.outputs);
    assert_eq!(st.lock().unwrap().tree.len(), 3);
}

#[test]
fn checkout_that_is_not_the_pr_head_is_not_committed() {
    // E.g. `pull_request_target`, whose default checkout is the base branch:
    // the PR changed the image, the checkout still has the old one.
    let (_d, ws) = workspace();
    let (api, st) = mock(&ws);
    st.lock().unwrap().pr_files = pr_files(&ws);
    pr_head(&st);
    let head_hero = "1111111111111111111111111111111111111111".to_string();
    st.lock().unwrap().tree_override.insert("img/hero@2x.jpg".into(), Some(head_hero));
    let r = run_action(&ws, &api, "pull_request_target", pr_event("acme/site"), &[]);
    let s = st.lock().unwrap();
    assert!(s.log.iter().all(|(m, u, _)| m == "GET" || u.contains("/issues/")), "nothing committed: {:?}", s.log);
    assert!(
        r.stdout.contains("::warning::Skipped 2 image(s) whose checkout content isn't the version at headsha: img/hero@2x.jpg, img/missing-in-checkout.png"),
        "{}",
        r.stdout
    );
}

#[test]
fn full_run_skips_untracked_and_lfs_files() {
    let (_d, ws) = workspace();
    // A build output nobody committed, and an LFS-tracked image whose checkout
    // holds the downloaded content while the commit has the pointer.
    write_photo(&ws.join("dist/build.jpg"), 5);
    write_photo(&ws.join("img/big.jpg"), 6);
    let (api, st) = mock(&ws);
    {
        let mut s = st.lock().unwrap();
        s.tree_override.insert("dist/build.jpg".into(), None);
        s.tree_override.insert("img/big.jpg".into(), Some("2222222222222222222222222222222222222222".into()));
    }
    let r = run_action(&ws, &api, "workflow_dispatch", json!({ "repository": { "default_branch": "main" } }), &[]);
    let s = st.lock().unwrap();
    let mut paths: Vec<_> = s.tree.keys().cloned().collect();
    paths.sort();
    assert_eq!(paths, [".image-optimizer.lock.json", "img/hero@2x.jpg", "img/other.jpg"], "{}", r.stdout);
    assert!(r.stdout.contains("Skipped 1 image(s) that are not committed (untracked, generated or symlinked): dist/build.jpg"), "{}", r.stdout);
    assert!(r.stdout.contains("Skipped 1 image(s) whose checkout content isn't the version at basesha: img/big.jpg"), "{}", r.stdout);
}

#[test]
fn branch_reset_to_an_older_commit_is_not_fast_forwarded() {
    let (_d, ws) = workspace();
    let (api, st) = mock(&ws);
    st.lock().unwrap().pr_files = pr_files(&ws);
    // The author force-pushed the branch back to the head's parent meanwhile.
    st.lock().unwrap().refs.insert("feature/new-hero".into(), "parentsha".into());
    let r = run_action(&ws, &api, "pull_request", pr_event("acme/site"), &[]);
    let s = st.lock().unwrap();
    assert_eq!(s.refs["feature/new-hero"], "parentsha");
    assert!(!s.log.iter().any(|(m, u, _)| m == "PATCH" && u.contains("/git/refs/")), "{:?}", s.log);
    assert!(r.summary.contains("The branch moved while the action was running"), "{}", r.summary);
    assert!(r.outputs.contains("committed=false"));
}

fn run_action_err(ws: &Path, api: &str, extra: &[(&str, &str)]) -> String {
    let event = json!({ "repository": { "default_branch": "main" } });
    let out = action_cmd(ws, api, "workflow_dispatch", event).envs(extra.iter().copied()).output().unwrap();
    assert!(!out.status.success(), "should fail:\n{}", String::from_utf8_lossy(&out.stdout));
    String::from_utf8_lossy(&out.stderr).into_owned()
}

#[test]
fn bot_branch_is_not_moved_under_a_pull_request_into_another_branch() {
    let (_d, ws) = workspace();
    let (api, st) = mock(&ws);
    // The bot's pull request into main is open; now a run on release/2.0.
    run_action(&ws, &api, "workflow_dispatch", json!({ "repository": { "default_branch": "main" } }), &[]);
    let before = st.lock().unwrap().refs["image-optimizer/optimize"].clone();
    let n = st.lock().unwrap().log.len();
    let err = run_action_err(&ws, &api, &[("GITHUB_REF", "refs/heads/release/2.0")]);
    assert!(err.contains("has an open pull request into `main`"), "{err}");
    let s = st.lock().unwrap();
    assert_eq!(s.refs["image-optimizer/optimize"], before);
    assert!(s.log[n..].iter().all(|(m, _, _)| m == "GET"), "{:?}", &s.log[n..]);
}

#[test]
fn bot_branch_must_differ_from_the_base_branch() {
    let (_d, ws) = workspace();
    let (api, st) = mock(&ws);
    let err = run_action_err(&ws, &api, &[("GITHUB_REF", "refs/heads/main"), ("INPUT_BRANCH", "main")]);
    assert!(err.contains("must not be the branch being optimized"), "{err}");
    assert!(st.lock().unwrap().log.iter().all(|(m, _, _)| m == "GET"));
}

#[test]
fn head_branch_deleted_during_run_is_not_an_error() {
    let (_d, ws) = workspace();
    let (api, st) = mock(&ws);
    st.lock().unwrap().pr_files = pr_files(&ws); // no ref: GET .../git/ref/heads/feature/new-hero is a 404
    let r = run_action(&ws, &api, "pull_request", pr_event("acme/site"), &[]);
    assert!(r.summary.contains("The branch moved while the action was running"), "{}", r.summary);
    assert!(r.outputs.contains("committed=false"));
}

#[test]
fn comments_are_not_reposted_after_a_server_error() {
    // A 502 may come after GitHub created the comment: posting again would
    // leave a duplicate that later runs never update.
    let (_d, ws) = workspace();
    let (api, st) = mock(&ws);
    {
        let mut s = st.lock().unwrap();
        s.pr_files = pr_files(&ws);
        s.comment_status = 502;
    }
    pr_head(&st);
    let r = run_action(&ws, &api, "pull_request", pr_event("acme/site"), &[]);
    let s = st.lock().unwrap();
    let posts = s.log.iter().filter(|(m, u, _)| m == "POST" && u.contains("/issues/1/comments")).count();
    assert_eq!(posts, 1, "{}", r.stdout);
    assert!(r.stdout.contains("::warning::Could not update the pull request comment"), "{}", r.stdout);
}
