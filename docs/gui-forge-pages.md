# GitHub-style repository, pull request and issue pages

Status: **implemented**. Follows the commit graph (`commit-graph.md`); the user compared the
GUI side by side with GitHub and asked for the same clarity.

## What changed

- **Repository header**: repo icon, `owner / name`, an outlined Public/Private pill, and
  Open / Clone / Open in browser buttons. Tabs as on GitHub: icon, label, a counter (commits,
  open pull requests, open issues) and an orange underline; the tab row scrolls sideways
  instead of widening a narrow window.
- **Code tab**: branch picker and branch count, the commit graph, then a file box whose header
  is the branch's last commit (avatar, author, subject, short id, age, "N Commits" which opens
  the Commits tab) and whose rows show a folder or file icon, the name, the subject and age of
  the last commit touching it. The README sits in its own box with a "README" tab header.
  Wide windows (over 1280 px) get an **About** sidebar: description, link, branches, commits,
  open pull requests and issues, whether the repo is on this machine, and a **Languages** bar
  with GitHub's colours (`GET /repos/{o}/{r}/languages`, GitHub and Gitea/Forgejo alike).
- **Local first**: for a repository on this machine, the tree, files, README and last commits
  come from the bare clone (`src/local.rs`: `ls-tree`, `show`, `log -1`, `rev-list --count`),
  reading the remote-tracking branch (what the forge shows) or else the local branch. It is
  instant and works offline; the forge is used when the repo is not here or the branch is not
  in the clone. Branches fall back to the clone when the forge cannot be reached.
- **Pull requests**: a list box with Open / Closed / All toggles and rows with state icons
  (open green, merged purple, closed red, drafts grey with a "Draft" badge, also on Home). The detail page has the big title with a muted
  `#n`, a state pill (Open, Draft, Merged, Closed), "author wants to merge N commits into
  `base` from `head`", tabs with counts (conversation, commits, checks, files changed) and the
  diff stat. The conversation is a timeline of comment boxes with avatars; approvals and
  change requests are event lines. The **merge box** reads like GitHub's: "All checks have
  passed / Some checks were not successful / haven't completed yet" (opens the Checks tab),
  "No conflicts with base branch" or why it cannot be merged automatically, a draft notice
  with a "Ready for review" button (or "Still in progress? Convert to draft" on a ready one),
  and one green "Merge pull request" button with the method (merge commit, squash, rebase) in
  a menu next to it, confirmed in a second step. Commits, checks and changed files are read
  when the pull request opens, so the counters and tabs are ready.
