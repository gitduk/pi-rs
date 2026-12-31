//! User-approved trust fingerprints for project settings and tool scripts.
//!
//! Trust records live in `$PI_HOME/trusted.toml` as canonical project root ->
//! SHA-256 hex digest of the project's reaching settings, `.pi/tools/` tree
//! (following symlinks with cycle detection), and sibling `.pi/.env`.
//! A corrupt or unreadable trust store or tool tree fails closed.

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

const FILE: &str = "trusted.toml";
const LOCK_FILE: &str = "trusted.toml.lock";
const VERSION: &[u8] = b"pi-trust-v1\0";

#[derive(Debug, Default, Serialize, Deserialize)]
struct TrustFile {
    #[serde(default)]
    projects: BTreeMap<String, String>,
}

/// Status of a workspace's project-level reaching configuration and tools.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Status {
    pub root: PathBuf,
    pub has_reaching: bool,
    pub trusted: bool,
    pub digest: String,
    pub error: Option<String>,
}

/// Path to `$PI_HOME/trusted.toml`.
pub fn path() -> Option<PathBuf> {
    crate::dir().map(|root| root.join(FILE))
}

/// Canonical root used as the key in `trusted.toml`.
pub fn root_for(
    workspace: &Path,
    project_file: Option<&Path>,
    project_tools: Option<&Path>,
) -> PathBuf {
    let base = project_file
        .and_then(Path::parent)
        .and_then(Path::parent)
        .or_else(|| project_tools.and_then(Path::parent).and_then(Path::parent))
        .unwrap_or(workspace);
    base.canonicalize().unwrap_or_else(|_| base.to_path_buf())
}

/// The project's `.pi/tools` directory when it is distinct from `$PI_HOME/tools`.
pub fn project_tools_dir(workspace: &Path) -> Option<PathBuf> {
    let dir = crate::config::project_dir(workspace, "tools")?;
    let home_tools = crate::dir().map(|root| root.join("tools"));
    if home_tools
        .as_deref()
        .is_some_and(|home| same_dir(&dir, home))
    {
        return None;
    }
    Some(dir)
}

fn same_dir(a: &Path, b: &Path) -> bool {
    a.canonicalize()
        .ok()
        .is_some_and(|a| b.canonicalize().ok() == Some(a))
}

/// Whether `dir` exists and contains at least one entry, or its sibling `.env` exists.
pub fn tools_or_env_present(dir: &Path) -> bool {
    std::fs::read_dir(dir)
        .ok()
        .and_then(|mut it| it.next())
        .is_some()
        || crate::envfile::path(dir).is_file()
}

/// Whether `dir` exists and contains at least one entry.
pub fn dir_has_entries(dir: &Path) -> bool {
    std::fs::read_dir(dir)
        .ok()
        .and_then(|mut it| it.next())
        .is_some()
}

/// Compute the trust status for `workspace` against the on-disk trust store.
pub fn check(
    workspace: &Path,
    project_file: Option<&Path>,
    project_tree: Option<&toml::Value>,
    project_tools: Option<&Path>,
) -> Status {
    let root = root_for(workspace, project_file, project_tools);
    let tools_present = project_tools.is_some_and(tools_or_env_present);
    let has_reaching =
        tools_present || project_tree.is_some_and(|tree| !crate::config::reaching(tree).is_empty());
    let tools_for_digest = project_tools.filter(|_| tools_present);
    let (digest, error) = match try_digest(project_tree, tools_for_digest) {
        Ok(digest) => (digest, None),
        Err(why) => (String::new(), Some(format!("{why:#}"))),
    };
    let (trusted, error) = if let Some(err) = error {
        (false, Some(err))
    } else if !has_reaching {
        (true, None)
    } else {
        match read_file() {
            Ok(file) => {
                let matched = file
                    .projects
                    .get(&key(&root))
                    .is_some_and(|saved| saved == &digest);
                (matched, None)
            }
            Err(why) => {
                tracing::warn!(target: "pi::trust", error = %why, "trust store unreadable; failing closed");
                (false, Some(format!("{why:#}")))
            }
        }
    };
    Status {
        root,
        has_reaching,
        trusted,
        digest,
        error,
    }
}

