//! A tool call as the screen draws it: its own line, and the rows it holds
//! under it. A call inside a run's group and a call standing alone are this
//! same thing — only where it sits, and so how many rows it may take, differs.

use std::ops::Range;
use std::sync::Arc;
use std::time::Duration;

use ratatui::text::Line;

use std::cell::RefCell;

use super::steps::{STEP_INDENT, StepMark, text_team};
use super::{Fold, Opening, page_of};
use crate::render::{self, Outcome, Paint};
use crate::tui::browse::PageLine;
use crate::tui::open::{FileLoc, FileTarget, split_location};
use pi_store::text;

/// One row under a call's line: what it was made with, or what came back.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Part {
    /// A line of the argument the call was made with — a command, a path.
    Argument(String),
    /// The blank row parting one block from the next.
    Gap,
    /// A line the tool sketched as output: what the command printed, before
    /// what it changed.
    Output(String),
    /// A line of the result as the tool wrote it, when it sketched nothing.
    Result(String),
    /// What came back, as a change: the rows a tool sketched for the screen.
    Change(String),
}

/// The rows a row draws under a call's line: the one block it keeps of the
/// page, and the argument's leading line when the line above does not read it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Glimpse {
    /// Whether the body's leading row, the argument's line, is the row's too.
    lead: bool,
    /// The body rows of the block the row draws, its parting blank row first.
    block: Range<usize>,
}

impl Glimpse {
    // How many rows the row draws under its line.
    fn len(&self) -> usize {
        usize::from(self.lead) + self.block.len()
    }

    // The body rows the row draws under its line, in order.
    fn rows(self) -> impl Iterator<Item = usize> {
        self.lead.then_some(0).into_iter().chain(self.block)
    }
}

/// A tool call, however it came out.
#[derive(Debug, Clone)]
pub struct Call {
    pub outcome: Outcome,
    pub name: String,
    // The line as it reads after the mark: the name and the call's own first
    // word, composed once so a clip and a click weigh the same text.
    text: String,
    // Every row it holds, in the order the page reads them.
    body: Vec<Part>,
    // Compact inline preview used for file-change calls so large diffs don't
    // flood the transcript unasked; `None` for other calls, which show their
    // whole body inline.
    glimpse: Option<Glimpse>,
    // Where the call ran, when not the workspace root.
    cwd: Option<String>,
    // The file it works on, when it names one: what a right click opens.
    file: Option<Arc<FileTarget>>,
    pub took: Option<Duration>,
    // Open where it stands, or closed to its own line. Its place sets this
    // when it lands; from then it is the reader's.
    open: bool,
    // Its rows as the last frame laid them out: painting the body per row
    // made every redraw cost the call's whole text.
    painted: RefCell<Option<Painted>>,
}

// A call's rows for one place: another width, budget, open state or line
// under the pointer is another picture.
#[derive(Debug, Clone)]
struct Painted {
    width: usize,
    rows: usize,
    open: bool,
    hover: Option<usize>,
    lines: Vec<(Line<'static>, Option<Line<'static>>)>,
}

impl PartialEq for Call {
    fn eq(&self, other: &Self) -> bool {
        self.outcome == other.outcome
            && self.name == other.name
            && self.text == other.text
            && self.body == other.body
            && self.glimpse == other.glimpse
            && self.cwd == other.cwd
            && self.file == other.file
            && self.took == other.took
            && self.open == other.open
    }
}

impl Eq for Call {}

// One block of a call's body, after the blank row that parts it from the block
// before it. Answers the rows it holds, that blank row first.
fn block(
    body: &mut Vec<Part>,
    rows: &[&str],
    part: fn(String) -> Part,
    heads: fn(&str) -> bool,
) -> Range<usize> {
    if rows.is_empty() {
        return 0..0;
    }
    let at = body.len();
    if !body.is_empty() {
        body.push(Part::Gap);
    }
    for &line in rows {
        if heads(line) && !body.is_empty() && !matches!(body.last(), Some(Part::Gap)) {
            body.push(Part::Gap);
        }
        body.push(part(line.to_owned()));
    }
    at..body.len()
}

