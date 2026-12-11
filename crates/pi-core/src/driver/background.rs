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

// The questions of one model input, their answers in the order asked: the
// request's one response is written when the last answer lands.
struct Group {
    picks: Vec<Option<String>>,
}

impl Group {
    fn of(questions: usize) -> Self {
        Self {
            picks: vec![None; questions],
        }
    }

    // One line per answer, in the order asked; none until every question has
    // an answer.
    fn answered(&self) -> Option<String> {
        (self.picks.iter().all(Option::is_some)).then(|| {
            (self.picks.iter().flatten())
                .cloned()
                .collect::<Vec<_>>()
                .join("\n")
        })
    }
}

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
    // Questions whose asker stopped waiting: void, shown or not.
    fn sweep(&mut self) {
        let gone: Vec<u64> = (self.answers.iter())
            .filter(|(_, to)| to.is_closed())
            .map(|(id, _)| *id)
            .collect();
        for id in gone {
            self.answers.remove(&id);
            let request = self
                .standing
                .iter()
                .find(|(_, q)| q.id == id)
                .and_then(|(_, q)| q.request.clone());
            if let Some(request) = request {
                if let Err(error) = self.answer_text(&request, None) {
                    tracing::warn!(target: "pi::background", question = id, %error, "user input could not be stopped");
                    self.close(id, "its asker stopped waiting");
                }
            } else {
                self.close(id, "its asker stopped waiting");
            }
        }
    }

    // Put `question` up at `root`. Asking again is a change of mind: only an
    // asker's latest stands, where its last one stood. One an asker waits
    // on is never replaced: it would wait for good.
    fn put(&mut self, root: PathBuf, question: Question) {
        let told = Told::Question {
            id: question.id,
            asked: question.asked(),
            request: question.request.clone(),
        };
        let session = question.session.clone();
        let stale = (self.standing.iter()).position(|(at, q)| {
            *at == root
                && q.session == question.session
                && q.from == question.from
                && !q.back
                && !question.back
        });
        match stale {
            Some(at) => {
                let old = std::mem::replace(&mut self.standing[at].1, question).id;
                tracing::info!(target: "pi::background", question = old, why = "asked again", "closed");
                self.tell_followers(&root, session.as_deref(), Told::Closed(old));
            }
            None => self.standing.push((root.clone(), question)),
        }
        self.tell_followers(&root, session.as_deref(), told);
    }

    // Take question `id` down, if it is still up, and say so to every execution
    // that follows its checkout.
    fn close(&mut self, id: u64, why: &str) -> Option<Question> {
        let at = self.standing.iter().position(|(_, q)| q.id == id)?;
        let (root, question) = self.standing.remove(at);
        tracing::info!(target: "pi::background", question = id, why, "closed");
        self.tell_followers(&root, question.session.as_deref(), Told::Closed(id));
        Some(question)
    }

    // Take question `id` down as answered: the pick goes to an asker that
    // waits on it. What comes back is the pick still to go out as typed.
    fn answered(&mut self, id: u64, why: &str, picked: Option<String>) -> Option<String> {
        if picked.as_ref().is_some_and(|text| text.trim().is_empty()) {
            return None;
        }
        let asked = (self.standing.iter())
            .find(|(_, q)| q.id == id)
            .map(|(_, q)| (q.request.clone(), q.part));
        if let Some((Some(request), part)) = asked {
            self.answered_question(&request, part, id, why, picked);
            return None;
        }
        let waiting = self.answers.remove(&id);
        let question = self.close(id, why)?;
        match waiting {
            Some(to) => {
                let _ = to.send(picked);
                None
            }
            None => picked.filter(|_| !question.back),
        }
    }

    // One question of a model input: its pick is kept until the last, whose
    // answer completes the request's one response.
    fn answered_question(
        &mut self,
        request: &message::MessageId,
        part: Part,
        id: u64,
        why: &str,
        picked: Option<String>,
    ) {
        let waiting = self.answers.remove(&id);
        self.close(id, why);
        let Some(pick) = picked else {
            // Declining one question ends the whole input.
            self.asking.remove(request);
            if let Some(to) = waiting {
                let _ = to.send(None);
            }
            if let Err(error) = self.answer_text(request, None) {
                tracing::warn!(target: "pi::background", question = id, %error, "answer rejected");
            }
            return;
        };
        let complete = self.asking.get_mut(request).and_then(|group| {
            group.picks[part.at] = Some(pick.clone());
            group.answered()
        });
        if let Some(text) = complete {
            self.asking.remove(request);
            if let Err(error) = self.answer_text(request, Some(text)) {
                tracing::warn!(target: "pi::background", question = id, %error, "answer rejected");
            }
        }
        if let Some(to) = waiting {
            let _ = to.send(Some(pick));
        }
    }

    // Take the question down unanswered: whoever waits on it is told so.
    fn void(&mut self, id: u64, why: &str) {
        if let Some(to) = self.answers.remove(&id) {
            let _ = to.send(None);
        }
        self.close(id, why);
    }

    fn withdraw(&mut self, id: u64, why: &str) {
        let asked: Vec<u64> = (self.standing.iter())
            .filter(|(_, q)| matches!(q.from, Asker::Background { id: of, .. } if of == id))
            .map(|(_, q)| q.id)
            .collect();
        for question in asked {
            self.void(question, why);
        }
    }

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

    // The running executions on `root` told of every turn there.
    fn followers<'a>(
        &'a self,
        root: &'a Path,
        delivery: Delivery<'a>,
    ) -> impl Iterator<Item = &'a Item> {
        (self.items.iter()).filter(move |i| {
            i.root == root && delivery.accepts(i) && i.running() && i.listens.follows()
        })
    }

    fn tell_followers(&self, root: &Path, session: Option<&str>, told: Told) {
        for to in self
            .items
            .iter()
            .filter(|i| {
                i.root == root
                    && i.running()
                    && Delivery::from_source(session).accepts(i)
                    && matches!(i.listens, Listens::Turns(_) | Listens::Prompts(_))
            })
            .filter_map(|i| i.listens.to())
        {
            let _ = to.send(told.clone());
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

/// A command a pi leaves behind that the next pi lists again, under the same
/// id where it is free, stopped, to be started over there.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Carried {
    pub id: u64,
    pub root: PathBuf,
    pub owner: Option<Owner>,
    pub invocation: Invocation,
    /// Stopped by the user or by pi leaving, not ended by itself.
    pub stopped: bool,
    pub started_at: SystemTime,
    pub again: Again,
}

/// Write `executions` to `path` for the next pi to take over; with none, what an
/// earlier pi left there goes, so it is not listed again later.
pub fn hand_over(path: &Path, executions: &[Carried]) -> anyhow::Result<()> {
    if executions.is_empty() {
        return match std::fs::remove_file(path) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.into()),
            _ => Ok(()),
        };
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut file = std::fs::OpenOptions::new();
    file.write(true).create(true).truncate(true);
    // Command lines can carry secrets, as transcripts can.
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut file, 0o600);
    std::io::Write::write_all(&mut file.open(path)?, &serde_json::to_vec(executions)?)?;
    tracing::info!(target: "pi::background", executions = executions.len(), path = %path.display(), "handed over");
    Ok(())
}

