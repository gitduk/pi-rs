//! One checkout being worked in: its run state machine, its transcript, and
//! what the Core does to the sessions it holds.
//!
//! The verbs stay on `Core` since most read the store, config and settings
//! it holds.

use std::sync::atomic::{AtomicU64, Ordering};

static NEXT_TOKEN: AtomicU64 = AtomicU64::new(1);

fn next_token() -> u64 {
    NEXT_TOKEN.fetch_add(1, Ordering::Relaxed)
}

use std::path::Path;
use std::sync::{Arc, Mutex};

use agent::event::{Receiver, Sender};
use agent::session::{EntryId, Session as Chat};
use agent::{Agent, Archive, Event, Totals};
use subagent::Subagent;
use tokio_util::sync::CancellationToken;

use tool::Ctx;

use super::Core;
use crate::core::meter::{Snapshot, Tally};
use crate::core::resolve::Resolved;
use crate::input::{Rewound, Step, refused};
use pi_store::session::{self, Store, Stored};
use pi_store::settings::Settings;

/// What [`Core::open_worktree_session`] landed on.
pub(in crate::core) struct WorktreeOpened {
    pub tree: super::worktree::Tree,
    pub role: Option<String>,
    pub opened: bool,
    pub already_here: bool,
    pub notes: Vec<String>,
}

/// Where this session's run stands.
///
/// One value rather than a flag beside an outcome: a session is idle, or running,
/// or holding the end of a run nobody has seen — never two of those, and the
/// compiler is what should say so.
pub enum Run {
    // Nothing running, nothing waiting to be looked at.
    Idle,
    Running {
        operation: Option<crate::execution::Request>,
        // What a stop cancels, and only for the session in front.
        cancel: CancellationToken,
        // A stop caught the prompt on its way out: end the run, then unsend it.
        // Set while the run works, acted on when it ends.
        unsend: bool,
    },
    // Ended out of sight: marked until someone looks, and a rewind asked
    // with the stop that waits for the session to be in front.
    Ended {
        ok: bool,
        // The stop asked for the prompt back while this was still running.
        unsend: bool,
    },
}

pub(crate) struct ArmHost {
    pub executions: Option<Arc<crate::driver::background::Table>>,
    pub services: Option<Arc<crate::driver::services::Services>>,
    pub team: Option<super::team::TeamBridge>,
}

/// One checkout being worked in, in three parts that change at different
/// times: the state is swapped whole on `/new` and `/resume`; the checkout
/// and the runner change only through this type's own methods.
pub struct Session {
    token: u64,
    checkout: Checkout,
    state: SessionState,
    runner: Runner,
}

// What the tree and the config decide; lives as long as the session.
struct Checkout {
    environment: super::environment::Environment,
    // Shared so a run can take it along; `rearm` goes through `make_mut`, so
    // a run in flight keeps the agent it started on.
    agent: Arc<Agent>,
    // The agent's brief, key map, command table and prompt files: one value,
    // swapped whole by a reload, an opened checkout and a prompt re-read.
    resolved: Arc<Resolved>,
    // Carried across turns: the file locks and edit shifts outlive any one run.
    ctx: Ctx,
    // The session and its newest compaction when the prompt's files were
    // last looked at: either moving lets them be read again unnoticed.
    read_at: Option<ReadAt>,
}

// The session, and its newest compaction, as the prompt's files were read.
pub(in crate::core) type ReadAt = (String, Option<EntryId>);

struct Role {
    name: Option<String>,
    // Auto-assigned default member names (`@pi`) never bind a preset and are
    // not written to `Metadata.role` on disk.
    default: bool,
}

impl Role {
    fn preset(&self) -> Option<String> {
        self.name.as_ref().filter(|_| !self.default).cloned()
    }
}

