//! Per-session copy-on-write file checkpoints stored beside `session.jsonl`.
//!
//! Blobs are content-addressed under `checkpoints/blobs/` (0600) and turn
//! records live in an append-only `checkpoints/turns.jsonl`, keeping the
//! session transcript archive format unchanged.

use std::collections::{BTreeMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

const DIR: &str = "checkpoints";
const BLOBS: &str = "blobs";
const LOG: &str = "turns.jsonl";
const REDO: &str = "redo.json";
const LOCK: &str = ".lock";

/// Largest single file snapshotted into the checkpoint blob store.
pub const MAX_FILE_BYTES: u64 = tool::limit::MAX_BYTES;
/// Soft cap on total blob bytes retained per session before oldest turns evict.
pub const MAX_SESSION_BYTES: u64 = 256 * 1024 * 1024;

/// A checkpointed path, relative to the workspace when inside it so moving a
/// session to another checkout continues to resolve cleanly.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TargetPath {
    Workspace { rel: PathBuf },
    Absolute { path: PathBuf },
}

impl TargetPath {
    fn from_disk(path: &Path, root: &Path) -> Result<Self, String> {
        if path.to_str().is_none() {
            return Err(format!(
                "non-UTF-8 path cannot be checkpointed: {}",
                path.display()
            ));
        }
        if let Ok(rel) = path.strip_prefix(root)
            && !rel.as_os_str().is_empty()
            && !rel.is_absolute()
            && rel.components().all(|c| !matches!(c, Component::ParentDir))
        {
            return Ok(Self::Workspace {
                rel: rel.to_path_buf(),
            });
        }
        if !path.is_absolute() {
            return Err(format!(
                "relative path outside workspace: {}",
                path.display()
            ));
        }
        Ok(Self::Absolute {
            path: path.to_path_buf(),
        })
    }

    pub fn display(&self) -> String {
        match self {
            Self::Workspace { rel } => rel.display().to_string(),
            Self::Absolute { path } => path.display().to_string(),
        }
    }

    pub fn resolve(&self, root: &Path) -> Result<PathBuf, String> {
        match self {
            Self::Workspace { rel } => {
                if rel.is_absolute()
                    || rel.as_os_str().is_empty()
                    || rel.components().any(|c| matches!(c, Component::ParentDir))
                {
                    return Err(format!("invalid checkpoint path: {}", rel.display()));
                }
                Ok(root.join(rel))
            }
            Self::Absolute { path } => {
                if !path.is_absolute() {
                    return Err(format!(
                        "invalid absolute checkpoint path: {}",
                        path.display()
                    ));
                }
                Ok(path.clone())
            }
        }
    }
}

/// Content state of a file at capture or restore time.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum Snapshot {
    Absent,
    File {
        blob: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mode: Option<u32>,
    },
}

/// One append-only event in `checkpoints/turns.jsonl`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Record {
    Before {
        anchor: u64,
        path: TargetPath,
        snapshot: Snapshot,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        created_dirs: Vec<TargetPath>,
    },
    After {
        anchor: u64,
        path: TargetPath,
        snapshot: Snapshot,
    },
    Untracked {
        anchor: u64,
        tool: String,
    },
    Skipped {
        anchor: u64,
        path: TargetPath,
        reason: String,
    },
    Evicted {
        anchor: u64,
    },
}

impl Record {
    fn anchor(&self) -> u64 {
        match self {
            Self::Before { anchor, .. }
            | Self::After { anchor, .. }
            | Self::Untracked { anchor, .. }
            | Self::Skipped { anchor, .. }
            | Self::Evicted { anchor } => *anchor,
        }
    }

    fn path(&self) -> Option<&TargetPath> {
        match self {
            Self::Before { path, .. } | Self::After { path, .. } | Self::Skipped { path, .. } => {
                Some(path)
            }
            Self::Untracked { .. } | Self::Evicted { .. } => None,
        }
    }

    fn matches(&self, cut: Cut) -> bool {
        let a = self.anchor();
        match cut {
            Cut::Before(id) => a >= id,
            Cut::After(id) => a > id,
        }
    }
}

/// Which checkpoint anchors a rewind undoes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cut {
    /// Undo `anchor >= id` (used when `id` itself is removed).
    Before(u64),
    /// Undo `anchor > id` (used when `id` itself is kept).
    After(u64),
}

/// Whether a planned restore can be applied automatically.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileStatus {
    Clean,
    NoChange,
    Conflict { reason: String },
    Unsafe { reason: String },
}

/// One file's planned rollback.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlannedFile {
    pub path: TargetPath,
    pub display: String,
    pub target: Snapshot,
    pub expected: Option<Snapshot>,
    pub created_dirs: Vec<TargetPath>,
    pub status: FileStatus,
    observed: Option<Snapshot>,
}

/// Dry-run plan produced before touching disk or transcript.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestorePlan {
    pub cut: Cut,
    pub files: Vec<PlannedFile>,
    pub untracked: Vec<String>,
    pub skipped: Vec<(String, String)>,
    pub evicted: bool,
}

impl RestorePlan {
    pub fn clean_count(&self) -> usize {
        self.files
            .iter()
            .filter(|f| matches!(f.status, FileStatus::Clean))
            .count()
    }

    pub fn conflict_count(&self) -> usize {
        self.files
            .iter()
            .filter(|f| matches!(f.status, FileStatus::Conflict { .. }))
            .count()
    }

    pub fn unsafe_count(&self) -> usize {
        self.files
            .iter()
            .filter(|f| matches!(f.status, FileStatus::Unsafe { .. }))
            .count()
    }

    pub fn actionable_count(&self) -> usize {
        self.clean_count() + self.conflict_count()
    }

    pub fn needs_prompt(&self) -> bool {
        self.files
            .iter()
            .any(|file| !matches!(file.status, FileStatus::NoChange))
            || !self.untracked.is_empty()
            || !self.skipped.is_empty()
            || self.evicted
    }

