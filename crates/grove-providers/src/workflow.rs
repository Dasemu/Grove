//! Onboarding, new-repo, import and bootstrap flows (Phase 4), shared by the CLI and the daemon
//! (auto-clone, Phase 9).

use crate::{MirrorSpec, NewRepo, Provider, PullMirrorSpec, RemoteRepo, build, token, url};
use anyhow::{Context, Result, bail};
use grove_core::config::{
    Config, Group, Layout, Machine, Protocol, Provider as ProviderCfg, ProviderKind, Root,
};
use grove_core::git::Git;
use grove_core::registry::{
    Entry, Initial, Registry, clone_bare_layout, init_bare_layout_with, push_branches,
};
use std::fs;
use std::path::{Path, PathBuf};

pub struct Forge {
    pub api: Box<dyn Provider>,
    pub login: String,
    /// API token (also used to authorise mirrors that read from this forge).
    pub token: String,
    /// Git environment that authenticates HTTPS operations with the stored token.
    pub git_env: Vec<(String, String)>,
    pub protocol: Protocol,
    pub cfg: ProviderCfg,
}

impl Forge {
    /// The URL local git uses for `r` with this provider's protocol. The repo name must be a
    /// plain directory name and both URLs the forge reports must be https/ssh URLs on the
    /// provider's own host: credentials never go anywhere else.
    pub fn clone_url(&self, r: &RemoteRepo) -> Result<String> {
        let host = url::provider_host(&self.cfg);
        url::check_repo_name(&r.name)?;
        for u in [&r.clone_url, &r.ssh_url] {
            if !u.is_empty() {
                url::check_git_url(u, &host)?;
            }
        }
        Ok(r.git_url(self.protocol)?.to_string())
    }

    /// The canonical https URL stored in the registry for `r`.
    pub fn registry_url(&self, r: &RemoteRepo) -> Result<String> {
        url::canonical_https(&self.cfg, &r.clone_url)
            .with_context(|| format!("no canonical URL for {}/{}", r.owner, r.name))
    }
}

pub fn connect(cfg: &Config, id: &str) -> Result<Forge> {
    let pc = cfg
        .providers
        .get(id)
        .with_context(|| format!("provider {id:?} is not in the config"))?;
    let (tok, _) = token::resolve(id, pc)?;
    let api = build(pc, tok.clone());
    let login = api.test_connection()?;
    let git_env = if pc.protocol == Protocol::Ssh {
        // The user's SSH keys/agent authenticate; never prompt.
        ssh_env()
    } else {
        match pc.kind {
            ProviderKind::Gitea | ProviderKind::Forgejo => vec![
                ("GIT_CONFIG_COUNT".into(), "1".into()),
                ("GIT_CONFIG_KEY_0".into(), "http.extraHeader".into()),
                (
                    "GIT_CONFIG_VALUE_0".into(),
                    format!("Authorization: token {tok}"),
                ),
                ("GIT_TERMINAL_PROMPT".into(), "0".into()),
            ],
            // GitHub git-over-HTTPS takes the token as Basic auth (any user name works).
            ProviderKind::Github => vec![
                ("GIT_CONFIG_COUNT".into(), "1".into()),
                ("GIT_CONFIG_KEY_0".into(), "http.extraHeader".into()),
                (
                    "GIT_CONFIG_VALUE_0".into(),
                    format!(
                        "Authorization: Basic {}",
                        base64(&format!("x-access-token:{tok}"))
                    ),
                ),
                ("GIT_TERMINAL_PROMPT".into(), "0".into()),
            ],
        }
    };
    Ok(Forge {
        api,
        login,
        token: tok,
        git_env,
        protocol: pc.protocol,
        cfg: pc.clone(),
    })
}

/// Git environment for SSH remotes: the user's keys/agent authenticate and nothing prompts.
/// `BatchMode` is only forced when the user has no ssh command of their own.
fn ssh_env() -> Vec<(String, String)> {
    let mut env = grove_core::git::noninteractive_env();
    if !grove_core::git::has_custom_ssh() {
        env.push(("GIT_SSH_COMMAND".into(), "ssh -o BatchMode=yes".into()));
    }
    env
}

/// The group's owner on `provider`, or `None` when that is the authenticated user itself
/// (personal repos use `/user/repos`, not the org endpoint).
fn org_owner(grp: &Group, provider: &str, login: &str) -> Option<String> {
    grp.owner(provider)
        .filter(|o| !o.eq_ignore_ascii_case(login))
        .map(str::to_string)
}