/// Fingerprint the raw reaching settings, `.pi/tools/` tree, and sibling `.pi/.env`.
/// Returns an error if any tool entry or symlink target cannot be read.
pub fn try_digest(
    project_tree: Option<&toml::Value>,
    project_tools: Option<&Path>,
) -> Result<String> {
    let mut hasher = Sha256::new();
    hasher.update(VERSION);
    if let Some(tree) = project_tree {
        hash_reaching_settings(&mut hasher, tree);
    }
    hasher.update(b"\0env\0");
    if let Some(dir) = project_tools {
        let env_path = crate::envfile::path(dir);
        match std::fs::symlink_metadata(&env_path) {
            Ok(_) => hash_file(&mut hasher, &env_path)?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => hasher.update(b"absent"),
            Err(e) => return Err(e).with_context(|| format!("cannot stat {}", env_path.display())),
        }
    }
    hasher.update(b"\0tools\0");
    if let Some(dir) = project_tools
        && dir.exists()
    {
        let mut visited = HashSet::new();
        hash_dir(&mut hasher, dir, dir, &mut visited)?;
    }
    Ok(format!("{:x}", hasher.finalize()))
}

/// Fingerprint helper returning the digest string (empty only when unreadable).
pub fn digest(project_tree: Option<&toml::Value>, project_tools: Option<&Path>) -> String {
    try_digest(project_tree, project_tools).unwrap_or_default()
}

/// Record approval for `root` at `digest` under an exclusive file lock.
pub fn allow(root: &Path, digest: &str) -> Result<()> {
    anyhow::ensure!(!digest.is_empty(), "refusing to trust an empty digest");
    with_lock(|| {
        let file_path = path().context("cannot determine pi home directory for trusted.toml")?;
        let mut file = read_file()?;
        file.projects.insert(key(root), digest.to_string());
        write_file(&file_path, &file)
    })
}

/// Remove any saved approval for `root` under an exclusive file lock.
pub fn revoke(root: &Path) -> Result<bool> {
    with_lock(|| {
        let file_path = path().context("cannot determine pi home directory for trusted.toml")?;
        let mut file = read_file()?;
        let removed = file.projects.remove(&key(root)).is_some();
        if removed {
            write_file(&file_path, &file)?;
        }
        Ok(removed)
    })
}

fn with_lock<T>(act: impl FnOnce() -> Result<T>) -> Result<T> {
    let dir = crate::dir().context("cannot determine pi home directory for trusted.toml")?;
    std::fs::create_dir_all(&dir).with_context(|| format!("cannot create {}", dir.display()))?;
    let lock_path = dir.join(LOCK_FILE);
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&lock_path)
        .with_context(|| format!("cannot open {}", lock_path.display()))?;
    file.lock()
        .with_context(|| format!("cannot lock {}", lock_path.display()))?;
    act()
}

fn key(root: &Path) -> String {
    root.canonicalize()
        .unwrap_or_else(|_| root.to_path_buf())
        .to_string_lossy()
        .into_owned()
}

fn read_file() -> Result<TrustFile> {
    let Some(file_path) = path() else {
        return Ok(TrustFile::default());
    };
    let text = match std::fs::read_to_string(&file_path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(TrustFile::default()),
        Err(e) => {
            return Err(e).with_context(|| format!("cannot read {}", file_path.display()));
        }
    };
    toml::from_str(&text).with_context(|| format!("cannot parse {}", file_path.display()))
}

fn write_file(file_path: &Path, file: &TrustFile) -> Result<()> {
    if let Some(parent) = file_path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("cannot create {}", parent.display()))?;
    }
    let body = toml::to_string_pretty(file).context("cannot encode trust store")?;
    tool::state::write_private(file_path, body.as_bytes())
        .with_context(|| format!("cannot write {}", file_path.display()))
}

fn hash_reaching_settings(hasher: &mut Sha256, tree: &toml::Value) {
    let Some(table) = tree.as_table() else {
        return;
    };
    for key in crate::config::REACHING {
        if let Some(value) = table.get(*key) {
            hash_bytes(hasher, key.as_bytes());
            hash_toml(hasher, value);
        }
    }
    if let Some(providers) = table.get("provider") {
        hash_bytes(hasher, b"provider");
        hash_toml(hasher, providers);
    }
}

