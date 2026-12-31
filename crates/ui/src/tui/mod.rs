//! The interactive surface: one loop holds raw mode for the whole session,
//! servicing the agent's events, the keyboard, and the animation timer.

mod background;
mod browse;
mod call;
mod clipboard;
mod editor;
mod execute;
mod firefly;
mod frame;
mod keys;
mod layout;
pub(crate) mod statusline;
pub use keys::WORDS;
mod menu;
mod mouse;
mod open;
mod row;
mod run;
mod screen;
mod scrollback;
mod search;
mod select;
mod selection;
mod slash;
mod spacing;
mod stream;
mod team;
mod term;
mod ui;
mod view;
mod vim;

use agent::session::EntryId;
use anyhow::Result;
use crossterm::event::Event as TermEvent;
use tokio::sync::mpsc::UnboundedReceiver;

use crate::render::Paint;
use crate::status;
use crate::tty;
use pi_core::core::session::Run;
use pi_core::core::{self, Core};
use pi_core::driver::{Drivers, Origin, Said};
use pi_core::input::commands::Choice;
use pi_core::input::{self, Fate, Intent, Rewound};
use pi_store::listing::Listing;
use ratatui::text::Text;
use screen::Screen;
use std::sync::Arc;

use crate::theme::following_terminal;
use menu::Lists;
use run::Replies;
use term::{HISTORY_KEEP, Hold, history_of, reader};
use ui::{Mark, SessionMark, Ui, session_name};
use view::{Pending, Queued, View, Views, front_view, prune_views, view_at};

// What a folded run shows instead of what it is thinking.
const THINKING: &str = "thinking…";

// How close the halves of a named or modified pair must be (`esc esc`),
// borrowed from pi. A latching flag would read clear-type-clear as a pair.
const DOUBLE_TAP: std::time::Duration = std::time::Duration::from_millis(500);

// The shortest a flash or a copy mark stays: long enough to catch a short
// line, short enough that a second try lands after it.
const FLASH: std::time::Duration = std::time::Duration::from_secs(1);

// How often the row looks at the world — files, git, the layout — and so the
// most a switch back to a checkout can show its git state out of date.
const LOOKED: std::time::Duration = std::time::Duration::from_secs(1);

// How long a flash of `line` stays: each character adds less than the last,
// so a long error stays longer but not in proportion to its length.
fn flash_for(line: &str) -> std::time::Duration {
    let n = line.chars().count() as f64;
    std::time::Duration::from_secs_f64(2.0 * (1.0 + n / 20.0).ln()).max(FLASH)
}

// Shared text for several call sites, so a reword can't drift between them.
const NOTHING_TO_REWIND: &str = "nothing to rewind to";
// The line `esc esc` starts, whose completions are what the user said.
const REWIND: &str = "/rewind ";
// The line a bare `/resume` becomes, whose completions are the sessions.
const RESUME: &str = "/resume ";
const NO_SESSIONS: &str = "no sessions recorded for this workspace";

// What a `Step::Handled` leaves behind: its lines as the page, config
// changes applied. A free fn since a run in flight calls it mid-borrow.
fn land_handled(ui: &mut Ui, core: &Core, view: &mut View, rows: Listing) {
    ui.open_answer(rows);
    ui.adopt_config(core, view);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum RewindChoice {
    Mode(pi_core::core::session::RewindMode),
    Cancel,
}

#[derive(Debug, Clone)]
pub(super) struct RewindPrompt {
    pub session: u64,
    pub entry: EntryId,
    pub title: String,
    pub details: Vec<String>,
    pub options: Vec<(String, RewindChoice)>,
    pub saved_editor: Option<String>,
    pub saved_marked: std::collections::BTreeSet<usize>,
}

// What the screen does to the session itself, not the core. Admitted by
// `admit` (which says whether a run allows them), then carried out here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Deed {
    // A key that moved the editor and nothing else.
    Nothing,
    // The line being typed wants `$EDITOR`. The surface's own — only it
    // knows how to give the terminal away.
    External,
    // `/rewind` on the line, what the user said offered under it.
    Rewind,
    // Execute a confirmed `/rewind` with the chosen file-restore mode.
    RewindWith {
        session: u64,
        entry: EntryId,
        mode: pi_core::core::session::RewindMode,
    },
    // Stop the run: from esc, or from the phone's `/stop`.
    Interrupt,
    Background,
    // Esc caught a prompt on its way out: stop the run, then unsend it.
    Unsend,
    RecallQueued(Vec<pi_core::execution::Request>),
    // The explicit page action, independent of an execution's state.
    ReadCommand(u64),
    ToggleCommand(u64),
    // An empty list stops every running execution in the current checkout.
    StopCommands(Vec<u64>),
    RestartCommands(Vec<u64>),
    Open {
        target: open::Target,
        missing: open::Missing,
    },
    // Drop the asides: the rows only drawn, never filed.
    Tidy,
    // Step forward or back across already-open sessions.
    StepSession(bool),
    // Switch directly to an open session by index.
    SelectSession(usize),
    // The group view, or the front session's own transcript.
    Zoom,
    // The person's answer to a question its asker waits on, or none.
    Answer {
        question: u64,
        picked: Option<String>,
    },
}

impl Deed {
    // Whether it may happen now. Only the two that rewrite the transcript
    // care: the run in flight is writing it.
    fn fate(&self) -> Fate {
        match self {
            Deed::Rewind | Deed::RewindWith { .. } => {
                Fate::Refused("rewinding needs the transcript this run is writing — esc first")
            }
            Deed::Nothing
            | Deed::External
            | Deed::Interrupt
            | Deed::Background
            | Deed::Unsend
            | Deed::RecallQueued(_)
            | Deed::ReadCommand(_)
            | Deed::ToggleCommand(_)
            | Deed::StopCommands(_)
            | Deed::RestartCommands(_)
            | Deed::Open { .. }
            | Deed::Tidy
            | Deed::StepSession(_)
            | Deed::SelectSession(_)
            | Deed::Zoom
            | Deed::Answer { .. } => Fate::Now,
        }
    }
}

// What a key asked for: `Intent` is what the core answers regardless of
// origin; `Deed` is what the screen keeps for itself.
#[derive(Debug)]
enum Asked {
    Core(Intent),
    Own(Deed),
}