/// Standard base64 with padding (enough for an auth header; avoids a dependency).
fn base64(s: &str) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for c in s.as_bytes().chunks(3) {
        let n = (c[0] as u32) << 16
            | (*c.get(1).unwrap_or(&0) as u32) << 8
            | *c.get(2).unwrap_or(&0) as u32;
        for i in 0..4 {
            if i <= c.len() {
                out.push(T[(n >> (18 - 6 * i) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

fn group<'a>(cfg: &'a Config, name: &str) -> Result<&'a Group> {
    cfg.groups
        .iter()
        .find(|g| g.name == name)
        .with_context(|| format!("group {name:?} is not in the config"))
}

fn with_env(g: Git, envs: &[(String, String)]) -> Git {
    envs.iter().fold(g, |g, (k, v)| g.with_env(k, v))
}

pub struct InitArgs {
    pub machine: String,
    pub root: String,
    pub provider: String,
    pub kind: ProviderKind,
    pub url: Option<String>,
    pub protocol: Protocol,
    pub group: String,
    pub config_repo: Option<String>,
}

pub fn init(path: &Path, a: InitArgs, force: bool) -> Result<Config> {
    if path.exists() && !force {
        bail!(
            "{} already exists (use --force to overwrite)",
            path.display()
        );
    }
    let mut providers = std::collections::BTreeMap::new();
    providers.insert(
        a.provider.clone(),
        ProviderCfg {
            kind: a.kind,
            protocol: a.protocol,
            url: a.url,
        },
    );
    let cfg = Config {
        machine: Machine { name: a.machine },
        root: Root { path: a.root },
        providers,
        groups: vec![Group {
            name: a.group,
            primary: a.provider.clone(),
            mirror_to: vec![],
            layout: Layout::BareWorktrees,
            auto_materialize: true,
            snapshots: None,
            owners: Default::default(),
            public: None,
            auto_clone: None,
            auto_clone_exclude: vec![],
            template: None,
            default_files: None,
            default_branch: None,
            branches: vec![],
        }],
        sync: Default::default(),
        open: Default::default(),
        config_repo: a.config_repo.map(|name| grove_core::config::ConfigRepo {
            provider: a.provider,
            name,
        }),
    };
    // Validate by round-tripping through the parser before writing anything.
    let text = toml::to_string_pretty(&cfg)?;
    Config::parse(&text)?;
    cfg.save(path)?;
    Ok(cfg)
}

pub fn login(cfg: &Config, id: &str, tok: &str) -> Result<String> {
    let pc = cfg
        .providers
        .get(id)
        .with_context(|| format!("provider {id:?} is not in the config"))?;
    let who = build(pc, tok.to_string()).test_connection()?;
    // Keep the secret out of the store when the env override is in use.
    token::set(id, tok)?;
    Ok(who)
}

/// Creates the remote repo, the local bare layout, the mirrors and the registry entry.
pub fn new_repo(cfg: &Config, group_name: &str, name: &str, private: bool) -> Result<PathBuf> {
    new_repo_with(
        cfg,
        group_name,
        name,
        private,
        &TemplateChoice::Configured,
        true,
    )
}

/// Which template a new repo starts from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TemplateChoice {
    /// The group's `template`, else `sync.template`, else none.
    Configured,
    /// This git URL.
    Url(String),
    /// An empty first commit.
    None,
}

/// The template URL a new repo of `grp` uses (group first, then the global default).
pub fn template_of(cfg: &Config, grp: &Group) -> Option<String> {
    grp.template
        .clone()
        .or_else(|| cfg.sync.template.clone())
        .filter(|t| !t.trim().is_empty())
}

/// The directory of default files new repos of `grp` get in their first commit: the group's
/// `default_files`, else `sync.default_files`, else `default-files/` next to the default config
/// file when that exists. `""` turns them off; a configured directory that is missing is an
/// error, so a typo does not silently create repos without them.
pub fn default_files_of(cfg: &Config, grp: &Group) -> Result<Option<PathBuf>> {
    let set = grp
        .default_files
        .as_deref()
        .or(cfg.sync.default_files.as_deref())
        .map(str::trim);
    match set {
        Some("") => Ok(None),
        Some(p) => {
            let dir = grove_core::config::expand_home(p);
            if !dir.is_dir() {
                bail!("default files directory {} does not exist", dir.display());
            }
            Ok(Some(dir))
        }
        None => Ok(Config::default_path()
            .and_then(|p| p.parent().map(|d| d.join("default-files")))
            .filter(|d| d.is_dir())),
    }
}

/// Creates the repo on the group's forge with the group's rules: owner, mirrors, template,
/// default files (unless `default_files` is false), default branch and extra branches.
pub fn new_repo_with(
    cfg: &Config,
    group_name: &str,
    name: &str,
    private: bool,
    template: &TemplateChoice,
    default_files: bool,
) -> Result<PathBuf> {
    let grp = group(cfg, group_name)?;
    url::check_repo_name(name)?;
    let dir = cfg.root_path().join(&grp.name).join(name);
    if dir.exists() {
        bail!("{} already exists", dir.display());
    }
    let template_url = match template {
        TemplateChoice::Configured => template_of(cfg, grp),
        TemplateChoice::Url(u) => Some(u.clone()),
        TemplateChoice::None => None,
    };
    // Fetch the template before anything is created on the forge: a bad template URL must not
    // leave an empty repo behind.
    let defaults = if default_files {
        default_files_of(cfg, grp)?
    } else {
        None
    };
    let staged = match (&template_url, &defaults) {
        (Some(u), _) => Some(fetch_template(cfg, u)?),
        (None, Some(_)) => Some(Staged {
            dir: stage_dir("defaults")?,
            branch: None,
        }),
        (None, None) => None,
    };
    if let (Some(s), Some(d)) = (&staged, &defaults)
        && let Err(e) = copy_tree(d, &s.dir)
    {
        let _ = fs::remove_dir_all(&s.dir);
        return Err(e.context(format!(
            "cannot copy the default files from {}",
            d.display()
        )));
    }
    let res = (|| -> Result<PathBuf> {
        let route = grp.route(private);
        let primary = connect(cfg, &route.primary)?;
        let remote = primary.api.create_repo(&NewRepo {
            name: name.into(),
            owner: org_owner(grp, &route.primary, &primary.login),
            private,
            description: String::new(),
        })?;
        println!(
            "created {}/{} on {}",
            remote.owner, remote.name, route.primary
        );
        let branch = grp
            .default_branch
            .clone()
            .or_else(|| staged.as_ref().and_then(|s| s.branch.clone()))
            .unwrap_or_else(|| "main".into());
        if let Some(s) = &staged {
            fill_placeholders(
                &s.dir,
                &[
                    ("name", name.to_string()),
                    ("namespace", grp.name.clone()),
                    ("owner", remote.owner.clone()),
                    ("default_branch", branch.clone()),
                    ("year", today()[..4].to_string()),
                    ("date", today()),
                ],
            )?;
        }
        let local_url = primary.clone_url(&remote)?;
        let registry_url = primary.registry_url(&remote)?;
        let init = Initial {
            branch: branch.clone(),
            extra_branches: grp.branches.clone(),
            tree_from: staged.as_ref().map(|s| s.dir.clone()),
            message: match (&template_url, &defaults) {
                (Some(u), _) => format!("chore: initial commit from template {u}"),
                (None, Some(_)) => "chore: initial commit with default files".into(),
                (None, None) => "chore: initial commit".into(),
            },
        };
        let wt = init_bare_layout_with(&dir, &local_url, &init)?;
        let mut branches = vec![branch.clone()];
        branches.extend(grp.branches.iter().filter(|b| **b != branch).cloned());
        push_branches(&dir, &primary.git_env, &branches)?;
        println!(
            "pushed {} ({}); worktree {}",
            branches.join(", "),
            match (template_url.is_some(), defaults.is_some()) {
                (true, true) => "from the template, with default files",
                (true, false) => "from the template",
                (false, true) => "with default files",
                (false, false) => "empty initial commit",
            },
            wt.display()
        );
        if branch != "main" || !grp.branches.is_empty() {
            let client = crate::forge::Client::new(&primary.cfg, primary.token.clone());
            if let Err(e) = client.set_default_branch(&remote.owner, &remote.name, &branch) {
                println!("warning: could not make {branch} the default branch on the forge: {e}");
            }
        }

        for mid in &route.mirror_to {
            match configure_mirror(cfg, grp, &primary, &remote, mid) {
                Ok(()) => println!("mirror to {mid} configured"),
                Err(e) => println!("warning: mirror to {mid} not configured: {e}"),
            }
        }
        register(
            cfg,
            &Entry {
                group: grp.name.clone(),
                name: name.into(),
                url: registry_url,
            },
        )?;
        Ok(wt)
    })();
    if let Some(s) = staged {
        let _ = fs::remove_dir_all(&s.dir);
    }
    res
}

/// A template checked out without history, ready to become a first commit.
struct Staged {
    dir: PathBuf,
    /// The template's own default branch.
    branch: Option<String>,
}

/// Shallow-clones `u` into a temporary directory and drops its `.git`. A URL on a configured
/// provider is fetched with that provider's credentials; any other URL without credentials.
fn fetch_template(cfg: &Config, u: &str) -> Result<Staged> {
    let dir = stage_path("template")?;
    let base = dir
        .parent()
        .context("staging dir has no parent")?
        .to_path_buf();
    let env = match provider_for_url(cfg, u) {
        Some((pid, _)) => connect(cfg, pid)
            .map(|f| f.git_env)
            .unwrap_or_else(|_| grove_core::git::noninteractive_env()),
        None => grove_core::git::noninteractive_env(),
    };
    with_env(Git::new(&base), &env)
        .run(&["clone", "-q", "--depth", "1", u, &dir.to_string_lossy()])
        .with_context(|| format!("cannot fetch the template {u}"))?;
    let branch = Git::new(&dir)
        .probe(&["symbolic-ref", "--short", "HEAD"])
        .ok()
        .flatten();
    fs::remove_dir_all(dir.join(".git"))?;
    Ok(Staged { dir, branch })
}

/// A fresh path under the state dir's `tmp/` for staging a first commit (not created).
fn stage_path(kind: &str) -> Result<PathBuf> {
    let base = Config::state_dir()
        .context("cannot determine state dir")?
        .join("tmp");
    fs::create_dir_all(&base)?;
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    Ok(base.join(format!("{kind}-{stamp}")))
}

/// [`stage_path`], created empty.
fn stage_dir(kind: &str) -> Result<PathBuf> {
    let dir = stage_path(kind)?;
    fs::create_dir(&dir)?;
    Ok(dir)
}

/// Copies the files under `src` into `dst`, replacing what is already there (a template's
/// file of the same name), keeping permissions (executable hooks) and symlinks. `.git`
/// directories are skipped.
pub fn copy_tree(src: &Path, dst: &Path) -> Result<()> {
    fs::create_dir_all(dst)?;
    for e in fs::read_dir(src)?.filter_map(std::result::Result::ok) {
        let (from, to) = (e.path(), dst.join(e.file_name()));
        let ft = e.file_type()?;
        if ft.is_dir() && e.file_name() == ".git" {
            continue;
        }
        // Make room when the kinds differ (a template file where a default dir goes, ...).
        if let Ok(m) = fs::symlink_metadata(&to)
            && (m.is_dir() != ft.is_dir() || m.file_type().is_symlink() || ft.is_symlink())
        {
            if m.is_dir() {
                fs::remove_dir_all(&to)?;
            } else {
                fs::remove_file(&to)?;
            }
        }
        if ft.is_dir() {
            copy_tree(&from, &to)?;
        } else if ft.is_symlink() {
            std::os::unix::fs::symlink(fs::read_link(&from)?, &to)?;
        } else if ft.is_file() {
            fs::copy(&from, &to)?;
        }
    }
    Ok(())
}

/// Replaces `{{key}}` with its value in every text file under `dir` (files over 1 MiB and
/// binary files are left alone).
pub fn fill_placeholders(dir: &Path, vars: &[(&str, String)]) -> Result<()> {
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in fs::read_dir(&d)?.filter_map(std::result::Result::ok) {
            let p = e.path();
            let ft = e.file_type()?;
            if ft.is_dir() {
                if e.file_name() != ".git" {
                    stack.push(p);
                }
                continue;
            }
            if !ft.is_file() || e.metadata()?.len() > 1024 * 1024 {
                continue;
            }
            let bytes = fs::read(&p)?;
            if bytes.contains(&0) {
                continue;
            }
            let Ok(text) = String::from_utf8(bytes) else {
                continue;
            };
            if !text.contains("{{") {
                continue;
            }
            let mut out = text.clone();
            for (k, v) in vars {
                out = out.replace(&format!("{{{{{k}}}}}"), v);
            }
            if out != text {
                fs::write(&p, out)?;
            }
        }
    }
    Ok(())
}

/// Today's date (UTC) as `YYYY-MM-DD`.
fn today() -> String {
    let t = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64);
    // Civil from days (Howard Hinnant).
    let z = t.div_euclid(86_400) + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}-{m:02}-{d:02}")
}

