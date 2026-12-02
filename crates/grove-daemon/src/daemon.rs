//! Event loop: file events are debounced per repo, a periodic pass covers fetches and anything
//! the watcher missed, failures back off exponentially. The loop thread schedules; a pool of
//! `sync.workers` threads runs the passes, several repos at once but never two passes of the
//! same repo.

use crate::activity::{Activity, now_secs};
use crate::discover::{discover, group_of, is_ready, subdirs};
use crate::ipc;
use crate::merged::{MergedCache, has_candidates};
use crate::purge;
use crate::visibility::{RealForge, Visibility, snapshot_gate};
use grove_core::config::Config;
use grove_core::prune::{Pruned, merged_how};
use grove_core::receive::Received;
use grove_core::sync::{Options, sync_repo};
use notify::{EventKind, RecursiveMode, Watcher};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

const MAX_BACKOFF: Duration = Duration::from_secs(300);
/// Quiet time after the first layout event before rediscovery runs (`grove add` does several
/// renames in a row).
const RESCAN_DEBOUNCE: Duration = Duration::from_millis(500);

#[derive(Debug, Clone)]
pub struct Settings {
    pub socket: PathBuf,
    pub activity_log: Option<PathBuf>,
    pub remote: String,
    /// Where forge visibility answers are cached (`None` = in memory only).
    pub visibility_cache: Option<PathBuf>,
    /// The config file, re-read on an IPC `reload` (`None` = reload unavailable).
    pub config_path: Option<PathBuf>,
}

impl Settings {
    /// Standard locations: socket in `$XDG_RUNTIME_DIR/grove`, log in the state dir.
    pub fn standard() -> Settings {
        let state = Config::state_dir().unwrap_or_else(|| std::env::temp_dir().join("grove"));
        Settings {
            socket: ipc::default_socket_path(),
            activity_log: Some(state.join("activity.jsonl")),
            remote: "origin".into(),
            visibility_cache: Some(state.join("visibility.json")),
            config_path: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct WtStatus {
    pub branch: Option<String>,
    pub state: String,
    pub path: String,
}

#[derive(Debug, Clone)]
pub struct RepoStatus {
    /// `idle`, `pending`, `syncing` or `error`.
    pub phase: &'static str,
    pub last_sync: Option<u64>,
    pub last_error: Option<String>,
    pub worktrees: Vec<WtStatus>,
    pub failures: u32,
    /// Why WIP snapshots are not pushed for this repo (`None` = they are).
    pub snapshots_withheld: Option<String>,
    /// Last verdict of the snapshot gate (`None` = not evaluated yet).
    pub gate_allowed: Option<bool>,
}

impl Default for RepoStatus {
    fn default() -> Self {
        RepoStatus {
            phase: "idle",
            last_sync: None,
            last_error: None,
            worktrees: Vec::new(),
            failures: 0,
            snapshots_withheld: None,
            gate_allowed: None,
        }
    }
}

#[derive(Debug, Default)]
pub struct Shared {
    pub paused: bool,
    pub repos: BTreeMap<PathBuf, RepoStatus>,
    /// Plain clones in configured groups: ignored until migrated with `grove add`.
    pub not_migrated: Vec<PathBuf>,
    /// Repos left alone because an interrupted `grove add`/clone left a marker behind.
    pub stalled: Vec<PathBuf>,
    /// Repos auto-clone is cloning right now (their markers are expected, not stalled).
    pub cloning: HashSet<PathBuf>,
}

pub enum Msg {
    Changed(PathBuf),
    /// The layout under a group directory may have changed: rediscover (debounced).
    Rescan,
    /// Sync one repo (or all) as soon as possible.
    SyncNow(Option<PathBuf>),
    /// A worker finished a pass: consecutive failures (0 = success), and whether it was offline.
    Done {
        repo: PathBuf,
        failures: u32,
        offline: bool,
    },
    /// Apply a new config: running passes finish, then the loop restarts with it.
    Reload(Box<Config>),
    /// Look at the forges for new repos now (auto-clone).
    ScanRemote,
    Shutdown,
}

/// One pass for a worker to run.
struct Job {
    repo: PathBuf,
    offline: bool,
}

/// Starts `n` threads that run passes from `jobs` and report each one as [`Msg::Done`].
fn spawn_workers(
    n: usize,
    jobs: Receiver<Job>,
    cfg: &Arc<Config>,
    st: &Arc<Settings>,
    visibility: &Arc<Visibility>,
    forge: &Arc<ForgeMemory>,
    ctx: &Ctx,
) -> Vec<JoinHandle<()>> {
    let jobs = Arc::new(Mutex::new(jobs));
    (0..n)
        .map(|_| {
            let (jobs, cfg, st, visibility, forge, ctx) = (
                jobs.clone(),
                cfg.clone(),
                st.clone(),
                visibility.clone(),
                forge.clone(),
                ctx.clone(),
            );
            std::thread::spawn(move || {
                loop {
                    // The lock is held only while waiting for the next job.
                    let job = jobs.lock().unwrap().recv();
                    let Ok(Job { repo, offline }) = job else {
                        break;
                    };
                    // A panicking pass must still report back, or its repo is never synced again.
                    let failures = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        pass(&repo, &cfg, &st, &visibility, offline, &forge, &ctx)
                    }))
                    .unwrap_or_else(|_| {
                        ctx.activity.log(
                            "error",
                            Some(&repo.display().to_string()),
                            "sync pass panicked; retried with backoff",
                        );
                        1
                    });
                    let _ = ctx.tx.send(Msg::Done {
                        repo,
                        failures,
                        offline,
                    });
                }
            })
        })
        .collect()
}

