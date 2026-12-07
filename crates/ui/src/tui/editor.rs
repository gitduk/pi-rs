//! The line being typed: a text buffer, a caret, and the history behind it.

use pi_store::keys::Action;
use pi_store::text::{ceil_boundary, floor_boundary, grapheme_width, graphemes};
use ratatui::text::{Line, Span};

use crate::render::Paint;

/// How a pasted image is named on the line, up to its number.
pub const IMAGE_TAG: &str = "[Image #";

#[derive(Default)]
pub struct Editor {
    text: String,
    // Byte offset of the caret. Always on a grapheme boundary.
    cursor: usize,
    history: Vec<String>,
    // The session this list belongs to; recall is a session's own.
    owner: Option<String>,
    // Where Up/Down currently sit. `history.len()` means the line being typed.
    at: usize,
    // The line being typed, parked while history is being browsed.
    draft: String,
    // The styled first-row sigil, so the theme can restyle it.
    prompt: Span<'static>,
    // One sigil per bang count: `!` then `!!`.
    prompt_bangs: [Span<'static>; 2],
}

impl Editor {
    pub fn set_prompts(&mut self, prompt: Span<'static>, bangs: [Span<'static>; 2]) {
        self.prompt = prompt;
        self.prompt_bangs = bangs;
    }

