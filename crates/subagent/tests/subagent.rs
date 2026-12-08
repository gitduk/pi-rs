use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use futures::stream::{BoxStream, StreamExt};
use llm::model::ModelSpec;
use llm::request::Request;
use llm::stream::{BlockKind, StopReason, StreamEvent, Usage};
use llm::transport::Transport;
use serde_json::{Value, json};

mod common;
use common::spec;

use agent::session::Session;
use agent::{Agent, Archive, Retry};
use subagent::Subagent;
use tool::{Ctx, FileLocks, Registry, Tier, Tool, ToolError, ToolOutput, Viewed, Workspace};

struct Scripted {
    turns: Vec<Vec<StreamEvent>>,
    next: AtomicUsize,
    // Every system prompt that went out, parent's and child's alike.
    saw: Arc<std::sync::Mutex<Vec<String>>>,
}

#[async_trait]
impl Transport for Scripted {
    async fn stream(
        &self,
        _spec: &ModelSpec,
        req: &Request,
    ) -> llm::Result<BoxStream<'static, llm::Result<StreamEvent>>> {
        if let Some(system) = &req.system {
            self.saw.lock().unwrap().push(system.clone());
        }
        let i = self.next.fetch_add(1, Ordering::SeqCst);
        let events = self.turns.get(i).cloned().unwrap_or_default();
        Ok(futures::stream::iter(events.into_iter().map(Ok)).boxed())
    }
}

// What a checkout stands on; these tests check that it is passed on, not
// what it says.
const STANDING: &str = "\n\nStanding marker.\nnever touch infra/\n";

fn text_turn(body: &str) -> Vec<StreamEvent> {
    vec![
        StreamEvent::BlockStart {
            index: 0,
            kind: BlockKind::Text,
        },
        StreamEvent::TextDelta {
            index: 0,
            delta: body.into(),
        },
        StreamEvent::Done {
            stop: StopReason::EndTurn,
            usage: Usage {
                input: 1_000,
                output: 7,
                ..Default::default()
            },
        },
    ]
}

fn call_turn(id: &str, name: &str, args: &str) -> Vec<StreamEvent> {
    vec![
        StreamEvent::BlockStart {
            index: 0,
            kind: BlockKind::ToolCall {
                id: Some(id.into()),
                name: name.into(),
            },
        },
        StreamEvent::ToolArgsDelta {
            index: 0,
            delta: args.into(),
        },
        StreamEvent::Done {
            stop: StopReason::ToolUse,
            usage: Usage {
                input: 500,
                output: 3,
                ..Default::default()
            },
        },
    ]
}

// What the child's `Ctx` turned out to be, captured from inside its own run —
// the only place the split in §4.1 is observable.
#[derive(Default)]
struct Seen {
    locks: std::sync::Mutex<Option<FileLocks>>,
    viewed: std::sync::Mutex<Option<Viewed>>,
    root: std::sync::Mutex<Option<std::path::PathBuf>>,
    namespace: std::sync::Mutex<Option<String>>,
    spill: std::sync::Mutex<Option<std::path::PathBuf>>,
    fenced: std::sync::Mutex<Option<bool>>,
}

struct Probe {
    seen: Arc<Seen>,
    // Tripped from inside the child's run, which is where Esc arrives from
    // the child's point of view.
    trip: Option<tokio_util::sync::CancellationToken>,
}

#[async_trait]
impl Tool for Probe {
    fn name(&self) -> &str {
        "probe"
    }
    fn description(&self) -> &str {
        "records the ctx it was handed"
    }
    fn schema(&self) -> Value {
        json!({ "type": "object", "properties": {}, "additionalProperties": false })
    }
    fn tier(&self) -> Tier {
        Tier::Read
    }
    async fn execute(&self, _args: Value, ctx: &Ctx) -> Result<ToolOutput, ToolError> {
        *self.seen.locks.lock().unwrap() = Some(ctx.file_locks.clone());
        *self.seen.viewed.lock().unwrap() = Some(ctx.viewed.clone());
        *self.seen.root.lock().unwrap() = Some(ctx.workspace.root().to_path_buf());
        *self.seen.namespace.lock().unwrap() = Some(ctx.spill_namespace().to_string());
        *self.seen.spill.lock().unwrap() = Some(ctx.spill_root().to_path_buf());
        *self.seen.fenced.lock().unwrap() = Some(ctx.workspace.fenced());
        if let Some(trip) = &self.trip {
            trip.cancel();
        }
        Ok(ToolOutput::text("probed"))
    }
}

