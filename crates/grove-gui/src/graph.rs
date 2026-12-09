//! Commit graph of a repository (all branches), as shown on the repository's Code tab.
//!
//! Commits come from the local bare clone (`git log --branches --remotes`) when the repository is
//! on this machine, otherwise from the forge (the recent commits of each branch). [`layout`]
//! assigns every commit a lane and turns the lines between commits into SVG path commands per
//! column, which the UI draws with one `Path` per colour. The graph is horizontal: one column
//! per commit, newest on the left, one lane per row; branch labels sit in a band above the lanes.

use grove_core::git::Git;
use grove_providers::forge;
use std::collections::{HashMap, HashSet};
use std::path::Path;

/// Column width (one commit) and lane spacing of the drawing, in logical pixels.
pub const COL_W: f32 = 26.0;
pub const LANE_H: f32 = 16.0;
const PAD: f32 = 10.0;
/// Rows of the label band; labels that do not fit are left out (the info line shows them).
const LABEL_ROWS: usize = 3;
/// Lanes drawn at most; commits further down are drawn on the last lane.
const MAX_LANES: usize = 16;
/// Commits read for the graph.
pub const LIMIT: usize = 400;
/// Branches asked from the forge for a repository that is not on this machine.
const REMOTE_BRANCHES: usize = 12;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Node {
    pub sha: String,
    pub parents: Vec<String>,
    pub title: String,
    pub author: String,
    pub date: String,
    /// Branch and tag names pointing at this commit.
    pub refs: Vec<String>,
}

/// One drawn column: the commit's lane and colour, and the lines crossing the column grouped by
/// colour.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Row {
    pub lane: usize,
    pub color: usize,
    pub merge: bool,
    /// `(colour, SVG path commands)`, coordinates in pixels inside the column.
    pub paths: Vec<(usize, String)>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Graph {
    pub nodes: Vec<Node>,
    pub rows: Vec<Row>,
    /// Height of the lanes in pixels (the label band not included).
    pub height: f32,
}

/// Vertical position of lane `i` inside the lanes area.
pub fn lane_y(i: usize) -> f32 {
    PAD + i.min(MAX_LANES - 1) as f32 * LANE_H
}

/// A line from lane position `y1` at column offset `x1` to `y2` at `x2`: straight within one
/// lane, an S-curve between lanes.
fn seg(y1: f32, x1: f32, y2: f32, x2: f32) -> String {
    if (y1 - y2).abs() < 0.1 {
        format!("M {x1} {y1} L {x2} {y2} ")
    } else {
        let xm = (x1 + x2) / 2.0;
        format!("M {x1} {y1} C {xm} {y1} {xm} {y2} {x2} {y2} ")
    }
}

/// A branch or tag label in the band above the lanes.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Label {
    pub text: String,
    /// Column of the commit, band row, lane colour.
    pub col: usize,
    pub row: usize,
    pub color: usize,
}

/// Approximate width of a label pill (11 px text).
fn label_w(text: &str) -> f32 {
    text.chars().count() as f32 * 6.6 + 14.0
}

/// Places every label just right of its commit, on the first band row where it does not overlap
/// the previous label. Returns the labels and the rows used.
pub fn place_labels(g: &Graph) -> (Vec<Label>, usize) {
    let mut ends = [f32::MIN; LABEL_ROWS];
    let mut out = Vec::new();
    let mut used = 0;
    for (col, (n, r)) in g.nodes.iter().zip(&g.rows).enumerate() {
        let x = col as f32 * COL_W + COL_W / 2.0 - 6.0;
        for t in &n.refs {
            let Some(row) = (0..LABEL_ROWS).find(|&k| ends[k] + 4.0 <= x) else {
                continue;
            };
            ends[row] = x + label_w(t);
            used = used.max(row + 1);
            out.push(Label {
                text: t.clone(),
                col,
                row,
                color: r.color,
            });
        }
    }
    (out, used)
}

#[derive(Clone)]
struct Lane {
    sha: String,
    color: usize,
}

fn free_slot(lanes: &mut Vec<Option<Lane>>, skip: Option<usize>) -> usize {
    match (0..lanes.len()).find(|&i| lanes[i].is_none() && Some(i) != skip) {
        Some(i) => i,
        None => {
            lanes.push(None);
            lanes.len() - 1
        }
    }
}