// Everything `/new` and `/resume` replace whole, so nothing of the session
// being left survives into the next.
struct SessionState {
    queue: crate::execution::queue::Queue,
    ingress: Option<Arc<crate::execution::ingress::Ingress>>,
    messages: crate::execution::messages::Messages,
    transcript: Transcript,
    id: String,
    // When this session began. Held rather than read back: going to disk for
    // it made every save parse the whole transcript to recover one integer.
    created: u64,
    // Keeps another pi from saving over this session while it is open here.
    _claim: Option<Arc<session::Claim>>,
    // What this session is called: the word the user gave it (`/title`), else
    // the title a model wrote from the first thing it was asked.
    title: Arc<Mutex<Option<String>>>,
    // The part this pi plays in a team, kept with the session it was given to.
    role: Arc<Mutex<Role>>,
    // Archive index hint. The loaded roster determines membership.
    team: Option<String>,
    // What the run in flight has cost so far, seeded when a run
    // arms; the status lines read this run alone, `/status` the session.
    tally: Tally,
    // Why the last save failed; cleared by the next one that lands. Shared
    // because a save handed to the saver thread writes it from there.
    unsaved: Arc<Mutex<Option<String>>>,
    // Rows and notes filed since the last save: turns save themselves, but
    // what lands between them waits for the next turn, or for leaving.
    filed: bool,
}

// Where the transcript is: lent through `take_session`, given back through
// `return_session`.
enum Transcript {
    Home(Chat),
    // A run has it. Rows and notes filed meanwhile land when it comes home,
    // after everything the run committed; a note the run takes on its way
    // to a request lands there instead.
    Lent(Arc<Mutex<Vec<Held>>>),
}

impl Transcript {
    fn home(&self) -> Option<&Chat> {
        match self {
            Transcript::Home(session) => Some(session),
            Transcript::Lent(_) => None,
        }
    }

    fn home_mut(&mut self) -> Option<&mut Chat> {
        match self {
            Transcript::Home(session) => Some(session),
            Transcript::Lent(_) => None,
        }
    }
}

enum Held {
    Plain(String),
    Notice(String),
    Note(String),
}

impl Held {
    fn file(self, session: &mut Chat) -> EntryId {
        match self {
            Self::Plain(text) => session.push_plain(text),
            Self::Notice(text) => session.push_notice(text),
            Self::Note(text) => session.push_note(text),
        }
    }
}

/// The notes filed while a run has the transcript, for that run to take
/// before its next request rather than leave until it is over.
#[derive(Clone)]
pub struct Notes(Arc<Mutex<Vec<Held>>>);

impl Notes {
    /// Hold a note for the run to file before its next request.
    pub fn hold(&self, text: String) {
        self.0.lock().unwrap().push(Held::Note(text));
    }

    /// The oldest note not yet taken.
    pub fn take(&self) -> Option<String> {
        let mut held = self.0.lock().unwrap();
        let at = held.iter().position(|h| matches!(h, Held::Note(_)))?;
        let Held::Note(text) = held.remove(at) else {
            unreachable!()
        };
        Some(text)
    }
}

impl SessionState {
    // Held under another root now; the transcript and its figures stay.
    fn reclaim(&mut self, claim: Option<session::Claim>) {
        self._claim = claim.map(Arc::new);
    }

    fn new(
        id: String,
        created: u64,
        session: Option<Chat>,
        title: Option<String>,
        role: Option<String>,
        claim: Option<session::Claim>,
        kept: Option<pi_store::statusline::Shown>,
    ) -> Self {
        let id = if id.is_empty() { session::new_id() } else { id };
        Self {
            queue: Default::default(),
            ingress: None,
            messages: crate::execution::messages::Messages::new(
                message::SessionId::new(id.clone()).expect("session identifier"),
            ),
            transcript: session.map_or_else(|| Transcript::Lent(Arc::default()), Transcript::Home),
            tally: Tally::kept(kept),
            id,
            created,
            _claim: claim.map(Arc::new),
            role: Arc::new(Mutex::new(Role {
                name: role,
                default: false,
            })),
            team: None,
            title: Arc::new(Mutex::new(title)),
            unsaved: Arc::default(),
            filed: false,
        }
    }
}