/// Mirrors `remote` (on `primary`) to `mirror_id`: a push mirror from the primary when it can
/// do that (Gitea/Forgejo), otherwise a pull mirror created on the target (e.g. GitHub -> Gitea).
fn configure_mirror(
    cfg: &Config,
    grp: &Group,
    primary: &Forge,
    remote: &RemoteRepo,
    mirror_id: &str,
) -> Result<()> {
    let m = connect(cfg, mirror_id)?;
    let owner = org_owner(grp, mirror_id, &m.login);
    if primary.api.capabilities().push_mirror {
        let target = m.api.create_repo(&NewRepo {
            name: remote.name.clone(),
            owner,
            private: remote.private,
            description: "Mirror managed by grove".into(),
        })?;
        primary.api.configure_mirror(
            &remote.owner,
            &remote.name,
            &MirrorSpec {
                remote_url: target.clone_url,
                remote_username: m.login.clone(),
                remote_token: m.token.clone(),
                interval: "8h0m0s".into(),
                sync_on_commit: true,
            },
        )?;
    } else {
        // Credentials are only handed to the mirror when the source is private.
        let source_auth = remote
            .private
            .then(|| (primary.login.clone(), primary.token.clone()));
        m.api.create_pull_mirror(&PullMirrorSpec {
            name: remote.name.clone(),
            owner,
            private: remote.private,
            source_url: remote.clone_url.clone(),
            source_auth,
            interval: "8h0m0s".into(),
        })?;
    }
    Ok(())
}

/// Remote repos of one route that belong to the group: owned by `owner` (case-insensitive, as
/// forge logins are) and, when the group splits routes by visibility, of that visibility.
fn select(repos: Vec<RemoteRepo>, owner: &str, private: Option<bool>) -> Vec<RemoteRepo> {
    repos
        .into_iter()
        .filter(|r| r.owner.eq_ignore_ascii_case(owner))
        .filter(|r| private.is_none_or(|p| r.private == p))
        .collect()
}

/// `host/owner/name` (lowercase) of a git remote URL in https, `ssh://` or scp-like form.
fn remote_key(url: &str) -> Option<String> {
    let rest = url.split_once("://").map_or(url, |(_, r)| r);
    let rest = rest.rsplit_once('@').map_or(rest, |(_, r)| r);
    let (host, path) = match rest.split_once(['/', ':']) {
        Some((h, p)) => (h, p),
        None => return None,
    };
    // `host:2222/owner/repo` (ssh with a port): drop the port.
    let path = match path.split_once('/') {
        Some((port, p)) if !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()) => p,
        _ => path,
    };
    let path = path.trim_matches('/').trim_end_matches(".git");
    let (owner, name) = path.rsplit_once('/')?;
    Some(format!("{host}/{owner}/{name}").to_lowercase())
}

