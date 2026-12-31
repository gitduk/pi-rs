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
use super::layout::{Heights, Regions};
use super::menu::MenuEntry;
use super::mouse::{Hit, Target};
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
        let row_holds = view.surface.scrollback.last().is_some_and(Row::is_steps);
        let now = std::time::Instant::now();
        let copied_expired = self
            .copied
            .take_if(|at| at.elapsed() >= super::FLASH)
            .is_some();
        self.sync_live_rows(view, row_holds, now, copied_expired);
        // The team dock has no tools. Its rows map directly to live targets.
        let (live, live_targets) = if self.team_live.is_empty() {
            let (live, targets, ids) = self.live(view, row_holds, now);
            self.tool_rows = ids;
            (live, Some(targets))
        } else {
            self.tool_rows.clear();
            (std::mem::take(&mut self.team_live), None)
        };

        let prev_hit = self.pointer_hit();
        let hovered_command = match prev_hit {
            Hit::Command { action, .. } => action,
            _ => None,
        };
        let (mut executions, mut command_rows) = self.prepare_executions(hovered_command, width);
        remember_first_ask(view, session);
        let facts = self.build_facts(session, view);
        let dir = self.lists.store.session_dir(session.root(), session.id());
        let (over_rows, bar_rows) = self.statusline_lines(&facts, width, &dir);
        let over_lines: Vec<_> = over_rows.iter().map(|row| row.line.clone()).collect();
        let mut bar: Vec<_> = bar_rows.iter().map(|row| row.line.clone()).collect();
        let (input, caret) = self.input_view(width, hint.as_deref());
        // A question heads its options, and stays up over words that match
        // none of them, since those answer it too; a command's list hides it.
        let picking = menu.iter().all(|e| matches!(e, MenuEntry::Pick { .. }));
        let mut asked: Vec<Line<'static>> = if let Some(prompt) = &self.rewind_prompt
            && picking
            && !self.reading()
        {
            let mut lines = Vec::with_capacity(1 + prompt.details.len());
            lines.push(Line::from(
                self.paint
                    .span(&self.paint.theme.status.warn, &prompt.title),
            ));
            for detail in &prompt.details {
                lines.push(Line::from(self.paint.span(&self.paint.theme.muted, detail)));
            }
            let mut fitted = Vec::new();
            for line in lines {
                fitted.extend(screen::fit(&line, width));
            }
            fitted
        } else {
            match self.questions.first() {
                Some(q) if picking && !self.reading() => {
                    let layers = self.layers_with(session.is_running(), !menu.is_empty());
                    screen::fit(&self.question_head(q, width, layers), width)
                }
                _ => Vec::new(),
            }
        };
        let area = self.screen.area();
        // Only the normal frame determines the transcript's viewport.
        let heights = Heights {
            editor: input.len(),
            statusline: self.layout.rows(Place::Bottom),
            statusline_top: self.layout.rows(Place::Top),
            executions: executions.len(),
            asked: asked.len(),
            menu: menu.len(),
        };
        let transcript = Regions::layout(area, &heights);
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
                heights.statusline_top > 0,
            )
        });
        let mut regions = page
            .as_ref()
            .map_or(transcript, |page| page.regions(transcript));
        for row in view.surface.scrollback.iter_mut() {
            row.prepare_layout(&self.paint, width, transcript.history.height as usize);
        }
        self.sync_search(view, width, &live, &text);
        asked.truncate(regions.asked.height as usize);
        let focus_shown = self.clamp_executions(
            &mut executions,
            &mut command_rows,
            regions.executions.height as usize,
        );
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
        let lit = self.lit_text_for(prev_hit);
        let ruled = matches!(prev_hit, Hit::PageBackground);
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

        let live_stream = live.iter().enumerate().map(|(i, s)| {
            let target = live_targets
                .as_ref()
                .map_or(Target::Live(i), |targets| targets[i]);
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
        if live_targets.is_none() {
            self.team_live = live;
        }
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
        let rows = self.mark_search_rows(rows, paged);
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
        let (mut rows, executions, over_lines, bar) = match &self.selection {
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
        let pointer_hit = self.pointer_hit();
        if let Some(matched) = self.open_hit_for(view, pointer_hit)
            && matched.underline()
        {
            let underline =
                ratatui::style::Style::new().add_modifier(ratatui::style::Modifier::UNDERLINED);
            for (row_idx, range) in matched.fragments {
                if let Some(line) = rows.get_mut(row_idx) {
                    let old = std::mem::take(line);
                    *line = super::select::modified(old, range.start, range.end, underline);
                }
            }
        }

        // Scrolled up, the blank row over the status line says how much is
        // below rather than staying blank.
        let gap = (self.below > 0).then(|| {
            let shine = matches!(pointer_hit, Hit::Jump);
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
            .and_then(|(col, row)| self.hovered_row_for(view, (col, row).into(), pointer_hit));
        let next_lit = self.lit_text_for(pointer_hit);
        let next_ruled = matches!(pointer_hit, Hit::PageBackground);
        if over != self.hovered_scrollback || next_lit != lit || next_ruled != ruled {
            self.hovered_scrollback = over;
            self.redraw = true;
            return;
        }
        let firefly = self.editor_firefly(view, regions.editor);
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
            if !over_rows.is_empty() {
                frame.render_widget(Rows(&over_lines), regions.statusline_top);
            }
            frame.render_widget(Rows(&bar), regions.statusline);
            if self.selection.is_none() {
                if !over_rows.is_empty() {
                    draw_statusline_parts(frame, regions.statusline_top, &over_rows);
                }
                draw_statusline_parts(frame, regions.statusline, &bar_rows);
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
                glow.paint_halo(frame);
            }
            frame.render_widget(Rows(&input_view), regions.editor);
            let caret_pos = (!focus_shown && regions.editor.height > 0)
                .then(|| (caret.1, regions.editor.y + caret_in_view as u16));
            if let Some(glow) = &firefly {
                glow.paint_dot(frame, caret_pos);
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

    fn prepare_executions(
        &self,
        hovered_command: Option<call::CommandRow>,
        width: usize,
    ) -> (Vec<Line<'static>>, Vec<call::CommandRow>) {
        let open = self.background_open.as_ref();
        let (mut executions, command_rows) = if self.jobs_open {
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
        (executions, command_rows)
    }

    fn build_facts(&self, session: &Session, view: &View) -> Facts {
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
        facts
    }

    // Clamp the executions drawer to `height`, keeping the focused row visible
    // and clearing focus if it scrolls out of view.
    fn clamp_executions(
        &mut self,
        executions: &mut Vec<Line<'static>>,
        command_rows: &mut Vec<call::CommandRow>,
        height: usize,
    ) -> bool {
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
            end.saturating_sub(height).min(at)
        });
        executions.drain(..command_top.min(executions.len()));
        command_rows.drain(..command_top.min(command_rows.len()));
        executions.truncate(height);
        command_rows.truncate(height);
        let focus_shown = focus_row.is_some_and(|at| at.saturating_sub(command_top) < height);
        self.command_rows = std::mem::take(command_rows);
        if self.background_focus.is_some() && !focus_shown {
            self.leave_background();
        }
        focus_shown
    }

    fn mark_search_rows(&self, rows: Vec<Line<'static>>, paged: bool) -> Vec<Line<'static>> {
        let Some((query, at)) = self.search_query() else {
            return rows;
        };
        let look = self.rat_style(&self.paint.theme.matched);
        let here = self.rat_style(&self.paint.theme.match_current);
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

    // A prompt's send time in its first screen row's free end (reserved during
    // wrapping), added after `drawn` is read so selection and search never
    // take it for text.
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
                let line = row.sent_stamp(&self.paint, now)?;
                let used = Line::raw(self.drawn[at].trim_end()).width() as u16;
                let wanted = line.width() as u16;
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
                Some((stamp, line.style(band)))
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
        // The first visible reply needs its speaker more than a repeated prompt.
        if let Some(Target::Scrollback(idx, _)) = self.row_targets.first()
            && view.surface.scrollback[*idx].is_speaker()
        {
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

    fn sync_live_rows(
        &mut self,
        view: &mut View,
        row_holds: bool,
        now: std::time::Instant,
        copied_expired: bool,
    ) {
        let last = view.surface.scrollback.len().checked_sub(1);
        let mut pending = if row_holds {
            call::pending(&view.state.tools, now)
        } else {
            Vec::new()
        };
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
        let current = [
            last.filter(|_| row_holds),
            live_thought.as_ref().map(|(at, _)| *at),
            self.hovered_scrollback.map(|h| h.0),
        ];
        let prev = std::mem::replace(&mut view.surface.prev_live_rows, current);
        let frames = [prev, current];
        let dirty = frames.as_flattened();
        for (i, &entry) in dirty.iter().enumerate() {
            let Some(idx) = entry else { continue };
            if dirty[..i].contains(&entry) {
                continue;
            }
            let Some(row) = view.surface.scrollback.get_mut(idx) else {
                continue;
            };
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
        if copied_expired {
            for (idx, row) in view.surface.scrollback.iter_mut().enumerate() {
                if !dirty.contains(&Some(idx)) {
                    row.update_live(None, self.spinner, Vec::new(), None);
                }
            }
        }
    }

    fn sync_search(
        &mut self,
        view: &mut View,
        width: usize,
        live: &[Line<'static>],
        text: &[screen::Ready<'static>],
    ) {
        if !self.search_due() {
            return;
        }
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

    // The line of the page's text under `hit`, when a click there copies code.
    fn lit_text_for(&self, hit: Hit) -> Option<usize> {
        let Hit::PageText { line: n, .. } = hit else {
            return None;
        };
        self.page_copies(n).map(|_| n)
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
        let mut line = Line::default();
        if let Some(who) = self.question_owners.get(&question.id) {
            line.push_span(self.paint.role_span(&theme.status.warn, who));
            line.push_span(self.paint.span(&theme.muted, icons::PART_SEP));
        }
        let asker = match &question.from {
            Asker::Background { name, .. } => format!("{name}{}", icons::PART_SEP),
            Asker::Tool { .. } => String::new(),
        };
        // Alone, there is no place to count.
        let part = match question.part {
            Part { at, of } if of > 1 => format!("{}/{of}{}", at + 1, icons::PART_SEP),
            _ => String::new(),
        };
        let said = format!("{asker}{part}{}", question.text);
        let mut remaining = width.saturating_sub(line.width() + pi_store::text::width(&said));
        let hint: String = [
            (key(Action::MenuMark), "mark"),
            (key(Action::MenuAccept), "take"),
            (key(Action::MenuDismiss), "close"),
            (moves, "move"),
            (key(Action::LineSubmit), "send"),
        ]
        .into_iter()
        .filter(|(k, _)| !k.is_empty())
        .map_while(|(k, what)| {
            let hint = format!("{}{k} {what}", icons::PART_SEP);
            remaining = remaining.checked_sub(pi_store::text::width(&hint))?;
            Some(hint)
        })
        .collect();
        line.spans.extend([
            self.paint.span(&theme.muted, asker),
            self.paint.span(&theme.muted, part),
            self.paint.span(&theme.emphasis, question.text.clone()),
            self.paint.span(&theme.muted, hint),
        ]);
        line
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

// The row over the input line and the one under it wear the same paint; a part
// clears its cells before painting them, so over a selection it is omitted.
fn draw_statusline_parts(
    frame: &mut ratatui::Frame,
    area: Rect,
    rows: &[super::statusline::StatuslineRow],
) {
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