/// The executions [`hand_over`] wrote to `path`, taken: the file goes once read.
pub fn take_over(path: &Path) -> anyhow::Result<Vec<Carried>> {
    let read = match std::fs::read(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        read => read,
    };
    let _ = std::fs::remove_file(path);
    Ok(serde_json::from_slice(&read?)?)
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

    /// The questions up at `root`, oldest first.
    pub fn questions(&self, root: &Path) -> Vec<Question> {
        self.questions_selected(root, Delivery::Checkout)
    }

    pub fn questions_for(&self, root: &Path, session: Option<&str>) -> Vec<Question> {
        self.questions_selected(root, Delivery::Session(session))
    }

    pub fn has_questions_for(&self, root: &Path, session: Option<&str>) -> bool {
        let mut inner = self.lock();
        inner.sweep();
        inner.standing.iter().any(|(at, q)| {
            at == root && Delivery::Session(session).accepts_owner(q.session.as_deref())
        })
    }

    fn questions_selected(&self, root: &Path, delivery: Delivery<'_>) -> Vec<Question> {
        let mut inner = self.lock();
        inner.sweep();
        (inner.standing.iter())
            .filter(|(at, q)| at == root && delivery.accepts_owner(q.session.as_deref()))
            .map(|(_, q)| q.clone())
            .collect()
    }

    /// The user answered question `id`: it comes down, and the pick goes
    /// to an asker that waits on it — `None` when they closed it. One that
    /// does not wait hears nothing: the pick was sent on as typed.
    pub fn answer(&self, id: u64, picked: Option<String>) {
        let mut inner = self.lock();
        inner.answered(id, "the user answered", picked);
        drop(inner);
        self.wake();
    }

    /// Tell execution `id` about a turn its input opened, if it is still here.
    pub fn tell(&self, id: u64, told: Told) {
        let to = {
            let mut inner = self.lock();
            let Some(item) = inner.items.iter_mut().find(|i| i.id == id) else {
                return;
            };
            if let Told::Response { request, event } = &told {
                use ::execution::channel::Response;
                match event {
                    Response::Queued => {
                        if let std::collections::hash_map::Entry::Vacant(entry) =
                            item.requests.entry(*request)
                        {
                            entry.insert(RequestPhase::Queued);
                        } else {
                            return;
                        }
                    }
                    Response::Started => {
                        if item.requests.get(request) == Some(&RequestPhase::Started) {
                            return;
                        }
                        item.requests.insert(*request, RequestPhase::Started);
                    }
                    Response::Progress(_) => {
                        if item.requests.get(request) != Some(&RequestPhase::Started) {
                            return;
                        }
                    }
                    Response::Finished { .. } => {
                        if item.requests.remove(request).is_none() {
                            return;
                        }
                    }
                }
            }
            item.listens.to().cloned()
        };
        match &told {
            Told::Response { request, event } => match event {
                ::execution::channel::Response::Queued => {
                    tracing::info!(target: "pi::background", execution = id, request, "request queued")
                }
                ::execution::channel::Response::Started => {
                    tracing::info!(target: "pi::background", execution = id, request, "request started")
                }
                ::execution::channel::Response::Progress(text) => {
                    tracing::info!(target: "pi::background", execution = id, request, chars = text.chars().count(), "request progress")
                }
                ::execution::channel::Response::Finished { text, outcome } => {
                    tracing::info!(target: "pi::background", execution = id, request, ?outcome, chars = text.chars().count(), "request finished")
                }
            },
            Told::Started => {
                tracing::info!(target: "pi::background", execution = id, "told started")
            }
            Told::Progress(text) => tracing::info!(
                target: "pi::background", execution = id, chars = text.chars().count(), "told progress"
            ),
            Told::Reply(text) => tracing::info!(
                target: "pi::background", execution = id, chars = text.chars().count(), "told reply"
            ),
            Told::Asked => tracing::info!(target: "pi::background", execution = id, "told asked"),
            Told::Answer(answer) => {
                tracing::info!(target: "pi::background", execution = id, accepted = answer.is_ok(), answered = matches!(answer, Ok(Some(_))), "told answer")
            }
            // Said where they happen: a question up or down, an answer refused.
            Told::Question { .. } | Told::Closed(_) | Told::Refused { .. } => {}
            Told::Linked { operation, request } => {
                tracing::info!(target:"pi::background", execution=id, operation, request=request.as_str(), "operation linked")
            }
        }
        if let Some(to) = to {
            let _ = to.send(told);
        }
    }

    /// Relay changed output from running executions to their checkout's followers.
    pub fn relay_progress(&self) {
        let watched: Vec<_> = {
            let mut inner = self.lock();
            let now = Instant::now();
            if inner
                .progress_at
                .is_some_and(|at| now.duration_since(at) < PROGRESS_EVERY)
            {
                return;
            }
            inner.progress_at = Some(now);
            let followed: HashSet<_> = inner
                .items
                .iter()
                .filter(|i| i.listens.follows())
                .map(|i| &i.root)
                .collect();
            inner
                .items
                .iter()
                .filter(|i| i.running() && i.listens.to().is_none())
                .filter(|i| followed.contains(&i.root))
                .filter_map(|i| {
                    i.output
                        .clone()
                        .map(|peek| (i.id, i.run, i.root.clone(), peek))
                })
                .collect()
        };
        for (id, run, root, peek) in watched {
            let latest = pi_store::text::last_line(&peek.latest());
            if latest.trim().is_empty() {
                continue;
            }
            let followers = {
                let mut inner = self.lock();
                let Some(at) = inner.mine(id, run) else {
                    continue;
                };
                if inner.items[at].last_output == latest {
                    continue;
                }
                inner.items[at].last_output = latest.clone();
                let session = inner.items[at]
                    .owner
                    .as_ref()
                    .map(|owner| owner.session.as_str());
                inner
                    .followers(&root, Delivery::from_source(session))
                    .map(|i| i.id)
                    .collect::<Vec<_>>()
            };
            let text = format!("#{id}: {latest}");
            for follower in followers {
                self.tell(follower, Told::Progress(text.clone()));
            }
        }
    }

    /// The running executions on `root` told of every turn there.
    pub fn followers(&self, root: &Path, session: Option<&str>) -> Vec<u64> {
        (self.lock().followers(root, Delivery::Session(session)))
            .map(|i| i.id)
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

    /// Stop `id` of `root`'s, waiting results and all: what it was. One
    /// that can be started over is kept among the latest ended; any other is
    /// forgotten.
    pub fn stop(&self, root: &Path, id: u64) -> Result<String, String> {
        let mut inner = self.lock();
        let at = inner
            .items
            .iter()
            .position(|i| i.id == id && i.root == root)
            .ok_or_else(|| format!("no command #{id} here"))?;
        let what = inner.stop(at, "requested")?;
        drop(inner);
        self.wake();
        Ok(what)
    }

    /// Stop only executions still running on `root`, returning their labels. The
    /// caller supplies the cause so it can be kept with the state change.
    pub fn stop_running(&self, root: &Path, why: &str) -> Vec<String> {
        let mut inner = self.lock();
        let mut stopped = Vec::new();
        for at in (0..inner.items.len()).rev() {
            let item = &inner.items[at];
            if item.root == root && item.running() {
                let id = item.id;
                let what = inner.stop(at, why).expect("the execution is running");
                stopped.push(format!("#{id} ({what})"));
            }
        }
        stopped.reverse();
        drop(inner);
        if !stopped.is_empty() {
            self.wake();
        }
        stopped
    }

    /// Start `id` of `root`'s over under the same id, stopping it first if
    /// it still runs: what it is. What the last run left unsaid is dropped.
    pub fn restart(self: &Arc<Self>, root: &Path, id: u64) -> Result<String, String> {
        let mut inner = self.lock();
        let item = (inner.items.iter_mut())
            .find(|i| i.id == id && i.root == root)
            .ok_or_else(|| format!("no command #{id} here"))?;
        let Some(Restart { how: rerun, .. }) = item.rerun.clone() else {
            return Err(format!(
                "#{id} ({}) cannot be started over",
                item.invocation.title()
            ));
        };
        if let Phase::Running { stop } = &item.phase {
            stop.cancel();
        }
        let stop = CancellationToken::new();
        let gone = std::mem::replace(&mut item.gone, CancellationToken::new());
        item.phase = Phase::Running { stop: stop.clone() };
        item.run += 1;
        item.clear_run();
        item.output = None;
        item.ended_last = None;
        item.listens = Listens::Never;
        item.started = Instant::now();
        item.started_at = SystemTime::now();
        let handle: Arc<dyn RunHandle> = Arc::new(Handle {
            id,
            run: item.run,
            gone: item.gone.clone(),
            table: self.clone(),
        });
        let what = item.invocation.title().into_owned();
        inner.withdraw(id, "its execution started over");
        drop(inner);
        tracing::info!(target: "pi::background", execution = id, "restarting");
        self.wake();
        tokio::spawn(async move {
            // What the last run held, a port say, is let go before the next.
            if tokio::time::timeout(LET_GO, gone.cancelled())
                .await
                .is_err()
            {
                let secs = LET_GO.as_secs();
                let why = format!("could not start again: the last run held on past {secs}s");
                handle.channel().result(why);
                handle.end();
                return;
            }
            // Stopped or restarted again meanwhile: this run never starts.
            if stop.is_cancelled() {
                return;
            }
            if let Err(e) = rerun(handle.clone(), stop) {
                handle
                    .channel()
                    .result(format!("could not start again: {e}"));
                handle.end();
            }
        });
        Ok(what)
    }

    /// Start each of `ids` of `root`'s over: a line for each not restarted,
    /// and those restarted, as `#id (what)`.
    pub fn restart_each(self: &Arc<Self>, root: &Path, ids: &[u64]) -> (Vec<String>, Vec<String>) {
        each(ids, |id| self.restart(root, id))
    }

    /// Every execution of `root`'s that says as data how it runs again, for the
    /// next pi; one still running counts as stopped, since leaving stops it.
    pub fn carried(&self, root: &Path) -> Vec<Carried> {
        (self.lock().items.iter())
            .filter(|i| i.root == root)
            .filter_map(|i| {
                let Some(restart) = &i.rerun else {
                    return None;
                };
                let stopped = match i.phase {
                    Phase::Running { .. } => true,
                    Phase::Over { stopped } => stopped,
                };
                Some(Carried {
                    id: i.id,
                    root: i.root.clone(),
                    owner: i.owner.clone(),
                    invocation: i.invocation.as_ref().clone(),
                    stopped,
                    started_at: i.started_at,
                    again: restart.again.clone(),
                })
            })
            .collect()
    }

    /// List `execution`, carried from the pi before this one, as it was there,
    /// started over through `rerun`. Ids given out later come after it.
    pub fn revive(&self, mut execution: Carried, rerun: Rerun) {
        let mut inner = self.lock();
        // Sessions reopened from different pis can bring the same id.
        if inner.items.iter().any(|i| i.id == execution.id) {
            inner.next_id += 1;
            execution.id = inner.next_id;
        }
        inner.next_id = inner.next_id.max(execution.id);
        let ago = execution.started_at.elapsed().unwrap_or_default();
        tracing::info!(
            target: "pi::background", execution = execution.id, invocation = ?execution.invocation,
            root = %execution.root.display(), owner = ?execution.owner, command_bytes = execution.again.command.len(), cwd = %execution.again.cwd.display(), "carried over"
        );
        let phase = Phase::Over {
            stopped: execution.stopped,
        };
        let item = Item {
            owner: execution.owner,
            started: Instant::now().checked_sub(ago).unwrap_or_else(Instant::now),
            started_at: execution.started_at,
            rerun: Some(Restart {
                how: rerun,
                again: execution.again,
            }),
            ..Item::blank(execution.id, execution.root, execution.invocation, phase)
        };
        // No last run here to let go of.
        item.gone.cancel();
        let root = item.root.clone();
        inner.items.push(item);
        inner.forget_ended(&root);
        drop(inner);
        self.wake();
    }

    /// Whether an execution for `root` is running or has something to deliver:
    /// one only kept to be started over holds nothing up.
    pub fn busy(&self, root: &Path) -> bool {
        (self.lock().items.iter())
            .filter(|i| i.root == root)
            .any(|i| i.state().busy())
    }

    /// Stop each of `ids` of `root`'s, or every one still running there when
    /// none are named: a line for each not stopped, and those stopped, as
    /// `#id (what)`.
    pub fn stop_each(&self, root: &Path, ids: &[u64]) -> (Vec<String>, Vec<String>) {
        let ids = if ids.is_empty() {
            (self.background(root).iter())
                .filter(|j| j.state.stoppable())
                .map(|j| j.id)
                .collect()
        } else {
            ids.to_vec()
        };
        if ids.is_empty() {
            return (
                vec!["nothing running in the background to stop".into()],
                Vec::new(),
            );
        }
        each(&ids, |id| self.stop(root, id))
    }

    /// Every execution of `from` belonging to `session` comes back to `to` from
    /// now on: the conversation it reports to moved there.
    pub fn rehome(&self, from: &Path, to: &Path, session: &str) {
        let mut inner = self.lock();
        for item in inner
            .items
            .iter_mut()
            .filter(|i| i.root == from && i.owner.as_ref().is_some_and(|o| o.session == session))
        {
            tracing::info!(target: "pi::background", execution = item.id, to = %to.display(), "rehomed");
            item.root = to.to_path_buf();
        }
        for input in inner.user_inputs.values_mut().filter(|input| {
            input.root == from && input.port.request().session().as_str() == session
        }) {
            input.root = to.to_path_buf();
        }
        for (at, _) in inner
            .standing
            .iter_mut()
            .filter(|(at, q)| at == from && q.session.as_deref() == Some(session))
        {
            *at = to.to_path_buf();
        }
        inner.forget_ended(to);
        drop(inner);
        self.wake();
    }

    /// Stop and forget every execution of checkouts at or under `root`, saying how
    /// many went: the checkout is gone, and a new one there is not it.
    pub fn drop_under(&self, root: &Path) -> usize {
        let mut inner = self.lock();
        let had = inner.items.len();
        inner.items.retain(|i| {
            let gone = i.root.starts_with(root);
            if gone {
                tracing::info!(target: "pi::background", execution = i.id, "stopped with its checkout");
                if let Phase::Running { stop } = &i.phase {
                    stop.cancel();
                }
            }
            !gone
        });
        // No one is left there to follow them, nor to show them; one that
        // waits hears none, and goes on.
        let (gone, kept) = std::mem::take(&mut inner.standing)
            .into_iter()
            .partition(|(at, _)| at.starts_with(root));
        inner.standing = kept;
        for (_, q) in gone {
            inner.answers.remove(&q.id);
        }
        let gone = had - inner.items.len();
        drop(inner);
        self.wake();
        gone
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

impl Ask for Commands {
    fn response(
        &self,
        request: &message::RequestId,
    ) -> Result<Option<Arc<message::Message>>, String> {
        self.table.user_response(request.message())
    }

    fn ask(&self, scope: Scope, asker: &str, asked: Asked) -> Result<Option<Answer>, String> {
        self.put_question(scope, None, asker, asked)
    }

    fn user_input(
        &self,
        scope: Scope,
        request: &message::RequestId,
        asker: &str,
        asked: Asked,
    ) -> Result<Option<Answer>, String> {
        self.put_question(scope, Some(request), asker, asked)
    }
}

impl Commands {
    fn put_question(
        &self,
        scope: Scope,
        request: Option<&message::RequestId>,
        asker: &str,
        asked: Asked,
    ) -> Result<Option<Answer>, String> {
        let Scope { mut root, owner } = scope;
        let from = Asker::Tool {
            name: asker.to_string(),
        };
        let mut question = Question::of(from, &asked)?;
        question.session = owner.as_ref().map(|owner| owner.session.clone());
        let mut inner = self.table.lock();
        inner.sweep();
        if let Some(request) = request {
            let owner = owner
                .as_ref()
                .ok_or("model input has no conversation scope")?;
            let id = request.message();
            if owner.request.as_ref() != Some(id) {
                return Err("model input does not match its invocation".into());
            }
            let (questions, answered) = {
                let input = inner
                    .model_input(&owner.session, id)
                    .ok_or("model input has no response port")?;
                let original = input.port.request();
                let message::Kind::Request(message::Request::FromModel(
                    message::ModelRequest::Ask { questions },
                )) = original.kind()
                else {
                    unreachable!("registered user input")
                };
                root = input.root.clone();
                let answered = input.port.response().map_err(|e| e.to_string())?;
                (questions.clone(), answered)
            };
            if let Some(response) = answered {
                let (to, answer) = oneshot::channel();
                let _ = to.send(answers::text(&response));
                return Ok(Some(answer));
            }
            if !asked.back {
                return Err("user input display does not match its request".into());
            }
            if inner
                .standing
                .iter()
                .any(|(_, q)| q.request.as_ref() == Some(id))
            {
                return Err("user input is already waiting".into());
            }
            let at = {
                let group = inner
                    .asking
                    .entry(id.clone())
                    .or_insert_with(|| Group::of(questions.len()));
                (questions.iter().enumerate())
                    .find(|(at, q)| {
                        group.picks[*at].is_none()
                            && q.text == asked.question
                            && q.options == asked.options
                    })
                    .map(|(at, _)| at)
                    .ok_or("user input display does not match its request")?
            };
            question.request = Some(id.clone());
            question.part = Part {
                at,
                of: questions.len(),
            };
        }
        let question = inner.number(question);
        match &question.request {
            Some(request) => {
                tracing::info!(target: "pi::background", tool = asker, question = question.id, request = request.as_str(), "user input displayed")
            }
            None => tracing::info!(
                target: "pi::background", tool = asker, question = question.id, owner = ?owner, back = asked.back,
                text_bytes = question.text.len(), options = question.options.len(), "ask"
            ),
        }
        let answer = asked.back.then(|| {
            let (to, answer) = oneshot::channel();
            inner.answers.insert(question.id, to);
            answer
        });
        inner.put(root, question);
        drop(inner);
        self.table.wake();
        Ok(answer)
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

impl ::execution::channel::Channel for Handle {
    fn watch_prompts(&self) {
        let mut inner = self.table.lock();
        let Some(at) = inner.mine(self.id, self.run) else {
            return;
        };
        let item = &mut inner.items[at];
        let to = match &item.listens {
            Listens::Never => return,
            Listens::Inputs(to) | Listens::Turns(to) | Listens::Prompts(to) => to.clone(),
        };
        if !matches!(item.listens, Listens::Prompts(_)) {
            tracing::info!(target: "pi::background", execution = self.id, "watching runtime prompts");
        }
        item.listens = Listens::Prompts(to.clone());
        let root = item.root.clone();
        let session = item.owner.as_ref().map(|o| o.session.clone());
        let delivery = Delivery::from_source(session.as_deref());
        for (_, q) in inner
            .standing
            .iter()
            .filter(|(r, q)| *r == root && delivery.accepts_owner(q.session.as_deref()))
        {
            let _ = to.send(Told::Question {
                id: q.id,
                asked: q.asked(),
                request: q.request.clone(),
            });
        }
    }
    fn answer_text(&self, question: u64, text: String) {
        let mut inner = self.table.lock();
        let Some(at) = inner.mine(self.id, self.run) else {
            return;
        };
        let item = &inner.items[at];
        let delivery = Delivery::Session(item.owner.as_ref().map(|o| o.session.as_str()));
        if inner.standing.iter().any(|(r, q)| {
            r == &item.root
                && q.id == question
                && q.back
                && delivery.accepts_owner(q.session.as_deref())
        }) && !text.trim().is_empty()
        {
            tracing::info!(target: "pi::background", execution = self.id, question, chars = text.chars().count(), "runtime text answer");
            inner.answered(question, "answered through a channel", Some(text));
        } else {
            let why = if text.trim().is_empty() {
                "answer text must not be blank"
            } else {
                "input is no longer waiting"
            };
            tracing::warn!(target: "pi::background", execution = self.id, question, why, "runtime text answer refused");
            if let Some(to) = item.listens.to() {
                let _ = to.send(Told::Refused {
                    question,
                    why: why.into(),
                });
            }
        }
        drop(inner);
        self.table.wake();
    }

    fn message(&self, wire: message::WireMessage) -> Result<::execution::channel::Receipt, String> {
        let id = wire.id.clone();
        let session = wire.session.clone();
        let result = self
            .table
            .ingress_for(self.id, self.run, &session)
            .and_then(|ingress| match &wire.kind {
                message::WireKind::Request(_) => {
                    ingress.submit(self.id, wire).map_err(|e| e.to_string())
                }
                message::WireKind::Response { .. } => {
                    self.table.accept_user_response(&ingress.messages, wire)
                }
            });
        match &result {
            Ok(receipt) => {
                tracing::info!(target: "pi::background", execution = self.id, input = id.as_str(), request = receipt.request.message().as_str(), session = session.as_str(), "model message accepted");
                self.table.wake();
            }
            Err(why) => {
                tracing::warn!(target: "pi::background", execution = self.id, input = id.as_str(), session = session.as_str(), %why, "model message rejected")
            }
        }
        result
    }

    fn observe(
        &self,
        session: message::SessionId,
        cursor: Option<::execution::channel::Cursor>,
    ) -> Result<Box<dyn ::execution::channel::Observation>, String> {
        let result = self
            .table
            .ingress_for(self.id, self.run, &session)
            .and_then(|ingress| ingress.messages.observe(cursor).map_err(|e| e.to_string()));
        match &result {
            Ok(observation) => {
                tracing::info!(target: "pi::background", execution = self.id, session = session.as_str(), next = observation.cursor().next, "observing model messages")
            }
            Err(why) => {
                tracing::warn!(target: "pi::background", execution = self.id, session = session.as_str(), %why, "model observation rejected")
            }
        }
        result
            .map(|observation| Box::new(observation) as Box<dyn ::execution::channel::Observation>)
    }

    fn listen(&self, to: Sender) {
        self.table
            .update(self.id, self.run, |i| i.listens = Listens::Inputs(to));
    }

    fn status(&self, text: String) {
        self.table.update_if(self.id, self.run, |i| {
            if i.progress == text {
                return false;
            }
            tracing::info!(target: "pi::background", execution = self.id, status_bytes = text.len(), "status");
            i.progress = text;
            true
        });
    }

    fn result(&self, text: String) {
        tracing::info!(target: "pi::background", execution = self.id, bytes = text.len(), "result");
        self.table.update(self.id, self.run, |i| {
            let due = i.due(&text);
            i.wait(Back::Result(due));
        });
    }

    // Writing instead of picking answers every question that does not wait:
    // what they wrote is the answer.
    fn input(&self, text: String, note: String) -> bool {
        tracing::info!(target: "pi::background", execution = self.id, bytes = text.len(), "input");
        let mut inner = self.table.lock();
        let Some(at) = inner.mine(self.id, self.run) else {
            return false;
        };
        let root = inner.items[at].root.clone();
        let session = inner.items[at]
            .owner
            .as_ref()
            .map(|owner| owner.session.as_str());
        let lapsed: Vec<u64> = (inner.standing.iter())
            .filter(|(r, q)| {
                *r == root
                    && !q.back
                    && Delivery::Session(session).accepts_owner(q.session.as_deref())
            })
            .map(|(_, q)| q.id)
            .collect();
        for id in lapsed {
            inner.void(id, "the person wrote instead");
        }
        let queued = inner.items[at].wait(Back::Input { text, note });
        drop(inner);
        if queued {
            self.table.wake();
        }
        queued
    }

    fn choose(&self, asked: Asked) {
        if let Err(why) = self.put_question(asked, None) {
            tracing::warn!(target: "pi::background", execution = self.id, %why, "a question dropped");
        }
    }

    fn ask(&self, asked: Asked) -> Result<Answer, String> {
        let (to, answer) = oneshot::channel();
        self.put_question(asked, Some(to))?;
        Ok(answer)
    }

    fn task(
        &self,
        text: String,
        source: String,
        reason: String,
        event: Option<String>,
        reply_to: Option<String>,
    ) -> Result<::execution::channel::Receipt, String> {
        let event =
            event.unwrap_or_else(|| crate::execution::messages::new_id().as_str().to_string());
        let mut said = json!({
            "source": source, "reason": reason, "event": event
        });
        if let Some(reply_to) = reply_to.filter(|to| !to.trim().is_empty()) {
            said["reply_to"] = json!(reply_to);
        }
        let wire = self.wire(
            message::WireKind::Request(message::Request::ToModel(message::InputKind::Automatic)),
            vec![message::Block::Text(text), message::Block::Data(said)],
        )?;
        self.message(wire)
    }

    fn busy(&self) -> bool {
        let ingress = {
            let inner = self.table.lock();
            let Some(at) = inner.mine(self.id, self.run) else {
                return false;
            };
            let Some(session) = inner.items[at]
                .owner
                .as_ref()
                .and_then(|owner| message::SessionId::new(owner.session.clone()).ok())
            else {
                return false;
            };
            inner
                .inputs
                .get(&session)
                .and_then(std::sync::Weak::upgrade)
        };
        ingress.is_some_and(|ingress| ingress.is_busy())
    }

    fn respond(
        &self,
        to: message::MessageId,
        text: String,
        stop: bool,
    ) -> Result<::execution::channel::Receipt, String> {
        let wire = self.wire(
            message::WireKind::Response {
                request: to,
                status: if stop {
                    message::Status::Stopped
                } else {
                    message::Status::Done
                },
            },
            vec![message::Block::Text(text)],
        )?;
        self.message(wire)
    }

    fn answer(&self, question: u64, picks: Vec<usize>) {
        let mut inner = self.table.lock();
        inner.sweep();
        let Some(at) = inner.mine(self.id, self.run) else {
            return;
        };
        let item = &inner.items[at];
        let delivery = match &item.owner {
            Some(owner) => Delivery::Session(Some(&owner.session)),
            None => Delivery::Checkout,
        };
        let picked = (inner.standing.iter())
            .find(|(r, q)| {
                r == &item.root && delivery.accepts_owner(q.session.as_deref()) && q.id == question
            })
            .ok_or_else(|| "it is no longer up".to_string())
            .and_then(|(_, q)| q.picked(&picks));
        let picked = match picked {
            Ok(picked) => picked,
            Err(why) => {
                tracing::warn!(
                    target: "pi::background", execution = self.id, question, ?picks, %why, "an answer refused"
                );
                if let Some(to) = inner.items[at].listens.to() {
                    let _ = to.send(Told::Refused { question, why });
                }
                return;
            }
        };
        tracing::info!(target: "pi::background", execution = self.id, question, ?picks, "answer");
        if let Some(text) = inner.answered(question, "answered through an execution", picked) {
            inner.items[at].wait(Back::Input {
                text,
                note: String::new(),
            });
        }
        drop(inner);
        self.table.wake();
    }

    fn interrupt(&self) {
        tracing::info!(target: "pi::background", execution = self.id, "interrupt");
        self.table.update(self.id, self.run, |i| i.interrupt = true);
    }

    fn follow(&self) {
        tracing::info!(target: "pi::background", execution = self.id, "follows");
        let mut inner = self.table.lock();
        let Some(at) = inner.mine(self.id, self.run) else {
            return;
        };
        let item = &mut inner.items[at];
        // One that never listens has nowhere to be told.
        let (Listens::Inputs(to) | Listens::Turns(to) | Listens::Prompts(to)) =
            std::mem::replace(&mut item.listens, Listens::Never)
        else {
            return;
        };
        item.listens = Listens::Turns(to.clone());
        let root = item.root.clone();
        let session = item.owner.as_ref().map(|owner| owner.session.clone());
        let delivery = Delivery::from_source(session.as_deref());
        for (_, q) in inner
            .standing
            .iter()
            .filter(|(at, q)| *at == root && delivery.accepts_owner(q.session.as_deref()))
        {
            let _ = to.send(Told::Question {
                id: q.id,
                asked: q.asked(),
                request: q.request.clone(),
            });
        }
        drop(inner);
        self.table.wake();
    }

    fn drive(&self, on: bool) {
        tracing::info!(target: "pi::background", execution = self.id, on, "drives");
        self.table.update(self.id, self.run, |i| i.driving = on);
    }
}

#[async_trait]
impl Controls for Commands {
    fn description(&self) -> &str {
        "These controls manage background commands and tasks. \
             Tasks without restart support cannot be restarted. \
             Call without `command` to list background commands. \
             Use `output` to read a command's latest output. \
             Use `stop` to stop commands. \
             Use `restart` to run a command again under its existing ID, instead of starting a duplicate. \
             A restart stops the previous run first. \
             Each control accepts one command ID, a list of IDs, or \"all\".\n\n\
             Results arrive automatically before the next model request. \
             If the run ended, results open a new turn. \
             Continue independent work, or report progress and end this turn. \
             Do not poll background work. \
             Read `output` only when your next action needs a running command's current output. \
             If that output is not there yet, add `wait: true` instead of reading again."
    }

    fn parameters(&self) -> serde_json::Map<String, Value> {
        let which = |control: &Control| {
            json!({
                "description": format!(
                    "Name the command to {}: one id, a list of ids, or \"all\".",
                    control.what(),
                ),
                "oneOf": [
                    { "type": "integer" },
                    { "type": "array", "items": { "type": "integer" }, "minItems": 1 },
                    { "const": "all" },
                ],
            })
        };
        let mut fields: serde_json::Map<String, Value> = (Control::EVERY.iter())
            .map(|control| (control.key().to_string(), which(control)))
            .collect();
        fields.insert(
            WAIT.into(),
            json!({
                "type": "boolean",
                "description": format!(
                    "With `output`: wait until each named command prints something new, \
                     sends a result, or ends, then read only what is new. \
                     The wait ends after {} at most.",
                    llm::figures::elapsed(tool::limit::MAX_CALL),
                ),
            }),
        );
        fields
    }

    async fn execute(&self, args: Value, ctx: &Ctx) -> Result<ToolOutput, ToolError> {
        let root = ctx.workspace.root();
        if let Some(fields) = args.as_object() {
            for (key, value) in fields {
                if !value.is_null() && key != WAIT && !Control::EVERY.iter().any(|c| c.key() == key)
                {
                    return Err(ToolError::Invalid(format!(
                        "unknown background control `{key}`"
                    )));
                }
            }
        }
        // A lone id still names one; so does `"#3"`.
        let id = |v: &Value| {
            v.as_u64()
                .or_else(|| parse_id(v.as_str()?))
                .ok_or_else(|| ToolError::Invalid(format!("`{v}` is not a command id or \"all\"")))
        };
        // No spelling means "nothing", so a filled-in control is always a real
        // request — never a stray value quietly reaching every command.
        let named = |control: &Control| -> Result<Option<Named>, ToolError> {
            let key = control.key();
            match args.get(key) {
                Some(Value::Null) | None => Ok(None),
                Some(Value::Array(ids)) if ids.is_empty() => Err(ToolError::Invalid(format!(
                    "`{key}` needs a command id, a list of ids, or \"all\""
                ))),
                Some(Value::Array(ids)) => Ok(Some(Named::Ids(
                    ids.iter().map(id).collect::<Result<_, _>>()?,
                ))),
                Some(Value::String(word)) if word.eq_ignore_ascii_case("all") => {
                    Ok(Some(Named::All))
                }
                Some(v) => Ok(Some(Named::Ids(vec![id(v)?]))),
            }
        };
        let mut asked = Vec::new();
        for control in Control::EVERY {
            if let Some(which) = named(&control)? {
                asked.push((control, which));
            }
        }
        if asked.len() > 1 {
            let keys: Vec<String> = (asked.iter())
                .map(|(control, _)| format!("`{}`", control.key()))
                .collect();
            return Err(ToolError::Invalid(format!(
                "one call does one thing: drop all but one of {}",
                keys.join(", ")
            )));
        }
        let wait = match args.get(WAIT) {
            Some(Value::Null) | None => false,
            Some(Value::Bool(wait)) => *wait,
            Some(_) => return Err(ToolError::Invalid("`wait` must be true or false".into())),
        };
        if wait && !matches!(asked.first(), Some((Control::Output, _))) {
            return Err(ToolError::Invalid("`wait` goes with `output`".into()));
        }
        let Some((control, which)) = asked.pop() else {
            let executions = self.table.listing(root);
            let out = match executions.is_empty() {
                true => "nothing in the background".to_string(),
                false => executions.join("\n"),
            };
            return Ok(ToolOutput::text(out).with_screen("list"));
        };
        let screen = match &which {
            Named::All => format!("{} all", control.key()),
            Named::Ids(ids) => {
                let ids: Vec<String> = ids.iter().map(|id| format!("#{id}")).collect();
                format!("{} {}", control.key(), ids.join(", "))
            }
        };
        // What was done, then each that was not; an error when none was.
        let reply = |verb: &str, (failed, done): (Vec<String>, Vec<String>)| {
            if done.is_empty() {
                return Err(ToolError::Invalid(failed.join("\n")));
            }
            let said = std::iter::once(format!("{verb} {}", done.join(", ")));
            Ok(
                ToolOutput::text(said.chain(failed).collect::<Vec<_>>().join("\n"))
                    .with_screen(screen.clone()),
            )
        };
        // Stopping passes none along instead: the table knows which of its own
        // are still worth stopping.
        let every = || -> Vec<u64> {
            (self.table.background(root).iter())
                .map(|command| command.id)
                .collect()
        };
        let ids = match (&control, which) {
            (Control::Stop, Named::All) => Vec::new(),
            (_, Named::All) => every(),
            (_, Named::Ids(ids)) => ids,
        };
        match control {
            Control::Stop => reply("stopped", self.table.stop_each(root, &ids)),
            Control::Restart if ids.is_empty() => Err(ToolError::Invalid(
                "nothing in the background to restart".into(),
            )),
            Control::Restart => reply("restarted", self.table.restart_each(root, &ids)),
            Control::Output if ids.is_empty() => {
                Ok(ToolOutput::text("nothing in the background").with_screen(screen))
            }
            Control::Output if wait => {
                let out = self.wait(root, &ids, ctx).await?;
                Ok(ToolOutput::text(out).with_screen(format!("{screen}, waited")))
            }
            Control::Output => {
                // One command answers for itself; several need telling apart.
                let mut silent = false;
                let mut read = |id: &u64| match self.table.read(root, *id) {
                    Ok((out, quiet)) => {
                        silent |= quiet;
                        match ids.len() {
                            1 => out,
                            _ => format!("#{id}:\n{out}"),
                        }
                    }
                    Err(why) => why,
                };
                let mut out = ids.iter().map(&mut read).collect::<Vec<_>>().join("\n\n");
                if silent {
                    out.push_str(QUIET);
                }
                Ok(ToolOutput::text(out).with_screen(screen))
            }
        }
    }
}

// The flag that turns a read of `output` into a wait for what is new.
const WAIT: &str = "wait";
// How often a wait looks again, and how long new output must hold still
// before the wait answers with it.
const POLL: Duration = Duration::from_millis(100);
const SETTLE: Duration = Duration::from_millis(200);
// Said under a read that found a running command with nothing to show.
const QUIET: &str = "\n\nWhat a running command reports arrives on its own, \
                     also after this run ends. If no other work remains, \
                     report and end this turn; do not read again to wait.";

/// One look at an execution for a wait: where it stands and what it printed
/// since the model last read it.
struct Glance {
    state: State,
    // A result of its is queued, to reach the model on its own.
    back: bool,
    printed: Printed,
    run: u64,
}

impl Glance {
    fn running(&self) -> bool {
        self.state == State::Running
    }

    // Something for the wait to answer with.
    fn ready(&self) -> bool {
        !self.running() || self.back || !self.printed.text.is_empty()
    }
}

impl Commands {
    // Until each of `ids` has something new or the call's limit passes, then
    // what each printed since it was last read. Results and ends are named,
    // not repeated: those reach the model on their own.
    async fn wait(&self, root: &Path, ids: &[u64], ctx: &Ctx) -> Result<String, ToolError> {
        let began = Instant::now();
        let deadline = began + tool::limit::MAX_CALL;
        let look = || -> Vec<Result<Glance, String>> {
            ids.iter().map(|id| self.table.glance(root, *id)).collect()
        };
        let pause = |d: Duration| async move {
            tokio::select! {
                () = ctx.cancel.cancelled() => Err(ToolError::Cancelled),
                () = tokio::time::sleep(d) => Ok(()),
            }
        };
        let mut looks = look();
        while !looks.iter().all(|g| g.as_ref().map_or(true, Glance::ready)) {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            pause(POLL.min(left)).await?;
            looks = look();
        }
        // Output comes in bursts: let one finish before answering with it.
        let totals = |looks: &[Result<Glance, String>]| -> Vec<usize> {
            looks.iter().flatten().map(|g| g.printed.total).collect()
        };
        while (looks.iter().flatten()).any(|g| g.running() && !g.printed.text.is_empty())
            && Instant::now() + SETTLE < deadline
        {
            pause(SETTLE).await?;
            let again = look();
            let still = totals(&again) == totals(&looks);
            looks = again;
            if still {
                break;
            }
        }
        let waited = llm::figures::elapsed(began.elapsed());
        let mut quiet = false;
        let mut said = |id: &u64, glance: Result<Glance, String>| -> String {
            let g = match glance {
                Ok(g) => g,
                Err(why) => return why,
            };
            self.table.mark(*id, g.run, g.printed.total);
            let mut lines = Vec::new();
            // What an ended run printed comes back with its result.
            if g.running() && !g.printed.text.is_empty() {
                if g.printed.cut {
                    lines.push("(earlier lines dropped)".to_string());
                }
                lines.push(g.printed.text.trim_end().to_string());
            }
            match g.state {
                _ if g.back => lines.push("Its result follows on its own.".into()),
                State::Running if lines.is_empty() => {
                    quiet = true;
                    lines.push(format!("Still running; nothing new in {waited}."));
                }
                State::Running => {}
                State::Back => lines.push("Ended; what it sent follows on its own.".into()),
                State::Stopped => lines.push("Stopped.".into()),
                State::Exited => lines.push("Exited; its result was delivered already.".into()),
            }
            let text = lines.join("\n");
            match ids.len() {
                1 => text,
                _ => format!("#{id}:\n{text}"),
            }
        };
        let mut out = (ids.iter().zip(looks))
            .map(|(id, glance)| said(id, glance))
            .collect::<Vec<_>>()
            .join("\n\n");
        if quiet {
            out.push_str(QUIET);
        }
        Ok(out)
    }
}

impl Handle {
    // Put `asked` up on this execution's checkout. A waiter makes it a
    // question whose answer comes back instead of going out as typed.
    fn put_question(
        &self,
        asked: Asked,
        waiter: Option<oneshot::Sender<Option<String>>>,
    ) -> Result<(), String> {
        let mut inner = self.table.lock();
        let Some(at) = inner.mine(self.id, self.run) else {
            return Err("this execution is no longer running".into());
        };
        let item = &inner.items[at];
        let from = Asker::Background {
            id: item.id,
            name: item.name(),
        };
        let session = item.owner.as_ref().map(|owner| owner.session.clone());
        let root = item.root.clone();
        let mut question = Question::of(from, &asked)?;
        question.session = session;
        let question = inner.number(question);
        tracing::info!(
            target: "pi::background", execution = self.id, question = question.id,
            text_bytes = question.text.len(), options = question.options.len(), waits = waiter.is_some(),
            "question"
        );
        if let Some(waiter) = waiter {
            inner.answers.insert(question.id, waiter);
        }
        inner.put(root, question);
        drop(inner);
        self.table.wake();
        Ok(())
    }

    // A message this execution speaks into its own session.
    fn wire(
        &self,
        kind: message::WireKind,
        body: Vec<message::Block>,
    ) -> Result<message::WireMessage, String> {
        let owner = self
            .owner()
            .ok_or("this execution captured no session to speak into")?;
        Ok(message::WireMessage {
            id: crate::execution::messages::new_id(),
            session: message::SessionId::new(owner.session).map_err(|e| e.to_string())?,
            by: None,
            at: agent::session::now(),
            kind,
            body,
        })
    }
}

/// What a control call asks of the commands it names.
enum Control {
    Stop,
    Restart,
    Output,
}

impl Control {
    const EVERY: [Control; 3] = [Control::Stop, Control::Restart, Control::Output];

    /// The parameter a caller fills in to ask for this.
    fn key(&self) -> &'static str {
        match self {
            Control::Stop => "stop",
            Control::Restart => "restart",
            Control::Output => "output",
        }
    }

    /// What it does, to finish "name the command to ...".
    fn what(&self) -> &'static str {
        match self {
            Control::Stop => "stop",
            Control::Restart => "restart",
            Control::Output => "read output from",
        }
    }
}

/// Which commands a control names.
enum Named {
    Ids(Vec<u64>),
    All,
}

#[cfg(test)]
mod tests {
    use super::*;
    use tool::Tool;

    #[tokio::test]
    async fn a_stopped_command_never_runs_and_can_be_started_over() {
        let (dir, ctx) = context();
        let table = Arc::new(Table::default());
        let control = Arc::new(Commands::new(table.clone()));
        let executions = pi_tools::bash::Bash::new(control.clone()).with_controls(control);
        executions
            .execute(
                json!({"background": true, "command": "sleep 0.3; echo started >> starts"}),
                &ctx,
            )
            .await
            .unwrap();
        let listed = executions.execute(json!({}), &ctx).await.unwrap().flatten();
        assert!(
            listed.contains("running") && listed.contains("#1"),
            "{listed}"
        );
        let output = executions
            .execute(json!({"output": 1}), &ctx)
            .await
            .unwrap()
            .flatten();
        assert!(
            output.starts_with("nothing printed yet") && output.contains("end this turn"),
            "{output}"
        );
        executions
            .execute(json!({"stop": [1]}), &ctx)
            .await
            .unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        assert!(!dir.path().join("starts").exists());
        assert_eq!(
            table.background(ctx.workspace.root())[0].state,
            State::Stopped
        );
        assert!(table.take_back(ctx.workspace.root()).is_none());

        executions
            .execute(json!({"restart": [1]}), &ctx)
            .await
            .unwrap();
        let result = said_by(&table, ctx.workspace.root()).await;
        assert!(result.contains("exited 0"), "{result}");
        assert_eq!(
            std::fs::read_to_string(dir.path().join("starts")).unwrap(),
            "started\n"
        );
    }

    #[tokio::test]
    async fn a_background_command_runs_in_its_cwd() {
        let (dir, ctx) = context();
        let table = Arc::new(Table::default());
        let control = Arc::new(Commands::new(table.clone()));
        let executions = pi_tools::bash::Bash::new(control.clone()).with_controls(control);
        std::fs::create_dir(dir.path().join("subdir")).unwrap();
        let args = json!({"background": true, "command": "echo made > result; echo failed >&2; exit 3", "cwd": "subdir"});
        executions.execute(args, &ctx).await.unwrap();
        let result = said_by(&table, ctx.workspace.root()).await;
        assert!(
            result.contains("exited 3") && result.contains("failed"),
            "{result}"
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join("subdir/result")).unwrap(),
            "made\n"
        );
        assert!(
            table.take_back(ctx.workspace.root()).is_none(),
            "delivered once"
        );
    }

    #[tokio::test]
    async fn a_wait_reads_only_what_is_new_and_ends_with_the_command() {
        let (_dir, ctx) = context();
        let table = Arc::new(Table::default());
        let control = Arc::new(Commands::new(table.clone()));
        let executions = pi_tools::bash::Bash::new(control.clone()).with_controls(control);
        let _stop = ctx.cancel.clone().drop_guard();
        let command = "echo one; sleep 1; echo two; sleep 1";
        executions
            .execute(json!({"background": true, "command": command}), &ctx)
            .await
            .unwrap();
        let wait = async || {
            executions
                .execute(json!({"output": 1, "wait": true}), &ctx)
                .await
                .unwrap()
                .flatten()
        };
        let first = wait().await;
        assert!(first.contains("one") && !first.contains("two"), "{first}");
        let second = wait().await;
        assert!(
            second.contains("two") && !second.contains("one"),
            "{second}"
        );
        let ended = wait().await;
        assert!(
            ended.contains("follows on its own") && !ended.contains("two"),
            "{ended}"
        );
    }

    #[tokio::test]
    async fn commands_started_together_are_told_of_once_together() {
        let (_dir, ctx) = context();
        let table = Arc::new(Table::default());
        let control = Arc::new(Commands::new(table.clone()));
        let executions = pi_tools::bash::Bash::new(control.clone()).with_controls(control);
        let _stop = ctx.cancel.clone().drop_guard();
        for command in ["sleep 5", "sleep 5", "true"] {
            executions
                .execute(json!({"background": true, "command": command}), &ctx)
                .await
                .unwrap();
        }
        let root = ctx.workspace.root();
        tokio::time::timeout(Duration::from_secs(5), async {
            while table
                .background(root)
                .iter()
                .any(|c| c.id == 3 && c.state == State::Running)
            {
                tokio::time::sleep(POLL).await;
            }
        })
        .await
        .unwrap();
        let told = table.untold(root).unwrap();
        assert!(
            told.starts_with("Background commands #1 and #2 are still running."),
            "{told}"
        );
        assert!(
            !told.contains("#3"),
            "one already over is not running on: {told}"
        );
        assert_eq!(table.untold(root), None, "told once");
    }

    #[tokio::test]
    async fn wait_goes_only_with_output() {
        let (_dir, ctx) = context();
        let control = Arc::new(Commands::new(Arc::new(Table::default())));
        let executions = pi_tools::bash::Bash::new(control.clone()).with_controls(control);
        for args in [json!({"wait": true}), json!({"stop": 1, "wait": true})] {
            let refused = executions.execute(args, &ctx).await;
            assert!(matches!(refused, Err(ToolError::Invalid(_))), "{refused:?}");
        }
    }

    #[tokio::test]
    async fn one_control_can_name_several_commands_or_all_of_them() {
        let (_dir, ctx) = context();
        let table = Arc::new(Table::default());
        let control = Arc::new(Commands::new(table.clone()));
        let executions = pi_tools::bash::Bash::new(control.clone()).with_controls(control);
        let _stop = ctx.cancel.clone().drop_guard();
        for _ in 0..2 {
            executions
                .execute(json!({"background": true, "command": "sleep 5"}), &ctx)
                .await
                .unwrap();
        }
        let both = executions
            .execute(json!({"output": [1, 2]}), &ctx)
            .await
            .unwrap()
            .flatten();
        assert!(both.contains("#1:") && both.contains("#2:"), "{both}");
        assert_eq!(both.matches("end this turn").count(), 1, "{both}");
        // One command answers for itself, with no heading to tell it apart.
        let one = executions
            .execute(json!({"output": "#2"}), &ctx)
            .await
            .unwrap()
            .flatten();
        assert!(one.starts_with("nothing printed yet"), "{one}");
        let stopped = executions
            .execute(json!({"stop": "all"}), &ctx)
            .await
            .unwrap()
            .flatten();
        assert!(
            stopped.contains("#1") && stopped.contains("#2"),
            "{stopped}"
        );
        for command in table.background(ctx.workspace.root()) {
            assert_eq!(command.state, State::Stopped);
        }
        let again = executions
            .execute(json!({"restart": "all"}), &ctx)
            .await
            .unwrap()
            .flatten();
        assert!(again.contains("#1") && again.contains("#2"), "{again}");
    }

    #[tokio::test]
    async fn invalid_start_requests_do_not_create_commands() {
        let (dir, ctx) = context();
        let table = Arc::new(Table::default());
        let control = Arc::new(Commands::new(table.clone()));
        let executions = pi_tools::bash::Bash::new(control.clone()).with_controls(control);
        let marker = dir.path().join("starts");
        for args in [
            json!({"wait": [10], "timeout_ms": 420000}),
            json!({"background": true, "command": "echo started > starts", "stop": "all"}),
            json!({"background": true, "command": "echo started > starts", "stop": [1]}),
            json!({"background": true, "command": " "}),
            json!({"join": 10}),
            json!({"command":"echo started > starts", "background":"true"}),
            // No control spells "nothing", so an empty list is a mistake.
            json!({"stop": []}),
            json!({"restart": []}),
            json!({"output": []}),
            json!({"stop": "everything"}),
            json!({"stop": [1], "restart": [2]}),
            json!({"stop": [1], "output": 2}),
        ] {
            assert!(
                executions.execute(args.clone(), &ctx).await.is_err(),
                "{args}"
            );
            assert!(table.background(ctx.workspace.root()).is_empty(), "{args}");
            assert!(!marker.exists());
        }
    }

    #[tokio::test]
    async fn a_scheduled_command_that_cannot_launch_reports_the_failure() {
        let (_dir, ctx) = context();
        let table = Arc::new(Table::default());
        let control = Arc::new(Commands::new(table.clone()));
        let executions = pi_tools::bash::Bash::new(control.clone()).with_controls(control);
        executions
            .execute(
                json!({"background": true, "command": "echo started", "cwd": "missing"}),
                &ctx,
            )
            .await
            .unwrap();
        let result = said_by(&table, ctx.workspace.root()).await;
        assert!(result.contains("could not start:"), "{result}");
        assert_eq!(
            table.background(ctx.workspace.root())[0].state,
            State::Exited
        );
    }

    #[tokio::test]
    async fn changed_command_output_is_paced_and_only_goes_to_its_checkout() {
        let table = Arc::new(Table::default());
        let root = Path::new("/checkout");
        let sink = Commands::new(table.clone());
        let (tx, mut rx) = ::execution::channel::channel();
        let follower = sink.start(
            root.into(),
            ::execution::background::Invocation::shell("bridge"),
            Default::default(),
        );
        follower.channel().listen(tx);
        follower.channel().follow();
        let (elsewhere, mut quiet) = ::execution::channel::channel();
        let other = sink.start(
            "/other".into(),
            ::execution::background::Invocation::shell("bridge"),
            Default::default(),
        );
        other.channel().listen(elsewhere);
        other.channel().follow();
        let execution = start(&table, root, "scan");
        let output = Arc::new(Mutex::new("1/3\n".to_string()));
        let seen = output.clone();
        execution.watch(Peek::new(move |_| Printed {
            text: seen.lock().unwrap().clone(),
            ..Default::default()
        }));
        table.relay_progress();
        assert_eq!(
            rx.try_recv(),
            Ok(Told::Progress(format!("#{}: 1/3", execution.id())))
        );
        *output.lock().unwrap() = "1/3\n2/3\n".into();
        table.relay_progress();
        assert!(rx.try_recv().is_err(), "rapid changes wait");
        table.lock().progress_at = Some(Instant::now() - PROGRESS_EVERY);
        table.relay_progress();
        assert_eq!(
            rx.try_recv(),
            Ok(Told::Progress(format!("#{}: 2/3", execution.id())))
        );
        table.lock().progress_at = Some(Instant::now() - PROGRESS_EVERY);
        table.relay_progress();
        assert!(rx.try_recv().is_err(), "unchanged output is silent");
        execution.end();
        *output.lock().unwrap() = "3/3\n".into();
        table.lock().progress_at = Some(Instant::now() - PROGRESS_EVERY);
        table.relay_progress();
        assert!(
            rx.try_recv().is_err(),
            "ended executions report through their result"
        );
        assert!(quiet.try_recv().is_err(), "another checkout hears nothing");
    }

    #[tokio::test]
    async fn explicit_messages_keep_their_ids_and_return_complete_semantic_history() {
        use crate::execution::messages::{Messages, new_id};
        use crate::execution::queue::{Pending, Queue};
        use message::{Block, Request, Status, WireKind, WireMessage};
        let table = Arc::new(Table::default());
        let root = PathBuf::from("/checkout");
        let messages = Messages::new(message::SessionId::new("message-session".into()).unwrap());
        let queue = Queue::default();
        let binding = table.bind_inputs(root.clone(), 17, messages.clone(), queue.clone());
        let commands = Commands::new(table.clone());
        let execution = commands.start(
            Scope {
                root: root.clone(),
                owner: Some(Owner {
                    session: messages.session().as_str().into(),
                    request: None,
                }),
            },
            Invocation::shell("channel"),
            Default::default(),
        );
        let wire = WireMessage {
            id: new_id(),
            session: messages.session(),
            by: None,
            at: 1,
            kind: WireKind::Request(Request::ToModel(message::InputKind::User)),
            body: vec![Block::Text("/new".into())],
        };
        let receipt = execution.channel().message(wire.clone()).unwrap();
        assert_eq!(receipt.request.message(), &wire.id);
        assert!(receipt.response.is_none());
        assert_eq!(
            execution.channel().message(wire.clone()).unwrap().request,
            receipt.request
        );
        assert_eq!(queue.lock().len(), 1, "a retry has no second execution");
        let queued = queue.pop_front().unwrap();
        assert_eq!(queued.request.session, 17);
        assert_eq!(
            queued.request.origin,
            crate::driver::Origin::Message(execution.id())
        );
        assert!(queued.line.is_none());
        let Pending::Prompt(input) = queued.input else {
            panic!()
        };
        assert_eq!(
            input.prompt().text,
            "/new",
            "semantic input bypasses command parsing"
        );
        let (_, mut responder) = input.start().unwrap();
        let tool_wire = WireMessage {
            id: new_id(),
            session: messages.session(),
            by: Some(wire.id.clone()),
            at: 2,
            kind: WireKind::Request(Request::FromModel(message::ModelRequest::Tool {
                name: "read".into(),
            })),
            body: vec![Block::Data(json!({"path":"file"}))],
        };
        let mut tool = messages
            .child(
                &receipt.request,
                tool_wire.clone(),
                Some("native-call".into()),
            )
            .unwrap();
        let tool_response = tool
            .complete(Status::Done, vec![Block::Text("file contents".into())])
            .unwrap();
        let response = responder
            .complete(Status::Done, vec![Block::Text("complete answer".into())])
            .unwrap();
        // Attach after completion: the acceptance cursor closes the race.
        let mut observer = execution
            .channel()
            .observe(messages.session(), Some(receipt.cursor))
            .unwrap();
        for id in [&wire.id, &tool_wire.id, tool_response.id(), response.id()] {
            assert_eq!(observer.next().await.unwrap().message.id(), id);
        }
        assert_eq!(observer.cursor(), &messages.cursor());
        let retry = execution.channel().message(wire.clone()).unwrap();
        assert_eq!(retry.response.unwrap(), response);
        assert!(queue.is_empty());
        let mut conflict = wire.clone();
        conflict.body = vec![Block::Text("different".into())];
        assert!(execution.channel().message(conflict).is_err());
        let mut wrong = wire.clone();
        wrong.session = message::SessionId::new("another".into()).unwrap();
        assert!(execution.channel().message(wrong).is_err());
        let unrelated = commands.start(
            PathBuf::from("/elsewhere").into(),
            Invocation::shell("other"),
            Default::default(),
        );
        assert!(unrelated.channel().message(wire.clone()).is_err());
        assert!(
            unrelated
                .channel()
                .observe(messages.session(), None)
                .is_err()
        );
        drop(binding);
        assert!(
            execution.channel().message(wire.clone()).is_err(),
            "a closed session is never retargeted"
        );
        assert!(
            execution
                .channel()
                .observe(messages.session(), None)
                .is_err()
        );
        execution.end();
        assert!(execution.channel().message(wire).is_err());
    }

    #[tokio::test]
    async fn a_script_that_speaks_owns_its_words_and_its_clean_exit_opens_no_turn() {
        use crate::execution::messages::Messages;
        use crate::execution::queue::Queue;
        let (dir, ctx) = context();
        let messages = Messages::new(message::SessionId::new("wire-session".into()).unwrap());
        let admitted = messages
            .admit(
                crate::driver::Origin::Typed,
                agent::session::Prompt {
                    text: "launch".into(),
                    images: vec![],
                    shown: None,
                    relayed: None,
                    context: Vec::new(),
                },
            )
            .unwrap();
        let (_, owner) = admitted.start().unwrap();
        let ctx = ctx.with_request(Some(owner.request()));
        let table = Arc::new(Table::default());
        let queue = Queue::default();
        let _binding = table.bind_inputs(dir.path().into(), 17, messages.clone(), queue.clone());
        let control = Arc::new(Commands::new(table.clone()));
        let executions = pi_tools::bash::Bash::new(control.clone()).with_controls(control);
        std::fs::write(
            dir.path().join("script.py"),
            r#"import json, os
fd = int(os.environ["PI_EVENTS_FD"])
to = os.fdopen(os.dup(fd), "w", buffering=1)
from_pi = os.fdopen(os.dup(fd), "r")
def send(frame):
    to.write(json.dumps(frame) + "\n")
send({"id":1,"op":"initialize","protocol":5,"client":"test"})
send({"id":2,"op":"listen","to":"session"})
send({"op":"send","text":"/new"})
with open("frames", "w") as frames:
    for _ in range(2):
        line = from_pi.readline()
        if not line:
            break
        frames.write(line)
        frames.flush()
"#,
        )
        .unwrap();
        executions
            .execute(
                json!({"background":true,"command":"python3 script.py"}),
                &ctx,
            )
            .await
            .unwrap();
        let (id, taken) = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                if let Some(taken) = table.take_input(dir.path(), Some("wire-session")) {
                    break taken;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert_eq!(id, 1);
        let Back::Input { text, note } = taken else {
            panic!("a send is a host line")
        };
        assert_eq!(text, "/new");
        assert!(note.is_empty());
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while table.background(dir.path())[0].state == State::Running {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        assert!(
            table.take_back(dir.path()).is_none(),
            "a script that spoke leaves no exit result"
        );
        let frames: Vec<Value> = (std::fs::read_to_string(dir.path().join("frames")).unwrap())
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert!(
            frames.iter().any(|frame| {
                frame["id"] == 1
                    && frame["result"]["protocol"] == 5
                    && frame["result"]["mode"] == "background"
                    && frame["result"]["session"] == "wire-session"
                    && frame["result"]["workspace"] == dir.path().to_string_lossy().as_ref()
            }),
            "{frames:?}"
        );
        assert!(
            frames
                .iter()
                .any(|frame| frame["id"] == 2 && frame["result"].is_object()),
            "{frames:?}"
        );
    }

    #[test]
    fn queued_deliveries_keep_their_original_conversation() {
        let table = Arc::new(Table::default());
        let sink = Commands::new(table.clone());
        let root = PathBuf::from("/checkout");
        let scoped = |session: &str| Scope {
            root: root.clone(),
            owner: Some(Owner {
                session: session.into(),
                request: None,
            }),
        };
        let old = sink.start(
            scoped("old"),
            Invocation::shell("build"),
            Default::default(),
        );
        let new = sink.start(
            scoped("new"),
            Invocation::shell("phone"),
            Default::default(),
        );
        old.channel().result("old result".into());
        old.channel().input("old input".into(), String::new());
        new.channel().result("new result".into());
        new.channel().input("new input".into(), String::new());
        assert!(table.take_input(&root, None).is_none());
        let (_, Back::Input { text, .. }) = table.take_input(&root, Some("new")).unwrap() else {
            panic!()
        };
        assert_eq!(text, "new input");
        let (_, Back::Result(due)) = table.take_back_for(&root, Some("new")).unwrap() else {
            panic!()
        };
        assert_eq!(due.text, "new result");
        assert!(table.take_back_for(&root, Some("new")).is_none());
        assert!(table.next_due(&root, Some("new")).is_none());
        assert!(table.next_due(&root, Some("old")).is_some());
        assert!(
            table
                .untold_for(&root, Some("new"))
                .unwrap()
                .contains(&format!("#{}", new.id()))
        );
        assert!(
            table
                .untold_for(&root, Some("old"))
                .unwrap()
                .contains(&format!("#{}", old.id()))
        );
        let (_, Back::Result(due)) = table.take_back_for(&root, Some("old")).unwrap() else {
            panic!()
        };
        assert_eq!(due.text, "old result");
        let (_, Back::Input { text, .. }) = table.take_back_for(&root, Some("old")).unwrap() else {
            panic!()
        };
        assert_eq!(text, "old input");
    }

    #[test]
    fn observers_questions_and_controls_keep_their_conversation_scope() {
        let table = Arc::new(Table::default());
        let commands = Commands::new(table.clone());
        let root = PathBuf::from("/checkout");
        let scope = |session: &str| Scope {
            root: root.clone(),
            owner: Some(Owner {
                session: session.into(),
                request: None,
            }),
        };
        let old = commands.start(scope("old"), Invocation::shell("old"), Default::default());
        let new = commands.start(scope("new"), Invocation::shell("new"), Default::default());
        let service = commands.start(
            root.clone().into(),
            Invocation::shell("service"),
            Default::default(),
        );
        let listen = |execution: &dyn RunHandle| {
            let (to, hear) = ::execution::channel::channel();
            execution.channel().listen(to);
            execution.channel().follow();
            hear
        };
        let mut old_events = listen(old.as_ref());
        let mut new_events = listen(new.as_ref());
        let mut all_events = listen(service.as_ref());
        assert_eq!(
            table.followers(&root, Some("old")),
            [old.id(), service.id()]
        );
        assert_eq!(
            table.followers(&root, Some("new")),
            [new.id(), service.id()]
        );
        let mut old_answer = commands
            .ask(scope("old"), "guard", asked("old choice", &["yes"], true))
            .unwrap()
            .unwrap();
        let mut new_answer = commands
            .ask(scope("new"), "guard", asked("new choice", &["no"], true))
            .unwrap()
            .unwrap();
        let old_id = table.questions_for(&root, Some("old"))[0].id;
        let new_id = table.questions_for(&root, Some("new"))[0].id;
        assert_ne!(old_id, new_id);
        assert_eq!(table.questions_for(&root, Some("old")).len(), 1);
        assert_eq!(table.questions_for(&root, Some("new")).len(), 1);
        assert!(matches!(old_events.try_recv(), Ok(Told::Question {id, ..}) if id == old_id));
        assert!(matches!(new_events.try_recv(), Ok(Told::Question {id, ..}) if id == new_id));
        assert!(old_events.try_recv().is_err());
        assert!(new_events.try_recv().is_err());
        assert!(matches!(all_events.try_recv(), Ok(Told::Question {id, ..}) if id == old_id));
        assert!(matches!(all_events.try_recv(), Ok(Told::Question {id, ..}) if id == new_id));
        new.channel().answer(old_id, vec![0]);
        assert!(
            matches!(new_events.try_recv(), Ok(Told::Refused {question, ..}) if question == old_id)
        );
        assert!(old_answer.try_recv().is_err());
        old.channel().answer(old_id, vec![0]);
        assert_eq!(old_answer.try_recv(), Ok(Some("yes".into())));
        assert_eq!(old_events.try_recv(), Ok(Told::Closed(old_id)));
        assert_eq!(all_events.try_recv(), Ok(Told::Closed(old_id)));
        assert!(new_events.try_recv().is_err());
        assert!(new_answer.try_recv().is_err());

        let worker = commands.start(
            scope("old"),
            Invocation::shell("worker"),
            Default::default(),
        );
        worker.watch(Peek::text("old progress".into()));
        table.relay_progress();
        let progress = Told::Progress(format!("#{}: old progress", worker.id()));
        assert_eq!(old_events.try_recv(), Ok(progress.clone()));
        assert_eq!(all_events.try_recv(), Ok(progress));
        assert!(new_events.try_recv().is_err());
        old.channel().drive(true);
        assert!(table.driving_for(&root, Some("old")));
        assert!(!table.driving_for(&root, Some("new")));
        old.channel().interrupt();
        assert_eq!(table.take_interrupts(), [scope("old")]);
        assert!(table.take_interrupts().is_empty());

        commands
            .ask(
                root.clone().into(),
                "runtime",
                asked("global", &["ok"], false),
            )
            .unwrap();
        assert!(matches!(old_events.try_recv(), Ok(Told::Question { .. })));
        assert!(matches!(new_events.try_recv(), Ok(Told::Question { .. })));
    }

    fn start(table: &Arc<Table>, root: &Path, name: &str) -> Arc<dyn RunHandle> {
        RunSink::start(
            &Commands::new(table.clone()),
            root.to_path_buf().into(),
            ::execution::background::Invocation::shell(name),
            CancellationToken::new(),
        )
    }

    fn kept(table: &Arc<Table>, root: &Path, name: &str) -> Arc<dyn RunHandle> {
        let execution = start(table, root, name);
        execution.rerun(Arc::new(|_, _| Ok(())), Again::default());
        execution
    }

    // A running execution claims its checkout's turns; an ended one owes none.
    #[test]
    fn a_driven_checkout_is_held_until_the_execution_says_off_or_ends() {
        let table = Arc::new(Table::default());
        let root = Path::new("/checkout");
        let execution = start(&table, root, "driver");
        assert!(!table.driving(root), "nothing claims it yet");
        execution.channel().drive(true);
        assert!(table.driving(root));
        execution.channel().drive(false);
        assert!(!table.driving(root), "said off");
        execution.channel().drive(true);
        execution.end();
        assert!(!table.driving(root), "an ended execution owes nothing");
    }

    // A claim is the run's, not the item's: the run started over is not the one
    // that made it.
    #[tokio::test]
    async fn a_restarted_execution_claims_nothing_of_the_run_it_replaced() {
        let table = Arc::new(Table::default());
        let root = Path::new("/checkout");
        let (execution, _reruns) = rerunnable(&table, root);
        execution.channel().drive(true);
        assert!(table.driving(root));
        table.restart(root, execution.id()).unwrap();
        assert!(
            !table.driving(root),
            "the claim went with the run it was made by"
        );
    }

    // What a command listened on closes when it ends, though it stays listed.
    #[test]
    fn an_ended_command_lets_go_of_its_channel() {
        let table = Arc::new(Table::default());
        let root = Path::new("/checkout");
        let execution = kept(&table, root, "serve");
        let (to, mut heard) = ::execution::channel::channel();
        execution.channel().listen(to);
        execution.end();
        assert_eq!(table.background(root).len(), 1);
        assert_eq!(
            heard.try_recv(),
            Err(tokio::sync::mpsc::error::TryRecvError::Disconnected)
        );
    }

    #[test]
    fn only_the_latest_ended_commands_are_kept() {
        let table = Arc::new(Table::default());
        let root = Path::new("/checkout");
        let first = kept(&table, root, "first");
        first.end();
        for _ in 0..MAX_ENDED {
            kept(&table, root, "again").end();
        }
        let running = kept(&table, root, "running");
        let listed = table.background(root);
        assert_eq!(listed.len(), MAX_ENDED + 1);
        assert!(listed.iter().all(|j| j.id != first.id()));
        assert!(listed.iter().any(|j| j.id == running.id()));
    }

    fn result_of(table: &Table, root: &Path) -> Option<Due> {
        match table.take_back(root)?.1 {
            Back::Result(due) => Some(due),
            Back::Input { .. } => panic!("an input, not a result"),
        }
    }

    #[test]
    fn a_terminal_report_is_delivered_once_with_state_and_usage() {
        use ::execution::background::{Outcome, Report};
        let table = Arc::new(Table::default());
        let root = Path::new("/checkout");
        let execution = start(&table, root, "task");
        let report = || Report {
            outcome: Outcome::Incomplete,
            output: ToolOutput::text("partial answer")
                .warned()
                .with_spent(llm::stream::Usage {
                    input: 123,
                    output: 7,
                    ..Default::default()
                }),
        };
        execution.complete(report());
        execution.complete(report());
        let due = result_of(&table, root).unwrap();
        let metadata = due.completion.as_ref().unwrap();
        assert_eq!(metadata["outcome"], "incomplete");
        assert_eq!(metadata["usage"]["input"], 123);
        assert_eq!(metadata["usage"]["output"], 7);
        assert_eq!(metadata["warned"], true);
        assert!(result_of(&table, root).is_none());
        execution.complete(report());
        assert!(result_of(&table, root).is_none());
    }

    #[test]
    fn result_notifications_keep_the_original_call_identity() {
        let table = Arc::new(Table::default());
        let root = Path::new("/checkout");
        let invocation = Invocation::Tool {
            name: "bridge".into(),
            args: json!({"channel":"some words"}),
        };
        let execution = Commands::new(table.clone()).start(
            root.into(),
            invocation.clone(),
            CancellationToken::new(),
        );
        execution.rerun(
            Arc::new(|_, _| Ok(())),
            Again {
                command: "cargo +nightly -Zscript /actual/bridge.rs".into(),
                cwd: root.into(),
                ..Again::default()
            },
        );
        execution.channel().result("delivered".into());
        execution.end();
        let (_, Back::Result(due)) = table.take_back(root).unwrap() else {
            panic!("a result")
        };
        assert!(due.line.contains(invocation.title().as_ref()));
        assert!(due.note.contains(invocation.title().as_ref()));
        assert!(!due.line.contains("/actual/bridge.rs"));
        let snapshot = table.background(root);
        assert_eq!(snapshot[0].invocation.as_ref(), &invocation);
        assert!(
            snapshot[0]
                .launch
                .as_ref()
                .unwrap()
                .command
                .contains("/actual/bridge.rs")
        );
    }

    // What the session is handed once the checkout's command has ended. Polled,
    // since nothing in a run waits on one command to finish.
    async fn said_by(table: &Table, root: &Path) -> String {
        let deadline = Instant::now() + std::time::Duration::from_secs(5);
        loop {
            if let Some(due) = table.take_ready_results(root) {
                return due.line;
            }
            assert!(
                Instant::now() < deadline,
                "the command said nothing in time"
            );
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    }

    fn context() -> (tempfile::TempDir, Ctx) {
        let dir = tempfile::tempdir().unwrap();
        let ctx = Ctx::new(tool::Workspace::new(dir.path()).unwrap());
        (dir, ctx)
    }

    #[tokio::test]
    async fn an_input_waits_in_line_and_its_command_hears_of_its_turn() {
        let table = Arc::new(Table::default());
        let root = PathBuf::from("/checkout");
        let (tx, mut rx) = ::execution::channel::channel();
        let execution = RunSink::start(
            &Commands::new(table.clone()),
            root.clone().into(),
            ::execution::background::Invocation::shell("wechat"),
            CancellationToken::new(),
        );
        execution.channel().listen(tx);
        execution.channel().result("connected".into());
        execution
            .channel()
            .input("why did the tests fail".into(), String::new());
        assert!(matches!(table.take_back(&root), Some((_, Back::Result(_)))));
        let Some((id, Back::Input { text, note, .. })) = table.take_back(&root) else {
            panic!("the input comes next")
        };
        assert_eq!(
            (id, text.as_str()),
            (execution.id(), "why did the tests fail")
        );
        assert!(note.is_empty(), "a person's line is read as typed: {note}");
        table.tell(id, Told::Started);
        table.tell(id, Told::Reply("parse.rs:40".into()));
        assert_eq!(rx.try_recv(), Ok(Told::Started));
        assert_eq!(rx.try_recv(), Ok(Told::Reply("parse.rs:40".into())));
    }

    // What was lost to the cap is said in the note: a person's words are
    // never added to.
    #[tokio::test]
    async fn the_cap_is_noted_beside_a_persons_line_not_in_it() {
        let table = Arc::new(Table::default());
        let root = PathBuf::from("/checkout");
        let execution = start(&table, &root, "wechat");
        for n in 0..MAX_WAITING + 2 {
            execution
                .channel()
                .input(format!("line {n}"), String::new());
        }
        let mut last = None;
        while let Some((_, back)) = table.take_back(&root) {
            last = Some(back);
        }
        let Some(Back::Input { text, note, .. }) = last else {
            panic!("an input")
        };
        assert_eq!(text, format!("line {}", MAX_WAITING - 1));
        assert!(note.contains("2 later lines were dropped"), "{note}");
        assert!(!text.contains("dropped"), "{text}");
    }

    fn asked(question: &str, options: &[&str], back: bool) -> Asked {
        Asked {
            question: question.into(),
            options: options.iter().map(|o| o.to_string()).collect(),
            back,
        }
    }

    // Said and gone: what an execution leaves for the screen outlives its exit.
    #[tokio::test]
    async fn a_question_outlives_its_command_and_a_newer_one_replaces_it() {
        let table = Arc::new(Table::default());
        let execution = start(&table, Path::new("/checkout"), "judge");
        execution
            .channel()
            .choose(asked("a new task?", &["/new"], false));
        execution
            .channel()
            .choose(asked("a long one?", &["/compact", "go on"], false));
        execution.channel().choose(asked(
            "hidden?",
            &["/compact\nand what was not shown"],
            false,
        ));
        execution.end();
        assert!(table.questions(Path::new("/elsewhere")).is_empty());
        let up = table.questions(Path::new("/checkout"));
        assert_eq!(up.len(), 1);
        assert_eq!(up[0].text, "a long one?");
        assert_eq!(up[0].options, ["/compact", "go on"]);
        assert!(
            matches!(&up[0].from, Asker::Background { name, .. } if name.starts_with("judge #")),
            "{:?}",
            up[0].from
        );
        assert!(
            table.background(Path::new("/checkout")).is_empty(),
            "spent, so gone"
        );
        assert_eq!(
            table.questions(Path::new("/checkout")),
            up,
            "ending is not withdrawing"
        );
    }

    // One asker, one question: asking again replaces it where it stood, so
    // the front stays in front; one an asker waits on is never replaced.
    #[tokio::test]
    async fn asking_again_replaces_unless_the_asker_waits() {
        let table = Arc::new(Table::default());
        let executions = Commands::new(table.clone());
        let root = PathBuf::from("/checkout");
        let execution = start(&table, &root, "judge");
        execution
            .channel()
            .choose(asked("first?", &["/new"], false));
        executions
            .ask(
                root.clone().into(),
                "choose",
                asked("which?", &["a"], false),
            )
            .unwrap();
        execution
            .channel()
            .choose(asked("second?", &["/new"], false));
        let texts = |table: &Table| -> Vec<String> {
            (table.questions(&root).into_iter())
                .map(|q| q.text)
                .collect()
        };
        assert_eq!(texts(&table), ["second?", "which?"]);
        let _waits = (0..2)
            .map(|_| {
                executions.ask(
                    root.clone().into(),
                    "guard",
                    asked("allow?", &["yes"], true),
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(texts(&table), ["second?", "which?", "allow?", "allow?"]);
    }

    #[tokio::test]
    async fn stopping_a_command_withdraws_what_it_asked() {
        let table = Arc::new(Table::default());
        let execution = start(&table, Path::new("/checkout"), "judge");
        execution.channel().choose(asked("new?", &["/new"], false));
        assert_eq!(table.questions(Path::new("/checkout")).len(), 1);
        table.stop(Path::new("/checkout"), execution.id()).unwrap();
        assert!(table.questions(Path::new("/checkout")).is_empty());
    }

    // A call in its turn asks: the answer reaches it, once; an asker that
    // stopped waiting has its question withdrawn, never answered.
    #[tokio::test]
    async fn an_answer_goes_back_to_the_call_that_waits_on_it() {
        let table = Arc::new(Table::default());
        let executions = Commands::new(table.clone());
        let root = PathBuf::from("/checkout");
        let mut answer = executions
            .ask(
                root.clone().into(),
                "guard",
                asked("run rm -rf?", &["allow", "deny"], true),
            )
            .unwrap()
            .expect("it waits");
        let fire = executions
            .ask(
                root.clone().into(),
                "choose",
                asked("which?", &["a"], false),
            )
            .unwrap();
        assert!(
            fire.is_none(),
            "one that goes out as typed waits on nothing"
        );
        let up = table.questions(&root);
        assert_eq!(up.len(), 2);
        assert!(up[0].back && !up[1].back);
        assert_eq!(
            up[0].from,
            Asker::Tool {
                name: "guard".into()
            }
        );
        assert_ne!(up[0].id, up[1].id);
        table.answer(up[0].id, Some("deny".into()));
        assert_eq!(answer.try_recv(), Ok(Some("deny".into())));
        table.answer(up[0].id, Some("allow".into()));
        table.answer(up[1].id, None);
        assert!(table.questions(&root).is_empty(), "answered, so down");

        let gone = executions.ask(
            root.clone().into(),
            "guard",
            asked("again?", &["yes"], true),
        );
        drop(gone);
        assert!(
            table.questions(&root).is_empty(),
            "withdrawn before it was ever shown"
        );
        assert!(
            executions
                .ask(root.into(), "guard", asked(" ", &[], true))
                .is_err(),
            "one that cannot be put says why"
        );
    }

    #[tokio::test]
    async fn runtime_prompt_text_refusal_keeps_the_original_answer_port_open() {
        let table = Arc::new(Table::default());
        let commands = Commands::new(table.clone());
        let root = PathBuf::from("/checkout");
        let mut answer = commands
            .ask(
                root.clone().into(),
                "guard",
                asked("allow?", &["allow", "deny"], true),
            )
            .unwrap()
            .unwrap();
        let execution = commands.start(
            root.clone().into(),
            Invocation::shell("channel"),
            Default::default(),
        );
        let (to, mut from) = ::execution::channel::channel();
        execution.channel().listen(to);
        execution.channel().watch_prompts();
        let Told::Question {
            id, request: None, ..
        } = from.try_recv().unwrap()
        else {
            panic!()
        };
        execution.channel().answer_text(id, "  ".into());
        assert!(matches!(from.try_recv().unwrap(), Told::Refused {question,..} if question == id));
        assert_eq!(table.questions(&root).len(), 1);
        assert!(matches!(
            answer.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        ));
        execution.channel().answer_text(id, "allow once".into());
        assert_eq!(answer.try_recv(), Ok(Some("allow once".into())));
        assert_eq!(from.try_recv().unwrap(), Told::Closed(id));
        assert!(table.questions(&root).is_empty());
        assert!(table.take_back(&root).is_none());
        execution.end();
    }

    #[test]
    fn prompt_watch_replays_the_same_sessions_it_follows() {
        let table = Arc::new(Table::default());
        let commands = Commands::new(table.clone());
        let root = PathBuf::from("/checkout");
        let scope = |session: Option<&str>| Scope {
            root: root.clone(),
            owner: session.map(|session| Owner {
                session: session.into(),
                request: None,
            }),
        };
        let put = |session, text: &str| {
            commands
                .ask(scope(Some(session)), "guard", asked(text, &["yes"], true))
                .unwrap()
                .unwrap()
        };
        let before_a = put("a", "before a");
        let before_b = put("b", "before b");
        let workspace = commands.start(
            scope(None),
            Invocation::shell("workspace"),
            Default::default(),
        );
        let selected = commands.start(
            scope(Some("a")),
            Invocation::shell("selected"),
            Default::default(),
        );
        let (to_workspace, mut from_workspace) = ::execution::channel::channel();
        let (to_selected, mut from_selected) = ::execution::channel::channel();
        workspace.channel().listen(to_workspace);
        selected.channel().listen(to_selected);
        workspace.channel().watch_prompts();
        selected.channel().watch_prompts();

        let next_text = |receiver: &mut ::execution::channel::Receiver| {
            let Told::Question { asked, .. } = receiver.try_recv().unwrap() else {
                panic!("expected a prompt");
            };
            asked.question
        };
        assert_eq!(next_text(&mut from_workspace), "before a");
        assert_eq!(next_text(&mut from_workspace), "before b");
        assert!(from_workspace.try_recv().is_err());
        assert_eq!(next_text(&mut from_selected), "before a");
        assert!(from_selected.try_recv().is_err());

        let after_b = put("b", "after b");
        assert_eq!(next_text(&mut from_workspace), "after b");
        assert!(from_selected.try_recv().is_err());
        let after_a = put("a", "after a");
        assert_eq!(next_text(&mut from_workspace), "after a");
        assert_eq!(next_text(&mut from_selected), "after a");
        drop((before_a, before_b, after_a, after_b));
    }

    // A command that follows is told each question up on its checkout — even one
    // up before it followed — and when it comes down; its pick goes out as
    // typed, while writing instead lets every question that does not wait lapse.
    #[tokio::test]
    async fn a_follower_hears_each_question_and_answers_it() {
        let table = Arc::new(Table::default());
        let executions = Commands::new(table.clone());
        let root = PathBuf::from("/checkout");
        executions
            .ask(
                root.clone().into(),
                "choose",
                asked("which?", &["/compact", "go on"], false),
            )
            .unwrap();
        let (tx, mut rx) = ::execution::channel::channel();
        let bridge = RunSink::start(
            &executions,
            root.clone().into(),
            ::execution::background::Invocation::shell("telegram"),
            CancellationToken::new(),
        );
        bridge.channel().listen(tx);
        bridge.channel().follow();
        let first = table.questions(&root)[0].id;
        assert!(matches!(rx.try_recv(), Ok(Told::Question { id, .. }) if id == first));

        for picks in [vec![5], vec![0, 1], vec![0, 0]] {
            bridge.channel().answer(first, picks.clone());
            assert!(
                matches!(rx.try_recv(), Ok(Told::Refused { question, .. }) if question == first),
                "{picks:?} is told back why not"
            );
        }
        assert_eq!(table.questions(&root).len(), 1, "no such answer, still up");
        bridge.channel().answer(first, vec![0]);
        assert_eq!(rx.try_recv(), Ok(Told::Closed(first)));
        let Some((_, Back::Input { text, .. })) = table.take_back(&root) else {
            panic!("the pick went nowhere");
        };
        assert_eq!(text, "/compact");
        bridge.channel().answer(first, vec![1]);
        assert!(table.take_back(&root).is_none(), "answered once");
        assert!(
            matches!(rx.try_recv(), Ok(Told::Refused { .. })),
            "and told so"
        );

        let mut waits = executions
            .ask(
                root.clone().into(),
                "guard",
                asked("allow?", &["yes", "no"], true),
            )
            .unwrap()
            .expect("it waits");
        executions
            .ask(root.clone().into(), "choose", asked("next?", &["a"], false))
            .unwrap();
        let up = table.questions(&root);
        for q in &up {
            assert!(matches!(rx.try_recv(), Ok(Told::Question { id, .. }) if id == q.id));
        }
        bridge.channel().input("neither".into(), String::new());
        assert_eq!(rx.try_recv(), Ok(Told::Closed(up[1].id)), "it lapsed");
        assert_eq!(table.questions(&root).len(), 1, "one that waits stays");
        bridge.channel().answer(up[0].id, vec![1]);
        assert_eq!(waits.try_recv(), Ok(Some("no".into())));
        assert_eq!(rx.try_recv(), Ok(Told::Closed(up[0].id)));
        let Some((_, Back::Input { text, .. })) = table.take_back(&root) else {
            panic!("their words went nowhere");
        };
        assert_eq!(text, "neither");
        assert!(
            table.take_back(&root).is_none(),
            "a pick that goes back is not typed"
        );
    }

    #[tokio::test]
    async fn an_interrupt_names_the_commands_checkout_once() {
        let table = Arc::new(Table::default());
        let execution = start(&table, Path::new("/checkout"), "wechat");
        execution.channel().interrupt();
        execution.channel().interrupt();
        assert_eq!(table.take_interrupts(), [PathBuf::from("/checkout").into()]);
        assert!(table.take_interrupts().is_empty());
    }

    #[tokio::test]
    async fn a_result_is_delivered_once() {
        let table = Arc::new(Table::default());
        let root = PathBuf::from("/checkout");
        let execution = start(&table, &root, "find callers");
        assert!(table.working(&root));
        execution.channel().result("three callers".into());
        execution.end();
        let due = result_of(&table, &root).unwrap();
        assert!(due.line.contains("three callers"), "{}", due.line);
        assert_eq!(due.label, "find callers #1 three callers");
        assert!(result_of(&table, &root).is_none(), "delivered once");
        assert!(table.background(&root).is_empty());
    }

    #[tokio::test]
    async fn stopping_a_command_asks_it_to_wind_down_and_forgets_it() {
        let table = Arc::new(Table::default());
        let root = PathBuf::from("/checkout");
        let stop = CancellationToken::new();
        let execution = RunSink::start(
            &Commands::new(table.clone()),
            root.clone().into(),
            ::execution::background::Invocation::shell("long execution"),
            stop.clone(),
        );
        assert!(table.stop(Path::new("/elsewhere"), execution.id()).is_err());
        table.stop(&root, execution.id()).unwrap();
        assert!(stop.is_cancelled());
        execution.channel().result("too late".into());
        execution.end();
        assert!(
            result_of(&table, &root).is_none(),
            "a stopped execution says nothing more"
        );
        assert!(table.background(&root).is_empty());
    }

    // A crawler's queued results come back together, in order, and the execution
    // stays listed until they are delivered, even after it has exited.
    #[tokio::test]
    async fn a_detached_command_reports_queued_results_together_in_order() {
        let table = Arc::new(Table::default());
        let root = PathBuf::from("/checkout");
        let execution = RunSink::start(
            &Commands::new(table.clone()),
            root.clone().into(),
            ::execution::background::Invocation::shell("crawl"),
            CancellationToken::new(),
        );
        execution.channel().status("1/2 pages".into());
        execution.channel().result("page one".into());
        execution.channel().result("page two".into());
        execution.end();
        assert_eq!(
            table.waiting(&root, execution.id()).unwrap(),
            ["page one", "page two"]
        );
        assert!(
            table
                .waiting(Path::new("/elsewhere"), execution.id())
                .is_none()
        );
        assert_eq!(table.background(&root)[0].progress, "1/2 pages");
        assert_eq!(table.background(&root)[0].state, State::Back);
        let first = result_of(&table, &root).unwrap();
        assert_eq!(
            first.line,
            "Background command #1 (crawl) reports:\n\npage one\n\nBackground command #1 (crawl) reports:\n\npage two"
        );
        assert_eq!(first.text, "page one\n\npage two");
        // One run, however many of its results: its stale files said once.
        let (_dir, ctx) = context();
        ctx.note_write(&ctx.workspace.root().join("a.txt"));
        let note = first.note_for(&ctx);
        assert_eq!(note.matches("started:").count(), 1, "{note}");
        assert!(result_of(&table, &root).is_none(), "reported once");
        assert!(table.background(&root).is_empty());
    }

    // A command that outruns its session keeps what fits and says what it lost.
    #[tokio::test]
    async fn results_past_the_cap_are_counted_not_kept() {
        let table = Arc::new(Table::default());
        let root = PathBuf::from("/checkout");
        let execution = RunSink::start(
            &Commands::new(table.clone()),
            root.clone().into(),
            ::execution::background::Invocation::shell("flood"),
            CancellationToken::new(),
        );
        for n in 0..MAX_WAITING + 3 {
            execution.channel().result(n.to_string());
        }
        let mut last = None;
        while let Some(due) = result_of(&table, &root) {
            last = Some(due.line);
        }
        let last = last.unwrap();
        assert!(last.contains(&format!("{}", MAX_WAITING - 1)), "{last}");
        assert!(last.contains("3 later lines were dropped"), "{last}");
    }

    #[tokio::test]
    async fn a_command_whose_task_died_without_ending_leaves() {
        let table = Arc::new(Table::default());
        let root = PathBuf::from("/checkout");
        let execution = start(&table, &root, "crashy");
        let _ = tokio::spawn(async move {
            let _command = execution;
            panic!("died before end");
        })
        .await;
        assert!(table.background(&root).is_empty());
    }

    #[tokio::test]
    async fn a_command_that_ends_with_nothing_to_say_leaves() {
        let table = Arc::new(Table::default());
        let root = PathBuf::from("/checkout");
        let execution = RunSink::start(
            &Commands::new(table.clone()),
            root.clone().into(),
            ::execution::background::Invocation::shell("quiet"),
            Default::default(),
        );
        execution.end();
        assert!(table.background(&root).is_empty());
        assert!(result_of(&table, &root).is_none());
    }

    #[tokio::test]
    async fn a_removed_checkout_stops_its_commands() {
        let table = Arc::new(Table::default());
        let (a, _) = table.add(
            "/repo.worktrees/a".into(),
            ::execution::background::Invocation::shell("a"),
            Default::default(),
        );
        table.add(
            "/repo".into(),
            ::execution::background::Invocation::shell("main"),
            Default::default(),
        );
        let stop = match &table.lock().items[0].phase {
            Phase::Running { stop } => stop.clone(),
            Phase::Over { .. } => panic!("it runs"),
        };
        table.drop_under(Path::new("/repo.worktrees/a"));
        assert!(stop.is_cancelled(), "#{a} was asked to stop");
        assert!(table.background(Path::new("/repo.worktrees/a")).is_empty());
        assert_eq!(table.background(Path::new("/repo")).len(), 1);
    }

    type Reruns = tokio::sync::mpsc::UnboundedReceiver<(Arc<dyn RunHandle>, CancellationToken)>;

    // A command that can run again: each rerun hands back the handle and stop
    // it was given, as a launch would keep them.
    fn rerunnable(table: &Arc<Table>, root: &Path) -> (Arc<dyn RunHandle>, Reruns) {
        let execution = start(table, root, "serve");
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        execution.rerun(
            Arc::new(move |execution, stop| {
                let _ = tx.send((execution, stop));
                Ok(())
            }),
            Again::default(),
        );
        (execution, rx)
    }

    // Shutdown must preserve completed results and ignore late reports.
    #[tokio::test]
    async fn shutdown_stops_only_running_commands_on_its_checkout() {
        let table = Arc::new(Table::default());
        let root = Path::new("/checkout");
        let (running, _) = rerunnable(&table, root);
        let (finished, _) = rerunnable(&table, root);
        finished.channel().result("done".into());
        finished.end();
        let stop = CancellationToken::new();
        let plain = Commands::new(table.clone()).start(
            root.into(),
            ::execution::background::Invocation::shell("plain"),
            stop.clone(),
        );
        let elsewhere = start(&table, Path::new("/elsewhere"), "elsewhere");

        let stopped = table.stop_running(root, "process exiting");
        assert_eq!(stopped.len(), 2);
        assert!(stopped[0].starts_with(&format!("#{} ", running.id())));
        assert!(stopped[1].starts_with(&format!("#{} ", plain.id())));
        assert!(stop.is_cancelled());
        assert!(table.stop_running(root, "process exiting").is_empty());
        assert_eq!(table.background(root)[0].state, State::Stopped);
        assert_eq!(table.background(root)[1].state, State::Back);
        assert_eq!(
            table.background(Path::new("/elsewhere"))[0].id,
            elsewhere.id()
        );

        running.channel().result("late".into());
        plain.channel().result("late".into());
        running.end();
        assert_eq!(table.waiting(root, running.id()), Some(vec![]));
        assert_eq!(table.waiting(root, plain.id()), None);
        let Some((id, Back::Result(due))) = table.take_back(root) else {
            panic!("the completed result is still due")
        };
        assert_eq!(id, finished.id());
        assert_eq!(due.text, "done");
    }

    // Stopped, it stays listed; restarted, it runs again under its id once
    // the last run has let go, and that run's late words are not heard.
    #[tokio::test]
    async fn a_restarted_command_waits_for_the_last_run_and_keeps_its_id() {
        let table = Arc::new(Table::default());
        let root = PathBuf::from("/checkout");
        let (old, mut reruns) = rerunnable(&table, &root);
        let id = old.id();

        table.stop(&root, id).unwrap();
        old.channel().result("said as it went".into());
        assert_eq!(table.background(&root)[0].state, State::Stopped);

        table.restart(&root, id).unwrap();
        assert_eq!(table.background(&root)[0].state, State::Running);
        tokio::task::yield_now().await;
        assert!(reruns.try_recv().is_err(), "the last run still holds on");

        old.channel().result("late".into());
        drop(old);
        let (new, stop) = reruns.recv().await.expect("run again");
        assert_eq!(new.id(), id);
        assert!(table.waiting(&root, id).unwrap().is_empty(), "{id}");
        assert_eq!(table.background(&root)[0].state, State::Running);

        table.restart(&root, id).unwrap();
        assert!(stop.is_cancelled(), "a running one is stopped first");
        new.channel().result("exited 1".into());
        new.end();
        assert_eq!(table.background(&root)[0].state, State::Running);
    }

    // A command that says as data how it runs again crosses to the next pi
    // through its file: listed there under its id, stopped even if it was
    // running, and it starts over; ids given out later pass it. One that
    // cannot run again is left behind, and the file is read once.
    #[tokio::test]
    async fn a_command_is_carried_to_the_next_pi() {
        let old = Arc::new(Table::default());
        let root = PathBuf::from("/checkout");
        let plain = start(&old, &root, "plain");
        let invocation = Invocation::Tool {
            name: "serve".into(),
            args: json!({"port":"8080", "prompt":"line one\nline two"}),
        };
        let owner = Owner {
            session: "original-session".into(),
            request: Some(message::MessageId::new("original-request".into()).unwrap()),
        };
        let execution = Commands::new(old.clone()).start(
            Scope {
                root: root.clone(),
                owner: Some(owner.clone()),
            },
            invocation.clone(),
            CancellationToken::new(),
        );
        let again = Again {
            command: "python3 serve.py".into(),
            cwd: root.clone(),
            ..Again::default()
        };
        execution.rerun(Arc::new(|_, _| Ok(())), again.clone());
        let running = start(&old, &root, "watch");
        running.rerun(Arc::new(|_, _| Ok(())), again.clone());
        old.stop(&root, plain.id()).unwrap();
        old.stop(&root, execution.id()).unwrap();

        let carried = old.carried(&root);
        assert_eq!(carried.len(), 2, "{carried:?}");
        assert_eq!((carried[0].id, carried[0].stopped), (execution.id(), true));
        assert_eq!((carried[1].id, carried[1].stopped), (running.id(), true));
        assert_eq!(carried[0].owner.as_ref(), Some(&owner));
        assert_eq!(carried[0].again, again);
        assert_eq!(carried[0].invocation, invocation);
        assert!(old.carried(Path::new("/elsewhere")).is_empty());
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("background.json");
        hand_over(&path, &carried[..1]).unwrap();
        let back = take_over(&path).unwrap();
        assert!(take_over(&path).unwrap().is_empty(), "read once");

        let new = Arc::new(Table::default());
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        for c in back {
            let tx = tx.clone();
            new.revive(
                c,
                Arc::new(move |execution, _| {
                    let _ = tx.send(execution.id());
                    Ok(())
                }),
            );
        }
        assert_eq!(new.carried(&root)[0].owner.as_ref(), Some(&owner));
        let listed = new.background(&root);
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].invocation.as_ref(), &invocation);
        let launch = listed[0].launch.as_ref().unwrap();
        assert_eq!((&launch.command, &launch.cwd), (&again.command, &again.cwd));
        assert_eq!(
            (listed[0].id, listed[0].state),
            (execution.id(), State::Stopped)
        );
        new.restart(&root, execution.id()).unwrap();
        assert_eq!(rx.recv().await, Some(execution.id()));
        assert!(start(&new, &root, "next").id() > execution.id());

        // Another session's pi gave out the same id: this one takes a free one.
        new.revive(carried[0].clone(), Arc::new(|_, _| Ok(())));
        let ids: Vec<_> = new.background(&root).iter().map(|j| j.id).collect();
        let unique: std::collections::HashSet<_> = ids.iter().collect();
        assert_eq!(unique.len(), ids.len(), "{ids:?}");

        hand_over(&path, &carried).unwrap();
        hand_over(&path, &[]).unwrap();
        assert!(!path.exists(), "nothing to carry clears what was left");
    }

    // One that ended by itself is kept to start over; a stop leaves it be.
    #[tokio::test]
    async fn an_exited_command_is_kept_to_start_over() {
        let table = Arc::new(Table::default());
        let root = PathBuf::from("/checkout");
        let (execution, _reruns) = rerunnable(&table, &root);
        let id = execution.id();
        execution.channel().result("exited 1".into());
        execution.end();
        assert!(result_of(&table, &root).is_some());
        assert_eq!(table.background(&root)[0].state, State::Exited);
        assert!(table.stop(&root, id).is_err());
        assert_eq!(table.background(&root)[0].state, State::Exited);
    }

    // Stopped while waiting for the last run to let go: nothing starts.
    #[tokio::test]
    async fn a_restart_stopped_before_it_starts_never_runs() {
        let table = Arc::new(Table::default());
        let root = PathBuf::from("/checkout");
        let (old, mut reruns) = rerunnable(&table, &root);
        let id = old.id();
        table.restart(&root, id).unwrap();
        table.stop(&root, id).unwrap();
        drop(old);
        for _ in 0..10 {
            tokio::task::yield_now().await;
        }
        assert!(reruns.try_recv().is_err(), "it was stopped first");
        assert_eq!(table.background(&root)[0].state, State::Stopped);
    }

    #[tokio::test]
    async fn only_a_command_that_says_how_can_restart() {
        let table = Arc::new(Table::default());
        let root = PathBuf::from("/checkout");
        let execution = start(&table, &root, "find callers");
        let why = table.restart(&root, execution.id()).unwrap_err();
        assert!(why.contains("cannot be started over"), "{why}");
        assert!(table.restart(&root, 99).is_err());
    }
}