impl Call {
    /// A call as its result leaves it: `screen` is what the tool said of
    /// itself — its first line the call's line, any rows under it what it
    /// drew for the screen — `argument` the text it was made with, and
    /// `result` what the call answered, once that is known.
    pub fn new(
        outcome: Outcome,
        name: &str,
        screen: &str,
        argument: &str,
        result: Option<&str>,
    ) -> Self {
        // A line naming its tool alone says nothing of what it was made with:
        // the argument tells it, when that reads as one.
        let recovered;
        let screen = if screen.trim() == name {
            recovered = serde_json::from_str(argument)
                .map(|args| tool::summary(&args).into_owned())
                .unwrap_or_else(|_| argument.to_string());
            recovered.as_str()
        } else {
            screen
        };
        let mut rows = screen.lines();
        let head = rows.next().unwrap_or_default().trim();
        // The page keeps what the call's own line does not already read: a
        // command is that line, and what it carries below is not.
        let first = argument.lines().next().unwrap_or_default().trim();
        let head_reads = !first.is_empty() && !head.is_empty() && head.contains(first);
        let argument = argument.lines().skip(usize::from(head_reads));
        // What the tool sketched is what a screen shows; the result is the
        // fallback for a tool that sketched nothing. A command that changed
        // files says three things — what it ran, what it printed, what it
        // changed — and a blank row parts each from the one before it.
        let (output, change): (Vec<_>, Vec<_>) =
            rows.partition(|line| matches!(tool::row::kind(line), tool::row::Kind::Output(_)));
        let result: Vec<_> = result
            .filter(|_| output.is_empty() && change.is_empty())
            .into_iter()
            .flat_map(|out| pi_core::core::tools::shown(name, out))
            .collect();
        let mut body: Vec<_> = argument
            .map(|line| Part::Argument(line.to_owned()))
            .collect();
        let lead = !head_reads && !body.is_empty();
        block(&mut body, &output, Part::Output, |_| false);
        // A command that changed several files parts them: a blank row before
        // each file's head, so the rows under a name stay its own.
        let mut change_at = block(&mut body, &change, Part::Change, |line| {
            matches!(tool::row::kind(line), tool::row::Kind::File { .. })
        });
        block(&mut body, &result, Part::Result, |_| false);
        // Only file-change calls keep a compact glimpse: the change block and
        // the argument's leading line when the call's line doesn't read it.
        let glimpse = (!change_at.is_empty()).then(|| {
            if !lead && matches!(body.get(change_at.start), Some(Part::Gap)) {
                change_at.start += 1;
            }
            Glimpse {
                lead,
                block: change_at,
            }
        });
        Self {
            outcome,
            name: name.to_string(),
            text: tool::label(name, head),
            body,
            cwd: None,
            file: None,
            took: None,
            // A change is what a call shows unasked; anything else waits for
            // a click, or for the group it folds into to open with it.
            open: glimpse.is_some(),
            glimpse,
            painted: RefCell::new(None),
        }
    }

    /// Where the call ran, when not the workspace root.
    pub fn in_cwd(mut self, cwd: Option<String>) -> Self {
        self.cwd = cwd;
        self.painted = RefCell::new(None);
        self
    }

    /// How long the call ran, if known.
    pub fn timed(mut self, took: Option<Duration>) -> Self {
        self.took = took;
        self.painted = RefCell::new(None);
        self
    }

    /// The file the call works on, when it names one.
    pub fn on_file(mut self, file: Option<std::path::PathBuf>) -> Self {
        self.file = file.map(|path| {
            Arc::new(FileTarget {
                path,
                loc: self.file_loc(),
            })
        });
        self
    }

    /// The file the call works on, when it names one: what a right click opens.
    pub fn file(&self) -> Option<&std::path::Path> {
        self.file.as_ref().map(|file| file.path.as_path())
    }

    pub(in crate::tui) fn file_target(&self) -> Option<(&std::path::Path, FileLoc)> {
        self.file
            .as_ref()
            .map(|file| (file.path.as_path(), file.loc))
    }

    // Resolve the location once when the call lands. Hover only needs the heading.
    fn file_loc(&self) -> FileLoc {
        match self.change_line() {
            Some(line) => FileLoc {
                line: Some(line),
                col: None,
            },
            None => {
                let head = self.text.trim();
                let head = head.strip_suffix(" more").unwrap_or(head);
                let first = head.split('…').next().unwrap_or(head);
                split_location(first.trim()).1
            }
        }
    }

    fn change_line(&self) -> Option<usize> {
        let mut fallback = None;
        for part in &self.body {
            let Part::Change(line) = part else {
                continue;
            };
            let tool::row::Kind::Line { sign, n, .. } = tool::row::kind(line) else {
                continue;
            };
            if n == 0 {
                continue;
            }
            if sign != tool::row::Sign::Kept {
                return Some(n);
            }
            fallback.get_or_insert(n);
        }
        fallback
    }