// One session's transcript, ready to be written anywhere: nothing of it borrows
// the session, so it can outlive the frame that asked for the save.

mod arm;
mod lifecycle;
mod save;
pub use save::{RewindMode, RewindPreview};
#[cfg(test)]
mod tests;
use arm::Runner;
#[cfg(any(test, feature = "testing"))]
pub use arm::a_resolved;
pub use arm::arm;
pub(crate) use arm::arm_with_team;
pub(crate) use save::Save;

/// What a session is opened with. The rest is the empty state every session starts
/// in, transcript included: `return_session` is what installs one.
pub struct Opening {
    pub environment: super::environment::Environment,
    pub agent: std::sync::Arc<Agent>,
    pub resolved: Arc<Resolved>,
    pub ctx: Ctx,
    pub id: String,
    pub created: u64,
    pub title: Option<String>,
    pub role: Option<String>,
    /// The repository team this session belongs to, when it is a teammate.
    pub team: Option<String>,
    /// The hold on `id`, when the opener already took it.
    pub claim: Option<session::Claim>,
    /// What `id`'s row last showed, for the session that takes it up again.
    pub kept: Option<pi_store::statusline::Shown>,
}

impl Opening {
    /// The three a session cannot be without; the rest is left undecided.
    pub fn new(
        agent: std::sync::Arc<Agent>,
        resolved: Arc<Resolved>,
        ctx: Ctx,
        environment: super::environment::Environment,
    ) -> Self {
        Self {
            environment,
            agent,
            resolved,
            ctx,
            id: String::new(),
            created: 0,
            role: None,
            title: None,
            team: None,
            claim: None,
            kept: None,
        }
    }
}
impl Session {
    pub fn environment(&self) -> &super::environment::Environment {
        &self.checkout.environment
    }
    pub(crate) fn environment_mut(&mut self) -> &mut super::environment::Environment {
        &mut self.checkout.environment
    }
    /// A session before anything has run in it: its own channel, and no transcript
    /// until one is handed back with `return_session`.
    pub fn opened(parts: Opening) -> Self {
        let (events, inbox) = Self::channel();
        let mut state = SessionState::new(
            parts.id,
            parts.created,
            None,
            parts.title,
            parts.role,
            parts.claim,
            parts.kept,
        );
        state.team = parts.team;
        Self {
            token: next_token(),
            checkout: Checkout {
                environment: parts.environment,
                agent: parts.agent,
                resolved: parts.resolved,
                ctx: parts.ctx,
                read_at: None,
            },
            state,
            runner: Runner {
                run: Run::Idle,
                events,
                inbox,
            },
        }
    }

    /// A session is born with its own channel: nothing else can post to it, and
    /// nothing it posts can land on another screen.
    fn channel() -> (Sender, Receiver) {
        agent::event::channel()
    }

    /// The screen is on this session again: drop the mark of a run that ended out
    /// of sight, and say whether its prompt was asked back.
    ///
    /// Only an ended one: a session still working must keep its `Running`, or the
    /// token a stop reaches and the request to unsend go with it.
    pub fn take_ended(&mut self) -> Option<bool> {
        match self.runner.run {
            Run::Ended { unsend, .. } => {
                self.runner.run = Run::Idle;
                Some(unsend)
            }
            _ => None,
        }
    }

    /// A command has given this session's transcript back. The one place `Running`
    /// ends: a session left in it queues every later prompt and never drains.
    /// Says whether the stop asked for the prompt back.
    pub fn finish(&mut self) -> bool {
        match std::mem::replace(&mut self.runner.run, Run::Idle) {
            Run::Running { unsend, .. } => unsend,
            _ => false,
        }
    }

    /// Whether a run has this session's transcript right now.
    pub fn is_running(&self) -> bool {
        matches!(self.runner.run, Run::Running { .. })
    }

