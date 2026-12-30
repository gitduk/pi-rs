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
pub(super) struct WorktreeOpened {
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
pub(super) type ReadAt = (String, Option<EntryId>);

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
struct Written {
    save: Save,
    spent: Totals,
    session: Chat,
    messages: crate::execution::messages::Snapshot,
}

/// Captured destination for an execution's writes; never follows another session.
#[derive(Clone)]
pub(crate) struct Save {
    _claim: Option<Arc<session::Claim>>,
    store: Store,
    root: std::path::PathBuf,
    id: String,
    model: String,
    title: Arc<Mutex<Option<String>>>,
    role: Arc<Mutex<Role>>,
    team: Option<String>,
    created: u64,
    unsaved: Arc<Mutex<Option<String>>>,
}

impl Save {
    pub(crate) fn of(session: &Session, store: &Store) -> Self {
        Self {
            _claim: session.state._claim.clone(),
            store: store.clone(),
            root: session.root().to_path_buf(),
            id: session.state.id.clone(),
            model: session.model().into(),
            title: session.state.title.clone(),
            role: session.state.role.clone(),
            team: session.state.team.clone(),
            created: session.state.created,
            unsaved: session.state.unsaved.clone(),
        }
    }

    pub(crate) fn write(
        &self,
        session: &Chat,
        messages: &crate::execution::messages::Snapshot,
        spent: Totals,
    ) -> anyhow::Result<()> {
        let title = self
            .title
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let saved_role = self
            .role
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .preset();
        let header = session::Header {
            id: &self.id,
            model: &self.model,
            title: title.as_deref(),
            role: saved_role.as_deref(),
            created: self.created,
            spent,
        };
        let saved = self
            .store
            .save_with_team(
                &self.root,
                header,
                session,
                self.team.as_deref(),
                |tx, at| messages.write_in(tx, at),
            )
            .and_then(|at| messages.committed(&at));
        self.record(saved)
    }

    pub(crate) fn write_messages(
        &self,
        messages: &crate::execution::messages::Snapshot,
    ) -> anyhow::Result<()> {
        let at = self.store.path_of(&self.root, &self.id);
        let saved = match at.recorded() {
            Ok(true) => messages.save(&at),
            Ok(false) => return self.write(&Chat::new(), messages, Totals::default()),
            Err(error) => Err(error),
        };
        self.record(saved)
    }

    fn record(&self, saved: anyhow::Result<()>) -> anyhow::Result<()> {
        *self
            .unsaved
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            saved.as_ref().err().map(|e| format!("{e:#}"));
        if let Err(e) = &saved {
            tracing::warn!(target: "pi::session", id = %self.id, error = %format!("{e:#}"), "transcript not saved");
        }
        saved
    }
}

impl Written {
    fn of(session: &Session, store: &Store) -> Option<Self> {
        let chat = session.state.transcript.home()?;
        Some(Self {
            save: Save::of(session, store),
            session: chat.clone(),
            spent: session.spent(),
            messages: session.state.messages.snapshot(),
        })
    }

