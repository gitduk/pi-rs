# Tools

The built-in tools are `read`, `write`, `edit`, `glob`, `grep`, `bash`, `fetch`,
`skill`, `subagent`, `models`, `memory`, and `peers`; a team session also gets
`ask` and `unread`.
MCP servers and scripts can add tools.

## Model catalog

`models({})` lists locally known model IDs, reported context and output limits,
capabilities, and prices per million tokens. It uses the same configuration and
discovered facts as model selection. It sends no network requests and returns no
connection secrets. Configuration and catalog updates refresh its data.
Running agents also see these updates. `discovery` reports `pending`, `ready`,
`failed`, or `not_configured`. A query briefly waits for discovery already in
progress without starting another network request. If still pending, query again
rather than reading connection files. A failed refresh can retain earlier data.

`null` means unknown or unconfirmed. Zero prices are unconfirmed because missing
rates also default to zero. Default capability values are not proof of remote
support. The list does not verify live availability or establish model speed.

Query when selecting an alternative model for a subagent. Use a returned ID as
`subagent.model`. Reuse earlier results unless they are outdated or a choice
fails. Otherwise omit `model` to inherit the caller's model.

## Subagents

`subagent` takes `description` and a self-contained `prompt`. It uses a separate
context and returns its final message. It does not receive the caller's conversation
or skill bodies already loaded there. Pass applicable skill names in `skills`.

Optional `skills` preloads the full instructions and sources before the task
starts, in the supplied order. Missing, unreadable, or oversized skills fail the
call before the child runs. Omit it or pass `[]` to preload none. Preloading
works without the `skill` tool and does not grant tools. Allow `skill` if the
child needs a skill's supporting files or additional instructions. `--no-skills`
also disables preloading.

Optional `model` selects a model through an existing provider connection, using the
same model names as the main session. Omit it to inherit the main session's model.
Optional `agent` (when presets exist under `.pi/agents/*.md` or `~/.pi/agents/*.md`)
applies a preconfigured `model`, `effort`, `tier` cap, `tools` allowlist, `skills`,
and instructions; explicit `model`, `tools`, and `skills` override or extend it.
Optional `tools` is an allowlist of exact tool names. Omit it to inherit tools;
`[]` disables all tools. It cannot grant tools unavailable to the caller or enable
nested delegation. The allowlist also applies to tools discovered during the task.

For exploration, pass the exploration skill's name in `skills`, supply
`tools: ["read", "glob", "grep", "skill"]`, and ask the child to investigate at
the required depth and report findings with paths and line numbers.
Check the available tools before selecting
them. Allowing a shell, script, or MCP tool also allows that tool's side effects.

Optional `verify` runs a shell command after the child stops, with the caller's
permissions, independently of the child's tool allowlist. Omit it for exploration
that needs no separate check.

Optional `timeout_ms` limits total runtime, including progress. Its default is
30 minutes and its maximum is one hour. Reaching the budget returns an unfinished
result and preserves the child transcript. Cancellation cleanup can extend past
the runtime budget. Verification runs separately.

`background` defaults to `true`: a call submits a task and returns its `task_id`
immediately. Model, tool, and skill validation happens before submission. The task
continues after the calling turn ends. Its terminal result arrives automatically in
the originating session, including when that session is idle. Manage it through the
existing background task controls. Stopping a task cancels it; exiting the process
stops all tasks. Background subagents cannot be restarted. Set `background: false`
to wait synchronously. Hosts without background execution do not offer this
parameter.

Synchronous calls in a parallel batch finish before the caller resumes. Use short probes
before assigning long tasks to unfamiliar connections. For a basic check, choose
an explicit expected answer and small budgets instead of a full codebase survey.

## MCP tools and prompts

Each server in `[mcp.<name>]` supplies tools as `<name>__<tool>` after it lists
them. `command` and `args` start a server over stdio. `url` connects over
Streamable HTTP. If a server cannot start, pi lists `<name>__unavailable` with
the reason. `/mcp` shows servers and tools. `/mcp restart` reconnects them.

pi stops waiting for an unanswered call after one hour.
A server's prompts are also commands.
`/<name>:<prompt> [args]` requests the prompt text from the server and submits
it. Each argument receives one typed word. The last argument receives the
remaining text.