/// What is already in a group directory: anything non-empty by lowercase directory name, plain
/// (not yet migrated) clones among them, and the owner/name the `origin` of bare-layout repos
/// points to.
struct Local {
    names: std::collections::HashSet<String>,
    plain: std::collections::HashSet<String>,
    origins: std::collections::HashSet<String>,
}

impl Local {
    fn scan(gdir: &Path) -> Local {
        let mut l = Local {
            names: Default::default(),
            plain: Default::default(),
            origins: Default::default(),
        };
        let Ok(rd) = fs::read_dir(gdir) else { return l };
        for e in rd.filter_map(Result::ok) {
            let p = e.path();
            // An empty directory is free to import into; anything else is somebody's files.
            let non_empty = fs::read_dir(&p).is_ok_and(|mut d| d.next().is_some());
            if !non_empty {
                continue;
            }
            let name = e.file_name().to_string_lossy().to_lowercase();
            l.names.insert(name.clone());
            let bare = p.join(".bare");
            if !bare.exists() {
                if p.join(".git").exists() {
                    l.plain.insert(name);
                }
                continue;
            }
            if let Ok(Some(url)) = Git::new(&bare).probe(&["config", "--get", "remote.origin.url"])
                && let Some(k) = remote_key(&url)
            {
                l.origins.insert(k);
            }
        }
        l
    }

    /// Present when a non-empty directory of that name exists (case-insensitively: forge names
    /// are, and so are many file systems) or an existing repo's origin is this very remote.
    fn has(&self, r: &RemoteRepo) -> bool {
        self.names.contains(&r.name.to_lowercase())
            || [&r.clone_url, &r.ssh_url]
                .iter()
                .filter_map(|u| remote_key(u))
                .any(|k| self.origins.contains(&k))
    }

    /// A plain, not yet migrated clone of that name.
    fn is_plain(&self, r: &RemoteRepo) -> bool {
        self.plain.contains(&r.name.to_lowercase())
    }
}

/// The writable source of `r` when `r` is a read-only pull mirror: the source's forge (which
/// must be a configured provider) and its repo. `Ok(None)` when `r` is no mirror.
fn mirror_source(cfg: &Config, r: &RemoteRepo) -> Result<Option<(Forge, RemoteRepo)>> {
    let Some(src) = &r.mirror_of else {
        return Ok(None);
    };
    let (pid, _) = provider_for_url(cfg, src).with_context(|| {
        format!(
            "{}/{} is a read-only mirror of {src:?}, which is on no configured provider",
            r.owner, r.name
        )
    })?;
    let (owner, name) = url::owner_and_name(src)
        .with_context(|| format!("cannot read owner/name from mirror source {src:?}"))?;
    let f = connect(cfg, pid)?;
    let sr = f.api.get_repo(&owner, &name)?;
    Ok(Some((f, sr)))
}

/// Points `origin` of the repo at `path` to the writable source when it is a read-only pull
/// mirror on a configured provider (pushes to a mirror are refused), then fetches it. Returns
/// the new URL, or `None` when origin is no mirror or on no configured provider.
pub fn repoint_mirror_origin(cfg: &Config, path: &Path) -> Result<Option<String>> {
    let g = Git::new(path);
    let Some(origin) = g.probe(&["config", "--get", "remote.origin.url"])? else {
        return Ok(None);
    };
    let Some((pid, _)) = provider_for_url(cfg, &origin) else {
        return Ok(None);
    };
    let (owner, name) = url::owner_and_name(&origin)
        .with_context(|| format!("cannot read owner/name from origin {origin:?}"))?;
    let here = connect(cfg, pid)?;
    let Some((src, sr)) = mirror_source(cfg, &here.api.get_repo(&owner, &name)?)? else {
        return Ok(None);
    };
    let target = src.clone_url(&sr)?;
    g.run(&["remote", "set-url", "origin", &target])?;
    with_env(Git::new(path), &src.git_env)
        .run(&["fetch", "-q", "origin"])
        .with_context(|| format!("origin repointed to {target}, but fetching it failed"))?;
    Ok(Some(target))
}

/// What a scan of one group's forges found: the connected forges (provider id, forge), the
/// remote repos missing on disk (with the index of their forge), and the plain clones that
/// still need `grove add`.
pub struct Scan {
    pub forges: Vec<(String, Forge)>,
    pub missing: Vec<(RemoteRepo, usize)>,
    pub plain: Vec<RemoteRepo>,
}

/// Lists the group's remote repos (each route of a split group on its own thread) and compares
/// them with what is in `<root>/<group>`.
pub fn scan_group(cfg: &Config, grp: &Group) -> Result<Scan> {
    // (provider id, visibility filter): one side per route.
    let sides = match &grp.public {
        Some(p) => vec![
            (grp.primary.clone(), Some(true)),
            (p.primary.clone(), Some(false)),
        ],
        None => vec![(grp.primary.clone(), None)],
    };
    let gdir = cfg.root_path().join(&grp.name);
    let scanned: Vec<Result<(String, Forge, Vec<RemoteRepo>)>> = std::thread::scope(|sc| {
        let hs: Vec<_> = sides
            .iter()
            .map(|(pid, vis)| {
                sc.spawn(move || {
                    let f = connect(cfg, pid)?;
                    let owner = grp.owner(pid).unwrap_or(&f.login).to_string();
                    let mut repos = select(f.api.list_owner_repos(&owner, &f.login)?, &owner, *vis);
                    repos.retain(|r| {
                        let ok = url::valid_repo_name(&r.name);
                        if !ok {
                            eprintln!(
                                "grove: skipping {}/{}: not a plain directory name",
                                r.owner, r.name
                            );
                        }
                        ok
                    });
                    Ok((pid.clone(), f, repos))
                })
            })
            .collect();
        hs.into_iter()
            .map(|h| {
                h.join()
                    .unwrap_or_else(|_| Err(anyhow::anyhow!("provider scan panicked")))
            })
            .collect()
    });
    let mut out = Scan {
        forges: Vec::new(),
        missing: Vec::new(),
        plain: Vec::new(),
    };
    let local = Local::scan(&gdir);
    for res in scanned {
        let (pid, f, repos) = res?;
        for r in repos {
            if local.is_plain(&r) {
                out.plain.push(r);
            } else if !local.has(&r) && !out.missing.iter().any(|(m, _)| m.name == r.name) {
                out.missing.push((r, out.forges.len()));
            }
        }
        out.forges.push((pid, f));
    }
    Ok(out)
}

