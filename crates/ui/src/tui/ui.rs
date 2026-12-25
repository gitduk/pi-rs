//! What the surface keeps for itself across sessions: the editor and the rows
//! around it, the bar, the reading page, the theme it paints in.

use std::sync::Arc;
use std::time::Instant;

use ratatui::style::Style as RStyle;
use ratatui::text::Span;

use super::browse::Read;
use super::editor::Editor;
use super::menu::{List, Lists};
use super::mouse::{Regions, Target};
use super::row::Row;
use super::screen::Screen;
use super::view::View;
use crate::render::Paint;
use pi_core::core::Core;
use pi_core::core::question::Question;
use pi_core::core::resolve::Resolved;
use pi_core::core::session::Session;
use pi_core::input::commands::{Choice, Command};
use pi_store::icons;
use pi_store::keys::Keys;
use pi_store::theme::Style as ThemeStyle;

pub(super) struct Ui {
    pub(super) screen: Screen,
    pub(super) keys: Arc<Keys>,
    pub(super) editor: Editor,
    pub(super) paint: Paint,
    // The prompt sigil, shared by the editor and the echoed lines.
    pub(super) prompt: Span<'static>,
    // The band behind the input line, painted before its rows so the columns
    // the text does not reach carry it too.
    pub(super) band: Option<RStyle>,
    // The terminal's own background, asked for once at startup: the prompt's
    // bands are a lift of it, and a terminal that will not say leaves both be.
    pub(super) tty_bg: Option<(u8, u8, u8)>,
    // The terminal text colour, used to blend decorative rules toward the background.
    pub(super) tty_fg: Option<(u8, u8, u8)>,
    // The same sigil for a `!` line, where the bang takes the icon's place.
    // One sigil per bang count: `!` then `!!`.
    pub(super) bang_prompts: [Span<'static>; 2],
    // The bar's separator, painted once beside the two above it: the bar
    // is rebuilt every frame and this depends only on the theme.
    pub(super) session_sep: Span<'static>,
    // Which theme is in force, counted up on every change. A screen whose
    // rows carry an earlier count is made again before it is drawn.
    pub(super) painted: u64,
    // Where the list over the line stands; the list itself is derived from
    // what's typed.
    pub(super) list: List,
    // The questions up where the front session stands, as pi keeps them: the
    // first one's options are the list over a line that completes to nothing
    // else.
    pub(super) questions: Vec<Question>,
    // What the front session's user said, by entry id, for `/rewind`.
    pub(super) said: Vec<Choice>,
    // The line just submitted, carried to its answer: echoed only once the
    // answer is known to land under it. The recall list hears of it too.
    pub(super) submitted: Option<String>,
    // Questions answered here, their pick sent as typed, for pi to take down.
    pub(super) answered: Vec<u64>,
    // What `/model` can complete to. A copy rather than a borrow of the
    // config: the loop holds the session mutably while it draws.
    pub(super) choices: Vec<Choice>,
    pub(super) lists: Lists,
    // The same copy, of the same list `/help` prints.
    pub(super) commands: Arc<Vec<Command>>,
    pub(super) mcp: pi_core::core::mcp::Live,
    // The page up over the transcript, if any. The line keeps the keys
    // under it; the page only decides what the history region shows.
    pub(super) read: Option<Read>,
    // What the page up is searched for, or the transcript with none, `/` on.
    pub(super) search: Option<Box<super::search::Search>>,
    // The press before this one, for the pairs the key table binds.
    pub(super) last_press: Option<LastPress>,
    // How long a bare character waits for the second of its pair.
    pub(super) pair_window: std::time::Duration,
    // The path-completion cache, keyed by the token the list was built for —
    // a directory walk sits behind every keystroke otherwise.
    pub(super) path_menu: Option<(
        super::menu::Path,
        String,
        Vec<pi_core::input::complete::FileEntry>,
    )>,
    // The directory ./ paths resolve against: the session's workspace root.
    pub(super) path_root: std::path::PathBuf,
    pub(super) spinner: usize,
    // The modal keys, or None while they are off.
    pub(super) vim: Option<pi_store::keys::Mode>,
    pub(super) insert_cursor: pi_store::config::Cursor,
    pub(super) normal_cursor: pi_store::config::Cursor,
    // What the bar says, in ring order. Rebuilt before every draw.
    pub(super) sessions: Vec<SessionMark>,
    // A note answering the last keypress, and when it landed. It stands
    // where the layout puts it for `flash_for` and then goes — see `statusline_lines`.
    pub(super) flash: Option<(String, Instant)>,
    // The current checkout's git state: read once a second, and taken from
    // `git_seen` when a switch lands on a checkout read within that second.
    pub(super) git: Option<pi_store::statusline::Git>,
    // What each checkout read the last time it was in front, and when: a
    // switch back inside the second the row lives by keeps that read.
    pub(super) git_seen:
        std::collections::HashMap<std::path::PathBuf, (Instant, Option<pi_store::statusline::Git>)>,
    // Cached git HEAD branch names per workspace root for the session bar.
    pub(super) branch_seen:
        std::collections::HashMap<std::path::PathBuf, (Instant, Option<String>)>,
    // What the last write put in a session's file, and which session that was:
    // compared against, so the file is touched only when the numbers move.
    pub(super) shown: Option<(String, pi_store::statusline::Shown)>,
    // What each script last said: started from the row, read by the row.
    pub(super) scripts: super::statusline::Scripts,
    // Where the last frame drew the flash: its row in the bar region, its
    // columns, and its page action. A pointer there holds it.
    pub(super) flash_hit: Option<(
        pi_store::statusline::Place,
        usize,
        super::statusline::FlashHit,
    )>,
    pub(super) session_hits: Vec<super::statusline::SessionHit>,
    pub(super) jobs_hits: Vec<(pi_store::statusline::Place, usize, std::ops::Range<usize>)>,
    pub(super) more_hits: Vec<ratatui::layout::Rect>,
    // Rows a click opens a page from without a hint of their own: an open
    // execution's `N more` line.
    pub(super) page_hits: Vec<ratatui::layout::Rect>,
    // When a click last copied: the row says so for `FLASH`, and the loop
    // ticks until it is gone.
    pub(super) copied: Option<Instant>,
    // Each pasted image's file, `[Image #n …]` on the line naming `n - 1`.
    pub(super) images: Vec<std::path::PathBuf>,
    // What the bar's rows hold: the script's last answer, or the default.
    pub(super) layout: pi_store::statusline::Layout,
    // When the file that layout came from last changed, so a second look
    // costs a `stat` and nothing else.
    pub(super) statusline_at: Option<std::time::SystemTime>,
    // The scrollback row and line under the mouse, when a click there
    // opens or closes something. Read off `pointer` and the last frame.
    pub(super) hovered_scrollback: Option<(usize, usize)>,
    // Where the mouse last was: rows move under a still one as output lands.
    pub(super) pointer: Option<(u16, u16)>,
    // What lay under the pointer when it last moved, so a row that slides
    // under a still pointer is told apart from one the reader pointed at.
    pub(super) pointed_at: Option<(usize, usize)>,
    // The frame just drawn showed a hover its own layout disagrees with.
    pub(super) redraw: bool,
    pub(super) row_targets: Vec<Target>,
    // Which row of its line each drawn row is, row for row with `row_targets`.
    pub(super) row_of: Vec<usize>,
    // The rows as last drawn, in plain text: what a selection reads. The
    // history's, row for row with `row_targets`, then the bar's under them.
    pub(super) drawn: Vec<String>,
    pub(super) drawn_width: usize,
    // What the mouse has selected, drawn reversed until the next press.
    pub(super) selection: Option<super::select::Selection>,
    // The last press: where, when, how many in a row there, and whether the
    // pointer has moved since — a drag rather than a click.
    pub(super) press: Option<Press>,
    // Where the frame's regions landed last. The click handler reads them
    // back: a screen row only means something inside a named region.
    pub(super) regions: Regions,
    // Whether the live block lists every call in flight or just the newest
    // with a count; a click flips it. Outlives the calls themselves.
    pub(super) live_tools_shown: bool,
    // Whether reasoning blocks and live thinking preview are shown.
    pub(super) show_thinking: bool,
    // Persist `show_thinking` to shared pi state when toggled interactively.
    pub(super) persist_thinking: bool,
    // Whether the background jobs drawer above the input line is open.
    pub(super) jobs_open: bool,
    // Keep stopped rows available for restart while the drawer is open.
    pub(super) executions: Vec<pi_core::driver::background::BackgroundCommand>,
    // List changes must not redirect a stop to a different execution.
    pub(super) background_focus: Option<u64>,
    // Queued results need rows even without a live process.
    pub(super) every_command: Vec<pi_core::driver::background::BackgroundCommand>,
    // What the session's services last reported, drawn by the `services`
    // field of a statusline row.
    pub(super) services: Vec<String>,
    // Whether the terminal says this window has the person's attention, from
    // its focus reports: what a master among sessions is chosen by.
    pub(super) focused: bool,
    // The front session's tools, for slash commands; read only when needed,
    // since reading one re-stats the tools directory.
    pub(super) tools: Option<Arc<agent::Briefing>>,
    pub(super) prompt_blocks: Vec<pi_core::input::commands::Choice>,
    pub(super) agents: Vec<pi_core::input::commands::Choice>,
    // Active local `@role` members in the team for inline `@` completion.
    pub(super) active_roles: Vec<pi_core::input::commands::Choice>,
    // Whether the user explicitly zoomed into a single member's raw transcript.
    pub(super) zoomed: bool,
    pub(super) team_unsaved: Option<String>,
    // Concurrent per-member live dock lines when rendering the unified team view.
    pub(super) team_live: Vec<ratatui::text::Line<'static>>,
    // Session index in `Core::sessions` backing each `team_live` row.
    pub(super) team_live_sessions: Vec<Option<usize>>,
    // Question id -> owner label (`@coder`, `pi`) for cross-member inline prompts.
    pub(super) question_owners: std::collections::HashMap<u64, String>,
    // Total spend across team sessions while the team view is active.
    pub(super) team_cost: Option<f64>,
    // The execution a click opened under its row.
    pub(super) background_open: Option<OpenCommand>,
    // Whose own line each live tool row the last frame drew is, from the top.
    pub(super) tool_rows: Vec<Option<String>>,
    // Whose own row each bar row the last frame drew is, from the top.
    pub(super) command_rows: Vec<super::call::CommandRow>,
    // The rows under the window the last frame drew; scrolled up, the row
    // under the history says so, and a click on it goes down to them.
    pub(super) below: usize,
}

/// A press, kept for the one after it.
#[derive(Clone, Copy)]
pub(super) struct LastPress {
    pub(super) press: pi_store::keys::Press,
    pub(super) surface: pi_store::keys::Surface,
    pub(super) at: Instant,
    // It put a character on the line, which a pair it starts takes back.
    pub(super) typed: bool,
    // It may be the first of a pair, so the press after it may take it back.
    pub(super) opens: bool,
}

// What to call a session's directory when no branch name applies.
pub(super) fn session_name(session: &Session) -> String {
    session
        .root()
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
}

// How a session shows on the bar: front, blocked waiting on a human answer,
// running out of sight, how its last run ended, or plain idle name.
#[derive(Clone, Copy, PartialEq, Eq, Debug, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Mark {
    Front,
    Asking,
    Working,
    Done,
    Failed,
    Plain,
}