/// Lays out `nodes` (children before parents, newest first). Parents that are not in `nodes`
/// (history beyond the window read) end in a short stub.
pub fn layout(nodes: Vec<Node>) -> Graph {
    let known: HashSet<&str> = nodes.iter().map(|n| n.sha.as_str()).collect();
    let mut lanes: Vec<Option<Lane>> = Vec::new();
    let mut next_color = 0usize;
    let mut new_color = || {
        let c = next_color;
        next_color += 1;
        c
    };
    let mid = COL_W / 2.0;
    let mut rows = Vec::with_capacity(nodes.len());
    let mut widest = 1usize;
    for n in &nodes {
        let mut paths: Vec<(usize, String)> = Vec::new();
        let mut add = |color: usize, d: String| match paths.iter_mut().find(|p| p.0 == color) {
            Some(p) => p.1.push_str(&d),
            None => paths.push((color, d)),
        };
        let hits: Vec<usize> = (0..lanes.len())
            .filter(|&i| lanes[i].as_ref().is_some_and(|l| l.sha == n.sha))
            .collect();
        let (lane, color) = match hits.first() {
            Some(&i) => (i, lanes[i].as_ref().unwrap().color),
            None => (free_slot(&mut lanes, None), new_color()),
        };
        // Top half: lanes waiting for this commit join it, the others pass through.
        for (i, l) in lanes.iter().enumerate() {
            let Some(l) = l else { continue };
            if l.sha == n.sha {
                add(l.color, seg(lane_y(i), 0.0, lane_y(lane), mid));
            } else {
                add(l.color, seg(lane_y(i), 0.0, lane_y(i), COL_W));
            }
        }
        for &i in &hits {
            lanes[i] = None;
        }
        // Bottom half: one line per parent.
        let parents: Vec<&String> = n.parents.iter().collect();
        for (k, p) in parents.iter().enumerate() {
            if !known.contains(p.as_str()) {
                add(color, seg(lane_y(lane), mid, lane_y(lane), COL_W - 4.0));
                continue;
            }
            // A merged parent another lane already leads to: join that lane. The first parent
            // always keeps this commit's lane, so a branch line never jumps sideways; lanes
            // waiting for the same commit meet on its row.
            if k > 0 {
                let waiting =
                    (0..lanes.len()).find(|&i| lanes[i].as_ref().is_some_and(|l| &l.sha == *p));
                if let Some(i) = waiting {
                    let c = lanes[i].as_ref().unwrap().color;
                    add(c, seg(lane_y(lane), mid, lane_y(i), COL_W));
                    continue;
                }
            }
            let (slot, c) = if k == 0 {
                (lane, color)
            } else {
                (free_slot(&mut lanes, Some(lane)), new_color())
            };
            if slot >= lanes.len() {
                lanes.resize(slot + 1, None);
            }
            lanes[slot] = Some(Lane {
                sha: (*p).clone(),
                color: c,
            });
            add(c, seg(lane_y(lane), mid, lane_y(slot), COL_W));
        }
        while matches!(lanes.last(), Some(None)) {
            lanes.pop();
        }
        widest = widest.max(lanes.len()).max(lane + 1);
        rows.push(Row {
            lane: lane.min(MAX_LANES - 1),
            color,
            merge: n.parents.len() > 1,
            paths,
        });
    }
    Graph {
        nodes,
        rows,
        height: lane_y(widest.min(MAX_LANES) - 1) + PAD,
    }
}

/// Branch and tag labels of one `%D` decoration: `HEAD` and `*/HEAD` are left out, and a
/// remote-tracking branch is left out when the local branch of the same name is on the same
/// commit.
fn labels(decoration: &str) -> Vec<String> {
    let names: Vec<String> = decoration
        .split(", ")
        .map(|r| r.trim())
        .map(|r| r.strip_prefix("HEAD -> ").unwrap_or(r))
        .map(|r| r.strip_prefix("tag: ").unwrap_or(r))
        .filter(|r| !r.is_empty() && *r != "HEAD" && !r.ends_with("/HEAD"))
        .map(str::to_string)
        .collect();
    names
        .iter()
        .filter(|r| {
            !r.split_once('/')
                .is_some_and(|(_, rest)| names.iter().any(|o| o == rest))
        })
        .cloned()
        .collect()
}

