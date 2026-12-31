//! Frame layout: vertical regions under the transcript and helpers for
//! mapping screen rows inside them.

use pi_store::statusline::Place as StatuslinePlace;
use ratatui::layout::{Constraint, Layout, Position, Rect};

// The frame's regions, laid out once and drawn by name. The only place the
// vertical arrangement is stated; everything else reads the rects back.
#[derive(Clone, Copy, Default)]
pub(super) struct Regions {
    // The scrolled transcript, the live region's rows included.
    pub(super) history: Rect,
    // The blank row between the transcript and the top status line, which
    // says what is below once scrolled up.
    pub(super) gap: Rect,
    // The question the completion list answers, over its rule.
    pub(super) asked: Rect,
    // The row over the completion list's options, parting them from the
    // question or, with none, the transcript.
    pub(super) rule: Rect,
    // The completion list.
    pub(super) menu: Rect,
    // The background commands, over the input line.
    pub(super) executions: Rect,
    // The input line, between the conversation and the bar.
    pub(super) editor: Rect,
    // The rows over the input line, when the layout asks for one. A menu
    // covers them while one is open: an option sits beside the input, not
    // above rows of blank.
    pub(super) statusline_top: Rect,
    // The row under it: the checkouts, or the flash that took its row.
    pub(super) statusline: Rect,
}

/// Requested heights before the frame fits them to the screen.
pub(super) struct Heights {
    pub(super) editor: usize,
    pub(super) statusline: usize,
    pub(super) statusline_top: usize,
    pub(super) executions: usize,
    pub(super) asked: usize,
    pub(super) menu: usize,
}

fn take(remaining: &mut usize, requested: usize) -> usize {
    let rows = requested.min(*remaining);
    *remaining -= rows;
    rows
}

// `row`'s place among `area`'s rows, if it is one of them.
pub(super) fn row_in(area: Rect, row: u16) -> Option<usize> {
    area.contains(Position::new(area.x, row))
        .then(|| (row - area.y) as usize)
}

impl Regions {
    /// The row `place` draws on: the one over the input line, or the one
    /// under it.
    pub(super) fn strip(&self, place: StatuslinePlace) -> Rect {
        match place {
            StatuslinePlace::Top => self.statusline_top,
            StatuslinePlace::Bottom => self.statusline,
        }
    }

    pub(super) fn layout(area: Rect, heights: &Heights) -> Self {
        // Keep one history row, then fit the remaining regions in priority order.
        let mut left = (area.height as usize).saturating_sub(1);
        let editor = take(&mut left, heights.editor);
        let bar = take(&mut left, heights.statusline);
        let top = take(&mut left, heights.statusline_top);
        let gap = take(&mut left, 1);
        let executions = take(&mut left, heights.executions);
        // A run's rows keep one of their own above them: the screen's, not
        // the conversation's, so a task list never reads as the last answer.
        // When `executions` is open, that row also serves as `gap` so there
        // is no extra blank line between the drawer and `statusline_top`.
        let (upper, lower) = if executions > 0 {
            (1, 0)
        } else {
            (0, gap as u16)
        };
        // One stack, top to bottom: what a screen shows when the panes above
        // it have taken their rows.
        let [
            history,
            upper_gap,
            executions,
            lower_gap,
            statusline_top,
            editor,
            statusline,
        ] = Layout::vertical([
            Constraint::Fill(1),
            Constraint::Length(upper),
            Constraint::Length(executions as u16),
            Constraint::Length(lower),
            Constraint::Length(top as u16),
            Constraint::Length(editor as u16),
            Constraint::Length(bar as u16),
        ])
        .areas(area);
        let gap = if executions.height > 0 {
            upper_gap
        } else {
            lower_gap
        };
        // The menu overlays at most half the space above the editor.
        // Reserve its rule only if at least one content row fits beside it.
        let above = editor.y.saturating_sub(history.y) as usize;
        let mut left = above.div_ceil(2);
        let rule = usize::from(left > 1 && (heights.asked > 0 || heights.menu > 0));
        left -= rule;
        let asked = take(&mut left, heights.asked);
        let menu = take(&mut left, heights.menu);
        let height = (asked + rule + menu) as u16;
        let [asked, rule, menu] = if height == 0 {
            [Rect::default(); 3]
        } else {
            Layout::vertical([
                Constraint::Length(asked as u16),
                Constraint::Length(rule as u16),
                Constraint::Length(menu as u16),
            ])
            .areas(Rect {
                y: editor.y - height,
                height,
                ..history
            })
        };
        Self {
            history,
            gap,
            asked,
            rule,
            menu,
            executions,
            statusline_top,
            editor,
            statusline,
        }
    }

    // The list's question, rule and options, whether reserved or overlaid.
    pub(super) fn overlay(&self) -> Rect {
        self.asked.union(self.rule).union(self.menu)
    }

    // The rows text is selected in, top to bottom, each with the index its
    // first row takes among them all.
    pub(super) fn readable(&self) -> [(Rect, usize); 4] {
        let mut base = 0;
        [
            self.history,
            self.executions,
            self.statusline_top,
            self.statusline,
        ]
        .map(|r| {
            let at = base;
            base += r.height as usize;
            (r, at)
        })
    }
}