    pub fn is_empty(&self) -> bool {
        self.text.is_empty()
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    /// The caret's logical line, without its newline.
    pub fn current_line(&self) -> &str {
        &self.text[self.line_start()..self.line_end()]
    }

    /// Replace the whole buffer, caret at the end. For accepting a completion.
    pub fn set_line(&mut self, line: &str) {
        self.set_line_at(line, line.len());
    }

    /// Replace the whole buffer, clamping `cursor` onto a character boundary.
    pub fn set_line_at(&mut self, line: &str, cursor: usize) {
        self.text.clear();
        self.text.push_str(line);
        self.cursor = ceil_boundary(&self.text, cursor.min(self.text.len()));
    }

    /// Lines recalled with Up, oldest first.
    pub fn history(&self) -> &[String] {
        &self.history
    }

    /// Seed recall with `lines`, read for the session `owner`: oldest first,
    /// a repeated line keeping its latest place, and written back there.
    pub fn seed_history(&mut self, owner: String, lines: Vec<String>) {
        let mut seen = std::collections::HashSet::new();
        let mut kept: Vec<String> = lines
            .into_iter()
            .rev()
            .filter(|l| seen.insert(l.clone()))
            .collect();
        kept.reverse();
        self.history = kept;
        self.owner = Some(owner);
        self.at = self.history.len();
    }

    /// The session this list belongs to; nothing is filed without one.
    pub fn owner(&self) -> Option<&str> {
        self.owner.as_deref()
    }

    pub fn clear(&mut self) {
        self.text.clear();
        self.cursor = 0;
        self.at = self.history.len();
    }

    /// Hand over the line. What is recalled with Up is the caller's call —
    /// hand it to [`remember`](Self::remember) to file it.
    pub fn take(&mut self) -> String {
        let line = std::mem::take(&mut self.text);
        self.cursor = 0;
        self.at = self.history.len();
        self.draft.clear();
        line
    }

    /// File a handed-over line for recall. A line sent before moves to the
    /// end rather than taking a second history slot.
    pub fn remember(&mut self, line: &str) {
        if !line.trim().is_empty() {
            self.history.retain(|l| l != line);
            self.history.push(line.to_string());
        }
        self.at = self.history.len();
    }
    /// Hand over the composed line (parked in `draft` while browsing
    /// history), clearing back to the bottom of recall.
    pub fn take_composing(&mut self) -> String {
        let line = if self.at == self.history.len() {
            std::mem::take(&mut self.text)
        } else {
            std::mem::take(&mut self.draft)
        };
        self.text.clear();
        self.cursor = 0;
        self.at = self.history.len();
        self.draft.clear();
        line
    }

    pub fn cursor(&self) -> usize {
        self.cursor
    }

    /// Replace `[start..end)` with `s`, caret landing after it. For an
    /// @-completion mid-line — `set_line` would strand the caret at the end.
    pub fn splice(&mut self, start: usize, end: usize, s: &str) {
        let start = floor_boundary(&self.text, start);
        let end = ceil_boundary(&self.text, end);
        self.text.replace_range(start..end, s);
        self.cursor = ceil_boundary(&self.text, start + s.len());
    }

    pub fn insert(&mut self, c: char) {
        self.text.insert(self.cursor, c);
        self.cursor = ceil_boundary(&self.text, self.cursor + c.len_utf8());
    }

    pub fn insert_str(&mut self, s: &str) {
        self.text.insert_str(self.cursor, s);
        self.cursor = ceil_boundary(&self.text, self.cursor + s.len());
    }

    /// A key table's text edit done on the buffer; false for any other
    /// action. Every line that takes typing edits through here.
    pub fn edit(&mut self, action: Action) -> bool {
        match action {
            Action::DeleteCharBack => self.backspace_tag(),
            Action::DeleteCharForward => self.delete_tag(),
            Action::DeleteWordBack => self.kill_word_back(),
            Action::DeleteToLineEnd => self.kill_to_end(),
            Action::DeleteToLineStart => self.kill_to_start(),
            Action::DeleteLine => self.delete_line(),
            Action::MoveCharLeft => self.left(),
            Action::MoveCharRight => self.right(),
            Action::MoveWordLeft => self.word_left(),
            Action::MoveWordRight => self.word_right(),
            Action::MoveWordNext => self.word_next(),
            Action::MoveLineStart => self.home(),
            Action::MoveLineEnd => self.end(),
            Action::MoveLineFirstNonBlank => self.first_non_blank(),
            _ => return false,
        }
        true
    }

    pub fn backspace(&mut self) {
        let Some((at, _)) = graphemes(&self.text[..self.cursor]).next_back() else {
            return;
        };
        self.text.replace_range(at..self.cursor, "");
        self.cursor = ceil_boundary(&self.text, at);
    }

    /// `backspace`, but a pasted image's `[Image #n …]` goes whole: half a
    /// tag names no image.
    pub fn backspace_tag(&mut self) {
        match self.tag_ending_at(self.cursor) {
            Some(at) => self.splice(at, self.cursor, ""),
            None => self.backspace(),
        }
    }

    // Where the image tag whose `]` sits just before `end` begins, if one does.
    fn tag_ending_at(&self, end: usize) -> Option<usize> {
        let body = self.text[..end].strip_suffix(']')?;
        let at = body.rfind(IMAGE_TAG)?;
        (!body[at..].contains(']')).then_some(at)
    }

    /// `delete`, the same way forward.
    pub fn delete_tag(&mut self) {
        let after = &self.text[self.cursor..];
        if after.starts_with(IMAGE_TAG)
            && let Some(close) = after.find(']')
        {
            let end = self.cursor + close + 1;
            self.text.replace_range(self.cursor..end, "");
            self.cursor = ceil_boundary(&self.text, self.cursor);
        } else {
            self.delete();
        }
    }

    pub fn delete(&mut self) {
        let end = graphemes(&self.text[self.cursor..])
            .next()
            .map(|(_, g)| self.cursor + g.len());
        if let Some(end) = end {
            self.text.replace_range(self.cursor..end, "");
            self.cursor = ceil_boundary(&self.text, self.cursor);
        }
    }

    pub fn left(&mut self) {
        if let Some((at, _)) = graphemes(&self.text[..self.cursor]).next_back() {
            self.cursor = at;
        }
    }

    pub fn right(&mut self) {
        if let Some((_, g)) = graphemes(&self.text[self.cursor..]).next() {
            self.cursor += g.len();
        }
    }

    fn word_start(&self) -> usize {
        let head = &self.text[..self.cursor];
        let trimmed = head.trim_end_matches(char::is_whitespace);
        let Some((_, last)) = graphemes(trimmed).next_back() else {
            return 0;
        };
        let word = word_grapheme(last);
        graphemes(trimmed)
            .rev()
            .find(|(_, g)| g.chars().all(char::is_whitespace) || word_grapheme(g) != word)
            .map_or(0, |(i, g)| i + g.len())
    }

    fn word_end(&self) -> usize {
        let tail = &self.text[self.cursor..];
        let skipped = blank_prefix(tail);
        self.cursor + skipped + word_run(&tail[skipped..])
    }

    pub fn word_left(&mut self) {
        self.cursor = self.word_start();
    }

    pub fn word_right(&mut self) {
        self.cursor = self.word_end();
    }

    /// Past this word and its trailing space, landing at the next word's
    /// start — vim's `w`, as `word_right` is vim's `e`.
    pub fn word_next(&mut self) {
        let tail = &self.text[self.cursor..];
        let word = word_run(tail);
        let rest = &tail[word..];
        let space = blank_prefix(rest);
        self.cursor += word + space;
    }

    /// An image tag counts as one word.
    pub fn kill_word_back(&mut self) {
        let end = self.text[..self.cursor].trim_end().len();
        let start = self.tag_ending_at(end).unwrap_or_else(|| self.word_start());
        self.text.replace_range(start..self.cursor, "");
        self.cursor = ceil_boundary(&self.text, start);
    }

    // The caret line's edges: the byte after its newline (or 0), and the
    // index of its newline (or the buffer's end).
    fn line_start(&self) -> usize {
        self.text[..self.cursor].rfind('\n').map_or(0, |i| i + 1)
    }

    fn line_end(&self) -> usize {
        self.text[self.cursor..]
            .find('\n')
            .map_or(self.text.len(), |i| self.cursor + i)
    }

    /// To the start of the current visual line, not of the whole buffer: a
    /// multi-line prompt otherwise has no way to reach a line's own start.
    pub fn home(&mut self) {
        self.cursor = self.line_start();
    }

    pub fn end(&mut self) {
        self.cursor = floor_boundary(&self.text, self.line_end());
    }

    /// The line's first non-blank character, vim's `^`.
    pub fn first_non_blank(&mut self) {
        self.home();
        let line = &self.text[self.cursor..self.line_end()];
        self.cursor += blank_prefix(line);
    }

    /// The whole buffer's ends, not one line's.
    pub fn buffer_start(&mut self) {
        self.cursor = 0;
    }

    pub fn buffer_end(&mut self) {
        self.cursor = self.text.len();
    }

    pub fn kill_to_end(&mut self) {
        let end = self.line_end();
        self.text.replace_range(self.cursor..end, "");
        self.cursor = ceil_boundary(&self.text, self.cursor);
    }

    pub fn kill_to_start(&mut self) {
        let start = self.line_start();
        self.text.replace_range(start..self.cursor, "");
        self.cursor = start;
    }

    /// The caret's line, whole, plus the newline that would join its
    /// neighbours — the rows above and below always close up.
    pub fn delete_line(&mut self) {
        let (start, end) = (self.line_start(), self.line_end());
        self.cursor = start;
        if end < self.text.len() {
            self.text.replace_range(start..end + 1, "");
        } else if start > 0 {
            self.text.replace_range(start - 1..end, "");
            self.cursor = self.text.len();
            self.home();
        } else {
            self.text.clear();
            self.cursor = 0;
        }
    }

    /// Empty the caret's line: vim's `S` and `cc`.
    pub fn clear_line(&mut self) {
        let (start, end) = (self.line_start(), self.line_end());
        self.text.replace_range(start..end, "");
        self.cursor = start;
    }

    /// A fresh empty line beside the caret's, the caret on it: vim's `o`
    /// and `O`. Landing in Insert is the caller's business.
    pub fn open_below(&mut self) {
        let end = floor_boundary(&self.text, self.line_end());
        self.text.insert(end, '\n');
        self.cursor = end + 1;
    }

    pub fn open_above(&mut self) {
        let start = self.line_start();
        self.text.insert(start, '\n');
        self.cursor = start;
    }

    /// Whether `up` would leave the line being typed for history: the caret
    /// on its first line, history not yet entered.
    pub fn recalls_next(&self) -> bool {
        self.at == self.history.len() && self.line_start() == 0
    }

    /// Older, unless the caret has a line of this buffer above it to walk
    /// first.
    pub fn up(&mut self) {
        if self.caret_up() {
            return;
        }
        if self.at == 0 {
            return;
        }
        if self.at == self.history.len() {
            self.draft = self.text.clone();
        }
        self.at -= 1;
        self.text = self.history[self.at].clone();
        self.cursor = self.text.len();
    }

    /// Newer, over the lines below the caret first, as `up` walks the ones
    /// above.
    pub fn down(&mut self) {
        if self.caret_down() {
            return;
        }
        if self.at >= self.history.len() {
            return;
        }
        self.at += 1;
        self.text = match self.history.get(self.at) {
            Some(line) => line.clone(),
            None => std::mem::take(&mut self.draft),
        };
        self.cursor = self.text.len();
    }

    // The line above the caret, and whether there was one: the caller recalls
    // an entry when there was not.
    fn caret_up(&mut self) -> bool {
        let start = self.line_start();
        if start == 0 {
            return false;
        }
        let col = cols(&self.text[start..self.cursor]);
        let prev = self.text[..start - 1].rfind('\n').map_or(0, |i| i + 1);
        self.cursor = prev + at_col(&self.text[prev..start - 1], col);
        true
    }

    fn caret_down(&mut self) -> bool {
        let start = self.line_start();
        let col = cols(&self.text[start..self.cursor]);
        let Some(nl) = self.text[self.cursor..].find('\n').map(|i| self.cursor + i) else {
            return false;
        };
        let next_end = self.text[nl + 1..]
            .find('\n')
            .map_or(self.text.len(), |i| nl + 1 + i);
        self.cursor = nl + 1 + at_col(&self.text[nl + 1..next_end], col);
        true
    }

    /// The rows to paint and the caret's position among them. Wrapped here
    /// (not by the terminal) so the live region's row-counting repaint works.
    pub fn view(&self, paint: &Paint, width: usize) -> (Vec<Line<'static>>, (u16, u16)) {
        // Leading bangs are the sigil a shell line wears, not its text.
        let bangs = pi_core::input::bangs(&self.text);
        let body = &self.text[bangs..];
        let cursor = self.cursor.saturating_sub(bangs);
        let prompt = match bangs {
            0 => self.prompt.clone(),
            n => self.prompt_bangs[n - 1].clone(),
        };
        // The prompt is painted with the body, so its width is measured the
        // same way the body's is: never assumed, always what is on screen.
        let prompt_w = prompt.width();

        let avail = width.saturating_sub(prompt_w).max(1);
        let mut rows: Vec<String> = Vec::new();
        let mut row = String::new();
        let mut used = 0usize;
        let mut caret = None;

        for (i, g) in graphemes(body) {
            if g.contains('\n') {
                if i == cursor {
                    caret = Some((rows.len() as u16, (prompt_w + used) as u16));
                }
                rows.push(std::mem::take(&mut row));
                used = 0;
                continue;
            }
            let mut w = grapheme_width(g, used);
            if used + w > avail && used > 0 {
                rows.push(std::mem::take(&mut row));
                used = 0;
                w = grapheme_width(g, used);
            }
            // After the wrap, so a caret sitting exactly on the break lands at
            // the start of the new row rather than off the end of the old one.
            if i == cursor {
                caret = Some((rows.len() as u16, (prompt_w + used) as u16));
            }
            // A session is drawn as the spaces it runs to; the text keeps the session.
            if g == "\t" {
                row.extend(std::iter::repeat_n(' ', w));
            } else {
                row.push_str(g);
            }
            used += w;
        }
        let caret = match caret {
            Some(caret) => caret,
            // Past a full row the caret has no column left: it starts the next.
            None if used >= avail => {
                rows.push(std::mem::take(&mut row));
                (rows.len() as u16, prompt_w as u16)
            }
            None => (rows.len() as u16, (prompt_w + used) as u16),
        };
        rows.push(row);

        let painted = rows
            .into_iter()
            .enumerate()
            .map(|(i, r)| {
                let body = paint.span(&paint.theme.input, r);
                if i == 0 {
                    Line::from(vec![prompt.clone(), body])
                } else {
                    let indent = Span::raw(" ".repeat(prompt_w));
                    Line::from(vec![indent, body])
                }
            })
            .collect();
        (painted, caret)
    }
}

fn word_grapheme(g: &str) -> bool {
    g.chars()
        .next()
        .is_some_and(|c| c.is_alphanumeric() || c == '_')
}

fn blank_prefix(s: &str) -> usize {
    graphemes(s)
        .take_while(|(_, g)| g.chars().all(char::is_whitespace))
        .map(|(_, g)| g.len())
        .sum()
}

fn word_run(text: &str) -> usize {
    let Some((_, first)) = graphemes(text).next() else {
        return 0;
    };
    let word = word_grapheme(first);
    graphemes(text)
        .find(|(_, g)| g.chars().all(char::is_whitespace) || word_grapheme(g) != word)
        .map_or(text.len(), |(i, _)| i)
}

/// One entry per line, with the newlines inside an entry escaped, so a
/// multi-line prompt recalls as the one thing it was.
pub fn encode(entries: &[String]) -> String {
    entries
        .iter()
        .map(|e| e.replace('\\', "\\\\").replace('\n', "\\n") + "\n")
        .collect()
}

pub fn decode(body: &str) -> Vec<String> {
    body.lines()
        .filter(|l| !l.is_empty())
        .map(|l| {
            let mut out = String::with_capacity(l.len());
            let mut chars = l.chars();
            while let Some(c) = chars.next() {
                match (c, chars.clone().next()) {
                    ('\\', Some('n')) => {
                        chars.next();
                        out.push('\n');
                    }
                    ('\\', Some('\\')) => {
                        chars.next();
                        out.push('\\');
                    }
                    _ => out.push(c),
                }
            }
            out
        })
        .collect()
}

// Columns `line` spans, counted the way `view` lays it out.
fn cols(line: &str) -> usize {
    pi_store::text::width(line)
}

// The byte boundary of the grapheme covering this screen column.
fn at_col(line: &str, col: usize) -> usize {
    pi_store::text::byte_at_col(line, col)
}

#[cfg(test)]
mod tests {
    use super::{Editor, Paint};
    // A painter the view tests share: colourless, so the rows they assert
    // on carry no escape sequences.
    fn paint() -> Paint {
        Paint::new(false)
    }

