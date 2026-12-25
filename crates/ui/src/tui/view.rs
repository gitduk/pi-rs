//! What a session's screen shows, and what the loop needs to know about it: the
//! settled rows, the stream still writing them, the queue of what arrived while
//! nobody was looking, and the map from a session's token to its screen.

use std::cell::Cell;
use std::time::Instant;

use agent::session::EntryId;

use super::call::RunTool;
use super::row::Row;
use super::scrollback::{Folds, Scrollback, scrollback_from};
use crate::render::Paint;
use pi_core::core::Core;
use pi_core::core::meter::Snapshot;
use pi_core::core::resolve::Resolved;
use pi_core::core::session::Session;
use pi_core::execution::Request;

/// One session's screen: conversation, stream, scroll, and parked draft.
/// Keyed by session token, so sessions can reorder or drop without confusion.
#[derive(Default)]
pub struct View {
    // What this screen shows: a rewind replaces it whole.
    pub(super) surface: Surface,
    // This run's tools and interaction state: it lives and dies with the
    // run, and `arm_view` resets it.
    pub(super) state: State,
    // What arrived while the run worked, kept as intents (not lines): their
    // fate was settled at the door, so re-reading them wouldn't be right.
    pub(super) queued: Queue,
    // Whether the opening banner has been drawn; drawing it twice would
    // stack two banners on one session.
    pub(super) drawn: bool,
    // The half-typed line parked when the surface last left this session,
    // waiting in the view to come back to the editor with it.
    pub(super) draft: String,
    // Which theme these rows were painted in. A row holds the colours it
    // was made with, so a new theme reaches it only by being made again.
    pub(super) painted: u64,
}

// What the screen shows: the settled rows, the stream still completing them,
// and the layout between.
#[derive(Default)]
pub struct Surface {
    // Finished rows, oldest first, above the editor. Not a pure session
    // projection — also carries banners and notices only the screen knows.
    pub(super) scrollback: Scrollback,
    // The stream still writing the next row, and which kind it is.
    pub(super) stream: Stream,
    // How the groups of calls and reasoning are folded.
    pub(super) folds: Folds,
    // Whether the first row is the opening banner, which a theme change
    // repaints in its place.
    pub(super) opened: bool,
    // Where it is scrolled to. A page up has its own, so closing it lands
    // back where the transcript was left.
    pub(super) scroll: Scroll,
    // Id of the last entry adopted into scrollback. Entries beyond it fold
    // in as they commit, so live doesn't wait on a rebuild.
    pub(super) tail: Option<EntryId>,
    // The shared feed carries its own separators and session strip styling.
    pub(super) team_feed: bool,
    // Row indices updated by `update_live` last frame: last steps row,
    // streaming thought row, and hovered row.
    pub(super) prev_live_rows: [Option<usize>; 3],
}

impl Surface {
    /// Clears transient hover, pending-tool and streaming-thought state on any
    /// row indices tracked from the previous frame before indices shift.
    pub(super) fn retire_live_rows(&mut self, spinner: usize) {
        for idx in std::mem::take(&mut self.prev_live_rows)
            .into_iter()
            .flatten()
        {
            if let Some(row) = self.scrollback.get_mut(idx) {
                row.update_live(None, spinner, Vec::new(), None);
            }
        }
    }
}

// What this run is doing, as far as the screen knows; ends with the run, the
// time it took excepted.
// Cost tally lives on the session, outliving this screen.
#[derive(Default)]
pub struct State {
    // Calls in flight, plus ended calls not yet adopted: parked until the
    // commit checks them, `abandon_tools` files the rest.
    pub(super) tools: Vec<RunTool>,
    // The run this screen is drawing, from `arm_view` until it ends.
    // `Session::turn` says whether a run is on; this field alone must not
    // decide that.
    pub(super) work: Option<Work>,
    // How long the run that last ended took, kept past it: `elapsed` reads
    // this between runs rather than going blank.
    pub(super) ended: Option<std::time::Duration>,
    // How that run went, kept beside its time for what reads the line between
    // runs: a script asks, and the rows it left say nothing of it.
    pub(super) outcome: Option<Ending>,
    // The first thing this session was asked, kept for a row to name it by
    // when the user gave it no name of their own.
    pub(super) first_ask: Option<String>,
}

