use crate::render::Paint;
use crate::tui::View;
use crate::tui::mouse::Target;
use crate::tui::row::{Call, Row};
use crate::tui::screen::plain;
use crate::tui::scrollback::{Folds, scrollback_from};
use pi_store::icons;

use super::harness::*;

#[test]
fn automatic_skills_share_one_row_live_and_on_rebuild() {
    use agent::session::{Context, Session as Chat};

    let mut chat = Chat::new();
    for name in ["rust-best-practices", "rust-port", "rust-review"] {
        chat.push_context(Context {
            source: skills::source(name),
            text: "instructions for the model".into(),
        });
    }

    let mut ui = test_ui(80, 24);
    let (_dir, mut session) = a_running_session();
    let mut view = View::default();
    let (first, rest) = chat.entries().split_at(1);
    ui.on_event(
        &mut session,
        &mut view,
        agent::Event::Committed {
            entries: first.to_vec(),
        },
    );
    let paint = Paint::new(false);
    let width = 28;
    assert_eq!(view.surface.scrollback[0].line_height(0, &paint, width), 1);
    let event = agent::Event::Committed {
        entries: rest.to_vec(),
    };
    ui.on_event(&mut session, &mut view, event.clone());
    ui.on_event(&mut session, &mut view, event);

    let rebuilt = scrollback_from(
        &chat,
        &paint,
        &mut Folds::default(),
        std::path::Path::new("/w/pi"),
    );
    for rows in [&view.surface.scrollback[..], &rebuilt[..]] {
        assert_eq!(rows.len(), 1);
        assert!(rows[0].line_height(0, &paint, width) > 1);
        let (body, mark) = rows[0].line(0, &paint, 80);
        assert_eq!(
            plain(&mark.expect("skill marker")),
            format!("{} ", icons::DONE_MARK)
        );
        assert_eq!(
            plain(&body),
            "skills rust-best-practices, rust-port, rust-review"
        );
    }
}

// Both `streaming_row` and `stream_fold` draw block ids from one counter;
// sharing a number would make the two blocks indistinguishable to lookup.
#[test]
fn rebuilt_reasoning_blocks_get_ids_of_their_own() {
    use agent::session::Session;
    use llm::message::{AssistantContent, Reasoning, ReasoningContent};

    let mut s = Session::new();
    s.prompt("go");
    for n in 0..3 {
        s.push_assistant(vec![AssistantContent::Reasoning(Reasoning {
            id: None,
            content: vec![ReasoningContent::Text {
                text: format!("thought {n}"),
                signature: None,
            }],
            by: None,
        })]);
    }

    let mut folds = Folds::default();
    let rows = scrollback_from(
        &s,
        &Paint::new(false),
        &mut folds,
        std::path::Path::new("/w/pi"),
    );
    // Nothing between them, so the three are one group.
    let groups: Vec<&Row> = rows.iter().filter(|r| r.is_steps()).collect();
    assert_eq!(groups.len(), 1, "{} rows", rows.len());
    // And the counter moved past them, so a block streamed after the rebuild
    // cannot land on one of these.
    let next = folds.take_id();
    let ids: Vec<u64> = (0..next).filter(|&id| groups[0].holds_block(id)).collect();
    assert_eq!(ids.len(), 3, "two blocks share a number: {ids:?}");
}

#[test]
fn rebuilt_empty_reasoning_blocks_are_ignored() {
    use agent::session::Session;
    use llm::message::{AssistantContent, Reasoning, ReasoningContent};

    let mut s = Session::new();
    s.prompt("go");
    s.push_assistant(vec![AssistantContent::Reasoning(Reasoning {
        id: None,
        content: vec![ReasoningContent::Text {
            text: "".into(),
            signature: None,
        }],
        by: None,
    })]);

    let mut folds = Folds::default();
    let rows = scrollback_from(
        &s,
        &Paint::new(false),
        &mut folds,
        std::path::Path::new("/w/pi"),
    );
    assert!(!rows.iter().any(Row::is_steps));
}