    pub(crate) fn ready_for_input(&self) -> bool {
        matches!(
            self.runner.run,
            Run::Idle | Run::Ended { unsend: false, .. }
        )
    }

    /// A run has taken this session.
    pub fn begin(&mut self, cancel: CancellationToken) {
        self.runner.run = Run::Running {
            operation: None,
            cancel,
            unsend: false,
        };
    }

    /// Bind the borrowed transcript to the operation allowed to return it.
    pub fn begin_for(&mut self, operation: crate::execution::Request, cancel: CancellationToken) {
        self.runner.run = Run::Running {
            operation: Some(operation),
            cancel,
            unsend: false,
        };
    }

    pub(crate) fn accepts_completion(&self, operation: crate::execution::Request) -> bool {
        if let Run::Running {
            operation: Some(active),
            ..
        } = self.runner.run
            && active != operation
        {
            return false;
        }
        self.session().is_none()
    }

    /// Ask the run under way to stop, and say whether there was one. `unsend`
    /// also takes the prompt back, as the usual stop does.
    pub fn stop(&mut self, unsend: bool) -> bool {
        match &mut self.runner.run {
            Run::Running {
                cancel,
                unsend: take_back,
                ..
            } => {
                let pending = self.state.queue.lock();
                self.state.messages.stop_joining();
                drop(pending);
                cancel.cancel();
                *take_back |= unsend;
                true
            }
            _ => false,
        }
    }

    /// Stop whatever is running, saying nothing about the prompt. For the ways
    /// out that are leaving anyway.
    pub fn cancel(&self) {
        if let Run::Running { cancel, .. } = &self.runner.run {
            cancel.cancel();
        }
    }

    /// A run ended out of sight: whether it went well, and whether its prompt
    /// was asked back. The other half of [`Session::take_ended`].
    pub fn end(&mut self, ok: bool, unsend: bool) {
        self.runner.run = Run::Ended { ok, unsend };
    }

    /// Where this session's run stands, for a surface that only draws it.
    pub fn run(&self) -> &Run {
        &self.runner.run
    }

    /// Change the agent, then put the brief back on it under `resolved`. One
    /// call: a brief armed on an agent other than the one in force is stale.
    pub fn rearm(
        &mut self,
        resolved: Arc<Resolved>,
        archive: Arc<dyn Archive>,
        retry: agent::Retry,
        executions: Option<Arc<crate::driver::background::Table>>,
        services: Option<Arc<crate::driver::services::Services>>,
        change: impl FnOnce(&mut Agent),
    ) {
        self.rearm_host(
            resolved,
            archive,
            retry,
            ArmHost {
                executions,
                services,
                team: None,
            },
            change,
        );
    }

    pub(crate) fn rearm_host(
        &mut self,
        mut resolved: Arc<Resolved>,
        archive: Arc<dyn Archive>,
        retry: agent::Retry,
        host: ArmHost,
        change: impl FnOnce(&mut Agent),
    ) {
        if let Some(table) = &host.executions {
            self.bind_inputs(table, host.services.as_ref());
        }
        let previous = self.checkout.resolved.models.clone();
        if !Arc::ptr_eq(&previous, &resolved.models) {
            previous.replace(&resolved.models);
            let source: Arc<dyn tool::Source> = resolved.models.clone();
            let patch = Arc::make_mut(&mut resolved);
            Arc::make_mut(&mut patch.brief)
                .registry
                .swap_source(&source, previous.clone());
            patch.models = previous;
            if self.checkout.resolved.subagent_models.is_some() {
                patch.subagent_models = self.checkout.resolved.subagent_models.clone();
            }
        }
        let agent = Arc::make_mut(&mut self.checkout.agent);
        change(agent);
        self.checkout.resolved = arm_with_team(
            agent,
            resolved,
            archive,
            retry,
            host.executions.clone(),
            host.team,
        );
        if let Some(table) = &host.executions {
            let host_impl: Arc<dyn mcp::Host> =
                if tool::Tier::Exec.under(self.checkout.resolved.ceiling) {
                    let ask: Arc<dyn ::execution::channel::Ask> =
                        Arc::new(crate::driver::background::Commands::new(table.clone()));
                    Arc::new(crate::core::mcp::McpHost::new(
                        ask,
                        self.root().to_path_buf(),
                        self.checkout.agent.clone(),
                        retry.idle,
                        self.id().to_owned(),
                    ))
                } else {
                    Arc::new(mcp::NoHost)
                };
            self.checkout.environment.mcp.set_host(host_impl);
        }
    }

