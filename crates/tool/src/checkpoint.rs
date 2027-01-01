//! Write-ahead snapshots around file mutations.
//!
//! This layer records what a file held immediately before and after a write,
//! without knowing how or when the host stores or restores snapshots.

use std::path::{Path, PathBuf};

/// What a path held immediately before a write mutated it.
#[derive(Debug, Clone, Copy)]
pub enum BeforeWrite<'a> {
    /// The path did not exist; `created_dirs` lists missing ancestors created
    /// for it, outermost first.
    Absent { created_dirs: &'a [PathBuf] },
    /// The path held a regular file within the snapshot limit.
    Bytes { bytes: &'a [u8], mode: Option<u32> },
    /// The existing file exceeded the snapshot size limit.
    TooLarge { len: u64 },
    /// The path was not a regular file (for example, a symlink or special file).
    NotRegular,
}

/// Observes file writes and untracked mutations performed during a run.
pub trait Recorder: Send + Sync {
    /// Start a separate recording scope for subsequent calls, if supported.
    fn reanchor(&self, _anchor: u64) -> Option<std::sync::Arc<dyn Recorder>> {
        None
    }

    /// Record `path`'s pre-write state while the file lock is held.
    ///
    /// Returning `Err` tells the caller the snapshot could not be persisted;
    /// the caller should report that failure explicitly rather than hiding it.
    fn before_write(&self, path: &Path, state: BeforeWrite<'_>) -> Result<(), String>;

    /// Record `path`'s post-write bytes and mode immediately after a write lands.
    fn after_write(&self, path: &Path, bytes: &[u8], mode: Option<u32>) -> Result<(), String>;

    /// Record that a tool may have modified files outside `before_write`/`after_write`.
    fn note_untracked(&self, tool: &str) -> Result<(), String>;
}
