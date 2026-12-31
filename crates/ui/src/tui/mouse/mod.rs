//! Mouse event handling: unified hit dispatch, gesture lifecycle, wheel
//! scrolling, hover, and text selection.

mod gesture;
mod hit;
mod selection;

pub(super) use gesture::Gesture;
use gesture::{PressOutcome, PressTarget, ReleaseOutcome};
pub(super) use hit::Hit;

use std::time::Instant;

use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
use pi_core::core::session::Session;
use ratatui::layout::Position;

use super::call::CommandRow;
use super::search::Place;
use super::select::Selection;
use super::view::View;
use super::{Asked, Deed, Ui};

impl Ui {
    /// Entry point for terminal mouse events.
    pub(super) fn handle_mouse(
        &mut self,
        session: &Session,
        view: &mut View,
        mouse: MouseEvent,
    ) -> Asked {
        let pos = Position::new(mouse.column, mouse.row);
        let hit = self.hit_test(pos);
        if matches!(mouse.kind, MouseEventKind::Down(_)) {
            match hit {
                Hit::Jobs => {}
                Hit::Command { .. } => self.background_focus = None,
                _ => self.leave_background(),
            }
        }
        match mouse.kind {
            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
                let up = matches!(mouse.kind, MouseEventKind::ScrollUp);
                self.selection = None;
                if matches!(hit, Hit::Session { .. }) {
                    return Asked::Own(Deed::StepSession(!up));
                }
                if !self.wheel_window(view, pos, hit, up) {
                    self.scroll_view(view, up, 1);
                }
            }
            MouseEventKind::Moved => self.on_mouse_move_hit(view, pos, hit),
            MouseEventKind::Drag(MouseButton::Left) => {
                self.on_mouse_move_hit(view, pos, hit);
                self.on_drag(pos);
            }
            MouseEventKind::Down(MouseButton::Left) => {
                if let Some(deed) = self.immediate_left_click(hit) {
                    self.gesture.cancel();
                    self.selection = None;
                    return Asked::Own(deed);
                }
                self.on_press(view, pos, hit);
            }
            MouseEventKind::Down(MouseButton::Right) => {
                if let Some(matched) = self.open_hit_for(view, hit) {
                    self.gesture.cancel();
                    self.selection = None;
                    match matched.deed(session.root()) {
                        Ok(deed) => return Asked::Own(deed),
                        Err(why) => self.flash(why),
                    }
                }
            }
            MouseEventKind::Up(MouseButton::Left) => {
                if let Some(deed) = self.on_release(view, pos, hit) {
                    return Asked::Own(deed);
                }
            }
            _ => {}
        }
        Asked::Own(Deed::Nothing)
    }

    fn immediate_left_click(&mut self, hit: Hit) -> Option<Deed> {
        match hit {
            Hit::Session { index: Some(at) } | Hit::TeamLive { session: at } => {
                Some(Deed::SelectSession(at))
            }
            Hit::Jobs if !self.reading() => {
                self.toggle_jobs();
                Some(Deed::Nothing)
            }
            Hit::Command {
                action: Some(CommandRow::Earlier(id) | CommandRow::BackgroundCommand { id, .. }),
                opens_page: true,
            } => Some(Deed::ReadCommand(id)),
            _ => None,
        }
    }

    // By rows from the top row the last frame drew, so what lands before the
    // next one moves nothing; before any frame, by rows from the bottom.
    pub(super) fn scroll_view(&mut self, view: &mut View, up: bool, step: usize) {
        let here = self.anchor_here(view);
        let scroll = self.window_mut(view);
        match scroll.top.or(here) {
            Some(mut anchor) => {
                let step = step.min(isize::MAX as usize) as isize;
                anchor.rows = if up {
                    anchor.rows.saturating_sub(step)
                } else {
                    anchor.rows.saturating_add(step)
                };
                scroll.top = Some(anchor);
            }
            None if up => scroll.by = scroll.by.saturating_add(step),
            None => scroll.by = scroll.by.saturating_sub(step),
        }
    }

    // A group window turns by its bar's cells and count alone; the blank rest
    // of that row, and a page's transcript, belong to history.
    fn wheel_window(&self, view: &mut View, pos: Position, hit: Hit, up: bool) -> bool {
        if self.reading() {
            return false;
        }
        let Hit::History {
            target: Target::Scrollback(idx, line),
            ..
        } = hit
        else {
            return false;
        };
        // A bar the reader pointed at takes the wheel; one that slid under a
        // still pointer while history scrolled does not.
        if self.pointed_at != Some((idx, line)) {
            return false;
        }
        let width = self.screen.width();
        let Some(row) = view.surface.scrollback.get_mut(idx) else {
            return false;
        };
        // A bar over a window opened whole turns nothing: the wheel is the
        // transcript's there, not a bar's.
        if !row.turns_window() {
            return false;
        }
        if (pos.x as usize) >= row.bar_width(line, &self.paint, width) {
            return false;
        }
        // The bar keeps the wheel even at its ends: a window already at its
        // first or last lines does not hand the turn to the transcript.
        row.scroll_window(up, 1);
        true
    }

    // The columns a drawn row's border takes before its text.
    pub(super) fn lead(&self, view: &View, at: usize) -> usize {
        if let Some(Target::Text(n)) = self.row_targets.get(at) {
            return self
                .page()
                .and_then(|page| page.get(*n))
                .and_then(|line| line.prefix.as_ref())
                .filter(|prefix| prefix.first.width() < self.screen.width())
                .map_or(0, |p| p.first.width());
        }
        let Some(Target::Scrollback(idx, line)) = self.row_targets.get(at) else {
            return 0;
        };
        let width = self.screen.width();
        view.surface
            .scrollback
            .get(*idx)
            .and_then(|r| r.line(*line, &self.paint, width).1)
            .filter(|border| border.width() < width)
            .map_or(0, |b| b.width())
    }

    #[cfg(test)]
    pub(super) fn on_mouse_move(&mut self, view: &mut View, col: u16, row: u16) {
        let pos = Position::new(col, row);
        let hit = self.hit_test(pos);
        self.on_mouse_move_hit(view, pos, hit);
    }

    fn on_mouse_move_hit(&mut self, view: &mut View, pos: Position, hit: Hit) {
        self.pointer = Some((pos.x, pos.y));
        self.hovered_scrollback = self.hovered_row_for(view, pos, hit);
        self.pointed_at = hit.spot();
    }

    #[cfg(test)]
    pub(super) fn on_mouse_click(&mut self, view: &mut View, col: u16, row: u16) {
        let hit = self.hit_test(Position::new(col, row));
        self.on_immediate_click(view, hit);
    }

    fn on_immediate_click(&mut self, view: &mut View, hit: Hit) {
        // A click points at what is under it as plainly as a move does.
        self.pointed_at = hit.spot();
        match hit {
            Hit::Jump => {
                self.scroll_view(view, false, super::screen::TOP);
            }
            // Only the explicit page action opens a cut flash.
            Hit::Flash { more: true } => {
                if let Some((line, _)) = &self.flash {
                    let whole = ratatui::text::Line::from(line.clone());
                    self.open_page(vec![whole.into()]);
                }
            }
            Hit::PageBackground => {
                self.close_page();
            }
            // Live rows rebuild every frame, so a flag flip is enough.
            Hit::History {
                target: Target::PendingTool(at),
                ..
            } => {
                let id = self.pending_tool_id(at);
                match id.and_then(|id| {
                    view.state
                        .tools
                        .iter_mut()
                        .find(|t| t.id == id && t.printable())
                }) {
                    Some(t) => t.open = !t.open,
                    None => self.live_tools_shown = !self.live_tools_shown,
                }
            }
            _ => {}
        }
    }

    fn click_page_text(&mut self, line: usize) {
        if let Some(code) = self.page_copies(line) {
            let said = selection::copy_to_clipboard(code, code.lines().count(), "line");
            self.flash(said);
        }
    }

    fn click_scrollback(
        &mut self,
        view: &mut View,
        pos: Position,
        hit: Hit,
        clicked: usize,
        more: bool,
    ) {
        let width = self.screen.width();
        let Some((idx, line)) = self.hovered_row_for(view, pos, hit) else {
            return;
        };
        let row = &mut view.surface.scrollback[idx];
        // Only a code block's copy badge passes hover testing.
        if let Some(code) = row.code() {
            let said = selection::copy_to_clipboard(code, code.lines().count(), "line");
            row.say_copied(said);
            self.copied = Some(Instant::now());
            return;
        }
        // A cut's hint or a line too tall for the window opens on a page.
        let screen = self.screen.area().height as usize;
        let page = (more && row.has_more(clicked, width))
            .then(|| row.opening(line, &self.paint))
            .flatten()
            .or_else(|| row.page_at(line, &self.paint, width, screen));
        if let Some(page) = page {
            self.open_page(page);
        } else if row.toggle_at(line, &self.paint, width, screen) {
            // Keep the clicked line in place as the rows below it change.
            self.pin(view);
        }
    }

    fn on_press(&mut self, view: &mut View, pos: Position, hit: Hit) {
        self.selection = None;
        let Some((spec, at)) = self.press_spec(view, pos, hit).zip(self.point(pos)) else {
            self.gesture.cancel();
            self.on_immediate_click(view, hit);
            return;
        };
        match self.gesture.press(at, spec, Instant::now()) {
            PressOutcome::Pending => {}
            PressOutcome::SelectWord => {
                if let Some((sel, text)) = self.unit_selection(view, at) {
                    self.selection = Some(sel);
                    self.copy_text(&text);
                } else if let Some(sel) = self.word_selection(at) {
                    self.selection = Some(sel);
                    self.copy_selection(view);
                }
            }
            PressOutcome::SelectLine => {
                self.selection = Some(self.line_selection(at));
                self.copy_selection(view);
            }
        }
    }

    fn on_drag(&mut self, pos: Position) {
        let Some(head) = self.drag_point(pos) else {
            return;
        };
        if let Some(anchor) = self.gesture.drag(head) {
            self.selection = Some(Selection {
                source: None,
                fragments: Vec::new(),
                anchor,
                head,
            });
        }
    }

    fn on_release(&mut self, view: &mut View, pos: Position, hit: Hit) -> Option<Deed> {
        let spec = self.press_spec(view, pos, hit);
        match self.gesture.release(spec) {
            ReleaseOutcome::None => {}
            ReleaseOutcome::CopySelection => self.copy_selection(view),
            ReleaseOutcome::Click(PressTarget::Command { id }) => {
                return Some(Deed::ToggleCommand(id));
            }
            ReleaseOutcome::Click(PressTarget::PageText { line }) => self.click_page_text(line),
            ReleaseOutcome::Click(PressTarget::Scrollback { line, more, .. }) => {
                self.pointed_at = hit.spot();
                self.click_scrollback(view, pos, hit, line, more);
            }
        }
        None
    }

    // A page keeps 4 rows of context at the edge, the way the upstream pi
    // TUI does (`Math.max(1, viewportHeight - 4)`).
    pub(super) fn page_scroll_step(&self) -> usize {
        (self.regions.history.height as usize)
            .saturating_sub(4)
            .max(1)
    }

    pub(super) fn half_scroll_step(&self) -> usize {
        (self.regions.history.height as usize / 2).max(1)
    }
}

// What block a rendered history row belongs to, for click handling.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Target {
    Scrollback(usize, usize),
    // Trailing whitespace has an ordered history position but no click action.
    Separator(usize, usize),
    // A running call's own line in the live block: a click opens or closes
    // what it printed, or folds the batch when there is nothing to show.
    PendingTool(usize),
    Live(usize),
    // Line `n` of the text the reading page shows.
    Text(usize),
    // The rule heading the reading page: a click on it closes the page.
    Rule,
    // Neither: the team over a page's output.
    Gap,
    // A question pinned over the history's top row: it draws line 0 of the row
    // it names, takes no click, and covers `under`, still where the window opens.
    Pin { ask: usize, under: Option<Place> },
}
