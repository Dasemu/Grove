# Phase 9: forge client

Status: **implemented** (M0 to M4). The plan below is kept as written; what was built, how it
was checked and what is not verified are in [Results](#results) at the end. Decisions taken:
Markdown via `pulldown-cmark` (approved), templates are applied by clone + fill (not the forges'
own template generation), auto-clone is on by default, milestones were done in order M0 to M4.

## Goal

Grove becomes the one place to work with every repo, on every forge, organised by namespace:
what the forges' web UIs offer for daily work (repos, code, commits, pull requests, issues,
actions), reached through their APIs, next to the local sync Grove already does. Think of a
desktop client in the spirit of GitHub Desktop, but multi-forge (GitHub, Gitea, Forgejo) and
namespace-first.

Nothing is preconfigured: a fresh install has no providers, no namespaces and no templates.
Every rule comes from the user's config. Example (one possible setup, not a default):

| Namespace | Primary | Owner | Mirror | Visibility |
|---|---|---|---|---|
| `personal` | GitHub | (authenticated user) | Gitea pull mirror | public |
| `work` | Gitea | org `acme` | none | private |
| `client` | GitHub | org `client-org` | none | private |

## Screens

1. **Home: things to attend to**, across all namespaces:
   - open PRs where my review is requested, assigned to me, or authored by me with new activity
     or failing checks;
   - open issues assigned to me, or in my repos without a reply;
   - failing CI on default branches;
   - Grove's own alerts (diverged, error, ahead) from the daemon.
2. **Repositories**: every repo of every namespace (local and remote-only in one list), sorted by
   last activity (remote `pushed_at`/`updated_at`, local commit or snapshot time, whichever is
   newer). Filter by namespace, visibility, "has open PRs". Remote-only repos have a Clone action.
3. **Namespace view**: header (forge, owner, mirror, snapshot policy, template), the namespace's
   repos, its open PRs and issues, and "New repository".
4. **Repository view**, with tabs:
   - *Code*: branch picker, file tree, file view (read-only), README;
   - *Commits*: history per branch, commit detail with its diff;
   - *Pull requests*: list (open/closed), detail with conversation, changed files (diff), checks,
     review (comment / approve / request changes), merge (merge, squash, rebase where allowed),
     create PR from a branch;
   - *Issues*: list, detail with comments, create, comment, close/reopen; labels and assignees later;
   - *Actions*: runs per workflow and branch, status, jobs, log of a job; re-run later;
   - *Local*: today's worktree states and resolve panel, plus changes (stage files, commit
     message, commit, push, new branch, open PR from it).
5. **Accounts**: per provider: login behind the token, where the token comes from (env, keyring,
   `gh`/`tea`), the organisations it can see, its scopes where the forge reports them; log in,
   log out, test.

Out of scope for now: wikis, projects/boards, releases, packages, forge admin settings,
inline review comments on diff lines (whole-PR reviews and comments first).

## Creating a repository with the namespace's rules

`grove new <namespace> <name>` already creates the repo on the right forge under the right owner
and sets up mirrors. Additions:

- **Template per namespace** (`template = "<git url>"` on a group, optional; also a global default).
  A new repo starts from the template's files: the template is cloned, its history dropped, and its
  tree becomes the new repo's first commit. This works whatever forge the template and the
  target are on, unlike the forges' own "generate from template" endpoints, which only work
  within one forge. Placeholders such as `{{name}}`, `{{namespace}}` and `{{year}}` in file contents
  are filled in.
- **Per-namespace defaults**: default branch name, extra branches to create (e.g. `development`),
  description.
- **Example template** shipped in this repo (`contrib/template-example/`): README with
  placeholders, `.gitignore`, `.editorconfig`, a LICENSE stub, a minimal CI workflow. Users copy
  it to their own forge and point `template` at it.
- The name "template" is used on purpose: `grove bootstrap` already means "clone every repo on a
  fresh machine".

## Auto-clone of new remote repositories

Every repo that appears on a namespace's forge must end up cloned at `<root>/<namespace>/<repo>`
on every machine, without running `grove import`. This includes repos created outside Grove, for
example in the forge's web UI. Today the daemon only discovers repos already on disk.

- **Detection**: the daemon lists each namespace's remote repos on a timer
  (`sync.remote_scan_s`, e.g. 300 s, plus "Scan now" in the GUI and `grove daemon scan`). It uses
  the same owner and visibility routing as `grove import`, with ETags so an unchanged list costs
  no rate limit on GitHub. No webhooks: a desktop has no public endpoint.