    /// Whether it landed well: a failed call is read on its own line.
    pub fn landed_well(&self) -> bool {
        matches!(self.outcome, Outcome::Done | Outcome::Warned)
    }

    /// Whether it has rows under its line, whoever landed it: a failed call
    /// keeps its own line and opens the same way.
    pub fn openable(&self) -> bool {
        !self.body.is_empty()
    }

    /// Whether what it holds is a change to files rather than output: the
    /// rows a tool drew, which want a line of their own.
    pub fn changed(&self) -> bool {
        self.glimpse.is_some()
    }

    /// Whether it stands open.
    pub fn open(&self) -> bool {
        self.open
    }

    /// Open where it has rows to show, or closed to its own line.
    pub fn open_to(&mut self, open: bool) {
        self.open = open && self.openable();
    }

    /// The reader opened it, or closed it: the opposite of where it stands.
    pub fn toggle(&mut self) {
        self.open_to(!self.open);
    }

    /// The rows it would take open where nothing bounds it: what a caller
    /// weighs it by before it is opened.
    pub fn height(&self) -> usize {
        self.height_in(usize::MAX)
    }

    /// The rows it takes, `rows` being what its place allows: its own line,
    /// then as much of its body as fits, and the count row when more is left.
    /// A place that bounds nothing says so with `usize::MAX`.
    pub fn len(&self, rows: usize) -> usize {
        match self.open {
            true => self.height_in(rows),
            false => 1,
        }
    }

    // The rows it takes open in a place that allows `rows`.
    fn height_in(&self, rows: usize) -> usize {
        let (body, left) = self.shown(rows);
        1 + body + usize::from(left > 0)
    }

    fn preview(&self) -> Glimpse {
        self.glimpse.clone().unwrap_or(Glimpse {
            lead: false,
            block: 0..self.body.len(),
        })
    }

    /// How much of the body fits under the line, and how much is left: the
    /// count row takes its row from what the line leaves, so a preview that
    /// fills the place leaves it none and gives up a row to it. A place that
    /// bounds nothing (`usize::MAX`) has room for both.
    fn shown(&self, rows: usize) -> (usize, usize) {
        let team = rows.saturating_sub(1);
        if team == 0 {
            return (0, 0);
        }
        let drawn = self.preview().len();
        let short = drawn < self.body.len() || drawn > team;
        let body = drawn.min(team.saturating_sub(usize::from(short)));
        (body, self.body.len().saturating_sub(body))
    }

    /// Whether line `j` is the count that reads the rest on a page.
    pub fn page_row(&self, j: usize, rows: usize) -> bool {
        if !self.open || j == 0 {
            return false;
        }
        let (body, left) = self.shown(rows);
        left > 0 && j == 1 + body
    }

    /// Whether line `j` answers a click: its own line opens or closes it, the
    /// count under it reads the rest on a page.
    pub fn opens_at(&self, j: usize, rows: usize, width: usize) -> bool {
        self.click_line(j, width).is_some() || self.page_row(j, rows)
    }

    /// Whether its own line says less than it holds: more of it than the
    /// width shows.
    pub fn cut(&self, width: usize) -> bool {
        text::width(&self.text) > text_team(width, &self.tail())
    }

    // Grouped calls have one screen row per body line. Check only when
    // deciding whether to open a call that already fits by row count.
    pub(super) fn body_cut(&self, width: usize) -> bool {
        let available = width.saturating_sub(text::width(STEP_INDENT));
        self.body.iter().any(|part| match part {
            Part::Argument(line) | Part::Output(line) | Part::Result(line) => {
                text::width(line) > available
            }
            // File changes always have their own row outside the group.
            Part::Gap | Part::Change(_) => false,
        })
    }

    /// The call's line: its mark, its name and what it was made with.
    pub fn head(
        &self,
        hovered: bool,
        paint: &Paint,
        width: usize,
    ) -> (Line<'static>, Option<Line<'static>>) {
        let border = Line::from(StepMark::Ended(self.outcome).spans(hovered, paint));
        let tail = self.tail();
        // Opened, the line reads whole and what the tail said is below it.
        let cut;
        let text = match self.open {
            true => self.text.as_str(),
            false => {
                cut = text::clip(&self.text, text_team(width, &tail));
                &cut
            }
        };
        let mut spans = paint.tool_call(&self.name, text, hovered);
        if !self.open {
            spans.push(paint.span_hovered(hovered, &paint.theme.muted, tail));
        }
        (Line::from(spans), Some(border))
    }

