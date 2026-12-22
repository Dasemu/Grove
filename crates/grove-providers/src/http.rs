use crate::{Error, Result};
use serde_json::Value;
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Duration;

/// Cached GET responses kept for `If-None-Match` revalidation (a 304 from GitHub costs no rate
/// limit). Cleared when it grows past this many entries.
const ETAG_CACHE_MAX: usize = 2000;

pub struct Http {
    base: String,
    auth: String,
    agent: ureq::Agent,
    /// `accept + url` -> (ETag, body) of the last 200 answer.
    etags: Mutex<HashMap<String, (String, String)>>,
}

/// A response as text, for endpoints that do not answer JSON (diffs, logs).
pub struct Raw {
    pub status: u16,
    pub text: String,
    hints: PageHints,
}

impl Http {
    pub fn new(base: &str, auth: String) -> Self {
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .timeout_global(Some(Duration::from_secs(30)))
            .build()
            .into();
        Http {
            base: base.trim_end_matches('/').to_string(),
            auth,
            agent,
            etags: Mutex::new(HashMap::new()),
        }
    }

    /// The base URL requests are made against.
    pub fn base(&self) -> &str {
        &self.base
    }

    /// The same client (agent and credentials) against another base URL, with its own ETag cache.
    pub fn rebased(&self, base: &str) -> Self {
        Http {
            base: base.trim_end_matches('/').to_string(),
            auth: self.auth.clone(),
            agent: self.agent.clone(),
            etags: Mutex::new(HashMap::new()),
        }
    }

    /// Any method; the body is sent as JSON (`{}` when `None` for POST/PUT/PATCH). GET answers are
    /// revalidated with their ETag, and a 304 returns the cached body as a 200.
    pub fn raw(&self, method: &str, path: &str, body: Option<&Value>, accept: &str) -> Result<Raw> {
        let url = format!("{}{}", self.base, path);
        let net = |e: ureq::Error| Error::Network(e.to_string());
        let key = format!("{accept} {url}");
        let cached = if method == "GET" {
            self.etags.lock().unwrap().get(&key).cloned()
        } else {
            None
        };
        let empty = Value::Object(Default::default());
        let mut resp = match method {
            "GET" | "DELETE" => {
                let mut r = if method == "GET" {
                    self.agent.get(&url)
                } else {
                    self.agent.delete(&url)
                };
                r = r
                    .header("Authorization", &self.auth)
                    .header("Accept", accept);
                if let Some((tag, _)) = &cached {
                    r = r.header("If-None-Match", tag);
                }
                r.call()
            }
            "POST" | "PUT" | "PATCH" => {
                let r = match method {
                    "POST" => self.agent.post(&url),
                    "PUT" => self.agent.put(&url),
                    _ => self.agent.patch(&url),
                };
                r.header("Authorization", &self.auth)
                    .header("Accept", accept)
                    .send_json(body.unwrap_or(&empty))
            }
            _ => return Err(Error::Other(format!("unsupported request {method}"))),
        }
        .map_err(net)?;
        let status = resp.status().as_u16();
        let header = |n: &str| {
            resp.headers()
                .get(n)
                .and_then(|v| v.to_str().ok())
                .map(str::to_string)
        };
        let hints = PageHints {
            total: header("x-total-count").and_then(|v| v.trim().parse().ok()),
            link: header("link"),
        };
        let etag = header("etag");
        if status == 304
            && let Some((_, text)) = cached
        {
            return Ok(Raw {
                status: 200,
                text,
                hints,
            });
        }
        let text = resp.body_mut().read_to_string().map_err(net)?;
        if method == "GET"
            && status == 200
            && let Some(tag) = etag
        {
            let mut c = self.etags.lock().unwrap();
            if c.len() >= ETAG_CACHE_MAX {
                c.clear();
            }
            c.insert(key, (tag, text.clone()));
        }
        Ok(Raw {
            status,
            text,
            hints,
        })
    }

    /// Text body of a 2xx answer, else [`Error::Api`].
    pub fn text(&self, method: &str, path: &str, accept: &str) -> Result<String> {
        let r = self.raw(method, path, None, accept)?;
        if (200..300).contains(&r.status) {
            return Ok(r.text);
        }
        let v: Value = serde_json::from_str(&r.text).unwrap_or(Value::Null);
        Err(Error::Api {
            status: r.status,
            message: v["message"].as_str().unwrap_or("(no message)").to_string(),
        })
    }

    /// Returns the status and the parsed JSON body (`Null` when empty or not JSON).
    pub fn send(&self, method: &str, path: &str, body: Option<&Value>) -> Result<(u16, Value)> {
        self.send_h(method, path, body)
            .map(|(status, json, _)| (status, json))
    }

    /// Like [`send`], also returning the pagination hints of the response headers.
    fn send_h(
        &self,
        method: &str,
        path: &str,
        body: Option<&Value>,
    ) -> Result<(u16, Value, PageHints)> {
        if method == "POST" && body.is_none() {
            return Err(Error::Other("POST needs a body".into()));
        }
        let r = self.raw(method, path, body, "application/json")?;
        let json = serde_json::from_str(&r.text).unwrap_or(Value::Null);
        Ok((r.status, json, r.hints))
    }

    /// Like [`send`], but maps non-2xx statuses to [`Error::Api`].
    pub fn ok(&self, method: &str, path: &str, body: Option<&Value>) -> Result<Value> {
        let (status, json) = self.send(method, path, body)?;
        if (200..300).contains(&status) {
            return Ok(json);
        }
        let message = json["message"]
            .as_str()
            .unwrap_or("(no message)")
            .to_string();
        Err(Error::Api { status, message })
    }

    /// Every item of a paginated list endpoint (`path` may already carry a query string).
    ///
    /// A short page is not the end (a server may cap the page size below what was asked). It
    /// ends on `X-Total-Count` being reached, on a `Link` header without `rel="next"` (also when
    /// absent, for `link_style` servers such as GitHub), or on an empty or repeated page.
    pub fn pages(
        &self,
        path: &str,
        per_page: usize,
        size_param: &str,
        link_style: bool,
    ) -> Result<Vec<Value>> {
        let sep = if path.contains('?') { '&' } else { '?' };
        let mut out: Vec<Value> = Vec::new();
        let mut prev: Option<Vec<Value>> = None;
        for page in 1..=500 {
            let url = format!("{path}{sep}{size_param}={per_page}&page={page}");
            let (status, v, hints) = self.send_h("GET", &url, None)?;
            if !(200..300).contains(&status) {
                let message = v["message"].as_str().unwrap_or("(no message)").to_string();
                return Err(Error::Api { status, message });
            }
            let items = v.as_array().cloned().unwrap_or_default();
            if items.is_empty() || prev.as_ref() == Some(&items) {
                break;
            }
            out.extend(items.iter().cloned());
            // GitHub style: no `Link: rel="next"` means this was the last page.
            let no_next = hints
                .link
                .as_deref()
                .map_or(link_style, |l| !l.contains("rel=\"next\""));
            if hints.total.is_some_and(|t| out.len() >= t) || no_next {
                break;
            }
            prev = Some(items);
        }
        Ok(out)
    }
}

/// What the response headers say about the rest of a paginated list.
struct PageHints {
    total: Option<usize>,
    link: Option<String>,
}