- **Action**: a repo that is on the forge but not on disk is cloned into the bare layout with
  the code `grove import` uses, which moves from the CLI crate into a library the daemon can call.
  Pull mirrors are never cloned; their source is (existing rule). The clone is registered in the
  config repo and reported in Activity and as a desktop notification.
- **Switch**: `auto_clone` per namespace, with a global default under `[sync]`. The shipped
  default is off, because a namespace pointing at a large organisation would otherwise clone
  hundreds of repos on the first scan. With it on, the first scan clones everything missing, and
  every later scan clones what is new.
- **Skipped**: archived repos (configurable), forks (configurable), and names in
  `auto_clone_exclude`.
- **Removing a repo locally**: the next scan would clone it again. `grove forget <ns>/<repo>`
  (and a GUI action) deletes the local copy after the usual safety checks and adds the repo to an
  ignore list that lives in the config repo, so all machines respect it. A repo deleted or
  archived on the forge goes to `Purged/` as today.
- **Empty repos** (created on the web without a README) have no branch yet: the bare repo is
  created with no worktree, and the worktree appears with the first pushed branch
  (materialize already does this). To verify.

## Architecture

- **`grove-providers` grows into a forge client**: normalised types (`Pull`, `Issue`, `Comment`,
  `Review`, `Commit`, `Diff`, `TreeEntry`, `WorkflowRun`, `Job`, `Account`, `Org`) and trait
  methods for each, implemented for GitHub and Gitea/Forgejo over the existing `ureq` client.
  Missing forge features return `Unsupported` (as mirrors already do), and the GUI hides those actions.
- **The GUI calls the forge client in-process** on worker threads (read and write). Today every
  GUI action runs a `grove` subcommand. That allow-list made sense for the old localhost web
  bridge, but it does not fit a browsing UI with hundreds of requests. Local git work (commit,
  push, branch) goes through `grove-core`, never the shell UI thread.
- **Caching and rate limits**: in-memory cache per request with ETag / `If-None-Match` (a 304 from
  GitHub does not count against the rate limit), short TTLs, explicit refresh. The home page is built
  from search endpoints (GitHub `search/issues`, Gitea `repos/issues/search`), not one request per repo.
- **Daemon config reload** (DECISIONS 10): an IPC `reload` command that the CLI and GUI call
  after saving the config. It is a prerequisite, because namespaces and providers are edited
  from the app.
- **UI code**: `app.slint` (1600 lines) is split into one file per screen before the screens grow.
- **Text rendering**: diffs and logs in a monospace view, coloured per line (add/remove/hunk).
  Markdown (READMEs, PR and issue bodies, comments) needs a parser (see question 1). Without one,
  it shows as plain text.

## Milestones

| | Content | Depends on |
|---|---|---|
| M0 | Daemon `reload`; Accounts screen | none |
| M0.5 | Auto-clone of new remote repos (daemon, `grove forget`, ignore list) | M0 (reload) |
| M1 | Read-only: Home, Repositories by activity, Namespace view, repo tabs Code / Commits / PRs / Issues / Actions (lists and details, diffs, logs) | M0 |
| M2 | Write: comment, review, merge PR, create PR, create/close issue | M1 |
| M3 | Local tab: stage, commit, push, new branch, open PR | M2 (create PR) |
| M4 | Namespace templates, defaults, example template | none (CLI first, then the GUI form) |

Each milestone ends with its results in this file (or a follow-up doc), tests for the provider
requests against mocks (as `grove-providers/tests/api.rs` does today), and a check against the
real forges where possible.

## To verify

- Gitea/Forgejo Actions API on the real instance (Gitea 1.25): listing runs, jobs and job logs.
  These endpoints are recent and differ from GitHub's.
- Token scopes: what a GitHub fine-grained token and a Gitea token need for reviews, merges,
  actions and org listing. Whether the `gh`/`tea` fallback tokens have them.
- Gitea's ETag support on the endpoints used.

## Open questions (answered)

1. Markdown rendering: add `pulldown-cmark` (pure Rust, no transitive deps by default) and map
   it to Slint text styles, or show raw Markdown? New dependency, so it needs approval.
