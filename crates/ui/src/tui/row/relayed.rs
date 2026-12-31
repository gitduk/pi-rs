//! A folded message row whose body opens under its heading (or on a reading
//! page when taller than the fold budget): either a relayed turn nobody typed
//! or a team handoff.

use ratatui::text::Line;

use super::steps::STEP_INDENT;
use super::{CODE_INDENT, Fold, Opening, clip_beside, count, page_of, push_role_list};
use crate::render::{self, Paint};
use crate::tui::browse::PageLine;
use pi_store::icons;

const HANDOFF_GAP: &str = "  ";

enum Head {
    Relayed {
        label: String,
        // When it came in, in wall-clock seconds.
        at: u64,
    },
    Handoff {
        from: Option<String>,
        target: String,
        summary: String,
    },
}

pub(super) struct Relayed {
    head: Head,
    body: Vec<render::Rendered>,
    open: bool,
    hovered: bool,
}

impl Relayed {
    pub(super) fn new(label: &str, text: &str, at: u64, paint: &Paint) -> Self {
        // A one-line text the label already says opens onto nothing new.
        let said = !text.trim().contains('\n') && label.contains(text.trim());
        Self {
            head: Head::Relayed {
                label: label.to_string(),
                at,
            },
            body: if said {
                Vec::new()
            } else {
                render::render_coded(text, paint)
            },
            open: false,
            hovered: false,
        }
    }

    pub(super) fn handoff(from: Option<&str>, target: &str, task: &str, paint: &Paint) -> Self {
        Self {
            head: Head::Handoff {
                from: from.map(str::to_string),
                target: target.to_string(),
                summary: pi_store::text::collapsed(task).replace('`', ""),
            },
            body: render::render_coded(task, paint),
            open: false,
            hovered: false,
        }
    }

    pub(super) fn len(&self) -> usize {
        match self.open {
            true => self.opened_len(),
            false => 1,
        }
    }

    // The rows it takes once opened: its own line and the text.
    fn opened_len(&self) -> usize {
        1 + self.body.len()
    }

    // The row of its text window line `i` reads, past its own line.
    fn body_at(&self, i: usize) -> Option<&render::Rendered> {
        self.body.get(i.checked_sub(1)?)
    }

    pub(super) fn line(
        &self,
        i: usize,
        paint: &Paint,
        width: usize,
    ) -> (Line<'static>, Option<Line<'static>>) {
        if i == 0 && !self.open {
            let (line, border) = self.head(self.hovered, paint, width, false);
            return (line, Some(border));
        }
        let (mut page, indent) = self.opened_line(i, self.hovered && i == 0, paint);
        page.prepend(render::Prefix::hanging(indent.unwrap_or_default()));
        let first = page.prefix.as_ref().map(|p| p.first.clone());
        if let Some(prefix) = &page.prefix {
            page.line = prefix.fit_body(page.line, width);
        }
        (page.line, first)
    }

    // Line `i` opened, whole, as the row draws it and a page reads it: its
    // own line, then the text under it.
    fn opened_line(
        &self,
        i: usize,
        hovered: bool,
        paint: &Paint,
    ) -> (PageLine, Option<Line<'static>>) {
        if i == 0 {
            let (line, border) = self.head(hovered, paint, usize::MAX, true);
            return (line.into(), Some(border));
        }
        let Some(r) = self.body_at(i) else {
            return (Line::default().into(), Some(Line::from(STEP_INDENT)));
        };
        let indent = if r.coded == render::Coded::Code {
            format!("{STEP_INDENT}{CODE_INDENT}")
        } else {
            STEP_INDENT.to_string()
        };
        // Not `PageLine::from`: a code line's indent rides in the border here,
        // so a wrap keeps it.
        let page = PageLine {
            line: r.line.clone(),
            copies: match &r.coded {
                render::Coded::Badge(code) => Some(code.clone()),
                _ => None,
            },
            units: r.units.clone(),
            links: r.links.clone(),
            prefix: r.prefix.clone().map(Box::new),
        };
        (page, Some(Line::from(indent)))
    }

    // What in line `i` reads as one; its own line holds nothing such.
    pub(super) fn units(&self, i: usize) -> crate::unit::Units {
        self.body_at(i)
            .map_or_else(Vec::new, |row| row.units.clone())
    }

    pub(super) fn links(&self, i: usize) -> crate::unit::Links {
        self.body_at(i)
            .map_or_else(Vec::new, |row| row.links.clone())
    }

    pub(super) fn hover(&mut self, hovered: bool) {
        self.hovered = hovered;
    }

    fn head_clickable(&self, width: usize) -> bool {
        match &self.head {
            Head::Relayed { .. } => self.expandable(),
            Head::Handoff {
                from,
                target,
                summary,
            } => {
                self.open
                    || self.body.len() > 1
                    || (!summary.is_empty()
                        && pi_store::text::width(summary)
                            > handoff_summary_room(from.as_deref(), target, "", width))
            }
        }
    }

