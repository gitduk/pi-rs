//! Unified group-chat projection: merges public team entries from `Core::team`
//! into one chronological scrollback and builds compact per-member live rows
//! across every concurrently running session.

use std::collections::VecDeque;

use ratatui::text::Line;

use super::row::{Row, StepMark};
use super::scrollback::Scrollback;
use super::view::{StreamKind, View, Views, front_view};
use super::{THINKING, Ui, session_name};
use crate::render::Paint;
use pi_core::core::Core;
use pi_core::core::session::Session;
use pi_core::core::team::{TeamEntry, TeamKind, TeamSender};
use pi_store::icons;

#[derive(Default)]
pub(super) struct TeamView {
    view: View,
    // `(seq, has_leading_sep, rows_added)` for each synced entry.
    entry_rows: VecDeque<(u64, bool, usize)>,
    last_seq: u64,
    generation: u64,
}

impl TeamView {
    pub(super) fn active(&self) -> bool {
        self.view.surface.team_feed
    }

    pub(super) fn sync(&mut self, core: &Core, views: &Views, ui: &mut Ui) {
        let unsaved = core.team.unsaved();
        if unsaved != ui.team_unsaved {
            if let Some(why) = &unsaved {
                ui.flash(format!("not saved: {why}"));
            }
            ui.team_unsaved = unsaved;
        }

        self.view.surface.team_feed = !ui.zoomed && core.team_active();
        if !self.active() {
            ui.team_live.clear();
            ui.team_live_sessions.clear();
            return;
        }
        self.view.queued = core.session().queue().clone();
        // Rebuild whole only on theme change or generation change (reset/recall).
        // When `TEAM_HISTORY_CAP` evicts old entries from the front, drop only
        // their rows so the rest of the scrollback stays laid out.
        let entries = core.team.entries();
        if self.view.painted != ui.painted || self.generation != core.team.generation() {
            self.clear();
            self.view.painted = ui.painted;
            self.generation = core.team.generation();
        } else if let Some(first) = entries.first().map(|entry| entry.seq) {
            let mut drop_rows = 0usize;
            while self
                .entry_rows
                .front()
                .is_some_and(|(seq, _, _)| *seq < first)
            {
                drop_rows += self.entry_rows.pop_front().map_or(0, |(_, _, rows)| rows);
            }
            if drop_rows > 0 {
                if let Some((_, has_sep, rows)) = self.entry_rows.front_mut()
                    && *has_sep
                {
                    drop_rows += 1;
                    *has_sep = false;
                    *rows = rows.saturating_sub(1);
                }
                self.view.surface.retire_live_rows(ui.spinner);
                ui.hovered_scrollback = None;
                self.view.surface.scrollback.drain_front(drop_rows);
                if let Some(anchor) = &mut self.view.surface.scroll.top
                    && let super::search::Spot::Row(idx, _) = &mut anchor.spot
                {
                    if *idx < drop_rows {
                        self.view.surface.scroll.top = None;
                    } else {
                        *idx -= drop_rows;
                    }
                }
                ui.rows_moved();
                ui.selection = None;
            }
        } else if !self.entry_rows.is_empty() {
            self.clear();
        }
        let start = entries.partition_point(|entry| entry.seq <= self.last_seq);
        for entry in &entries[start..] {
            let before = self.view.surface.scrollback.len();
            let has_sep = append_entry(&mut self.view.surface.scrollback, entry, &ui.paint);
            let added = self.view.surface.scrollback.len().saturating_sub(before);
            self.entry_rows.push_back((entry.seq, has_sep, added));
            self.last_seq = entry.seq;
        }
        let (lines, sessions) = build_live_dock(core, views, ui);
        ui.team_live = lines;
        ui.team_live_sessions = sessions;
    }

    /// Start the group view over from the feed: a rewind or a swap left the
    /// rows it drew stale.
    pub(super) fn reset(&mut self) {
        self.clear();
        self.view.surface.follow();
    }

    fn clear(&mut self) {
        self.view.surface.scrollback = Default::default();
        self.view.surface.prev_live_rows = Default::default();
        self.entry_rows.clear();
        self.last_seq = 0;
    }

    // The screen the keys and draws act on: the team feed, or the front session's own.
    pub(super) fn shown<'a>(&'a mut self, views: &'a mut Views, session: &Session) -> &'a mut View {
        if self.active() {
            &mut self.view
        } else {
            front_view(views, session)
        }
    }
}

