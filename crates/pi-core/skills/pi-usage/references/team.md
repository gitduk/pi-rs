# Working as a team

The main checkout and its worktrees share a team. One interactive pi process
owns the feed and roster. A second process opens its own chats and keeps the
team read-only until you restart it. To contact another process, use its
session ID from `/peers` with `/tell <id> <message>`.

Solo messages stay out of the team feed. Summoning a teammate shares
subsequent team messages. Include any earlier context the teammate needs.
A task keeps the role it started with, including when you change roles
during execution. A team conversation can move within its repository.

## Addressing a message

- Plain messages go to the selected session. Explicit mentions override
  the recipient for one message. Team messages remain shared.
- Type `@reviewer` to bring a role into the team. Once it is up, type
  `@reviewer` again to wake it to read the team feed when it has unread
  team messages; with none, it stays idle and reports no unread messages.
  Type `@reviewer check the
  patch` to send work to it, even while viewing its transcript.
  `@coder @reviewer check the patch` sends the same task to both.
- `@all <message>` reaches the active roles, including one in focus.
  It skips unused presets and detached sessions. The person's
  `/tell <role|all> <message>` uses the same local routing.
- Use `/session stop` to stop the selected session and clear its queue.
  Use `/session stop @reviewer` for one member or `/session stop all` for
  all local sessions. Stopping a member pauses automatic handoffs until
  your next team message, even if the director is still deciding.

## Membership and workspaces

- `/session reviewer` opens a plain session titled `reviewer`. A bare
  `/session @` opens one titled session per preset.
- `/session worktree @coder1 @coder2` opens teammates in separate Git
  worktrees under `<repo>/.pi/worktrees/`. Omit the `@` to open a branch
  without assigning a role. `/session worktree @` gives each preset a worktree.
- `--role` and `/role <name>` join a role. A matching preset in
  `.pi/agents/` or `~/.pi/agents/` supplies instructions, tools, effort,
  tier cap and model. An explicit `--model` takes precedence.
- The saved roster determines which members reopen. In the owning process,
  `/new` starts a fresh conversation and clears the feed and roster.
  Other open sessions keep their transcripts and roles. Mention a role
  again to bring it back.

## Automatic handoffs

A successful team turn can release one or more public follow-up tasks.
A named recipient starts when free, even without a director. Independent
tasks for different members can run together. A reply alone ends the turn.

If a role lists `tools`, it must include `handoff` to propose work. The
sender's tier must cover the recipient's tier. If the sender has a tool
list, the recipient must also have one and it must be a subset of the sender's.
To assign work that needs broader permissions, send `@role <task>` yourself.

With multiple alternatives, `[team_director]` sends the task, eligible idle
candidates and recent team message excerpts to the configured `/systemone`
endpoint. If all candidates are busy, the task waits for one to become free.
If the director is missing, declines, fails or returns a low-confidence
choice, the feed asks you to assign the work. Send `@role <task>` to do so.

Your next team message cancels pending handoffs and blocks late requests
from the previous instruction. A running member can propose new work once
it receives your new instruction. Each message resets both limits of six
automatic turns in total and three consecutive turns for one role. The feed
lists each task that needs your help when a limit stops its delivery.
Stopping the team cancels pending handoffs too. The feed keeps the history.
Restarting pi does not replay pending work.

## Coordination for models

1. Your closing reply goes to the shared feed. Report findings once.
   The person can use `/tell`. Models have no private messaging tool.
2. Stay within your assigned scope and worktree. Use `ask` for questions
   that need the person's input.
3. Use `peers` to find open teammates. Give each independent follow-up
   one `handoff` with the context, next action and expected result. Finish
   your turn without waiting. Writing `@role` in a reply only shares text.
   - `handoff({"role":"qa","task":"Verify the login fix and report failures"})`
     sends the task directly to QA.
   - `handoff({"candidates":["qa","reviewer"],"task":"Check the login fix"})`
     asks the director to pick one.
   - `handoff({"task":"Assign an owner for the release checklist"})` asks
     the person to choose. Omit the call entirely when work is complete.
4. Avoid repeating earlier messages or sending acknowledgments. End quietly
   when no reply is needed.
5. On each delivery you receive a summary of recent messages. Follow the
   `unread before=<seq>` hint for older context when the task needs it.
