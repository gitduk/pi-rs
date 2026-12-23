use super::*;
use std::path::Path;

impl Team {
    /// Start fresh only when the file is absent. If it is unreadable,
    /// try the previous snapshot and preserve the original error on failure.
    pub(in crate::core) fn load(path: &Path) -> Result<Self, String> {
        match Self::read(path) {
            Ok(team) => Ok(team.unwrap_or_default()),
            Err(why) => match Self::read(&backup(path)) {
                Ok(Some(team)) => Ok(team),
                _ => Err(why),
            },
        }
    }

    fn read(path: &Path) -> Result<Option<Self>, String> {
        match std::fs::read(path) {
            Ok(bytes) => Self::decode(&bytes)
                .map(Some)
                .map_err(|e| format!("{}: {e}", path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(format!("{}: {e}", path.display())),
        }
    }

    fn decode(bytes: &[u8]) -> Result<Self, String> {
        let team: Self = serde_json::from_slice(bytes).map_err(|e| e.to_string())?;
        let mut previous = 0;
        for entry in team.entries() {
            if entry.seq <= previous || entry.seq >= team.next_seq {
                return Err("invalid team message order".into());
            }
            previous = entry.seq;
        }
        if team.id.is_empty()
            || team.next_seq == 0
            || team.next_seq == u64::MAX
            || team
                .seen
                .values()
                .any(|v| v.load(Ordering::Relaxed) >= team.next_seq)
        {
            return Err("invalid team identity or cursor".into());
        }
        Ok(team)
    }

    fn save(&self, path: &Path) -> std::io::Result<()> {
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

fn backup(path: &Path) -> PathBuf {
    path.with_added_extension("bak")
}

/// A reader cannot upgrade an old snapshot to a writer. The claim spans
/// load, every queued save and reset, including the last write on exit.
#[derive(Default, Clone)]
pub struct TeamStore(Arc<Mutex<Access>>);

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
    pub(in crate::core) fn read_only(&self) -> bool {
        matches!(*self.access(), Access::Reader(_))
    }

    fn access(&self) -> std::sync::MutexGuard<'_, Access> {
        self.0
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

impl Core {
    pub(in crate::core) fn team_path(&self) -> PathBuf {
        self.store.team_path(&self.team_root)
    }

    pub fn load_team(&mut self) {
        let claim = self.team_store.acquire(&self.store, &self.team_root);
        match Team::load(&self.team_path()) {
            Ok(team) => self.team.replace_with(team),
            Err(why) => {
                let why = format!("team file unreadable and no usable backup: {why}");
                *self.team_store.access() = Access::Reader(why.clone());
                self.team.system(why.clone());
                self.team.report_save(Err(why));
                return;
            }
        }
        if let Err(why) = claim {
            self.team.report_save(Err(why));
            return;
        }
        self.reopen_team_members();
        self.team.primary = Some(self.sessions[self.default_recipient()].token());
        let team_id = self.team_id();
        for session in self.sessions.all_mut() {
            session.set_team(self.team.contains(session.id()).then(|| team_id.clone()));
        }
        self.sync_service_teammates();
    }

    fn team_write(&self) -> impl FnOnce() -> Result<(), String> + Send + 'static {
        let mut snapshot = self.team.clone();
        // Freeze acknowledgments at the same instant as the feed.
        for seen in snapshot.seen.values_mut() {
            *seen = Arc::new(AtomicU64::new(seen.load(Ordering::Acquire)));
        }
        let access = self.team_store.clone();
        let store = self.store.clone();
        let root = self.team_root.clone();
        move || {
            let saved = access.acquire(&store, &root).and_then(|()| {
                let path = store.team_path(&root);
                snapshot
                    .save(&path)
                    .map_err(|e| format!("{}: {e}", path.display()))
            });
            snapshot.report_save(saved.clone());
            saved
        }
    }

    pub(in crate::core) fn persist_team(&self) {
        if self.naming && !self.team_store.read_only() {
            let write = self.team_write();
            crate::core::saves::behind(move || {
                let _ = write();
            });
        }
    }

    pub(in crate::core) fn save_team(&self) -> Result<(), String> {
        crate::core::saves::now(self.team_write())
    }

    pub(super) fn erase_team(&self) -> Result<(), String> {
        let path = self.team_path();
        self.team_store.acquire(&self.store, &self.team_root)?;
        crate::core::saves::now(move || {
            for file in [backup(&path), path] {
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

impl Team {
    fn report_save(&self, result: Result<(), String>) {
        if let Err(why) = &result {
            tracing::warn!(target:"pi::team",error=%why,"team not saved");
        }
        *self
            .unsaved
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            result.err().map(|why| format!("team feed: {why}"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