// Finishes only when its token is tripped — a scripted stream is ready
// instantly, so this avoids racing it the way a slow real provider wouldn't.
struct Sleeper;

#[async_trait]
impl Tool for Sleeper {
    fn name(&self) -> &str {
        "sleeper"
    }
    fn description(&self) -> &str {
        "waits to be stopped"
    }
    fn schema(&self) -> Value {
        json!({ "type": "object", "properties": {}, "additionalProperties": false })
    }
    fn tier(&self) -> Tier {
        Tier::Read
    }
    async fn execute(&self, _args: Value, ctx: &Ctx) -> Result<ToolOutput, ToolError> {
        ctx.cancel.cancelled().await;
        Err(ToolError::Cancelled)
    }
}

// Ignores its token: a call that will not stop, which the child is dropped
// over once the grace runs out.
struct Stubborn;

#[async_trait]
impl Tool for Stubborn {
    fn name(&self) -> &str {
        "stubborn"
    }
    fn description(&self) -> &str {
        "never returns"
    }
    fn schema(&self) -> Value {
        json!({ "type": "object", "properties": {}, "additionalProperties": false })
    }
    fn tier(&self) -> Tier {
        Tier::Read
    }
    async fn execute(&self, _args: Value, _ctx: &Ctx) -> Result<ToolOutput, ToolError> {
        std::future::pending().await
    }
}

#[derive(Default)]
struct Kept {
    // The child's whole transcript, the only way anything outside it can see
    // what it was allowed to do.
    sessions: std::sync::Mutex<Vec<(String, String)>>,
    parents: std::sync::Mutex<Vec<String>>,
    fail_save: std::sync::atomic::AtomicBool,
}

struct Keeping<'a> {
    archive: &'a Kept,
    parent: String,
    id: String,
}

impl Archive for Kept {
    fn open(&self, parent: &str, id: &str, _: &str) -> Box<dyn agent::ArchiveWriter + '_> {
        Box::new(Keeping {
            archive: self,
            parent: parent.into(),
            id: id.into(),
        })
    }
}

impl agent::ArchiveWriter for Keeping<'_> {
    fn finish(
        &self,
        session: Session,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), String>> + Send + '_>> {
        if self.archive.fail_save.load(Ordering::Relaxed) {
            return Box::pin(async {
                Err("child transcript not saved: injected disk error".into())
            });
        }
        self.archive
            .parents
            .lock()
            .unwrap()
            .push(self.parent.clone());
        self.archive
            .sessions
            .lock()
            .unwrap()
            .push((self.id.clone(), format!("{:?}", session.entries())));
        Box::pin(async { Ok(()) })
    }
}

// Parent and child share one scripted transport, so the turns run in the order
// written: the parent's call, then the whole child, then the parent's answer.
fn harness(turns: Vec<Vec<StreamEvent>>) -> (tempfile::TempDir, Agent, Ctx, Arc<Seen>, Arc<Kept>) {
    rigged(turns, false)
}

