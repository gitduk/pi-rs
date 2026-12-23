//! One frame: the history window over the transcript or the page that is
//! up, the menu, the bar and the editor, laid bottom-up and drawn.

use pi_core::core::session::Session;
use pi_store::statusline::Place;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::text::Line;
use ratatui::widgets::{Block, Borders, TableState};

use super::Ui;
use super::browse::{PageInput, PageLayout};
use super::call::{self, drawn, pending_line};
use super::menu::MenuEntry;
use super::mouse::{Pane, Regions, Target, row_in};
use super::row::{Row, count};
use super::screen::{self, Rows};
use super::scrollback::{Piece, ScrollbackRows, body};
use super::search::{self, Anchor, Laid, Spot};
use super::statusline::Facts;
use super::view::{Scroll, StreamKind, View, remember_first_ask};
use crate::render;
use crate::render::Paint;
use pi_core::core::question::{Asker, Part, Question};
use pi_store::icons;
use pi_store::keys::{Action, Layers};

struct EditorFirefly {
    halo: Vec<(u16, u16, ratatui::style::Style)>,
    dot_x: u16,
    dot_y: u16,
    dot: &'static str,
    dot_fg: ratatui::style::Color,
}

fn rand01(mut x: u64) -> f64 {
    x = x.wrapping_add(0x9e37_79b9_7f4a_7c15);
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^= x >> 31;
    (x >> 11) as f64 / ((1u64 << 53) as f64)
}

fn firefly_pos(work: &super::view::Work, width: usize, height: usize) -> (f64, f64, f64) {
    const SEG_SECS: f64 = 1.6;
    const MIN_SPEED: f64 = 14.0;
    const MAX_SPEED: f64 = 38.0;
    let t = work.since.elapsed().as_secs_f64();
    let seed = work.seed;
    let norm = ((work.input_chars as f64).max(1.0).ln() / 2000.0_f64.ln()).clamp(0.0, 1.0);
    let speed_cap = MIN_SPEED + norm * (MAX_SPEED - MIN_SPEED);
    // Quintic smootherstep peaks at slope 1.875: cap each hop distance so
    // peak horizontal speed stays within `speed_cap`.
    let max_hop = speed_cap * SEG_SECS / 1.875;
    let lo = 2.0_f64.min(width.saturating_sub(1) as f64 * 0.5);
    let hi = (width.saturating_sub(2) as f64).max(lo);
    let h_max = (height.saturating_sub(1)) as f64;

    let next_x = |from: f64, seg: u64| {
        let dir = if rand01(seed ^ seg.wrapping_mul(0x517c_c1b7_2722_0a95)) < 0.5 {
            -1.0
        } else {
            1.0
        };
        let r = rand01(seed ^ seg.wrapping_mul(0x9e37_79b9_7f4a_7c15));
        // Continuous quartic inverse-CDF curve (`r^4`): naturally concentrates
        // probability near rest/low speed with a long tail up to `max_hop`.
        let raw = from + dir * r.powi(4) * max_hop;
        // Reflect cleanly off the input edges like a trapped firefly.
        let bounced = if raw < lo {
            lo + (lo - raw)
        } else if raw > hi {
            hi - (raw - hi)
        } else {
            raw
        };
        bounced.clamp(lo, hi)
    };
    let next_y = |seg: u64| {
        if h_max <= 0.0 {
            0.0
        } else {
            rand01(seed ^ seg.wrapping_mul(5).wrapping_add(1)) * h_max
        }
    };

    let phase = t / SEG_SECS;
    let k = phase.floor() as u64;
    let mut seg = work.firefly.get();
    if !seg.init {
        let start_x = lo + rand01(seed ^ 3) * (hi - lo);
        seg = super::view::FireflySeg {
            k: 0,
            x0: start_x,
            x1: next_x(start_x, 1),
            y0: next_y(0),
            y1: next_y(1),
            init: true,
        };
    }
    while seg.k < k {
        seg.k += 1;
        seg.x0 = seg.x1;
        seg.x1 = next_x(seg.x0, seg.k + 1);
        seg.y0 = seg.y1;
        seg.y1 = next_y(seg.k + 1);
    }
    work.firefly.set(seg);

    let u = phase.fract();
    let s = u * u * u * (u * (u * 6.0 - 15.0) + 10.0);
    let flutter = (t * 5.2 + rand01(seed ^ 17) * std::f64::consts::TAU).sin() * 0.35;
    let cx = (seg.x0 + (seg.x1 - seg.x0) * s + flutter).clamp(lo, hi);
    let cy = if h_max <= 0.0 {
        0.0
    } else {
        (seg.y0 + (seg.y1 - seg.y0) * s).clamp(0.0, h_max)
    };
    let wave = 0.5 + 0.5 * (t * 2.1 + rand01(seed ^ 99) * std::f64::consts::TAU).sin();
    let pulse = 0.25 + 0.75 * wave * wave;
    (cx, cy, pulse)
}

// Rows kept between the pick and the list's edge while it scrolls, so what
// comes next is in sight before the pick reaches it.
const MENU_PADDING: usize = 2;

// A surface that spaced itself takes no section spacing on top.
fn scrollback_rows<'a>(view: &'a View, paint: &'a Paint, width: usize) -> ScrollbackRows<'a> {
    if view.surface.team_feed {
        ScrollbackRows::self_spaced(&view.surface.scrollback, paint, width)
    } else {
        ScrollbackRows::new(&view.surface.scrollback, paint, width)
    }
}

