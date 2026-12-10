# Working as a team

Multiple `pi` sessions collaborate across tabs or separate terminals through one shared team feed. There is no private line between sessions: a model has no `tell`, and everything it says to the team is said in the team.

## Topology & isolation

- Wake a named teammate on shared code read-only (`reviewer`) in the same workspace:
  `@reviewer` in the input opens it lazily (a bare `/session reviewer` only opens a
  plain session titled `reviewer`, without a role)
- Open parallel coding teammates in isolated git worktrees under `<repo>/.pi/worktrees/<name>`:
  `/session worktree @coder1 @coder2` (omit `@` to open a plain branch worktree such as `fix/bug` without setting a role)
- Use `/peers` for a quick overview of teammates in this team and external `pi` instances (by session id).
- Use `/tell <role|id|all> <message>` (`all` / `@role` stay within this team; pass an external session id from `/peers` to message another `pi` process).
- Use `/session stop [all]` to stop the current session or every running session in this `pi`.
- `/session @` plus Tab lists the agent presets; `/session @` with no name after it opens one session per preset (titled, without a role), and `/session worktree @` gives each preset its own worktree.
- A role that names an agent preset (`.pi/agents/<name>.md` or `~/.pi/agents/<name>.md`) dresses that session in it: `--role`, `/role` and `/session worktree @name` take the preset's instructions, tool allowlist, effort and tier cap, and its model unless `--model` named one. A role with no preset stays a plain label.

## Coordination discipline (for models)

1. **One team, one conversation**: you have no way to message a member privately — no `tell`. Your closing text *is* your message to the team, and every member (and the person) reads it. Say what you did or found there, once.
2. **The person leads**: whoever is typing coordinates task breakdown, reviews, and asks themselves through `ask`. Teammates stay within their assigned scope / worktree rather than editing sibling files unasked. No session owns the team: the feed and its members belong to the repository's main checkout, shared by every worktree, so `/new` opens a fresh chat in the same one and `/new team` starts the team over.
3. **Who runs next** is not yours to decide: the person names someone with `@role`, or the team's director picks the next member when a turn settles. If work should go to a teammate, say so in the team ("@reviewer, these numbers need checking") and end your turn — do not wait for an answer you cannot solicit.
4. **No echo**: never restate a message that is already in the team, and never answer "got it", "thanks" or "understood". If a message says `No reply needed`, absorb it and end quietly.
5. **Read what the task needs**: a wake hands you the newest feed entries and counts what it left behind (`N more, whole … before=<seq>`). Page back with `unread before=<seq>` when the thing you were asked about actually depends on them, not before.