/// Clones `r` (listed on `forge`) into `<root>/<group>/<name>` and registers it. A read-only
/// pull mirror is cloned from its writable source instead, under the mirror's name. Returns a
/// note for the user when the source was used.
pub fn clone_into_group(
    cfg: &Config,
    grp: &Group,
    forge: &Forge,
    r: &RemoteRepo,
) -> Result<Option<String>> {
    let w = &r.name;
    let gdir = cfg.root_path().join(&grp.name);
    let mut note = None;
    let source;
    let (forge, src) = match mirror_source(cfg, r)? {
        Some(s) => {
            source = s;
            if source.1.private != r.private {
                bail!(
                    "{}/{} is a mirror of {}/{}, whose visibility differs; import the source by hand",
                    r.owner,
                    r.name,
                    source.1.owner,
                    source.1.name
                );
            }
            note = Some(format!(
                "{}/{} is a read-only mirror; cloned its source {}/{}",
                r.owner, r.name, source.1.owner, source.1.name
            ));
            (&source.0, &source.1)
        }
        None => (forge, r),
    };
    let url = forge.clone_url(src)?;
    let dir = gdir.join(w);
    // Refuses a non-empty directory and cleans up after itself on failure.
    clone_bare_layout(&url, &dir, &forge.git_env)?;
    register(
        cfg,
        &Entry {
            group: grp.name.clone(),
            name: w.clone(),
            url: forge.registry_url(src)?,
        },
    )?;
    Ok(note)
}

/// Lists the group's remote repos that are not on disk; clones the named ones.
pub fn import(cfg: &Config, group_name: &str, wanted: &[String]) -> Result<()> {
    let grp = group(cfg, group_name)?;
    let gdir = cfg.root_path().join(&grp.name);
    let Scan {
        forges,
        missing,
        plain,
    } = scan_group(cfg, grp)?;
    if wanted.is_empty() {
        println!("repos of group {} not yet in {}:", grp.name, gdir.display());
        for (r, i) in &missing {
            println!(
                "  {}/{} on {}{}",
                r.owner,
                r.name,
                forges[*i].0,
                if r.private { " (private)" } else { "" }
            );
        }
        if !plain.is_empty() {
            println!("already here as plain clones (not migrated: use `grove add <path>`):");
            for r in &plain {
                println!("- {}/{}", r.owner, r.name);
            }
        }
        println!("run `grove import {group_name} <name>...` to clone them");
        return Ok(());
    }
    // One broken repo must not stop the others: collect failures and report them at the end.
    let mut failed: Vec<String> = Vec::new();
    for w in wanted {
        let Some((r, i)) = missing.iter().find(|(r, _)| &r.name == w) else {
            if plain.iter().any(|r| &r.name == w) {
                println!("FAILED {w}: local clone, not migrated; use `grove add`");
            } else {
                println!("FAILED {w}: not a remote repo missing locally");
            }
            failed.push(w.clone());
            continue;
        };
        match clone_into_group(cfg, grp, &forges[*i].1, r) {
            Ok(note) => {
                if let Some(n) = note {
                    println!("{w}: {n}");
                }
                println!("imported {w} -> {}", gdir.join(w).display());
            }
            Err(e) => {
                println!("FAILED {w}: {e:#}");
                failed.push(w.clone());
            }
        }
    }
    if !failed.is_empty() {
        bail!(
            "{} of {} imports failed: {}",
            failed.len(),
            wanted.len(),
            failed.join(", ")
        );
    }
    Ok(())
}

/// `group/name` of the repos auto-clone leaves alone, from the config repo (empty without one,
/// or when it cannot be read).
pub fn ignored_repos(cfg: &Config) -> Vec<String> {
    if cfg.config_repo.is_none() {
        return Vec::new();
    }
    config_repo_open(cfg, false)
        .and_then(|(dir, _)| read_registry(&dir))
        .map(|r| r.ignored)
        .unwrap_or_default()
}

/// Adds `group/name` to the config repo's ignore list, so auto-clone leaves it alone on every
/// machine. Without a config repo nothing is shared: returns `false`.
pub fn ignore_repo(cfg: &Config, group: &str, name: &str) -> Result<bool> {
    if cfg.config_repo.is_none() {
        return Ok(false);
    }
    let (dir, forge) = config_repo_open(cfg, true)?;
    let mut reg = read_registry(&dir)?;
    let key = format!("{group}/{name}");
    if !reg.ignored.iter().any(|i| i.eq_ignore_ascii_case(&key)) {
        reg.ignored.push(key.clone());
        reg.ignored.sort();
    }
    reg.repos.retain(|e| !(e.group == group && e.name == name));
    fs::write(dir.join("repos.toml"), reg.to_text())?;
    commit_and_push(cfg, &dir, &forge, &format!("ignore {key}"))?;
    Ok(true)
}

/// Takes `group/name` off the ignore list (auto-clone may clone it again).
pub fn unignore_repo(cfg: &Config, group: &str, name: &str) -> Result<bool> {
    if cfg.config_repo.is_none() {
        return Ok(false);
    }
    let (dir, forge) = config_repo_open(cfg, true)?;
    let mut reg = read_registry(&dir)?;
    let key = format!("{group}/{name}");
    let before = reg.ignored.len();
    reg.ignored.retain(|i| !i.eq_ignore_ascii_case(&key));
    if reg.ignored.len() == before {
        return Ok(false);
    }
    fs::write(dir.join("repos.toml"), reg.to_text())?;
    commit_and_push(cfg, &dir, &forge, &format!("unignore {key}"))?;
    Ok(true)
}

/// Whether the group clones new remote repos by itself (group setting, else `sync.auto_clone`).
pub fn auto_clone_on(cfg: &Config, grp: &Group) -> bool {
    grp.auto_clone.unwrap_or(cfg.sync.auto_clone)
}

/// The remote repos of `grp` that auto-clone would clone now: missing on disk, not archived or
/// forks (unless allowed), not excluded by name, not on the ignore list (`group/name`, any case).
pub fn auto_clone_candidates<'a>(
    cfg: &Config,
    grp: &Group,
    scan: &'a Scan,
    ignored: &[String],
) -> Vec<&'a (RemoteRepo, usize)> {
    scan.missing
        .iter()
        .filter(|(r, _)| cfg.sync.auto_clone_archived || !r.archived)
        .filter(|(r, _)| cfg.sync.auto_clone_forks || !r.fork)
        .filter(|(r, _)| {
            !grp.auto_clone_exclude
                .iter()
                .any(|x| x.eq_ignore_ascii_case(&r.name))
        })
        .filter(|(r, _)| {
            let key = format!("{}/{}", grp.name, r.name);
            !ignored.iter().any(|i| i.eq_ignore_ascii_case(&key))
        })
        .collect()
}

// ---- config repo -------------------------------------------------------------------------

fn config_repo_dir() -> Result<PathBuf> {
    Ok(Config::state_dir()
        .context("cannot determine state dir")?
        .join("config-repo"))
}

