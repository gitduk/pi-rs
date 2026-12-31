//! Background shell commands, their session channels, and queued results.
//!
//! Results reach the owning checkout between model requests. Inputs are user
//! submissions and receive operation replies through the command's channel. Commands stop
//! with this process; saved launch specifications allow restarting them later.
//!
//! The table also owns foreground questions and routes answers from the user
//! or from commands that follow the checkout.

mod answers;
mod delivery;

mod controls;
mod process;
mod pubsub;
mod questions;
#[cfg(test)]
mod tests;
pub use process::{Carried, hand_over, take_over};
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, SystemTime};

pub use ::execution::background::Invocation;
use ::execution::background::{
    Again, Controls, Owner, Peek, Printed, Rerun, RunHandle, RunSink, Scope,
};
use ::execution::channel::{Answer, Ask, Asked, Sender, Told};
use async_trait::async_trait;
use serde_json::{Value, json};
use tokio::sync::Notify;
use tokio::sync::oneshot;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use tool::{Ctx, ToolError, ToolOutput};

use crate::core::question::{Asker, Part, Question};

// How long a restart waits for the last run to let go before giving up.
const LET_GO: std::time::Duration = std::time::Duration::from_secs(10);
// Bound queued messages even when a command outruns its checkout.
const MAX_WAITING: usize = 100;
// Ended commands a checkout keeps to be started over; past it the oldest go.
const MAX_ENDED: usize = 100;
pub(super) const PROGRESS_EVERY: std::time::Duration = std::time::Duration::from_secs(10);

/// Every execution of this process.
#[derive(Default)]
pub struct Table {
    tasks: TaskTracker,
    inner: Mutex<Inner>,
    changed: Arc<Notify>,
}

#[derive(Default)]
struct Inner {
    progress_at: Option<Instant>,
    next_id: u64,
    items: Vec<Item>,
    inputs: HashMap<message::SessionId, std::sync::Weak<crate::execution::ingress::Ingress>>,
    user_inputs: HashMap<message::MessageId, answers::UserInput>,
    next_question: u64,
    // Every question up and not yet answered, by checkout, oldest first.
    standing: Vec<(PathBuf, Question)>,
    // Where the answer to each question asked with `back` goes.
    answers: HashMap<u64, oneshot::Sender<Option<String>>>,
    // The questions one model input puts, and the answers so far, by request.
    asking: HashMap<message::MessageId, Group>,
}

use controls::Glance;
use questions::Group;
#[derive(Clone, Copy)]
enum Delivery<'a> {
    Checkout,
    Session(Option<&'a str>),
}

impl<'a> Delivery<'a> {
    fn from_source(session: Option<&'a str>) -> Self {
        match session {
            Some(session) => Self::Session(Some(session)),
            None => Self::Checkout,
        }
    }

    fn accepts(self, item: &Item) -> bool {
        self.accepts_owner(item.owner.as_ref().map(|owner| owner.session.as_str()))
    }

    fn accepts_owner(self, owner: Option<&str>) -> bool {
        match self {
            Self::Checkout => true,
            Self::Session(session) => owner.is_none_or(|owner| Some(owner) == session),
        }
    }
}

impl Inner {
    // Keep only the latest `MAX_ENDED` of `root`'s that ended with nothing left
    // to deliver, oldest started going first.
    fn forget_ended(&mut self, root: &Path) {
        let ended: Vec<u64> = (self.items.iter())
            .filter(|i| i.root == root && !i.state().busy())
            .map(|i| i.id)
            .collect();
        let over = ended.len().saturating_sub(MAX_ENDED);
        for id in &ended[..over] {
            self.items.retain(|i| i.id != *id || i.root != root);
            tracing::info!(target: "pi::background", execution = id, "forgotten, past the ended cap");
            self.withdraw(*id, "its execution was forgotten");
        }
    }

    // Where run `run` of execution `id` stands in the table, if it is still here.
    fn mine(&self, id: u64, run: u64) -> Option<usize> {
        (self.items.iter()).position(|i| i.id == id && i.run == run)
    }

    fn back_at(
        &self,
        root: &Path,
        results_only: bool,
        delivery: Delivery<'_>,
    ) -> Option<(usize, usize)> {
        self.items
            .iter()
            .enumerate()
            .filter(|(_, item)| item.root == root && delivery.accepts(item) && !item.delivering)
            .find_map(|(at, item)| {
                item.waiting
                    .iter()
                    .position(|back| match back {
                        Back::Input { .. } => !results_only,
                        Back::Result(_) => item.delivery_error.is_none(),
                    })
                    .map(|back| (at, back))
            })
    }

