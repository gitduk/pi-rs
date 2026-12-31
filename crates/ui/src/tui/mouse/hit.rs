//! Read-only hit testing against the last drawn frame.
//!
//! Menu occlusion is checked first, then the containing region, then the
//! control or text row inside it. Text expansion and path parsing run only
//! after the interactive region has been resolved.

use std::ops::Range;
use std::path::Path;

use pi_store::statusline::Place as StatuslinePlace;
use ratatui::layout::Position;

use super::Target;
use crate::tui::Ui;
use crate::tui::call::CommandRow;
use crate::tui::layout::row_in;
use crate::tui::open::{self, FileLoc, FileTarget, Missing};
use crate::tui::screen;
use crate::tui::view::View;
use crate::tui::{Deed, statusline};

/// The interactive object under a screen cell in the last drawn frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::tui) enum Hit {
    /// Covered by the menu overlay, or outside any interactive region.
    None,
    /// The scroll hint row jumping back to the bottom.
    Jump,
    /// A flash note in a statusline strip; `more` is true on its page action.
    Flash { more: bool },
    /// The statusline session strip, optionally over a specific session tab.
    Session { index: Option<usize> },
    /// The statusline `jobs` badge.
    Jobs,
    /// A row in the background command drawer.
    Command {
        /// Only actionable rows highlight on hover.
        action: Option<CommandRow>,
        opens_page: bool,
    },
    /// A row in the team live dock backing an open session.
    TeamLive { session: usize },
    /// A line inside the reading page.
    PageText { row: usize, col: usize, line: usize },
    /// The reading page's rule or the dimmed transcript behind it.
    PageBackground,
    /// A row inside normal history (or search over history).
    History {
        row: usize,
        col: usize,
        target: Target,
    },
    /// Non-interactive space inside a statusline strip.
    Statusline,
}

impl Hit {
    /// The scrollback row and logical line this hit points at, however drawn.
    pub(super) fn spot(self) -> Option<(usize, usize)> {
        match self {
            Self::History {
                target: Target::Scrollback(idx, line) | Target::Separator(idx, line),
                ..
            } => Some((idx, line)),
            _ => None,
        }
    }
}

enum OpenHit<'a> {
    File(&'a Path, FileLoc),
    Link(std::sync::Arc<str>),
    Token(String),
}

pub(in crate::tui) struct OpenMatch<'a> {
    hit: OpenHit<'a>,
    source: Option<&'a crate::tui::row::Row>,
    pub(in crate::tui) fragments: Vec<(usize, Range<usize>)>,
}

impl OpenMatch<'_> {
    fn missing(&self) -> Missing {
        match &self.hit {
            OpenHit::Token(raw) if !open::looks_like_path(raw) => Missing::Ignore,
            _ => Missing::Report,
        }
    }

    pub(in crate::tui) fn underline(&self) -> bool {
        self.missing() == Missing::Report
    }

    pub(in crate::tui) fn deed(self, root: &Path) -> Result<Deed, String> {
        let missing = self.missing();
        let raw: &str = match &self.hit {
            OpenHit::File(path, loc) => {
                return Ok(Deed::Open {
                    target: open::Target::File(FileTarget {
                        path: path.to_path_buf(),
                        loc: *loc,
                    }),
                    missing,
                });
            }
            OpenHit::Link(raw) => raw,
            OpenHit::Token(raw) => raw,
        };
        let root = self.source.map_or(Some(root), |row| row.link_root(root));
        let Some(target) = open::resolve_link(raw, root) else {
            return if missing == Missing::Report {
                Err(format!("could not open link: {raw}"))
            } else {
                Ok(Deed::Nothing)
            };
        };
        Ok(Deed::Open { target, missing })
    }
}

