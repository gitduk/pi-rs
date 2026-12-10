//! Shared group-chat team feed, incremental participant context, and
//! auto-handoff depth tracking.

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};
use tokio::sync::{mpsc, oneshot};

use crate::input::mentions::Audience;

/// Maximum consecutive agent-to-agent handoffs in one chain before pausing for
/// human confirmation.
pub const MAX_AUTO_HANDOFFS: usize = 6;

const DELTA_LIMIT_ENTRIES: usize = 20;
const DELTA_LIMIT_BYTES: usize = 8_192;
/// The ceiling for one `unread` page, and its default.
pub const UNREAD_LIMIT_BYTES: usize = 64_000;
const TEAM_HISTORY_CAP: usize = 500;

/// How one reader's page of the feed is taken: where it ends, how wide it may
/// be, and whether each entry keeps its own line breaks.
struct Page {
    /// Entries older than this seq; `None` for the newest page.
    before: Option<u64>,
    /// Bytes the lines may take.
    limit: usize,
    /// Lines the page may hold; `None` lets the budget have the only say.
    entries: Option<usize>,
    whole: bool,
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

    fn session_id(&self) -> Option<&str> {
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
    Handoff {
        event: String,
        reply_to: Option<String>,
    },
    /// A member put a question to the person; the text is the question.
    Ask,
    System,
}

/// One public entry in the team team timeline.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TeamEntry {
    pub seq: u64,
    pub at: u64,
    pub sender: TeamSender,
    pub target: Option<String>,
    pub kind: TeamKind,
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tools_summary: Option<String>,
}

/// Resolved local session target for a `@mention` or `/tell`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalTarget {
    pub token: u64,
    pub session_id: String,
    pub role: Option<String>,
    pub newly_spawned: bool,
}

/// Unified routing plan produced by in-team `@role`/`@all` mentions or `/tell`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoutePlan {
    pub audience: Audience,
    pub raw_line: String,
    pub body: String,
    pub local: Vec<LocalTarget>,
    pub notes: Vec<String>,
}

/// Snapshot of one active session inside this `pi` instance's Team.
#[derive(Debug, Clone)]
pub struct TeamMemberSnapshot {
    pub session: String,
    pub role: Option<String>,
    pub workspace: PathBuf,
    pub state: &'static str,
    pub is_self: bool,
}

/// Snapshot of an unspawned preset available to summon inside this Team.
#[derive(Debug, Clone)]
pub struct TeamPresetSnapshot {
    pub name: String,
    pub description: String,
}

/// Snapshot returned to the `peers` tool for the active Team.
#[derive(Debug, Clone)]
pub struct TeamSnapshot {
    pub team_id: String,
    pub members: Vec<TeamMemberSnapshot>,
    pub presets: Vec<TeamPresetSnapshot>,
}

/// Request sent by `peers` into the active host loop so in-team collaboration
/// stays cleanly bounded to this `pi` instance.
pub(crate) enum TeamRequest {
    Peers {
        caller_session: String,
        reply: oneshot::Sender<TeamSnapshot>,
    },
    /// A member put a question to the person, so the feed shows it.
    Asked { session: String, question: String },
    /// A member asked for a page of the entries it has not seen, whole.
    Unread {
        caller_session: String,
        before: Option<u64>,
        limit: usize,
        reply: oneshot::Sender<Option<String>>,
    },
}

#[derive(Clone)]
pub(crate) struct TeamBridge(pub(crate) mpsc::UnboundedSender<TeamRequest>);

/// A teammate session persisted as part of a Team so `/resume` and `pi -c`
/// can reopen the whole team with its conversation history intact.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TeamMember {
    pub session: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    pub workspace: PathBuf,
}

/// Shared append-only team feed and per-member read cursor.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Team {
    entries: Vec<TeamEntry>,
    next_seq: u64,
    seen: HashMap<String, u64>,
    handoff_depth: HashMap<String, usize>,
    #[serde(default)]
    handoff_order: VecDeque<String>,
    #[serde(default)]
    members: Vec<TeamMember>,
    #[serde(skip)]
    generation: u64,
    #[serde(skip)]
    unsaved: Arc<Mutex<Option<String>>>,
}