    // One queued message, with the same bookkeeping for results and inputs.
    fn take_back(&mut self, at: usize, back: usize) -> Option<(u64, Back)> {
        let item = &mut self.items[at];
        if item.delivering {
            return None;
        }
        let id = item.id;
        let mut back = item.waiting.remove(back)?;
        if item.waiting.is_empty() && item.dropped > 0 {
            let dropped = format!(
                "({} later lines were dropped: more than {MAX_WAITING} waited at once.)",
                std::mem::take(&mut item.dropped)
            );
            match &mut back {
                Back::Result(due) => due.line.push_str(&format!("\n\n{dropped}")),
                Back::Input { note, .. } => {
                    if !note.is_empty() {
                        note.push('\n');
                    }
                    note.push_str(&dropped);
                }
            }
        }
        settle(&mut self.items, at);
        Some((id, back))
    }

    // `question` numbered, so an answer or a withdrawal can name it.
    fn number(&mut self, mut question: Question) -> Question {
        self.next_question += 1;
        question.id = self.next_question;
        question
    }

    fn stop(&mut self, at: usize, why: &str) -> Result<String, String> {
        let item = &mut self.items[at];
        let id = item.id;
        let what = item.invocation.title().into_owned();
        match (&item.phase, item.rerun.is_some()) {
            (Phase::Over { .. }, true) => return Err(format!("#{id} ({what}) is not running")),
            (Phase::Running { stop }, true) => {
                stop.cancel();
                item.over(true);
                // What the stopped run still says is no one's to hear.
                item.run += 1;
                item.clear_run();
                tracing::info!(target: "pi::background", execution = id, why, "stopped");
            }
            (phase, false) => {
                if let Phase::Running { stop } = phase {
                    stop.cancel();
                }
                self.items.remove(at);
                tracing::info!(target: "pi::background", execution = id, why, "stopped and forgotten");
            }
        }
        self.withdraw(id, "its execution stopped");
        Ok(what)
    }
}

struct Item {
    id: u64,
    // The checkout it comes back to: one session holds one.
    root: PathBuf,
    owner: Option<Owner>,
    invocation: Arc<Invocation>,
    progress: String,
    started: Instant,
    // The same moment on the wall clock, for a surface to say when.
    started_at: SystemTime,
    phase: Phase,
    // What it said that is not yet delivered, oldest first. A command leaves the
    // table once it has stopped running and these are gone.
    waiting: VecDeque<Back>,
    delivering: bool,
    delivery_error: Option<String>,
    // What arrived while `waiting` was full.
    dropped: usize,
    listens: Listens,
    // An operation can pass through several tasks; its recipient sees one
    // beginning and one ending for that identity.
    requests: HashMap<u64, RequestPhase>,
    // It asked to stop its checkout's running turn, not yet acted on.
    interrupt: bool,
    // It claimed its checkout's turns.
    driving: bool,
    // Reads the latest of what it printed; None for one that keeps none.
    output: Option<Peek>,
    // How much of `output` the model has read, in bytes.
    read_to: usize,
    // The model was told this run of it goes on by itself.
    told: bool,
    last_output: String,
    // The last line of `output` as it ended, so an ended one is not read again.
    ended_last: Option<String>,
    // How it runs again. One that has it is kept once it ends, to be started
    // over, among the latest `MAX_ENDED` of its checkout; one without leaves.
    rerun: Option<Restart>,
    // Which run of it this is: a handle from an earlier one is not heard.
    run: u64,
    // Cancelled once this run's task has let go of what it held.
    gone: CancellationToken,
}

/// How an ended execution runs again: the closure this pi starts it with, and
/// the same as data for the pi that takes the checkout over.
#[derive(Clone)]
struct Restart {
    how: Rerun,
    again: Again,
}

// What an execution is told of, and where.
enum Listens {
    Never,
    // The turns its inputs opened.
    Inputs(Sender),
    // Every turn on its checkout, not just its inputs': it asked to follow.
    Turns(Sender),
    Prompts(Sender),
}

#[derive(PartialEq, Eq)]
enum RequestPhase {
    Queued,
    Started,
}

