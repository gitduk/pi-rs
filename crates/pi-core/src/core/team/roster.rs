//! Repository team identity, roster and read cursors.
//! Stored separately from the append-only feed so membership checks never
//! decode message history.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};

/// Default member name assigned to an unroled session that starts a team.
pub(in crate::core) const DEFAULT_ROLE: &str = "pi";

/// A member that reopens when the repository team is activated.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TeamMember {
    pub session: String,
    pub role: String,
    pub workspace: PathBuf,
    /// True when `role` is the auto-assigned default name rather than an
    /// explicit role/preset.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub default_role: bool,
}

impl TeamMember {
    pub(in crate::core) fn of(session: &crate::core::session::Session, role: String) -> Self {
        Self {
            session: session.id().to_owned(),
            role,
            workspace: session.root().to_owned(),
            default_role: session.is_default_role(),
        }
    }

    pub(in crate::core) fn default_of(session: &crate::core::session::Session) -> Self {
        Self {
            session: session.id().to_owned(),
            role: DEFAULT_ROLE.to_owned(),
            workspace: session.root().to_owned(),
            default_role: true,
        }
    }
}

/// Outcome of inserting or updating a roster member.
pub(super) enum MemberChange {
    Unchanged,
    Updated,
    Joined(String),
}

/// Legacy `primary_session.Open` entry found when decoding an older roster.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct LegacyOpen {
    pub session: message::SessionId,
    pub workspace: PathBuf,
}

/// Legacy on-disk shape retained solely to decode pre-unification rosters.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
enum LegacyPrimary {
    Unset,
    Closed,
    Open {
        session: message::SessionId,
        workspace: PathBuf,
    },
}

/// On-disk decoding shape so `primary_session` is read once and never written back.
#[derive(Deserialize)]
struct StoredRoster {
    id: String,
    next_seq: u64,
    #[serde(default)]
    primary_session: Option<LegacyPrimary>,
    members: Vec<TeamMember>,
    seen: HashMap<String, Arc<AtomicU64>>,
}

/// Small durable document holding everything needed before loading the feed.
#[derive(Debug, Clone, Serialize)]
pub(super) struct Roster {
    id: String,
    next_seq: u64,
    members: Vec<TeamMember>,
    seen: HashMap<String, Arc<AtomicU64>>,
}

impl Default for Roster {
    fn default() -> Self {
        Self::new()
    }
}

impl Roster {
    pub(super) fn new() -> Self {
        Self {
            id: pi_store::session::new_id(),
            next_seq: 1,
            members: Vec::new(),
            seen: HashMap::new(),
        }
    }

    pub(super) fn id(&self) -> &str {
        &self.id
    }

    pub(super) fn next_seq(&self) -> u64 {
        self.next_seq
    }

    pub(super) fn allocate_seq(&mut self) -> u64 {
        let seq = self.next_seq;
        self.next_seq += 1;
        seq
    }

    pub(super) fn advance_next_seq(&mut self, seen_seq: u64) {
        self.next_seq = self.next_seq.max(seen_seq.saturating_add(1));
    }

    pub(super) fn members(&self) -> &[TeamMember] {
        &self.members
    }

    pub(super) fn member(&self, role: &str) -> Option<&TeamMember> {
        self.members.iter().find(|m| m.role == role)
    }

    pub(super) fn member_for_session(&self, id: &str) -> Option<&TeamMember> {
        self.members.iter().find(|m| m.session == id)
    }

    pub(super) fn contains(&self, id: &str) -> bool {
        self.member_for_session(id).is_some()
    }

    pub(super) fn upsert_member(&mut self, member: TeamMember) -> MemberChange {
        if let Some(old) = self
            .members
            .iter_mut()
            .find(|m| m.session == member.session)
        {
            if *old == member {
                return MemberChange::Unchanged;
            }
            *old = member;
            MemberChange::Updated
        } else {
            let role = member.role.clone();
            self.members.push(member);
            MemberChange::Joined(role)
        }
    }