impl Ui {
    pub(super) fn flush(&mut self, session: &Session, view: &mut View) {
        // The size the terminal has, not the one the last event reported: a
        // frame laid out for the old size draws nothing when the two differ.
        self.screen.measure();
        if self.drawn_width != self.screen.width() {
            self.reflow_page(view);
        }
        self.pin_selection(view);
        self.repaint(view, session);
        view.surface.set_show_thinking(self.show_thinking);
        // Asked once a frame: the list and the hint are one answer, and asking
        // for the menu again below ran the same follow twice.
        let (menu, hint) = self.assistance().into_parts();
        if self.background_focus.is_some() && (self.reading() || !menu.is_empty()) {
            self.leave_background();
        }
        let width = self.screen.width();
        let rewind = self.rewind_follow(view, &menu);
        let paged = self.read.is_some();
        let text = self.page_lines();
        // The group live calls fold into, when it's the last scrollback
        // row: theirs to draw, so the live block leaves them alone.
        let last = view.surface.scrollback.len().checked_sub(1);
        let row_holds = view.surface.scrollback.last().is_some_and(Row::is_steps);
        let now = std::time::Instant::now();
        let mut pending = if row_holds {
            call::pending(&view.state.tools, now)
        } else {
            Vec::new()
        };
        if self
            .copied
            .as_ref()
            .is_some_and(|at| at.elapsed() >= super::FLASH)
        {
            self.copied = None;
        }
        let partial = view.surface.stream.reasoning();
        let mut live_thought = (self.show_thinking
            && view.surface.stream.kind == StreamKind::Reasoning
            && !partial.trim().is_empty())
        .then_some(view.surface.folds.streaming)
        .flatten()
        .and_then(|id| {
            view.surface
                .scrollback
                .iter()
                .rposition(|r| r.holds_block(id))
                .map(|idx| (idx, (id, Row::reasoning_line(partial, &self.paint))))
        });
        for (idx, row) in view.surface.scrollback.iter_mut().enumerate() {
            // Only the last row takes them, and only the last row can be the
            // summary they belong to: any other is handed nothing.
            let flight = if Some(idx) == last {
                std::mem::take(&mut pending)
            } else {
                Vec::new()
            };
            let thought = live_thought
                .take_if(|(at, _)| *at == idx)
                .map(|(_, thought)| thought);
            let hovered = self.hovered_scrollback.filter(|h| h.0 == idx).map(|h| h.1);
            row.update_live(hovered, self.spinner, flight, thought);
        }
        let (live, live_targets, tool_ids) = self.live_block(view, row_holds, now);
        self.tool_rows = tool_ids;

        let hovered_command = self.pointer.and_then(|(_, row)| {
            self.command_at(row)
                .map(|id| call::CommandRow::BackgroundCommand { id, back: false })
                .or(self.earlier_at(row).map(call::CommandRow::Earlier))
        });
        let open = self.background_open.as_ref();
        let (mut executions, mut command_rows) = if self.jobs_open {
            // Lines past the terminal's height are cut later: don't build them.
            let shown = if self.background_focus.is_none() {
                let cap = self.screen.area().height as usize;
                &self.executions[..self.executions.len().min(cap)]
            } else {
                &self.executions
            };
            call::background_lines(shown, hovered_command, open, &self.paint, width)
        } else {
            (Vec::new(), Vec::new())
        };
        // The row the keys act on wears the input's band.
        for (line, row) in executions.iter_mut().zip(&command_rows) {
            if matches!(row, call::CommandRow::BackgroundCommand { id, .. } if Some(*id) == self.background_focus)
                && let Some(band) = self.band
            {
                *line = screen::banded(std::mem::take(line), band);
            }
        }
        remember_first_ask(view, session);
        let mut facts = Facts::of(
            session,
            view,
            self.git.clone(),
            self.sessions.clone(),
            &self.every_command,
            self.services.clone(),
        );
        if self.team_unsaved.is_some() {
            facts.alerts.push("team not saved".into());
        }
        if let Some(cost) = self.team_cost
            && let Some(s) = &mut facts.session
        {
            s.spent.cost = cost;
        }
        let dir = self.lists.store.session_dir(session.root(), session.id());
        let (over_rows, bar_rows) = self.statusline_lines(&facts, width, &dir);
        let over_lines: Vec<_> = over_rows.iter().map(|row| row.line.clone()).collect();
        let mut bar: Vec<_> = bar_rows.iter().map(|row| row.line.clone()).collect();
        let (input, caret) = self.input_view(width, hint.as_deref());
        // A question heads its options, and stays up over words that match
        // none of them, since those answer it too; a command's list hides it.
        let picking = menu.iter().all(|e| matches!(e, MenuEntry::Pick { .. }));
        let mut asked: Vec<Line<'static>> = match self.questions.first() {
            Some(q) if picking && !self.reading() => {
                let layers = self.layers_with(session.is_running(), !menu.is_empty());
                screen::fit(&self.question_head(q, width, layers), width)
            }
            _ => Vec::new(),
        };
        let area = self.screen.area();
        // Only the normal frame determines the transcript's viewport.
        let panes = [
            Pane::Editor(input.len()),
            Pane::Statusline {
                place: Place::Bottom,
                rows: self.layout.rows(Place::Bottom),
            },
            Pane::Panel {
                asked: asked.len(),
                menu: menu.len(),
            },
            Pane::Statusline {
                place: Place::Top,
                rows: self.layout.rows(Place::Top),
            },
            Pane::Executions(executions.len()),
        ];
        let transcript = Regions::layout(area, &panes);
        let page = paged.then(|| {
            let input = if self.editor.is_empty()
                && self.images.is_empty()
                && menu.is_empty()
                && !self.search_typing()
            {
                PageInput::Empty
            } else {
                PageInput::Editing
            };
            PageLayout::of(
                transcript,
                text.iter().map(screen::Piece::height).sum(),
                input,
                self.layout.rows(Place::Top) > 0,
            )
        });
        let mut regions = page
            .as_ref()
            .map_or(transcript, |page| page.regions(transcript));
        for row in view.surface.scrollback.iter_mut() {
            row.prepare_layout(&self.paint, width, transcript.history.height as usize);
        }
        if self.search_due() {
            let laid: Vec<Laid> = scrollback_rows(view, &self.paint, width)
                .indexed()
                .map(|(piece, idx)| {
                    let line = match &piece {
                        Piece::Row { line, .. } => *line,
                        Piece::Live(_) => 0,
                    };
                    Laid::of(Spot::Row(idx, line), screen::Piece::pieces(piece))
                })
                .chain(
                    live.iter()
                        .enumerate()
                        .map(|(i, l)| Laid::of(Spot::Live(i), screen::fit(l, width))),
                )
                .chain(
                    text.iter()
                        .enumerate()
                        .map(|(n, l)| Laid::of(Spot::Text(n), screen::Piece::pieces(l.clone()))),
                )
                .collect();
            self.search_answer(view, &laid);
        }
        asked.truncate(regions.asked.height as usize);
        // A hidden selection must never receive destructive keys.
        let focus_row = self.background_focus.and_then(|id| {
            command_rows.iter().position(
                |row| matches!(row, call::CommandRow::BackgroundCommand { id: row_id, .. } if *row_id == id),
            )
        });
        let command_top = focus_row.map_or(0, |at| {
            let id = self.background_focus.expect("a focused row");
            let end = command_rows
                .iter()
                .enumerate()
                .skip(at + 1)
                .find(|(_, row)| {
                    matches!(row, call::CommandRow::BackgroundCommand { id: other, .. } if *other != id)
                })
                .map_or(command_rows.len(), |(at, _)| at);
            end.saturating_sub(regions.executions.height as usize)
                .min(at)
        });
        executions.drain(..command_top.min(executions.len()));
        command_rows.drain(..command_top.min(command_rows.len()));
        executions.truncate(regions.executions.height as usize);
        command_rows.truncate(regions.executions.height as usize);
        let focus_shown = focus_row
            .is_some_and(|at| at.saturating_sub(command_top) < regions.executions.height as usize);
        self.command_rows = command_rows;
        if self.background_focus.is_some() && !focus_shown {
            self.leave_background();
        }
        bar.truncate(regions.statusline.height as usize);
        // A paste taller than the terminal keeps the caret's row in view.
        let editor_h = regions.editor.height as usize;
        let editor_top = (caret.0 as usize + 1).saturating_sub(editor_h);
        let input_view: Vec<Line<'static>> =
            input.into_iter().skip(editor_top).take(editor_h).collect();
        let caret_in_view = (caret.0 as usize).saturating_sub(editor_top);
        self.search_land(view, &regions);
        if let Some(at) = rewind {
            self.land_at(view, at, &regions);
        }
        let Scroll { by: scroll, top } = *self.window_mut(view);
        // A line a click answers on is lit under the pointer, as a fold's
        // own line is.
        let lit = self.lit_text();
        let ruled = self.on_closer();
        let bold = lit.filter(|_| self.paint.color);
        let paint = &self.paint;
        let text_stream = text.into_iter().enumerate().map(move |(at, mut line)| {
            if bold == Some(at) {
                paint.lit_spans(&mut line.line.spans);
            }
            (Piece::Live(line), Target::Text(at))
        });
        let scrollback = scrollback_rows(view, &self.paint, width)
            .indexed()
            .map(|(item, idx)| {
                let line = match &item {
                    Piece::Row { line, .. } => *line,
                    Piece::Live(_) => 0,
                };
                (item, Target::Scrollback(idx, line))
            });

