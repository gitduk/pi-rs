# pi

A terminal coding agent in Rust. One binary, `pi`.

The goal: I need a capability, so I have it.

It began as a rewrite of the core of
[oh-my-pi](https://github.com/can1357/oh-my-pi).
Its message model comes from [rig](https://github.com/0xPlaygrounds/rig).

What it does not do is as deliberate as what it does. There is no built-in list
of models: it would go stale the week a vendor ships something. Connections are
configured once, and pi discovers the models each one serves. Tools and skills
are directories, read while pi runs, so a new one is available on the next turn
without a restart. And pi configures itself: it carries the instructions for
setting up a connection, so asking it to add a provider is the same act as
adding one.

## Install

```bash
curl --proto '=https' --tlsv1.2 -LsSf \
  https://github.com/gitduk/pi-rs/releases/latest/download/pi-installer.sh | sh
```

Prebuilt for Linux x86_64 and aarch64. Anywhere else, `cargo build --release`
leaves the binary at `target/release/pi`.

## Run it

1. Write the settings file pi ships, then fill in one key:

   ```bash
   mkdir -p ~/.pi && pi --example > ~/.pi/settings.toml
   ```

   The first section is live and the rest is commented out as the field
   reference. Set `api_key` — the example reads `$ANTHROPIC_API_KEY` from the
   environment — or replace that provider with the one you have. On a machine
   that already has settings, this would overwrite them.

2. Run it:

   ```bash
   pi "where is the retry logic"
   ```

`pi` alone starts a session; `pi -c` continues the last one in this directory;
`/help` lists every command. `pi --help` lists the flags.

Set a startup model in settings or pass one as `provider/model-id`, for
example `pi -m main/claude-sonnet-5`. In settings, a bare `model` name matches
an exact endpoint ID first. Otherwise, pi picks the first full ID in
alphabetical order whose last segment matches. A resumed session can use its
saved model. With no model named, pi uses the sole local model entry or a
model from its saved catalog. Use `/model --refresh` to fetch and save model lists
from providers, and `/model` to see the locally known list.

## What it may reach

`--tier` caps what a run may reach:

| Tier    | Reaches                                       |
| ------- | --------------------------------------------- |
| `read`  | any file on the machine                       |
| `write` | `read`, plus writing inside the workspace     |
| `exec`  | everything, through a shell. **The default.** |
| `net`   | `read`, plus the web                          |

**`bash` is not sandboxed.**
It runs `bash -c` anywhere, and pi never asks before a call.
Under `exec`, `write` and `edit` can also change files anywhere.
They do not refuse changes that `bash` could make.
Under `write`, they can change files only inside the workspace, after resolving symlinks.

`hooks` and `mcp` only run under `exec`.

A run has no turn limit.
It ends when the model stops calling tools or you press Esc.
Only one pi can open a session at a time.

## Configure

`~/.pi/settings.toml` holds every connection: providers, models, MCP servers,
key bindings, and colours. [`examples/settings.toml`](examples/settings.toml)
is the field reference — every key, what it does, and the defaults.

Use `/edit` to list editable files, including the project settings and your
user settings (or the file passed with `--config`). Complete `/edit <file>`
by filename or path to open it in your editor. Saving and closing it
reloads settings.

To add or repair a provider or an MCP server, ask pi: its built-in `pi-usage`
skill reads that same file, so the model writes the shape you will later read.
That skill lives in
[`crates/pi-core/skills/pi-usage/`](crates/pi-core/skills/pi-usage/).

A `.pi/settings.toml` between the workspace and repository root can override any
key for that checkout alone. Files merge before required provider fields are
checked, so a project can change only a field mapping. If a project changes a
provider's `base_url` or `models_url`, it must also set `api_key`, `headers` and
`session_header` for that target: nothing written for the original connection is
inherited.

At startup, pi lists keys that affect resources outside the checkout under the
banner. These include `mcp`, `hooks`, `keep_days`, `tier`, `team_director`,
and every field under `provider.<name>`.
pi also lists the checkout's script tools (and `.pi/.env` beside them).
Until you approve the checkout with `/trust allow`, pi skips those project
keys, `.pi/.env`, and scripts; approval is tied to a SHA-256 fingerprint (covering
resolved symlink targets and mode bits) stored in `~/.pi/trusted.toml` and is
invalidated if any of them changes.
Use `/trust` to inspect them and `/trust revoke` to remove approval.

You do not need to restart pi after a settings change.
If the file does not parse, pi reports it once and keeps the old configuration.

`PI_HOME` moves `~/.pi`. Sessions, tools, skills, memory and pasted images all
live under it. Each session keeps its conversation and request state
in `~/.pi/sessions/<project>/<session>/session.jsonl`. Saves append new
facts without repeating message bodies or state snapshots. Related facts share
one JSONL line; an incomplete final line is discarded on the next save.
The same directory holds its claims and other artifacts.

Starting with pi 3.3.0, the first line of each session file declares
`"format":2`. Answers and compaction records require a `restored` list,
which contains byte ranges into existing text and can be empty.
pi leaves older archives on disk and excludes them from automatic cleanup.
`pi -c` continues the newest compatible session. If only older sessions
exist, start a new one with `pi`. Use pi 3.2.x to read format 1 archives.

Diagnostic logging is off by default. `PI_LOG=debug pi` writes one process log
under `~/.pi/logs/` and prints its path; `PI_LOG=trace pi` adds more detail.
Diagnostic logs are independent of session recovery and retention.

`~/.pi/statusline.json` is the layout of the row above and
under the input line. `/status` shows runtime configuration, spending and session paths.
`/context` shows the window budget, ranked sources and compact directories;
percentages use the full model window.
`/context <name>` inspects a prompt/tool or message number;
`system`, `tools`, `messages` and `raw` select complete content views.
Groups show original names. For ambiguous names, completion offers `prompt:<name>`
and `tool:<name>` to select the prompt block or tool definition.

## Develop

Run `cargo test`.
Run `cargo clippy --all-targets`.
Both must pass without warnings or failures.
Run `cargo fmt` before you commit.
Pushing a `vX.Y.Z` tag builds and publishes the release on CI.

## Not built

LSP, a sandbox for `bash`, per-call approval, session branching.