    pub(super) fn remove_member(&mut self, session_id: &str) -> bool {
        let before = self.members.len();
        self.members.retain(|member| member.session != session_id);
        self.members.len() != before
    }

    pub(super) fn seen(&self, id: &str) -> u64 {
        self.seen.get(id).map_or(0, |v| v.load(Ordering::Acquire))
    }

    pub(super) fn cursor(&mut self, id: &str) -> Arc<AtomicU64> {
        self.seen.entry(id.to_owned()).or_default().clone()
    }

    /// Freeze read cursors at snapshot time so background writes never observe
    /// later concurrent acknowledgments.
    pub(super) fn snapshot(&self) -> Self {
        let mut copy = self.clone();
        for seen in copy.seen.values_mut() {
            *seen = Arc::new(AtomicU64::new(seen.load(Ordering::Acquire)));
        }
        copy
    }

    /// Only a missing file has no identity. If it is unreadable, try the
    /// previous snapshot and preserve the original error on failure.
    pub(super) fn load(path: &Path) -> Result<Option<(Self, Option<LegacyOpen>)>, String> {
        if pending_reset(path)?.is_some() {
            return Err("team reset in progress".into());
        }
        match Self::read(path) {
            Ok(roster) => Ok(roster),
            Err(why) => match Self::read(&backup(path)) {
                Ok(Some(roster)) => {
                    tracing::warn!(
                        target: "pi::team",
                        path = %path.display(),
                        error = %why,
                        "roster unreadable; loaded backup"
                    );
                    Ok(Some(roster))
                }
                _ => Err(why),
            },
        }
    }

    fn read(path: &Path) -> Result<Option<(Self, Option<LegacyOpen>)>, String> {
        match std::fs::read(path) {
            Ok(bytes) => Self::decode(&bytes)
                .map(Some)
                .map_err(|e| format!("{}: {e}", path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(format!("{}: {e}", path.display())),
        }
    }

    fn decode(bytes: &[u8]) -> Result<(Self, Option<LegacyOpen>), String> {
        let stored: StoredRoster = serde_json::from_slice(bytes).map_err(|e| e.to_string())?;
        if stored.id.is_empty()
            || stored.next_seq == 0
            || stored.next_seq == u64::MAX
            || stored
                .seen
                .values()
                .any(|v| v.load(Ordering::Relaxed) >= stored.next_seq)
        {
            return Err("invalid team identity or cursor".into());
        }
        let legacy = match stored.primary_session {
            Some(LegacyPrimary::Open { session, workspace })
                if !stored.members.is_empty()
                    && !stored.members.iter().any(|m| m.session == session.as_str()) =>
            {
                Some(LegacyOpen { session, workspace })
            }
            _ => None,
        };
        let roster = Self {
            id: stored.id,
            next_seq: stored.next_seq,
            members: stored.members,
            seen: stored.seen,
        };
        Ok((roster, legacy))
    }

    pub(super) fn save(&self, path: &Path) -> std::io::Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let json = serde_json::to_vec_pretty(self)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        // Only a valid snapshot can replace the recovery copy.
        match std::fs::read(path) {
            Ok(previous) if Self::decode(&previous).is_ok() => {
                tool::state::write_private(&backup(path), &previous)?;
            }
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e),
            _ => {}
        }
        tool::state::write_private(path, &json)
    }
}

pub(super) fn backup(path: &Path) -> PathBuf {
    path.with_added_extension("bak")
}

pub(super) fn reset_marker(path: &Path) -> PathBuf {
    path.with_added_extension("reset")
}

pub(super) fn pending_reset(path: &Path) -> Result<Option<PathBuf>, String> {
    let marker = reset_marker(path);
    match marker.symlink_metadata() {
        Ok(meta) if meta.is_file() && meta.len() == 0 => Ok(Some(marker)),
        Ok(_) => Err(format!("invalid team reset marker at {}", marker.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("{}: {e}", marker.display())),
    }
}
