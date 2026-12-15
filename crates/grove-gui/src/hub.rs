//! The forge client screens (Phase 9): home inbox, projects, namespaces, repository tabs, local
//! changes and accounts. Forge requests run on short-lived threads through
//! `grove_providers::forge::Client` (one per provider, cached with its login); results come back
//! to the UI thread as plain data and are turned into Slint models there.

use crate::{Ctx, MainWindow, graph, local, log, md, toast};
use grove_core::config::{Config, Group};
use grove_core::git::Git;
use grove_providers::forge::{self, Client, FileDiff, ReviewEvent};
use grove_providers::{token, url, workflow};
use slint::{ComponentHandle, Model, ModelRc, SharedString, VecModel, Weak};
use std::cell::RefCell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::{
    AccountRow, ChangeRow, CheckRow, CommitRow, DiffLine, EntryRow, FileView, GraphLabel,
    GraphPath, GraphRow, Hub, InboxRow, ItemRow, JobRow, Lang, LastCommit, MdLine, NsInfo, Out,
    Post, PrInfo, RepoCard, RunRow,
};

/// Lines shown per file in a diff, and of a file or a job log.
const DIFF_LINES: usize = 400;
const FILE_LINES: usize = 3000;
const LOG_BYTES: usize = 300_000;
/// Projects older than this are listed again on the next visit.
const PROJECTS_TTL: Duration = Duration::from_secs(120);
/// The inbox is searched again at most this often (GitHub's search API has small limits).
/// Writes made from Grove mark it stale at once (see [`after_write`]).
const INBOX_TTL: Duration = Duration::from_secs(60);
/// How long an item merged or closed from Grove is kept off the inbox whatever the forge's search
/// says (its index catches up in seconds to minutes).
const CLOSED_HIDE: Duration = Duration::from_secs(600);
/// How long a provider is left alone after it reported a rate limit.
const RATE_BACKOFF: Duration = Duration::from_secs(300);

/// Providers that reported a rate limit, and until when they are not asked again.
fn backoff() -> &'static Mutex<HashMap<String, Instant>> {
    static B: OnceLock<Mutex<HashMap<String, Instant>>> = OnceLock::new();
    B.get_or_init(Default::default)
}

fn is_rate_limit(e: &anyhow::Error) -> bool {
    let t = format!("{e:#}").to_lowercase();
    (t.contains(" 403") || t.contains(" 429")) && t.contains("rate limit")
}

/// Short text for a provider that is cooling down after a rate limit.
fn backoff_note(pid: &str, until: Instant) -> String {
    let mins = until
        .saturating_duration_since(Instant::now())
        .as_secs()
        .div_ceil(60)
        .max(1);
    format!("{pid}: rate limited by the forge, asking again in {mins} min")
}
const ALL: &str = "All namespaces";

// ---------- connections ----------

pub struct Conn {
    pub client: Client,
    pub login: String,
    pub source: String,
}

fn conns() -> &'static Mutex<HashMap<String, Arc<Conn>>> {
    static C: OnceLock<Mutex<HashMap<String, Arc<Conn>>>> = OnceLock::new();
    C.get_or_init(Default::default)
}

/// The connected client of provider `pid` (cached for the session; dropped on a config change).
fn conn(cfg: &Config, pid: &str) -> anyhow::Result<Arc<Conn>> {
    if let Some(c) = conns().lock().unwrap().get(pid) {
        return Ok(c.clone());
    }
    let pc = cfg
        .providers
        .get(pid)
        .ok_or_else(|| anyhow::anyhow!("provider {pid:?} is not in the config"))?;
    let (tok, src) = token::resolve(pid, pc)?;
    let client = Client::new(pc, tok);
    let login = client.account()?.login;
    let c = Arc::new(Conn {
        client,
        login,
        source: match src {
            token::Source::Grove => "grove (keyring or GROVE_TOKEN_*)".into(),
            token::Source::Tea => "tea login".into(),
            token::Source::Gh => "gh auth".into(),
        },
    });
    conns().lock().unwrap().insert(pid.to_string(), c.clone());
    Ok(c)
}

// ---------- plain data (built on worker threads) ----------

#[derive(Clone, Debug, Default)]
struct Project {
    pid: String,
    group: String,
    owner: String,
    name: String,
    description: String,
    private: bool,
    updated_at: String,
    path: Option<PathBuf>,
    flags: Vec<&'static str>,
    issues: u64,
    url: String,
    default_branch: String,
}

impl Project {
    fn key(&self) -> String {
        format!("{}|{}|{}|{}", self.pid, self.owner, self.name, self.group)
    }
}

/// Where a repository is: provider, owner, name, group, local path.
#[derive(Clone, Debug, Default)]
struct Target {
    pid: String,
    owner: String,
    name: String,
    path: Option<PathBuf>,
    default_branch: String,
}

impl Target {
    /// The local bare repository, when the repository is on this machine.
    fn bare(&self) -> Option<PathBuf> {
        self.path
            .as_ref()
            .map(|p| p.join(".bare"))
            .filter(|b| b.is_dir())
    }
}

/// The colour GitHub shows for a language (a neutral grey for the others).
fn lang_color(name: &str) -> slint::Color {
    let hex: u32 = match name {
        "Rust" => 0xdea584,
        "Python" => 0x3572a5,
        "Shell" => 0x89e051,
        "JavaScript" => 0xf1e05a,
        "TypeScript" => 0x3178c6,
        "Go" => 0x00add8,
        "C" => 0x555555,
        "C++" => 0xf34b7d,
        "C#" => 0x178600,
        "Java" => 0xb07219,
        "Kotlin" => 0xa97bff,
        "Swift" => 0xf05138,
        "Ruby" => 0x701516,
        "PHP" => 0x4f5d95,
        "HTML" => 0xe34c26,
        "CSS" => 0x563d7c,
        "SCSS" => 0xc6538c,
        "Vue" => 0x41b883,
        "Svelte" => 0xff3e00,
        "Nix" => 0x7e7eff,
        "Lua" => 0x000080,
        "Dockerfile" => 0x384d54,
        "Makefile" => 0x427819,
        "Slint" => 0x2379f4,
        "Dart" => 0x00b4ab,
        "Haskell" => 0x5e5086,
        "Elixir" => 0x6e4a7e,
        "Zig" => 0xec915c,
        _ => 0x8b949e,
    };
    slint::Color::from_rgb_u8((hex >> 16) as u8, (hex >> 8) as u8, hex as u8)
}

fn initial(name: &str) -> SharedString {
    name.chars()
        .next()
        .map(|c| c.to_uppercase().to_string())
        .unwrap_or_default()
        .into()
}

fn last_commit(sha: &str, author: &str, title: &str, date: &str) -> LastCommit {
    LastCommit {
        sha: sha.into(),
        short: sha.chars().take(7).collect::<String>().into(),
        author: author.into(),
        initial: initial(author),
        title: title.into(),
        date: ago(date).into(),
    }
}

fn parse_key(key: &str) -> Option<(String, String, String, String)> {
    let mut it = key.splitn(4, '|');
    Some((
        it.next()?.to_string(),
        it.next()?.to_string(),
        it.next()?.to_string(),
        it.next().unwrap_or_default().to_string(),
    ))
}

/// UI-thread state of the forge screens.
#[derive(Default)]
struct HubState {
    config_path: Option<PathBuf>,
    projects: Vec<Project>,
    projects_at: Option<Instant>,
    inbox: Vec<(forge::InboxItem, String, String)>,
    target: Option<Target>,
    pr: u64,
    pr_head_sha: String,
    issue: u64,
    run: u64,
    changes: Vec<(String, String, bool)>,
    wts: Vec<(String, PathBuf)>,
    busy: u32,
    /// When the inbox was last searched.
    inbox_at: Option<Instant>,
    /// Items merged or closed from Grove, keyed by [`item_key`], with when: the forges' search
    /// indexes lag behind, so a search right after still lists them.
    closed: HashMap<String, Instant>,
    /// The repository's commit graph (one row per commit).
    graph: Vec<GraphRow>,
    /// The Commits tab lists the graph's commits (a commit was opened from the graph).
    commits_from_graph: bool,
}

thread_local! {
    static HS: RefCell<HubState> = RefCell::new(HubState::default());
}

/// Bumped whenever the view or the repository changes, so late answers are dropped.
static GEN: AtomicU64 = AtomicU64::new(0);

/// Bumped only when another repository is opened: answers about the repository itself (its
/// branches) stay valid while its tabs change.
static REPO_GEN: AtomicU64 = AtomicU64::new(0);

/// Never bumped: the project list and the inbox feed the sidebar and Home whatever screen is
/// open, so their answers are never stale.
static LIST_GEN: AtomicU64 = AtomicU64::new(0);

fn bump() -> u64 {
    GEN.fetch_add(1, Ordering::SeqCst) + 1
}

fn current() -> u64 {
    GEN.load(Ordering::SeqCst)
}

fn load_config() -> anyhow::Result<Config> {
    let p = HS
        .with(|h| h.borrow().config_path.clone())
        .or_else(Config::default_path)
        .ok_or_else(|| anyhow::anyhow!("cannot determine the config path"))?;
    Ok(Config::load(&p)?)
}

/// Runs `work` on a thread and `done` on the UI thread with its result, unless the screen
/// changed in between (`epoch_id` no longer current).
fn bg<T: Send + 'static>(
    weak: &Weak<MainWindow>,
    epoch_id: u64,
    work: impl FnOnce(&Config) -> anyhow::Result<T> + Send + 'static,
    done: impl FnOnce(&MainWindow, anyhow::Result<T>) + Send + 'static,
) {
    bg_on(&GEN, weak, epoch_id, work, done)
}

/// [`bg`] checked against another counter.
fn bg_on<T: Send + 'static>(
    counter: &'static AtomicU64,
    weak: &Weak<MainWindow>,
    epoch_id: u64,
    work: impl FnOnce(&Config) -> anyhow::Result<T> + Send + 'static,
    done: impl FnOnce(&MainWindow, anyhow::Result<T>) + Send + 'static,
) {
    let cfg = match load_config() {
        Ok(c) => c,
        Err(e) => {
            if let Some(ui) = weak.upgrade() {
                ui.global::<Hub>().set_error(format!("{e:#}").into());
            }
            return;
        }
    };
    busy(weak, 1);
    let weak = weak.clone();
    std::thread::spawn(move || {
        // A panicking job must still reach `done`: otherwise the busy count never drops and
        // every "Loading…" in the app stays up for good.
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| work(&cfg)))
            .unwrap_or_else(|p| Err(anyhow::anyhow!("internal error: {}", panic_text(&p))));
        let _ = slint::invoke_from_event_loop(move || {
            busy(&weak, -1);
            if epoch_id != counter.load(Ordering::SeqCst) {
                return;
            }
            if let Some(ui) = weak.upgrade() {
                done(&ui, r);
            }
        });
    });
}

/// The message of a caught panic payload.
fn panic_text(p: &(dyn std::any::Any + Send)) -> String {
    p.downcast_ref::<&str>()
        .map(|s| s.to_string())
        .or_else(|| p.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "a background job panicked".into())
}

fn busy(weak: &Weak<MainWindow>, d: i32) {
    let n = HS.with(|h| {
        let mut h = h.borrow_mut();
        h.busy = (h.busy as i32 + d).max(0) as u32;
        h.busy
    });
    if let Some(ui) = weak.upgrade() {
        ui.global::<Hub>().set_loading(n > 0);
    }
}

fn err_text(e: &anyhow::Error) -> SharedString {
    let t = format!("{e:#}");
    t.lines()
        .next()
        .unwrap_or("")
        .chars()
        .take(240)
        .collect::<String>()
        .into()
}

// ---------- formatting ----------

/// Seconds since the epoch of an RFC 3339 time (`2026-11-30T12:34:56Z`, `...+01:00`).
pub fn epoch(s: &str) -> Option<i64> {
    let b = s.as_bytes();
    if b.len() < 19 {
        return None;
    }
    let n = |r: std::ops::Range<usize>| s.get(r)?.parse::<i64>().ok();
    let (y, mo, d, h, mi, se) = (
        n(0..4)?,
        n(5..7)?,
        n(8..10)?,
        n(11..13)?,
        n(14..16)?,
        n(17..19)?,
    );
    // Days from civil (Howard Hinnant).
    let y2 = if mo <= 2 { y - 1 } else { y };
    let era = y2.div_euclid(400);
    let yoe = y2 - era * 400;
    let mp = (mo + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    let mut t = days * 86_400 + h * 3600 + mi * 60 + se;
    // Offset: skip fractional seconds, then `Z` or `±hh:mm`.
    let rest = &s[19..];
    let rest = rest.trim_start_matches(|c: char| c == '.' || c.is_ascii_digit());
    if let Some(sign) = rest.chars().next().filter(|c| *c == '+' || *c == '-') {
        let oh: i64 = rest.get(1..3)?.parse().ok()?;
        let om: i64 = rest.get(4..6).and_then(|x| x.parse().ok()).unwrap_or(0);
        let off = oh * 3600 + om * 60;
        t -= if sign == '+' { off } else { -off };
    }
    Some(t)
}

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

/// "5 min ago", "3 h ago", "2 days ago", or the date.
pub fn ago(s: &str) -> String {
    let Some(t) = epoch(s) else {
        return s.to_string();
    };
    let d = (now() - t).max(0);
    match d {
        0..=59 => "just now".into(),
        60..=3599 => format!("{} min ago", d / 60),
        3600..=86_399 => format!("{} h ago", d / 3600),
        86_400..=172_799 => "1 day ago".into(),
        172_800..=2_591_999 => format!("{} days ago", d / 86_400),
        _ => s.get(0..10).unwrap_or(s).to_string(),
    }
}

fn md_model(text: &str) -> ModelRc<MdLine> {
    let lines: Vec<MdLine> = md::render(text, md::NO_WRAP)
        .into_iter()
        .map(|l| MdLine {
            kind: l.kind.into(),
            text: l.text.into(),
        })
        .collect();
    ModelRc::from(Rc::new(VecModel::from(lines)))
}

fn diff_lines(patch: &str) -> Vec<DiffLine> {
    let all: Vec<&str> = patch.lines().collect();
    let mut out: Vec<DiffLine> = all
        .iter()
        .take(DIFF_LINES)
        .map(|l| DiffLine {
            kind: match l.chars().next() {
                Some('+') => "add",
                Some('-') => "del",
                Some('@') => "hunk",
                _ => "ctx",
            }
            .into(),
            text: l.replace('\t', "    ").into(),
        })
        .collect();
    if all.len() > DIFF_LINES {
        out.push(DiffLine {
            kind: "note".into(),
            text: format!(
                "… {} more lines (open in the browser for the rest)",
                all.len() - DIFF_LINES
            )
            .into(),
        });
    }
    out
}

fn files_model(files: &[FileDiff]) -> ModelRc<FileView> {
    let v: Vec<FileView> = files
        .iter()
        .map(|f| FileView {
            path: f.path.clone().into(),
            status: f.status.clone().into(),
            stats: format!("+{} −{}", f.additions, f.deletions).into(),
            lines: ModelRc::from(Rc::new(VecModel::from(if f.patch.is_empty() {
                vec![DiffLine {
                    kind: "note".into(),
                    text: "(no textual diff: binary or too large)".into(),
                }]
            } else {
                diff_lines(&f.patch)
            }))),
        })
        .collect();
    ModelRc::from(Rc::new(VecModel::from(v)))
}

fn text_lines(text: &str, numbered: bool) -> ModelRc<DiffLine> {
    let all: Vec<&str> = text.lines().collect();
    let skip = if numbered {
        0
    } else {
        all.len().saturating_sub(FILE_LINES)
    };
    let mut v: Vec<DiffLine> = Vec::new();
    if skip > 0 {
        v.push(DiffLine {
            kind: "note".into(),
            text: format!("… {skip} earlier lines not shown").into(),
        });
    }
    for (i, l) in all.iter().enumerate().skip(skip).take(FILE_LINES) {
        let l = l.replace('\t', "    ");
        v.push(DiffLine {
            kind: "ctx".into(),
            text: if numbered {
                format!("{:>5}  {l}", i + 1).into()
            } else {
                l.into()
            },
        });
    }
    if numbered && all.len() > FILE_LINES {
        v.push(DiffLine {
            kind: "note".into(),
            text: format!("… {} more lines", all.len() - FILE_LINES).into(),
        });
    }
    ModelRc::from(Rc::new(VecModel::from(v)))
}

fn model<T: Clone + 'static>(v: Vec<T>) -> ModelRc<T> {
    ModelRc::from(Rc::new(VecModel::from(v)))
}