/// Parses `git log` output written with [`LOG_FORMAT`].
fn parse_log(text: &str) -> Vec<Node> {
    text.split('\x1e')
        .filter_map(|rec| {
            let rec = rec.trim_start_matches('\n');
            if rec.is_empty() {
                return None;
            }
            let f: Vec<&str> = rec.splitn(6, '\x1f').collect();
            if f.len() < 6 {
                return None;
            }
            Some(Node {
                sha: f[0].to_string(),
                parents: f[1].split_whitespace().map(str::to_string).collect(),
                author: f[2].to_string(),
                date: f[3].to_string(),
                refs: labels(f[4]),
                title: f[5].trim_end().to_string(),
            })
        })
        .collect()
}

const LOG_FORMAT: &str = "--format=%H%x1f%P%x1f%an%x1f%aI%x1f%D%x1f%s%x1e";

/// All branches of the local bare repository at `bare` (Grove's snapshot refs left out).
pub fn local(bare: &Path) -> anyhow::Result<Vec<Node>> {
    let n = format!("-n{LIMIT}");
    let out = Git::new(bare).run(&[
        "log",
        "--branches",
        "--remotes",
        "--tags",
        "--date-order",
        &n,
        "--decorate-refs=refs/heads/",
        "--decorate-refs=refs/remotes/",
        "--decorate-refs=refs/tags/",
        LOG_FORMAT,
    ])?;
    Ok(parse_log(&out))
}

/// The recent commits of the repository's branches on the forge (default branch first),
/// merged into one list, newest first with every child before its parents.
pub fn remote(
    client: &forge::Client,
    owner: &str,
    repo: &str,
    branches: &[String],
) -> anyhow::Result<Vec<Node>> {
    let mut by_sha: HashMap<String, Node> = HashMap::new();
    for (i, b) in branches.iter().take(REMOTE_BRANCHES).enumerate() {
        let v = match client.commits(owner, repo, b) {
            Ok(v) => v,
            Err(e) if i == 0 => return Err(e.into()),
            Err(_) => continue,
        };
        for (k, c) in v.into_iter().enumerate() {
            let n = by_sha.entry(c.sha.clone()).or_insert_with(|| Node {
                sha: c.sha,
                parents: c.parents,
                title: c.title,
                author: c.author,
                date: c.date,
                refs: vec![],
            });
            if k == 0 {
                n.refs.push(b.clone());
            }
        }
    }
    Ok(order(by_sha.into_values().collect()))
}

