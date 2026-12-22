# Deleting projects

The repository page of the GUI has a **Delete** button in its header. It opens a panel whose
choices depend on where the repository is. Nothing local is ever removed from disk: a local copy
moves to `<root>/<sync.purged_dir>/<group>/<repo>` (`Purged/` by default, `-<stamp>` suffix when
taken), worktree links repaired, like the daemon's purge (`phase6.md`). Delete it from there by
hand when it is no longer needed.

| Repository | Choice | What happens |
|---|---|---|
| Only on this machine ("local only": no `origin`, or the forge confirms it is gone) | Delete from this machine | `grove delete <group>/<repo>`: moved to the purged folder, uncommitted work included. The ignore list is left alone. |
| On a forge and cloned here | Remove from this machine | `grove forget <group>/<repo>`: every worktree must be synced; added to the shared ignore list so auto-clone leaves it alone; moved to the purged folder. |
| On a forge (cloned or not) | Delete on the forge | After typing `owner/name`: `DELETE /repos/{owner}/{repo}` on the provider the page reads from, then `grove delete` moves the local copy, if any. Cannot be undone. |

- `grove delete` refuses a repository its forge still has (it checks with
  `purge::confirmed_gone`: the token works, the owner is the login or a group owner, and the
  forge answers 404). A remote it cannot ask (unknown host, network error) is refused too.
- Forge deletion needs a token allowed to delete: GitHub classic tokens need the `delete_repo`
  scope (fine-grained: Administration write); Gitea/Forgejo need the owner or an admin. A refusal
  is shown as a toast and nothing local changes.
- Only the repository on the page's provider is deleted. Mirrors on other providers
  (`mirror_to`) stay; delete them on their forge.
- After any of the three, the GUI goes back to Projects and lists the forges again.
