//! `config.toml` model, loading and validation (section 6 of the plan).

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
pub struct Config {
    pub machine: Machine,
    pub root: Root,
    #[serde(default)]
    pub providers: BTreeMap<String, Provider>,
    #[serde(default)]
    pub groups: Vec<Group>,
    #[serde(default)]
    pub sync: Sync,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub config_repo: Option<ConfigRepo>,
    /// How `grove open` launches editors and tools on a worktree (machine-local).
    #[serde(default, skip_serializing_if = "Open::is_empty")]
    pub open: Open,
}

/// `[open]`: editors and tools a worktree can be opened with (see `crate::launch`).
#[derive(Debug, Clone, PartialEq, Default, Deserialize, Serialize)]
pub struct Open {
    /// Launcher used when none is named (default: the first available one).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default: Option<String>,
    /// Terminal command prefix for terminal launchers, e.g. `["kitty", "--directory", "{path}"]`.
    /// The launcher's command is appended. Default: `$TERMINAL`, then the first known terminal
    /// found.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terminal: Option<Vec<String>>,
    /// Own launchers; one named like a built-in replaces it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub launchers: Vec<Launcher>,
}

impl Open {
    pub fn is_empty(&self) -> bool {
        *self == Open::default()
    }
}

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
pub struct Launcher {
    pub name: String,
    /// Shown in the GUI (default: the name).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// Program and arguments; `{path}` is replaced by the worktree path. The process also
    /// starts in the worktree.
    pub command: Vec<String>,
    /// Run the command inside a terminal (for command-line tools such as `claude`).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub terminal: bool,
}

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
pub struct Machine {
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
pub struct Root {
    pub path: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ProviderKind {
    Gitea,
    Forgejo,
    Github,
}

/// How local git talks to a forge: HTTPS with the API token, or SSH with the user's keys.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Protocol {
    #[default]
    Https,
    Ssh,
}

fn is_https(p: &Protocol) -> bool {
    *p == Protocol::Https
}

impl Protocol {
    pub fn as_str(self) -> &'static str {
        match self {
            Protocol::Https => "https",
            Protocol::Ssh => "ssh",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
pub struct Provider {
    pub kind: ProviderKind,
    /// Transport for clone/fetch/push (`https` by default). Mirrors are server-side and always
    /// use HTTPS.
    #[serde(default, skip_serializing_if = "is_https")]
    pub protocol: Protocol,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Layout {
    #[default]
    BareWorktrees,
    Plain,
}

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
pub struct Group {
    pub name: String,
    pub primary: String,
    #[serde(default)]
    pub mirror_to: Vec<String>,
    #[serde(default)]
    pub layout: Layout,
    #[serde(default = "yes")]
    pub auto_materialize: bool,
    /// Overrides `sync.snapshots` for this group.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshots: Option<SnapshotPolicy>,
    /// Account or organisation that owns the group's repos, per provider id. A provider not
    /// listed here uses the authenticated user.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub owners: BTreeMap<String, String>,
    /// Where public repos go when that differs from `primary`/`mirror_to` (which then apply to
    /// private repos only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub public: Option<Route>,
    /// Clone repos that appear on the forge by themselves (overrides `sync.auto_clone`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_clone: Option<bool>,
    /// Repo names (any case) auto-clone never clones.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub auto_clone_exclude: Vec<String>,
    /// Git URL of the repo new repos of this group start from (overrides `sync.template`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub template: Option<String>,
    /// Directory whose files every new repo of this group gets in its first commit, on top of
    /// the template (overrides `sync.default_files`; `""` turns them off for this group).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_files: Option<String>,
    /// Default branch of new repos (default: the template's, else `main`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_branch: Option<String>,
    /// Extra branches created with every new repo (e.g. `development`), from its first commit.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub branches: Vec<String>,
}

/// Whether the daemon pushes WIP snapshots (`refs/sync/<machine>/<branch>`) of a repo.
/// Snapshots contain uncommitted work, so they must not land in public repos.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum SnapshotPolicy {
    /// Push only when the forge confirms the repo is private (unknown counts as public).
    #[default]
    PrivateOnly,
    /// Push for every repo, public ones included.
    All,
    /// Never push snapshots.
    None,
}

/// A primary forge plus the forges it is mirrored to.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
pub struct Route {
    pub primary: String,
    #[serde(default)]
    pub mirror_to: Vec<String>,
}

impl Group {
    /// The route a repo of this visibility takes.
    pub fn route(&self, private: bool) -> Route {
        match (&self.public, private) {
            (Some(r), false) => r.clone(),
            _ => Route {
                primary: self.primary.clone(),
                mirror_to: self.mirror_to.clone(),
            },
        }
    }

    /// The owner configured for `provider`, if any (otherwise: the authenticated user).
    pub fn owner(&self, provider: &str) -> Option<&str> {
        self.owners.get(provider).map(String::as_str)
    }
}

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
pub struct Sync {
    #[serde(default = "default_debounce")]
    pub snapshot_debounce_ms: u64,
    #[serde(default = "default_fetch")]
    pub fetch_interval_s: u64,
    #[serde(default)]
    pub ignore_extra: Vec<String>,
    /// Changed files larger than this many MiB are not snapshotted (0 = no limit).
    #[serde(default = "default_max_file_mb")]
    pub max_file_mb: u64,
    /// Default snapshot push policy; a group can override it.
    #[serde(default)]
    pub snapshots: SnapshotPolicy,
    /// Directory under the root that repos deleted on their forge are moved to (and so stop
    /// syncing). Empty disables the move.
    #[serde(default = "default_purged_dir")]
    pub purged_dir: String,
    /// Remove worktrees whose branch was merged through a pull request on the forge (when they
    /// hold no local work).
    #[serde(default = "yes")]
    pub prune_merged: bool,
    /// Ignored files/directories (matched by name) that may be deleted with a pruned worktree:
    /// regenerable build output and dependency caches. Any other ignored file keeps it.
    #[serde(default = "default_disposable")]
    pub prune_disposable: Vec<String>,
    /// Extra branches never pruned, on top of the built-in long-lived ones
    /// (`prune::default_protected`) and the default branch. See [`Sync::protected_branches`].
    #[serde(default)]
    pub prune_protected: Vec<String>,
    /// How many repos the daemon syncs at the same time (1 to 32). A repo never has two
    /// passes at once.
    #[serde(default = "default_workers")]
    pub workers: usize,
    /// Clone repos that appear on a group's forge (created anywhere, the web UI included)
    /// without being asked. A group can override it.
    #[serde(default = "yes")]
    pub auto_clone: bool,
    /// Also auto-clone archived repos.
    #[serde(default)]
    pub auto_clone_archived: bool,
    /// Also auto-clone forks.
    #[serde(default)]
    pub auto_clone_forks: bool,
    /// Seconds between two looks at the forges for new repos (0 = only on `grove daemon scan`).
    #[serde(default = "default_remote_scan")]
    pub remote_scan_s: u64,
    /// Git URL of the repo new repos start from, for groups without their own `template`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub template: Option<String>,
    /// Directory whose files every new repo gets in its first commit, on top of the template
    /// (e.g. a `.claude/` folder). Default: `default-files/` next to the default config file,
    /// when it exists.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_files: Option<String>,
}

impl Sync {
    /// Branches never pruned: the built-in long-lived ones plus `prune_protected`.
    pub fn protected_branches(&self) -> Vec<String> {
        let mut all = crate::prune::default_protected();
        all.extend(self.prune_protected.iter().cloned());
        all
    }
}

impl Default for Sync {
    fn default() -> Self {
        Sync {
            snapshot_debounce_ms: default_debounce(),
            fetch_interval_s: default_fetch(),
            ignore_extra: Vec::new(),
            max_file_mb: default_max_file_mb(),
            snapshots: SnapshotPolicy::default(),
            purged_dir: default_purged_dir(),
            prune_merged: true,
            prune_disposable: default_disposable(),
            prune_protected: Vec::new(),
            workers: default_workers(),
            auto_clone: true,
            auto_clone_archived: false,
            auto_clone_forks: false,
            remote_scan_s: default_remote_scan(),
            template: None,
            default_files: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
pub struct ConfigRepo {
    pub provider: String,
    pub name: String,
}

fn yes() -> bool {
    true
}
fn default_remote_scan() -> u64 {
    300
}
fn default_workers() -> usize {
    4
}
fn default_debounce() -> u64 {
    2000
}
fn default_max_file_mb() -> u64 {
    50
}
fn default_purged_dir() -> String {
    "Purged".into()
}
fn default_disposable() -> Vec<String> {
    [
        "target",
        "node_modules",
        ".venv",
        "venv",
        "__pycache__",
        ".pytest_cache",
        ".mypy_cache",
        ".ruff_cache",
        ".tox",
        ".gradle",
        ".next",
        ".nuxt",
        ".svelte-kit",
        ".turbo",
        ".parcel-cache",
        "dist",
        "build",
        "out",
        "coverage",
        ".cache",
    ]
    .into_iter()
    .map(String::from)
    .collect()
}
fn default_fetch() -> u64 {
    60
}

#[derive(Debug)]
pub enum ConfigError {
    Io(PathBuf, std::io::Error),
    Parse(String),
    Invalid(String),
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ConfigError::Io(p, e) => write!(f, "cannot read {}: {e}", p.display()),
            ConfigError::Parse(m) => write!(f, "invalid config syntax: {m}"),
            ConfigError::Invalid(m) => write!(f, "invalid config: {m}"),
        }
    }
}

impl std::error::Error for ConfigError {}

impl Config {
    pub fn parse(text: &str) -> Result<Config, ConfigError> {
        let cfg: Config = toml::from_str(text).map_err(|e| ConfigError::Parse(e.to_string()))?;
        cfg.validate()?;
        Ok(cfg)
    }

    /// Writes the config atomically (temp file + rename).
    pub fn save(&self, path: &Path) -> Result<(), ConfigError> {
        let text = toml::to_string_pretty(self).map_err(|e| ConfigError::Parse(e.to_string()))?;
        let io = |e| ConfigError::Io(path.to_path_buf(), e);
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).map_err(io)?;
        }
        let tmp = path.with_extension("toml.tmp");
        std::fs::write(&tmp, text).map_err(io)?;
        std::fs::rename(&tmp, path).map_err(io)
    }

    pub fn load(path: &Path) -> Result<Config, ConfigError> {
        let text =
            std::fs::read_to_string(path).map_err(|e| ConfigError::Io(path.to_path_buf(), e))?;
        Config::parse(&text)
    }

    /// Default location: `$XDG_CONFIG_HOME/grove/config.toml` or `~/.config/...`.
    pub fn default_path() -> Option<PathBuf> {
        let base = std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))?;
        Some(base.join("grove/config.toml"))
    }