    pub(in crate::core) fn bind_inputs(
        &mut self,
        table: &Arc<crate::driver::background::Table>,
        services: Option<&Arc<crate::driver::services::Services>>,
    ) {
        let ingress = table.bind_inputs(
            self.root().to_path_buf(),
            self.token(),
            self.messages(),
            self.queue().clone(),
        );
        if let Some(services) = services {
            services.bind(
                self.id(),
                ingress.clone(),
                self.role(),
                self.is_team_child(),
            );
        }
        self.state.ingress = Some(ingress);
    }

    /// The ingress background scripts and services submit through.
    pub(in crate::core) fn ingress(
        &self,
    ) -> Option<std::sync::Arc<crate::execution::ingress::Ingress>> {
        self.state.ingress.clone()
    }

    /// Replace what was decided where the agent holds none of it — the
    /// command table — without re-arming anything.
    pub(in crate::core) fn keep(&mut self, resolved: Arc<Resolved>) {
        self.checkout.resolved = resolved;
    }

    /// Where the session stands when it moved or was compacted since the
    /// prompt's files were last read; the first look only marks where things
    /// stand. Marked again by `prompt_files_read`, once they were read.
    pub(in crate::core) fn prompt_files_due(&mut self) -> Option<ReadAt> {
        let session = self.state.transcript.home()?;
        let compacted = session.entries().iter().rev().find_map(|e| match e {
            agent::session::Entry::Compaction { id, .. } => Some(*id),
            _ => None,
        });
        let now = (self.state.id.clone(), compacted);
        match &self.checkout.read_at {
            None => {
                self.checkout.read_at = Some(now);
                None
            }
            Some(was) if *was == now => None,
            Some(_) => Some(now),
        }
    }

    /// The prompt's files were read with the session standing `at`.
    pub(in crate::core) fn prompt_files_read(&mut self, at: ReadAt) {
        self.checkout.read_at = Some(at);
    }

    /// What this checkout and the config decide.
    pub fn resolved(&self) -> &Arc<Resolved> {
        &self.checkout.resolved
    }

    /// The tree this session's tools are confined to.
    pub fn workspace(&self) -> &tool::Workspace {
        &self.checkout.ctx.workspace
    }

    /// What a surface draws this session from: where it is, what it is doing, and
    /// what it is doing it under. One call rather than four reaches into it.
    pub fn snapshot(
        &self,
        model: &str,
        started: Option<std::time::Duration>,
        queued: usize,
    ) -> Snapshot {
        self.state.tally.snapshot(model, started, queued)
    }

    /// The transcript is unavailable while an execution owns it.
    pub fn session(&self) -> Option<&Chat> {
        self.state.transcript.home()
    }

    /// The ask nobody has answered, when a run left one open.
    pub fn last_ask(&self) -> Option<EntryId> {
        self.state.transcript.home().and_then(Chat::last_ask)
    }

    /// The checkout this session works in.
    pub fn root(&self) -> &Path {
        self.checkout.ctx.workspace.root()
    }

    /// The checkout's context, for what measures the tree between turns.
    pub fn ctx(&self) -> &Ctx {
        &self.checkout.ctx
    }

    /// The diff of each file the model has seen that changed on disk since,
    /// told once; see `pi_tools::drift`.
    pub fn drift(&self) -> Option<String> {
        pi_tools::drift::drift(&self.checkout.ctx)
    }

