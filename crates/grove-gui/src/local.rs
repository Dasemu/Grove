//! Reads of a repository's code from its local bare clone (`<root>/<group>/<repo>/.bare`):
//! branches, directory listings, files, and the last commit of the branch and of each entry.
//! The Code tab uses these when the repository is on this machine (instant, works offline) and
//! falls back to the forge otherwise. A branch is read from the remote-tracking ref (what the
//! forge shows), or from the local branch when there is none.

use grove_core::git::Git;
use grove_providers::forge::Entry;
use std::path::Path;

/// The last commit of a branch or of a path.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Last {
    pub sha: String,
    pub author: String,
    pub date: String,
    pub title: String,
}

fn refs(g: &Git) -> anyhow::Result<Vec<String>> {
    Ok(g.run(&[
        "for-each-ref",
        "--format=%(refname)",
        "refs/remotes",
        "refs/heads",
    ])?
    .lines()
    .map(str::to_string)
    .collect())
}

/// Branch names (remote-tracking and local, without duplicates or `HEAD`).
pub fn branches(bare: &Path) -> anyhow::Result<Vec<String>> {
    let mut out: Vec<String> = Vec::new();
    for r in refs(&Git::new(bare))? {
        let name = match r.strip_prefix("refs/remotes/") {
            Some(rest) => rest.split_once('/').map(|x| x.1).unwrap_or(""),
            None => r.strip_prefix("refs/heads/").unwrap_or(""),
        };
        if !name.is_empty() && name != "HEAD" && !out.iter().any(|o| o == name) {
            out.push(name.to_string());
        }
    }
    Ok(out)
}

/// The ref to read `branch` from.
pub fn resolve(bare: &Path, branch: &str) -> anyhow::Result<String> {
    let all = refs(&Git::new(bare))?;
    all.iter()
        .find(|r| {
            r.strip_prefix("refs/remotes/")
                .and_then(|x| x.split_once('/'))
                .is_some_and(|(_, b)| b == branch)
        })
        .or_else(|| all.iter().find(|r| *r == &format!("refs/heads/{branch}")))
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("branch {branch:?} is not in the local clone"))
}

/// Entries of directory `path` (empty = the root) at `rev`, directories first.
pub fn tree(bare: &Path, rev: &str, path: &str) -> anyhow::Result<Vec<Entry>> {
    let spec = format!("{rev}:{path}");
    let out = Git::new(bare).run(&["ls-tree", "-l", "-z", &spec])?;
    let mut v: Vec<Entry> = out
        .split('\0')
        .filter_map(|rec| {
            let (meta, name) = rec.split_once('\t')?;
            let f: Vec<&str> = meta.split_whitespace().collect();
            if f.len() < 4 {
                return None;
            }
            let kind = match (f[0], f[1]) {
                (_, "tree") => "dir",
                (_, "commit") => "submodule",
                ("120000", _) => "symlink",
                _ => "file",
            };
            Some(Entry {
                name: name.to_string(),
                path: if path.is_empty() {
                    name.to_string()
                } else {
                    format!("{path}/{name}")
                },
                kind: kind.into(),
                size: f[3].parse().unwrap_or(0),
            })
        })
        .collect();
    v.sort_by(|a, b| {
        (a.kind != "dir", a.name.to_lowercase()).cmp(&(b.kind != "dir", b.name.to_lowercase()))
    });
    Ok(v)
}

/// Contents of a file at `rev` (lossy UTF-8).
pub fn file(bare: &Path, rev: &str, path: &str) -> anyhow::Result<String> {
    Ok(Git::new(bare).run(&["show", &format!("{rev}:{path}")])?)
}

const LAST_FORMAT: &str = "--format=%H%x1f%an%x1f%aI%x1f%s";

fn parse_last(out: &str) -> Option<Last> {
    let f: Vec<&str> = out.trim().splitn(4, '\x1f').collect();
    (f.len() == 4).then(|| Last {
        sha: f[0].into(),
        author: f[1].into(),
        date: f[2].into(),
        title: f[3].into(),
    })
}

/// The last commit at `rev` touching `path` (empty = any), if any.
pub fn last(bare: &Path, rev: &str, path: &str) -> Option<Last> {
    let mut args = vec!["log", "-1", LAST_FORMAT, rev];
    if !path.is_empty() {
        args.extend(["--", path]);
    }
    parse_last(&Git::new(bare).run(&args).ok()?)
}

/// Commits reachable from `rev`.
pub fn count(bare: &Path, rev: &str) -> Option<u64> {
    Git::new(bare)
        .run(&["rev-list", "--count", rev])
        .ok()?
        .parse()
        .ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_clone_is_read_like_the_forge() {
        let dir = std::env::temp_dir().join(format!("grove-local-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("src")).unwrap();
        let g = |args: &[&str]| {
            let ok = std::process::Command::new("git")
                .args(args)
                .current_dir(&dir)
                .env("GIT_AUTHOR_NAME", "Ann")
                .env("GIT_AUTHOR_EMAIL", "a@e")
                .env("GIT_COMMITTER_NAME", "Ann")
                .env("GIT_COMMITTER_EMAIL", "a@e")
                .status()
                .unwrap()
                .success();
            assert!(ok, "git {args:?}");
        };
        g(&["init", "-q", "-b", "main"]);
        std::fs::write(dir.join("README.md"), "# Hi\n").unwrap();
        std::fs::write(dir.join("src/lib.rs"), "fn x() {}\n").unwrap();
        g(&["add", "."]);
        g(&["commit", "-q", "-m", "first"]);
        std::fs::write(dir.join("src/lib.rs"), "fn y() {}\n").unwrap();
        g(&["commit", "-q", "-am", "change lib"]);
        g(&["update-ref", "refs/remotes/origin/main", "HEAD~1"]);
        g(&["branch", "feat"]);
        let bare = dir.join(".git");

        let b = branches(&bare).unwrap();
        assert!(b.contains(&"main".to_string()) && b.contains(&"feat".to_string()));
        assert_eq!(b.iter().filter(|x| *x == "main").count(), 1);
        // The remote-tracking ref wins: it is what the forge shows.
        let rev = resolve(&bare, "main").unwrap();
        assert_eq!(rev, "refs/remotes/origin/main");
        assert_eq!(resolve(&bare, "feat").unwrap(), "refs/heads/feat");
        assert!(resolve(&bare, "nope").is_err());

        let root = tree(&bare, &rev, "").unwrap();
        let names: Vec<(&str, &str)> = root
            .iter()
            .map(|e| (e.name.as_str(), e.kind.as_str()))
            .collect();
        assert_eq!(names, vec![("src", "dir"), ("README.md", "file")]);
        assert_eq!(root[1].size, 5);
        let sub = tree(&bare, &rev, "src").unwrap();
        assert_eq!(sub[0].path, "src/lib.rs");
        assert_eq!(file(&bare, &rev, "src/lib.rs").unwrap(), "fn x() {}");

        assert_eq!(last(&bare, &rev, "").unwrap().title, "first");
        let head = last(&bare, "refs/heads/main", "src/lib.rs").unwrap();
        assert_eq!(
            (head.title.as_str(), head.author.as_str()),
            ("change lib", "Ann")
        );
        assert_eq!(count(&bare, "refs/heads/main"), Some(2));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
