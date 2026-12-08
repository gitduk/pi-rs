//! A run's events becoming rows: the text as it streams, the tool calls as
//! they run and finish, and the block that closes when the turn does.
use super::Ui;
use super::call::{Run, RunTool, push_tool_row};
use super::row::{Call, Row};
use super::scrollback::{attached_skill, call_of, entry_rows};
use super::search::Spot;
use super::view::{Doing, Retry, StreamKind, Surface, View};
use crate::render;
use agent::Event;
use agent::session::Entry as LogEntry;
use pi_core::core::session::Session;
use ratatui::text::{Line, Text};
use std::time::{Duration, Instant};

impl Ui {
    // Rows the screen alone draws, gone on a rebuild or a tidy: a string
    // splits at its newlines. Only a lone line folds: a block, a QR, is whole.
    pub(super) fn say(&self, view: &mut View, text: impl Into<Text<'static>>) {
        let Text { lines, style, .. } = text.into();
        view.surface.scrollback.append(
            lines
                .into_iter()
                .map(|line| Row::aside(line.patch_style(style)))
                .collect(),
        );
    }

    pub(super) fn say_notice(&self, view: &mut View, text: &str) {
        view.surface.scrollback.append(
            Row::report_lines(text, &self.paint)
                .into_iter()
                .map(Row::into_aside)
                .collect(),
        );
    }

    // A short answer nobody reads back, for the statusline row: no scrollback
    // entry, since what a press did *not* do isn't part of the transcript.
    pub(super) fn flash(&mut self, line: impl Into<String>) {
        self.flash = Some((line.into(), Instant::now()));
    }

    // Where a finished row goes: a reasoning line into the streaming block's
    // group, anything else straight into scrollback.
    pub(super) fn land(&mut self, view: &mut View, painted: Line<'static>, reasoning: bool) {
        let surface = &mut view.surface;
        // `start` made the group before any line could land.
        if reasoning
            && let Some(id) = surface.folds.streaming
            && let Some(row) = surface.folds.streaming_row(&mut surface.scrollback)
        {
            row.push_line(id, painted);
            return;
        }
        surface.scrollback.push(Row::notice(painted));
    }

    pub(super) fn close(&mut self, view: &mut View) {
        let reasoning = view.surface.stream.kind == StreamKind::Reasoning;
        if !view.surface.stream.text().is_empty() {
            let text = view.surface.stream.take();
            if reasoning {
                let painted = Row::reasoning_line(&text, &self.paint);
                self.land(view, painted, reasoning);
            } else {
                // Reasoning streamed since the last part: the part joins it,
                // when the rows above hold nothing else of this turn.
                let join = match view.surface.stream.interlude {
                    true if view.state.tools.is_empty() => view.surface.scrollback.answer_join(),
                    _ => None,
                };
                match join {
                    Some(at) => {
                        view.surface
                            .scrollback
                            .put(at, Row::answer(&text, &self.paint));
                    }
                    None => view
                        .surface
                        .scrollback
                        .extend(Row::answer(&text, &self.paint)),
                }
                view.surface.stream.interlude = false;
            }
        }
        if reasoning {
            // The block is over: it stops taking lines, and its group stays
            // where it is.
            view.surface
                .folds
                .close_block(&mut view.surface.scrollback, &self.paint);
        }
        view.surface.stream.kind = StreamKind::Answer;
    }

    pub(super) fn write(&mut self, view: &mut View, delta: &str, reasoning: bool) {
        let kind = if reasoning {
            StreamKind::Reasoning
        } else {
            StreamKind::Answer
        };
        if view.surface.stream.kind != kind {
            self.close(view);
            view.surface.stream.kind = kind;
            if reasoning {
                // `close` settled the previous block; this one joins the last
                // group or starts one.
                view.surface.folds.show_thinking = self.show_thinking;
                view.surface.stream.interlude = true;
                view.surface.folds.start(&mut view.surface.scrollback);
            }
        }

        view.surface.stream.push(delta);
        if reasoning {
            // A finished reasoning line belongs in the streaming block's
            // group as soon as it ends.
            while let Some(line) = view.surface.stream.take_line() {
                let painted = Row::reasoning_line(line.trim_end_matches('\n'), &self.paint);
                self.land(view, painted, reasoning);
            }
        }
    }

    #[cfg(test)]
    pub(super) fn on_event(&mut self, session: &mut Session, view: &mut View, event: Event) {
        session.note(&event);
        self.render_event(session, view, event);
    }