    /// Report any gaps in file coverage, both before and after a restore.
    pub fn append_warnings(&self, notes: &mut Vec<String>) {
        if !self.untracked.is_empty() {
            notes.push(format!(
                "{} also ran in those turns — check disk changes",
                self.untracked.join(", ")
            ));
        }
        if !self.skipped.is_empty() {
            notes.push(format!(
                "{} had no snapshot",
                llm::figures::count(self.skipped.len(), "file")
            ));
        }
        if self.evicted {
            notes.push("older checkpoint snapshots were evicted".into());
        }
    }
}

/// Policy for handling conflicting files during restore or redo.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RestorePolicy {
    SafeOnly,
    OverwriteConflicts,
}

/// Compact per-anchor summary shown next to rewind candidates.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TurnBadge {
    pub files: usize,
    pub untracked: Vec<String>,
    pub skipped: bool,
    pub evicted: bool,
}

impl TurnBadge {
    pub fn label(&self) -> Option<String> {
        let mut parts = Vec::new();
        if self.files > 0 {
            parts.push(llm::figures::count(self.files, "file"));
        }
        if !self.untracked.is_empty() {
            let shown = if self.untracked.len() <= 2 {
                self.untracked.join(", ")
            } else {
                format!("{}, …", self.untracked[..2].join(", "))
            };
            parts.push(format!("{shown} ran"));
        }
        if self.evicted {
            parts.push("snapshot evicted".into());
        } else if self.skipped {
            parts.push("partial snapshot".into());
        }
        (!parts.is_empty()).then(|| parts.join(" · "))
    }
}

/// One file recorded before rewind so redo can bring it back safely.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RedoFile {
    pub path: TargetPath,
    pub display: String,
    pub restore_to: Snapshot,
    pub expected_now: Snapshot,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub created_dirs: Vec<TargetPath>,
}

/// Saved state from the most recent rewind for one-step undo-of-rewind.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RedoState {
    pub files: Vec<RedoFile>,
    pub removed_records: Vec<Record>,
    pub files_rewound: bool,
    pub removed_entries: Vec<transcript::Entry>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub withdrawn_team: Vec<serde_json::Value>,
    pub prev_next_id: u64,
    pub prev_interrupted: Option<transcript::StopCause>,
    pub post_entries_len: usize,
    pub post_next_id: u64,
}

/// Outcome of applying a restore plan or a redo snapshot.
#[derive(Debug, Default)]
pub struct ApplyReport {
    pub restored: Vec<PathBuf>,
    pub removed: Vec<PathBuf>,
    pub skipped: Vec<(String, String)>,
    pub failed: Vec<(String, String)>,
    pub touched: Vec<PathBuf>,
    pub redo_files: Vec<RedoFile>,
    /// Checkpoint paths that failed to restore and must remain in `turns.jsonl`.
    pub kept_paths: HashSet<TargetPath>,
}

/// Per-session checkpoint store rooted at `<session_dir>/checkpoints`.
#[derive(Clone)]
pub struct Checkpoints {
    dir: PathBuf,
    workspace_root: PathBuf,
}

/// A `tool::Recorder` bound to one prompt entry (`anchor`).
#[derive(Clone)]
pub struct TurnRecorder {
    store: Checkpoints,
    anchor: u64,
}

impl tool::Recorder for TurnRecorder {
    fn reanchor(&self, anchor: u64) -> Option<std::sync::Arc<dyn tool::Recorder>> {
        Some(std::sync::Arc::new(self.store.bind(anchor)))
    }

    fn before_write(&self, path: &Path, state: tool::BeforeWrite<'_>) -> Result<(), String> {
        self.store.record_before(self.anchor, path, state)
    }

    fn after_write(&self, path: &Path, bytes: &[u8], mode: Option<u32>) -> Result<(), String> {
        self.store.record_after(self.anchor, path, bytes, mode)
    }

    fn note_untracked(&self, tool: &str) -> Result<(), String> {
        self.store.record_untracked(self.anchor, tool)
    }
}

#[derive(Clone, Copy)]
enum CaptureRedo {
    Save,
    Skip,
}

impl Checkpoints {
    pub fn new(session_dir: &Path, workspace_root: PathBuf) -> Self {
        Self {
            dir: session_dir.join(DIR),
            workspace_root,
        }
    }

    /// Return a recorder whose writes attach to `anchor`.
    pub fn bind(&self, anchor: u64) -> TurnRecorder {
        TurnRecorder {
            store: self.clone(),
            anchor,
        }
    }

    fn blobs_dir(&self) -> PathBuf {
        self.dir.join(BLOBS)
    }

    fn log_path(&self) -> PathBuf {
        self.dir.join(LOG)
    }

    fn redo_path(&self) -> PathBuf {
        self.dir.join(REDO)
    }

    fn lock_path(&self) -> PathBuf {
        self.dir.join(LOCK)
    }