// Esc unsends the prompt that opened the run. Once a prompt typed mid-run
// joins it, one unsend would hand back that prompt and leave the first sent
// with nothing to answer it, so the chance is spent.
#[test]
fn a_prompt_joining_the_run_spends_the_unsend() {
    use agent::session::{Entry, EntryId};

    let mut ui = test_ui(80, 24);
    let (_dir, mut session) = a_running_session();
    let mut view = View::default();
    let committed = |view: &View| {
        matches!(
            view.state.work.as_ref().map(|w| &w.doing),
            Some(crate::tui::view::Doing::Turn { committed: true })
        )
    };
    let commit = |entries| agent::Event::Committed { entries };

    view.state.work = a_turn(false);
    // A note filed mid-run is not the user asking again.
    ui.on_event(
        &mut session,
        &mut view,
        commit(vec![Entry::Note {
            id: EntryId(1),
            at: 0,
            note: "a note".into(),
        }]),
    );
    assert!(!committed(&view), "a note leaves the prompt unsendable");

    ui.on_event(
        &mut session,
        &mut view,
        commit(vec![Entry::Ask {
            id: EntryId(2),
            at: 0,
            ask: agent::session::Prompt {
                text: "and now this".into(),
                images: Vec::new(),
                shown: None,
                relayed: None,
                context: Vec::new(),
            },
        }]),
    );
    assert!(committed(&view));
}

// The pending live line and the committed entry must carry the same body:
// adoption's equality check compares rows born from one source.
#[test]
fn an_errored_tool_adopts_its_full_body() {
    let mut ui = test_ui(80, 24);
    let (_dir, mut session) = a_running_session();
    let mut view = View::default();
    let body = "edit refused:\nline one\nline two";

    ui.on_event(
        &mut session,
        &mut view,
        agent::Event::ToolQueued {
            id: "c1".into(),
            name: "edit".into(),
            args: serde_json::json!({}),
        },
    );
    ui.on_event(
        &mut session,
        &mut view,
        agent::Event::ToolEnd {
            id: "c1".into(),
            name: "edit".into(),
            outcome: agent::Outcome::Failed,
            screen: body.into(),
            took: std::time::Duration::ZERO,
        },
    );
    // What the loop files for the call: the error, and the screen it showed.
    ui.on_event(
        &mut session,
        &mut view,
        agent::Event::Committed {
            entries: vec![failed_entry(7, "c1", "edit", body)],
        },
    );

    // The pending spinner retired, the ✗ row filed once.
    assert!(view.state.tools.is_empty());
    let after = view.surface.scrollback.len();
    assert_eq!(after, 1, "one adopted row, got {after}");
}

// A wrapped pending row is tagged on every screen row it takes: the count
// is fitted rows, not lines. A long command at 40 columns folds in two.
#[test]
fn a_wrapped_pending_batch_tags_every_row_it_takes() {
    let mut ui = test_ui(40, 24);
    let (_dir, mut session) = a_running_session();
    let mut view = View::default();

    ui.on_event(
        &mut session,
        &mut view,
        agent::Event::ToolQueued {
            id: "c-long".into(),
            name: "bash".into(),
            args: serde_json::json!({"command":
                "cargo build --release --features wasi-x"}),
        },
    );
    ui.on_event(
        &mut session,
        &mut view,
        agent::Event::ToolQueued {
            id: "c-read".into(),
            name: "read".into(),
            args: serde_json::json!({}),
        },
    );
    ui.flush(&session, &mut view);

    // Collapsed, the batch is one row; open it so every call holds a
    // row, then the long one wraps.
    ui.key(
        &session,
        &mut view,
        mouse_event(
            crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left),
            0,
        ),
        false,
    );
    ui.flush(&session, &mut view);

    let tagged = live_pending_rows(&ui);
    assert_eq!(
        tagged, 3,
        "both rows of the wrapped one, and the row after it: {tagged}"
    );

    // The tail of the wrapped batch answers; the rows after it do not.
    ui.key(
        &session,
        &mut view,
        mouse_event(
            crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left),
            2,
        ),
        false,
    );
    assert!(!ui.live_tools_shown, "the wrapped batch's tail answers");
    ui.flush(&session, &mut view);
    ui.key(
        &session,
        &mut view,
        mouse_event(
            crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left),
            0,
        ),
        false,
    );
    assert!(ui.live_tools_shown);
}