    pub(super) fn render_event(&mut self, session: &mut Session, view: &mut View, event: Event) {
        // Anything the model produces spends the chance to unsend: past this
        // the prompt has been answered, not merely sent. A prompt that joined
        // the run spends it too — one unsend would hand back that prompt and
        // leave the one before it sent, with nothing to answer it.
        if let Some(work) = &mut view.state.work {
            let spent = match &event {
                Event::TextDelta(_) | Event::ReasoningDelta(_) | Event::ToolQueued { .. } => true,
                Event::Committed { entries } => {
                    entries.iter().any(|e| matches!(e, LogEntry::Ask { .. }))
                }
                _ => false,
            };
            if spent && let Doing::Turn { committed } = &mut work.doing {
                *committed = true;
            }
            // A retry's own news is the statusline's; any other event means
            // the run is alive, so the wait clock starts over and the retry ends.
            if !matches!(event, Event::Retrying { .. }) {
                work.retry = None;
                work.quiet = Instant::now();
            }
        }
        // The core has recorded usage; these arms project the event into rows.
        match &event {
            Event::TextDelta(d) => self.write(view, d, false),
            Event::ReasoningDelta(d) => self.write(view, d, true),
            // Counted already, and none of them draws a row of its own.
            Event::Usage(_)
            | Event::TurnEnd { .. }
            | Event::TurnStart { .. }
            | Event::Context { .. } => {}
            // The run's figures are the statusline's: the transcript keeps none.
            Event::Done { .. } => self.close(view),
            // What the endpoint left out of the reply just streamed: filed under
            // it, since it is about that reply and stays true of it.
            Event::Warning(w) => {
                self.close(view);
                self.say_notice_kept(session, view, w);
            }
            // State, not rows: the usage line marks it, `/status` says why.
            Event::Refit(_) => {}
            Event::Compacted(_) if view.state.work.is_some() => {}
            // A `/compact` asked for: its report is the answer, filed as worded.
            Event::Compacted(r) => {
                self.close(view);
                let line = pi_core::core::meter::compaction_line(r);
                self.say_notice_kept(session, view, &line);
            }
            // A call's events are one line here: queued takes a place in the
            // group or live region, start sets its clock, end settles it,
            // each matched back by id.
            Event::ToolQueued { id, name, args } => {
                self.close(view);
                let cwd = view.surface.folds.keep_argument(id, args, session.root());
                view.state.tools.push(RunTool {
                    id: id.clone(),
                    name: name.clone(),
                    summary: crate::render::summarize(args),
                    cwd,
                    run: Run::Queued,
                    output: None,
                    open: false,
                });
            }
            Event::ToolStart { id, at } => {
                if let Some(t) = view.state.tools.iter_mut().find(|t| t.id == *id) {
                    t.run = Run::Running {
                        since: *at,
                        progress: None,
                        file: None,
                    };
                }
            }
            Event::ToolFile { id, path } => {
                if let Some(t) = view.state.tools.iter_mut().find(|t| t.id == *id)
                    && let Run::Running { file, .. } = &mut t.run
                {
                    *file = Some(path.clone());
                }
            }
            Event::ToolProgress { id, text } => {
                if let Some(t) = view.state.tools.iter_mut().find(|t| t.id == *id)
                    && let Run::Running { progress, .. } = &mut t.run
                {
                    *progress = Some(text.clone());
                }
            }
            Event::ToolPrinted { id, text } => {
                if let Some(t) = view.state.tools.iter_mut().find(|t| t.id == *id)
                    && matches!(t.run, Run::Running { .. })
                {
                    t.output = Some(text.clone());
                }
            }
            Event::ToolEnd {
                id,
                name,
                outcome,
                screen,
                took,
            } => {
                self.close(view);
                // Parked until the entry commits; adoption checks it against
                // what the entry derives to.
                let argument = view.surface.folds.peek_argument(id);
                if let Some(t) = view.state.tools.iter_mut().find(|t| t.id == *id) {
                    let call = Call::new(*outcome, name, screen, argument, None)
                        .in_cwd(t.cwd.clone())
                        .timed(Some(*took));
                    let file = match &mut t.run {
                        Run::Running { file, .. } if call.landed_well() => file.take(),
                        _ => None,
                    };
                    t.run = Run::Landed(call.on_file(file));
                    t.output = None;
                    t.open = false;
                }
            }
            // New entries settle pending live-region lines into scrollback.
            Event::Committed { entries } => {
                self.close(view);
                self.adopt(view, entries);
            }
            // Transport news, not part of the answer: wait goes on the
            // status line, the reason in its own row for full reading.
            Event::Retrying {
                attempt,
                delay_ms,
                reason,
            } => {
                self.close(view);
                if let Some(work) = &mut view.state.work {
                    work.retry = Some(Retry {
                        attempt: *attempt,
                        wait: Duration::from_millis(*delay_ms),
                        since: Instant::now(),
                    });
                }
                self.say_notice(view, reason);
            }
            _ => {
                self.close(view);
                if let Some(said) = render::describe(&event, &self.paint, self.screen.width()) {
                    view.surface
                        .scrollback
                        .extend(said.into_iter().map(Row::notice));
                }
            }
        }
    }

    // The submitted line onto the screen: the row its answer lands under.
    pub(super) fn submit(&mut self, view: &mut View, line: &str) {
        self.submit_rows(view, Row::prompt(line, agent::session::now(), &self.paint));
    }

    pub(super) fn submit_relayed(&mut self, view: &mut View, label: &str, line: &str) {
        let row = Row::relayed(label, line, agent::session::now(), &self.paint);
        self.submit_rows(view, [row]);
    }