    fn blob_path(&self, hash: &str) -> Result<PathBuf> {
        ensure!(
            hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit()),
            "invalid checkpoint blob hash: {hash}"
        );
        Ok(self.blobs_dir().join(&hash[..2]).join(hash))
    }

    fn ensure_dirs(&self) -> Result<()> {
        create_private_dir(&self.dir)?;
        create_private_dir(&self.blobs_dir())
    }

    fn with_lock<T>(&self, create: bool, f: impl FnOnce() -> Result<T>) -> Result<T> {
        if !create && !self.dir.exists() {
            return f();
        }
        self.ensure_dirs()?;
        let mut options = OpenOptions::new();
        options.create(true).read(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let lock_file = options
            .open(self.lock_path())
            .with_context(|| format!("open {}", self.lock_path().display()))?;
        lock_file
            .lock()
            .with_context(|| format!("lock {}", self.lock_path().display()))?;
        f()
    }

    fn write_blob_locked(&self, bytes: &[u8]) -> Result<String> {
        let hash = sha256_hex(bytes);
        let path = self.blob_path(&hash)?;
        if path.exists() {
            return Ok(hash);
        }
        let bucket = path.parent().expect("blob bucket");
        create_private_dir(bucket)?;
        tool::state::write_private(&path, bytes)
            .with_context(|| format!("write checkpoint blob {}", path.display()))?;
        Ok(hash)
    }

    fn append_locked(&self, record: &Record) -> Result<()> {
        let path = self.log_path();
        let existed = path.exists();
        let mut needs_separator = false;
        if existed {
            let (_, valid_end, unterminated) = self.load_records_with_offset()?;
            needs_separator = unterminated;
            let file_len = fs::metadata(&path)
                .with_context(|| format!("stat {}", path.display()))?
                .len();
            if valid_end < file_len {
                let file = OpenOptions::new()
                    .write(true)
                    .open(&path)
                    .with_context(|| format!("truncate {}", path.display()))?;
                file.set_len(valid_end)?;
                file.sync_all()?;
            }
        }
        let mut line = serde_json::to_string(record).context("serialize checkpoint record")?;
        line.push('\n');
        let mut options = OpenOptions::new();
        options.create(true).append(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options
            .open(&path)
            .with_context(|| format!("open {}", path.display()))?;
        if needs_separator {
            file.write_all(b"\n")?;
        }
        file.write_all(line.as_bytes())?;
        file.sync_all()?;
        if !existed {
            tool::state::sync_parent(&path)?;
        }
        Ok(())
    }

    fn record_before(
        &self,
        anchor: u64,
        path: &Path,
        state: tool::BeforeWrite<'_>,
    ) -> Result<(), String> {
        self.with_lock(true, || {
            let mut errs = Vec::new();
            if let Err(e) = self.clear_redo_locked() {
                errs.push(format!("{e:#}"));
            }
            let target = match TargetPath::from_disk(path, &self.workspace_root) {
                Ok(target) => target,
                Err(why) => {
                    let fallback = TargetPath::Absolute {
                        path: PathBuf::from(path.to_string_lossy().into_owned()),
                    };
                    if let Err(e) = self.append_locked(&Record::Skipped {
                        anchor,
                        path: fallback,
                        reason: why.clone(),
                    }) {
                        errs.push(format!("{e:#}"));
                    }
                    errs.push(why);
                    return Err(anyhow::anyhow!(errs.join("; ")));
                }
            };
            let skip = |target: TargetPath, reason: String| {
                (
                    Record::Skipped {
                        anchor,
                        path: target,
                        reason: reason.clone(),
                    },
                    Some(reason),
                )
            };
            let (record, err) = match state {
                tool::BeforeWrite::Absent { created_dirs } => {
                    let dirs: Vec<TargetPath> = created_dirs
                        .iter()
                        .filter_map(|d| TargetPath::from_disk(d, &self.workspace_root).ok())
                        .collect();
                    (
                        Record::Before {
                            anchor,
                            path: target,
                            snapshot: Snapshot::Absent,
                            created_dirs: dirs,
                        },
                        None,
                    )
                }
                tool::BeforeWrite::Bytes { bytes, mode } => {
                    if bytes.len() as u64 > MAX_FILE_BYTES {
                        skip(
                            target,
                            format!("file is {} bytes, over checkpoint limit", bytes.len()),
                        )
                    } else {
                        match self.write_blob_locked(bytes) {
                            Ok(blob) => (
                                Record::Before {
                                    anchor,
                                    path: target,
                                    snapshot: Snapshot::File { blob, mode },
                                    created_dirs: Vec::new(),
                                },
                                None,
                            ),
                            Err(e) => skip(target, format!("{e:#}")),
                        }
                    }
                }
                tool::BeforeWrite::TooLarge { len } => skip(
                    target,
                    format!("file is {len} bytes, over checkpoint limit"),
                ),
                tool::BeforeWrite::NotRegular => skip(target, "not a regular file".to_string()),
            };
            if let Err(e) = self.append_locked(&record) {
                errs.push(format!("{e:#}"));
            }
            if let Err(e) = self.enforce_quota_locked(anchor) {
                errs.push(format!("{e:#}"));
            }
            if let Some(why) = err {
                errs.push(why);
            }
            if errs.is_empty() {
                Ok(())
            } else {
                Err(anyhow::anyhow!(errs.join("; ")))
            }
        })
        .map_err(|e| format!("{e:#}"))
    }

    fn record_after(
        &self,
        anchor: u64,
        path: &Path,
        bytes: &[u8],
        mode: Option<u32>,
    ) -> Result<(), String> {
        self.with_lock(true, || {
            let target = match TargetPath::from_disk(path, &self.workspace_root) {
                Ok(target) => target,
                Err(why) => {
                    let fallback = TargetPath::Absolute {
                        path: PathBuf::from(path.to_string_lossy().into_owned()),
                    };
                    self.append_locked(&Record::Skipped {
                        anchor,
                        path: fallback,
                        reason: why.clone(),
                    })?;
                    anyhow::bail!("{why}");
                }
            };
            if bytes.len() as u64 > MAX_FILE_BYTES {
                let why = format!("file is {} bytes, over checkpoint limit", bytes.len());
                self.append_locked(&Record::Skipped {
                    anchor,
                    path: target,
                    reason: why.clone(),
                })?;
                anyhow::bail!("{why}");
            }
            let blob = self.write_blob_locked(bytes)?;
            self.append_locked(&Record::After {
                anchor,
                path: target,
                snapshot: Snapshot::File { blob, mode },
            })?;
            self.enforce_quota_locked(anchor)
        })
        .map_err(|e| {
            let why = format!("{e:#}");
            tracing::warn!(target: "pi::session", anchor, path = %path.display(), error = %why, "checkpoint after-write record failed");
            why
        })
    }

    /// Record a tool call that may mutate files outside `write`/`edit`.
    pub fn record_untracked(&self, anchor: u64, tool: &str) -> Result<(), String> {
        self.with_lock(true, || {
            let mut errs = Vec::new();
            if let Err(e) = self.clear_redo_locked() {
                errs.push(format!("{e:#}"));
            }
            if let Err(e) = self.append_locked(&Record::Untracked {
                anchor,
                tool: tool.to_string(),
            }) {
                errs.push(format!("{e:#}"));
            }
            if errs.is_empty() {
                Ok(())
            } else {
                Err(anyhow::anyhow!(errs.join("; ")))
            }
        })
        .map_err(|e| {
            let why = format!("{e:#}");
            tracing::warn!(target: "pi::session", anchor, tool, error = %why, "checkpoint untracked record failed");
            why
        })
    }

    fn load_records_with_offset(&self) -> Result<(Vec<Record>, u64, bool)> {
        let path = self.log_path();
        let file = match File::open(&path) {
            Ok(file) => file,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Ok((Vec::new(), 0, false));
            }
            Err(e) => return Err(e).with_context(|| format!("read {}", path.display())),
        };
        let mut out = Vec::new();
        let mut reader = BufReader::new(file);
        let mut buf = Vec::new();
        let mut valid_end = 0u64;
        let mut unterminated = false;
        loop {
            buf.clear();
            let read = reader
                .read_until(b'\n', &mut buf)
                .with_context(|| format!("read {}", path.display()))?;
            if read == 0 {
                break;
            }
            let ends_with_newline = buf.last() == Some(&b'\n');
            if buf.iter().all(u8::is_ascii_whitespace) {
                if ends_with_newline {
                    valid_end = valid_end.saturating_add(read as u64);
                }
                continue;
            }
            match serde_json::from_slice::<Record>(&buf) {
                Ok(record) => {
                    unterminated = !ends_with_newline;
                    out.push(record);
                    valid_end = valid_end.saturating_add(read as u64);
                }
                Err(error) => {
                    if !ends_with_newline && error.is_eof() {
                        tracing::warn!(target: "pi::session", path = %path.display(), %error, "ignoring incomplete checkpoint tail line");
                        break;
                    }
                    return Err(error)
                        .with_context(|| format!("corrupt checkpoint log {}", path.display()));
                }
            }
        }
        Ok((out, valid_end, unterminated))
    }

    fn load_records_locked(&self) -> Result<Vec<Record>> {
        self.load_records_with_offset().map(|(records, ..)| records)
    }

    fn write_records_locked(&self, records: &[Record]) -> Result<()> {
        if records.is_empty() {
            match fs::remove_file(self.log_path()) {
                Ok(()) => return Ok(tool::state::sync_parent(&self.log_path())?),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
                Err(e) => return Err(e.into()),
            }
        }
        self.ensure_dirs()?;
        let mut buf = String::new();
        for record in records {
            buf.push_str(&serde_json::to_string(record).context("serialize checkpoint record")?);
            buf.push('\n');
        }
        tool::state::write_private(&self.log_path(), buf.as_bytes())
            .with_context(|| format!("write {}", self.log_path().display()))
    }

    /// Cumulative badge for each requested anchor assuming `Cut::Before(anchor)`.
    pub fn badges_for(&self, anchors: &[u64]) -> Result<BTreeMap<u64, TurnBadge>> {
        if anchors.is_empty() {
            return Ok(BTreeMap::new());
        }
        self.with_lock(false, || {
            let records = self.load_records_locked()?;
            if records.is_empty() {
                return Ok(BTreeMap::new());
            }
            let mut sorted_anchors = anchors.to_vec();
            sorted_anchors.sort_unstable_by_key(|&a| std::cmp::Reverse(a));
            sorted_anchors.dedup();
            let mut sorted_records: Vec<&Record> = records.iter().collect();
            sorted_records.sort_unstable_by_key(|r| std::cmp::Reverse(r.anchor()));

            let mut out = BTreeMap::new();
            let mut files = HashSet::new();
            let mut untracked = Vec::new();
            let mut skipped = false;
            let mut evicted = false;
            let mut ri = 0;
            for anchor in sorted_anchors {
                while let Some(record) = sorted_records.get(ri)
                    && record.anchor() >= anchor
                {
                    match record {
                        Record::Before { path, .. } => {
                            files.insert(path);
                        }
                        Record::After { .. } => {}
                        Record::Untracked { tool, .. } => {
                            if !untracked.contains(tool) {
                                untracked.push(tool.clone());
                            }
                        }
                        Record::Skipped { .. } => skipped = true,
                        Record::Evicted { .. } => evicted = true,
                    }
                    ri += 1;
                }
                let badge = TurnBadge {
                    files: files.len(),
                    untracked: untracked.clone(),
                    skipped,
                    evicted,
                };
                if badge != TurnBadge::default() {
                    out.insert(anchor, badge);
                }
            }
            Ok(out)
        })
    }

    /// Compute a dry-run restore plan for `cut` without modifying disk.
    pub fn plan(&self, cut: Cut, root: &Path, fenced: bool) -> Result<RestorePlan> {
        self.with_lock(false, || {
            let records = self.load_records_locked()?;
            let mut merged: BTreeMap<TargetPath, MergedFile> = BTreeMap::new();
            let mut untracked = Vec::new();
            let mut skipped = Vec::new();
            let mut evicted = false;

            for record in records.into_iter().filter(|r| r.matches(cut)) {
                match record {
                    Record::Before {
                        path,
                        snapshot,
                        created_dirs,
                        ..
                    } => {
                        merged.entry(path).or_insert_with(|| MergedFile {
                            target: snapshot,
                            expected: None,
                            created_dirs,
                        });
                    }
                    Record::After { path, snapshot, .. } => {
                        if let Some(entry) = merged.get_mut(&path) {
                            entry.expected = Some(snapshot);
                        }
                    }
                    Record::Untracked { tool, .. } => {
                        if !untracked.contains(&tool) {
                            untracked.push(tool);
                        }
                    }
                    Record::Skipped { path, reason, .. } => {
                        skipped.push((path.display(), reason));
                    }
                    Record::Evicted { .. } => evicted = true,
                }
            }

            let mut files = Vec::with_capacity(merged.len());
            for (path, entry) in merged {
                let display = path.display();
                let (status, observed) = inspect_status(
                    &path,
                    &entry.target,
                    entry.expected.as_ref(),
                    root,
                    fenced,
                    CaptureRedo::Save,
                );
                files.push(PlannedFile {
                    path,
                    display,
                    target: entry.target,
                    expected: entry.expected,
                    created_dirs: entry.created_dirs,
                    status,
                    observed,
                });
            }

            Ok(RestorePlan {
                cut,
                files,
                untracked,
                skipped,
                evicted,
            })
        })
    }

    /// Apply a planned restore, capturing `redo_files` for every file modified.
    pub fn apply(
        &self,
        plan: &RestorePlan,
        policy: RestorePolicy,
        root: &Path,
        fenced: bool,
    ) -> Result<ApplyReport> {
        self.with_lock(false, || {
            let mut report = ApplyReport::default();
            let target_ctx = ApplyEnv {
                policy,
                root,
                fenced,
                capture: CaptureRedo::Save,
            };
            for file in &plan.files {
                let item = RestoreItem {
                    path: &file.path,
                    display: &file.display,
                    target: &file.target,
                    observed: file.observed.as_ref(),
                    created_dirs: &file.created_dirs,
                };
                if let Some(redo) = self.apply_item(item, &file.status, target_ctx, &mut report) {
                    report.redo_files.push(redo);
                }
            }
            Ok(report)
        })
    }

    fn apply_item(
        &self,
        item: RestoreItem<'_>,
        status: &FileStatus,
        env: ApplyEnv<'_>,
        report: &mut ApplyReport,
    ) -> Option<RedoFile> {
        match (status, env.policy) {
            (FileStatus::NoChange, _) => return None,
            (FileStatus::Clean, _)
            | (FileStatus::Conflict { .. }, RestorePolicy::OverwriteConflicts) => {}
            (FileStatus::Conflict { reason }, RestorePolicy::SafeOnly)
            | (FileStatus::Unsafe { reason }, _) => {
                report
                    .skipped
                    .push((item.display.to_string(), reason.clone()));
                report.kept_paths.insert(item.path.clone());
                return None;
            }
        }
        match self.apply_one_locked(item, env.root, env.fenced, env.capture) {
            Ok(Some((disk, redo))) => {
                match item.target {
                    Snapshot::Absent => report.removed.push(disk.clone()),
                    Snapshot::File { .. } => report.restored.push(disk.clone()),
                }
                report.touched.push(disk);
                redo
            }
            Ok(None) => None,
            Err(why) => {
                report.failed.push((item.display.to_string(), why));
                report.kept_paths.insert(item.path.clone());
                None
            }
        }
    }

    fn apply_one_locked(
        &self,
        item: RestoreItem<'_>,
        root: &Path,
        fenced: bool,
        capture: CaptureRedo,
    ) -> Result<Option<(PathBuf, Option<RedoFile>)>, String> {
        let disk = item.path.resolve(root)?;
        ensure_safe_target(item.path, &disk, root, fenced)?;
        let before_disk = read_disk_snapshot(&disk, capture)?;
        if &before_disk == item.target {
            return Ok(None);
        }
        let recheck = || -> Result<(), String> {
            ensure_safe_target(item.path, &disk, root, fenced)?;
            if let Some(seen) = item.observed
                && read_disk_snapshot(&disk, capture)? != *seen
            {
                return Err("file changed since inspection — restore skipped".into());
            }
            Ok(())
        };
        let redo_file = match capture {
            CaptureRedo::Skip => None,
            CaptureRedo::Save => {
                let restore_to = match before_disk {
                    DiskSnapshot::Absent => Snapshot::Absent,
                    DiskSnapshot::File { bytes, mode } => {
                        if bytes.len() as u64 > MAX_FILE_BYTES {
                            return Err(format!(
                                "current file is {} bytes, over redo snapshot limit",
                                bytes.len()
                            ));
                        }
                        self.ensure_dirs().map_err(|e| format!("{e:#}"))?;
                        let blob = self
                            .write_blob_locked(&bytes)
                            .map_err(|e| format!("{e:#}"))?;
                        Snapshot::File { blob, mode }
                    }
                    DiskSnapshot::TooLarge { len } => {
                        return Err(format!(
                            "current file is {len} bytes, over redo snapshot limit"
                        ));
                    }
                };
                if item.observed != Some(&restore_to) {
                    return Err("file changed since inspection — restore skipped".into());
                }
                Some(RedoFile {
                    path: item.path.clone(),
                    display: item.display.to_string(),
                    restore_to,
                    expected_now: item.target.clone(),
                    created_dirs: item.created_dirs.to_vec(),
                })
            }
        };
        match item.target {
            Snapshot::Absent => {
                recheck()?;
                fs::remove_file(&disk).map_err(|e| format!("remove failed: {e}"))?;
                let _ = tool::state::sync_parent(&disk);
                // Remove empty directories created by this turn, deepest first,
                // only when verified as strict ancestors of `item.path`.
                for dir in item.created_dirs.iter().rev() {
                    if let Ok(resolved) = dir.resolve(root)
                        && is_strict_ancestor(&resolved, &disk)
                        && ensure_safe_target(dir, &resolved, root, fenced).is_ok()
                    {
                        let _ = fs::remove_dir(&resolved);
                    }
                }
            }
            Snapshot::File { blob, mode } => {
                let blob_path = self.blob_path(blob).map_err(|e| format!("{e:#}"))?;
                let bytes =
                    fs::read(&blob_path).map_err(|e| format!("read snapshot blob failed: {e}"))?;
                if let Some(parent) = disk.parent() {
                    create_dirs_checked(item.path, parent, root, fenced)?;
                }
                write_restored(&disk, &bytes, *mode, recheck)?;
            }
        }
        Ok(Some((disk, redo_file)))
    }

    /// Remove active records matching `cut` (except paths listed in `keep_paths`)
    /// and return the removed records so redo can put them back.
    pub fn take_cut(&self, cut: Cut, keep_paths: &HashSet<TargetPath>) -> Result<Vec<Record>> {
        self.with_lock(false, || {
            let mut records = self.load_records_locked()?;
            if records.is_empty() {
                return Ok(Vec::new());
            }
            let removed = records
                .extract_if(.., |record| {
                    record.matches(cut) && !record.path().is_some_and(|p| keep_paths.contains(p))
                })
                .collect();
            self.write_records_locked(&records)?;
            Ok(removed)
        })
    }

    pub fn restore_records(&self, restored: Vec<Record>) -> Result<()> {
        if restored.is_empty() {
            return Ok(());
        }
        self.with_lock(true, || {
            let mut current = self.load_records_locked()?;
            // A previous redo may have committed the log before another save failed.
            let paths: HashSet<_> = restored.iter().map(|r| (r.anchor(), r.path())).collect();
            current.retain(|r| !paths.contains(&(r.anchor(), r.path())));
            current.extend(restored);
            // Stable sort preserves intra-anchor order (Before before After).
            current.sort_by_key(Record::anchor);
            self.write_records_locked(&current)
        })
    }

    pub fn save_redo(&self, redo: &RedoState) -> Result<()> {
        self.with_lock(true, || {
            let bytes = serde_json::to_vec(redo).context("serialize redo state")?;
            tool::state::write_private(&self.redo_path(), &bytes)
                .with_context(|| format!("write {}", self.redo_path().display()))
        })
    }

    fn load_redo_locked(&self) -> Result<Option<RedoState>> {
        let path = self.redo_path();
        let bytes = match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e).with_context(|| format!("read {}", path.display())),
        };
        let state = serde_json::from_slice(&bytes)
            .with_context(|| format!("invalid redo state {}", path.display()))?;
        Ok(Some(state))
    }

    pub fn load_redo(&self) -> Result<Option<RedoState>> {
        self.with_lock(false, || self.load_redo_locked())
    }

    fn clear_redo_locked(&self) -> Result<()> {
        let path = self.redo_path();
        match fs::remove_file(&path) {
            Ok(()) => {
                tool::state::sync_parent(&path)
                    .with_context(|| format!("sync {}", path.display()))?;
                self.prune_unreferenced_locked()
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e).with_context(|| format!("remove {}", path.display())),
        }
    }

    pub fn clear_redo(&self) -> Result<()> {
        self.with_lock(false, || self.clear_redo_locked())
    }

    /// Re-apply files captured in a `RedoState`.
    pub fn restore_redo(
        &self,
        redo: &RedoState,
        policy: RestorePolicy,
        root: &Path,
        fenced: bool,
    ) -> Result<ApplyReport> {
        self.with_lock(false, || {
            let mut report = ApplyReport::default();
            let target_ctx = ApplyEnv {
                policy,
                root,
                fenced,
                capture: CaptureRedo::Skip,
            };
            for file in &redo.files {
                let (status, observed) = inspect_status(
                    &file.path,
                    &file.restore_to,
                    Some(&file.expected_now),
                    root,
                    fenced,
                    CaptureRedo::Skip,
                );
                let item = RestoreItem {
                    path: &file.path,
                    display: &file.display,
                    target: &file.restore_to,
                    observed: observed.as_ref(),
                    created_dirs: &file.created_dirs,
                };
                self.apply_item(item, &status, target_ctx, &mut report);
            }
            Ok(report)
        })
    }

    fn enforce_quota_locked(&self, keep_anchor: u64) -> Result<()> {
        if self.blob_bytes_locked()? <= MAX_SESSION_BYTES {
            return Ok(());
        }
        // Reclaim dead redo/orphan blobs before evicting healthy turn snapshots.
        self.prune_unreferenced_locked()?;
        if self.blob_bytes_locked()? <= MAX_SESSION_BYTES {
            return Ok(());
        }
        let records = self.load_records_locked()?;
        let mut anchors: Vec<u64> = records
            .iter()
            .filter(|r| !matches!(r, Record::Evicted { .. }) && r.anchor() != keep_anchor)
            .map(Record::anchor)
            .collect();
        anchors.sort_unstable();
        anchors.dedup();
        if anchors.is_empty() {
            return Ok(());
        }
        let mut current = records;
        for anchor in anchors {
            current.retain(|r| r.anchor() != anchor);
            current.push(Record::Evicted { anchor });
            self.write_records_locked(&current)?;
            self.prune_unreferenced_locked()?;
            if self.blob_bytes_locked()? <= MAX_SESSION_BYTES {
                break;
            }
        }
        Ok(())
    }

    fn blob_bytes_locked(&self) -> Result<u64> {
        let blobs = self.blobs_dir();
        if !blobs.exists() {
            return Ok(0);
        }
        let mut total = 0u64;
        for bucket in fs::read_dir(&blobs).with_context(|| format!("read {}", blobs.display()))? {
            let bucket = bucket.with_context(|| format!("read {}", blobs.display()))?;
            let bucket_path = bucket.path();
            if !bucket_path.is_dir() {
                continue;
            }
            for file in fs::read_dir(&bucket_path)
                .with_context(|| format!("read {}", bucket_path.display()))?
            {
                let file = file.with_context(|| format!("read {}", bucket_path.display()))?;
                let name = file.file_name();
                if is_temp_file(&name) {
                    continue;
                }
                let meta = file
                    .metadata()
                    .with_context(|| format!("stat {}", file.path().display()))?;
                total = total.saturating_add(meta.len());
            }
        }
        Ok(total)
    }

    fn prune_unreferenced_locked(&self) -> Result<()> {
        let mut live = HashSet::new();
        collect_record_blobs(self.load_records_locked()?, &mut live);
        if let Some(redo) = self.load_redo_locked()? {
            for file in redo.files {
                if let Snapshot::File { blob, .. } = file.restore_to {
                    live.insert(blob);
                }
                if let Snapshot::File { blob, .. } = file.expected_now {
                    live.insert(blob);
                }
            }
            collect_record_blobs(redo.removed_records, &mut live);
        }
        let blobs = self.blobs_dir();
        if !blobs.exists() {
            return Ok(());
        }
        for bucket in fs::read_dir(&blobs).with_context(|| format!("read {}", blobs.display()))? {
            let bucket = bucket.with_context(|| format!("read {}", blobs.display()))?;
            let bucket_path = bucket.path();
            if !bucket_path.is_dir() {
                continue;
            }
            let mut remaining = 0usize;
            for file in fs::read_dir(&bucket_path)
                .with_context(|| format!("read {}", bucket_path.display()))?
            {
                let file = file.with_context(|| format!("read {}", bucket_path.display()))?;
                let name = file.file_name();
                if is_temp_file(&name) {
                    remaining += 1;
                    continue;
                }
                let name = name.to_string_lossy();
                if live.contains(name.as_ref()) {
                    remaining += 1;
                } else {
                    fs::remove_file(file.path())
                        .with_context(|| format!("remove {}", file.path().display()))?;
                }
            }
            if remaining == 0 {
                let _ = fs::remove_dir(&bucket_path);
            }
        }
        Ok(())
    }

    /// Delete blobs not referenced by `turns.jsonl` or `redo.json`.
    pub fn prune_unreferenced(&self) -> Result<()> {
        self.with_lock(false, || self.prune_unreferenced_locked())
    }
}

