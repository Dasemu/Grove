//! Request shapes and response mapping of the forge client (`grove_providers::forge`) against a
//! scripted HTTP server.

use grove_core::config::{Protocol, Provider as ProviderCfg, ProviderKind};
use grove_providers::forge::{Client, MergeMethod, ReviewEvent};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::mpsc;
use std::thread;

/// Serves `(status, extra headers, body)` replies in order, one connection each, and reports every
/// raw request.
fn mock(replies: Vec<(u16, &'static str, &'static str)>) -> (String, mpsc::Receiver<String>) {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", l.local_addr().unwrap());
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        for (status, headers, body) in replies {
            let (mut s, _) = l.accept().unwrap();
            let mut buf = Vec::new();
            let mut chunk = [0u8; 4096];
            loop {
                let n = s.read(&mut chunk).unwrap();
                buf.extend_from_slice(&chunk[..n]);
                let text = String::from_utf8_lossy(&buf).to_string();
                if let Some(h) = text.find("\r\n\r\n") {
                    let len = text[..h]
                        .lines()
                        .find_map(|l| {
                            l.to_ascii_lowercase()
                                .strip_prefix("content-length:")
                                .map(|v| v.trim().parse::<usize>().unwrap())
                        })
                        .unwrap_or(0);
                    if buf.len() >= h + 4 + len {
                        break;
                    }
                }
                if n == 0 {
                    break;
                }
            }
            tx.send(String::from_utf8_lossy(&buf).to_string()).unwrap();
            let resp = format!(
                "HTTP/1.1 {status} X\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            s.write_all(resp.as_bytes()).unwrap();
        }
    });
    (url, rx)
}

fn client(kind: ProviderKind, url: &str) -> Client {
    Client::new(
        &ProviderCfg {
            kind,
            protocol: Protocol::Https,
            url: Some(url.to_string()),
        },
        "secret".into(),
    )
}

fn body(req: &str) -> serde_json::Value {
    serde_json::from_str(req.split("\r\n\r\n").nth(1).unwrap()).unwrap()
}

const JSON: &str = "Content-Type: application/json\r\n";