        let live_stream = live.iter().enumerate().map(move |(i, s)| {
            let target = live_targets[i];
            // In hand already, and the window takes it as it is.
            (
                Piece::Live(screen::Ready {
                    line: s.clone(),
                    width,
                    prefix: None,
                }),
                target,
            )
        });

        // The `top` a window opens on, from the anchor that names it.
        let top_of = |a: Anchor| (move |t: &Target| Spot::of(*t).cmp(&Some(a.spot)), a.rows);
        let at = top.map(top_of);
        let under = view.surface.scroll.top.map(top_of);
        let (mut background, background_scroll) = screen::window_tagged(
            scrollback.chain(live_stream),
            transcript.history.height as usize,
            view.surface.scroll.by,
            under,
            usize::MAX,
        );
        let mut output_at = None;
        let (tagged_rows, scroll, below) = match page {
            Some(page) => {
                let (mut text, scroll) = screen::window_tagged(
                    text_stream,
                    page.body.height as usize,
                    scroll,
                    at,
                    page.max_scroll,
                );
                let mut below = scroll;
                if scroll > 0
                    && let Some(last) = text.last_mut()
                {
                    // Replace the last row without changing the reading window's size.
                    *last = (Line::default(), Target::Gap, 0);
                    regions.gap = Rect {
                        y: page.body.bottom() - 1,
                        height: 1,
                        ..page.body
                    };
                    // The covered row is also unread content.
                    below += 1;
                }
                let team = page.rule.y.saturating_sub(page.surface.y) as usize;
                output_at = Some(team);
                background.truncate(team);
                background.resize(team, (Line::default(), Target::Gap, 0));
                if page.rule.height > 0 {
                    background.push((Line::default(), Target::Rule, 0));
                }
                background.extend(text);
                (background, scroll, below)
            }
            None => (background, background_scroll, background_scroll),
        };