fn size_text(n: u64) -> String {
    match n {
        0 => String::new(),
        1..=1023 => format!("{n} B"),
        1024..=1_048_575 => format!("{:.1} KB", n as f64 / 1024.0),
        _ => format!("{:.1} MB", n as f64 / 1_048_576.0),
    }
}

fn card(p: &Project) -> RepoCard {
    RepoCard {
        key: p.key().into(),
        group: p.group.clone().into(),
        owner: p.owner.clone().into(),
        name: p.name.clone().into(),
        description: p.description.clone().into(),
        visibility: if p.private { "private" } else { "public" }.into(),
        updated: if p.updated_at.is_empty() {
            "–".into()
        } else {
            ago(&p.updated_at).into()
        },
        local: p.path.is_some(),
        local_only: p.flags.contains(&"local only"),
        path: p
            .path
            .as_ref()
            .map(|x| x.display().to_string())
            .unwrap_or_default()
            .into(),
        flags: p.flags.join(", ").into(),
        issues: p.issues as i32,
        url: p.url.clone().into(),
        default_branch: p.default_branch.clone().into(),
    }
}

// ---------- discovery: which repos exist where ----------

/// The provider routes of a group: (provider id, visibility filter).
fn sides(grp: &Group) -> Vec<(String, Option<bool>)> {
    match &grp.public {
        Some(p) => vec![
            (grp.primary.clone(), Some(true)),
            (p.primary.clone(), Some(false)),
        ],
        None => vec![(grp.primary.clone(), None)],
    }
}

/// The configured provider whose host `u` is on, and owner/name from the URL.
fn locate_url(cfg: &Config, u: &str) -> Option<(String, String, String)> {
    let host = url::url_host(u)?;
    let (pid, _) = cfg
        .providers
        .iter()
        .find(|(_, p)| url::provider_host(p).eq_ignore_ascii_case(&host))?;
    let (o, n) = url::owner_and_name(u)?;
    Some((pid.clone(), o, n))
}

fn origin_of(dir: &Path) -> Option<String> {
    Git::new(dir.join(".bare"))
        .probe(&["config", "--get", "remote.origin.url"])
        .ok()
        .flatten()
}

/// Every repo of every group: listed on the forges (in parallel per route) and found on disk.
fn list_projects(cfg: &Config) -> (Vec<Project>, Vec<String>) {
    let root = cfg.root_path();
    let mut errors = Vec::new();
    let jobs: Vec<(Group, String, Option<bool>)> = cfg
        .groups
        .iter()
        .flat_map(|g| sides(g).into_iter().map(move |(p, v)| (g.clone(), p, v)))
        .collect();
    let results: Vec<(Group, anyhow::Result<Vec<Project>>)> = std::thread::scope(|sc| {
        let hs: Vec<_> = jobs
            .iter()
            .map(|(g, pid, vis)| {
                sc.spawn(move || {
                    let r = (|| {
                        let c = conn(cfg, pid)?;
                        let owner = g.owner(pid).unwrap_or(&c.login).to_string();
                        let repos = c.client.owner_repos(&owner, &c.login)?;
                        Ok(repos
                            .into_iter()
                            .filter(|r| vis.is_none_or(|p| r.private == p))
                            .map(|r| {
                                let mut flags = Vec::new();
                                if r.archived {
                                    flags.push("archived");
                                }
                                if r.fork {
                                    flags.push("fork");
                                }
                                if r.mirror {
                                    flags.push("mirror");
                                }
                                if r.empty {
                                    flags.push("empty");
                                }
                                Project {
                                    pid: pid.clone(),
                                    group: g.name.clone(),
                                    owner: r.owner,
                                    name: r.name,
                                    description: r.description,
                                    private: r.private,
                                    updated_at: r.updated_at,
                                    path: None,
                                    flags,
                                    issues: r.open_issues,
                                    url: r.url,
                                    default_branch: r.default_branch,
                                }
                            })
                            .collect())
                    })();
                    (g.clone(), r)
                })
            })
            .collect();
        hs.into_iter().filter_map(|h| h.join().ok()).collect()
    });
    let mut out: Vec<Project> = Vec::new();
    for (g, r) in results {
        match r {
            Ok(v) => out.extend(v),
            Err(e) => errors.push(format!("{}: {e:#}", g.name)),
        }
    }
    // Local side: mark what is on disk, add what the forges did not list.
    for g in &cfg.groups {
        let gdir = root.join(&g.name);
        let Ok(rd) = std::fs::read_dir(&gdir) else {
            continue;
        };
        for e in rd.filter_map(Result::ok) {
            let dir = e.path();
            if !dir.join(".bare").is_dir() {
                continue;
            }
            let name = e.file_name().to_string_lossy().into_owned();
            let origin = origin_of(&dir);
            let located = origin.as_deref().and_then(|u| locate_url(cfg, u));
            let hit = out.iter_mut().find(|p| {
                p.group == g.name
                    && (p.name.eq_ignore_ascii_case(&name)
                        || located.as_ref().is_some_and(|(_, o, n)| {
                            p.owner.eq_ignore_ascii_case(o) && p.name.eq_ignore_ascii_case(n)
                        }))
            });
            match hit {
                Some(p) => p.path = Some(dir),
                None => {
                    let (pid, owner, rname) =
                        located.unwrap_or_else(|| (g.primary.clone(), String::new(), name.clone()));
                    let mtime = std::fs::metadata(dir.join(".bare"))
                        .and_then(|m| m.modified())
                        .ok()
                        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                        .map(|d| rfc3339(d.as_secs() as i64))
                        .unwrap_or_default();
                    out.push(Project {
                        pid,
                        group: g.name.clone(),
                        owner,
                        name: rname,
                        description: "(only on this machine)".into(),
                        private: true,
                        updated_at: mtime,
                        path: Some(dir),
                        flags: vec!["local only"],
                        ..Default::default()
                    });
                }
            }
        }
    }
    out.sort_by(|a, b| b.updated_at.cmp(&a.updated_at));
    (out, errors)
}

/// `YYYY-MM-DDTHH:MM:SSZ` for epoch seconds.
fn rfc3339(t: i64) -> String {
    let days = t.div_euclid(86_400);
    let secs = t.rem_euclid(86_400);
    // Civil from days (Howard Hinnant).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z",
        secs / 3600,
        secs % 3600 / 60,
        secs % 60
    )
}

/// Open items needing attention, per provider used by a group, tagged with (provider, group).
fn list_inbox(
    cfg: &Config,
    projects: &[Project],
) -> (Vec<(forge::InboxItem, String, String)>, Vec<String>) {
    let mut per: HashMap<String, Vec<String>> = HashMap::new();
    for g in &cfg.groups {
        for (pid, _) in sides(g) {
            let e = per.entry(pid.clone()).or_default();
            if let Some(o) = g.owner(&pid)
                && !e.iter().any(|x| x.eq_ignore_ascii_case(o))
            {
                e.push(o.to_string());
            }
        }
    }
    let mut out = Vec::new();
    let mut errors = Vec::new();
    // A provider that reported a rate limit is left alone until its back-off ends.
    let paused: HashMap<String, Instant> = backoff()
        .lock()
        .unwrap()
        .iter()
        .filter(|(_, t)| **t > Instant::now())
        .map(|(k, t)| (k.clone(), *t))
        .collect();
    for (pid, until) in &paused {
        if per.contains_key(pid) {
            errors.push(backoff_note(pid, *until));
        }
    }
    let results: Vec<(String, anyhow::Result<Vec<forge::InboxItem>>)> = std::thread::scope(|sc| {
        let hs: Vec<_> = per
            .iter()
            .filter(|(pid, _)| !paused.contains_key(*pid))
            .map(|(pid, owners)| {
                sc.spawn(move || {
                    let r = (|| {
                        let c = conn(cfg, pid)?;
                        let mut owners = owners.clone();
                        // Groups without an owner use the login itself.
                        if !owners.iter().any(|o| o.eq_ignore_ascii_case(&c.login)) {
                            owners.push(c.login.clone());
                        }
                        Ok(c.client.inbox(&c.login, &owners)?)
                    })();
                    (pid.clone(), r)
                })
            })
            .collect();
        hs.into_iter().filter_map(|h| h.join().ok()).collect()
    });
    for (pid, r) in results {
        match r {
            Ok(items) => {
                for i in items {
                    let group = projects
                        .iter()
                        .find(|p| {
                            p.pid == pid
                                && p.owner.eq_ignore_ascii_case(&i.owner)
                                && p.name.eq_ignore_ascii_case(&i.repo)
                        })
                        .map(|p| p.group.clone())
                        .unwrap_or_default();
                    out.push((i, pid.clone(), group));
                }
            }
            Err(e) if is_rate_limit(&e) => {
                let until = Instant::now() + RATE_BACKOFF;
                backoff().lock().unwrap().insert(pid.clone(), until);
                errors.push(backoff_note(&pid, until));
            }
            Err(e) => errors.push(format!("{pid}: {e:#}")),
        }
    }
    out.sort_by(|a, b| b.0.updated_at.cmp(&a.0.updated_at));
    (out, errors)
}

fn inbox_rows(
    items: &[(forge::InboxItem, String, String)],
    group: Option<&str>,
) -> ModelRc<InboxRow> {
    model(
        items
            .iter()
            .filter(|(_, _, g)| group.is_none_or(|w| g == w))
            .map(|(i, pid, g)| InboxRow {
                key: format!("{pid}|{}|{}|{g}", i.owner, i.repo).into(),
                repo: if g.is_empty() {
                    format!("{}/{}", i.owner, i.repo)
                } else {
                    format!("{g} / {}", i.repo)
                }
                .into(),
                number: i.number as i32,
                title: i.title.clone().into(),
                is_pull: i.is_pull,
                draft: i.draft,
                author: i.author.clone().into(),
                updated: ago(&i.updated_at).into(),
                reason: i.reason.clone().into(),
                url: i.url.clone().into(),
            })
            .collect(),
    )
}

// ---------- screens ----------

fn set_projects(ui: &MainWindow) {
    let hub = ui.global::<Hub>();
    let filter = hub.get_projects_filter().to_lowercase();
    let ns = hub.get_projects_ns().to_string();
    HS.with(|h| {
        let h = h.borrow();
        let rows: Vec<RepoCard> = h
            .projects
            .iter()
            .filter(|p| ns == ALL || ns.is_empty() || p.group == ns)
            .filter(|p| {
                filter.is_empty()
                    || p.name.to_lowercase().contains(&filter)
                    || p.description.to_lowercase().contains(&filter)
            })
            .map(card)
            .collect();
        hub.set_projects(model(rows));
        let recent: Vec<RepoCard> = h.projects.iter().take(10).map(card).collect();
        hub.set_recent(model(recent));
        let ns_name = hub.get_ns().name.to_string();
        hub.set_ns_repos(model(
            h.projects
                .iter()
                .filter(|p| p.group == ns_name)
                .map(card)
                .collect(),
        ));
        hub.set_inbox(inbox_rows(&h.inbox, None));
        hub.set_ns_inbox(inbox_rows(&h.inbox, Some(&ns_name)));
        // Home: pull requests and issues apart, five of each unless expanded.
        let rows: Vec<InboxRow> = inbox_rows(&h.inbox, None).iter().collect();
        let (pulls, issues): (Vec<InboxRow>, Vec<InboxRow>) =
            rows.into_iter().partition(|r| r.is_pull);
        hub.set_pulls_total(pulls.len() as i32);
        hub.set_issues_total(issues.len() as i32);
        let cut = |v: Vec<InboxRow>, all: bool| -> Vec<InboxRow> {
            if all {
                v
            } else {
                v.into_iter().take(HOME_ROWS).collect()
            }
        };
        hub.set_home_pulls(model(cut(pulls, hub.get_pulls_all())));
        hub.set_home_issues(model(cut(issues, hub.get_issues_all())));
    });
    set_account(ui);
}

/// Rows per list on Home before "View all".
const HOME_ROWS: usize = 5;

/// The account block of the sidebar and the greeting on Home, from the connected providers.
fn set_account(ui: &MainWindow) {
    let hub = ui.global::<Hub>();
    let logins: Vec<String> = {
        let c = conns().lock().unwrap();
        let mut v: Vec<String> = c.values().map(|x| x.login.clone()).collect();
        v.sort();
        v.dedup_by(|a, b| a.eq_ignore_ascii_case(b));
        v
    };
    let machine = ui.get_machine().to_string();
    let name = logins.first().cloned().unwrap_or_else(|| {
        if machine.is_empty() {
            "Grove".to_string()
        } else {
            machine.clone()
        }
    });
    hub.set_account_initial(
        name.chars()
            .next()
            .map(|c| c.to_uppercase().to_string())
            .unwrap_or_default()
            .into(),
    );
    let sub = match (logins.len(), machine.is_empty()) {
        (0, true) => "No account connected".to_string(),
        (0, false) => format!("Machine {machine}"),
        (1, true) => "1 forge account".to_string(),
        (1, false) => format!("1 forge account · {machine}"),
        (n, true) => format!("{n} forge accounts"),
        (n, false) => format!("{n} forge accounts · {machine}"),
    };
    hub.set_account_sub(sub.into());
    let hour = (now() + crate::utc_offset_s()).rem_euclid(86_400) / 3600;
    let part = match hour {
        5..=11 => "Good morning",
        12..=19 => "Good afternoon",
        _ => "Good evening",
    };
    hub.set_greeting(
        if logins.is_empty() {
            format!("{part}!")
        } else {
            format!("{part}, {name}!")
        }
        .into(),
    );
    hub.set_account_name(name.into());
}

