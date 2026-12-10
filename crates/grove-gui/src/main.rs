//! grove-gui: native desktop GUI (Slint) with a StatusNotifierItem tray.
//!
//! Threads: the Slint event loop (main), a worker that polls the daemon, a subscriber that wakes
//! the worker on daemon events, the tray service, the single-instance listener, and short-lived
//! threads for CLI calls. Nothing runs on a timer while the daemon is quiet.

mod autostart;
mod bridge;
mod graph;
mod hub;
mod instance;
mod local;
mod log;
mod md;
mod model;
#[cfg(test)]
#[path = "../../../test-support/tmp.rs"]
mod test_tmp;
mod theme;
mod tray;

use anyhow::{Context, Result};
use bridge::Bridge;
use model::{Aggregate, TrayState};
use serde_json::{Value, json};
use slint::{ComponentHandle, Model, ModelRc, SharedString, VecModel, Weak};
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use tray::Action;

slint::include_modules!();

/// Fallback poll interval; daemon events wake the worker earlier.
const POLL_VISIBLE: Duration = Duration::from_secs(5);
const POLL_HIDDEN: Duration = Duration::from_secs(30);
/// Minimum time between two daemon refreshes: events arrive in bursts, and hidden there is
/// nobody to look at the result (the tray only changes when the aggregate does).
const MIN_GAP_VISIBLE: Duration = Duration::from_secs(1);
const MIN_GAP_HIDDEN: Duration = Duration::from_secs(10);
const RECONNECT: Duration = Duration::from_secs(5);

/// Everything the UI shows, taken from one refresh.
struct Snapshot {
    status: Option<Value>,
    log: Vec<Value>,
    config: Option<Value>,
    /// Installed launchers (name, label), the default one first.
    launchers: Vec<(String, String)>,
    alerts: Vec<(String, String)>,
}

/// State shared between threads.
struct Core {
    bridge: Bridge,
    tx: Mutex<Sender<()>>,
    paused: AtomicBool,
    visible: AtomicBool,
    tray_ok: AtomicBool,
}

impl Core {
    fn wake(&self) {
        let _ = self.tx.lock().unwrap().send(());
    }

    fn set_visible(&self, v: bool) {
        self.visible.store(v, Ordering::SeqCst);
        let _ = self.tx.lock().unwrap().send(());
    }

    /// Fire-and-forget daemon command; `then` runs on the UI thread with the answer.
    fn ipc_bg(self: &Arc<Self>, req: Value, then: impl FnOnce(&Value) + Send + 'static) {
        let core = self.clone();
        std::thread::spawn(move || {
            let r = core.bridge.ipc(&req);
            let _ = slint::invoke_from_event_loop(move || then(&r));
            core.wake();
        });
    }

    fn toggle_pause(self: &Arc<Self>) {
        let cmd = if self.paused.load(Ordering::SeqCst) {
            "resume"
        } else {
            "pause"
        };
        self.ipc_bg(json!({"v": 1, "cmd": cmd}), |_| {});
    }

    fn sync(self: &Arc<Self>, repo: Option<&str>, weak: Weak<MainWindow>) {
        let mut req = json!({"v": 1, "cmd": "sync"});
        let msg = if let Some(r) = repo {
            req["repo"] = json!(r);
            "Sync queued"
        } else {
            "Sync queued for all repositories"
        };
        self.ipc_bg(req, move |r| {
            if let Some(ui) = weak.upgrade() {
                let ok = r["ok"] == true;
                toast(
                    &ui,
                    if ok {
                        msg
                    } else {
                        r["error"].as_str().unwrap_or("failed")
                    },
                    !ok,
                );
            }
        });
    }
}

#[derive(Clone)]
struct Ctx {
    core: Arc<Core>,
    weak: Weak<MainWindow>,
}

/// UI-thread state.
struct UiState {
    snap: Option<Snapshot>,
    outputs: HashMap<String, model::OutRec>,
    inflight: HashSet<String>,
    busy_count: u32,
    branch_names: HashMap<String, String>,
    detail_fp: String,
    filter: String,
    pending: Option<Vec<String>>,
    /// Clones waiting for the migration confirmation, and what happened to each so far.
    mig_pending: Option<Vec<String>>,
    mig: HashMap<String, (String, String)>,
    migrating: bool,
    picks: Rc<VecModel<Pick>>,
    /// Last successful scan per import group, for the session (names still to import).
    import_cache: HashMap<String, Vec<String>>,
    /// The group whose scan the list on screen belongs to.
    import_current: String,
    toast_gen: u32,
    last_groups: Vec<String>,
    last_providers: Vec<String>,
    last_launchers: Vec<(String, String)>,
}

thread_local! {
    static ST: RefCell<UiState> = RefCell::new(UiState {
        snap: None,
        outputs: HashMap::new(),
        inflight: HashSet::new(),
        busy_count: 0,
        branch_names: HashMap::new(),
        detail_fp: String::new(),
        filter: String::new(),
        pending: None,
        mig_pending: None,
        mig: HashMap::new(),
        migrating: false,
        picks: Rc::new(VecModel::default()),
        import_cache: HashMap::new(),
        import_current: String::new(),
        toast_gen: 0,
        last_groups: Vec::new(),
        last_launchers: Vec::new(),
        last_providers: Vec::new(),
    });
}

thread_local! {
    /// An action waiting for the confirmation dialog (set together with `confirm-text`).
    static CONFIRM: RefCell<Option<Box<dyn FnOnce()>>> = RefCell::new(None);
}

/// Runs `f` once the user accepts the confirmation dialog (the caller sets its text).
fn ask_confirm(f: Box<dyn FnOnce()>) {
    ST.with(|st| st.borrow_mut().pending = None);
    CONFIRM.with(|c| *c.borrow_mut() = Some(f));
}

fn s(v: &Value, k: &str) -> String {
    v.get(k).and_then(Value::as_str).unwrap_or("").to_string()
}

/// Local UTC offset, computed once (one `date` process for the whole run).
fn utc_offset_s() -> i64 {
    static OFFSET: OnceLock<i64> = OnceLock::new();
    *OFFSET.get_or_init(read_utc_offset)
}

fn read_utc_offset() -> i64 {
    let out = std::process::Command::new("date").arg("+%z").output().ok();
    let z = out
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default();
    if z.len() == 5 {
        let sign = if z.starts_with('-') { -1 } else { 1 };
        if let (Ok(h), Ok(m)) = (z[1..3].parse::<i64>(), z[3..5].parse::<i64>()) {
            return sign * (h * 3600 + m * 60);
        }
    }
    0
}

fn pill_key(t: TrayState) -> &'static str {
    match t {
        TrayState::Ok => "ok",
        TrayState::Syncing => "warn",
        TrayState::Attention => "bad",
        TrayState::Paused => "paused",
        TrayState::Offline => "offline",
    }
}

fn str_model(v: &[String]) -> ModelRc<SharedString> {
    ModelRc::from(Rc::new(VecModel::from(
        v.iter().map(SharedString::from).collect::<Vec<_>>(),
    )))
}

