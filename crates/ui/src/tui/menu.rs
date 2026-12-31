//! The lists a surface opens over the editor — completions, `/model`,
//! `/rewind`, a question's options: what they offer and how they read.
//! `keys` drives them.
use super::Ui;
use super::search::{Place, Spot};
use super::view::View;
use pi_core::core;
use pi_core::core::question::Question;
use pi_core::input::commands::{Candidate, Choice, EditChoice, Input, Sources};
use pi_store::keys::Action;
use pi_store::session::ResumeChoice;
use pi_store::session::Store;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::text::Line;
use ratatui::widgets::{Cell, Row, Table};
use std::collections::BTreeSet;

impl Ui {
    pub(super) fn menu(&mut self) -> Vec<MenuEntry> {
        self.assistance().into_parts().0
    }

    pub(super) fn assistance(&mut self) -> Assistance {
        if self.search_typing() {
            self.list.clear_preview();
            return Assistance::new(self.search_menu(), None);
        }
        let (line, cursor) = match self.list.browsing(self.editor.text()) {
            Some((origin, cursor)) => (origin, cursor),
            None => self.list_line(),
        };
        let text = line.as_str();
        self.list.follow(text);
        let input = Input::new(
            text,
            cursor,
            &self.commands,
            self.tools.as_ref().map(|brief| &brief.registry),
        );
        let hint = (text == self.editor.text()).then(|| input.hint()).flatten();
        if self.list.dismissed_at.as_deref() == Some(text) {
            return Assistance::new(Vec::new(), hint);
        }
        // Directory names can contain spaces.
        // ./ and ~/ complete only the token under the caret.
        use pi_core::input::complete as path;
        let found = if input.edits_file() {
            None
        } else {
            input
                .directory()
                .map(|t| (t, Path::Directory))
                .or_else(|| path::dot_prefix(text, cursor).map(|t| (t, Path::Workspace)))
                .or_else(|| path::home_prefix(text, cursor).map(|t| (t, Path::Home)))
        };
        if let Some(((start, end, query), kind)) = found {
            let token = &text[start..end];
            if self
                .path_menu
                .as_ref()
                .is_none_or(|(k, t, _)| (*k, t.as_str()) != (kind, token))
            {
                let home = pi_core::core::instructions::home();
                let items = match kind {
                    Path::Workspace => path::candidates(query, &self.path_root),
                    Path::Home => home.map_or_else(Vec::new, |h| path::home_candidates(query, &h)),
                    Path::Directory => path::directories(query, &self.path_root, home.as_deref()),
                };
                self.path_menu = Some((kind, token.to_string(), items));
            }
            let (lead, typed) = match kind {
                Path::Workspace => ("./", query),
                Path::Home | Path::Directory => ("", token),
            };
            let (_, _, items) = self.path_menu.as_ref().expect("set above");
            if matches!(items.as_slice(), [file] if !file.dir && file.path == typed) {
                return Assistance::new(Vec::new(), hint);
            }
            let menu = items
                .iter()
                .rev()
                .map(|f| MenuEntry::File {
                    start,
                    end,
                    show: if f.dir {
                        format!("{}/", f.path)
                    } else {
                        f.path.clone()
                    },
                    lead,
                    path: f.path.clone(),
                    dir: f.dir,
                })
                .collect();
            return Assistance::new(menu, hint);
        }
        if (!text.starts_with('/') || text.starts_with("/tell "))
            && let Some((start, end, query)) = path::mention_prefix(text, cursor)
        {
            let mentions = path::mention_candidates(query, &self.active_roles, &self.agents);
            if !mentions.is_empty() {
                let menu = mentions
                    .into_iter()
                    .rev()
                    .map(|m| MenuEntry::Mention {
                        start,
                        end,
                        show: format!("@{}", m.name),
                        name: m.name,
                        help: m.note,
                    })
                    .collect();
                return Assistance::new(menu, hint);
            }
        }
        let picks = self.picks(text);
        if !picks.is_empty() {
            return Assistance::new(picks, None);
        }
        self.lists.catch_up();
        let sessions = || self.lists.sessions();
        let worktrees = || self.lists.worktrees();
        let editable = || self.lists.editable();
        let servers = || self.mcp.choices();
        let candidates = input.complete(&Sources {
            models: &self.choices,
            said: &self.said,
            sessions: Some(&sessions),
            worktrees: Some(&worktrees),
            editable: Some(&editable),
            servers: Some(&servers),
            prompt_blocks: &self.prompt_blocks,
            agents: &self.agents,
            active_roles: &self.active_roles,
        });
        // Bottom-up: the best match belongs right above the input.
        Assistance::new(
            candidates
                .into_iter()
                .rev()
                .map(MenuEntry::Completion)
                .collect(),
            hint,
        )
    }