#[test]
fn github_pulls_are_mapped_and_merged_with_put() {
    let (url, rx) = mock(vec![
        (
            200,
            JSON,
            r#"[{"number":7,"title":"Add x","state":"closed","merged_at":"2026-01-02T00:00:00Z","user":{"login":"bob"},"head":{"ref":"feat/x","sha":"abc"},"base":{"ref":"main"},"updated_at":"2026-01-02T00:00:00Z","html_url":"h"}]"#,
        ),
        (200, JSON, r#"{"merged":true}"#),
    ]);
    let c = client(ProviderKind::Github, &url);
    let p = c.pulls("alice", "widget", "all").unwrap();
    let req = rx.recv().unwrap();
    assert!(
        req.starts_with(
            "GET /repos/alice/widget/pulls?state=all&sort=updated&direction=desc&per_page=50 "
        ),
        "{req}"
    );
    assert!(req.to_lowercase().contains("authorization: bearer secret"));
    assert_eq!(
        (
            p[0].number,
            p[0].state.as_str(),
            p[0].head.as_str(),
            p[0].author.as_str()
        ),
        (7, "merged", "feat/x", "bob")
    );
    c.merge("alice", "widget", 7, MergeMethod::Squash).unwrap();
    let req = rx.recv().unwrap();
    assert!(
        req.starts_with("PUT /repos/alice/widget/pulls/7/merge "),
        "{req}"
    );
    assert_eq!(body(&req)["merge_method"], "squash");
}

#[test]
fn gitea_merge_review_and_diff_use_their_own_shapes() {
    let diff = "diff --git a/a.txt b/a.txt\n--- a/a.txt\n+++ b/a.txt\n@@ -1 +1 @@\n-old\n+new\n";
    let (url, rx) = mock(vec![
        (200, JSON, "{}"),
        (200, JSON, "{}"),
        (200, "Content-Type: text/plain\r\n", diff),
    ]);
    let c = client(ProviderKind::Gitea, &url);
    c.merge("acme", "api", 3, MergeMethod::Rebase).unwrap();
    let req = rx.recv().unwrap();
    assert!(
        req.starts_with("POST /api/v1/repos/acme/api/pulls/3/merge "),
        "{req}"
    );
    assert_eq!(body(&req)["Do"], "rebase");
    c.review("acme", "api", 3, ReviewEvent::Approve, "lgtm")
        .unwrap();
    let req = rx.recv().unwrap();
    assert!(
        req.starts_with("POST /api/v1/repos/acme/api/pulls/3/reviews "),
        "{req}"
    );
    assert_eq!(body(&req)["event"], "APPROVED");
    let files = c.pull_files("acme", "api", 3).unwrap();
    let req = rx.recv().unwrap();
    assert!(
        req.starts_with("GET /api/v1/repos/acme/api/pulls/3.diff "),
        "{req}"
    );
    assert_eq!(
        (
            files[0].path.as_str(),
            files[0].additions,
            files[0].deletions
        ),
        ("a.txt", 1, 1)
    );
}

#[test]
fn github_review_event_is_approve() {
    let (url, rx) = mock(vec![(200, JSON, "{}")]);
    let c = client(ProviderKind::Github, &url);
    c.review("o", "r", 1, ReviewEvent::RequestChanges, "fix")
        .unwrap();
    let req = rx.recv().unwrap();
    assert_eq!(body(&req)["event"], "REQUEST_CHANGES");
}

#[test]
fn unchanged_get_is_revalidated_with_its_etag() {
    let (url, rx) = mock(vec![
        (
            200,
            "Content-Type: application/json\r\nETag: \"v1\"\r\n",
            r#"[{"name":"main"}]"#,
        ),
        (304, "ETag: \"v1\"\r\n", ""),
    ]);
    let c = client(ProviderKind::Github, &url);
    let first = c.branches("o", "r").unwrap();
    let _ = rx.recv().unwrap();
    let second = c.branches("o", "r").unwrap();
    let req = rx.recv().unwrap();
    assert!(
        req.to_lowercase().contains("if-none-match: \"v1\""),
        "{req}"
    );
    assert_eq!(first, second);
    assert_eq!(second, ["main"]);
}

#[test]
fn issues_leave_pull_requests_out() {
    let (url, rx) = mock(vec![(
        200,
        JSON,
        r#"[{"number":1,"title":"bug","state":"open","user":{"login":"a"},"labels":[{"name":"bug"}]},{"number":2,"title":"pr","state":"open","user":{"login":"a"},"pull_request":{}}]"#,
    )]);
    let c = client(ProviderKind::Gitea, &url);
    let v = c.issues("o", "r", "open").unwrap();
    let req = rx.recv().unwrap();
    assert!(req.contains("type=issues"), "{req}");
    assert_eq!(v.len(), 1);
    assert_eq!(v[0].labels, ["bug"]);
}

#[test]
fn github_inbox_merges_queries_without_duplicates() {
    let item = r#"{"items":[{"repository_url":"https://api.github.com/repos/acme/api","number":5,"title":"t","user":{"login":"x"},"updated_at":"2026-01-01T00:00:00Z","pull_request":{}}]}"#;
    let (url, rx) = mock(vec![
        (200, JSON, item),
        (200, JSON, item),
        (200, JSON, r#"{"items":[]}"#),
        (200, JSON, r#"{"items":[]}"#),
    ]);
    let c = client(ProviderKind::Github, &url);
    let v = c.inbox("alice", &["acme".to_string()]).unwrap();
    let first = rx.recv().unwrap();
    assert!(
        first.starts_with("GET /search/issues?q=is:open+review-requested:alice"),
        "{first}"
    );
    assert_eq!(v.len(), 1);
    assert_eq!(
        (
            v[0].owner.as_str(),
            v[0].repo.as_str(),
            v[0].is_pull,
            v[0].reason.as_str()
        ),
        ("acme", "api", true, "review requested")
    );
}

#[test]
fn file_contents_are_base64_decoded() {
    let (url, _rx) = mock(vec![(
        200,
        JSON,
        r#"{"content":"aGVs\nbG8=\n","encoding":"base64"}"#,
    )]);
    let c = client(ProviderKind::Gitea, &url);
    assert_eq!(c.file("o", "r", "main", "a.txt").unwrap(), "hello");
}

#[test]
fn commits_carry_their_parents() {
    let (url, rx) = mock(vec![(
        200,
        JSON,
        r#"[{"sha":"m1","commit":{"message":"Merge x\n\nbody","author":{"name":"Ann","date":"2026-01-02T00:00:00Z"}},"author":null,"parents":[{"sha":"a1","url":"u"},{"sha":"b1","url":"u"}]}]"#,
    )]);
    let c = client(ProviderKind::Gitea, &url);
    let v = c.commits("acme", "api", "main").unwrap();
    let req = rx.recv().unwrap();
    assert!(
        req.starts_with("GET /api/v1/repos/acme/api/commits?sha=main&limit=50"),
        "{req}"
    );
    assert_eq!(v[0].parents, vec!["a1".to_string(), "b1".to_string()]);
    assert_eq!(
        (v[0].title.as_str(), v[0].author.as_str()),
        ("Merge x", "Ann")
    );
}

#[test]
fn languages_are_shares_largest_first() {
    let (url, rx) = mock(vec![(200, JSON, r#"{"Shell":25,"Rust":75}"#)]);
    let c = client(ProviderKind::Github, &url);
    let v = c.languages("o", "r").unwrap();
    assert!(rx.recv().unwrap().starts_with("GET /repos/o/r/languages "));
    assert_eq!(
        v,
        vec![("Rust".to_string(), 75.0), ("Shell".to_string(), 25.0)]
    );
}

#[test]
fn github_inbox_asks_for_all_owners_in_one_search() {
    let item = r#"{"items":[{"repository_url":"https://api.github.com/repos/acme/api","number":9,"title":"t","user":{"login":"x"},"updated_at":"2026-01-01T00:00:00Z"}]}"#;
    let empty = r#"{"items":[]}"#;
    let (url, rx) = mock(vec![
        (200, JSON, empty),
        (200, JSON, empty),
        (200, JSON, empty),
        (200, JSON, item),
    ]);
    let c = client(ProviderKind::Github, &url);
    let v = c
        .inbox("alice", &["acme".to_string(), "alice".to_string()])
        .unwrap();
    let reqs: Vec<String> = (0..4).map(|_| rx.recv().unwrap()).collect();
    assert!(
        reqs[3].starts_with("GET /search/issues?q=is:open+user:acme+user:alice+archived:false"),
        "{}",
        reqs[3]
    );
    assert_eq!(v[0].reason, "in acme");
}

#[test]
fn github_draft_toggle_uses_graphql_with_the_node_id() {
    let (url, rx) = mock(vec![
        (
            200,
            JSON,
            r#"{"number":5,"title":"Add y","state":"open","draft":false,"node_id":"PR_kw5"}"#,
        ),
        (
            200,
            JSON,
            r#"{"data":{"convertPullRequestToDraft":{"pullRequest":{"isDraft":true}}}}"#,
        ),
        (
            200,
            JSON,
            r#"{"number":5,"title":"Add y","state":"open","draft":true,"node_id":"PR_kw5"}"#,
        ),
        (
            200,
            JSON,
            r#"{"errors":[{"message":"Resource not accessible by integration"}]}"#,
        ),
    ]);
    let c = client(ProviderKind::Github, &url);
    c.set_draft("alice", "widget", 5, true).unwrap();
    assert!(
        rx.recv()
            .unwrap()
            .starts_with("GET /repos/alice/widget/pulls/5 ")
    );
    let req = rx.recv().unwrap();
    assert!(req.starts_with("POST /graphql "), "{req}");
    let b = body(&req);
    assert!(
        b["query"]
            .as_str()
            .unwrap()
            .contains("convertPullRequestToDraft")
    );
    assert_eq!(b["variables"]["id"], "PR_kw5");
    let e = c.set_draft("alice", "widget", 5, false).unwrap_err();
    rx.recv().unwrap();
    let req = rx.recv().unwrap();
    assert!(
        body(&req)["query"]
            .as_str()
            .unwrap()
            .contains("markPullRequestReadyForReview")
    );
    assert!(e.to_string().contains("not accessible"), "{e}");
}

#[test]
fn gitea_draft_toggle_edits_the_wip_title_prefix() {
    let (url, rx) = mock(vec![
        (
            200,
            JSON,
            r#"{"number":3,"title":"[wip]  Fix z","state":"open","draft":true}"#,
        ),
        (
            200,
            JSON,
            r#"{"number":3,"title":"Fix z","state":"open","draft":false}"#,
        ),
        (200, JSON, r#"{"number":3,"title":"Fix z","state":"open"}"#),
        (
            200,
            JSON,
            r#"{"number":3,"title":"WIP: Fix z","state":"open"}"#,
        ),
    ]);
    let c = client(ProviderKind::Gitea, &url);
    c.set_draft("acme", "api", 3, false).unwrap();
    rx.recv().unwrap();
    let req = rx.recv().unwrap();
    assert!(
        req.starts_with("PATCH /api/v1/repos/acme/api/pulls/3 "),
        "{req}"
    );
    assert_eq!(body(&req)["title"], "Fix z");
    // Without a `draft` field (older Gitea), the WIP prefix alone marks the draft.
    c.set_draft("acme", "api", 3, true).unwrap();
    rx.recv().unwrap();
    assert_eq!(body(&rx.recv().unwrap())["title"], "WIP: Fix z");
}

#[test]
fn inbox_items_carry_the_draft_flag() {
    let (url, _rx) = mock(vec![
        (
            200,
            JSON,
            r#"[{"number":1,"title":"WIP: a","pull_request":{"merged":false},"repository":{"owner":"o","name":"r"},"user":{"login":"me"}},{"number":2,"title":"b","pull_request":{"draft":true},"repository":{"owner":"o","name":"r"},"user":{"login":"me"}},{"number":3,"title":"WIP: issue","repository":{"owner":"o","name":"r"},"user":{"login":"me"}},{"number":4,"title":"c","pull_request":{"draft":false},"repository":{"owner":"o","name":"r"},"user":{"login":"me"}}]"#,
        ),
        (200, JSON, "[]"),
        (200, JSON, "[]"),
    ]);
    let c = client(ProviderKind::Gitea, &url);
    let v = c.inbox("me", &[]).unwrap();
    let drafts: Vec<(u64, bool)> = v.iter().map(|i| (i.number, i.draft)).collect();
    assert_eq!(drafts, vec![(1, true), (2, true), (3, false), (4, false)]);
}

#[test]
fn repo_deletion_is_a_delete_of_the_repo_path() {
    for kind in [ProviderKind::Github, ProviderKind::Gitea] {
        let (url, rx) = mock(vec![
            (204, "", ""),
            (403, JSON, r#"{"message":"no scope"}"#),
        ]);
        let c = client(kind, &url);
        c.delete_repo("acme", "my repo").unwrap();
        let req = rx.recv().unwrap();
        assert!(
            req.starts_with("DELETE ") && req.contains("/repos/acme/my%20repo HTTP/1.1"),
            "{req}"
        );
        let e = c.delete_repo("acme", "x").unwrap_err().to_string();
        assert!(e.contains("no scope"), "{e}");
    }
}