#[derive(Clone)]
pub struct Ctx {
    pub shared: Arc<Mutex<Shared>>,
    pub activity: Arc<Activity>,
    pub tx: Sender<Msg>,
    pub machine: String,
    pub config_path: Option<PathBuf>,
}

pub struct Daemon {
    pub ctx: Ctx,
    socket: PathBuf,
    stop: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
    server: Option<JoinHandle<()>>,
}

impl Daemon {
    pub fn start(cfg: Config, st: Settings) -> std::io::Result<Daemon> {
        let (tx, rx) = channel();
        let ctx = Ctx {
            shared: Arc::default(),
            activity: Activity::new(st.activity_log.clone()),
            tx,
            machine: cfg.machine.name.clone(),
            config_path: st.config_path.clone(),
        };
        let stop = Arc::new(AtomicBool::new(false));
        let server = ipc::serve(&st.socket, ctx.clone(), stop.clone())?;
        let worker = {
            let ctx = ctx.clone();
            std::thread::spawn(move || {
                let mut cfg = cfg;
                while let Some(next) = run(cfg, st.clone(), &rx, ctx.clone()) {
                    grove_core::snapshot::set_max_file_bytes(next.sync.max_file_mb * 1024 * 1024);
                    ctx.activity.log("reload", None, "configuration reloaded");
                    cfg = next;
                }
            })
        };
        ctx.activity.log("start", None, "daemon started");
        Ok(Daemon {
            socket: server.socket.clone(),
            ctx,
            stop,
            worker: Some(worker),
            server: Some(server.handle),
        })
    }

    /// Stop the worker and the IPC server. Work in progress is never lost: the worker finishes
    /// the pass it is running and everything else lives in git.
    pub fn shutdown(mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = self.ctx.tx.send(Msg::Shutdown);
        if let Some(h) = self.worker.take() {
            let _ = h.join();
        }
        if let Some(h) = self.server.take() {
            let _ = h.join();
        }
        let _ = std::fs::remove_file(&self.socket);
    }
}

fn stamp() -> String {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    format!("{ms}-{}", SEQ.fetch_add(1, Ordering::SeqCst))
}

/// Matches one path component against an ignore pattern: exact name or `*suffix`.
fn pattern_matches(pat: &str, name: &str) -> bool {
    match pat.strip_prefix('*') {
        Some(suffix) => name.ends_with(suffix),
        None => name == pat,
    }
}

/// True for paths whose changes must not trigger a sync: git internals and user-ignored names.
pub fn ignored(rel: &Path, extra: &[String]) -> bool {
    rel.components().any(|c| {
        let n = c.as_os_str().to_string_lossy();
        n == ".git"
            || n == ".bare"
            || n == ".grove-busy"
            || n == ".grove-stage"
            || extra.iter().any(|p| pattern_matches(p, &n))
    })
}

fn repo_of<'a>(path: &Path, repos: &'a [PathBuf]) -> Option<&'a PathBuf> {
    repos.iter().find(|r| path.starts_with(r))
}

/// True for events that may change what is managed: a child directory of a configured group
/// appearing, disappearing or being renamed, a group directory itself doing so under the root, or
/// `.bare` / `.git` appearing or disappearing inside such a child.
pub fn triggers_rediscovery(path: &Path, root: &Path, groups: &[String]) -> bool {
    let Ok(rel) = path.strip_prefix(root) else {
        return false;
    };
    let parts: Vec<String> = rel
        .components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect();
    let in_group = |n: &String| groups.contains(n);
    match parts.as_slice() {
        [g] => in_group(g),
        [g, _] => in_group(g),
        [g, _, f] => {
            in_group(g)
                && matches!(
                    f.as_str(),
                    ".bare" | ".git" | ".grove-busy" | ".grove-stage"
                )
        }
        _ => false,
    }
}

struct Watch {
    watcher: Option<notify::RecommendedWatcher>,
    repos: Arc<Mutex<Vec<PathBuf>>>,
    /// Watched paths: whether the watch is recursive, and the (device, inode) of the directory it
    /// was set on, so a directory deleted and recreated under the same name is watched anew.
    watched: HashMap<PathBuf, (bool, Option<(u64, u64)>)>,
    /// Paths whose watch failed and was already reported (reported once until it succeeds).
    watch_failed: HashSet<PathBuf>,
    /// Stalled repos already warned about.
    warned_stalled: HashSet<PathBuf>,
}

