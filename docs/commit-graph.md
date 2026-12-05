# Commit graph on the repository page

Status: **implemented**.

## What it does

The Code tab of every repository (the page a repository opens on) shows a **commit graph of all
branches** below the file list and above the README: one row per commit with coloured lanes,
merge and fork lines, a dot per commit (hollow for merges), branch and tag labels on the
commits they point at, the subject, author, age and short id. Clicking a row opens that commit
(message and diff) on the Commits tab; "Back to commits" returns to the branch history.
The first 50 rows are shown; "Show more" adds 100 at a time, up to 400 commits.

## Where the commits come from

- **Repository on this machine**: `git log --branches --remotes --tags --date-order -n400` in
  the bare repo (`<root>/<group>/<repo>/.bare`). No network, the whole history shape.
  Grove's snapshot refs (`refs/sync/*`) are not read and not shown as labels. A remote-tracking
  label (`origin/x`) is left out when the local branch `x` is on the same commit; `HEAD` and
  `origin/HEAD` are left out.
- **Remote-only repository**: the forge's recent commits (50) of up to 12 branches, default
  branch first, merged by id and ordered newest first with every child before its parents
  (author dates can be out of order). `forge::Commit` gained `parents` for this (GitHub and
  Gitea/Forgejo both return them).

The card's subtitle says which source was used. A failure to read the graph only hides the card
(it is logged); the tab's own errors are shown as before.

## Layout

`crates/grove-gui/src/graph.rs`: a lane per open line of history. A commit takes the leftmost
lane waiting for it (other lanes waiting for it join it on its row), its first parent keeps its
lane, further parents join a lane already waiting for them or open a new one with a new colour.
Lanes are not compacted, so lines stay vertical except where branches fork or merge (drawn as
S-curves). Each row carries SVG path commands per colour, drawn with Slint `Path` elements
(28 px rows, 14 px lanes, at most 16 lanes). Parents outside the commits read end in a short
stub.

## Checked

- Unit tests: linear history, fork and merge, missing parents, `git log` record parsing and
  labels, child-before-parent ordering, and a real repository with a feature branch and a
  `refs/sync/*` ref.
- Forge mock test: parents are read from a commits listing.
- The GUI under Xvfb with this repository's bare clone: lanes, merges and labels render with
  the software renderer, rows connect without gaps.

## Not verified

- Remote-only repositories against the real GitHub and Gitea (only the mock).
