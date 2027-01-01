//! A submitted operation, its execution plan, and its outputs. Surfaces render
//! these values; neither the sender nor the renderer defines command behavior.

pub mod host;
pub(crate) mod ingress;
pub mod messages;
pub mod queue;

use std::sync::atomic::{AtomicU64, Ordering};

use crate::core::Core;
use crate::driver::{Ended, Origin};
use crate::input::{Intent, Rewound, Step};
use ::execution::channel::Outcome;
use pi_store::listing::Listing;

/// Identity remains attached to an operation while other operations run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Request {
    pub id: u64,
    pub origin: Origin,
    pub session: u64,
}

impl Request {
    pub fn new(origin: Origin, session: u64) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        Self {
            id: NEXT.fetch_add(1, Ordering::Relaxed),
            origin,
            session,
        }
    }
}

/// Content before a surface lays it out. Empty notices still complete the
/// request, even when there is nothing to print.
#[derive(Debug)]
pub enum Output {
    Notice(String),
    Listing(Listing),
    Text(String),
    /// A call the person made themselves: the answer goes on screen, the note
    /// to the model's next request — the same answer, told twice on purpose.
    Ran {
        shown: String,
        note: String,
    },
    Compacted(agent::Report),
}

/// State changes a surface must adopt after execution. The output is separate
/// so adopting a changed session cannot swallow the operation's answer.
pub enum Change {
    None,
    Session,
    Directory,
    Rewound(Rewound),
}

/// Immediate results and operations needing an asynchronous or host capability.
pub enum Action {
    Complete {
        change: Change,
        output: Output,
    },
    Prompt {
        send: agent::session::Prompt,
        typed: Option<String>,
    },
    Bash(String),
    Compact(Option<String>),
    Tool {
        name: String,
        args: serde_json::Value,
    },
    McpPrompt {
        prompt: mcp::Prompt,
        args: String,
        typed: String,
    },
    Mcp(crate::core::mcp::McpAction),
    Edit(crate::core::resolve::Editable),
    Surface {
        word: String,
        args: String,
    },
    Tell(crate::core::tell::TellPlan),
    Route(crate::core::team::RoutePlan),
    Quit,
}

/// Run the synchronous part once. All consumers receive the same output,
/// including commands which also replace or move the current session.
pub fn dispatch(core: &mut Core, intent: Intent) -> Action {
    let (change, output) = match core.dispatch(intent) {
        Step::Notice(text) => (Change::None, Output::Notice(text)),
        Step::Handled(rows) => (Change::None, Output::Listing(rows)),
        Step::Swap(text) => (Change::Session, Output::Notice(text)),
        Step::Moved(text) => (Change::Directory, Output::Notice(text)),
        Step::Rewound(outcome, notes) => {
            let text = rewind_output(core, &outcome, notes);
            (Change::Rewound(outcome), Output::Notice(text))
        }
        Step::Prompt { send, typed } => return Action::Prompt { send, typed },
        Step::Bash(command) => return Action::Bash(command),
        Step::Compact(focus) => return Action::Compact(focus),
        Step::Tool { name, args } => return Action::Tool { name, args },
        Step::McpPrompt {
            prompt,
            args,
            typed,
        } => {
            return Action::McpPrompt {
                prompt,
                args,
                typed,
            };
        }
        Step::Mcp(action) => return Action::Mcp(action),
        Step::Edit(file) => return Action::Edit(file),
        Step::Surface { word, args } => return Action::Surface { word, args },
        Step::Tell(plan) => return Action::Tell(plan),
        Step::Route(plan) => return Action::Route(plan),
        Step::Quit => return Action::Quit,
    };
    Action::Complete { change, output }
}

/// Describe the new end of the transcript and include any save or restore notices.
pub fn rewind_output(core: &Core, outcome: &Rewound, notes: Vec<String>) -> String {
    let tail = || {
        core.session()
            .session()
            .and_then(|s| s.last_node())
            .map(|n| pi_store::text::clip(n.show(), 60))
            .filter(|t| !t.is_empty())
            .map(|t| format!(" — the transcript now ends at {t}"))
            .unwrap_or_default()
    };
    let head = match outcome {
        Rewound::Nothing if !notes.is_empty() => return crate::input::notice(notes),
        Rewound::Nothing => "nothing to rewind to".into(),
        Rewound::Unsent(_) => "unsent".into(),
        Rewound::Kept => format!("rewound{}", tail()),
        Rewound::Redone => format!("redone{}", tail()),
    };
    crate::input::notice(std::iter::once(head).chain(notes))
}