// How much of that first ask a row shows: one line of the bar, not the whole
// prompt.
const TITLE_WIDTH: usize = 24;

/// How a run ended, as the row's `outcome` states it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Ending {
    Ok,
    Stopped,
    Failed,
}

impl State {
    /// Ends the run in flight, keeping its time and how it went for the parts
    /// that read them between runs.
    pub(super) fn settle(&mut self, outcome: Ending) {
        if let Some(work) = self.work.take() {
            self.ended = Some(work.since.elapsed());
            self.outcome = Some(outcome);
        }
    }
}

// One run, as the screen draws it.
pub(super) struct Work {
    // When it began, for the `elapsed` part.
    pub(super) since: Instant,
    // When it last heard anything: a byte, a call starting or landing. The
    // wait line counts the still stretch from here, not the turn from `since`.
    pub(super) quiet: Instant,
    pub(super) doing: Doing,
    // It has been asked to stop and is still winding down.
    pub(super) stopping: bool,
    // The retry it is waiting out; any other event ends the wait.
    pub(super) retry: Option<Retry>,
    // Character count of the submitted input driving this run, used to cap
    // the input firefly's wander speed.
    pub(super) input_chars: usize,
    // Per-run random seed and current segment endpoints for the firefly walk.
    pub(super) seed: u64,
    pub(super) firefly: Cell<FireflySeg>,
}

#[derive(Clone, Copy)]
pub(super) struct FireflySeg {
    pub(super) k: u64,
    pub(super) x0: f64,
    pub(super) x1: f64,
    pub(super) y0: f64,
    pub(super) y1: f64,
    pub(super) init: bool,
}

impl Work {
    pub(super) fn new(doing: Doing) -> Self {
        use std::hash::{BuildHasher, Hasher};

        // One clock: a fresh run has been still as long as it has run.
        let now = Instant::now();
        let seed = std::collections::hash_map::RandomState::new()
            .build_hasher()
            .finish();
        Self {
            since: now,
            quiet: now,
            doing,
            stopping: false,
            retry: None,
            input_chars: 0,
            seed,
            firefly: Cell::new(FireflySeg {
                k: 0,
                x0: 0.0,
                x1: 0.0,
                y0: 0.0,
                y1: 0.0,
                init: false,
            }),
        }
    }

    pub(super) fn with_input_len(mut self, chars: usize) -> Self {
        self.input_chars = chars;
        self
    }

    // The retry whose delay is still running.
    pub(super) fn waiting_retry(&self) -> Option<&Retry> {
        self.retry
            .as_ref()
            .filter(|retry| retry.since.elapsed() < retry.wait)
    }
}

// What kind of run it is, with what only that kind carries.
pub(super) struct Retry {
    pub(super) attempt: usize,
    pub(super) wait: std::time::Duration,
    // When the wait began: `wait` alone never says how much is left.
    pub(super) since: Instant,
}

pub(super) enum Doing {
    // A prompt's turn. `committed` once it has produced anything — a word,
    // a thought, a call; from then Esc means stop rather than unsend.
    Turn { committed: bool },
    // A `!` command: no prompt to take back.
    Bash,
    // A `/compact`: no figures of its own to show.
    Compact,
}

// The stream still writing into the screen, and which kind of line it is
// completing.
#[derive(Default)]
pub struct Stream {
    // Which pipeline a completed line uses: reasoning folds into blocks,
    // answer goes through markdown into scrollback.
    pub(super) kind: StreamKind,
    // The answer still being written. Thinking taking a turn does not end it,
    // or one sentence would land as two blocks, each wrapped on its own.
    answer: String,
    // The reasoning line with no newline yet; a completed one goes straight
    // to scrollback.
    reasoning: String,
    // The answer as last drawn: a frame with nothing new to draw, a spinner
    // tick, draws it again from here rather than from the markdown.
    drawn: std::cell::RefCell<Option<Drawn>>,
}