fn render(ui: &MainWindow) {
    ST.with(|st| {
        let mut st = st.borrow_mut();
        let st = &mut *st;
        let Some(snap) = &st.snap else {
            return;
        };
        let agg = model::aggregate(snap.status.as_ref());
        let now = snap
            .status
            .as_ref()
            .and_then(|s| s["now"].as_u64())
            .unwrap_or(0);
        ui.set_loading(false);
        ui.set_offline(snap.status.is_none());
        ui.set_paused(agg.state == TrayState::Paused);
        ui.set_pill_text(agg.text.clone().into());
        ui.set_pill_key(pill_key(agg.state).into());
        ui.set_machine(
            snap.status
                .as_ref()
                .map(|s| s["machine"].as_str().unwrap_or("").to_string())
                .unwrap_or_default()
                .into(),
        );
        ui.set_repo_count(agg.repos as i32);
        ui.set_wt_count(agg.worktrees as i32);
        ui.set_attention_count(agg.attention as i32);
        ui.set_has_config(snap.config.is_some());
        ui.set_autostart(autostart::config_home().is_some_and(|d| autostart::is_enabled(&d)));
        let nm: Vec<MigRow> = snap
            .status
            .as_ref()
            .and_then(|s| s["not_migrated"].as_array())
            .map(|a| {
                a.iter()
                    .filter_map(|p| p.as_str())
                    .map(|p| {
                        let (state, msg) = st.mig.get(p).cloned().unwrap_or_default();
                        MigRow {
                            path: p.into(),
                            state: state.into(),
                            msg: msg.into(),
                        }
                    })
                    .collect()
            })
            .unwrap_or_default();
        // A result is shown until the daemon's list moves on, then it goes.
        let listed: HashSet<&str> = snap
            .status
            .as_ref()
            .and_then(|s| s["not_migrated"].as_array())
            .map(|a| a.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        if !st.migrating {
            st.mig.retain(|p, _| listed.contains(p.as_str()));
        }
        let stalled: Vec<SharedString> = snap
            .status
            .as_ref()
            .and_then(|s| s["stalled"].as_array())
            .map(|a| {
                a.iter()
                    .filter_map(|p| p.as_str().map(SharedString::from))
                    .collect()
            })
            .unwrap_or_default();
        ui.set_stalled(ModelRc::from(Rc::new(VecModel::from(stalled))));
        ui.set_migrating(st.migrating);
        ui.set_not_migrated(ModelRc::from(Rc::new(VecModel::from(nm))));

        let empty = Vec::new();
        let mut states: HashMap<String, String> = HashMap::new();
        for r in snap
            .status
            .as_ref()
            .and_then(|s| s["repos"].as_array())
            .unwrap_or(&empty)
        {
            for w in r["worktrees"].as_array().unwrap_or(&empty) {
                states.insert(s(w, "path"), model::state_name(&s(w, "state")).to_string());
            }
        }
        model::reconcile_outputs(&mut st.outputs, &states);
        let repos: Vec<Repo> = snap
            .status
            .as_ref()
            .and_then(|s| s["repos"].as_array())
            .unwrap_or(&empty)
            .iter()
            .map(|r| {
                let wts: Vec<Wt> = r["worktrees"]
                    .as_array()
                    .unwrap_or(&empty)
                    .iter()
                    .map(|w| {
                        let state = s(w, "state");
                        let key = model::state_name(&state).to_string();
                        let path = s(w, "path");
                        let (out, out_ok) = st
                            .outputs
                            .get(&path)
                            .map(|r| (r.text.clone(), r.ok))
                            .unwrap_or_default();
                        let branch = s(w, "branch");
                        let bname = st
                            .branch_names
                            .get(&path)
                            .cloned()
                            .unwrap_or_else(|| format!("{branch}-local"));
                        Wt {
                            bname: bname.into(),
                            busy: st.inflight.contains(&path),
                            branch: if branch.is_empty() {
                                "(detached)".into()
                            } else {
                                branch.into()
                            },
                            path: path.into(),
                            label: model::state_label(&state).into(),
                            plan: model::state_plan(&state).into(),
                            state: key.into(),
                            out: out.into(),
                            out_ok,
                        }
                    })
                    .collect();
                let path = s(r, "path");
                Repo {
                    name: model::short(&path).into(),
                    phase: s(r, "phase").into(),
                    last_sync: model::ago(r["last_sync"].as_u64().unwrap_or(0), now).into(),
                    error: r["last_error"].as_str().unwrap_or("").into(),
                    withheld: r["snapshots_withheld"].as_str().unwrap_or("").into(),
                    path: path.into(),
                    wts: ModelRc::from(Rc::new(VecModel::from(wts))),
                }
            })
            .collect();

        let selected = ui.get_selected_path().to_string();
        // The detail model is replaced only when something it shows changed: rebuilding it
        // would reset the focus and text of the branch-name field every few seconds.
        if let Some(r) = repos.iter().find(|r| r.path == selected) {
            let fp = format!(
                "{}|{}|{}|{}",
                r.path,
                r.error,
                r.withheld,
                r.wts
                    .iter()
                    .map(|w| format!(
                        "{}|{}|{}|{}|{}|{}|{}",
                        w.branch, w.path, w.state, w.out, w.out_ok, w.busy, w.bname
                    ))
                    .collect::<Vec<_>>()
                    .join(";")
            );
            if fp != st.detail_fp {
                st.detail_fp = fp;
                ui.set_detail(r.clone());
            }
            ui.set_detail_found(true);
        } else {
            st.detail_fp.clear();
            ui.set_detail_found(false);
        }
        // Long errors are cut in the list; the detail view shows them in full.
        let repos: Vec<Repo> = repos
            .into_iter()
            .map(|mut r| {
                if r.error.chars().count() > 160 {
                    r.error = format!("{}…", r.error.chars().take(160).collect::<String>()).into();
                }
                r
            })
            .collect();
        // Home's "Sync" list: every worktree that is not simply synced.
        let sync_rows: Vec<SyncRow> = repos
            .iter()
            .flat_map(|r| {
                r.wts
                    .iter()
                    .filter(|w| w.state != "synced")
                    .map(|w| SyncRow {
                        repo: r.name.clone(),
                        path: r.path.clone(),
                        branch: w.branch.clone(),
                        state: w.state.clone(),
                        label: w.label.clone(),
                    })
                    .collect::<Vec<_>>()
            })
            .collect();
        ui.global::<Hub>()
            .set_sync_rows(ModelRc::from(Rc::new(VecModel::from(sync_rows))));
        ui.set_repos(ModelRc::from(Rc::new(VecModel::from(repos))));

        // The activity log is only built while its view is open.
        if ui.get_view() == "activity" {
            let f = st.filter.to_lowercase();
            let off = utc_offset_s();
            let rows: Vec<LogRow> = snap
                .log
                .iter()
                .rev()
                .filter(|e| {
                    f.is_empty()
                        || format!("{} {} {}", s(e, "kind"), s(e, "repo"), s(e, "msg"))
                            .to_lowercase()
                            .contains(&f)
                })
                .map(|e| LogRow {
                    time: model::clock(e["ts"].as_u64().unwrap_or(0), off).into(),
                    kind: s(e, "kind").into(),
                    repo: e["repo"].as_str().unwrap_or("–").into(),
                    tone: model::log_tone(&s(e, "kind")).into(),
                    msg: s(e, "msg").lines().next().unwrap_or("").into(),
                })
                .collect();
            ui.set_log(ModelRc::from(Rc::new(VecModel::from(rows))));
        }

        if let Some(cfg) = &snap.config {
            let groups: Vec<String> = cfg["groups"]
                .as_array()
                .unwrap_or(&empty)
                .iter()
                .map(|g| format!("{} → {}", s(g, "name"), s(g, "primary")))
                .collect();
            let providers: Vec<String> = cfg["providers"]
                .as_object()
                .map(|m| m.keys().cloned().collect())
                .unwrap_or_default();
            // Re-setting a combo model would reset its selection: only on change.
            if groups != st.last_groups {
                ui.set_groups(str_model(&groups));
                let names: Vec<String> = groups
                    .iter()
                    .map(|g| model::group_name(g).to_string())
                    .collect();
                hub::set_namespaces(ui, &names);
                if !st.last_groups.is_empty() {
                    hub::invalidate();
                }
                st.last_groups = groups;
            }
            if providers != st.last_providers {
                ui.set_providers(str_model(&providers));
                let mut mirrors = vec!["No mirror".to_string()];
                mirrors.extend(providers.iter().cloned());
                ui.set_mirror_choices(str_model(&mirrors));
                st.last_providers = providers;
            }
            let secs: Vec<Section> = model::settings_sections(cfg)
                .into_iter()
                .map(|(title, rows)| Section {
                    title: title.into(),
                    rows: ModelRc::from(Rc::new(VecModel::from(
                        rows.into_iter()
                            .map(|(k, v)| Kv {
                                key: k.into(),
                                value: v.into(),
                            })
                            .collect::<Vec<_>>(),
                    ))),
                })
                .collect();
            ui.set_sections(ModelRc::from(Rc::new(VecModel::from(secs))));
        }
        if snap.launchers != st.last_launchers {
            let rows: Vec<Launch> = snap
                .launchers
                .iter()
                .map(|(n, l)| Launch {
                    name: n.into(),
                    label: l.into(),
                })
                .collect();
            ui.set_launchers(ModelRc::from(Rc::new(VecModel::from(rows))));
            let mut choices = vec!["Don't open".to_string()];
            choices.extend(snap.launchers.iter().map(|(_, l)| format!("Open in {l}")));
            ui.set_open_choices(str_model(&choices));
            st.last_launchers = snap.launchers.clone();
        }
    });
}

fn toast(ui: &MainWindow, msg: &str, bad: bool) {
    let gen_ = ST.with(|st| {
        let mut st = st.borrow_mut();
        st.toast_gen += 1;
        st.toast_gen
    });
    ui.set_toast_text(msg.into());
    ui.set_toast_bad(bad);
    let weak = ui.as_weak();
    slint::Timer::single_shot(Duration::from_secs(5), move || {
        if let Some(ui) = weak.upgrade()
            && ST.with(|st| st.borrow().toast_gen) == gen_
        {
            ui.set_toast_text("".into());
        }
    });
}

/// Shows (or re-maps) the window. `why` goes to the diagnostics log.
fn show_window(ui: &MainWindow, core: &Core, why: &str) {
    log::line(&format!(
        "showing the window ({why}; visible before: {})",
        ui.window().is_visible()
    ));
    // Slint exposes no xdg-activation, so an already visible window is raised by re-mapping it:
    // a fresh toplevel is what the compositor focuses.
    if core.visible.load(Ordering::SeqCst) && ui.window().is_visible() {
        let _ = ui.hide();
    }
    let _ = ui.show();
    // On Wayland a window shown from an idle (hidden) loop is not mapped until another event
    // arrives; a one-shot redraw request provides it.
    let w = ui.as_weak();
    slint::Timer::single_shot(Duration::from_millis(100), move || {
        if let Some(ui) = w.upgrade() {
            ui.window().request_redraw();
        }
    });
    core.set_visible(true);
    render(ui);
}

/// Marks an operation as running: a global counter, and `key` (a worktree path) when it targets one.
fn busy_begin(ui: &MainWindow, key: Option<&str>) {
    ST.with(|st| {
        let mut st = st.borrow_mut();
        st.busy_count += 1;
        if let Some(k) = key {
            st.inflight.insert(k.to_string());
        }
    });
    ui.set_busy(true);
    if key.is_some() {
        render(ui);
    }
}

fn busy_end(ui: &MainWindow, key: Option<&str>) {
    let n = ST.with(|st| {
        let mut st = st.borrow_mut();
        st.busy_count = st.busy_count.saturating_sub(1);
        if let Some(k) = key {
            st.inflight.remove(k);
        }
        st.busy_count
    });
    ui.set_busy(n > 0);
}

/// Runs an allow-listed `grove` subcommand off the UI thread; `done` runs on the UI thread.
/// `key` is the worktree path the command acts on, if any.
fn run_cli(
    ctx: &Ctx,
    ui: &MainWindow,
    key: Option<String>,
    args: Vec<String>,
    stdin: String,
    done: impl FnOnce(&MainWindow, bool, String) + Send + 'static,
) {
    busy_begin(ui, key.as_deref());
    let (core, weak) = (ctx.core.clone(), ctx.weak.clone());
    std::thread::spawn(move || {
        let r = core.bridge.cli(&args, &stdin);
        let ok = r["ok"] == true;
        let text = r["output"].as_str().unwrap_or("").to_string();
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = weak.upgrade() {
                busy_end(&ui, key.as_deref());
                done(&ui, ok, text);
            }
        });
        core.wake();
    });
}