impl Listens {
    fn to(&self) -> Option<&Sender> {
        match self {
            Listens::Never => None,
            Listens::Inputs(to) | Listens::Turns(to) | Listens::Prompts(to) => Some(to),
        }
    }

    fn follows(&self) -> bool {
        matches!(self, Listens::Turns(_))
    }
}

// Where a command's latest run stands.
enum Phase {
    // `stop` asks it to wind down: a subagent as a stopped run is, a process
    // by signal.
    Running { stop: CancellationToken },
    // Over: the user stopped it, or it ended by itself.
    Over { stopped: bool },
}

impl Item {
    // Started now, running nothing yet and with nothing to say.
    fn blank(id: u64, root: PathBuf, invocation: Invocation, phase: Phase) -> Self {
        Item {
            id,
            root,
            owner: None,
            invocation: Arc::new(invocation),
            progress: String::new(),
            started: Instant::now(),
            started_at: SystemTime::now(),
            phase,
            waiting: VecDeque::new(),
            delivering: false,
            delivery_error: None,
            dropped: 0,
            listens: Listens::Never,
            requests: HashMap::new(),
            interrupt: false,
            driving: false,
            output: None,
            read_to: 0,
            told: false,
            last_output: String::new(),
            ended_last: None,
            rerun: None,
            run: 0,
            gone: CancellationToken::new(),
        }
    }

    fn running(&self) -> bool {
        matches!(self.phase, Phase::Running { .. })
    }

    // The run is over: let go of what only a running one needs, so the
    // channel it listened on closes, and keep the last line it printed.
    fn over(&mut self, stopped: bool) {
        self.phase = Phase::Over { stopped };
        self.listens = Listens::Never;
        self.requests.clear();
        // An execution that is over owes no further turn.
        self.driving = false;
        self.ended_last =
            (self.output.as_ref()).map(|peek| pi_store::text::last_line(&peek.latest()));
    }

    // Stopped, with nothing left for the session, and no way to start over:
    // nothing here is anyone's any more.
    fn spent(&self) -> bool {
        !self.running() && self.waiting.is_empty() && self.rerun.is_none()
    }

    fn state(&self) -> State {
        match self.phase {
            Phase::Running { .. } => State::Running,
            Phase::Over { .. } if !self.waiting.is_empty() => State::Back,
            Phase::Over { stopped: true } => State::Stopped,
            Phase::Over { stopped: false } => State::Exited,
        }
    }

    // Nothing of the last run is left to show, deliver, or claim.
    fn clear_run(&mut self) {
        self.requests.clear();
        self.last_output.clear();
        self.read_to = 0;
        self.told = false;
        self.progress.clear();
        self.waiting.clear();
        self.delivering = false;
        self.delivery_error = None;
        self.dropped = 0;
        self.driving = false;
    }

    // The execution as a person reads it: `judge #3`.
    fn name(&self) -> String {
        format!("{} #{}", self.invocation.title(), self.id)
    }

    fn due(&self, text: &str) -> Due {
        let (id, name) = (self.id, self.invocation.title());
        let kind = match self.invocation.as_ref() {
            Invocation::Task { .. } => "task",
            Invocation::Shell { .. } | Invocation::Tool { .. } => "command",
        };
        let first = text.lines().next().unwrap_or("").trim();
        Due {
            event: crate::execution::messages::new_id(),
            at: agent::session::now(),
            line: format!("Background {kind} #{id} ({name}) reports:\n\n{text}"),
            note: format!(
                "This turn is a result of background {kind} #{id} ({name}), which you \
                 started. The user did not just type it."
            ),
            label: format!("{} {first}", self.name()),
            text: text.to_string(),
            completion: None,
            started: vec![(self.name(), self.started_at)],
        }
    }
}

impl Item {
    // What it has to show: what it printed, or what it sends back for one
    // that keeps no output. Read outside the table's lock.
    fn said(&self) -> Peek {
        if let Some(peek) = &self.output {
            return peek.clone();
        }
        let texts: Vec<&str> = (self.waiting.iter()).map(Back::text).collect();
        Peek::text(texts.join("\n"))
    }

    fn wait(&mut self, back: Back) -> bool {
        if self.waiting.len() >= MAX_WAITING {
            tracing::warn!(target: "pi::background", execution = self.id, "over the waiting cap, dropped");
            self.dropped += 1;
            false
        } else {
            self.waiting.push_back(back);
            true
        }
    }
}