/// Lists projects (cached for a while unless `force`) and, with `inbox`, the open items.
fn refresh(ctx: &Ctx, force: bool, inbox: bool) {
    let Some(ui) = ctx.weak.upgrade() else { return };
    let fresh = HS.with(|h| {
        let h = h.borrow();
        h.projects_at.is_some_and(|t| t.elapsed() < PROJECTS_TTL)
    });
    if fresh && !force && !inbox {
        set_projects(&ui);
        return;
    }
    let cached: Vec<Project> = HS.with(|h| h.borrow().projects.clone());
    let reuse = fresh && !force;
    // A recent inbox is shown again instead of searching the forges on every visit.
    let inbox_fresh = HS.with(|h| h.borrow().inbox_at.is_some_and(|t| t.elapsed() < INBOX_TTL));
    let inbox = inbox && (force || !inbox_fresh);
    if reuse && !inbox {
        set_projects(&ui);
        return;
    }
    let hub = ui.global::<Hub>();
    hub.set_error("".into());
    if inbox {
        hub.set_inbox_loading(true);
    }
    bg_on(
        &LIST_GEN,
        &ctx.weak,
        0,
        move |cfg| {
            let (projects, mut errors) = if reuse {
                (cached, Vec::new())
            } else {
                list_projects(cfg)
            };
            let (items, e2) = if inbox {
                list_inbox(cfg, &projects)
            } else {
                (Vec::new(), Vec::new())
            };
            errors.extend(e2);
            Ok((projects, items, errors))
        },
        move |ui, r| {
            let hub = ui.global::<Hub>();
            if inbox {
                hub.set_inbox_loading(false);
            }
            match r {
                Ok((projects, items, errors)) => {
                    HS.with(|h| {
                        let mut h = h.borrow_mut();
                        h.projects = projects;
                        h.projects_at = Some(Instant::now());
                        if inbox {
                            h.closed.retain(|_, t| t.elapsed() < CLOSED_HIDE);
                            let closed = &h.closed;
                            let items: Vec<_> = items
                                .into_iter()
                                .filter(|(i, pid, _)| !hidden(closed, i, pid))
                                .collect();
                            h.inbox = items;
                            h.inbox_at = Some(Instant::now());
                        }
                    });
                    let note: SharedString = if errors.is_empty() {
                        "".into()
                    } else {
                        format!("Some forges could not be reached: {}", errors.join("; ")).into()
                    };
                    hub.set_home_note(note.clone());
                    hub.set_projects_note(note);
                    set_projects(ui);
                }
                Err(e) => hub.set_error(err_text(&e)),
            }
        },
    );
}

fn set_ns_info(ui: &MainWindow, cfg: &Config, name: &str) {
    let Some(g) = cfg.groups.iter().find(|g| g.name == name) else {
        return;
    };
    let route = |p: &str, m: &[String]| {
        if m.is_empty() {
            p.to_string()
        } else {
            format!("{p}, mirrored to {}", m.join(", "))
        }
    };
    let owner = if g.owners.is_empty() {
        "your account".to_string()
    } else {
        g.owners
            .iter()
            .map(|(p, o)| format!("{o} on {p}"))
            .collect::<Vec<_>>()
            .join(", ")
    };
    ui.global::<Hub>().set_ns(NsInfo {
        name: g.name.clone().into(),
        path: cfg.root_path().join(&g.name).display().to_string().into(),
        route: route(&g.primary, &g.mirror_to).into(),
        owner: owner.into(),
        public_route: g
            .public
            .as_ref()
            .map(|r| route(&r.primary, &r.mirror_to))
            .unwrap_or_else(|| "same as private".into())
            .into(),
        template: g
            .template
            .clone()
            .or(cfg.sync.template.clone())
            .unwrap_or_else(|| "none".into())
            .into(),
        auto_clone: if workflow::auto_clone_on(cfg, g) {
            "on"
        } else {
            "off"
        }
        .into(),
        snapshots: match g.snapshots.unwrap_or(cfg.sync.snapshots) {
            grove_core::config::SnapshotPolicy::PrivateOnly => "private repos only",
            grove_core::config::SnapshotPolicy::All => "all repos",
            grove_core::config::SnapshotPolicy::None => "never",
        }
        .into(),
    });
}

/// After `grove new` from Home: lists the projects again (the new repository is not in the
/// cache yet) and opens the repository page of `group/name`.
pub fn open_created(ctx: &Ctx, group: &str, name: &str) {
    invalidate();
    let (group, name) = (group.to_string(), name.to_string());
    let c = ctx.clone();
    bg_on(
        &LIST_GEN,
        &ctx.weak,
        LIST_GEN.load(Ordering::SeqCst),
        |cfg| Ok(list_projects(cfg)),
        move |ui, r| {
            let Ok((projects, _)) = r else { return };
            let key = projects
                .iter()
                .find(|p| p.group == group && p.name.eq_ignore_ascii_case(&name))
                .map(Project::key);
            HS.with(|h| {
                let mut h = h.borrow_mut();
                h.projects = projects;
                h.projects_at = Some(Instant::now());
            });
            set_projects(ui);
            // Only if the user is still on Home: never pull them away from another screen.
            if let Some(key) = key
                && ui.get_view() == "home"
            {
                open_repo(&c, &key, "code");
            }
        },
    );
}

pub fn open_ns(ctx: &Ctx, name: &str) {
    let Some(ui) = ctx.weak.upgrade() else { return };
    bump();
    let name = crate::model::group_name(name).to_string();
    match load_config() {
        Ok(cfg) => set_ns_info(&ui, &cfg, &name),
        Err(e) => ui.global::<Hub>().set_error(err_text(&e)),
    }
    ui.set_view("ns".into());
    set_projects(&ui);
    refresh(ctx, false, true);
}

/// Opens a repository by key (`pid|owner|name|group`).
pub fn open_repo(ctx: &Ctx, key: &str, tab: &str) {
    let Some(ui) = ctx.weak.upgrade() else { return };
    let Some((pid, owner, name, group)) = parse_key(key) else {
        return;
    };
    bump();
    REPO_GEN.fetch_add(1, Ordering::SeqCst);
    let found = HS.with(|h| {
        h.borrow()
            .projects
            .iter()
            .find(|p| {
                p.pid == pid
                    && p.owner.eq_ignore_ascii_case(&owner)
                    && p.name.eq_ignore_ascii_case(&name)
            })
            .cloned()
    });
    let p = found.unwrap_or_else(|| {
        // From the inbox, before projects were listed: look on disk.
        let path = load_config().ok().and_then(|cfg| {
            let d = cfg.root_path().join(&group).join(&name);
            d.join(".bare").is_dir().then_some(d)
        });
        Project {
            pid: pid.clone(),
            group: group.clone(),
            owner: owner.clone(),
            name: name.clone(),
            path,
            ..Default::default()
        }
    });
    let hub = ui.global::<Hub>();
    hub.set_repo(card(&p));
    hub.set_delete_open(false);
    hub.set_error("".into());
    hub.set_tab(tab.into());
    hub.set_pr_open(false);
    hub.set_issue_open(false);
    hub.set_run_open(false);
    hub.set_commit_open(false);
    hub.set_new_pr_form(false);
    hub.set_new_issue_form(false);
    hub.set_branches(model(vec![]));
    hub.set_branch(p.default_branch.clone().into());
    hub.set_code_path("".into());
    hub.set_file_name("".into());
    hub.set_entries(model(vec![]));
    hub.set_readme(model(vec![]));
    hub.set_latest(LastCommit::default());
    hub.set_commit_count(-1);
    hub.set_branch_count(0);
    hub.set_languages(model(vec![]));
    hub.set_open_pulls(-1);
    // Another repository's lists must not stand in for this one's (see `known_row`).
    hub.set_pulls(model(vec![]));
    hub.set_issues(model(vec![]));
    hub.set_action_out(Out {
        text: "".into(),
        ok: true,
    });
    hub.set_local_out(Out {
        text: "".into(),
        ok: true,
    });
    HS.with(|h| {
        h.borrow_mut().target = Some(Target {
            pid,
            owner,
            name,
            path: p.path.clone(),
            default_branch: p.default_branch.clone(),
        })
    });
    hub.set_graph(model(vec![]));
    hub.set_graph_labels(model(vec![]));
    hub.set_graph_sel(0);
    HS.with(|h| {
        let mut h = h.borrow_mut();
        h.graph.clear();
        h.commits_from_graph = false;
    });
    ui.set_view("frepo".into());
    load_branches(ctx);
    load_graph(ctx);
    load_tab(ctx, tab);
}

// ---------- commit graph ----------

fn graph_rows(g: graph::Graph) -> Vec<GraphRow> {
    g.nodes
        .into_iter()
        .zip(g.rows)
        .map(|(n, r)| GraphRow {
            short: n.sha.chars().take(8).collect::<String>().into(),
            sha: n.sha.into(),
            title: n.title.into(),
            author: n.author.into(),
            date: ago(&n.date).into(),
            refs: model(n.refs.into_iter().map(SharedString::from).collect()),
            y: graph::lane_y(r.lane),
            color: r.color as i32,
            merge: r.merge,
            paths: model(
                r.paths
                    .into_iter()
                    .map(|(c, d)| GraphPath {
                        d: d.into(),
                        color: c as i32,
                    })
                    .collect(),
            ),
        })
        .collect()
}

/// Reads the commit graph of every branch: from the local clone when there is one, else from
/// the forge.
fn load_graph(ctx: &Ctx) {
    let Some(t) = target() else { return };
    let epoch_id = REPO_GEN.load(Ordering::SeqCst);
    bg_on(
        &REPO_GEN,
        &ctx.weak,
        epoch_id,
        move |cfg| {
            if let Some(p) = &t.path
                && let Ok(v) = graph::local(&p.join(".bare"))
                && !v.is_empty()
            {
                return Ok((v, "all branches · local clone".to_string()));
            }
            let c = conn(cfg, &t.pid)?;
            let def = c
                .client
                .repo(&t.owner, &t.name)
                .map(|i| i.default_branch)
                .unwrap_or(t.default_branch.clone());
            let mut b = c.client.branches(&t.owner, &t.name)?;
            b.sort_by_key(|x| (x != &def, x.clone()));
            let v = graph::remote(&c.client, &t.owner, &t.name, &b)?;
            Ok((v, "recent commits of each branch · forge".to_string()))
        },
        |ui, r| match r {
            Ok((v, src)) => {
                let n = v.len();
                let g = graph::layout(v);
                let (labels, band) = graph::place_labels(&g);
                let hub = ui.global::<Hub>();
                hub.set_graph_height(g.height);
                hub.set_graph_band(band as i32);
                hub.set_graph_labels(model(
                    labels
                        .into_iter()
                        .map(|l| GraphLabel {
                            text: l.text.into(),
                            col: l.col as i32,
                            row: l.row as i32,
                            y: graph::lane_y(g.rows[l.col].lane),
                            color: l.color as i32,
                        })
                        .collect(),
                ));
                hub.set_graph_note(
                    format!("{n} commit{} · {src}", if n == 1 { "" } else { "s" }).into(),
                );
                let rows = graph_rows(g);
                hub.set_graph_sel(0);
                hub.set_graph(model(rows.clone()));
                HS.with(|h| h.borrow_mut().graph = rows);
            }
            // The graph is an extra: an error leaves it out, the tab's own error is enough.
            Err(e) => log::line(&format!("commit graph: {e:#}")),
        },
    );
}

/// Opens a commit of the graph on the Commits tab, which then lists the graph's commits until
/// it is closed.
fn open_graph_commit(ctx: &Ctx, sha: &str) {
    let Some(ui) = ctx.weak.upgrade() else { return };
    let hub = ui.global::<Hub>();
    let rows: Vec<CommitRow> = HS.with(|h| {
        h.borrow()
            .graph
            .iter()
            .map(|g| CommitRow {
                sha: g.sha.clone(),
                short: g.short.clone(),
                title: g.title.clone(),
                author: g.author.clone(),
                date: g.date.clone(),
            })
            .collect()
    });
    HS.with(|h| h.borrow_mut().commits_from_graph = true);
    hub.set_commits(model(rows));
    hub.set_tab("commits".into());
    open_commit(ctx, sha);
}

fn target() -> Option<Target> {
    HS.with(|h| h.borrow().target.clone())
}

fn load_branches(ctx: &Ctx) {
    let Some(t) = target() else { return };
    let epoch_id = REPO_GEN.load(Ordering::SeqCst);
    let c = ctx.clone();
    bg_on(
        &REPO_GEN,
        &ctx.weak,
        epoch_id,
        move |cfg| {
            let forge = conn(cfg, &t.pid).and_then(|c| {
                let info = c.client.repo(&t.owner, &t.name).ok();
                let b = c.client.branches(&t.owner, &t.name)?;
                let langs = c.client.languages(&t.owner, &t.name).unwrap_or_default();
                let pulls = c
                    .client
                    .pulls(&t.owner, &t.name, "open")
                    .map(|v| v.len() as i32)
                    .unwrap_or(-1);
                Ok((info, b, langs, pulls))
            });
            // Offline or not reachable: the local clone still has the branches.
            let (info, mut b, langs, pulls) = match (forge, t.bare()) {
                (Ok(x), _) => x,
                (Err(e), Some(bare)) => match local::branches(&bare) {
                    Ok(b) if !b.is_empty() => (None, b, vec![], -1),
                    _ => return Err(e),
                },
                (Err(e), None) => return Err(e),
            };
            let def = info
                .as_ref()
                .map(|i| i.default_branch.clone())
                .unwrap_or(t.default_branch.clone());
            let def = if def.is_empty() || !b.contains(&def) {
                ["main", "master"]
                    .iter()
                    .find(|x| b.iter().any(|y| y == *x))
                    .map(|x| x.to_string())
                    .or_else(|| b.first().cloned())
                    .unwrap_or(def)
            } else {
                def
            };
            b.sort_by_key(|x| (x != &def, x.clone()));
            Ok((b, def, info, langs, pulls))
        },
        move |ui, r| {
            let hub = ui.global::<Hub>();
            if let Ok((b, def, info, langs, pulls)) = r {
                if let Some(i) = info {
                    let mut c = hub.get_repo();
                    if c.description.is_empty() {
                        c.description = i.description.into();
                    }
                    c.url = i.url.into();
                    c.default_branch = def.clone().into();
                    c.visibility = if i.private { "private" } else { "public" }.into();
                    c.issues = i.open_issues as i32;
                    hub.set_repo(c);
                }
                HS.with(|h| {
                    if let Some(t) = h.borrow_mut().target.as_mut() {
                        t.default_branch = def.clone();
                    }
                });
                let reload = hub.get_branch().is_empty()
                    || !b.iter().any(|x| x.as_str() == hub.get_branch().as_str());
                if reload {
                    hub.set_branch(def.into());
                }
                hub.set_branch_count(b.len() as i32);
                hub.set_branches(model(b.into_iter().map(SharedString::from).collect()));
                hub.set_open_pulls(pulls);
                hub.set_languages(model(
                    langs
                        .into_iter()
                        .filter(|l| l.1 >= 0.1)
                        .map(|(name, pct)| Lang {
                            color: lang_color(&name),
                            name: name.into(),
                            pct: pct as f32,
                        })
                        .collect(),
                ));
                // The tree was read before the default branch was known.
                if reload && hub.get_tab() == "code" {
                    load_tree(&c, "");
                }
            }
        },
    );
}

/// What the Code tab shows of a directory: entries (with their last commit when read locally),
/// the README, and the branch's last commit and commit count.
struct TreeData {
    entries: Vec<(forge::Entry, Option<local::Last>)>,
    readme: Option<(String, String)>,
    latest: Option<local::Last>,
    count: Option<u64>,
}

/// Entries whose last commit is looked up locally (one `git log` each).
const LAST_PER_ENTRY: usize = 80;

fn read_tree_local(bare: &Path, branch: &str, path: &str) -> anyhow::Result<TreeData> {
    let rev = local::resolve(bare, branch)?;
    let entries = local::tree(bare, &rev, path)?;
    let readme = if path.is_empty() {
        entries
            .iter()
            .find(|e| e.kind == "file" && e.name.to_lowercase().starts_with("readme"))
            .and_then(|e| Some((e.name.clone(), local::file(bare, &rev, &e.path).ok()?)))
    } else {
        None
    };
    let entries = entries
        .into_iter()
        .enumerate()
        .map(|(i, e)| {
            let last = (i < LAST_PER_ENTRY)
                .then(|| local::last(bare, &rev, &e.path))
                .flatten();
            (e, last)
        })
        .collect();
    Ok(TreeData {
        entries,
        readme,
        latest: local::last(bare, &rev, path),
        count: local::count(bare, &rev),
    })
}