/// A config-editing command from Settings: output below the forms, a toast either way.
fn run_settings_cli(ctx: &Ctx, ui: &MainWindow, args: Vec<String>, done_msg: &'static str) {
    run_cli(ctx, ui, None, args, String::new(), move |ui, ok, text| {
        hub::invalidate();
        let first = text.lines().next().unwrap_or("").to_string();
        toast(ui, if ok { done_msg } else { &first }, !ok);
        ui.set_settings_out(out(ok, text));
    });
}

/// The reason line of a failed CLI command: its `Error: ...` line (a backtrace may follow it
/// when `RUST_BACKTRACE` is set), else its last non-empty line.
fn cli_error(text: &str) -> String {
    text.lines()
        .find_map(|l| l.strip_prefix("Error: "))
        .or_else(|| text.lines().rev().find(|l| !l.trim().is_empty()))
        .unwrap_or("the command failed")
        .trim()
        .to_string()
}

fn out(ok: bool, text: String) -> Out {
    Out {
        ok,
        text: text.into(),
    }
}

fn show_picks(ui: &MainWindow, names: Vec<String>, note: Option<String>) {
    let empty = names.is_empty();
    ST.with(|st| {
        st.borrow().picks.set_vec(
            names
                .into_iter()
                .map(|n| Pick {
                    name: n.into(),
                    checked: false,
                })
                .collect::<Vec<_>>(),
        )
    });
    ui.set_import_scanned(true);
    ui.set_import_note(match note {
        Some(n) => n.into(),
        None if empty => {
            "Nothing to import: every remote repository is already on this machine.".into()
        }
        None => "".into(),
    });
}