#[derive(Clone, Copy)]
struct RestoreItem<'a> {
    path: &'a TargetPath,
    display: &'a str,
    target: &'a Snapshot,
    observed: Option<&'a Snapshot>,
    created_dirs: &'a [TargetPath],
}

#[derive(Clone, Copy)]
struct ApplyEnv<'a> {
    policy: RestorePolicy,
    root: &'a Path,
    fenced: bool,
    capture: CaptureRedo,
}

struct MergedFile {
    target: Snapshot,
    expected: Option<Snapshot>,
    created_dirs: Vec<TargetPath>,
}

enum DiskSnapshot {
    Absent,
    File { bytes: Vec<u8>, mode: Option<u32> },
    TooLarge { len: u64 },
}

impl PartialEq<Snapshot> for DiskSnapshot {
    fn eq(&self, other: &Snapshot) -> bool {
        match (self, other) {
            (Self::Absent, Snapshot::Absent) => true,
            (
                Self::File { bytes, mode },
                Snapshot::File {
                    blob,
                    mode: expected_mode,
                },
            ) => sha256_hex(bytes) == *blob && mode == expected_mode,
            _ => false,
        }
    }
}

fn inspect_status(
    target_path: &TargetPath,
    target: &Snapshot,
    expected: Option<&Snapshot>,
    root: &Path,
    fenced: bool,
    capture: CaptureRedo,
) -> (FileStatus, Option<Snapshot>) {
    let inspect = || {
        let path = target_path.resolve(root)?;
        ensure_safe_target(target_path, &path, root, fenced)?;
        read_disk_snapshot(&path, capture)
    };
    let observed = match inspect() {
        Ok(DiskSnapshot::Absent) => Some(Snapshot::Absent),
        Ok(DiskSnapshot::File { bytes, mode }) => Some(Snapshot::File {
            blob: sha256_hex(&bytes),
            mode,
        }),
        Ok(DiskSnapshot::TooLarge { .. }) => None,
        Err(reason) => return (FileStatus::Unsafe { reason }, None),
    };
    let status = if observed.as_ref() == Some(target) {
        FileStatus::NoChange
    } else if expected.is_some() && observed.as_ref() == expected {
        FileStatus::Clean
    } else {
        FileStatus::Conflict {
            reason: if expected.is_some() {
                "modified since last tracked write"
            } else {
                "previous write did not finish cleanly"
            }
            .into(),
        }
    };
    (status, observed)
}