/// Newest first, but never a parent before one of its children (author dates can lie).
fn order(mut nodes: Vec<Node>) -> Vec<Node> {
    nodes.sort_by(|a, b| {
        let ka = crate::hub::epoch(&a.date).unwrap_or(0);
        let kb = crate::hub::epoch(&b.date).unwrap_or(0);
        kb.cmp(&ka).then_with(|| a.sha.cmp(&b.sha))
    });
    let index: HashMap<String, usize> = nodes
        .iter()
        .enumerate()
        .map(|(i, n)| (n.sha.clone(), i))
        .collect();
    // Children not yet placed, per commit.
    let mut pending = vec![0usize; nodes.len()];
    for n in &nodes {
        for p in &n.parents {
            if let Some(&j) = index.get(p) {
                pending[j] += 1;
            }
        }
    }
    let mut placed = vec![false; nodes.len()];
    let mut out = Vec::with_capacity(nodes.len());
    while out.len() < nodes.len() {
        // The newest commit whose children are all placed (or, on a cycle, the newest left).
        let i = (0..nodes.len())
            .find(|&i| !placed[i] && pending[i] == 0)
            .or_else(|| (0..nodes.len()).find(|&i| !placed[i]))
            .unwrap();
        placed[i] = true;
        for p in &nodes[i].parents {
            if let Some(&j) = index.get(p) {
                pending[j] = pending[j].saturating_sub(1);
            }
        }
        out.push(i);
    }
    let mut slots: Vec<Option<Node>> = nodes.into_iter().map(Some).collect();
    out.into_iter().filter_map(|i| slots[i].take()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn n(sha: &str, parents: &[&str]) -> Node {
        Node {
            sha: sha.into(),
            parents: parents.iter().map(|p| p.to_string()).collect(),
            ..Default::default()
        }
    }

    #[test]
    fn linear_history_stays_on_one_lane() {
        let g = layout(vec![n("c", &["b"]), n("b", &["a"]), n("a", &[])]);
        assert!(g.rows.iter().all(|r| r.lane == 0 && r.color == 0));
        assert_eq!(g.height, 2.0 * PAD);
    }

    #[test]
    fn branch_and_merge_use_a_second_lane() {
        // m merges f into main; f and b both come from a.
        let g = layout(vec![
            n("m", &["b", "f"]),
            n("f", &["a"]),
            n("b", &["a"]),
            n("a", &[]),
        ]);
        let lanes: Vec<usize> = g.rows.iter().map(|r| r.lane).collect();
        assert_eq!(lanes, vec![0, 1, 0, 0]);
        assert!(g.rows[0].merge);
        assert_ne!(g.rows[1].color, g.rows[0].color);
        // f's lane joins a's lane on the row of b (passes through) and ends at a.
        assert_eq!(g.height, lane_y(1) + PAD);
        // a ends both lanes: two incoming lines.
        assert_eq!(g.rows[3].paths.len(), 2);
    }

    #[test]
    fn missing_parents_end_in_a_stub() {
        let g = layout(vec![n("b", &["a"])]);
        assert_eq!(g.rows[0].paths.len(), 1);
        assert!(
            g.rows[0].paths[0]
                .1
                .contains(&format!("L {} {}", COL_W - 4.0, PAD))
        );
    }

    #[test]
    fn labels_that_would_overlap_go_to_the_next_row() {
        let mut a = n("a", &["b"]);
        a.refs = vec!["main".into(), "origin/feature-long".into()];
        let mut b = n("b", &[]);
        b.refs = vec!["v1".into()];
        let g = layout(vec![a, b]);
        let (labels, rows) = place_labels(&g);
        let at: Vec<(usize, usize)> = labels.iter().map(|l| (l.col, l.row)).collect();
        assert_eq!(at, vec![(0, 0), (0, 1), (1, 2)]);
        assert_eq!(rows, 3);
    }

    #[test]
    fn log_records_are_parsed_with_labels() {
        let text = "s2\x1fs1 s0\x1fAnn\x1f2026-01-02T00:00:00+01:00\x1fHEAD -> main, origin/main, origin/HEAD, tag: v1\x1fMerge x\x1e\ns1\x1f\x1fBo\x1f2026-01-01T00:00:00Z\x1forigin/feat\x1fStart\x1e\n";
        let v = parse_log(text);
        assert_eq!(v.len(), 2);
        assert_eq!(v[0].parents, vec!["s1", "s0"]);
        assert_eq!(v[0].refs, vec!["main", "v1"]);
        assert_eq!(v[1].refs, vec!["origin/feat"]);
        assert_eq!(v[1].title, "Start");
        assert!(v[1].parents.is_empty());
    }

    #[test]
    fn remote_order_puts_children_first() {
        let mut a = n("a", &[]);
        a.date = "2026-01-03T00:00:00Z".into(); // a lying, newer date on the parent
        let mut b = n("b", &["a"]);
        b.date = "2026-01-02T00:00:00Z".into();
        let v = order(vec![a, b]);
        assert_eq!(v[0].sha, "b");
    }

    #[test]
    fn local_log_reads_all_branches() {
        let dir = std::env::temp_dir().join(format!("grove-graph-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let g = |args: &[&str]| {
            let ok = std::process::Command::new("git")
                .args(args)
                .current_dir(&dir)
                .env("GIT_AUTHOR_NAME", "T")
                .env("GIT_AUTHOR_EMAIL", "t@e")
                .env("GIT_COMMITTER_NAME", "T")
                .env("GIT_COMMITTER_EMAIL", "t@e")
                .status()
                .unwrap()
                .success();
            assert!(ok, "git {args:?}");
        };
        g(&["init", "-q", "-b", "main"]);
        g(&["commit", "-q", "--allow-empty", "-m", "one"]);
        g(&["checkout", "-q", "-b", "feat"]);
        g(&["commit", "-q", "--allow-empty", "-m", "two"]);
        g(&["checkout", "-q", "main"]);
        g(&["commit", "-q", "--allow-empty", "-m", "three"]);
        g(&["update-ref", "refs/sync/pc/main", "feat"]);
        let v = local(&dir.join(".git")).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(v.len(), 3);
        let titles: HashSet<&str> = v.iter().map(|n| n.title.as_str()).collect();
        assert_eq!(titles, HashSet::from(["one", "two", "three"]));
        assert!(v.iter().any(|n| n.refs == vec!["feat".to_string()]));
        assert!(v.iter().all(|n| !n.refs.iter().any(|r| r.contains("sync"))));
        let g = layout(v);
        assert_eq!(g.rows.iter().map(|r| r.lane).max(), Some(1));
    }
}