        let mut rows = Vec::with_capacity(tagged_rows.len());
        self.row_targets.clear();
        self.row_of.clear();
        for (row, target, at) in tagged_rows {
            let target = match target {
                Target::Scrollback(idx, line)
                    if at >= view.surface.scrollback[idx].line_height(line, &self.paint, width) =>
                {
                    Target::Separator(idx, line)
                }
                target => target,
            };
            rows.push(row);
            self.row_targets.push(target);
            self.row_of.push(at);
        }
        // Scrolled up or on a hit, the next window opens on this one's top row,
        // so a hit stays found as rows grow under it. Read before the pin takes it.
        let on_hit = self.search_query().is_some_and(|(_, at)| at.is_some());
        let anchored = (scroll > 0 || on_hit)
            .then(|| self.anchor_here(view))
            .flatten();
        if !paged {
            self.pin_ask(view, width, &mut rows);
        }
        self.search_settle();
        // The query marked on the rows a search reads, a page's own.
        let look = self.rat_style(&self.paint.theme.matched);
        let here = self.rat_style(&self.paint.theme.match_current);
        let rows = match self.search_query() {
            Some((query, at)) => {
                let places = self.row_targets.iter().zip(&self.row_of);
                rows.into_iter()
                    .zip(places)
                    .map(|(row, (target, &r))| {
                        if paged && !matches!(target, Target::Text(_)) {
                            return row;
                        }
                        let current = at
                            .filter(|h| Spot::of(*target) == Some(h.at.spot) && r == h.at.row)
                            .map(|h| h.k);
                        search::marked(row, query, current, look, here)
                    })
                    .collect()
            }
            None => rows,
        };
        // Each readable stretch's rows are selected under the one above, at
        // its full height; the order is `readable`'s.
        let stretches = regions.readable();
        self.drawn.clear();
        let bands = [&rows, &executions, &over_lines, &bar];
        for (lines, (_, base)) in bands.into_iter().zip(stretches) {
            self.drawn.resize(base, String::new());
            self.drawn.extend(lines.iter().map(screen::plain));
        }
        self.regions = regions;
        self.reflow_selection(view, width);
        self.drawn_width = width;
        let stamps = self.sent_stamps(view, regions.history);
        let [_, (_, commands_base), (_, over_base), (_, bar_base)] = stretches;
        let (rows, executions, over_lines, bar) = match &self.selection {
            Some(sel) => (
                super::select::highlight(rows, sel, 0, |at| self.lead(view, at)),
                super::select::highlight(executions, sel, commands_base, |_| 0),
                super::select::highlight(over_lines, sel, over_base, |_| 0),
                super::select::highlight(bar, sel, bar_base, |_| 0),
            ),
            None => (rows, executions, over_lines, bar),
        };

        self.below = if self.background_focus.is_some() {
            0
        } else {
            below
        };
        // Scrolled up, the blank row over the status line says how much is
        // below rather than staying blank.
        let gap = (self.below > 0).then(|| {
            let shine = self
                .pointer
                .is_some_and(|(_, row)| row_in(regions.gap, row).is_some());
            let more = format!("{below} more below");
            Line::from(self.paint.action_hint(shine, more)).centered()
        });

        *self.window_mut(view) = Scroll {
            by: scroll,
            top: anchored,
        };
        let picked = self.list.highlighted(&menu);
        let table = self.menu_table(&menu, picked, regions.menu.width as usize);
        // The picked row wears the input band and `menu.selected` only once
        // the user has stepped onto it (or on a question/search picker).
        let cursor = picked
            .and_then(|_| self.paint.band(&self.paint.theme.prompt.panel.input))
            .map(|band| band.patch(self.rat_style(&self.paint.theme.menu.selected)))
            .unwrap_or_default();