    fn submit_rows(&self, view: &mut View, rows: impl IntoIterator<Item = Row>) {
        if std::mem::take(&mut view.surface.opened) {
            view.surface.scrollback[0] = Row::lines(Vec::new());
        }
        view.surface.scrollback.extend(rows);
    }

    // Filed here so the next adopt does not draw the same entry twice.
    pub(super) fn say_notice_kept(&self, session: &mut Session, view: &mut View, text: &str) {
        let kept = session.push_notice(text);
        self.draw_kept(view, Row::report_lines(text, &self.paint), kept);
    }

    // A note is a fact filed for the model; the transcript draws no row for it.
    pub(super) fn say_note(&self, session: &mut Session, view: &mut View, line: &str) {
        let kept = session.push_note(line);
        self.draw_kept(view, Vec::new(), kept);
    }

    // A tool the person ran: the answer on screen and kept for a rebuild, the
    // note for the model.
    pub(super) fn say_ran(&self, session: &mut Session, view: &mut View, shown: &str, note: &str) {
        let rows = Row::notice_lines(shown, &self.paint);
        let _ = session.push_plain(shown);
        let kept = session.push_note(note);
        self.draw_kept(view, rows, kept);
    }

    fn draw_kept(&self, view: &mut View, rows: Vec<Row>, kept: Option<agent::session::EntryId>) {
        view.surface.scrollback.append(rows);
        if let Some(id) = kept {
            view.surface.tail = Some(id);
        }
    }

    // A run that ended without answering a call leaves its row dangling
    // (the call's own end event is never sent), so file the start line.
    pub(super) fn abandon_tools(&mut self, view: &mut View) {
        for t in std::mem::take(&mut view.state.tools) {
            view.surface.folds.take_argument(&t.id);
            let row = match t.run {
                Run::Landed(call) => Row::call(call),
                Run::Queued | Run::Running { .. } => {
                    Row::tool_start(&t.name, &t.summary, &self.paint)
                }
            };
            view.surface.scrollback.push(row);
        }
    }

    // Projects freshly committed entries into scrollback and checks that the
    // settled tool rows match the pending live-region lines they replace.
    pub(super) fn adopt(&self, view: &mut View, entries: &[LogEntry]) {
        view.surface.folds.show_thinking = self.show_thinking;
        for entry in entries {
            if view.surface.tail.is_some_and(|tail| entry.id() <= tail) {
                continue;
            }
            if let LogEntry::Tool { result, .. } = entry {
                let call = call_of(&mut view.surface.folds, entry);
                if let Some(call) = call {
                    self.check_pending(view, &result.call, &call);
                    push_tool_row(&mut view.surface.scrollback, &mut view.surface.folds, call);
                }
            } else if let Some(name) = attached_skill(entry) {
                view.surface
                    .scrollback
                    .push_attached_skill(name, entry.id(), &self.paint);
            } else if let Some(rows) = entry_rows(entry, &self.paint) {
                if matches!(entry, LogEntry::Ask { .. }) {
                    self.submit_rows(view, rows);
                } else {
                    view.surface.scrollback.append(rows);
                }
            }
            view.surface.tail = Some(entry.id());
        }
    }

    // Retires the row `ToolEnd` parked, checked against what the entry
    // derives to; disagreement is drift, caught only in debug builds.
    fn check_pending(&self, view: &mut View, call: &str, derived: &Call) {
        let Some(at) = view.state.tools.iter().position(|t| t.id == call) else {
            return;
        };
        let Run::Landed(parked) = view.state.tools.remove(at).run else {
            return;
        };
        // Uncut, so a width the two are read at cannot tell them apart.
        let parked = parked.head(false, &self.paint, usize::MAX).0;
        let derived = derived.head(false, &self.paint, usize::MAX).0;
        debug_assert_eq!(parked, derived, "a call's two lines disagreed");
    }

    // Rebuilds from the transcript, discarding the old drawing — a rewind
    // changes the conversation, not just adds a note to the old one.
    pub(super) fn rebuild(
        &mut self,
        view: &mut View,
        session: &agent::session::Session,
        root: &std::path::Path,
    ) {
        view.surface = Surface::from(session, &self.paint, self.show_thinking, root);
        // The old conversation's opening and ending are not this one's.
        view.state.first_ask = None;
        view.state.outcome = None;
        view.drawn = true;
        self.rows_moved();
    }

    // The asides gone from the screen, the line left as typed.
    pub(super) fn tidy(&mut self, view: &mut View) {
        if view.surface.scrollback.tidy() {
            view.surface.scroll = super::view::Scroll::newest();
            self.rows_moved();
        }
    }

    // What holds a row by its index lets go: the rows are new ones now.
    fn rows_moved(&mut self) {
        // A page held to a transcript row.
        if let Some(read) = &mut self.read
            && read
                .scroll
                .top
                .is_some_and(|a| !matches!(a.spot, Spot::Text(_)))
        {
            read.scroll.top = None;
        }
        // And a search on them, which holds them too.
        if self.read.is_none() {
            self.search = None;
        }
    }
}