fn read_tree_forge(cfg: &Config, t: &Target, rev: &str, path: &str) -> anyhow::Result<TreeData> {
    let c = conn(cfg, &t.pid)?;
    let entries = c.client.tree(&t.owner, &t.name, rev, path)?;
    let readme = if path.is_empty() {
        match entries
            .iter()
            .find(|e| e.kind == "file" && e.name.to_lowercase().starts_with("readme"))
        {
            Some(e) => Some((
                e.name.clone(),
                c.client.file(&t.owner, &t.name, rev, &e.path)?,
            )),
            None => None,
        }
    } else {
        None
    };
    let latest = c
        .client
        .commits(&t.owner, &t.name, rev)
        .ok()
        .and_then(|v| v.into_iter().next())
        .map(|c| local::Last {
            sha: c.sha,
            author: c.author,
            date: c.date,
            title: c.title,
        });
    Ok(TreeData {
        entries: entries.into_iter().map(|e| (e, None)).collect(),
        readme,
        latest,
        count: None,
    })
}

fn load_tree(ctx: &Ctx, path: &str) {
    let (Some(ui), Some(t)) = (ctx.weak.upgrade(), target()) else {
        return;
    };
    let rev = branch(&ui);
    let path = path.to_string();
    let hub = ui.global::<Hub>();
    hub.set_code_path(path.clone().into());
    hub.set_file_name("".into());
    let epoch_id = bump();
    bg(
        &ctx.weak,
        epoch_id,
        move |cfg| {
            // The local clone first: instant and offline; the forge when it is not here or
            // does not have the branch.
            if let Some(bare) = t.bare()
                && let Ok(d) = read_tree_local(&bare, &rev, &path)
            {
                return Ok(d);
            }
            read_tree_forge(cfg, &t, &rev, &path)
        },
        |ui, r| {
            let hub = ui.global::<Hub>();
            match r {
                Ok(d) => {
                    hub.set_error("".into());
                    hub.set_entries(model(
                        d.entries
                            .into_iter()
                            .map(|(e, last)| EntryRow {
                                name: e.name.into(),
                                path: e.path.into(),
                                kind: e.kind.into(),
                                size: size_text(e.size).into(),
                                msg: last
                                    .as_ref()
                                    .map(|l| l.title.clone())
                                    .unwrap_or_default()
                                    .into(),
                                age: last
                                    .as_ref()
                                    .map(|l| ago(&l.date))
                                    .unwrap_or_default()
                                    .into(),
                            })
                            .collect(),
                    ));
                    match d.readme {
                        Some((n, text)) => {
                            hub.set_readme_name(n.into());
                            hub.set_readme(md_model(&text));
                        }
                        None => {
                            hub.set_readme_name("".into());
                            hub.set_readme(model(vec![]));
                        }
                    }
                    hub.set_latest(
                        d.latest
                            .map(|l| last_commit(&l.sha, &l.author, &l.title, &l.date))
                            .unwrap_or_default(),
                    );
                    hub.set_commit_count(d.count.map(|n| n as i32).unwrap_or(-1));
                }
                Err(e) => {
                    hub.set_entries(model(vec![]));
                    hub.set_readme(model(vec![]));
                    hub.set_error(err_text(&e));
                }
            }
        },
    );
}

fn open_file(ctx: &Ctx, path: &str) {
    let (Some(ui), Some(t)) = (ctx.weak.upgrade(), target()) else {
        return;
    };
    let rev = branch(&ui);
    let path = path.to_string();
    let epoch_id = bump();
    bg(
        &ctx.weak,
        epoch_id,
        move |cfg| {
            if let Some(bare) = t.bare()
                && let Ok(text) =
                    local::resolve(&bare, &rev).and_then(|r| local::file(&bare, &r, &path))
            {
                return Ok((path, text));
            }
            let c = conn(cfg, &t.pid)?;
            let text = c.client.file(&t.owner, &t.name, &rev, &path)?;
            Ok((path, text))
        },
        |ui, r| {
            let hub = ui.global::<Hub>();
            match r {
                Ok((path, text)) => {
                    hub.set_file_name(path.into());
                    hub.set_file_lines(text_lines(&text, true));
                }
                Err(e) => hub.set_error(err_text(&e)),
            }
        },
    );
}

fn load_tab(ctx: &Ctx, tab: &str) {
    match tab {
        "code" => load_tree(ctx, ""),
        "commits" => load_commits(ctx),
        "pulls" => load_pulls(ctx),
        "issues" => load_issues(ctx),
        "actions" => load_runs(ctx),
        "local" => load_local(ctx),
        _ => {}
    }
}

fn branch(ui: &MainWindow) -> String {
    let b = ui.global::<Hub>().get_branch().to_string();
    if b.is_empty() {
        target()
            .map(|t| t.default_branch)
            .unwrap_or_else(|| "main".into())
    } else {
        b
    }
}

fn commit_rows(v: Vec<forge::Commit>) -> ModelRc<CommitRow> {
    model(
        v.into_iter()
            .map(|c| CommitRow {
                short: c.sha.chars().take(8).collect::<String>().into(),
                sha: c.sha.into(),
                title: c.title.into(),
                author: c.author.into(),
                date: ago(&c.date).into(),
            })
            .collect(),
    )
}

fn load_commits(ctx: &Ctx) {
    let (Some(ui), Some(t)) = (ctx.weak.upgrade(), target()) else {
        return;
    };
    let rev = branch(&ui);
    let epoch_id = bump();
    bg(
        &ctx.weak,
        epoch_id,
        move |cfg| Ok(conn(cfg, &t.pid)?.client.commits(&t.owner, &t.name, &rev)?),
        |ui, r| {
            let hub = ui.global::<Hub>();
            match r {
                Ok(v) => {
                    hub.set_error("".into());
                    hub.set_commits(commit_rows(v));
                }
                Err(e) => hub.set_error(err_text(&e)),
            }
        },
    );
}

fn open_commit(ctx: &Ctx, sha: &str) {
    let (Some(ui), Some(t)) = (ctx.weak.upgrade(), target()) else {
        return;
    };
    let hub = ui.global::<Hub>();
    let row = hub.get_commits().iter().find(|c| c.sha.as_str() == sha);
    let Some(row) = row else { return };
    hub.set_commit(row.clone());
    hub.set_commit_open(true);
    hub.set_commit_files(model(vec![]));
    hub.set_commit_msg(md_model(&row.title));
    let sha = sha.to_string();
    let epoch_id = bump();
    bg(
        &ctx.weak,
        epoch_id,
        move |cfg| {
            let c = conn(cfg, &t.pid)?;
            let msg = c
                .client
                .commits(&t.owner, &t.name, &sha)
                .ok()
                .and_then(|v| v.into_iter().next())
                .map(|c| c.message)
                .unwrap_or_default();
            Ok((msg, c.client.commit_diff(&t.owner, &t.name, &sha)?))
        },
        |ui, r| {
            let hub = ui.global::<Hub>();
            match r {
                Ok((msg, files)) => {
                    if !msg.is_empty() {
                        // Commit messages are plain text: keep their lines.
                        hub.set_commit_msg(model(
                            msg.lines()
                                .map(|l| MdLine {
                                    kind: "p".into(),
                                    text: l.into(),
                                })
                                .collect(),
                        ));
                    }
                    hub.set_commit_files(files_model(&files));
                }
                Err(e) => hub.set_error(err_text(&e)),
            }
        },
    );
}

fn plural(n: u64, word: &str) -> String {
    format!("{n} {word}{}", if n == 1 { "" } else { "s" })
}

fn pull_row(p: &forge::Pull) -> ItemRow {
    let mut meta = format!("{} → {}", p.head, p.base);
    if p.comments > 0 {
        meta.push_str(&format!(" · {}", plural(p.comments, "comment")));
    }
    ItemRow {
        number: p.number as i32,
        title: p.title.clone().into(),
        author: p.author.clone().into(),
        state: p.state.clone().into(),
        draft: p.draft,
        updated: ago(&p.updated_at).into(),
        meta: meta.into(),
        url: p.url.clone().into(),
    }
}

fn issue_row(i: &forge::Issue) -> ItemRow {
    let mut meta = Vec::new();
    if !i.labels.is_empty() {
        meta.push(i.labels.join(", "));
    }
    if !i.assignees.is_empty() {
        meta.push(format!("assigned to {}", i.assignees.join(", ")));
    }
    if i.comments > 0 {
        meta.push(plural(i.comments, "comment"));
    }
    ItemRow {
        number: i.number as i32,
        title: i.title.clone().into(),
        author: i.author.clone().into(),
        state: i.state.clone().into(),
        draft: false,
        updated: ago(&i.updated_at).into(),
        meta: meta.join(" · ").into(),
        url: i.url.clone().into(),
    }
}

fn load_pulls(ctx: &Ctx) {
    let (Some(ui), Some(t)) = (ctx.weak.upgrade(), target()) else {
        return;
    };
    let state = ui.global::<Hub>().get_pr_state().to_string();
    let epoch_id = bump();
    bg(
        &ctx.weak,
        epoch_id,
        move |cfg| Ok(conn(cfg, &t.pid)?.client.pulls(&t.owner, &t.name, &state)?),
        |ui, r| {
            let hub = ui.global::<Hub>();
            match r {
                Ok(v) => {
                    hub.set_error("".into());
                    hub.set_pulls(model(v.iter().map(pull_row).collect()));
                }
                Err(e) => hub.set_error(err_text(&e)),
            }
        },
    );
}

fn posts(mut v: Vec<forge::Comment>) -> ModelRc<Post> {
    v.sort_by(|a, b| a.created_at.cmp(&b.created_at));
    model(
        v.into_iter()
            .filter(|c| !c.body.trim().is_empty() || !c.review.is_empty())
            .map(|c| Post {
                initial: initial(&c.author),
                author: c.author.into(),
                date: ago(&c.created_at).into(),
                review: c.review.into(),
                lines: md_model(&c.body),
            })
            .collect(),
    )
}

/// What a pull request page shows, as read from the forge: the conversation (detail, comments
/// and reviews) and the rest (commits, files, checks; `None` where the forge refused).
#[derive(Clone, Default)]
struct PrData {
    talk: Option<(forge::Pull, Vec<forge::Comment>)>,
    rest: Option<PrRest>,
}

type PrRest = (
    Option<Vec<forge::Commit>>,
    Option<Vec<FileDiff>>,
    Option<Vec<forge::Check>>,
);

/// Pages read recently, keyed by [`page_key`]: reopening one shows it at once while it is read
/// again.
#[derive(Default)]
struct PageCache {
    pulls: HashMap<String, PrData>,
    issues: HashMap<String, (forge::Issue, Vec<forge::Comment>)>,
}

thread_local! {
    static PAGES: RefCell<PageCache> = RefCell::new(PageCache::default());
}

fn page_key(t: &Target, n: u64) -> String {
    format!("{}|{}|{}|{n}", t.pid, t.owner, t.name)
}

/// Header, description, conversation and merge box of pull request `p`.
fn show_pr_talk(ui: &MainWindow, p: &forge::Pull, talk: &[forge::Comment]) {
    let hub = ui.global::<Hub>();
    let mut info = hub.get_pr_info();
    info.base = p.base.clone().into();
    info.head = p.head.clone().into();
    info.draft = p.draft;
    info.comments = talk.len() as i32;
    info.created = ago(&p.created_at).into();
    info.initial = initial(&p.author);
    hub.set_pr_info(info);
    HS.with(|h| h.borrow_mut().pr_head_sha = p.head_sha.clone());
    hub.set_pr_branches(format!("{} into {}", p.head, p.base).into());
    show_mergeable(ui, p);
    hub.set_pr_body(md_model(&p.body));
    hub.set_pr_posts(posts(talk.to_vec()));
}

/// The header row and the merge box's conflict line of pull request `p`: the only parts a
/// mergeability poll changes, so the conversation is not rebuilt (nor scrolled) every time.
fn show_mergeable(ui: &MainWindow, p: &forge::Pull) {
    let hub = ui.global::<Hub>();
    let mut info = hub.get_pr_info();
    info.mergeable = match p.mergeable {
        Some(true) => "yes",
        Some(false) => "no",
        None => "unknown",
    }
    .into();
    hub.set_pr_info(info);
    let mut row = pull_row(p);
    row.meta = match p.mergeable {
        Some(true) => "The forge reports no conflicts with the base branch.",
        Some(false) => {
            "The forge reports conflicts (or a failing requirement): merging may be refused."
        }
        None => "The forge has not computed whether this can be merged yet.",
    }
    .into();
    hub.set_pr(row);
}

/// Seconds between the reads of a pull request whose mergeability the forge is still computing
/// (GitHub answers `null` at first and works it out in the background).
const MERGE_POLL: [u64; 6] = [2, 3, 5, 8, 13, 20];

fn mergeable_pending(p: &forge::Pull) -> bool {
    p.state == "open" && p.mergeable.is_none()
}

/// Reads pull request `n` again after `delay` seconds while the forge has not computed whether
/// it can be merged, `attempt` counting the reads so far; stops once it knows, once the page
/// changed (`epoch_id`), or after [`MERGE_POLL`] runs out.
fn poll_mergeable(ctx: &Ctx, n: u64, epoch_id: u64, attempt: usize, delay: u64) {
    let Some(ui) = ctx.weak.upgrade() else { return };
    let hub = ui.global::<Hub>();
    if attempt >= MERGE_POLL.len() {
        hub.set_merge_polling(false);
        return;
    }
    hub.set_merge_polling(true);
    let c = ctx.clone();
    slint::Timer::single_shot(Duration::from_secs(delay), move || {
        let still_here = current() == epoch_id
            && HS.with(|h| h.borrow().pr == n)
            && c.weak.upgrade().is_some_and(|ui| {
                let hub = ui.global::<Hub>();
                hub.get_tab() == "pulls" && hub.get_pr_open()
            });
        let Some(t) = target().filter(|_| still_here) else {
            if let Some(ui) = c.weak.upgrade() {
                ui.global::<Hub>().set_merge_polling(false);
            }
            return;
        };
        let key = page_key(&t, n);
        let c2 = c.clone();
        bg(
            &c.weak,
            epoch_id,
            move |cfg| {
                Ok(conn(cfg, &t.pid)?
                    .client
                    .pull_detail(&t.owner, &t.name, n)?)
            },
            move |ui, r| match r {
                Ok(p) => {
                    show_mergeable(ui, &p);
                    let pending = mergeable_pending(&p);
                    PAGES.with(|c| {
                        if let Some((cp, _)) = c
                            .borrow_mut()
                            .pulls
                            .get_mut(&key)
                            .and_then(|d| d.talk.as_mut())
                        {
                            *cp = p;
                        }
                    });
                    if pending {
                        let next = attempt + 1;
                        poll_mergeable(
                            &c2,
                            n,
                            epoch_id,
                            next,
                            MERGE_POLL.get(next).copied().unwrap_or(0),
                        );
                    } else {
                        ui.global::<Hub>().set_merge_polling(false);
                    }
                }
                Err(_) => ui.global::<Hub>().set_merge_polling(false),
            },
        );
    });
}

