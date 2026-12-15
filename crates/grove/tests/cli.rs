#[path = "../../../test-support/tmp.rs"]
mod tmp;
use std::fs;
use std::path::Path;
use std::process::{Command, Output};

fn tmp(tag: &str) -> tmp::TempDir {
    tmp::TempDir::new(tag)
}

fn git(dir: &Path, args: &[&str]) -> String {
    let o = Command::new("git")
        .current_dir(dir)
        .args(args)
        .output()
        .unwrap();
    assert!(
        o.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&o.stderr)
    );
    String::from_utf8_lossy(&o.stdout).trim().to_string()
}

fn gs(cfg: &Path, dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_grove"))
        .current_dir(dir)
        .arg("--config")
        .arg(cfg)
        .args(args)
        .output()
        .unwrap()
}

fn out(o: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    )
}

#[test]
fn add_then_sync_then_doctor() {
    let base = tmp("e2e");
    let cfg = base.join("config.toml");
    fs::write(
        &cfg,
        format!(
            "[machine]\nname=\"desk\"\n[root]\npath=\"{}\"\n",
            base.display()
        ),
    )
    .unwrap();

    let remote = base.join("r.git");
    git(
        &base,
        &[
            "init",
            "-q",
            "--bare",
            "-b",
            "main",
            remote.to_str().unwrap(),
        ],
    );
    let repo = base.join("proj");
    fs::create_dir(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    git(&repo, &["config", "user.email", "t@t"]);
    git(&repo, &["config", "user.name", "t"]);
    git(
        &repo,
        &["remote", "add", "origin", remote.to_str().unwrap()],
    );
    fs::write(repo.join("a.txt"), "1\n").unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-qm", "init"]);
    git(&repo, &["push", "-q", "-u", "origin", "main"]);
    fs::write(repo.join("wip.txt"), "wip\n").unwrap();

    let o = gs(
        &cfg,
        &base,
        &[
            "add",
            repo.to_str().unwrap(),
            "--backup-dir",
            base.join("bk").to_str().unwrap(),
        ],
    );
    assert!(o.status.success(), "{}", out(&o));
    assert!(repo.join("main/wip.txt").exists());
    assert!(repo.join(".bare").is_dir());

    let o = gs(&cfg, &base, &["sync", repo.to_str().unwrap()]);
    assert!(o.status.success(), "{}", out(&o));
    assert!(out(&o).contains("snapshot created"), "{}", out(&o));
    assert!(git(&remote, &["for-each-ref", "refs/sync"]).contains("refs/sync/desk/main"));

    let o = gs(&cfg, &base, &["status", repo.to_str().unwrap()]);
    assert!(out(&o).contains("Dirty"), "{}", out(&o));

    let o = gs(&cfg, &base, &["doctor"]);
    assert!(o.status.success(), "{}", out(&o));

    // Bad config is a clear failure, not a panic.
    fs::write(&cfg, "[machine]\nname=\"a b\"\n[root]\npath=\"/x\"\n").unwrap();
    let o = gs(&cfg, &base, &["doctor"]);
    assert!(!o.status.success());
    assert!(out(&o).contains("machine.name"), "{}", out(&o));
}

#[test]
fn forget_and_unforget_take_unicode_groups_in_nfc_or_nfd() {
    let base = tmp("unicode");
    let cfg = base.join("config.toml");
    fs::write(
        &cfg,
        format!(
            "[machine]\nname=\"desk\"\n[root]\npath=\"{}\"\n[providers.p]\nkind=\"gitea\"\n\
             [[groups]]\nname=\"Dar\u{ed}o\"\nprimary=\"p\"\n",
            base.display()
        ),
    )
    .unwrap();
    for target in ["Dar\u{ed}o/clawdito", "Dari\u{301}o/clawdito"] {
        let o = gs(&cfg, &base, &["forget", target, "--keep-files"]);
        assert!(o.status.success(), "forget {target:?}: {}", out(&o));
        assert!(out(&o).contains("Dar\u{ed}o/clawdito"), "{}", out(&o));
        let o = gs(&cfg, &base, &["unforget", target]);
        assert!(o.status.success(), "unforget {target:?}: {}", out(&o));
        assert!(out(&o).contains("Dar\u{ed}o/clawdito"), "{}", out(&o));
    }
    for bad in [
        "Dar\u{ed}o/..",
        "Dar\u{ed}o/",
        "/clawdito",
        "Dar\u{ed}o/a\nb",
    ] {
        let o = gs(&cfg, &base, &["forget", bad, "--keep-files"]);
        assert!(!o.status.success(), "{bad:?} was accepted");
        assert!(out(&o).contains("plain names"), "{bad:?}: {}", out(&o));
    }
    let o = gs(&cfg, &base, &["forget", "Dario/clawdito", "--keep-files"]);
    assert!(out(&o).contains("no namespace"), "{}", out(&o));
}

#[test]
fn delete_moves_only_repos_that_exist_nowhere_else() {
    let base = tmp("delete");
    let cfg = base.join("config.toml");
    fs::write(
        &cfg,
        format!(
            "[machine]\nname=\"desk\"\n[root]\npath=\"{}\"\n[providers.p]\nkind=\"gitea\"\n\
             [[groups]]\nname=\"G\"\nprimary=\"p\"\n",
            base.display()
        ),
    )
    .unwrap();
    let mk = |name: &str| {
        let dir = base.join("G").join(name);
        fs::create_dir_all(&dir).unwrap();
        git(&dir, &["init", "-q", "--bare", ".bare"]);
        dir
    };
    // No origin: only here, so it moves (local work and all), and nothing is ignored.
    let lone = mk("lone");
    fs::write(lone.join("notes.txt"), "x\n").unwrap();
    let o = gs(&cfg, &base, &["delete", "G/lone"]);
    assert!(o.status.success(), "{}", out(&o));
    assert!(!lone.exists());
    assert!(base.join("Purged/G/lone/notes.txt").exists());
    assert!(base.join("Purged/G/lone/.bare").is_dir());

    // An origin whose forge cannot be asked is refused, and nothing moves.
    let kept = mk("kept");
    git(
        &kept.join(".bare"),
        &[
            "remote",
            "add",
            "origin",
            "https://elsewhere.example/a/kept.git",
        ],
    );
    let o = gs(&cfg, &base, &["delete", "G/kept"]);
    assert!(!o.status.success());
    assert!(out(&o).contains("cannot tell"), "{}", out(&o));
    assert!(kept.join(".bare").is_dir());

    let o = gs(&cfg, &base, &["delete", "G/missing"]);
    assert!(!o.status.success());
    assert!(out(&o).contains("not a bare-layout repo"), "{}", out(&o));
}
