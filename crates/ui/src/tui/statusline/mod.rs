//! The rows above and under the input line: the layout at
//! `~/.pi/statusline.json`, whose scripts the frame never waits on.

use std::borrow::Cow;
use std::sync::LazyLock;
use std::time::Instant;
use tokio::io::{AsyncBufReadExt, AsyncReadExt};

use llm::request::Effort;
use ratatui::layout::{Constraint, Layout as RowLayout, Rect};
use ratatui::text::{Line, Span};
use serde::Serialize;

use super::view::{Ending, View, Work, snapshot};
use super::{Mark, Ui, flash_for, screen};
use pi_core::core::meter::Snapshot;
use pi_core::core::session::Session as OpenSession;
use pi_store::args::TierArg;
use pi_store::icons;
use pi_store::statusline::{self, Field, Item, Look, SessionStatus, Tone};
use pi_store::theme::{Attr, Color, Style};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

mod facts;
mod scripts;
#[cfg(test)]
mod tests;
pub(crate) use facts::Facts;
#[cfg(test)]
pub(super) use facts::jobs_summary;
use facts::{GAP, MUTED};
pub(super) use facts::{SessionMark, git_of};
pub(super) use scripts::Scripts;

enum Piece<'a> {
    Spans(Vec<Span<'static>>),
    Sessions(&'a SessionStatus, bool),
    Jobs(Vec<Span<'static>>),
}

pub(super) struct StatuslineRow {
    // The spatial text used for selection. Drawing uses the regions below.
    pub(super) line: Line<'static>,
    pub(super) parts: [(Rect, Line<'static>); 2],
}

pub(super) struct FlashHit {
    pub(super) cols: std::ops::Range<usize>,
    pub(super) more: Option<(Line<'static>, super::browse::MoreAreas)>,
}

#[derive(Clone, Debug)]
pub(super) struct SessionHit {
    pub(super) place: statusline::Place,
    pub(super) row: usize,
    pub(super) strip: std::ops::Range<usize>,
    pub(super) sessions: Vec<(usize, std::ops::Range<usize>)>,
}

fn shift_range(range: &mut std::ops::Range<usize>, by: usize, limit: usize) -> bool {
    let end = (range.end + by).min(limit);
    let start = (range.start + by).min(end);
    *range = start..end;
    start < end
}

impl SessionHit {
    fn shift(&mut self, by: usize, limit: usize) {
        shift_range(&mut self.strip, by, limit);
        let end = self.strip.end;
        self.sessions
            .retain_mut(|(_, cols)| shift_range(cols, by, end));
    }
}

impl FlashHit {
    fn of(spans: &[Span<'static>], start: usize, cut: bool) -> Self {
        let more = if cut {
            let area = ratatui::layout::Rect::new(start as u16, 0, spans_width(spans) as u16, 1);
            super::browse::MoreAreas::of(area).map(|areas| (Line::from(spans.to_vec()), areas))
        } else {
            None
        };
        Self {
            cols: start..start + spans_width(spans),
            more,
        }
    }
}

impl Ui {
    // What the session's services last reported, one line per connection.
    pub(super) fn sync_services(&mut self, statuses: Vec<String>) {
        if self.services != statuses {
            self.redraw = true;
        }
        self.services = statuses;
    }

    // The open sessions, one entry each in `refresh_sessions` order. Too narrow, the
    // front one stays and each dropped end keeps its `…`. Also returns local
    // column ranges per visible session and for the strip as a whole.
    pub(super) fn sessions_strip_with_hits(
        &self,
        strip: usize,
        status: &SessionStatus,
        team_view: bool,
    ) -> (Vec<Span<'static>>, SessionHit) {
        let empty_hit = SessionHit {
            place: statusline::Place::Bottom,
            row: 0,
            strip: 0..0,
            sessions: Vec::new(),
        };
        let theme = &self.paint.theme;
        let sep = self.session_sep.width();
        let Some(front) = self.sessions.iter().position(|t| t.mark == Mark::Front) else {
            return (Vec::new(), empty_hit);
        };
        let wrap = status
            .wrap
            .as_ref()
            .map(|pair| pair.each_ref().map(String::as_str))
            .or(team_view.then_some(["[", "]"]))
            .map(|pair| pair.map(|s| self.paint.span(&theme.muted, s.replace('\n', " "))))
            .filter(|pair| spans_width(pair) < strip);
        let pad = wrap.as_ref().map_or(0, |pair| spans_width(pair));
        let strip = strip - pad;
        let items: Vec<Span<'static>> = self
            .sessions
            .iter()
            .map(|session| {
                let asking = session.mark == Mark::Asking;
                let chosen = match session.mark {
                    Mark::Front => status.front.as_ref(),
                    Mark::Asking => status.asking.as_ref(),
                    Mark::Working => status.working.as_ref(),
                    Mark::Done => status.done.as_ref(),
                    Mark::Failed => status.failed.as_ref(),
                    Mark::Plain => status.plain.as_ref(),
                };
                // What the layout says this state looks like, else the row's
                // own choice below.
                let style: Cow<'_, Style> = match chosen {
                    Some(look) => self.tone(look),
                    None => match session.mark {
                        // The one you are in reads as the current thing.
                        Mark::Front => Cow::Borrowed(&theme.heading),
                        Mark::Asking => Cow::Owned(theme.status.warn.lit()),
                        // Running out of sight is italic alone: the run is news
                        // only when it lands.
                        Mark::Working => {
                            Cow::Owned(Style::color(Color::Basic(39)).adding(Attr::Italic))
                        }
                        // Settled sessions are their colour alone: a glyph would
                        // repeat what `Done`/`Failed` already say. The run landing
                        // is the news, in the emphasis the theme gives news.
                        Mark::Done => Cow::Borrowed(&theme.emphasis),
                        Mark::Failed => Cow::Borrowed(&theme.status.err),
                        Mark::Plain => Cow::Borrowed(&theme.muted),
                    },
                };
                let label = if asking {
                    format!("? {}", session.name)
                } else {
                    session.name.clone()
                };
                self.paint.span(style.as_ref(), label)
            })
            .collect();
        let dots = self.paint.span(&theme.muted, icons::ELLIPSIS);
        let ell = dots.width();
        let n = items.len();
        let widths: Vec<usize> = items.iter().map(Span::width).collect();
        // What the window would take on the row, the `…` a dropped end leaves
        // behind included.
        let fits = |lo: usize, hi: usize| {
            widths[lo..=hi].iter().sum::<usize>()
                + (hi - lo) * sep
                + if lo > 0 { ell + sep } else { 0 }
                + if hi + 1 < n { sep + ell } else { 0 }
                <= strip
        };
        let (mut lo, mut hi) = (0, n - 1);
        while !fits(lo, hi) && (lo < front || hi > front) {
            let quiet = |at: usize| self.sessions[at].mark.quiet();
            let (left, right) = (
                (lo < front).then(|| quiet(lo)),
                (hi > front).then(|| quiet(hi)),
            );
            // A quiet end drops before a marked one; of two alike, the one
            // farther from the front. A tie goes right (older checkouts stay).
            let drop_right = match (left, right) {
                (Some(true), Some(false)) => false,
                (Some(false), Some(true)) => true,
                (None, _) => true,
                (_, None) => false,
                _ => hi - front >= front - lo,
            };
            if drop_right {
                hi -= 1;
            } else {
                lo += 1;
            }
        }
        let mut spans: Vec<Span<'static>> = Vec::new();
        let mut sessions: Vec<(usize, std::ops::Range<usize>)> = Vec::new();
        let mut x = 0;
        if lo > 0 {
            spans.push(dots.clone());
            spans.push(self.session_sep.clone());
            x += ell + sep;
        }
        for (i, item) in items.into_iter().enumerate().take(hi + 1).skip(lo) {
            if i > lo {
                spans.push(self.session_sep.clone());
                x += sep;
            }
            let w = widths[i];
            let start = x.min(strip);
            let end = (x + w).min(strip);
            if start < end {
                sessions.push((i, start..end));
            }
            x += w;
            spans.push(item);
        }
        if hi + 1 < n {
            spans.push(self.session_sep.clone());
            spans.push(dots);
        }
        // A front session too long for its share folds itself here rather
        // than eating the parts beside it.
        let mut clipped = screen::clip_line(&Line::from(spans), strip).spans;
        let width = spans_width(&clipped);
        let mut hit = SessionHit {
            place: statusline::Place::Bottom,
            row: 0,
            strip: 0..width,
            sessions,
        };
        if let Some([left, right]) = wrap {
            hit.shift(left.width(), width + pad);
            hit.strip = 0..width + pad;
            clipped.insert(0, left);
            clipped.push(right);
        }
        (clipped, hit)
    }

    /// The bar's rows, one per layout line. The only place an expired flash
    /// is dropped: every frame passes through here. A flash under the
    /// pointer does not expire; its time starts over once the pointer leaves.
    pub(super) fn statusline_lines(
        &mut self,
        facts: &Facts,
        width: usize,
        session: &std::path::Path,
    ) -> (Vec<StatuslineRow>, Vec<StatuslineRow>) {
        let held = self
            .pointer
            .is_some_and(|(col, row)| self.flash_at(col, row).is_some());
        match &mut self.flash {
            Some((_, at)) if held => *at = Instant::now(),
            Some((line, at)) if at.elapsed() >= flash_for(line) => self.flash = None,
            _ => {}
        }
        self.flash_hit = None;
        self.session_hits.clear();
        self.jobs_hits.clear();
        // A script runs off the frame: started here, read back once it says
        // something. What has not answered yet stands as its placeholder.
        // A layout outlives the run that wrote it, and the ceiling does not:
        // a command file may only run where `bash` itself would be offered.
        self.scripts
            .start_due(&self.layout, facts.may_run_scripts, session, width, || {
                facts.json()
            });
        let mut over = Vec::new();
        let mut under = Vec::new();
        for line in &self.layout.lines {
            let (row, hit, sessions, jobs) = self.bar_row(line, facts, width, session);
            let target = match line.place {
                statusline::Place::Top => &mut over,
                statusline::Place::Bottom => &mut under,
            };
            let at = target.len();
            if let Some(hit) = hit {
                self.flash_hit = Some((line.place, at, hit));
            }
            for mut session_hit in sessions {
                session_hit.place = line.place;
                session_hit.row = at;
                self.session_hits.push(session_hit);
            }
            for range in jobs {
                self.jobs_hits.push((line.place, at, range));
            }
            target.push(row);
        }
        (over, under)
    }

    // The right side keeps up to half a row too narrow for both; the left
    // folds its checkouts, then is cut. With the row, the columns of the side
    // holding a flash shown, and its page action's columns when present.
    fn bar_row(
        &self,
        line: &statusline::Line,
        facts: &Facts,
        width: usize,
        session: &std::path::Path,
    ) -> (
        StatuslineRow,
        Option<FlashHit>,
        Vec<SessionHit>,
        Vec<std::ops::Range<usize>>,
    ) {
        let left = self.pieces(&line.left, facts, session);
        let right = self.pieces(&line.right, facts, session);
        let sep = match &line.sep {
            Some(t) => self.text(&t.text, &t.style).unwrap_or_default(),
            None => vec![self.session_sep.clone()],
        };
        let gap = if left.is_empty() || right.is_empty() {
            0
        } else {
            GAP
        };
        let lmin = self.fixed(&left, &sep);
        let (lw, rw) = (self.natural(&left, &sep), self.natural(&right, &sep));
        let area = Rect::new(0, 0, width as u16, 1);
        let rroom = if lw + gap + rw <= width {
            rw
        } else {
            let [_, _, unused] = RowLayout::horizontal([
                Constraint::Length(lmin.min(u16::MAX as usize) as u16),
                Constraint::Length(gap as u16),
                Constraint::Fill(1),
            ])
            .areas(area);
            let [half, _] =
                RowLayout::horizontal([Constraint::Ratio(1, 2), Constraint::Fill(1)]).areas(area);
            rw.min(unused.width.max(half.width) as usize)
        };
        let [left_area, _, right_area] = RowLayout::horizontal([
            Constraint::Fill(1),
            Constraint::Length(gap as u16),
            Constraint::Length(rroom as u16),
        ])
        .areas(area);
        let lcut = lw > left_area.width as usize;
        let (spans, left_sessions, left_jobs) = self.join(left, left_area.width as usize, &sep);
        let (right, right_sessions, right_jobs) = self.join(right, right_area.width as usize, &sep);
        let [_, right_text] = RowLayout::horizontal([
            Constraint::Fill(1),
            Constraint::Length(spans_width(&right) as u16),
        ])
        .areas(right_area);
        let left_line = Line::from(spans);
        let right_line = Line::from(right);
        let mut sessions = Vec::new();
        let mut jobs = Vec::new();
        for (by, part_sessions, part_jobs) in [
            (left_area.x as usize, left_sessions, left_jobs),
            (right_text.x as usize, right_sessions, right_jobs),
        ] {
            for mut session_hit in part_sessions {
                session_hit.shift(by, usize::MAX);
                sessions.push(session_hit);
            }
            for mut range in part_jobs {
                if shift_range(&mut range, by, usize::MAX) {
                    jobs.push(range);
                }
            }
        }
        let shown = self.flash.is_some();
        let mut hit = (shown && holds_flash(&line.left))
            .then(|| FlashHit::of(&left_line.spans, left_area.x as usize, lcut));
        let mut text = left_line.clone();
        if !right_line.spans.is_empty() {
            // Only the selection's text needs spaces; the widgets use Rects.
            text.spans.push(Span::raw(
                " ".repeat((right_text.x as usize).saturating_sub(text.width())),
            ));
            if shown && holds_flash(&line.right) {
                hit = Some(FlashHit::of(
                    &right_line.spans,
                    right_text.x as usize,
                    rw > right_area.width as usize,
                ));
            }
            text.spans.extend(right_line.spans.clone());
        }
        (
            StatuslineRow {
                line: text,
                parts: [(left_area, left_line), (right_text, right_line)],
            },
            hit,
            sessions,
            jobs,
        )
    }

    // What the row draws in this place, in order. A condition adds its items
    // here rather than inside a piece, so the line's own separator still
    // stands between them.
    fn pieces<'a>(
        &self,
        items: &'a [Item],
        facts: &Facts,
        session: &std::path::Path,
    ) -> Vec<Piece<'a>> {
        static PLAIN: LazyLock<SessionStatus> = LazyLock::new(SessionStatus::default);
        let sessions = |status: &'a SessionStatus| {
            self.has_session_strip()
                .then_some(Piece::Sessions(status, facts.team_view))
        };
        let mut pieces = Vec::new();
        for item in items {
            match item {
                Item::Field(Field::Sessions) => pieces.extend(sessions(&PLAIN)),
                Item::Styled(s) if s.field == Field::Sessions => pieces.extend(sessions(&s.status)),
                Item::Field(Field::Jobs)
                | Item::Styled(statusline::Styled {
                    field: Field::Jobs, ..
                }) => pieces.extend(self.spans(item, facts, session).map(Piece::Jobs)),
                Item::Group(g) => {
                    pieces.extend(self.group_items(&g.group, facts, session).map(Piece::Spans));
                }
                Item::Condition(c) if self.keeps(c, facts, session) => {
                    pieces.extend(self.pieces(&c.items, facts, session));
                }
                Item::Condition(_) => {}
                item => pieces.extend(self.spans(item, facts, session).map(Piece::Spans)),
            }
        }
        pieces
    }

    // Whether a condition's field answers as the condition asks: `unless`
    // waits for silence, `when` for a word.
    fn keeps(&self, c: &statusline::Condition, facts: &Facts, session: &std::path::Path) -> bool {
        let silent = self.silent(c.field, facts, session);
        match c.keeps {
            statusline::Kept::Silent => silent,
            statusline::Kept::Speaking => !silent,
        }
    }

    // Whether a field has nothing to say this frame: what a condition reads,
    // off the same facts the field draws from.
    fn silent(&self, field: Field, facts: &Facts, session: &std::path::Path) -> bool {
        match field {
            Field::Sessions => !self.has_session_strip(),
            Field::TeamView => !facts.team_view,
            field => self.spans(&Item::Field(field), facts, session).is_none(),
        }
    }

    // A lone session draws nothing: `workspace` and `branch` already name it,
    // and a strip of one says no more than they do.
    fn has_session_strip(&self) -> bool {
        self.sessions.len() > 1 && self.sessions.iter().any(|t| t.mark == Mark::Front)
    }

    // One item other than the checkouts, a group or a condition: None when it
    // has nothing to say.
    fn spans(
        &self,
        item: &Item,
        facts: &Facts,
        session: &std::path::Path,
    ) -> Option<Vec<Span<'static>>> {
        let (field, look) = match item {
            Item::Field(part) if part.is_part() => {
                let text = self.value(*part, facts)?;
                return Some(crate::status::painted(&text, &self.paint).spans);
            }
            Item::Field(part) => (*part, &MUTED),
            Item::Styled(s) => (s.field, &s.style),
            Item::Text(t) => return self.text(&t.text, &t.style),
            Item::Script(s) => {
                let answer = self.scripts.shown(s, session);
                let spans = self.script_spans(&answer, &s.style);
                return (!spans.is_empty()).then_some(spans);
            }
            Item::Group(_) | Item::Condition(_) => return None,
        };
        match field {
            Field::Flash if self.flash.is_none() && !facts.alerts.is_empty() => {
                let alerts = facts.alerts.join(icons::PART_SEP);
                Some(vec![self.paint.span(&self.paint.theme.status.err, alerts)])
            }
            Field::Jobs => {
                let label = facts.jobs_label.as_deref()?;
                let default = if self.jobs_open {
                    Look::Tone(Tone::Heading)
                } else if facts.jobs.back > 0 {
                    Look::Tone(Tone::Emphasis)
                } else {
                    MUTED
                };
                let look = if matches!(item, Item::Field(_)) {
                    &default
                } else {
                    look
                };
                self.text(label, look)
            }
            Field::Branch => {
                let branch = &facts.git.as_ref()?.branch;
                self.text(branch, look)
            }
            Field::Diff => self.diff_spans(facts.git.as_ref()?),
            _ => self.text(&self.value(field, facts)?, look),
        }
    }

    // Items joined with nothing between. The whole goes when it holds parts and
    // none of them had anything to say: its labels would stand alone. A
    // condition lays out exactly as a group does, so it opens here.
    fn group_items(
        &self,
        items: &[Item],
        facts: &Facts,
        session: &std::path::Path,
    ) -> Option<Vec<Span<'static>>> {
        let (mut spans, mut parts, mut said) = (Vec::new(), 0, 0);
        for item in items {
            let got = match item {
                Item::Condition(c) if self.keeps(c, facts, session) => {
                    self.group_items(&c.items, facts, session)
                }
                Item::Condition(_) => None,
                item => self.spans(item, facts, session),
            };
            if matches!(
                item,
                Item::Field(_) | Item::Styled(_) | Item::Script(_) | Item::Condition(_)
            ) {
                parts += 1;
                said += usize::from(got.is_some());
            }
            spans.extend(got.into_iter().flatten());
        }
        (!spans.is_empty() && (parts == 0 || said > 0)).then_some(spans)
    }

    // What changed, in the diff's own two colours; nothing while the worktree
    // is clean.
    fn diff_spans(&self, git: &statusline::Git) -> Option<Vec<Span<'static>>> {
        let paint = &self.paint;
        let (has_added, has_removed) = (git.added > 0, git.removed > 0);
        if !has_added && !has_removed {
            return None;
        }
        let mut spans = Vec::new();
        if has_added {
            spans.push(paint.span(&paint.theme.diff.add, format!("+{}", git.added)));
        }
        if has_added && has_removed {
            spans.push(paint.span(&paint.theme.muted, "/"));
        }
        if has_removed {
            spans.push(paint.span(&paint.theme.diff.del, format!("-{}", git.removed)));
        }
        Some(spans)
    }

    // What the screen itself has to say for a field: a flash it holds. Every
    // other field is the facts'.
    fn value(&self, field: Field, facts: &Facts) -> Option<String> {
        match field {
            Field::Flash => Some(self.flash.as_ref()?.0.clone()),
            field => facts.value(field),
        }
    }

    fn text(&self, text: &str, look: &Look) -> Option<Vec<Span<'static>>> {
        (!text.is_empty()).then(|| {
            vec![
                self.paint
                    .span(self.tone(look).as_ref(), text.replace('\n', " ")),
            ]
        })
    }

    // A script writes its own colours: the SGR runs it printed colour its text,
    // over the item's own style. With colour off the runs drop.
    fn script_spans(&self, answer: &str, look: &Look) -> Vec<Span<'static>> {
        let base = match self.paint.color {
            true => crate::sgr::style_to_ratatui(self.tone(look).as_ref()),
            false => ratatui::style::Style::default(),
        };
        sgr_spans(answer, base, self.paint.color)
    }

    fn tone<'a>(&'a self, look: &'a Look) -> std::borrow::Cow<'a, pi_store::theme::Style> {
        let theme = &self.paint.theme;
        let named = |tone: Tone| match tone {
            Tone::Muted => &theme.muted,
            Tone::Heading => &theme.heading,
            Tone::Emphasis => &theme.emphasis,
            Tone::Code => &theme.code,
            Tone::Input => &theme.input,
            Tone::Ok => &theme.status.ok,
            Tone::Err => &theme.status.err,
            Tone::Add => &theme.diff.add,
            Tone::Del => &theme.diff.del,
        };
        use std::borrow::Cow;
        match look {
            Look::Style(style) => Cow::Borrowed(style),
            Look::Tone(tone) => Cow::Borrowed(named(*tone)),
            // `adding` builds a fresh style: its SGR memo must not keep the
            // theme's rendering, which has no such attribute in it.
            Look::Toned { tone, sgr } => {
                Cow::Owned(sgr.iter().fold(named(*tone).clone(), |style, attr| {
                    match style.sgr.contains(attr) {
                        true => style,
                        false => style.adding(attr.clone()),
                    }
                }))
            }
        }
    }

    // The width a side takes with its checkouts folded away entirely.
    fn fixed(&self, pieces: &[Piece<'_>], sep: &[Span<'static>]) -> usize {
        let seps = pieces.len().saturating_sub(1) * spans_width(sep);
        let spans: usize = pieces
            .iter()
            .map(|p| match p {
                Piece::Spans(s) | Piece::Jobs(s) => spans_width(s),
                Piece::Sessions(..) => 0,
            })
            .sum();
        spans + seps
    }

    // The width a side takes with every checkout shown.
    fn natural(&self, pieces: &[Piece<'_>], sep: &[Span<'static>]) -> usize {
        let sessions = pieces
            .iter()
            .find_map(|p| match p {
                Piece::Sessions(status, team_view) => {
                    let (_, hit) = self.sessions_strip_with_hits(usize::MAX, status, *team_view);
                    Some(hit.strip.end)
                }
                Piece::Spans(_) | Piece::Jobs(_) => None,
            })
            .unwrap_or(0);
        self.fixed(pieces, sep) + sessions
    }

    fn join(
        &self,
        pieces: Vec<Piece<'_>>,
        team: usize,
        sep: &[Span<'static>],
    ) -> (
        Vec<Span<'static>>,
        Vec<SessionHit>,
        Vec<std::ops::Range<usize>>,
    ) {
        let strip = team.saturating_sub(self.fixed(&pieces, sep));
        let mut spans = Vec::new();
        let mut sessions = Vec::new();
        let mut jobs = Vec::new();
        for (i, piece) in pieces.into_iter().enumerate() {
            if i > 0 {
                spans.extend_from_slice(sep);
            }
            match piece {
                Piece::Spans(s) => spans.extend(s),
                Piece::Jobs(s) => {
                    let base = spans_width(&spans);
                    let w = spans_width(&s);
                    let mut range = 0..w;
                    if shift_range(&mut range, base, team) {
                        jobs.push(range);
                    }
                    spans.extend(s);
                }
                Piece::Sessions(status, team_view) => {
                    let base = spans_width(&spans);
                    let (session_spans, mut hit) =
                        self.sessions_strip_with_hits(strip, status, team_view);
                    hit.shift(base, team);
                    if !hit.strip.is_empty() {
                        sessions.push(hit);
                    }
                    spans.extend(session_spans);
                }
            }
        }
        if spans_width(&spans) <= team {
            return (spans, sessions, jobs);
        }
        let ellipsis = self.paint.span(&self.paint.theme.muted, icons::ELLIPSIS);
        match team {
            0 => return (Vec::new(), Vec::new(), Vec::new()),
            1 => return (vec![ellipsis], Vec::new(), Vec::new()),
            _ => {}
        }
        let cut_limit = team.saturating_sub(ellipsis.width());
        sessions.retain_mut(|hit| {
            hit.shift(0, cut_limit);
            !hit.strip.is_empty()
        });
        jobs.retain_mut(|range| shift_range(range, 0, cut_limit));
        (
            screen::cut(&Line::from(spans), team, Some(ellipsis)).spans,
            sessions,
            jobs,
        )
    }
}