// The same hand-over as a call starting under a row already there — why
// the row is read per frame rather than settled when the call starts.
#[test]
fn a_batch_in_flight_hands_its_remainder_to_the_row_that_opens() {
    let mut ui = test_ui(80, 24);
    let (_dir, mut session) = a_running_session();
    let mut view = View::default();
    read_queued(&mut ui, &mut session, &mut view, "a", "a.rs");
    read_queued(&mut ui, &mut session, &mut view, "b", "b.rs");
    ui.flush(&session, &mut view);

    // No row yet, so the batch is a line of its own: collapsed, the
    // newest with a count for the rest.
    assert_eq!(live_pending_rows(&ui), 1, "one line for two calls");
    assert!(drawn_rows(&view).is_empty(), "nothing has landed yet");

    // The first lands. Its row opens where the batch was drawn, and takes
    // the call still out with it. Each call keeps its own line.
    read_landed(&mut ui, &mut session, &mut view, 7, "a", "a.rs");
    ui.flush(&session, &mut view);
    assert_eq!(
        live_pending_rows(&ui),
        0,
        "the row took it rather than leaving a line under it"
    );
    let rows = drawn_rows(&view);
    assert_eq!(rows.len(), 2, "each call has its own line: {rows:?}");
    assert!(rows[0].ends_with("read a.rs"), "{rows:?}");
    assert!(rows[1].ends_with("read b.rs"), "{rows:?}");
}

// An edit's result is a row of its own, so its line sits where that row
// will land, not in the summary row a plain call leaves behind.
#[test]
fn a_modifying_call_keeps_its_line() {
    let mut ui = test_ui(80, 24);
    let (_dir, mut session) = a_running_session();
    let mut view = View::default();
    read_queued(&mut ui, &mut session, &mut view, "a", "a.rs");
    read_landed(&mut ui, &mut session, &mut view, 7, "a", "a.rs");
    ui.on_event(
        &mut session,
        &mut view,
        agent::Event::ToolQueued {
            id: "e".into(),
            name: "edit".into(),
            args: serde_json::json!({"path": "b.rs"}),
        },
    );
    ui.flush(&session, &mut view);

    assert_eq!(live_pending_rows(&ui), 1, "the edit holds a row of its own");
    let (live, _, _) = ui.live(&view, true, std::time::Instant::now());
    assert!(
        plain(&live[0]).contains("edit b.rs"),
        "and that row is the edit's: {:?}",
        plain(&live[0])
    );
    assert_eq!(
        drawn_rows(&view),
        vec![format!("{} read a.rs", icons::DONE_MARK)]
    );
}

