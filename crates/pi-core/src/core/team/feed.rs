//! Append-only team timeline and immutable per-delivery snapshots.
//! A delivery holds the exact entry it can recall and advances its reader
//! cursor only when execution takes the input.

use agent::session::Prompt;
use serde::{Deserialize, Serialize};
use std::collections::{HashSet, VecDeque};
use std::io::{BufRead, Write};
use std::path::Path;
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
};

const DELTA_LIMIT_ENTRIES: usize = 20;
const DELTA_LIMIT_BYTES: usize = 8_192;
/// The ceiling for one `unread` page, and its default.
pub const UNREAD_LIMIT_BYTES: usize = 64_000;
const TEAM_HISTORY_CAP: usize = 500;
// Bound extra rows on disk while amortizing a full rewrite across many appends.
const COMPACT_INTERVAL: u64 = 100;

enum Page {
    Summary { before: Option<u64> },
    Unread { before: Option<u64>, limit: usize },
}

/// Who authored a public team message.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum TeamSender {
    User,
    Member {
        role: Option<String>,
        session: String,
    },
    System,
}

impl TeamSender {
    /// Human-readable display badge for this sender.
    pub fn label(&self) -> String {
        match self {
            Self::User => "You".to_string(),
            Self::Member {
                role: Some(role), ..
            } => format!("@{role}"),
            Self::Member { role: None, .. } => "pi".to_string(),
            Self::System => "system".to_string(),
        }
    }

    pub(super) fn session_id(&self) -> Option<&str> {
        match self {
            Self::Member { session, .. } => Some(session.as_str()),
            Self::User | Self::System => None,
        }
    }
}

/// Semantic kind of a public team entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum TeamKind {
    Message,
    /// A member put a question to the person; the text is the question.
    Ask,
    /// A member handed a task to `target`; the text is the full task.
    Handoff,
    System,
}

/// One public entry in the team timeline.
#[derive(Debug, Serialize, Deserialize)]
pub struct TeamEntry {
    #[serde(skip)]
    withdrawn: AtomicBool,
    pub seq: u64,
    pub at: u64,
    pub sender: TeamSender,
    pub target: Option<String>,
    pub kind: TeamKind,
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tools_summary: Option<String>,
}

impl TeamEntry {
    fn withdrawn(&self) -> bool {
        self.withdrawn.load(Ordering::Acquire)
    }

    fn withdraw(&self) {
        self.withdrawn.store(true, Ordering::Release);
    }
}

/// Within one session only inputs for the same team and role can share a turn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TurnScope {
    team: String,
    pub(crate) role: Option<String>,
}

impl TurnScope {
    pub(super) fn new(team: String, role: Option<String>) -> Self {
        Self { team, role }
    }
}

/// A shared post can be withdrawn only if every copy was still queued.
/// A copy already taken by a run keeps the post in the conversation.
pub(super) struct Post {
    target: Arc<TeamEntry>,
    rewind_source: Option<String>,
    recipients: AtomicUsize,
}

impl Post {
    pub(super) fn new(team_id: &str, target: Arc<TeamEntry>, recipients: usize) -> Arc<Self> {
        Arc::new(Self {
            // Rewinding a single transcript cannot retract another copy.
            rewind_source: (recipients == 1).then(|| format!("team:{team_id}:{}", target.seq)),
            target,
            recipients: recipients.into(),
        })
    }
}

pub(crate) struct Delivery {
    pub(crate) scope: TurnScope,
    pub(crate) instruction: u64,
    entries: Arc<Vec<Arc<TeamEntry>>>,
    through: u64,
    cursor: Arc<AtomicU64>,
    invalid: Arc<AtomicBool>,
    post: Option<Arc<Post>>,
}

impl Delivery {
    pub(super) fn new(
        scope: TurnScope,
        instruction: u64,
        entries: Arc<Vec<Arc<TeamEntry>>>,
        through: u64,
        cursor: Arc<AtomicU64>,
        invalid: Arc<AtomicBool>,
        post: Option<Arc<Post>>,
    ) -> Self {
        Self {
            scope,
            instruction,
            entries,
            through,
            cursor,
            invalid,
            post,
        }
    }

    pub(crate) fn valid(&self) -> bool {
        !self.invalid.load(Ordering::Acquire)
            && self.post.as_ref().is_none_or(|p| !p.target.withdrawn())
    }

