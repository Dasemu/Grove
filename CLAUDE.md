# Grove

## Overview
Linux tool that keeps chosen git repos continuously in sync across machines, including
uncommitted work, via snapshot refs (`refs/sync/<machine>/<branch>`) on a primary remote.
Rust workspace: `grove-core`, `grove` (CLI), `grove-daemon` (`groved`), `grove-providers` (Gitea/Forgejo/GitHub),
`grove-gui` (native Slint desktop app with a ksni tray, `docs/phase7.md`). Phases 0-7 are implemented; the real two-PC run passed (`docs/two-pc-run.md`).
Worktrees merged through a PR on the forge are pruned by the daemon (`docs/prune-merged.md`).
Projects are deleted from the GUI's repository page or `grove delete` (`docs/delete-projects.md`).
Namespaces/providers are edited with `grove group|provider` and worktrees opened in editors with `grove open` (`docs/phase8.md`).
Phase 9 (`docs/phase9.md`): the GUI is a forge client (home inbox, projects, namespaces, repo tabs for code, commits, PRs, issues, actions, local commits) over `grove_providers::forge`; the daemon reloads its config over IPC and auto-clones new remote repos; `grove new` applies per-namespace templates.
New repos also get local default files (e.g. a `.claude/` folder) in their first commit (`docs/default-files.md`).
The repository page shows a horizontal commit graph of all branches (`docs/commit-graph.md`); repository, pull request and issue pages follow GitHub's layout, read code from the local clone first and back off on forge rate limits (`docs/gui-forge-pages.md`).
Do not start new work before the previous results are written to `docs/`.

## Commands
- Check shell scripts: `for f in spikes/*.sh; do bash -n "$f"; done`
- Throwaway Forgejo (dev only, Podman): `spikes/forgejo-up.sh`, then `spikes/phase0.sh`
- Rust: `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, `cargo test`
- Daemon: `cargo run -p grove-daemon --bin groved -- --config PATH`; client `grove daemon status`
- GUI: `cargo run -p grove-gui` (`--hidden` starts in the tray; needs a Wayland/X11 session and a StatusNotifier host; `--view ns:NAME` or `--view 'frepo:PROVIDER|OWNER|REPO|GROUP#pulls/12'` open forge screens)
- Package: `cargo build --release --workspace && cargo deb -p grove --no-build`
- Throwaway e2e on a local Forgejo: `spikes/phase4-e2e.sh`

## Architecture
See `docs/` (`phase0-spike.md` ... `phase7.md`, `phase8.md`, `phase9.md`, `two-pc-run.md`, `prune-merged.md`, `commit-graph.md`, `gui-forge-pages.md`, `delete-projects.md`, `default-files.md`, `DECISIONS.md`). Git is the storage layer; shell out to
system `git`; snapshots use a temp `GIT_INDEX_FILE` + `commit-tree`, never touching the
user's branch or index.

## Conventions
- Dependencies: serde+toml, clap+anyhow, notify+serde_json, ureq, keyring, age, slint (GUI, `winit` + software renderer), ksni (tray) and pulldown-cmark (GUI Markdown), approved. Ask before adding more.
- Everything in the repo is English. Open questions go to `docs/DECISIONS.md`.
- Never destroy local work; divergence is surfaced, never auto-merged.
- The daemon manages only bare-layout repos at `root/<group>/<repo>` and pushes WIP snapshots only to private repos by default (`sync.snapshots`, per-group override); see `docs/phase6.md`.

## Workflow quirks
- Remote: public GitHub `Dasemu/Grove` over SSH, CLI `gh`; PRs target `development` there (see Git workflow).
  A self-hosted Gitea keeps a read-only pull mirror of it (never push to the mirror).
- In zsh, aliases like `g`/`gg` shadow shell functions; use unusual function names in scripts.
- Throwaway repos created on the real Gitea for tests must be deleted afterwards.

## Git workflow

```
feat/* ─┐
fix/*  ─┴─► development ──(release PR)──► main
                            hotfix/* ───► main
```

- `main` holds released code; `development` is the integration branch and the default branch.
  Both are protected: no deletion, no force push, no direct commits. Changes land only through
  PRs with green CI.
- New work: branch from `development` as `feat/<topic>` or `fix/<topic>` and open the PR against
  `development`. This also applies to Claude Code worktrees and cloud sessions: never use
  `claude/*` or other prefixes, and never target `main` from a feature branch.
- Urgent production fix: branch from `main` as `hotfix/<topic>` and open the PR against `main`.
  CI merges `main` back into `development` afterwards.
- Release: PR from `development` to `main`, merged with a merge commit (no squash or rebase).
- Head branches are deleted automatically after the merge.
- CI (`.github/workflows/ci.yml`, job `ci`) runs lint, tests and build on every push to every
  branch and on every PR. It must pass before merging.
- Versioning is automatic (`.github/workflows/version.yml`), `X.Y.Z` starting at `1.0.0`:
  a merge into `development` bumps Z; `development` → `main` bumps Y and resets Z; `hotfix/*` →
  `main` bumps Z. Every bump on `main` is tagged `vX.Y.Z`. X is only bumped by hand, in a PR that
  edits the files listed in `.github/version-files`. Never change the version otherwise, and leave
  `version-bot` commits alone.
- Packages: `.github/workflows/release.yml` builds the `.deb` (`cargo deb -p grove`) and a Linux x86_64 tarball (CLI, daemon, GUI) on every `vX.Y.Z` tag (every merge into `main`) and attaches them to the release.

## Deployment
Native Linux app (systemd user service). Never Docker for deployment.

## Gotchas
- Forgejo push mirrors to localhost need `migrations.ALLOW_LOCALNETWORKS` (test instances only).
- Push-mirror exclusion of `refs/sync/*` is verified on Forgejo 11 only, not yet on the real Gitea.
- Slint on Wayland: a window shown from an idle (hidden) event loop is not mapped until another event arrives; `show_window` schedules a one-shot redraw. Keep it.
