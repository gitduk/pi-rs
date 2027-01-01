use async_trait::async_trait;
use llm::message::ToolResultContent;
use serde_json::{Deserializer, Value};

mod arguments;
pub use arguments::{argument, label, summary, title};

/// A character every provider accepts in a tool name: a-z, A-Z, 0-9, `-`, `_`.
pub fn name_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '-' || c == '_'
}

/// A name every provider accepts and no path separator can escape: 1–64
/// characters, each of them a `name_char`.
pub fn usable_name(name: &str) -> bool {
    (1..=64).contains(&name.len()) && name.chars().all(name_char)
}

/// `text` on one line, cut between words at `limit` bytes — mid-word only when
/// a single word is longer than that.
pub fn fold_words(text: &str, limit: usize) -> String {
    let mut folded = String::new();
    for word in text.split_whitespace() {
        if folded.is_empty() {
            if word.len() <= limit {
                folded.push_str(word);
                continue;
            }
            folded.push_str(llm::slice::head_bytes(word, limit));
            break;
        }
        if folded.len() + 1 + word.len() > limit {
            break;
        }
        folded.push(' ');
        folded.push_str(word);
    }
    folded
}

/// The `---` fenced header of `text` and the body under it — header trimmed,
/// the body's leading line breaks dropped; `None` when `text` opens with no fence.
pub fn fenced(text: &str) -> Option<(&str, &str)> {
    let rest = text.strip_prefix("---")?;
    // Spaces or tabs may trail either fence line; anything else on it is junk.
    let rest = rest.trim_start_matches([' ', '\t']);
    let rest = rest
        .strip_prefix("\r\n")
        .or_else(|| rest.strip_prefix('\n'))?;
    let (header, after) = if let Some(after) = rest.strip_prefix("---") {
        ("", after)
    } else {
        rest.split_once("\n---")?
    };
    let after = after.trim_start_matches([' ', '\t']);
    let body = if after.is_empty() {
        after
    } else {
        after
            .strip_prefix("\r\n")
            .or_else(|| after.strip_prefix('\n'))?
    };
    Some((header.trim(), body.trim_start_matches(['\n', '\r'])))
}

/// Parse a tool's arguments with a serde path on any error, so a missing or
/// misspelled field says which one (`items[1].status`) instead of a bare
/// `missing field 'status'` that could be any of a hundred places.
pub fn parse_args<T>(args: Value) -> Result<T, serde_json::Error>
where
    T: serde::de::DeserializeOwned,
{
    let text = args.to_string();
    let mut de = Deserializer::from_str(&text);
    serde_path_to_error::deserialize(&mut de).map_err(|e| serde::de::Error::custom(e.to_string()))
}

/// Parse a tool's arguments; on failure, append `hint` after the serde error
/// so the model sees what the tool takes, not just which field it missed.
pub fn parse_args_hinted<T>(args: Value, hint: &str) -> Result<T, ToolError>
where
    T: serde::de::DeserializeOwned,
{
    parse_args(args).map_err(|e| ToolError::Invalid(format!("json: {e} — {hint}")))
}

pub mod checkpoint;
pub mod fold;
pub mod limit;
pub mod output;
pub mod registry;
pub mod row;
pub mod spill;
pub mod stamp;
pub mod state;
mod views;
pub mod workspace;

pub use checkpoint::{BeforeWrite, Recorder};
pub use registry::{Registry, Source};
pub use workspace::Workspace;

/// What a call is permitted to touch. The approval gate reads this; it is a
/// static classification, not a guess about any particular argument.
///
/// Not a ladder, which is why there is no `Ord`: `Read`/`Write`/`Exec` nest,
/// but `Net` is a different direction — reaching the web changes nothing here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tier {
    Read,
    Write,
    Exec,
    Net,
}