fn rigged(
    turns: Vec<Vec<StreamEvent>>,
    esc: bool,
) -> (tempfile::TempDir, Agent, Ctx, Arc<Seen>, Arc<Kept>) {
    let dir = tempfile::tempdir().unwrap();
    let ws = Workspace::new(dir.path()).unwrap();
    let ctx = Ctx::new(ws);
    let seen = Arc::new(Seen::default());
    let kept = Arc::new(Kept::default());
    let mut parent = Agent::new(
        Arc::new(Scripted {
            turns,
            next: AtomicUsize::new(0),
            saw: Arc::default(),
        }),
        spec(),
    );
    std::sync::Arc::make_mut(&mut parent.brief).registry = Registry::new()
        .with(Sleeper)
        .with(Stubborn)
        .with(pi_tools::write::Write)
        .with(Probe {
            seen: seen.clone(),
            trip: esc.then(|| ctx.cancel.clone()),
        });
    let subagent = Subagent::new(
        &parent,
        parent.brief.clone(),
        kept.clone(),
        STANDING,
        Retry::default(),
    );
    let registry = parent.brief.registry.clone().with(subagent);
    std::sync::Arc::make_mut(&mut parent.brief).registry = registry;
    (dir, parent, ctx, seen, kept)
}

async fn drive(
    agent: &Agent,
    ctx: &Ctx,
    prompt: &str,
) -> (Session, Result<llm::stream::Usage, agent::AgentError>) {
    let (tx, _rx) = agent::event::channel();
    let mut session = Session::with_prompt(prompt);
    let out = agent.run(&mut session, ctx, &tx, &Retry::default()).await;
    (session, out)
}

#[tokio::test]
async fn the_child_answers_into_the_parents_transcript() {
    let (_dir, agent, ctx, seen, kept) = harness(vec![
        call_turn(
            "c1",
            "subagent",
            r#"{"description":"count the files","prompt":"count the files"}"#,
        ),
        call_turn("c2", "probe", "{}"),
        text_turn("there are four files"),
        text_turn("the subagent says four"),
    ]);
    let (_session, out) = drive(&agent, &ctx, "how many files").await;

    // D5: the child's spend rides home on the tool result, so the parent's run
    // pays for it — the parent's and child's two turns are 3000 in / 20 out.
    let totals = out.expect("the parent's run ends");
    assert_eq!(
        (totals.input, totals.output),
        (3_000, 20),
        "the run that called the child counts its spend: {totals:?}"
    );

    // D7: one transcript filed, under a namespace of the child's own.
    let sessions = kept.sessions.lock().unwrap();
    assert_eq!(sessions.len(), 1, "one child, one transcript");
    assert!(
        sessions[0].1.contains("count the files"),
        "the filed transcript is the child's own: {}",
        sessions[0].1
    );
    let ns = seen.namespace.lock().unwrap().clone().unwrap();
    assert!(
        ns.contains("subagent"),
        "the child files under its own name: {ns}"
    );
    assert_ne!(ns, ctx.spill_namespace(), "and not the parent's");
    // Filed with the session that called it, so the surface can keep the
    // transcript inside that one.
    assert_eq!(*kept.parents.lock().unwrap(), [ctx.spill_namespace()]);
}

#[tokio::test]
async fn a_final_archive_failure_reaches_the_parent_and_keeps_the_usage() {
    let (_dir, agent, ctx, _seen, kept) = harness(vec![
        call_turn(
            "c1",
            "subagent",
            r#"{"description":"look","prompt":"look"}"#,
        ),
        text_turn("completed child work"),
        text_turn("the save failed"),
    ]);
    kept.fail_save.store(true, Ordering::Relaxed);
    let (session, out) = drive(&agent, &ctx, "go").await;
    let usage = out.unwrap();
    assert_eq!((usage.input, usage.output), (2_500, 17));
    let transcript = format!("{:?}", session.entries());
    assert!(
        transcript.contains("child transcript not saved: injected disk error"),
        "{transcript}"
    );
    assert!(transcript.contains("completed child work"), "{transcript}");
    assert!(transcript.contains("warned: true"), "{transcript}");
}