fn dir_id(p: &Path) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata(p).ok().map(|m| (m.dev(), m.ino()))
}

fn make_watch(
    tx: Sender<Msg>,
    extra: Vec<String>,
    root: PathBuf,
    groups: Vec<String>,
    ctx: &Ctx,
) -> Watch {
    let repos: Arc<Mutex<Vec<PathBuf>>> = Arc::default();
    let cb_repos = repos.clone();
    let handler = move |res: notify::Result<notify::Event>| {
        let Ok(ev) = res else { return };
        if matches!(ev.kind, EventKind::Access(_)) {
            return;
        }
        let repos = cb_repos.lock().unwrap();
        for p in &ev.paths {
            if triggers_rediscovery(p, &root, &groups) {
                let _ = tx.send(Msg::Rescan);
            }
            if let Some(r) = repo_of(p, &repos)
                && let Ok(rel) = p.strip_prefix(r)
                && !ignored(rel, &extra)
            {
                let _ = tx.send(Msg::Changed(r.clone()));
            }
        }
    };
    let watcher = match notify::recommended_watcher(handler) {
        Ok(w) => Some(w),
        Err(e) => {
            ctx.activity.log(
                "watch_error",
                None,
                format!("file watching unavailable, periodic passes only: {e}"),
            );
            None
        }
    };
    Watch {
        watcher,
        repos,
        watched: HashMap::new(),
        watch_failed: HashSet::new(),
        warned_stalled: HashSet::new(),
    }
}

impl Watch {
    /// Adds the watches in `wanted` that are missing, and replaces watches whose directory was
    /// deleted and recreated. With `prune`, also removes watches that are no longer wanted or
    /// whose mode changed. Nothing in the watched directories is touched.
    fn sync(&mut self, wanted: &HashMap<PathBuf, bool>, prune: bool, ctx: &Ctx) {
        let stale: Vec<PathBuf> = self
            .watched
            .iter()
            .filter(|(p, (rec, id))| *id != dir_id(p) || (prune && wanted.get(*p) != Some(rec)))
            .map(|(p, _)| p.clone())
            .collect();
        for p in stale {
            self.watched.remove(&p);
            if let Some(w) = &mut self.watcher {
                let _ = w.unwatch(&p);
            }
        }
        for (p, rec) in wanted {
            if self.watched.contains_key(p) {
                continue;
            }
            let Some(id) = dir_id(p) else { continue };
            let mode = if *rec {
                RecursiveMode::Recursive
            } else {
                RecursiveMode::NonRecursive
            };
            let Some(w) = &mut self.watcher else { continue };
            match w.watch(p, mode) {
                Ok(()) => {
                    self.watched.insert(p.clone(), (*rec, Some(id)));
                    self.watch_failed.remove(p);
                }
                // Not recorded as watched, so the next rescan retries.
                Err(e) => {
                    if self.watch_failed.insert(p.clone()) {
                        ctx.activity.log(
                            "watch_error",
                            Some(&p.display().to_string()),
                            format!(
                                "cannot watch (raise fs.inotify.max_user_watches?): {e}; relying on periodic passes"
                            ),
                        );
                    }
                }
            }
        }
    }
}

/// Re-runs discovery and makes the shared status, the watches and the repo list match it.
/// Returns the managed repos found now and the ones that were not managed before.
fn rescan(
    root: &Path,
    groups: &[String],
    watch: &mut Watch,
    running: &HashSet<PathBuf>,
    ctx: &Ctx,
) -> (Vec<PathBuf>, Vec<PathBuf>) {
    // Shallow watches first, then discover: a `.bare` created in a child between the two steps
    // is then still seen as an event.
    let mut wanted: HashMap<PathBuf, bool> = HashMap::new();
    wanted.insert(root.to_path_buf(), false);
    for g in groups {
        let gdir = root.join(g);
        wanted.insert(gdir.clone(), false);
        for child in subdirs(&gdir) {
            // Children that are not managed yet are watched shallowly so `.bare` appearing
            // inside them (`grove add`, `grove import`) is noticed.
            wanted.insert(child, false);
        }
    }
    watch.sync(&wanted, false, ctx);
    let mut d = discover(root, groups);
    // A repo whose pass is running may hold `.grove-busy` (purge) for a moment: it is judged
    // when the pass reports back, not now.
    {
        let cloning = &ctx.shared.lock().unwrap().cloning;
        d.stalled
            .retain(|r| !running.contains(r) && !cloning.contains(r));
        d.managed.retain(|r| !cloning.contains(r));
    }
    let mut found = d.managed;
    for r in running {
        if !found.contains(r) && r.is_dir() {
            found.push(r.clone());
        }
    }
    for r in &d.stalled {
        if watch.warned_stalled.insert(r.clone()) {
            ctx.activity.log(
                "repo_stalled",
                Some(&r.display().to_string()),
                "WARNING: left alone: an interrupted `grove add`/clone left `.grove-busy` or `.grove-stage` behind; check the repo and restore from the backups, then remove the marker by hand",
            );
        }
    }
    watch.warned_stalled.retain(|p| d.stalled.contains(p));
    let mut added = Vec::new();
    let mut removed = Vec::new();
    {
        let mut shared = ctx.shared.lock().unwrap();
        shared.not_migrated = d.not_migrated;
        shared.stalled = d.stalled.clone();
        shared.repos.retain(|p, _| {
            let keep = found.contains(p);
            if !keep {
                removed.push(p.clone());
            }
            keep
        });
        for r in &found {
            if !shared.repos.contains_key(r) {
                shared.repos.insert(r.clone(), RepoStatus::default());
                added.push(r.clone());
            }
        }
    }
    for r in &added {
        ctx.activity
            .log("repo_added", Some(&r.display().to_string()), "now managed");
    }
    for r in &removed {
        ctx.activity.log(
            "repo_removed",
            Some(&r.display().to_string()),
            "no longer managed (directory gone or no longer a bare layout); files untouched",
        );
    }
    for r in &found {
        wanted.insert(r.clone(), true);
    }
    *watch.repos.lock().unwrap() = found.clone();
    watch.sync(&wanted, true, ctx);
    (found, added)
}