    // The line as its list reads it, with the caret: a character that may be
    // the first of a pair stays off it until the pair is made or its time is
    // up, so the list does not jump for a key that takes itself back.
    fn list_line(&self) -> (String, usize) {
        let (text, cursor) = (self.editor.text(), self.editor.cursor());
        let held = self.held().and(text[..cursor].chars().next_back());
        match held {
            Some(c) => {
                let at = cursor - c.len_utf8();
                (format!("{}{}", &text[..at], &text[cursor..]), at)
            }
            None => (text.to_string(), cursor),
        }
    }

    // The local rewind confirmation options, or the first question's options,
    // narrowed by words or number.
    fn picks(&self, line: &str) -> Vec<MenuEntry> {
        // Not over a page or a search: Normal's bare letters are theirs.
        if self.reading() {
            return Vec::new();
        }
        let typed = line.trim().to_lowercase();
        if let Some(prompt) = &self.rewind_prompt {
            return prompt
                .options
                .iter()
                .enumerate()
                .filter(|(at, (option, _))| {
                    typed.is_empty()
                        || option.to_lowercase().contains(&typed)
                        || typed == (at + 1).to_string()
                })
                .map(|(at, (option, _))| MenuEntry::Pick {
                    at,
                    show: format!("{} {option}", at + 1),
                })
                .collect();
        }
        let Some(question) = self.questions.first() else {
            return Vec::new();
        };
        (question.options.iter().enumerate())
            .filter(|(at, option)| {
                typed.is_empty()
                    || option.to_lowercase().contains(&typed)
                    || typed == (at + 1).to_string()
            })
            .map(|(at, option)| {
                // Boxes only once one is marked: until then it is a pick of one.
                let mark = match (self.list.marked.is_empty(), self.list.marked.contains(&at)) {
                    (true, _) => "",
                    (false, true) => "[x] ",
                    (false, false) => "[ ] ",
                };
                MenuEntry::Pick {
                    at,
                    show: format!("{} {mark}{option}", at + 1),
                }
            })
            .collect()
    }

    // The questions up where the front session stands. A new first one starts
    // its list over: nothing marked, the highlight on its first option.
    pub(super) fn sync_questions(&mut self, questions: Vec<Question>) {
        if questions.first().map(|q| q.id) != self.questions.first().map(|q| q.id)
            && self.rewind_prompt.is_none()
        {
            self.list.marked.clear();
            self.list.restart();
        }
        self.questions = questions;
    }

    // A command a key starts, on the line for its list to finish: typed into,
    // so Insert. Dismissing the list untouched takes the line back.
    pub(super) fn seed(&mut self, line: &str) {
        self.editor.set_line(line);
        self.list.seeded = Some(line.to_string());
        self.list.dismissed_at = None;
        self.leave_normal();
    }

    // The highlighted row, or `None` when no text completion is selected yet.
    pub(super) fn highlighted(&mut self) -> Option<MenuEntry> {
        let mut menu = self.menu();
        let at = self.list.highlighted(&menu)?;
        Some(menu.swap_remove(at))
    }

    // Commit any active completion preview, keeping the text in the editor.
    pub(super) fn commit_completion(&mut self) {
        self.list.clear_preview();
        self.list.picked = None;
    }

    // Splice the accepted path over the token the list grew from. A
    // directory keeps completing: no trailing space, the caret stays on it.
    pub(super) fn apply_file(
        &mut self,
        start: usize,
        end: usize,
        lead: &str,
        path: &str,
        dir: bool,
    ) {
        let token = file_token(lead, path, dir, true);
        self.editor.splice(start, end, &token);
    }

    fn preview_splice(
        &mut self,
        origin: String,
        origin_cursor: usize,
        start: usize,
        end: usize,
        token: &str,
    ) {
        self.editor.set_line_at(&origin, origin_cursor);
        self.editor.splice(start, end, token);
        let applied = self.editor.text().to_string();
        self.list.preview = Some(Preview {
            origin,
            origin_cursor,
            applied,
        });
    }