fn read_disk_snapshot(path: &Path, capture: CaptureRedo) -> Result<DiskSnapshot, String> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(DiskSnapshot::Absent),
        Err(e) => return Err(format!("stat failed: {e}")),
    };
    if meta.file_type().is_symlink() {
        return Err("target is now a symlink".into());
    }
    if !meta.file_type().is_file() {
        return Err("target is not a regular file".into());
    }
    if meta.len() > MAX_FILE_BYTES {
        return match capture {
            CaptureRedo::Save => Err(format!(
                "target is {} bytes, over checkpoint limit",
                meta.len()
            )),
            CaptureRedo::Skip => Ok(DiskSnapshot::TooLarge { len: meta.len() }),
        };
    }
    let bytes = fs::read(path).map_err(|e| format!("read failed: {e}"))?;
    #[cfg(unix)]
    let mode = {
        use std::os::unix::fs::PermissionsExt;
        Some(meta.permissions().mode() & 0o7777)
    };
    #[cfg(not(unix))]
    let mode = None;
    Ok(DiskSnapshot::File { bytes, mode })
}

fn ensure_safe_target(
    target_path: &TargetPath,
    disk: &Path,
    root: &Path,
    fenced: bool,
) -> Result<(), String> {
    if let Ok(meta) = fs::symlink_metadata(disk)
        && meta.file_type().is_symlink()
    {
        return Err("target is a symlink".into());
    }
    match target_path {
        TargetPath::Workspace { rel } => {
            check_no_symlink_components(root, rel.components())?;
        }
        TargetPath::Absolute { .. } if fenced => {
            return Err("path is outside workspace under fenced mode".into());
        }
        TargetPath::Absolute { path } => {
            check_no_symlink_components(Path::new(""), path.components())?;
        }
    }
    Ok(())
}

