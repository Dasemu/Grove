# Default files in new repos

Every repo Grove creates (`grove new`, the GUI's "New repository" form and Home's quick create,
which run `grove new`) can get a set of local files in its first commit, for example a `.claude/`
folder with `settings.json` and `hooks/session-start.sh`, or a `CLAUDE.md`.

## Where the files come from

1. The namespace's `default_files` key (`[[groups]]`), if set.
2. Else `sync.default_files`, if set.
3. Else `default-files/` next to the default config file
   (`$XDG_CONFIG_HOME/grove/default-files/`, usually `~/.config/grove/default-files/`), when it
   exists. Nothing to configure: create the folder and drop files in it.

`~/` is expanded. `default_files = ""` turns them off (for one namespace when set on the group).
A directory that is configured but missing is an error, so a typo never creates repos without
them silently. `grove group add --default-files DIR` sets the namespace key.

```toml
[sync]
default_files = "~/dotfiles/grove-defaults"

[[groups]]
name = "oss"
primary = "github"
default_files = ""   # no default files in this namespace
```

## How they are applied

- The directory is copied as it is (subfolders, executable bits, symlinks; `.git` skipped) into
  a staging directory under `$XDG_STATE_HOME/grove/tmp/`, never touching the source.
- With a template, the default files go on top of the template's files: a file present in both
  takes the default file's content.
- The `{{name}}`, `{{namespace}}`, `{{owner}}`, `{{default_branch}}`, `{{year}}` and `{{date}}`
  placeholders are filled in them like in templates.
- Files listed in a `.gitignore` are committed anyway (as with templates).
- Without a template the first commit is `chore: initial commit with default files`; with one,
  the template's message is kept.
- `grove new --no-default-files` leaves them out for one repo. `--no-template` only drops the
  template, not the default files.

Repos that already exist, and repos cloned by auto-clone or `grove import`, are not changed.