    // An editor with the two painted sigils a real Ui would set, so view
    // tests see the prompt a user would — widths included.
    fn typed(s: &str) -> Editor {
        let mut e = Editor::default();
        let paint = paint();
        e.set_prompts(
            crate::tui::Ui::paint_prompt(&paint, pi_store::icons::INPUT_SIGIL),
            crate::tui::Ui::bang_prompts(&paint),
        );
        e.insert_str(s);
        e
    }

    #[test]
    fn an_image_tag_is_deleted_whole_from_either_side() {
        let mut e = typed("a [Image #1 8x8 75 B]");
        e.backspace_tag();
        assert_eq!(e.text, "a ");
        e.backspace_tag();
        assert_eq!(e.text, "a", "past the tag, one char at a time");

        let mut e = typed("[Image #2 x] b");
        e.home();
        e.delete_tag();
        assert_eq!(e.text, " b");

        let mut e = typed("a [Image #3 x] ");
        e.kill_word_back();
        assert_eq!(e.text, "a ", "ctrl+w takes the tag and the space after it");

        let mut e = typed("[x] ok]");
        e.backspace_tag();
        assert_eq!(e.text, "[x] ok", "a bracket that is no tag is one char");
    }

    #[test]
    fn typing_and_backspacing_stay_on_char_boundaries() {
        let mut e = typed("中文abc");
        e.backspace();
        assert_eq!(e.text, "中文ab");
        e.left();
        e.backspace();
        // A byte-counting caret would split 文 and panic here.
        assert_eq!(e.text, "中文b");
    }