    pub(crate) fn recall(&self) {
        if let Some(post) = &self.post
            && post.recipients.fetch_sub(1, Ordering::AcqRel) == 1
        {
            post.target.withdraw();
        }
    }

    pub(crate) fn accept(self, session: &str, prompt: &mut Prompt) {
        let after = self.cursor.fetch_max(self.through, Ordering::AcqRel);
        let before = self.post.as_ref().map(|_| self.through);
        if let Some(delta) = page(&self.entries, session, after, Page::Summary { before }) {
            prepend_delta(prompt, delta);
        }
        if let Some(post) = &self.post
            && let Some(source) = &post.rewind_source
        {
            prompt.context.push(source.clone());
        }
    }
}

/// How one feed mutation should be persisted.
pub(in crate::core) enum FeedWrite {
    Append(Arc<TeamEntry>),
    Compact,
}

/// Pure in-memory feed backed by an append-only JSONL log.
#[derive(Debug, Default, Clone)]
pub(super) struct Feed {
    entries: Arc<Vec<Arc<TeamEntry>>>,
}

impl Feed {
    pub(super) fn entries(&self) -> &[Arc<TeamEntry>] {
        &self.entries
    }

    pub(super) fn snapshot(&self) -> Arc<Vec<Arc<TeamEntry>>> {
        self.entries.clone()
    }

    pub(super) fn last(&self) -> Option<&Arc<TeamEntry>> {
        self.entries.last()
    }

    pub(super) fn has_activity(&self) -> bool {
        self.entries.iter().any(|entry| {
            entry.target.is_some()
                || matches!(
                    entry.sender,
                    TeamSender::Member { role: Some(_), .. } | TeamSender::System
                )
        })
    }

    pub(super) fn push(
        &mut self,
        seq: u64,
        sender: TeamSender,
        target: Option<String>,
        kind: TeamKind,
        text: String,
        tools_summary: Option<String>,
    ) -> FeedWrite {
        let entry = Arc::new(TeamEntry {
            withdrawn: AtomicBool::default(),
            seq,
            at: agent::session::now(),
            sender,
            target,
            kind,
            text,
            tools_summary,
        });
        let entries = Arc::make_mut(&mut self.entries);
        entries.push(entry.clone());
        if entries.len() > TEAM_HISTORY_CAP {
            entries.remove(0);
            if seq.is_multiple_of(COMPACT_INTERVAL) {
                return FeedWrite::Compact;
            }
        }
        FeedWrite::Append(entry)
    }

    pub(super) fn mark_withdrawn(&self, seqs: &HashSet<u64>) {
        for entry in self.entries.iter() {
            if matches!(entry.sender, TeamSender::User) && seqs.contains(&entry.seq) {
                entry.withdraw();
            }
        }
    }

    pub(super) fn take_withdrawn(&mut self) -> Vec<Arc<TeamEntry>> {
        if !self.entries.iter().any(|e| e.withdrawn()) {
            return Vec::new();
        }
        let entries = Arc::make_mut(&mut self.entries);
        let mut removed = Vec::new();
        let mut kept = Vec::with_capacity(entries.len());
        for entry in entries.drain(..) {
            if entry.withdrawn() {
                removed.push(entry);
            } else {
                kept.push(entry);
            }
        }
        *entries = kept;
        removed
    }

    pub(super) fn restore_entries(&mut self, restored: Vec<Arc<TeamEntry>>) -> bool {
        if restored.is_empty() {
            return false;
        }
        let entries = Arc::make_mut(&mut self.entries);
        let mut added = false;
        for entry in restored {
            if entries.iter().any(|e| e.seq == entry.seq) {
                continue;
            }
            entries.push(entry);
            added = true;
        }
        if added {
            entries.sort_by_key(|e| e.seq);
        }
        added
    }

    pub(super) fn unread_page(
        &self,
        session_id: &str,
        after: u64,
        before: Option<u64>,
        limit: usize,
    ) -> Option<String> {
        page(
            &self.entries,
            session_id,
            if before.is_some() { 0 } else { after },
            Page::Unread { before, limit },
        )
    }

    #[cfg(test)]
    pub(super) fn summary_for(&self, session_id: &str, after: u64) -> Option<String> {
        page(
            &self.entries,
            session_id,
            after,
            Page::Summary { before: None },
        )
    }

    pub(super) fn has_unread(&self, session_id: &str, after: u64) -> bool {
        self.entries
            .iter()
            .rev()
            .take_while(|entry| entry.seq > after)
            .any(|entry| readable(entry, session_id))
    }

