# Phase 9 (plan): forge client

Status: **proposed**, nothing implemented. Open questions are at the end and in `DECISIONS.md`.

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

## Open questions

1. Markdown rendering: add `pulldown-cmark` (pure Rust, no transitive deps by default) and map
   it to Slint text styles, or show raw Markdown? New dependency, so it needs approval.
2. Template application: is "clone template, drop history, fill placeholders" the right
   behaviour, or should a forge's native template generation be preferred when template and target
   are on the same forge (keeps the forge's "generated from" link, but no placeholders on GitHub)?
3. Milestone order: M0 then M1 as proposed, or M4 (templates) earlier since it is mostly CLI?
4. Auto-clone: shipped default off (opt-in per namespace) as proposed, or on?
