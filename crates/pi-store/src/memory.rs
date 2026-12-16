//! What pi has come to know across sessions, as plain markdown in one file,
//! `~/.pi/MEMORY.md`: the user's habits and preferences, the same for every
//! project. Anyone may read or edit it by hand.
//! What a prompt makes of it is the reader's.

use std::path::{Path, PathBuf};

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
}

fn read(path: &Path) -> Option<String> {
    std::fs::read_to_string(path)
        .ok()
        .filter(|b| !b.trim().is_empty())
}
