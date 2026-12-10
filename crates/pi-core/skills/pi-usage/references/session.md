# A session

| Input                              | Does                                          |
| ---------------------------------- | --------------------------------------------- |
| `/new`, `/resume [id]`, `/title`   | start, switch, name a session; an untitled one is titled from its first question; the team belongs to the repository, so `/new` leaves it running; `/new team` starts it over |
| `/rewind <said>`, `esc esc`        | go back to something you said                 |
| `/model [name]`                    | list the models, or move the session to one   |
| `/model refresh`                   | refresh model lists from providers           |
| `/effort [level]`                  | `off` `low` `medium` `high`, from now on      |
| `/session [name ...]`, `/session worktree [name ...]`, `/session close`, `/session stop [all]` | open one session per name in this workspace, each labelled by its name as the title and none with a role (waking a member is `@role`'s job) — a bare `@` opens one per agent preset — or in `<repo>/.pi/worktrees/<name>` under `worktree` (creating `wt-<n>` with no args; prefix `@name` to also set its role, a bare `@` giving every preset its own worktree) — close the current one (`x` in Normal mode on an empty line), or stop active run(s); switch open sessions via `H`/`L`, click, or wheel |
| `/role [name]`                     | say what part this session plays in a team, or drop it |
| `/peers`                           | show teammates in this team and external pi instances         |
| `/tell <role\|id\|all> <message>`  | message a teammate (`@role`/`all`) or external pi (session id) |
| `/mv <dir>`                        | move this session and its background commands to another directory |
| `space` (Normal), `/focus [@role]`, `/team` | one member's own transcript, or the whole group chat |
| `/compact [focus]`                 | summarize everything but the working tail     |
| `/<tool> [key=value…]`             | run a named tool. Background tools return immediately |
| `/mcp`, `/mcp restart [name]`      | list MCP servers and tools, or reconnect      |
| `/edit [file]`                     | list or edit settings, prompts, `AGENTS.md`, and memory |
| `/keys`, `/help`                  | show bindings or commands |
| `/exit`                            | exit pi, as with `ctrl+d`                     |
| `/status`                         | runtime configuration, spending, diagnostics and session paths |
| `/context`                            | window budget, ranked sources and compact directories; % of full window |
| `/context <name>`                      | inspect a prompt/tool or message number; completion uses `prompt:` and `tool:` for ambiguous names |
| `/context system`, `/context tools`        | full system prompt or all tool definitions |
| `/context messages`, `/context raw`        | all message numbers, or full prompt and tool definitions |
| `/<skill> [args]`                  | run a skill (also one-shot: `pi "/commit"`)   |
| `!<command>`                       | run a shell command and record its output     |
| `!!<command>`                      | start one in the background and keep typing   |
| `./path`                           | complete a workspace file (`~/` for home)     |
| click a code block's label         | copy the code, or the source of a diagram or table |
| drag, double or triple click       | copy the text, a word, or a line              |
| `ctrl+v`                           | paste a clipboard image as `[Image #n]`       |

Slash completion lists tools directly (for example, `/wechat`), then offers
their `key=value` arguments. Descriptions mark tools with `[tool]` and skills
with `[skill]`. Existing commands keep their names when a tool has the same
name. There is no `/tool` entry point.

`ctrl+k` opens and focuses (and clicking the statusline `jobs` badge toggles) the
background commands drawer above the input, covering running commands and
finished results waiting for idle delivery. `ctrl+k` and `ctrl+j` move between
commands.
`ctrl+j` below the last command or `esc` returns to the draft at its original
cursor position. pi highlights the selected command.

- `x` stops the selected command.
- `r` restarts the selected command.
- `X` stops every running command in this workspace.
- `enter` expands or folds the selected command's output.

Stopped rows stay available while focused so you can restart them.
Completion lists and reading pages keep their own keys.
Insert mode keeps its editing keys apart from `ctrl+k`.
`/keys` includes this help.

While a model reply is generating, completed background results and additional
messages you type wait for that reply to finish. After its tool calls complete,
they enter the next model request in the same run. A reply with no tool calls
also continues when messages are waiting. Generation is never interrupted.
Waiting messages show in the row over the input line, and `up` takes them back. Typed
messages use a separate queue, so commands waiting for the run to end do not
hold them back. Remote inputs continue to wait for their own run.

A `!` command waits for the run to release the transcript.
It then runs to completion without a timeout.
A `!!` command uses the same background executor as the model's background
commands. It returns an ID immediately, without waiting for the transcript or
command completion. You can start it while a reply is generating.
Its output reaches the model when the command ends, together with other waiting
results.

Only one pi can open a session at a time.