// A click on a running call's line opens what it has printed: the last
// lines, with a count for the rest. Its end closes the view.
#[test]
fn a_click_opens_what_a_running_call_printed() {
    let mut ui = test_ui(80, 24);
    let (_dir, mut session) = a_running_session();
    let mut view = View::default();
    ui.on_event(
        &mut session,
        &mut view,
        agent::Event::ToolQueued {
            id: "c".into(),
            name: "bash".into(),
            args: serde_json::json!({"command": "seq 1 40"}),
        },
    );
    ui.on_event(
        &mut session,
        &mut view,
        agent::Event::ToolStart {
            id: "c".into(),
            at: std::time::Instant::now(),
        },
    );
    let printed: String = (1..=40).map(|n| format!("{n}\n")).collect();
    ui.on_event(
        &mut session,
        &mut view,
        agent::Event::ToolPrinted {
            id: "c".into(),
            text: printed,
        },
    );
    ui.flush(&session, &mut view);
    let (closed, _, _) = ui.live(&view, false, std::time::Instant::now());
    assert_eq!(closed.len(), 1, "one line while closed");

    ui.key(
        &session,
        &mut view,
        mouse_event(
            crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left),
            0,
        ),
        false,
    );
    ui.flush(&session, &mut view);
    let (open, _, _) = ui.live(&view, false, std::time::Instant::now());
    assert!(open.len() > 1, "the printed lines open under it");
    assert!(
        open.iter().any(|l| plain(l).contains("more")),
        "a count for what is left out: {open:?}"
    );
    assert!(
        open.iter().any(|l| plain(l).contains("40")),
        "its newest line: {open:?}"
    );

    ui.on_event(
        &mut session,
        &mut view,
        agent::Event::ToolEnd {
            id: "c".into(),
            name: "bash".into(),
            outcome: agent::Outcome::Done,
            screen: String::new(),
            took: std::time::Duration::ZERO,
        },
    );
    ui.flush(&session, &mut view);
    assert!(
        !view.state.tools.iter().any(|t| t.open),
        "its end closes the view"
    );
}

// A prompt above the live block leaves a gap row; the first clickable row
// must still name the first call, and a second click closes what the first
// opened.
#[test]
fn a_click_after_a_prompt_opens_and_closes_its_own_call() {
    let mut ui = test_ui(80, 24);
    let (_dir, mut session) = a_running_session();
    let mut view = View::default();
    for row in Row::prompt("go", 1, &Paint::new(false)) {
        view.surface.scrollback.push(row);
    }
    for (id, command) in [("c1", "seq 1 3"), ("c2", "seq 4 6")] {
        ui.on_event(
            &mut session,
            &mut view,
            agent::Event::ToolQueued {
                id: id.into(),
                name: "bash".into(),
                args: serde_json::json!({"command": command}),
            },
        );
        ui.on_event(
            &mut session,
            &mut view,
            agent::Event::ToolStart {
                id: id.into(),
                at: std::time::Instant::now(),
            },
        );
        ui.on_event(
            &mut session,
            &mut view,
            agent::Event::ToolPrinted {
                id: id.into(),
                text: command.into(),
            },
        );
    }
    ui.flush(&session, &mut view);
    let at = ui
        .row_targets
        .iter()
        .position(|t| matches!(t, Target::PendingTool(_)))
        .expect("a call line");
    let row = ui.regions.history.y + at as u16;
    ui.on_mouse_click(&mut view, 0, row);
    assert!(view.state.tools.iter().find(|t| t.id == "c2").unwrap().open);
    ui.on_mouse_click(&mut view, 0, row);
    assert!(!view.state.tools.iter().find(|t| t.id == "c2").unwrap().open);
}

#[test]
fn right_click_opens_the_resolved_file_on_the_visible_heading() {
    use agent::session::{Drawn, Session as Chat, archive::Record};
    use crossterm::event::{MouseButton, MouseEventKind};

    let mut ui = test_ui(80, 24);
    let (_dir, mut session) = a_running_session();
    let mut view = View::default();
    let path = session.root().join("notes.md");
    read_queued(
        &mut ui,
        &mut session,
        &mut view,
        "c1",
        "missing/../notes.md",
    );
    ui.on_event(
        &mut session,
        &mut view,
        agent::Event::ToolStart {
            id: "c1".into(),
            at: std::time::Instant::now(),
        },
    );
    ui.on_event(
        &mut session,
        &mut view,
        agent::Event::ToolFile {
            id: "c1".into(),
            path: path.clone(),
        },
    );
    ui.flush(&session, &mut view);
    let row = ui.regions.history.y
        + ui.row_targets
            .iter()
            .position(|t| matches!(t, Target::PendingTool(_)))
            .unwrap() as u16;
    let click = mouse_event(MouseEventKind::Down(MouseButton::Right), row);
    assert!(matches!(
        ui.key(&session, &mut view, click, true),
        crate::tui::Asked::Own(crate::tui::Deed::OpenFile(file)) if file == path
    ));
    assert_eq!(ui.file_at(&view, ui.regions.history.right() - 1, row), None);

    let mut chat = Chat::new();
    chat.push_drawn(vec![(
        llm::message::ToolResult::text("c1", "read", "read notes.md"),
        Drawn {
            file: Some(path.as_path().into()),
            ..Default::default()
        },
    )]);
    let entry = &chat.entries()[0];
    let record = serde_json::to_value(Record::from_entry(entry)).unwrap();
    let restored = serde_json::from_value::<Record>(record)
        .unwrap()
        .into_entry()
        .unwrap();
    assert_eq!(&restored, entry);
    let chat = Chat::from_parts(vec![restored], 2, None);
    let mut view = View::default();
    ui.rebuild(&mut view, &chat, &session.root().join("new-workspace"));
    ui.flush(&session, &mut view);
    let row = ui.regions.history.y
        + ui.row_targets
            .iter()
            .position(|t| matches!(t, Target::Scrollback(_, 0)))
            .unwrap() as u16;
    assert_eq!(ui.file_at(&view, 5, row), Some(path.as_path()));
    ui.open_page(vec![ratatui::text::Line::from("details").into()]);
    assert_eq!(ui.file_at(&view, 5, row), None);
}

