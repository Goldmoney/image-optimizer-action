//! `imgopt action`: the GitHub Action entry point.
//!
//! * Pull request: optimize the PR's changed images; same-repo PRs get one
//!   commit on the PR branch, fork PRs get a report only.
//! * Anything else (workflow_dispatch, schedule, push): optimize every image
//!   under `paths`, commit to a bot branch and open/update a pull request.
//!
//! Commits are made through the Git Data API on top of the exact PR head
//! (or the triggering commit), so they work with any checkout (including
//! the merge commit `actions/checkout` uses for pull requests) and are
//! signed by GitHub when made with GITHUB_TOKEN.

use crate::config::{self, Config, Overrides};
use crate::github::{self, GitHub};
use crate::manifest::{self, Manifest};
use crate::report;
use crate::run::{self, FileResult, Item};
use anyhow::{Context, Result, bail};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;
use serde_json::{Value, json};
use std::io::Write;
use std::path::{Path, PathBuf};

/// Action input: `INPUT_<NAME>` (GitHub upper-cases the name, keeps hyphens).
fn input(name: &str) -> Option<String> {
    std::env::var(format!("INPUT_{}", name.to_uppercase())).ok().map(|v| v.trim().to_string()).filter(|v| !v.is_empty())
}

fn input_bool(name: &str, default: bool) -> Result<bool> {
    match input(name).as_deref().map(str::to_ascii_lowercase).as_deref() {
        None => Ok(default),
        Some("true" | "yes" | "1") => Ok(true),
        Some("false" | "no" | "0") => Ok(false),
        Some(v) => bail!("input `{name}` must be true or false, got {v:?}"),
    }
}

fn env(name: &str) -> Result<String> {
    std::env::var(name).with_context(|| format!("{name} is not set (is this running inside GitHub Actions?)"))
}

#[derive(Debug, PartialEq)]
enum Scope {
    Auto,
    Changed,
    All,
}

struct Inputs {
    token: String,
    config: Option<PathBuf>,
    paths: Vec<PathBuf>,
    scope: Scope,
    commit: bool,
    comment: bool,
    branch: String,
    commit_message: String,
    target: Option<f64>,
}

impl Inputs {
    fn from_env() -> Result<Inputs> {
        let scope = match input("scope").as_deref() {
            None | Some("auto") => Scope::Auto,
            Some("changed") => Scope::Changed,
            Some("all") => Scope::All,
            Some(v) => bail!("input `scope` must be auto, changed or all, got {v:?}"),
        };
        let target = match input("target") {
            Some(t) => Some(config::parse_target(&t).context("input `target`")?),
            None => None,
        };
        Ok(Inputs {
            token: input("github-token").context("input `github-token` is empty")?,
            config: input("config").map(PathBuf::from),
            paths: input("paths")
                .map(|p| p.split_whitespace().map(PathBuf::from).collect())
                .unwrap_or_else(|| vec![PathBuf::from(".")]),
            scope,
            commit: input_bool("commit", true)?,
            comment: input_bool("comment", true)?,
            branch: input("branch").unwrap_or_else(|| "image-optimizer/optimize".into()),
            commit_message: input("commit-message").unwrap_or_else(|| "Optimize images".into()),
            target,
        })
    }
}

/// Percent-encode a repository path for use in an API URL (keeps `/`).
fn encode_path(p: &str) -> String {
    let mut s = String::with_capacity(p.len());
    for b in p.bytes() {
        if b.is_ascii_alphanumeric() || b"-_.~/".contains(&b) {
            s.push(b as char);
        } else {
            s.push_str(&format!("%{b:02X}"));
        }
    }
    s
}

struct Ctx {
    gh: GitHub,
    root: PathBuf,
    cfg: Config,
    manifest_rel: String,
    manifest: Manifest,
    inp: Inputs,
}