    /// Local state directory: `$XDG_STATE_HOME/grove` or `~/.local/state/grove`.
    pub fn state_dir() -> Option<PathBuf> {
        let base = std::env::var_os("XDG_STATE_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/state")))?;
        Some(base.join("grove"))
    }

    /// The snapshot policy of the group named `group`, falling back to `sync.snapshots`.
    pub fn snapshot_policy(&self, group: &str) -> SnapshotPolicy {
        self.groups
            .iter()
            .find(|g| g.name == group)
            .and_then(|g| g.snapshots)
            .unwrap_or(self.sync.snapshots)
    }

    /// `root.path` with a leading `~` expanded.
    pub fn root_path(&self) -> PathBuf {
        expand_home(&self.root.path)
    }

    fn validate(&self) -> Result<(), ConfigError> {
        let bad = |m: String| Err(ConfigError::Invalid(m));
        // The machine name is embedded in ref names: keep it ref-safe.
        let n = &self.machine.name;
        if n.is_empty()
            || !n
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        {
            return bad(format!(
                "machine.name {n:?} must be non-empty and use only letters, digits, '-' or '_'"
            ));
        }
        let pd = &self.sync.purged_dir;
        if !pd.is_empty() {
            if pd.starts_with('.') || pd.contains(['/', '\\']) {
                return bad(format!(
                    "sync.purged_dir {pd:?} must be a plain directory name"
                ));
            }
            if self.groups.iter().any(|g| &g.name == pd) {
                return bad(format!(
                    "sync.purged_dir {pd:?} is also a group: purged repos would keep syncing"
                ));
            }
        }
        if !(1..=32).contains(&self.sync.workers) {
            return bad(format!(
                "sync.workers = {} must be between 1 and 32",
                self.sync.workers
            ));
        }
        if let Some(d) = self
            .sync
            .prune_disposable
            .iter()
            .find(|d| d.is_empty() || *d == "." || *d == ".." || d.contains(['/', '\\']))
        {
            return bad(format!(
                "sync.prune_disposable entry {d:?} must be a plain file or directory name"
            ));
        }
        for g in &self.groups {
            // Group names are directory names under the root.
            if g.name.is_empty() || g.name.starts_with('.') || g.name.contains(['/', '\\']) {
                return bad(format!(
                    "group name {:?} must be a plain directory name",
                    g.name
                ));
            }
            let mut routes = vec![("", g.route(true))];
            if let Some(p) = &g.public {
                routes.push(("public.", p.clone()));
            }
            for (pfx, r) in routes {
                if !self.providers.contains_key(&r.primary) {
                    return bad(format!(
                        "group {:?}: unknown {pfx}primary provider {:?}",
                        g.name, r.primary
                    ));
                }
                if let Some(m) = r
                    .mirror_to
                    .iter()
                    .find(|m| !self.providers.contains_key(*m))
                {
                    return bad(format!(
                        "group {:?}: unknown {pfx}mirror provider {m:?}",
                        g.name
                    ));
                }
                if r.mirror_to.contains(&r.primary) {
                    return bad(format!(
                        "group {:?}: {pfx}primary cannot also be a mirror target",
                        g.name
                    ));
                }
            }
            for (p, o) in &g.owners {
                if !self.providers.contains_key(p) {
                    return bad(format!(
                        "group {:?}: owner for unknown provider {p:?}",
                        g.name
                    ));
                }
                if o.trim().is_empty() {
                    return bad(format!("group {:?}: empty owner for {p:?}", g.name));
                }
            }
        }
        if let Some(c) = &self.config_repo
            && !self.providers.contains_key(&c.provider)
        {
            return bad(format!("config_repo: unknown provider {:?}", c.provider));
        }
        let mut seen = std::collections::BTreeSet::new();
        for l in &self.open.launchers {
            if !is_plain_name(&l.name) {
                return bad(format!(
                    "open.launchers: name {:?} must use only letters, digits, '-' or '_'",
                    l.name
                ));
            }
            if !seen.insert(l.name.as_str()) {
                return bad(format!("open.launchers: {:?} is defined twice", l.name));
            }
            if l.command.first().is_none_or(|p| p.trim().is_empty()) {
                return bad(format!("open.launchers: {:?} has no command", l.name));
            }
        }
        if let Some(d) = &self.open.default
            && !seen.contains(d.as_str())
            && !crate::launch::BUILTIN.iter().any(|b| b.name == d)
        {
            return bad(format!("open.default: unknown launcher {d:?}"));
        }
        if self.open.terminal.as_ref().is_some_and(|t| t.is_empty()) {
            return bad("open.terminal must not be empty".into());
        }
        Ok(())
    }
}