    pub(super) fn load(path: &Path) -> Result<(Self, Option<String>), String> {
        let file = match std::fs::File::open(path) {
            Ok(file) => file,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Ok((Self::default(), None));
            }
            Err(e) => return Err(format!("{}: {e}", path.display())),
        };
        let mut reader = std::io::BufReader::new(file);
        let mut line = Vec::new();
        let mut entries = VecDeque::new();
        let mut previous = 0u64;
        let mut line_no = 0usize;
        let mut offset = 0u64;
        let mut recovered = None;
        loop {
            line.clear();
            let read = reader
                .read_until(b'\n', &mut line)
                .map_err(|e| format!("{}: {e}", path.display()))?;
            if read == 0 {
                break;
            }
            line_no += 1;
            let terminated = line.ends_with(b"\n");
            let trimmed = line.trim_ascii();
            if trimmed.is_empty() {
                offset += read as u64;
                continue;
            }
            let entry: TeamEntry = match serde_json::from_slice(trimmed) {
                Ok(entry) => entry,
                Err(_) if !terminated => {
                    let note = format!(
                        "{}:{line_no}: ignored incomplete trailing team feed line at byte {offset}",
                        path.display()
                    );
                    tracing::warn!(target: "pi::team", path = %path.display(), line = line_no, offset, "ignoring incomplete trailing team feed line");
                    recovered = Some(note);
                    break;
                }
                Err(e) => return Err(format!("{}:{line_no}: {e}", path.display())),
            };
            if entry.seq <= previous || entry.seq >= u64::MAX - 1 {
                return Err(format!(
                    "{}:{line_no}: invalid team message order",
                    path.display()
                ));
            }
            previous = entry.seq;
            offset += read as u64;
            // Check the entire log, retaining only the current history window.
            if entries.len() == TEAM_HISTORY_CAP {
                entries.pop_front();
            }
            entries.push_back(Arc::new(entry));
        }
        Ok((
            Self {
                entries: Arc::new(entries.into()),
            },
            recovered,
        ))
    }

    pub(super) fn append(path: &Path, entries: &[Arc<TeamEntry>]) -> std::io::Result<()> {
        use std::io::{Seek, SeekFrom};

        let mut bytes = prepare_write(path, entries)?;
        let mut options = std::fs::OpenOptions::new();
        options.read(true).write(true).create(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(path)?;
        let prev_len = file.metadata()?.len();
        let write_at = prepare_tail(&mut file, path, prev_len, &mut bytes)?;
        file.seek(SeekFrom::Start(write_at))?;
        let wrote = file.write_all(&bytes).and_then(|()| file.sync_all());
        if let Err(err) = wrote {
            let _ = file.set_len(write_at);
            return Err(err);
        }
        if prev_len == 0 {
            tool::state::sync_parent(path)?;
        }
        Ok(())
    }

    pub(super) fn compact(path: &Path, entries: &[Arc<TeamEntry>]) -> std::io::Result<()> {
        tool::state::write_private(path, &prepare_write(path, entries)?)
    }
}

// Inspect the final line when it lacks a terminating newline so a crashed
// append is truncated cleanly without dropping valid, ordered data.
fn prepare_tail(
    file: &mut std::fs::File,
    path: &Path,
    prev_len: u64,
    bytes: &mut Vec<u8>,
) -> std::io::Result<u64> {
    use std::io::{Read, Seek, SeekFrom};

    const MAX_TAIL_BYTES: u64 = 1 << 20;

    if prev_len == 0 {
        return Ok(0);
    }
    file.seek(SeekFrom::End(-1))?;
    let mut last = [0u8; 1];
    file.read_exact(&mut last)?;
    if last[0] == b'\n' {
        return Ok(prev_len);
    }
    let tail_start = scan_line_start(file, prev_len)?;
    let tail_len = prev_len - tail_start;
    if tail_len > MAX_TAIL_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!(
                "{}: unterminated trailing line exceeds {MAX_TAIL_BYTES} bytes",
                path.display()
            ),
        ));
    }
    let mut tail = vec![0u8; tail_len as usize];
    file.seek(SeekFrom::Start(tail_start))?;
    file.read_exact(&mut tail)?;
    let trimmed = tail.trim_ascii();
    let valid = if trimmed.is_empty() {
        false
    } else if let Ok(entry) = serde_json::from_slice::<TeamEntry>(trimmed) {
        let prev_seq = previous_seq(file, tail_start, MAX_TAIL_BYTES)?;
        entry.seq > prev_seq && entry.seq < u64::MAX - 1
    } else {
        false
    };
    if !valid {
        tracing::warn!(
            target: "pi::team",
            path = %path.display(),
            from = tail_start,
            to = prev_len,
            "truncating incomplete trailing team feed line"
        );
        file.set_len(tail_start)?;
        return Ok(tail_start);
    }
    bytes.insert(0, b'\n');
    Ok(prev_len)
}