    pub(super) fn apply_mention(&mut self, start: usize, end: usize, name: &str) {
        let token = format!("@{name} ");
        self.editor.splice(start, end, &token);
    }

    pub(super) fn apply_completion(&mut self, candidate: Candidate) {
        self.editor.set_line(&candidate.line);
        if candidate.more {
            self.editor.insert(' ');
        }
    }

    // The selection highlight takes precedence over a role's colour.
    pub(super) fn menu_table(
        &self,
        menu: &[MenuEntry],
        picked: Option<usize>,
        width: usize,
    ) -> Table<'static> {
        let muted = self.rat_style(&self.paint.theme.muted);
        let chosen = self.rat_style(&self.paint.theme.menu.selected);
        let query = self.search_query().map(|(query, _)| query);
        let look = self.rat_style(&self.paint.theme.matched);
        let marker = if self.paint.color { "" } else { MENU_MARK };
        let [_, body] = Layout::horizontal([
            Constraint::Length(Line::raw(marker).width() as u16),
            Constraint::Fill(1),
        ])
        .areas(Rect::new(0, 0, width as u16, 1));
        let with_help = menu.iter().any(|entry| !entry.help().is_empty());
        let mut head = 0;
        let mut rows = Vec::with_capacity(menu.len());
        for (at, entry) in menu.iter().enumerate() {
            let name = pi_store::text::screen_line(entry.show());
            if with_help {
                head = head.max(Line::raw(&name).width());
            }
            if let (MenuEntry::Hit { show, k }, Some(query)) = (entry, query) {
                let text = found_text(show, *k, query, body.width as usize);
                let line = super::search::marked(Line::raw(text), query, None, look, look);
                rows.push(Row::new([Cell::from(line)]).style(muted));
                continue;
            }
            let name = if Some(at) == picked {
                Cell::from(name).style(chosen)
            } else if matches!(entry, MenuEntry::Mention { .. }) && self.paint.color {
                Cell::from(self.paint.role_span(&self.paint.theme.emphasis, name))
            } else {
                Cell::from(name).style(muted)
            };
            let help = Cell::from(pi_store::text::screen_line(entry.help())).style(muted);
            rows.push(Row::new([name, help]));
        }
        let table = if with_help {
            Table::new(
                rows,
                [
                    Constraint::Length(head.min(u16::MAX as usize) as u16),
                    Constraint::Fill(1),
                ],
            )
        } else {
            Table::new(rows, [Constraint::Fill(1)])
        };
        table.column_spacing(2).highlight_symbol(Line::styled(
            marker,
            self.rat_style(&self.paint.theme.prompt.color),
        ))
    }

    pub(super) fn step_menu(&mut self, action: Action) {
        let menu = self.menu();
        if menu.is_empty() {
            return;
        }
        let down = action == Action::MenuNext;
        if matches!(
            menu.first(),
            Some(MenuEntry::Pick { .. } | MenuEntry::Hit { .. })
        ) {
            self.list.step_picker(down, &menu);
            // A search's list moves the view with it.
            self.search_follow();
            return;
        }
        let (origin, origin_cursor) = match self.list.preview.take() {
            Some(p) if self.editor.text() == p.applied => (p.origin, p.origin_cursor),
            _ => (self.editor.text().to_string(), self.editor.cursor()),
        };
        self.list.step_completion(down, &menu);
        match self.list.picked {
            None => {
                self.editor.set_line_at(&origin, origin_cursor);
            }
            Some(at) => match &menu[at] {
                MenuEntry::Completion(c) => {
                    let applied = c.line.clone();
                    self.editor.set_line(&applied);
                    self.list.preview = Some(Preview {
                        origin,
                        origin_cursor,
                        applied,
                    });
                }
                MenuEntry::File {
                    start,
                    end,
                    lead,
                    path,
                    dir,
                    ..
                } => {
                    let token = file_token(lead, path, *dir, false);
                    self.preview_splice(origin, origin_cursor, *start, *end, &token);
                }
                MenuEntry::Mention {
                    start, end, name, ..
                } => {
                    let token = format!("@{name}");
                    self.preview_splice(origin, origin_cursor, *start, *end, &token);
                }
                MenuEntry::Hit { .. } | MenuEntry::Pick { .. } => {}
            },
        }
    }

    // Follow the selected prompt once per change, leaving subsequent
    // scrolling free to read its surroundings.
    pub(super) fn rewind_follow(&mut self, view: &View, menu: &[MenuEntry]) -> Option<Place> {
        let picked = self
            .list
            .highlighted(menu)
            .unwrap_or_else(|| self.list.anchor(menu));
        let id = match menu.get(picked) {
            Some(MenuEntry::Completion(c)) => c
                .line
                .strip_prefix(super::REWIND)
                .and_then(|id| id.parse().ok())
                .map(agent::session::EntryId),
            _ => None,
        };
        if self.list.followed == id {
            return None;
        }
        self.list.followed = id;
        let idx = id.and_then(|id| {
            view.surface
                .scrollback
                .iter()
                .position(|r| r.entry() == Some(id))
        })?;
        self.close_page();
        Some(Place {
            spot: Spot::Row(idx, 0),
            row: 0,
        })
    }
}