/// Runs the loop until shutdown (`None`) or a reload (`Some(new config)`).
fn run(cfg: Config, st: Settings, rx: &Receiver<Msg>, ctx: Ctx) -> Option<Config> {
    let debounce = Duration::from_millis(cfg.sync.snapshot_debounce_ms);
    let fetch_every = Duration::from_secs(cfg.sync.fetch_interval_s.max(1));
    let root = cfg.root_path();
    let groups: Vec<String> = cfg.groups.iter().map(|g| g.name.clone()).collect();
    let cfg = Arc::new(cfg);
    let st = Arc::new(st);
    let visibility = Arc::new(Visibility::load(st.visibility_cache.clone()));
    // Deletions being confirmed and merged pull requests, per repo.
    let forge = Arc::new(ForgeMemory::default());
    let (jobs, job_rx) = channel::<Job>();
    let workers = spawn_workers(
        cfg.sync.workers.max(1),
        job_rx,
        &cfg,
        &st,
        &visibility,
        &forge,
        &ctx,
    );
    // Repos a worker is running a pass for: never scheduled twice.
    let mut running: HashSet<PathBuf> = HashSet::new();
    // Repos whose `sync` was requested while their pass ran: that pass's failure sets no backoff.
    let mut sync_asked: HashSet<PathBuf> = HashSet::new();
    let pool = cfg.sync.workers.max(1);
    let mut watch = make_watch(
        ctx.tx.clone(),
        cfg.sync.ignore_extra.clone(),
        root.clone(),
        groups.clone(),
        &ctx,
    );
    rescan(&root, &groups, &mut watch, &running, &ctx);

    // due_at: when a repo should next be synced; backoff_until: earliest retry after failures.
    let mut due_at: HashMap<PathBuf, Instant> = HashMap::new();
    let mut backoff_until: HashMap<PathBuf, Instant> = HashMap::new();
    // first_at: first unsynced event of a repo, so a constant stream of events cannot postpone
    // its snapshot beyond `max_wait`.
    let mut first_at: HashMap<PathBuf, Instant> = HashMap::new();
    let max_wait = (debounce * 10).max(Duration::from_secs(5));
    let mut next_full = Instant::now();
    // When a debounced rediscovery is due (set by the first event of a burst, never pushed back).
    let mut rescan_at: Option<Instant> = None;
    let mut reload: Option<Config> = None;
    let (scan_tx, scan_rx) = channel::<()>();
    let scanner = {
        let (cfg, ctx) = (cfg.clone(), ctx.clone());
        std::thread::spawn(move || crate::remote::scanner(cfg, ctx, scan_rx))
    };

    'main: loop {
        let now = Instant::now();
        // With every worker busy nothing can start before a `Done` arrives: due repos must not
        // shorten the wait (that would spin).
        let idle = running.len() < pool;
        let wake = due_at
            .iter()
            .filter(|(r, _)| idle && !running.contains(*r))
            .map(|(_, t)| *t)
            .chain([next_full])
            .chain(rescan_at)
            .min()
            .unwrap_or(next_full);
        let mut timeout = wake
            .saturating_duration_since(now)
            .min(Duration::from_secs(1));
        if ctx.shared.lock().unwrap().paused {
            // Nothing is due while paused: only wait for commands, never spin on past deadlines.
            timeout = Duration::from_secs(1);
        }
        match rx.recv_timeout(timeout) {
            Ok(Msg::Changed(r)) => {
                let now = Instant::now();
                let first = *first_at.entry(r.clone()).or_insert(now);
                let at = (now + debounce).min(first + max_wait);
                // An earlier deadline (e.g. an immediate `sync`) is never pushed back.
                let at = due_at.get(&r).map_or(at, |old| at.min(*old));
                due_at.insert(r.clone(), at);
                if let Some(s) = ctx.shared.lock().unwrap().repos.get_mut(&r)
                    && s.phase == "idle"
                {
                    s.phase = "pending";
                }
            }
            Ok(Msg::Rescan) => {
                rescan_at.get_or_insert(Instant::now() + RESCAN_DEBOUNCE);
            }
            Ok(Msg::SyncNow(Some(r))) => {
                backoff_until.remove(&r);
                if running.contains(&r) {
                    sync_asked.insert(r.clone());
                }
                due_at.insert(r, Instant::now());
            }
            Ok(Msg::SyncNow(None)) => {
                backoff_until.clear();
                sync_asked.extend(running.iter().cloned());
                next_full = Instant::now();
            }
            Ok(Msg::Done {
                repo,
                failures,
                offline,
            }) => {
                running.remove(&repo);
                let asked = sync_asked.remove(&repo);
                if !is_ready(&repo) {
                    // It vanished mid-pass (or was purged): whatever the pass reported is moot.
                    let (found, _) = rescan(&root, &groups, &mut watch, &running, &ctx);
                    forget_removed(&found, &mut due_at, &mut first_at, &mut backoff_until);
                } else if !offline {
                    if failures == 0 || asked {
                        backoff_until.remove(&repo);
                    } else {
                        let wait = Duration::from_secs(5u64.saturating_mul(1 << failures.min(6)))
                            .min(MAX_BACKOFF);
                        backoff_until.insert(repo, Instant::now() + wait);
                    }
                }
            }
            Ok(Msg::Reload(new)) => {
                reload = Some(*new);
                break;
            }
            Ok(Msg::ScanRemote) => {
                let _ = scan_tx.send(());
            }
            Ok(Msg::Shutdown) | Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
        }
        // Discovery also runs while paused so the status stays current; only syncing stops.
        if rescan_at.is_some_and(|t| t <= Instant::now()) {
            rescan_at = None;
            let (found, added) = rescan(&root, &groups, &mut watch, &running, &ctx);
            forget_removed(&found, &mut due_at, &mut first_at, &mut backoff_until);
            for r in added {
                due_at.insert(r, Instant::now());
            }
        }
        if ctx.shared.lock().unwrap().paused {
            continue;
        }
        let now = Instant::now();
        if now >= next_full {
            // Safety net for events the watcher missed (one `read_dir` per group).
            let (found, _) = rescan(&root, &groups, &mut watch, &running, &ctx);
            forget_removed(&found, &mut due_at, &mut first_at, &mut backoff_until);
            // A repo still waiting keeps its earlier due time, so it is not overtaken.
            for r in found {
                due_at
                    .entry(r)
                    .and_modify(|t| *t = (*t).min(now))
                    .or_insert(now);
            }
            next_full = now + fetch_every;
        }
        // A repo whose pass is running stays due and is dispatched when that pass is done.
        // Longest waiting first: with more due repos than workers, the order decides who waits.
        let mut due: Vec<(Instant, PathBuf)> = due_at
            .iter()
            .filter(|(r, t)| **t <= now && !running.contains(*r))
            .map(|(r, t)| (*t, r.clone()))
            .collect();
        due.sort();
        for (_, r) in due {
            // Only as many passes as idle workers: the rest stay due, so pause stops them and
            // `offline` is decided when a pass really starts.
            if running.len() >= pool {
                break;
            }
            if !ctx.shared.lock().unwrap().repos.contains_key(&r) {
                due_at.remove(&r);
                continue;
            }
            due_at.remove(&r);
            first_at.remove(&r);
            if !is_ready(&r) {
                // Removed or migrated away since the last discovery: drop it, no error.
                let (found, _) = rescan(&root, &groups, &mut watch, &running, &ctx);
                forget_removed(&found, &mut due_at, &mut first_at, &mut backoff_until);
                continue;
            }
            // While backing off after a failure, still snapshot local work (no network needed);
            // the network is retried at the first pass after the backoff expires.
            let offline = backoff_until.get(&r).is_some_and(|u| *u > now);
            running.insert(r.clone());
            if jobs.send(Job { repo: r, offline }).is_err() {
                break 'main;
            }
        }
    }
    // Workers finish the pass they are running; nothing is cut short. A clone in progress
    // finishes too.
    drop(scan_tx);
    let _ = scanner.join();
    drop(jobs);
    for w in workers {
        let _ = w.join();
    }
    if reload.is_none() {
        ctx.activity.log("stop", None, "daemon stopped");
    }
    reload
}