fn hash_toml(hasher: &mut Sha256, value: &toml::Value) {
    match value {
        toml::Value::String(s) => {
            hasher.update(b"s");
            hash_bytes(hasher, s.as_bytes());
        }
        toml::Value::Integer(n) => {
            hasher.update(b"i");
            hasher.update(n.to_le_bytes());
        }
        toml::Value::Float(f) => {
            hasher.update(b"f");
            hasher.update(f.to_bits().to_le_bytes());
        }
        toml::Value::Boolean(b) => {
            hasher.update(if *b { b"1" } else { b"0" });
        }
        toml::Value::Datetime(d) => {
            hasher.update(b"d");
            hash_bytes(hasher, d.to_string().as_bytes());
        }
        toml::Value::Array(items) => {
            hasher.update(b"a");
            hasher.update((items.len() as u64).to_le_bytes());
            for item in items {
                hash_toml(hasher, item);
            }
        }
        toml::Value::Table(map) => {
            hasher.update(b"t");
            let sorted: BTreeMap<&String, &toml::Value> = map.iter().collect();
            hasher.update((sorted.len() as u64).to_le_bytes());
            for (k, v) in sorted {
                hash_bytes(hasher, k.as_bytes());
                hash_toml(hasher, v);
            }
        }
    }
}

fn hash_dir(
    hasher: &mut Sha256,
    root: &Path,
    dir: &Path,
    visited: &mut HashSet<PathBuf>,
) -> Result<()> {
    let real_dir = dir
        .canonicalize()
        .with_context(|| format!("cannot resolve {}", dir.display()))?;
    if !visited.insert(real_dir.clone()) {
        anyhow::bail!("symlink cycle in tool directory {}", dir.display());
    }
    let read = std::fs::read_dir(dir).with_context(|| format!("cannot read {}", dir.display()))?;
    let mut entries = Vec::new();
    for entry in read {
        entries.push(
            entry
                .with_context(|| format!("cannot read entry in {}", dir.display()))?
                .path(),
        );
    }
    entries.sort();
    for entry in entries {
        let rel = entry.strip_prefix(root).unwrap_or(&entry);
        hash_bytes(hasher, rel.to_string_lossy().as_bytes());
        let link_meta = std::fs::symlink_metadata(&entry)
            .with_context(|| format!("cannot stat {}", entry.display()))?;
        if link_meta.file_type().is_symlink() {
            hasher.update(b"l");
            let target = std::fs::read_link(&entry)
                .with_context(|| format!("cannot read link {}", entry.display()))?;
            hash_bytes(hasher, target.to_string_lossy().as_bytes());
        }
        // Follow symlinks so post-approval edits to linked scripts invalidate the digest.
        let meta = std::fs::metadata(&entry)
            .with_context(|| format!("cannot access {}", entry.display()))?;
        if meta.is_dir() {
            hasher.update(b"d");
            hash_dir(hasher, root, &entry, visited)?;
        } else if meta.is_file() {
            hash_file(hasher, &entry)?;
        } else {
            anyhow::bail!(
                "unsupported special file in tool directory: {}",
                entry.display()
            );
        }
    }
    visited.remove(&real_dir);
    Ok(())
}

fn hash_file(hasher: &mut Sha256, path: &Path) -> Result<()> {
    let meta =
        std::fs::metadata(path).with_context(|| format!("cannot stat {}", path.display()))?;
    anyhow::ensure!(meta.is_file(), "not a regular file: {}", path.display());
    hasher.update(b"f");
    hasher.update(meta.len().to_le_bytes());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        hasher.update(meta.permissions().mode().to_le_bytes());
    }
    let mut file =
        std::fs::File::open(path).with_context(|| format!("cannot open {}", path.display()))?;
    let mut buf = [0u8; 8192];
    loop {
        let n = std::io::Read::read(&mut file, &mut buf)
            .with_context(|| format!("cannot read {}", path.display()))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(())
}

fn hash_bytes(hasher: &mut Sha256, bytes: &[u8]) {
    hasher.update((bytes.len() as u64).to_le_bytes());
    hasher.update(bytes);
}