enum Wake {
    // Something to carry out, once the select's borrows are gone, with the
    // line it was read from: echoed if the answer lands under it.
    Do(Asked, Option<String>),
    // A waiting operation, with the identity assigned when it entered the queue.
    Queued(Queued),
    // A turn ended and has to be settled, whichever session it belongs to.
    Runtime(pi_core::execution::host::Event),
    OpenInEditor(open::FileTarget),
    // Something only the screen cares about.
    Nothing,
    // Leave. Not a `break` at the arm: the way out has sessions to settle.
    Leave(&'static str),
}

/// How the surface was left.
pub enum Ended {
    Quit,
    /// A different pi installed: run it on every session.
    Restart(core::Restart),
}

pub struct Tui {
    core: Core,
    // What each session looks like, keyed by token — held here, not on the
    // session, since the session list reorders/drops sessions by identity.
    views: Views,
    ui: Ui,
    events: UnboundedReceiver<TermEvent>,
    // Stops the reader while a child holds the terminal.
    hold: Hold,
    drivers: Drivers,
    file_opens: tokio::task::JoinSet<open::FileOpen>,
    // Which session's meta last wrote focus and with what value, so switching
    // sessions or toggling focus clears the previous session and writes only on change.
    reported_focus: Option<(String, bool)>,
    // Background sessions already flashed as waiting on an answer.
    alerted_asking: std::collections::HashSet<u64>,
    // Session ids currently reported as waiting in peer metadata.
    reported_waiting: std::collections::HashSet<String>,
    // Unified group-chat projection across all sessions in this pi.
    team_view: team::TeamView,
}

impl Tui {
    /// `last` is kept as a screen row at the end of the resumed transcript.
    pub fn new(mut core: Core, drivers: Drivers, last: Option<(String, String)>) -> Result<Self> {
        // The screen first, for raw mode: the answers to the colour queries
        // carries no newline, so a cooked read would wait for one forever.
        let screen = Screen::new()?;
        let answer = tty::background();
        let paint = Paint::with_theme(
            true,
            Arc::new(following_terminal(
                &core.config().theme,
                answer.bg,
                answer.fg,
            )),
        )
        .with_background(answer.bg)
        .with_foreground(answer.fg);
        let mut ui = Ui::new(
            screen,
            core.config().key_table.clone(),
            core.choices(),
            core.commands().clone(),
            Lists::new(core.store.clone(), core.session_mut().root().to_path_buf()),
            paint,
        );
        ui.mcp = core.mcp().clone();
        ui.lists.pinned = core.pinned.clone();
        ui.agents = core.agents();
        ui.tty_bg = answer.bg;
        ui.tty_fg = answer.fg;
        // Asking the terminal read it, so it is typed in here: the keyboard
        // reader would never see those bytes again.
        ui.editor.insert_str(&answer.typed);
        ui.path_root = core.session().root().to_path_buf();
        ui.set_vim(&core.config().vim);
        ui.show_thinking = pi_store::state::show_thinking();
        ui.persist_thinking = true;
        // Every session, not just the front: a restart carries them all over.
        let mut views = Views::new();
        for session in core.sessions.all() {
            view::opened(&mut views, session, &ui.paint, ui.show_thinking);
        }
        let (events, hold) = reader();
        let mut tui = Self {
            core,
            views,
            ui,
            events,
            hold,
            drivers,
            file_opens: tokio::task::JoinSet::new(),
            reported_focus: None,
            alerted_asking: std::collections::HashSet::new(),
            reported_waiting: std::collections::HashSet::new(),
            team_view: team::TeamView::default(),
        };
        if let Some(line) = last {
            tui.restarted(&line);
        }
        tui.follow_recall();
        // Before the first frame: the row the last run left behind. The
        // numbers it ended on came with the session, when this pi took it up.
        tui.reload_statusline();
        // The row's checkout, before the first frame: the 1 s walk in
        // `run` comes too late for it.
        tui.look_git();
        Ok(tui)
    }

    fn restarted(&mut self, line: &(String, String)) {
        let (said, note) = line;
        let session = self.core.session_mut();
        let view = view::opened(
            &mut self.views,
            session,
            &self.ui.paint,
            self.ui.show_thinking,
        );
        self.ui.say_notice_kept(session, view, said);
        self.ui.say_note(session, view, note);
    }

    // A surface on an in-memory screen, for tests driving the loop's
    // settle side. No reader thread, no history file to touch.
    #[cfg(test)]
    fn on_test_screen(mut core: Core) -> Self {
        let paint = Paint::with_theme(false, Arc::new(core.config().theme.clone()));
        let mut ui = Ui::new(
            screen::Screen::test(80, 24),
            core.config().key_table.clone(),
            core.choices(),
            core.commands().clone(),
            Lists::new(core.store.clone(), core.session_mut().root().to_path_buf()),
            paint,
        );
        ui.mcp = core.mcp().clone();
        ui.path_root = core.session_mut().root().to_path_buf();
        let (_tx, rx) = tokio::sync::mpsc::unbounded_channel();
        Self {
            core,
            views: Views::new(),
            ui,
            events: rx,
            hold: Hold::default(),
            drivers: Drivers::default(),
            file_opens: tokio::task::JoinSet::new(),
            reported_focus: None,
            alerted_asking: std::collections::HashSet::new(),
            reported_waiting: std::collections::HashSet::new(),
            team_view: team::TeamView::default(),
        }
    }

    // The session's meta carries where the person is looking and when they
    // last spoke, which is how `peers` picks a master. Written only on change,
    // clearing the previous front session whenever the user switches tabs.
    fn report_focus(&mut self) {
        let session = self.core.session().id();
        let focused = self.ui.focused;
        if self
            .reported_focus
            .as_ref()
            .is_some_and(|(id, was)| id == session && *was == focused)
        {
            return;
        }
        let Some(services) = &self.core.services else {
            return;
        };
        if let Some((prev_id, true)) = &self.reported_focus
            && prev_id != session
        {
            services.set_focus(prev_id, false);
        }
        let session = session.to_string();
        services.set_focus(&session, focused);
        self.reported_focus = Some((session, focused));
    }

    fn touch(&self) {
        let Some(services) = &self.core.services else {
            return;
        };
        let session = self.core.session().id().to_string();
        services.touch(&session);
    }

    // Best effort: losing a recall list is not worth a message on the way out.
    // Filed under the session the list was read for, not whatever is in front.
    fn save_history(&self) {
        let Some(id) = self.ui.editor.owner() else {
            return;
        };
        let path = self.core.store.history_path(self.core.session().root(), id);
        let all = self.ui.editor.history();
        let keep = &all[all.len().saturating_sub(HISTORY_KEEP)..];
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let _ = tool::state::write_private(&path, editor::encode(keep).as_bytes());
    }

    // Recall follows the session in front, which can change without the session
    // moving: asked here, every time.
    fn follow_recall(&mut self) {
        let session = self.core.session();
        if self.ui.editor.owner() == Some(session.id()) {
            return;
        }
        // The list being replaced is already on disk: `save_history` runs on submit.
        let lines = history_of(&self.core.store, session.root(), session.id());
        self.ui.editor.seed_history(session.id().to_string(), lines);
    }

    // What the input keys on the root goes where the session in front is now.
    fn follow_root(&mut self) {
        let root = self.core.session().root().to_path_buf();
        self.ui.lists.at(&root);
        self.ui.path_menu = None;
        self.ui.path_root = root;
        // The row's checkout follows the root now, not on the next look.
        self.look_git();
    }