// Whether a side's items name the flash, in a group or not.
fn holds_flash(items: &[Item]) -> bool {
    items.iter().any(|item| match item {
        Item::Field(part) => *part == Field::Flash,
        Item::Styled(s) => s.field == Field::Flash,
        Item::Group(g) => holds_flash(&g.group),
        Item::Condition(c) => holds_flash(&c.items),
        Item::Text(_) | Item::Script(_) => false,
    })
}

// A script's answer split at its SGR runs: each text it printed, and the
// parameters of the run that follows — absent when nothing closed one.
fn sgr_runs(answer: &str) -> Vec<(String, Option<String>)> {
    let mut out = Vec::new();
    let mut text = String::new();
    let mut open: Option<pi_store::text::Escape> = None;
    let mut run = String::new();
    for c in answer.chars() {
        if pi_store::text::escaping(&mut open, c) {
            run.push(c);
            if open.is_none() {
                if let Some(params) = sgr_params(&run) {
                    out.push((std::mem::take(&mut text), Some(params)));
                }
                run.clear();
            }
            continue;
        }
        if !c.is_control() {
            text.push(c);
        }
    }
    out.push((text, None));
    out
}

// The parameters of an `ESC [ … m` run: the only escape the row obeys.
fn sgr_params(run: &str) -> Option<String> {
    let params = run.strip_prefix("\x1b[")?.strip_suffix('m')?;
    params
        .chars()
        .all(|c| c.is_ascii_digit() || c == ';')
        .then(|| params.to_string())
}