// The lines an answer drew, and what they were drawn from.
struct Drawn {
    width: usize,
    color: bool,
    theme: std::sync::Arc<pi_store::theme::Theme>,
    lines: std::sync::Arc<[ratatui::text::Line<'static>]>,
}

impl Stream {
    /// The answer's text so far, as it would be said.
    pub(super) fn text(&self) -> &str {
        &self.answer
    }

    /// The reasoning line still being written.
    pub(super) fn reasoning(&self) -> &str {
        &self.reasoning
    }

    /// Whether neither half holds a byte: nothing is being written.
    pub(super) fn is_empty(&self) -> bool {
        self.answer.is_empty() && self.reasoning.is_empty()
    }

    pub(super) fn push(&mut self, delta: &str) {
        if delta.is_empty() {
            return;
        }
        if self.kind == StreamKind::Reasoning {
            self.reasoning.push_str(delta);
            return;
        }
        *self.drawn.get_mut() = None;
        self.answer.push_str(delta);
    }

    /// The answer written since it last ended, for the row that draws it.
    pub(super) fn take_answer(&mut self) -> String {
        *self.drawn.get_mut() = None;
        std::mem::take(&mut self.answer)
    }

    /// The reasoning line still open, for the block it lands in.
    pub(super) fn take_reasoning(&mut self) -> String {
        std::mem::take(&mut self.reasoning)
    }

    pub(super) fn take_line(&mut self) -> Option<String> {
        let at = self.reasoning.find('\n')?;
        Some(self.reasoning.drain(..=at).collect())
    }

    #[cfg(test)]
    pub(super) fn replace(&mut self, text: String) {
        *self.drawn.get_mut() = None;
        self.answer = text;
    }

    // The answer's lines `draw` makes of the text at this width and paint,
    // drawn again only once one of them has changed.
    pub(super) fn answer_lines(
        &self,
        width: usize,
        paint: &Paint,
        draw: impl FnOnce(&str) -> Vec<ratatui::text::Line<'static>>,
    ) -> std::sync::Arc<[ratatui::text::Line<'static>]> {
        let mut drawn = self.drawn.borrow_mut();
        let fresh = drawn.as_ref().is_some_and(|d| {
            d.width == width
                && d.color == paint.color
                && std::sync::Arc::ptr_eq(&d.theme, &paint.theme)
        });
        if !fresh {
            *drawn = Some(Drawn {
                width,
                color: paint.color,
                theme: paint.theme.clone(),
                lines: draw(&self.answer).into(),
            });
        }
        drawn.as_ref().expect("drawn above").lines.clone()
    }
}

#[derive(Default, PartialEq, Eq)]
pub enum StreamKind {
    // The reasoning half, drawn muted and folded to its count line.
    Reasoning,
    // The answer half, drawn through markdown.
    #[default]
    Answer,
}

pub(super) use pi_core::execution::queue::{Pending, Queue, Queued};

pub(super) type Views = std::collections::BTreeMap<u64, View>;

// The screen for a session's token, built lazily: a newly opened session has
// none yet. A screen whose session is gone stays unasked-for until prune.
pub(super) fn view_at(views: &mut Views, token: u64) -> &mut View {
    views.entry(token).or_default()
}

// What a session's status line is drawn from: when the turn started or the last
// one ended, plus the queued lines not already drawn under the bar.
pub(super) fn snapshot(session: &Session, view: &View) -> Snapshot {
    session.snapshot(
        session.model_name(),
        view.state
            .work
            .as_ref()
            .map(|w| w.since.elapsed())
            .or(view.state.ended),
        view.queued
            .lock()
            .iter()
            .filter(|q| q.line.is_none())
            .count(),
    )
}

/// Keeps the first thing a session was asked, for a row to name it by: the
/// transcript is away while a run holds it, so this is read between runs.
pub(super) fn remember_first_ask(view: &mut View, session: &Session) {
    if view.state.first_ask.is_some() {
        return;
    }
    let Some(session) = session.session() else {
        return;
    };
    let Some(ask) = session.first_ask() else {
        return;
    };
    view.state.first_ask = Some(pi_store::text::clip(ask.shown_text(), TITLE_WIDTH));
}

// Fields rather than `&mut self`: the caller still reads/writes the
// rest of the session this screen belongs to.
pub(super) fn front_view<'a>(views: &'a mut Views, session: &Session) -> &'a mut View {
    let view = view_at(views, session.token());
    view.queued = session.queue().clone();
    view
}