    fn run(&self) -> anyhow::Result<()> {
        self.save.write(&self.session, &self.messages, self.spent)
    }
}

// What is running on the session, and the channel its events arrive on.
struct Runner {
    run: Run,
    // Where this session's runs post what they are doing. One channel per session,
    // so an event needs no label to say which screen it belongs on.
    events: Sender,
    // The other end, drained by the surface into this session's view whether or
    // not it is in front.
    inbox: Receiver,
}

/// Arm an agent for one checkout: hang the subagent tool on the brief, put
/// that brief on the agent, and hand back the bundle the session keeps.
///
/// One place a brief is assembled, so startup, a reload and an opened
/// checkout arm an agent the same way.
pub fn arm(
    agent: &mut Agent,
    resolved: Arc<Resolved>,
    archive: Arc<dyn Archive>,
    retry: agent::Retry,
    executions: Option<Arc<crate::driver::background::Table>>,
) -> Arc<Resolved> {
    arm_with_team(agent, resolved, archive, retry, executions, None)
}

pub(crate) fn arm_with_team(
    agent: &mut Agent,
    resolved: Arc<Resolved>,
    archive: Arc<dyn Archive>,
    retry: agent::Retry,
    executions: Option<Arc<crate::driver::background::Table>>,
    team: Option<super::team::TeamBridge>,
) -> Arc<Resolved> {
    let mut resolved = resolved;
    // The tools hung on below were not there when `resolve` read the script
    // directories, so a name one of them holds is a script's: it keeps it and
    // the built-in waits behind it, returning when the script releases it.
    let mut said = Vec::new();
    let executions =
        executions.map(|table| Arc::new(crate::driver::background::Commands::new(table)));
    // Hooks ask where executions are kept, a child's gates as the session's do.
    let ask: Arc<dyn ::execution::channel::Ask> = match &executions {
        Some(executions) => executions.clone(),
        None => Arc::new(::execution::channel::NoOne),
    };
    let mut brief = resolved.brief.clone();
    Arc::make_mut(&mut brief).hooks = resolved.hooks.arm(ask.clone(), resolved.shelf.clone());
    let mut subagent = Subagent::prompted(
        agent,
        brief.clone(),
        archive,
        &resolved.prompt_files.prompt("subagent"),
        &resolved.standing,
        retry,
    )
    .with_tools(Arc::new(|_, registry| super::shells::foreground(registry)));
    if let Some(executions) = &executions {
        subagent = subagent.with_background(executions.clone());
    }
    if let Some(models) = &resolved.subagent_models {
        subagent = subagent.with_models(models.clone());
    }
    if let Some(shelf) = &resolved.shelf {
        subagent = subagent.with_skills(shelf.clone());
    }
    subagent = subagent.with_agents(
        resolved
            .local_agents
            .as_ref()
            .unwrap_or(&resolved.agents)
            .clone(),
    );
    // Changed from here on a fresh `Arc`, since the child holds this one: it
    // runs on the registry it came from, and only the session's copy carries the tool.
    offer_builtin(Arc::make_mut(&mut brief), Arc::new(subagent), &mut said);
    if executions.is_some() {
        let patch = Arc::make_mut(&mut brief);
        if let Some(bridge) = &team {
            offer_builtin(
                patch,
                Arc::new(super::team::HandoffTool::new(bridge.clone(), &resolved)),
                &mut said,
            );
        }
        offer_coordination(
            patch,
            Arc::new(super::ask::AskUser::new(ask.clone()).with_team(team.clone())),
            &mut said,
        );
        offer_coordination(
            patch,
            Arc::new(super::peers::Peers::with_bridge(team.clone())),
            &mut said,
        );
        offer_coordination(
            patch,
            Arc::new(super::unread::Unread::with_bridge(team.clone())),
            &mut said,
        );
    }

    // A surface's row, but the layout it takes is a file: a headless run may
    // set it for the screen that opens next.
    offer_coordination(
        Arc::make_mut(&mut brief),
        Arc::new(super::statusline::Statusline),
        &mut said,
    );

    // The session's copy only, as with the subagent: a child cannot reach the
    // session its prompt would come back to.
    if let Some(ref executions) = executions
        && tool::Tier::Exec.under(resolved.ceiling)
    {
        let patch = Arc::make_mut(&mut brief);
        let shell = Arc::new(
            pi_tools::bash::Bash::new(executions.clone()).with_controls(executions.clone()),
        );
        offer_builtin(patch, shell.clone(), &mut said);
        for dir in &resolved.scripts {
            let held: Arc<dyn tool::Source> = dir.clone();
            let swapped = (patch.registry)
                .swap_source(&held, Arc::new(dir.with_shell(shell.clone(), ask.clone())));
            debug_assert!(swapped, "a script dir the brief never read");
        }
    }
    if executions.is_some()
        && let Some(names) = &resolved.role_tools
        && let Some(note) = crate::core::resolve::missing_role_tools(&brief.registry, names)
    {
        said.push(note);
    }
    agent.apply(brief);
    // Re-armed as often as the config or the execution table moves; the same
    // script is skipped every time, so the note is kept once.
    for line in said {
        if !resolved.notes.contains(&line) {
            Arc::make_mut(&mut resolved).notes.push(line);
        }
    }
    resolved
}

// Offered after the scripts are read, yet it keeps its name over them. Say
// so here, where the name is known, rather than in resolve.
fn offer_builtin(brief: &mut agent::Briefing, tool: Arc<dyn tool::Tool>, said: &mut Vec<String>) {
    offer_with(brief, tool, said, tool::Registry::offer);
}

fn offer_coordination(
    brief: &mut agent::Briefing,
    tool: Arc<dyn tool::Tool>,
    said: &mut Vec<String>,
) {
    offer_with(brief, tool, said, tool::Registry::offer_coordination);
}

fn offer_with(
    brief: &mut agent::Briefing,
    tool: Arc<dyn tool::Tool>,
    said: &mut Vec<String>,
    insert: fn(&mut tool::Registry, Arc<dyn tool::Tool>) -> bool,
) {
    let name = tool.name().to_string();
    let shadows = brief.registry.sourced_holds(&name);
    if insert(&mut brief.registry, tool) && shadows {
        said.push(format!(
            "tool skipped — script {name}: the name is taken by the built-in"
        ));
    }
}

/// The half of a session the config decides, for tests that build one directly —
/// the one fixture, since a session cannot be opened without it.
#[cfg(any(test, feature = "testing"))]
pub fn a_resolved(standing: &str) -> Arc<Resolved> {
    Arc::new(Resolved {
        retry: agent::Retry::default(),
        brief: Arc::new(agent::Briefing {
            registry: pi_tools::builtin(),
            system: String::new(),
            summarize: agent::compaction::SUMMARIZE.to_string(),
            effort: llm::request::Effort::Off,
            approver: Arc::new(agent::Ceiling(tool::Tier::Exec)),
            hooks: Arc::new(agent::NoHooks),
        }),
        prompt_blocks: Vec::new(),
        hooks: Default::default(),
        subagent_models: None,
        agents: Vec::new(),
        local_agents: None,
        role_tools: None,
        models: Arc::new(super::models::Models::new(&Default::default())),
        standing: standing.into(),
        ceiling: tool::Tier::Exec,
        commands: Arc::new(Vec::new()),
        watched: Vec::new(),
        catalog_generation: Default::default(),
        scripts: Vec::new(),
        prompt_files: Default::default(),
        shelf: None,
        shelf_seen: 0,
        notes: Vec::new(),
        system: None,
        prompts: Vec::new(),
        endpoint: None,
        mcp: Vec::new(),
        project: Vec::new(),
    })
}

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
        self.checkout.resolved =
            arm_with_team(agent, resolved, archive, retry, host.executions, host.team);
    }

    pub(super) fn bind_inputs(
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
    pub(super) fn ingress(&self) -> Option<std::sync::Arc<crate::execution::ingress::Ingress>> {
        self.state.ingress.clone()
    }

    /// Replace what was decided where the agent holds none of it — the
    /// command table — without re-arming anything.
    pub(super) fn keep(&mut self, resolved: Arc<Resolved>) {
        self.checkout.resolved = resolved;
    }

    /// Where the session stands when it moved or was compacted since the
    /// prompt's files were last read; the first look only marks where things
    /// stand. Marked again by `prompt_files_read`, once they were read.
    pub(super) fn prompt_files_due(&mut self) -> Option<ReadAt> {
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
    pub(super) fn prompt_files_read(&mut self, at: ReadAt) {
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
    pub(super) fn team_redactor(&self) -> impl Fn(&str) -> String + use<> {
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
    pub(super) fn is_default_role(&self) -> bool {
        self.state
            .role
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .default
    }

    /// Explicit role used to resolve agent presets and preset models.
    pub(super) fn preset_role(&self) -> Option<String> {
        self.state
            .role
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .preset()
    }

    pub fn set_role(&mut self, role: Option<String>) {
        self.set_role_with_source(role, false);
    }

    pub(super) fn set_role_with_source(&mut self, role: Option<String>, default: bool) {
        *self
            .state
            .role
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Role {
            name: role,
            default,
        };
    }

    pub(super) fn team_id_opt(&self) -> Option<&str> {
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

    pub(super) fn set_team(&mut self, team: Option<String>) {
        self.state.team = team;
    }

    pub(super) fn is_team_child(&self) -> bool {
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

impl Core {
    /// Initialize interaction history before publishing a session's input endpoint.
    pub fn restore_messages(&mut self) -> anyhow::Result<()> {
        for session in self.sessions.all_mut() {
            anyhow::ensure!(
                !session.is_running()
                    && session.queue().is_empty()
                    && session.state.ingress.is_none(),
                "cannot restore message history after serving starts"
            );
            let path = self.store.path_of(session.root(), session.id());
            session.state.messages = crate::execution::messages::Messages::load(
                message::SessionId::new(session.id().to_owned())?,
                &path,
            )?;
        }
        Ok(())
    }

    /// Take a session out by its token, and its session record with it: a run
    /// that saved after its checkout went must not outlive it on disk.
    ///
    /// The token is what names a session here, not its place in the list: a place
    /// moves as its neighbours go, and a surface holding one would take out
    /// somebody else's session. `None` for the session in front, and for one gone.
    pub fn remove_session(&mut self, token: u64) -> Option<Session> {
        let session = self.take_session(token)?;
        let _ = self.store.remove(session.root(), session.id());
        Some(session)
    }

    pub(super) fn take_session(&mut self, token: u64) -> Option<Session> {
        let session = self.sessions.take(token)?;
        super::dial::forget_session(session.id());
        session.close_inputs();
        if let Some(services) = &self.services {
            services.unbind(session.id());
        }
        Some(session)
    }
    /// Save the transcript, on disk before this returns: what a move, a rewind
    /// or a name depends on being written.
    pub fn save(&mut self) -> anyhow::Result<()> {
        self.save_session(self.sessions.front())
    }
    /// The same for a session that is not in front: a run that ended out of sight
    /// still has to reach disk, and it is not the screen's turn that decides.
    pub fn save_session(&mut self, at: usize) -> anyhow::Result<()> {
        let Some(written) = self.written_at(at) else {
            return Ok(());
        };
        // Written there, waited for here: one writer for every transcript, so a
        // save that follows a rename lands after the one the turn started.
        crate::core::saves::now(move || written.run())
    }

    /// File the proposed role and its note before changing the live preset or roster.
    pub(super) fn save_role_change(
        &mut self,
        role: Option<String>,
        note: &str,
    ) -> Result<(), String> {
        let team = role.as_ref().map(|_| self.team_id());
        if let Some(mut written) = Written::of(self.session(), &self.store) {
            written.save.role = Arc::new(Mutex::new(Role {
                name: role.clone(),
                default: false,
            }));
            written.save.team = team.clone();
            written.save.unsaved = Arc::default();
            written.session.push_note(note.to_owned());
            let chat = super::saves::now(move || written.run().map(|()| written.session))
                .map_err(|e| super::not_saved(&e))?;
            let state = &mut self.session_mut().state;
            state.transcript = Transcript::Home(chat);
            state.filed = false;
        } else {
            // The active run files held notes when it returns the transcript.
            self.session_mut().push_note(note);
        }
        self.session_mut().set_team(team);
        self.grant_role(role);
        Ok(())
    }

    /// Keep membership in memory and on disk in sync if the write fails.
    pub(super) fn save_membership(
        &mut self,
        at: usize,
        team: Option<String>,
    ) -> Result<(), String> {
        let previous = std::mem::replace(&mut self.sessions.at_mut(at).state.team, team);
        self.save_session(at).map_err(|e| {
            self.sessions.at_mut(at).set_team(previous);
            super::not_saved(&e)
        })
    }

    /// The save a turn ends with: the same write, handed to the saver thread.
    ///
    /// A turn is worth keeping even when it was interrupted, so this runs after
    /// every one — and serializing and syncing megabytes on the frame loop is a
    /// hitch the reader sees. Nothing waits for it here; a failure reaches the
    /// bar and `/status` through `Session::unsaved`.
    pub fn save_session_behind(&mut self, at: usize) {
        let Some(written) = self.written_at(at) else {
            return;
        };
        crate::core::saves::behind(move || {
            let _ = written.run();
        });
    }

    fn written_at(&mut self, at: usize) -> Option<Written> {
        let session = self.sessions.all_mut().get_mut(at)?;
        let written = Written::of(session, &self.store)?;
        session.state.filed = false;
        Some(written)
    }
    /// Save every session holding rows filed since its last save; one nothing
    /// was filed in stays as it is on disk, or off it.
    ///
    /// Waited for, unlike a turn's own save: this runs where the run is ending
    /// or the session is leaving, and nothing after it can retry.
    pub fn save_filed(&mut self) {
        for at in 0..self.sessions.len() {
            if self.sessions[at].state.filed {
                let _ = self.save_session(at);
            }
        }
    }
    /// Rewind the conversation to an entry and write the shorter transcript
    /// back.
    ///
    /// The entry decides which of the two it is; a stale pick falls
    /// through to removing nothing. A failed write still rewound: the
    /// outcome comes back beside the error, so an unsent prompt is not lost.
    pub fn rewind_to(&mut self, entry: agent::session::EntryId) -> (Rewound, anyhow::Result<()>) {
        // A rewind is refused while a run has the transcript, so this is the
        // idle path; without it there is nothing to go back through.
        let Some(session) = self.sessions.ahead_mut().state.transcript.home_mut() else {
            return (Rewound::Nothing, Ok(()));
        };
        let unsent = session.unsent_text(entry);
        let sources = session
            .entries()
            .iter()
            .skip_while(|e| e.id() != entry)
            .filter_map(|e| e.prompt())
            .flat_map(|p| &p.context);
        let withdrawn = self.team.withdraw(sources);
        let removed = match unsent {
            Some(_) => session.rollback_before(entry),
            None => session.rollback_to(entry),
        };
        if removed == 0 {
            return (Rewound::Nothing, Ok(()));
        }
        let mut saved = self.save();
        if withdrawn
            && self.naming
            && let Err(why) = self.save_team()
        {
            saved = Err(match saved {
                Ok(()) => anyhow::anyhow!("{why}"),
                Err(e) => anyhow::anyhow!("{e:#} / {why}"),
            });
        }
        let outcome = match unsent {
            Some(text) => Rewound::Unsent(text),
            None => Rewound::Kept,
        };
        (outcome, saved)
    }
    // Replace the conversation and spill namespace together.
    fn becomes(&mut self, state: SessionState) {
        let old_id = self.session().id().to_owned();
        if state.id != old_id {
            super::dial::forget_session(&old_id);
        }
        if let Some(services) = &self.services {
            services.unbind(&old_id);
        }
        let session = self.session_mut();
        session.close_inputs();
        session.state = state;
        // The old session's views are not the new one's, and binding only adds
        // the views a session left: drop these before it reads back its own.
        session.checkout.ctx.viewed = Default::default();
        session.checkout.ctx = session
            .checkout
            .ctx
            .clone()
            .with_session(&session.state.id, pi_store::spill_root());
        let resolved = self.session().resolved().clone();
        let archive = self.archive(self.session().root().to_path_buf());
        let retry = resolved.retry;
        let host = self.arm_host();
        self.session_mut()
            .rearm_host(resolved, archive, retry, host, |agent| {
                // Detached children retain the meter belonging to their original session.
                agent.meter = Arc::default();
            });
        tracing::debug!(target: "pi::session", session = self.session().id(), "session selected");
    }
    // The session being left has to survive the switch, or it is thrown
    // away: saved first, and the switch refused when that fails. An empty
    // one with nothing filed since its last save has nothing to keep; a run
    // in flight saves its own.
    pub(super) fn leave(&mut self, what: &str) -> Result<(), String> {
        let state = &self.session().state;
        let keep = state
            .transcript
            .home()
            .is_some_and(|s| state.filed || !s.is_empty());
        if !keep {
            return Ok(());
        }
        self.save().map_err(|e| {
            let why = refused(what, e);
            format!("still on this session — {}", super::not_saved(&why))
        })
    }
    /// `/new`: leave the session in front for a fresh one on a fresh team,
    /// refused when the one being left cannot be saved.
    pub(super) fn new_session(&mut self) -> Result<String, String> {
        self.leave("new")?;
        let said = self.clear_team()?;
        let had_role = self.session().role().is_some();
        self.fresh_session_with_role(None);
        if had_role {
            let notes = self.apply_role();
            self.note_resolved(notes);
        }
        Ok(said)
    }

    // Fresh, unnamed session; the old transcript stays on disk. Says nothing:
    // the rebuilt screen is already empty and the id is the surface's business.
    pub(super) fn fresh_session(&mut self) {
        let role = self.session().role();
        self.fresh_session_with_role(role);
    }

    fn fresh_session_with_role(&mut self, role: Option<String>) {
        let id = session::new_id();
        let claim = self.store.claim(self.session().root(), &id).ok();
        self.becomes(SessionState::new(
            id,
            session::now(),
            Some(Chat::default()),
            None,
            role,
            claim,
            None,
        ));
    }
    // Take a stored transcript as the running one — entries, title and id.
    // Parting with what is being left is the caller's; they differ on when.
    fn adopt_session(
        &mut self,
        stored: Stored,
        claim: session::Claim,
    ) -> Result<Vec<String>, String> {
        self.adopt_session_in(stored, claim, true)
    }

    pub(super) fn adopt_session_in(
        &mut self,
        stored: Stored,
        claim: session::Claim,
        resolve_role: bool,
    ) -> Result<Vec<String>, String> {
        let was_preset = self.session().preset_role();
        let (id, title, role, created) = (
            stored.id.clone(),
            stored.title.clone(),
            stored.role.clone(),
            stored.created,
        );
        let messages = crate::execution::messages::Messages::load(
            message::SessionId::new(id.clone()).map_err(|e| refused("resume", e.into()))?,
            &self.store.path_of(self.session().root(), &id),
        )
        .map_err(|e| refused("resume", e))?;
        let spent = stored.spent;
        let member = self.team.member_for_session(&id).cloned();
        let (role, default_role, team) = match member {
            Some(m) => (Some(m.role), m.default_role, Some(self.team_id())),
            None => (role, false, None),
        };
        let kept =
            pi_store::statusline::Shown::read(&self.store.session_dir(self.session().root(), &id));
        let mut state = SessionState::new(
            id,
            created,
            Some(stored.into_session()),
            title,
            role,
            Some(claim),
            kept,
        );
        if default_role {
            state
                .role
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .default = true;
        }
        state.team = team;
        state.messages = messages;
        // Only detach once the replacement has been fully validated.
        if self.team.contains(self.session().id()) && !self.team_store.read_only() {
            let was_id = self.session().id().to_owned();
            self.save_membership(self.sessions.front(), None)?;
            self.team_event(super::team::Event::Leave(was_id));
        }
        self.becomes(state);
        self.session().checkout.agent.meter.reset(spent);
        let mut notes = if resolve_role && self.session().preset_role() != was_preset {
            self.apply_role()
        } else {
            Vec::new()
        };
        // The id (timestamp+pid) is nothing to read; only a title is worth a
        // line.
        if let Some(title) = self
            .session()
            .state
            .title
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_deref()
        {
            notes.insert(0, format!("resumed “{title}”"));
        }
        Ok(notes)
    }
    /// `/mv`: the conversation in front carries on in `dir`, and all the tree
    /// decides is decided again there; whole or not at all.
    pub(super) fn move_to(&mut self, dir: &str) -> Result<Step, String> {
        let from = self.session().root().to_path_buf();
        let failed = |e: anyhow::Error| format!("not moved — {}", refused("mv", e));
        let target = match dir.strip_prefix('~') {
            Some(rest) if rest.is_empty() || rest.starts_with('/') => {
                let home = crate::core::instructions::home()
                    .ok_or_else(|| failed(anyhow::anyhow!("$HOME is not set")))?;
                home.join(rest.trim_start_matches('/'))
            }
            _ => from.join(dir),
        };
        let settings = Settings::load(self.pinned.config.as_deref(), &target).map_err(failed)?;
        let config = settings.config().map_err(failed)?;
        let ws = tool::Workspace::new(&target)
            .and_then(|ws| crate::core::resolve::fence(ws, &config, &self.pinned))
            .map_err(|e| failed(anyhow::anyhow!("{}: {e}", target.display())))?;
        let to = ws.root().to_path_buf();
        if to == from {
            return Ok(Step::Notice(format!("already in {}", to.display())));
        }
        if self.team_active() && super::worktree::main_root(&to) != self.team_root {
            return Err("cannot move a team conversation to another repository".into());
        }
        let Some(empty) = self.session().session().map(|s| s.is_empty()) else {
            return Err("a run has the transcript — wait for it to end".into());
        };
        // Filed under the root it was written in before anything moves.
        if !empty {
            self.save().map_err(failed)?;
        }

        let locks = self.file_locks_at(&to);
        let mut said = self.adopt(config, ws, Some(settings), None)?;
        // Built, not kept: a `Ctx`'s tables key on absolute paths in one tree.
        let id = self.session().state.id.clone();
        let ws = self.session().ctx().workspace.clone();
        let mut ctx = Ctx::new(ws).with_session(&id, pi_store::spill_root());
        if let Some(locks) = locks {
            ctx = ctx.with_file_locks(locks);
        }
        *self.session_mut().ctx_mut() = ctx;

        // The record follows under the same id, with its artifacts and children.
        let messages = self.session().messages();
        let previous_archive = messages.detach_archive();
        self.session_mut().state.reclaim(None);
        let claim = if self.store.filed(&from, &id) {
            match self.store.relocate(&to, &id) {
                Ok(claim) => Some(claim),
                Err(e) => {
                    tracing::warn!(target: "pi::session", error = %e, "the session record did not move");
                    said.push(format!("its record stays under {} — {e:#}", from.display()));
                    self.store.claim(&to, &id).ok()
                }
            }
        } else {
            self.store.claim(&to, &id).ok()
        };
        self.session_mut().state.reclaim(claim);
        if let Some(previous) = previous_archive {
            let moved = self.store.path_of(&to, &id);
            let path = if moved.exists() { &moved } else { &previous };
            messages.attach_archive(path).map_err(failed)?;
        }
        tracing::debug!(target: "pi::session", session = %id, workspace = %to.display(), "session moved");
        if let Some(executions) = self.executions.clone() {
            let services = self.services.clone();
            executions.rehome(&from, &to, &id);
            self.session_mut()
                .bind_inputs(&executions, services.as_ref());
        }
        // Earlier calls name paths against the old root; nothing rewrites them.
        self.session_mut().push_note(&format!(
            "The workspace moved from {} to {}: relative paths earlier in this \
             conversation are relative to {}.",
            from.display(),
            to.display(),
            from.display()
        ));
        said.insert(0, format!("now in {}", to.display()));
        if self.team.contains(&id) {
            self.join_member(self.sessions.front())?;
        }
        Ok(Step::Moved(crate::input::notice(said)))
    }
    /// Record startup notes on the front session before the surface renders its banner.
    pub fn note_resolved(&mut self, notes: impl IntoIterator<Item = String>) {
        let mut notes = notes.into_iter().peekable();
        if notes.peek().is_some() {
            Arc::make_mut(&mut self.session_mut().checkout.resolved)
                .notes
                .extend(notes);
        }
    }

    /// Equip the active one-shot session with a foreground shell and report any
    /// role-requested tool still missing afterward.
    pub fn arm_foreground_shell(&mut self) -> Option<String> {
        let session = self.session_mut();
        let agent = Arc::make_mut(&mut session.checkout.agent);
        let patch = Arc::make_mut(&mut agent.brief);
        patch.registry = super::shells::foreground(std::mem::take(&mut patch.registry));
        session
            .checkout
            .resolved
            .role_tools
            .as_deref()
            .and_then(|names| super::resolve::missing_role_tools(&patch.registry, names))
    }

    pub(super) fn open_session(&mut self, ws: tool::Workspace, like: usize) -> Result<(), String> {
        self.open_session_with_role(ws, like, None)
    }

    // Open a workspace as a new session in front, on session `like`'s agent; whole
    // or not at all. Which session it takes up is the caller's.
    pub(super) fn open_session_with_role(
        &mut self,
        ws: tool::Workspace,
        like: usize,
        role: Option<&str>,
    ) -> Result<(), String> {
        let root = ws.root().to_path_buf();
        let failed = |e| format!("nothing opened — {}", refused("session", e));
        let settings = Settings::load(self.pinned.config.as_deref(), &root).map_err(failed)?;
        let config = settings.config().map_err(failed)?;
        let config = self
            .catalog
            .enrich(&settings, &self.pinned, config)
            .map_err(failed)?;
        let ws = crate::core::resolve::fence(ws, &config, &self.pinned)
            .map_err(|e| failed(anyhow::anyhow!(e)))?;
        let mcp = super::mcp::Live::default();
        let mut resolved = crate::core::resolve::resolve(
            &self.pinned,
            &ws,
            &config,
            &settings,
            None,
            self.surface,
            &mcp,
            role,
        )
        .map_err(failed)?;
        let ws = ws.with_fenced(!matches!(resolved.ceiling, tool::Tier::Exec));
        resolved.catalog_generation = self.catalog.generation();

        // The model travels; what the root decides does not. A switch changes
        // workspaces, and which model is answering was a decision made elsewhere.
        let agent = &self.sessions[like].checkout.agent;
        let archive = self.archive(root.clone());
        let mut ag = (**agent).clone();
        // Before `arm`, which hands the meter on to the subagent it builds.
        ag.meter = Arc::default();
        let (replacement, notes) =
            super::dial::replacement(&self.pinned, &config, &ag.spec().model);
        resolved.notes.extend(notes);
        if let Some(dialled) = replacement {
            ag.retarget(dialled.transport, dialled.spec);
        }
        let retry = crate::core::retry(&config);
        let writer = crate::core::dial::summary_writer(&self.pinned, &config).map_err(failed)?;
        ag.compactor = Arc::new(agent::Summarizing::new(writer, retry.idle));
        let resolved = arm_with_team(
            &mut ag,
            Arc::new(resolved),
            archive,
            retry,
            self.executions.clone(),
            self.runtime.team_bridge(),
        );

        // Built, not cloned from the session being left: a `Ctx`'s tables key on
        // absolute paths in one tree, and none of that session's describe this.
        // Share `FileLocks` with any open session already in the same workspace.
        let mut ctx = tool::Ctx::new(ws);
        if let Some(locks) = self.file_locks_at(&root) {
            ctx = ctx.with_file_locks(locks);
        }
        mcp.sync(&config, &root);
        let environment = super::environment::Environment::new(
            Arc::new(config),
            settings,
            resolved.commands.clone(),
            mcp,
        );
        self.sessions.push_ahead(Session::opened(Opening::new(
            Arc::new(ag),
            resolved,
            ctx,
            environment,
        )));
        if let Some(table) = self.executions.clone() {
            let services = self.services.clone();
            self.session_mut().bind_inputs(&table, services.as_ref());
        }
        if let Some(notes) = self.refresh_model_config() {
            Arc::make_mut(&mut self.session_mut().checkout.resolved)
                .notes
                .extend(notes);
        }
        self.in_force();
        Ok(())
    }

    fn file_locks_at(&self, root: &Path) -> Option<tool::FileLocks> {
        self.session_at(root)
            .map(|existing| self.sessions[existing].ctx().file_locks.clone())
    }

    pub(super) fn refresh_front(&mut self) -> String {
        let notes = self.refresh_config().unwrap_or_default();
        self.in_force();
        crate::input::notice(notes)
    }

    /// Open a session in the current workspace on a fresh session. A name
    /// labels it as its title, never a role; why it is being opened is the
    /// caller's.
    pub(super) fn open_named_session(&mut self, name: Option<&str>) -> Result<(), String> {
        let title = match name.map(str::trim) {
            None => None,
            Some(raw) => {
                let trimmed = raw.strip_prefix('@').unwrap_or(raw).trim();
                if trimmed.is_empty() {
                    return Err(refused(
                        "session",
                        anyhow::anyhow!("a name cannot be empty"),
                    ));
                }
                Some(trimmed.to_string())
            }
        };
        self.leave("session")?;
        let ws = self.session().workspace().clone();
        self.open_session_with_role(ws, self.sessions.front(), None)?;
        self.fresh_session_with_role(None);
        if let Some(title) = title {
            self.session_mut().set_title(Some(title));
        }
        Ok(())
    }

    /// Enter (or create) `name`'s worktree relative to `origin` and switch to
    /// or open a session in it. When `set_role` is true and the checkout is a
    /// linked worktree whose active session has no role yet, assign `@tree.name`.
    pub(super) fn open_worktree_session(
        &mut self,
        origin: &std::path::Path,
        name: &str,
        set_role: bool,
    ) -> Result<WorktreeOpened, String> {
        let tree = Self::session_tree(origin, name, set_role)?;
        let ws = tool::Workspace::new(&tree.path).map_err(|e| {
            crate::input::refused("session", anyhow::anyhow!("{}: {e}", tree.path.display()))
        })?;
        let check_role = |role: Option<&str>| -> Result<(), String> {
            if set_role
                && let Some(existing) = role
                && existing != name
            {
                return Err(format!(
                    "worktree {name} already has role @{existing}, cannot join as @{name}"
                ));
            }
            Ok(())
        };
        let already_here = ws.root() == self.session().root();
        let (opened, mut notes) = if already_here && set_role && self.session().role().is_none() {
            self.open_session_with_role(ws, self.sessions.front(), Some(name))?;
            self.fresh_session_with_role(None);
            (true, Vec::new())
        } else if already_here {
            check_role(self.session().role().as_deref())?;
            (false, Vec::new())
        } else {
            self.leave("session")?;
            if let Some(i) = self.session_at(ws.root()) {
                check_role(self.sessions[i].role().as_deref())?;
                self.sessions.show(i);
                let reload = self.refresh_front();
                let notes = (!reload.is_empty()).then_some(reload).into_iter().collect();
                (false, notes)
            } else {
                let saved = self.store.take_latest(ws.root()).inspect_err(|e| {
                    tracing::debug!(target: "pi::session", error = %e, "no session to resume in this workspace");
                }).ok();
                let stored_role = saved
                    .as_ref()
                    .and_then(|(stored, _)| stored.role.as_deref());
                check_role(stored_role)?;
                let target = stored_role.or(set_role.then_some(tree.name.as_str()));
                self.open_session_with_role(ws, self.sessions.front(), target)?;
                let mut notes = Vec::new();
                if let Some((stored, claim)) = saved {
                    let had_role = stored.role.is_some();
                    notes = self
                        .adopt_session_in(stored, claim, false)
                        .unwrap_or_else(|why| {
                            self.fresh_session();
                            vec![why]
                        });
                    if had_role && self.session().role().is_some() {
                        notes.extend(self.apply_role_model());
                    }
                } else {
                    self.fresh_session();
                }
                (true, notes)
            }
        };
        let role = self.assign_worktree_role(&tree, set_role, opened, &mut notes);
        Ok(WorktreeOpened {
            tree,
            role,
            opened,
            already_here,
            notes,
        })
    }

    fn session_tree(
        origin: &Path,
        name: &str,
        set_role: bool,
    ) -> Result<super::worktree::Tree, String> {
        let tree = super::worktree::enter(origin, name)
            .map_err(|e| crate::input::refused("session", e))?;
        if set_role && tree.main {
            return Err(format!(
                "cannot isolate @{name}: {name} names the main checkout"
            ));
        }
        Ok(tree)
    }

    fn assign_worktree_role(
        &mut self,
        tree: &super::worktree::Tree,
        set_role: bool,
        pre_resolved: bool,
        notes: &mut Vec<String>,
    ) -> Option<String> {
        if !set_role {
            return self.session().role();
        }
        if let Some(existing) = self.session().role() {
            return Some(existing);
        }
        let role = tree.name.clone();
        self.grant_role(Some(role.clone()));
        self.push_role_note(&role);
        if pre_resolved {
            notes.extend(self.apply_role_model());
        } else {
            notes.extend(self.apply_role());
        }
        Some(role)
    }

    /// Reuse a local role or open its preset against `team_root`. The caller restores focus.
    pub(super) fn open_role_session(
        &mut self,
        role: &str,
        initiator: Option<u64>,
    ) -> Result<super::team::LocalTarget, String> {
        use super::team::LocalTarget;
        self.default_initiator(initiator, role)?;
        if let Some(at) = self.local_role(role, None) {
            self.join_member_from(at, initiator)?;
            return Ok(LocalTarget::existing(&self.sessions[at]));
        }
        let preset = self
            .team_agents()
            .into_iter()
            .find(|a| a.name == role)
            .ok_or_else(|| format!("no active session or agent preset named @{role}"))?;
        // A worktree selects the files for a new role. The current session
        // and unrelated archives in that directory keep their own histories.
        let root = if preset.workspace == subagent::WorkspaceMode::Worktree {
            Self::session_tree(&self.team_root, role, true)?.path
        } else {
            self.team_root.clone()
        };
        let ws = tool::Workspace::new(&root)
            .map_err(|e| refused("session", anyhow::anyhow!("{}: {e}", root.display())))?;
        let caller = self.session().token();
        let like = self.first_team_member().unwrap_or(self.sessions.front());
        self.open_session_with_role(ws, like, Some(role))?;
        let token = self.session().token();
        let opened = self
            .session()
            .resolved()
            .agents
            .iter()
            .find(|a| a.name == role);
        let result = if opened != Some(&preset) {
            Err(format!(
                "preset @{role} changed while opening the session — reload and try again"
            ))
        } else {
            self.fresh_session_with_role(Some(role.to_string()));
            self.push_role_note(role);
            let _ = self.apply_role_model();
            self.join_member_from(self.sessions.front(), initiator)
        };
        if let Err(mut why) = result {
            if let Some(at) = self.position_of(caller) {
                self.sessions.show(at);
            }
            // Only the fresh target can be discarded. A reused role returns
            // above and its original archive must survive a failed join.
            if let Some(target) = self.take_session(token)
                && target.queue().is_empty()
                && self.store.filed(target.root(), target.id())
                && let Err(e) = self.store.remove(target.root(), target.id())
            {
                why.push_str(&format!(" — could not discard unused session: {e:#}"));
            }
            return Err(why);
        }
        Ok(LocalTarget {
            newly_spawned: true,
            ..LocalTarget::existing(self.session())
        })
    }

    fn push_role_note(&mut self, role: &str) {
        let id = self.session().id().to_string();
        self.session_mut().push_note(&format!(
            "This session's id is {id} and its team role is @{role}."
        ));
    }

    /// Close the active session, preserving its saved session on disk.
    pub(super) fn close_session(&mut self) -> Result<Step, String> {
        if self.sessions.len() <= 1 {
            return Err("only one session is open".into());
        }
        if self.session().is_running() {
            return Err("a run is active in this session — stop it first".into());
        }
        // Closing a teammate ends the part it played, so the team it leaves
        // keeps one feed rather than a member nobody can reach.
        self.load_team_for_member();
        let id = self.session().id().to_string();
        let member = self.team.contains(&id) && !self.team_store.read_only();
        if member {
            self.save_membership(self.sessions.front(), None)?;
        } else {
            self.leave("session")?;
        }
        let closing = self.session().token();
        let front = self.sessions.front();
        let next = if front + 1 < self.sessions.len() {
            front + 1
        } else {
            front - 1
        };
        self.sessions.show(next);
        self.take_session(closing);
        if member {
            self.save_team_event(super::team::Event::Leave(id))?;
        }
        Ok(Step::Notice(self.refresh_front()))
    }

    /// Switch to the next or previous open session, wrapping around.
    pub fn step_session(&mut self, forward: bool) -> Result<Option<String>, String> {
        let n = self.sessions.len();
        if n < 2 {
            return Ok(None);
        }
        let at = self.sessions.front();
        let next = if forward {
            (at + 1) % n
        } else {
            (at + n - 1) % n
        };
        self.switch_session(next)
    }

    /// Switch directly to the open session at `next`.
    pub fn select_session(&mut self, next: usize) -> Result<Option<String>, String> {
        if next >= self.sessions.len() || next == self.sessions.front() {
            return Ok(None);
        }
        self.switch_session(next)
    }

    fn switch_session(&mut self, next: usize) -> Result<Option<String>, String> {
        self.leave("session")?;
        self.sessions.show(next);
        Ok(Some(self.refresh_front()))
    }
    /// The sessions a restart left open, `(root, filed session)` in the order they
    /// were in, opened again around the one in front, each on its own session
    /// and model. What does not come back is said under the front one's banner,
    /// not fatal.
    pub fn reopen(&mut self, sessions: &[(std::path::PathBuf, Option<String>)]) {
        let front = self.sessions.ahead().token();
        let like = self.sessions.front();
        let claimed: std::collections::HashSet<&str> = sessions
            .iter()
            .filter_map(|(_, id)| id.as_deref())
            .collect();
        let mut order: Vec<u64> = Vec::new();
        let mut said = Vec::new();
        for (root, id) in sessions {
            let ws = match tool::Workspace::new(root) {
                Ok(ws) => ws,
                Err(e) => {
                    said.push(format!("{}: not reopened — {e}", root.display()));
                    continue;
                }
            };
            let existing = match id.as_deref() {
                Some(existing_id) => self.sessions.iter().find(|session| {
                    session.root() == ws.root()
                        && session.id() == existing_id
                        && !order.contains(&session.token())
                }),
                None => self.sessions.iter().find(|session| {
                    session.root() == ws.root()
                        && !order.contains(&session.token())
                        && !claimed.contains(session.id())
                }),
            };
            if let Some(existing) = existing {
                order.push(existing.token());
                continue;
            }
            if let Some(id) = id {
                // Carried over, not chosen: nothing to say about which one it is.
                match self.store.take(ws.root(), id) {
                    Ok((stored, claim)) => {
                        let model = stored.model.clone();
                        let role = stored.role.clone();
                        if let Err(why) = self.open_session_with_role(ws, like, role.as_deref()) {
                            said.push(format!("{}: {why}", root.display()));
                            continue;
                        }
                        match self.adopt_session_in(stored, claim, false) {
                            Ok(notes) => {
                                said.extend(notes);
                                said.extend(self.rejoin(&model));
                            }
                            Err(why) => {
                                self.fresh_session();
                                said.push(why);
                            }
                        }
                    }
                    Err(e) => {
                        if let Err(why) = self.open_session(ws, like) {
                            said.push(format!("{}: {why}", root.display()));
                            continue;
                        }
                        self.fresh_session();
                        said.push(format!("{}: started afresh — {e:#}", root.display()));
                    }
                }
            } else {
                if let Err(why) = self.open_session(ws, like) {
                    said.push(format!("{}: {why}", root.display()));
                    continue;
                }
                self.fresh_session();
            }
            order.push(self.session().token());
        }
        self.sessions.sort_keeping(front, |session| {
            order
                .iter()
                .position(|&token| token == session.token())
                .unwrap_or(usize::MAX)
        });
        said.extend(self.refresh_model_config().unwrap_or_default());
        self.in_force();
        for line in &said {
            tracing::warn!(target: "pi::session", said = %line, "reopen");
        }
        if !said.is_empty() {
            let session = self.session_mut();
            Arc::make_mut(&mut session.checkout.resolved)
                .notes
                .extend(said);
        }
    }
    // Back on the model the session last ran, as a `--resume` start is; says
    // only what that start would.
    pub(super) fn rejoin(&mut self, model: &str) -> Vec<String> {
        let root = self.session().root().display().to_string();
        match self.dial_for(model, pi_store::config::ModelOrigin::Resumed) {
            Ok(None) => Vec::new(),
            Ok(Some(dialled)) => {
                let said = dialled.warning.iter().chain(&dialled.assumed);
                let said = said.map(|line| format!("{root}: {line}")).collect();
                self.retarget(dialled.transport, dialled.spec);
                said
            }
            Err(why) => vec![format!("{root}: {why}")],
        }
    }
    // Switches transcript, name and id; the model does not change — reasoning
    // from a different model is demoted the same way as after `/model`.
    pub(super) fn resume(&mut self, id: &str) -> Result<Vec<String>, String> {
        // Same id is normally a no-op (else totals would zero); unless the
        // transcript itself is gone (a panicked execution), which must be reported.
        if id == self.session().state.id {
            if self.session().session().is_none() {
                return Err(
                    "this session's transcript is gone — /new starts a session here".to_string(),
                );
            }
            return Ok(Vec::new());
        }
        if self.sessions.iter().enumerate().any(|(i, session)| {
            i != self.sessions.front()
                && session.root() == self.session().root()
                && session.id() == id
        }) {
            return Err(format!("session `{id}` is already open in another session"));
        }
        self.leave("resume")?;
        let (stored, claim) = self
            .store
            .take(self.session().root(), id)
            .map_err(|e| refused("resume", e))?;
        self.adopt_session(stored, claim)
    }
}

#[cfg(test)]
mod tests {
    use crate::core::tests::{Recording, a_repl};

    // Sessions come back in the order given, the front one stays in front, and
    // what could not come back as asked is said rather than dropped.
    #[test]
    fn reopened_sessions_keep_their_order_and_say_what_failed() {
        let dir = tempfile::tempdir().unwrap();
        let (front, other) = (dir.path().join("front"), dir.path().join("other"));
        std::fs::create_dir_all(&front).unwrap();
        std::fs::create_dir_all(&other).unwrap();
        let mut core = a_repl(&front, std::sync::Arc::new(Recording::default()), "m");
        let gone = dir.path().join("gone");
        core.reopen(&[
            (other.clone(), Some("no-such-session".into())),
            (front.clone(), None),
            (gone.clone(), None),
            (other.clone(), None),
        ]);

        let roots: Vec<_> = core
            .sessions
            .iter()
            .map(|l| l.root().to_path_buf())
            .collect();
        let real = |p: &std::path::Path| p.canonicalize().unwrap();
        assert_eq!(roots, [real(&other), real(&front), real(&other)]);
        assert_ne!(core.sessions[0].id(), core.sessions[2].id());
        assert_eq!(core.session().root(), real(&front));
        let notes = &core.session().resolved().notes;
        let said = |what: &str, root: &std::path::Path| {
            notes
                .iter()
                .any(|n| n.starts_with(&root.display().to_string()) && n.contains(what))
        };
        assert!(said("started afresh", &other), "{notes:?}");
        assert!(said("not reopened", &gone), "{notes:?}");
    }

    #[test]
    fn a_save_keeps_the_session_claim_after_its_owner_is_removed() {
        let dir = tempfile::tempdir().unwrap();
        let mut core = a_repl(dir.path(), std::sync::Arc::new(Recording::default()), "m");
        let id = core.session().id().to_string();
        let store = core.store.clone();
        core.session_mut()
            .state
            .reclaim(Some(store.claim(dir.path(), &id).unwrap()));
        let save = super::Save::of(core.session(), &store);
        drop(core);
        assert!(store.claim(dir.path(), &id).is_err());
        drop(save);
        assert!(store.claim(dir.path(), &id).is_ok());
    }

    // A turn's save is handed off and a command's waits. The one that waited
    // must not be overwritten by the one still in flight behind it.
    #[tokio::test]
    async fn a_save_from_behind_never_lands_after_the_one_that_waited() {
        let dir = tempfile::tempdir().unwrap();
        let mut core = a_repl(dir.path(), std::sync::Arc::new(Recording::default()), "m");
        let id = core.session().id().to_string();
        core.session_mut().push_note("the earlier one");
        core.save_session_behind(0);
        core.session_mut().push_note("the later one");
        core.save_session(0).expect("the later save");
        crate::core::saves::flush().await;

        let path = core.store.path_of(dir.path(), &id);
        let stored = pi_store::session::Store::read(&path).expect("a transcript");
        let said = serde_json::to_string(&stored.session.context()).unwrap();
        assert!(said.contains("the later one"), "{said}");
        assert!(said.contains("the earlier one"), "both are the session's");
    }

    // `/mv` into a subdirectory of a checkout names that checkout, as opening
    // a session there does: one answer to "which checkout is this path in".
    #[test]
    fn moving_into_a_subdirectory_names_the_checkout_it_is_in() {
        let repo = crate::core::worktree::test_repo();
        let tree = crate::core::worktree::enter(repo.path(), "fix").unwrap();
        let deep = tree.path.join("crates/pi");
        std::fs::create_dir_all(&deep).unwrap();
        let mut core = a_repl(repo.path(), std::sync::Arc::new(Recording::default()), "m");
        core.move_to(&deep.display().to_string()).unwrap();
        assert_eq!(core.session().root(), deep.canonicalize().unwrap());
    }

    // An opened session is cloned from another's agent, so it would share that
    // meter unless given its own; a session taken up counts from its own file.
    #[test]
    fn spend_is_one_sessions_and_one_sessions() {
        let dir = tempfile::tempdir().unwrap();
        let mut core = a_repl(dir.path(), std::sync::Arc::new(Recording::default()), "m");
        let spent = agent::Totals {
            cost: 1.0,
            ..Default::default()
        };
        core.session().agent().meter.reset(spent);

        let ws = tool::Workspace::new(dir.path()).unwrap();
        core.open_session(ws, 0).unwrap();
        assert_eq!(core.session().spent(), agent::Totals::default());
        assert_eq!(core.sessions[0].spent(), spent);

        core.sessions.show(0);
        core.save().unwrap();
        let left = core.session().state.id.clone();
        core.fresh_session();
        assert_eq!(core.session().spent(), agent::Totals::default());

        core.resume(&left).unwrap();
        assert_eq!(core.session().spent(), spent, "the saved figure comes back");
    }

    // Every model call names the conversation the session is on, and a new one
    // is named afresh: a host that routes by it sees one id per conversation.
    #[test]
    fn the_context_names_the_conversation_the_session_is_on() {
        let dir = tempfile::tempdir().unwrap();
        let mut core = a_repl(dir.path(), std::sync::Arc::new(Recording::default()), "m");
        let first = core.session().id().to_string();
        assert_eq!(core.session().ctx().session(), Some(first.as_str()));

        core.fresh_session();
        let fresh = core.session().id().to_string();
        assert_ne!(fresh, first);
        assert_eq!(core.session().ctx().session(), Some(fresh.as_str()));
    }

    #[test]
    fn changing_conversation_closes_its_input_binding_and_owns_a_new_queue() {
        use ::execution::background::RunSink as _;
        let dir = tempfile::tempdir().unwrap();
        let mut core = a_repl(dir.path(), std::sync::Arc::new(Recording::default()), "m");
        let table = std::sync::Arc::new(crate::driver::background::Table::default());
        core.enable_background(table.clone());
        let service = crate::driver::background::Commands::new(table).start(
            core.session().root().to_path_buf().into(),
            ::execution::background::Invocation::shell("service"),
            Default::default(),
        );
        let old_messages = core.session().messages();
        let wire = message::WireMessage {
            id: crate::execution::messages::new_id(),
            session: old_messages.session(),
            by: None,
            at: 1,
            kind: message::WireKind::Request(message::Request::ToModel(message::InputKind::User)),
            body: vec![message::Block::Text("work".into())],
        };
        let receipt = service.channel().message(wire.clone()).unwrap();
        assert_eq!(core.session().queue().lock().len(), 1);
        core.fresh_session();
        assert!(core.session().queue().is_empty());
        assert!(matches!(
            old_messages
                .response(&receipt.request)
                .unwrap()
                .unwrap()
                .kind(),
            message::Kind::Response {
                status: message::Status::Stopped,
                ..
            }
        ));
        assert!(service.channel().message(wire.clone()).is_err());
        let mut next = wire;
        next.id = crate::execution::messages::new_id();
        next.session = core.session().messages().session();
        service.channel().message(next).unwrap();
        assert_eq!(core.session().queue().lock().len(), 1);
    }

    // A view carried over would let the next session edit unread, and tell
    // it of changes to a file it never saw.
    #[test]
    fn a_new_session_has_seen_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let mut core = a_repl(dir.path(), std::sync::Arc::new(Recording::default()), "m");
        let seen = dir.path().join("a.txt");
        core.session().ctx().note_view(&seen, "old");
        std::fs::write(&seen, "new").unwrap();
        core.fresh_session();
        assert!(core.session().ctx().viewed(&seen).is_none());
        assert_eq!(core.session().drift(), None);
    }

    // A run takes the notes filed while it works; it leaves the rest, and
    // the rows, to land on its return.
    #[test]
    fn a_run_takes_its_notes_and_the_rest_land_on_return() {
        let dir = tempfile::tempdir().unwrap();
        let mut core = a_repl(dir.path(), std::sync::Arc::new(Recording::default()), "m");
        assert!(
            core.session().notes().is_none(),
            "a note at home is filed at once"
        );
        let session = core.session_mut().take_session().unwrap();
        let notes = core.session().notes().unwrap();
        core.session_mut().push_plain("a row");
        core.session_mut().push_note("taken");
        core.session_mut().push_note("left");
        assert_eq!(notes.take().as_deref(), Some("taken"));
        core.session_mut().return_session(session);
        let filed: Vec<_> = (core.session().session().unwrap().entries().iter())
            .filter_map(|e| match e {
                agent::session::Entry::Note { note, .. } => Some(note.as_str()),
                agent::session::Entry::Plain { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(filed, ["a row", "left"]);
    }

    // `/new` leaves the session in front as `/resume` does: what was filed in
    // it while idle reaches disk first, and a session that cannot is kept.
    #[test]
    fn a_new_session_saves_the_one_left_or_refuses() {
        use crate::input::{Builtin, Intent, Step};
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let mut core = a_repl(&root, std::sync::Arc::new(Recording::default()), "m");
        core.session_mut().push_note("noted while idle");
        assert!(matches!(
            core.dispatch(Intent::Builtin(Builtin::New)),
            Step::Swap(_)
        ));
        assert!(core.store.filed(&root, "s1"));

        let left = core.session().id().to_string();
        core.session_mut().push_note("noted again");
        std::fs::write(root.join("blocker"), "").unwrap();
        core.store = pi_store::session::Store::new(root.join("blocker/state"));
        match core.dispatch(Intent::Builtin(Builtin::New)) {
            Step::Notice(why) => assert!(why.contains("not saved"), "{why}"),
            step => panic!("a session that cannot be saved is not left: {step:?}"),
        }
        assert_eq!(core.session().id(), left);
    }

    // A rebuild from the config in force must not take the files' stamps as
    // read, or an edit made meanwhile is never applied.
    #[test]
    fn an_effort_change_leaves_a_settings_edit_to_the_reload() {
        let dir = tempfile::tempdir().unwrap();
        let settings = dir.path().join("settings.toml");
        std::fs::write(&settings, "").unwrap();
        let mut core = a_repl(dir.path(), std::sync::Arc::new(Recording::default()), "m");
        core.pinned.config = Some(settings.display().to_string());
        let was = core.session().resolved().watched.clone();
        core.effort("high");
        assert_eq!(core.session().agent().brief.effort.name(), "high");
        assert_eq!(core.session().resolved().watched, was);
        assert!(core.refresh_config().is_some());
    }

    // A skill found when the prompt's files are read again is a command at
    // once, as when the shelf itself is looked at.
    #[test]
    fn a_skill_read_with_the_prompt_files_is_put_in_force() {
        let repo = crate::core::worktree::test_repo();
        let mut core = a_repl(repo.path(), std::sync::Arc::new(Recording::default()), "m");
        assert!(
            core.refresh_prompt_files().is_none(),
            "the first look marks"
        );
        let skill = repo.path().join(".pi/skills/haiku");
        std::fs::create_dir_all(&skill).unwrap();
        std::fs::write(skill.join("SKILL.md"), "---\ndescription: d\n---\n").unwrap();
        core.fresh_session();
        core.refresh_prompt_files();
        assert!(core.commands().iter().any(|c| c.word == "/haiku"));
    }

    // The test session's resolution with one script, `name`, written into `dir`
    // and read into its registry.
    fn with_script(dir: &std::path::Path, name: &str, script: &str) -> super::Resolved {
        use std::sync::Arc;
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(dir.join(name), script).unwrap();
        let scripts = Arc::new(pi_tools::scripts::Dir::new(dir));
        let mut resolved = Arc::try_unwrap(super::a_resolved("standing")).ok().unwrap();
        Arc::make_mut(&mut resolved.brief)
            .registry
            .read(scripts.clone());
        resolved.scripts = vec![scripts];
        resolved
    }

    // An agent armed with `resolved`, and what its children are given.
    fn armed(
        resolved: std::sync::Arc<super::Resolved>,
        executions: Option<std::sync::Arc<crate::driver::background::Table>>,
    ) -> (agent::Agent, std::sync::Arc<super::Resolved>) {
        let mut agent = agent::Agent::new(
            std::sync::Arc::new(Recording::default()),
            crate::core::tests::test_spec("m"),
        );
        let resolved = super::arm(
            &mut agent,
            resolved,
            crate::core::archive::nowhere(),
            agent::Retry::default(),
            executions,
        );
        (agent, resolved)
    }

    // Only the session offers wrappers that can start background commands.
    #[tokio::test]
    async fn only_the_session_offers_background_script_wrappers() {
        use std::sync::Arc;

        let dir = tempfile::tempdir().unwrap();
        let resolved = with_script(
            &dir.path().join("tools"),
            "off",
            "#!/bin/sh\n# ---\n# description = \"Go off\"\n# background = true\n# ---\necho '{\"status\":\"x\"}' >&3\n",
        );
        let (agent, resolved) = armed(Arc::new(resolved), Some(Arc::default()));

        let ctx = tool::Ctx::new(tool::Workspace::new(dir.path()).unwrap());
        let off = |registry: &tool::Registry| registry.get("off").unwrap();
        let args = serde_json::json!({});
        let session = off(&agent.brief.registry).execute(args.clone(), &ctx).await;
        assert!(session.unwrap().flatten().contains("command #1"));
        assert!(resolved.brief.registry.get("off").is_none());
    }

    #[test]
    fn a_sessions_shell_exposes_background_controls_without_a_separate_command_tool() {
        use std::sync::Arc;

        let (agent, _) = armed(super::a_resolved(""), Some(Arc::default()));
        assert!(agent.brief.registry.get("job").is_none());
        let shell = agent
            .brief
            .registry
            .get(pi_tools::bash::Bash::NAME)
            .unwrap();
        let schema = shell.schema();
        for control in ["stop", "restart", "output"] {
            assert!(schema["properties"].get(control).is_some(), "{control}");
        }
        assert!(schema["properties"].get("stop_all").is_none());
        assert!(schema["properties"].get("join").is_none());
        assert!(
            schema.get("required").is_none(),
            "an empty call lists background commands"
        );
    }

    // A script cannot stand in for a tool the session hands out: the built-in
    // keeps the name and says the script was skipped, rather than leaving
    // it silently gone.
    #[test]
    fn a_built_in_keeps_its_name_over_a_script() {
        use std::sync::Arc;

        for name in [subagent::Subagent::NAME, pi_tools::bash::Bash::NAME] {
            let dir = tempfile::tempdir().unwrap();
            let resolved = with_script(
                &dir.path().join("tools"),
                name,
                "#!/bin/sh\n# ---\n# description = \"my own tool\"\n# ---\necho hi\n",
            );
            let (agent, resolved) = armed(Arc::new(resolved), Some(Arc::default()));

            let kept = agent.brief.registry.get(name).unwrap();
            assert_ne!(kept.description(), "my own tool", "a script took {name}");
            assert!(
                resolved.notes.iter().any(|n| n.contains(name)),
                "the script was skipped without saying so: {:?}",
                resolved.notes
            );
            assert!(
                (resolved.brief.registry.get(name))
                    .is_none_or(|t| t.description() == "my own tool"),
                "the child gained a session's tool"
            );
        }
    }

    // The conversation and its record land in the new tree;
    // the model is told the old paths were the old root's.
    #[tokio::test]
    async fn a_move_carries_the_conversation_and_its_record_to_the_new_root() {
        let dir = tempfile::tempdir().unwrap();
        let from = dir.path().canonicalize().unwrap();
        let to = from.join("new_project");
        std::fs::create_dir(&to).unwrap();
        let mut core = a_repl(&from, std::sync::Arc::new(Recording::default()), "model-a");
        core.session_mut().push_note("said before the move");
        core.save().unwrap();

        let step = core.move_to("new_project").unwrap();
        assert!(matches!(step, crate::input::Step::Moved(_)));
        assert_eq!(core.session().root(), to);
        assert!(core.store.filed(&to, "s1"), "record moved");
        assert!(!core.store.path_of(&from, "s1").exists(), "kept once");
        let session = core.session().session().unwrap();
        let text = serde_json::to_string(session.entries()).unwrap();
        assert!(text.contains("said before the move"), "transcript kept");
        assert!(text.contains("moved from"), "the model is told");
        assert!(core.store.claim(&to, "s1").is_err(), "still held here");

        assert!(core.move_to("nowhere").is_err(), "a missing dir is refused");
        assert_eq!(core.session().root(), to, "and changes nothing");
    }

    // What the user said is handed back and goes with everything after it;
    // anything else stays and only what follows goes. Either way the shorter
    // transcript is what is on disk.
    #[test]
    fn a_rewind_unsends_what_was_said_and_keeps_anything_else() {
        use crate::input::{Builtin, Intent, Rewound, Step};
        use llm::message::{AssistantContent, Text};
        let dir = tempfile::tempdir().unwrap();
        let mut core = a_repl(dir.path(), std::sync::Arc::new(Recording::default()), "m");
        let session = core.session_mut().state.transcript.home_mut().unwrap();
        let first = session.prompt("first");
        let reply =
            session.push_assistant(vec![AssistantContent::Text(Text { text: "ok".into() })]);
        session.prompt("second");
        let rewind = |core: &mut crate::core::Core, id: String| {
            core.dispatch(Intent::Builtin(Builtin::Rewind(id)))
        };
        let on_disk = |core: &crate::core::Core| {
            let path = core
                .store
                .path_of(core.session().root(), core.session().id());
            pi_store::session::Store::read(&path)
                .unwrap()
                .session
                .entries()
                .len()
        };

        let step = rewind(&mut core, reply.0.to_string());
        assert!(
            matches!(step, Step::Rewound(Rewound::Kept, None)),
            "{step:?}"
        );
        assert_eq!(on_disk(&core), 2);

        match rewind(&mut core, format!(" {} ", first.0)) {
            Step::Rewound(Rewound::Unsent(text), None) => assert_eq!(text, "first"),
            step => panic!("what was said comes back: {step:?}"),
        }
        assert_eq!(on_disk(&core), 0);

        let step = rewind(&mut core, first.0.to_string());
        assert!(
            matches!(step, Step::Rewound(Rewound::Nothing, None)),
            "{step:?}"
        );
        let step = rewind(&mut core, "last".into());
        assert!(matches!(step, Step::Notice(_)), "{step:?}");
    }

    // `/resume` reads a session's row off its file, so a name lands there at
    // once; a bare `/name` takes it away again.
    #[test]
    fn a_title_is_filed_as_it_is_given_and_taken_back() {
        use crate::input::{Builtin, Intent, Step};
        let dir = tempfile::tempdir().unwrap();
        let mut core = a_repl(dir.path(), std::sync::Arc::new(Recording::default()), "m");
        let filed = |core: &crate::core::Core| {
            let path = core
                .store
                .path_of(core.session().root(), core.session().id());
            pi_store::session::Store::read(&path).unwrap().title
        };

        let step = core.dispatch(Intent::Builtin(Builtin::Title("bug hunt".into())));
        assert!(
            matches!(&step, Step::Notice(said) if said.contains("bug hunt")),
            "{step:?}"
        );
        assert_eq!(filed(&core).as_deref(), Some("bug hunt"));

        let step = core.dispatch(Intent::Builtin(Builtin::Title(String::new())));
        assert!(
            matches!(&step, Step::Notice(said) if said.contains("untitled")),
            "{step:?}"
        );
        assert_eq!(filed(&core), None);
    }
}
