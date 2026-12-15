# Files

`PI_HOME` moves `~/.pi`.

| Path                                     | Holds                                      |
| ---------------------------------------- | ------------------------------------------ |
| `~/.pi/settings.toml`                    | providers, models, `[keys]`, `[theme]`     |
| `~/.pi/SYSTEM.md`                        | replaces the built-in system prompt        |
| `~/.pi/prompts/summarize.md`             | replaces the compaction summary prompt     |
| `~/.pi/prompts/subagent.md`              | replaces a subagent's own prompt           |
| `~/.pi/AGENTS.md`, `AGENTS.md`           | instructions: yours, a project's           |
| `~/.pi/skills/`                          | skills: a directory with a `SKILL.md`      |
| `.pi/skills/`                            | a project's skills                         |
| `~/.pi/agents/*.md`                      | agent presets a `subagent` call can name   |
| `.pi/agents/*.md`                        | a project's agent presets (they win over `~/.pi/agents/`) |
| `~/.pi/MEMORY.md`                        | memory: global, the same for every project |
| `~/.pi/tools/`                           | script tools                               |
| `~/.pi/.env`                             | script environment and `$NAME` values, mode `0600` |
| `.pi/tools/`                             | a project's script tools                   |
| `~/.pi/images/`                          | images pasted with `ctrl+v`                |
| `~/.pi/statusline.json`                  | the layout of the statusline rows          |
| `~/.pi/statusline.d/`                    | named scripts the layout may draw a value from |
| `~/.pi/sessions/…/<id>/statusline.json`  | that session's last run's numbers, so a resume opens with them |
| `~/.pi/sessions/<project>/<session>/session.jsonl`    | one session's conversation and request state |
| `~/.pi/sessions/<project>/<session>/`    | claims and session artifacts |

At startup, pi deletes sessions with no activity for 90 days.
It also deletes pasted images with no repeated paste for 90 days.
`keep_days` in `settings.toml` changes this interval. `0` keeps everything.

Diagnostics are off by default. `PI_LOG=debug pi` writes one process log to
`~/.pi/logs/<start-time>-<pid>.jsonl` and prints its path. `PI_LOG=trace pi`
adds detail. Files use mode `0600` and stop recording at 64 MiB. They stay
independent of session switching and retention. Clear diagnostic files manually.
Complete conversations and tool content stay in session archives.

## Memory

pi records memory without a request.
When you state a preference, correct a habit, or settle a decision, the model
writes a line with `memory`.
Memory is one global file, `~/.pi/MEMORY.md`: it holds the user's habits and
preferences, never one project's facts, and there is no per-project memory.
pi shows each line as the model writes it.
The next session or compaction includes that memory.

Write one line per entry, starting with `[YYYY-MM-DD]` — the date it was
recorded — then a natural-language note. A measured result uses its measurement
date and names the environment. Say when to recheck a result that may change.
For conditional behavior, state when it applies and what to do.

Memory has a total limit of 16 KiB.
pi refuses a change that would increase memory beyond this limit until the model
combines or removes lines. The file is plain Markdown.
`/edit` lists its path.
You can edit or delete it.
Subagents and runs with `--tier read`, `--tier net`, or `--no-context-files`
never write memory.