fn scan_line_start(file: &mut std::fs::File, end: u64) -> std::io::Result<u64> {
    use std::io::{Read, Seek, SeekFrom};

    let mut pos = end;
    let mut buf = [0u8; 4096];
    while pos > 0 {
        let take = pos.min(buf.len() as u64) as usize;
        pos -= take as u64;
        file.seek(SeekFrom::Start(pos))?;
        file.read_exact(&mut buf[..take])?;
        if let Some(rel) = buf[..take].iter().rposition(|&b| b == b'\n') {
            return Ok(pos + rel as u64 + 1);
        }
    }
    Ok(0)
}

fn previous_seq(file: &mut std::fs::File, line_start: u64, max_len: u64) -> std::io::Result<u64> {
    use std::io::{Read, Seek, SeekFrom};

    let mut end = line_start;
    while end > 0 {
        let prev_end = end - 1;
        let start = scan_line_start(file, prev_end)?;
        let len = prev_end - start;
        if len > max_len {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("previous team feed line exceeds {max_len} bytes"),
            ));
        }
        if len > 0 {
            let mut buf = vec![0u8; len as usize];
            file.seek(SeekFrom::Start(start))?;
            file.read_exact(&mut buf)?;
            let trimmed = buf.trim_ascii();
            if !trimmed.is_empty() {
                return serde_json::from_slice::<TeamEntry>(trimmed)
                    .map(|e| e.seq)
                    .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e));
            }
        }
        end = start;
    }
    Ok(0)
}

fn prepare_write(path: &Path, entries: &[Arc<TeamEntry>]) -> std::io::Result<Vec<u8>> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut bytes = Vec::with_capacity(entries.len() * 128);
    for entry in entries {
        serde_json::to_writer(&mut bytes, entry)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        bytes.push(b'\n');
    }
    Ok(bytes)
}

/// Whether a delivery for `session_id` shows this entry: someone else's
/// message with text, not withdrawn.
fn readable(entry: &TeamEntry, session_id: &str) -> bool {
    !entry.withdrawn()
        && entry.sender.session_id() != Some(session_id)
        && matches!(entry.kind, TeamKind::Message)
        && !entry.text.trim().is_empty()
}

fn page(entries: &[Arc<TeamEntry>], session_id: &str, after: u64, page: Page) -> Option<String> {
    let whole = matches!(page, Page::Unread { .. });
    let (before, limit, max_entries) = match page {
        Page::Summary { before } => (before, DELTA_LIMIT_BYTES, DELTA_LIMIT_ENTRIES),
        Page::Unread { before, limit } => (before, limit, usize::MAX),
    };
    let ceiling = before.unwrap_or(u64::MAX);
    let mut candidates = entries
        .iter()
        .rev()
        .take_while(|e| e.seq > after)
        .filter(|e| e.seq < ceiling && readable(e, session_id))
        .peekable();
    let mut lines = Vec::new();
    let mut used = 0usize;
    let mut oldest = 0u64;
    let mut cut = false;
    while lines.len() < max_entries
        && let Some(entry) = candidates.peek()
    {
        let prefix = match &entry.target {
            Some(to) => format!("- [{} -> {to}] ", entry.sender.label()),
            None => format!("- [{}] ", entry.sender.label()),
        };
        let mut body = if whole {
            entry.text.trim().replace('\n', "\n  ")
        } else {
            pi_store::text::collapsed(&entry.text)
        };
        if used + prefix.len() + body.len() > limit {
            if !lines.is_empty() {
                break;
            }
            // The first entry alone is over the budget: cut it at a
            // grapheme boundary so the page still leads with it.
            cut = true;
            let room = limit.saturating_sub(prefix.len());
            let at = pi_store::text::floor_boundary(&body, room);
            body.truncate(at);
        }
        used += prefix.len() + body.len();
        lines.push((prefix, body));
        oldest = entry.seq;
        candidates.next();
    }
    if lines.is_empty() {
        return None;
    }
    let mut out = match (whole, before) {
        (true, None) => "Unread team messages:".to_string(),
        (true, Some(before)) => format!("Team messages before {before}:"),
        (false, _) => "Recent team messages since your last turn:".to_string(),
    };
    out.reserve(used + lines.len());
    for (prefix, body) in lines.iter().rev() {
        out.push('\n');
        out.push_str(prefix);
        out.push_str(body);
    }
    // Retry a cut entry only if a larger page can show more of it.
    // `before` is exclusive, so include that entry by adding one.
    let retry = cut && (!whole || limit < UNREAD_LIMIT_BYTES);
    let left = candidates.count() + usize::from(retry);
    let reach = oldest + u64::from(retry);
    use std::fmt::Write as _;
    if left > 0 {
        let _ = if whole {
            write!(
                out,
                "\n- …{left} more, whole: call `unread` with before={reach} for the next page"
            )
        } else {
            write!(
                out,
                "\n- …{left} more, whole: the `unread` tool pages back from before={reach}"
            )
        };
    }
    if cut && !retry {
        let _ = write!(
            out,
            "\n- …the first entry is over the {UNREAD_LIMIT_BYTES}-byte page ceiling and is shown cut"
        );
    }
    Some(out)
}