impl Team {
    pub fn new() -> Self {
        Self {
            next_seq: 1,
            ..Self::default()
        }
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// Why the team file on disk is behind this feed, while it is.
    pub fn unsaved(&self) -> Option<String> {
        self.unsaved
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    pub(crate) fn unsaved_cell(&self) -> Arc<Mutex<Option<String>>> {
        self.unsaved.clone()
    }

    pub(crate) fn replace_with(&mut self, mut next: Self) {
        next.generation = self.generation.wrapping_add(1);
        *self = next;
    }

    pub fn entries(&self) -> &[TeamEntry] {
        &self.entries
    }

    pub fn members(&self) -> &[TeamMember] {
        &self.members
    }

    /// Drop a member whose workspace is gone and can never come back.
    pub fn remove_member(&mut self, session: &str) {
        self.members.retain(|member| member.session != session);
    }

    pub fn upsert_member(&mut self, session: &str, role: Option<String>, workspace: PathBuf) {
        if let Some(existing) = self.members.iter_mut().find(|m| m.session == session) {
            existing.role = role;
            existing.workspace = workspace;
        } else {
            self.members.push(TeamMember {
                session: session.to_string(),
                role,
                workspace,
            });
        }
    }

    /// True once any team role or peer handoff has appeared in this team.
    pub fn has_team_activity(&self) -> bool {
        !self.members.is_empty()
            || self.entries.iter().any(|entry| {
                entry.target.is_some()
                    || matches!(
                        entry.sender,
                        TeamSender::Member { role: Some(_), .. } | TeamSender::System
                    )
                    || matches!(entry.kind, TeamKind::Handoff { .. })
            })
    }

    /// Append a public entry and return its assigned monotonic sequence number.
    pub fn push(
        &mut self,
        sender: TeamSender,
        target: Option<String>,
        kind: TeamKind,
        text: String,
        tools_summary: Option<String>,
    ) -> u64 {
        let seq = self.next_seq.max(1);
        self.next_seq = seq + 1;
        let at = agent::session::now();
        self.entries.push(TeamEntry {
            seq,
            at,
            sender,
            target,
            kind,
            text,
            tools_summary,
        });
        if self.entries.len() > TEAM_HISTORY_CAP {
            let excess = self.entries.len() - TEAM_HISTORY_CAP;
            self.entries.drain(..excess);
        }
        seq
    }

    /// Mark all current team entries as seen by `session_id`.
    pub fn mark_seen(&mut self, session_id: &str) {
        if let Some(last) = self.entries.last() {
            self.seen.insert(session_id.to_string(), last.seq);
        }
    }

    /// Drop the last user line saying `text`: a rewound prompt is not news,
    /// and a member must not be handed it as one.
    pub fn remove_prompt(&mut self, text: &str) {
        let at = self
            .entries
            .iter()
            .rposition(|e| matches!(e.sender, TeamSender::User) && e.text == text);
        if let Some(at) = at {
            self.entries.remove(at);
        }
    }

    /// Move one member's cursor to the entry it just wrote, so what other
    /// members said while it ran stays unseen for its next turn.
    pub fn mark_seen_at(&mut self, session_id: &str, seq: u64) {
        let cursor = self.seen.entry(session_id.to_string()).or_insert(0);
        *cursor = (*cursor).max(seq);
    }

    /// What a wake hands the member: the newest entries it has not seen, one
    /// collapsed line each, under [`DELTA_LIMIT_BYTES`] and at most
    /// [`DELTA_LIMIT_ENTRIES`] of them. What did not fit is a count plus the
    /// `before` that reaches the rest; the cursor does not move here —
    /// [`Team::mark_seen`] follows once the message is accepted.
    pub fn unseen_for(&self, session_id: &str) -> Option<String> {
        self.page(
            session_id,
            Page {
                before: None,
                limit: DELTA_LIMIT_BYTES,
                entries: Some(DELTA_LIMIT_ENTRIES),
                whole: false,
            },
        )
    }

    /// The `unread` tool's page: entries whole and in order, the newest page
    /// when `before` is `None` and else the one just older than it. Reading
    /// leaves the cursor alone.
    pub fn unread_page(
        &self,
        session_id: &str,
        before: Option<u64>,
        limit: usize,
    ) -> Option<String> {
        self.page(
            session_id,
            Page {
                before,
                limit,
                entries: None,
                whole: true,
            },
        )
    }

    fn page(&self, session_id: &str, page: Page) -> Option<String> {
        // A page asked for by `before` is a range, not the unread cursor: the
        // summary that named it already moved the cursor past those entries.
        let after = match page.before {
            Some(_) => 0,
            None => self.seen.get(session_id).copied().unwrap_or(0),
        };
        let ceiling = page.before.unwrap_or(u64::MAX);
        let candidates: Vec<&TeamEntry> = self
            .entries
            .iter()
            .rev()
            .filter(|e| {
                e.seq > after
                    && e.seq < ceiling
                    && e.sender.session_id() != Some(session_id)
                    && matches!(e.kind, TeamKind::Message | TeamKind::Handoff { .. })
                    && !e.text.trim().is_empty()
            })
            .collect();
        let mut lines = Vec::new();
        let mut used = 0usize;
        let mut oldest = 0u64;
        let mut cut = false;
        for entry in candidates.iter().take(page.entries.unwrap_or(usize::MAX)) {
            let prefix = match &entry.target {
                Some(to) => format!("- [{} -> {to}] ", entry.sender.label()),
                None => format!("- [{}] ", entry.sender.label()),
            };
            let mut body = if page.whole {
                entry.text.trim().replace('\n', "\n  ")
            } else {
                pi_store::text::collapsed(&entry.text)
            };
            if used + prefix.len() + body.len() > page.limit {
                if !lines.is_empty() {
                    break;
                }
                // The first entry alone is over the budget: cut it at a
                // grapheme boundary so the page still leads with it.
                cut = true;
                let room = page.limit.saturating_sub(prefix.len());
                let at = pi_store::text::floor_boundary(&body, room);
                body.truncate(at);
            }
            used += prefix.len() + body.len();
            lines.push(format!("{prefix}{body}"));
            oldest = entry.seq;
        }
        if lines.is_empty() {
            return None;
        }
        lines.reverse();
        let older = candidates.len() - lines.len();
        let head = match (page.whole, page.before) {
            (true, None) => "Unread team messages:".to_string(),
            (true, Some(before)) => format!("Team messages before {before}:"),
            (false, _) => "Recent team messages since your last turn:".to_string(),
        };
        let mut out = format!("{head}\n{}", lines.join("\n"));
        // A cut entry is not shown whole, so it is counted too, and the page
        // back starts at it: `before` is exclusive.
        let left = older + usize::from(cut);
        let reach = if cut { oldest + 1 } else { oldest };
        if left > 0 {
            out.push_str(&if page.whole {
                format!(
                    "\n- …{left} more, whole: call `unread` with before={reach} for the next page"
                )
            } else {
                format!("\n- …{left} more, whole: the `unread` tool pages back from before={reach}")
            });
        }
        if cut && page.whole && page.limit >= UNREAD_LIMIT_BYTES {
            out.push_str(&format!(
                "\n- …the first entry is over the {UNREAD_LIMIT_BYTES}-byte page ceiling and is shown cut"
            ));
        }
        Some(out)
    }

    /// Track `event`'s chain depth from `reply_to` and reject automatic loops
    /// past [`MAX_AUTO_HANDOFFS`].
    pub fn check_and_record_handoff(
        &mut self,
        event: &str,
        reply_to: Option<&str>,
    ) -> Result<usize, String> {
        let depth = reply_to
            .and_then(|parent| self.handoff_depth.get(parent).copied())
            .unwrap_or(0)
            + 1;
        if depth > MAX_AUTO_HANDOFFS {
            return Err(format!(
                "auto-handoff limit reached ({MAX_AUTO_HANDOFFS} consecutive hops) — paused for user confirmation"
            ));
        }
        self.handoff_depth.insert(event.to_string(), depth);
        self.handoff_order.push_back(event.to_string());
        // Evict oldest first: a live chain's events are the newest, so a running
        // handoff keeps its parent instead of restarting at depth one.
        while self.handoff_order.len() > TEAM_HISTORY_CAP {
            if let Some(oldest) = self.handoff_order.pop_front() {
                self.handoff_depth.remove(&oldest);
            }
        }
        Ok(depth)
    }

    /// The feed this path holds: the file the last save wrote, or the copy of
    /// it the save before kept.
    ///
    /// A missing file is an empty feed — a team nobody has written yet. A file
    /// that will not parse is not: the last save's copy stands in for it, and
    /// when that is gone too the error goes to the caller, which keeps the feed
    /// it already holds rather than adopting an empty one.
    pub fn load(path: &Path) -> Result<Self, String> {
        match Self::read(path) {
            Ok(Some(team)) => Ok(team),
            Ok(None) => Ok(Self::new()),
            Err(why) => match Self::read(&backup(path)) {
                Ok(Some(team)) => Ok(team),
                _ => Err(why),
            },
        }
    }

    fn read(path: &Path) -> Result<Option<Self>, String> {
        match std::fs::read_to_string(path) {
            Ok(text) => serde_json::from_str(&text)
                .map(Some)
                .map_err(|e| format!("{}: {e}", path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(format!("{}: {e}", path.display())),
        }
    }

    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let json = serde_json::to_string_pretty(self)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        // The file this save replaces, kept when it still parses and holds a
        // feed: an empty team never writes over the copy a load falls back on.
        let previous = std::fs::read_to_string(path)
            .ok()
            .and_then(|text| serde_json::from_str::<Self>(&text).ok())
            .filter(|team| !team.entries.is_empty());
        if let Some(team) = previous
            && let Ok(json) = serde_json::to_string_pretty(&team)
        {
            let _ = tool::state::write_private(&backup(path), json.as_bytes());
        }
        tool::state::write_private(path, json.as_bytes())
    }
}

/// Put `delta` ahead of what the input itself says, where the model reads it.
/// What the input already said becomes `shown`, so the screen keeps the words
/// the person typed rather than the team's news ahead of them.
pub fn prepend_delta(prompt: &mut agent::session::Prompt, delta: String) {
    if prompt.shown.is_none() {
        prompt.shown = Some(prompt.text.clone());
    }
    prompt.text = format!("{delta}\n\n{}", prompt.text);
}

// The last save's file, beside the one it replaced.
fn backup(path: &Path) -> std::path::PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(".bak");
    path.with_file_name(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    // The model reads the news ahead of the question; the person who reads
    // the screen back — a rewind point, a resume, a title — reads their own
    // words, not the whole summary in front of them.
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
    fn unseen_for_delivers_only_new_other_member_messages_and_mark_seen_advances_cursor() {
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
        team.mark_seen("coder-1");
        assert!(
            team.unseen_for("coder-1").is_none(),
            "cursor advanced idempotently"
        );

        team.push(
            TeamSender::Member {
                role: Some("coder".into()),
                session: "coder-1".into(),
            },
            None,
            TeamKind::Message,
            "Done implementing".into(),
            None,
        );
        assert!(
            team.unseen_for("coder-1").is_none(),
            "own messages are skipped"
        );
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
        team.mark_seen("front");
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
    }

    #[test]
    fn handoff_depth_guards_against_infinite_peer_loops() {
        let mut team = Team::new();
        let mut prev: Option<String> = None;
        for hop in 1..=MAX_AUTO_HANDOFFS {
            let ev = format!("ev-{hop}");
            assert_eq!(team.check_and_record_handoff(&ev, prev.as_deref()), Ok(hop));
            prev = Some(ev);
        }
        let err = team
            .check_and_record_handoff("ev-over", prev.as_deref())
            .unwrap_err();
        assert!(err.contains("auto-handoff limit"), "{err}");
    }

    #[test]
    fn save_and_load_roundtrip_preserves_team_feed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("team.json");
        let mut team = Team::new();
        team.push(
            TeamSender::User,
            Some("@coder".into()),
            TeamKind::Message,
            "Fix bug".into(),
            None,
        );
        team.save(&path).unwrap();
        let loaded = Team::load(&path).unwrap();
        assert_eq!(loaded.entries().len(), 1);
        assert_eq!(loaded.entries()[0].text, "Fix bug");
    }

    #[test]
    fn a_damaged_file_loads_the_copy_the_last_save_kept() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("team.json");
        let mut team = Team::new();
        team.push(
            TeamSender::User,
            None,
            TeamKind::Message,
            "Fix bug".into(),
            None,
        );
        team.save(&path).unwrap();
        team.push(
            TeamSender::User,
            None,
            TeamKind::Message,
            "And auth".into(),
            None,
        );
        team.save(&path).unwrap();
        std::fs::write(&path, "{ truncated").unwrap();
        let loaded = Team::load(&path).unwrap();
        assert_eq!(loaded.entries().len(), 1);
        assert_eq!(loaded.entries()[0].text, "Fix bug");
    }

    #[test]
    fn an_unreadable_team_asks_the_caller_to_keep_its_feed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("team.json");
        std::fs::write(&path, "{ truncated").unwrap();
        assert!(Team::load(&path).is_err());
    }
}