// A failing call is never the row's: the row would name it, count it and
// wear its ✗, then drop all three once its own row landed under it.
#[test]
fn a_failing_call_never_joins_the_row() {
    let mut ui = test_ui(80, 24);
    let (_dir, mut session) = a_running_session();
    let mut view = View::default();
    read_queued(&mut ui, &mut session, &mut view, "a", "a.rs");
    read_landed(&mut ui, &mut session, &mut view, 7, "a", "a.rs");
    read_queued(&mut ui, &mut session, &mut view, "b", "b.rs");
    ui.flush(&session, &mut view);
    // Out and held: the row draws it.
    assert_eq!(live_pending_rows(&ui), 0);

    ui.on_event(
        &mut session,
        &mut view,
        agent::Event::ToolEnd {
            id: "b".into(),
            name: "read".into(),
            outcome: agent::Outcome::Failed,
            screen: "Error: no such file".into(),
            took: std::time::Duration::ZERO,
        },
    );
    ui.flush(&session, &mut view);

    // The row is back to what it keeps, and the ✗ holds the line its own
    // row will take.
    assert_eq!(live_pending_rows(&ui), 1, "the ✗ keeps a line here");
    let (live, _, _) = ui.live(&view, true, std::time::Instant::now());
    assert_eq!(
        plain(&live[0]),
        format!("{} read b.rs", icons::FAIL_MARK),
        "its mark leads, with no frame left animating a call that is over"
    );
    assert_eq!(
        drawn_rows(&view),
        vec![format!("{} read a.rs", icons::DONE_MARK)],
        "and the row never counted it"
    );

    // Filing it leaves the row where it was and puts the ✗ where its line
    // was: nothing moved.
    ui.on_event(
        &mut session,
        &mut view,
        agent::Event::Committed {
            entries: vec![failed_entry(8, "b", "read", "Error: no such file")],
        },
    );
    ui.flush(&session, &mut view);
    let rows = drawn_rows(&view);
    assert_eq!(rows.len(), 2, "the row and the ✗ under it: {rows:?}");
    assert_eq!(rows[0], format!("{} read a.rs", icons::DONE_MARK));
    assert!(
        rows[1].contains(&format!("{} read Error: no such file", icons::FAIL_MARK)),
        "got: {}",
        rows[1]
    );
}