    // Brings the screen into step after a change: parks the old session's
    // draft, restores the new one's, follows lists, replays news.
    fn reconcile(&mut self, was: u64) {
        if was == self.core.session().token() {
            // `/new` and `/resume` hand the session in front another session.
            self.follow_recall();
            return;
        }
        if self.core.sessions.position_of(was).is_some() {
            self.ui.leave_session(view_at(&mut self.views, was));
        } else if let Some(mut closed) = self.views.remove(&was) {
            self.ui.leave_session(&mut closed);
            for queued in closed.queued.lock().drain() {
                self.cancel_queued(queued.request, "its session was removed");
            }
        }
        let parked = std::mem::take(&mut front_view(&mut self.views, self.core.session()).draft);
        self.ui.editor.set_line(&parked);
        self.follow_root();
        // Parked first: reseeding `at` makes `take_composing` hand back the
        // recalled line instead of the one being typed.
        self.follow_recall();
        self.adopt_view();
        // A newly opened session has no banner yet; a resumed background one has
        // transcript entries that were never drawn while another session stood in front.
        let view = front_view(&mut self.views, self.core.session());
        if !view.drawn
            && self
                .core
                .session()
                .session()
                .is_some_and(|session| !session.is_empty())
        {
            self.rebuild_front();
        } else {
            view::opened(
                &mut self.views,
                self.core.session(),
                &self.ui.paint,
                self.ui.show_thinking,
            );
        }
        // Esc asked the prompt back before the screen moved on and the run ended
        // out of sight: a rewind wants the screen, so it waited for it.
        if self.core.session_mut().take_ended() == Some(true)
            && let Some(id) = self.core.session().last_ask()
        {
            self.rewind_turn(id);
        }
    }

    // The line a turn or a `!` answers, onto the screen as it starts.
    fn echo(&mut self, line: &str) {
        let view = front_view(&mut self.views, self.core.session());
        self.ui.submit(view, line);
        view.surface.follow();
    }

    // A handled command's lines are its answer, and the answer goes to the
    // slash page — the screen is not a log of what the user typed at the interface.
    fn land_lines(&mut self, rows: Listing) {
        land_handled(
            &mut self.ui,
            &self.core,
            front_view(&mut self.views, self.core.session()),
            rows,
        );
    }

    // A notice goes to the bar; the slash page is for answers asked for.
    pub(super) fn notice(&mut self, line: String) {
        if !line.is_empty() {
            self.ui.flash(line);
        }
    }

    // A notice for a change that may have moved config: applied as
    // `land_lines` does, without touching the slash page.
    pub(super) fn land_notice(&mut self, said: String) {
        let view = front_view(&mut self.views, self.core.session());
        self.ui.adopt_config(&self.core, view);
        self.notice(said);
    }

    // A skill warning must not hide the reload that made it visible.
    fn refresh_files(&mut self) {
        let mut notes = Vec::new();
        if let Some(said) = self.core.refresh_config() {
            notes.extend(said);
            self.adopt_reloaded_config();
        }
        if let Some(said) = self.facts() {
            notes.extend(said);
        }
        if self.core.refresh_prompts() {
            self.ui.commands = self.core.commands().clone();
        }
        if let Some(said) = self.core.refresh_skills() {
            self.ui.commands = self.core.commands().clone();
            notes.extend(said);
        }
        self.notice(pi_core::input::notice(notes));
    }

    // What the row shows of the parts nothing else holds, filed with the
    // session: written only when they move, so a second look costs a compare.
    fn save_shown(&mut self) {
        let snap = self.core.session().snapshot("", None, 0);
        let shown = pi_store::statusline::Shown {
            cached: snap.cached,
            cost: snap.cost,
            ctx: snap.ctx,
        };
        // A session that has not run yet has nothing to hand on.
        let id = self.core.session().id().to_string();
        let kept = (id.clone(), shown.clone());
        if shown == pi_store::statusline::Shown::default() || self.ui.shown.as_ref() == Some(&kept)
        {
            return;
        }
        let session = self.core.session();
        let dir = self.core.store.session_dir(session.root(), &id);
        match shown.write(&dir) {
            Ok(()) => self.ui.shown = Some(kept),
            Err(why) => tracing::warn!(target: "pi::statusline", error = %why, "not kept"),
        }
    }

    // What the statusline draws is a file the `statusline` tool writes: read
    // when it changes, and only then. A file that no longer parses falls back
    // to the built-in default, and says why once.
    fn reload_statusline(&mut self) {
        let seen = pi_store::statusline::read_text();
        let at = seen.as_ref().map(|(_, at)| *at);
        if at == self.ui.statusline_at {
            return;
        }
        self.ui.statusline_at = at;
        // No file asks for the built-in default: `reset` has to be able to
        // take a layout away as well as put one there.
        let Some((text, _)) = seen else {
            self.ui.layout = pi_store::statusline::Layout::default();
            return;
        };
        match pi_store::statusline::parse(&text) {
            Ok(layout) => self.ui.layout = layout,
            Err(why) => {
                self.ui.layout = pi_store::statusline::Layout::default();
                self.notice(format!("statusline set aside: {why}"));
            }
        }
    }

    // Runs `git` only for a layout that draws a part of it, or a script that
    // may read it from `PI_FACTS`. A checkout read within the second the row
    // keeps its numbers for is not read again: a switch back finds it fresh.
    fn look_git(&mut self) {
        use pi_store::statusline::Field;
        let layout = &self.ui.layout;
        let wanted = layout.uses(Field::Branch) || layout.uses(Field::Diff) || layout.scripted();
        if !wanted {
            self.ui.git = None;
            return;
        }
        let root = self.core.session().root().to_path_buf();
        if let Some((at, git)) = self.ui.git_seen.get(&root)
            && at.elapsed() < LOOKED
        {
            self.ui.git = git.clone();
            return;
        }
        let git = statusline::git_of(&root);
        // A read older than the cadence is never taken again: only what the
        // row may still show is worth keeping.
        self.ui.git_seen.retain(|_, (at, _)| at.elapsed() < LOOKED);
        self.ui
            .git_seen
            .insert(root, (std::time::Instant::now(), git.clone()));
        self.ui.git = git;
    }

    // The catalog's answer, when one has come: a poll on a channel, so it costs
    // nothing to ask and the view follows the facts it brings.
    fn facts(&mut self) -> Option<Vec<String>> {
        let said = self.core.refresh_models()?;
        self.adopt_view();
        Some(said)
    }

    // A round that has answered, said at once.
    fn say_facts(&mut self) {
        if let Some(said) = self.facts() {
            self.notice(pi_core::input::notice(said));
        }
    }

    fn adopt_reloaded_config(&mut self) {
        self.ui.lists.forget_editable();
        self.adopt_view();
    }

    fn adopt_view(&mut self) {
        let view = front_view(&mut self.views, self.core.session());
        self.ui.adopt_config(&self.core, view);
    }

    // Take what every session's run has posted since the last look into its own
    // view, drawn or not: its meter, filed rows and end happen when they do.
    fn serve_sessions(&mut self) {
        let started = std::time::Instant::now();
        for _ in 0..128 {
            if started.elapsed() >= std::time::Duration::from_millis(4) {
                break;
            }
            let Some(event) = self.core.try_agent_event() else {
                break;
            };
            let pi_core::execution::host::Event::Agent { session, event } = event else {
                unreachable!("agent event drain")
            };
            self.draw_agent(session, event);
        }
    }