- **Draft toggle** (`Client::set_draft`): GitHub's REST API cannot change it, so it uses the
  GraphQL mutations `convertPullRequestToDraft` / `markPullRequestReadyForReview` (by the pull
  request's `node_id`; GHES at `<host>/api/graphql`). Gitea and Forgejo derive drafts from a
  title prefix (default `WORK_IN_PROGRESS_PREFIXES`: `WIP:`, `[WIP]`), so the title gets or loses
  `WIP: `; a custom prefix is reported as an error. The page, the list row and the Home entry
  change at once and go back if the forge refuses.
- **Issues**: the same list box, page header and comment timeline.
- **Comment box**: avatar, "Add a comment", and the actions on the right (close or reopen,
  request changes, approve, comment).
- **Markdown** now wraps to the width of its box instead of being cut at 100 columns with an
  ellipsis: `md::render` is called with `NO_WRAP` and `MdText` wraps prose itself (its height
  follows the wrapped text; `min-width: 0` keeps long lines from widening the page). Code
  blocks keep their lines.

## Rate limits (GitHub "secondary rate limit" on the home page)

The home inbox ran one GitHub search per question plus one per namespace owner on every visit
to Home or a namespace, and GitHub answered with 403 "You have exceeded a secondary rate
limit". Now:

- all owners go in one search (`user:a+user:b`, ORed by GitHub), so a refresh is four searches
  whatever the number of namespaces;
- the inbox is searched at most every minute (`INBOX_TTL`); visits in between show the
  cached items, and only the refresh button or a write from Grove forces a new search;
- a provider that answers 403/429 with "rate limit" is left alone for 5 minutes
  (`RATE_BACKOFF`); the home note says so ("rate limited by the forge, asking again in N min")
  instead of showing GitHub's message.

## Home after a write

Merging or closing a pull request (or closing an issue) from Grove used to leave it on Home for
up to two minutes: the inbox was cached and writes did not touch it. Now every write (comment,
review, merge, close, reopen, create) marks the inbox stale, so the next visit to Home searches
again. A merged or closed item also leaves the cached inbox and the open-items list at once,
and stays hidden for 10 minutes (`CLOSED_HIDE`) whatever the search returns, because the
forges' search indexes lag behind the write by seconds to minutes. Reopening it lifts the hold.

## Opening a pull request or issue

Opening a pull request read the detail, comments, reviews, commits, files and checks one after
the other, and showed nothing until the last answer came. Now two jobs run side by side: the
conversation (detail, with comments and reviews read in parallel) and the rest (commits and
files in parallel, then the checks of the head commit as soon as the detail names it). Each
part is shown when it arrives, so the page waits for the slowest request instead of the sum.
An issue reads its detail and comments in parallel too.

Pages read during the session are kept in memory (`PAGES`): reopening one shows it at once
while it is read again. A write on the item edits its cached page (see below); a config change
or login drops them all.

## Writes answer at once

A click on Comment, Approve, Request changes, Close, Reopen, Confirm merge, Create pull request
or Submit new issue used to show nothing until the forge answered, then blanked the page to its
placeholders while it was read again. Now (`write` in `hub.rs`):

- the clicked button says what it is doing ("Commenting…", "Merging…", "Closing…") and every
  write button is disabled until the forge answers (`Hub.pending`), so a slow forge cannot be
  sent the same write twice;
- the expected result is shown before the answer (`Guess`): the comment or review appears in
  the conversation by the signed-in account, a closed, reopened or merged item changes state
  (the merge box gives way to the merged banner). The cached page gets the same edit;
- on success the page is read again over what is on screen (`fetch_pr`, `fetch_issue`): no
  placeholders, the tab and the scroll position stay;
- on failure the guess is rolled back, the comment box gets its text back
  (`Hub.comment-draft`) and the error shows under the composer and as a toast;
- the outcome toast shows and the buttons come back even if the user opened another screen
  meanwhile; the page is only refreshed if it is still the one on screen;
- merging asks once (the merge box's "Confirm merge"); the extra modal dialog is gone.

## Mergeability

GitHub answers `mergeable: null` until it has computed it in the background, and the merge box
used to tell the user to reopen the pull request. Now Grove reads the pull request again after
2, 3, 5, 8, 13 and 20 s (`MERGE_POLL`) while it is open, on screen and still unknown, and
updates only the header and the merge box (the conversation is not rebuilt). The box says
"Grove asks again every few seconds" meanwhile (`Hub.merge-polling`); if the forge still has no
answer after the last read, a "Check again" button starts over.

## Loading states

While a pull request or issue is read for the first time, its page no longer shows the previous
one or empty boxes ("No description provided.", blank branch pills, a merge box saying "No
checks reported"):

- the header takes the title, author and state from the row that was clicked (open list or
  inbox); `open_repo` clears the lists so another repository's row never stands in;
- pulsing placeholders (`Skeleton`, `SkeletonLines` in `common.slint`) stand for the title, the
  branch line, the author and the description until the forge answers (`Hub.pr-loading`,
  `Hub.issue-loading`);
- the merge box and the comment composer wait for the conversation; the checks line says
  "Reading checks…" and the Commits and Files tabs "Loading…" until the rest arrives
  (`Hub.pr-rest-loading`);
- the screen-wide "Loading…" line is left out on these pages, so nothing shifts when it ends.

## Checked

- Unit tests: local clone reads (branches, remote-tracking first, tree, files, last commit,
  count), the languages endpoint, the single owners search, rate-limit recognition.
- `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, `cargo test`.
- The GUI under Xvfb against a scripted Gitea-like server (repository, branches, languages,
  pull request with commits, review, comments, statuses and diff, issues) and this
  repository's bare clone: the Code tab with and without the About sidebar, the pull request
  list and page with the merge box, the issue page, at 1000 px and 1440 px wide.

- The GUI under Xvfb against a Gitea-like mock answering every pull request and issue request
  after 1.5 s: the five pull request requests start together, the conversation shows at 1.5 s
  and the commits, files and checks at 3 s (9 s before); placeholders show meanwhile.

- Writes and mergeability under Xvfb against a mock whose writes take 3 s and whose pull
  request reports `mergeable: null` for its first three reads: the box said "asks again" and
  turned to "No conflicts" about 10 s in; a comment showed in the conversation 0.6 s after the
  click with Merge disabled, and stayed (no duplicate) after the refresh; Confirm merge showed
  the merged banner at 0.5 s; a refused comment was removed again, its text put back in the box
  and the error shown.

## Not verified

- Against the real GitHub and Gitea (only the scripted server); in particular how often the
  back-off triggers with the user's namespaces.
- Gitea's `mergeable` on old versions (shown as "checking" when it is missing).

## Quick create on Home

"Create" on Home ran `grove new` in the background, but its output went only to the
"New repository" screen, so on Home nothing visible happened: no progress, an error was never
shown, and a success was a 5-second toast with the user still on Home. Now:

- the button reads "Creating…" and the box says "Creating group/name…" while `grove new` runs;
  the name field keeps its text, and a second click is ignored;
- a failure shows "Could not create group/name: REASON" under the box (the `Error:` line of
  the command, not a backtrace; elided to one line, the "New repository" screen keeps the full
  output) plus a red toast, and the name stays for a retry;
- a success clears the name, shows a toast, lists the projects again and opens the new
  repository's page, if the user is still on Home;
- a create started from the "New repository" screen leaves Home's box alone.

Checked under Xvfb at 2x against a scripted Gitea-like server over HTTPS (API plus
`git http-backend`, a throwaway CA trusted through a local, uncommitted patch of the HTTP
client): the "Creating…" state; the success path end to end (repository created, initial
commit pushed, clone under the root, its page opened with the toast, the name cleared on
Home); and a 409 from the forge shown as the error line. Not verified against a real Gitea or
GitHub.