impl Ui {
    /// Classify the interactive object under `pos` in the last drawn frame.
    pub(in crate::tui) fn hit_test(&self, pos: Position) -> Hit {
        if self.regions.overlay().contains(pos) {
            // `frame.rs` draws the flash and its action after the overlay, so
            // a flash on a covered top statusline remains topmost.
            return self
                .flash_raw_at(pos)
                .map_or(Hit::None, |more| Hit::Flash { more });
        }
        // Check `gap` before `history` because a scrolled reading page places
        // its bottom jump hint over the last row of `history`.
        if self.below > 0 && self.regions.gap.contains(pos) {
            return Hit::Jump;
        }
        if self.regions.statusline_top.contains(pos) || self.regions.statusline.contains(pos) {
            return self.statusline_hit(pos);
        }
        if self.regions.executions.contains(pos) {
            return self.command_hit(pos);
        }
        if self.regions.history.contains(pos) {
            return self.history_hit(pos);
        }
        Hit::None
    }

    pub(in crate::tui) fn pointer_hit(&self) -> Hit {
        self.pointer.map_or(Hit::None, |(col, row)| {
            self.hit_test(Position::new(col, row))
        })
    }

    fn statusline_hit(&self, pos: Position) -> Hit {
        let flash = self.flash_raw_at(pos);
        if flash == Some(true) {
            return Hit::Flash { more: true };
        }
        if let Some((hit, col)) = self.session_hit_raw_at(pos) {
            let index = hit
                .sessions
                .iter()
                .find_map(|(session, cols)| cols.contains(&col).then_some(*session));
            return Hit::Session { index };
        }
        if self.jobs_raw_at(pos) {
            return Hit::Jobs;
        }
        if flash == Some(false) {
            return Hit::Flash { more: false };
        }
        Hit::Statusline
    }

    fn command_hit(&self, pos: Position) -> Hit {
        let at = usize::from(pos.y - self.regions.executions.y);
        let Some(&row) = self.command_rows.get(at) else {
            return Hit::None;
        };
        let action = match row {
            CommandRow::Earlier(_) => Some(row),
            CommandRow::BackgroundCommand { id, .. } if self.command_toggles(id) => Some(row),
            _ => None,
        };
        Hit::Command {
            action,
            opens_page: action.is_some() && !self.reading() && self.page_hit_at(pos),
        }
    }

    fn history_hit(&self, pos: Position) -> Hit {
        let history = self.regions.history;
        let row = usize::from(pos.y - history.y);
        let col = usize::from(pos.x - history.x);
        let Some(&target) = self.row_targets.get(row) else {
            return Hit::None;
        };
        // Reading page and search are distinct: only a reading page puts a
        // dimmed background behind its text.
        if self.read.is_some() {
            return match target {
                Target::Text(line) => Hit::PageText { row, col, line },
                _ => Hit::PageBackground,
            };
        }
        if !self.reading()
            && let Target::Live(i) = target
            && let Some(session) = self.team_live_sessions.get(i).copied().flatten()
        {
            return Hit::TeamLive { session };
        }
        Hit::History { row, col, target }
    }

    fn command_toggles(&self, id: u64) -> bool {
        self.executions
            .iter()
            .find(|e| e.id == id)
            .is_some_and(|execution| {
                self.background_open.as_ref().is_some_and(|o| o.id == id)
                    || execution.state == pi_core::driver::background::State::Back
                    || crate::tui::call::background_opens(execution, self.screen.width())
            })
    }

    fn statusline_col(
        &self,
        place: StatuslinePlace,
        at: usize,
        cols: &Range<usize>,
        pos: Position,
    ) -> Option<usize> {
        let strip = self.regions.strip(place);
        let r = row_in(strip, pos.y)?;
        let c = pos.x.checked_sub(strip.x)? as usize;
        (r == at && cols.contains(&c)).then_some(c)
    }

    fn flash_raw_at(&self, pos: Position) -> Option<bool> {
        let (place, at, hit) = self.flash_hit.as_ref()?;
        let col = self.statusline_col(*place, *at, &hit.cols, pos)?;
        Some(
            hit.more
                .as_ref()
                .is_some_and(|(_, areas)| areas.action.contains(Position::new(col as u16, 0))),
        )
    }