/// Drops scheduling state of repos that are no longer managed.
fn forget_removed(
    found: &[PathBuf],
    due_at: &mut HashMap<PathBuf, Instant>,
    first_at: &mut HashMap<PathBuf, Instant>,
    backoff_until: &mut HashMap<PathBuf, Instant>,
) {
    due_at.retain(|r, _| found.contains(r));
    first_at.retain(|r, _| found.contains(r));
    backoff_until.retain(|r, _| found.contains(r));
}

/// What the daemon remembers between passes about each repo's forge (in memory only), shared
/// by the workers.
#[derive(Default)]
struct ForgeMemory {
    /// Repos whose forge first confirmed their deletion at this time (see `purge`).
    gone_since: Mutex<HashMap<PathBuf, (u64, u64)>>,
    /// Merged pull requests per repo (see `merged`).
    merged: MergedCache,
}

/// One sync pass for `repo`; returns the number of consecutive failures (0 = success).
fn pass(
    repo: &Path,
    cfg: &Config,
    st: &Settings,
    visibility: &Visibility,
    offline: bool,
    forge: &ForgeMemory,
    ctx: &Ctx,
) -> u32 {
    let ForgeMemory { gone_since, merged } = forge;
    let name = repo.display().to_string();
    if !is_ready(repo) {
        // Being migrated/cloned (or gone): leave it alone, the rediscovery sorts it out.
        return 0;
    }
    set_phase(ctx, repo, "syncing");
    let group = group_of(repo).unwrap_or_default();
    // `auto_materialize` is per group; a repo whose group is gone from the config keeps the default.
    let materialize = cfg
        .groups
        .iter()
        .find(|g| g.name == group)
        .is_none_or(|g| g.auto_materialize);
    // Offline there is no lookup: use the last verdict, and take no snapshot if there is none.
    let push_snapshots = if offline {
        ctx.shared
            .lock()
            .unwrap()
            .repos
            .get(repo)
            .is_some_and(|s| s.gate_allowed == Some(true))
    } else {
        let gate = snapshot_gate(cfg, repo, &st.remote, visibility, now_secs(), &RealForge);
        let allowed = gate.is_ok();
        note_snapshot_gate(ctx, repo, &name, gate.err());
        if !allowed {
            purge_snapshots(ctx, repo, &name, cfg, st);
        }
        allowed
    };
    // Offline passes prune nothing; the last answer still keeps pruned branches away.
    let merged_heads = if !cfg.sync.prune_merged || !has_candidates(repo) {
        Vec::new()
    } else if offline {
        merged.cached(repo)
    } else {
        let h = merged.heads(cfg, repo, &st.remote, &RealForge, Instant::now());
        if let Some(e) = h.new_error {
            ctx.activity.log(
                "prune_lookup_failed",
                Some(&name),
                format!("cannot list merged pull requests: {e}"),
            );
        }
        h.heads
    };
    let opts = Options {
        machine: cfg.machine.name.clone(),
        stamp: stamp(),
        remote: st.remote.clone(),
        offline,
        materialize,
        push_snapshots,
        merged: merged_heads,
        disposable: cfg.sync.prune_disposable.clone(),
        prune: cfg.sync.prune_merged,
        protected: cfg.sync.protected_branches(),
    };
    let result = sync_repo(repo, &opts);
    if !offline && purge_if_gone(repo, cfg, st, &result, gone_since, ctx) {
        return 0;
    }
    // Removed (or moved away) while the pass ran: its git errors are about a repo that no longer
    // exists, and rediscovery reports the removal. A deletion still in progress can leave
    // `.bare/HEAD` for a moment after the worktree metadata is gone, so a failed pass looks
    // again shortly before reporting.
    let failed = match &result {
        Err(_) => true,
        Ok(r) => r.fetch_error.is_some() || r.worktrees.iter().any(|w| !w.errors.is_empty()),
    };
    if failed && is_ready(repo) {
        std::thread::sleep(Duration::from_millis(300));
    }
    if !is_ready(repo) {
        return 0;
    }
    let mut shared = ctx.shared.lock().unwrap();
    // The repo may have been dropped by a rediscovery while the pass ran.
    let Some(status) = shared.repos.get_mut(repo) else {
        return 0;
    };
    let mut errors: Vec<String> = Vec::new();
    match result {
        Err(e) => errors.push(e.to_string()),
        Ok(rep) => {
            errors.extend(rep.fetch_error.clone());
            let mut now_wts = Vec::new();
            for w in &rep.worktrees {
                let branch = w.branch.clone().unwrap_or_else(|| "(detached)".into());
                let state = format!("{:?}", w.state).to_lowercase();
                if let Some(kind) = w.snapshot {
                    let mut msg = format!("{branch}: {kind}");
                    if !w.skipped.is_empty() {
                        msg.push_str(&format!(
                            " (left out, over the size limit: {})",
                            w.skipped.join(", ")
                        ));
                    }
                    ctx.activity.log("snapshot", Some(&name), msg);
                }
                match &w.received {
                    Some(Received::FastForwarded { .. }) => {
                        ctx.activity
                            .log("fast_forward", Some(&name), branch.clone())
                    }
                    Some(Received::Declined(why)) => ctx.activity.log(
                        "declined",
                        Some(&name),
                        format!("{branch}: not fast-forwarded: {why}"),
                    ),
                    _ => {}
                }
                if let Some((m, a)) = &w.applied {
                    ctx.activity
                        .log("applied", Some(&name), format!("{branch}: {a:?} from {m}"));
                }
                let prev = status
                    .worktrees
                    .iter()
                    .find(|p| p.branch.as_deref() == Some(&branch))
                    .map(|p| p.state.clone());
                if prev.as_deref() != Some(&state) {
                    ctx.activity
                        .log("state", Some(&name), format!("{branch}: {state}"));
                }
                errors.extend(w.errors.iter().map(|e| format!("{branch}: {e}")));
                now_wts.push(WtStatus {
                    branch: w.branch.clone(),
                    state,
                    path: w.path.display().to_string(),
                });
            }
            status.worktrees = now_wts;
            for p in &rep.materialized {
                ctx.activity
                    .log("materialized", Some(&name), p.display().to_string());
            }
            for a in &rep.archived {
                ctx.activity.log("archived", Some(&name), format!("{a:?}"));
            }
            let mut kept = Vec::new();
            for p in &rep.pruned {
                match p {
                    Pruned::Removed {
                        branch,
                        pr,
                        path,
                        backup_ref,
                    } => ctx.activity.log(
                        "pruned_merged",
                        Some(&name),
                        format!(
                            "{branch}: {}; removed {} (tip kept in {backup_ref})",
                            merged_how(*pr),
                            path.display()
                        ),
                    ),
                    Pruned::Kept { branch, pr, why } => {
                        kept.push(format!("{branch}: {} but kept: {why}", merged_how(*pr)))
                    }
                }
            }
            for k in merged.new_notes(repo, kept) {
                ctx.activity.log("prune_kept", Some(&name), k);
            }
        }
    }
    if !errors.is_empty() && !is_ready(repo) {
        // The directory vanished (or stopped being a bare layout) mid-pass: the failure is a
        // consequence of the removal, not a sync error. Rediscovery drops the repo and logs
        // `repo_removed`.
        status.phase = "idle";
        return 0;
    }
    if offline {
        // A snapshot-only pass during backoff changes neither the failure count nor the phase.
        status.phase = if status.failures > 0 { "error" } else { "idle" };
        if !errors.is_empty() {
            ctx.activity.log("error", Some(&name), errors.join("; "));
        }
    } else if errors.is_empty() {
        status.phase = "idle";
        status.failures = 0;
        status.last_error = None;
        status.last_sync = Some(now_secs());
    } else {
        status.phase = "error";
        status.failures += 1;
        status.last_error = Some(errors.join("; "));
        ctx.activity.log("error", Some(&name), errors.join("; "));
    }
    status.failures
}

