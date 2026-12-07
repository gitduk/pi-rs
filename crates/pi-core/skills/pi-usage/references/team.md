# Working as a team

Multiple `pi` sessions can collaborate across tabs or separate terminals using roles, `peers`, and `tell`.

## Topology & isolation

- Open named teammates on shared code read-only (`reviewer`) in the same workspace:
  `/session reviewer`
- Open parallel coding teammates in isolated git worktrees under `<repo>/.pi/worktrees/<name>`:
  `/session worktree @coder1 @coder2` (omit `@` to open a plain branch worktree such as `fix/bug` without setting a role)
- Use `/peers` for a quick overview of tabs and same-repository sessions (`working`, `asking`, `done`, `failed`, `idle`).
- Use `/tell <role|id|all> <message>` to send an instruction to a teammate or everyone in the repository without switching tabs.
- Use `/session stop [all]` to stop the current session or every running session in this `pi`.
- `/session @` plus Tab lists the agent presets a role can name; `/session @` with no name after it opens one session per preset, and `/session worktree @` gives each preset its own worktree.
- A role that names an agent preset (`.pi/agents/<name>.md` or `~/.pi/agents/<name>.md`) dresses that session in it: `--role`, `/role` and `/session <name>` take the preset's instructions, tool allowlist, effort and tier cap, and its model unless `--model` named one. A role with no preset stays a plain label.

## Coordination discipline (for models)

1. **Scope**: Call `peers` first. Sessions are grouped into **this repository** vs other workspaces, and `tell` resolves `@role` within the same repository before falling back globally.
2. **Master vs workers**: The session marked `master` coordinates task breakdown, reviews, and escalates ambiguous requirements to the user via `ask`. Workers should stay within their assigned scope / worktree rather than editing sibling files unasked.
3. **Prevent echo loops**:
   - Set `expect_reply: false` on `tell` for FYI updates and final completion reports that need no acknowledgement.
   - Never reply solely to say "got it", "thanks", or "understood" when no new information, concrete question, or handoff is needed.
   - When an incoming message says `No reply needed...` or `Delivery failure notice...`, absorb it or adjust your plan without bouncing a reply back.
4. **Threading**: When replying to a `tell` that expects an answer, target `source` with `reply_to` set to the incoming `event` id.