/// Lists the group's remote repos still to import. The scan runs on its own thread (never queued
/// behind status polling) and its result is cached per group; `force` rescans.
fn scan(ctx: &Ctx, ui: &MainWindow, group: String, force: bool, note: Option<String>) {
    ST.with(|st| st.borrow_mut().import_current = group.clone());
    ui.set_import_out(out(true, String::new()));
    if !force && let Some(names) = ST.with(|st| st.borrow().import_cache.get(&group).cloned()) {
        show_picks(ui, names, note);
        return;
    }
    ui.set_import_scanning(true);
    ui.set_import_note("Scanning…".into());
    ST.with(|st| st.borrow().picks.set_vec(vec![]));
    let (core, weak) = (ctx.core.clone(), ctx.weak.clone());
    std::thread::spawn(move || {
        let r = core.bridge.cli(&["import".to_string(), group.clone()], "");
        let ok = r["ok"] == true;
        let text = r["output"].as_str().unwrap_or("").to_string();
        let _ = slint::invoke_from_event_loop(move || {
            let Some(ui) = weak.upgrade() else { return };
            ui.set_import_scanning(false);
            if !ok {
                ui.set_import_note("".into());
                ui.set_import_out(out(false, text));
                return;
            }
            let names = model::parse_import_listing(&text);
            ST.with(|st| {
                st.borrow_mut()
                    .import_cache
                    .insert(group.clone(), names.clone())
            });
            if ST.with(|st| st.borrow().import_current == group) {
                show_picks(&ui, names, note);
            } else {
                ui.set_import_note("".into());
            }
        });
    });
}

/// Opens the confirmation dialog for migrating `paths` (nothing runs before the user accepts).
fn ask_migrate(ui: &MainWindow, paths: Vec<String>) {
    if paths.is_empty() || ST.with(|st| st.borrow().migrating) {
        return;
    }
    let backup = Bridge::backup_dir()
        .map(|d| d.display().to_string())
        .unwrap_or_else(|| "grove's state directory".into());
    let what = match paths.as_slice() {
        [one] => one.clone(),
        many => format!("{} clones", many.len()),
    };
    ST.with(|st| st.borrow_mut().mig_pending = Some(paths));
    ui.set_migrate_confirm_text(
        format!(
            "Migrate {what} to grove's bare + worktrees layout?\n\nA full backup of each clone (a tar archive and a git ref) is taken first, in {backup}. A clone grove cannot migrate safely (linked worktrees, submodules, detached HEAD...) is refused and left untouched."
        )
        .into(),
    );
}

/// Migrates the clones one after the other on a worker thread, reporting each result as it comes.
fn run_migrations(ctx: &Ctx, ui: &MainWindow, paths: Vec<String>) {
    ST.with(|st| {
        let mut st = st.borrow_mut();
        st.migrating = true;
        for p in &paths {
            st.mig.remove(p);
        }
    });
    render(ui);
    let (core, weak) = (ctx.core.clone(), ctx.weak.clone());
    std::thread::spawn(move || {
        let total = paths.len();
        let (mut done, mut failed) = (0, 0);
        for p in paths {
            let (w, p1) = (weak.clone(), p.clone());
            let _ = slint::invoke_from_event_loop(move || {
                ST.with(|st| {
                    st.borrow_mut()
                        .mig
                        .insert(p1, ("running".into(), String::new()))
                });
                if let Some(ui) = w.upgrade() {
                    render(&ui);
                }
            });
            let r = core.bridge.cli(&["add".to_string(), p.clone()], "");
            let ok = r["ok"] == true;
            let text = r["output"].as_str().unwrap_or("").to_string();
            let msg = if ok {
                done += 1;
                text.lines()
                    .find_map(|l| l.strip_prefix("migrated:"))
                    .map(|m| format!("Migrated to {}", m.trim()))
                    .unwrap_or_else(|| "Migrated".into())
            } else {
                failed += 1;
                text.lines().next().unwrap_or("failed").to_string()
            };
            let (w, p2) = (weak.clone(), p);
            let _ = slint::invoke_from_event_loop(move || {
                let state = if ok { "ok" } else { "failed" };
                ST.with(|st| st.borrow_mut().mig.insert(p2, (state.into(), msg)));
                if let Some(ui) = w.upgrade() {
                    render(&ui);
                }
            });
        }
        let w = weak.clone();
        let _ = slint::invoke_from_event_loop(move || {
            ST.with(|st| st.borrow_mut().migrating = false);
            if let Some(ui) = w.upgrade() {
                render(&ui);
                toast(
                    &ui,
                    &format!("Migration finished: {done} of {total} migrated, {failed} failed"),
                    failed > 0,
                );
            }
        });
        core.wake(); // refresh the status
    });
}

fn first_or(v: &str, list: &ModelRc<SharedString>) -> String {
    if v.is_empty() {
        list.row_data(0).map(|x| x.to_string()).unwrap_or_default()
    } else {
        v.to_string()
    }
}

