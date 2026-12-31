//! Shared text coordinate mapping (wrapped logical line <-> screen cells)
//! and mouse selection (word, unit, table cell, whole line, drag).

use std::ops::Range;

use ratatui::layout::Position;
use ratatui::text::Line;

use super::Target;
use crate::tui::Ui;
use crate::tui::layout::row_in;
use crate::tui::screen;
use crate::tui::select::{self, Drawn, Point, Selection};
use crate::tui::view::View;

/// Mapping between unwrapped display columns of a logical line and its drawn
/// screen rows. Shared by link hit testing and unit/cell selection.
pub(super) struct LineCol {
    pub(super) drawn: Vec<String>,
    rows: Vec<usize>,
    pub(super) lead: usize,
    pub(super) wrap: usize,
    row: usize,
    last: usize,
    pub(super) col: usize,
}

impl LineCol {
    /// Which wrapped row and column hold a display cell of the logical line.
    pub(super) fn place(&self, mut col: usize) -> (usize, usize) {
        let mut row = 0;
        while row + 1 < self.rows.len() && col >= self.rows[row] {
            col -= self.rows[row];
            row += 1;
        }
        (row, col + self.lead)
    }

    pub(super) fn visible_row(&self, index: usize) -> Option<usize> {
        (self.row + index)
            .checked_sub(self.wrap)
            .filter(|&row| row <= self.last)
    }

    /// Screen `(row, col_range)` fragments covering unwrapped display columns `range`.
    pub(super) fn fragments(
        &self,
        range: Range<usize>,
    ) -> impl Iterator<Item = (usize, Range<usize>)> + '_ {
        let (first, start) = self.place(range.start);
        let (last, end) = self.place(range.end.saturating_sub(1));
        let count = if range.is_empty() { 0 } else { last + 1 };
        self.rows
            .iter()
            .enumerate()
            .take(count)
            .skip(first)
            .filter_map(move |(i, width)| {
                let row = self.visible_row(i)?;
                let left = if i == first { start } else { self.lead };
                let right = if i == last {
                    end + 1
                } else {
                    width + self.lead
                };
                Some((row, left..right))
            })
    }
}

/// Copy `text` to the clipboard and return a status message counted in `unit`.
pub(super) fn copy_to_clipboard(text: &str, count: usize, unit: &str) -> String {
    let copied = crossterm::execute!(
        std::io::stdout(),
        crossterm::clipboard::CopyToClipboard::to_clipboard_from(text)
    );
    match copied {
        Ok(()) => format!("copied {}", crate::tui::row::count(count, unit)),
        Err(e) => format!("not copied: {e}"),
    }
}

impl Ui {
    /// The selectable cell under `pos`, if inside a readable strip and not
    /// covered by the menu overlay.
    pub(super) fn point(&self, pos: Position) -> Option<Point> {
        if self.regions.overlay().contains(pos) {
            return None;
        }
        self.regions.readable().into_iter().find_map(|(r, base)| {
            Some(Point {
                row: base + row_in(r, pos.y)?,
                col: pos.x.saturating_sub(r.x) as usize,
            })
        })
    }

    /// Clamp a drag position to the nearest readable strip edge.
    pub(super) fn drag_point(&self, pos: Position) -> Option<Point> {
        let row = self
            .regions
            .readable()
            .into_iter()
            .map(|(r, _)| r)
            .rev()
            .find(|r| r.height > 0 && r.y <= pos.y)
            .map_or(self.regions.history.y, |r| pos.y.min(r.bottom() - 1));
        self.point(Position::new(pos.x, row))
    }

    /// Map a screen cell on a wrapped logical line back to its unwrapped column.
    pub(super) fn line_col(
        &self,
        row_idx: usize,
        col_in_row: usize,
        line: &Line<'_>,
        border: Option<&Line<'_>>,
        reserve: usize,
    ) -> Option<LineCol> {
        let width = self.screen.width();
        let lead = border
            .filter(|border| border.width() < width)
            .map_or(0, |b| pi_store::text::width(&screen::plain(b)));
        let wrap = *self.row_of.get(row_idx)?;
        let body_col = col_in_row.checked_sub(lead)?;
        // Read off the rows as laid, tabs as spaces and escapes gone, so the
        // columns counted and the text taken are the same characters.
        let drawn: Vec<String> = screen::wrap_reserved(border, line, width, reserve)
            .iter()
            .map(|r| select::cols(&screen::plain(r), lead, usize::MAX))
            .collect();
        let rows: Vec<usize> = drawn.iter().map(|r| pi_store::text::width(r)).collect();
        // Padding after a short wrap is not the start of the next row.
        if body_col >= *rows.get(wrap)? {
            return None;
        }
        let col = rows[..wrap].iter().sum::<usize>() + body_col;
        Some(LineCol {
            drawn,
            rows,
            lead,
            wrap,
            col,
            row: row_idx,
            last: usize::from(self.regions.history.height).saturating_sub(1),
        })
    }