// `act` on each of `ids`: why each failed, and those done as `#id (what)`.
fn each(ids: &[u64], act: impl Fn(u64) -> Result<String, String>) -> (Vec<String>, Vec<String>) {
    let (mut failed, mut done) = (Vec::new(), Vec::new());
    for &id in ids {
        match act(id) {
            Ok(what) => done.push(format!("#{id} ({what})")),
            Err(why) => failed.push(why),
        }
    }
    (failed, done)
}

// A command that has stopped with nothing left to say leaves, unless it can
// be started over.
fn settle(items: &mut Vec<Item>, at: usize) {
    if items[at].spent() {
        items.remove(at);
    }
}

/// A command as a surface lists it.
#[derive(Clone)]
pub struct BackgroundCommand {
    pub id: u64,
    pub invocation: Arc<Invocation>,
    pub launch: Option<Launch>,
    pub progress: String,
    pub started: Instant,
    /// When it started, by the wall clock.
    pub started_at: SystemTime,
    pub state: State,
    /// The last line of what it printed, or of what it sends back for one
    /// that keeps no output; empty when nothing yet.
    pub last: String,
}

/// The execution details a caller can inspect, excluding stdin and environment.
#[derive(Clone)]
pub struct Launch {
    pub command: String,
    pub cwd: PathBuf,
}

/// Where a listed execution stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    Running,
    /// Done, its results waiting to be delivered.
    Back,
    /// Stopped by the user, kept to be started over.
    Stopped,
    /// Ended by itself, its results delivered, kept to be started over.
    Exited,
}

impl State {
    /// Running or with something to deliver: one only kept to be started
    /// over holds nothing up and needs no one's eye.
    pub fn busy(self) -> bool {
        match self {
            State::Running | State::Back => true,
            State::Stopped | State::Exited => false,
        }
    }

    /// Whether stopping it stops anything: a finished one's results only
    /// wait for the session, and stopping it would throw them away.
    pub fn stoppable(self) -> bool {
        self == State::Running
    }
}

/// What comes back from an execution: a result, or a person speaking through it,
/// their words untouched; `note` says only what the cap dropped, if anything.
/// Their words, including picks of offered options, are submitted through
/// the host's ordinary input parser.
pub enum Back {
    Result(Due),
    Input { text: String, note: String },
}

impl Back {
    /// What the execution said, as it said it.
    pub fn text(&self) -> &str {
        match self {
            Back::Result(due) => &due.text,
            Back::Input { text, .. } => text,
        }
    }
}

/// What a session is sent when something it left comes back: the line to
/// submit and the note before it.
#[derive(Clone)]
pub struct Due {
    event: message::MessageId,
    at: u64,
    pub line: String,
    pub note: String,
    /// What the screen names the turn by, since nobody typed it.
    pub label: String,
    /// What the execution said, as it said it.
    pub text: String,
    /// Structured terminal facts; ordinary channel messages have none.
    pub completion: Option<Value>,
    // Each command it reports for, and when that run started.
    started: Vec<(String, SystemTime)>,
}

// Past this many, a stale-result note counts the rest instead of naming them.
const STALE_NAMED: usize = 10;

impl Due {
    /// The note, plus the files `ctx`'s run wrote after a command started:
    /// that command's result may predate them.
    pub fn note_for(&self, ctx: &Ctx) -> String {
        let mut note = self.note.clone();
        for (name, at) in &self.started {
            let paths = ctx.written_since(*at);
            if paths.is_empty() {
                continue;
            }
            let mut list: Vec<String> = (paths.iter().take(STALE_NAMED))
                .map(|p| format!("`{}`", ctx.workspace.display(p)))
                .collect();
            if paths.len() > STALE_NAMED {
                list.push(format!("and {} more", paths.len() - STALE_NAMED));
            }
            note.push_str(&format!(
                "\nYou changed these files after {name} started: {}. \
                 Its result may not reflect these changes.",
                list.join(", ")
            ));
        }
        note
    }
}

impl Table {
    /// Wait for background cleanup after submissions and running work have stopped.
    pub async fn wait_tasks(&self) {
        self.tasks.close();
        self.tasks.wait().await;
    }