    #[test]
    fn a_word_delete_takes_the_space_in_front_of_the_word() {
        let mut e = typed("fix the bug");
        e.kill_word_back();
        assert_eq!(e.text, "fix the ");
        e.kill_word_back();
        assert_eq!(e.text, "fix ");
    }

    #[test]
    fn word_deletion_stops_at_punctuation() {
        for separator in ["，", ",", "。", "；", "、", "：", "！", "？", "/", "::"] {
            let prefix = format!("提交{separator}");
            let mut e = typed(&format!("{prefix}排除"));
            assert!(e.edit(pi_store::keys::Action::DeleteWordBack));
            assert_eq!(e.text, prefix);
            assert_eq!(e.cursor, prefix.len());
            e.kill_word_back();
            assert_eq!(e.text, "提交", "punctuation is a separate run");
            e.kill_word_back();
            assert_eq!(e.text, "");
            e.kill_word_back();
            assert_eq!(e.cursor, 0);
        }

        let mut e = typed("提交，排除　 ");
        e.kill_word_back();
        assert_eq!(e.text, "提交，", "trailing whitespace goes with the word");
    }

    #[test]
    fn word_deletion_keeps_the_text_after_the_caret() {
        let mut e = typed("提交，排除后文");
        e.cursor = "提交，排除".len();
        e.kill_word_back();
        assert_eq!(e.text, "提交，后文");
        assert_eq!(e.cursor, "提交，".len());
    }