/// Letters, digits, `-` and `_` only (and not empty): safe as a ref part, id or file name.
pub fn is_plain_name(s: &str) -> bool {
    !s.is_empty()
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// A group or repo name as one directory under the root, normalized to NFC (how names are
/// stored on disk and in the config), so `Darío` typed decomposed still matches. Any letters are
/// fine; `None` for an empty name, a path separator, a control character or a leading `.`
/// (`.`, `..`, hidden dirs such as `.bare`).
pub fn path_name(s: &str) -> Option<String> {
    use unicode_normalization::UnicodeNormalization;
    let n: String = s.nfc().collect();
    let ok = !n.is_empty()
        && !n.starts_with('.')
        && !n.chars().any(|c| c == '/' || c == '\\' || c.is_control());
    ok.then_some(n)
}

pub fn expand_home(p: &str) -> PathBuf {
    match (p.strip_prefix("~/"), std::env::var_os("HOME")) {
        (Some(rest), Some(home)) => PathBuf::from(home).join(rest),
        _ if p == "~" => std::env::var_os("HOME").map_or_else(|| PathBuf::from(p), PathBuf::from),
        _ => PathBuf::from(p),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FULL: &str = r#"
[machine]
name = "desktop"
[root]
path = "~/Workspace"
[providers.gitea-main]
kind = "gitea"
url = "https://git.example.com"
[providers.github]
kind = "github"
[[groups]]
name = "work"
primary = "gitea-main"
mirror_to = ["github"]
[sync]
fetch_interval_s = 30
[config_repo]
provider = "gitea-main"
name = "grove-config"
"#;

    #[test]
    fn parses_full_config_with_defaults() {
        let c = Config::parse(FULL).unwrap();
        assert_eq!(c.machine.name, "desktop");
        assert_eq!(c.groups[0].layout, Layout::BareWorktrees);
        assert!(c.groups[0].auto_materialize);
        assert_eq!(c.sync.fetch_interval_s, 30);
        assert_eq!(c.sync.snapshot_debounce_ms, 2000);
        assert_eq!(c.providers["github"].kind, ProviderKind::Github);
    }

    #[test]
    fn minimal_config_is_valid() {
        let c = Config::parse("[machine]\nname=\"a\"\n[root]\npath=\"/x\"\n").unwrap();
        assert!(c.groups.is_empty());
        assert_eq!(c.root_path(), PathBuf::from("/x"));
    }

    #[test]
    fn path_names_accept_unicode_letters_in_nfc() {
        let nfc = "Dar\u{ed}o";
        let nfd = "Dari\u{301}o";
        assert_eq!(path_name(nfc).as_deref(), Some(nfc));
        assert_eq!(path_name(nfd).as_deref(), Some(nfc));
        assert_eq!(path_name("clawdito").as_deref(), Some("clawdito"));
        assert_eq!(
            path_name("dariosevilla.es").as_deref(),
            Some("dariosevilla.es")
        );
        for bad in [
            "", ".", "..", ".bare", "a/b", "a\\b", "a\nb", "a\u{0}b", "a\u{7f}b",
        ] {
            assert_eq!(path_name(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn prune_merged_defaults_on_and_disposable_names_are_plain() {
        let base = "[machine]\nname=\"m\"\n[root]\npath=\"/x\"\n";
        let c = Config::parse(base).unwrap();
        assert!(c.sync.prune_merged);
        assert!(c.sync.prune_disposable.iter().any(|d| d == "target"));
        assert!(
            c.sync
                .protected_branches()
                .iter()
                .any(|b| b == "development")
        );
        let own = format!("{base}[sync]\nprune_merged=false\nprune_disposable=[\"out\"]\n");
        let c = Config::parse(&own).unwrap();
        assert!(!c.sync.prune_merged);
        assert_eq!(c.sync.prune_disposable, vec!["out".to_string()]);
        let t = format!("{base}[sync]\nprune_protected=[\"release\"]\n");
        let p = Config::parse(&t).unwrap().sync.protected_branches();
        assert!(p.iter().any(|b| b == "release") && p.iter().any(|b| b == "main"));
        for bad in ["\"\"", "\"a/b\"", "\"..\""] {
            let t = format!("{base}[sync]\nprune_disposable=[{bad}]\n");
            assert!(Config::parse(&t).is_err(), "{bad}");
        }
    }

    #[test]
    fn purged_dir_defaults_and_must_not_be_a_group() {
        let base = "[machine]\nname=\"a\"\n[root]\npath=\"/x\"\n[providers.p]\nkind=\"github\"\n";
        assert_eq!(Config::parse(base).unwrap().sync.purged_dir, "Purged");
        let off = format!("{base}[sync]\npurged_dir=\"\"\n");
        assert_eq!(Config::parse(&off).unwrap().sync.purged_dir, "");
        for bad in [
            format!("{base}[sync]\npurged_dir=\"a/b\"\n"),
            format!("{base}[sync]\npurged_dir=\".x\"\n"),
            format!("{base}[[groups]]\nname=\"Purged\"\nprimary=\"p\"\n"),
        ] {
            assert!(
                matches!(Config::parse(&bad), Err(ConfigError::Invalid(_))),
                "{bad}"
            );
        }
    }

    #[test]
    fn rejects_unsafe_machine_name() {
        for n in ["", "a/b", "a b", "a..b"] {
            let t = format!("[machine]\nname=\"{n}\"\n[root]\npath=\"/x\"\n");
            assert!(
                matches!(Config::parse(&t), Err(ConfigError::Invalid(_))),
                "{n:?}"
            );
        }
    }

    #[test]
    fn rejects_unknown_providers_and_self_mirror() {
        let base = "[machine]\nname=\"a\"\n[root]\npath=\"/x\"\n[providers.p]\nkind=\"gitea\"\n";
        let unknown = format!("{base}[[groups]]\nname=\"g\"\nprimary=\"nope\"\n");
        assert!(matches!(
            Config::parse(&unknown),
            Err(ConfigError::Invalid(_))
        ));
        let selfm = format!("{base}[[groups]]\nname=\"g\"\nprimary=\"p\"\nmirror_to=[\"p\"]\n");
        assert!(matches!(
            Config::parse(&selfm),
            Err(ConfigError::Invalid(_))
        ));
    }

    #[test]
    fn snapshot_policy_defaults_to_private_only_and_groups_override() {
        let c = Config::parse(FULL).unwrap();
        assert_eq!(c.sync.snapshots, SnapshotPolicy::PrivateOnly);
        assert_eq!(c.snapshot_policy("work"), SnapshotPolicy::PrivateOnly);
        assert_eq!(c.snapshot_policy("unknown"), SnapshotPolicy::PrivateOnly);
        let t = FULL
            .replace(
                "fetch_interval_s = 30",
                "fetch_interval_s = 30\nsnapshots = \"none\"",
            )
            .replace(
                "mirror_to = [\"github\"]",
                "mirror_to = [\"github\"]\nsnapshots = \"all\"",
            );
        let c = Config::parse(&t).unwrap();
        assert_eq!(c.snapshot_policy("work"), SnapshotPolicy::All);
        assert_eq!(c.snapshot_policy("other"), SnapshotPolicy::None);
        let again = toml::to_string_pretty(&c).unwrap();
        assert_eq!(Config::parse(&again).unwrap(), c);
    }

    #[test]
    fn rejects_unknown_snapshot_policy_and_bad_group_names() {
        let bad = FULL.replace("fetch_interval_s = 30", "snapshots = \"public\"");
        assert!(matches!(Config::parse(&bad), Err(ConfigError::Parse(_))));
        for n in ["a/b", ".hidden", ""] {
            let t = FULL.replace("name = \"work\"", &format!("name = \"{n}\""));
            assert!(
                matches!(Config::parse(&t), Err(ConfigError::Invalid(_))),
                "{n:?}"
            );
        }
    }

    const ROUTED: &str = r#"
[machine]
name = "a"
[root]
path = "/x"
[providers.gitea]
kind = "gitea"
[providers.github]
kind = "github"
[[groups]]
name = "g"
primary = "gitea"
owners = { gitea = "Org", github = "org-gh" }
[groups.public]
primary = "github"
mirror_to = ["gitea"]
"#;

    #[test]
    fn routes_by_visibility_and_resolves_owners() {
        let c = Config::parse(ROUTED).unwrap();
        let g = &c.groups[0];
        let private = g.route(true);
        assert_eq!(
            (private.primary.as_str(), private.mirror_to.len()),
            ("gitea", 0)
        );
        let public = g.route(false);
        assert_eq!(public.primary, "github");
        assert_eq!(public.mirror_to, vec!["gitea".to_string()]);
        assert_eq!(g.owner("gitea"), Some("Org"));
        assert_eq!(g.owner("nope"), None);
        // Without a public route both visibilities use the base route.
        let plain = Config::parse(FULL).unwrap();
        assert_eq!(plain.groups[0].route(false), plain.groups[0].route(true));
        // Round-trips through save's serializer.
        let text = toml::to_string_pretty(&c).unwrap();
        assert_eq!(Config::parse(&text).unwrap(), c);
    }

    #[test]
    fn rejects_bad_public_routes_and_owners() {
        for (from, to) in [
            (
                "primary = \"github\"\nmirror_to",
                "primary = \"nope\"\nmirror_to",
            ),
            ("mirror_to = [\"gitea\"]", "mirror_to = [\"github\"]"),
            ("mirror_to = [\"gitea\"]", "mirror_to = [\"nope\"]"),
            ("github = \"org-gh\"", "nope = \"x\""),
            ("github = \"org-gh\"", "github = \" \""),
        ] {
            let t = ROUTED.replace(from, to);
            assert_ne!(t, ROUTED, "{from:?} not found");
            assert!(
                matches!(Config::parse(&t), Err(ConfigError::Invalid(_))),
                "{to:?}"
            );
        }
    }

    #[test]
    fn rejects_bad_syntax_and_unknown_kind() {
        assert!(matches!(Config::parse("["), Err(ConfigError::Parse(_))));
        let t = "[machine]\nname=\"a\"\n[root]\npath=\"/x\"\n[providers.p]\nkind=\"gitlab\"\n";
        assert!(matches!(Config::parse(t), Err(ConfigError::Parse(_))));
    }

    #[test]
    fn open_section_round_trips_and_is_validated() {
        let base = "[machine]\nname=\"a\"\n[root]\npath=\"/x\"\n";
        let c = Config::parse(base).unwrap();
        assert!(c.open.is_empty());
        assert!(!toml::to_string(&c).unwrap().contains("[open]"));
        let t = format!(
            "{base}[open]\ndefault=\"nvim\"\nterminal=[\"foot\"]\n\
             [[open.launchers]]\nname=\"nvim\"\ncommand=[\"nvim\",\".\"]\nterminal=true\n"
        );
        let c = Config::parse(&t).unwrap();
        assert_eq!(c.open.launchers[0].command, ["nvim", "."]);
        assert!(c.open.launchers[0].terminal);
        assert_eq!(Config::parse(&toml::to_string(&c).unwrap()).unwrap(), c);
        // A built-in can be the default without being redefined.
        assert!(Config::parse(&format!("{base}[open]\ndefault=\"zed\"\n")).is_ok());
        for bad in [
            "[open]\ndefault=\"nope\"\n",
            "[open]\nterminal=[]\n",
            "[[open.launchers]]\nname=\"a b\"\ncommand=[\"x\"]\n",
            "[[open.launchers]]\nname=\"a\"\ncommand=[]\n",
            "[[open.launchers]]\nname=\"a\"\ncommand=[\"x\"]\n[[open.launchers]]\nname=\"a\"\ncommand=[\"y\"]\n",
        ] {
            assert!(
                matches!(
                    Config::parse(&format!("{base}{bad}")),
                    Err(ConfigError::Invalid(_))
                ),
                "{bad}"
            );
        }
    }

    #[test]
    fn provider_protocol_defaults_to_https_and_is_validated() {
        let t = |p: &str| {
            format!(
                "[machine]\nname=\"a\"\n[root]\npath=\"/x\"\n[providers.p]\nkind=\"gitea\"\n{p}"
            )
        };
        assert_eq!(
            Config::parse(&t("")).unwrap().providers["p"].protocol,
            Protocol::Https
        );
        let c = Config::parse(&t("protocol=\"ssh\"\n")).unwrap();
        assert_eq!(c.providers["p"].protocol, Protocol::Ssh);
        assert!(toml::to_string(&c).unwrap().contains("protocol = \"ssh\""));
        assert!(Config::parse(&t("protocol=\"git\"\n")).is_err());
    }
}