    fn ingress_for(
        &self,
        execution: u64,
        run: u64,
        session: &message::SessionId,
    ) -> Result<Arc<crate::execution::ingress::Ingress>, String> {
        let inner = self.lock();
        let at = inner
            .mine(execution, run)
            .ok_or("execution is no longer current")?;
        let item = &inner.items[at];
        if !item.running() {
            return Err("execution has ended".into());
        }
        if item
            .owner
            .as_ref()
            .is_some_and(|owner| owner.session != session.as_str())
        {
            return Err("message belongs to another session".into());
        }
        let ingress = inner
            .inputs
            .get(session)
            .and_then(std::sync::Weak::upgrade)
            .ok_or("message session is not open")?;
        if ingress.root != item.root {
            return Err("message session belongs to another checkout".into());
        }
        Ok(ingress)
    }

    pub(crate) fn bind_inputs(
        &self,
        root: PathBuf,
        token: u64,
        messages: crate::execution::messages::Messages,
        queue: crate::execution::queue::Queue,
    ) -> Arc<crate::execution::ingress::Ingress> {
        let id = messages.session();
        let ingress = Arc::new(
            crate::execution::ingress::Ingress::new(root, token, messages, queue)
                .with_wake(Arc::clone(&self.changed)),
        );
        let mut inner = self.lock();
        inner.inputs.retain(|_, input| input.strong_count() > 0);
        inner.inputs.insert(id, Arc::downgrade(&ingress));
        ingress
    }

    /// Signalled whenever an execution starts, moves, reports, ends or goes, so a
    /// surface drawing them can look again.
    pub fn changed(&self) -> &Notify {
        &self.changed
    }

