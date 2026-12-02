# Example grove template

Copy this directory into a repo of its own on your forge (for example `templates/default`),
then point a namespace at it:

```bash
grove group add work --primary gitea --owner acme --template https://git.example.com/acme/template.git --replace
```

or set a default for every namespace in `config.toml`:

```toml
[sync]
template = "https://github.com/you/template.git"
```

`grove new <namespace> <name>` then starts the new repo from the template's files (its history
is not copied) and replaces these placeholders in text files:

| Placeholder | Value |
|---|---|
| `{{name}}` | repo name |
| `{{namespace}}` | namespace (group) |
| `{{owner}}` | account or organisation that owns the repo on the forge |
| `{{default_branch}}` | the repo's default branch |
| `{{year}}`, `{{date}}` | current year, `YYYY-MM-DD` |

Delete this file from your template repo.