        (self.more_hits, self.page_hits) = self.more_actions(view, regions);
        let flash_body = self.flash_hit.as_ref().and_then(|(place, at, hit)| {
            let strip = regions.strip(*place);
            if *at >= strip.height as usize {
                return None;
            }
            let (line, areas) = hit.more.as_ref()?;
            let body = Rect {
                x: areas.body.x + strip.x,
                y: strip.y + *at as u16,
                ..areas.body
            };
            Some((line.clone(), body))
        });
        let menu_rule = self.over_rule(false);
        let page_rule = self.over_rule(ruled && self.paint.color);
        let rule_areas: Vec<_> = regions
            .history
            .rows()
            .zip(&self.row_targets)
            .filter_map(|(area, target)| matches!(target, Target::Rule).then_some(area))
            .collect();
        // Output moves rows under a still pointer: settle the hover before
        // painting, or the highlight lands on the row it has left.
        let over = self
            .pointer
            .and_then(|(col, row)| self.hovered_row(view, col, row));
        if over != self.hovered_scrollback || self.lit_text() != lit || self.on_closer() != ruled {
            self.hovered_scrollback = over;
            self.redraw = true;
            return;
        }
        let firefly = (regions.editor.height > 0 && regions.editor.width > 0)
            .then(|| self.editor_firefly(view, regions.editor))
            .flatten();
        let redraw = self.screen.draw(area, |frame| {
            frame.render_widget(Rows(&rows), regions.history);
            for (area, line) in &stamps {
                frame.render_widget(line, *area);
            }
            for &area in &rule_areas {
                frame.render_widget(&page_rule, area);
            }
            // While the keys are a page's, the transcript under it steps back so
            // the two do not read as one; a menu that comes with typing does not.
            let dim = ratatui::style::Style::default().add_modifier(ratatui::style::Modifier::DIM);
            if let Some(above) = output_at {
                // Up to the rule, which keeps its colour.
                let transcript = Rect {
                    height: above as u16,
                    ..regions.history
                };
                frame.buffer_mut().set_style(transcript, dim);
            }
            // Under the list, which may lie over the gap row.
            if let Some(gap) = &gap {
                frame.render_widget(gap, regions.gap);
            }
            frame.render_widget(Rows(&executions), regions.executions);
            // The row over the input line and the one under it wear the same
            // paint; the lines always, then the parts over them. A part clears
            // its cells before painting them, so over a selection it is left
            // out: the row's own line already carries its text.
            let parts = |frame: &mut ratatui::Frame,
                         area: Rect,
                         rows: &[super::statusline::StatuslineRow]| {
                for (row_area, row) in area.rows().zip(rows) {
                    for (part, line) in &row.parts {
                        let part = Rect {
                            x: row_area.x + part.x,
                            y: row_area.y,
                            ..*part
                        };
                        frame.render_widget(ratatui::widgets::Clear, part);
                        frame.render_widget(line, part);
                    }
                }
            };
            if !over_rows.is_empty() {
                frame.render_widget(Rows(&over_lines), regions.statusline_top);
            }
            frame.render_widget(Rows(&bar), regions.statusline);
            if self.selection.is_none() {
                if !over_rows.is_empty() {
                    parts(frame, regions.statusline_top, &over_rows);
                }
                parts(frame, regions.statusline, &bar_rows);
            }
            // Drawn last of the pinned rows: the list may cover the gap
            // row and the row over the input line.
            if regions.overlay().height > 0 {
                frame.render_widget(ratatui::widgets::Clear, regions.overlay());
                frame.render_widget(Rows(&asked), regions.asked);
                frame.render_widget(&menu_rule, regions.rule);
                let list = regions.menu;
                // Kept full: ratatui won't pull back an offset that a taller
                // screen or a changed list left past the end.
                let team = list.height as usize;
                let padding = MENU_PADDING.min(team / 2);
                let focus = picked.unwrap_or_else(|| self.list.anchor(&menu));
                let top = self
                    .list
                    .top
                    .min(focus.saturating_sub(padding))
                    .max((focus + padding + 1).saturating_sub(team))
                    .min(menu.len().saturating_sub(team));
                let mut state = TableState::default().with_offset(top).with_selected(picked);
                frame.render_stateful_widget(table.row_highlight_style(cursor), list, &mut state);
                self.list.top = state.offset();
            }
            if let Some((line, body)) = &flash_body {
                frame.render_widget(ratatui::widgets::Clear, *body);
                frame.render_widget(line, *body);
            }
            for &action in &self.more_hits {
                if matches!(
                    self.row_targets
                        .get(action.y.saturating_sub(regions.history.y) as usize),
                    Some(Target::Scrollback(..))
                ) && regions.history.contains((action.x, action.y).into())
                {
                    continue;
                }
                let hovered = self
                    .pointer
                    .is_some_and(|(col, row)| action.contains((col, row).into()));
                frame.render_widget(ratatui::widgets::Clear, action);
                frame.render_widget(self.paint.action_hint(hovered, super::browse::MORE), action);
            }
            // Before the rows, so a span over the band keeps it: the columns the
            // input does not reach carry it too.
            if let Some(band) = self.band {
                frame.buffer_mut().set_style(regions.editor, band);
            }
            if let Some(glow) = &firefly {
                let buf = frame.buffer_mut();
                for &(x, y, bg) in &glow.halo {
                    buf.set_style(Rect::new(x, y, 1, 1), bg);
                }
            }
            frame.render_widget(Rows(&input_view), regions.editor);
            let caret_pos = (!focus_shown && regions.editor.height > 0)
                .then(|| (caret.1, regions.editor.y + caret_in_view as u16));
            if let Some(glow) = &firefly
                && Some((glow.dot_x, glow.dot_y)) != caret_pos
            {
                let cell = &mut frame.buffer_mut()[(glow.dot_x, glow.dot_y)];
                if cell.symbol() == " " {
                    cell.set_symbol(glow.dot);
                    cell.set_fg(glow.dot_fg);
                }
            }
            // The band already says where the keys are: no cursor beside it.
            if let Some(pos) = caret_pos {
                frame.set_cursor_position(pos);
            }
        });
        // A frame drawn blank leaves the screen empty until the next one: lay
        // it out again now, not on the next event, which may be a person's key.
        self.redraw |= redraw;
    }

    // Where a hint for more is drawn, and where a click opens a background
    // command's page: its own `N more` line says so already.
    fn more_actions(&self, view: &View, regions: Regions) -> (Vec<Rect>, Vec<Rect>) {
        let mut row_actions = Vec::new();
        let mut actions = Vec::new();
        let mut pages = Vec::new();
        let row_area = |region: Rect, at: usize| {
            if at >= region.height as usize {
                return None;
            }
            let area = Rect {
                y: region.y + at as u16,
                height: 1,
                ..region
            };
            if !area.intersection(regions.overlay()).is_empty() {
                return None;
            }
            Some(area)
        };
        if !self.reading() {
            for (at, target) in self.row_targets.iter().enumerate() {
                match target {
                    Target::Scrollback(idx, line)
                        if self.row_of.get(at) == Some(&0)
                            && view.surface.scrollback[*idx]
                                .has_more(*line, self.screen.width()) =>
                    {
                        let (text, border) = view.surface.scrollback[*idx].line(
                            *line,
                            &self.paint,
                            self.screen.width(),
                        );
                        let start = border.as_ref().map_or(0, Line::width);
                        let text = super::screen::plain(&text);
                        let indent = text.len() - text.trim_start().len();
                        let action = Rect::new(
                            regions.history.x + (start + indent) as u16,
                            regions.history.y + at as u16,
                            pi_store::text::width(text.trim_start()) as u16,
                            1,
                        )
                        .intersection(regions.history);
                        if action.intersection(regions.overlay()).is_empty() {
                            row_actions.push(action);
                        }
                    }
                    _ => {}
                }
            }
            for (at, target) in self.command_rows.iter().enumerate() {
                let opens = match target {
                    call::CommandRow::Earlier(_) => true,
                    call::CommandRow::BackgroundCommand { back, .. } => *back,
                    call::CommandRow::Under => false,
                };
                if opens
                    && let Some(area) = row_area(
                        Rect {
                            width: regions.executions.width.saturating_sub(1),
                            ..regions.executions
                        },
                        at,
                    )
                {
                    pages.push(area);
                }
            }
        }
        if let Some((place, at, hit)) = &self.flash_hit
            && let Some((_, areas)) = &hit.more
        {
            let strip = regions.strip(*place);
            if *at < strip.height as usize {
                actions.push(Rect {
                    x: areas.action.x + strip.x,
                    y: strip.y + *at as u16,
                    ..areas.action
                });
            }
        }
        actions.extend(row_actions);
        (actions, pages)
    }

    // A prompt's send time in its first screen row's free end, added after
    // `drawn` is read so selection and search never take it for text.
    fn sent_stamps(&self, view: &View, region: Rect) -> Vec<(Rect, Line<'static>)> {
        let now = agent::session::now();
        region
            .rows()
            .zip(&self.row_targets)
            .enumerate()
            .filter_map(|(at, (area, target))| {
                let Target::Scrollback(idx, _) = target else {
                    return None;
                };
                if self.row_of.get(at) != Some(&0) {
                    return None;
                }
                let row = view.surface.scrollback.get(*idx)?;
                let time = render::clock(row.sent()?, now);
                if time.is_empty() {
                    return None;
                }
                let used = Line::raw(self.drawn[at].trim_end()).width() as u16;
                let span = self.paint.span(&self.paint.theme.muted, time);
                let wanted = span.width() as u16;
                let [body, gap, _, stamp] = Layout::horizontal([
                    Constraint::Length(used),
                    Constraint::Length(1),
                    Constraint::Fill(1),
                    Constraint::Length(wanted),
                ])
                .areas(area);
                if body.width != used || gap.width != 1 || stamp.width != wanted {
                    return None;
                }
                let band = row.band(&self.paint).unwrap_or_default();
                Some((stamp, Line::from(span).style(band)))
            })
            .collect()
    }

    // The history rows the window shows, first and last: a first row cut off
    // above shows nothing of itself, so it is not the first.
    fn shown_rows(&self) -> Option<(usize, usize)> {
        let mut shown =
            (self.row_targets.iter().enumerate()).filter_map(|(drawn, target)| match target {
                Target::Scrollback(idx, _) => Some(*idx),
                Target::Separator(idx, _) if drawn > 0 => Some(*idx),
                _ => None,
            });
        let first = shown.next()?;
        Some((first, shown.next_back().unwrap_or(first)))
    }

    // The question heading the rows above the window: the one in force where
    // the window has scrolled to, once no question is on screen to say it.
    fn ask_heading(&self, view: &View) -> Option<usize> {
        let (first, last) = self.shown_rows().unwrap_or((usize::MAX, usize::MAX));
        let newest = (view.surface.scrollback.asks())
            .rev()
            .find(|&ask| ask <= last)?;
        (newest < first).then_some(newest)
    }

    // The question heading the rows above the window, drawn over its top row.
    fn pin_ask(&mut self, view: &View, width: usize, rows: &mut [Line<'static>]) {
        if rows.is_empty() || width < 2 {
            return;
        }
        let Some(ask) = self.ask_heading(view) else {
            return;
        };
        let Some(row) = view.surface.scrollback.get(ask) else {
            return;
        };
        let (body, border) = row.line(0, &self.paint, width);
        let mut pinned = border.unwrap_or_default();
        pinned.spans.extend(body.spans);
        // Cut even when it fits: cutting drops the control bytes a prompt can
        // carry into what a selection copies.
        let cut = pinned.width() > width;
        let ellipsis = cut.then(|| self.paint.span(&self.paint.theme.muted, icons::ELLIPSIS));
        pinned = screen::cut(&pinned, width, ellipsis);
        if let Some(band) = row.band(&self.paint) {
            pinned = screen::banded(pinned, band);
        }
        let under = self.place_at(0);
        rows[0] = pinned;
        self.row_targets[0] = Target::Pin { ask, under };
        self.row_of[0] = 0;
    }

    fn editor_firefly(&self, view: &View, area: Rect) -> Option<EditorFirefly> {
        use pi_store::theme::PaletteColor;
        use ratatui::style::{Color as RColor, Style as RStyle};

        if !self.paint.color || area.width == 0 || area.height == 0 {
            return None;
        }
        let work = view.state.work.as_ref()?;
        let rgb = |color| match color {
            Some(RColor::Rgb(r, g, b)) => Some((r, g, b)),
            _ => None,
        };
        let base_rgb = self.band.and_then(|b| rgb(b.bg)).or(self.tty_bg)?;
        let lerp = |a: u8, b: u8, w: f64| -> u8 {
            (f64::from(b) + (f64::from(a) - f64::from(b)) * w)
                .round()
                .clamp(0.0, 255.0) as u8
        };
        let blend_rgb = |a: (u8, u8, u8), b: (u8, u8, u8), w: f64| {
            (lerp(a.0, b.0, w), lerp(a.1, b.1, w), lerp(a.2, b.2, w))
        };
        let syntax = self.paint.theme.syntax;
        let firefly_rgb = if work.waiting_retry().is_some() {
            rgb(self.rat_style(&self.paint.theme.status.warn).fg)
                .unwrap_or_else(|| PaletteColor::Peach.rgb(syntax))
        } else {
            blend_rgb(
                PaletteColor::Yellow.rgb(syntax),
                PaletteColor::Green.rgb(syntax),
                0.28,
            )
        };

        let (cx, cy, pulse) = firefly_pos(work, area.width as usize, area.height as usize);
        const HALF_X: f64 = 4.0;
        const HALF_Y: f64 = 1.2;
        const MAX_BG: f64 = 0.28;
        let x0 = (cx - HALF_X).floor().max(0.0) as usize;
        let x1 = ((cx + HALF_X).ceil() as usize).min(area.width as usize - 1);
        let y0 = (cy - HALF_Y).floor().max(0.0) as usize;
        let y1 = ((cy + HALF_Y).ceil() as usize).min(area.height as usize - 1);

        let mut halo = Vec::with_capacity((x1 - x0 + 1) * (y1 - y0 + 1));
        for y in y0..=y1 {
            let dy = (y as f64 - cy) / HALF_Y;
            for x in x0..=x1 {
                let dx = (x as f64 - cx) / HALF_X;
                let r2 = dx * dx + dy * dy;
                if r2 >= 1.0 {
                    continue;
                }
                let falloff = (1.0 - r2) * (1.0 - r2);
                let (r, g, b) = blend_rgb(firefly_rgb, base_rgb, falloff * MAX_BG * pulse);
                halo.push((
                    area.x + x as u16,
                    area.y + y as u16,
                    RStyle::new().bg(RColor::Rgb(r, g, b)),
                ));
            }
        }
        let dot_x = area.x + (cx.round() as u16).min(area.width - 1);
        let dot_y = area.y + (cy.round() as u16).min(area.height - 1);
        let (r, g, b) = blend_rgb(firefly_rgb, base_rgb, 0.20 + 0.80 * pulse);
        Some(EditorFirefly {
            halo,
            dot_x,
            dot_y,
            dot: "•",
            dot_fg: RColor::Rgb(r, g, b),
        })
    }

    fn over_rule(&self, lit: bool) -> Block<'static> {
        let color = &self.paint.theme.prompt.color;
        let mut block = Block::default()
            .borders(Borders::TOP)
            .border_style(self.rat_style(color))
            .border_set(ratatui::symbols::border::Set {
                horizontal_top: icons::OVER_RULE,
                ..ratatui::symbols::border::PLAIN
            });
        if lit {
            block = block
                .title_top(Line::from(self.paint.action_hint(true, " click to close ")).centered());
        }
        block
    }

    pub(super) fn input_view(
        &self,
        width: usize,
        hint: Option<&str>,
    ) -> (Vec<Line<'static>>, (u16, u16)) {
        if let Some((line, col)) = self.search_line().filter(|_| self.search_typing()) {
            return (vec![line], (0, col));
        }
        let (mut rows, caret) = self.editor.view(&self.paint, width);
        if let Some(hint) = hint {
            let hint = pi_store::text::clip(hint, width.saturating_sub(caret.1 as usize));
            rows[caret.0 as usize]
                .spans
                .push(self.paint.span(&self.paint.theme.muted, hint));
        }
        (rows, caret)
    }

    // The search's row, and the column the caret stands at in the query.
    fn search_line(&self) -> Option<(Line<'static>, u16)> {
        let (query, count) = self.search_prompt()?;
        let col = pi_store::text::width(&self.search_caret()?) as u16;
        let line = Line::from(vec![
            query.into(),
            self.paint.span(&self.paint.theme.muted, count),
        ]);
        Some((line, col))
    }

    // The line of the page's text under the pointer, by the targets the
    // last frame drew, when a click there does something.
    fn lit_text(&self) -> Option<usize> {
        let (_, row) = self.pointer?;
        let Some(Target::Text(n)) = self.target_at(row) else {
            return None;
        };
        self.page_copies(n).map(|_| n)
    }

    // Whether the pointer is where a click closes the page.
    fn on_closer(&self) -> bool {
        self.pointer
            .is_some_and(|(_, row)| self.closes_page_at(row))
    }

    // The page's own lines, without what a click on one copies.
    fn page_lines(&self) -> Vec<screen::Ready<'static>> {
        self.page()
            .unwrap_or_default()
            .iter()
            .map(|line| line.ready(self.screen.width()))
            .collect()
    }

    // Where the top row last drawn opens the next window. A live row is drawn
    // anew and lands as another, so the last settled line holds it instead.
    pub(super) fn anchor_here(&self, view: &View) -> Option<Anchor> {
        let place = self.top_place()?;
        let Spot::Live(i) = place.spot else {
            return Some(place.into());
        };
        let (idx, row) = (view.surface.scrollback.iter().enumerate())
            .rev()
            .find(|(_, r)| r.len() > 0)?;
        let line = row.len() - 1;
        let height = row.line_height(line, &self.paint, self.screen.width());
        Some(Anchor {
            spot: Spot::Row(idx, line),
            rows: (height + i) as isize,
        })
    }

    // The rows under the transcript: the team's own dock while it is up, else
    // this view's calls and stream.
    fn live_block(
        &self,
        view: &View,
        row_holds: bool,
        now: std::time::Instant,
    ) -> (Vec<Line<'static>>, Vec<Target>, Vec<Option<String>>) {
        if self.team_live.is_empty() {
            return self.live(view, row_holds, now);
        }
        let targets = (0..self.team_live.len()).map(Target::Live).collect();
        let ids = vec![None; self.team_live.len()];
        (self.team_live.clone(), targets, ids)
    }

    pub(super) fn live(
        &self,
        view: &View,
        row_holds: bool,
        now: std::time::Instant,
    ) -> (Vec<Line<'static>>, Vec<Target>, Vec<Option<String>>) {
        let width = self.screen.width();
        let mut out = LiveRows::default();
        let thinking = view.surface.stream.kind == StreamKind::Reasoning;

        // Calls kept here: a foldable one doesn't show while the group
        // above holds it. Collapsed: newest named with a count for the rest.
        let shown = drawn(&view.state.tools, row_holds);
        let mut pending = Vec::new();
        if self.live_tools_shown {
            pending.extend(
                shown
                    .iter()
                    .copied()
                    .map(|t| (t, pending_line(now, self.spinner, t, &self.paint))),
            );
        } else if let Some(t) = shown.last() {
            let extra = if shown.len() > 1 {
                format!("{}{}", icons::PART_SEP, count(shown.len(), "call"))
            } else {
                String::new()
            };
            let (mut line, border) = pending_line(now, self.spinner, t, &self.paint);
            line.spans
                .push(self.paint.span(&self.paint.theme.muted, extra));
            pending.push((*t, (line, border)));
        }
        let mut spacing = super::spacing::Spacing::after(&view.surface.scrollback);
        if !pending.is_empty() && spacing.push(super::spacing::Section::Tools) {
            out.push(Line::default(), None);
        }
        for (t, (line, border)) in pending {
            let prefix = render::Prefix::hanging(border);
            for row in screen::wrap_continued(Some(&prefix.first), Some(&prefix.rest), &line, width)
            {
                out.push(row, Some(t.id.clone()));
            }
            if t.open
                && t.printable()
                && let Some(output) = &t.output
            {
                for row in printed_rows(output, width, &self.paint) {
                    out.push(row, None);
                }
            }
        }
        // Reasoning streams inside the group holding its block; an answer
        // streams whole and stays up while thinking passes through it, drawn
        // anew only when its own text moves.
        let content: std::sync::Arc<[Line<'static>]> =
            (view.surface.stream)
                .answer_lines(width, &self.paint, |text| body(text, width, &self.paint));
        // The blank row parts the prompt from what answers it, and it stands
        // from the moment the run is on: adding it with the first byte moved
        // the screen a row when the byte came.
        let showing = content.first().is_some_and(|line| !line.spans.is_empty());
        let section = if thinking && !showing {
            super::spacing::Section::Other
        } else {
            super::spacing::Section::Prose
        };
        let reserve = view.state.work.is_some() && !spacing.after_tools();
        if (showing || reserve) && spacing.push(section) {
            out.push(Line::default(), None);
        }
        for row in content.iter() {
            out.push(row.clone(), None);
        }

        // Typed lines precede execution results to match delivery priority.
        let waiting = |mark: &str, line: &str| {
            let first = line.lines().next().unwrap_or_default();
            let more = if line.trim_end().contains('\n') {
                icons::ELLIPSIS
            } else {
                ""
            };
            let prefix = render::Prefix::hanging(Line::from(
                self.paint.span(&self.paint.theme.muted, icons::bar(mark)),
            ));
            let muted = Line::from(
                self.paint
                    .span(&self.paint.theme.muted, format!("{first}{more}")),
            );
            screen::wrap_continued(Some(&prefix.first), Some(&prefix.rest), &muted, width)
        };
        for row in view
            .queued
            .lock()
            .iter()
            .filter_map(|q| q.line.as_deref())
            .flat_map(|line| waiting(icons::SAID_RULE, line))
        {
            out.push(row, None);
        }
        let targets: Vec<_> = out
            .rows
            .iter()
            .enumerate()
            .map(|(i, row)| {
                if out.ids[i].is_some() && !row.spans.is_empty() {
                    Target::PendingTool(i)
                } else {
                    Target::Live(i)
                }
            })
            .collect();
        (out.rows, targets, out.ids)
    }

    // `judge #3 · tests failed, now what? · space mark · session take …`: who
    // asks only when it is an execution, apart from the turn; then the keys that do
    // each thing with `layers` up, as many as fit beside the question in
    // `width`, the ones nobody would guess first.
    pub(super) fn question_head(
        &self,
        question: &Question,
        width: usize,
        layers: Layers,
    ) -> Line<'static> {
        let theme = &self.paint.theme;
        let key =
            |action| (self.keys.live_keys(action, layers).into_iter().next()).unwrap_or_default();
        let moves = [key(Action::MenuNext), key(Action::MenuPrevious)]
            .into_iter()
            .filter(|k| !k.is_empty())
            .collect::<Vec<_>>()
            .join("/");
        let owner = self
            .question_owners
            .get(&question.id)
            .map(|who| format!("{who}{}", icons::PART_SEP))
            .unwrap_or_default();
        let asker = match &question.from {
            Asker::Background { name, .. } => format!("{name}{}", icons::PART_SEP),
            Asker::Tool { .. } => String::new(),
        };
        // Alone, there is no place to count.
        let part = match question.part {
            Part { at, of } if of > 1 => format!("{}/{of}{}", at + 1, icons::PART_SEP),
            _ => String::new(),
        };
        let said = format!("{owner}{asker}{part}{}", question.text);
        let mut team = width.saturating_sub(pi_store::text::width(&said));
        let hint: String = [
            (key(Action::MenuMark), "mark"),
            (key(Action::MenuAccept), "take"),
            (key(Action::MenuDismiss), "close"),
            (moves, "move"),
            (key(Action::LineSubmit), "send"),
        ]
        .into_iter()
        .filter(|(k, _)| !k.is_empty())
        .map(|(k, what)| format!("{}{k} {what}", icons::PART_SEP))
        .take_while(|part| {
            let fits = pi_store::text::width(part) <= team;
            team = team.saturating_sub(pi_store::text::width(part));
            fits
        })
        .collect();
        Line::from(vec![
            self.paint.span(&theme.status.warn, owner),
            self.paint.span(&theme.muted, asker),
            self.paint.span(&theme.muted, part),
            self.paint.span(&theme.emphasis, question.text.clone()),
            self.paint.span(&theme.muted, hint),
        ])
    }
}

