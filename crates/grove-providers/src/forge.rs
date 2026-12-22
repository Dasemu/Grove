//! Forge client for browsing and working with repos the way the forges' web UIs do: pull
//! requests, issues, comments, reviews, commits, diffs, files, actions, and an inbox of what
//! needs attention. One [`Client`] serves GitHub and Gitea/Forgejo; the two APIs share most
//! paths and differ in a few field names and endpoints, handled per [`Flavor`].
//!
//! Nothing here deletes anything on a forge.

use crate::http::Http;
use crate::{Error, Result};
use grove_core::config::{Provider as ProviderCfg, ProviderKind};
use serde_json::{Value, json};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Flavor {
    GitHub,
    Gitea,
}

pub struct Client {
    flavor: Flavor,
    http: Http,
    /// Web base (`https://github.com`, `https://git.example.com`), for links.
    web: String,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Account {
    pub login: String,
    pub name: String,
    pub orgs: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct RepoSummary {
    pub owner: String,
    pub name: String,
    pub description: String,
    pub private: bool,
    pub fork: bool,
    pub archived: bool,
    pub mirror: bool,
    pub empty: bool,
    pub default_branch: String,
    /// RFC 3339; the newer of the last push and the last update.
    pub updated_at: String,
    pub open_issues: u64,
    pub stars: u64,
    pub url: String,
    pub clone_url: String,
    pub ssh_url: String,
    pub mirror_of: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Pull {
    pub number: u64,
    pub title: String,
    pub body: String,
    /// `open`, `closed` or `merged`.
    pub state: String,
    pub draft: bool,
    /// GitHub's GraphQL node id (empty on Gitea), for the mutations REST lacks.
    pub node_id: String,
    pub author: String,
    pub head: String,
    pub head_sha: String,
    pub base: String,
    pub created_at: String,
    pub updated_at: String,
    pub comments: u64,
    pub mergeable: Option<bool>,
    pub url: String,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Issue {
    pub number: u64,
    pub title: String,
    pub body: String,
    /// `open` or `closed`.
    pub state: String,
    pub author: String,
    pub labels: Vec<String>,
    pub assignees: Vec<String>,
    pub created_at: String,
    pub updated_at: String,
    pub comments: u64,
    pub url: String,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Comment {
    pub author: String,
    pub body: String,
    pub created_at: String,
    /// For reviews: `APPROVED`, `CHANGES_REQUESTED`, `COMMENTED`; empty for plain comments.
    pub review: String,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Commit {
    pub sha: String,
    pub title: String,
    pub message: String,
    pub author: String,
    pub date: String,
    /// Parent commit ids (two or more for a merge).
    pub parents: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct FileDiff {
    pub path: String,
    /// `added`, `removed`, `modified`, `renamed`.
    pub status: String,
    pub additions: u64,
    pub deletions: u64,
    /// Unified diff hunks (may be empty for binary or very large files).
    pub patch: String,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Entry {
    pub name: String,
    pub path: String,
    /// `file`, `dir`, `symlink` or `submodule`.
    pub kind: String,
    pub size: u64,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Run {
    pub id: u64,
    pub name: String,
    pub title: String,
    pub branch: String,
    pub event: String,
    pub status: String,
    pub conclusion: String,
    pub created_at: String,
    pub sha: String,
    pub url: String,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Job {
    pub id: u64,
    pub name: String,
    pub status: String,
    pub conclusion: String,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Check {
    pub name: String,
    /// `success`, `failure`, `pending`, `neutral`, `skipped`, `cancelled`...
    pub state: String,
}

/// An open pull request or issue that may need attention.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct InboxItem {
    pub owner: String,
    pub repo: String,
    pub number: u64,
    pub title: String,
    pub is_pull: bool,
    /// A draft (work in progress) pull request.
    pub draft: bool,
    pub author: String,
    pub updated_at: String,
    pub url: String,
    /// Why it is listed: `review requested`, `assigned`, `yours`, `in <owner>`.
    pub reason: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReviewEvent {
    Approve,
    RequestChanges,
    Comment,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MergeMethod {
    Merge,
    Squash,
    Rebase,
}

/// `open`, `closed` or `all`.
pub type StateFilter<'a> = &'a str;

fn s(v: &Value, k: &str) -> String {
    match &v[k] {
        Value::String(x) => x.clone(),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

fn login(v: &Value) -> String {
    v["login"]
        .as_str()
        .or_else(|| v["username"].as_str())
        .unwrap_or_default()
        .to_string()
}

fn u(v: &Value, k: &str) -> u64 {
    v[k].as_u64().unwrap_or(0)
}

fn names(v: &Value, k: &str, field: &str) -> Vec<String> {
    v[k].as_array()
        .into_iter()
        .flatten()
        .filter_map(|x| x[field].as_str().map(str::to_string))
        .collect()
}

/// Percent-encodes a path segment or query value (RFC 3986 unreserved characters kept).
pub fn enc(v: &str) -> String {
    let mut out = String::new();
    for b in v.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// Like [`enc`], keeping `/` (file paths).
fn enc_path(p: &str) -> String {
    p.split('/').map(enc).collect::<Vec<_>>().join("/")
}

/// Decodes standard base64 (newlines ignored), as the contents APIs return file bodies.
pub fn base64_decode(input: &str) -> Option<Vec<u8>> {
    let val = |c: u8| -> Option<u32> {
        Some(match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            _ => return None,
        } as u32)
    };
    let clean: Vec<u8> = input
        .bytes()
        .filter(|c| !c.is_ascii_whitespace() && *c != b'=')
        .collect();
    let mut out = Vec::with_capacity(clean.len() * 3 / 4);
    for chunk in clean.chunks(4) {
        let mut acc = 0u32;
        for (i, c) in chunk.iter().enumerate() {
            acc |= val(*c)? << (18 - 6 * i);
        }
        let bytes = [(acc >> 16) as u8, (acc >> 8) as u8, acc as u8];
        let n = match chunk.len() {
            4 => 3,
            3 => 2,
            2 => 1,
            _ => return None,
        };
        out.extend_from_slice(&bytes[..n]);
    }
    Some(out)
}

/// Splits a unified diff (`git diff` output) into files.
pub fn parse_unified_diff(text: &str) -> Vec<FileDiff> {
    let mut files: Vec<FileDiff> = Vec::new();
    let mut in_hunks = false;
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("diff --git ") {
            // `a/<path> b/<path>`: take the b side (paths with spaces are rare; best effort).
            let path = rest
                .rsplit_once(" b/")
                .map(|(_, b)| b.to_string())
                .unwrap_or_else(|| rest.to_string());
            files.push(FileDiff {
                path,
                status: "modified".into(),
                ..Default::default()
            });
            in_hunks = false;
            continue;
        }
        let Some(f) = files.last_mut() else { continue };
        if !in_hunks {
            if line.starts_with("new file") {
                f.status = "added".into();
            } else if line.starts_with("deleted file") {
                f.status = "removed".into();
            } else if line.starts_with("rename to ") {
                f.status = "renamed".into();
            } else if line.starts_with("@@") {
                in_hunks = true;
            }
            if !in_hunks {
                continue;
            }
        }
        if line.starts_with('+') && !line.starts_with("+++") {
            f.additions += 1;
        } else if line.starts_with('-') && !line.starts_with("---") {
            f.deletions += 1;
        }
        f.patch.push_str(line);
        f.patch.push('\n');
    }
    files
}

impl Client {
    /// The client for `cfg`, authenticated with `token`.
    pub fn new(cfg: &ProviderCfg, token: String) -> Client {
        let url = cfg.url.as_deref().unwrap_or_default().trim_end_matches('/');
        match cfg.kind {
            ProviderKind::Github => {
                let (api, web) = if url.is_empty() || url == "https://github.com" {
                    (
                        "https://api.github.com".to_string(),
                        "https://github.com".to_string(),
                    )
                } else if let Some(host) = url.strip_suffix("/api/v3") {
                    (url.to_string(), host.to_string())
                } else {
                    (url.to_string(), url.to_string())
                };
                Client {
                    flavor: Flavor::GitHub,
                    http: Http::new(&api, format!("Bearer {token}")),
                    web,
                }
            }
            ProviderKind::Gitea | ProviderKind::Forgejo => Client {
                flavor: Flavor::Gitea,
                http: Http::new(&format!("{url}/api/v1"), format!("token {token}")),
                web: url.to_string(),
            },
        }
    }

    pub fn flavor(&self) -> Flavor {
        self.flavor
    }

    /// Web page of a repo (for "open in browser").
    pub fn web_url(&self, owner: &str, repo: &str) -> String {
        format!("{}/{owner}/{repo}", self.web)
    }

    fn get(&self, path: &str) -> Result<Value> {
        self.http.ok("GET", path, None)
    }

    fn rp(owner: &str, repo: &str) -> String {
        format!("/repos/{}/{}", enc(owner), enc(repo))
    }

    /// Page size parameter name.
    fn lim(&self) -> &'static str {
        match self.flavor {
            Flavor::GitHub => "per_page",
            Flavor::Gitea => "limit",
        }
    }

    // ---------- accounts and repos ----------

    pub fn account(&self) -> Result<Account> {
        let u = self.get("/user")?;
        let orgs = self
            .http
            .pages("/user/orgs", 50, self.lim(), self.flavor == Flavor::GitHub)?;
        Ok(Account {
            login: login(&u),
            name: s(
                &u,
                if self.flavor == Flavor::GitHub {
                    "name"
                } else {
                    "full_name"
                },
            ),
            orgs: orgs.iter().map(login).filter(|l| !l.is_empty()).collect(),
        })
    }

    fn repo_summary(&self, v: &Value) -> RepoSummary {
        let pushed = s(v, "pushed_at");
        let updated = s(v, "updated_at");
        let mirror_of = match self.flavor {
            Flavor::GitHub => v["mirror_url"].as_str().map(str::to_string),
            Flavor::Gitea => v["mirror"]
                .as_bool()
                .unwrap_or(false)
                .then(|| s(v, "original_url")),
        }
        .filter(|x| !x.is_empty());
        RepoSummary {
            owner: login(&v["owner"]),
            name: s(v, "name"),
            description: s(v, "description"),
            private: v["private"].as_bool().unwrap_or(false),
            fork: v["fork"].as_bool().unwrap_or(false),
            archived: v["archived"].as_bool().unwrap_or(false),
            mirror: mirror_of.is_some() || v["mirror"].as_bool().unwrap_or(false),
            empty: v["empty"].as_bool().unwrap_or(false) || v["size"].as_u64() == Some(0),
            default_branch: v["default_branch"].as_str().unwrap_or("main").to_string(),
            updated_at: if pushed > updated { pushed } else { updated },
            open_issues: u(v, "open_issues_count"),
            stars: u(v, "stargazers_count").max(u(v, "stars_count")),
            url: s(v, "html_url"),
            clone_url: s(v, "clone_url"),
            ssh_url: s(v, "ssh_url"),
            mirror_of,
        }
    }

    /// Repos owned by `owner` (an organisation, or the authenticated user when it equals
    /// `me`), most recently updated first.
    pub fn owner_repos(&self, owner: &str, me: &str) -> Result<Vec<RepoSummary>> {
        let gh = self.flavor == Flavor::GitHub;
        let list = if owner.eq_ignore_ascii_case(me) {
            let path = if gh {
                "/user/repos?affiliation=owner&sort=updated".to_string()
            } else {
                "/user/repos".to_string()
            };
            self.http.pages(&path, 100, self.lim(), gh)?
        } else {
            let org = format!(
                "/orgs/{}/repos{}",
                enc(owner),
                if gh { "?type=all&sort=updated" } else { "" }
            );
            match self.http.pages(&org, 100, self.lim(), gh) {
                Err(Error::Api { status: 404, .. }) => {
                    self.http
                        .pages(&format!("/users/{}/repos", enc(owner)), 100, self.lim(), gh)?
                }
                r => r?,
            }
        };
        let mut out: Vec<RepoSummary> = list
            .iter()
            .map(|v| self.repo_summary(v))
            .filter(|r| r.owner.eq_ignore_ascii_case(owner))
            .collect();
        out.sort_by(|a, b| b.updated_at.cmp(&a.updated_at));
        Ok(out)
    }

    pub fn repo(&self, owner: &str, repo: &str) -> Result<RepoSummary> {
        Ok(self.repo_summary(&self.get(&Self::rp(owner, repo))?))
    }

    pub fn branches(&self, owner: &str, repo: &str) -> Result<Vec<String>> {
        let v = self.http.pages(
            &format!("{}/branches", Self::rp(owner, repo)),
            100,
            self.lim(),
            self.flavor == Flavor::GitHub,
        )?;
        Ok(v.iter().map(|b| s(b, "name")).collect())
    }

    /// Languages of a repository with their share in percent, largest first.
    pub fn languages(&self, owner: &str, repo: &str) -> Result<Vec<(String, f64)>> {
        let v = self.get(&format!("{}/languages", Self::rp(owner, repo)))?;
        let mut out: Vec<(String, f64)> = v
            .as_object()
            .into_iter()
            .flatten()
            .filter_map(|(k, n)| n.as_f64().map(|n| (k.clone(), n)))
            .collect();
        let total: f64 = out.iter().map(|x| x.1).sum();
        if total > 0.0 {
            for x in &mut out {
                x.1 = x.1 * 100.0 / total;
            }
        }
        out.sort_by(|a, b| b.1.total_cmp(&a.1));
        Ok(out)
    }

    // ---------- pull requests ----------

    fn pull(&self, v: &Value) -> Pull {
        let merged = v["merged"].as_bool().unwrap_or(false) || !v["merged_at"].is_null();
        let state = if merged {
            "merged".to_string()
        } else {
            s(v, "state")
        };
        Pull {
            number: u(v, "number"),
            title: s(v, "title"),
            body: s(v, "body"),
            state,
            draft: v["draft"].as_bool().unwrap_or(false)
                || (self.flavor == Flavor::Gitea && wip_title(&s(v, "title"))),
            node_id: s(v, "node_id"),
            author: login(&v["user"]),
            head: s(&v["head"], "ref"),
            head_sha: s(&v["head"], "sha"),
            base: s(&v["base"], "ref"),
            created_at: s(v, "created_at"),
            updated_at: s(v, "updated_at"),
            comments: u(v, "comments") + u(v, "review_comments"),
            mergeable: v["mergeable"].as_bool(),
            url: s(v, "html_url"),
        }
    }

    pub fn pulls(&self, owner: &str, repo: &str, state: StateFilter) -> Result<Vec<Pull>> {
        let sort = match self.flavor {
            Flavor::GitHub => "sort=updated&direction=desc",
            Flavor::Gitea => "sort=recentupdate",
        };
        let v = self.get(&format!(
            "{}/pulls?state={}&{sort}&{}=50",
            Self::rp(owner, repo),
            enc(state),
            self.lim()
        ))?;
        Ok(v.as_array()
            .into_iter()
            .flatten()
            .map(|p| self.pull(p))
            .collect())
    }

    pub fn pull_detail(&self, owner: &str, repo: &str, n: u64) -> Result<Pull> {
        Ok(self.pull(&self.get(&format!("{}/pulls/{n}", Self::rp(owner, repo)))?))
    }

    pub fn pull_files(&self, owner: &str, repo: &str, n: u64) -> Result<Vec<FileDiff>> {
        match self.flavor {
            Flavor::GitHub => {
                let v = self.http.pages(
                    &format!("{}/pulls/{n}/files", Self::rp(owner, repo)),
                    100,
                    "per_page",
                    true,
                )?;
                Ok(v.iter().map(github_file).collect())
            }
            Flavor::Gitea => {
                let text = self.http.text(
                    "GET",
                    &format!("{}/pulls/{n}.diff", Self::rp(owner, repo)),
                    "text/plain",
                )?;
                Ok(parse_unified_diff(&text))
            }
        }
    }

    pub fn pull_commits(&self, owner: &str, repo: &str, n: u64) -> Result<Vec<Commit>> {
        let v = self.get(&format!(
            "{}/pulls/{n}/commits?{}=100",
            Self::rp(owner, repo),
            self.lim()
        ))?;
        Ok(v.as_array().into_iter().flatten().map(commit).collect())
    }

    /// Reviews (approve / request changes / comment) of a pull request, oldest first.
    pub fn reviews(&self, owner: &str, repo: &str, n: u64) -> Result<Vec<Comment>> {
        let v = self.get(&format!("{}/pulls/{n}/reviews", Self::rp(owner, repo)))?;
        Ok(v.as_array()
            .into_iter()
            .flatten()
            .map(|r| {
                let state = s(r, "state");
                Comment {
                    author: login(&r["user"]),
                    body: s(r, "body"),
                    created_at: {
                        let t = s(r, "submitted_at");
                        if t.is_empty() { s(r, "created_at") } else { t }
                    },
                    review: match state.as_str() {
                        "REQUEST_CHANGES" => "CHANGES_REQUESTED".into(),
                        "COMMENT" => "COMMENTED".into(),
                        _ => state,
                    },
                }
            })
            .filter(|c| c.review != "PENDING")
            .collect())
    }

    // ---------- issues and comments ----------

    fn issue(&self, v: &Value) -> Issue {
        Issue {
            number: u(v, "number"),
            title: s(v, "title"),
            body: s(v, "body"),
            state: s(v, "state"),
            author: login(&v["user"]),
            labels: names(v, "labels", "name"),
            assignees: v["assignees"]
                .as_array()
                .into_iter()
                .flatten()
                .map(login)
                .collect(),
            created_at: s(v, "created_at"),
            updated_at: s(v, "updated_at"),
            comments: u(v, "comments"),
            url: s(v, "html_url"),
        }
    }

    /// Issues only (pull requests, which the issues endpoints also list, are left out).
    pub fn issues(&self, owner: &str, repo: &str, state: StateFilter) -> Result<Vec<Issue>> {
        let q = match self.flavor {
            Flavor::GitHub => "sort=updated&direction=desc",
            Flavor::Gitea => "type=issues",
        };
        let v = self.get(&format!(
            "{}/issues?state={}&{q}&{}=50",
            Self::rp(owner, repo),
            enc(state),
            self.lim()
        ))?;
        Ok(v.as_array()
            .into_iter()
            .flatten()
            .filter(|i| i["pull_request"].is_null())
            .map(|i| self.issue(i))
            .collect())
    }

    pub fn issue_detail(&self, owner: &str, repo: &str, n: u64) -> Result<Issue> {
        Ok(self.issue(&self.get(&format!("{}/issues/{n}", Self::rp(owner, repo)))?))
    }

    /// Conversation comments of an issue or pull request, oldest first.
    pub fn comments(&self, owner: &str, repo: &str, n: u64) -> Result<Vec<Comment>> {
        let v = self.http.pages(
            &format!("{}/issues/{n}/comments", Self::rp(owner, repo)),
            100,
            self.lim(),
            self.flavor == Flavor::GitHub,
        )?;
        Ok(v.iter()
            .map(|c| Comment {
                author: login(&c["user"]),
                body: s(c, "body"),
                created_at: s(c, "created_at"),
                review: String::new(),
            })
            .collect())
    }

    // ---------- commits and code ----------

    pub fn commits(&self, owner: &str, repo: &str, branch: &str) -> Result<Vec<Commit>> {
        let extra = match self.flavor {
            Flavor::GitHub => "",
            Flavor::Gitea => "&stat=false&files=false&verification=false",
        };
        let v = self.get(&format!(
            "{}/commits?sha={}&{}=50{extra}",
            Self::rp(owner, repo),
            enc(branch),
            self.lim()
        ))?;
        Ok(v.as_array().into_iter().flatten().map(commit).collect())
    }

    pub fn commit_diff(&self, owner: &str, repo: &str, sha: &str) -> Result<Vec<FileDiff>> {
        match self.flavor {
            Flavor::GitHub => {
                let v = self.get(&format!("{}/commits/{}", Self::rp(owner, repo), enc(sha)))?;
                Ok(v["files"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(github_file)
                    .collect())
            }
            Flavor::Gitea => {
                let text = self.http.text(
                    "GET",
                    &format!("{}/git/commits/{}.diff", Self::rp(owner, repo), enc(sha)),
                    "text/plain",
                )?;
                Ok(parse_unified_diff(&text))
            }
        }
    }

    /// Entries of a directory (`path` empty = the root), directories first.
    pub fn tree(&self, owner: &str, repo: &str, rev: &str, path: &str) -> Result<Vec<Entry>> {
        let v = self.get(&format!(
            "{}/contents/{}?ref={}",
            Self::rp(owner, repo),
            enc_path(path),
            enc(rev)
        ))?;
        let mut out: Vec<Entry> = v
            .as_array()
            .into_iter()
            .flatten()
            .map(|e| Entry {
                name: s(e, "name"),
                path: s(e, "path"),
                kind: s(e, "type"),
                size: u(e, "size"),
            })
            .collect();
        out.sort_by(|a, b| {
            (a.kind != "dir", a.name.to_lowercase()).cmp(&(b.kind != "dir", b.name.to_lowercase()))
        });
        Ok(out)
    }

    /// A file's text (lossy UTF-8). Binary files come back as a short note.
    pub fn file(&self, owner: &str, repo: &str, rev: &str, path: &str) -> Result<String> {
        let v = self.get(&format!(
            "{}/contents/{}?ref={}",
            Self::rp(owner, repo),
            enc_path(path),
            enc(rev)
        ))?;
        let raw = v["content"].as_str().unwrap_or_default();
        let bytes = base64_decode(raw)
            .ok_or_else(|| Error::Other("the forge sent undecodable file content".into()))?;
        if bytes.iter().take(8000).any(|b| *b == 0) {
            return Ok(format!("(binary file, {} bytes)", bytes.len()));
        }
        Ok(String::from_utf8_lossy(&bytes).into_owned())
    }

    /// The README at the root of `rev`, if any: (file name, text).
    pub fn readme(&self, owner: &str, repo: &str, rev: &str) -> Result<Option<(String, String)>> {
        let root = self.tree(owner, repo, rev, "")?;
        let Some(e) = root
            .iter()
            .filter(|e| e.kind == "file" && e.name.to_lowercase().starts_with("readme"))
            .min_by_key(|e| (!e.name.to_lowercase().ends_with(".md"), e.name.len()))
        else {
            return Ok(None);
        };
        Ok(Some((
            e.name.clone(),
            self.file(owner, repo, rev, &e.path)?,
        )))
    }

    // ---------- CI ----------

    /// Check runs and commit statuses of `rev`.
    pub fn checks(&self, owner: &str, repo: &str, rev: &str) -> Result<Vec<Check>> {
        let base = Self::rp(owner, repo);
        let mut out = Vec::new();
        if self.flavor == Flavor::GitHub
            && let Ok(v) = self.get(&format!(
                "{base}/commits/{}/check-runs?per_page=100",
                enc(rev)
            ))
        {
            for c in v["check_runs"].as_array().into_iter().flatten() {
                let st = s(c, "status");
                out.push(Check {
                    name: s(c, "name"),
                    state: if st == "completed" {
                        s(c, "conclusion")
                    } else {
                        "pending".into()
                    },
                });
            }
        }
        let v = self.get(&format!("{base}/commits/{}/status", enc(rev)))?;
        for c in v["statuses"].as_array().into_iter().flatten() {
            let state = c["state"]
                .as_str()
                .or_else(|| c["status"].as_str())
                .unwrap_or("pending");
            out.push(Check {
                name: s(c, "context"),
                state: if state == "error" {
                    "failure".into()
                } else {
                    state.to_string()
                },
            });
        }
        Ok(out)
    }

    /// Recent workflow runs (GitHub Actions; Gitea/Forgejo Actions on versions that have the
    /// runs API).
    pub fn runs(&self, owner: &str, repo: &str) -> Result<Vec<Run>> {
        let v = self.get(&format!(
            "{}/actions/runs?{}=30",
            Self::rp(owner, repo),
            self.lim()
        ))?;
        Ok(v["workflow_runs"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|r| Run {
                id: u(r, "id"),
                name: {
                    let n = s(r, "name");
                    if n.is_empty() { s(r, "path") } else { n }
                },
                title: s(r, "display_title"),
                branch: s(r, "head_branch"),
                event: s(r, "event"),
                status: s(r, "status"),
                conclusion: s(r, "conclusion"),
                created_at: s(r, "created_at"),
                sha: s(r, "head_sha"),
                url: s(r, "html_url"),
            })
            .collect())
    }

    pub fn jobs(&self, owner: &str, repo: &str, run: u64) -> Result<Vec<Job>> {
        let v = self.get(&format!(
            "{}/actions/runs/{run}/jobs",
            Self::rp(owner, repo)
        ))?;
        Ok(v["jobs"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|j| Job {
                id: u(j, "id"),
                name: s(j, "name"),
                status: s(j, "status"),
                conclusion: s(j, "conclusion"),
            })
            .collect())
    }

    /// A job's log as text (the last `max` bytes).
    pub fn job_log(&self, owner: &str, repo: &str, job: u64, max: usize) -> Result<String> {
        let text = self.http.text(
            "GET",
            &format!("{}/actions/jobs/{job}/logs", Self::rp(owner, repo)),
            "text/plain",
        )?;
        if text.len() <= max {
            return Ok(text);
        }
        let mut cut = text.len() - max;
        while !text.is_char_boundary(cut) {
            cut += 1;
        }
        Ok(format!("(… earlier output cut)\n{}", &text[cut..]))
    }

    // ---------- inbox ----------

    /// Open pull requests and issues that may need attention: review requested from `me`,
    /// assigned to `me`, opened by `me`, and everything open in the repos of `owners`.
    pub fn inbox(&self, me: &str, owners: &[String]) -> Result<Vec<InboxItem>> {
        let mut out: Vec<InboxItem> = Vec::new();
        let mut push = |items: Vec<InboxItem>| {
            for i in items {
                if !out.iter().any(|o| {
                    o.number == i.number
                        && o.repo.eq_ignore_ascii_case(&i.repo)
                        && o.owner.eq_ignore_ascii_case(&i.owner)
                }) {
                    out.push(i);
                }
            }
        };
        match self.flavor {
            Flavor::GitHub => {
                let me = enc(me);
                // Search has its own, small rate limits (and secondary limits on bursts): one
                // query per question, and all the owners in one query (repeated `user:`
                // qualifiers are ORed).
                let mut queries: Vec<(String, String)> = vec![
                    (
                        format!("is:open+review-requested:{me}"),
                        "review requested".into(),
                    ),
                    (format!("is:open+assignee:{me}"), "assigned".into()),
                    (format!("is:open+author:{me}"), "yours".into()),
                ];
                let users: Vec<String> =
                    owners.iter().map(|o| format!("user:{}", enc(o))).collect();
                if !users.is_empty() {
                    queries.push((
                        format!("is:open+{}", users.join("+")),
                        "in your owners".into(),
                    ));
                }
                for (q, why) in queries {
                    let v = self.get(&format!(
                        "/search/issues?q={q}+archived:false&sort=updated&order=desc&per_page=50"
                    ))?;
                    push(
                        v["items"]
                            .as_array()
                            .into_iter()
                            .flatten()
                            .map(|i| {
                                let mut it = github_inbox(i, &why);
                                if why == "in your owners" {
                                    it.reason = format!("in {}", it.owner);
                                }
                                it
                            })
                            .collect(),
                    );
                }
            }
            Flavor::Gitea => {
                let mut queries: Vec<(String, String)> = vec![
                    ("review_requested=true".into(), "review requested".into()),
                    ("assigned=true".into(), "assigned".into()),
                    ("created=true".into(), "yours".into()),
                ];
                for o in owners {
                    queries.push((format!("owner={}", enc(o)), format!("in {o}")));
                }
                for (q, why) in queries {
                    let v = self.get(&format!("/repos/issues/search?state=open&{q}&limit=50"))?;
                    push(
                        v.as_array()
                            .into_iter()
                            .flatten()
                            .map(|i| gitea_inbox(i, &why))
                            .collect(),
                    );
                }
            }
        }
        out.sort_by(|a, b| b.updated_at.cmp(&a.updated_at));
        Ok(out)
    }

    // ---------- writes ----------

    /// Makes `branch` the repo's default branch.
    pub fn set_default_branch(&self, owner: &str, repo: &str, branch: &str) -> Result<()> {
        self.http.ok(
            "PATCH",
            &Self::rp(owner, repo),
            Some(&json!({ "default_branch": branch })),
        )?;
        Ok(())
    }

    /// Deletes the repository on the forge (`DELETE /repos/{owner}/{repo}`). It cannot be undone.
    /// GitHub tokens need the `delete_repo` scope; Gitea and Forgejo need the owner or an admin.
    pub fn delete_repo(&self, owner: &str, repo: &str) -> Result<()> {
        self.http.ok("DELETE", &Self::rp(owner, repo), None)?;
        Ok(())
    }

    pub fn comment(&self, owner: &str, repo: &str, n: u64, body: &str) -> Result<()> {
        self.http.ok(
            "POST",
            &format!("{}/issues/{n}/comments", Self::rp(owner, repo)),
            Some(&json!({ "body": body })),
        )?;
        Ok(())
    }

    pub fn review(
        &self,
        owner: &str,
        repo: &str,
        n: u64,
        event: ReviewEvent,
        body: &str,
    ) -> Result<()> {
        let event = match (self.flavor, event) {
            (Flavor::GitHub, ReviewEvent::Approve) => "APPROVE",
            (Flavor::Gitea, ReviewEvent::Approve) => "APPROVED",
            (_, ReviewEvent::RequestChanges) => "REQUEST_CHANGES",
            (_, ReviewEvent::Comment) => "COMMENT",
        };
        self.http.ok(
            "POST",
            &format!("{}/pulls/{n}/reviews", Self::rp(owner, repo)),
            Some(&json!({ "event": event, "body": body })),
        )?;
        Ok(())
    }

    pub fn merge(&self, owner: &str, repo: &str, n: u64, how: MergeMethod) -> Result<()> {
        let path = format!("{}/pulls/{n}/merge", Self::rp(owner, repo));
        match self.flavor {
            Flavor::GitHub => {
                let m = match how {
                    MergeMethod::Merge => "merge",
                    MergeMethod::Squash => "squash",
                    MergeMethod::Rebase => "rebase",
                };
                self.http
                    .ok("PUT", &path, Some(&json!({ "merge_method": m })))?;
            }
            Flavor::Gitea => {
                let m = match how {
                    MergeMethod::Merge => "merge",
                    MergeMethod::Squash => "squash",
                    MergeMethod::Rebase => "rebase",
                };
                self.http.ok("POST", &path, Some(&json!({ "Do": m })))?;
            }
        }
        Ok(())
    }

    pub fn create_pull(
        &self,
        owner: &str,
        repo: &str,
        head: &str,
        base: &str,
        title: &str,
        body: &str,
    ) -> Result<Pull> {
        let v = self.http.ok(
            "POST",
            &format!("{}/pulls", Self::rp(owner, repo)),
            Some(&json!({ "head": head, "base": base, "title": title, "body": body })),
        )?;
        Ok(self.pull(&v))
    }

    pub fn create_issue(&self, owner: &str, repo: &str, title: &str, body: &str) -> Result<Issue> {
        let v = self.http.ok(
            "POST",
            &format!("{}/issues", Self::rp(owner, repo)),
            Some(&json!({ "title": title, "body": body })),
        )?;
        Ok(self.issue(&v))
    }

    /// Closes or reopens an issue or pull request.
    pub fn set_state(&self, owner: &str, repo: &str, n: u64, open: bool, pull: bool) -> Result<()> {
        let kind = if pull { "pulls" } else { "issues" };
        self.http.ok(
            "PATCH",
            &format!("{}/{kind}/{n}", Self::rp(owner, repo)),
            Some(&json!({ "state": if open { "open" } else { "closed" } })),
        )?;
        Ok(())
    }

    /// Turns pull request `n` into a draft, or marks it ready for review. GitHub's REST API can't
    /// do this, so it goes through GraphQL; Gitea and Forgejo derive drafts from a `WIP:` title
    /// prefix, so the title is edited.
    pub fn set_draft(&self, owner: &str, repo: &str, n: u64, draft: bool) -> Result<()> {
        let p = self.pull_detail(owner, repo, n)?;
        match self.flavor {
            Flavor::GitHub => {
                let m = if draft {
                    "convertPullRequestToDraft"
                } else {
                    "markPullRequestReadyForReview"
                };
                let q = format!(
                    "mutation($id: ID!) {{ {m}(input: {{pullRequestId: $id}}) {{ pullRequest {{ isDraft }} }} }}"
                );
                let v = self.graphql(&q, json!({ "id": p.node_id }))?;
                if v["data"][m]["pullRequest"]["isDraft"].as_bool() != Some(draft) {
                    return Err(Error::Other(format!("{m} did not change the pull request")));
                }
            }
            Flavor::Gitea => {
                let v = self.http.ok(
                    "PATCH",
                    &format!("{}/pulls/{n}", Self::rp(owner, repo)),
                    Some(&json!({ "title": wip_retitle(&p.title, draft) })),
                )?;
                if self.pull(&v).draft != draft {
                    return Err(Error::Other(
                        "the forge still reports the old draft state (a custom WIP prefix?)".into(),
                    ));
                }
            }
        }
        Ok(())
    }

    /// A GitHub GraphQL request; GraphQL errors (answered with a 200) become [`Error::Api`].
    fn graphql(&self, query: &str, variables: Value) -> Result<Value> {
        // api.github.com/graphql, or <host>/api/graphql next to GHES's <host>/api/v3.
        let ghes = self
            .http
            .base()
            .strip_suffix("/v3")
            .map(|b| self.http.rebased(b));
        let v = ghes.as_ref().unwrap_or(&self.http).ok(
            "POST",
            "/graphql",
            Some(&json!({ "query": query, "variables": variables })),
        )?;
        if let Some(e) = v["errors"].as_array().and_then(|e| e.first()) {
            return Err(Error::Api {
                status: 200,
                message: e["message"].as_str().unwrap_or("GraphQL error").to_string(),
            });
        }
        Ok(v)
    }
}

fn commit(c: &Value) -> Commit {
    let message = s(&c["commit"], "message");
    let author = {
        let l = login(&c["author"]);
        if l.is_empty() {
            s(&c["commit"]["author"], "name")
        } else {
            l
        }
    };
    Commit {
        sha: s(c, "sha"),
        title: message.lines().next().unwrap_or_default().to_string(),
        message,
        author,
        date: s(&c["commit"]["author"], "date"),
        parents: c["parents"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|p| s(p, "sha"))
            .filter(|p| !p.is_empty())
            .collect(),
    }
}

fn github_file(f: &Value) -> FileDiff {
    FileDiff {
        path: s(f, "filename"),
        status: s(f, "status"),
        additions: u(f, "additions"),
        deletions: u(f, "deletions"),
        patch: s(f, "patch"),
    }
}

fn github_inbox(i: &Value, why: &str) -> InboxItem {
    // `repository_url`: https://api.github.com/repos/<owner>/<repo>
    let repo_url = s(i, "repository_url");
    let mut parts = repo_url.rsplit('/');
    let repo = parts.next().unwrap_or_default().to_string();
    let owner = parts.next().unwrap_or_default().to_string();
    InboxItem {
        owner,
        repo,
        number: u(i, "number"),
        title: s(i, "title"),
        is_pull: !i["pull_request"].is_null(),
        draft: i["draft"].as_bool().unwrap_or(false),
        author: login(&i["user"]),
        updated_at: s(i, "updated_at"),
        url: s(i, "html_url"),
        reason: why.to_string(),
    }
}

fn gitea_inbox(i: &Value, why: &str) -> InboxItem {
    let r = &i["repository"];
    InboxItem {
        owner: s(r, "owner"),
        repo: s(r, "name"),
        number: u(i, "number"),
        title: s(i, "title"),
        is_pull: !i["pull_request"].is_null(),
        draft: !i["pull_request"].is_null()
            && (i["pull_request"]["draft"].as_bool().unwrap_or(false) || wip_title(&s(i, "title"))),
        author: login(&i["user"]),
        updated_at: s(i, "updated_at"),
        url: s(i, "html_url"),
        reason: why.to_string(),
    }
}

/// Gitea's default work-in-progress title prefixes (`WORK_IN_PROGRESS_PREFIXES`); a pull request
/// whose title starts with one is a draft there.
const WIP_PREFIXES: [&str; 2] = ["WIP:", "[WIP]"];

fn wip_prefix_len(title: &str) -> Option<usize> {
    WIP_PREFIXES.iter().find_map(|p| {
        title
            .get(..p.len())
            .filter(|h| h.eq_ignore_ascii_case(p))
            .map(|_| p.len())
    })
}

fn wip_title(title: &str) -> bool {
    wip_prefix_len(title).is_some()
}

/// The title of a pull request turned into (`draft`) or out of a Gitea draft.
fn wip_retitle(title: &str, draft: bool) -> String {
    match (wip_prefix_len(title), draft) {
        (Some(_), true) => title.to_string(),
        (None, true) => format!("WIP: {title}"),
        (Some(n), false) => title[n..].trim_start().to_string(),
        (None, false) => title.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_round_trip_of_known_values() {
        assert_eq!(base64_decode("aGVsbG8=").unwrap(), b"hello");
        assert_eq!(
            base64_decode("aGVs\nbG8gd29y\nbGQ=").unwrap(),
            b"hello world"
        );
        assert_eq!(base64_decode("").unwrap(), b"");
        assert!(base64_decode("a").is_none());
    }

    #[test]
    fn unified_diff_is_split_per_file() {
        let d = "diff --git a/x.txt b/x.txt\nindex 1..2 100644\n--- a/x.txt\n+++ b/x.txt\n@@ -1 +1,2 @@\n-a\n+b\n+c\ndiff --git a/n.rs b/n.rs\nnew file mode 100644\n--- /dev/null\n+++ b/n.rs\n@@ -0,0 +1 @@\n+fn main() {}\n";
        let f = parse_unified_diff(d);
        assert_eq!(f.len(), 2);
        assert_eq!(
            (f[0].path.as_str(), f[0].additions, f[0].deletions),
            ("x.txt", 2, 1)
        );
        assert_eq!(f[1].status, "added");
        assert!(f[0].patch.starts_with("@@ -1 +1,2 @@\n-a\n"));
    }

    #[test]
    fn encoding_keeps_unreserved_and_slashes_in_paths() {
        assert_eq!(enc("a b/c"), "a%20b%2Fc");
        assert_eq!(enc_path("src/a b.rs"), "src/a%20b.rs");
    }
}