pub fn run() -> Result<()> {
    let inp = Inputs::from_env()?;
    let root = PathBuf::from(env("GITHUB_WORKSPACE")?);
    let cfg = Config::load_in(&root, inp.config.as_deref())?;
    let manifest_rel = cfg.manifest_rel().to_string();
    let manifest = Manifest::load(&cfg.manifest_path(&root, None))?;
    let api = std::env::var("GITHUB_API_URL").unwrap_or_else(|_| "https://api.github.com".into());
    let gh = GitHub::new(&api, &inp.token, &env("GITHUB_REPOSITORY")?);
    let event_name = env("GITHUB_EVENT_NAME")?;
    let event: Value = serde_json::from_str(
        &std::fs::read_to_string(env("GITHUB_EVENT_PATH")?).context("reading the event payload")?,
    )?;
    let ctx = Ctx { gh, root, cfg, manifest_rel, manifest, inp };

    let is_pr = event.get("pull_request").is_some_and(|p| p.is_object());
    match (&ctx.inp.scope, is_pr) {
        // `all` on a pull request still commits to the PR branch: the checkout
        // is a merge commit, which must never become a parent of our commits.
        (_, true) => pr_flow(&ctx, &event),
        (Scope::Changed, false) => bail!("scope `changed` needs a pull_request event, got `{event_name}`"),
        (_, false) => full_flow(&ctx, &event),
    }
}

/// Every image under the `paths` input.
fn scan(ctx: &Ctx) -> Result<Vec<PathBuf>> {
    let roots: Vec<PathBuf> = ctx.inp.paths.iter().map(|p| ctx.root.join(p)).collect();
    let files = run::expand(&roots)?;
    println!("Scanning {} image(s) under {:?}", files.len(), ctx.inp.paths);
    Ok(files)
}

fn optimize(ctx: &Ctx, files: &[PathBuf]) -> Vec<FileResult> {
    let overrides = Overrides { target: ctx.inp.target, ..Default::default() };
    run::process(files, &ctx.root, &ctx.cfg, &ctx.manifest, &overrides, false)
}

/// Default target for the report header.
fn shown_target(ctx: &Ctx) -> f64 {
    ctx.inp.target.unwrap_or_else(|| ctx.cfg.resolve("").target)
}

