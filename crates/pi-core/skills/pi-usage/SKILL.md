---
name: pi-usage
description: Explain pi commands, keys, sessions, tools, context and files, and configure a model provider or an MCP server.
---

# Driving pi

Read the page the question is about. A flag or command no page names: `pi --help`
lists the flags.

## What pi does while it runs

- A session: commands, keys, queues, `!` and `!!`:
  `skill(name: "pi-usage", file: "references/session.md")`.
- Team collaboration: roles, `worktree`, `peers`, `tell`, and coordination discipline:
  `skill(name: "pi-usage", file: "references/team.md")`.
- Tools: built-ins, MCP, shell and background, scripts, questions, hooks,
  skills:
  `skill(name: "pi-usage", file: "references/tools.md")`.
- A script's fd 3 events, and what pi writes back to it:
  `skill(name: "pi-usage", file: "references/events.md")`.
- What reaches the model: images, web access, repeated output, compaction:
  `skill(name: "pi-usage", file: "references/context.md")`.
- Files: what each path holds, retention, memory, optional diagnostics:
  `skill(name: "pi-usage", file: "references/files.md")`.

The README says what pi is and what it may reach; these pages say what it does
while it runs. When a page and the code disagree, the code is right: say where
the page is wrong instead of following it.

## Configure a connection

Every connection lives in `settings.toml`.
Read this skill's own copy before writing a key it does not already show:
`skill(name: "pi-usage", file: "settings.toml")`.

The `<pi_home>` block specifies pi's home.
pi uses `$PI_HOME` if you set it, or `~/.pi` otherwise.

### Choose the configuration file

`<pi_home>/settings.toml` applies to every checkout.
A project's `.pi/settings.toml` adds keys for that checkout alone.
That file can also name a `$NAME` a checkout would send to its own endpoint, or declare hooks, so read it before running pi in a checkout you did not write.
Add the section to the file that matches the requested scope.
Preserve unrelated settings.

### Read the page for the job

- A model provider: `skill(name: "pi-usage", file: "references/provider.md")`.
- An MCP server: `skill(name: "pi-usage", file: "references/mcp.md")`.

### Rules for both

Never put a secret in the configuration file.
Reference an environment variable with `$NAME`.
pi reads the variable from its own environment first, then from `~/.pi/.env`, so a key can live in that file alone.
A project that changes a provider's `base_url` or `models_url` must set `api_key` for that target; nothing is inherited from the original connection.

pi reloads within a second of a save.
A file that does not parse is reported once, and the old configuration stays.
Check what pi offers after the change before reporting success.
