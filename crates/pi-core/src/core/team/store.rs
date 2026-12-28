//! Host persistence adapter for the team's split storage:
//! - `roster.json` (plus validated `roster.json.bak`) for identity, members,
//!   primary conversation and read cursors.
//! - `feed.jsonl` as a timeline log compacted periodically or on recall.
//! - `roster.json.reset` while the writer is clearing the team.

use super::{
    Effect, Event, Feed, FeedWrite, Roster, Team,
    roster::{backup, pending_reset, reset_marker},
};
use crate::core::Core;
use std::path::{Path, PathBuf};
use std::sync::{
    Arc, Mutex, OnceLock,
    atomic::{AtomicBool, Ordering},
};

impl Team {
    /// Load roster and feed from separate files. If a prior crash appended to
    /// `feed.jsonl` right before `roster.json` saved, advance `next_seq` past
    /// the tail so new entries remain strictly monotonic.
    pub(in crate::core) fn load(roster_path: &Path, feed_path: &Path) -> Result<Self, String> {
        let roster = Roster::load(roster_path)?;
        let feed = Feed::load(feed_path)?;
        if roster.is_none() && feed.last().is_some() {
            return Err(format!(
                "{} has messages but no team roster",
                feed_path.display()
            ));
        }
        let mut roster = roster.unwrap_or_default();
        if let Some(last) = feed.last() {
            roster.advance_next_seq(last.seq);
        }
        Ok(Self::from_parts(roster, feed))
    }
}

/// A reader cannot upgrade an old snapshot to a writer. The claim spans
/// load, every queued save and reset, including the last write on exit.
#[derive(Default, Clone)]
pub struct TeamStore {
    access: Arc<Mutex<Access>>,
    // Member roles from the saved roster, read once while the store is unopened.
    saved: Arc<OnceLock<Vec<String>>>,
    // Set when a feed append/compact fails so the next write compacts full state.
    needs_compact: Arc<AtomicBool>,
}

#[derive(Default)]
enum Access {
    #[default]
    Unopened,
    Writer {
        _claim: std::fs::File,
    },
    Reader(String),
}

impl Access {
    fn ensure_writable(&self) -> Result<(), String> {
        match self {
            Self::Reader(why) => Err(why.clone()),
            _ => Ok(()),
        }
    }
}

impl TeamStore {
    pub(in crate::core) fn unopened(&self) -> bool {
        matches!(*self.access(), Access::Unopened)
    }

    pub(in crate::core) fn read_only(&self) -> bool {
        matches!(*self.access(), Access::Reader(_))
    }

    pub(in crate::core) fn is_writer(&self) -> bool {
        matches!(*self.access(), Access::Writer { .. })
    }

    /// Member roles from the saved roster, cached while the store is unopened.
    pub(in crate::core) fn saved_roles(&self, roster_path: &Path) -> &[String] {
        self.saved.get_or_init(|| {
            let Ok(Some(roster)) = Roster::load(roster_path) else {
                return Vec::new();
            };
            roster
                .members()
                .iter()
                .map(|member| member.role.clone())
                .collect()
        })
    }

    fn access(&self) -> std::sync::MutexGuard<'_, Access> {
        self.access
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(in crate::core) fn ensure_writable(&self) -> Result<(), String> {
        self.access().ensure_writable()
    }

    fn acquire(&self, store: &pi_store::session::Store, root: &Path) -> Result<(), String> {
        let mut access = self.access();
        if matches!(*access, Access::Unopened) {
            *access = match store.claim_team(root) {
                Ok(Some(file)) => {
                    match finish_reset(&store.team_roster_path(root), &store.team_feed_path(root)) {
                        Ok(()) => Access::Writer { _claim: file },
                        Err(why) => Access::Reader(why),
                    }
                }
                Ok(None) => Access::Reader(
                    "this repository's team is open in another pi — read-only here".into(),
                ),
                Err(e) => Access::Reader(format!("cannot hold team for {}: {e:#}", root.display())),
            };
        }
        access.ensure_writable()
    }
}

// Keep the marker until every file is gone. Only the lock owner can finish a
// reset, including one interrupted after removing just the roster.
fn finish_reset(roster: &Path, feed: &Path) -> Result<(), String> {
    let Some(marker) = pending_reset(roster)? else {
        return Ok(());
    };
    for file in [backup(roster).as_path(), roster, feed, &marker] {
        match std::fs::remove_file(file) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("cannot clear {}: {e}", file.display())),
        }
    }
    Ok(())
}

impl Core {
    pub(in crate::core) fn team_roster_path(&self) -> PathBuf {
        self.store.team_roster_path(&self.team_root)
    }

    pub(in crate::core) fn team_feed_path(&self) -> PathBuf {
        self.store.team_feed_path(&self.team_root)
    }

    pub fn load_team(&mut self) {
        if !self.team_store.unopened() {
            return;
        }
        let claim = self.team_store.acquire(&self.store, &self.team_root);
        match Team::load(&self.team_roster_path(), &self.team_feed_path()) {
            Ok(team) => self.team.replace_with(team),
            Err(why) => {
                let why = claim.err().map_or_else(
                    || format!("cannot load team: {why}"),
                    |err| format!("{err} — cannot load team: {why}"),
                );
                *self.team_store.access() = Access::Reader(why.clone());
                self.team_event(Event::System(why.clone()));
                self.team.report_save(Some(&why));
                return;
            }
        }
        if let Err(why) = claim {
            self.team.report_save(Some(&why));
            return;
        }
        if let Err(why) = self.reopen_primary() {
            tracing::warn!(target: "pi::team", error = %why, "could not reopen the team's primary session");
            self.team_event(Event::System(format!(
                "could not reopen the team's primary session: {why}"
            )));
        }
        self.reopen_team_members();
        if self.team.is_primary_unset() && self.session().role().is_none() {
            self.team_event(self.primary_event(self.sessions.front()));
        }
        let team_id = self.team_id();
        for session in self.sessions.all_mut() {
            session.set_team(self.team.contains(session.id()).then(|| team_id.clone()));
        }
        self.sync_service_teammates();
    }