fn pr_flow(ctx: &Ctx, event: &Value) -> Result<()> {
    let pr = &event["pull_request"];
    let number = pr["number"].as_u64().context("pull_request.number missing")?;
    let head_sha = pr["head"]["sha"].as_str().context("pull_request.head.sha missing")?;
    let head_ref = pr["head"]["ref"].as_str().context("pull_request.head.ref missing")?;
    let head_repo = pr["head"]["repo"]["full_name"].as_str().unwrap_or("");
    let fork = head_repo != ctx.gh.repo;

    let pr_files = ctx.gh.paginate(&ctx.gh.repo_path(&format!("pulls/{number}/files?per_page=100")), 30)?;
    // Paths the PR takes away (deleted, or renamed from): their manifest
    // entries go in the same commit, so the diff shows the cleanup.
    let removed: Vec<&str> = pr_files
        .iter()
        .filter_map(|f| match f["status"].as_str() {
            Some("removed") => f["filename"].as_str(),
            Some("renamed") => f["previous_filename"].as_str(),
            _ => None,
        })
        .collect();
    let candidates: Vec<PathBuf> = if ctx.inp.scope == Scope::All {
        scan(ctx)?
    } else {
        // Files the PR adds or changes (added, modified, renamed, copied).
        let files: Vec<PathBuf> = pr_files
            .iter()
            .filter(|f| f["status"].as_str() != Some("removed"))
            .filter_map(|f| f["filename"].as_str())
            .map(|f| ctx.root.join(f))
            .filter(|p| run::is_image_path(p))
            .collect();
        println!("Pull request #{number}: {} changed image(s)", files.len());
        files
    };
    // Results are committed on top of the PR head, not of the checkout (a
    // merge commit by default, the base branch under pull_request_target).
    let (files, tree, _) = committed_files(ctx, candidates, head_sha)?;
    let results = optimize(ctx, &files);
    log_results(&results);

    let mut delta = Manifest::default();
    run::record(&mut delta, &results);
    let changed = changed_files(&results);

    let mut note: Option<String> = None;
    let mut committed = None;
    // Removals alone can't be judged against the checkout's manifest (the
    // merge commit's); only the head's says whether an entry is there.
    if delta.files.is_empty() && removed.is_empty() {
        // Nothing new to record.
    } else if delta.files.is_empty() && (fork || !ctx.inp.commit) {
        // Only stale entries, which a later run can drop: not worth a note.
    } else if fork {
        note = Some(format!(
            "This pull request comes from a fork, so the action can't push to it. To apply these results, run \
             `imgopt optimize --in-place {}` locally, or push the branch to this repository.",
            changed.iter().map(|(k, _)| *k).collect::<Vec<_>>().join(" ")
        ));
    } else if !ctx.inp.commit {
        note = Some(COMMITS_DISABLED.into());
    } else {
        let mut head_manifest = read_manifest_at(ctx, head_sha)?;
        let before = head_manifest.files.clone();
        let dropped = head_manifest.retain(|k| !removed.contains(&k));
        if !dropped.is_empty() {
            println!("Dropping {} for images the pull request removes", entries(dropped.len()));
        }
        head_manifest.files.extend(delta.files);
        if head_manifest.files == before {
            return finish_pr(ctx, number, fork, &results, None, None);
        }
        let manifest_bytes = head_manifest.to_string().into_bytes();
        let mut files = changed.clone();
        files.push((ctx.manifest_rel.as_str(), manifest_bytes.as_slice()));
        let msg = if changed.is_empty() { "Record image optimizer results" } else { ctx.inp.commit_message.as_str() };
        let sha = commit(ctx, head_sha, &tree, &files, msg)?;
        let moved = "The branch moved while the action was running, so nothing was committed. \
                     The next run on the new head will pick these files up.";
        // A non-force update only rejects non-fast-forwards: if the branch was
        // reset to an ancestor of head_sha (commits removed with a force push),
        // our commit would put them back. Check the branch still points at
        // head_sha first.
        if branch_sha(ctx, head_ref)?.as_deref() != Some(head_sha) {
            note = Some(moved.into());
        } else {
            match ctx.gh.patch(&ref_path(ctx, head_ref), &json!({ "sha": sha, "force": false })) {
                Ok(_) => committed = Some(sha),
                Err(e) if github::status_of(&e) == Some(422) => note = Some(moved.into()),
                Err(e) => return Err(e).context(permissions_hint()),
            }
        }
        if let Some(sha) = &committed {
            note = Some(if changed.is_empty() {
                format!("Recorded the results in `{}` ({}).", ctx.manifest_rel, short(sha))
            } else {
                format!("Committed the optimized files to `{head_ref}` ({}).", short(sha))
            });
        }
    }

    finish_pr(ctx, number, fork, &results, note.as_deref(), committed.as_deref())
}

/// Report a pull-request run: job summary, sticky comment, outputs.
fn finish_pr(
    ctx: &Ctx,
    number: u64,
    fork: bool,
    results: &[FileResult],
    note: Option<&str>,
    committed: Option<&str>,
) -> Result<()> {
    let md = report::markdown(
        results,
        &report::Context { target: shown_target(ctx), note, applied: committed.is_some() },
    );
    write_summary(&md)?;
    if ctx.inp.comment && !results.iter().all(|r| matches!(r.item, Item::Ignored)) {
        upsert_comment(ctx, number, &md, fork);
    }
    write_outputs(results, committed, None)
}