    /// The context runs start from. A run already going keeps its own copy.
    pub fn ctx_mut(&mut self) -> &mut Ctx {
        &mut self.checkout.ctx
    }

    /// The context an execution runs with: this session's, with the execution's own way out.
    pub fn ctx_for(&self, cancel: CancellationToken) -> Ctx {
        self.checkout.ctx.clone().with_cancel(cancel)
    }

    /// Semantic interactions belonging to the current conversation.
    pub fn messages(&self) -> crate::execution::messages::Messages {
        self.state.messages.clone()
    }

    /// Stop new input admission while preserving response and observation ports.
    pub(crate) fn close_inputs(&self) {
        if let Some(ingress) = &self.state.ingress {
            ingress.close();
        }
    }

    /// Pending operations submitted to this session.
    pub fn queue(&self) -> &crate::execution::queue::Queue {
        &self.state.queue
    }

    /// Stable identifier for this session.
    pub fn token(&self) -> u64 {
        self.token
    }

    /// The model this session's runs ask for.
    pub fn model(&self) -> &str {
        &self.checkout.agent.spec().model
    }

    /// The model as its endpoint names it, for a line to draw: the identity
    /// without the local provider prefix that only addresses it.
    pub fn model_name(&self) -> &str {
        self.checkout.agent.spec().wire_model()
    }

    /// The agent these runs go through, for what only it knows.
    pub fn agent(&self) -> &Agent {
        &self.checkout.agent
    }

    /// Mask credentials before sharing this session's text with the team.
    pub(in crate::core) fn team_redactor(&self) -> impl Fn(&str) -> String + use<> {
        let mut keys = self
            .environment()
            .config
            .connection_keys(self.agent().spec())
            .all;
        keys.retain(|key| !key.is_empty());
        let restorations = llm::mask::Restorations::default();
        move |text| restorations.redact(text, &keys)
    }

    /// What runs of this session report as they go.
    pub fn sender(&self) -> &Sender {
        &self.runner.events
    }

    /// What this session has been told and not yet heard.
    pub fn inbox(&mut self) -> &mut Receiver {
        &mut self.runner.inbox
    }

    /// The id this session's session is saved under.
    pub fn id(&self) -> &str {
        &self.state.id
    }

    /// When this session began, in seconds since the epoch.
    pub fn created(&self) -> u64 {
        self.state.created
    }

    /// The part this pi plays in a team, if a role was given.
    pub fn role(&self) -> Option<String> {
        self.state
            .role
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .name
            .clone()
    }

    /// True when the current role is an auto-assigned default member name.
    pub(in crate::core) fn is_default_role(&self) -> bool {
        self.state
            .role
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .default
    }

    /// Explicit role used to resolve agent presets and preset models.
    pub(in crate::core) fn preset_role(&self) -> Option<String> {
        self.state
            .role
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .preset()
    }

    pub fn set_role(&mut self, role: Option<String>) {
        self.set_role_with_source(role, false);
    }

    pub(in crate::core) fn set_role_with_source(&mut self, role: Option<String>, default: bool) {
        *self
            .state
            .role
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Role {
            name: role,
            default,
        };
    }

    pub(in crate::core) fn team_id_opt(&self) -> Option<&str> {
        self.state.team.as_deref()
    }

    /// What a row calls this session: the word the user gave it, else the
    /// title a model wrote from the first question.
    pub fn called(&self) -> Option<String> {
        self.title()
    }

