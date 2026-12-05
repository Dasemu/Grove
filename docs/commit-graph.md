# Commit graph on the repository page

Status: **implemented**.

## What it does

The Code tab of every repository (the page a repository opens on) shows a **horizontal commit
graph of all branches** above the file list: one column per commit, newest on the left, one
coloured lane per line of history, fork and merge lines, a dot per commit (hollow for merges),
and branch and tag labels in a band above the lanes with a thin line down to their commit. The
strip scrolls sideways (up to 400 commits). Below it, the commit under the pointer (the newest
one at first) is shown with its id, labels, subject, author and age. Clicking a commit, or
"Open commit", opens it (message and diff) on the Commits tab; "Back to commits" returns to the
branch history.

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

`crates/grove-gui/src/graph.rs`: a lane per open line of history. A commit takes the topmost
lane waiting for it (other lanes waiting for it join it in its column), its first parent keeps
its lane, further parents join a lane already waiting for them or open a new one with a new
colour. Lanes are not compacted, so lines stay straight except where branches fork or merge
(drawn as S-curves). Each column carries SVG path commands per colour, drawn with Slint `Path`
elements (26 px columns, 16 px lanes, at most 16 lanes). Parents outside the commits read end
in a short stub. Labels go on the first of three band rows where they do not overlap the
previous label; labels that fit nowhere are only shown in the line below the strip.

Slint fits a `Path`'s viewbox inside the element minus the stroke width, so each column's
`Path` is one stroke wider than the column; without that, lines show gaps between columns.

## Checked

- Unit tests: linear history, fork and merge, missing parents, label placement, `git log`
  record parsing and labels, child-before-parent ordering, and a real repository with a feature branch and a
  `refs/sync/*` ref.
- Forge mock test: parents are read from a commits listing.
- The GUI under Xvfb with this repository's bare clone: lanes, merges and labels render with
  the software renderer, columns connect without gaps.

## Not verified

- Remote-only repositories against the real GitHub and Gitea (only the mock).