    // Rebuilds the bar before every draw: an off-screen run must reach
    // the screen unasked, and a step walks this same order (bar = ring).
    // The session bar in session order: branch (or directory name when outside git
    // or detached), disambiguated by `·name` or `#2` when sessions share one.
    fn refresh_sessions(&mut self) {
        let current = self.core.sessions.front();
        let now = std::time::Instant::now();
        let fresh = |seen_at: std::time::Instant| now.saturating_duration_since(seen_at) < LOOKED;
        let executions = self.drivers.background();
        let services = self.drivers.services();
        let mut stale_branches = false;
        let mut newly_asking: Vec<String> = Vec::new();
        let mut active_roles = Vec::new();
        let team_active = self.core.team_active();
        let mut team_cost = 0.0f64;
        let mut team_count = 0usize;
        let entries: Vec<(Mark, String)> = self
            .core
            .sessions
            .iter()
            .enumerate()
            .map(|(at, session)| {
                let token = session.token();
                let sid = session.id();
                let role = session.role();
                let member = self.core.team.contains(sid);
                if team_active && member {
                    team_cost += session.spent().cost;
                    team_count += 1;
                }
                let is_asking =
                    executions.has_questions_for(session.root(), session.ctx().session());
                let waiting_changed = if is_asking {
                    !self.reported_waiting.contains(sid)
                        && self.reported_waiting.insert(sid.to_string())
                } else {
                    self.reported_waiting.remove(sid)
                };
                if waiting_changed {
                    services.set_waiting(sid, is_asking);
                }
                if let Some(role) = &role {
                    let status = if !member {
                        "detached"
                    } else if is_asking {
                        "asking"
                    } else if session.is_running() {
                        "working"
                    } else {
                        "idle"
                    };
                    active_roles.push(Choice {
                        name: role.clone(),
                        note: status.to_string(),
                    });
                }
                // In front is in front, whatever it is doing: the run row above
                // already says whether this one is working or asking.
                let mark = if at == current {
                    self.alerted_asking.remove(&token);
                    Mark::Front
                } else if is_asking {
                    Mark::Asking
                } else {
                    self.alerted_asking.remove(&token);
                    match session.run() {
                        // A driven session between rounds: it has not finished.
                        Run::Ended { ok: true, .. } if self.drivers.holds_for(session.ctx()) => {
                            Mark::Plain
                        }
                        Run::Ended { ok: true, .. } => Mark::Done,
                        Run::Ended { ok: false, .. } => Mark::Failed,
                        Run::Running { .. } => Mark::Working,
                        Run::Idle => Mark::Plain,
                    }
                };
                let root = session.root();
                let branch = if at == current
                    && let Some(git) = &self.ui.git
                {
                    Some(git.branch.clone())
                } else if let Some((seen_at, g)) = self.ui.git_seen.get(root)
                    && fresh(*seen_at)
                {
                    g.as_ref().map(|g| g.branch.clone())
                } else if let Some((seen_at, cached)) = self.ui.branch_seen.get(root)
                    && fresh(*seen_at)
                {
                    cached.clone()
                } else {
                    stale_branches = true;
                    let branch = pi_core::core::worktree::read_head(root);
                    self.ui
                        .branch_seen
                        .insert(root.to_path_buf(), (now, branch.clone()));
                    branch
                };
                // The role first: with the same checkout open in several sessions,
                // what each one is for tells them apart better than a branch.
                let base = role.or(branch).unwrap_or_else(|| session_name(session));
                if at != current && is_asking && self.alerted_asking.insert(token) {
                    newly_asking.push(base.clone());
                }
                (mark, base)
            })
            .collect();
        if !self.alerted_asking.is_empty() {
            self.alerted_asking
                .retain(|t| self.core.sessions.iter().any(|s| s.token() == *t));
        }
        if !self.reported_waiting.is_empty() {
            self.reported_waiting
                .retain(|id| self.core.sessions.iter().any(|s| s.id() == id));
        }
        if stale_branches {
            self.ui
                .branch_seen
                .retain(|_, (seen_at, _)| fresh(*seen_at));
        }
        let any_dup =
            (0..entries.len()).any(|i| entries[i + 1..].iter().any(|(_, b)| *b == entries[i].1));
        self.ui.sessions = if !any_dup {
            entries
                .into_iter()
                .map(|(mark, name)| SessionMark { mark, name })
                .collect()
        } else {
            // One label can stand for several sessions: the first keeps it, the
            // rest take a count, in session order.
            let mut seen: std::collections::HashMap<String, usize> =
                std::collections::HashMap::with_capacity(entries.len());
            entries
                .into_iter()
                .map(|(mark, base)| {
                    let n = seen.entry(base.clone()).or_default();
                    *n += 1;
                    let name = if *n == 1 { base } else { format!("{base}#{n}") };
                    SessionMark { mark, name }
                })
                .collect()
        };
        self.ui.active_roles = active_roles;
        self.ui.team_cost = (team_count > 1).then_some(team_cost);
        if !newly_asking.is_empty() {
            let verb = if newly_asking.len() == 1 { "is" } else { "are" };
            self.notice(format!(
                "{} {verb} waiting for an answer",
                newly_asking.join(", ")
            ));
        }
    }

    // Drops idle background sessions whose workspace was deleted outside pi (a
    // running or driven one stays).
    fn drop_vanished_sessions(&mut self) {
        let front = self.core.sessions.ahead().token();
        let mut gone: Vec<u64> = Vec::new();
        let mut checked: Vec<(&std::path::Path, bool)> = Vec::new();
        // Back to front, stopping at a working session: a run out of front is
        // still owed its answer.
        for session in self.core.sessions.all().iter().rev() {
            if session.is_running() || self.drivers.holds_for(session.ctx()) {
                break;
            }
            if session.token() == front {
                continue;
            }
            let root = session.root();
            let exists = match checked.iter().find(|(p, _)| *p == root) {
                Some((_, exists)) => *exists,
                None => {
                    let exists = root.exists();
                    checked.push((root, exists));
                    exists
                }
            };
            if exists {
                continue;
            }
            gone.push(session.token());
        }
        if gone.is_empty() {
            return;
        }
        // By token: what goes first does not move the sessions still here.
        for token in gone {
            self.core.remove_session(token);
        }
        // Drop cached workspace/worktree lists so a vanished directory isn't
        // still offered.
        self.ui.lists.forget();
    }

    // The front session's screen rebuilt from its transcript, for a swap or
    // rewind. a missing transcript refuses the operation rather than panicking.
    fn rebuild_front(&mut self) {
        let Some(session) = self.core.session().session() else {
            return;
        };
        self.ui.rebuild(
            front_view(&mut self.views, self.core.session()),
            session,
            self.core.session().root(),
        );
    }