/// A completed task retains its request, including after a session switch.
pub struct Completion {
    pub request: Request,
    pub output: Output,
    pub outcome: Outcome,
}

pub enum Kind {
    Turn,
    Bash { lines: Vec<String> },
    BashBackground { id: u64, lines: Vec<String> },
    Compact(Option<agent::Report>),
}

#[derive(Debug)]
pub enum RunError {
    Agent(agent::AgentError),
    Failed(String),
    Exit(i32),
    Crashed,
}

impl From<agent::AgentError> for RunError {
    fn from(error: agent::AgentError) -> Self {
        Self::Agent(error)
    }
}

impl std::fmt::Display for RunError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Agent(error) => std::fmt::Display::fmt(error, f),
            Self::Failed(message) => f.write_str(message),
            Self::Exit(code) => write!(f, "exit {code}"),
            Self::Crashed => f.write_str("the run crashed"),
        }
    }
}

impl std::error::Error for RunError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Agent(error) => Some(error),
            Self::Failed(_) | Self::Exit(_) | Self::Crashed => None,
        }
    }
}

impl RunError {
    pub fn is_cancelled(&self) -> bool {
        matches!(self, Self::Agent(agent::AgentError::Cancelled))
    }

    pub fn ended(&self) -> Ended {
        if self.is_cancelled() {
            Ended::Stopped
        } else {
            Ended::Failed(self.to_string())
        }
    }

    pub fn outcome(&self) -> Outcome {
        match self {
            Self::Agent(agent::AgentError::Cancelled) => Outcome::Stopped(String::new()),
            Self::Exit(code) => Outcome::Exited(*code),
            Self::Agent(_) | Self::Failed(_) | Self::Crashed => Outcome::Failed(self.to_string()),
        }
    }
}

pub type RunResult = Result<llm::stream::Usage, RunError>;

pub struct Done {
    pub request: Request,
    pub kind: Kind,
    pub ran: Option<(agent::session::Session, RunResult)>,
}

impl Done {
    pub fn ended(&self) -> Ended {
        match &self.ran {
            Some((_, Ok(_))) => Ended::Done,
            Some((_, Err(error))) => error.ended(),
            None => RunError::Crashed.ended(),
        }
    }

    pub fn outcome(&self) -> Outcome {
        operation_outcome(&self.kind, self.ran.as_ref().map(|(_, result)| result))
    }

    /// Model text streams separately; other tasks retain their complete output.
    pub fn completion(&self) -> Option<Completion> {
        operation_completion(
            self.request,
            &self.kind,
            self.ran.as_ref().map(|(_, result)| result),
        )
    }
}

fn operation_outcome(kind: &Kind, result: Option<&RunResult>) -> Outcome {
    match result {
        Some(Ok(_)) if matches!(kind, Kind::Bash { .. }) => Outcome::Exited(0),
        Some(Ok(_)) => Outcome::Done,
        Some(Err(error)) => error.outcome(),
        None => RunError::Crashed.outcome(),
    }
}

fn operation_completion(
    request: Request,
    kind: &Kind,
    result: Option<&RunResult>,
) -> Option<Completion> {
    let output = match kind {
        Kind::Turn => return None,
        Kind::Compact(report) if result.is_some_and(Result::is_ok) => compaction_output(*report),
        Kind::Compact(_) => Output::Notice(String::new()),
        Kind::Bash { lines, .. } | Kind::BashBackground { lines, .. } => {
            Output::Text(lines.join("\n"))
        }
    };
    Some(Completion {
        request,
        output,
        outcome: operation_outcome(kind, result),
    })
}