    fn head(
        &self,
        hovered: bool,
        paint: &Paint,
        width: usize,
        open: bool,
    ) -> (Line<'static>, Line<'static>) {
        match &self.head {
            Head::Relayed { label, at } => {
                let lines = match self.body.len() {
                    0 => String::new(),
                    n => format!("{}{}", icons::PART_SEP, count(n, "line")),
                };
                let now = agent::session::now();
                let time = format!("{}{}", icons::PART_SEP, render::clock(*at, now));
                let tail = format!("{lines}{time}");
                let border = Line::from(vec![
                    paint.span_hovered(hovered, &paint.theme.prompt.color, icons::RELAYED_MARK),
                    " ".into(),
                ]);
                let text = clip_beside(label, border.width(), &tail, width);
                let said = match open {
                    true => &paint.theme.input,
                    false => &paint.theme.muted,
                };
                (
                    Line::from(vec![
                        paint.span_hovered(hovered, said, text),
                        paint.action_hint(hovered, lines),
                        paint.span_hovered(hovered, &paint.theme.muted, time),
                    ]),
                    border,
                )
            }
            Head::Handoff {
                from,
                target,
                summary,
            } => {
                let role_base = if hovered && paint.color {
                    paint.theme.emphasis.lit()
                } else {
                    paint.theme.emphasis.clone()
                };
                let (border, mut spans) = match from {
                    None => (
                        Line::from(paint.span_hovered(
                            hovered,
                            &paint.theme.muted,
                            format!("{} ", icons::HANDOFF_MARK),
                        )),
                        Vec::new(),
                    ),
                    Some(from) => (
                        Line::default(),
                        vec![
                            paint.role_span(&role_base, from.clone()),
                            paint.span_hovered(
                                hovered,
                                &paint.theme.muted,
                                format!(" {} ", icons::HANDOFF_MARK),
                            ),
                        ],
                    ),
                };
                push_role_list(&mut spans, paint, &role_base, hovered, target);
                if !open {
                    let lines = if self.body.len() > 1 {
                        format!("{}{}", icons::PART_SEP, count(self.body.len(), "line"))
                    } else {
                        String::new()
                    };
                    if !summary.is_empty() {
                        let room = handoff_summary_room(from.as_deref(), target, &lines, width);
                        if room > 0 {
                            let shown = pi_store::text::clip(summary, room);
                            spans.push(paint.span_hovered(
                                hovered,
                                &paint.theme.muted,
                                format!("{HANDOFF_GAP}{shown}"),
                            ));
                        }
                    }
                    if !lines.is_empty() {
                        spans.push(paint.action_hint(hovered, lines));
                    }
                }
                (Line::from(spans), border)
            }
        }
    }
}

fn handoff_summary_room(from: Option<&str>, target: &str, tail: &str, width: usize) -> usize {
    let lead = match from {
        None => pi_store::text::width(icons::HANDOFF_MARK) + 1,
        Some(from) => {
            pi_store::text::width(from) + 1 + pi_store::text::width(icons::HANDOFF_MARK) + 1
        }
    };
    let used = lead
        + pi_store::text::width(target)
        + pi_store::text::width(HANDOFF_GAP)
        + pi_store::text::width(tail);
    width.saturating_sub(used)
}

impl Fold for Relayed {
    fn continuation(&self, i: usize, paint: &Paint, _width: usize) -> Option<Line<'static>> {
        let (mut page, border) = self.opened_line(i, false, paint);
        page.prepend(render::Prefix::hanging(border.unwrap_or_default()));
        page.prefix.map(|p| p.rest)
    }

    fn more_border(&self, _heading: usize, _paint: &Paint, _width: usize) -> Option<Line<'static>> {
        Some(Line::from(STEP_INDENT))
    }

    fn is_open(&self) -> bool {
        self.open
    }

    fn click_line(&self, i: usize, width: usize) -> Option<usize> {
        (i == 0 && self.head_clickable(width)).then_some(0)
    }

    fn expandable(&self) -> bool {
        !self.body.is_empty()
    }

    fn opened_rows(&self) -> usize {
        self.opened_len()
    }

    // A folded message reads whole on a page, never cut with a count to
    // click through.
    fn opens_on_a_page(&self) -> bool {
        true
    }

    // Shut, its line is cut to one row; opened, it wraps for as many as it
    // takes, and that is what the budget is measured against.
    fn opened_head(&self, paint: &Paint) -> Option<(Line<'static>, Option<Line<'static>>)> {
        let (line, border) = self.head(false, paint, usize::MAX, true);
        Some((line, Some(border)))
    }

    fn flip(&mut self) {
        self.open = !self.open;
    }

    fn opening(&self, _i: usize, paint: &Paint) -> Option<Opening> {
        if !self.expandable() {
            return None;
        }
        Some(page_of(
            (0..self.opened_len())
                .map(|i| self.opened_line(i, false, paint))
                .collect(),
        ))
    }
}
