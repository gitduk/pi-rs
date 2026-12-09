//! Unified group-chat projection: merges public team entries from `Core::team`
//! into one chronological scrollback and builds compact per-member live rows
//! across every concurrently running session.

use ratatui::text::Line;

use super::row::{Row, StepMark};
use super::view::{StreamKind, View, Views, front_view};
use super::{THINKING, Ui, session_name};
use crate::render::Paint;
use pi_core::core::Core;
use pi_core::core::session::Session;
use pi_core::core::team::{TeamEntry, TeamKind, TeamSender};
use pi_store::icons;

#[derive(Default)]
pub(super) struct TeamView {
    pub(super) view: View,
    pub(super) active: bool,
    pub(super) live: Vec<Line<'static>>,
    synced_seq: u64,
    synced_first: u64,
    painted: u64,
    generation: u64,
}

impl TeamView {
    pub(super) fn sync(&mut self, core: &Core, views: &Views, ui: &Ui, width: usize) {
        self.active = !ui.zoomed && (core.sessions.len() > 1 || core.team.has_team_activity());
        self.view.surface.unspaced = self.active;
        if !self.active {
            self.live.clear();
            return;
        }
        if self.painted != ui.painted || self.generation != core.team.generation() {
            self.view.surface.scrollback = Default::default();
            self.synced_seq = 0;
            self.painted = ui.painted;
            self.generation = core.team.generation();
        }
        let entries = core.team.entries();
        let first = entries.first().map_or(0, |entry| entry.seq);
        if self.synced_first != 0 && first > self.synced_first {
            // History rotated past cap: rebuild cleanly from what remains.
            self.view.surface.scrollback = Default::default();
            self.synced_seq = 0;
        }
        self.synced_first = first;
        for entry in entries {
            if entry.seq <= self.synced_seq {
                continue;
            }
            let blank = !self.view.surface.scrollback.is_empty();
            // A person reading back through the feed keeps the row they are
            // on; only a feed already at its newest follows what lands.
            let following = self.view.surface.scroll.newest_rows();
            append_entry(&mut self.view, entry, &ui.paint, blank);
            self.synced_seq = entry.seq;
            if following {
                self.view.surface.follow();
            }
        }
        self.live = build_live_dock(core, views, ui, width);
    }

    /// Start the group view over from the feed: a rewind or a swap left the
    /// rows it drew stale.
    pub(super) fn reset(&mut self) {
        self.view.surface.scrollback = Default::default();
        self.synced_seq = 0;
        self.synced_first = 0;
        self.view.surface.follow();
    }

    // The screen the keys and draws act on: the team feed, or the front session's own.
    pub(super) fn shown<'a>(&'a mut self, views: &'a mut Views, session: &Session) -> &'a mut View {
        if self.active {
            &mut self.view
        } else {
            front_view(views, session)
        }
    }
}

