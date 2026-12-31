use super::controls::POLL;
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
