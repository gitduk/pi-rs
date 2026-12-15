//! What pi has come to know across sessions, as plain markdown in one file,
//! `~/.pi/MEMORY.md`: the user's habits and preferences, the same for every
//! project. The model writes it through `plan`; anyone may read or edit it by
//! hand.
//! What a prompt makes of it is the reader's.

use std::path::{Path, PathBuf};

use serde::Deserialize;

// Held by the system, not by the file being there: a run that dies lets go,
// so no age decides a lock is stale and no two can both take one over.
const LOCK: &str = ".memory.lock";
const LOCK_WAIT: std::time::Duration = std::time::Duration::from_millis(500);

/// One change to memory. `remove` alone drops a line, `add` alone appends
/// one, both together replace.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Edit {
    #[serde(default)]
    pub remove: Option<String>,
    #[serde(default)]
    pub add: Option<String>,
}

#[derive(Debug, Clone)]
pub struct Memory {
    path: PathBuf,
}

impl Default for Memory {
    fn default() -> Self {
        Self::new(
            crate::dir()
                .unwrap_or_else(|| PathBuf::from("."))
                .join("MEMORY.md"),
        )
    }
}

impl Memory {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    /// Where memory lives.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// What memory holds, or `None` while it is empty.
    pub fn body(&self) -> Option<String> {
        read(&self.path)
    }

    /// What `edits` would do, nothing written yet: each in turn sees the
    /// ones before it.
    pub fn plan(&self, edits: &[Edit]) -> Plan {
        let current = self.body();
        let before = current.as_ref().map_or(0, String::len);
        let mut plan = Plan {
            done: Vec::new(),
            missed: Vec::new(),
            before,
            after: before,
            path: self.path.clone(),
            changed: false,
            lines: current
                .map(|body| body.lines().map(str::to_string).collect())
                .unwrap_or_default(),
        };
        for edit in edits {
            let old = edit.remove.as_deref().map(fact).filter(|o| !o.is_empty());
            let new = edit.add.as_deref().map(fact).filter(|n| !n.is_empty());
            if old.is_none() && new.is_none() {
                plan.missed.push("nothing to add or remove".into());
                continue;
            }
            if let Some(old) = old {
                match plan.lines.iter().position(|l| fact(l) == old) {
                    Some(at) => {
                        plan.lines.remove(at);
                        plan.changed = true;
                        plan.done.push(format!("- {old}"));
                    }
                    None => {
                        plan.missed.push(format!("no line reads `{old}`"));
                        continue;
                    }
                }
            }
            if let Some(new) = new {
                if plan.lines.iter().any(|l| fact(l) == new) {
                    plan.missed.push(format!("already has `{new}`"));
                } else {
                    plan.lines.push(format!("- {new}"));
                    plan.changed = true;
                    plan.done.push(format!("+ {new}"));
                }
            }
        }
        if plan.changed {
            plan.after = plan.body().map_or(0, |b| b.len());
        }
        plan
    }

    /// Hold memory for one change, so two pi writing at once don't each
    /// write over the other's. `None` while another holds it.
    pub fn lock(&self) -> Option<Lock> {
        let dir = self
            .path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        std::fs::create_dir_all(dir).ok()?;
        let file = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .open(dir.join(LOCK))
            .ok()?;
        // A child being started anywhere in this process holds a copy of the
        // descriptor until it execs, and with it the lock: wait that out.
        let until = std::time::Instant::now() + LOCK_WAIT;
        loop {
            match file.try_lock() {
                Ok(()) => return Some(Lock { _file: file }),
                Err(_) if std::time::Instant::now() < until => {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                Err(_) => return None,
            }
        }
    }
}

/// Held memory; let go on drop. The file stays: unlinking it while held
/// would let a second pi lock a fresh one beside a third still on the old.
pub struct Lock {
    _file: std::fs::File,
}

/// Edits worked out but not yet written; `commit` writes them.
pub struct Plan {
    /// Each change made, as `+ line` or `- line`.
    pub done: Vec<String>,
    /// Each edit that changed nothing, and why.
    pub missed: Vec<String>,
    /// Bytes in memory, before and after.
    pub before: usize,
    pub after: usize,
    path: PathBuf,
    // Untouched, the file is left as it stands rather than written back.
    changed: bool,
    lines: Vec<String>,
}

impl Plan {
    // Down to its headings, a file remembers nothing; it goes.
    fn body(&self) -> Option<String> {
        let empty = self
            .lines
            .iter()
            .all(|l| l.trim().is_empty() || l.starts_with('#'));
        (!empty).then(|| format!("{}\n", self.lines.join("\n")))
    }