/// Counts in the header and the tabs, and the Commits, Checks and Files tabs.
fn show_pr_rest(ui: &MainWindow, (commits, files, checks): &PrRest) {
    let hub = ui.global::<Hub>();
    let checks = checks.clone().unwrap_or_default();
    let state = |s: &str| checks.iter().filter(|c| c.state == s).count() as i32;
    let failed = checks
        .iter()
        .filter(|c| matches!(c.state.as_str(), "failure" | "error" | "cancelled"))
        .count() as i32;
    let ok = state("success") + state("neutral") + state("skipped");
    let files = files.clone().unwrap_or_default();
    let mut info = hub.get_pr_info();
    info.commits = commits.as_ref().map(|v| v.len() as i32).unwrap_or(-1);
    info.files = files.len() as i32;
    info.additions = files.iter().map(|f| f.additions as i32).sum();
    info.deletions = files.iter().map(|f| f.deletions as i32).sum();
    info.checks = checks.len() as i32;
    info.checks_ok = ok;
    info.checks_failed = failed;
    info.checks_pending = checks.len() as i32 - ok - failed;
    hub.set_pr_info(info);
    hub.set_pr_files(files_model(&files));
    if let Some(v) = commits {
        hub.set_pr_commits(commit_rows(v.clone()));
    }
    hub.set_pr_checks(model(
        checks
            .iter()
            .map(|c| CheckRow {
                name: c.name.clone().into(),
                state: c.state.clone().into(),
            })
            .collect(),
    ));
}

/// What is already on screen about pull request (or issue) `n` of `t`: its row in the open list
/// or in the inbox. Only the number when neither has it.
fn known_row(ui: &MainWindow, t: &Target, n: u64, pull: bool) -> ItemRow {
    let hub = ui.global::<Hub>();
    let list = if pull {
        hub.get_pulls()
    } else {
        hub.get_issues()
    };
    if let Some(r) = list.iter().find(|r| r.number as u64 == n) {
        return r;
    }
    let from_inbox = HS.with(|h| {
        h.borrow()
            .inbox
            .iter()
            .find(|(i, pid, _)| {
                i.number == n
                    && i.is_pull == pull
                    && *pid == t.pid
                    && i.owner.eq_ignore_ascii_case(&t.owner)
                    && i.repo.eq_ignore_ascii_case(&t.name)
            })
            .map(|(i, _, _)| ItemRow {
                number: n as i32,
                title: i.title.clone().into(),
                author: i.author.clone().into(),
                state: "open".into(),
                draft: i.draft,
                updated: ago(&i.updated_at).into(),
                url: i.url.clone().into(),
                ..Default::default()
            })
    });
    from_inbox.unwrap_or(ItemRow {
        number: n as i32,
        state: "open".into(),
        ..Default::default()
    })
}

fn open_pr(ctx: &Ctx, n: u64) {
    let (Some(ui), Some(t)) = (ctx.weak.upgrade(), target()) else {
        return;
    };
    let hub = ui.global::<Hub>();
    hub.set_tab("pulls".into());
    hub.set_pr_open(true);
    hub.set_new_pr_form(false);
    hub.set_pr_tab("conversation".into());
    hub.set_merge_confirm(false);
    hub.set_merge_polling(false);
    if HS.with(|h| h.borrow().pr) != n {
        hub.set_comment_draft("".into());
    }
    hub.set_action_out(Out {
        text: "".into(),
        ok: true,
    });
    HS.with(|h| h.borrow_mut().pr = n);
    let key = page_key(&t, n);
    // A page read before shows at once; the forge is asked again either way.
    let cached = PAGES.with(|c| c.borrow().pulls.get(&key).cloned());
    match &cached {
        Some(PrData { talk, rest }) => {
            if let Some((p, talk)) = talk {
                show_pr_talk(&ui, p, talk);
            }
            if let Some(rest) = rest {
                show_pr_rest(&ui, rest);
            }
        }
        None => {
            hub.set_pr_files(model(vec![]));
            hub.set_pr_commits(model(vec![]));
            hub.set_pr_checks(model(vec![]));
            hub.set_pr_posts(model(vec![]));
            hub.set_pr_body(model(vec![]));
            // What the clicked row already says, so the header never shows another pull request.
            let row = known_row(&ui, &t, n, true);
            hub.set_pr_info(PrInfo {
                commits: -1,
                comments: -1,
                checks: -1,
                files: -1,
                mergeable: "unknown".into(),
                initial: if row.author.is_empty() {
                    "".into()
                } else {
                    initial(&row.author)
                },
                ..Default::default()
            });
            hub.set_pr(row);
        }
    }
    hub.set_pr_loading(cached.as_ref().is_none_or(|c| c.talk.is_none()));
    hub.set_pr_rest_loading(cached.as_ref().is_none_or(|c| c.rest.is_none()));
    fetch_pr(ctx, t, n);
}

/// Reads pull request `n` of `t` from the forge and shows it, over whatever is on screen (a
/// cached page, a skeleton, or an optimistic edit after a write). Keeps polling the mergeability
/// while the forge has not computed it.
fn fetch_pr(ctx: &Ctx, t: Target, n: u64) {
    let key = page_key(&t, n);
    let epoch_id = bump();
    // The checks need the head commit, which comes with the detail.
    let (sha_tx, sha_rx) = std::sync::mpsc::channel::<String>();
    // Conversation: the detail, comments and reviews, read side by side.
    let (t1, k1, c1) = (t.clone(), key.clone(), ctx.clone());
    bg(
        &ctx.weak,
        epoch_id,
        move |cfg| {
            let c = conn(cfg, &t1.pid)?;
            let (o, r) = (&t1.owner, &t1.name);
            std::thread::scope(|sc| {
                let comments = sc.spawn(|| c.client.comments(o, r, n));
                let reviews = sc.spawn(|| c.client.reviews(o, r, n));
                let p = c.client.pull_detail(o, r, n);
                let _ = sha_tx.send(p.as_ref().map(|p| p.head_sha.clone()).unwrap_or_default());
                let p = p?;
                let mut talk = comments
                    .join()
                    .map_err(|_| anyhow::anyhow!("reading the comments failed"))??;
                talk.extend(reviews.join().ok().and_then(|r| r.ok()).unwrap_or_default());
                Ok((p, talk))
            })
        },
        move |ui, r| match r {
            Ok((p, talk)) => {
                ui.global::<Hub>().set_pr_loading(false);
                show_pr_talk(ui, &p, &talk);
                if mergeable_pending(&p) {
                    poll_mergeable(&c1, n, epoch_id, 0, MERGE_POLL[0]);
                }
                PAGES.with(|c| c.borrow_mut().pulls.entry(k1).or_default().talk = Some((p, talk)));
            }
            Err(e) => {
                let hub = ui.global::<Hub>();
                hub.set_pr_loading(false);
                hub.set_error(err_text(&e));
            }
        },
    );
    // Everything the header counts and the other tabs list, so they open without waiting.
    bg(
        &ctx.weak,
        epoch_id,
        move |cfg| {
            let c = conn(cfg, &t.pid)?;
            let (o, r) = (&t.owner, &t.name);
            Ok(std::thread::scope(|sc| {
                let commits = sc.spawn(|| c.client.pull_commits(o, r, n).ok());
                let files = sc.spawn(|| c.client.pull_files(o, r, n).ok());
                let checks = match sha_rx.recv() {
                    Ok(sha) if !sha.is_empty() => c.client.checks(o, r, &sha).ok(),
                    _ => None,
                };
                (
                    commits.join().ok().flatten(),
                    files.join().ok().flatten(),
                    checks,
                )
            }))
        },
        move |ui, r| {
            ui.global::<Hub>().set_pr_rest_loading(false);
            if let Ok(rest) = r {
                show_pr_rest(ui, &rest);
                PAGES.with(|c| c.borrow_mut().pulls.entry(key).or_default().rest = Some(rest));
            }
        },
    );
}

fn load_pr_tab(ctx: &Ctx, tab: &str) {
    let Some(t) = target() else { return };
    let (n, sha) = HS.with(|h| {
        let h = h.borrow();
        (h.pr, h.pr_head_sha.clone())
    });
    let tab = tab.to_string();
    let epoch_id = current();
    match tab.as_str() {
        "files" => bg(
            &ctx.weak,
            epoch_id,
            move |cfg| Ok(conn(cfg, &t.pid)?.client.pull_files(&t.owner, &t.name, n)?),
            |ui, r| match r {
                Ok(f) => ui.global::<Hub>().set_pr_files(files_model(&f)),
                Err(e) => ui.global::<Hub>().set_error(err_text(&e)),
            },
        ),
        "commits" => bg(
            &ctx.weak,
            epoch_id,
            move |cfg| {
                Ok(conn(cfg, &t.pid)?
                    .client
                    .pull_commits(&t.owner, &t.name, n)?)
            },
            |ui, r| match r {
                Ok(v) => ui.global::<Hub>().set_pr_commits(commit_rows(v)),
                Err(e) => ui.global::<Hub>().set_error(err_text(&e)),
            },
        ),
        "checks" => bg(
            &ctx.weak,
            epoch_id,
            move |cfg| Ok(conn(cfg, &t.pid)?.client.checks(&t.owner, &t.name, &sha)?),
            |ui, r| match r {
                Ok(v) => ui.global::<Hub>().set_pr_checks(model(
                    v.into_iter()
                        .map(|c| CheckRow {
                            name: c.name.into(),
                            state: c.state.into(),
                        })
                        .collect(),
                )),
                Err(e) => ui.global::<Hub>().set_error(err_text(&e)),
            },
        ),
        _ => {}
    }
}

fn load_issues(ctx: &Ctx) {
    let (Some(ui), Some(t)) = (ctx.weak.upgrade(), target()) else {
        return;
    };
    let state = ui.global::<Hub>().get_issue_state().to_string();
    let epoch_id = bump();
    bg(
        &ctx.weak,
        epoch_id,
        move |cfg| {
            Ok(conn(cfg, &t.pid)?
                .client
                .issues(&t.owner, &t.name, &state)?)
        },
        |ui, r| {
            let hub = ui.global::<Hub>();
            match r {
                Ok(v) => {
                    hub.set_error("".into());
                    hub.set_issues(model(v.iter().map(issue_row).collect()));
                }
                Err(e) => hub.set_error(err_text(&e)),
            }
        },
    );
}

fn show_issue(ui: &MainWindow, i: &forge::Issue, talk: &[forge::Comment]) {
    let hub = ui.global::<Hub>();
    hub.set_issue_initial(initial(&i.author));
    hub.set_issue_created(ago(&i.created_at).into());
    hub.set_issue(issue_row(i));
    hub.set_issue_body(md_model(&i.body));
    hub.set_issue_posts(posts(talk.to_vec()));
}

fn open_issue(ctx: &Ctx, n: u64) {
    let (Some(ui), Some(t)) = (ctx.weak.upgrade(), target()) else {
        return;
    };
    let hub = ui.global::<Hub>();
    hub.set_tab("issues".into());
    hub.set_issue_open(true);
    hub.set_new_issue_form(false);
    hub.set_action_out(Out {
        text: "".into(),
        ok: true,
    });
    if HS.with(|h| h.borrow().issue) != n {
        hub.set_comment_draft("".into());
    }
    HS.with(|h| h.borrow_mut().issue = n);
    let key = page_key(&t, n);
    match PAGES.with(|c| c.borrow().issues.get(&key).cloned()) {
        Some((i, talk)) => {
            hub.set_issue_loading(false);
            show_issue(&ui, &i, &talk);
        }
        None => {
            hub.set_issue_loading(true);
            hub.set_issue_posts(model(vec![]));
            hub.set_issue_body(model(vec![]));
            hub.set_issue_created("".into());
            let row = known_row(&ui, &t, n, false);
            hub.set_issue_initial(if row.author.is_empty() {
                "".into()
            } else {
                initial(&row.author)
            });
            hub.set_issue(row);
        }
    }
    fetch_issue(ctx, t, n);
}

/// Reads issue `n` of `t` from the forge and shows it over whatever is on screen.
fn fetch_issue(ctx: &Ctx, t: Target, n: u64) {
    let key = page_key(&t, n);
    let epoch_id = bump();
    bg(
        &ctx.weak,
        epoch_id,
        move |cfg| {
            let c = conn(cfg, &t.pid)?;
            let (o, r) = (&t.owner, &t.name);
            std::thread::scope(|sc| {
                let talk = sc.spawn(|| c.client.comments(o, r, n));
                let i = c.client.issue_detail(o, r, n)?;
                let talk = talk
                    .join()
                    .map_err(|_| anyhow::anyhow!("reading the comments failed"))??;
                Ok((i, talk))
            })
        },
        move |ui, r| match r {
            Ok((i, talk)) => {
                ui.global::<Hub>().set_issue_loading(false);
                show_issue(ui, &i, &talk);
                PAGES.with(|c| c.borrow_mut().issues.insert(key, (i, talk)));
            }
            Err(e) => {
                let hub = ui.global::<Hub>();
                hub.set_issue_loading(false);
                hub.set_error(err_text(&e));
            }
        },
    );
}

fn run_state(status: &str, conclusion: &str) -> String {
    if status == "completed"
        || (!conclusion.is_empty() && status != "in_progress" && status != "queued")
    {
        if conclusion.is_empty() {
            status.to_string()
        } else {
            conclusion.to_string()
        }
    } else if status.is_empty() {
        "pending".into()
    } else {
        status.to_string()
    }
}

fn load_runs(ctx: &Ctx) {
    let Some(t) = target() else { return };
    let epoch_id = bump();
    bg(
        &ctx.weak,
        epoch_id,
        move |cfg| Ok(conn(cfg, &t.pid)?.client.runs(&t.owner, &t.name)?),
        |ui, r| {
            let hub = ui.global::<Hub>();
            match r {
                Ok(v) => {
                    hub.set_error("".into());
                    hub.set_runs(model(
                        v.into_iter()
                            .map(|r| RunRow {
                                id: r.id.to_string().into(),
                                state: run_state(&r.status, &r.conclusion).into(),
                                name: r.name.into(),
                                title: r.title.into(),
                                branch: r.branch.into(),
                                event: r.event.into(),
                                created: ago(&r.created_at).into(),
                                url: r.url.into(),
                            })
                            .collect(),
                    ));
                }
                Err(e) => {
                    hub.set_runs(model(vec![]));
                    hub.set_error(err_text(&e));
                }
            }
        },
    );
}

fn open_run(ctx: &Ctx, id: &str) {
    let (Some(ui), Some(t)) = (ctx.weak.upgrade(), target()) else {
        return;
    };
    let hub = ui.global::<Hub>();
    let Some(row) = hub.get_runs().iter().find(|r| r.id.as_str() == id) else {
        return;
    };
    let Ok(n) = id.parse::<u64>() else { return };
    hub.set_run(row);
    hub.set_run_open(true);
    hub.set_jobs(model(vec![]));
    hub.set_job_name("".into());
    hub.set_job_log(model(vec![]));
    HS.with(|h| h.borrow_mut().run = n);
    let epoch_id = bump();
    bg(
        &ctx.weak,
        epoch_id,
        move |cfg| Ok(conn(cfg, &t.pid)?.client.jobs(&t.owner, &t.name, n)?),
        |ui, r| {
            let hub = ui.global::<Hub>();
            match r {
                Ok(v) => hub.set_jobs(model(
                    v.into_iter()
                        .map(|j| JobRow {
                            id: j.id.to_string().into(),
                            state: run_state(&j.status, &j.conclusion).into(),
                            name: j.name.into(),
                        })
                        .collect(),
                )),
                Err(e) => hub.set_error(err_text(&e)),
            }
        },
    );
}