// Where a call ran is the call's, not its result's: a failure filed live
// keeps it, as the rebuild does.
#[test]
fn a_failing_call_keeps_where_it_ran() {
    // The rows are read at the screen's width, so the drift check paints the
    // row at the width it is read back at.
    let mut ui = test_ui(80, 24);
    let (_dir, mut session) = a_running_session();
    let mut view = View::default();
    ui.on_event(
        &mut session,
        &mut view,
        agent::Event::ToolQueued {
            id: "b".into(),
            name: "bash".into(),
            args: serde_json::json!({"command": "ls", "cwd": "sub"}),
        },
    );
    ui.on_event(
        &mut session,
        &mut view,
        agent::Event::ToolEnd {
            id: "b".into(),
            name: "bash".into(),
            outcome: agent::Outcome::Failed,
            screen: "no such dir".into(),
            took: std::time::Duration::ZERO,
        },
    );
    ui.on_event(
        &mut session,
        &mut view,
        agent::Event::Committed {
            entries: vec![failed_entry(8, "b", "bash", "no such dir")],
        },
    );
    ui.flush(&session, &mut view);
    let rows = drawn_rows(&view);
    assert!(
        rows.iter()
            .any(|r| r.ends_with(&format!("no such dir{}in sub", icons::PART_SEP))),
        "got: {rows:?}"
    );
}

// The time the live line says must be the one the stored entry gives back,
// or reopening the session redraws the call differently.
#[test]
fn a_call_keeps_how_long_it_ran() {
    let mut ui = test_ui(80, 24);
    let (_dir, mut session) = a_running_session();
    let mut view = View::default();
    ui.on_event(
        &mut session,
        &mut view,
        agent::Event::ToolQueued {
            id: "b".into(),
            name: "bash".into(),
            args: serde_json::json!({"command": "ls", "cwd": "sub"}),
        },
    );
    ui.on_event(
        &mut session,
        &mut view,
        agent::Event::ToolEnd {
            id: "b".into(),
            name: "bash".into(),
            outcome: agent::Outcome::Failed,
            screen: "no such dir".into(),
            took: std::time::Duration::from_millis(5_400),
        },
    );
    let mut entry = failed_entry(8, "b", "bash", "no such dir");
    if let agent::session::Entry::Tool { took, .. } = &mut entry {
        *took = Some(std::time::Duration::from_millis(5_400));
    }
    ui.on_event(
        &mut session,
        &mut view,
        agent::Event::Committed {
            entries: vec![entry],
        },
    );
    ui.flush(&session, &mut view);
    let rows = drawn_rows(&view);
    let sep = icons::PART_SEP;
    assert!(
        rows.iter()
            .any(|r| r.ends_with(&format!("no such dir{sep}in sub{sep}5s"))),
        "got: {rows:?}"
    );
}

#[test]
fn a_stopped_tool_call_is_silenced_in_tui() {
    let mut chat = agent::session::Session::new();
    chat.prompt("run check");
    chat.push_assistant(vec![llm::message::AssistantContent::ToolCall(
        llm::message::ToolCall {
            id: "c1".into(),
            name: "bash".into(),
            args: serde_json::json!({ "command": "cargo check" }),
        },
    )]);
    chat.close_open(agent::session::STOPPED_CALL);
    chat.send_prompt("do something else", None::<String>);

    // The rebuild draws nothing of it: the call it would leave is none.
    let stopped_entry = &chat.entries()[2];
    assert!(matches!(stopped_entry, agent::session::Entry::Tool { .. }));
    assert!(
        crate::tui::scrollback::call_of(&mut Folds::default(), stopped_entry).is_none(),
        "an interrupted call leaves no row"
    );
    // One that landed leaves one, on the same path.
    let landed = tool_entry(3, "c2", "bash", "done");
    assert!(crate::tui::scrollback::call_of(&mut Folds::default(), &landed).is_some());
}

// The live rows the frame tagged as the calls in flight: what the surface
// drew for them, as the click sees it.
fn live_pending_rows(ui: &crate::tui::Ui) -> usize {
    ui.row_targets
        .iter()
        .filter(|t| matches!(t, Target::PendingTool(_)))
        .count()
}

// A read taken into its batch; `read_landed` ends it. Between them they
// decide what the screen draws.
fn read_queued(
    ui: &mut crate::tui::Ui,
    session: &mut pi_core::core::session::Session,
    view: &mut View,
    call: &str,
    path: &str,
) {
    ui.on_event(
        session,
        view,
        agent::Event::ToolQueued {
            id: call.into(),
            name: "read".into(),
            args: serde_json::json!({"path": path}),
        },
    );
}