fn full_flow(ctx: &Ctx, event: &Value) -> Result<()> {
    let base_sha = env("GITHUB_SHA")?;
    let git_ref = std::env::var("GITHUB_REF").unwrap_or_default();
    let base_branch = git_ref
        .strip_prefix("refs/heads/")
        .map(str::to_string)
        .or_else(|| event["repository"]["default_branch"].as_str().map(str::to_string))
        .context("can't tell which branch to open the pull request against")?;
    // Before spending the CPU time: the bot branch is force-updated, so it
    // must not be the branch being optimized, nor back an open pull request
    // into another branch (that pull request would silently take this
    // branch's commits).
    let branch = &ctx.inp.branch;
    let owner = ctx.gh.repo.split('/').next().unwrap_or_default();
    let mut open = Vec::new();
    if ctx.inp.commit {
        if *branch == base_branch {
            bail!("the `branch` input ({branch}) must not be the branch being optimized: it is force-updated");
        }
        let prs = ctx.gh.get(&ctx.gh.repo_path(&format!("pulls?state=open&head={owner}:{}", encode_path(branch))))?;
        open = prs.as_array().cloned().unwrap_or_default();
        if let Some(other) = open.iter().find_map(|p| p["base"]["ref"].as_str().filter(|b| *b != base_branch)) {
            bail!(
                "`{branch}` has an open pull request into `{other}`; this run is for `{base_branch}`. \
                 Merge or close it, or set a different `branch` input for runs on `{base_branch}`"
            );
        }
    }

    let (files, tree, tracked) = committed_files(ctx, scan(ctx)?, &base_sha)?;
    let results = optimize(ctx, &files);
    log_results(&results);

    let mut manifest = ctx.manifest.clone();
    // Entries for images no longer in the repository (deleted by hand, or in
    // a fork's pull request, which the action can't commit to).
    let dropped = match &tracked {
        Some(tracked) => manifest.retain(|k| tracked.contains(k)),
        None => Vec::new(),
    };
    if !dropped.is_empty() {
        println!("Dropping {} for images no longer in the repository", entries(dropped.len()));
    }
    run::record(&mut manifest, &results);
    let changed = changed_files(&results);
    let manifest_changed = manifest.files != ctx.manifest.files;

    let mut pr_url = None;
    let mut committed = None;
    let mut note = None;
    if !manifest_changed {
        // Nothing new.
    } else if !ctx.inp.commit {
        note = Some(COMMITS_DISABLED.to_string());
    } else {
        let manifest_bytes = manifest.to_string().into_bytes();
        let mut files = changed.clone();
        files.push((ctx.manifest_rel.as_str(), manifest_bytes.as_slice()));
        let sha = commit(ctx, &base_sha, &tree, &files, &ctx.inp.commit_message)?;
        if branch_sha(ctx, branch)?.is_some() {
            ctx.gh.patch(&ref_path(ctx, branch), &json!({ "sha": sha, "force": true })).context(permissions_hint())?;
        } else {
            ctx.gh
                .post(&ctx.gh.repo_path("git/refs"), &json!({ "ref": format!("refs/heads/{branch}"), "sha": sha }))
                .context(permissions_hint())?;
        }
        committed = Some(sha);
        let md = report::markdown(&results, &report::Context { target: shown_target(ctx), note: None, applied: true });
        let pr = match open.first() {
            Some(pr) => {
                let n = pr["number"].as_u64().unwrap_or_default();
                ctx.gh.patch(&ctx.gh.repo_path(&format!("pulls/{n}")), &json!({ "body": md }))?
            }
            None => ctx
                .gh
                .post(
                    &ctx.gh.repo_path("pulls"),
                    &json!({ "title": ctx.inp.commit_message, "head": branch, "base": base_branch, "body": md }),
                )
                .context(
                    "creating the pull request failed; enable \"Allow GitHub Actions to create and approve pull \
                     requests\" in the repository's Actions settings, or pass a token that can",
                )?,
        };
        pr_url = pr["html_url"].as_str().map(str::to_string);
        let cleanup = match dropped.len() {
            0 => String::new(),
            n => format!(" It also drops {} for images no longer in the repository.", entries(n)),
        };
        note = Some(match &pr_url {
            Some(u) => format!("Opened/updated {u} with the changes.{cleanup}"),
            None => format!("Pushed the changes to `{branch}`.{cleanup}"),
        });
    }
    let md = report::markdown(
        &results,
        &report::Context { target: shown_target(ctx), note: note.as_deref(), applied: committed.is_some() },
    );
    write_summary(&md)?;
    write_outputs(&results, committed.as_deref(), pr_url.as_deref())
}