#[tokio::test]
async fn the_child_shares_the_tree_and_its_bookkeeping() {
    let (_dir, agent, ctx, seen, _kept) = harness(vec![
        call_turn(
            "c1",
            "subagent",
            r#"{"description":"look","prompt":"look"}"#,
        ),
        call_turn("c2", "probe", "{}"),
        text_turn("looked"),
        text_turn("done"),
    ]);
    let _ = drive(&agent, &ctx, "go").await;

    // §4.1: same tree, same write/renumber tables — sharing the tree while
    // splitting those tables is how two writers succeed and one edit vanishes.
    assert_eq!(
        seen.root.lock().unwrap().clone().unwrap(),
        ctx.workspace.root(),
    );
    assert!(Arc::ptr_eq(
        seen.locks.lock().unwrap().as_ref().unwrap(),
        &ctx.file_locks
    ));
    assert!(Arc::ptr_eq(
        seen.viewed.lock().unwrap().as_ref().unwrap(),
        &ctx.viewed
    ));
    // And the spill root: a `spill:<ns>/<n>` the child prints is a name the
    // parent must resolve, so a one-shot run's spills stay in the parent's temp dir.
    assert_eq!(
        seen.spill.lock().unwrap().clone().unwrap(),
        ctx.spill_root(),
        "the child spills where its parent does, under its own name",
    );
}

#[tokio::test]
async fn the_child_cannot_send_out_a_child_of_its_own() {
    let (_dir, agent, ctx, _seen, kept) = harness(vec![
        call_turn(
            "c1",
            "subagent",
            r#"{"description":"delegate this","prompt":"delegate this"}"#,
        ),
        // The child tries to do the same thing to someone else.
        call_turn(
            "c2",
            "subagent",
            r#"{"description":"no you","prompt":"no you"}"#,
        ),
        text_turn("could not"),
        text_turn("fine"),
    ]);
    let _ = drive(&agent, &ctx, "go").await;

    // D3 checked where it bites rather than by reading a list: the child asked,
    // and the registry it was given had no such tool to give it.
    let sessions = kept.sessions.lock().unwrap();
    assert_eq!(sessions.len(), 1, "one child, and it spawned none");
    assert!(
        sessions[0].1.contains("no tool named"),
        "the child was refused its own `subagent`: {}",
        sessions[0].1
    );
}

// Work done before the cutoff is still work: answering beats an error (caller
// paid, got nothing) or `Cancelled` (would end the caller's whole turn).
#[tokio::test]
async fn a_child_cut_off_by_its_budget_answers_rather_than_fails() {
    let (_dir, agent, ctx, _seen, _kept) = rigged(
        vec![
            call_turn(
                "c1",
                "subagent",
                r#"{"description":"go round","prompt":"go round","timeout_ms":50}"#,
            ),
            call_turn("c2", "sleeper", "{}"),
            text_turn("it reported back"),
        ],
        false,
    );
    let (session, out) = drive(&agent, &ctx, "go").await;
    assert!(
        out.is_ok(),
        "the caller's turn survives a child that ran out: {out:?}"
    );
    let transcript = format!("{:?}", session.entries());
    assert!(transcript.contains("unfinished"), "{transcript}");
}

// A child the budget stopped is cut off the same whether it unwound in its
// grace or had to be dropped past it: the caller hears why, not a failure.
#[tokio::test(start_paused = true)]
async fn a_child_dropped_past_its_grace_still_says_why_it_was_cut() {
    let (_dir, agent, ctx, _seen, _kept) = rigged(
        vec![
            call_turn(
                "c1",
                "subagent",
                r#"{"description":"wedged","prompt":"wedged","timeout_ms":50}"#,
            ),
            call_turn("c2", "stubborn", "{}"),
            text_turn("it reported back"),
        ],
        false,
    );
    let (session, out) = drive(&agent, &ctx, "go").await;
    assert!(out.is_ok(), "{out:?}");
    let transcript = format!("{:?}", session.entries());
    assert!(
        transcript.contains("reached the total runtime budget"),
        "{transcript}"
    );
    assert!(!transcript.contains("after cancel"), "{transcript}");
}