impl Tier {
    /// Whether a run capped at `ceiling` may make a call of this tier.
    ///
    /// `Exec` covers `Net` because `sh` can `curl`. Refusing the fetch tool to
    /// a run that may spawn a shell would deny nothing and teach the model to
    /// route around the tool that reports its failures.
    pub fn under(self, ceiling: Tier) -> bool {
        match (ceiling, self) {
            (Tier::Exec, _) => true,
            (Tier::Write, t) => matches!(t, Tier::Read | Tier::Write),
            (Tier::Net, t) => matches!(t, Tier::Read | Tier::Net),
            (Tier::Read, t) => matches!(t, Tier::Read),
        }
    }

    /// The tighter of two tiers in the lattice: `Write` and `Net` meet at
    /// `Read` because neither grants the other.
    pub fn narrow(self, other: Tier) -> Tier {
        if self.under(other) {
            self
        } else if other.under(self) {
            other
        } else {
            Tier::Read
        }
    }

    /// Whether a path this tier resolves is held inside the workspace. Reading
    /// may name anything on the machine; changing it or running in it may not.
    ///
    /// A `match`, not `!= Read`: a tier added later fails to compile until
    /// someone decides which side it belongs on.
    pub fn fenced(self) -> bool {
        match self {
            Tier::Read => false,
            Tier::Write | Tier::Exec => true,
            // Never asked — nothing at this tier opens a path. If that ever
            // changes, inside the workspace is the answer to start from.
            Tier::Net => true,
        }
    }
}

#[cfg(test)]
mod tier_tests {
    use super::Tier::{self, Exec, Net, Read, Write};

    const ALL: [Tier; 4] = [Read, Write, Exec, Net];

    // The compiler can't check `ALL` against the enum, but this can: a fifth
    // variant makes this match non-exhaustive, forcing it to be added here too.
    fn _every_tier_is_in_all(t: Tier) {
        match t {
            Read | Write | Exec | Net => assert!(ALL.contains(&t)),
        }
    }

    // Why `Net` is a tier, not a rung: reaching the web must not silently
    // grant the right to change anything, nor the reverse.
    #[test]
    fn the_tier_lattice_reaches_as_documented() {
        let reach = |c: Tier| ALL.into_iter().filter(|t| t.under(c)).collect::<Vec<_>>();
        assert_eq!(reach(Read), vec![Read]);
        assert_eq!(reach(Write), vec![Read, Write]);
        assert_eq!(reach(Net), vec![Read, Net]);
        assert_eq!(reach(Exec), vec![Read, Write, Exec, Net]);

        assert!(!Net.under(Write));
        assert_eq!(Write.narrow(Net), Read);
        assert_eq!(Net.narrow(Write), Read);
        assert_eq!(Exec.narrow(Write), Write);
        assert_eq!(Write.narrow(Exec), Write);
        assert_eq!(Read.narrow(Net), Read);
        assert!(!Write.under(Net));
        assert!(!Net.under(Read));
        assert!(Net.under(Exec));
    }
}

/// How a call schedules against the other calls in the same turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Concurrency {
    Shared,
    // Runs alone; every other call in the turn waits.
    Exclusive,
}

#[derive(Debug, thiserror::Error)]
pub enum ToolError {
    // A refusal whose prose the model reads.
    #[error("{0}")]
    Invalid(String),

    // The one failure the loop must not hand back to the model.
    #[error("cancelled")]
    Cancelled,

    #[error("path escapes the workspace: {0}")]
    Escape(String),

    #[error("io: {0}")]
    Io(#[from] std::io::Error),

    #[error("json: {0}")]
    Json(#[from] serde_json::Error),

    #[error(
        "timed out after {}. The tool killed the command and all its child processes{}",
        llm::figures::elapsed(std::time::Duration::from_millis(*.ms)),
        already(.printed)
    )]
    Timeout {
        ms: u64,
        /// What the call had produced before the deadline, so being cut off
        /// costs the caller the rest rather than all of it. Empty when the
        /// call produced nothing, or nothing that survived.
        printed: String,
    },

    #[error("could not spill oversized output: {0}")]
    Spill(String),
}