    pub(super) fn word_selection(&self, at: Point) -> Option<Selection> {
        let text = self.drawn.get(at.row)?;
        let (from, to) = select::word_at(text, at.col);
        Some(Selection {
            source: None,
            fragments: Vec::new(),
            anchor: Point { col: from, ..at },
            head: Point {
                col: to.saturating_sub(1),
                ..at
            },
        })
    }

    /// The stretch under `at` that reads as one — code, a link, or a table
    /// cell — and its text, found in the line it belongs to however that wrapped.
    pub(in crate::tui) fn unit_selection(
        &self,
        view: &View,
        at: Point,
    ) -> Option<(Selection, String)> {
        let width = self.screen.width();
        let target = *self.row_targets.get(at.row)?;
        let (line, border, units, source) = match target {
            Target::Scrollback(idx, i) => {
                let row = view.surface.scrollback.get(idx)?;
                let (line, border) = row.line(i, &self.paint, width);
                (line, border, row.units(i, &self.paint, width), Some(row))
            }
            Target::Text(n) => {
                let page = self.page()?.get(n)?;
                (
                    page.line.clone(),
                    page.prefix.as_ref().map(|p| p.first.clone()),
                    page.units.clone(),
                    None,
                )
            }
            _ => return None,
        };
        if units.is_empty() {
            return None;
        }
        let reserve = source.map_or(0, |row| row.sent_reserve(&self.paint));
        let line_col = self.line_col(at.row, at.col, &line, border.as_ref(), reserve)?;
        let col = line_col.col;
        let unit = crate::unit::at(&units, col)?;
        let cell = source.and_then(|row| row.cell(&self.paint, width, col));
        let text = cell
            .as_ref()
            .map(|(_, text, _)| text.to_string())
            .unwrap_or_else(|| select::cols(&line_col.drawn.concat(), unit.start, unit.end));
        // Rows past the window's edges are held at the edge row.
        let point = |col, edge| {
            let (row, col) = line_col.place(col);
            line_col
                .visible_row(row)
                .map_or(edge, |row| Point { row, col })
        };
        let anchor = point(
            unit.start,
            Point {
                row: 0,
                col: line_col.lead,
            },
        );
        let head = point(
            unit.end - 1,
            Point {
                row: line_col.last,
                col: usize::MAX - 1,
            },
        );
        let mut fragments = Vec::new();
        if let Some((_, _, ranges)) = &cell {
            for range in ranges {
                fragments.extend(line_col.fragments(range.clone()));
            }
        }
        let anchor = fragments.first().map_or(anchor, |(row, range)| Point {
            row: *row,
            col: range.start,
        });
        let head = fragments.last().map_or(head, |(row, range)| Point {
            row: *row,
            col: range.end - 1,
        });
        Some((
            Selection {
                anchor,
                head,
                source: cell.and_then(|(id, _, _)| {
                    crate::tui::search::Spot::of(target).map(|at| select::Source::Cell { at, id })
                }),
                fragments,
            },
            text,
        ))
    }

    // Whether drawn rows `a` and `b` are wraps of one logical line.
    fn same_line(&self, a: usize, b: usize) -> bool {
        matches!(
            (self.row_targets.get(a), self.row_targets.get(b)),
            (Some(Target::Scrollback(i, l)), Some(Target::Scrollback(j, m))) if i == j && l == m
        )
    }

    /// The whole logical line under `at`: every row wrapped from it.
    pub(super) fn line_selection(&self, at: Point) -> Selection {
        let mut first = at.row;
        while first > 0 && self.same_line(first - 1, at.row) {
            first -= 1;
        }
        let mut last = at.row;
        while self.same_line(at.row, last + 1) {
            last += 1;
        }
        Selection {
            source: None,
            fragments: Vec::new(),
            anchor: Point { row: first, col: 0 },
            head: Point {
                row: last,
                col: usize::MAX - 1,
            },
        }
    }

    /// Copy the active selection to the clipboard.
    pub(super) fn copy_selection(&mut self, view: &View) {
        let Some(sel) = self.selection.as_ref() else {
            return;
        };
        let width = self.screen.width();
        let rows: Vec<Drawn> = self
            .drawn
            .iter()
            .enumerate()
            .map(|(at, text)| Drawn {
                text: text.clone(),
                line: match self.row_targets.get(at) {
                    Some(Target::Scrollback(idx, line)) => Some((*idx, *line)),
                    _ => None,
                },
                lead: self.lead(view, at),
            })
            .collect();
        self.copy_text(&select::text(sel, &rows, width));
    }

    /// Copy `text` to the clipboard and flash how much went.
    pub(in crate::tui) fn copy_text(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        let said = copy_to_clipboard(text, text.chars().count(), "char");
        self.flash(said);
    }
}