## Shell commands

`bash` waits for a foreground command to exit.
In interactive mode, `background: true` returns a command ID immediately.
For example: `{"command":"python3 report.py","background":true}`.

The same tool controls background commands:

- `{}` lists background commands.
- `{"output":3}` reads a command's output.
- `{"output":3,"wait":true}` waits until the command prints something new, sends
  a result, or ends, then reads only what is new.
- `{"stop":[3]}` stops commands.
- `{"restart":[3]}` starts commands again under their existing IDs.

`output`, `stop`, and `restart` each accept one ID, a list of IDs, or `"all"`.
They reject empty lists so an unintended empty value cannot affect every command.
Background results open later turns when the checkout is idle.
Commands appear above the input. Click a command to open its output.

Shell calls show the original command with shell highlighting.
Named wrappers show the tool name and supplied arguments with tool-call colours.
Expanding a command shows the actual launch command, working directory, and
output. The original call and launch specification survive restart and session
recovery. User stop and restart actions reach the model before its next
response.

A foreground command stops after 30 minutes unless the call sets `timeout_ms`,
which may name up to one hour. A background command has no deadline unless the
call sets `timeout_ms`.
pi never moves a running foreground command to the background on its own.
Interrupting the run stops the command's process group.
One-shot runs and subagents offer only foreground commands.
A subagent call returns a task when the host offers background execution; otherwise
it waits.
Background commands stop when pi exits.

Use cron for work that must continue after pi exits.

## Script tools

A script is executable code.
A tool is a named interface the model can call directly.
A tool can use a script as its implementation.
Keep task scripts in the workspace. Run these scripts through `bash`.
Repeated script execution does not require a new tool.

Reserve the home and project `tools/` directories for registered tools.
New project tools belong in the project's `.pi/tools/` by default.
This includes tools that depend on project code, data, paths, or configuration.
The model receives the resolved path in `<project_tools>`.
Use the global directory only when the user requests a tool shared across
projects. If the write boundary blocks the project directory, do not use the
global directory instead.

Keep a skill's helper scripts inside that skill's directory.
Each supported script in `~/.pi/tools/` defines one tool.
Use one of these formats:

- A script whose first line is `#!`. Write `description`, `[required]`, and
  `[optional]` as TOML in a `# ---` comment block immediately below that line.
- A cargo script named `*.rs`. Use `[package] description`,
  `[package.metadata.pi.required]`, and `[package.metadata.pi.optional]`.
  This format requires `cargo +nightly -Zscript`.

You can omit either argument table.
Each entry maps a parameter name to its string description.
If pi cannot read a script's interface, it lists the tool as unusable with the
reason.

`~/.pi/.env` holds `NAME=value` lines for the scripts' initial
environment, such as a service key.
A background wrapper loads these values only for its subprocess.
Ordinary `bash` calls do not receive them.
`$NAME` in `settings.toml` reads this file too, so a provider key needs no
export in the shell.
For checkout scripts, use the nearest `.pi/tools/` up to the repository root.
Outside a repository, use the workspace's `.pi/tools/`.
The directory holding that `tools/` keeps its `.env` beside it.

When both directories contain the same name, pi offers the checkout's tool.
It reports the other tool as skipped.
Built-in tools also keep their names.
pi skips a script that uses a built-in name and reports the conflict.

To create a named background wrapper, set `background = true` in the tool's
metadata. For a shebang tool, use the top level of its comment block.
For a Rust tool, use `[package.metadata.pi]`.
The wrapper runs through the bash background executor.
Manual calls such as `/telegram` keep their names.

The wrapper supplies JSON on stdin.
It copies declared arguments into the environment.
It saves the launch specification for restart.
These wrappers are available only in interactive sessions.

## Script events

A script can write JSON lines to file descriptor 3 (fd 3), specified by
`PI_EVENTS_FD`.
What it may say there, and what pi writes back, is `references/events.md`.

## Questions

A question has up to 9 options.
Each option is the line the person would send to select it, so it speaks in
their voice and calls the model `you`.
It can contain words for the model or a command such as `/compact`.
The option list appears above the input, even when the input is empty.
It uses completion-list keys:

- `↑` and `↓` move between options.
  Alternatives are `ctrl+j` and `ctrl+k`, or `j` and `k` in Vim Normal mode.