fn open_job(ctx: &Ctx, id: &str, name: &str) {
    let (Some(ui), Some(t)) = (ctx.weak.upgrade(), target()) else {
        return;
    };
    let Ok(n) = id.parse::<u64>() else { return };
    let hub = ui.global::<Hub>();
    hub.set_job_name(name.into());
    hub.set_job_log(model(vec![DiffLine {
        kind: "note".into(),
        text: "Loading…".into(),
    }]));
    let epoch_id = current();
    bg(
        &ctx.weak,
        epoch_id,
        move |cfg| {
            Ok(conn(cfg, &t.pid)?
                .client
                .job_log(&t.owner, &t.name, n, LOG_BYTES)?)
        },
        |ui, r| {
            let hub = ui.global::<Hub>();
            match r {
                Ok(text) => hub.set_job_log(text_lines(&text, false)),
                Err(e) => hub.set_job_log(model(vec![DiffLine {
                    kind: "note".into(),
                    text: format!("Cannot load the log: {e:#}").into(),
                }])),
            }
        },
    );
}

// ---------- writes (pull requests, issues) ----------

/// What a write is expected to change, shown before the forge answers so a click has a visible
/// result at once. Rolled back if the write fails; the page is read again once it succeeds.
enum Guess {
    Nothing,
    /// A comment or review by the signed-in account (`review` empty for a plain comment).
    Post {
        body: String,
        review: &'static str,
    },
    /// The item's new state: `open`, `closed` or `merged`.
    State(&'static str),
    /// The pull request becomes a draft (`true`) or ready for review.
    Draft(bool),
}

/// The screen and the cached page as they were before a [`Guess`], to put back on failure.
struct Undo {
    key: String,
    pull: bool,
    row: ItemRow,
    posts: ModelRc<Post>,
    comments: i32,
    page: Option<PrData>,
    issue: Option<(forge::Issue, Vec<forge::Comment>)>,
    /// Pull request number and draft flag before a [`Guess::Draft`] (also on the list and Home).
    draft: Option<(u64, bool)>,
}

thread_local! {
    /// Guesses of the writes in flight, by write id (models cannot leave the UI thread).
    static UNDO: RefCell<HashMap<u64, Undo>> = RefCell::new(HashMap::new());
}

static WRITE_ID: AtomicU64 = AtomicU64::new(0);

/// Shows `guess` on item `n` of `t` (the one on screen) and in its cached page.
fn apply_guess(ui: &MainWindow, t: &Target, n: u64, pull: bool, guess: Guess) -> Option<Undo> {
    if matches!(guess, Guess::Nothing) {
        return None;
    }
    let hub = ui.global::<Hub>();
    let key = page_key(t, n);
    let undo = Undo {
        key: key.clone(),
        pull,
        row: if pull { hub.get_pr() } else { hub.get_issue() },
        posts: if pull {
            hub.get_pr_posts()
        } else {
            hub.get_issue_posts()
        },
        comments: hub.get_pr_info().comments,
        page: PAGES.with(|c| c.borrow().pulls.get(&key).cloned()),
        issue: PAGES.with(|c| c.borrow().issues.get(&key).cloned()),
        draft: matches!(guess, Guess::Draft(_)).then(|| (n, hub.get_pr_info().draft)),
    };
    match guess {
        Guess::Nothing => {}
        Guess::Post { body, review } => {
            let author = conns()
                .lock()
                .unwrap()
                .get(&t.pid)
                .map(|c| c.login.clone())
                .unwrap_or_default();
            let comment = forge::Comment {
                author,
                body,
                created_at: now_rfc3339(),
                review: review.into(),
            };
            let mut list: Vec<Post> = undo.posts.iter().collect();
            if let Some(p) = posts(vec![comment.clone()]).row_data(0) {
                list.push(p);
            }
            if pull {
                hub.set_pr_posts(model(list));
                let mut info = hub.get_pr_info();
                info.comments = info.comments.max(0) + 1;
                hub.set_pr_info(info);
            } else {
                hub.set_issue_posts(model(list));
            }
            PAGES.with(|c| {
                let mut c = c.borrow_mut();
                if pull {
                    if let Some((_, talk)) = c.pulls.get_mut(&key).and_then(|d| d.talk.as_mut()) {
                        talk.push(comment);
                    }
                } else if let Some((_, talk)) = c.issues.get_mut(&key) {
                    talk.push(comment);
                }
            });
        }
        Guess::State(state) => {
            let mut row = undo.row.clone();
            row.state = state.into();
            if pull {
                hub.set_pr(row);
            } else {
                hub.set_issue(row);
            }
            PAGES.with(|c| {
                let mut c = c.borrow_mut();
                if pull {
                    if let Some((p, _)) = c.pulls.get_mut(&key).and_then(|d| d.talk.as_mut()) {
                        p.state = state.into();
                    }
                } else if let Some((i, _)) = c.issues.get_mut(&key) {
                    i.state = state.into();
                }
            });
        }
        Guess::Draft(draft) => {
            show_draft(ui, n, draft);
            PAGES.with(|c| {
                if let Some((p, _)) = c
                    .borrow_mut()
                    .pulls
                    .get_mut(&key)
                    .and_then(|d| d.talk.as_mut())
                {
                    p.draft = draft;
                }
            });
        }
    }
    Some(undo)
}

/// Puts back what [`apply_guess`] changed.
fn undo_guess(ui: &MainWindow, u: Undo) {
    let hub = ui.global::<Hub>();
    if u.pull {
        hub.set_pr(u.row);
        hub.set_pr_posts(u.posts);
        let mut info = hub.get_pr_info();
        info.comments = u.comments;
        hub.set_pr_info(info);
    } else {
        hub.set_issue(u.row);
        hub.set_issue_posts(u.posts);
    }
    if let Some((n, draft)) = u.draft {
        show_draft(ui, n, draft);
    }
    PAGES.with(|c| {
        let mut c = c.borrow_mut();
        match u.page {
            Some(p) => c.pulls.insert(u.key.clone(), p),
            None => c.pulls.remove(&u.key),
        };
        match u.issue {
            Some(i) => c.issues.insert(u.key, i),
            None => c.issues.remove(&u.key),
        };
    });
}

/// Now as an RFC 3339 UTC timestamp (what the forges send), for optimistic comments.
fn now_rfc3339() -> String {
    let t = now();
    let (days, secs) = (t.div_euclid(86_400), t.rem_euclid(86_400));
    // Civil date from days since 1970-01-01 (Howard Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z",
        secs / 3600,
        secs / 60 % 60,
        secs % 60
    )
}

/// Runs a forge write. The button named `pending` shows its progress and every write button is
/// disabled until the forge answers; `guess` is shown at once. On success shows `ok_msg` and,
/// if the same item is still on screen, runs `after` on the UI thread; on failure the guess is
/// rolled back and the comment draft (if `draft`) restored.
fn write(
    ctx: &Ctx,
    pending: &'static str,
    ok_msg: &'static str,
    guess: Guess,
    work: impl FnOnce(&Config, &Target) -> anyhow::Result<()> + Send + 'static,
    after: impl FnOnce(&Ctx) + Send + 'static,
) {
    let (Some(ui), Some(t)) = (ctx.weak.upgrade(), target()) else {
        return;
    };
    let hub = ui.global::<Hub>();
    if !hub.get_pending().is_empty() {
        return;
    }
    hub.set_pending(pending.into());
    hub.set_action_out(Out {
        text: "".into(),
        ok: true,
    });
    let item = current_item(&ui);
    let draft = matches!(guess, Guess::Post { .. }).then(|| hub.get_comment_draft());
    if draft.is_some() {
        hub.set_comment_draft("".into());
    }
    let id = WRITE_ID.fetch_add(1, Ordering::SeqCst);
    if let Some(u) = item.and_then(|(n, pull)| apply_guess(&ui, &t, n, pull, guess)) {
        UNDO.with(|x| x.borrow_mut().insert(id, u));
    }
    let c2 = ctx.clone();
    let t2 = t.clone();
    // Checked against a counter that never moves: the button must come back, and the outcome
    // must be told, even if the user went elsewhere meanwhile.
    bg_on(
        &LIST_GEN,
        &ctx.weak,
        LIST_GEN.load(Ordering::SeqCst),
        move |cfg| work(cfg, &t2),
        move |ui, r| {
            let hub = ui.global::<Hub>();
            hub.set_pending("".into());
            let undo = UNDO.with(|x| x.borrow_mut().remove(&id));
            let same = target()
                .is_some_and(|x| x.pid == t.pid && x.owner == t.owner && x.name == t.name)
                && current_item(ui) == item;
            match r {
                Ok(()) => {
                    toast(ui, ok_msg, false);
                    if same {
                        hub.set_action_out(Out {
                            text: ok_msg.into(),
                            ok: true,
                        });
                        after(&c2);
                    }
                }
                Err(e) => {
                    if let Some(u) = undo {
                        undo_guess(ui, u);
                    }
                    let msg = format!("{e:#}");
                    if same {
                        if let Some(d) = draft.filter(|_| hub.get_comment_draft().is_empty()) {
                            hub.set_comment_draft(d);
                        }
                        hub.set_action_out(Out {
                            text: msg.clone().into(),
                            ok: false,
                        });
                    }
                    toast(ui, msg.lines().next().unwrap_or("failed"), true);
                }
            }
        },
    );
}

/// Keeps Home and the lists in step with a write on item `n` of the open repository: the inbox
/// is searched again on the next visit, and an item that was `closed` (merged or closed) leaves
/// the inbox and the open-items list at once instead of waiting for the next search.
fn after_write(ui: &MainWindow, n: u64, pull: bool, closed: bool) {
    let Some(t) = target() else { return };
    let key = item_key(&t.pid, &t.owner, &t.name, n, pull);
    HS.with(|h| {
        let mut h = h.borrow_mut();
        h.inbox_at = None;
        if closed {
            h.closed.insert(key, Instant::now());
            let closed = std::mem::take(&mut h.closed);
            h.inbox.retain(|(i, pid, _)| !hidden(&closed, i, pid));
            h.closed = closed;
        } else {
            // Reopened (or commented on): the search is right about it again.
            h.closed.remove(&key);
        }
    });
    if closed {
        let hub = ui.global::<Hub>();
        let keep = |rows: ModelRc<ItemRow>| -> ModelRc<ItemRow> {
            model(rows.iter().filter(|r| r.number as u64 != n).collect())
        };
        if pull && hub.get_pr_state() == "open" {
            hub.set_pulls(keep(hub.get_pulls()));
        }
        if !pull && hub.get_issue_state() == "open" {
            hub.set_issues(keep(hub.get_issues()));
        }
    }
    set_projects(ui);
}

/// Shows pull request `n` of the open repository as a draft or ready for review: its page (when
/// on screen), its row in the list and its inbox entry.
fn show_draft(ui: &MainWindow, n: u64, draft: bool) {
    let Some(t) = target() else { return };
    let hub = ui.global::<Hub>();
    if current_item(ui) == Some((n, true)) {
        let mut info = hub.get_pr_info();
        info.draft = draft;
        hub.set_pr_info(info);
        let mut pr = hub.get_pr();
        pr.draft = draft;
        hub.set_pr(pr);
    }
    let rows = hub.get_pulls();
    if rows
        .iter()
        .any(|r| r.number as u64 == n && r.draft != draft)
    {
        hub.set_pulls(model(
            rows.iter()
                .map(|mut r| {
                    if r.number as u64 == n {
                        r.draft = draft;
                    }
                    r
                })
                .collect(),
        ));
    }
    HS.with(|h| {
        for (i, pid, _) in h.borrow_mut().inbox.iter_mut() {
            if i.number == n
                && i.is_pull
                && *pid == t.pid
                && i.owner.eq_ignore_ascii_case(&t.owner)
                && i.repo.eq_ignore_ascii_case(&t.name)
            {
                i.draft = draft;
            }
        }
    });
}

/// The pull request or issue on screen: (number, is a pull request).
fn current_item(ui: &MainWindow) -> Option<(u64, bool)> {
    let hub = ui.global::<Hub>();
    HS.with(|h| {
        let h = h.borrow();
        if hub.get_tab() == "pulls" && hub.get_pr_open() {
            Some((h.pr, true))
        } else if hub.get_tab() == "issues" && hub.get_issue_open() {
            Some((h.issue, false))
        } else {
            None
        }
    })
}

/// Identifies a pull request or issue across providers.
fn item_key(pid: &str, owner: &str, repo: &str, n: u64, pull: bool) -> String {
    format!(
        "{pid}|{}|{}|{}{n}",
        owner.to_lowercase(),
        repo.to_lowercase(),
        if pull { "pull/" } else { "issue/" }
    )
}

/// Whether inbox item `i` of provider `pid` was closed from Grove a moment ago.
fn hidden(closed: &HashMap<String, Instant>, i: &forge::InboxItem, pid: &str) -> bool {
    closed
        .get(&item_key(pid, &i.owner, &i.repo, i.number, i.is_pull))
        .is_some_and(|t| t.elapsed() < CLOSED_HIDE)
}

/// [`after_write`] from a write's `after` callback.
fn written(ctx: &Ctx, n: u64, pull: bool, closed: bool) {
    if let Some(ui) = ctx.weak.upgrade() {
        after_write(&ui, n, pull, closed);
    }
}

/// Reads item `n` again after a write, keeping the screen (tab, scroll, optimistic edits) until
/// the forge's answer replaces it.
fn refresh_item(ctx: &Ctx, n: u64, pull: bool) {
    let Some(t) = target() else { return };
    if pull {
        fetch_pr(ctx, t, n);
    } else {
        fetch_issue(ctx, t, n);
    }
}

// ---------- local changes ----------

fn load_local(ctx: &Ctx) {
    let (Some(ui), Some(t)) = (ctx.weak.upgrade(), target()) else {
        return;
    };
    let Some(path) = t.path.clone() else {
        return;
    };
    let _ = &ui;
    let wanted = CURRENT_WT.with(|c| c.borrow().clone());
    let epoch_id = current();
    bg(
        &ctx.weak,
        epoch_id,
        move |_| {
            let wts = grove_core::inspect::worktrees(&path.join(".bare"))?;
            let list: Vec<(String, PathBuf)> = wts
                .into_iter()
                .map(|w| {
                    let b = w.branch.clone().unwrap_or_else(|| "(detached)".into());
                    (b, w.path)
                })
                .collect();
            let pick = list
                .iter()
                .find(|(b, _)| *b == wanted)
                .or_else(|| list.iter().find(|(b, _)| *b == t.default_branch))
                .or(list.first())
                .cloned();
            let changes = match &pick {
                Some((_, p)) => status(p)?,
                None => Vec::new(),
            };
            Ok((list, pick, changes))
        },
        |ui, r| {
            let hub = ui.global::<Hub>();
            match r {
                Ok((list, pick, changes)) => {
                    hub.set_local_wts(model(
                        list.iter()
                            .map(|(b, _)| SharedString::from(b.as_str()))
                            .collect(),
                    ));
                    if let Some((b, p)) = &pick {
                        CURRENT_WT.with(|c| *c.borrow_mut() = b.clone());
                        hub.set_local_wt(b.clone().into());
                        hub.set_local_note(format!("{}", p.display()).into());
                    }
                    set_changes(ui, changes.into_iter().map(|(s, p)| (s, p, true)).collect());
                    HS.with(|h| h.borrow_mut().wts = list);
                }
                Err(e) => hub.set_local_out(Out {
                    text: format!("{e:#}").into(),
                    ok: false,
                }),
            }
        },
    );
}