fn append_entry(view: &mut View, entry: &TeamEntry, paint: &Paint, blank_before: bool) {
    // A system note belongs to the member it names, so it never reads as part
    // of the person's speech above it: it stands clear of an echoed prompt.
    let after_prompt = matches!(
        view.surface.scrollback.last().map(Row::section),
        Some(super::spacing::Section::Prompt | super::spacing::Section::PromptContinuation)
    );
    if blank_before && (!matches!(entry.kind, TeamKind::System) || after_prompt) {
        view.surface.scrollback.push(Row::notice(Line::default()));
    }
    match (&entry.sender, &entry.kind) {
        (_, TeamKind::System) => {
            let line = paint.span(&paint.theme.muted, format!("· {}", entry.text));
            view.surface.scrollback.push(Row::notice(line));
        }
        (TeamSender::User, _) => {
            if let Some(target) = &entry.target {
                let header = Line::from(vec![
                    paint.span(&paint.theme.prompt.color, "You"),
                    paint.span(&paint.theme.muted, " → "),
                    paint.span(&paint.theme.emphasis, target.clone()),
                ]);
                view.surface.scrollback.push(Row::notice(header));
            }
            view.surface
                .scrollback
                .extend(Row::prompt(&entry.text, entry.at, paint));
        }
        (TeamSender::Member { .. }, TeamKind::Ask) => {
            let mut spans = vec![paint.span(&paint.theme.heading, entry.sender.label())];
            spans.push(paint.span(&paint.theme.emphasis, " asks the person"));
            view.surface.scrollback.push(Row::notice(Line::from(spans)));
            view.surface
                .scrollback
                .extend(Row::answer(&entry.text, paint));
        }
        (TeamSender::Member { .. }, TeamKind::Handoff { .. }) => {
            let mut spans = vec![paint.span(&paint.theme.heading, entry.sender.label())];
            if let Some(target) = &entry.target {
                spans.push(paint.span(&paint.theme.muted, " ↪ "));
                spans.push(paint.span(&paint.theme.emphasis, target.clone()));
            }
            view.surface.scrollback.push(Row::notice(Line::from(spans)));
            view.surface
                .scrollback
                .extend(Row::answer(&entry.text, paint));
        }
        (TeamSender::Member { .. }, _) => {
            let mut spans = vec![paint.span(&paint.theme.heading, entry.sender.label())];
            if let Some(summary) = &entry.tools_summary {
                spans.push(paint.span(&paint.theme.muted, format!("{}{summary}", icons::PART_SEP)));
            }
            view.surface.scrollback.push(Row::notice(Line::from(spans)));
            view.surface
                .scrollback
                .extend(Row::answer(&entry.text, paint));
        }
        (TeamSender::System, _) => {
            view.surface.scrollback.push(Row::notice(
                paint.span(&paint.theme.muted, entry.text.clone()),
            ));
        }
    }
}

fn build_live_dock(core: &Core, views: &Views, ui: &Ui, width: usize) -> Vec<Line<'static>> {
    let spin = StepMark::Out(ui.spinner).glyph();
    let main_repo = pi_core::core::worktree::main_root(core.session().root());
    let mut rows = Vec::new();
    for session in core.sessions.all() {
        let view = views.get(&session.token());
        let running = session.is_running() || view.is_some_and(|v| v.state.work.is_some());
        let queued = session.queue().lock().len();
        if !running && queued == 0 {
            continue;
        }
        let who = session_badge(session, &main_repo);
        let status = session_live_status(view, queued);
        let spans = vec![
            ui.paint
                .span(&ui.paint.theme.prompt.color, format!("{spin} ")),
            ui.paint.span(&ui.paint.theme.emphasis, who),
            ui.paint.span(&ui.paint.theme.muted, "  "),
            ui.paint.span(&ui.paint.theme.muted, status),
        ];
        rows.push(super::screen::clip_line(&Line::from(spans), width.max(1)));
    }
    if !rows.is_empty() {
        rows.insert(0, Line::default());
    }
    rows
}

fn session_badge(session: &Session, main_repo: &std::path::Path) -> String {
    let base = match session.role() {
        Some(role) => format!("@{role}"),
        None => "pi".to_string(),
    };
    if session.root() == main_repo {
        return base;
    }
    let wt = session_name(session);
    let wt = if wt.is_empty() { "wt" } else { wt.as_str() };
    format!("{base} [{wt}]")
}

fn session_live_status(view: Option<&View>, queued: usize) -> String {
    let Some(view) = view else {
        return if queued > 0 {
            format!("queued ({queued})")
        } else {
            "starting…".to_string()
        };
    };
    let elapsed = view
        .state
        .work
        .as_ref()
        .map(|w| llm::figures::elapsed(w.since.elapsed()))
        .unwrap_or_default();
    let activity = if view.surface.stream.kind == StreamKind::Reasoning {
        THINKING.to_string()
    } else if !view.surface.stream.text().trim().is_empty() {
        "saying…".to_string()
    } else if let Some(work) = &view.state.work {
        if work.stopping {
            "stopping…".to_string()
        } else if let Some(retry) = work.waiting_retry() {
            format!("retry #{}…", retry.attempt)
        } else if super::call::running(&view.state.tools) {
            "working…".to_string()
        } else {
            THINKING.to_string()
        }
    } else {
        "idle".to_string()
    };
    let mut parts = vec![activity];
    if !elapsed.is_empty() {
        parts.push(elapsed);
    }
    if queued > 0 {
        parts.push(format!("{queued} queued"));
    }
    parts.join(icons::PART_SEP)
}