- `enter` sends the highlighted option.
- `session` copies the option to the input for submission or editing.
- `esc`, or `q` in Normal mode, closes the question unanswered.

Typing narrows the options by their words or number.
If no option matches, `enter` sends the typed words as the person's answer.
To select several options, use `space` while the input is empty or in Normal
mode. `enter` sends the marked options as one prompt, one option per line.
A command must be selected alone.

## Example tools

The repository's `examples/tools/` holds tools to copy:

- `search` searches the web.
- `judge` asks a judgment model and reads its key from `.env`.
- `wechat` connects the session to a WeChat chat.
  Request it, then scan its QR code on first use.
  Phone messages arrive as turns, including `/stop`.
  Questions show numbered options.
  Reply with one number or several, such as `1 3`.
- `telegram` connects through a Telegram bot and shows question options as
  buttons. Tap a button to select one option.
  Put a token from @BotFather in `.env` as `TELEGRAM_BOT_TOKEN`.
  Open the link or scan the QR code on first use.
  pi accepts messages only from the account that opened it.
  Delete `~/.pi/telegram.json` to pair another account.

`wechat.rs` and `telegram.rs` require nightly cargo and compile on first use.
Both send progress before the run ends and retry temporary send failures.
Unsent pieces stay in memory, in order, until another incoming message triggers
a retry. Stopping the channel discards that queue.
To update either tool, copy the script again.
Restart its background command along with the updated pi.

## Hooks

Each `[[hooks]]` entry runs a command for specified events.
It receives the event as one JSON line on stdin.
Tool hooks control or supplement calls:

- On `tool.before`, exit 0 permits the call.
  Exit 2 refuses it with the hook's output.
  A failure or timeout also refuses the call.
- On `tool.after`, the hook's output joins the result.

pi also waits for run hooks:

- `run.start` runs before the first model request and receives the prompt.
  Its output on exit 0 becomes a note to the model.
- `run.stop` runs when the model would stop and receives its reply.
  Exit 2 continues the run with the hook's output.
  This can happen at most three times per run.

Other events only notify hooks.
These are `tool.denied`, `turn.start`, `turn.end`, `compacted`, `retrying`,
`warning`, `run.done`, and `run.failed`.
`turn.end` includes the reply text. `run.failed` includes the error.
A user stop is not a `run.failed` event.
pi queues these hooks separately from the run, one at a time.

Their output does not reach the model.
A subagent's calls pass the same gates, but its events stay with the subagent.
A hook has fd 3, as a script does.
It can send a runtime `prompt` with `back: true` and wait for the person
without a time limit. See `references/events.md` for the frame format.
The repository's `examples/hooks/ask-first` holds an irreversible `bash` call
until the person permits it.
The `pi-usage` skill's own `settings.toml` shows the configuration format.

## Skills

pi reads script and skill directories during the session.
New or updated scripts and skills appear in the next request to the model.
A skill's `/name` command becomes available the next time you type.
A skill is a directory containing `SKILL.md`.
Use `~/.pi/skills/` or the nearest `.pi/skills/` up to the repository root.
Outside a repository, use the workspace's `.pi/skills/`.

A skill can declare workspace-relative file globs in its YAML header:

```yaml
name: rust-conventions
description: Rust coding conventions
paths:
  - "**/*.rs"
  - "**/Cargo.toml"
```

After reading a matching file, pi reminds the model to load the skill before
making changes. The reminder repeats until the skill's instructions load
successfully and in full. Truncated output does not mark instructions as loaded.
Reading a reference file does not count as loading the skill.
Context compaction resets loaded skills, so pi can remind the model again.
Resuming a session restores this state from its retained history.
Omitting `paths` leaves the skill available without file-based reminders.
Directory listings, saved output, and file access through bash do not trigger them.

These follow the same location rules as scripts.
If both locations contain the same script or skill name, pi offers the project's
version.

The built-in `tool-creator` skill teaches the model to write tools.
`pi-usage` holds these pages: what a session, a tool, a script or a file does,
and how to add a model provider or an MCP server.
`architecture` guides the model to review a project's structure, or to design
structure before it builds a change.
`statusline` sets what the row above and under the input line shows.
A skill with the same name on disk replaces the built-in.