fn wire(ui: &MainWindow, ctx: &Ctx) {
    ST.with(|st| ui.set_picks(ModelRc::from(st.borrow().picks.clone())));

    ui.on_view_changed({
        let c = ctx.clone();
        move |v| {
            c.core.wake();
            hub::on_view(&c, &v);
        }
    });
    ui.on_prefill_new({
        let w = ui.as_weak();
        move |g| {
            let Some(ui) = w.upgrade() else { return };
            if let Some(label) = ui
                .get_groups()
                .iter()
                .find(|l| model::group_name(l) == g.as_str())
            {
                ui.set_new_group_value(label);
            }
        }
    });
    ui.on_open_repo({
        let w = ui.as_weak();
        move |p| {
            if let Some(ui) = w.upgrade() {
                ui.set_selected_path(p);
                ui.set_view("repo".into());
                render(&ui);
            }
        }
    });
    ui.on_sync_repo({
        let c = ctx.clone();
        move |p| c.core.sync(Some(p.as_str()), c.weak.clone())
    });
    ui.on_sync_all({
        let c = ctx.clone();
        move || c.core.sync(None, c.weak.clone())
    });
    ui.on_toggle_pause({
        let c = ctx.clone();
        move || c.core.toggle_pause()
    });
    ui.on_filter_changed({
        let w = ui.as_weak();
        move |t| {
            ST.with(|st| st.borrow_mut().filter = t.to_string());
            if let Some(ui) = w.upgrade() {
                render(&ui);
            }
        }
    });

    ui.on_create_repo({
        let c = ctx.clone();
        move |group, name, public, open| {
            let Some(ui) = c.weak.upgrade() else { return };
            let group = model::group_name(&first_or(group.as_str(), &ui.get_groups())).to_string();
            let mut args = vec!["new".to_string(), group, name.trim().to_string()];
            if public {
                args.push("--public".into());
            }
            let launcher = ST.with(|st| {
                st.borrow()
                    .last_launchers
                    .iter()
                    .find(|(_, l)| format!("Open in {l}") == open.as_str())
                    .map(|(n, _)| n.clone())
            });
            if let Some(n) = launcher {
                args.extend(["--open".into(), n]);
            }
            // Home has its own quick-create box: it shows progress and the result there, and
            // opens the new repository's page when it is ready.
            let from_home = ui.get_view() == "home";
            let (g, n) = (args[1].clone(), args[2].clone());
            if from_home {
                let hub = ui.global::<Hub>();
                hub.set_creating(true);
                hub.set_create_out(out(true, format!("Creating {g}/{n}…")));
            }
            ui.set_new_out(out(true, String::new()));
            let c2 = c.clone();
            run_cli(&c, &ui, None, args, String::new(), move |ui, ok, text| {
                // The "New repository" screen shows the full output below; only a create
                // started on Home touches Home's box.
                let hub = ui.global::<Hub>();
                if from_home {
                    hub.set_create_out(if ok {
                        out(true, String::new())
                    } else {
                        let why = cli_error(&text);
                        out(false, format!("Could not create {g}/{n}: {why}"))
                    });
                    hub.set_creating(false);
                }
                if ok {
                    toast(ui, &format!("Repository {g}/{n} created"), false);
                    hub::invalidate();
                    if from_home {
                        hub::open_created(&c2, &g, &n);
                    }
                } else {
                    toast(ui, &format!("Could not create {g}/{n}"), true);
                }
                ui.set_new_out(out(ok, text));
            });
        }
    });

    ui.on_open_in({
        let c = ctx.clone();
        move |path, launcher| {
            let Some(ui) = c.weak.upgrade() else { return };
            let args = vec![
                "open".to_string(),
                path.to_string(),
                "--with".into(),
                launcher.to_string(),
            ];
            run_cli(&c, &ui, None, args, String::new(), |ui, ok, text| {
                let first = text.lines().last().unwrap_or("").to_string();
                toast(ui, &first, !ok);
            });
        }
    });

    ui.on_scan_import({
        let c = ctx.clone();
        move |group, force| {
            let Some(ui) = c.weak.upgrade() else { return };
            let group = model::group_name(&first_or(group.as_str(), &ui.get_groups())).to_string();
            scan(&c, &ui, group, force, None);
        }
    });
    ui.on_pick_toggled(|i, checked| {
        ST.with(|st| {
            let m = st.borrow().picks.clone();
            if let Some(mut p) = m.row_data(i as usize) {
                p.checked = checked;
                m.set_row_data(i as usize, p);
            }
        });
    });
    ui.on_import_selected({
        let c = ctx.clone();
        move |group| {
            let Some(ui) = c.weak.upgrade() else { return };
            let group = model::group_name(&first_or(group.as_str(), &ui.get_groups())).to_string();
            let picked: Vec<String> = ST.with(|st| {
                st.borrow()
                    .picks
                    .iter()
                    .filter(|p| p.checked)
                    .map(|p| p.name.to_string())
                    .collect()
            });
            if picked.is_empty() {
                return;
            }
            let mut args = vec!["import".to_string(), group.clone()];
            args.extend(picked);
            let c2 = c.clone();
            run_cli(&c, &ui, None, args, String::new(), move |ui, ok, text| {
                ui.set_import_out(out(ok, text.clone()));
                // Rescan either way: what was cloned must leave the list.
                let failed = model::parse_import_failures(&text);
                let note = (!failed.is_empty()).then(|| {
                    toast(ui, &format!("{} import(s) failed", failed.len()), true);
                    format!("Failed to import: {}", failed.join(", "))
                });
                scan(&c2, ui, group, true, note);
            });
        }
    });

    ui.on_resolve({
        let w = ui.as_weak();
        move |path, mode, branch| {
            let Some(ui) = w.upgrade() else { return };
            if ST.with(|st| st.borrow().inflight.contains(path.as_str())) {
                toast(&ui, "A resolve is already running for this worktree", true);
                return;
            }
            let (flags, label): (Vec<String>, String) = match mode.as_str() {
                "save" => {
                    let b = branch.trim().to_string();
                    if b.is_empty() {
                        toast(&ui, "Enter a branch name first", true);
                        return;
                    }
                    (
                        vec!["--save-as".into(), b.clone()],
                        format!("Keep your commits on branch “{b}” and move this branch to the remote tip."),
                    )
                }
                "remote" => (vec!["--take-remote".into()], "Discard your local commits and take the remote tip.".into()),
                "local" => (vec!["--keep-local".into()], "Overwrite the remote branch with your local commits.".into()),
                other => {
                    toast(&ui, &format!("Unknown resolve action {other:?}"), true);
                    return;
                }
            };
            let mut args = vec!["resolve".to_string(), path.to_string()];
            args.extend(flags);
            ST.with(|st| st.borrow_mut().pending = Some(args));
            ui.set_confirm_text(label.into());
        }
    });
    ui.on_branch_edited(|path, text| {
        ST.with(|st| {
            st.borrow_mut()
                .branch_names
                .insert(path.to_string(), text.to_string())
        });
    });
    ui.on_set_autostart({
        let w = ui.as_weak();
        move |on| {
            let Some(ui) = w.upgrade() else { return };
            let res = autostart::config_home()
                .ok_or_else(|| std::io::Error::other("no config directory"))
                .and_then(|d| autostart::set(&d, on));
            if let Err(e) = res {
                toast(&ui, &format!("Cannot change autostart: {e}"), true);
            }
            ui.set_autostart(autostart::config_home().is_some_and(|d| autostart::is_enabled(&d)));
        }
    });
    ui.on_migrate_one({
        let w = ui.as_weak();
        move |path| {
            if let Some(ui) = w.upgrade() {
                ask_migrate(&ui, vec![path.to_string()]);
            }
        }
    });
    ui.on_migrate_all({
        let w = ui.as_weak();
        move || {
            let Some(ui) = w.upgrade() else { return };
            let todo: Vec<String> = ui
                .get_not_migrated()
                .iter()
                .filter(|r| r.state != "ok" && r.state != "running")
                .map(|r| r.path.to_string())
                .collect();
            ask_migrate(&ui, todo);
        }
    });
    ui.on_migrate_confirm_cancel({
        let w = ui.as_weak();
        move || {
            ST.with(|st| st.borrow_mut().mig_pending = None);
            if let Some(ui) = w.upgrade() {
                ui.set_migrate_confirm_text("".into());
            }
        }
    });
    ui.on_migrate_confirm_accept({
        let c = ctx.clone();
        move || {
            let Some(ui) = c.weak.upgrade() else { return };
            ui.set_migrate_confirm_text("".into());
            let Some(paths) = ST.with(|st| st.borrow_mut().mig_pending.take()) else {
                return;
            };
            run_migrations(&c, &ui, paths);
        }
    });
    ui.on_confirm_cancel({
        let w = ui.as_weak();
        move || {
            ST.with(|st| st.borrow_mut().pending = None);
            CONFIRM.with(|c| c.borrow_mut().take());
            if let Some(ui) = w.upgrade() {
                ui.set_confirm_text("".into());
            }
        }
    });
    ui.on_confirm_accept({
        let c = ctx.clone();
        move || {
            let Some(ui) = c.weak.upgrade() else { return };
            ui.set_confirm_text("".into());
            if let Some(f) = CONFIRM.with(|x| x.borrow_mut().take()) {
                f();
                return;
            }
            let Some(args) = ST.with(|st| st.borrow_mut().pending.take()) else {
                return;
            };
            let path = args[1].clone();
            if ST.with(|st| st.borrow().inflight.contains(&path)) {
                return;
            }
            let key = path.clone();
            run_cli(
                &c,
                &ui,
                Some(key),
                args,
                String::new(),
                move |ui, ok, text| {
                    let first = text.lines().next().unwrap_or("").to_string();
                    ST.with(|st| {
                        st.borrow_mut().outputs.insert(
                            path,
                            model::OutRec {
                                ok,
                                text,
                                baseline: None,
                            },
                        )
                    });
                    toast(
                        ui,
                        &if ok {
                            format!("Resolved. {first}")
                        } else {
                            format!("Resolve failed: {first}")
                        },
                        !ok,
                    );
                    render(ui);
                },
            );
        }
    });

    ui.on_run_settings({
        let c = ctx.clone();
        move |what| {
            let Some(ui) = c.weak.upgrade() else { return };
            let args: Vec<String> = what.split('-').map(String::from).collect();
            let args = if args[0] == "config" {
                vec!["config-repo-init".to_string()]
            } else {
                args
            };
            run_cli(&c, &ui, None, args, String::new(), |ui, ok, text| {
                ui.set_settings_out(out(ok, text))
            });
        }
    });
    ui.on_add_provider({
        let c = ctx.clone();
        move |id, kind, url, protocol, replace| {
            let Some(ui) = c.weak.upgrade() else { return };
            let mut args: Vec<String> = vec![
                "provider".into(),
                "add".into(),
                id.trim().to_string(),
                "--kind".into(),
                kind.to_string(),
                "--protocol".into(),
                protocol.to_string(),
            ];
            if !url.trim().is_empty() {
                args.extend(["--url".into(), url.trim().to_string()]);
            }
            if replace {
                args.push("--replace".into());
            }
            run_settings_cli(&c, &ui, args, "Provider saved");
        }
    });
    ui.on_remove_provider({
        let c = ctx.clone();
        move |id| {
            let Some(ui) = c.weak.upgrade() else { return };
            let args = vec!["provider".into(), "remove".into(), id.to_string()];
            run_settings_cli(&c, &ui, args, "Provider removed");
        }
    });
    ui.on_add_group({
        let c = ctx.clone();
        move |name,
              primary,
              mirror,
              owner,
              mirror_owner,
              snapshots,
              replace,
              template,
              default_branch,
              branches,
              auto_clone| {
            let Some(ui) = c.weak.upgrade() else { return };
            let primary = first_or(primary.as_str(), &ui.get_providers());
            let args = model::group_add_args(&model::GroupForm {
                name: name.to_string(),
                primary,
                mirror: mirror.to_string(),
                owner: owner.to_string(),
                mirror_owner: mirror_owner.to_string(),
                snapshots: snapshots.to_string(),
                replace,
                template: template.to_string(),
                default_branch: default_branch.to_string(),
                branches: branches.to_string(),
                auto_clone: auto_clone.to_string(),
            });
            run_settings_cli(&c, &ui, args, "Namespace saved");
        }
    });
    ui.on_remove_group({
        let c = ctx.clone();
        move |label| {
            let Some(ui) = c.weak.upgrade() else { return };
            let name = model::group_name(&first_or(label.as_str(), &ui.get_groups())).to_string();
            let args = vec!["group".into(), "remove".into(), name];
            run_settings_cli(&c, &ui, args, "Namespace removed");
        }
    });

    ui.on_login({
        let c = ctx.clone();
        move |provider, token| {
            let Some(ui) = c.weak.upgrade() else { return };
            let provider = first_or(provider.as_str(), &ui.get_providers());
            run_cli(
                &c,
                &ui,
                None,
                vec!["login".into(), provider],
                format!("{token}\n"),
                |ui, ok, text| {
                    hub::invalidate();
                    toast(ui, text.lines().last().unwrap_or(""), !ok);
                    ui.set_settings_out(out(ok, text));
                },
            );
        }
    });

    ui.on_onboard({
        let c = ctx.clone();
        move |machine, root, kind, protocol, provider, url, group, crepo, token| {
            let Some(ui) = c.weak.upgrade() else { return };
            let mut init: Vec<String> = [
                "init",
                "--machine",
                &machine,
                "--root",
                &root,
                "--provider",
                &provider,
                "--kind",
                &kind,
                "--protocol",
                &protocol,
                "--group",
                &group,
                "--config-repo",
                &crepo,
            ]
            .iter()
            .map(|x| x.to_string())
            .collect();
            if !url.is_empty() {
                init.push("--url".into());
                init.push(url.to_string());
            }
            let token = format!("{token}\n");
            // The onboarding view stays up until the whole flow succeeded, even though `init`
            // makes the config appear half way.
            ui.set_onboarding_active(true);
            busy_begin(&ui, None);
            ui.set_onboard_out(out(true, String::new()));
            let (core, weak) = (c.core.clone(), c.weak.clone());
            std::thread::spawn(move || {
                let mut steps: Vec<(Vec<String>, String)> = Vec::new();
                let mut lines: Vec<String> = Vec::new();
                if core.bridge.config_json().is_none() {
                    steps.push((init, String::new()));
                } else {
                    lines.push(
                        "config.toml already exists and is kept as it is: `grove init` is skipped, so the fields above are ignored. Edit the file by hand to change them."
                            .into(),
                    );
                }
                steps.push((vec!["login".into(), provider.to_string()], token));
                steps.push((vec!["bootstrap".into()], String::new()));
                let mut failure: Option<String> = None;
                for (args, stdin) in steps {
                    let r = core.bridge.cli(&args, &stdin);
                    let ok = r["ok"] == true;
                    let output = r["output"].as_str().unwrap_or("").to_string();
                    lines.push(format!("$ grove {}\n{}", args[0], output));
                    let text = lines.join("\n\n");
                    let w = weak.clone();
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(ui) = w.upgrade() {
                            ui.set_onboard_out(out(ok, text));
                        }
                    });
                    if !ok {
                        failure = Some(format!(
                            "`grove {}` failed: {}",
                            args[0],
                            output.lines().last().unwrap_or("see the output below")
                        ));
                        break;
                    }
                }
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = weak.upgrade() {
                        busy_end(&ui, None);
                        match failure {
                            None => {
                                ui.set_onboarding_active(false);
                                toast(&ui, "All set", false);
                                ui.set_view("repos".into());
                            }
                            Some(msg) => toast(&ui, &format!("Setup failed: {msg}"), true),
                        }
                    }
                });
                core.wake();
            });
        }
    });
}