    /// Line `j` of the call, `rows` being what its place allows: its own line
    /// at 0, what it holds under it, and the count last. `hover` is the line
    /// under the pointer, in the call's own rows.
    pub fn line(
        &self,
        j: usize,
        rows: usize,
        hover: Option<usize>,
        paint: &Paint,
        width: usize,
    ) -> (Line<'static>, Option<Line<'static>>) {
        let mut painted = self.painted.borrow_mut();
        let lines = match &mut *painted {
            Some(had)
                if had.width == width
                    && had.rows == rows
                    && had.open == self.open
                    && had.hover == hover =>
            {
                &mut had.lines
            }
            slot => {
                let lines = self.lay(rows, hover, paint, width);
                &mut slot
                    .insert(Painted {
                        width,
                        rows,
                        open: self.open,
                        hover,
                        lines,
                    })
                    .lines
            }
        };
        lines.get(j).cloned().unwrap_or_default()
    }

    // Lay out the visible rows once, in the order the cache serves them.
    fn lay(
        &self,
        rows: usize,
        hover: Option<usize>,
        paint: &Paint,
        width: usize,
    ) -> Vec<(Line<'static>, Option<Line<'static>>)> {
        let (body, left) = self.shown(rows);
        let mut lines = Vec::with_capacity(1 + body + usize::from(left > 0));
        lines.push(self.head(hover == Some(0), paint, width));
        let team = render::result_team(width);
        for at in self.preview().rows().take(body) {
            lines.push((self.part(at, paint, team), Some(Line::from(STEP_INDENT))));
        }
        if left > 0 {
            let hint = paint.action_hint(hover == Some(lines.len()), format!("{left} more"));
            lines.push((Line::from(hint), Some(Line::from(STEP_INDENT))));
        }
        lines
    }

    /// One row of what the call holds, in the voice its kind asks for.
    fn part(&self, at: usize, paint: &Paint, team: usize) -> Line<'static> {
        match &self.body[at] {
            Part::Argument(text) => Line::from(paint.call_line(&self.name, text)),
            Part::Gap => Line::default(),
            // What it printed reads as it came, in the muted voice the change
            // rows keep their headers in.
            Part::Output(text) => Line::from(paint.span(&paint.theme.muted, text.clone())),
            Part::Result(text) => Line::from(text.clone()),
            Part::Change(text) => render::change(text, paint, team),
        }
    }

    // Where it ran and how long for, kept whole when the text is cut.
    fn tail(&self) -> String {
        render::tail(self.cwd.as_deref(), &render::ran_for(self.took))
    }
}

#[cfg(test)]
// A call that landed well, as the screen holds one.
pub(crate) fn test_call(name: &str, screen: &str, argument: &str, answer: &str) -> Call {
    Call::new(Outcome::Done, name, screen, argument, Some(answer))
}

impl Fold for Call {
    fn is_open(&self) -> bool {
        self.open
    }

    fn flip(&mut self) {
        self.toggle();
    }

    fn expandable(&self) -> bool {
        self.openable()
    }

    // Its own line opens or closes it, whatever the rows it was given.
    fn click_line(&self, i: usize, width: usize) -> Option<usize> {
        (i == 0 && (self.open || self.expandable() || self.cut(width))).then_some(0)
    }

    // The count under it reads the rest on a page, so a click on any line it
    // answers is answered by that line.
    fn click_at(&self, i: usize, rows: usize, width: usize) -> Option<usize> {
        self.opens_at(i, rows, width).then_some(i)
    }

    // Only its own line opens or closes it here: the count is the page's.
    fn toggle_at(&mut self, i: usize, width: usize, _screen: usize) -> bool {
        self.click_line(i, width).is_some() && {
            self.flip();
            true
        }
    }

    // A count row, and a line the width cuts, read whole on a page.
    fn paged(&self, i: usize, rows: usize, width: usize) -> bool {
        self.page_row(i, rows) || self.cut(width)
    }

    fn opening(&self, _i: usize, paint: &Paint) -> Option<Opening> {
        Some(self.page(paint))
    }
}

impl Call {
    /// The page that reads it whole: its own line, then every row it holds.
    pub fn page(&self, paint: &Paint) -> Opening {
        let (head, border) = self.head(false, paint, usize::MAX);
        page_of(
            std::iter::once((PageLine::from(head), border))
                .chain((0..self.body.len()).map(|at| {
                    let line = self.part(at, paint, usize::MAX);
                    (PageLine::from(line), Some(Line::from(STEP_INDENT)))
                }))
                .collect(),
        )
    }
}