/// Makes sure the local clone of the config repo exists and is current. Returns its path.
pub fn config_repo_open(cfg: &Config, create: bool) -> Result<(PathBuf, Forge)> {
    let cr = cfg
        .config_repo
        .as_ref()
        .context("no [config_repo] in the config")?;
    let forge = connect(cfg, &cr.provider)?;
    let dir = config_repo_dir()?;
    if !dir.join(".git").exists() {
        let exists = forge
            .api
            .list_repos()?
            .into_iter()
            .find(|r| r.name == cr.name);
        let url = match exists {
            Some(r) => forge.clone_url(&r)?,
            None if create => {
                let r = forge.api.create_repo(&NewRepo {
                    name: cr.name.clone(),
                    owner: None,
                    private: true,
                    description: "grove configuration (managed repos, machines)".into(),
                })?;
                forge.clone_url(&r)?
            }
            None => bail!(
                "config repo {:?} does not exist on {}",
                cr.name,
                cr.provider
            ),
        };
        fs::create_dir_all(dir.parent().unwrap())?;
        let g = with_env(Git::new(dir.parent().unwrap()), &forge.git_env);
        g.run(&["clone", "-q", &url, &dir.to_string_lossy()])?;
    } else {
        // An empty remote has nothing to pull yet.
        let _ = with_env(Git::new(&dir), &forge.git_env).run(&["pull", "-q", "--ff-only"]);
    }
    Ok((dir, forge))
}

fn read_registry(dir: &Path) -> Result<Registry> {
    match fs::read_to_string(dir.join("repos.toml")) {
        Ok(t) => Registry::parse(&t).map_err(anyhow::Error::msg),
        Err(_) => Ok(Registry::default()),
    }
}

pub fn commit_and_push(cfg: &Config, dir: &Path, forge: &Forge, msg: &str) -> Result<()> {
    let g = Git::new(dir)
        .with_env("GIT_AUTHOR_NAME", "grove")
        .with_env("GIT_AUTHOR_EMAIL", "grove@localhost")
        .with_env("GIT_COMMITTER_NAME", "grove")
        .with_env("GIT_COMMITTER_EMAIL", "grove@localhost");
    g.run(&["add", "-A"])?;
    if g.run(&["status", "--porcelain"])?.is_empty() {
        return Ok(());
    }
    let machine = &cfg.machine.name;
    g.run(&["commit", "-q", "-m", &format!("{msg} (from {machine})")])?;
    let branch = g.run(&["rev-parse", "--abbrev-ref", "HEAD"])?;
    with_env(g, &forge.git_env).run(&["push", "-q", "-u", "origin", &branch])?;
    Ok(())
}

fn write_heartbeat(cfg: &Config, dir: &Path) -> Result<()> {
    let m = dir.join("machines");
    fs::create_dir_all(&m)?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let body = serde_json::json!({"machine": cfg.machine.name, "last_registered": now});
    fs::write(
        m.join(format!("{}.json", cfg.machine.name)),
        serde_json::to_string_pretty(&body)?,
    )?;
    Ok(())
}

/// Adds a repo to the config repo, if one is configured (silently skipped otherwise).
pub fn register(cfg: &Config, e: &Entry) -> Result<()> {
    if cfg.config_repo.is_none() {
        return Ok(());
    }
    let (dir, forge) = config_repo_open(cfg, true)?;
    let mut reg = read_registry(&dir)?;
    reg.upsert(e.clone());
    fs::write(dir.join("repos.toml"), reg.to_text())?;
    write_heartbeat(cfg, &dir)?;
    commit_and_push(
        cfg,
        &dir,
        &forge,
        &format!("register {}/{}", e.group, e.name),
    )
}

/// The configured provider whose host `url` is on (first by id when several share a host).
fn provider_for_url<'a>(cfg: &'a Config, url: &str) -> Option<(&'a String, &'a ProviderCfg)> {
    let host = url::url_host(url)?;
    cfg.providers
        .iter()
        .find(|(_, p)| url::provider_host(p).eq_ignore_ascii_case(&host))
}

/// First machine: creates the config repo (if needed) and registers every repo already on disk.
/// Entries hold the canonical https URL; a repo whose origin is on no configured provider is
/// skipped with a warning.
pub fn config_repo_init(cfg: &Config) -> Result<usize> {
    let (dir, forge) = config_repo_open(cfg, true)?;
    let mut reg = read_registry(&dir)?;
    for grp in &cfg.groups {
        let gdir = cfg.root_path().join(&grp.name);
        let Ok(rd) = fs::read_dir(&gdir) else {
            continue;
        };
        for e in rd.filter_map(Result::ok) {
            let bare = e.path().join(".bare");
            if !bare.is_dir() {
                continue;
            }
            let Some(origin) = Git::new(&bare).probe(&["config", "--get", "remote.origin.url"])?
            else {
                continue;
            };
            let name = e.file_name().to_string_lossy().into_owned();
            let Some(canon) =
                provider_for_url(cfg, &origin).and_then(|(_, p)| url::canonical_https(p, &origin))
            else {
                println!(
                    "warning: {}/{name}: origin {origin:?} is on no configured provider; not registered",
                    grp.name
                );
                continue;
            };
            reg.upsert(Entry {
                group: grp.name.clone(),
                name,
                url: canon,
            });
        }
    }
    fs::write(dir.join("repos.toml"), reg.to_text())?;
    write_heartbeat(cfg, &dir)?;
    commit_and_push(cfg, &dir, &forge, "update registry")?;
    Ok(reg.repos.len())
}

/// Where and how to clone a registry entry on this machine: the provider is chosen by the
/// entry's host, the transport by that provider's local `protocol`, the credentials are that
/// provider's. An entry on a host no provider serves is refused (a token never leaves its host).
/// Entries written with ssh or https URLs are both understood.
fn plan_clone(
    cfg: &Config,
    forges: &mut std::collections::HashMap<String, Forge>,
    e: &Entry,
) -> Result<(String, String)> {
    if !url::valid_repo_name(&e.name) || !url::valid_repo_name(&e.group) {
        bail!(
            "refusing entry {}/{}: not plain directory names",
            e.group,
            e.name
        );
    }
    let (pid, pc) = provider_for_url(cfg, &e.url)
        .with_context(|| format!("no configured provider serves the host of {:?}", e.url))?;
    let canon = url::canonical_https(pc, &e.url)
        .with_context(|| format!("cannot read owner/name from {:?}", e.url))?;
    if !forges.contains_key(pid) {
        forges.insert(pid.clone(), connect(cfg, pid)?);
    }
    let forge = &forges[pid];
    let target = match forge.protocol {
        Protocol::Https => {
            url::check_git_url(&canon, &url::provider_host(pc))?;
            canon
        }
        Protocol::Ssh => {
            let (owner, name) = url::owner_and_name(&canon).context("bad registry URL")?;
            forge.clone_url(&forge.api.get_repo(&owner, &name)?)?
        }
    };
    Ok((pid.clone(), target))
}