// The live block's rows, each with the call it belongs to, built in one pass
// so a row and its id can never slip apart.
#[derive(Default)]
struct LiveRows {
    rows: Vec<Line<'static>>,
    ids: Vec<Option<String>>,
}

impl LiveRows {
    fn push(&mut self, line: Line<'static>, id: Option<String>) {
        self.rows.push(line);
        self.ids.push(id);
    }
}

// What a call printed, as the live block shows it opened: its last lines,
// with a count for the rest.
fn printed_rows(text: &str, width: usize, paint: &Paint) -> Vec<Line<'static>> {
    const TAIL: usize = 12;
    let lines: Vec<&str> = text.lines().collect();
    let start = lines.len().saturating_sub(TAIL);
    let prefix = render::Prefix::hanging(Line::from(paint.span(&paint.theme.muted, "  ")));
    let mut rows: Vec<Line<'static>> = Vec::new();
    if start > 0 {
        let line = Line::from(paint.span(
            &paint.theme.muted,
            format!("  {} {} more", icons::ELLIPSIS, start),
        ));
        rows.push(screen::clip_line(&line, width));
    }
    for line in &lines[start..] {
        let line = Line::from(paint.span(&paint.theme.muted, (*line).to_string()));
        rows.extend(screen::wrap_continued(
            Some(&prefix.first),
            Some(&prefix.rest),
            &line,
            width,
        ));
    }
    rows
}