fn check_no_symlink_components<'a>(
    base: &Path,
    components: impl Iterator<Item = Component<'a>>,
) -> Result<(), String> {
    let mut prefix = base.to_path_buf();
    for component in components {
        prefix.push(component);
        if matches!(component, Component::RootDir | Component::Prefix(_)) {
            continue;
        }
        match fs::symlink_metadata(&prefix) {
            Ok(meta) if meta.file_type().is_symlink() => {
                return Err(format!("path crosses symlink {}", prefix.display()));
            }
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => break,
            Err(e) => return Err(format!("stat failed: {e}")),
        }
    }
    Ok(())
}

fn create_dirs_checked(
    target_path: &TargetPath,
    parent: &Path,
    root: &Path,
    fenced: bool,
) -> Result<(), String> {
    if matches!(target_path, TargetPath::Absolute { .. }) && fenced {
        return Err("path is outside workspace under fenced mode".into());
    }
    let mut prefix = PathBuf::new();
    let skip_root_len = match target_path {
        TargetPath::Workspace { .. } => root.components().count(),
        TargetPath::Absolute { .. } => 0,
    };
    for (idx, component) in parent.components().enumerate() {
        prefix.push(component);
        if idx < skip_root_len || matches!(component, Component::RootDir | Component::Prefix(_)) {
            continue;
        }
        match fs::symlink_metadata(&prefix) {
            Ok(meta) if meta.file_type().is_symlink() => {
                return Err(format!("path crosses symlink {}", prefix.display()));
            }
            Ok(meta) if meta.file_type().is_dir() => {}
            Ok(_) => {
                return Err(format!(
                    "parent component is not a directory: {}",
                    prefix.display()
                ));
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                fs::create_dir(&prefix)
                    .map_err(|e| format!("create parent {} failed: {e}", prefix.display()))?;
                tool::state::sync_parent(&prefix)
                    .map_err(|e| format!("sync parent {} failed: {e}", prefix.display()))?;
            }
            Err(e) => return Err(format!("stat failed: {e}")),
        }
    }
    Ok(())
}