    /// Whether the flash note in a statusline strip is under (`col`, `row`).
    pub(in crate::tui) fn flash_at(&self, col: u16, row: u16) -> Option<bool> {
        self.flash_raw_at(Position::new(col, row))
    }

    fn session_hit_raw_at(&self, pos: Position) -> Option<(&statusline::SessionHit, usize)> {
        self.session_hits.iter().find_map(|hit| {
            let c = self.statusline_col(hit.place, hit.row, &hit.strip, pos)?;
            Some((hit, c))
        })
    }

    fn jobs_raw_at(&self, pos: Position) -> bool {
        self.jobs_hits
            .iter()
            .any(|(place, at, range)| self.statusline_col(*place, *at, range, pos).is_some())
    }

    fn page_hit_at(&self, pos: Position) -> bool {
        self.on_more_hint(pos) || self.page_hits.iter().any(|area| area.contains(pos))
    }

    pub(super) fn on_more_hint(&self, pos: Position) -> bool {
        self.more_hits.iter().any(|area| area.contains(pos))
    }

    #[cfg(test)]
    pub(in crate::tui) fn team_live_at(&self, col: u16, row: u16) -> Option<usize> {
        match self.hit_test(Position::new(col, row)) {
            Hit::TeamLive { session } => Some(session),
            _ => None,
        }
    }

    #[cfg(test)]
    pub(in crate::tui) fn command_at(&self, row: u16) -> Option<u64> {
        match self.hit_test(Position::new(self.regions.executions.x, row)) {
            Hit::Command {
                action: Some(CommandRow::BackgroundCommand { id, .. }),
                ..
            } => Some(id),
            _ => None,
        }
    }

    #[cfg(test)]
    pub(in crate::tui) fn jump_at(&self, row: u16) -> bool {
        matches!(
            self.hit_test(Position::new(self.regions.gap.x, row)),
            Hit::Jump
        )
    }

    #[cfg(test)]
    pub(in crate::tui) fn target_at(&self, row: u16) -> Option<Target> {
        let pos = Position::new(self.regions.history.x, row);
        if self.regions.overlay().contains(pos) {
            return None;
        }
        self.row_targets
            .get(row_in(self.regions.history, row)?)
            .copied()
    }

    pub(super) fn pending_tool_id(&self, row: usize) -> Option<&str> {
        self.tool_rows.get(row)?.as_deref()
    }