    // A session's news goes to its own screen, never the one in front; a
    // never-drawn session gets its banner first so it can't replace the row.
    fn say_of(&mut self, session: usize, what: impl Into<Text<'static>>) {
        let view = view::opened(
            &mut self.views,
            &self.core.sessions[session],
            &self.ui.paint,
            self.ui.show_thinking,
        );
        self.ui.say(view, what);
    }

    // Deeds the screen keeps for itself: only the surface can move the
    // screen, keyboard, and process, and knows which session is in front.
    async fn carry(&mut self, deed: Deed) {
        match deed {
            Deed::Nothing => {}
            Deed::Interrupt => self.stop_current(false),
            Deed::Background => {
                let count = self.core.session().ctx().background_running();
                self.ui.flash(if count == 0 {
                    "no foreground command can move to the background"
                } else {
                    "moving foreground commands to the background"
                });
            }
            Deed::Unsend => self.stop_current(true),
            Deed::RecallQueued(requests) => {
                self.core.finish_recall();
                for request in requests {
                    self.cancel_queued(request, "recalled for editing");
                }
            }
            Deed::Rewind => self.open_rewind(),
            Deed::RewindWith {
                session,
                entry,
                mode,
            } => {
                if session != self.core.session().token() {
                    self.ui.flash("session changed — rewind cancelled");
                } else {
                    self.finish_rewind(entry, mode, Vec::new());
                }
            }
            Deed::External => self.edit_externally().await,
            Deed::ReadCommand(id) => {
                if let Some(execution) = self.ui.every_command.iter().find(|j| j.id == id)
                    && let Some(body) = self
                        .drivers
                        .background()
                        .body(self.core.session().root(), id)
                {
                    self.ui.background_open = None;
                    self.ui
                        .open_page(call::background_page(execution, &body, &self.ui.paint));
                }
            }
            Deed::ToggleCommand(id) => self.toggle_command(id),
            Deed::StopCommands(ids) => {
                let said = self.drivers.stop_commands(self.core.session().root(), &ids);
                self.land_driven(said);
            }
            Deed::RestartCommands(ids) => {
                let said = self
                    .drivers
                    .restart_commands(self.core.session().root(), &ids);
                self.land_driven(said);
            }
            Deed::Tidy => {
                let view = self.team_view.shown(&mut self.views, self.core.session());
                self.ui.tidy(view);
            }
            Deed::StepSession(forward) => {
                let was = self.core.session().token();
                let res = self.core.step_session(forward);
                self.land_session_switch(was, res, Some("the only session there is"));
            }
            Deed::SelectSession(at) => {
                let was = self.core.session().token();
                let res = self.core.select_session(at);
                self.land_session_switch(was, res, None);
            }
            Deed::Zoom => self.toggle_zoom(),
            Deed::Open { target, missing } => {
                self.file_opens.spawn(target.open(missing));
            }
            Deed::Answer { question, picked } => self.drivers.background().answer(question, picked),
        }
    }

    fn land_session_switch(
        &mut self,
        was: u64,
        result: Result<Option<String>, String>,
        empty_flash: Option<&'static str>,
    ) {
        match result {
            Ok(Some(note)) => {
                self.reconcile(was);
                self.notice(note);
            }
            Ok(None) => {
                if let Some(msg) = empty_flash {
                    self.ui.flash(msg);
                }
            }
            Err(why) => self.ui.flash(why),
        }
    }

    fn toggle_command(&mut self, id: u64) {
        self.ui.background_open = match &self.ui.background_open {
            Some(open) if open.id == id => None,
            _ => Some(ui::OpenCommand {
                id,
                body: String::new(),
                settled: None,
            }),
        };
    }

    fn land_driven(&mut self, said: Said) {
        match said {
            Said::Notice(line) => self.notice(line),
            Said::Noted(line, note) => {
                self.notice(line);
                let session = self.core.session_mut();
                let view = front_view(&mut self.views, session);
                self.ui.say_note(session, view, &note);
            }
        }
    }

    fn say_notice_of(&mut self, session: usize, text: &str) {
        let view = view::opened(
            &mut self.views,
            &self.core.sessions[session],
            &self.ui.paint,
            self.ui.show_thinking,
        );
        self.ui.say_notice(view, text);
    }

    // A note rides the turn its line opens: nothing else reads it.
    fn file_note(&mut self, note: &str) {
        if !note.is_empty() {
            self.core.session_mut().push_note(note);
        }
    }

    // The one gate every input passes, so two ways of asking the same
    // thing can't get different answers. `fate` decides only mid-run.
    fn admit(&mut self, asked: Asked, origin: Origin, line: Option<String>, note: &str) -> Wake {
        // A line addressed to a teammate belongs to the team, not to the run in front:
        // it routes now instead of waiting behind a run it was never meant for.
        if !self.core.session().is_running()
            || matches!(&asked, Asked::Core(Intent::Prompt(text))
                if origin == Origin::Typed || self.core.addressed_to_team(text))
        {
            self.file_note(note);
            return Wake::Do(asked, line);
        }
        let intent = match asked {
            // A deed is the screen's own move: it never waits for the run,
            // because waiting is one of the answers about lines.
            Asked::Own(deed) => match deed.fate() {
                // A key, not a command: a deed's refusal is the answer to a
                // press, and the slash page is for what a slash command output.
                Fate::Refused(why) => {
                    self.ui.flash(why);
                    return Wake::Nothing;
                }
                Fate::Now => return Wake::Do(Asked::Own(deed), None),
                Fate::Queued => unreachable!("a deed waits for nothing"),
            },
            Asked::Core(intent) => intent,
        };
        match intent.fate() {
            Fate::Now => Wake::Do(Asked::Core(intent), line),
            Fate::Queued => {
                self.enqueue(Queued {
                    input: Pending::Intent(intent),
                    request: pi_core::execution::Request::new(origin, self.core.session().token()),
                    line,
                    note: note.to_string(),
                });
                Wake::Nothing
            }
            // A command refused because a run is in flight.
            Fate::Refused(why) => {
                let request = pi_core::execution::Request::new(origin, self.core.session().token());
                tracing::info!(target: "pi::session", request = request.id, ?origin,
                    session = request.session, session = self.core.session().id(), why, "dispatch refused");
                self.drivers.started(request, false);
                self.complete(
                    request,
                    pi_core::execution::Output::Notice(String::new()),
                    ::execution::channel::Outcome::Failed(why.to_string()),
                );
                Wake::Nothing
            }
        }
    }

    // Stop the run in front, if there is one. `unsend` also takes the prompt
    // back once it has stopped.
    fn stop_current(&mut self, unsend: bool) {
        // Said here rather than at the callers: the state is the only thing
        // that knows, and every way of asking to stop arrives through it.
        if !self.core.stop_current(unsend) {
            self.ui.flash("nothing running to stop");
            return;
        }
        if let Some(work) = &mut front_view(&mut self.views, self.core.session()).state.work {
            work.stopping = true;
        }
    }