// A script's answer as spans: its SGR runs colour the text after them in the
// same vocabulary a theme writes.
pub(super) fn sgr_spans(
    answer: &str,
    base: ratatui::style::Style,
    colored: bool,
) -> Vec<Span<'static>> {
    let mut out: Vec<Span<'static>> = Vec::new();
    let mut style = base;
    for (text, params) in sgr_runs(answer) {
        if !text.is_empty() {
            out.push(Span::styled(text, style));
        }
        if let Some(params) = params.filter(|_| colored) {
            style = match params.as_str() {
                // A bare reset returns to the item's own colour, not the
                // terminal's default.
                "" | "0" => base,
                // Each run adds to the one before: `ESC[1m` then `ESC[31m`
                // keeps the bold.
                params => crate::sgr::parse_sgr(params, style),
            };
        }
    }
    // The answer's own edges are not part of it: a leading or trailing blank
    // would otherwise hold the row's space without drawing anything.
    if let Some(first) = out.first_mut() {
        first.content = first.content.trim_start().to_string().into();
    }
    if let Some(last) = out.last_mut() {
        last.content = last.content.trim_end().to_string().into();
    }
    out.retain(|span| !span.content.is_empty());
    out
}

fn spans_width(spans: &[Span<'_>]) -> usize {
    spans.iter().map(Span::width).sum()
}