#[test]
fn the_subagent_takes_the_task_and_optional_overrides() {
    let parent = Agent::new(
        Arc::new(Scripted {
            turns: vec![],
            next: AtomicUsize::new(0),
            saw: Arc::default(),
        }),
        spec(),
    );
    let schema = Subagent::new(
        &parent,
        parent.brief.clone(),
        Arc::new(Kept::default()),
        STANDING,
        Retry::default(),
    )
    .schema();
    // Required task fields stay separate from optional execution controls.
    let mut args: Vec<&str> = schema["properties"]
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    args.sort_unstable();
    assert_eq!(
        args,
        [
            "description",
            "model",
            "prompt",
            "skills",
            "timeout_ms",
            "tools",
            "verify"
        ]
    );
}

#[tokio::test]
async fn esc_reaches_through_the_child_and_ends_the_callers_turn() {
    let (_dir, agent, ctx, _seen, _kept) = rigged(
        vec![
            call_turn(
                "c1",
                "subagent",
                r#"{"description":"long one","prompt":"long one"}"#,
            ),
            call_turn("c2", "probe", "{}"),
            call_turn("c3", "sleeper", "{}"),
            text_turn("never gets here"),
        ],
        true,
    );
    let (_session, out) = drive(&agent, &ctx, "go").await;

    // The mapping that must not be wrong: only Esc may answer with `Cancelled`,
    // the one error never shown to the model — a mix-up hides Esc or masks a hang.
    assert!(
        matches!(out, Err(agent::AgentError::Cancelled)),
        "esc ends the whole turn, not just the child: {out:?}"
    );
}

#[tokio::test]
async fn the_child_gets_no_tool_the_parent_was_denied() {
    // The parent holds only `probe`, so `subagent` can't be a way around its
    // limits — a default-registry fallback would wrongly resolve `write` here.
    let dir = tempfile::tempdir().unwrap();
    let ws = Workspace::new(dir.path()).unwrap();
    let seen = Arc::new(Seen::default());
    let kept = Arc::new(Kept::default());
    let mut parent = Agent::new(
        Arc::new(Scripted {
            turns: vec![
                call_turn(
                    "c1",
                    "subagent",
                    r#"{"description":"try it","prompt":"try it"}"#,
                ),
                call_turn("c2", "write", "{}"),
                text_turn("could not"),
                text_turn("nor could I"),
            ],
            next: AtomicUsize::new(0),
            saw: Arc::default(),
        }),
        spec(),
    );
    std::sync::Arc::make_mut(&mut parent.brief).registry = Registry::new().with(Probe {
        seen: seen.clone(),
        trip: None,
    });
    let registry = parent.brief.registry.clone().with(Subagent::new(
        &parent,
        parent.brief.clone(),
        kept.clone(),
        STANDING,
        Retry::default(),
    ));
    std::sync::Arc::make_mut(&mut parent.brief).registry = registry;

    let _ = drive(&parent, &Ctx::new(ws), "go").await;

    let sessions = kept.sessions.lock().unwrap();
    assert!(
        sessions[0].1.contains("no tool named"),
        "the child inherited the parent's restriction: {}",
        sessions[0].1
    );
}