    // A different pi installed: become it once nothing on screen is half
    // done. Asked every pass; `restart` says when not yet.
    fn restart_into_update(&mut self) -> Option<Ended> {
        let version = core::update::newer()?;
        let settled = self.ui.read.is_none()
            && self.ui.editor.is_empty()
            && self.ui.background_open.is_none()
            && (self.views.values()).all(|v| v.draft.is_empty())
            && !(self.core.sessions.all().iter())
                .any(|session| self.drivers.holds_for(session.ctx()));
        if !settled {
            return None;
        }
        let restart = match self.core.restart() {
            Ok(restart) => restart?,
            Err(why) => {
                self.ui.flash(why);
                return None;
            }
        };
        tracing::info!(target: "pi::update", version = %version, "restarting into it");
        Some(Ended::Restart(restart))
    }

    /// Drives the terminal until the user leaves. Each session owns the
    /// channel its runs post to, so a session left behind keeps working.
    pub async fn run(mut self) -> Result<Ended> {
        let mut ended = Ended::Quit;
        // Every session's runs report here when they end. One channel rather than a
        // handle per session: the loop waits on it like any other source.
        let (replies, mut inb) = Replies::channels();
        self.core.set_director_reports(replies.director.clone());
        let mut tick = tokio::time::interval(status::SPIN);
        let mut shimmer = tokio::time::interval(std::time::Duration::from_millis(25));
        let mut hangup = term::Hangup::new()?;
        let mut looked = std::time::Instant::now();
        // Off while nothing runs, so the interval falls behind; one
        // late tick then ordinary cadence avoids a catch-up spin.
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        shimmer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let update = core::update::changed();
        let leaving = loop {
            self.report_focus();
            self.serve_sessions();
            let look_now = looked.elapsed() >= LOOKED;
            // Before `prune_views` and the bar rebuild, so a vanished session goes with its session.
            if look_now {
                looked = std::time::Instant::now();
                self.drop_vanished_sessions();
            }
            for request in prune_views(&self.core, &mut self.views) {
                self.cancel_queued(request, "its session was removed");
            }
            let core = &self.core;
            self.drivers.retain(|t| core.position_of(t).is_some());
            // Apply the refreshed catalog as soon as it arrives.
            if self.core.awaiting_models() {
                self.say_facts();
            }
            // What changed on disk is taken up within a second: settings
            // resolve the session again, a skill's word starts to answer. Not on
            // every frame: each look is a walk.
            if look_now {
                self.refresh_files();
                self.look_git();
                self.reload_statusline();
                self.save_shown();
            }
            // Taken down first, or `refresh_sessions` and `sync_questions` see stale asks.
            let answered = std::mem::take(&mut self.ui.answered);
            if !answered.is_empty() {
                let executions = self.drivers.background();
                for question in answered {
                    executions.answer(question, None);
                }
            }
            self.refresh_sessions();
            let executions = self.drivers.background();
            let (all_questions, owners) = self.collect_questions(&executions);
            self.ui.question_owners = owners;
            self.ui.sync_questions(all_questions);
            let root = self.core.session().root();
            self.ui.sync_background(executions.background(root));
            self.ui
                .sync_services(self.drivers.services().statuses(self.core.session().id()));
            self.ui.tools = Some(self.core.session().agent().brief.clone());
            // Walked once per line completing it, not on every pass: the
            // transcript holds still while `/rewind` is on the line.
            if !self.ui.editor.text().starts_with(REWIND) {
                self.ui.said.clear();
            } else if self.ui.said.is_empty() {
                let (said, err) = said_of(&self.core);
                self.ui.said = said;
                if let Some(err) = err {
                    self.ui.flash(err);
                }
            }
            let open = self.ui.background_open.take();
            self.ui.background_open = open.and_then(|o| {
                use pi_core::driver::background::State;
                let job = self.ui.executions.iter().find(|j| j.id == o.id)?;
                let final_state = matches!(job.state, State::Stopped | State::Exited);
                let started = job.started.into();
                if final_state && o.settled == Some(started) {
                    return Some(o);
                }
                let body = executions.body(root, o.id)?;
                Some(ui::OpenCommand {
                    id: o.id,
                    body,
                    settled: final_state.then_some(started),
                })
            });
            self.team_view.sync(&self.core, &self.views, &mut self.ui);
            let view = self.team_view.shown(&mut self.views, self.core.session());
            self.ui.flush(self.core.session(), view);
            if std::mem::take(&mut self.ui.redraw) {
                continue;
            }
            let running = self.core.session().is_running();
            let anywhere = self
                .core
                .sessions
                .all()
                .iter()
                .any(|session| session.is_running());
            let view = front_view(&mut self.views, self.core.session());
            let shimmering = view.state.work.is_some();
            let waiting = !view.queued.is_empty();
            let host_waiting = view.queued.has_host_operation();
            // Who sent what is carried out this pass.
            let mut origin = Origin::Typed;
            // Results and driven lines wait for a free session. User submissions
            // also reach admission during a run, so immediate commands can answer.
            let free = !running && !waiting;
            let driven = (free || running).then(|| self.driver_line()).flatten();
            if free
                && driven.is_none()
                && let Some(restart) = self.restart_into_update()
            {
                ended = restart;
                break "pi restarted into an update.";
            }
            let woke = if let Some((from, wake)) = driven {
                origin = from;
                wake
            } else if !host_waiting || running {
                // A character held off the list shows in it once no pair took it back.
                let held = self.ui.held().map(tokio::time::Instant::from_std);
                // Only while the session is free: a prompt due under a run would
                // wake this loop again and again with nothing it may do.
                let executions = self.drivers.background();
                let awaiting_models = self.core.awaiting_models();
                // Every branch must be cancel-safe: a loser is dropped mid-poll.
                // `recv()` and `tick()` are; a blocking read gets its own thread.
                tokio::select! {
                    event = self.core.next_runtime_event() => Wake::Runtime(event),
                    Some(opened) = self.file_opens.join_next() => {
                        match opened.unwrap_or_else(|e| Err(format!("could not open file: {e}"))) {
                            Ok(Some(path)) => Wake::OpenInEditor(path),
                            Ok(None) => Wake::Nothing,
                            Err(why) => {
                                self.notice(why);
                                Wake::Nothing
                            }
                        }
                    }
                    Some(started) = inb.started.recv() => {
                        self.land_started(started);
                        Wake::Nothing
                    }
                    Some(fetched) = inb.fetched.recv() => {
                        self.land_fetched(fetched);
                        Wake::Nothing
                    }
                    Some(told) = inb.told.recv() => {
                        self.land_told(told);
                        Wake::Nothing
                    }
                    Some(event) = inb.mcp.recv() => {
                        match event {
                            run::McpEvent::Notice { session, text } => {
                                if let Some(at) = self.core.position_of(session) {
                                    self.say_notice_of(at, &text);
                                }
                            }
                            run::McpEvent::Done(completion) => self.present(completion),
                        }
                        Wake::Nothing
                    }
                    Some(said) = inb.director.recv() => {
                        self.core.land_director(said);
                        Wake::Nothing
                    }
                    Some((key, said)) = self.ui.scripts.rx.as_mut().unwrap().recv() => {
                        self.ui.scripts.land(key, said);
                        Wake::Nothing
                    }
                    _ = tokio::time::sleep_until(tokio::time::Instant::from_std(
                        looked + std::time::Duration::from_secs(1)
                    )) => Wake::Nothing,
                    // Only while something runs, a flash is up or a model list
                    // is on its way: an idle loop waking ten times a second
                    // has nothing to spin.
                    _ = tick.tick(), if anywhere || executions.working(self.ui.path_root.as_path()) || self.ui.flash.is_some() || self.ui.copied.is_some() || awaiting_models => {
                        self.ui.spinner += 1;
                        Wake::Nothing
                    }
                    _ = shimmer.tick(), if shimmering => Wake::Nothing,
                    _ = tokio::time::sleep_until(held.unwrap_or_else(tokio::time::Instant::now)),
                        if held.is_some() => Wake::Nothing,
                    // Something was left, cancelled or finished: look again.
                    // A different pi installed: the bar says so.
                    _ = update.notified() => Wake::Nothing,
                    // Left the way `/exit` leaves: runs settled, executions taken down.
                    () = hangup.recv() => {
                        tracing::info!(target: "pi::session", "hung up");
                        Wake::Leave("The terminal hung up; pi exited.")
                    }
                    key = self.events.recv() => match key {
                        Some(key) => {
                            let session = self.core.session();
                            let view = self.team_view.shown(&mut self.views, session);
                            let intent = self.ui.key(session, view, key, running);
                            let line = self.ui.took_submit();
                            if line.is_some() {
                                self.save_history();
                                self.touch();
                            }
                            self.admit(intent, Origin::Typed, line, "")
                        }
                        None => Wake::Leave("The terminal input closed; pi exited."),
                    },
                }
            } else {
                // One at a time, each still the intent it was read as.
                // Joined as lines, a command+prompt would lose its first word.
                let queued = front_view(&mut self.views, self.core.session())
                    .queued
                    .pop_host_operation()
                    .expect("a host operation is waiting");
                Wake::Queued(queued)
            };
            // Out here, where all of `self` is free again.
            let (asked, line) = match woke {
                Wake::Runtime(event) => {
                    self.runtime_event(event);
                    continue;
                }
                Wake::OpenInEditor(target) => {
                    self.open_in_editor(&target).await;
                    continue;
                }
                Wake::Nothing => continue,
                Wake::Leave(why) => break why,
                Wake::Queued(queued) => {
                    let origin = queued.request.origin;
                    if self.resume_queued(queued, &replies).await {
                        break match origin {
                            Origin::Typed => "The user exited pi.",
                            Origin::Background | Origin::Input(_) | Origin::Message(_) => {
                                "pi exited in response to a background command."
                            }
                        };
                    }
                    continue;
                }
                Wake::Do(asked, line) => (asked, line),
            };
            // What the surface answers for itself: the screen, the keyboard
            // and the process are not `Core`'s to move.
            let intent = match asked {
                Asked::Own(deed) => {
                    self.carry(deed).await;
                    continue;
                }
                // A key that means a command — `ctrl+l` twice is `/new` —
                // arrives already read.
                Asked::Core(ready) => ready,
            };
            if self.execute(intent, origin, line, &replies).await {
                break match origin {
                    Origin::Typed => "The user exited pi.",
                    Origin::Background | Origin::Input(_) | Origin::Message(_) => {
                        "pi exited in response to a background command."
                    }
                };
            }
        };
        self.save_history();
        self.settle_all(leaving).await;
        self.core.hand_over_background();
        Ok(ended)
    }