/// Moves `repo` out of the synced tree once its forge has kept confirming its deletion for
/// `purge::CONFIRM_AFTER_SECS`; returns true when it is gone from its place. A fetch that works,
/// or the forge seeing the repo, clears it; so does a gap of more than twice that interval
/// between confirmations.
fn purge_if_gone(
    repo: &Path,
    cfg: &Config,
    st: &Settings,
    result: &Result<grove_core::sync::SyncReport, grove_core::git::GitError>,
    gone_since: &Mutex<HashMap<PathBuf, (u64, u64)>>,
    ctx: &Ctx,
) -> bool {
    let name = repo.display().to_string();
    let hint = match result {
        Ok(rep) => rep.fetch_error.as_deref().is_some_and(purge::looks_gone),
        Err(_) => false,
    };
    if !hint || cfg.sync.purged_dir.is_empty() {
        if matches!(result, Ok(rep) if rep.fetch_error.is_none()) {
            gone_since.lock().unwrap().remove(repo);
        }
        return false;
    }
    match purge::confirmed_gone(cfg, repo, &st.remote, &RealForge) {
        Ok(true) => {}
        Ok(false) => {
            gone_since.lock().unwrap().remove(repo);
            return false;
        }
        // Cannot tell (network, token): keep whatever was confirmed before.
        Err(_) => return false,
    }
    let now = now_secs();
    let window = purge::CONFIRM_AFTER_SECS;
    let first = {
        let mut map = gone_since.lock().unwrap();
        let entry = map.entry(repo.to_path_buf()).or_insert((now, now));
        if now.saturating_sub(entry.1) > purge::STALE_AFTER_SECS {
            // Stale: start over.
            *entry = (now, now);
        }
        entry.1 = now;
        entry.0
    };
    if first == now {
        ctx.activity.log(
            "purge_pending",
            Some(&name),
            format!(
                "the forge reports the remote repo deleted; moving it to {}/ if that still holds in {} min",
                cfg.sync.purged_dir,
                window / 60
            ),
        );
    }
    if now.saturating_sub(first) < window {
        return false;
    }
    let Some(dest) = purge::destination(&cfg.root_path(), &cfg.sync.purged_dir, repo, &stamp())
    else {
        return false;
    };
    let gone = |ctx: &Ctx, gone_since: &Mutex<HashMap<PathBuf, (u64, u64)>>| {
        gone_since.lock().unwrap().remove(repo);
        ctx.shared.lock().unwrap().repos.remove(repo);
    };
    match purge::move_repo(repo, &dest) {
        Ok(moved) => {
            gone(ctx, gone_since);
            let mut msg = format!(
                "remote repo deleted: moved to {} (no longer synced; files untouched)",
                dest.display()
            );
            if !moved.unrepaired.is_empty() {
                let list: Vec<String> = moved
                    .unrepaired
                    .iter()
                    .map(|p| p.display().to_string())
                    .collect();
                msg.push_str(&format!(
                    "; worktrees not found, run `git worktree repair <path>` from {}/.bare once they are back: {}",
                    dest.display(),
                    list.join(", ")
                ));
            }
            ctx.activity.log("purged", Some(&name), msg);
            true
        }
        Err(purge::MoveError::Repair(e)) => {
            gone(ctx, gone_since);
            ctx.activity.log(
                "purged",
                Some(&name),
                format!(
                    "remote repo deleted: moved to {}, but repairing its worktree links failed ({e}); run `git worktree repair` there",
                    dest.display()
                ),
            );
            true
        }
        Err(purge::MoveError::NotMoved(e)) => {
            ctx.activity.log(
                "purge_failed",
                Some(&name),
                format!("not moved to {}: {e}", dest.display()),
            );
            false
        }
    }
}

