# Changelog

What changed for the person using pi, release by release. The format follows
[Keep a Changelog](https://keepachangelog.com/1.1.0/) and versions follow
[SemVer](https://semver.org/): a major version means the settings file, the
session store or the tool script protocol changed shape.

Releases before 3.0.0 are recorded in the commit history, not here.

## 3.3.4 - 2027-01-01

### Added

- Completed remaining MCP protocol surfaces:
  - Resources & URI templates: discovered on connect (with bounded pagination,
    timeouts, and monotonic list ordering) and refreshed on
    `resources/list_changed` (preserving prior lists on transient errors),
    exposed via `<server>__list_resources` / `<server>__read_resource`
    (size-bounded, timed, and cancellable), `/mcp`, `/mcp resources [name]`
    (reporting unknown or non-`Up` server status), and `/mcp read <server> <uri>`
    (with server-name completion and quoted/space-containing URI support);
    embedded `resource` and `resource_link` tool content blocks now render
    directly instead of raw JSON.
  - Roots (`roots/list` reporting the workspace `file://` URI, including
    absolute fallback on uncanonicalized paths), server log forwarding
    (`notifications/message` to `tracing` under `pi::mcp`), per-call progress
    notifications (`ctx.progress`), and best-effort timeout-bounded
    `notifications/cancelled` when a tool call or resource read is cancelled or
    times out.
  - Elicitation (form & `http`/`https` URL modes) routed through the
    session-owned host question channel with `[mcp:<server>]` attribution,
    required/optional/default hints, non-colliding skip options, empty-required
    rejection, and one-shot retry on invalid boolean/number replies;
    non-interactive and sub-`Exec` hosts do not advertise it, and connected
    servers reconnect automatically when host capabilities change.
  - Sampling (`sampling/createMessage`) routed through the session's active
    model (rebound after `rearm_host` updates the agent) with structured
    user/assistant roles, `temperature`, mapped `stop_reason`, idle timeouts, a
    2-call concurrency limit, request validation and cancellation handling, and
    mandatory per-call approval displaying the target model, message/byte
    counts, system prompt presence, and a preview.
  - OAuth 2.0 for remote HTTP MCP servers (optional `[mcp.<name>.oauth]`
    settings with `$ENV` expansion, validation of empty `client_id`/scope
    tokens, scope display with redacted `client_secret` in trust review,
    RFC 9728 metadata binding & HTTPS-or-loopback endpoint checks, structured
    `WWW-Authenticate` challenge extraction, PKCE / RFC 9207 multi-connection
    loopback login via `/mcp login <name>` with persistent session-bound URL
    notices and duplicate-login/URL-change guards, credential removal via
    `/mcp logout <name>` with surfaced restart errors, and URL-bound `0600`
    credential files with advisory `.lock` refresh coordination under `0700`
    `$PI_HOME/mcp-oauth/`).
- Per-session copy-on-write file checkpoints under `<session>/checkpoints/`
  (keeping `session.jsonl` at format 2), capturing `write` and `edit` changes
  along with Unix modes and created parent directories before each write,
  serialized with an exclusive lock file (`checkpoints/.lock`) and durable
  parent-directory fsyncs. `/rewind` shows per-turn file/untracked-tool
  badges (including direct `!` shell commands), prompts for confirmation before
  touching files (session-bound, cancellable with `esc`/`ctrl+c`, preserving
  any unrelated editor draft or question marks), detects external edits and
  symlinks, reports snapshot/preview errors explicitly, detaches recorders from
  background subagents, and saves a one-step redo snapshot (including withdrawn
  team feed entries) recoverable with `/rewind redo` or `/rewind redo overwrite`.

### Security

- Script input can no longer change project trust, restore files or run MCP
  management commands. Revoking approval also invalidates other sessions and
  disconnects models whose project provider is no longer available.
- `--tier write` now allows writes only inside the workspace instead of
  implicitly including `$PI_HOME` (`~/.pi`).
- Project-level reaching settings (`mcp`, `hooks`, `keep_days`, `tier`,
  `team_director`, and `provider.*`), `.pi/tools/`, and sibling `.pi/.env`
  are now skipped until explicitly approved with `/trust`. Approval is
  keyed by canonical project root and a SHA-256 fingerprint (covering resolved
  symlink targets and mode bits) in `$PI_HOME/trusted.toml` under an exclusive
  file lock. `/status` shows the trust state and exact commands, URLs, scripts,
  and redacted headers/keys; `/untrust` removes approval.
- `hooks` and `mcp` now run only under `--tier exec`.
- Replaced derived `Debug` impls on `llm::mask` types (`Mask`, `Entry`,
  `Restorer`, `Armed`, `Sessions`) so keys and secret values are never printed
  in debug output.
- Replaced predictable `.pi-tmp` temp files in `write`/`edit` with unique
  `create_new` siblings (`.<nonce>.tmp`) to avoid symlink overwrites and
  concurrent collisions.
- Bounded `mcp::schema::inlined` with global node and recursion depth limits
  and recursive `$ref` stripping inside truncated subtrees.

### Fixed

- Projects with model entries for an unapproved provider can start using
  the global configuration.
- Rewind checks the preview again before restoring files, tracks writes under
  additional prompts during a run, and keeps redo data when saving fails.
  Checkpoint logs accept a missing final newline and report corrupt records.
- MCP supports resource-only servers, routes progress to the correct call,
  releases servers when sessions close, and prevents concurrent token refresh
  from undoing logout.
- `agent` compaction `repeated()` now matches tool results against the
  immediately preceding `Answer`'s calls so reused call IDs across turns no
  longer drop unrelated history, and interns call keys to avoid cloning large
  arguments per result.
- `agent` silent-truncation detection now preserves a provider-narrowed
  `named_window` instead of shadowing it with the spec window, and tailors the
  refit message when triggered by zero output tokens at `MaxTokens`.
- `agent::event::channel` now recovers from poisoned mutexes instead of
  panicking (including inside `Drop`).
- `subagent::resolve_connection` returns an invalid-input error instead of
  panicking on an empty candidate list.
- `pi-tools` `process::Group` now disarms after reap/empty confirmation to
  reduce PID-reuse `SIGKILL` risk, and `alive()` uses checked `try_from`.
- `grep` now supports cancellation, skips retaining full file text in
  `files_only` mode, and caps retained `note_view` text at 32 MiB.
- `tool::state::write_private` now syncs file contents and parent directory;
  team `feed.jsonl` syncs appends, tolerates/truncates corrupt unterminated
  trailing lines with bounded reads and `seq` validation, and surfaces recovery
  notices via team system events.
- `background::take_over` now parses before removing `background.json`, moves
  corrupt files aside to `.json.corrupt`, and syncs parent directories after
  unlinks.
- TUI exit (`settle_all`) now reports `session.unsaved()` for every open
  session, not only the team archive.
- Validated `SessionId` on `Store::filed`, `Store::relocate`,
  `Store::resume_move` family members, and `/resume` (with trimming) to avoid
  panics on blank or oversized identifiers.

### Changed

- Reduced work during transcript compaction, checkpoint previews and MCP
  refreshes. File-only redo no longer copies the entire conversation.
- Removed the expired `Store::drop_stale_history` migration helper.
- Split `driver/background.rs`, `core/session.rs`, and
  `ui/src/tui/statusline.rs` into focused submodules, and extracted phase
  helpers from `Ui::flush` in `ui/src/tui/frame.rs`.

## 3.3.3 - 2026-12-31

### Changed

- Links and bare file paths in answers, the team feed and tool calls are
  clickable: right-click opens an `http`/`https`/`mailto` URL in the desktop
  handler, or a file in the editor at the line and column the link, call or
  `:line:column` suffix names, with hover underlining the target. Links in a
  teammate's reply resolve against that member's workspace, and `file://` URIs
  are accepted.
- Collapsed groups of tool calls and reasoning now show up to three rows
  by default. Individual steps can still expand in place to seven rows when
  space allows.
- Team handoffs are now recorded as structured `Handoff` entries (retaining
  the full task text in the archive) and rendered as compact, expandable
  `↪ @target  <summary>` lines that omit the sender when following the same
  speaker's turn, expand in place or onto a reading page following the shared
  `Fold` rules, and skip the redundant `handed off to` note on immediate
  dispatch.
- Team prompts now show their recipient beside the send time on the first
  line (`@role · HH:MM`) instead of adding a separate `You to @role` header
  row, reserving right-hand space during wrapping so long prompts keep the
  stamp aligned with `❯`.
- The team live dock now places elapsed time before the status label and
  shows completed tool counts plus a steady `working…` label instead of
  rotating through individual tool names.
- A bare `@role` mention for an active teammate with no unread team messages
  now flashes `@role has no unread messages` instead of doing nothing.

### Fixed

- Right-clicking a path in `label:src/main.rs`, `label：src/main.rs` or
  `参见（src/main.rs）` opens just the file. Line and column suffixes still work.
- Clicking a grouped tool call opens the full text on a separate page when
  an argument or output line is too wide to fit.
- If a tool group scrolls between mouse press and release, the click no
  longer opens a different step.
- In search and reading views, you can start a text selection by dragging
  from the jobs indicator.
- Redrawing collapsed tool calls reuses syntax highlighting for unchanged
  headings, reducing work on each refresh.
- Auto-restarting into a newly installed build now waits while the team has
  queued handoffs, pending director decisions, active team turns, or queued
  session inputs, instead of shutting down and cancelling pending handoffs.

## 3.3.2 - 2026-12-30

### Breaking

- **Team storage switched to split files under `team-<hash>/`.** pi now stores
  the roster and read cursors in `roster.json` (with `roster.json.bak`) and the
  timeline in append-only `feed.jsonl`, locked by `.team.lock`. Existing
  `roster.json` entries with an active `primary_session.Open` migrate into
  `members` as `@pi` when unambiguous; new writes omit `primary_session`.
  Previous `team-v2.json` files are left untouched and are not imported.

### Changed

- An unroled session that starts a team now joins the roster as `@pi`
  (without applying a preset of the same name), so it can be mentioned,
  stopped, handed off to, included in `@all`, and reopened through the same
  member path as every other teammate. Direct `--role` and `/role` joins do
  not create an extra `@pi`.
- `/peers` shows `@role`, state, workspace, and Git branch (empty outside Git
  or on a detached `HEAD`) for local sessions, keeping exact copyable IDs for
  external instances. Team presets, new default member workspaces, and director
  config resolve from the repository's main checkout (`team_root`).
- A thin line runs down the left margin of each team reply, bright beside
  the speaker and faded along the body. Role colours stay consistent in the
  feed, live activity, questions and mention suggestions as teammates join or
  leave.
- A team member can use `handoff` to give a follow-up to one open teammate
  after a successful turn, even without a director. Independent work can
  start while other members are busy. The director now chooses only between
  proposed alternatives. If no choice is reliable, the feed asks you to assign
  the task. A reply alone never starts another turn.

- Long team chats keep the latest 500 entries in view and compact the log
  in batches of 100 as older entries expire.
- A skill whose instructions exceed one tool result (30,000 bytes) is no longer
  skipped at startup or refused when loaded. Startup still lists it and warns
  `skill too long — …`; loading returns the full instructions, spilling past one
  result the way any large output does.
- Mentioning an awake teammate with a bare `@role` wakes it to read the
  team feed since its last turn and carry on its work, like addressing
  someone in a group chat — only when it has unread team messages; with
  nothing unread the mention does nothing. A sleeping role is still just
  summoned.
- The team live dock names the tool each running member is in and shows
  queued-only members without a spinner. Clicking a member there switches to
  its session.

### Fixed

- Clearing a restored team role keeps subsequent messages private. Session
  listings follow membership changes, including failed joins, and `/tell pi`
  can reach a saved teammate before the team is open.
- Explicit roles keep their preset permissions across resume, startup and
  worktrees. Summoning a teammate in the current checkout preserves the
  initiating conversation and refuses conflicting member names.
- Automatic updates preserve and reopen every open team member (including an
  empty `@pi`), refusing to restart when a required member save fails.
  Legacy `primary_session.Open` rosters migrate safely on load and stay
  read-only with original data intact on role/preset/archive conflicts.
- Reassigning team work blocks late handoffs from the previous instruction.
  Automatic handoffs respect role permissions. When an automatic turn limit
  is reached, the feed lists each task that still needs an owner.
- Waiting for busy teammates no longer rereads the director's credentials
  on every scheduling pass.
- A role requesting a worktree reports Git errors and main checkout name
  conflicts before it can start work in a shared checkout.
- Interrupted team resets finish when the next writer opens the team.
  A feed with a missing roster and no reset marker stays on disk and
  reports an error so a new team cannot inherit its messages.
- Closing any team member (including `@pi`) keeps unrelated chats private
  and leaves remaining teammates running without electing a replacement.
  Rewinding one recipient's history leaves other copies of a broadcast intact.
  Stopping a session can no longer lose track of a queued team message during
  delivery.
- Repeating `--role` reopens the existing member. A failed role save keeps
  the previous role and preset. Worktrees reject conflicting role requests.
- Mentions recognize Chinese and dotted role names. `/session stop` offers
  open roles and `all`. External messages explain where replies appear.
- The team view's cost counts only team sessions, not unrelated chats, and
  trimming old feed entries at the history cap keeps the scroll position.
  An expanded background command's output stays put after it finishes.

## 3.3.1 - 2026-12-23

### Breaking

- **Teams start fresh.** pi stores the roster, messages and read positions
  in `team-v2.json`. It leaves the previous team files untouched and does
  not import them. The first interactive pi to open the repository owns
  the team across its worktrees. Other processes keep their own chats
  and stay read-only for that team until restarted.
- Plain messages go to the selected session in both team and transcript
  views. Switch sessions with `H`/`L`, a click, or the wheel. Space toggles
  the view without a flash. The shared feed shows brackets around the
  session list. Customize them with `status.wrap` and `team_view` conditions.
  Removed the `/focus` and `/team` commands.
  Use `@role` to address a member once and `@all` for all active roles,
  including the one in focus. In the owning process, `/new` clears the feed
  and detaches the roster. Mention a role to bring it back.

- **pi 3.3.0 requires session format 2.** Answers and compaction records
  always include the locations of restored credentials, even when the list
  is empty. Earlier archives stay on disk. pi excludes them from session
  lists and automatic cleanup, and refuses to resume or append to them.
  Start a new session with `pi` or use the previous version to read an
  older session. This archive change ships in a minor release as an
  exception to the usual versioning policy.

### Changed

- `/session stop` cancels the selected session’s run and queued work.
  Target a member with `/session stop @role` or all local sessions with
  `/session stop all`. Stopping the team cancels pending director requests
  and queued handoffs. A late response cannot restart the team.
  `/new` stops the old team’s work and leaves unrelated chats alone.

- Solo chats stay outside the feed until you bring a member into the team.
  A running turn keeps its original role even if you rename the session.
  Inputs from a new team wait for earlier turns to finish. Team conversations
  can move between worktrees in the same repository.

- The optional team director waits for the group to finish. A new message
  or roster change cancels its pending choice. The director receives
  redacted excerpts. Stopping a turn pauses automatic handoffs until
  the next user message.

- A value identified only by its field name is masked at each matching
  position. For example, the value after a `password` field is masked there,
  while the same text after an `env` field stays readable. A bare copy elsewhere
  gets no protection from the name alone.
- Pi checks outgoing text for configured model API keys, including keys
  for other providers. Keys shorter than six characters match whole words.
  Recognizable credentials and URL logins stay protected across turns.
  Bare digests are masked in place, except for full Git object IDs in
  commit, tree and parent records.
- A reply can only restore placeholders issued in its own request. When
  the masking key is unavailable, pi blocks requests with detected
  credentials before sending them.

### Fixed

- Parallel replies stay unread until their recipient takes the next
  delivery. Long entries no longer trap `unread` on one page.
- Mentions accept Chinese punctuation and multiline input. Rewinding a
  prompt removes its own team post even when several messages have the
  same text. Team save failures appear in the session status.

- When a reply reuses a placeholder in prose or a tool call, pi protects
  the restored value in later replies, tool results and summaries sent
  back to a model. New answers save byte offsets for session resume.
- Quoted authorization headers, inline password settings and `x-`
  schema annotations are checked for credentials. A label before a
  password assignment no longer hides it during title generation. Debug
  logs omit the generated title. A short login no longer changes matching
  fragments of longer words.
- Closing a session releases its masking state. Long pasted credentials
  no longer require repeatedly hashing the full input.
- Reading code such as `function upload(key: string)` could make the model
  reject every subsequent tool request. Masking now preserves schema types,
  field names, references and tool argument names, even when a credential
  spells the same word. Field names and types no longer register as credentials
  during scanning. Descriptions, examples and defaults remain masked.
- Each session now keeps its own discovered credentials and `/mask` counts
  across model changes and reloads. A match in one session can no longer
  rewrite another session's requests or replies.

## 3.2.0 - 2026-12-09

### Breaking

- **Memory is global only, in one file.** Memory lives in `~/.pi/MEMORY.md`;
  the `memory` tool's `changes` items are `{add?, remove?}` with no `file`
  field, and it records only the user's habits and preferences, never a
  project's facts. There is no per-project memory and no migration: anything
  under `~/.pi/memory/` is not read.
- **The team belongs to the repository, not to a session or worktree.** Its
  feed is one file under the main checkout's workspace bucket,
  `<store>/<main-workspace>/team.json`, and a teammate is recorded by that
  team's id rather than by the leader session that spawned it. Opening any
  session in the main checkout or a linked worktree — bare `pi`, `pi -c`,
  `pi --resume <id>`, a restart — reads the same feed and reopens the same
  members; `/new` starts the team over — a fresh chat on a fresh team, so the
  feed and roster clear and the team file goes, and the next open starts
  empty. A `team.json` left in an old session directory is ignored, not
  migrated.
- Closing a teammate's session ends its part in the team: it is no longer a
  member, and it comes back as a plain chat rather than being reopened with the
  team. A restart now opens on the first session, not the one in front.

### Added

- Group-chat team collaboration in a single TUI: typing `@role` anywhere in the
  input editor (including immediately after punctuation such as `，@role`)
  completes online teammates, `.pi/agents/*.md` presets, and `@all`, and
  submitting `@role <message>` lazily starts that role in the background without
  stealing focus from the default session (unmentioned messages still go to the
  default session). Presets with a `tools:` allowlist retain team coordination
  tools (`tell`, `peers`, `ask`, `statusline`).
- Unified `TeamFeed` & `TeamView`: all team member replies, `tell` handoffs,
  and system notices render into one chronological group-chat stream with a
  concurrent per-member live dock at the bottom; `space` in Normal mode, a bare
  `/focus`, or `/team` flips between the group chat and the front member's own
  raw transcript, and `/focus @role` opens a named one. `H`/`L`, click, and the
  wheel only switch sessions.
- A member's `ask` question now appears in the group-chat feed as
  `@role asks the person` with the question under it, so the timeline shows who
  is waiting on an answer instead of only the question panel doing so.
- Incremental team context & safety: waking teammates receive only new public
  team messages since their last turn (`Team::unseen_for`), agent-to-agent
  `reply_to` chains pause past 6 consecutive auto-handoffs, cross-member `ask`
  prompts surface inline with `@role` ownership labels, agent presets support
  `workspace: shared | worktree`, `/session stop @role` stops a single member,
  and the workspace's `team.json` keeps the feed and the teammate roster, so
  any session opened in the checkout — `-c` / `/resume` included — restores the
  full team conversation and its teammates.
- Team vs. cross-process peer isolation: `@role`, `@all`, `/tell all`,
  `/tell @role`, and `/role` stay strictly scoped to the current `pi` instance's
  team; cross-process `tell` / `/tell` and `peers` / `/peers` separate in-team
  members from external `pi` instances, which are addressed by exact session ID.

- A team director: with `[team_director]` in `settings.toml`, a judgement
  endpoint picks which member starts the next turn after every settled turn
  and after a person's line, waking only an idle member with the new feed tail
  as its context and one sentence saying why it started. It runs beside the
  team with its own timeout, counts its wakes against the auto-handoff budget,
  pauses after three picks of one member in a row, and falls back on a feed
  line naming someone (`@role`) when the call fails. A typed line always goes
  to the session in front first: only a turn's closing text is offered to the
  pick, so the person's own words are never carried off to a member. Unset,
  nothing changes.

- No private line between team members: the `tell` tool is gone from every
  model's tool list. A model says what it found in its closing text, which the
  team reads, and who runs next is the person's `@role` or the team director's
  pick. A closing line that names a member (`@reviewer …`) hands the next turn
  to that member without asking the director at all; the director is asked only
  when nobody was named, and its question now says a named member is the
  answer. A wake files an automatic input, the only kind a turn nobody typed
  may open — before this it was refused and the team said nothing. `/tell`
  stays for the person at the keyboard, and the team's hop budget now only
  counts these wakes.

- The shared conversation is called a team everywhere: `room` is gone from the
  code (`Team`, `team.rs`), the feed file (`team.json`), the command (`/team`),
  and the wording a model reads. The config section is `[team_director]`. No
  compatibility: a `room.json` left by an older build is not read.

### Changed

- The `bash` and `subagent` tool descriptions and parameter texts are
  shorter; agent presets in `subagent`'s description are listed by name with
  model and tier only, since the system prompt already lists them.
- The built-in system prompt is one text — scope, authorization, editing,
  and verification rules in a few lines — with no separate shared execution
  block appended. The subagent prompt keeps the shared execution policy,
  including the background-execution rule the main prompt no longer carries.
- The system prompt no longer names the workspace or says that `write` and
  `edit` are confined to it; the write boundary itself is unchanged.
- A memory line starts with the date it was recorded, `- [YYYY-MM-DD] note`,
  instead of a `[type]` prefix; measured results use their measurement date.
- A path in memory is marked possibly stale only when it is absolute or
  starts with `~/`; with no project in hand a relative path is left as written.
- The `edit` and `bash` tool descriptions say each rule once: `edit` leaves
  its parameter rules to the schema instead of repeating them in the
  description, and `bash` states the background rules once rather than in the
  description, the field descriptions and the background controls alike.
- The system prompt no longer carries the `<project_tools>` and `<pi_home>`
  blocks; the built-in skills now state the tool directories and pi's home
  directly (`$PI_HOME` when set, otherwise `~/.pi`).
- There is no leader session: whoever is typing leads, and the `leader` tag is
  gone from `/peers` and from what the `peers` tool reports. The team feed being
  one per repository, a second `pi` in any of its worktrees reads it read-only
  while the first holds it, and says so where a failed save is said.
- A team member's wake summary is one window now: the newest entries it has
  not seen, 8 KB and at most 20 of them (was 3 KB with a 400-column clip).
  What the window leaves out it counts, and names the `before` that reaches
  it, so a member woken for one small thing no longer reads a wall of
  conversation that is not about it — and can still page back through the
  rest with the `unread` tool, whole entries 64 KB at a time (`before`,
  `limit`), without marking them read. An entry the window cuts to fit counts
  with the rest and comes back whole on the page that follows it, and a
  `before` or `limit` that is not a whole number in range is refused instead
  of quietly answering with the newest page.
- A member's team message is its closing text now, not the whole turn: the
  feed entry takes the last non-empty text block of the turn plus the tool
  call count, so interim narration between tool calls stays off the feed
  (the member's own transcript keeps it). This makes the stated discipline —
  the closing text is what the team reads — a guarantee instead of a plea.
- `/session <name>` no longer turns a name into a team role: it opens one
  session per name, each labelled by that name as its title — a fresh window,
  not a member. `@coder` in the prompt stays the way to wake a member; the
  worktree form keeps its `@name` role.
- Who runs next is the director's call alone: a turn that ends (and was not
  stopped) asks it once, and nothing reads `@role` out of a member's closing
  text any more — where a name sits is not a rule. With no `[team_director]`
  set, or the call failing, nobody is woken and the chain stops there.
- The built-in `pi-setup` skill is now part of `pi-usage`: one `/pi-usage`
  answers for a session, a tool, a script or a file, and configures a model
  provider or an MCP server. The provider, MCP and `settings.toml` pages moved
  with it; `/pi-setup` is gone.
- What was typed comes back as a marked line, not a second input box: the
  echo of a prompt keeps the terminal's own background and starts with a
  yellow `❯`, so only the editor wears a band. `prompt.panel.said` still
  fills it when a config names a colour.
- A turn nobody typed (`◆`, a background result submitted on its own) now
  stands one blank row clear of the turn above it, the same gap a typed prompt
  gets, so its line no longer reads as part of the previous turn.

### Removed

- The `memory` tool is gone. `~/.pi/MEMORY.md` is still read into the system
  prompt (up to 16 KiB) and is edited by hand or through `/edit`.
- The built-in `architecture` skill is gone; only `tool-creator` and `pi-usage`
  stay built in.

### Fixed

- The system prompt's leading and trailing whitespace is trimmed before the
  standing blocks are appended, so a prompt file's stray newlines leave one
  blank line instead of two.
- A background command's `send` is now acknowledged as soon as the host holds
  the line (`{"accepted":true}`, advertised as `send:accepted`), and the turn's
  own reply still follows. A bridge such as the Telegram or WeChat one confirms
  its transport offset only after that acknowledgement, instead of replaying
  the same message after a restart; it means queued in this process, not done.
- Team news no longer lands in the prompt row as words the person typed: the
  screen, the rewind points and the session's title read what was said, while
  the model still reads the unread messages ahead of it.
- A manual `/compact` reports the pass it ran the way an automatic one does:
  the status row drops its context figure until the next request counts one,
  `/status` names what went, and `/hooks` see the compaction.
- An answer that reasoning interrupts no longer lands as two blocks: the prose
  stays open while thinking takes its turn, so a paragraph wraps at a word
  rather than at the seam where the interruption fell.
- `/role` now completes agent presets (`/role co` offers `coder` from
  `.pi/agents/`): its argument read as free text, so nothing was offered;
  `/session` and `/focus` plain role names complete the same way, and a name
  after the first completes on its own word.
- The team dock says what a member is doing in one short word: `thinking…`,
  `saying…` while the answer streams, `working…` while a tool call runs (it
  read `thinking…` through a whole tool run), `stopping…`, `retry #n…`.
- The mention menu no longer shows a `●` beside online roles.
- The team feed no longer doubles the blank above and below a prompt: it
  spaces its own rows, so the shared section spacing stays off for it.
- A rewind now reaches the group chat: the withdrawn prompt leaves the team
  feed (so no member is handed it as news), and the group view is rebuilt from
  what is left instead of keeping the rows it drew before.
- A team delta now reaches the model: it was pushed onto `Prompt::context`,
  a list of source labels nothing reads, so every wake and every routed line
  arrived with an empty "what is new" and the member answered "no new task".
  It goes into the prompt text now, ahead of the input itself.
- A member that finished a turn no longer marks the whole feed read: its own
  entry only, so a message that arrived while it ran is still in its next
  wake's delta instead of leaving the wake with nothing to say.
- A team feed that will not read no longer comes back as an empty team: the
  load keeps the feed already in memory and says so, every save keeps the last
  readable file beside it as `team.json.bak`, and a load falls back on that copy
  before giving up — so a damaged or truncated write costs the newest messages,
  never the whole conversation.

## 3.1.6 - 2026-12-07

### Added

- `subagent` supports named agent presets from `~/.pi/agents/*.md` and
  `<repo>/.pi/agents/*.md` via `agent`: each file defines a `description`,
  instructions, and optional `model` (single or ordered fallback list),
  `effort`, `tier` cap, `tools` allowlist, and `skills` to preload.
- `provider.<name>.api_key` takes one key or an array of them: an array goes
  out one key per request, in turn, so several accounts on one provider share
  the load and a retry lands on the next key.
- `/tell <target|all> <message>` lets the operator dispatch instructions directly
  to teammates in the current repository without switching tabs; `/peers` opens
  a human-facing overview of open tabs and repo peers; `/session stop [all]`
  stops the active session or every running session at once.
- Background sessions waiting on a human answer (`ask`) now mark their tab
  (`?`, warning highlight) and peer metadata (`waiting`), and flash once in the
  front bar when they block.
- `tell` and `peers` now scope `@role` resolution and `master` election to the
  calling repository (`main_root`) before falling back globally, add
  `expect_reply: false` for one-way FYI/completion updates, and automatically
  send a delivery-failure receipt back to a peer sender if the recipient run
  stops or fails mid-turn.
- `/session worktree [name ...]` opens or resumes sessions in isolated git
  worktrees under `<repo>/.pi/worktrees/<name>`: bare `/session worktree`
  creates an unnamed `wt-<n>` worktree, plain names (e.g. `fix/bug`) open a
  worktree without setting a team role, and `@name` sets the session's team
  role to `@name` (except when returning to the main checkout).
- `/role` is written to the session file as it changes: the metadata diff
  skipped the field, so the role showed on the status line and `/resume` never
  learned it.
- `/session coder reviewer` opens one session per name, each named and
  addressed by that name, so a team is started in one line; `/session` alone
  still opens an unnamed one. A name that fails to open stops the run and says
  how many came up. `/session close` is unchanged, so a role cannot be called
  `close`.
- `/role <name>` sets the role of the session in front; `/role` alone drops it.
  `/role new <name>` is gone: `/session <name>` already opens a session wearing the name.
- A tab with a role is named by it: `coder`, `reviewer`, rather than the
  branch or session name they all share. Tabs without one are named as before.
- The status line draws the role of the session in front, not the one this pi
  was last told: two tabs answered to different roles and the bar showed only
  the last set.
- The `/resume` list names a session's role first, `@coder …`, so four pi
  sessions open on one machine can be told apart without opening them.
- Only the person's own words name a session: a session opened by a program's
  input used to be titled "automatic input" for good.
- A restart now tells the model as well as the person: the row it always drew
  stays out of the context, and a note beside it says the build changed and
  points at the built-in `pi-usage` and `pi-setup` skills, so the model can
  re-read how this build behaves instead of trusting the one before.
- A session leaves a `<session>.json` beside its socket (session, workspace,
  start time) and removes it when it goes, and the fd 3 protocol gains a
  `peers` request that lists every session on this machine, oldest first. It is
  served on a session socket only: on `fd 3` it is answered `frame`, since the
  sessions a script may reach are the machine's, not its parent's.
- The model gets a `peers` tool: the sessions running on this machine, with the
  workspace each is open on and how long it has been up, marking the one it
  runs in.
- A session's meta now says whether its terminal has the person's attention and
  when they last spoke there, so `peers` marks one session as the master: the
  one spoken to last, focus breaking a tie. Each session also files the role its
  pi was started with, `--role coder` and the like, a free name a team agrees on
  rather than a setting pi reads; `peers` lists it, `tell` accepts it in place of
  a session id when exactly one session answers to it, and the statusline has a
  `role` field to draw it. `/role <text>` changes it while pi runs; `/role`
  alone drops it. The role is written with the session, so a resume keeps it:
  `--role` still wins over the file when both are given.
- The model gets a `tell` tool: one notice passed to another session on this
  machine, arriving as that session's automatic input and never as a command,
  one-way. The receipt names the role that took it, `notified @coder (…)`. A
  session that is not running cannot be reached, and a name that could step
  outside the sessions directory is refused. The line names the sender as
  `source` and the id it was filed under as `event`, so the receiver
  answers with `tell` to that id, setting `reply_to` to that event; a chain of
  `reply_to` values is the conversation across sessions. `event` frames take a
  new optional `reply_to`, carried to the model beside `source` and `reason`.

### Changed

- Completion menus stay unhighlighted until navigated, stepping (`ctrl+k`/`↑`,
  `ctrl+j`/`↓`) fills the highlighted candidate directly into the editor (while
  manual typing overwrites the filled suffix to re-filter, and `Backspace`/`Esc`
  restores the pre-step draft), and `Enter` always submits exactly what is in
  the editor.
- Built-in slash subcommands no longer mix `--flag` syntax: `/model --refresh`
  became `/model refresh`, and `/session --worktree` became `/session worktree`,
  matching `/session close`, `/session stop`, and `/mcp restart`.
- Workspace path completion is typed as `./path` instead of `@path`, so `@`
  stays the team-role prefix (`/session @coder`, `/tell @coder …`) and no file
  list covers it; `~/` still completes home paths.
- `/session @` completes the agent preset names a role can take, with each
  preset's description beside it; a bare `@` opens one session per preset, and
  `@` under `worktree` gives each one its own worktree.
- A team role that names an agent preset now applies that preset to the session
  itself: `--role`, `/role` and `/session <name>` take its instructions, tool
  allowlist, effort, tier cap and model (the model only when `--model` named
  none); a role with no preset stays a plain label.
- Team sessions now carry clearer context and status: a session's id and role
  are noted to the model when assigned (via `--role`, `/session <name>`, or
  `/role`), incoming `tell` notices show the sender's `@role` and preview on
  screen without appending raw envelope JSON, `tell` is available at the `read`
  tier so read-only reviewers can reply while subagents and one-shot runs no
  longer receive `peers`/`tell`, the session bar distinguishes actively working
  background tabs (`working`), and the default status line shows `@role` on
  single-session windows when a role is set.
- `/session coder reviewer` sets only each session's role rather than also
  filling its title, preserving automatic session titles and avoiding repeated
  names like `@coder coder` in `/resume`, while warning when a role is already
  held by another live session.

- The session bar numbers sessions that share one label — `coder`, `coder#2`,
  `coder#3` — instead of appending each one's title, which could repeat the
  label and leave the rows indistinguishable.
- A session has one title, not a name and a title: `/title` sets it (was
  `/name`), `--title` names it on the command line (was `--name`), and a model's
  own title fills the same field only while it is empty. The resume list, the
  status line and `/status` all read that one field, so there is no longer a
  user name shown over a model title. Sessions filed by an earlier build keep
  their model-written title; the name they may also carry is not read.
- One concept, one word: what the code called a lane and the screen called a
  tab are now a session everywhere — `core::session`, the `Session` type, the
  `/session` command (was `/tab`), `--session` (was the hidden `--lane`), and
  the `session.prev` / `session.next` / `session.close` key ids. A settings
  file that overrides the old `lane.*` ids has to rename them; the names it
  binds stay the same.
- Reasoning that is still streaming is drawn in the step it will land in, at
  that step's indent, instead of below the whole transcript: a live step shows
  what it already said above its newest rows.

### Fixed

- A settings file full of `$NAME` keys reads `$PI_HOME/.env` once per pass
  rather than once per key, so an array of credentials no longer reparses it
  once per credential.
- `tell` wakes idle sessions immediately instead of waiting for the one-second
  background poll, switching tabs updates per-session terminal focus so the
  previous tab does not stay marked focused, freshly opened sessions start with
  `seen = 0` so they do not steal `master` before anyone speaks to them, and
  `/role` changes no longer leak across sessions on restart.

- A session's automatic title names the question rather than handing it back:
  the prompt now carries two worked examples, and a title that repeats the
  question is asked for once more and dropped if it comes back unchanged.
- A model that neither the settings file nor the saved catalog describes asks
  the providers for their list once at startup, instead of running the whole
  session on the built-in 128K window: an interactive session takes the answer
  when it lands, and a one-shot waits for it before its first turn.
- Resizing the window no longer blanks the whole screen: a frame laid out for
  the size the last event reported was skipped when the terminal had already
  changed, and a skipped frame is written as a blank one.
- An MCP server's tool arguments reach the model with the schema's own
  `#/…` references written out. A server that shares one part of its schema
  between two places made every request fail on a wire that refuses a
  reference, which Gemini's OpenAI layer answered with a 400.
- One session may notify another only so many times a minute: past eight in a
  minute the line is refused with `busy`, so two sessions answering each other
  cannot spend the turn budget in a loop.
- `tell` reaches the same session more than once: its two protocol frames used
  constant ids, so a second line to one session was refused as a duplicate.
- A tool run by hand with no arguments is described as "with no arguments" in
  the note the model reads, instead of quoting an empty `{}`.
- The `pi-usage` files reference sends the model to `/edit` for where memory
  files are listed, instead of `/status`, which never listed them.

### Removed

- `/worktree` and `/worktree rm`: worktree creation and switching moved to
  `/session worktree`, and worktree deletion is left to `git worktree`.

## 3.1.5 - 2026-12-02

### Fixed

- A tool run by hand from the input line shows its answer, and keeps it: the
  answer used to be filed for the model alone, so the screen kept only the start
  flash, and a rewind or a resume shows it again. The model still reads the
  note.

## 3.1.4 - 2026-12-02

### Added

- The input line carries a firefly while a run works: a dot with a halo that
  drifts faster the more was typed, glowing warm while a retry is waited out.

### Changed

- `ctrl+t` shows or hides every reasoning block, and the choice is remembered
  across runs; the separate `ctrl+shift+t`/`alt+t` all-groups binding is gone.
  With thinking hidden a reasoning block takes no rows at all, and the live
  reasoning preview appears only while it is shown, wrapping its newest lines
  over up to three rows.

- A group taller than its window says where the window sits instead of drawing
  a ten-cell bar: `… 23 more` under it, `… 1-7` once scrolled up.

- An opened call or read row puts its text directly under its line, with no
  blank row between.

- The default statusline adds the run's elapsed time after the token spend, and
  a file under the pointer no longer grows a `right-click to open` hint.

## 3.1.3 - 2026-12-01

### Fixed

- A password holding a raw `?` or `#` is masked. The URL's authority ended at
  that byte, so the login after it was not read as a credential at all and went
  to the provider as written.

- A fragment cut out of a token is no longer masked again. A masked credential
  is rewritten to a token of the same shape, and the URL reader took the piece
  between the token's `:` and `@` for a credential of its own, handing the wire
  a token of a token. A value the mask already holds, and a token it issued,
  are now left alone.

## 3.1.2 - 2026-11-30

### Changed

- The `ask` tool takes up to four questions in one call
  (`questions: [{text, options}]`) and the input line puts them up one at a
  time, counting each (`2/4`); the answers come back together, one line each,
  in the order asked. The stored ask request changed shape, so a session saved
  before this change that asked the person a question no longer resumes: this
  is a major version.

## 3.1.1 - 2026-11-28

### Fixed

- The command drawer marks the row the keys act on with the input line's band
  instead of reversing the whole row, which drowned each command's own colours,
  and no longer parks the terminal's cursor in that row's gutter.

- The command drawer lists every background command. The `click for less` row
  under the list is gone: with the drawer open the list was fully unfolded, so
  clicking it changed nothing.

## 3.1.0 - 2026-11-27

### Added

- Tools declared with `service = true` run as services: one process per machine,
  started by pi and shared by every session, not offered to the model. Each
  session puts a socket in `$XDG_RUNTIME_DIR/pi/sessions/` (`$PI_HOME/run/sessions/`
  when no runtime dir exists), the service holds the lock pi passes at
  `PI_SERVICE_LOCK_FD` and connects to every socket, speaking the same fd 3
  protocol. `send`/`event` reach every session they are written to, `status` is
  drawn by the statusline's new `services` field, and a crashed service is
  restarted by whichever pi looks next. The first such service is
  `~/.pi/tools/sensor`: disk levels (95% notifies, 98% critical, recovery under
  92%) and temperatures, with the cleanup assigned to an idle session.

- Tool scripts and services now speak **protocol revision 5** on fd 3 and
  session sockets, replacing the overloaded `say` operation with three distinct
  operations: `send` (user input), `event` (automatic background/service input
  with optional `key` deduplication), and `reply` (answering/cancelling a model
  `ask`). `initialize` now accepts an optional `client` name and returns `mode`,
  `session`, `workspace`, and `capabilities`; a new `info` query reports
  `session`, `workspace`, and `busy`; `status` accepts `null`/empty `text` to
  clear; and service requests with an `id` deduplicate through the session's
  message log. `initialize` and `info` also work in foreground scripts.

- A long answer no longer takes the question it answers out of reach: once
  the question has scrolled off the top of the transcript, it heads the
  transcript instead, worn as the row it was sent as. Further up, the question
  of that turn takes the row, so an answer is never shown without the question
  it answers — until one is on screen itself, which leaves the row alone.

- An unnamed session is titled by the summarizer from the first question it was
  asked, so the status line and `/resume` show what it is about instead of a
  cut-off question. The title is written once, off the run, charged to the
  session's own meter, and through `summarize_model` when one is set. A name
  you give with `/name` or `--name` always shows over it, and a session whose
  title never arrived falls back to the question as before.

- The session file gains a `title` field. A build older than this one cannot
  read a session that has one, so the next release is a major version.

### Changed

- A skill command run a second time in one session names the skill instead of
  sending its instructions again: `/simplify` twice now costs a line, not a
  second copy of the whole `SKILL.md`, because the first copy is still above.
  Once a compaction drops that copy, the next run sends it in full again.

- A `top` status line no longer sits against the transcript's last row: a blank
  row parts them. The row was already there for a layout with no `top` line —
  it held the scroll hint — and now the line takes its own rows under it, so
  that layout looks the same. Scrolled up, the hint fills that blank row and
  the line keeps drawing, where it used to give way to the hint.

- The blank row under a submitted prompt stands from the moment the run is on,
  rather than from the model's first byte, so the screen no longer moves a row
  when the answer starts. A turn that thinks first holds the row too.

- Separated workspace tabs from git worktrees: several tabs (lanes) now run
  side by side in one workspace directory. `/tab [name]` opens a fresh session
  tab here, `/tab close` (or `x` in Normal mode on an empty line) closes the
  front tab and keeps its session on disk for `/resume`, `H`/`L`, mouse clicks,
  and scroll wheel events over the tab strip switch open tabs, and `/worktree`
  manages git worktree checkouts alone. Tabs that share a branch or directory
  label are told apart on the statusline's `tabs` strip by `·<name>` or `#2`,
  `#3`.
- Removed the `worktree` statusline field (`Field::Worktree`) and the per-lane
  worktree from snapshots and statusline facts.
- Added a built-in `jobs` statusline field (`Field::Jobs`, included in the
  default layout) that collapses running and waiting-delivery background
  commands into a compact badge; `ctrl+k` opens and focuses the command drawer
  (clicking the `jobs` badge toggles it) flush above the top statusline/input
  line instead of keeping job rows always visible above the gap.

### Fixed

- Leaving or closing a session now aborts open `service` connection tasks on its
  socket alongside the accept loop, so stale service connections drop their
  fds, status slots, and session listeners immediately instead of lingering until
  the peer closes.

- A chat-format model that reads only the top-level effort reasoned anyway when
  pi asked for none, so a short answer such as the session title ran out of
  tokens before writing a word. The request now says `reasoning_effort: "none"`
  beside `thinking: {"type": "disabled"}`, and both leave together on a host
  that rejects either.

## 3.0.10 - 2026-11-26

### Added

- The status line's text can be selected and copied wherever the line sits,
  the row over the input line included. A selected row shows the plain line
  and gets its clickable parts back once the selection is released.

- `{"unless": "<field>", "items": [...]}` and `{"when": "<field>", "items": [...]}`
  in the statusline `layout` draw their items only while that field says nothing,
  or something. The row reads the condition off the facts it already holds, so
  the cell appears and goes in the same frame as the field it follows — no
  script, and nothing empty while a run starts.

- The `branch` and `diff` fields replace `git`, which drew both at once. A
  condition can then keep the branch and still show the diff, as a row does when
  `tabs` already names the checkout. A layout that names `git` no longer parses,
  so it is set aside and the built-in default stands until it is edited.

### Changed

- New long-term memory entries have a short type prefix. Measured results
  include the measurement date and environment.

- The TUI shows memory additions and removals with the same change
  highlighting as edits, plus the reasons for skipped entries. The call's
  JSON is available in its details.

- Switching checkouts no longer re-reads the worktree list. A repository's
  checkouts are the same from every one of them, and dropping the list on a
  switch drew the bar for one frame from an empty one. A switch onto a checkout
  the bar already shows also takes its path from that same read instead of
  forking `git worktree list` to name it again. Its branch comes from the git
  directory's `HEAD` rather than another git call, and a checkout read within
  the row's one-second cadence is not read again, so switching back and forth
  between two checkouts costs no git at all.

- A quiet turn says so in `state`, which reads `waiting` after a second with no
  answer and no call out; how long it has waited is `elapsed`'s to say. It used
  to be a line in the transcript, added once the turn had gone quiet and taken
  away when the answer arrived, so a turn answered at two or three seconds moved
  the screen twice.

- The transcript meets the top status line directly. The blank row that used to
  sit between them is gone, and the row under the transcript now carries the top
  layout line, or — scrolled up — how much is below it. Background executions
  keep a blank row of their own above them.

- The `statusline` skill stops leaving a field's own shape to guesswork: it says
  a field's spelling and colours are not an interface to copy, and shows a cell
  whose part stands or falls with a condition.

## 3.0.9 - 2026-11-26

### Added

- Right-click a `read` or `edit` heading to open the file the call accessed,
  including after resuming the session. A running call offers the action once
  it resolves the file. Linux desktops use the default application, and
  headless sessions use the terminal editor. Failures appear in the status line.
  Recorded paths survive when a session moves between Unix and Windows,
  and the open action is available for paths native to the current system.

### Changed

- `@` path completion includes gitignored files and directories. It skips
  `.git` metadata.

- `/mask` shows one table with each value's name, length, mask count, and
  visible ends.

- Pi detects credentials in outgoing request text. It recognizes known
  prefixes, private key blocks, bare digests, URL logins, and fields such as
  `*_API_KEY=`.

- URL masking covers login and query credentials while preserving the host,
  port, and path.

- Replacements preserve character count and format. An `sk-…` value keeps
  its prefix, and a 32-character hex digest stays a 32-character hex digest.
  Pi restores the originals before displaying or saving responses and
  running tool calls.

- The status line's `tabs` draws nothing while there is only one checkout:
  `workspace` and `git` already name it.

- The checkout in front wears the heading colour, so the one you are in
  stands apart from the settled and the unopened.

### Removed

- The `secrets` setting and the scans of provider keys and `.env` files that
  ran before the first request.

- The status line's `project` field is split into `workspace`, the checkout's
  directory name, and `git`, its branch and lines changed against `HEAD`.
  `PI_FACTS` exposes the same two fields. A layout that names `project`
  falls back to the built-in default.

- The checkout bar draws each checkout's branch in place of its worktree name
  where git reports one.

### Fixed

- Credential fields such as `OPENAI_API_KEY=sk-...` get a same-length
  replacement for the punctuation-only body. If the allocator finds no
  distinct replacement, Pi reports an error before sending the request.

- Path completion stays closed when the token already spells the only candidate,
  so a path typed or pasted whole leaves Enter to send the line. Text arriving
  as a paste opens no list at all until the next edit.

- Invalid tool calls report the JSON parse error and its location without
  echoing the arguments into diagnostics or retry messages.

## 3.0.8 - 2026-11-25

### Added

- `/model --refresh` reads each provider's model list and saves it. `/model`
  alone lists what the settings and the last refresh left known.

- The saved list is applied at the next start without contacting a provider.
  It belongs to one connection and its credentials, so a rotated key or a new
  auth header means the facts are read again rather than inherited.

### Changed

- The TUI shows consecutive automatic skill attachments on one `✔ skills`
  line, both during a run and when a saved conversation is reopened.

- `/edit` lists and completes project and user settings alongside prompts,
  instructions, and memory. The list shows filenames with scope labels, and
  groups related files with existing ones first. New settings files are edited
  privately before saving. Updated settings reload after the editor closes.
  The separate `/settings` command has been removed.

- Every request pi makes now names it the same way, `pi/<version>`, in its
  `User-Agent`: chat, model discovery, the fetch tool and the update check.
  Chat traffic used to arrive unnamed — a proxy or gateway in front of a
  provider showed it as an unknown client — while discovery named itself
  `pi-core/<version>`.

- A start no longer asks a provider for its models before the first frame.
  With no model to name, pi says to pass `--model <provider/model-id>` or set
  `model`, instead of running the first discovered name. A list that fails is
  reported where it was asked for, not retried on a schedule.

- A bare `model` name in settings matches the locally known models: an exact
  endpoint ID first, then the first full ID in alphabetical order whose last
  segment matches. It used to be taken as written, so it matched nothing.

- With no `model` set, the sole configured model wins only when it is the only
  model written in the settings; discovered ones no longer count toward it.

- Model lists are saved in the `models` section of the shared state document.
  Under `PI_HOME` that document moved from `$PI_HOME/.pi.json` to
  `$PI_HOME/.pi/.pi.json`; a file left at the old path is read and rewritten.

### Fixed

- A status line script that prints no visible text clears its cell. A timeout,
  start failure, read error, or truncation before any visible text keeps the
  previous answer.

- The status line shows the current checkout on the first frame.

- Two runs updating the shared state at the same instant no longer drop one of
  the two writes: the update holds a lock file beside the document.

- A private file is created only by its owner and written whole: the temporary
  file is 0600 from the start and removed when the rename fails.

- A discovered model ID carrying a control character, and a price that
  overflows, are left out instead of being written into the configuration.

- Notes printed at startup are cut to one screen line each.

- A tool call's line shows a fetch's URL as the URL itself, not as `url="…"`.
  A subagent's progress line and a background execution's label name a call
  from its leading argument rather than every one, leaving the tool's name out
  when the call was made with a command of its own.

## 3.0.6 - 2026-11-23

### Changed

- A pi directory's `.env` moved from `tools/` up to the directory holding it:
  `~/.pi/tools/.env` is now `~/.pi/.env`, and a checkout's `.pi/tools/.env` is
  now `.pi/.env`. A file left at the old path is read by nothing and masks
  nothing, so move it. The same file now also answers `$NAME` in the settings,
  after pi's own environment: a provider key can live there alone, with no
  `export` in the shell. The settings file's shape for a key changed, so this
  is a major version.

## 3.0.5 - 2026-11-20

### Changed

- A command reaches the shell as written: a leading `cd` into the workspace
  is no longer removed before it runs, and the system prompt names the
  workspace path in prose instead of a `<workspace path="…"/>` tag.

### Fixed

- A skill whose instructions outgrow one tool result is refused instead of
  truncated: the model no longer runs on half a body with nothing saying so,
  and the refusal names where the detail should go.

## 3.0.4 - 2026-11-20

### Added

- A `.env` variable whose last name segment is `KEY`, `TOKEN`, `SECRET`,
  `PASSWORD`, `PASSWD` or `CREDENTIALS` is masked whatever its value, since
  its own name already says what it is; four characters is the floor there
  where the shape rule still asks eight, and `/mask` files such a value as
  named rather than guessed.

### Changed

- The execution policy says to leave a long-lived command with the host's
  background execution, never `setsid`, `nohup` or `&`.

### Fixed

- A connection's `api_key` is masked only at eight characters or more: a stub
  key that a local endpoint ignores used to cover every word that held it, so
  the model was handed prose cut into tokens and quoted the pieces back.
- The `.env` shape rule counts characters rather than bytes, so a short
  multibyte value no longer passes on its byte length.

## 3.0.3 - 2026-11-19

### Added

- Secrets leave as tokens. Values from the config, a `secrets` list and the
  tool `.env` files are replaced on the way out — streamed deltas and tool
  arguments included — and put back on the way in, so a command the model
  writes still runs with the real key. Signatures, encrypted reasoning and
  image data go out untouched, and a token nobody issued is left as written.
  `/mask` lists what was masked, each value's ends while they stay a minority
  of it, and how often it left.

### Changed

- Recall belongs to the session that typed it, kept beside its transcript:
  `k` offers this conversation's lines and no other's, a resumed session comes
  back with them, and `/mv` carries them along. Older lists are dropped.

## 3.0.0 - 2026-11-17

### Breaking

- **A provider entry owns the connection.** Top-level `base_url`, `format`,
  `api_key` and `cache_control` are gone: each lives under `[provider.<name>]`,
  and a model is selected as `provider/model-id`. Settings moved from
  `.pi.toml` to `.pi/settings.toml`. The old connection keys are refused at
  load rather than reinterpreted.
- **Sessions are one file each.** 2.x wrote `<id>/session.json` beside a
  request journal; 3.0.0 writes `<id>/session.jsonl` and appends the request
  state to it. Sessions written by 2.x stay on disk but are not listed or
  resumed.
- **Tool scripts speak protocol revision 4 on fd 3.** A line carrying `id` is
  a request answered exactly once; a line without one is a notice never
  answered. `initialize` names the revision, and a mismatch refuses the script
  at startup instead of after a long turn. A script that never writes to fd 3
  is unchanged.
- **A statusline field can name the session.** `session` draws what the user
  called it, and until then the first thing it was asked, cut short, so a row
  can say `working notes-fix` rather than working in the abstract.
- **The statusline is a file, not a Rust script.** `~/.pi/bar.rs`, run with
  `cargo +nightly -Zscript`, is gone; `~/.pi/statusline.json` holds the rows and
  the `statusline` tool writes it. The `bar-creator` skill is `statusline`.
- **`PI_FACTS` is the row's own shape.** A script is told the same values the
  fields draw from, serialized from one struct: `provider`, `session` (`id`,
  `name`, `started`, `workspace`, `spent`), `run` (now with `context_window`,
  `retry` and `outcome`), `tabs`, and `jobs` are added, and a session's
  spending moved from the top-level `spent` to `session.spent`.
- **`/loop` is gone, and `loop_max_rounds` with it.** A tool holds a checkout's
  turns by speaking with `"more": true` on fd 3, files the round's note with its
  own `say`, and keeps the counter and the brakes itself.
- **Built-in skills changed.** `mcp-setup` is part of `pi-setup` now,
  `pi-usage` is new, and `skill-creator` is gone.
- **`subagent` runs in the background by default.** The call returns a
  `task_id` and the conclusion arrives on its own; pass `background: false`
  when the next action needs the result.
- **Two transcript row kinds are gone.** Notes and tallies no longer appear in
  the transcript: history holds what was said, the statusline holds the figures.
- **`/status` no longer carries the prompt budget.** It moved to `/context`.

### Added

- Models are discovered per provider connection from `<base_url>/models`, with
  the last good list kept on failure; `[provider.<name>]` maps capability paths
  and a pricing table, declares extra `[headers]`, and may name the header that
  carries a session id.
- `/context` ranks the system prompt, tool definitions and messages against the
  whole window, and inspects any of them on its own page with completion.
- A skill's header can declare workspace-relative globs; reading a matching file
  reminds the model to load it before making changes.
- `subagent` takes `model`, `tools`, `skills`, `max_turns` and `timeout_ms`, and
  shows the child's model in its progress and preview; the `models` tool lists
  the locally known catalog with limits, capabilities and prices.
- A background task outlives the turn that started it, a background command can
  drive a run from the insert-mode line, and both a queued input and a
  background result are admitted into the running turn.
- Statusline scripts are told `PI_SESSION_DIR`, `PI_COLUMNS` and `PI_FACTS`,
  colour their own text with SGR runs, and refresh as often as once a second.
- A call opens whole on its own page and in a fixed window from its bar, and a
  group of steps is counted by tool over a bar of its own.
- Run budgets are unified and `bash` can name a `timeout`; a `cd` into the
  directory a command already runs in is dropped.
- A session keeps its file views, so a resume still diffs; a resumed session
  keeps its own readings.
- Skill loads are counted across sessions.
- `pi --example` prints the shipped settings file.

### Changed

- Configuration and MCP servers are owned per workspace, so a reload in the
  background no longer disturbs the workspace in front.
- Model discovery refreshes every minute, keeping the `/model` page current.
- A chat endpoint that rejects `thinking` is retried once without it, and the
  omission is remembered per connection.
- The built-in prompt policy and tool guidance are smaller, with verification
  and authorization stated precisely once.
- The banner fades toward the terminal background, and the thinking glyph turns
  at half its earlier pace.

### Fixed

- A skill's reminder clears only when its instructions arrive whole, survives a
  compaction and a resume.
- A call's non-zero exit is painted in the error colour, and a result with rows
  keeps a line of its own.
- The statusline stays drawn under a mouse selection, and keeps the previous
  elapsed time on the row.
- The input's block stays still when a list opens, and prompt spacing survives
  waiting and wrapped lines.
- A cut preview ends at its "more" footer, and a fold keeps its way back when
  its lines are cut.
- A session whose model the config no longer has still opens.
- Provider catalog facts are kept across reloads and new lanes.
- A chat model's own thinking is replayed back to it.