// ---- worker: daemon polling -----------------------------------------------------------------

fn worker(
    core: Arc<Core>,
    rx: Receiver<()>,
    mut tray: Option<tray::TrayHandle>,
    respawn_tray: impl Fn() -> Option<tray::TrayHandle>,
    weak: Weak<MainWindow>,
) {
    let mut tray_lost = false;
    let mut last_states: HashMap<String, String> = HashMap::new();
    let mut last_agg: Option<Aggregate> = None;
    let mut last_run = Instant::now() - MIN_GAP_HIDDEN;
    loop {
        let interval = if core.visible.load(Ordering::SeqCst) {
            POLL_VISIBLE
        } else {
            POLL_HIDDEN
        };
        match rx.recv_timeout(interval) {
            Ok(_) | Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return,
        }
        // Coalesce bursts of events; opening the window shortens the wait.
        loop {
            let gap = if core.visible.load(Ordering::SeqCst) {
                MIN_GAP_VISIBLE
            } else {
                MIN_GAP_HIDDEN
            };
            let el = last_run.elapsed();
            if el >= gap {
                break;
            }
            match rx.recv_timeout(gap - el) {
                Ok(()) => {}
                Err(RecvTimeoutError::Timeout) => break,
                Err(RecvTimeoutError::Disconnected) => return,
            }
        }
        while rx.try_recv().is_ok() {}
        last_run = Instant::now();

        let visible = core.visible.load(Ordering::SeqCst);
        let mut st = core.bridge.ipc(&json!({"v": 1, "cmd": "status"}));
        let status = (st["ok"] == true).then(|| st["data"].take());
        let agg = model::aggregate(status.as_ref());
        core.paused
            .store(agg.state == TrayState::Paused, Ordering::SeqCst);

        let mut alerts = Vec::new();
        if let Some(s_) = &status {
            for r in s_["repos"].as_array().into_iter().flatten() {
                for w in r["worktrees"].as_array().into_iter().flatten() {
                    let path = s(r, "path");
                    let branch = s(w, "branch");
                    let key = format!("{path}|{branch}");
                    let n = model::state_name(w["state"].as_str().unwrap_or("")).to_string();
                    if let Some(prev) = last_states.get(&key)
                        && *prev != n
                        && (n == "diverged" || n == "error")
                    {
                        let title = if n == "diverged" {
                            "Diverged"
                        } else {
                            "Sync error"
                        };
                        alerts.push((
                            title.to_string(),
                            format!("{} · {branch}", model::short(&path)),
                        ));
                    }
                    last_states.insert(key, n);
                }
            }
        }
        if !visible {
            for (t, b) in &alerts {
                let _ = std::process::Command::new("notify-send")
                    .args(["-a", "Grove", "-i", "grove", "--", t, b])
                    .spawn()
                    .map(|mut c| std::thread::spawn(move || c.wait()));
            }
        }

        // The tray service ends when its D-Bus connection is lost (e.g. the session bus or the
        // desktop shell restarted): bring it back instead of leaving a running app with no icon.
        if core.tray_ok.load(Ordering::SeqCst) && tray.as_ref().is_none_or(|t| t.is_closed()) {
            if !tray_lost {
                log::line("tray service ended; trying to restart it");
                tray_lost = true;
            }
            if let Some(h) = respawn_tray() {
                log::line("tray service restarted");
                tray = Some(h);
                tray_lost = false;
                last_agg = None;
            }
        }
        if let Some(t) = &tray
            && last_agg.as_ref() != Some(&agg)
            && !tray::set_state(t, &agg)
        {
            log::line("tray update failed: service closed");
        }
        last_agg = Some(agg);

        if visible {
            let log = if status.is_some() {
                let l = core
                    .bridge
                    .ipc(&json!({"v": 1, "cmd": "log", "limit": 200}));
                l["data"].as_array().cloned().unwrap_or_default()
            } else {
                Vec::new()
            };
            let snap = Snapshot {
                status,
                log,
                config: core.bridge.config_json(),
                launchers: core.bridge.launchers(),
                alerts,
            };
            let w = weak.clone();
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(ui) = w.upgrade() {
                    for (t, b) in &snap.alerts {
                        toast(&ui, &format!("{t}: {b}"), true);
                    }
                    ST.with(|st| st.borrow_mut().snap = Some(snap));
                    render(&ui);
                }
            });
        }
    }
}