    #[test]
    fn word_motion_uses_the_same_punctuation_boundaries_as_deletion() {
        let mut e = typed("提交，排除 next_word42");
        for prefix in ["提交，排除 ", "提交，", "提交", ""] {
            e.word_left();
            assert_eq!(&e.text[..e.cursor], prefix);
        }
        e.word_left();
        assert_eq!(e.cursor, 0);
        for prefix in ["提交", "提交，", "提交，排除", "提交，排除 next_word42"] {
            e.word_right();
            assert_eq!(&e.text[..e.cursor], prefix);
        }
        e.word_right();
        assert_eq!(e.cursor, e.text.len());

        e.cursor = 0;
        for prefix in ["提交", "提交，", "提交，排除 ", "提交，排除 next_word42"] {
            e.word_next();
            assert_eq!(&e.text[..e.cursor], prefix);
        }
        e.word_next();
        assert_eq!(e.cursor, e.text.len());
        e.cursor = "提交，排除".len();
        e.word_next();
        assert_eq!(&e.text[..e.cursor], "提交，排除 ");
    }

    #[test]
    fn home_and_end_stay_within_one_line_of_a_multi_line_prompt() {
        let mut e = typed("first\nsecond");
        e.home();
        assert_eq!(e.text[e.cursor..].chars().next(), Some('s'));
        e.end();
        assert_eq!(e.cursor, e.text.len());
    }