/// Optimized files to commit. Files outside the repository (their key is a
/// filesystem path, e.g. a non-UTF-8 name) can't be tree entries.
fn changed_files(results: &[FileResult]) -> Vec<(&str, &[u8])> {
    results
        .iter()
        .filter(|r| r.in_repo)
        .filter_map(|r| match &r.item {
            Item::Optimized { data, .. } => Some((r.key.as_str(), data.as_slice())),
            _ => None,
        })
        .collect()
}

const COMMITS_DISABLED: &str = "Commits are disabled (`commit: false`); nothing was changed.";

/// "1 manifest entry", "3 manifest entries".
fn entries(n: usize) -> String {
    format!("{n} manifest entr{}", if n == 1 { "y" } else { "ies" })
}

/// Abbreviated commit id for messages.
fn short(sha: &str) -> &str {
    &sha[..7.min(sha.len())]
}

/// API path of a branch's ref, for updates.
fn ref_path(ctx: &Ctx, branch: &str) -> String {
    ctx.gh.repo_path(&format!("git/refs/heads/{}", encode_path(branch)))
}

/// The commit a branch points at (None: no such branch).
fn branch_sha(ctx: &Ctx, branch: &str) -> Result<Option<String>> {
    let r = ctx.gh.get_opt(&ctx.gh.repo_path(&format!("git/ref/heads/{}", encode_path(branch))))?;
    Ok(r.map(|r| r["object"]["sha"].as_str().unwrap_or_default().to_string()))
}

/// The tree of a commit.
fn tree_of(ctx: &Ctx, commit: &str) -> Result<String> {
    Ok(ctx.gh.get(&ctx.gh.repo_path(&format!("git/commits/{commit}")))?["tree"]["sha"]
        .as_str()
        .with_context(|| format!("commit {commit} without a tree"))?
        .to_string())
}

/// Keep the files whose checkout content is the blob committed at `commit`,
/// which our commit is built on. Others are skipped with a note: untracked or
/// generated files, symlinks, Git LFS files (pointers, or their downloaded
/// content), and files a different checkout holds in another version (e.g.
/// the base branch's, under `pull_request_target` or for a PR branch that is
/// behind its base). Also returns the commit's tree, and every path in it
/// (None when the listing is truncated).
#[allow(clippy::type_complexity)]
fn committed_files(
    ctx: &Ctx,
    files: Vec<PathBuf>,
    commit: &str,
) -> Result<(Vec<PathBuf>, String, Option<std::collections::HashSet<String>>)> {
    let tree = tree_of(ctx, commit)?;
    let listing = ctx.gh.get(&ctx.gh.repo_path(&format!("git/trees/{tree}?recursive=1")))?;
    if listing["truncated"].as_bool() == Some(true) {
        println!("::warning::The repository tree is too large to list, so the checkout can't be compared with {commit}");
        return Ok((files, tree, None));
    }
    let tracked: std::collections::HashSet<String> = listing["tree"]
        .as_array()
        .context("tree listing without entries")?
        .iter()
        .filter(|e| e["type"] == "blob")
        .filter_map(|e| e["path"].as_str().map(str::to_string))
        .collect();
    // Regular files only: symlinks (120000) and submodules are left alone.
    let blobs: std::collections::HashMap<&str, &str> = listing["tree"]
        .as_array()
        .context("tree listing without entries")?
        .iter()
        .filter(|e| e["type"] == "blob" && e["mode"] != "120000")
        .filter_map(|e| Some((e["path"].as_str()?, e["sha"].as_str()?)))
        .collect();
    let mut keep = Vec::new();
    let (mut untracked, mut lfs, mut differ) = (Vec::new(), Vec::new(), Vec::new());
    for p in files {
        // Files outside the repository are never committed.
        let Ok(key) = manifest::key(&ctx.root, &p) else {
            keep.push(p);
            continue;
        };
        let data = if run::is_regular_file(&p) { std::fs::read(&p).ok() } else { None };
        match (blobs.get(key.as_str()), data) {
            (None, _) => untracked.push(key),
            (Some(_), Some(d)) if d.starts_with(b"version https://git-lfs.github.com/spec/") => lfs.push(key),
            (Some(sha), Some(d)) if git_blob_sha(&d) == *sha => keep.push(p),
            (Some(_), _) => differ.push(key),
        }
    }
    let list = |keys: &[String]| {
        let mut s: Vec<String> = keys.iter().take(10).map(|k| escape_data(k)).collect();
        if keys.len() > 10 {
            s.push(format!("and {} more", keys.len() - 10));
        }
        s.join(", ")
    };
    if !untracked.is_empty() {
        println!("::notice::Skipped {} image(s) that are not committed (untracked, generated or symlinked): {}", untracked.len(), list(&untracked));
    }
    if !lfs.is_empty() {
        println!("::notice::Skipped {} Git LFS pointer(s): {}", lfs.len(), list(&lfs));
    }
    if !differ.is_empty() {
        println!(
            "::warning::Skipped {} image(s) whose checkout content isn't the version at {}: {} \
             (Git LFS content, or a checkout of another commit, e.g. the base branch under pull_request_target)",
            differ.len(),
            short(commit),
            list(&differ)
        );
    }
    Ok((keep, tree, Some(tracked)))
}

