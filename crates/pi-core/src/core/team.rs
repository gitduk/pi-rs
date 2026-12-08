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
const DELTA_LIMIT_BYTES: usize = 3_200;
const TEAM_HISTORY_CAP: usize = 500;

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
    pub is_leader: bool,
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

    pub fn reset(&mut self) {
        self.replace_with(Self::new());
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

    pub fn first_user_prompt(&self) -> Option<&str> {
        self.entries
            .iter()
            .find(|e| matches!(e.sender, TeamSender::User) && !e.text.trim().is_empty())
            .map(|e| e.text.as_str())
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

    /// Return a concise transcript of public team entries since `session_id`
    /// last ran, without moving its cursor: [`Team::mark_seen`] follows once the
    /// message is accepted. Own messages and internal system notices are omitted.
    pub fn unseen_for(&self, session_id: &str) -> Option<String> {
        let after = self.seen.get(session_id).copied().unwrap_or(0);
        let latest = self.entries.last().map(|e| e.seq).unwrap_or(0);
        if latest <= after {
            return None;
        }
        let mut lines = Vec::new();
        let mut used = 0usize;
        for entry in self
            .entries
            .iter()
            .rev()
            .filter(|e| {
                e.seq > after
                    && e.sender.session_id() != Some(session_id)
                    && matches!(e.kind, TeamKind::Message | TeamKind::Handoff { .. })
                    && !e.text.trim().is_empty()
            })
            .take(DELTA_LIMIT_ENTRIES)
        {
            let header = match &entry.target {
                Some(to) => format!("[{} -> {to}]", entry.sender.label()),
                None => format!("[{}]", entry.sender.label()),
            };
            let body = pi_store::text::collapsed(&entry.text);
            let clipped = pi_store::text::clip(&body, 400);
            let line = format!("- {header} {clipped}");
            if used + line.len() > DELTA_LIMIT_BYTES && !lines.is_empty() {
                break;
            }
            used += line.len();
            lines.push(line);
        }
        lines.reverse();
        (!lines.is_empty()).then(|| {
            format!(
                "Recent team messages since your last turn:\n{}",
                lines.join("\n")
            )
        })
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
/// `shown` is untouched, so the person's screen does not change.
pub fn prepend_delta(prompt: &mut agent::session::Prompt, delta: String) {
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
                session: "leader".into(),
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
        let leader_delta = team.unseen_for("leader").expect("leader sees coder reply");
        assert!(
            leader_delta.contains("[@coder] Done implementing"),
            "{leader_delta}"
        );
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