/// Records why snapshots are withheld (or that they are pushed again), logging only changes.
fn note_snapshot_gate(ctx: &Ctx, repo: &Path, name: &str, withheld: Option<String>) {
    let mut shared = ctx.shared.lock().unwrap();
    let Some(status) = shared.repos.get_mut(repo) else {
        return;
    };
    status.gate_allowed = Some(withheld.is_none());
    if status.snapshots_withheld == withheld {
        return;
    }
    match &withheld {
        Some(why) => ctx.activity.log(
            "snapshots_withheld",
            Some(name),
            format!("WIP snapshots not pushed: {why}"),
        ),
        None => ctx
            .activity
            .log("snapshots_enabled", Some(name), "WIP snapshots are pushed"),
    }
    status.snapshots_withheld = withheld;
}

/// Snapshots are withheld: remove this machine's snapshot refs from the remote (they may have
/// been pushed while the repo was still private) and locally. Only `refs/sync/<machine>/*`;
/// never other machines' refs or branches. Does nothing when there are no local refs, and a
/// failed deletion keeps them so the next pass retries.
fn purge_snapshots(ctx: &Ctx, repo: &Path, name: &str, cfg: &Config, st: &Settings) {
    let gitdir = grove_core::sync::git_dir_for(repo);
    match grove_core::receive::purge_own_snapshots(&gitdir, &cfg.machine.name, &st.remote) {
        Ok(done) if done.is_empty() => {}
        Ok(done) => ctx.activity.log(
            "snapshots_purged",
            Some(name),
            format!(
                "WARNING: snapshots are no longer allowed; deleted {} snapshot ref(s) of this machine from the remote: {}",
                done.len(),
                done.join(", ")
            ),
        ),
        Err(_) if !is_ready(repo) => {} // removed mid-pass: rediscovery reports it
        Err(e) => ctx.activity.log(
            "error",
            Some(name),
            format!("could not delete this machine's snapshot refs from the remote: {e}"),
        ),
    }
}