/// Git's object id for a blob with this content.
fn git_blob_sha(data: &[u8]) -> String {
    use sha1::{Digest, Sha1};
    let mut h = Sha1::new();
    h.update(format!("blob {}\0", data.len()).as_bytes());
    h.update(data);
    h.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

/// Escape text for a workflow command (as @actions/core does): file names
/// and messages must not be able to end the line and start a command.
fn escape_data(s: &str) -> String {
    s.replace('%', "%25").replace('\r', "%0D").replace('\n', "%0A")
}

/// Escape a workflow command property value.
fn escape_property(s: &str) -> String {
    escape_data(s).replace(':', "%3A").replace(',', "%2C")
}

fn permissions_hint() -> &'static str {
    "writing to the repository failed; the workflow needs `permissions: contents: write` \
     (and `pull-requests: write` to comment or open pull requests)"
}

/// Manifest as committed at `sha` (empty if the file doesn't exist there).
fn read_manifest_at(ctx: &Ctx, sha: &str) -> Result<Manifest> {
    let path = ctx.gh.repo_path(&format!("contents/{}?ref={sha}", encode_path(&ctx.manifest_rel)));
    let Some(meta) = ctx.gh.get_opt(&path)? else { return Ok(Manifest::default()) };
    // The contents API omits `content` for files over 1 MB; fall back to the blob API.
    let b64 = match meta["content"].as_str().filter(|c| !c.is_empty()) {
        Some(c) => c.to_string(),
        None => {
            let blob_sha = meta["sha"].as_str().context("manifest: no content and no sha")?;
            ctx.gh.get(&ctx.gh.repo_path(&format!("git/blobs/{blob_sha}")))?["content"]
                .as_str()
                .context("manifest blob without content")?
                .to_string()
        }
    };
    let bytes = B64.decode(b64.replace(['\n', '\r'], "")).context("decoding the manifest")?;
    Manifest::parse(&String::from_utf8(bytes)?, &format!("{} at {}", ctx.manifest_rel, short(sha)))
}

/// Create one commit with `files` (repo path, content) on top of `parent`,
/// whose tree is `base_tree`.
fn commit(ctx: &Ctx, parent: &str, base_tree: &str, files: &[(&str, &[u8])], message: &str) -> Result<String> {
    let mut tree = Vec::new();
    for (i, (path, data)) in files.iter().enumerate() {
        // GitHub asks for a second between write requests when making many
        // (secondary limit: ~80 content-creating requests a minute).
        if files.len() > 50 && i > 0 {
            std::thread::sleep(std::time::Duration::from_secs(1));
        }
        let blob = ctx
            .gh
            .post(&ctx.gh.repo_path("git/blobs"), &json!({ "content": B64.encode(data), "encoding": "base64" }))
            .context(permissions_hint())?;
        // A null sha in a tree entry deletes the path: never send one.
        let sha = blob["sha"].as_str().with_context(|| format!("blob for {path} created without a sha"))?;
        tree.push(json!({ "path": path, "mode": "100644", "type": "blob", "sha": sha }));
    }
    let t = ctx.gh.post(&ctx.gh.repo_path("git/trees"), &json!({ "base_tree": base_tree, "tree": tree }))?;
    let t = t["sha"].as_str().context("tree created without a sha")?;
    let c = ctx.gh.post(
        &ctx.gh.repo_path("git/commits"),
        &json!({ "message": message, "tree": t, "parents": [parent] }),
    )?;
    Ok(c["sha"].as_str().context("commit without sha")?.to_string())
}