    pub(crate) fn progress_due(&self) -> Option<Instant> {
        let inner = self.lock();
        if !inner
            .items
            .iter()
            .any(|item| item.running() && item.listens.follows())
        {
            return None;
        }
        Some(
            inner
                .progress_at
                .map_or_else(Instant::now, |last| last + PROGRESS_EVERY),
        )
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn wake(&self) {
        self.changed.notify_one();
    }

    /// Whether a running execution of `root` claimed its turns: a session that
    /// ends meanwhile is not done.
    pub fn driving(&self, root: &Path) -> bool {
        self.driving_selected(root, Delivery::Checkout)
    }

    pub fn driving_for(&self, root: &Path, session: Option<&str>) -> bool {
        self.driving_selected(root, Delivery::Session(session))
    }

    fn driving_selected(&self, root: &Path, delivery: Delivery<'_>) -> bool {
        self.lock()
            .items
            .iter()
            .any(|i| i.root == root && delivery.accepts(i) && i.driving && i.running())
    }

    /// Now, if an execution for `root` has something waiting.
    pub fn next_due(&self, root: &Path, session: Option<&str>) -> Option<Instant> {
        self.lock()
            .items
            .iter()
            .any(|i| {
                i.root == root
                    && Delivery::Session(session).accepts(i)
                    && !i.delivering
                    && i.waiting.iter().any(|back| match back {
                        Back::Input { .. } => true,
                        Back::Result(_) => i.delivery_error.is_none(),
                    })
            })
            .then(Instant::now)
    }

    /// Take the next queued message for `root`, combining consecutive results
    /// into one turn. A person's input stays separate, in its original place.
    /// The id names the first result's execution, or the input's sender.
    pub fn take_back(&self, root: &Path) -> Option<(u64, Back)> {
        self.take_next(root, false, Delivery::Checkout)
    }

    /// Deliver only to the conversation captured when the execution started.
    /// Checkout services without a conversation binding can serve any session.
    pub fn take_back_for(&self, root: &Path, session: Option<&str>) -> Option<(u64, Back)> {
        self.take_next(root, false, Delivery::Session(session))
    }

    /// User submissions may be admitted while a run is working. Results stay
    /// available to that run at its next request boundary.
    pub fn take_input(&self, root: &Path, session: Option<&str>) -> Option<(u64, Back)> {
        let delivery = Delivery::Session(session);
        let mut inner = self.lock();
        let (at, back) = inner
            .items
            .iter()
            .enumerate()
            .filter(|(_, item)| item.root == root && delivery.accepts(item) && !item.delivering)
            .find_map(|(at, item)| {
                item.waiting
                    .iter()
                    .position(|back| matches!(back, Back::Input { .. }))
                    .map(|back| (at, back))
            })?;
        let (id, input) = inner.take_back(at, back)?;
        tracing::info!(target: "pi::background", execution = id, kind = "input", "delivered");
        Some((id, input))
    }

    /// Results for an active run. Person-originated inputs keep their own
    /// turns; they do not hold back results the active run may depend on.
    pub fn take_ready_results(&self, root: &Path) -> Option<Due> {
        match self.take_next(root, true, Delivery::Checkout)? {
            (_, Back::Result(due)) => Some(due),
            (_, Back::Input { .. }) => unreachable!("only results were requested"),
        }
    }

    fn take_next(
        &self,
        root: &Path,
        results_only: bool,
        delivery: Delivery<'_>,
    ) -> Option<(u64, Back)> {
        let mut inner = self.lock();
        let (at, back) = inner.back_at(root, results_only, delivery)?;
        let owner = inner.items[at]
            .owner
            .as_ref()
            .map(|owner| owner.session.clone());
        let (id, back) = inner.take_back(at, back)?;
        let mut due = match back {
            Back::Result(due) => due,
            input @ Back::Input { .. } => {
                tracing::info!(target: "pi::background", execution = id, kind = "input", "delivered");
                return Some((id, input));
            }
        };
        let mut executions = vec![id];
        // Hold the lock through the snapshot; later arrivals form another batch.
        while let Some((at, back)) = inner.back_at(root, results_only, delivery) {
            if inner.items[at].owner.as_ref().map(|owner| &owner.session) != owner.as_ref() {
                break;
            }
            match inner.items[at].waiting.get(back) {
                Some(Back::Result(_)) => {}
                Some(Back::Input { .. }) | None => break,
            }
            let Some((execution, Back::Result(next))) = inner.take_back(at, back) else {
                unreachable!("the next queued message was a result")
            };
            due.line.push_str("\n\n");
            due.line.push_str(&next.line);
            due.text.push_str("\n\n");
            due.text.push_str(&next.text);
            for started in next.started {
                if !due.started.contains(&started) {
                    due.started.push(started);
                }
            }
            executions.push(execution);
        }
        if executions.len() > 1 {
            due.label = format!("{} background command results", executions.len());
            due.note = format!(
                "This turn combines {} queued results from background commands you started. \
                 The user did not type these messages. Handle these results together in this turn.",
                executions.len()
            );
        }
        tracing::info!(target: "pi::background", ?executions, kind = "result", "delivered");
        Some((id, Back::Result(due)))
    }

    /// Execution scopes that asked to stop their conversation since last asked.
    pub fn take_interrupts(&self) -> Vec<Scope> {
        self.lock()
            .items
            .iter_mut()
            .filter_map(|i| {
                std::mem::take(&mut i.interrupt).then(|| Scope {
                    root: i.root.clone(),
                    owner: i.owner.clone(),
                })
            })
            .collect()
    }

    /// The executions for `root`, oldest first.
    pub fn background(&self, root: &Path) -> Vec<BackgroundCommand> {
        let held: Vec<(BackgroundCommand, Result<String, Peek>)> = (self.lock().items.iter())
            .filter(|i| i.root == root)
            .map(|i| {
                let launch = i.rerun.as_ref().map(|restart| Launch {
                    command: restart.again.command.clone(),
                    cwd: restart.again.cwd.clone(),
                });
                let execution = BackgroundCommand {
                    id: i.id,
                    invocation: i.invocation.clone(),
                    launch,
                    progress: i.progress.clone(),
                    started: i.started,
                    started_at: i.started_at,
                    state: i.state(),
                    last: String::new(),
                };
                let last = match &i.ended_last {
                    Some(last) => Ok(last.clone()),
                    None => Err(i.said()),
                };
                (execution, last)
            })
            .collect();
        (held.into_iter())
            .map(|(execution, last)| BackgroundCommand {
                last: last.unwrap_or_else(|said| pi_store::text::last_line(&said.latest())),
                ..execution
            })
            .collect()
    }

    /// What execution `id` of `root`'s has to show under its row; None once it
    /// has left.
    pub fn body(&self, root: &Path, id: u64) -> Option<String> {
        let said = {
            let inner = self.lock();
            let item = inner.items.iter().find(|i| i.id == id && i.root == root)?;
            item.said()
        };
        Some(said.latest())
    }

    /// What execution `id` of `root`'s said that is not back yet, oldest first;
    /// None once it has left.
    pub fn waiting(&self, root: &Path, id: u64) -> Option<Vec<String>> {
        let inner = self.lock();
        let item = inner.items.iter().find(|i| i.id == id && i.root == root)?;
        Some(
            item.waiting
                .iter()
                .map(|back| back.text().to_string())
                .collect(),
        )
    }

    /// The latest of what execution `id` of `root`'s printed.
    pub fn output(&self, root: &Path, id: u64) -> Result<String, String> {
        self.read(root, id).map(|(text, _)| text)
    }

    // The latest output, and whether the command still runs with nothing
    // printed: its first word is still to come on its own. All of it now
    // counts as read.
    fn read(&self, root: &Path, id: u64) -> Result<(String, bool), String> {
        let (peek, running, run) = {
            let inner = self.lock();
            let item = (inner.items.iter())
                .find(|i| i.id == id && i.root == root)
                .ok_or_else(|| format!("no command #{id} here"))?;
            let peek = item.output.clone().ok_or_else(|| {
                format!("#{id} keeps no output to show. What it says comes back as turns")
            })?;
            (peek, item.running(), item.run)
        };
        let printed = peek.since(0);
        self.mark(id, run, printed.total);
        Ok(match printed.text.is_empty() {
            true => ("nothing printed yet".into(), running),
            false => (printed.text, false),
        })
    }

    // Where execution `id` stands for one waiting on it, leaving what it
    // printed unread.
    fn glance(&self, root: &Path, id: u64) -> Result<Glance, String> {
        let (peek, from, glance) = {
            let inner = self.lock();
            let item = (inner.items.iter())
                .find(|i| i.id == id && i.root == root)
                .ok_or_else(|| format!("no command #{id} here"))?;
            let glance = Glance {
                state: item.state(),
                back: (item.waiting.iter()).any(|back| matches!(back, Back::Result(_))),
                printed: Printed::default(),
                run: item.run,
            };
            (item.output.clone(), item.read_to, glance)
        };
        Ok(Glance {
            printed: peek.map(|peek| peek.since(from)).unwrap_or_default(),
            ..glance
        })
    }

    // The model has read `id`'s output up to `total` bytes, if that run is
    // still the one there.
    fn mark(&self, id: u64, run: u64, total: usize) {
        let mut inner = self.lock();
        if let Some(at) = inner.mine(id, run) {
            inner.items[at].read_to = total;
        }
    }

    /// The executions for `root`, one line each.
    pub fn listing(&self, root: &Path) -> Vec<String> {
        self.background(root)
            .into_iter()
            .map(|j| {
                let state = match j.state {
                    State::Running if j.progress.is_empty() => "running".to_string(),
                    State::Running => format!("running, {}", j.progress),
                    State::Back => "done, back when idle".to_string(),
                    State::Stopped => "stopped, can restart".to_string(),
                    State::Exited => "exited, can restart".to_string(),
                };
                format!("#{}  {state}: {}", j.id, j.invocation.title())
            })
            .collect()
    }

    /// What the model has not been told yet: `root`'s commands started since
    /// it last asked, running on by themselves. Asked once per request, so
    /// several started together are told of together.
    pub fn untold(&self, root: &Path) -> Option<String> {
        self.untold_selected(root, Delivery::Checkout)
    }

    pub fn untold_for(&self, root: &Path, session: Option<&str>) -> Option<String> {
        self.untold_selected(root, Delivery::Session(session))
    }

    fn untold_selected(&self, root: &Path, delivery: Delivery<'_>) -> Option<String> {
        let mut inner = self.lock();
        let mut ids = Vec::new();
        for item in inner
            .items
            .iter_mut()
            .filter(|i| i.root == root && delivery.accepts(i) && !i.told)
        {
            item.told = true;
            if item.running() {
                ids.push(format!("#{}", item.id));
            }
        }
        drop(inner);
        let (which, run) = match ids.as_slice() {
            [] => return None,
            [one] => (format!("Background command {one}"), "is still running"),
            [rest @ .., last] => (
                format!("Background commands {} and {last}", rest.join(", ")),
                "are still running",
            ),
        };
        Some(format!(
            "{which} {run}. What each reports, and its exit, arrives on its own and opens \
             a new turn if this one has ended. Do not run commands to wait for it; if no \
             other work remains, end this turn."
        ))
    }

    /// Whether an execution for `root` is still running, so a surface keeps
    /// redrawing its clock.
    pub fn working(&self, root: &Path) -> bool {
        self.lock()
            .items
            .iter()
            .any(|i| i.root == root && i.running())
    }

    fn add(
        &self,
        scope: Scope,
        invocation: Invocation,
        stop: CancellationToken,
    ) -> (u64, CancellationToken) {
        let Scope { root, owner } = scope;
        let mut inner = self.lock();
        inner.next_id += 1;
        let id = inner.next_id;
        tracing::info!(
            target: "pi::background", execution = id, invocation = ?invocation, root = %root.display(), owner = ?owner, "started"
        );
        let item = Item {
            owner,
            ..Item::blank(id, root.clone(), invocation, Phase::Running { stop })
        };
        let gone = item.gone.clone();
        inner.items.push(item);
        inner.forget_ended(&root);
        drop(inner);
        self.wake();
        (id, gone)
    }

    // Change run `run` of execution `id`, if it is still here, and wake whoever
    // draws it.
    fn update(&self, id: u64, run: u64, change: impl FnOnce(&mut Item)) {
        self.update_if(id, run, |item| {
            change(item);
            true
        });
    }

    // A terminal report can lose a race to a stop or an earlier report.
    // Leave both the table and its observers alone when nothing changed.
    fn update_if(&self, id: u64, run: u64, change: impl FnOnce(&mut Item) -> bool) {
        let mut inner = self.lock();
        let Some(at) = inner.mine(id, run) else {
            return;
        };
        if !change(&mut inner.items[at]) {
            return;
        }
        settle(&mut inner.items, at);
        drop(inner);
        self.wake();
    }
}

/// A command's id as a person or the model writes it: `3` or `#3`.
pub fn parse_id(word: &str) -> Option<u64> {
    word.trim_start_matches('#').parse().ok()
}

/// The shell controls, and where a call that outlives its turn is kept.
pub struct Commands {
    table: Arc<Table>,
}

impl Commands {
    pub fn new(table: Arc<Table>) -> Self {
        Self { table }
    }
}

impl RunSink for Commands {
    fn start(
        &self,
        scope: Scope,
        invocation: Invocation,
        stop: CancellationToken,
    ) -> Arc<dyn RunHandle> {
        let (id, gone) = self.table.add(scope, invocation, stop);
        Arc::new(Handle {
            id,
            run: 0,
            gone,
            table: self.table.clone(),
        })
    }
}

struct Handle {
    id: u64,
    run: u64,
    gone: CancellationToken,
    table: Arc<Table>,
}

// The last holder gone ends the execution, so one whose task died before saying
// `end` — a panic — does not stay listed as running for good.
impl Drop for Handle {
    fn drop(&mut self) {
        self.table.update(self.id, self.run, |i| {
            if i.running() {
                tracing::warn!(target: "pi::background", execution = i.id, "its task went without ending");
                i.over(false);
            }
        });
        self.gone.cancel();
    }
}

impl RunHandle for Handle {
    fn tracker(&self) -> Option<TaskTracker> {
        Some(self.table.tasks.clone())
    }