fn read_landed(
    ui: &mut crate::tui::Ui,
    session: &mut pi_core::core::session::Session,
    view: &mut View,
    id: u64,
    call: &str,
    path: &str,
) {
    ui.on_event(
        session,
        view,
        agent::Event::ToolEnd {
            id: call.into(),
            name: "read".into(),
            outcome: agent::Outcome::Done,
            screen: path.into(),
            took: std::time::Duration::ZERO,
        },
    );
    ui.on_event(
        session,
        view,
        agent::Event::Committed {
            entries: vec![tool_entry(id, call, "read", path)],
        },
    );
}

fn tool_entry(id: u64, call: &str, name: &str, screen: &str) -> agent::session::Entry {
    use agent::session::{Entry, EntryId};
    Entry::Tool {
        id: EntryId(id),
        at: 0,
        result: llm::message::ToolResult::text(call, name, format!("the body of {call}")),
        screen: Some(screen.into()),
        warned: false,
        took: None,
        file: None,
    }
}

fn failed_entry(id: u64, call: &str, name: &str, body: &str) -> agent::session::Entry {
    use agent::session::{Entry, EntryId};
    Entry::Tool {
        id: EntryId(id),
        at: 0,
        result: llm::message::ToolResult::error(call, name, body),
        screen: Some(body.into()),
        warned: false,
        took: None,
        file: None,
    }
}

// A mouse event on the given screen row, at a column over any row's text.
fn mouse_event(kind: crossterm::event::MouseEventKind, row: u16) -> crossterm::event::Event {
    crossterm::event::Event::Mouse(crossterm::event::MouseEvent {
        kind,
        column: 5,
        row,
        modifiers: crossterm::event::KeyModifiers::NONE,
    })
}

// An open execution's tail stays within its rows, and every line not shown whole
// is counted for the page.
#[test]
fn an_open_commands_tail_counts_what_it_leaves_out() {
    use crate::tui::call::tail_rows;
    let many: Vec<String> = (0..10).map(|_| "word ".repeat(30)).collect();
    let per = tail_rows(&many[..1], 40).1.len();
    let (from, rows) = tail_rows(&many, 40);
    assert!(rows.len() <= 8);
    assert_eq!(rows.len() % per, 0);
    assert_eq!(from + rows.len() / per, many.len());

    // A last line taller than the rows keeps its own last ones.
    let huge = vec!["word ".repeat(200)];
    let (from, rows) = tail_rows(&huge, 40);
    assert_eq!((from, rows.len()), (1, 8));
}

// A change to files keeps a row of its own — an edit's and a command's
// alike: the fold's budget cuts it to a window, and the count under it opens
// the rest on a page.
#[test]
fn a_change_report_keeps_its_own_row() {
    use crate::render::Outcome;
    use crate::tui::call::push_tool_row;
    use crate::tui::scrollback::{Folds, Scrollback};

    let command = Call::new(
        Outcome::Done,
        "bash",
        "README.md +1 -1\n-1 POST /a\n+1 post /a",
        "sed -i 's/POST/post/g' README.md",
        Some("ok"),
    );
    let mut scrollback = Scrollback::default();
    push_tool_row(&mut scrollback, &mut Folds::default(), command);
    assert_eq!(scrollback.len(), 1);
    assert!(
        !scrollback.iter().any(Row::is_steps),
        "a change keeps its rows"
    );

    let bare = Call::new(
        Outcome::Done,
        "bash",
        "sed -i 's/POST/post/g' README.md",
        "sed -i 's/POST/post/g' README.md",
        Some("ok"),
    );
    let mut scrollback = Scrollback::default();
    push_tool_row(&mut scrollback, &mut Folds::default(), bare);
    assert!(
        scrollback.iter().any(Row::is_steps),
        "a bare command is a step"
    );

    let edit = Call::new(Outcome::Done, "edit", "a.rs +1 -1\n-1 x\n+1 y", "", None);
    let mut scrollback = Scrollback::default();
    push_tool_row(&mut scrollback, &mut Folds::default(), edit);
    assert!(
        !scrollback.iter().any(Row::is_steps),
        "and so does an edit's"
    );
}