// What a cut-off call had already said, when it said anything at all.
fn already(printed: &str) -> String {
    match printed.trim().is_empty() {
        true => String::new(),
        false => format!(". The command printed before the timeout:\n\n{printed}"),
    }
}

impl ToolError {
    /// The stable code the model can branch on, where one exists. The loop
    /// appends it to the result as `[code: {code}]`; codes never change for a
    /// given failure, whatever the prose says.
    pub fn code(&self) -> Option<&'static str> {
        match self {
            ToolError::Timeout { .. } => Some("TOOL_TIMEOUT"),
            ToolError::Spill(_) => Some("SPILL_FAILED"),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ToolOutput {
    pub content: Vec<ToolResultContent>,
    /// The rows a screen draws for this result: its head line, then whatever
    /// the tool sketched under it. Set it when the result's own first line is
    /// not the head.
    pub screen: Option<String>,
    /// What the call spent, for a tool that runs a model of its own. Tokens
    /// only: what they are worth is the surface's arithmetic, not ours.
    pub spent: llm::stream::Usage,
    /// The call ran to the end, but what came back deserves a look — a
    /// command's nonzero exit. Not a failure: the result is still the answer.
    pub warned: bool,
}

impl ToolOutput {
    pub fn text(body: impl Into<String>) -> Self {
        Self {
            content: vec![ToolResultContent::Text(llm::message::Text {
                text: body.into(),
            })],
            screen: None,
            spent: llm::stream::Usage::default(),
            warned: false,
        }
    }

    /// Mark the result as one worth a look; see `warned`.
    pub fn warned(mut self) -> Self {
        self.warned = true;
        self
    }

    pub fn with_screen(mut self, screen: impl Into<String>) -> Self {
        self.screen = Some(screen.into());
        self
    }

    /// Report what this call used beyond its own turn, for the caller's run
    /// to count.
    pub fn with_spent(mut self, spent: llm::stream::Usage) -> Self {
        self.spent = spent;
        self
    }

    /// What a screen draws for this result: `screen` as the tool set it, else
    /// the content's first line.
    pub fn screen(&self) -> String {
        screen_of(self.screen.as_deref(), &self.content)
    }

    pub fn flatten(&self) -> String {
        llm::message::flatten(&self.content)
    }
}

/// What a result's row shows: the tool's own `screen` if it made one, else
/// the content's first line.
pub fn screen_of(screen: Option<&str>, content: &[ToolResultContent]) -> String {
    match screen {
        Some(screen) => screen.to_string(),
        None => llm::message::flatten(content)
            .lines()
            .next()
            .unwrap_or_default()
            .to_string(),
    }
}

#[derive(Clone)]
pub struct Ctx {
    pub workspace: Workspace,
    pub cancel: tokio_util::sync::CancellationToken,
    /// One lock per file. Tools in the same turn run concurrently, and two
    /// writers to one path otherwise read the same bytes, both succeed, and
    /// one change vanishes without anyone being told.
    pub file_locks: FileLocks,
    /// The content each file's last view was built on. Feeds the staleness
    /// note, the read-before-edit rule, and the diff of what changed since.
    pub viewed: Viewed,
    // Paths this run has changed. Split from a cloned parent's rather than
    // shared: this answers what *this* run did, not what the whole tree got.
    writes: std::sync::Arc<std::sync::Mutex<Written>>,
    // The session this context runs in. None in tests and for embedders;
    // spills then land in the process temp directory.
    session: Option<String>,
    // Where over-long outputs land, `<root>/<session>/<n>.log`.
    spill_root: std::path::PathBuf,
    // The immutable semantic request assigned before this call can execute.
    request: Option<std::sync::Arc<message::Message>>,
    // Where a running call says how far it has got; set per call by the loop.
    progress: Option<Progress>,
    // Where a running call hands out what it has printed so far, replacing
    // the last view; set per call by the loop.
    output: Option<Output>,
    // Where this call reports the resolved file it is accessing.
    file_reporter: Option<FileReporter>,
    // Optional write-ahead recorder for file mutations and untracked calls.
    recorder: Option<std::sync::Arc<dyn Recorder>>,
    // Only calls already listening receive a request; an idle request must
    // never change how the next call runs.
    background: tokio::sync::broadcast::Sender<()>,
}

/// Takes a running call's latest word on its progress, replacing the last.
pub type Progress = std::sync::Arc<dyn Fn(String) + Send + Sync>;

/// Takes what a running call has printed so far, replacing the last view.
pub type Output = std::sync::Arc<dyn Fn(String) + Send + Sync>;

/// Takes the resolved file a call is accessing.
pub type FileReporter = std::sync::Arc<dyn Fn(&std::path::Path) + Send + Sync>;

pub type FileLocks =
    std::sync::Arc<std::sync::Mutex<std::collections::HashMap<std::path::PathBuf, FileLock>>>;

pub type FileLock = std::sync::Arc<tokio::sync::Mutex<()>>;

// The distinct paths a run has changed, each with when it last did: nothing
// here asks how many times.
#[derive(Default)]
struct Written {
    paths: std::collections::BTreeMap<std::path::PathBuf, std::time::SystemTime>,
}

pub type Viewed = std::sync::Arc<
    std::sync::Mutex<std::collections::HashMap<std::path::PathBuf, std::sync::Arc<str>>>,
>;

impl Ctx {
    pub fn new(workspace: Workspace) -> Self {
        Self {
            workspace,
            cancel: tokio_util::sync::CancellationToken::new(),
            file_locks: Default::default(),
            viewed: Default::default(),
            writes: Default::default(),
            session: None,
            spill_root: spill::temp(),
            request: None,
            progress: None,
            output: None,
            file_reporter: None,
            recorder: None,
            background: tokio::sync::broadcast::channel(1).0,
        }
    }
}

impl Ctx {
    /// Ask currently listening calls to continue in the background. Returns
    /// the number notified; a call without background support does not listen.
    pub fn background_running(&self) -> usize {
        self.background.send(()).unwrap_or(0)
    }

    /// Listen for a request to hand this call to its background runtime.
    pub fn background_requests(&self) -> tokio::sync::broadcast::Receiver<()> {
        self.background.subscribe()
    }

    /// Attach a recorder for write-ahead snapshots and untracked tool calls.
    pub fn with_recorder(mut self, recorder: std::sync::Arc<dyn Recorder>) -> Self {
        self.recorder = Some(recorder);
        self
    }

    pub fn reanchor_recorder(&mut self, anchor: u64) {
        if let Some(next) = self.recorder.as_ref().and_then(|r| r.reanchor(anchor)) {
            self.recorder = Some(next);
        }
    }

    /// Detach any write-ahead recorder so later work cannot log against the
    /// caller's turn.
    pub fn without_recorder(mut self) -> Self {
        self.recorder = None;
        self
    }

    /// Record `path`'s pre-write state, if a recorder is attached.
    pub fn before_write(
        &self,
        path: &std::path::Path,
        state: BeforeWrite<'_>,
    ) -> Result<(), String> {
        match &self.recorder {
            Some(recorder) => recorder.before_write(path, state),
            None => Ok(()),
        }
    }

    /// Record `path`'s post-write bytes and mode, if a recorder is attached.
    pub fn after_write(
        &self,
        path: &std::path::Path,
        bytes: &[u8],
        mode: Option<u32>,
    ) -> Result<(), String> {
        match &self.recorder {
            Some(recorder) => recorder.after_write(path, bytes, mode),
            None => Ok(()),
        }
    }

    /// Record a tool call that may mutate files without calling `before_write`.
    pub fn note_untracked(&self, tool: &str) -> Result<(), String> {
        match &self.recorder {
            Some(recorder) => recorder.note_untracked(tool),
            None => Ok(()),
        }
    }

    /// Drop any remembered view of `path` (for example after restoring a file
    /// to an absent state).
    pub fn forget_view(&self, path: &std::path::Path) {
        self.viewed.lock().expect("viewed poisoned").remove(path);
        if let Some(views) = self.views() {
            views.forget(path);
        }
    }

    /// Swap in a cancellation token. A caller that runs many turns wants a
    /// fresh one each time while the shared handles carry over.
    pub fn with_cancel(mut self, cancel: tokio_util::sync::CancellationToken) -> Self {
        self.cancel = cancel;
        self
    }

    /// Share file locks across sessions working in the same workspace root.
    pub fn with_file_locks(mut self, file_locks: FileLocks) -> Self {
        self.file_locks = file_locks;
        self
    }

    /// Name the session, and the durable `spill_root` its spills are filed
    /// under by that name. Every session shares one root — a subagent's spills
    /// sit under its own name in the same tree, so the parent can read them
    /// back — and a resumed session keeps its id so new spills rejoin the old.
    /// The views that id left are read back with it: what its model saw in an
    /// earlier process, this one still knows.
    pub fn with_session(
        self,
        id: impl Into<String>,
        spill_root: impl Into<std::path::PathBuf>,
    ) -> Self {
        let this = self.with_spill_namespace(id, spill_root);
        if let Some(views) = this.views() {
            let loaded = views.load();
            let root = this.workspace.root().to_path_buf();
            let mut viewed = this.viewed.lock().expect("viewed poisoned");
            // What is already in hand wins: a subagent reads on with the views
            // its parent had, and gains only the ones its own name left.
            for (path, content) in loaded {
                // A view is read back for the workspace it was read in: a
                // session moved to another root, or a file put under this
                // name by hand, is no view of anything here.
                let here = path.starts_with(&root)
                    || path
                        .canonicalize()
                        .is_ok_and(|real| real.starts_with(&root));
                if here {
                    viewed.entry(path).or_insert(content);
                }
            }
        }
        this
    }

    /// Name the session for the files it spills, and nothing more: a context
    /// that runs no tool of its own never asks what that name saw, so it does
    /// not pay to read a session's views back.
    pub fn with_spill_namespace(
        mut self,
        id: impl Into<String>,
        spill_root: impl Into<std::path::PathBuf>,
    ) -> Self {
        let id = id.into();
        self.session = Some(state::file_stem(&id));
        self.request = None;
        self.spill_root = spill_root.into();
        self
    }

    // Where this session's views sit: in its own directory, beside its spills.
    // None without a session, as in tests and for embedders, which read one
    // run and end.
    fn views(&self) -> Option<views::Views> {
        self.session.as_ref()?;
        Some(views::Views::new(self.spill_dir().join("views")))
    }

    /// The directory this session's own files sit in: its spills, and the
    /// views they carry.
    pub(crate) fn spill_dir(&self) -> std::path::PathBuf {
        self.spill_root.join(self.spill_namespace())
    }

    /// Bind this invocation to its original semantic request. Passing `None`
    /// clears an inherited call when the host does not register requests.
    pub fn with_request(mut self, request: Option<std::sync::Arc<message::Message>>) -> Self {
        self.request = request;
        self
    }

    /// The model request this invocation executes, when registered by its host.
    pub fn request(&self) -> Option<&message::Message> {
        self.request.as_deref()
    }

    /// Where spills land, overriding the session default. Tests and alternate
    /// hosts point this at a directory of their own instead of the user's.
    pub fn with_spill_root(mut self, root: impl Into<std::path::PathBuf>) -> Self {
        self.spill_root = root.into();
        self
    }

    /// Where over-long outputs land. A child context keeps its parent's: the
    /// two have to agree, or a `spill:<ns>/<n>` the child prints names a file
    /// its caller cannot resolve.
    pub fn spill_root(&self) -> &std::path::Path {
        &self.spill_root
    }

    /// The session this context runs in, when it has one.
    pub fn session(&self) -> Option<&str> {
        self.session.as_deref()
    }

    pub fn spill_namespace(&self) -> &str {
        self.session.as_deref().unwrap_or("default")
    }

    /// Resolve a `spill:` locator to the file it names. The workspace gate is
    /// deliberately not applied: spill files live outside the workspace, and
    /// only locators of the shape our own writer mints are accepted.
    pub fn spill_path(&self, locator: &str) -> Result<std::path::PathBuf, ToolError> {
        spill::locate(&self.spill_root, locator)
    }

    /// Record the content a view of `path` was built on. Feeds the staleness
    /// note beside an edit's report, the read-before-edit rule, and the diff
    /// of what a command changed.
    pub fn note_view(&self, path: &std::path::Path, content: &str) {
        {
            let mut viewed = self.viewed.lock().expect("viewed poisoned");
            if viewed.get(path).is_some_and(|had| **had == *content) {
                return;
            }
            viewed.insert(path.to_path_buf(), content.into());
        }
        // Written with the lock dropped: the file is disk I/O, the map is read
        // by every tool in the turn.
        if let Some(views) = self.views() {
            views.note(path, content);
        }
    }

    /// Move the view of `path` on to what is on disk now, telling it only if
    /// the view told against is still the one in hand — another tool may have
    /// noted a newer one while the file was read. `None` forgets the view: the
    /// file is to be read again.
    pub fn settle_view(
        &self,
        path: &std::path::Path,
        was: &std::sync::Arc<str>,
        now: Option<std::sync::Arc<str>>,
    ) -> bool {
        {
            let mut viewed = self.viewed.lock().expect("viewed poisoned");
            if !viewed
                .get(path)
                .is_some_and(|current| std::sync::Arc::ptr_eq(current, was))
            {
                return false;
            }
            match &now {
                Some(content) => viewed.insert(path.to_path_buf(), content.clone()),
                None => viewed.remove(path),
            };
        }
        // Kept with the lock dropped, for the same reason `note_view` writes so.
        if let Some(views) = self.views() {
            match &now {
                Some(content) => views.note(path, content),
                None => views.forget(path),
            }
        }
        true
    }

    /// The content of the last view of `path`, when there was one.
    pub fn viewed(&self, path: &std::path::Path) -> Option<std::sync::Arc<str>> {
        self.viewed
            .lock()
            .expect("viewed poisoned")
            .get(path)
            .cloned()
    }

    /// Record that this run wrote `path`. Called by the tools that change the
    /// tree, so what a run says it did can be read against what it did.
    pub fn note_write(&self, path: &std::path::Path) {
        let mut written = self.writes.lock().expect("writes poisoned");
        written
            .paths
            .insert(path.to_path_buf(), std::time::SystemTime::now());
    }

    /// Every path this run has written, in sorted order.
    pub fn writes(&self) -> Vec<std::path::PathBuf> {
        self.writes
            .lock()
            .expect("writes poisoned")
            .paths
            .keys()
            .cloned()
            .collect()
    }

    /// The paths this run last wrote after `since`, in sorted order.
    pub fn written_since(&self, since: std::time::SystemTime) -> Vec<std::path::PathBuf> {
        self.writes
            .lock()
            .expect("writes poisoned")
            .paths
            .iter()
            .filter(|(_, at)| **at > since)
            .map(|(path, _)| path.clone())
            .collect()
    }

    /// Start a record of this run's own writes, leaving the one it was cloned
    /// from alone. What a caller wants of a subagent is what the *child*
    /// wrote; a shared record answers with both and names neither.
    pub fn with_own_writes(mut self) -> Self {
        self.writes = Default::default();
        self
    }

    /// Route this call's progress to `to`.
    pub fn with_progress(mut self, to: Progress) -> Self {
        self.progress = Some(to);
        self
    }

    /// Say how far the call has got, replacing what it said before. A no-op
    /// when nothing is listening.
    pub fn progress(&self, text: impl Into<String>) {
        if let Some(to) = &self.progress {
            to(text.into());
        }
    }

    /// Route what this call prints to `to`.
    pub fn with_output(mut self, to: Output) -> Self {
        self.output = Some(to);
        self
    }

    /// Hand out what the call has printed so far, replacing the last view.
    /// A no-op when nothing is listening.
    pub fn say_output(&self, text: impl Into<String>) {
        if let Some(to) = &self.output {
            to(text.into());
        }
    }

    /// Whether anything is listening for what this call prints.
    pub fn hears_output(&self) -> bool {
        self.output.is_some()
    }

    /// Route the resolved file this call accesses to `report`.
    pub fn with_file_reporter(mut self, report: FileReporter) -> Self {
        self.file_reporter = Some(report);
        self
    }

    /// Report the resolved regular file this call is about to access.
    pub fn report_file(&self, path: &std::path::Path) {
        if let Some(report) = &self.file_reporter {
            report(path);
        }
    }

    /// Hold this while mutating `path`. Keyed on the resolved path, not the
    /// inode: a hard link is cut by the rename every write does (see `write`).
    pub async fn lock_file(&self, path: &std::path::Path) -> tokio::sync::OwnedMutexGuard<()> {
        let lock = {
            let mut map = self.file_locks.lock().expect("file locks poisoned");
            map.entry(path.to_path_buf()).or_default().clone()
        };
        lock.lock_owned().await
    }
}

/// A `ToolError` is not fatal: the loop turns it into an error result the model
/// reads and retries against. Only cancellation ends a turn.
#[async_trait]
pub trait Tool: Send + Sync {
    fn name(&self) -> &str;
    fn description(&self) -> &str;
    fn schema(&self) -> Value;
    fn tier(&self) -> Tier;

    /// The definition sent to the model, shared by registry listings and lookups.
    fn definition(&self) -> llm::request::ToolDef {
        llm::request::ToolDef {
            name: self.name().to_string(),
            description: self.description().to_string(),
            input_schema: self.schema(),
        }
    }

    /// The semantic model request represented by this capability invocation.
    fn model_request(&self, args: &Value) -> (message::ModelRequest, Vec<message::Block>) {
        (
            message::ModelRequest::Tool {
                name: self.name().into(),
            },
            vec![message::Block::Data(args.clone())],
        )
    }

    /// Whether this tool reports file mutations through `Ctx::before_write` /
    /// `Ctx::after_write`, or provably never modifies workspace files. Other
    /// `Write`/`Exec` tools are flagged as untracked mutations.
    fn tracks_writes(&self) -> bool {
        false
    }

    fn concurrency(&self) -> Concurrency {
        Concurrency::Shared
    }

    async fn execute(&self, args: Value, ctx: &Ctx) -> Result<ToolOutput, ToolError>;
}

#[cfg(test)]
mod tests {
    use super::*;

    // A fence line may end in spaces; junk on it means no fence at all.
    #[test]
    fn fenced_takes_a_header_off_a_fence_line_that_ends_in_spaces() {
        assert_eq!(fenced("---\nname: a\n---\nbody"), Some(("name: a", "body")));
        assert_eq!(
            fenced("--- \nname: a\n--- \nbody"),
            Some(("name: a", "body"))
        );
        assert_eq!(
            fenced("---\r\nname: a\r\n---\r\nbody"),
            Some(("name: a", "body"))
        );
        assert_eq!(fenced("---\nname: a\n---"), Some(("name: a", "")));
        assert_eq!(fenced("---\n---\nbody"), Some(("", "body")));
        assert_eq!(
            fenced("---\n---\nbody\n---\nmore"),
            Some(("", "body\n---\nmore"))
        );
        assert_eq!(fenced("---junk\nname: a\n---\nbody"), None);
        assert_eq!(fenced("---\nname: a\n---junk\nbody"), None);
        assert_eq!(fenced("no fence"), None);
    }

    #[test]
    fn usable_name_refuses_empty_and_path_separators() {
        assert!(!usable_name("../escape"));
        assert!(!usable_name("a/b"));
        assert!(!usable_name(""));
        assert!(usable_name("first-principles"));
        assert!(usable_name("cc_clean2"));
    }
}