// Candidates and placeholders must never appear together.
pub(super) enum Assistance {
    None,
    Menu(Vec<MenuEntry>),
    Hint(String),
}

impl Assistance {
    fn new(menu: Vec<MenuEntry>, hint: Option<String>) -> Self {
        if !menu.is_empty() {
            Self::Menu(menu)
        } else if let Some(hint) = hint {
            Self::Hint(hint)
        } else {
            Self::None
        }
    }

    pub(super) fn into_parts(self) -> (Vec<MenuEntry>, Option<String>) {
        match self {
            Self::None => (Vec::new(), None),
            Self::Menu(menu) => (menu, None),
            Self::Hint(hint) => (Vec::new(), Some(hint)),
        }
    }
}

// What a path token is completed against.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Path {
    Workspace,
    Home,
    Directory,
}

// Active completion browsing snapshot while stepping through candidates:
// `origin` keeps the menu anchored while the selected candidate is filled into
// the editor, and `fill_start..fill_end` marks the quick-filled suffix that
// manual typing can overwrite.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Preview {
    pub origin: String,
    pub origin_cursor: usize,
    pub applied: String,
}

// Where the list over the line stands: its highlight and window, kept
// against the line it grew from, and what was done to it there.
#[derive(Default)]
pub(super) struct List {
    // The prompt the view last followed while its completion was selected.
    followed: Option<agent::session::EntryId>,
    // Which row is highlighted. `None` leaves completion candidates unhighlighted
    // until the user moves onto one.
    pub(super) picked: Option<usize>,
    // The first shown row, kept across frames: rebuilt from zero, the window
    // would pin the highlight to its bottom edge.
    pub(super) top: usize,
    // The line `picked` and `top` were set against: both are positions in
    // the list it grew, so another line starts over.
    picked_for: Option<String>,
    // Text for which the list stays closed after a paste or dismissal.
    dismissed_at: Option<String>,
    // A line a key put there, which dismissing its list takes back untouched.
    pub(super) seeded: Option<String>,
    // Completion preview currently placed into the editor via `MenuNext`/`MenuPrevious`.
    pub(super) preview: Option<Preview>,
    // A question's options marked so far, where several may be.
    pub(super) marked: BTreeSet<usize>,
}

fn file_token(lead: &str, path: &str, dir: bool, trailing_space: bool) -> String {
    if dir {
        format!("{lead}{path}/")
    } else if trailing_space {
        format!("{lead}{path} ")
    } else {
        format!("{lead}{path}")
    }
}

impl List {
    pub(super) fn dismiss(&mut self, line: &str) {
        self.dismissed_at = Some(line.to_string());
    }

    pub(super) fn clear_preview(&mut self) {
        if self.preview.take().is_some() {
            self.picked = None;
        }
    }

    // If `current` still matches the previewed line, stay anchored on `origin`;
    // otherwise drop stale preview state.
    pub(super) fn browsing(&mut self, current: &str) -> Option<(String, usize)> {
        if let Some(p) = &self.preview {
            if current == p.applied {
                return Some((p.origin.clone(), p.origin_cursor));
            }
            self.preview = None;
        }
        None
    }

    // Undo an active preview back to what the user typed before stepping.
    pub(super) fn take_preview(&mut self, current: &str) -> Option<(String, usize)> {
        let p = self.preview.take()?;
        self.picked = None;
        if current == p.applied {
            Some((p.origin, p.origin_cursor))
        } else {
            None
        }
    }

