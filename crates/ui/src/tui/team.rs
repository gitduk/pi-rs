//! Unified group-chat projection: merges public team entries from `Core::team`
//! into one chronological scrollback and builds compact per-member live rows
//! across every concurrently running session.

use std::collections::VecDeque;
use std::path::Path;
use std::sync::Arc;

use ratatui::style::Style;
use ratatui::text::{Line, Span};

use super::row::{Row, StepMark};
use super::scrollback::Scrollback;
use super::view::{StreamKind, View, Views, front_view};
use super::{THINKING, Ui, session_name};
use crate::render::{Paint, Prefix};
use pi_core::core::Core;
use pi_core::core::session::Session;
use pi_core::core::team::{TeamEntry, TeamKind, TeamMember, TeamSender};
use pi_store::icons;

#[derive(Default)]
pub(super) struct TeamView {
    view: View,
    // `(seq, has_leading_sep, rows_added)` for each synced entry.
    entry_rows: VecDeque<(u64, bool, usize)>,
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
        ui.team_live.clear();
        ui.team_live_sessions.clear();
        if !self.active() {
            return;
        }
        self.view.queued = core.session().queue().clone();
        let entries = core.team.entries();
        if self.view.painted != ui.painted || self.generation != core.team.generation() {
            self.clear();
            self.view.painted = ui.painted;
            self.generation = core.team.generation();
        } else if let Some(first) = entries.first() {
            self.trim_before(first.seq, ui);
        } else if !self.entry_rows.is_empty() {
            self.clear();
        }
        // Within a generation, the feed only appends and evicts from the front.
        // After trimming, each cached entry matches one entry in the prefix.
        let rows = &mut self.view.surface.scrollback;
        for entry in &entries[self.entry_rows.len()..] {
            let before = rows.len();
            let has_sep = append_entry(rows, entry, core.team.members(), &ui.paint);
            self.entry_rows
                .push_back((entry.seq, has_sep, rows.len() - before));
        }
        build_live_dock(core, views, ui);
    }

    fn trim_before(&mut self, first: u64, ui: &mut Ui) {
        let mut drop_rows = 0;
        while let Some(&(seq, _, rows)) = self.entry_rows.front()
            && seq < first
        {
            drop_rows += rows;
            self.entry_rows.pop_front();
        }
        if drop_rows == 0 {
            return;
        }
        // The new first entry loses the separator it shared with its predecessor.
        if let Some((_, has_sep, rows)) = self.entry_rows.front_mut()
            && std::mem::take(has_sep)
        {
            drop_rows += 1;
            *rows -= 1;
        }
        let surface = &mut self.view.surface;
        surface.retire_live_rows(ui.spinner);
        surface.scrollback.drain_front(drop_rows);
        if let Some(anchor) = &mut surface.scroll.top
            && let super::search::Spot::Row(idx, _) = &mut anchor.spot
        {
            if *idx < drop_rows {
                surface.scroll.top = None;
            } else {
                *idx -= drop_rows;
            }
        }
        ui.hovered_scrollback = None;
        ui.rows_moved();
        ui.selection = None;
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

fn append_entry(
    rows: &mut Scrollback,
    entry: &TeamEntry,
    members: &[TeamMember],
    paint: &Paint,
) -> bool {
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
                let mut header = Line::from(vec![
                    paint.span(&paint.theme.prompt.color, "You"),
                    paint.span(&paint.theme.muted, " to "),
                ]);
                for (i, label) in target.split(", ").enumerate() {
                    if i > 0 {
                        header.push_span(paint.span(&paint.theme.muted, ", "));
                    }
                    header.push_span(paint.role_span(&paint.theme.emphasis, label));
                }
                rows.push(Row::notice(header));
            }
            rows.extend(Row::prompt(&entry.text, entry.at, paint));
        }
        (TeamSender::Member { session, .. }, kind) => {
            let workspace = members
                .iter()
                .find(|member| &member.session == session)
                .map(|member| Arc::<Path>::from(member.workspace.as_path()));
            let speaker = paint.role_span(&paint.theme.heading, entry.sender.label());
            let accent = Style {
                fg: speaker.style.fg,
                ..Style::new()
            };
            let faded = paint.faded_style(accent, 50);
            let margin = |first| {
                Arc::new(Prefix {
                    first: Span::styled("│ ", first).into(),
                    rest: Span::styled("│ ", faded).into(),
                    rule: false,
                })
            };
            let mut spans = vec![speaker];
            if *kind == TeamKind::Ask {
                spans.push(paint.span(&paint.theme.emphasis, " asks the person"));
            } else if let Some(summary) = &entry.tools_summary {
                spans.push(paint.span(&paint.theme.muted, format!("{}{summary}", icons::PART_SEP)));
            }
            rows.push(
                Row::speaker(Line::from(spans)).with_member(margin(accent), workspace.clone()),
            );
            let body = margin(faded);
            rows.extend(
                Row::answer(&entry.text, paint)
                    .into_iter()
                    .map(|row| row.with_member(body.clone(), workspace.clone())),
            );
        }
        (TeamSender::System, _) => {
            rows.push(Row::notice(
                paint.span(&paint.theme.muted, entry.text.clone()),
            ));
        }
    }
    has_sep
}

fn build_live_dock(core: &Core, views: &Views, ui: &mut Ui) {
    let spin = StepMark::Out(ui.spinner).glyph();
    let rows = &mut ui.team_live;
    let targets = &mut ui.team_live_sessions;
    for (session_idx, session) in core.sessions.iter().enumerate() {
        if !core.team.contains(session.id()) {
            continue;
        }
        let token = session.token();
        let view = views.get(&token);
        let running = session.is_running() || view.is_some_and(|v| v.state.work.is_some());
        let queued = session.queue().lock().len();
        if !running && queued == 0 {
            continue;
        }
        let who = session
            .role()
            .map_or_else(|| session.id().to_owned(), |role| format!("@{role}"));
        let status = session_live_status(view, running, queued);
        let mark = if running {
            ui.paint
                .span(&ui.paint.theme.prompt.color, format!("{spin} "))
        } else {
            ui.paint.span(&ui.paint.theme.muted, "· ")
        };
        let mut spans = vec![mark, ui.paint.role_span(&ui.paint.theme.emphasis, who)];
        if session.root() != core.team_root {
            let wt = session_name(session);
            let wt = if wt.is_empty() { "wt" } else { wt.as_str() };
            spans.push(ui.paint.span(&ui.paint.theme.muted, format!(" [{wt}]")));
        }
        spans.push(ui.paint.span(&ui.paint.theme.muted, format!("  {status}")));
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
}

fn session_live_status(view: Option<&View>, running: bool, queued: usize) -> String {
    if !running {
        return format!("{queued} queued");
    }
    let mut status = view.map_or_else(|| "starting…".to_string(), session_activity);
    if let Some(work) = view.and_then(|v| v.state.work.as_ref()) {
        status.push_str(icons::PART_SEP);
        status.push_str(&llm::figures::elapsed(work.since.elapsed()));
    }
    if queued > 0 {
        use std::fmt::Write;
        let _ = write!(status, "{}{queued} queued", icons::PART_SEP);
    }
    status
}

fn session_activity(view: &View) -> String {
    if view.surface.stream.kind == StreamKind::Reasoning {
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
    }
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