/// Wakes the worker whenever the daemon emits an activity event.
fn subscriber(core: Arc<Core>) {
    let mut connected = false;
    loop {
        if let Ok(mut c) = UnixStream::connect(&core.bridge.socket) {
            if !connected {
                log::line("daemon: subscribed");
                connected = true;
            }
            if writeln!(c, r#"{{"v":1,"cmd":"subscribe"}}"#).is_ok() {
                for line in BufReader::new(c).lines() {
                    if let Err(e) = line {
                        log::line(&format!("daemon: event stream error: {e}"));
                        break;
                    }
                    core.wake();
                }
            }
            core.wake(); // connection ended: the daemon went away
            if connected {
                log::line("daemon: event stream ended");
                connected = false;
            }
        }
        std::thread::sleep(RECONNECT);
    }
}

// ---- entry ----------------------------------------------------------------------------------

fn default_grove_bin() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.join("grove")))
        .filter(|p| p.exists())
        .unwrap_or_else(|| "grove".into())
}

fn main() -> Result<()> {
    log::init();
    log::line(&format!(
        "start {}",
        std::env::args().skip(1).collect::<Vec<_>>().join(" ")
    ));
    let r = run();
    match &r {
        Ok(()) => log::line("exit: ok"),
        Err(e) => log::line(&format!("exit: error: {e:#}")),
    }
    r
}