    // A fresh list: nothing highlighted on completions.
    pub(super) fn restart(&mut self) {
        (self.picked, self.top) = (None, 0);
        self.followed = None;
        self.preview = None;
    }

    // Kept against `line`: another one starts the list over.
    fn follow(&mut self, line: &str) {
        if self.picked_for.as_deref() != Some(line) {
            self.picked_for = Some(line.to_string());
            self.restart();
        }
    }

    // The row to keep visible in the menu viewport when `picked` is `None`:
    // the bottom, nearest the line, for completions/search; top for questions.
    pub(super) fn anchor(&self, menu: &[MenuEntry]) -> usize {
        let last = menu.len().saturating_sub(1);
        match menu.first() {
            Some(MenuEntry::Pick { .. }) => 0,
            _ => last,
        }
    }

    // Highlighted row, if any. Question pickers highlight their first/selected
    // option; completion lists stay unhighlighted until stepped into.
    pub(super) fn highlighted(&self, menu: &[MenuEntry]) -> Option<usize> {
        let last = menu.len().saturating_sub(1);
        if menu.is_empty() {
            return None;
        }
        match menu.first() {
            Some(MenuEntry::Pick { .. }) => Some(self.picked.unwrap_or(0).min(last)),
            Some(MenuEntry::Hit { .. }) => Some(self.picked.unwrap_or(last).min(last)),
            _ => self.picked.map(|at| at.min(last)),
        }
    }

    fn step_picker(&mut self, down: bool, menu: &[MenuEntry]) {
        let n = menu.len().saturating_sub(1);
        let at = self.highlighted(menu).unwrap_or(0);
        self.picked = Some(match down {
            true if at >= n => 0,
            true => at + 1,
            false if at == 0 => n,
            false => at - 1,
        });
    }

    fn step_completion(&mut self, down: bool, menu: &[MenuEntry]) {
        let last = menu.len().saturating_sub(1);
        self.picked = match (down, self.picked) {
            (true, None) => Some(0),
            (true, Some(at)) if at >= last => None,
            (true, Some(at)) => Some(at + 1),
            (false, None) => Some(last),
            (false, Some(0)) => None,
            (false, Some(at)) => Some(at - 1),
        };
    }

    // Where several may be picked, the option at `at` in or out.
    pub(super) fn mark(&mut self, at: usize) {
        if !self.marked.remove(&at) {
            self.marked.insert(at);
        }
    }
}

// One row the menu can offer: a completion of the line, a path, or a line
// a search found.
#[derive(Clone)]
pub(super) enum MenuEntry {
    Completion(Candidate),
    // A path: Tab splices `lead` and `path` over the token it grew from.
    File {
        start: usize,
        end: usize,
        show: String,
        lead: &'static str,
        path: String,
        dir: bool,
    },
    // A `@role` mention anywhere in the input: splices `@name ` over `start..end`.
    Mention {
        start: usize,
        end: usize,
        show: String,
        name: String,
        help: String,
    },
    // A hit: the row it is on, and which of that row's matches it is.
    Hit {
        show: String,
        k: usize,
    },
    // One of the first question's options, by its place.
    Pick {
        at: usize,
        show: String,
    },
}

impl MenuEntry {
    pub(super) fn show(&self) -> &str {
        match self {
            MenuEntry::Completion(c) => &c.show,
            MenuEntry::File { show, .. } | MenuEntry::Mention { show, .. } => show,
            MenuEntry::Hit { show, .. } | MenuEntry::Pick { show, .. } => show,
        }
    }

    pub(super) fn help(&self) -> &str {
        match self {
            MenuEntry::Completion(c) => &c.help,
            MenuEntry::Mention { help, .. } => help,
            MenuEntry::File { .. } | MenuEntry::Hit { .. } | MenuEntry::Pick { .. } => "",
        }
    }
}

// What heads the picked row of a menu when no band can show it.
const MENU_MARK: &str = "› ";

// A hit as the list shows it in `team` columns: its whole row, cut on the
// left only as far as keeps the hit from running off the right.
fn found_text(show: &str, k: usize, query: &str, team: usize) -> String {
    let hit = pi_store::text::found(show, query).get(k).cloned();
    let text = match hit {
        Some(r) if pi_store::text::width(&show[..r.end]) > team => {
            pi_store::text::clip_left(show, r.start, team / 2)
        }
        _ => show.to_string(),
    };
    pi_store::text::clip(&text, team)
}