fn prepend_delta(prompt: &mut Prompt, mut delta: String) {
    delta.push_str("\n\n");
    delta.push_str(&prompt.text);
    let original = std::mem::replace(&mut prompt.text, delta);
    prompt.shown.get_or_insert(original);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::team::{Event, Team};
    use crate::driver::Ended;

    // The summary is model context. Recall keeps the person’s original line.
    #[test]
    fn a_prepended_delta_leaves_the_persons_words_as_shown() {
        let mut ask = agent::session::Prompt {
            text: "改成 3.2.0".into(),
            ..agent::session::Prompt::default()
        };
        prepend_delta(&mut ask, "Recent team messages: - [pi] ok".into());
        assert!(ask.text.starts_with("Recent team messages"));
        assert_eq!(ask.shown_text(), "改成 3.2.0");

        // One the wire already presents keeps the label it was given.
        let mut relayed = agent::session::Prompt {
            text: "do it".into(),
            shown: Some("@coder asked for it".into()),
            ..agent::session::Prompt::default()
        };
        prepend_delta(&mut relayed, "Recent team messages: - [pi] ok".into());
        assert_eq!(relayed.shown_text(), "@coder asked for it");
    }

    #[test]
    fn accepting_a_delivery_advances_only_through_its_snapshot() {
        let mut team = Team::new();
        team.push(
            TeamSender::User,
            None,
            TeamKind::Message,
            "Let's add auth".into(),
            None,
        );
        team.push(
            TeamSender::Member {
                role: None,
                session: "front".into(),
            },
            None,
            TeamKind::Message,
            "Checking login.rs first".into(),
            None,
        );
        let delta = team.unseen_for("coder-1").expect("coder sees team history");
        assert!(delta.contains("[You] Let's add auth"), "{delta}");
        assert!(delta.contains("[pi] Checking login.rs first"), "{delta}");
        let delivery = team.delivery("coder-1", None);
        assert_eq!(team.seen("coder-1"), 0);
        delivery.accept("coder-1", &mut Prompt::default());
        assert!(
            team.unseen_for("coder-1").is_none(),
            "cursor advanced idempotently"
        );

        team.apply(Event::TurnStarted {
            request: 17,
            session: "coder-1".into(),
            role: Some("coder".into()),
        });
        team.push(
            TeamSender::Member {
                role: Some("qa".into()),
                session: "qa".into(),
            },
            None,
            TeamKind::Message,
            "new finding".into(),
            None,
        );
        team.apply(Event::TurnFinished {
            request: 17,
            ended: &Ended::Done,
            text: "Done implementing".into(),
            tools: None,
        });
        let delta = team.unseen_for("coder-1").unwrap();
        assert!(delta.contains("new finding"));
        assert!(!delta.contains("Done implementing"));
        let front_delta = team
            .unseen_for("front")
            .expect("the front session sees the reply");
        assert!(
            front_delta.contains("[@coder] Done implementing"),
            "{front_delta}"
        );
    }

    #[test]
    fn full_unseen_keeps_each_entry_whole_and_preview_points_at_it() {
        let mut team = Team::new();
        team.push(
            TeamSender::Member {
                role: Some("reviewer".into()),
                session: "reviewer-1".into(),
            },
            None,
            TeamKind::Message,
            "## Findings\n\n1. the delta clips\n2. this one is whole\n".into(),
            None,
        );
        let full = team
            .unread_page("front", None, UNREAD_LIMIT_BYTES)
            .expect("the front session sees it");
        assert!(full.starts_with("Unread team messages:"), "{full}");
        assert!(
            full.contains("1. the delta clips\n  2. this one is whole"),
            "{full}"
        );
        assert!(!full.contains("truncated"), "{full}");

        let preview = team.unseen_for("front").expect("preview exists");
        assert!(preview.contains("Recent team messages"), "{preview}");
        assert_eq!(
            preview.lines().count(),
            2,
            "header plus one clipped line: {preview}"
        );
    }

    #[test]
    fn unseen_budget_is_bytes_and_cuts_the_first_entry_to_fit() {
        let mut team = Team::new();
        let long = format!("head {}", "字".repeat(6000));
        team.push(
            TeamSender::Member {
                role: Some("coder".into()),
                session: "coder-1".into(),
            },
            None,
            TeamKind::Message,
            long.clone(),
            None,
        );

        let preview = team.unseen_for("front").expect("preview exists");
        assert!(
            preview.len() < DELTA_LIMIT_BYTES + 200,
            "{} bytes",
            preview.len()
        );
        assert!(
            preview.contains("1 more, whole: the `unread` tool pages back from before="),
            "{preview}"
        );
        assert!(preview.contains("head 字字字"), "{preview}");

        let full = team
            .unread_page("front", None, UNREAD_LIMIT_BYTES)
            .expect("unread exists");
        assert!(
            full.contains(&long),
            "whole under the unread budget: {full}"
        );
        assert!(!full.contains("dropped"), "{full}");
    }

    #[test]
    fn a_page_names_the_before_that_reaches_the_next_one() {
        let mut team = Team::new();
        for n in 1..=5 {
            team.push(
                TeamSender::User,
                None,
                TeamKind::Message,
                format!("m{n}"),
                None,
            );
        }

        let first = team.unread_page("front", None, 24).expect("a page");
        assert!(first.contains("- [You] m4\n- [You] m5"), "{first}");
        assert!(first.contains("3 more, whole"), "{first}");
        assert!(first.contains("before=4"), "{first}");

        // The wake passes the cursor over it; only the `before` reaches back.
        team.delivery("front", None)
            .accept("front", &mut Prompt::default());
        assert!(
            team.unread_page("front", None, 24).is_none(),
            "nothing unread once the cursor passed"
        );

        let second = team
            .unread_page("front", Some(4), 24)
            .expect("an older page");
        assert!(second.contains("- [You] m2\n- [You] m3"), "{second}");
        assert!(second.contains("1 more, whole"), "{second}");

        let third = team
            .unread_page("front", Some(2), 24)
            .expect("the last page");
        assert!(third.contains("- [You] m1"), "{third}");
        assert!(
            !third.contains("more, whole"),
            "nothing left behind: {third}"
        );
        assert!(
            team.unread_page("front", Some(1), 24).is_none(),
            "past the oldest entry there is nothing to page to"
        );
    }

    #[test]
    fn a_cut_entry_is_counted_and_the_page_back_starts_at_it() {
        let mut team = Team::new();
        let long = format!("head {}", "字".repeat(6000));
        team.push(
            TeamSender::User,
            None,
            TeamKind::Message,
            "first".into(),
            None,
        );
        team.push(
            TeamSender::User,
            None,
            TeamKind::Message,
            long.clone(),
            None,
        );

        let preview = team.unseen_for("front").expect("preview exists");
        assert!(preview.contains("2 more, whole"), "{preview}");
        assert!(preview.contains("before=3"), "{preview}");

        let whole = team
            .unread_page("front", Some(3), UNREAD_LIMIT_BYTES)
            .expect("the page the preview named");
        assert!(
            whole.contains(&long),
            "the cut entry comes back whole: {whole}"
        );
        assert!(whole.contains("- [You] first"), "{whole}");

        team.push(
            TeamSender::User,
            None,
            TeamKind::Message,
            "x".repeat(UNREAD_LIMIT_BYTES),
            None,
        );
        let cut = team
            .unread_page("front", Some(4), UNREAD_LIMIT_BYTES)
            .unwrap();
        assert!(cut.contains("before=3") && !cut.contains("before=4"));
    }
}
