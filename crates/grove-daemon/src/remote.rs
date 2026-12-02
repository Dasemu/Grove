//! Auto-clone: looks at each group's forges for repos that are not on disk (created anywhere,
//! the web UI included) and clones them into `<root>/<group>/<repo>`. Runs on its own thread,
//! every `sync.remote_scan_s` seconds and on an IPC `scan`.

use crate::daemon::{Ctx, Msg};
use grove_core::config::Config;
use grove_providers::workflow::{
    auto_clone_candidates, auto_clone_on, clone_into_group, ignored_repos, scan_group,
};
use std::sync::Arc;
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::Duration;

/// Wait after the daemon (re)starts before the first look, so startup stays quick.
const FIRST_SCAN_DELAY: Duration = Duration::from_secs(15);

/// Runs until `wake` is disconnected. A message on `wake` scans at once.
pub fn scanner(cfg: Arc<Config>, ctx: Ctx, wake: Receiver<()>) {
    let every = cfg.sync.remote_scan_s;
    let mut wait = FIRST_SCAN_DELAY;
    loop {
        // 0 = only on request.
        let r = if every == 0 && wait != FIRST_SCAN_DELAY {
            wake.recv().map_err(|_| RecvTimeoutError::Disconnected)
        } else {
            wake.recv_timeout(wait)
        };
        let asked = match r {
            Ok(()) => true,
            Err(RecvTimeoutError::Timeout) => false,
            Err(RecvTimeoutError::Disconnected) => return,
        };
        wait = Duration::from_secs(every.max(30));
        if every == 0 && !asked {
            continue;
        }
        if ctx.shared.lock().unwrap().paused && !asked {
            continue;
        }
        scan_once(&cfg, &ctx, asked);
    }
}

/// One look at every group with auto-clone on. `asked`: a user asked for it (always logs).
pub fn scan_once(cfg: &Config, ctx: &Ctx, asked: bool) {
    let groups: Vec<_> = cfg
        .groups
        .iter()
        .filter(|g| auto_clone_on(cfg, g))
        .collect();
    if groups.is_empty() {
        if asked {
            ctx.activity
                .log("remote_scan", None, "auto-clone is off for every namespace");
        }
        return;
    }
    let ignored = ignored_repos(cfg);
    let mut cloned = 0usize;
    for grp in groups {
        let scan = match scan_group(cfg, grp) {
            Ok(s) => s,
            Err(e) => {
                ctx.activity.log(
                    "remote_scan_failed",
                    None,
                    format!("{}: cannot list the forge's repos: {e:#}", grp.name),
                );
                continue;
            }
        };
        for (r, i) in auto_clone_candidates(cfg, grp, &scan, &ignored) {
            let dir = cfg.root_path().join(&grp.name).join(&r.name);
            let name = dir.display().to_string();
            ctx.shared.lock().unwrap().cloning.insert(dir.clone());
            let res = clone_into_group(cfg, grp, &scan.forges[*i].1, r);
            ctx.shared.lock().unwrap().cloning.remove(&dir);
            match res {
                Ok(note) => {
                    cloned += 1;
                    let mut msg = format!("cloned {}/{} from the forge", r.owner, r.name);
                    if let Some(n) = note {
                        msg.push_str(&format!(" ({n})"));
                    }
                    ctx.activity.log("auto_clone", Some(&name), msg);
                }
                Err(e) => ctx.activity.log(
                    "auto_clone_failed",
                    Some(&name),
                    format!("cannot clone {}/{}: {e:#}", r.owner, r.name),
                ),
            }
        }
    }
    if cloned > 0 {
        let _ = ctx.tx.send(Msg::Rescan);
    }
    if asked {
        ctx.activity.log(
            "remote_scan",
            None,
            format!("remote scan done: {cloned} new repo(s) cloned"),
        );
    }
}