fn set_changes(ui: &MainWindow, v: Vec<(String, String, bool)>) {
    ui.global::<Hub>().set_changes(model(
        v.iter()
            .map(|(s, p, c)| ChangeRow {
                status: s.clone().into(),
                path: p.clone().into(),
                checked: *c,
            })
            .collect(),
    ));
    HS.with(|h| h.borrow_mut().changes = v);
}

/// `git status` of a worktree: (status code, path), untracked files included.
fn status(wt: &Path) -> anyhow::Result<Vec<(String, String)>> {
    let out = Git::new(wt).run(&["status", "--porcelain=v2", "--untracked-files=all"])?;
    let mut v = Vec::new();
    for l in out.lines() {
        if let Some(p) = l.strip_prefix("? ") {
            v.push(("??".to_string(), p.to_string()));
            continue;
        }
        let f: Vec<&str> = l.splitn(9, ' ').collect();
        match f.first() {
            Some(&"1") if f.len() == 9 => v.push((
                f[1].replace('.', "").chars().take(1).collect(),
                f[8].to_string(),
            )),
            Some(&"2") => {
                // `2 XY sub mH mI mW hH hI Xscore path\torig`
                let rest: Vec<&str> = l.splitn(10, ' ').collect();
                let path = rest.get(9).and_then(|x| x.split('\t').next()).unwrap_or("");
                v.push(("R".to_string(), path.to_string()));
            }
            Some(&"u") => {
                let rest: Vec<&str> = l.splitn(11, ' ').collect();
                v.push(("U".to_string(), rest.get(10).unwrap_or(&"").to_string()));
            }
            _ => {}
        }
    }
    Ok(v)
}

thread_local! {
    /// The worktree (branch) picked in the Local changes tab.
    static CURRENT_WT: RefCell<String> = const { RefCell::new(String::new()) };
}

/// The worktree the Local changes tab works on.
fn selected_wt() -> Option<(String, PathBuf)> {
    let want = CURRENT_WT.with(|c| c.borrow().clone());
    HS.with(|h| {
        let h = h.borrow();
        h.wts
            .iter()
            .find(|(b, _)| *b == want)
            .or(h.wts.first())
            .cloned()
    })
}

/// Git environment with the provider's credentials for pushes.
fn push_env(cfg: &Config, pid: &str) -> Vec<(String, String)> {
    workflow::connect(cfg, pid)
        .map(|f| f.git_env)
        .unwrap_or_else(|_| grove_core::git::noninteractive_env())
}

fn with_env(g: Git, env: &[(String, String)]) -> Git {
    env.iter().fold(g, |g, (k, v)| g.with_env(k, v))
}

fn local_job(
    ctx: &Ctx,
    work: impl FnOnce(&Config, &Target, &Path) -> anyhow::Result<String> + Send + 'static,
) {
    let (Some(t), Some((_, wt))) = (target(), selected_wt()) else {
        return;
    };
    let c2 = ctx.clone();
    bg(
        &ctx.weak,
        current(),
        move |cfg| work(cfg, &t, &wt),
        move |ui, r| {
            let hub = ui.global::<Hub>();
            match r {
                Ok(msg) => {
                    toast(ui, msg.lines().next().unwrap_or("done"), false);
                    hub.set_local_out(Out {
                        text: msg.into(),
                        ok: true,
                    });
                }
                Err(e) => hub.set_local_out(Out {
                    text: format!("{e:#}").into(),
                    ok: false,
                }),
            }
            load_local(&c2);
        },
    );
}

fn commit_changes(ctx: &Ctx, message: &str, push: bool) {
    let picked: Vec<(String, String)> = HS.with(|h| {
        h.borrow()
            .changes
            .iter()
            .filter(|(_, _, c)| *c)
            .map(|(s, p, _)| (s.clone(), p.clone()))
            .collect()
    });
    if picked.is_empty() {
        if let Some(ui) = ctx.weak.upgrade() {
            toast(&ui, "Select at least one file", true);
        }
        return;
    }
    let message = message.trim().to_string();
    local_job(ctx, move |cfg, t, wt| {
        let g = Git::new(wt);
        let untracked: Vec<&str> = picked
            .iter()
            .filter(|(s, _)| s == "??")
            .map(|(_, p)| p.as_str())
            .collect();
        if !untracked.is_empty() {
            let mut args = vec!["add", "--"];
            args.extend(untracked);
            g.run(&args)?;
        }
        // `commit -- paths` commits exactly these paths as they are in the worktree and leaves
        // whatever else is staged alone.
        let mut args = vec!["commit", "-q", "-m", message.as_str(), "--"];
        args.extend(picked.iter().map(|(_, p)| p.as_str()));
        g.run(&args)?;
        let head = g.run(&["log", "-1", "--format=%h %s"])?;
        let mut msg = format!("committed {head}");
        if push {
            let env = push_env(cfg, &t.pid);
            with_env(Git::new(wt), &env).run(&["push", "-q", "-u", "origin", "HEAD"])?;
            msg.push_str(" and pushed");
        }
        Ok(msg)
    });
}

fn push_local(ctx: &Ctx) {
    local_job(ctx, |cfg, t, wt| {
        let env = push_env(cfg, &t.pid);
        with_env(Git::new(wt), &env).run(&["push", "-q", "-u", "origin", "HEAD"])?;
        Ok("pushed".into())
    });
}

fn new_branch(ctx: &Ctx, name: &str) {
    let name = name.trim().to_string();
    local_job(ctx, move |cfg, t, wt| {
        let repo = t
            .path
            .clone()
            .ok_or_else(|| anyhow::anyhow!("not on this machine"))?;
        let bare = repo.join(".bare");
        Git::new(&bare)
            .run(&["check-ref-format", "--branch", &name])
            .map_err(|_| anyhow::anyhow!("{name:?} is not a valid branch name"))?;
        let taken: Vec<String> = std::fs::read_dir(&repo)?
            .filter_map(Result::ok)
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        let taken_ref: Vec<&str> = taken.iter().map(String::as_str).collect();
        let dir = repo.join(grove_core::layout::dir_name(&name, &taken_ref));
        let base = Git::new(wt).run(&["rev-parse", "HEAD"])?;
        Git::new(&bare).run(&[
            "worktree",
            "add",
            "-q",
            "-b",
            &name,
            &dir.to_string_lossy(),
            &base,
        ])?;
        let env = push_env(cfg, &t.pid);
        let pushed = with_env(Git::new(&dir), &env)
            .run(&["push", "-q", "-u", "origin", &name])
            .map(|_| " and pushed it")
            .unwrap_or(" (push it later: it is not on the forge yet)");
        CURRENT_WT.with(|c| *c.borrow_mut() = name.clone());
        Ok(format!(
            "created branch {name} in {}{pushed}",
            dir.display()
        ))
    });
}

// ---------- accounts ----------

fn refresh_accounts(ctx: &Ctx) {
    let epoch_id = current();
    conns().lock().unwrap().clear();
    bg(
        &ctx.weak,
        epoch_id,
        |cfg| {
            let mut rows = Vec::new();
            for (id, pc) in &cfg.providers {
                let kind = format!("{:?}", pc.kind).to_lowercase();
                let url = pc
                    .url
                    .clone()
                    .unwrap_or_else(|| "https://github.com".into());
                let r = (|| -> anyhow::Result<(forge::Account, String)> {
                    let c = conn(cfg, id)?;
                    Ok((c.client.account()?, c.source.clone()))
                })();
                rows.push(match r {
                    Ok((a, source)) => (
                        id.clone(),
                        kind,
                        url,
                        a.login,
                        a.name,
                        source,
                        a.orgs.join(", "),
                        String::new(),
                    ),
                    Err(e) => (
                        id.clone(),
                        kind,
                        url,
                        String::new(),
                        String::new(),
                        String::new(),
                        String::new(),
                        format!("{e:#}"),
                    ),
                });
            }
            Ok(rows)
        },
        |ui, r| {
            let hub = ui.global::<Hub>();
            match r {
                Ok(rows) => hub.set_accounts(model(
                    rows.into_iter()
                        .map(
                            |(id, kind, url, login, name, source, orgs, error)| AccountRow {
                                id: id.into(),
                                kind: kind.into(),
                                url: url.into(),
                                login: login.into(),
                                name: name.into(),
                                source: source.into(),
                                orgs: if orgs.is_empty() {
                                    "–".into()
                                } else {
                                    orgs.into()
                                },
                                error: error.lines().next().unwrap_or("").to_string().into(),
                            },
                        )
                        .collect(),
                )),
                Err(e) => hub.set_error(err_text(&e)),
            }
        },
    );
}

// ---------- wiring ----------

/// Opens a URL in the desktop's browser (`xdg-open`, detached).
fn open_url(u: &str) {
    if !(u.starts_with("https://") || u.starts_with("http://")) {
        return;
    }
    let _ = std::process::Command::new("xdg-open")
        .arg(u)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
}

/// Opens pull request or issue `n` of the open repository (`tab`: `pulls` or `issues`).
pub fn open_item(ctx: &Ctx, tab: &str, n: u64) {
    match tab {
        "pulls" => open_pr(ctx, n),
        "issues" => open_issue(ctx, n),
        _ => {}
    }
}

/// Called when the main window switches views.
pub fn on_view(ctx: &Ctx, view: &str) {
    match view {
        "home" => refresh(ctx, false, true),
        "projects" => refresh(ctx, false, false),
        "accounts" => refresh_accounts(ctx),
        _ => {}
    }
}

/// Namespaces for the combo box (with "All namespaces" first) and the sidebar.
pub fn set_namespaces(ui: &MainWindow, names: &[String]) {
    let mut v = vec![SharedString::from(ALL)];
    v.extend(names.iter().map(|n| SharedString::from(n.as_str())));
    ui.global::<Hub>().set_namespaces(model(v));
    ui.set_ns_names(model(
        names
            .iter()
            .map(|n| SharedString::from(n.as_str()))
            .collect(),
    ));
}

/// Drops cached connections and lists (after a config change or a login).
/// Takes the open repository off this machine with `grove forget` or `grove delete` (both move it
/// to the purged directory), then leaves its page.
fn local_removal(ctx: &Ctx, key: &str, cmd: &'static str, ok_msg: &'static str) {
    let Some(ui) = ctx.weak.upgrade() else { return };
    let Some((_, _, name, group)) = parse_key(key) else {
        return;
    };
    let name = dir_name(name);
    let hub = ui.global::<Hub>();
    if group.is_empty() {
        toast(&ui, "This repository belongs to no namespace", true);
        return;
    }
    if !hub.get_pending().is_empty() {
        return;
    }
    hub.set_pending(cmd.into());
    let c = ctx.clone();
    let args = vec![cmd.to_string(), format!("{group}/{name}")];
    crate::run_cli(ctx, &ui, None, args, String::new(), move |ui, ok, text| {
        ui.global::<Hub>().set_pending("".into());
        if ok {
            toast(ui, ok_msg, false);
            left_repo(&c);
        } else {
            toast(ui, &crate::cli_error(&text), true);
        }
    });
}

/// The directory name of the open repository's clone (it may differ from the forge name), else
/// `name`.
fn dir_name(name: String) -> String {
    target()
        .and_then(|t| t.path)
        .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
        .unwrap_or(name)
}

/// The open repository was deleted or removed: back to a fresh Projects list.
fn left_repo(ctx: &Ctx) {
    let Some(ui) = ctx.weak.upgrade() else { return };
    ui.global::<Hub>().set_delete_open(false);
    invalidate();
    HS.with(|h| h.borrow_mut().inbox_at = None);
    if ui.get_view() == "frepo" {
        ui.set_view("projects".into());
    }
    refresh(ctx, true, false);
}

pub fn invalidate() {
    conns().lock().unwrap().clear();
    HS.with(|h| h.borrow_mut().projects_at = None);
    PAGES.with(|c| *c.borrow_mut() = PageCache::default());
}