#[tokio::test]
async fn the_child_is_told_what_the_checkout_says() {
    let dir = tempfile::tempdir().unwrap();
    let ws = Workspace::new(dir.path()).unwrap();
    let kept = Arc::new(Kept::default());
    let saw: Arc<std::sync::Mutex<Vec<String>>> = Arc::default();
    let mut parent = Agent::new(
        Arc::new(Scripted {
            turns: vec![
                call_turn("c1", "subagent", r#"{"description":"go","prompt":"go"}"#),
                text_turn("done"),
                text_turn("the subagent is done"),
            ],
            next: AtomicUsize::new(0),
            saw: saw.clone(),
        }),
        spec(),
    );
    std::sync::Arc::make_mut(&mut parent.brief).system =
        format!("You are a coding agent.{STANDING}");
    let registry = parent.brief.registry.clone().with(Subagent::new(
        &parent,
        parent.brief.clone(),
        kept.clone(),
        STANDING,
        Retry::default(),
    ));
    std::sync::Arc::make_mut(&mut parent.brief).registry = registry;

    let _ = drive(&parent, &Ctx::new(ws), "go").await;

    let saw = saw.lock().unwrap();
    let child = saw
        .iter()
        .find(|s| s.contains("You are a subagent"))
        .expect("the child asked for a turn");
    assert!(
        child.contains("Standing marker.") && child.contains("never touch infra/"),
        "the child stands on the same checkout as its caller: {child}"
    );
    assert!(
        !child.contains("You are a coding agent"),
        "but not on its caller's prompt: {child}"
    );
    assert_eq!(child.matches(agent::EXECUTION).count(), 1);
    assert!(child.ends_with(STANDING));
}

#[tokio::test]
async fn custom_child_prompts_replace_the_default_execution_policy_even_when_empty() {
    for prompt in ["Only return the answer.", ""] {
        let dir = tempfile::tempdir().unwrap();
        let ws = Workspace::new(dir.path()).unwrap();
        let saw: Arc<std::sync::Mutex<Vec<String>>> = Arc::default();
        let mut parent = Agent::new(
            Arc::new(Scripted {
                turns: vec![
                    call_turn("c1", "subagent", r#"{"description":"go","prompt":"go"}"#),
                    text_turn("done"),
                    text_turn("the subagent is done"),
                ],
                next: AtomicUsize::new(0),
                saw: saw.clone(),
            }),
            spec(),
        );
        Arc::make_mut(&mut parent.brief).system = "Parent-only rules.".into();
        let child = Subagent::prompted(
            &parent,
            parent.brief.clone(),
            Arc::new(Kept::default()),
            prompt,
            STANDING,
            Retry::default(),
        );
        Arc::make_mut(&mut parent.brief).registry = parent.brief.registry.clone().with(child);
        let _ = drive(&parent, &Ctx::new(ws), "go").await;
        assert_eq!(saw.lock().unwrap()[1], format!("{prompt}{STANDING}"));
    }
}

// The child's account of its own work is the one part nothing else checks
// and can't be re-asked; what the tree recorded comes back beside it regardless.
#[tokio::test]
async fn what_the_child_wrote_comes_back_beside_what_it_says() {
    let (_dir, agent, ctx, _seen, _kept) = harness(vec![
        // The parent writes first, in the tree the child is about to share.
        call_turn(
            "p0",
            "write",
            r#"{"path":"parent.rs","content":"pub fn p() {}\n"}"#,
        ),
        call_turn(
            "c1",
            "subagent",
            r#"{"description":"add one","prompt":"add one"}"#,
        ),
        call_turn(
            "c2",
            "write",
            r#"{"path":"child.rs","content":"pub fn c() {}\n"}"#,
        ),
        text_turn("I rewrote the whole crate"),
        text_turn("it says it rewrote the crate"),
    ]);
    let (session, _out) = drive(&agent, &ctx, "go").await;
    let transcript = format!("{:?}", session.entries());

    // Read out of the result rather than searched for across the transcript,
    // which holds the caller's own write as well and would match it.
    let (_, after) = transcript
        .split_once("[wrote ")
        .expect("a ledger: {transcript}");
    let ledger = after.split_once(']').expect("a closed ledger").0;
    // The two runs share a tree but not a record — a shared one would hand
    // the caller its own edit back as the child's, reading as false corroboration.
    assert_eq!(
        ledger, "1 file: child.rs",
        "the child's writes, and only those: {transcript}"
    );
}

#[tokio::test]
async fn a_child_that_ran_out_of_time_is_still_checked() {
    let (_dir, parent, ctx, _seen, kept) = rigged(
        vec![call_turn("c1", "sleeper", "{}"), text_turn("never")],
        false,
    );
    let subagent = Subagent::new(
        &parent,
        parent.brief.clone(),
        kept,
        STANDING,
        Retry::default(),
    );
    let out = subagent
        .execute(
            json!({ "description": "go", "prompt": "go", "timeout_ms": 50, "verify": "true" }),
            &ctx,
        )
        .await
        .expect("the caller's turn survives")
        .flatten();

    assert!(out.contains("unfinished"), "{out}");
    // The child's token is already tripped by the budget; checking against
    // it would cancel the check exactly when a check is most wanted — the timeout.
    assert!(out.contains("[verify `true`: exit 0]"), "{out}");
}

// Two calls in one turn: a turn whose blocks are indexed 0 and 1. The
// accumulator folds by index, so the two must stay two all the way down.
fn two_call_turn(a: (&str, &str), b: (&str, &str)) -> Vec<StreamEvent> {
    let one = |i: usize, (id, args): (&str, &str)| {
        vec![
            StreamEvent::BlockStart {
                index: i,
                kind: BlockKind::ToolCall {
                    id: Some(id.into()),
                    name: "subagent".into(),
                },
            },
            StreamEvent::ToolArgsDelta {
                index: i,
                delta: args.into(),
            },
        ]
    };
    let mut events = one(0, a);
    events.extend(one(1, b));
    events.push(StreamEvent::Done {
        stop: StopReason::ToolUse,
        usage: Usage {
            input: 500,
            output: 3,
            ..Default::default()
        },
    });
    events
}

// A turn naming two subagents runs two children — everything above is
// written per call, so a fold keeping only the first block would look right.
#[tokio::test]
async fn two_calls_in_one_turn_both_reach_the_child() {
    let (_dir, agent, ctx, _seen, kept) = harness(vec![
        two_call_turn(
            ("c1", r#"{"description":"first","prompt":"first"}"#),
            ("c2", r#"{"description":"second","prompt":"second"}"#),
        ),
        text_turn("one"),
        text_turn("two"),
        text_turn("three"),
        text_turn("four"),
    ]);
    let _ = drive(&agent, &ctx, "go").await;
    let sessions = kept.sessions.lock().unwrap();
    assert_eq!(sessions.len(), 2, "both calls ran a child");
}

#[tokio::test]
async fn a_subagent_has_no_independent_background_mode() {
    let (_dir, agent, ctx, _seen, _kept) = harness(vec![text_turn("unused")]);
    let child = Subagent::new(
        &agent,
        agent.brief.clone(),
        Arc::new(Kept::default()),
        STANDING,
        Retry::default(),
    );
    assert!(child.schema()["properties"].get("background").is_none());
    let error = child
        .execute(
            serde_json::json!({
                "description": "count", "prompt": "count the files", "background": true
            }),
            &ctx,
        )
        .await
        .unwrap_err();
    assert!(error.to_string().contains("background"));
}

#[tokio::test]
async fn a_resumed_parent_keeps_child_sessions_distinct_across_processes() {
    const PROBE: &str = "PI_SUBAGENT_ID_PROBE";
    if let Some(output) = std::env::var_os(PROBE) {
        let (_dir, parent, ctx, _seen, kept) = harness(vec![text_turn("child answer")]);
        let spills = ctx.spill_root().to_path_buf();
        let ctx = ctx.with_session("resumed-parent", spills);
        parent
            .brief
            .registry
            .get(Subagent::NAME)
            .unwrap()
            .execute(
                json!({"description":"inspect code","prompt":"inspect code","background":false}),
                &ctx,
            )
            .await
            .unwrap();
        std::fs::write(output, &kept.sessions.lock().unwrap()[0].0).unwrap();
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let mut ids = Vec::new();
    for name in ["first", "resumed"] {
        let path = dir.path().join(name);
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "a_resumed_parent_keeps_child_sessions_distinct_across_processes",
                "--nocapture",
            ])
            .env(PROBE, &path)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        ids.push(std::fs::read_to_string(path).unwrap());
    }
    assert_ne!(
        ids[0], ids[1],
        "resuming the parent must not reuse a child's conversation"
    );
}

#[tokio::test]
async fn agent_preset_applies_model_fallback_tier_cap_and_prompt() {
    let (_dir, agent, ctx, seen, kept) = harness(vec![text_turn("unused parent")]);
    let unfenced_ws = ctx.workspace.clone().unfenced();
    let unfenced_ctx = Ctx::new(unfenced_ws);
    let seen_alt = Arc::new(std::sync::Mutex::new(Vec::new()));
    let alt_transport = Arc::new(Scripted {
        turns: vec![
            call_turn("1", "sleeper", "{}"),
            call_turn("2", "probe", "{}"),
            text_turn("reviewed with alt"),
        ],
        next: AtomicUsize::new(0),
        saw: seen_alt.clone(),
    });
    let shelf = Arc::new(
        skills::Shelf::new(Vec::<std::path::PathBuf>::new())
            .with_builtin(
                skills::Skill::builtin(
                    "---\nname: preset-skill\ndescription: p\n---\nPreset skill body",
                )
                .unwrap(),
            )
            .with_builtin(
                skills::Skill::builtin(
                    "---\nname: caller-skill\ndescription: c\n---\nCaller skill body",
                )
                .unwrap(),
            ),
    );
    let subagent = Subagent::new(
        &agent,
        agent.brief.clone(),
        kept.clone(),
        STANDING,
        Retry::default(),
    )
    .with_skills(shelf)
    .with_models(Arc::new(move |name| match name {
        "alt-model" => Ok(subagent::ModelConnection {
            transport: alt_transport.clone(),
            spec: ModelSpec {
                model: "alt-model".into(),
                ..spec()
            },
            notes: Vec::new(),
        }),
        other => Err(ToolError::Invalid(format!("unknown model `{other}`"))),
    }))
    .with_agents(vec![subagent::Preset {
        name: "reviewer".into(),
        description: "Read-only code reviewer".into(),
        models: vec!["missing-model".into(), "alt-model".into()],
        effort: Some(llm::request::Effort::High),
        tier: Some(Tier::Write),
        tools: Some(vec!["probe".into()]),
        skills: vec!["preset-skill".into()],
        workspace: Default::default(),
        prompt: "You are an independent reviewer.".into(),
    }]);

    assert_eq!(
        subagent.schema()["properties"]["agent"]["enum"],
        json!(["reviewer"])
    );
    assert!(subagent.description().contains("reviewer"));

    // Preset tier `Write` + allowlist rejects tools outside `preset.tools` and
    // re-fences an unfenced parent workspace.
    let err = subagent
        .execute(
            json!({
                "agent": "reviewer",
                "description": "review",
                "prompt": "check diff",
                "tools": ["missing-tool"]
            }),
            &unfenced_ctx,
        )
        .await
        .unwrap_err();
    assert!(err.to_string().contains("missing-tool"), "{err}");

    let out = subagent
        .execute(
            json!({
                "agent": "reviewer",
                "description": "review diff",
                "prompt": "check the diff",
                "skills": ["caller-skill"]
            }),
            &unfenced_ctx,
        )
        .await
        .unwrap()
        .flatten();
    assert!(out.contains("reviewed with alt"), "{out}");
    assert_eq!(*seen.fenced.lock().unwrap(), Some(true));
    let saw_alt = seen_alt.lock().unwrap();
    assert_eq!(saw_alt.len(), 3);
    assert!(
        saw_alt[0].starts_with("You are an independent reviewer."),
        "{}",
        saw_alt[0]
    );
    assert!(saw_alt[0].contains("Standing marker."), "{}", saw_alt[0]);
    let sessions = kept.sessions.lock().unwrap();
    assert_eq!(sessions.len(), 1);
    assert!(
        sessions[0].1.contains("Preset skill body"),
        "{}",
        sessions[0].1
    );
    assert!(
        sessions[0].1.contains("Caller skill body"),
        "{}",
        sessions[0].1
    );
    assert!(sessions[0].1.contains("sleeper"), "{}", sessions[0].1);
}