fn set_phase(ctx: &Ctx, repo: &Path, phase: &'static str) {
    if let Some(s) = ctx.shared.lock().unwrap().repos.get_mut(repo) {
        s.phase = phase;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ignores_git_internals_and_patterns() {
        let extra = vec!["node_modules".to_string(), "*.swp".to_string()];
        assert!(ignored(Path::new(".bare/objects/ab"), &extra));
        assert!(ignored(Path::new("main/.git"), &extra));
        assert!(ignored(Path::new("main/node_modules/x/y.js"), &extra));
        assert!(ignored(Path::new("main/src/.a.rs.swp"), &extra));
        assert!(!ignored(Path::new("main/src/a.rs"), &extra));
    }

    #[test]
    fn layout_events_trigger_rediscovery() {
        let root = Path::new("/r");
        let g = vec!["g".to_string()];
        let t = |p: &str| triggers_rediscovery(Path::new(p), root, &g);
        assert!(t("/r/g"));
        assert!(t("/r/g/repo"));
        assert!(t("/r/g/repo/.bare"));
        assert!(t("/r/g/repo/.git"));
        assert!(t("/r/g/repo/.grove-busy"));
        assert!(t("/r/g/repo/.grove-stage"));
        assert!(!t("/r/g/repo/main"));
        assert!(!t("/r/g/repo/main/.bare"));
        assert!(!t("/r/other"));
        assert!(!t("/r/other/x/.bare"));
        assert!(!t("/elsewhere/g/x"));
    }
}