    /// What this session is called, when anyone has named it.
    pub fn title(&self) -> Option<String> {
        self.state
            .title
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Write what a model called this session, or drop it.
    pub fn set_title(&mut self, title: Option<String>) {
        *self
            .state
            .title
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = title;
    }

    pub(in crate::core) fn set_team(&mut self, team: Option<String>) {
        self.state.team = team;
    }

    pub(in crate::core) fn is_team_child(&self) -> bool {
        self.state.team.is_some()
    }

    /// Why the transcript on disk is behind this one, while it is.
    pub fn unsaved(&self) -> Option<String> {
        self.state
            .unsaved
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// What the run in flight has cost, for the lines that say the run alone.
    pub fn tally(&self) -> &Tally {
        &self.state.tally
    }

    /// Count spend that was no run of its own past the row, so it adds to the
    /// session's total and to nothing the row attributes to a turn.
    pub fn pass_by_spend(&mut self) {
        self.state.tally.pass_by();
    }

    /// What this session has spent, counted at the wire: its runs, its
    /// compactions and the children and executions they started alike.
    pub fn spent(&self) -> Totals {
        self.checkout.agent.meter.read()
    }

    /// Fold an event into the tally. The loop's facts arrive here and nowhere
    /// else: what the meter cannot say of a run is only known from them.
    pub fn note(&mut self, event: &Event) {
        self.state.tally.on(event);
    }

    /// Start the run's count afresh, at the meter this session runs on.
    pub fn seed_meter(&mut self) {
        self.state.tally.seed(self.checkout.agent.meter.clone());
    }

    /// Lend the transcript to an execution for the length of its run.
    pub fn take_session(&mut self) -> Option<Chat> {
        match std::mem::replace(&mut self.state.transcript, Transcript::Lent(Arc::default())) {
            Transcript::Home(session) => Some(session),
            lent @ Transcript::Lent(_) => {
                self.state.transcript = lent;
                None
            }
        }
    }

    /// Take it back: the execution has finished, or never started. Whatever was
    /// filed for the screen while it was away lands here, in the order it was
    /// drawn — the transcript a rebuild reads has to hold the rows the screen
    /// was shown.
    pub fn return_session(&mut self, mut session: Chat) {
        let Transcript::Lent(held) = &mut self.state.transcript else {
            panic!("a session holds one transcript: a second would drop the first")
        };
        let held = std::mem::take(&mut *held.lock().unwrap());
        for held in held {
            self.state.filed = true;
            held.file(&mut session);
        }
        self.state.transcript = Transcript::Home(session);
    }

    /// The notes held for the run that has the transcript; `None` while it
    /// is home, where a note is filed at once.
    pub fn notes(&self) -> Option<Notes> {
        match &self.state.transcript {
            Transcript::Home(_) => None,
            Transcript::Lent(held) => Some(Notes(held.clone())),
        }
    }

    /// A line pi filed rather than the model: a command's note, read back
    /// with the rest of the transcript; held when a run has the transcript.
    ///
    /// Returns the id as `push_plain` does; `None` for a held note.
    pub fn push_note(&mut self, note: &str) -> Option<EntryId> {
        self.file(Held::Note(note.to_string()))
    }

    /// Plain text retained for the user, held when a run owns the transcript.
    ///
    /// Returns the id so a surface can tell it from what it has yet to show;
    /// `None` for a held row, filed later.
    pub fn push_plain(&mut self, text: &str) -> Option<EntryId> {
        self.file(Held::Plain(text.to_string()))
    }

    /// Keeps an agent report for the user without presentation markup.
    pub fn push_notice(&mut self, text: &str) -> Option<EntryId> {
        self.file(Held::Notice(text.to_string()))
    }

    fn file(&mut self, entry: Held) -> Option<EntryId> {
        match &mut self.state.transcript {
            Transcript::Home(session) => {
                self.state.filed = true;
                Some(entry.file(session))
            }
            Transcript::Lent(held) => {
                held.lock().unwrap().push(entry);
                None
            }
        }
    }
}

// What tests stage a session with, or read back off it, that nothing else may.
#[cfg(any(test, feature = "testing"))]
impl Session {
    pub fn held(&self) -> usize {
        match &self.state.transcript {
            Transcript::Home(_) => 0,
            Transcript::Lent(held) => held.lock().unwrap().len(),
        }
    }
}