    #[test]
    fn up_browses_history_but_moves_the_caret_when_there_are_lines_to_move_through() {
        let mut e = typed("older");
        let older = e.take();
        e.remember(&older);
        let mut e2 = e;
        e2.insert_str("draft");
        e2.up();
        assert_eq!(e2.text, "older");
        e2.down();
        // The half-typed line comes back rather than being lost to the browse.
        assert_eq!(e2.text, "draft");

        let mut m = typed("one\ntwo");
        m.up();
        // Still the same buffer: Up moved within it instead of recalling.
        assert_eq!(m.text, "one\ntwo");
        assert!(m.cursor < 4);
    }

    // Up and Down keep the column on screen, not the byte count: 中 is two
    // columns and three bytes.
    #[test]
    fn up_and_down_keep_the_column_across_wide_characters() {
        let mut e = typed("中文中文\nabcdefgh");
        e.cursor = e.text.len() - 2;
        e.up();
        assert_eq!(&e.text[..e.cursor], "中文中");
        e.down();
        assert_eq!(&e.text[e.cursor..], "gh");
        e.cursor = e.text.len() - 3;
        e.up();
        // Column 5 falls inside the third 中: the caret sits on it.
        assert_eq!(&e.text[..e.cursor], "中文");
    }

    // The first line has nothing above it to walk, so Up hands over to
    // the entry before it — same for the last line and Down.
    #[test]
    fn a_multi_line_entry_is_walked_and_then_passed_on() {
        let mut e = Editor::default();
        e.remember("older");
        e.remember("one\ntwo");
        e.up();
        assert_eq!(e.text, "one\ntwo");
        e.up();
        assert_eq!(e.cursor, 3, "within the entry, on its first line");
        e.up();
        assert_eq!(e.text, "older", "and past it to the entry before");
        e.down();
        assert_eq!(e.text, "one\ntwo");
        e.down();
        assert_eq!(e.text, "", "and past it back to the empty line");
    }