    // The line a driver sends the front session next, drawn, with who sent it:
    // a relay opens a turn, anything else is read.
    fn driver_line(&mut self) -> Option<(Origin, Wake)> {
        let session = self.core.session();
        let next = self.drivers.next_input(session.root(), session.ctx())?;
        front_view(&mut self.views, self.core.session())
            .surface
            .follow();
        let intent = input::read(
            &next.line,
            self.core.commands(),
            Some(&self.core.session().agent().brief.registry),
        );
        let note = if intent.starts_turn(self.core.commands()) {
            next.note
        } else {
            String::new()
        };
        let wake = self.admit(Asked::Core(intent), next.origin, Some(next.line), &note);
        Some((next.origin, wake))
    }

    // Check whether rewinding to `id` would touch checkpointed files or
    // warnings: if so, prompt the user before modifying disk or transcript.
    fn rewind_turn(&mut self, id: EntryId) {
        match self.core.rewind_preview(id) {
            Ok(Some(preview)) if preview.plan.needs_prompt() => {
                self.open_rewind_prompt(preview);
            }
            Ok(_) => self.finish_rewind(
                id,
                pi_core::core::session::RewindMode::TranscriptOnly,
                Vec::new(),
            ),
            Err(error) => self.finish_rewind(
                id,
                pi_core::core::session::RewindMode::TranscriptOnly,
                vec![format!("checkpoint preview failed: {error:#}")],
            ),
        }
    }