    pub fn commit(&self) -> std::io::Result<()> {
        if !self.changed {
            return Ok(());
        }
        match self.body() {
            Some(body) => {
                if let Some(parent) = self.path.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                tool::state::write_private(&self.path, body.as_bytes())?;
            }
            None if self.before > 0 => std::fs::remove_file(&self.path)?,
            None => {}
        }
        Ok(())
    }
}

// A line as the fact it states, so `- x` and `x` are the same memory.
fn fact(line: &str) -> String {
    let line = line.trim();
    line.strip_prefix("- ").unwrap_or(line).trim().to_string()
}

fn read(path: &Path) -> Option<String> {
    std::fs::read_to_string(path)
        .ok()
        .filter(|b| !b.trim().is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn edit(remove: Option<&str>, add: Option<&str>) -> Edit {
        Edit {
            remove: remove.map(Into::into),
            add: add.map(Into::into),
        }
    }

    // What the model is told back is the only check it has that a line went
    // where it meant, and the sizes are what a budget is weighed by.
    #[test]
    fn edits_add_once_replace_and_leave_no_empty_file() {
        let dir = tempfile::tempdir().unwrap();
        let memory = Memory::new(dir.path().join("MEMORY.md"));

        let plan = memory.plan(&[
            edit(None, Some("prefers Rust")),
            edit(None, Some("- prefers Rust")),
            edit(None, Some("uses moli for text")),
            edit(None, None),
            edit(Some("never said"), Some("y")),
        ]);
        assert_eq!(
            plan.done,
            ["+ prefers Rust", "+ uses moli for text"],
            "{:?}",
            plan.missed
        );
        assert_eq!(plan.missed.len(), 3, "{:?}", plan.missed);
        assert!(plan.missed[1].contains("nothing to add or remove"));
        assert!(plan.missed[2].contains("never said"));
        assert_eq!(plan.before, 0);
        assert!(!memory.path().exists(), "a plan writes nothing");
        let after = plan.after;
        plan.commit().unwrap();
        let body = memory.body().unwrap();
        assert_eq!(after, body.len());
        assert_eq!(body, "- prefers Rust\n- uses moli for text\n");

        let plan = memory.plan(&[edit(
            Some("prefers Rust"),
            Some("prefers Rust, then Python"),
        )]);
        assert_eq!(plan.before, after);
        plan.commit().unwrap();
        assert_eq!(
            memory.body().unwrap(),
            "- uses moli for text\n- prefers Rust, then Python\n"
        );

        let plan = memory.plan(&[
            edit(Some("prefers Rust, then Python"), None),
            edit(Some("uses moli for text"), None),
        ]);
        assert_eq!(plan.after, 0);
        plan.commit().unwrap();
        assert!(!memory.path().exists(), "no lines left, so the file goes");
    }

    // Rewritten, a file a change only missed would come back reformatted.
    #[test]
    fn a_file_only_missed_is_left_as_it_stands() {
        let dir = tempfile::tempdir().unwrap();
        let memory = Memory::new(dir.path().join("MEMORY.md"));
        std::fs::write(memory.path(), "- kept as typed").unwrap();
        let plan = memory.plan(&[edit(Some("never said"), None)]);
        assert_eq!(plan.after, plan.before);
        plan.commit().unwrap();
        assert_eq!(
            std::fs::read_to_string(memory.path()).unwrap(),
            "- kept as typed"
        );
    }

    #[test]
    fn a_second_holder_waits_for_the_first() {
        let dir = tempfile::tempdir().unwrap();
        let memory = Memory::new(dir.path().join("MEMORY.md"));
        let held = memory.lock().expect("free");
        assert!(memory.lock().is_none());
        drop(held);
        assert!(memory.lock().is_some());
    }

    #[test]
    fn a_lock_file_left_behind_holds_nothing() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(LOCK), "").unwrap();
        assert!(Memory::new(dir.path().join("MEMORY.md")).lock().is_some());
    }
}
