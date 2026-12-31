//! Host persistence adapter for the team's split storage:
//! - `roster.json` (plus validated `roster.json.bak`) for identity, members
//!   and read cursors.
//! - `feed.jsonl` as a timeline log compacted periodically or on recall.
//! - `roster.json.reset` while the writer is clearing the team.

use super::{
    Effect, Event, Feed, FeedWrite, LegacyOpen, Roster, Team, TeamMember,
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
    #[cfg(test)]
    pub(in crate::core) fn load(roster_path: &Path, feed_path: &Path) -> Result<Self, String> {
        Self::load_with_legacy(roster_path, feed_path).map(|(team, _, _)| team)
    }

    pub(super) fn load_with_legacy(
        roster_path: &Path,
        feed_path: &Path,
    ) -> Result<(Self, Option<LegacyOpen>, Option<String>), String> {
        let loaded = Roster::load(roster_path)?;
        let (feed, recovered) = Feed::load(feed_path)?;
        if loaded.is_none() && feed.last().is_some() {
            return Err(format!(
                "{} has messages but no team roster",
                feed_path.display()
            ));
        }
        let (mut roster, legacy) = loaded.unwrap_or_default();
        if let Some(last) = feed.last() {
            roster.advance_next_seq(last.seq);
        }
        Ok((Self::from_parts(roster, feed), legacy, recovered))
    }
}

/// A reader cannot upgrade an old snapshot to a writer. The claim spans
/// load, every queued save and reset, including the last write on exit.
#[derive(Default, Clone)]
pub struct TeamStore {
    access: Arc<Mutex<Access>>,
    // Member roles from the saved roster, read once while the store is unopened.
    saved: Arc<OnceLock<Vec<String>>>,
    // Cached presets and director config resolved from `team_root`.
    root_config: Arc<Mutex<Option<CachedTeamConfig>>>,
    // Set when a feed append/compact fails so the next write compacts full state.
    needs_compact: Arc<AtomicBool>,
}

struct CachedTeamConfig {
    watched: Vec<tool::stamp::Stamp>,
    agents: Vec<subagent::Preset>,
    director: Option<pi_store::config::TeamDirector>,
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
            let Ok(Some((roster, _))) = Roster::load(roster_path) else {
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
    tool::state::sync_parent(roster).map_err(|e| format!("cannot sync {}: {e}", roster.display()))
}

impl Core {
    pub(in crate::core) fn team_roster_path(&self) -> PathBuf {
        self.store.team_roster_path(&self.team_root)
    }

    pub(in crate::core) fn team_feed_path(&self) -> PathBuf {
        self.store.team_feed_path(&self.team_root)
    }

    pub fn load_team(&mut self) {
        self.restore_team(false);
    }

    /// Only a restart with an empty replacement may recover a missing legacy session.
    pub fn restore_team(&mut self, recover_legacy: bool) {
        if !self.team_store.unopened() {
            return;
        }
        let claim = self.team_store.acquire(&self.store, &self.team_root);
        let (legacy, recovered) =
            match Team::load_with_legacy(&self.team_roster_path(), &self.team_feed_path()) {
                Ok((team, legacy, recovered)) => {
                    self.team.replace_with(team);
                    (legacy, recovered)
                }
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
            };
        if let Some(note) = recovered {
            self.team_event(Event::System(note));
        }
        if let Err(why) = claim {
            self.team.report_save(Some(&why));
            return;
        }
        let migration_error =
            legacy.and_then(|old| self.migrate_legacy_primary(old, recover_legacy).err());
        if let Some(why) = &migration_error {
            tracing::warn!(target: "pi::team", error = %why, "could not migrate legacy primary session");
            let msg = format!("could not migrate legacy session: {why}");
            // Keep the process read-only for the team so the original roster file
            // (including `primary_session`) is preserved intact for manual recovery.
            *self.team_store.access() = Access::Reader(msg.clone());
            self.team.apply(Event::System(msg.clone()));
            self.team.report_save(Some(&msg));
        }
        self.reopen_team_members();
        self.sync_open_team_members();
    }

    pub(super) fn execute_team_effects(&mut self, effects: Vec<Effect>) {
        if self.naming && !effects.is_empty() && self.team_store.is_writer() {
            let write = self.team_write_job(effects);
            crate::core::saves::behind(move || {
                let _ = write();
            });
        }
    }

    pub(in crate::core) fn team_agents(&self) -> Vec<subagent::Preset> {
        if let Some(at) = self.session_at(&self.team_root) {
            return self.sessions[at].resolved().agents.clone();
        }
        self.load_team_root_config(|cfg| cfg.agents.clone())
    }

    pub(in crate::core) fn team_director(&self) -> Option<pi_store::config::TeamDirector> {
        if let Some(at) = self.session_at(&self.team_root) {
            return self.sessions[at].environment().config.team_director.clone();
        }
        self.load_team_root_config(|cfg| cfg.director.clone())
    }

    fn load_team_root_config<T>(&self, read: impl FnOnce(&CachedTeamConfig) -> T) -> T {
        let now = crate::core::resolve::watched(&self.pinned, &self.team_root);
        let mut slot = self
            .team_store
            .root_config
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if slot.as_ref().is_none_or(|cached| cached.watched != now) {
            let agents = crate::core::agents::discover(&self.team_root).agents;
            let director =
                pi_store::settings::Settings::load(self.pinned.config.as_deref(), &self.team_root)
                    .ok()
                    .and_then(|settings| settings.config().ok())
                    .and_then(|config| config.team_director);
            *slot = Some(CachedTeamConfig {
                watched: now,
                agents,
                director,
            });
        }
        read(slot.as_ref().expect("team root config just populated"))
    }

    pub(super) fn save_team_joins(&mut self, members: Vec<TeamMember>) -> Result<(), String> {
        let before = self.team.clone();
        let effects: Vec<_> = members
            .into_iter()
            .flat_map(|member| self.team.apply(Event::Join(member)))
            .collect();
        if !self.naming || effects.is_empty() {
            return Ok(());
        }
        let wrote_feed = effects
            .iter()
            .any(|effect| matches!(effect, Effect::Feed(_)));
        if let Err(mut why) = crate::core::saves::now(self.team_write_job(effects)) {
            self.team = before;
            // The feed is written first. Remove any join notices that reached
            // disk without overwriting the original (possibly legacy) roster.
            if wrote_feed
                && self.team_store.is_writer()
                && let Err(error) = crate::core::saves::now(
                    self.team_write_job(vec![Effect::Feed(FeedWrite::Compact)]),
                )
            {
                why.push_str(&format!(" — feed rollback failed: {error}"));
            }
            self.team.report_save(Some(&why));
            return Err(why);
        }
        Ok(())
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