    fn open_rewind_prompt(&mut self, preview: pi_core::core::session::RewindPreview) {
        use pi_core::core::session::RewindMode;
        use pi_store::session::checkpoints::FileStatus;

        let plan = &preview.plan;
        let clean = plan.clean_count();
        let conflicts = plan.conflict_count();
        let title = if preview.unsent {
            "rewind to before this message?".to_string()
        } else if clean == 0 && conflicts == 0 {
            "rewind transcript?".to_string()
        } else {
            "rewind transcript and files?".to_string()
        };
        let mut details = Vec::new();
        let clean_paths: Vec<&str> = plan
            .files
            .iter()
            .filter(|f| matches!(f.status, FileStatus::Clean))
            .map(|f| f.display.as_str())
            .collect();
        if !clean_paths.is_empty() {
            details.push(format!("files: {}", preview_list(&clean_paths)));
        }
        let conflict_paths: Vec<&str> = plan
            .files
            .iter()
            .filter(|f| matches!(f.status, FileStatus::Conflict { .. }))
            .map(|f| f.display.as_str())
            .collect();
        if !conflict_paths.is_empty() {
            details.push(format!("conflicts: {}", preview_list(&conflict_paths)));
        }
        let unsafe_paths: Vec<&str> = plan
            .files
            .iter()
            .filter(|f| matches!(f.status, FileStatus::Unsafe { .. }))
            .map(|f| f.display.as_str())
            .collect();
        if !unsafe_paths.is_empty() {
            details.push(format!("unsafe (skipped): {}", preview_list(&unsafe_paths)));
        }
        if !plan.untracked.is_empty() {
            details.push(format!(
                "{} also ran in those turns — check disk changes",
                plan.untracked.join(", ")
            ));
        }
        if !plan.skipped.is_empty() {
            details.push(format!(
                "{} {} had no snapshot",
                plan.skipped.len(),
                if plan.skipped.len() == 1 {
                    "file"
                } else {
                    "files"
                }
            ));
        }
        if plan.evicted {
            details.push("older checkpoint snapshots were evicted".into());
        }

        let file_word = |n: usize| if n == 1 { "file" } else { "files" };
        let mut options = Vec::new();
        if conflicts > 0 {
            if clean > 0 {
                options.push((
                    format!(
                        "Restore {clean} safe {}, skip {conflicts} {}",
                        file_word(clean),
                        if conflicts == 1 {
                            "conflict"
                        } else {
                            "conflicts"
                        }
                    ),
                    RewindChoice::Mode(RewindMode::RestoreSafe),
                ));
            }
            options.push((
                format!(
                    "Restore all (overwrite {conflicts} {})",
                    if conflicts == 1 {
                        "conflict"
                    } else {
                        "conflicts"
                    }
                ),
                RewindChoice::Mode(RewindMode::OverwriteConflicts),
            ));
        } else if clean > 0 {
            options.push((
                format!("Restore transcript and {clean} {}", file_word(clean)),
                RewindChoice::Mode(RewindMode::RestoreSafe),
            ));
        }
        options.push((
            "Restore transcript only".into(),
            RewindChoice::Mode(RewindMode::TranscriptOnly),
        ));
        options.push(("Cancel".into(), RewindChoice::Cancel));

        let current_editor = self.ui.editor.text().to_string();
        let saved_editor = (!current_editor.is_empty() && !current_editor.starts_with("/rewind"))
            .then_some(current_editor);
        let saved_marked = std::mem::take(&mut self.ui.list.marked);
        self.ui.rewind_prompt = Some(RewindPrompt {
            session: self.core.session().token(),
            entry: preview.entry,
            title,
            details,
            options,
            saved_editor,
            saved_marked,
        });
        self.ui.editor.clear();
        self.ui.list.restart();
    }

    fn finish_rewind(
        &mut self,
        id: EntryId,
        mode: pi_core::core::session::RewindMode,
        mut extra_notes: Vec<String>,
    ) {
        let (outcome, mut notes, saved) = self.core.rewind_to(id, mode);
        notes.append(&mut extra_notes);
        if let Err(e) = saved {
            notes.push(core::not_saved(&e));
        }
        self.land_rewound(outcome, notes);
    }

    // A save failure must remain visible beside the rewind confirmation.
    fn land_rewound(&mut self, outcome: Rewound, mut notes: Vec<String>) {
        // Past a rewind the transcript is truth again: the whole view is
        // rebuilt from it, back to the node the conversation returned to.
        let tail = || {
            self.core
                .session()
                .session()
                .and_then(|s| s.last_node())
                .map(|n| pi_store::text::clip(n.show(), 60))
                .filter(|t| !t.is_empty())
                .map(|t| format!(" — the transcript now ends at {t}"))
                .unwrap_or_default()
        };
        let said = match outcome {
            Rewound::Nothing if !notes.is_empty() => {
                self.notice(input::notice(notes));
                return;
            }
            Rewound::Nothing => {
                notes.push(NOTHING_TO_REWIND.to_string());
                self.notice(input::notice(notes));
                return;
            }
            Rewound::Unsent(_) if !self.ui.editor.is_empty() => {
                "unsent — the line you were typing stands; Up recalls it".to_string()
            }
            // Unsent is half-typed, not gone: the text goes back to
            // the editor, and the cursor on it says what happened.
            Rewound::Unsent(text) => {
                self.rebuild_front();
                self.ui.editor.set_line(&text);
                self.notice(input::notice(notes));
                return;
            }
            Rewound::Kept => format!("rewound{}", tail()),
            Rewound::Redone => format!("redone{}", tail()),
        };
        self.rebuild_front();
        self.team_view.reset();
        notes.insert(0, said);
        self.notice(input::notice(notes));
    }

    // `/rewind ` on the line, what the user said completing it.
    fn open_rewind(&mut self) {
        let (said, err) = said_of(&self.core);
        self.ui.said = said;
        if let Some(err) = err {
            self.ui.flash(err);
        }
        if self.ui.said.is_empty() {
            self.ui.flash(NOTHING_TO_REWIND);
            return;
        }
        self.ui.seed(REWIND);
    }

    fn collect_questions(
        &self,
        executions: &pi_core::driver::background::Table,
    ) -> (
        Vec<pi_core::core::question::Question>,
        std::collections::HashMap<u64, String>,
    ) {
        let mut out = Vec::new();
        let mut owners = std::collections::HashMap::new();
        let mut seen_ids = std::collections::HashSet::new();
        let front = self.core.sessions.front();
        let multi = self.core.sessions.len() > 1;
        let order =
            std::iter::once(front).chain((0..self.core.sessions.len()).filter(|&i| i != front));
        for at in order {
            let session = &self.core.sessions[at];
            let owner = match session.role() {
                Some(role) => format!("@{role}"),
                None if multi => session_name(session),
                None => String::new(),
            };
            for q in executions.questions_for(session.root(), session.ctx().session()) {
                if seen_ids.insert(q.id) {
                    if !owner.is_empty() {
                        owners.insert(q.id, owner.clone());
                    }
                    out.push(q);
                }
            }
        }
        (out, owners)
    }

    /// Toggle the team feed without changing the selected session.
    fn toggle_zoom(&mut self) {
        self.ui.zoomed = !self.ui.zoomed && self.core.team_active();
    }
}

fn preview_list(items: &[&str]) -> String {
    if items.len() <= 4 {
        items.join(", ")
    } else {
        format!("{} (+{} more)", items[..4].join(", "), items.len() - 4)
    }
}

// What the user said, for `/rewind`: a rewind takes a prompt back, and an
// answer is a place the conversation carries on from.
fn said_of(core: &Core) -> (Vec<Choice>, Option<String>) {
    let mut badge_err = None;
    let mut choices: Vec<Choice> = core.session().session().map_or_else(Vec::new, |session| {
        let nodes = session.rewind_nodes();
        let ids: Vec<u64> = nodes.iter().map(|node| node.id().0).collect();
        let badges = match core.rewind_badges(&ids) {
            Ok(badges) => badges,
            Err(error) => {
                badge_err = Some(format!("checkpoint status unavailable: {error:#}"));
                Default::default()
            }
        };
        nodes
            .into_iter()
            .map(|node| {
                let id = node.id().0;
                let mut note = pi_store::text::clip(node.show(), 52);
                if let Some(badge) = badges.get(&id).and_then(|b| b.label()) {
                    note = format!("{note}{}{badge}", pi_store::icons::PART_SEP);
                }
                Choice {
                    name: id.to_string(),
                    note,
                }
            })
            .collect()
    });
    if core.has_redo() {
        // `Values::Said` reverses the slice, so appending puts `redo` first.
        choices.push(Choice {
            name: "redo".into(),
            note: "undo the last rewind".into(),
        });
    }
    (choices, badge_err)
}

#[cfg(test)]
mod tests;
