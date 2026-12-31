//! The disk, and the names the config speaks.
//!
//! Two things live here: the files a run reads/writes (`session`, `archive`,
//! `diagnostics`, `config`, `settings`, `memory`, `state`) and the config vocabulary (`theme`, `statusline`,
//! `keys`, `status`, `icons`, `args`, `text`, `listing`) — the latter is here,
//! not in `ui`, because it's what a setting is *called*, not drawn.

use std::path::PathBuf;

pub mod args;
pub mod config;
pub mod diagnostics;
pub mod envfile;
pub mod icons;
pub mod keys;
pub mod listing;
pub mod mask;
pub mod memory;
pub mod model_cache;
pub mod provider;
pub mod session;
pub mod settings;
pub mod state;
pub mod status;
pub mod statusline;
pub mod text;
pub mod theme;
pub mod trust;

/// How pi names itself to whatever it talks to over HTTP: a proxy's log reads
/// this, so it is one value rather than a `name/version` written per client.
pub const USER_AGENT: &str = concat!("pi/", env!("CARGO_PKG_VERSION"));

/// The pi root: `$PI_HOME` when set, else `~/.pi`.
pub fn dir() -> Option<PathBuf> {
    std::env::var_os("PI_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".pi")))
}

/// Whether `path` was last written more than `keep` ago. Unreadable reads as
/// recent: nothing is deleted on a guess.
pub fn older_than(path: &std::path::Path, keep: std::time::Duration) -> bool {
    path.metadata()
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.elapsed().ok())
        .is_some_and(|age| age > keep)
}

/// Where pasted images are saved.
pub fn images_dir() -> Option<PathBuf> {
    dir().map(|d| d.join("images"))
}

/// Deletes the pasted images not pasted again for `keep`.
pub fn forget_images(keep: std::time::Duration) {
    let Some(images) = images_dir() else {
        return;
    };
    let Ok(files) = std::fs::read_dir(images) else {
        return;
    };
    for file in files.flatten() {
        if older_than(&file.path(), keep) {
            let _ = std::fs::remove_file(file.path());
        }
    }
}

/// Forget the spills and views of sessions older than `keep`: both sit under
/// a session's own name in the spill root, and neither outlives the transcript
/// that named them.
pub fn forget_spills(keep: std::time::Duration) {
    let Ok(dirs) = std::fs::read_dir(spill_root()) else {
        return;
    };
    for dir in dirs.flatten() {
        if older_than(&dir.path(), keep) {
            let _ = std::fs::remove_dir_all(dir.path());
        }
    }
}

/// Where every session's spills go, a subagent's beside its caller's so a
/// locator either prints resolves from the other. Without a pi root the
/// process temp directory stands in.
pub fn spill_root() -> PathBuf {
    dir()
        .unwrap_or_else(|| std::env::temp_dir().join("pi-spill"))
        .join("spill")
}

/// Directory storing per-server OAuth credentials for remote HTTP MCP servers.
pub fn mcp_oauth_dir() -> Option<PathBuf> {
    dir().map(|d| d.join("mcp-oauth"))
}