thread_local! {
    // How many `guard`s are polling on this thread right now.
    static GUARDING: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Whether a panic raised on this thread now is one `guard` will catch: the
/// process goes on, so whatever a panic hook would tear down is still in use.
pub fn panic_is_caught() -> bool {
    GUARDING.with(std::cell::Cell::get) > 0
}

/// A panic cannot leave a request waiting forever or hide a lost session.
pub async fn guard<F, T>(run: F) -> Option<T>
where
    F: std::future::Future<Output = T>,
{
    use futures::FutureExt;
    struct Polling;
    impl Drop for Polling {
        fn drop(&mut self) {
            GUARDING.with(|n| n.set(n.get() - 1));
        }
    }
    let mut run = std::pin::pin!(run);
    // Counted only while it polls: between polls the thread runs other work,
    // whose panics nothing here catches.
    let polled = std::future::poll_fn(move |cx| {
        GUARDING.with(|n| n.set(n.get() + 1));
        let _polling = Polling;
        run.as_mut().poll(cx)
    });
    std::panic::AssertUnwindSafe(polled)
        .catch_unwind()
        .await
        .ok()
}

pub async fn compact(
    request: Request,
    mut session: agent::session::Session,
    agent: agent::Agent,
    tx: agent::event::Sender,
    focus: Option<String>,
    session_id: Option<String>,
    cancel: tokio_util::sync::CancellationToken,
) -> Done {
    let out = guard(async move {
        let ran = tokio::select! {
            got = agent.compact_now(&mut session, &tx, cancel.clone(), focus.as_deref(), session_id.as_deref()) => Ok(got),
            _ = cancel.cancelled() => Err(agent::AgentError::Cancelled),
        };
        (session, ran)
    })
    .await;
    let (report, ran) = match out {
        Some((session, Ok(report))) => (report, Some((session, Ok(llm::stream::Usage::default())))),
        Some((session, Err(e))) => (None, Some((session, Err(e.into())))),
        None => (None, None),
    };
    Done {
        request,
        kind: Kind::Compact(report),
        ran,
    }
}

/// Content left by a successful compaction.
pub fn compaction_output(report: Option<agent::Report>) -> Output {
    match report {
        Some(report) => Output::Compacted(report),
        None => Output::Notice("nothing to compact — all of it is the working context kept".into()),
    }
}

pub async fn bash(
    request: Request,
    mut session: agent::session::Session,
    ctx: tool::Ctx,
    command: String,
    shell: pi_tools::bash::Bash,
    checkpoints: pi_store::session::checkpoints::Checkpoints,
) -> Done {
    let out = guard(async move {
        let (kind, result) = match crate::core::bash::run_bash(&ctx, &command, &shell).await {
            Ok(mut out) => {
                if let Some(entry) =
                    crate::core::bash::record_bash(&mut session, &command, out.text)
                    && let Err(why) = checkpoints.record_untracked(entry.0, "bash")
                {
                    out.output.push(format!("checkpoint unavailable: {why}"));
                }
                match out.completion {
                    pi_tools::bash::Completion::Background { id } => (
                        Kind::BashBackground {
                            id,
                            lines: out.output,
                        },
                        Ok(llm::stream::Usage::default()),
                    ),
                    pi_tools::bash::Completion::Exited(code) => {
                        let result = if ctx.cancel.is_cancelled() {
                            Err(agent::AgentError::Cancelled.into())
                        } else if code != 0 {
                            Err(RunError::Exit(code))
                        } else {
                            Ok(llm::stream::Usage::default())
                        };
                        (Kind::Bash { lines: out.output }, result)
                    }
                }
            }
            Err(tool::ToolError::Cancelled) => (
                Kind::Bash { lines: Vec::new() },
                Err(agent::AgentError::Cancelled.into()),
            ),
            Err(error) => (
                Kind::Bash { lines: Vec::new() },
                Err(RunError::Failed(format!(
                    "failed to run `{command}`: {error}"
                ))),
            ),
        };
        (session, result, kind)
    })
    .await;
    let (kind, ran) = match out {
        Some((session, ran, kind)) => (kind, Some((session, ran))),
        None => (Kind::Bash { lines: Vec::new() }, None),
    };
    Done { request, kind, ran }
}

/// Resources lent to one admitted model run. Its response owner is created
/// before execution; retries never create a second semantic input.
pub struct Turn {
    pub responder: messages::Responder,
    pub request: Request,
    pub session: agent::session::Session,
    pub agent: agent::Agent,
    pub ctx: tool::Ctx,
    pub events: agent::event::Sender,
    pub retry: agent::Retry,
    pub input: crate::driver::input::Input,
}

impl Turn {
    pub async fn run(self) -> Done {
        let Self {
            mut responder,
            request,
            mut session,
            agent,
            ctx,
            events,
            retry,
            input,
        } = self;
        let messages = responder.messages();
        let input = input.with_messages(
            messages,
            responder
                .request()
                .request_id()
                .expect("model input request"),
        );
        let out = guard(agent.run_with_input(&mut session, &ctx, &events, &retry, &input)).await;
        let status = match &out {
            Some(Ok(_)) => message::Status::Done,
            Some(Err(agent::AgentError::Cancelled)) => message::Status::Stopped,
            Some(Err(error)) => message::Status::Failed(message::Failure {
                code: "MODEL_FAILED".into(),
                message: error.to_string(),
            }),
            None => message::Status::Failed(message::Failure {
                code: "RUN_CRASHED".into(),
                message: "model run exited unexpectedly".into(),
            }),
        };
        if let Err(error) = input.close_calls(match &status {
            message::Status::Done => message::Status::Failed(message::Failure {
                code: "MISSING_TOOL_RESULT".into(),
                message: "model run ended without a tool result".into(),
            }),
            status => status.clone(),
        }) {
            return Done {
                request,
                kind: Kind::Turn,
                ran: Some((session, Err(RunError::Failed(error)))),
            };
        }
        let body = session
            .entries()
            .iter()
            .rev()
            .find_map(|entry| match entry {
                agent::session::Entry::Answer { blocks, .. } => Some(
                    blocks
                        .iter()
                        .filter_map(|block| match block {
                            llm::message::AssistantContent::Text(text) => {
                                Some(message::Block::Text(text.text.clone()))
                            }
                            llm::message::AssistantContent::Reasoning(reasoning) => {
                                Some(message::Block::Reasoning(reasoning.clone()))
                            }
                            llm::message::AssistantContent::ToolCall(_) => None,
                        })
                        .collect(),
                ),
                agent::session::Entry::Ask { .. } => Some(Vec::new()),
                _ => None,
            })
            .unwrap_or_default();
        if let Err(error) = input.close_results(status.clone(), &body) {
            return Done {
                request,
                kind: Kind::Turn,
                ran: Some((session, Err(RunError::Failed(error)))),
            };
        }
        if let Err(error) = responder.complete(status, body) {
            return Done {
                request,
                kind: Kind::Turn,
                ran: Some((session, Err(RunError::Failed(error.to_string())))),
            };
        };

        Done {
            request,
            kind: Kind::Turn,
            ran: out.map(|out| (session, out.map_err(Into::into))),
        }
    }
}

pub type Started = Completion;

pub async fn tool(
    request: Request,
    tool: std::sync::Arc<dyn tool::Tool>,
    args: serde_json::Value,
    ctx: tool::Ctx,
) -> Started {
    let name = tool.name().to_string();
    // A tool that takes nothing has no call to quote; saying `{}` names nothing.
    let called = match args.as_object() {
        Some(map) if map.is_empty() => "with no arguments".to_string(),
        _ => format!("as `{}`", tool::summary(&args)),
    };
    let said = guard(crate::core::tools::run_named(tool, args, &ctx))
        .await
        .unwrap_or_else(|| Some(Err("it panicked".into())));
    let (output, outcome) = match said {
        Some(Ok(text)) => {
            let mut shown = crate::core::tools::shown(&name, &text)
                .collect::<Vec<_>>()
                .join("\n");
            if shown.is_empty() {
                shown.push_str("(no output)");
            }
            let note =
                format!("The user ran `{name}` directly, {called}, and it answered:\n\n{text}");
            (Output::Ran { shown, note }, Outcome::Done)
        }
        Some(Err(why)) => (
            Output::Notice(String::new()),
            Outcome::Failed(format!("{name}: {why}")),
        ),
        None => (
            Output::Notice(String::new()),
            Outcome::Stopped(String::new()),
        ),
    };
    Started {
        request,
        output,
        outcome,
    }
}

pub struct Fetched {
    pub request: Request,
    pub typed: String,
    pub text: Result<String, String>,
}

pub struct Told {
    pub request: Request,
    pub result: Result<String, String>,
}

pub async fn deliver_tell(request: Request, plan: crate::core::tell::TellPlan) -> Told {
    let mut jobs = tokio::task::JoinSet::new();
    let count = plan.targets.len();
    for (idx, target) in plan.targets.into_iter().enumerate() {
        let text = plan.text.clone();
        let source = plan.source.clone();
        let reason = plan.reason.clone();
        jobs.spawn(async move {
            let label = match &target.role {
                Some(role) => format!("@{role}"),
                None => target.session.clone(),
            };
            let res = crate::driver::services::tell(&target.session, &text, &source, &reason, None)
                .await
                .map(|_| ());
            (idx, label, res)
        });
    }
    let mut outcomes: Vec<Option<(String, Result<(), String>)>> = vec![None; count];
    while let Some(joined) = jobs.join_next().await {
        if let Ok((idx, label, res)) = joined {
            outcomes[idx] = Some((label, res));
        }
    }
    let mut sent = Vec::new();
    let mut failed = Vec::new();
    for entry in outcomes.into_iter().flatten() {
        let (label, res) = entry;
        match res {
            Ok(_) => sent.push(label),
            Err(why) => failed.push(format!("{label}: {why}")),
        }
    }
    let result = if failed.is_empty() {
        Ok(format!("sent to {}", sent.join(", ")))
    } else if sent.is_empty() {
        Err(failed.join("; "))
    } else {
        Err(format!(
            "sent to {}; failed: {}",
            sent.join(", "),
            failed.join("; ")
        ))
    };
    Told { request, result }
}

pub async fn fetch(request: Request, prompt: mcp::Prompt, args: String, typed: String) -> Fetched {
    let text = guard(async {
        const WAIT: std::time::Duration = std::time::Duration::from_secs(30);
        tokio::time::timeout(WAIT, prompt.text(&args))
            .await
            .unwrap_or_else(|_| Err(format!("{} did not answer", prompt.word())))
    })
    .await
    .unwrap_or_else(|| Err(format!("{} panicked", prompt.word())));
    Fetched {
        request,
        typed,
        text,
    }
}

#[cfg(test)]
mod tests {
    #[tokio::test]
    async fn a_completed_direct_command_reports_its_actual_exit_code() {
        use super::*;

        let dir = tempfile::tempdir().unwrap();
        let ctx = tool::Ctx::new(tool::Workspace::new(dir.path()).unwrap());
        for code in [0, 3] {
            let done = bash(
                Request::new(Origin::Input(99), 1),
                agent::session::Session::default(),
                ctx.clone(),
                format!("exit {code}"),
                pi_tools::bash::Bash::foreground(),
                pi_store::session::checkpoints::Checkpoints::new(
                    dir.path(),
                    dir.path().to_path_buf(),
                ),
            )
            .await;
            assert!(matches!(done.outcome(), Outcome::Exited(actual) if actual == code));
            assert!(matches!(
                (code, done.ended()),
                (0, Ended::Done) | (3, Ended::Failed(_))
            ));
        }
    }

    #[tokio::test]
    async fn a_handed_off_command_acknowledges_without_reporting_an_exit() {
        use super::*;
        use std::sync::Arc;

        let dir = tempfile::tempdir().unwrap();
        let ctx = tool::Ctx::new(tool::Workspace::new(dir.path()).unwrap());
        let table = Arc::new(crate::driver::background::Table::default());
        let shell = pi_tools::bash::Bash::new(Arc::new(crate::driver::background::Commands::new(
            table.clone(),
        )));
        let command = "echo ready > started; while [ ! -f release ]; do sleep 0.01; done; exit 3";
        let call = {
            let ctx = ctx.clone();
            tokio::spawn(bash(
                Request::new(Origin::Input(99), 1),
                agent::session::Session::default(),
                ctx,
                command.into(),
                shell,
                pi_store::session::checkpoints::Checkpoints::new(
                    dir.path(),
                    dir.path().to_path_buf(),
                ),
            ))
        };
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while !dir.path().join("started").exists() {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the command started");
        assert_eq!(ctx.background_running(), 1);
        let done = tokio::time::timeout(std::time::Duration::from_secs(5), call)
            .await
            .unwrap()
            .unwrap();
        let outcome = done.outcome();
        assert!(matches!(done.ended(), Ended::Done));
        let output = done.completion().unwrap().output;
        std::fs::write(dir.path().join("release"), "").unwrap();
        let result = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                if let Some(result) = table.take_ready_results(dir.path()) {
                    break result.line;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the real exit arrived");
        assert!(result.contains("exited 3"), "{result}");
        assert!(
            matches!(outcome, Outcome::Done),
            "handoff is not an exit: {outcome:?}"
        );
        let Output::Text(notice) = output else {
            panic!("the handoff notice")
        };
        assert!(notice.contains("command #1"), "{notice}");
    }

    #[test]
    fn a_panic_under_guard_is_known_to_be_caught() {
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let prior = std::panic::take_hook();
        let (saw, here) = (seen.clone(), std::thread::current().id());
        // The hook is the process's: other tests' panics are not this one's.
        std::panic::set_hook(Box::new(move |_| {
            if std::thread::current().id() == here {
                saw.lock().unwrap().push(super::panic_is_caught());
            }
        }));
        let out = futures::executor::block_on(super::guard(async {
            if super::panic_is_caught() {
                panic!("caught");
            }
        }));
        let outside = std::panic::catch_unwind(|| panic!("not guarded"));
        std::panic::set_hook(prior);
        assert!(out.is_none() && outside.is_err());
        assert_eq!(*seen.lock().unwrap(), [true, false]);
        assert!(
            !super::panic_is_caught(),
            "the count unwound with the panic"
        );
    }
}