fn append_entry(rows: &mut Scrollback, entry: &TeamEntry, paint: &Paint) -> bool {
    // A system note belongs to the member it names, so it never reads as part
    // of the person's speech above it: it stands clear of an echoed prompt.
    let after_prompt = matches!(
        rows.last().map(Row::section),
        Some(super::spacing::Section::Prompt | super::spacing::Section::PromptContinuation)
    );
    let has_sep = !rows.is_empty() && (!matches!(entry.kind, TeamKind::System) || after_prompt);
    if has_sep {
        rows.push(Row::notice(Line::default()));
    }
    match (&entry.sender, &entry.kind) {
        (_, TeamKind::System) => {
            let line = paint.span(&paint.theme.muted, format!("· {}", entry.text));
            rows.push(Row::notice(line));
        }
        (TeamSender::User, _) => {
            if let Some(target) = &entry.target {
                let header = Line::from(vec![
                    paint.span(&paint.theme.prompt.color, "You"),
                    paint.span(&paint.theme.muted, " → "),
                    paint.span(&paint.theme.emphasis, target.clone()),
                ]);
                rows.push(Row::notice(header));
            }
            rows.extend(Row::prompt(&entry.text, entry.at, paint));
        }
        (TeamSender::Member { .. }, kind) => {
            let mut spans = vec![paint.span(&paint.theme.heading, entry.sender.label())];
            if *kind == TeamKind::Ask {
                spans.push(paint.span(&paint.theme.emphasis, " asks the person"));
            } else if let Some(summary) = &entry.tools_summary {
                spans.push(paint.span(&paint.theme.muted, format!("{}{summary}", icons::PART_SEP)));
            }
            rows.push(Row::notice(Line::from(spans)));
            rows.extend(Row::answer(&entry.text, paint));
        }
        (TeamSender::System, _) => {
            rows.push(Row::notice(
                paint.span(&paint.theme.muted, entry.text.clone()),
            ));
        }
    }
    has_sep
}

fn build_live_dock(
    core: &Core,
    views: &Views,
    ui: &Ui,
) -> (Vec<Line<'static>>, Vec<Option<usize>>) {
    let spin = StepMark::Out(ui.spinner).glyph();
    let primary = (!core.team.members().is_empty()).then(|| core.default_recipient());
    let mut rows = Vec::new();
    let mut targets = Vec::new();
    for (session_idx, session) in core.sessions.iter().enumerate() {
        if Some(session_idx) != primary && !core.team.contains(session.id()) {
            continue;
        }
        let token = session.token();
        let view = views.get(&token);
        let running = session.is_running() || view.is_some_and(|v| v.state.work.is_some());
        let queued = session.queue().lock().len();
        if !running && queued == 0 {
            continue;
        }
        let who = session_badge(session, &core.team_root);
        let status = session_live_status(view, running, queued);
        let mark = if running {
            ui.paint
                .span(&ui.paint.theme.prompt.color, format!("{spin} "))
        } else {
            ui.paint.span(&ui.paint.theme.muted, "· ")
        };
        let spans = vec![
            mark,
            ui.paint.span(&ui.paint.theme.emphasis, who),
            ui.paint.span(&ui.paint.theme.muted, "  "),
            ui.paint.span(&ui.paint.theme.muted, status),
        ];
        if rows.is_empty() {
            rows.push(Line::default());
            targets.push(None);
        }
        rows.push(super::screen::clip_line(
            &Line::from(spans),
            ui.screen.width(),
        ));
        targets.push(Some(session_idx));
    }
    (rows, targets)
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

fn session_live_status(view: Option<&View>, running: bool, queued: usize) -> String {
    if !running {
        return format!("{queued} queued");
    }
    let Some(view) = view else {
        return if queued > 0 {
            format!("starting…{}{queued} queued", icons::PART_SEP)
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
        } else if let Some(tool) = view
            .state
            .tools
            .iter()
            .rev()
            .find(|t| !matches!(t.run, super::call::Run::Landed(_)))
        {
            format!("{}…", tool.name)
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::call::{Run, RunTool};
    use crate::tui::view::{Doing, Work};
    use std::time::Instant;

    #[test]
    fn session_live_status_distinguishes_queued_starting_and_active_tool() {
        assert_eq!(session_live_status(None, false, 2), "2 queued");
        assert!(session_live_status(None, true, 1).contains("starting…"));
        assert!(session_live_status(None, true, 1).contains("1 queued"));

        let mut view = View::default();
        view.state.work = Some(Work::new(Doing::Turn { committed: true }));
        view.state.tools.push(RunTool {
            id: "t1".into(),
            name: "bash".into(),
            summary: String::new(),
            cwd: None,
            run: Run::Running {
                since: Instant::now(),
                progress: None,
                file: None,
            },
            output: None,
            open: false,
        });
        assert!(session_live_status(Some(&view), true, 0).starts_with("bash…"));
    }
}