// What workspace-dependent completions answer with, read lazily: opening
// every archive and forking git upfront was a noticeable startup pause.
pub(super) struct Lists {
    pub(super) store: Store,
    pub(super) workspace: std::path::PathBuf,
    pub(super) sessions: std::cell::OnceCell<Vec<ResumeChoice>>,
    // The store's version `sessions` was read at.
    pub(super) sessions_at: u64,
    worktrees: std::cell::OnceCell<Vec<Choice>>,
    // The checkouts `worktrees` is built from, kept for what the menu's
    // notes cannot say: the bar draws the branch itself.
    pub(super) checkouts: std::cell::OnceCell<Vec<core::worktree::Tree>>,
    pub(super) editable: std::cell::OnceCell<Vec<EditChoice>>,
    // The flags that choose which files `/edit` offers.
    pub(super) pinned: pi_core::args::Pinned,
}

impl Lists {
    pub(super) fn new(store: Store, workspace: std::path::PathBuf) -> Self {
        Self {
            store,
            workspace,
            sessions: std::cell::OnceCell::new(),
            sessions_at: 0,
            worktrees: std::cell::OnceCell::new(),
            checkouts: std::cell::OnceCell::new(),
            editable: std::cell::OnceCell::new(),
            pinned: Default::default(),
        }
    }

    // The files `/edit` offers in this workspace.
    pub(super) fn editable(&self) -> &[EditChoice] {
        self.editable.get_or_init(|| {
            core::resolve::editable(&self.pinned, &self.workspace)
                .into_iter()
                .map(EditChoice::from)
                .collect()
        })
    }

    // Drops the session list once the store has written since it was read:
    // whatever saved, renamed or moved a session needn't say so.
    pub(super) fn catch_up(&mut self) {
        let now = self.store.version();
        if self.sessions_at != now {
            self.sessions.take();
            self.sessions_at = now;
        }
    }

    pub(super) fn sessions(&self) -> &[ResumeChoice] {
        self.sessions
            .get_or_init(|| self.store.choices(&self.workspace))
    }

    // The checkouts with the branch each is on. Empty outside a git
    // repository, where there is nothing to offer.
    pub(super) fn checkouts(&self) -> &[core::worktree::Tree] {
        self.checkouts
            .get_or_init(|| core::worktree::list(&self.workspace).unwrap_or_default())
    }

    // The checkouts as the worktree menu offers them: the branch where it
    // says more than the name.
    fn worktrees(&self) -> &[Choice] {
        self.worktrees.get_or_init(|| {
            self.checkouts()
                .iter()
                .map(|t| Choice {
                    name: t.name.clone(),
                    note: t.branch_note().unwrap_or_default().to_string(),
                })
                .collect()
        })
    }

    // What's known about the checkouts without asking git: `None` until
    // read, and never forks.
    #[cfg(test)]
    pub(super) fn checkouts_read(&self) -> Option<&[core::worktree::Tree]> {
        self.checkouts.get().map(Vec::as_slice)
    }

    // Settings or files offered by `/edit` changed.
    pub(super) fn forget_editable(&mut self) {
        self.editable.take();
    }

    // A switch or a removed checkout can change every workspace list.
    pub(super) fn forget(&mut self) {
        self.sessions.take();
        self.worktrees.take();
        self.checkouts.take();
        self.forget_editable();
    }

    // Points at a workspace, dropping the last one's answers. A repository's
    // checkouts stay unless the read cannot answer for the workspace.
    pub(super) fn at(&mut self, workspace: &std::path::Path) {
        let elsewhere =
            core::worktree::main_root(workspace) != core::worktree::main_root(&self.workspace);
        // By the path it was listed under, not the one that holds it: a checkout
        // made inside a listed one is held by it and is still a stop of its own.
        let unnamed = self.checkouts.get().is_some_and(|trees| {
            match core::worktree::holding(trees, workspace) {
                Some(tree) if tree.path == workspace => false,
                Some(_) => core::worktree::git_dir(workspace).is_some(),
                None => true,
            }
        });
        if elsewhere || unnamed {
            self.checkouts.take();
        }
        self.workspace = workspace.to_path_buf();
        self.sessions.take();
        self.worktrees.take();
        self.forget_editable();
    }
}