    fn complete(&self, report: ::execution::background::Report) {
        self.table.update_if(self.id, self.run, |item| {
            // A stop or a prior completion owns the terminal transition.
            if !item.running() {
                return false;
            }
            let text = report.text();
            let mut due = item.due(&text);
            tracing::info!(target: "pi::background", execution = self.id, outcome = ?report.outcome, usage = ?report.output.spent, "completed");
            due.completion = Some(report.metadata());
            item.output = Some(Peek::text(text));
            item.wait(Back::Result(due));
            item.over(false);
            true
        });
    }

    fn owner(&self) -> Option<Owner> {
        let inner = self.table.lock();
        inner
            .mine(self.id, self.run)
            .and_then(|at| inner.items[at].owner.clone())
    }

    fn channel(&self) -> &dyn ::execution::channel::Channel {
        self
    }

    fn id(&self) -> u64 {
        self.id
    }

    fn watch(&self, output: Peek) {
        self.table
            .update(self.id, self.run, |i| i.output = Some(output));
    }

    fn rerun(&self, how: Rerun, again: Again) {
        self.table.update(self.id, self.run, |i| {
            tracing::info!(target: "pi::background", execution = self.id, command_bytes = again.command.len(), cwd = %again.cwd.display(), "prepared");
            i.rerun = Some(Restart {
                how,
                again: again.clone(),
            });
        });
    }

    fn end(&self) {
        self.table.update(self.id, self.run, |i| {
            if i.running() {
                tracing::info!(target: "pi::background", execution = self.id, "ended");
                i.over(false);
            }
        });
    }
}