    #[test]
    fn delete_line_takes_the_row_and_joins_the_neighbours() {
        let mut e = typed("ab\ncd\nef");
        e.cursor = 4;
        e.delete_line();
        assert_eq!(e.text, "ab\nef");
        assert_eq!(e.cursor, 3, "the caret waits where the row began");

        e.cursor = 4;
        e.delete_line();
        assert_eq!(e.text, "ab", "the last row takes the newline before it");
        assert_eq!(e.cursor, 0, "the caret lands on the row above");

        e.delete_line();
        assert_eq!(e.text, "", "a lone row empties the buffer");

        let mut f = typed("ab\ncd");
        f.cursor = 1;
        f.delete_line();
        assert_eq!(f.text, "cd");
    }

    #[test]
    fn clear_line_empties_the_row_without_joining_neighbours() {
        let mut e = typed("ab\ncd\nef");
        e.cursor = 4;
        e.clear_line();
        assert_eq!(e.text, "ab\n\nef");
        assert_eq!(e.cursor, 3);

        let mut f = typed("ab\ncd");
        f.cursor = 4;
        f.clear_line();
        assert_eq!(f.text, "ab\n");
        assert_eq!(f.cursor, 3);
    }

    #[test]
    fn open_line_puts_the_caret_on_the_fresh_row() {
        let mut e = typed("ab\ncd");
        e.cursor = 4;
        e.open_above();
        assert_eq!(e.text, "ab\n\ncd");
        e.insert('Z');
        assert_eq!(e.text, "ab\nZ\ncd", "O typed on the line it opened");

        e.open_below();
        assert_eq!(e.text, "ab\nZ\n\ncd");
        e.insert('Y');
        assert_eq!(e.text, "ab\nZ\nY\ncd", "o typed under the line above");
    }

    #[test]
    fn first_non_blank_skips_the_indent_without_leaving_the_line() {
        let mut e = typed("  ab\ncd");
        e.cursor = 3;
        e.first_non_blank();
        assert_eq!(e.cursor, 2);

        let mut blank = typed("   \nab");
        blank.cursor = 1;
        blank.first_non_blank();
        assert_eq!(blank.cursor, 3, "a blank line lands on its end, as $ does");
    }
    #[test]
    fn taking_the_line_mid_browse_returns_the_composition_not_the_recall() {
        let mut e = typed("older");
        let older = e.take();
        e.remember(&older);
        e.insert_str("draft");
        e.up();
        assert_eq!(e.text, "older");
        // A switch mid-browse keeps what was being typed; the recalled line
        // and the browse position go with it.
        assert_eq!(e.take_composing(), "draft");
        assert_eq!(e.text, "");
        assert_eq!(e.at, e.history.len());

        let mut at_bottom = typed("typed at the bottom");
        assert_eq!(at_bottom.take_composing(), "typed at the bottom");
    }