2. Template application: is "clone template, drop history, fill placeholders" the right
   behaviour, or should a forge's native template generation be preferred when template and target
   are on the same forge (keeps the forge's "generated from" link, but no placeholders on GitHub)?
3. Milestone order: M0 then M1 as proposed, or M4 (templates) earlier since it is mostly CLI?
4. Auto-clone: shipped default off (opt-in per namespace) as proposed, or on?

4. Answered: auto-clone is **on** by default (`sync.auto_clone = true`); a group can turn it off.

## Results

### M0: config reload, accounts

- `groved` takes `{"cmd":"reload"}` over IPC: it re-reads the config file it was started with,
  refuses a file that does not parse (the running config stays) and a changed machine name
  (restart needed), lets running passes finish and restarts its loop with the new config.
  `grove group|provider add|remove` (and so the GUI forms) call it after saving; `grove daemon
  reload` does it by hand. This closes DECISIONS 10 (the comment-dropping TOML writer stays).
- GUI **Accounts**: per provider the login behind the token, the token's source (grove keyring
  or `GROVE_TOKEN_*`, `tea`, `gh`), the organisations it sees, connection errors, and a field to
  store a new token (`grove login`).

### M0.5: auto-clone

- New keys: `sync.auto_clone` (default `true`), `sync.auto_clone_archived` / `auto_clone_forks`
  (default `false`), `sync.remote_scan_s` (default 300; 0 = only on request); per group
  `auto_clone` (override) and `auto_clone_exclude` (repo names, any case).
- The daemon runs a scanner thread: 15 s after (re)start and then every `remote_scan_s` it lists
  each group's repos the way `grove import` does (owner and visibility routing, mirrors resolved
  to their source) and clones the missing ones into `<root>/<group>/<repo>`, registering them in
  the config repo. Activity kinds: `auto_clone`, `auto_clone_failed`, `remote_scan_failed`,
  `remote_scan`. Paused daemons do not scan on the timer. `grove daemon scan` and the GUI's
  "Look for new repos" (Projects) scan now. A repo being cloned is neither reported as stalled
  nor managed until the clone is done.
- `grove forget <group>/<repo> [--keep-files]` checks that every worktree is synced (or only
  behind), adds `group/repo` to `ignored` in the config repo's `repos.toml` (shared by all
  machines; auto-clone skips it) and moves the repo to `<root>/<purged_dir>/<group>/` (never
  deleted). `grove unforget` takes it off the list. Without a config repo the ignore list cannot
  be shared and only a warning is printed.
- The import code moved from the CLI to `grove_providers::workflow` (`scan_group`,
  `clone_into_group`, `auto_clone_candidates`) so the daemon uses the same code as `grove import`.

### M1 to M3: forge client screens