// A call whose line says something else keeps the argument on a row of its
// own, with the rest of what came back counted under it.
#[test]
fn an_argument_the_line_does_not_read_keeps_its_row() {
    use crate::render::Outcome;

    let paint = Paint::new(false);
    let call = Call::new(
        Outcome::Done,
        "script",
        "a script",
        "python x.py\nextra",
        Some("ok"),
    );
    let rows: Vec<String> = (0..call.height())
        .map(|j| call.line(j, usize::MAX, None, &paint, 80).0.to_string())
        .collect();
    assert_eq!(rows[1], "python x.py", "{rows:?}");
    assert_eq!(rows[2], "", "a blank row parts it from what came back");
    assert_eq!(rows[3], "ok", "{rows:?}");
    assert!(rows[4].contains("more"), "{rows:?}");
}

// A command carrying a script says it on its one line: what it changed is
// what the rows under it are, never the rest of the command.
#[test]
fn a_long_argument_takes_no_rows_of_its_own() {
    use crate::render::Outcome;

    let paint = Paint::new(false);
    let command = "cd /x && sed -i 's/a/b/' y.rs && cat >> t.rs <<'EOF'\n\n#[test]\nfn t() {}\nEOF";
    let sketch = "y.rs +2 -2\n-1 let a = 1;\n+1 let a = 2;";
    let line = command.lines().next().expect("a command line");
    let call = Call::new(
        Outcome::Done,
        "bash",
        &format!("{line}\n{sketch}"),
        command,
        None,
    );
    let rows: Vec<String> = (0..call.height())
        .map(|j| call.line(j, usize::MAX, None, &paint, 80).0.to_string())
        .collect();
    // Its line, then the change: none of the script under the line.
    let change = sketch.lines().next().expect("a change row");
    assert_eq!(rows[1], change, "{rows:?}");
    let under = rows[1..].join("\n");
    for hidden in command.lines().skip(1).filter(|line| !line.is_empty()) {
        assert!(!under.contains(hidden), "{rows:?}");
    }
}

// Reasoning interrupting an answer mid-turn does not split it in two: the
// part after the thinking joins the part above, the thinking after them.
#[test]
fn an_answer_reasoning_interrupted_stays_one_answer() {
    let mut ui = test_ui(80, 24);
    let (_dir, mut session) = a_running_session();
    let mut view = View::default();
    for event in [
        agent::Event::TextDelta("first part".into()),
        agent::Event::ReasoningDelta("why\n".into()),
        agent::Event::TextDelta("second part".into()),
        agent::Event::Done {
            turns: 1,
            usage: llm::stream::Usage::default(),
            ctx: None,
            compactions: 0,
        },
    ] {
        ui.on_event(&mut session, &mut view, event);
    }
    let rows: Vec<&crate::tui::row::Row> = view.surface.scrollback.iter().collect();
    let thinking: Vec<usize> = rows
        .iter()
        .enumerate()
        .filter(|(_, r)| r.is_reasoning_only())
        .map(|(at, _)| at)
        .collect();
    assert_eq!(thinking.len(), 1, "one thinking group: {thinking:?}");
    let at = thinking[0];
    assert_eq!(at, rows.len() - 1, "the thinking sits after the answer");
    assert!(
        rows[..at].iter().all(|r| r.is_answer()),
        "the parts join, nothing else between"
    );
    let paint = Paint::new(false);
    let text: String = rows[..at]
        .iter()
        .filter_map(|r| {
            let (line, _) = r.line(0, &paint, 80);
            let said = plain(&line);
            (!said.is_empty()).then_some(said)
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(text.contains("first part"), "{text}");
    assert!(text.contains("second part"), "{text}");
}