/// Fresh machine: materializes every repo of the config repo under the root.
pub fn bootstrap(cfg: &Config) -> Result<(usize, usize)> {
    let (dir, forge) = config_repo_open(cfg, false)?;
    let reg = read_registry(&dir)?;
    let (mut done, mut skipped) = (0, 0);
    let mut forges = std::collections::HashMap::new();
    for e in &reg.repos {
        // Names are checked before they are joined to a path.
        if !url::valid_repo_name(&e.name) || !url::valid_repo_name(&e.group) {
            println!("FAILED {}/{}: not plain directory names", e.group, e.name);
            continue;
        }
        let target = cfg.root_path().join(&e.group).join(&e.name);
        if target.join(".bare").exists() {
            skipped += 1;
            continue;
        }
        let res = plan_clone(cfg, &mut forges, e).and_then(|(pid, u)| {
            clone_bare_layout(&u, &target, &forges[&pid].git_env).map_err(Into::into)
        });
        match res {
            Ok(_) => {
                println!("cloned {}/{}", e.group, e.name);
                done += 1;
            }
            Err(err) => println!("FAILED {}/{}: {err:#}", e.group, e.name),
        }
    }
    write_heartbeat(cfg, &dir)?;
    commit_and_push(cfg, &dir, &forge, "machine heartbeat")?;
    Ok((done, skipped))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn r(owner: &str, name: &str, private: bool) -> RemoteRepo {
        RemoteRepo {
            owner: owner.into(),
            name: name.into(),
            private,
            clone_url: format!("u/{name}.git"),
            ssh_url: String::new(),
            default_branch: "main".into(),
            mirror_of: None,
            archived: false,
            fork: false,
        }
    }

    #[test]
    fn placeholders_are_filled_in_text_files_only() {
        let tmp = crate::test_tmp::TempDir::new("grove-placeholders");
        let d = tmp.path();
        fs::create_dir_all(d.join("docs")).unwrap();
        fs::write(
            d.join("README.md"),
            "# {{name}} in {{namespace}} (${{ github.sha }})",
        )
        .unwrap();
        fs::write(d.join("docs/x.txt"), "{{unknown}} {{name}}").unwrap();
        fs::write(d.join("bin"), b"{{name}}\0").unwrap();
        fill_placeholders(d, &[("name", "api".into()), ("namespace", "work".into())]).unwrap();
        assert_eq!(
            fs::read_to_string(d.join("README.md")).unwrap(),
            "# api in work (${{ github.sha }})"
        );
        assert_eq!(
            fs::read_to_string(d.join("docs/x.txt")).unwrap(),
            "{{unknown}} api"
        );
        assert_eq!(fs::read(d.join("bin")).unwrap(), b"{{name}}\0");
    }

    #[test]
    fn default_files_overlay_the_template_keeping_modes_and_links() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = crate::test_tmp::TempDir::new("grove-defaults");
        let (src, dst) = (tmp.path().join("defaults"), tmp.path().join("staged"));
        fs::create_dir_all(src.join(".claude/hooks")).unwrap();
        fs::create_dir_all(src.join(".git")).unwrap();
        fs::write(src.join(".git/HEAD"), "x").unwrap();
        fs::write(src.join(".claude/settings.json"), "{}").unwrap();
        let hook = src.join(".claude/hooks/session-start.sh");
        fs::write(&hook, "#!/bin/sh\n").unwrap();
        fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(src.join("CLAUDE.md"), "# {{name}}\n").unwrap();
        std::os::unix::fs::symlink("CLAUDE.md", src.join("AGENTS.md")).unwrap();
        // The template already has a CLAUDE.md and a file where a default directory goes.
        fs::create_dir_all(&dst).unwrap();
        fs::write(dst.join("CLAUDE.md"), "template\n").unwrap();
        fs::write(dst.join(".claude"), "a file").unwrap();
        fs::write(dst.join("README.md"), "keep\n").unwrap();

        copy_tree(&src, &dst).unwrap();
        assert_eq!(
            fs::read_to_string(dst.join("CLAUDE.md")).unwrap(),
            "# {{name}}\n"
        );
        assert_eq!(fs::read_to_string(dst.join("README.md")).unwrap(), "keep\n");
        assert_eq!(
            fs::read_to_string(dst.join(".claude/settings.json")).unwrap(),
            "{}"
        );
        let mode = fs::metadata(dst.join(".claude/hooks/session-start.sh"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o111, 0o111);
        assert_eq!(
            fs::read_link(dst.join("AGENTS.md")).unwrap(),
            PathBuf::from("CLAUDE.md")
        );
        assert!(!dst.join(".git").exists());
    }

    #[test]
    fn default_files_come_from_the_group_then_the_global_setting() {
        let tmp = crate::test_tmp::TempDir::new("grove-defaults-cfg");
        let (a, b) = (tmp.path().join("a"), tmp.path().join("b"));
        fs::create_dir_all(&a).unwrap();
        fs::create_dir_all(&b).unwrap();
        let mut cfg = Config::parse(
            "[machine]\nname=\"a\"\n[root]\npath=\"/x\"\n[providers.p]\nkind=\"github\"\n[[groups]]\nname=\"g\"\nprimary=\"p\"\n",
        )
        .unwrap();
        cfg.sync.default_files = Some(a.to_string_lossy().into());
        let mut grp = cfg.groups[0].clone();
        assert_eq!(default_files_of(&cfg, &grp).unwrap(), Some(a.clone()));
        grp.default_files = Some(b.to_string_lossy().into());
        assert_eq!(default_files_of(&cfg, &grp).unwrap(), Some(b));
        grp.default_files = Some(String::new());
        assert_eq!(default_files_of(&cfg, &grp).unwrap(), None);
        grp.default_files = Some(tmp.path().join("missing").to_string_lossy().into());
        assert!(default_files_of(&cfg, &grp).is_err());
    }

    #[test]
    fn auto_clone_skips_archived_forks_excluded_and_ignored() {
        let mut cfg = Config::parse(
            "[machine]\nname=\"a\"\n[root]\npath=\"/x\"\n[providers.p]\nkind=\"github\"\n[[groups]]\nname=\"g\"\nprimary=\"p\"\nauto_clone_exclude=[\"Skip\"]\n",
        )
        .unwrap();
        let grp = cfg.groups[0].clone();
        let mut arch = r("o", "old", true);
        arch.archived = true;
        let mut fork = r("o", "fork", true);
        fork.fork = true;
        let scan = Scan {
            forges: Vec::new(),
            missing: vec![
                (r("o", "keep", true), 0),
                (arch, 0),
                (fork, 0),
                (r("o", "skip", true), 0),
                (r("o", "gone", true), 0),
            ],
            plain: Vec::new(),
        };
        let names = |c: &Config| -> Vec<String> {
            auto_clone_candidates(c, &grp, &scan, &["G/Gone".to_string()])
                .iter()
                .map(|(r, _)| r.name.clone())
                .collect()
        };
        assert_eq!(names(&cfg), ["keep"]);
        cfg.sync.auto_clone_archived = true;
        cfg.sync.auto_clone_forks = true;
        assert_eq!(names(&cfg), ["keep", "old", "fork"]);
        assert!(auto_clone_on(&cfg, &grp));
        cfg.sync.auto_clone = false;
        assert!(!auto_clone_on(&cfg, &grp));
    }

    #[test]
    fn remote_key_normalises_every_url_form() {
        let want = Some("github.com/alice/widget".to_string());
        assert_eq!(remote_key("git@github.com:Alice/Widget.git"), want);
        assert_eq!(remote_key("https://github.com/Alice/Widget.git"), want);
        assert_eq!(remote_key("ssh://git@github.com/alice/widget"), want);
        assert_eq!(
            remote_key("ssh://gitea@git.example.es:2222/alice/x.git").as_deref(),
            Some("git.example.es/alice/x")
        );
        assert_eq!(remote_key("nonsense"), None);
    }

    #[test]
    fn local_repos_match_by_name_or_origin_ignoring_case() {
        let _tmp = crate::test_tmp::TempDir::new("grove-local");
        let d = _tmp.path().to_path_buf();
        let _ = fs::remove_dir_all(&d);
        // `widget` (lowercase dir) whose origin is Alice/Widget; `other` with a renamed origin.
        for (dir, origin) in [
            ("widget", "git@github.com:Alice/Widget.git"),
            ("renamed", "git@github.com:me/old-name.git"),
        ] {
            let bare = d.join(dir).join(".bare");
            fs::create_dir_all(&bare).unwrap();
            let g = Git::new(&bare);
            g.run(&["init", "-q", "--bare"]).unwrap();
            g.run(&["remote", "add", "origin", origin]).unwrap();
        }
        // A plain clone and an unrelated non-empty dir count as present; an empty dir does not.
        fs::create_dir_all(d.join("plainrepo/.git")).unwrap();
        fs::create_dir_all(d.join("notes")).unwrap();
        fs::write(d.join("notes/x.txt"), "x").unwrap();
        fs::create_dir_all(d.join("emptydir")).unwrap();
        let l = Local::scan(&d);
        assert!(l.has(&r("me", "PlainRepo", false)) && l.is_plain(&r("me", "plainrepo", false)));
        assert!(l.has(&r("me", "notes", false)) && !l.is_plain(&r("me", "notes", false)));
        assert!(!l.has(&r("me", "emptydir", false)));
        let mut syn = r("Alice", "Widget", false);
        syn.clone_url = "https://github.com/Alice/Widget.git".into();
        assert!(l.has(&syn));
        // Different directory name, same origin.
        let mut moved = r("me", "new-name", false);
        moved.ssh_url = "git@github.com:me/old-name.git".into();
        assert!(l.has(&moved));
        assert!(!l.has(&r("me", "absent", false)));
        let _ = fs::remove_dir_all(&d);
    }

    fn two_provider_cfg() -> Config {
        Config::parse(
            "[machine]\nname=\"m\"\n[root]\npath=\"/x\"\n\
             [providers.gitea]\nkind=\"gitea\"\nurl=\"https://git.example.es\"\nprotocol=\"ssh\"\n\
             [providers.gh]\nkind=\"github\"\n",
        )
        .unwrap()
    }

    #[test]
    fn registry_entries_pick_their_provider_by_host_in_any_url_form() {
        let cfg = two_provider_cfg();
        let id = |u: &str| provider_for_url(&cfg, u).map(|(i, _)| i.as_str());
        assert_eq!(id("https://git.example.es/alice/x.git"), Some("gitea"));
        assert_eq!(
            id("ssh://gitea@git.example.es:2222/alice/x.git"),
            Some("gitea")
        );
        assert_eq!(id("git@github.com:Alice/Widget.git"), Some("gh"));
        assert_eq!(id("https://evil.example/alice/x.git"), None);
    }

    #[test]
    fn a_mirror_of_an_unconfigured_host_is_refused_and_a_plain_repo_is_no_mirror() {
        let cfg = two_provider_cfg();
        assert!(mirror_source(&cfg, &r("me", "x", false)).unwrap().is_none());
        let mut m = r("me", "x", false);
        m.mirror_of = Some("https://evil.example/me/x.git".into());
        let e = mirror_source(&cfg, &m).err().unwrap().to_string();
        assert!(e.contains("read-only mirror"), "{e}");
    }

    #[test]
    fn bootstrap_refuses_entries_on_hosts_no_provider_serves() {
        let cfg = two_provider_cfg();
        let mut forges = std::collections::HashMap::new();
        let entry = |u: &str, n: &str| Entry {
            group: "g".into(),
            name: n.into(),
            url: u.into(),
        };
        let e = plan_clone(
            &cfg,
            &mut forges,
            &entry("https://evil.example/o/r.git", "r"),
        )
        .unwrap_err();
        assert!(e.to_string().contains("no configured provider"), "{e}");
        assert!(forges.is_empty(), "no token lookup for a foreign host");
        let e = plan_clone(
            &cfg,
            &mut forges,
            &entry("https://git.example.es/o/r.git", "../x"),
        )
        .unwrap_err();
        assert!(e.to_string().contains("plain directory names"), "{e}");
    }

    #[test]
    fn base64_matches_rfc4648_vectors() {
        for (i, o) in [
            ("", ""),
            ("f", "Zg=="),
            ("fo", "Zm8="),
            ("foo", "Zm9v"),
            ("foobar", "Zm9vYmFy"),
        ] {
            assert_eq!(base64(i), o);
        }
    }

    #[test]
    fn own_login_is_not_an_org_owner() {
        let mut g: Group = toml::from_str("name='g'\nprimary='p'").unwrap();
        assert_eq!(org_owner(&g, "p", "me"), None);
        g.owners.insert("p".into(), "Me".into());
        assert_eq!(org_owner(&g, "p", "me"), None);
        g.owners.insert("p".into(), "Org".into());
        assert_eq!(org_owner(&g, "p", "me").as_deref(), Some("Org"));
    }

    #[test]
    fn select_filters_by_owner_and_visibility() {
        let all = || {
            vec![
                r("alice", "priv", true),
                r("Alice", "pub", false),
                r("Acme", "org", true),
            ]
        };
        let names = |v: Vec<RemoteRepo>| v.into_iter().map(|r| r.name).collect::<Vec<_>>();
        assert_eq!(names(select(all(), "alice", None)), ["priv", "pub"]);
        assert_eq!(names(select(all(), "alice", Some(true))), ["priv"]);
        assert_eq!(names(select(all(), "ALICE", Some(false))), ["pub"]);
        assert_eq!(names(select(all(), "acme", None)), ["org"]);
    }
}