impl Mark {
    // Whether this mark might be unread yet. The bar drops quiet ones
    // first — a colored name pushed off the edge is a run nobody saw end.
    pub(super) fn quiet(self) -> bool {
        matches!(self, Mark::Plain)
    }
}

// One open session as the bar shows it, rebuilt before every draw — the bar is a
// view of state the surface does not own.
pub(super) use super::statusline::SessionMark;

impl Ui {
    // What leaves with the checkout: the half-typed line, parked in its session's
    // view, and the state that was that session's. A search found its hits
    // there, and gives the line back first.
    pub(super) fn leave_session(&mut self, view: &mut View) {
        self.leave_background();
        self.search_close(view);
        view.draft = self.editor.take_composing();
        self.flash = None;
        self.list.seeded = None;
        self.list.restart();
        self.said.clear();
    }

    pub(super) fn new(
        screen: Screen,
        keys: Arc<Keys>,
        choices: Vec<Choice>,
        commands: Arc<Vec<Command>>,
        lists: Lists,
        paint: Paint,
    ) -> Self {
        let prompt = Self::paint_prompt(&paint, &paint.theme.prompt.icon);
        let bang_prompts = Self::bang_prompts(&paint);
        let band = paint.band(&paint.theme.prompt.panel.input);
        let mut editor = Editor::default();
        editor.set_prompts(prompt.clone(), bang_prompts.clone());
        Self {
            screen,
            keys,
            submitted: None,
            answered: Vec::new(),
            choices,
            commands,
            mcp: Default::default(),
            lists,
            editor,
            session_sep: Self::paint_sep(&paint),
            painted: 0,
            paint,
            prompt,
            band,
            tty_bg: None,
            tty_fg: None,
            bang_prompts,
            list: List::default(),
            questions: Vec::new(),
            said: Vec::new(),
            read: None,
            search: None,
            last_press: None,
            pair_window: std::time::Duration::ZERO,
            path_menu: None,
            path_root: std::path::PathBuf::new(),
            vim: None,
            insert_cursor: pi_store::config::Cursor::Default,
            normal_cursor: pi_store::config::Cursor::Default,
            spinner: 0,
            sessions: Vec::new(),
            flash: None,
            git: None,
            git_seen: Default::default(),
            branch_seen: Default::default(),
            shown: None,
            scripts: super::statusline::Scripts::new(),
            statusline_at: None,
            flash_hit: None,
            session_hits: Vec::new(),
            jobs_hits: Vec::new(),
            more_hits: Vec::new(),
            page_hits: Vec::new(),
            copied: None,
            jobs_open: false,
            executions: Vec::new(),
            background_focus: None,
            every_command: Vec::new(),
            services: Vec::new(),
            focused: false,
            tools: None,
            prompt_blocks: Vec::new(),
            agents: Vec::new(),
            active_roles: Vec::new(),
            zoomed: false,
            team_unsaved: None,
            team_live: Vec::new(),
            team_live_sessions: Vec::new(),
            question_owners: std::collections::HashMap::new(),
            team_cost: None,
            background_open: None,
            tool_rows: Vec::new(),
            command_rows: Vec::new(),
            below: 0,
            images: Vec::new(),
            layout: Default::default(),
            hovered_scrollback: None,
            pointer: None,
            pointed_at: None,
            redraw: false,
            row_targets: Vec::new(),
            row_of: Vec::new(),
            drawn: Vec::new(),
            drawn_width: 0,
            selection: None,
            press: None,
            live_tools_shown: false,
            show_thinking: false,
            persist_thinking: false,
            regions: Regions::default(),
        }
    }

