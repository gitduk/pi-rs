//! Host persistence adapter for the team's split storage:
//! - `roster.json` (plus validated `roster.json.bak`) for identity, members,
//!   primary conversation and read cursors.
//! - `feed.jsonl` as an append-only timeline log compacted on cap or recall.

use super::{Effect, Event, Feed, Roster, Team, roster::backup};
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
        let mut roster = Roster::load(roster_path)?;
        let entries = Feed::load(feed_path)?;
        if let Some(last) = entries.last() {
            roster.advance_next_seq(last.seq);
        }
        Ok(Self::from_parts(roster, Feed::from_entries(entries)))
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
            Roster::load(roster_path)
                .map(|roster| {
                    roster
                        .members()
                        .iter()
                        .map(|member| member.role.clone())
                        .collect()
                })
                .unwrap_or_default()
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
                Ok(Some(file)) => Access::Writer { _claim: file },
                Ok(None) => Access::Reader(
                    "this repository's team is open in another pi — read-only here".into(),
                ),
                Err(e) => Access::Reader(format!("cannot hold team for {}: {e:#}", root.display())),
            };
        }
        access.ensure_writable()
    }
}

enum FeedOp {
    Append(Arc<super::TeamEntry>),
    Compact(Arc<Vec<Arc<super::TeamEntry>>>),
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
                let why = format!("team file unreadable and no usable backup: {why}");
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
        let fresh = self.team.is_primary_unset();
        let reopened_primary = match self.reopen_primary() {
            Ok(primary) => primary,
            Err(why) => {
                tracing::warn!(target: "pi::team", error = %why, "could not reopen the team's primary session");
                self.team_event(Event::System(format!(
                    "could not reopen the team's primary session: {why}"
                )));
                None
            }
        };
        if let Some((session, workspace)) = reopened_primary {
            self.team_event(Event::SetPrimary { session, workspace });
        }
        self.reopen_team_members();
        if fresh && self.team.is_primary_unset() && self.session().role().is_none() {
            let session = self.session().messages().session();
            let workspace = self.session().root().to_owned();
            self.team_event(Event::SetPrimary { session, workspace });
        }
        let team_id = self.team_id();
        for session in self.sessions.all_mut() {
            session.set_team(self.team.contains(session.id()).then(|| team_id.clone()));
        }
        self.sync_service_teammates();
    }

    pub(super) fn execute_team_effects(&mut self, effects: Vec<Effect>) -> bool {
        let mut director_cancelled = false;
        let mut feed_ops = Vec::new();
        let mut save_roster = false;
        let mut consult = false;
        let mut wake = Vec::new();

        for effect in effects {
            match effect {
                Effect::SaveRoster => save_roster = true,
                Effect::AppendFeed(entry) => feed_ops.push(FeedOp::Append(entry)),
                Effect::CompactFeed(entries) => {
                    feed_ops.clear();
                    feed_ops.push(FeedOp::Compact(entries));
                }
                Effect::ConsultDirector => consult = true,
                Effect::WakeMember(role) => wake.push(role),
                Effect::DirectorCancelled => director_cancelled = true,
            }
        }

        if (!feed_ops.is_empty() || save_roster) && self.naming && self.team_store.is_writer() {
            let fallback = (!feed_ops.is_empty()).then(|| self.team.feed_snapshot());
            let roster = save_roster.then(|| self.team.roster_snapshot());
            let write = self.team_write_job(feed_ops, fallback, roster);
            crate::core::saves::behind(move || {
                let _ = write();
            });
        }
        if consult {
            self.consult_director();
        }
        for role in wake {
            self.wake_member(&role);
        }
        director_cancelled
    }

    fn team_write_job(
        &self,
        feed_ops: Vec<FeedOp>,
        fallback: Option<Arc<Vec<Arc<super::TeamEntry>>>>,
        roster: Option<Roster>,
    ) -> impl FnOnce() -> Result<(), String> + Send + 'static {
        let unsaved = self.team.unsaved.clone();
        let access = self.team_store.clone();
        let needs_compact = self.team_store.needs_compact.clone();
        let store = self.store.clone();
        let root = self.team_root.clone();
        move || {
            let saved = access.acquire(&store, &root).and_then(|()| {
                if !feed_ops.is_empty() {
                    let feed_path = store.team_feed_path(&root);
                    let result = if needs_compact.load(Ordering::Acquire)
                        && let Some(entries) = fallback.as_deref()
                    {
                        Feed::compact(&feed_path, entries)
                    } else {
                        feed_ops.into_iter().try_for_each(|op| match op {
                            FeedOp::Append(entry) => Feed::append(&feed_path, &entry),
                            FeedOp::Compact(entries) => Feed::compact(&feed_path, &entries),
                        })
                    };
                    match result {
                        Ok(()) => needs_compact.store(false, Ordering::Release),
                        Err(e) => {
                            needs_compact.store(true, Ordering::Release);
                            return Err(format!("{}: {e}", feed_path.display()));
                        }
                    }
                }
                if let Some(roster) = roster {
                    let roster_path = store.team_roster_path(&root);
                    roster
                        .save(&roster_path)
                        .map_err(|e| format!("{}: {e}", roster_path.display()))?;
                }
                Ok(())
            });
            if saved.is_err() || !needs_compact.load(Ordering::Acquire) {
                super::record_save(&unsaved, saved.as_ref().err().map(String::as_str));
            }
            saved
        }
    }

    pub(in crate::core) fn save_team_roster(&self) -> Result<(), String> {
        crate::core::saves::now(self.team_write_job(
            Vec::new(),
            None,
            Some(self.team.roster_snapshot()),
        ))
    }

    pub(in crate::core) fn save_team(&self) -> Result<(), String> {
        let snapshot = self.team.feed_snapshot();
        let feed_ops = vec![FeedOp::Compact(snapshot.clone())];
        crate::core::saves::now(self.team_write_job(
            feed_ops,
            Some(snapshot),
            Some(self.team.roster_snapshot()),
        ))
    }

    pub(super) fn erase_team(&self) -> Result<(), String> {
        let roster_path = self.team_roster_path();
        let feed_path = self.team_feed_path();
        self.team_store.acquire(&self.store, &self.team_root)?;
        crate::core::saves::now(move || {
            for file in [backup(&roster_path), roster_path, feed_path] {
                match std::fs::remove_file(&file) {
                    Ok(()) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => return Err(format!("cannot clear {}: {e}", file.display())),
                }
            }
            Ok(())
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
        Feed::append(&feed, team.entries().last().unwrap()).unwrap();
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