    pub(super) fn execute_team_effects(&mut self, effects: Vec<Effect>) {
        if self.naming && !effects.is_empty() && self.team_store.is_writer() {
            let write = self.team_write_job(effects);
            crate::core::saves::behind(move || {
                let _ = write();
            });
        }
    }

    pub(in crate::core) fn save_team_event(&mut self, event: Event<'_>) -> Result<(), String> {
        let effects = self.team.apply(event);
        if self.naming && !effects.is_empty() {
            crate::core::saves::now(self.team_write_job(effects))?;
        }
        Ok(())
    }

    pub(in crate::core) fn save_team(&self) -> Result<(), String> {
        crate::core::saves::now(
            self.team_write_job(vec![Effect::Feed(FeedWrite::Compact), Effect::SaveRoster]),
        )
    }

    fn team_write_job(
        &self,
        effects: Vec<Effect>,
    ) -> impl FnOnce() -> Result<(), String> + Send + 'static {
        let mut append = Vec::new();
        let mut compact = false;
        let mut save_roster = false;
        for effect in effects {
            match effect {
                Effect::Feed(FeedWrite::Append(entry)) if !compact => append.push(entry),
                Effect::Feed(_) => compact = true,
                Effect::SaveRoster => save_roster = true,
            }
        }
        // One final snapshot covers every mutation in this batch, including
        // entries added after a compaction request or a failed earlier write.
        let feed = (compact || !append.is_empty()).then(|| self.team.feed_snapshot());
        let roster = save_roster.then(|| self.team.roster_snapshot());
        let unsaved = self.team.unsaved.clone();
        let access = self.team_store.clone();
        let store = self.store.clone();
        let root = self.team_root.clone();
        move || {
            let saved = access.acquire(&store, &root).and_then(|()| {
                if let Some(feed) = feed {
                    let path = store.team_feed_path(&root);
                    let result = if compact || access.needs_compact.load(Ordering::Acquire) {
                        Feed::compact(&path, &feed)
                    } else {
                        Feed::append(&path, &append)
                    };
                    access
                        .needs_compact
                        .store(result.is_err(), Ordering::Release);
                    result.map_err(|e| format!("{}: {e}", path.display()))?;
                }
                if let Some(roster) = roster {
                    let path = store.team_roster_path(&root);
                    roster
                        .save(&path)
                        .map_err(|e| format!("{}: {e}", path.display()))?;
                }
                Ok(())
            });
            if saved.is_err() || !access.needs_compact.load(Ordering::Acquire) {
                super::record_save(&unsaved, saved.as_ref().err().map(String::as_str));
            }
            saved
        }
    }

    pub(super) fn erase_team(&self) -> Result<(), String> {
        let roster_path = self.team_roster_path();
        let feed_path = self.team_feed_path();
        self.team_store.acquire(&self.store, &self.team_root)?;
        let access = self.team_store.clone();
        crate::core::saves::now(move || {
            let marker = reset_marker(&roster_path);
            tool::state::write_private(&marker, &[])
                .map_err(|e| format!("cannot start team reset at {}: {e}", marker.display()))?;
            finish_reset(&roster_path, &feed_path).inspect_err(|why| {
                // Never append to a team another writer will finish clearing.
                *access.access() = Access::Reader(why.clone());
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::team::{TeamKind, TeamSender};

    #[test]
    fn save_and_load_roundtrip_preserves_team_feed() {
        let dir = tempfile::tempdir().unwrap();
        let roster = dir.path().join("roster.json");
        let feed = dir.path().join("feed.jsonl");
        let mut team = Team::new();
        team.push(
            TeamSender::User,
            Some("@coder".into()),
            TeamKind::Message,
            "Fix bug".into(),
            None,
        );
        Feed::compact(&feed, team.entries()).unwrap();
        team.roster_snapshot().save(&roster).unwrap();
        let loaded = Team::load(&roster, &feed).unwrap();
        assert_eq!(loaded.entries().len(), 1);
        assert_eq!(loaded.entries()[0].text, "Fix bug");
    }

    #[test]
    fn a_damaged_roster_loads_the_copy_the_last_save_kept() {
        let dir = tempfile::tempdir().unwrap();
        let roster = dir.path().join("roster.json");
        let feed = dir.path().join("feed.jsonl");
        let mut team = Team::new();
        team.push(
            TeamSender::User,
            None,
            TeamKind::Message,
            "Fix bug".into(),
            None,
        );
        Feed::compact(&feed, team.entries()).unwrap();
        team.roster_snapshot().save(&roster).unwrap();
        team.push(
            TeamSender::User,
            None,
            TeamKind::Message,
            "And auth".into(),
            None,
        );
        Feed::append(&feed, &team.entries()[1..]).unwrap();
        team.roster_snapshot().save(&roster).unwrap();
        std::fs::write(&roster, "{ truncated").unwrap();
        let loaded = Team::load(&roster, &feed).unwrap();
        assert_eq!(loaded.entries().len(), 2);
        assert_eq!(loaded.entries()[0].text, "Fix bug");
    }

    #[test]
    fn an_unreadable_team_asks_the_caller_to_keep_its_feed() {
        let dir = tempfile::tempdir().unwrap();
        let roster = dir.path().join("roster.json");
        let feed = dir.path().join("feed.jsonl");
        std::fs::write(&roster, "{ truncated").unwrap();
        assert!(Team::load(&roster, &feed).is_err());
    }
}