    // The separator between sessions on the bar, dimmed so the names it
    // divides are what the eye lands on.
    pub(super) fn paint_sep(paint: &Paint) -> Span<'static> {
        paint.span(&paint.theme.muted, icons::PART_SEP)
    }

    // The prompt sigil as the terminal shows it, colour and all.
    // The sigil a line of each bang count wears, in count order.
    pub(super) fn bang_prompts(paint: &Paint) -> [Span<'static>; 2] {
        [
            Self::paint_prompt(paint, icons::BANG_SIGIL),
            Self::paint_prompt(paint, icons::BESIDE_SIGIL),
        ]
    }

    pub(super) fn paint_prompt(paint: &Paint, icon: &str) -> Span<'static> {
        paint.span(&paint.theme.prompt.color, icons::bar(icon))
    }

    // A theme style, as ratatui sees it.
    pub(super) fn rat_style(&self, s: &ThemeStyle) -> RStyle {
        crate::sgr::style_to_ratatui(s)
    }

    pub(super) fn set_theme(
        &mut self,
        view: &mut View,
        resolved: &Resolved,
        theme: Arc<pi_store::theme::Theme>,
    ) {
        self.paint = Paint::with_theme(self.paint.color, theme)
            .with_background(self.tty_bg)
            .with_foreground(self.tty_fg);
        self.bang_prompts = Self::bang_prompts(&self.paint);
        self.session_sep = Self::paint_sep(&self.paint);
        self.band = self.paint.band(&self.paint.theme.prompt.panel.input);
        self.show_mode();
        // Every screen's rows were made in the old theme. Which of them is
        // drawn next is not known here, so each repaints when it is.
        self.painted += 1;
        // The opening block is painted once at construction; rebuild it so a
        // reload lands on the new theme instead of the old.
        if view.surface.opened {
            view.surface.scrollback[0] = Row::banner(resolved, &self.paint);
        }
    }

    // The rows a theme change left behind, made again in the new one. A
    // stream still writing is left alone: it would be thrown away with the
    // rows it has not finished. The scroll stays — a recolour moves nothing.
    pub(super) fn repaint(&mut self, view: &mut View, session: &Session) {
        if view.painted == self.painted || !view.surface.stream.is_empty() {
            return;
        }
        view.painted = self.painted;
        // Not `is_empty`, which asks after the conversation: a screen row
        // is not one, and a session holding only those still has rows to make.
        let Some(chat) = session.session().filter(|s| !s.entries().is_empty()) else {
            return;
        };
        let (scroll, opened) = (view.surface.scroll, view.surface.opened);
        let banner = opened.then(|| Row::banner(session.resolved(), &self.paint));
        self.rebuild(view, chat, session.root());
        if let Some(banner) = banner {
            view.surface.opened = true;
            view.surface.scrollback.push_front(banner);
        }
        view.surface.scroll = scroll;
    }

    // Every copy of the config the surface keeps, brought up to date — the one
    // landing a reload and `/edit` share.
    pub(super) fn adopt_config(&mut self, core: &Core, view: &mut View) {
        // The key map lives in two places; a reload has to reach both or the
        // screen keeps answering to the old bindings.
        if !Arc::ptr_eq(&self.keys, &core.config().key_table) {
            self.keys = core.config().key_table.clone();
        }
        // Likewise the completion list: a reload is allowed to define models —
        // and skills — the last one did not.
        self.choices = core.choices();
        let blocks = &core.session().resolved().prompt_blocks;
        if !self
            .prompt_blocks
            .iter()
            .map(|choice| (choice.name.as_str(), choice.note.as_str()))
            .eq(blocks
                .iter()
                .map(|block| (block.name, block.source.as_str())))
        {
            self.prompt_blocks = core.prompt_blocks();
        }
        self.agents = core.agents();
        self.mcp = core.mcp().clone();
        // The theme takes the view it was painted into — the opening block is
        // painted in it — and every copy takes the terminal's band.
        let theme =
            crate::theme::following_terminal(&core.config().theme, self.tty_bg, self.tty_fg);
        if self.paint.theme.as_ref() != &theme {
            self.set_theme(view, core.session().resolved(), Arc::new(theme));
        }
        if !Arc::ptr_eq(&self.commands, core.commands()) {
            self.commands = core.commands().clone();
        }
        self.set_vim(&core.config().vim);
        self.refresh_model_page(core, view);
    }
}

/// A left press in the transcript, kept to tell a click from a drag and a
/// double click from two singles.
pub(super) struct Press {
    pub(super) at: super::select::Point,
    pub(super) when: Instant,
    pub(super) count: u8,
    pub(super) moved: bool,
    // The execution a click on its row opens: no double click there, only this.
    pub(super) execution: Option<u64>,
}

// A command opened under its row, and what it has to show there.
pub(super) struct OpenCommand {
    pub(super) id: u64,
    pub(super) body: String,
    // Set to `job.started` once a stopped/exited command's final body is read.
    pub(super) settled: Option<Instant>,
}
