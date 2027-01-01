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
            (resolved.brief.registry.get(name)).is_none_or(|t| t.description() == "my own tool"),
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
    let reply = session.push_assistant(vec![AssistantContent::Text(Text { text: "ok".into() })]);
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
        matches!(step, Step::Rewound(Rewound::Kept, ref notes) if notes.is_empty()),
        "{step:?}"
    );
    assert_eq!(on_disk(&core), 2);

    match rewind(&mut core, format!(" {} ", first.0)) {
        Step::Rewound(Rewound::Unsent(text), notes) if notes.is_empty() => {
            assert_eq!(text, "first");
        }
        step => panic!("what was said comes back: {step:?}"),
    }
    assert_eq!(on_disk(&core), 0);

    let step = rewind(&mut core, first.0.to_string());
    assert!(
        matches!(step, Step::Rewound(Rewound::Nothing, ref notes) if notes.is_empty()),
        "{step:?}"
    );
    let step = rewind(&mut core, "last".into());
    assert!(matches!(step, Step::Notice(_)), "{step:?}");
}

#[test]
fn rewind_requires_the_previewed_contents_and_redo_can_retry_a_failed_save() {
    use super::RewindMode;
    use crate::input::Rewound;
    use pi_store::session::checkpoints::RestorePolicy;
    use tool::Recorder;
    let dir = tempfile::tempdir().unwrap();
    let mut core = a_repl(dir.path(), std::sync::Arc::new(Recording::default()), "m");
    let entry = core
        .session_mut()
        .state
        .transcript
        .home_mut()
        .unwrap()
        .prompt("create file");
    let path = dir.path().join("out");
    let cp = core.checkpoints();
    let record = cp.bind(entry.0);
    record
        .before_write(&path, tool::BeforeWrite::Absent { created_dirs: &[] })
        .unwrap();
    std::fs::write(&path, "external edit").unwrap();
    let preview = core.rewind_preview(entry).unwrap().unwrap();
    std::fs::write(&path, "later edit").unwrap();
    let (outcome, _, saved) = core.rewind_confirmed(preview, RewindMode::OverwriteConflicts);
    saved.unwrap();
    assert!(matches!(outcome, Rewound::Nothing));
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "later edit");

    let preview = core.rewind_preview(entry).unwrap().unwrap();
    core.rewind_confirmed(preview, RewindMode::OverwriteConflicts)
        .2
        .unwrap();
    assert!(!path.exists());
    let log = core
        .store
        .path_of(core.session().root(), core.session().id())
        .path;
    let backup = dir.path().join("saved");
    std::fs::rename(&log, &backup).unwrap();
    std::fs::create_dir(&log).unwrap();
    assert!(core.rewind_redo(RestorePolicy::SafeOnly).2.is_err());
    assert!(core.has_redo());
    std::fs::remove_dir(&log).unwrap();
    std::fs::rename(backup, log).unwrap();
    core.rewind_redo(RestorePolicy::SafeOnly).2.unwrap();
    assert!(!core.has_redo());
    assert_eq!(core.session().session().unwrap().entries().len(), 1);
    assert_eq!(std::fs::read_to_string(path).unwrap(), "later edit");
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