fn is_strict_ancestor(dir: &Path, file: &Path) -> bool {
    dir != file && file.starts_with(dir)
}

fn is_temp_file(name: &std::ffi::OsStr) -> bool {
    name.to_str().is_some_and(|s| s.ends_with(".tmp"))
}

fn write_restored(
    path: &Path,
    bytes: &[u8],
    mode: Option<u32>,
    recheck: impl FnOnce() -> Result<(), String>,
) -> Result<(), String> {
    use std::hash::{BuildHasher, RandomState};
    use std::sync::atomic::{AtomicU64, Ordering};

    static WRITTEN: AtomicU64 = AtomicU64::new(0);
    let pid = std::process::id();
    let nth = WRITTEN.fetch_add(1, Ordering::Relaxed);
    let nonce = RandomState::new().hash_one((pid, nth));
    let mut tmp = path.as_os_str().to_os_string();
    tmp.push(format!(".{nonce:012x}.restore.tmp"));
    let tmp = PathBuf::from(tmp);

    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    if let Some(bits) = mode {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(bits);
    }
    let mut file = options
        .open(&tmp)
        .map_err(|e| format!("create restore temp failed: {e}"))?;
    let written = (|| -> std::io::Result<()> {
        file.write_all(bytes)?;
        #[cfg(unix)]
        if let Some(bits) = mode {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(fs::Permissions::from_mode(bits))?;
        }
        #[cfg(not(unix))]
        let _ = mode;
        file.sync_all()
    })();
    drop(file);
    let replaced = written.and_then(|()| {
        recheck().map_err(std::io::Error::other)?;
        fs::rename(&tmp, path)?;
        tool::state::sync_parent(path)
    });
    if let Err(e) = replaced {
        let _ = fs::remove_file(&tmp);
        return Err(format!("restore write failed: {e}"));
    }
    Ok(())
}