- `grove_providers::forge::Client` (one type for GitHub and Gitea/Forgejo): account and orgs,
  repos of an owner with activity time, branches, pull requests (list, detail, files, commits,
  reviews), issues (pull requests left out), comments, commits and commit diffs, directory
  listings and file contents, README, checks (check runs and commit statuses), workflow runs, jobs
  and job logs, an inbox (GitHub `search/issues`, Gitea `repos/issues/search`: review requested,
  assigned, opened by me, open in the namespaces' owners), and writes: comment, review
  (approve / request changes / comment), merge (merge, squash, rebase), create pull request,
  create issue, close/reopen, set default branch. Gitea diffs come from the `.diff` endpoints and
  are split per file. The HTTP client gained PUT/PATCH/DELETE, text responses and an ETag cache
  (`If-None-Match`; a 304 returns the cached body).
- GUI sidebar: Home, Projects, one entry per namespace, Sync status (the former Repositories
  view), Activity, New repository, Import, Accounts, Settings, About. Home is the start view.
  - **Home**: "Needs attention" inbox and the ten most recently active repositories.
  - **Projects**: every repo of every namespace (forge and disk), newest activity first, with a
    text filter and a namespace filter; remote-only repos have Clone, repos only on disk are
    flagged "local only".
  - **Namespace**: its rules (route, owner, public route, template, auto-clone, snapshots), its
    open pull requests and issues, its repos, and New repository (preselects the namespace).
  - **Repository**: header (visibility, local path, Open, Clone, Open in browser) and tabs Code
    (branch picker, tree, file view, rendered README), Commits (history, commit diff), Pull
    requests (list with state filter, detail with conversation and reviews, files changed,
    commits, checks; comment, approve, request changes, merge after a confirmation, close/reopen;
    new pull request form), Issues (list, detail, comment, close/reopen, new issue), Actions
    (runs, jobs, job log tail) and Local changes (worktree picker, changed files with check boxes,
    commit, commit and push, push, new branch in its own worktree and pushed, open a pull request
    from the branch).
- Forge requests run on short-lived threads; answers that arrive after the screen changed are
  dropped. Connections are cached per provider and dropped after a config change or login.
- Markdown is rendered by `pulldown-cmark` into display lines wrapped at 100 columns (Slint's
  wrapped text under-reports its height, `phase7.md`): headings, paragraphs, lists (nested,
  ordered, task lists), quotes, code blocks, tables as text, rules; inline styling is flattened.
  Diffs show 400 lines per file, files 3000 lines, job logs the last 300 KB.
- Local commits use `git commit -- <paths>`, so only the checked files are committed and nothing
  else staged is touched; untracked files are `git add`ed first. Pushes use the provider's
  credentials (`workflow::connect`).

### M4: templates

- Group keys `template` (git URL), `default_branch`, `branches` (extra branches); global
  `sync.template`. `grove group add` takes `--template`, `--default-branch`, `--branch`,
  `--auto-clone on|off`, `--exclude`; the GUI namespace form has the same fields.
- `grove new` (and the GUI) fetches the template (shallow clone, with the provider's credentials
  when its host is a configured provider) before anything is created on the forge, drops its
  history, fills `{{name}}`, `{{namespace}}`, `{{owner}}`, `{{default_branch}}`, `{{year}}`,
  `{{date}}` in text files, makes the result the first commit (throwaway index, nothing of the
  user's touched), creates the extra branches at the same commit with their own worktrees, pushes
  the default branch first and sets it as the forge's default. `--template URL` and
  `--no-template` override the configured one.
- Local default files (`sync.default_files`, per-group `default_files`, else
  `~/.config/grove/default-files/`) are copied on top of the template: see `default-files.md`.
- `contrib/template-example/`: README, LICENSE (MIT, placeholders), `.gitignore`,
  `.editorconfig`, `.env.example`, a CI workflow, and `TEMPLATE.md` explaining how to use it.

### Checks

- `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, `cargo test`: pass.
- New tests: `grove-providers/tests/forge.rs` (request shapes and mapping against a scripted
  server: GitHub and Gitea merge/review shapes, Gitea `.diff` split, ETag revalidation, issues
  without pull requests, inbox dedup, base64 contents), unit tests for base64 and unified diffs,
  Markdown rendering, RFC 3339 times, `git status --porcelain=v2` parsing, template layout
  (files, default and extra branches), placeholders, auto-clone filtering, and a daemon test that
  reloads a new group into a running daemon and refuses a broken file.
- `managed_repo_removed_after_start_disappears_without_crash` failed about one run in four
  (also before this phase): a pass that raced with the deletion logged git errors about the
  vanished worktree. A failed pass now looks again 300 ms later and drops its errors when the
  repo is gone. Six full runs of the daemon suite passed afterwards.
- GUI under Xvfb against a scripted GitHub-like server: Home (inbox, recent repos), repository
  Code (tree, rendered README), Commits, Pull requests list and detail (body, comment, review
  badge, merge panel) rendered as intended. Two bugs found and fixed that way (branch list
  dropped by a stale-answer check; Accounts empty when it is the first view).

### Not verified

- Nothing of this phase was run against the real Gitea or github.com: inbox queries, reviews,
  merges, Actions on Gitea 1.25 (`/actions/runs`, jobs, logs), ETag behaviour on Gitea, the
  token scopes these calls need, auto-clone on the real forges, templates fetched from a real
  forge, `set_default_branch` on Gitea.
- GUI forms that write (comment, review, merge, new PR/issue, commit, push, new branch, namespace
  form fields) were not clicked through: no input injection was available.
- Auto-clone against a namespace with many repos (first scan clones everything missing, one by
  one, with no limit).

## Follow-up: dashboard look and logo

- The main window follows GitHub's dashboard: a top bar (menu button that hides the sidebar,
  logo, page title, repository search, sync state and actions), a sidebar with the account
  block (first connected login, number of forge accounts, machine), Home / Projects / Sync status
  / Activity, the namespaces, "Top repositories" (ten most recently active) and the less used
  screens, and Home with a greeting by local time, a create-a-repository box (namespace,
  visibility), and bordered lists for Sync (worktrees that are not synced, from the daemon),
  Pull requests and Issues (five each, "View all" expands).
- Colours: a `Theme` global with GitHub's dark and light palettes; dark by default, switched from
  the sidebar and remembered in `<state dir>/gui-theme`. The std widgets' palette follows it.
  Line icons are drawn with `Path` (no icon font, no images).
- The project list and the inbox feed the sidebar on every screen, so their answers are never
  dropped as stale; the app loads them at start whatever the first view.
- Logo: `assets/grove.svg`, a tree drawn as a git graph (trunk, two branches, three commits as
  the canopy). The GUI uses the SVG; `grove.png` (64), `grove-128.png`, `grove-256.png` and the
  SVG are installed in the hicolor theme by the `.deb`. Tray icons stay the per-state glyphs.
- Checked under Xvfb at 2x against the scripted forge and a running daemon (dark and light Home,
  repository Code and pull request views). Not checked on a real desktop session.
