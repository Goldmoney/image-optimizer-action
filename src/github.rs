//! Minimal GitHub REST client: just what the action needs.

use anyhow::Result;
use serde_json::Value;
use std::fmt;
use std::time::Duration;

/// Retries per request, and the longest single wait.
const RETRIES: u32 = 6;
const MAX_WAIT: Duration = Duration::from_secs(15 * 60);
/// Responses can carry base64 file contents (blob API, up to 100 MB files).
const BODY_LIMIT: u64 = 256 << 20;

fn now_secs() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

/// Why a failed request may be retried.
enum Retry {
    /// Network error or 5xx: short exponential backoff.
    Transient,
    /// Rate limited: wait as the server says (retry-after / quota reset), or
    /// at least a minute, growing, when it doesn't.
    RateLimited(Option<Duration>),
}

#[derive(Debug)]
pub struct HttpError {
    pub status: u16,
    pub method: &'static str,
    pub path: String,
    pub message: String,
}

impl fmt::Display for HttpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "GitHub API {} {} → {}: {}", self.method, self.path, self.status, self.message)
    }
}

impl std::error::Error for HttpError {}

/// HTTP status of a GitHub API error inside an anyhow chain.
pub fn status_of(e: &anyhow::Error) -> Option<u16> {
    e.chain().find_map(|c| c.downcast_ref::<HttpError>()).map(|h| h.status)
}

pub struct GitHub {
    agent: ureq::Agent,
    api: String,
    token: String,
    /// "owner/name"
    pub repo: String,
}

impl GitHub {
    pub fn new(api: &str, token: &str, repo: &str) -> GitHub {
        let agent = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .timeout_global(Some(std::time::Duration::from_secs(120)))
            .build()
            .new_agent();
        GitHub { agent, api: api.trim_end_matches('/').to_string(), token: token.to_string(), repo: repo.to_string() }
    }

    fn url(&self, path: &str) -> String {
        if path.starts_with("http://") || path.starts_with("https://") {
            path.to_string()
        } else {
            format!("{}{}", self.api, path)
        }
    }

    /// `/repos/{owner}/{name}/{rest}`
    pub fn repo_path(&self, rest: &str) -> String {
        format!("/repos/{}/{rest}", self.repo)
    }

    /// One request; returns (JSON body or Null, next-page URL).
    /// Network errors, 5xx and rate limits are retried, so one hiccup (or
    /// GitHub's secondary limit on content creation, which hundreds of blob
    /// uploads reach) doesn't throw a long run away.
    fn send(&self, method: &'static str, path: &str, body: Option<&Value>) -> Result<(Value, Option<String>)> {
        // A lost response may hide a request that was carried out: repeat only
        // what is safe to repeat (reads, ref/PR/comment updates, and blobs,
        // trees and commits, which are content-addressed). Creating a comment,
        // pull request or ref is retried only when it was refused (rate limit).
        let path_only = path.split('?').next().unwrap_or(path);
        let repeatable = method != "POST" || ["/git/blobs", "/git/trees", "/git/commits"].iter().any(|s| path_only.ends_with(s));
        let mut attempt = 0;
        loop {
            match self.send_once(method, path, body) {
                Err((e, Some(retry)))
                    if attempt < RETRIES && (repeatable || matches!(retry, Retry::RateLimited(_))) =>
                {
                    let wait = match retry {
                        Retry::Transient => Duration::from_secs(1 << attempt),
                        Retry::RateLimited(Some(d)) => d,
                        Retry::RateLimited(None) => Duration::from_secs(60 << attempt),
                    }
                    .min(MAX_WAIT);
                    println!("{e:#}; retrying in {}s", wait.as_secs());
                    std::thread::sleep(wait);
                    attempt += 1;
                }
                r => return r.map_err(|(e, _)| e),
            }
        }
    }