fn run() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let arg = |name: &str| {
        args.iter()
            .position(|a| a == name)
            .and_then(|i| args.get(i + 1))
            .cloned()
    };
    if args.iter().any(|a| a == "--help" || a == "-h") {
        println!(
            "grove-gui [--hidden] [--config PATH] [--socket PATH] [--grove-bin PATH] [--view NAME]\n  --hidden  start in the tray without opening the window"
        );
        return Ok(());
    }
    let hidden = args.iter().any(|a| a == "--hidden");
    let started = Instant::now();
    log::line(&format!(
        "session type: {}",
        std::env::var("XDG_SESSION_TYPE").unwrap_or_else(|_| "unknown".into())
    ));
    let inst_path = arg("--instance-socket")
        .map(PathBuf::from)
        .unwrap_or_else(instance::default_socket_path);
    let listener = match instance::acquire(&inst_path, !hidden).context("single-instance check")? {
        instance::Role::Secondary => return Ok(()),
        instance::Role::Primary(l) => l,
    };

    // Answer other launches right away; the window handle arrives later.
    let late: Arc<Mutex<Option<Ctx>>> = Arc::new(Mutex::new(None));
    let pending_show = Arc::new(AtomicBool::new(false));
    {
        let (late, pending) = (late.clone(), pending_show.clone());
        std::thread::spawn(move || {
            instance::serve(listener, move || {
                let age = started.elapsed();
                if !model::accept_instance_show(hidden, age) {
                    log::line(&format!(
                        "ignored a show request from another launch {:.1} s after a --hidden start (session restore?)",
                        age.as_secs_f32()
                    ));
                    return;
                }
                match late.lock().unwrap().clone() {
                    Some(c) => {
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(ui) = c.weak.upgrade() {
                                show_window(&ui, &c.core, "another launch asked");
                            }
                        });
                    }
                    None => pending.store(true, Ordering::SeqCst),
                }
            })
        });
    }
    let _ = utc_offset_s(); // one `date` call, before the UI runs

    let bridge = Bridge {
        grove_bin: arg("--grove-bin")
            .map(PathBuf::from)
            .unwrap_or_else(default_grove_bin),
        config: arg("--config").map(PathBuf::from),
        socket: arg("--socket")
            .map(PathBuf::from)
            .unwrap_or_else(grove_daemon::ipc::default_socket_path),
    };
    let (tx, rx) = mpsc::channel();
    let core = Arc::new(Core {
        bridge,
        tx: Mutex::new(tx),
        paused: AtomicBool::new(false),
        visible: AtomicBool::new(false),
        tray_ok: AtomicBool::new(false),
    });

    slint::set_xdg_app_id("grove").ok();
    let ui = MainWindow::new().context("create window")?;
    ui.set_version(env!("CARGO_PKG_VERSION").into());
    let ctx = Ctx {
        core: core.clone(),
        weak: ui.as_weak(),
    };
    wire(&ui, &ctx);
    hub::wire(&ui, &ctx, core.bridge.config.clone());
    ui.invoke_set_dark(theme::load_dark());
    ui.on_toggle_theme({
        let w = ui.as_weak();
        move || {
            if let Some(ui) = w.upgrade() {
                let dark = !ui.global::<Theme>().get_dark();
                ui.invoke_set_dark(dark);
                theme::save_dark(dark);
            }
        }
    });
    if let Some(v) = arg("--view") {
        // Start on a given view (`repo:<path>` for a repository); handy for screenshots.
        match v.split_once(':') {
            Some(("repo", p)) => {
                ui.set_selected_path(p.into());
                ui.set_view("repo".into());
            }
            _ => ui.set_view(v.into()),
        }
    }
    // The first view's forge data (the home inbox by default) loads in the background.
    // `--view ns:<name>` and `--view frepo:<provider|owner|repo|group>[#tab]` open those screens.
    match arg("--view").as_deref().and_then(|v| v.split_once(':')) {
        Some(("ns", n)) => hub::open_ns(&ctx, n),
        Some(("frepo", k)) => {
            let (k, tab) = k.split_once('#').unwrap_or((k, "code"));
            match tab.split_once('/') {
                Some((t, n)) => {
                    hub::open_repo(&ctx, k, t);
                    hub::open_item(&ctx, t, n.parse().unwrap_or(0));
                }
                None => hub::open_repo(&ctx, k, tab),
            }
        }
        _ => hub::on_view(&ctx, &ui.get_view()),
    }
    // The sidebar (account, top repositories) needs the project list whatever the first view.
    if ui.get_view() != "home" {
        hub::on_view(&ctx, "home");
    }

    // Tray actions arrive on the tray's thread.
    let on_action: Arc<dyn Fn(Action) + Send + Sync> = {
        let ctx = ctx.clone();
        Arc::new(move |a| match a {
            Action::Show => {
                let c = ctx.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = c.weak.upgrade() {
                        show_window(&ui, &c.core, "tray");
                    }
                });
            }
            Action::SyncNow => ctx.core.sync(None, ctx.weak.clone()),
            Action::TogglePause => ctx.core.toggle_pause(),
            Action::Quit => {
                log::line("quit requested from the tray menu");
                log::expected_exit();
                let _ = slint::invoke_from_event_loop(|| {
                    let _ = slint::quit_event_loop();
                });
            }
        })
    };
    // Autostart runs before Plasma's tray is ready: wait for it instead of opening the window.
    let tray = match tray::spawn(on_action.clone(), hidden) {
        Ok(h) => {
            core.tray_ok.store(true, Ordering::SeqCst);
            Some(h)
        }
        Err(e) => {
            log::line(&format!("no system tray: {e}"));
            eprintln!("grove-gui: no system tray ({e}); closing the window will quit");
            None
        }
    };

    ui.window().on_close_requested({
        let c = ctx.clone();
        move || {
            c.core.set_visible(false);
            if !c.core.tray_ok.load(Ordering::SeqCst) {
                log::line("window closed and no tray: quitting");
                log::expected_exit();
                let _ = slint::quit_event_loop();
            }
            slint::CloseRequestResponse::HideWindow
        }
    });

    {
        let (c, w) = (core.clone(), ui.as_weak());
        let respawn = on_action.clone();
        std::thread::spawn(move || {
            worker(
                c,
                rx,
                tray,
                move || tray::spawn(respawn.clone(), true).ok(),
                w,
            )
        });
    }
    {
        let c = core.clone();
        std::thread::spawn(move || subscriber(c));
    }
    *late.lock().unwrap() = Some(ctx.clone());

    let why = if !hidden {
        Some("started without --hidden")
    } else if pending_show.load(Ordering::SeqCst) {
        Some("another launch asked during start-up")
    } else if !core.tray_ok.load(Ordering::SeqCst) {
        Some("no tray")
    } else {
        None
    };
    if let Some(why) = why {
        show_window(&ui, &core, why);
    } else {
        log::line("started hidden in the tray");
        core.wake();
    }
    let r = slint::run_event_loop_until_quit();
    log::line(&format!(
        "event loop ended: {r:?} (expected: {})",
        log::EXPECTED_EXIT.load(Ordering::SeqCst)
    ));
    r.context("event loop")?;
    let _ = std::fs::remove_file(&inst_path);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::cli_error;

    #[test]
    fn cli_errors_show_their_reason_not_the_backtrace() {
        let out = "Error: network error: io: Connection refused (os error 111)\n\nStack backtrace:\n   0: x\n  22: _start\n";
        assert_eq!(
            cli_error(out),
            "network error: io: Connection refused (os error 111)"
        );
        assert_eq!(
            cli_error("cloning…\nfatal: no access\n\n"),
            "fatal: no access"
        );
        assert_eq!(cli_error(""), "the command failed");
    }
}