pub fn wire(ui: &MainWindow, ctx: &Ctx, config_path: Option<PathBuf>) {
    HS.with(|h| h.borrow_mut().config_path = config_path);
    let hub = ui.global::<Hub>();
    hub.set_projects_ns(ALL.into());

    let c = ctx.clone();
    hub.on_navigate(move |v| {
        if let Some(ui) = c.weak.upgrade() {
            ui.set_view(v.clone());
            on_view(&c, &v);
        }
    });
    let c = ctx.clone();
    hub.on_refresh_home(move || refresh(&c, true, true));
    let c = ctx.clone();
    hub.on_refresh_projects(move |force| refresh(&c, force, false));
    let w = ui.as_weak();
    hub.on_home_lists(move || {
        if let Some(ui) = w.upgrade() {
            set_projects(&ui);
        }
    });
    let c = ctx.clone();
    hub.on_open_ns(move |n| open_ns(&c, &n));
    let c = ctx.clone();
    hub.on_open_repo(move |k| open_repo(&c, &k, "code"));
    let c = ctx.clone();
    hub.on_open_inbox(move |k, n, pull| {
        open_repo(&c, &k, if pull { "pulls" } else { "issues" });
        if pull {
            open_pr(&c, n as u64);
        } else {
            open_issue(&c, n as u64);
        }
    });
    let c = ctx.clone();
    hub.on_clone_repo(move |k| {
        let Some(ui) = c.weak.upgrade() else { return };
        let Some((_, _, name, group)) = parse_key(&k) else {
            return;
        };
        if group.is_empty() {
            toast(&ui, "This repository belongs to no namespace", true);
            return;
        }
        let c2 = c.clone();
        crate::run_cli(
            &c,
            &ui,
            None,
            vec!["import".into(), group, name],
            String::new(),
            move |ui, ok, text| {
                let last = text.lines().last().unwrap_or("").to_string();
                toast(ui, if ok { "Cloned" } else { &last }, !ok);
                if ok {
                    invalidate();
                    refresh(&c2, true, false);
                    if ui.get_view() == "frepo" {
                        let key = ui.global::<Hub>().get_repo().key.to_string();
                        let tab = ui.global::<Hub>().get_tab().to_string();
                        let c3 = c2.clone();
                        // Re-open once the list knows the local path.
                        slint::Timer::single_shot(Duration::from_secs(3), move || {
                            open_repo(&c3, &key, &tab)
                        });
                    }
                }
            },
        );
    });
    hub.on_open_url(|u| open_url(&u));
    let c = ctx.clone();
    hub.on_open_local(move |p| {
        let Some(ui) = c.weak.upgrade() else { return };
        let launcher = ui.get_launchers().iter().next().map(|l| l.name.to_string());
        let mut args = vec!["open".to_string(), p.to_string()];
        if let Some(l) = launcher {
            args.extend(["--with".into(), l]);
        }
        crate::run_cli(&c, &ui, None, args, String::new(), |ui, ok, text| {
            toast(ui, text.lines().last().unwrap_or(""), !ok);
        });
    });
    let c = ctx.clone();
    hub.on_forget_repo(move |k| local_removal(&c, &k, "forget", "Removed from this machine"));
    let c = ctx.clone();
    hub.on_delete_local(move |k| local_removal(&c, &k, "delete", "Deleted from this machine"));
    let c = ctx.clone();
    hub.on_delete_remote(move |k| {
        let Some((_, _, name, group)) = parse_key(&k) else {
            return;
        };
        let local = target().is_some_and(|t| t.path.is_some());
        let name = dir_name(name);
        write(
            &c,
            "delete",
            "Repository deleted on the forge",
            Guess::Nothing,
            |cfg, t| Ok(conn(cfg, &t.pid)?.client.delete_repo(&t.owner, &t.name)?),
            move |c| {
                if !local || group.is_empty() {
                    return left_repo(c);
                }
                // Gone on the forge, so `grove delete` accepts it: the clone moves aside.
                let Some(ui) = c.weak.upgrade() else { return };
                let c2 = c.clone();
                ui.global::<Hub>().set_pending("delete".into());
                let args = vec!["delete".into(), format!("{group}/{name}")];
                crate::run_cli(c, &ui, None, args, String::new(), move |ui, ok, text| {
                    ui.global::<Hub>().set_pending("".into());
                    if !ok {
                        toast(
                            ui,
                            &format!(
                                "Deleted on the forge; the local copy stays: {}",
                                crate::cli_error(&text)
                            ),
                            true,
                        );
                    }
                    left_repo(&c2);
                });
            },
        );
    });
    let c = ctx.clone();
    hub.on_scan_remote(move || {
        let w = c.weak.clone();
        c.core.ipc_bg(serde_json::json!({"v": 1, "cmd": "scan"}), move |r| {
            if let Some(ui) = w.upgrade() {
                let ok = r["ok"] == true;
                toast(
                    &ui,
                    if ok {
                        "Looking for new repositories; new ones appear in Activity as they are cloned"
                    } else {
                        r["error"].as_str().unwrap_or("daemon not reachable")
                    },
                    !ok,
                );
            }
        });
    });
    let c = ctx.clone();
    hub.on_tab_changed(move |t| {
        bump();
        if let Some(ui) = c.weak.upgrade() {
            let hub = ui.global::<Hub>();
            hub.set_error("".into());
            hub.set_pr_open(false);
            hub.set_issue_open(false);
            hub.set_run_open(false);
            hub.set_commit_open(false);
        }
        load_tab(&c, &t);
    });
    let c = ctx.clone();
    hub.on_branch_changed(move |_| {
        if let Some(ui) = c.weak.upgrade() {
            let tab = ui.global::<Hub>().get_tab().to_string();
            load_tab(&c, &tab);
        }
    });
    let c = ctx.clone();
    hub.on_open_entry(move |p, kind| {
        if kind == "dir" {
            load_tree(&c, &p);
        } else {
            open_file(&c, &p);
        }
    });
    let c = ctx.clone();
    hub.on_code_up(move || {
        let Some(ui) = c.weak.upgrade() else { return };
        let hub = ui.global::<Hub>();
        if !hub.get_file_name().is_empty() {
            hub.set_file_name("".into());
            return;
        }
        let p = hub.get_code_path().to_string();
        let up = p
            .rsplit_once('/')
            .map(|(a, _)| a.to_string())
            .unwrap_or_default();
        load_tree(&c, &up);
    });
    let c = ctx.clone();
    hub.on_open_commit(move |s| open_commit(&c, &s));
    let c = ctx.clone();
    hub.on_close_commit(move || {
        if let Some(ui) = c.weak.upgrade() {
            ui.global::<Hub>().set_commit_open(false);
        }
        if HS.with(|h| std::mem::take(&mut h.borrow_mut().commits_from_graph)) {
            load_commits(&c);
        }
    });
    let c = ctx.clone();
    hub.on_open_graph_commit(move |s| open_graph_commit(&c, &s));
    let c = ctx.clone();
    hub.on_pr_filter(move |_| load_pulls(&c));
    let c = ctx.clone();
    hub.on_open_pr(move |n| open_pr(&c, n as u64));
    let c = ctx.clone();
    hub.on_close_pr(move || {
        if let Some(ui) = c.weak.upgrade() {
            ui.global::<Hub>().set_pr_open(false);
        }
        load_pulls(&c);
    });
    let c = ctx.clone();
    hub.on_pr_tab_changed(move |t| load_pr_tab(&c, &t));
    let c = ctx.clone();
    hub.on_issue_filter(move |_| load_issues(&c));
    let c = ctx.clone();
    hub.on_open_issue(move |n| open_issue(&c, n as u64));
    let c = ctx.clone();
    hub.on_close_issue(move || {
        if let Some(ui) = c.weak.upgrade() {
            ui.global::<Hub>().set_issue_open(false);
        }
        load_issues(&c);
    });
    let c = ctx.clone();
    hub.on_open_run(move |id| open_run(&c, &id));
    let c = ctx.clone();
    hub.on_close_run(move || {
        if let Some(ui) = c.weak.upgrade() {
            ui.global::<Hub>().set_run_open(false);
        }
    });
    let c = ctx.clone();
    hub.on_open_job(move |id, name| open_job(&c, &id, &name));

    // writes
    let c = ctx.clone();
    hub.on_post_comment(move |body| {
        let Some(ui) = c.weak.upgrade() else { return };
        let Some((n, pull)) = current_item(&ui) else {
            return;
        };
        let body = body.to_string();
        write(
            &c,
            "comment",
            "Comment posted",
            Guess::Post {
                body: body.clone(),
                review: "",
            },
            move |cfg, t| {
                Ok(conn(cfg, &t.pid)?
                    .client
                    .comment(&t.owner, &t.name, n, &body)?)
            },
            move |c| {
                written(c, n, pull, false);
                refresh_item(c, n, pull);
            },
        );
    });
    let c = ctx.clone();
    hub.on_review(move |event, body| {
        let Some(ui) = c.weak.upgrade() else { return };
        let Some((n, true)) = current_item(&ui) else {
            return;
        };
        let (ev, pending, review) = match event.as_str() {
            "approve" => (ReviewEvent::Approve, "approve", "APPROVED"),
            "request-changes" => (
                ReviewEvent::RequestChanges,
                "request-changes",
                "CHANGES_REQUESTED",
            ),
            _ => (ReviewEvent::Comment, "review", "COMMENTED"),
        };
        let body = body.to_string();
        write(
            &c,
            pending,
            "Review submitted",
            Guess::Post {
                body: body.clone(),
                review,
            },
            move |cfg, t| {
                Ok(conn(cfg, &t.pid)?
                    .client
                    .review(&t.owner, &t.name, n, ev, &body)?)
            },
            move |c| {
                written(c, n, true, false);
                refresh_item(c, n, true);
            },
        );
    });
    let c = ctx.clone();
    hub.on_merge(move |how| {
        let Some(ui) = c.weak.upgrade() else { return };
        let Some((n, true)) = current_item(&ui) else {
            return;
        };
        let m = match how.as_str() {
            "squash" => forge::MergeMethod::Squash,
            "rebase" => forge::MergeMethod::Rebase,
            _ => forge::MergeMethod::Merge,
        };
        // The merge box already asked ("Confirm merge"): no second dialog.
        write(
            &c,
            "merge",
            "Pull request merged",
            Guess::State("merged"),
            move |cfg, t| Ok(conn(cfg, &t.pid)?.client.merge(&t.owner, &t.name, n, m)?),
            move |c| {
                written(c, n, true, true);
                refresh_item(c, n, true);
            },
        );
    });
    let c = ctx.clone();
    hub.on_recheck_merge(move || {
        let n = HS.with(|h| h.borrow().pr);
        poll_mergeable(&c, n, current(), 0, 0);
    });
    let c = ctx.clone();
    hub.on_set_state(move |open| {
        let Some(ui) = c.weak.upgrade() else { return };
        let Some((n, pull)) = current_item(&ui) else {
            return;
        };
        write(
            &c,
            if open { "reopen" } else { "close" },
            if open { "Reopened" } else { "Closed" },
            Guess::State(if open { "open" } else { "closed" }),
            move |cfg, t| {
                Ok(conn(cfg, &t.pid)?
                    .client
                    .set_state(&t.owner, &t.name, n, open, pull)?)
            },
            move |c| {
                written(c, n, pull, !open);
                refresh_item(c, n, pull);
            },
        );
    });
    let c = ctx.clone();
    hub.on_set_draft(move |draft| {
        let Some(ui) = c.weak.upgrade() else { return };
        let Some((n, true)) = current_item(&ui) else {
            return;
        };
        write(
            &c,
            if draft { "to-draft" } else { "ready" },
            if draft {
                "Converted to draft"
            } else {
                "Marked ready for review"
            },
            Guess::Draft(draft),
            move |cfg, t| {
                Ok(conn(cfg, &t.pid)?
                    .client
                    .set_draft(&t.owner, &t.name, n, draft)?)
            },
            move |c| {
                written(c, n, true, false);
                refresh_item(c, n, true);
            },
        );
    });
    let c = ctx.clone();
    hub.on_create_pr(move |head, base, title, body| {
        let (head, base, title, body) = (
            head.to_string(),
            base.to_string(),
            title.to_string(),
            body.to_string(),
        );
        let created: Arc<Mutex<u64>> = Arc::default();
        let c_out = created.clone();
        write(
            &c,
            "create-pr",
            "Pull request created",
            Guess::Nothing,
            move |cfg, t| {
                let p = conn(cfg, &t.pid)?
                    .client
                    .create_pull(&t.owner, &t.name, &head, &base, &title, &body)?;
                *c_out.lock().unwrap() = p.number;
                Ok(())
            },
            move |c| {
                let n = *created.lock().unwrap();
                if let Some(ui) = c.weak.upgrade() {
                    ui.global::<Hub>().set_new_pr_form(false);
                }
                written(c, n, true, false);
                open_pr(c, n);
            },
        );
    });
    let c = ctx.clone();
    hub.on_create_issue(move |title, body| {
        let (title, body) = (title.to_string(), body.to_string());
        let created: Arc<Mutex<u64>> = Arc::default();
        let c_out = created.clone();
        write(
            &c,
            "create-issue",
            "Issue created",
            Guess::Nothing,
            move |cfg, t| {
                let i = conn(cfg, &t.pid)?
                    .client
                    .create_issue(&t.owner, &t.name, &title, &body)?;
                *c_out.lock().unwrap() = i.number;
                Ok(())
            },
            move |c| {
                let n = *created.lock().unwrap();
                if let Some(ui) = c.weak.upgrade() {
                    ui.global::<Hub>().set_new_issue_form(false);
                }
                written(c, n, false, false);
                open_issue(c, n);
            },
        );
    });

    // local changes
    let c = ctx.clone();
    hub.on_local_wt_changed(move |w| {
        CURRENT_WT.with(|x| *x.borrow_mut() = w.to_string());
        load_local(&c);
    });
    let w = ui.as_weak();
    hub.on_toggle_change(move |i, on| {
        HS.with(|h| {
            if let Some(x) = h.borrow_mut().changes.get_mut(i as usize) {
                x.2 = on;
            }
        });
        let _ = &w;
    });
    let c = ctx.clone();
    hub.on_commit_changes(move |m, push| commit_changes(&c, &m, push));
    let c = ctx.clone();
    hub.on_push_local(move || push_local(&c));
    let c = ctx.clone();
    hub.on_new_branch(move |n| new_branch(&c, &n));
    let c = ctx.clone();
    hub.on_refresh_local(move || load_local(&c));
    let c = ctx.clone();
    hub.on_pr_from_local(move || {
        let Some(ui) = c.weak.upgrade() else { return };
        let b = CURRENT_WT.with(|x| x.borrow().clone());
        let b = if b.is_empty() {
            ui.global::<Hub>().get_local_wt().to_string()
        } else {
            b
        };
        let hub = ui.global::<Hub>();
        hub.set_tab("pulls".into());
        hub.set_pr_open(false);
        hub.set_new_pr_head(b.into());
        hub.set_new_pr_form(true);
        hub.set_action_out(Out {
            text: "".into(),
            ok: true,
        });
        load_branches(&c);
    });

    let c = ctx.clone();
    hub.on_refresh_accounts(move || refresh_accounts(&c));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn optimistic_timestamps_parse_back_to_now() {
        let t = epoch(&now_rfc3339()).expect("parses");
        assert!((now() - t).abs() <= 1);
        assert_eq!(ago(&now_rfc3339()), "just now");
    }

    #[test]
    fn mergeability_is_polled_only_for_open_pulls() {
        let p = |state: &str, m: Option<bool>| forge::Pull {
            state: state.into(),
            mergeable: m,
            ..Default::default()
        };
        assert!(mergeable_pending(&p("open", None)));
        assert!(!mergeable_pending(&p("open", Some(true))));
        assert!(!mergeable_pending(&p("merged", None)));
    }

    #[test]
    fn items_closed_from_grove_stay_off_the_inbox() {
        let item = |n: u64, pull: bool| forge::InboxItem {
            owner: "Dasemu".into(),
            repo: "Grove".into(),
            number: n,
            is_pull: pull,
            ..Default::default()
        };
        let mut closed = HashMap::new();
        closed.insert(item_key("gh", "dasemu", "grove", 32, true), Instant::now());
        assert!(hidden(&closed, &item(32, true), "gh"));
        // Another number, the issue with the same number, another provider.
        assert!(!hidden(&closed, &item(31, true), "gh"));
        assert!(!hidden(&closed, &item(32, false), "gh"));
        assert!(!hidden(&closed, &item(32, true), "gitea"));
        // The hold ends once the forge's search has had time to catch up.
        closed.insert(
            item_key("gh", "Dasemu", "Grove", 32, true),
            Instant::now() - CLOSED_HIDE,
        );
        assert!(!hidden(&closed, &item(32, true), "gh"));
    }

    #[test]
    fn rate_limits_are_recognised() {
        let e = anyhow::anyhow!(
            "forge returned 403: You have exceeded a secondary rate limit. Please wait a few minutes"
        );
        assert!(is_rate_limit(&e));
        assert!(is_rate_limit(&anyhow::anyhow!(
            "forge returned 429: API rate limit exceeded"
        )));
        assert!(!is_rate_limit(&anyhow::anyhow!(
            "forge returned 403: Resource not accessible"
        )));
        assert!(!is_rate_limit(&anyhow::anyhow!(
            "network error: rate limit"
        )));
        let note = backoff_note("github", Instant::now() + Duration::from_secs(290));
        assert_eq!(
            note,
            "github: rate limited by the forge, asking again in 5 min"
        );
    }

    #[test]
    fn rfc3339_parses_utc_and_offsets() {
        assert_eq!(epoch("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(epoch("2000-03-01T00:00:00Z"), Some(951_868_800));
        assert_eq!(epoch("2000-03-01T01:00:00+01:00"), Some(951_868_800));
        assert_eq!(epoch("2000-02-29T23:00:00.123-01:00"), Some(951_868_800));
        assert_eq!(epoch("nonsense"), None);
    }

    #[test]
    fn rfc3339_round_trips() {
        for t in [0, 951_868_800, 1_796_000_000] {
            assert_eq!(epoch(&rfc3339(t)), Some(t));
        }
    }

    #[test]
    fn porcelain_v2_status_is_parsed() {
        let tmp = crate::test_tmp::TempDir::new("grove-hub-status");
        let d = tmp.path();
        let g = Git::new(d);
        g.run(&["init", "-q"]).unwrap();
        std::fs::write(d.join("a.txt"), "a").unwrap();
        g.run(&["add", "a.txt"]).unwrap();
        g.run(&[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "commit",
            "-q",
            "-m",
            "x",
        ])
        .unwrap();
        std::fs::write(d.join("a.txt"), "b").unwrap();
        std::fs::write(d.join("new file.txt"), "n").unwrap();
        let s = status(d).unwrap();
        assert!(s.contains(&("M".to_string(), "a.txt".to_string())), "{s:?}");
        assert!(
            s.contains(&("??".to_string(), "new file.txt".to_string())),
            "{s:?}"
        );
    }
}
