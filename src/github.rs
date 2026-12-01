//! Minimal GitHub REST client: just what the action needs.

use anyhow::{Context, Result};
use serde_json::Value;
use std::fmt;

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

    /// One request; returns (status, JSON body or Null, next-page URL).
    fn send(&self, method: &'static str, path: &str, body: Option<&Value>) -> Result<(u16, Value, Option<String>)> {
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
            ("PUT", Some(b)) => hdrs!(self.agent.put(&url)).send_json(b),
            _ => unreachable!("unsupported request {method}"),
        }
        .with_context(|| format!("GitHub API {method} {path}: request failed"))?;
        let status = resp.status().as_u16();
        let next = resp
            .headers()
            .get("link")
            .and_then(|v| v.to_str().ok())
            .and_then(next_link);
        let text = resp.into_body().read_to_string().unwrap_or_default();
        let json: Value = if text.trim().is_empty() { Value::Null } else { serde_json::from_str(&text).unwrap_or(Value::String(text)) };
        if !(200..300).contains(&status) {
            let message = json
                .get("message")
                .and_then(Value::as_str)
                .map(str::to_string)
                .unwrap_or_else(|| json.to_string());
            return Err(HttpError { status, method, path: path.to_string(), message }.into());
        }
        Ok((status, json, next))
    }

    pub fn get(&self, path: &str) -> Result<Value> {
        Ok(self.send("GET", path, None)?.1)
    }

    /// GET that maps 404 to None.
    pub fn get_opt(&self, path: &str) -> Result<Option<Value>> {
        match self.send("GET", path, None) {
            Ok((_, v, _)) => Ok(Some(v)),
            Err(e) if status_of(&e) == Some(404) => Ok(None),
            Err(e) => Err(e),
        }
    }

    pub fn post(&self, path: &str, body: &Value) -> Result<Value> {
        Ok(self.send("POST", path, Some(body))?.1)
    }

    pub fn patch(&self, path: &str, body: &Value) -> Result<Value> {
        Ok(self.send("PATCH", path, Some(body))?.1)
    }

    /// GET all pages of a list endpoint (follows `Link: rel="next"`).
    pub fn paginate(&self, path: &str, max_pages: usize) -> Result<Vec<Value>> {
        let mut out = Vec::new();
        let mut next = Some(path.to_string());
        let mut pages = 0;
        while let Some(p) = next {
            let (_, v, n) = self.send("GET", &p, None)?;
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