fn create_private_dir(path: &Path) -> Result<()> {
    let mut prefix = PathBuf::new();
    for component in path.components() {
        prefix.push(component);
        if matches!(component, Component::RootDir | Component::Prefix(_)) {
            continue;
        }
        match fs::symlink_metadata(&prefix) {
            Ok(meta) if meta.file_type().is_dir() => {}
            Ok(meta) => anyhow::bail!(
                "checkpoint path is not a directory ({:?}): {}",
                meta.file_type(),
                prefix.display()
            ),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let mut builder = fs::DirBuilder::new();
                #[cfg(unix)]
                {
                    use std::os::unix::fs::DirBuilderExt;
                    builder.mode(0o700);
                }
                match builder.create(&prefix) {
                    Ok(()) => {
                        tool::state::sync_parent(&prefix)
                            .with_context(|| format!("sync parent of {}", prefix.display()))?;
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                    Err(e) => {
                        return Err(e).with_context(|| format!("create {}", prefix.display()));
                    }
                }
            }
            Err(e) => return Err(e).with_context(|| format!("stat {}", prefix.display())),
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))
            .with_context(|| format!("chmod 0700 {}", path.display()))?;
    }
    Ok(())
}

fn collect_record_blobs(records: Vec<Record>, live: &mut HashSet<String>) {
    for record in records {
        if let Record::Before {
            snapshot: Snapshot::File { blob, .. },
            ..
        }
        | Record::After {
            snapshot: Snapshot::File { blob, .. },
            ..
        } = record
        {
            live.insert(blob);
        }
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}