/// Create or update our single PR comment. Failures only warn: fork PRs get
/// a read-only token, and the job summary carries the same report.
fn upsert_comment(ctx: &Ctx, number: u64, body: &str, fork: bool) {
    let result = (|| -> Result<()> {
        let comments = ctx.gh.paginate(&ctx.gh.repo_path(&format!("issues/{number}/comments?per_page=100")), 20)?;
        let ours = comments.iter().find(|c| c["body"].as_str().is_some_and(|b| b.contains(report::MARKER)));
        match ours.and_then(|c| c["id"].as_u64()) {
            Some(id) => ctx.gh.patch(&ctx.gh.repo_path(&format!("issues/comments/{id}")), &json!({ "body": body }))?,
            None => ctx.gh.post(&ctx.gh.repo_path(&format!("issues/{number}/comments")), &json!({ "body": body }))?,
        };
        Ok(())
    })();
    if let Err(e) = result {
        let why = if fork { " (expected for pull requests from forks; see the job summary)" } else { "" };
        println!("::warning::Could not update the pull request comment{why}: {}", escape_data(&format!("{e:#}")));
    }
}

fn log_results(results: &[FileResult]) {
    for r in results {
        match &r.item {
            // Keys are quoted ({:?}) so a crafted file name can't start a line
            // with a workflow command.
            Item::Optimized { report, data, .. } => println!(
                "{:?}: {} → {}",
                r.key,
                report::size(report.orig_bytes as u64),
                report::size(data.len() as u64)
            ),
            Item::Failed(e) => {
                println!("::warning file={}::Not processed: {}", escape_property(&r.key), escape_data(e))
            }
            _ => {}
        }
    }
}

fn append(var: &str, text: &str) -> Result<()> {
    let Ok(path) = std::env::var(var) else { return Ok(()) };
    let mut f = std::fs::OpenOptions::new().create(true).append(true).open(Path::new(&path))?;
    f.write_all(text.as_bytes())?;
    Ok(())
}

fn write_summary(md: &str) -> Result<()> {
    append("GITHUB_STEP_SUMMARY", &format!("{md}\n"))
}

fn write_outputs(results: &[FileResult], commit: Option<&str>, pr: Option<&str>) -> Result<()> {
    let t = run::Totals::of(results);
    let mut s = format!("optimized={}\nbytes-saved={}\ncommitted={}\n", t.optimized, t.saved(), commit.is_some());
    if let Some(c) = commit {
        s += &format!("commit-sha={c}\n");
    }
    if let Some(u) = pr {
        s += &format!("pull-request-url={u}\n");
    }
    println!("{}; saved {}", t.counts(), report::size(t.saved()));
    append("GITHUB_OUTPUT", &s)
}

#[cfg(test)]
mod tests {
    use super::{encode_path, escape_data, escape_property, git_blob_sha};

    #[test]
    fn encodes_paths_for_urls() {
        assert_eq!(encode_path("src/img/a@2x b.png"), "src/img/a%402x%20b.png");
        assert_eq!(encode_path("feature/new-hero"), "feature/new-hero");
    }

    #[test]
    fn workflow_commands_are_escaped() {
        let name = "a,b:c%\n::error::boom.png";
        assert_eq!(escape_data(name), "a,b:c%25%0A::error::boom.png");
        assert_eq!(escape_property(name), "a%2Cb%3Ac%25%0A%3A%3Aerror%3A%3Aboom.png");
    }

    #[test]
    fn blob_sha_matches_git() {
        // `printf 'hello\n' | git hash-object --stdin`
        assert_eq!(git_blob_sha(b"hello\n"), "ce013625030ba8dba906f756967f9e9ca394464a");
    }
}