    #[test]
    fn a_bang_line_wraps_with_the_bang_in_the_sigil() {
        let e = typed("!abcdefgh");
        let (rows, caret) = e.view(&paint(), 6);
        assert_eq!(rows.len(), 2);
        assert_eq!(caret, (1, 4));
    }

    #[test]
    fn both_bangs_sit_in_the_sigil_of_a_line_run_beside_the_turn() {
        let e = typed("!!cargo build");
        let (rows, caret) = e.view(&paint(), 40);
        assert_eq!(rows[0].spans[0].content, "!!");
        assert_eq!(rows[0].spans[1].content, "cargo build");
        assert_eq!(caret, (0, 13));
    }

    #[test]
    fn history_does_not_keep_a_second_copy_of_a_repeated_line() {
        let mut e = typed("cargo test");
        let line = e.take();
        e.remember(&line);
        e.insert_str("cargo test");
        let line = e.take();
        e.remember(&line);
        assert_eq!(e.history.len(), 1);
    }

    #[test]
    fn a_line_sent_again_moves_to_the_end_of_history() {
        let mut e = Editor::default();
        for line in ["a", "b", "a"] {
            e.remember(line);
        }
        assert_eq!(e.history, ["b", "a"]);
        e.seed_history(
            "s1".into(),
            vec!["x".into(), "y".into(), "x".into(), "y".into()],
        );
        assert_eq!(
            e.history,
            ["x", "y"],
            "a seeded repeat keeps its latest place"
        );
    }

    #[test]
    fn take_hands_the_line_over_and_remember_files_it() {
        let mut e = typed("hello");
        let line = e.take();
        assert!(e.history.is_empty(), "filing is the caller's call");
        e.remember(&line);
        assert_eq!(e.history, ["hello"]);
        // Only whitespace is not a line worth a slot.
        e.remember("   ");
        assert_eq!(e.history.len(), 1);
    }

    #[test]
    fn a_wrapped_line_puts_the_caret_on_the_row_it_belongs_to() {
        let mut e = typed("abcdefgh");
        let (rows, caret) = e.view(&paint(), 4);
        assert_eq!(rows.len(), 3);
        assert_eq!(
            caret,
            (2, 0),
            "past a full second row, the caret starts a third"
        );
        e.home();
        assert_eq!(
            e.view(&paint(), 4).1,
            (0, 0),
            "home returns to the first column"
        );
    }

    #[test]
    fn a_caret_exactly_on_a_wrap_starts_the_next_row() {
        let mut e = typed("abcdefgh");
        for _ in 0..4 {
            e.left();
        }
        // Column 4 of a 4-wide row does not exist; it is column 0 of the next.
        assert_eq!(e.view(&paint(), 4).1, (1, 0));
    }

    #[test]
    fn an_explicit_newline_starts_a_row_of_its_own() {
        let (rows, caret) = typed("one\ntwo").view(&paint(), 40);
        assert_eq!(rows.len(), 2);
        assert_eq!(caret, (1, 3));
    }

    #[test]
    fn moving_between_lines_never_lands_inside_a_character() {
        let mut e = typed("中文中文\nx");
        e.end();
        e.up();
        // Landing mid-character would panic on the next insert.
        assert!(e.text.is_char_boundary(e.cursor));
        e.insert('!');
        assert!(e.text.contains('!'));
    }

    #[test]
    fn the_two_kills_cut_only_the_line_the_caret_is_on() {
        let mut e = typed("first\nsecond");
        e.home();
        e.right();
        e.kill_to_end();
        assert_eq!(e.text, "first\ns");
        e.kill_to_start();
        assert_eq!(e.text, "first\n");
    }

    #[test]
    fn history_survives_the_round_trip_through_a_file() {
        // A multi-line prompt is one entry, not several: read back a line at a
        // time it would come apart into fragments that recall separately.
        let entries = vec!["one".to_string(), "two\nlines".to_string()];
        assert_eq!(super::decode(&super::encode(&entries)), entries);
    }
}