    #[cfg(test)]
    pub(in crate::tui) fn file_at<'a>(
        &self,
        view: &'a View,
        col: u16,
        row: u16,
    ) -> Option<&'a Path> {
        match self.open_hit_at(view, col, row)?.hit {
            OpenHit::File(path, _) => Some(path),
            _ => None,
        }
    }

    fn file_target<'a>(&self, view: &'a View, target: Target) -> Option<(&'a Path, FileLoc)> {
        match target {
            Target::PendingTool(at) => {
                let id = self.pending_tool_id(at)?;
                let tool = view.state.tools.iter().find(|t| t.id == id)?;
                match &tool.run {
                    crate::tui::call::Run::Landed(call) => call.file_target(),
                    _ => Some((tool.file()?, FileLoc::default())),
                }
            }
            Target::Scrollback(idx, line) => view.surface.scrollback.get(idx)?.file_target(line),
            _ => None,
        }
    }

    /// The scrollback row and line under `hit`, if the cursor is over that
    /// line's own text.
    pub(in crate::tui) fn hovered_row_for(
        &self,
        view: &View,
        pos: Position,
        hit: Hit,
    ) -> Option<(usize, usize)> {
        let Hit::History {
            row: row_idx,
            target: Target::Scrollback(idx, clicked),
            ..
        } = hit
        else {
            return None;
        };
        let below_top = *self.row_of.get(row_idx)?;
        let row = view.surface.scrollback.get(idx)?;
        let width = self.screen.width();
        let line = row.click_line(clicked, width)?;
        let badged = row.badged(&self.paint, width);
        // A drawn table has no copy badge: its cells are text to select.
        if row.code().is_some() && !badged {
            return None;
        }
        // A labelled block answers on its label; the rest is text to select.
        if (clicked != line || below_top > 0) && badged {
            return None;
        }
        if self.on_more_hint(pos) {
            return Some((idx, line));
        }
        // Excludes the empty rest of the row past the text: the row pointed
        // at, not the line it toggles, which may be narrower.
        let (text, border) = row.line(clicked, &self.paint, width);
        let lead = border
            .filter(|b| b.width() < width)
            .map_or(0, |b| b.width());
        let start = if below_top == 0 {
            row.click_start(clicked, &self.paint, width)
        } else {
            lead
        };
        let end = lead + pi_store::text::width(&screen::plain(&text));
        (start..end)
            .contains(&(pos.x as usize))
            .then_some((idx, line))
    }

    /// Right-click and hover follow the same link, with tool headings taking priority.
    pub(in crate::tui) fn open_hit_for<'a>(
        &self,
        view: &'a View,
        hit: Hit,
    ) -> Option<OpenMatch<'a>> {
        let (row_idx, col_in_row, target) = match hit {
            Hit::PageText { row, col, line } => (row, col, Target::Text(line)),
            Hit::History { row, col, target } => (row, col, target),
            _ => return None,
        };
        if !self.reading()
            && let Some((path, loc)) = self.file_target(view, target)
            && let Some(text) = self.drawn.get(row_idx)
        {
            let text = text.trim_end();
            let indent = &text[..text.len() - text.trim_start().len()];
            let span = pi_store::text::width(indent)..pi_store::text::width(text);
            if span.contains(&col_in_row) {
                return Some(OpenMatch {
                    hit: OpenHit::File(path, loc),
                    source: None,
                    fragments: vec![(row_idx, span)],
                });
            }
        }
        let width = self.screen.width();
        let (line, border, links, source) = match &target {
            Target::Scrollback(idx, i) => {
                let row = view.surface.scrollback.get(*idx)?;
                let (line, border) = row.line(*i, &self.paint, width);
                let links = row.links(*i, &self.paint, width);
                (line, border, links, Some(row))
            }
            Target::Text(n) => {
                let page = self.page()?.get(*n)?;
                (
                    page.line.clone(),
                    page.prefix.as_ref().map(|p| p.first.clone()),
                    page.links.clone(),
                    None,
                )
            }
            _ => return None,
        };
        let reserve = source.map_or(0, |row| row.sent_reserve(&self.paint));
        let at = self.line_col(row_idx, col_in_row, &line, border.as_ref(), reserve)?;
        if let Some(link) = crate::unit::link_span_at(&links, at.col) {
            return Some(OpenMatch {
                hit: OpenHit::Link(link.target.clone()),
                source,
                fragments: at.fragments(link.range.clone()).collect(),
            });
        }
        let has_newline = line.spans.iter().any(|s| s.content.contains('\n'));
        let (token, fragments) = if has_newline {
            let row_text = at.drawn.get(at.wrap)?;
            let row_col = col_in_row.checked_sub(at.lead)?;
            let (token, start, end) = open::path_token_span(row_text, row_col)?;
            (token, vec![(row_idx, start + at.lead..end + at.lead)])
        } else {
            let full = at.drawn.concat();
            let (token, start, end) = open::path_token_span(&full, at.col)?;
            (token, at.fragments(start..end).collect())
        };
        Some(OpenMatch {
            hit: OpenHit::Token(token),
            source,
            fragments,
        })
    }

    #[cfg(test)]
    pub(in crate::tui) fn open_hit_at<'a>(
        &self,
        view: &'a View,
        col: u16,
        row: u16,
    ) -> Option<OpenMatch<'a>> {
        self.open_hit_for(view, self.hit_test(Position::new(col, row)))
    }
}