    /// Err carries how to retry, if the failure is worth retrying.
    #[allow(clippy::type_complexity)]
    fn send_once(
        &self,
        method: &'static str,
        path: &str,
        body: Option<&Value>,
    ) -> std::result::Result<(Value, Option<String>), (anyhow::Error, Option<Retry>)> {
        let url = self.url(path);
        let auth = format!("Bearer {}", self.token);
        macro_rules! hdrs {
            ($r:expr) => {
                $r.header("Authorization", &auth)
                    .header("Accept", "application/vnd.github+json")
                    .header("X-GitHub-Api-Version", "2022-11-28")
                    .header("User-Agent", "image-optimizer-action")
            };
        }
        let resp = match (method, body) {
            ("GET", _) => hdrs!(self.agent.get(&url)).call(),
            ("POST", Some(b)) => hdrs!(self.agent.post(&url)).send_json(b),
            ("PATCH", Some(b)) => hdrs!(self.agent.patch(&url)).send_json(b),
            _ => unreachable!("unsupported request {method}"),
        };
        let resp = match resp {
            Ok(r) => r,
            Err(e) => {
                let e = anyhow::Error::new(e).context(format!("GitHub API {method} {path}: request failed"));
                return Err((e, Some(Retry::Transient)));
            }
        };
        let status = resp.status().as_u16();
        let header = |name: &str| resp.headers().get(name).and_then(|v| v.to_str().ok()).map(str::to_string);
        let next = header("link").as_deref().and_then(next_link);
        let after = header("retry-after").and_then(|v| v.trim().parse::<u64>().ok());
        let reset = (header("x-ratelimit-remaining").as_deref() == Some("0"))
            .then(|| header("x-ratelimit-reset").and_then(|v| v.trim().parse::<u64>().ok()))
            .flatten()
            .map(|t| t.saturating_sub(now_secs()) + 1);
        let hint = after.or(reset).map(Duration::from_secs);
        // A 2xx whose body can't be read must not pass as an empty success
        // (a blob without its sha would become a tree entry that deletes).
        let mut body = resp.into_body();
        let text = match body.with_config().limit(BODY_LIMIT).read_to_string() {
            Ok(t) => t,
            Err(e) if (200..300).contains(&status) => {
                let e = anyhow::Error::new(e).context(format!("GitHub API {method} {path}: reading the response"));
                return Err((e, None));
            }
            Err(_) => String::new(),
        };
        let json: Value = if text.trim().is_empty() { Value::Null } else { serde_json::from_str(&text).unwrap_or(Value::String(text)) };
        if !(200..300).contains(&status) {
            let message = json
                .get("message")
                .and_then(Value::as_str)
                .map(str::to_string)
                .unwrap_or_else(|| json.to_string());
            let retry = match status {
                500 | 502 | 503 | 504 => Some(Retry::Transient),
                429 => Some(Retry::RateLimited(hint)),
                // 403 is also "no permission": only retry what is a rate limit.
                403 if hint.is_some() || message.to_ascii_lowercase().contains("rate limit") => {
                    Some(Retry::RateLimited(hint))
                }
                _ => None,
            };
            return Err((HttpError { status, method, path: path.to_string(), message }.into(), retry));
        }
        Ok((json, next))
    }

    pub fn get(&self, path: &str) -> Result<Value> {
        Ok(self.send("GET", path, None)?.0)
    }

    /// GET that maps 404 to None.
    pub fn get_opt(&self, path: &str) -> Result<Option<Value>> {
        match self.send("GET", path, None) {
            Ok((v, _)) => Ok(Some(v)),
            Err(e) if status_of(&e) == Some(404) => Ok(None),
            Err(e) => Err(e),
        }
    }

    pub fn post(&self, path: &str, body: &Value) -> Result<Value> {
        Ok(self.send("POST", path, Some(body))?.0)
    }

    pub fn patch(&self, path: &str, body: &Value) -> Result<Value> {
        Ok(self.send("PATCH", path, Some(body))?.0)
    }

    /// GET all pages of a list endpoint (follows `Link: rel="next"`).
    pub fn paginate(&self, path: &str, max_pages: usize) -> Result<Vec<Value>> {
        let mut out = Vec::new();
        let mut next = Some(path.to_string());
        let mut pages = 0;
        while let Some(p) = next {
            let (v, n) = self.send("GET", &p, None)?;
            match v {
                Value::Array(items) => out.extend(items),
                other => anyhow::bail!("GitHub API GET {p}: expected a list, got {other}"),
            }
            pages += 1;
            next = if pages >= max_pages { None } else { n };
        }
        Ok(out)
    }
}

/// `<https://…?page=2>; rel="next", <…>; rel="last"` → the next URL.
fn next_link(h: &str) -> Option<String> {
    h.split(',').find_map(|part| {
        let (url, params) = part.split_once(';')?;
        params.split(';').any(|p| p.trim() == "rel=\"next\"").then(|| {
            url.trim().trim_start_matches('<').trim_end_matches('>').to_string()
        })
    })
}

#[cfg(test)]
mod tests {
    use super::next_link;

    #[test]
    fn parses_link_header() {
        let h = r#"<https://api.github.com/repositories/1/pulls/2/files?page=2>; rel="next", <https://api.github.com/repositories/1/pulls/2/files?page=5>; rel="last""#;
        assert_eq!(next_link(h).as_deref(), Some("https://api.github.com/repositories/1/pulls/2/files?page=2"));
        assert_eq!(next_link(r#"<https://x/?page=1>; rel="prev""#), None);
    }
}