// Drops screens for sessions that are gone. External checkout removal can
// close a session without telling the surface, so this reads the list.
pub(super) fn prune_views(core: &Core, views: &mut Views) -> Vec<Request> {
    let mut cancelled = Vec::new();
    views.retain(|token, view| {
        if core.position_of(*token).is_some() {
            true
        } else {
            cancelled.extend(view.queued.lock().drain().map(|queued| queued.request));
            false
        }
    });
    cancelled
}

/// Where a surface is scrolled to: rows up from the newest, and the row the
/// top of the window opens on so what lands or folds under it leaves it put.
/// Zero and `None` show the newest rows.
///
/// One value rather than two fields: a window is written from one place
/// (`window_mut`) and read in one frame, and the two halves only move together.
#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub(super) struct Scroll {
    pub(super) by: usize,
    pub(super) top: Option<super::search::Anchor>,
}

impl Scroll {
    /// On the newest rows, following them as they land.
    pub(super) fn newest() -> Self {
        Self::default()
    }

    /// Whether it shows the newest rows, with nothing held above them.
    pub(super) fn newest_rows(&self) -> bool {
        *self == Self::newest()
    }
}

impl Surface {
    // Back on the newest rows, following them as they land.
    pub(super) fn follow(&mut self) {
        self.scroll = Scroll::newest();
    }

    pub(super) fn set_show_thinking(&mut self, show: bool) {
        self.folds.show_thinking = show;
        for row in self.scrollback.iter_mut() {
            row.set_show_thinking(show);
        }
    }

    // The screen a session rebuilds to: the transcript as rows, the thinking
    // visibility where the user left it, and nothing streaming yet.
    pub(super) fn from(
        session: &agent::session::Session,
        paint: &Paint,
        show_thinking: bool,
        root: &std::path::Path,
    ) -> Self {
        let mut folds = Folds {
            show_thinking,
            ..Default::default()
        };
        Self {
            scrollback: scrollback_from(session, paint, &mut folds, root),
            folds,
            tail: tail_of(session),
            ..Default::default()
        }
    }
}

// Where a transcript ends: the entry a surface that has drawn all of it has
// adopted. A rebuild and a `!` both park the cursor here.
pub(super) fn tail_of(session: &agent::session::Session) -> Option<EntryId> {
    session.entries().last().map(|e| e.id())
}

// The screen for an undrawn session — its rebuilt transcript when entries
// exist, otherwise the opening banner — so background news never preempts history.
pub(super) fn opened<'a>(
    views: &'a mut Views,
    session: &Session,
    paint: &Paint,
    show_thinking: bool,
) -> &'a mut View {
    let view = view_at(views, session.token());
    if !view.drawn {
        *view = match session.session().filter(|s| !s.is_empty()) {
            Some(chat) => View {
                drawn: true,
                surface: Surface::from(chat, paint, show_thinking, session.root()),
                ..View::default()
            },
            None => View::opening(session.resolved(), paint),
        };
    }
    view
}

impl View {
    /// A session nobody has said anything in yet: the banner naming what it
    /// stands on, and everything else empty.
    pub fn opening(resolved: &Resolved, paint: &Paint) -> Self {
        Self {
            drawn: true,
            surface: Surface {
                opened: true,
                scrollback: vec![Row::banner(resolved, paint)].into(),
                ..Default::default()
            },
            ..Self::default()
        }
    }
}
