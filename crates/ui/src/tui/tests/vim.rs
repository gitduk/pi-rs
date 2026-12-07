use crate::tui::row::Row;
use crate::tui::screen::{self};
use crate::tui::view::Scroll;
use crate::tui::{Asked, Deed, Intent, View, view_at};
use pi_core::input::Builtin;
use pi_store::keys::Mode;

use super::harness::*;

// The scratch file lives in shared /tmp and carries whatever the user
// was about to say, so it must not be readable by anyone else.
#[test]
fn the_scratch_file_is_private() {
    let path = crate::tui::term::scratch_file("hello").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600, "{mode:o}");
    }
    std::fs::remove_file(&path).unwrap();
}

#[cfg(unix)]
#[test]
fn a_new_config_draft_stays_private_and_does_not_replace_another_save() {
    use crate::tui::term::ConfigDraft;
    use std::os::unix::fs::PermissionsExt as _;

    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("settings.toml");
    let draft = ConfigDraft::for_missing(&target).unwrap().unwrap();
    let mode = |p: &std::path::Path| p.metadata().unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(draft.path.parent().unwrap()), 0o700);
    assert_eq!(mode(&draft.path), 0o600);
    assert!(!draft.publish(&target).unwrap());
    assert!(!target.exists());

    std::fs::write(&draft.path, "effort = \"low\"\n").unwrap();
    std::fs::set_permissions(&draft.path, std::fs::Permissions::from_mode(0o644)).unwrap();
    assert!(draft.publish(&target).unwrap());
    assert_eq!(mode(&target), 0o600);
    assert!(ConfigDraft::for_missing(&target).unwrap().is_none());
    assert_eq!(
        draft.publish(&target).unwrap_err().kind(),
        std::io::ErrorKind::AlreadyExists,
    );
}

// Directory browsing shows each path once and can reach every choice.
#[test]
fn mv_browses_every_sibling_as_a_single_path_and_completes_the_selection() {
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use pi_store::keys::Action;
    use ratatui::widgets::Widget;

    let dir = tempfile::tempdir().unwrap();
    for name in ["work", "a long directory", "z"] {
        std::fs::create_dir(dir.path().join(name)).unwrap();
    }
    for i in 0..25 {
        std::fs::create_dir(dir.path().join(format!("project{i:02}"))).unwrap();
    }
    let root = dir.path().join("work");
    let session = running_session(&root);
    let mut ui = test_ui(80, 12);
    let mut view = View::default();
    ui.path_root = root;
    ui.editor.set_line("/mv ../");

    let menu = ui.menu();
    assert_eq!(menu.len(), 28);
    assert_eq!(menu.first().unwrap().show(), "../z/");
    assert_eq!(menu.last().unwrap().show(), "../a long directory/");
    assert!(menu.iter().all(|entry| entry.help().is_empty()));
    assert!(ui.highlighted().is_none());

    let area = ratatui::layout::Rect::new(0, 0, 80, 1);
    let mut buffer = ratatui::buffer::Buffer::empty(area);
    ui.menu_table(&menu[menu.len() - 1..], Some(0), 80)
        .render(area, &mut buffer);
    let row: String = (0..80).map(|x| buffer[(x, 0)].symbol()).collect();
    assert_eq!(row.trim(), "../a long directory/");

    ui.flush(&session, &mut view);
    assert!(ui.list.top > 0, "the first choice is near the input");
    for _ in 0..menu.len() {
        ui.step_menu(Action::MenuPrevious);
    }
    ui.flush(&session, &mut view);
    assert_eq!(
        ui.list.top, 0,
        "navigation reaches the other end of the list"
    );
    assert_eq!(ui.highlighted().unwrap().show(), "../z/");
    let key = crate::tui::TermEvent::Key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
    let intent = ui.key(&session, &mut view, key, false);
    assert!(matches!(intent, Asked::Own(Deed::Nothing)));
    assert_eq!(ui.editor.text(), "/mv ../z/");

    // A directory name with spaces replaces the argument as a whole on Tab,
    // while Enter submits what is currently in the editor.
    ui.editor.set_line("/mv ../a long");
    let key = crate::tui::TermEvent::Key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
    let intent = ui.key(&session, &mut view, key, false);
    assert!(matches!(intent, Asked::Own(Deed::Nothing)));
    assert_eq!(ui.editor.text(), "/mv ../a long directory/");
    let key = crate::tui::TermEvent::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    let intent = ui.key(&session, &mut view, key, false);
    assert!(matches!(
        intent,
        Asked::Core(Intent::Builtin(Builtin::Mv(dir))) if dir == "../a long directory/"
    ));
}

// Tab completes the ./ token onto the line, while Enter always submits the
// current editor buffer as typed.
#[test]
fn a_dot_slash_token_completes_by_session_and_stays_on_enter() {
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    let key = |code: KeyCode| crate::tui::TermEvent::Key(KeyEvent::new(code, KeyModifiers::NONE));
    let mut ui = test_ui(80, 24);
    let (dir, session) = a_running_session();
    let mut view = View::default();
    std::fs::write(dir.path().join("at_probe.rs"), "").unwrap();
    std::fs::write(dir.path().join("at_probe2.rs"), "").unwrap();
    std::fs::create_dir(dir.path().join("probe_dir")).unwrap();
    ui.path_root = dir.path().to_path_buf();

    ui.editor.set_line("look at ./at_pro");
    let intent = ui.key(&session, &mut view, key(KeyCode::Tab), false);
    assert_eq!(ui.editor.text(), "look at ./at_probe.rs ");
    assert!(matches!(intent, Asked::Own(Deed::Nothing)));

    // A directory keeps completing: no space, so the walk can descend.
    ui.editor.set_line("in ./probe_d");
    ui.key(&session, &mut view, key(KeyCode::Tab), false);
    assert_eq!(ui.editor.text(), "in ./probe_dir/");

    // Enter always sends the current editor line.
    ui.editor.set_line("look at ./at_pro");
    let intent = ui.key(&session, &mut view, key(KeyCode::Enter), false);
    assert!(matches!(
        intent,
        Asked::Core(Intent::Prompt(text)) if text == "look at ./at_pro"
    ));

    // A changed query clears the highlight on completion menus.
    ui.editor.set_line("look at ./at_probe");
    ui.list.picked = Some(0);
    ui.key(&session, &mut view, key(KeyCode::Tab), false);
    assert_eq!(ui.editor.text(), "look at ./at_probe.rs ");
}

#[test]
fn path_completions_show_each_full_path_once() {
    use ratatui::widgets::Widget;

    let (dir, _session) = a_running_session();
    std::fs::create_dir(dir.path().join("tests")).unwrap();
    std::fs::write(dir.path().join("tests/test.rs"), "").unwrap();
    std::fs::write(dir.path().join("tag.json"), "").unwrap();
    let mut ui = test_ui(80, 24);
    ui.path_root = dir.path().to_path_buf();

    ui.editor.set_line("./t");
    let menu = ui.menu();
    assert_eq!(menu.len(), 2);
    assert!(menu.iter().all(|entry| entry.help().is_empty()));
    let area = ratatui::layout::Rect::new(0, 0, 80, 2);
    let mut buffer = ratatui::buffer::Buffer::empty(area);
    ui.menu_table(&menu, Some(1), 80).render(area, &mut buffer);
    let rows: Vec<String> = (0..2)
        .map(|y| {
            (0..80)
                .map(|x| buffer[(x, y)].symbol())
                .collect::<String>()
                .trim()
                .to_string()
        })
        .collect();
    assert_eq!(rows, ["tag.json", "tests/"]);

    ui.editor.set_line("./tests/t");
    let menu = ui.menu();
    assert_eq!(menu.len(), 1);
    assert_eq!(menu[0].show(), "tests/test.rs");
    assert!(menu[0].help().is_empty());
}

// The ./ walk follows the checkout in front: a session on another worktree
// completes its own files, not the first session's.
#[test]
fn a_dot_slash_token_completes_against_the_session_in_front() {
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    let key = |code: KeyCode| crate::tui::TermEvent::Key(KeyEvent::new(code, KeyModifiers::NONE));
    let was = tempfile::tempdir().unwrap();
    let now = tempfile::tempdir().unwrap();
    std::fs::write(now.path().join("marker.rs"), "").unwrap();
    let mut tui = surface(was.path());
    switch_to(&mut tui, running_session(now.path()));

    assert_eq!(tui.ui.path_root, now.path());
    tui.ui.editor.set_line("see ./mar");
    let token = tui.core.session().token();
    tui.ui.key(
        tui.core.session(),
        view_at(&mut tui.views, token),
        key(KeyCode::Tab),
        false,
    );
    assert_eq!(tui.ui.editor.text(), "see ./marker.rs ");
}

// The sequence is read where unbound characters are typed; `j` is a real
// `j` on a real line until `k` arrives — nothing is held pending.
#[test]
fn jk_leaves_insert_and_takes_its_first_half_back_off_the_line() {
    let mut ui = vim_ui();
    let (_dir, session) = a_running_session();
    let mut view = View::default();

    ui.key(&session, &mut view, typed('j'), false);
    assert_eq!(ui.editor.text(), "j", "a lone j is a j");
    assert_eq!(mode(&ui), Some(Mode::Insert));

    ui.key(&session, &mut view, typed('k'), false);
    assert_eq!(ui.editor.text(), "", "the j goes with the mode change");
    assert_eq!(mode(&ui), Some(Mode::Normal));
}

// Outside the window the two characters are just two characters. Without
// this, a `j` typed minutes ago would still be armed.
#[test]
fn a_j_left_behind_does_not_arm_a_later_k() {
    let mut ui = vim_ui();
    let (_dir, session) = a_running_session();
    let mut view = View::default();

    ui.key(&session, &mut view, typed('j'), false);
    let stale = std::time::Instant::now() - std::time::Duration::from_secs(1);
    if let Some(last) = &mut ui.last_press {
        last.at = stale;
    }
    ui.key(&session, &mut view, typed('k'), false);

    assert_eq!(ui.editor.text(), "jk");
    assert_eq!(mode(&ui), Some(Mode::Insert));
}

// A command between the halves breaks the sequence: `j`, a keystroke that
// means something, then `k` is two commands and a `j`, not a mode change.
#[test]
fn a_bound_key_between_the_halves_breaks_the_sequence() {
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    let mut ui = vim_ui();
    let (_dir, session) = a_running_session();
    let mut view = View::default();

    ui.key(&session, &mut view, typed('j'), false);
    let left = crate::tui::TermEvent::Key(KeyEvent::new(KeyCode::Left, KeyModifiers::NONE));
    ui.key(&session, &mut view, left, false);
    ui.key(&session, &mut view, typed('k'), false);

    assert_eq!(ui.editor.text(), "kj", "the caret had moved before the k");
    assert_eq!(mode(&ui), Some(Mode::Insert));
}

// Normal must refuse unbound keys, or the mode is a costume: `z` would
// still type a `z`, worse than no mode at all.
#[test]
fn an_unbound_character_types_nothing_in_normal() {
    let mut ui = vim_ui();
    let (_dir, session) = a_running_session();
    let mut view = View::default();
    ui.editor.set_line("hello");
    ui.vim = Some(Mode::Normal);

    ui.key(&session, &mut view, typed('z'), false);
    assert_eq!(ui.editor.text(), "hello");

    // And the keys it does bind still command.
    ui.key(&session, &mut view, typed('0'), false);
    ui.key(&session, &mut view, typed('x'), false);
    assert_eq!(ui.editor.text(), "ello");
}

// The way back, and what `a` does that `i` does not.
#[test]
fn i_and_a_return_to_insert_on_either_side_of_the_caret() {
    let mut ui = vim_ui();
    let (_dir, session) = a_running_session();
    let mut view = View::default();
    ui.editor.set_line("ab");
    ui.vim = Some(Mode::Normal);

    ui.key(&session, &mut view, typed('0'), false);
    ui.key(&session, &mut view, typed('i'), false);
    assert_eq!(mode(&ui), Some(Mode::Insert));
    ui.key(&session, &mut view, typed('Z'), false);
    assert_eq!(ui.editor.text(), "Zab", "i types where the caret is");

    ui.vim = Some(Mode::Normal);
    ui.key(&session, &mut view, typed('0'), false);
    ui.key(&session, &mut view, typed('a'), false);
    ui.key(&session, &mut view, typed('Y'), false);
    assert_eq!(ui.editor.text(), "ZYab", "a types past it");
}

// `x` and `D` delete and stay in Normal; these delete the same ranges and
// leave. The landing is the whole difference, so it is asserted twice.
#[test]
fn s_and_c_delete_their_range_and_land_in_insert() {
    let mut ui = vim_ui();
    let (_dir, session) = a_running_session();
    let mut view = View::default();
    ui.editor.set_line("abcd");
    ui.vim = Some(Mode::Normal);

    ui.key(&session, &mut view, typed('0'), false);
    ui.key(&session, &mut view, typed('s'), false);
    assert_eq!(ui.editor.text(), "bcd");
    assert_eq!(mode(&ui), Some(Mode::Insert));
    ui.key(&session, &mut view, typed('Z'), false);
    assert_eq!(ui.editor.text(), "Zbcd", "s types where the character was");

    ui.vim = Some(Mode::Normal);
    ui.key(&session, &mut view, typed('0'), false);
    let right = crate::tui::TermEvent::Key(crossterm::event::KeyEvent::new(
        crossterm::event::KeyCode::Right,
        crossterm::event::KeyModifiers::NONE,
    ));
    ui.key(&session, &mut view, right, false);
    ui.key(&session, &mut view, typed('C'), false);
    assert_eq!(ui.editor.text(), "Z");
    assert_eq!(mode(&ui), Some(Mode::Insert));
    ui.key(&session, &mut view, typed('Y'), false);
    assert_eq!(ui.editor.text(), "ZY", "C leaves the caret where it cut");
}

// `S` and `cc` clear the line and land in Insert.
#[test]
fn s_and_cc_change_the_line_without_removing_it() {
    let mut ui = vim_ui();
    let (_dir, session) = a_running_session();
    let mut view = View::default();
    ui.editor.set_line("ab\ncd\nef");
    ui.vim = Some(Mode::Normal);

    ui.editor.buffer_start();
    ui.editor.down();
    ui.key(&session, &mut view, typed('S'), false);
    assert_eq!(mode(&ui), Some(Mode::Insert));
    assert_eq!(ui.editor.text(), "ab\n\nef");
    ui.key(&session, &mut view, typed('Z'), false);
    assert_eq!(ui.editor.text(), "ab\nZ\nef");

    ui.vim = Some(Mode::Normal);
    ui.editor.down();
    ui.key(&session, &mut view, typed('c'), false);
    ui.key(&session, &mut view, typed('c'), false);
    assert_eq!(mode(&ui), Some(Mode::Insert));
    assert_eq!(ui.editor.text(), "ab\nZ\n");
    ui.key(&session, &mut view, typed('Y'), false);
    assert_eq!(ui.editor.text(), "ab\nZ\nY");
}

// `o` and `O` open a line on either side of the caret's and land in
// Insert, which is where the typing goes.
#[test]
fn o_and_o_open_a_line_and_land_in_insert() {
    let mut ui = vim_ui();
    let (_dir, session) = a_running_session();
    let mut view = View::default();
    ui.editor.set_line("ab\ncd");
    ui.vim = Some(Mode::Normal);

    ui.key(&session, &mut view, typed('O'), false);
    assert_eq!(mode(&ui), Some(Mode::Insert));
    ui.key(&session, &mut view, typed('Z'), false);
    assert_eq!(
        ui.editor.text(),
        "ab\nZ\ncd",
        "O typed on the line it opened"
    );

    ui.editor.set_line("ab\ncd");
    ui.vim = Some(Mode::Normal);
    ui.key(&session, &mut view, typed('o'), false);
    ui.key(&session, &mut view, typed('Z'), false);
    assert_eq!(
        ui.editor.text(),
        "ab\ncd\nZ",
        "o typed under the caret's line"
    );
}

// `dd` takes the line and stays. The first `d` waits, the second fires.
#[test]
fn dd_takes_the_whole_line_and_stays_in_normal() {
    let mut ui = vim_ui();
    let (_dir, session) = a_running_session();
    let mut view = View::default();
    ui.editor.set_line("ab\ncd\nef");
    ui.vim = Some(Mode::Normal);

    ui.key(&session, &mut view, typed('d'), false);
    assert_eq!(ui.editor.text(), "ab\ncd\nef", "the first d waits");

    ui.key(&session, &mut view, typed('d'), false);
    assert_eq!(ui.editor.text(), "ab\ncd");
    assert_eq!(mode(&ui), Some(Mode::Normal));

    ui.key(&session, &mut view, typed('d'), false);
    ui.key(&session, &mut view, typed('d'), false);
    assert_eq!(ui.editor.text(), "ab");

    ui.key(&session, &mut view, typed('d'), false);
    ui.key(&session, &mut view, typed('z'), false);
    ui.key(&session, &mut view, typed('d'), false);
    assert_eq!(
        ui.editor.text(),
        "ab",
        "an intervening key cancels the sequence"
    );
}

// `gg` and `G` run to the buffer's ends, and `^` to the first non-blank.
#[test]
fn gg_g_and_caret_walk_the_lines() {
    let mut ui = vim_ui();
    let (_dir, session) = a_running_session();
    let mut view = View::default();
    ui.editor.set_line("  ab\ncd");
    ui.vim = Some(Mode::Normal);

    ui.key(&session, &mut view, typed('g'), false);
    ui.key(&session, &mut view, typed('g'), false);
    assert_eq!(ui.editor.cursor(), 0);
    assert_eq!(mode(&ui), Some(Mode::Normal));

    ui.key(&session, &mut view, typed('^'), false);
    assert_eq!(ui.editor.cursor(), 2, "past the indent");

    ui.key(&session, &mut view, typed('G'), false);
    assert_eq!(ui.editor.cursor(), ui.editor.text().len());
}

// `gg` and `G` take the history's ends while the line is empty and the
// buffer's once anything is typed.
#[test]
fn an_empty_line_sends_gg_and_g_to_the_history_ends() {
    let mut ui = vim_ui();
    let (_dir, session) = a_running_session();
    let mut view = View::default();
    view.surface.scrollback = (1..=60).map(|n| Row::notice(format!("row {n}"))).collect();
    ui.vim = Some(Mode::Normal);

    ui.key(&session, &mut view, typed('g'), false);
    ui.key(&session, &mut view, typed('g'), false);
    ui.flush(&session, &mut view);
    let top = view.surface.scroll.by;
    assert!(top > 0, "gg went back through the history: {top}");

    ui.key(&session, &mut view, typed('K'), false);
    ui.flush(&session, &mut view);
    assert_eq!(view.surface.scroll.by, top, "gg is as far back as it goes");

    ui.key(&session, &mut view, typed('G'), false);
    ui.flush(&session, &mut view);
    assert_eq!(
        view.surface.scroll,
        Scroll::newest(),
        "G came back to the newest rows"
    );

    // A line to command: the keys stay on it, and the history stays where
    // the user scrolled it to.
    ui.key(&session, &mut view, typed('K'), false);
    ui.flush(&session, &mut view);
    let up = ui.drawn[0].clone();
    ui.editor.set_line("ab\ncd");
    ui.key(&session, &mut view, typed('G'), false);
    assert_eq!(ui.editor.cursor(), 5, "G runs to the text's end");
    ui.key(&session, &mut view, typed('g'), false);
    ui.key(&session, &mut view, typed('g'), false);
    ui.flush(&session, &mut view);
    assert_eq!(ui.editor.cursor(), 0, "and gg to its start");
    assert_eq!(ui.drawn[0], up, "the history stayed where it was");
}

// `ctrl+l` weighs the line: text costs one press to clear, an empty line
// costs two since a new session is what a press would replace.
#[test]
fn ctrl_l_clears_the_line_and_twice_starts_a_session() {
    let mut ui = test_ui(80, 24);
    let (_dir, session) = a_running_session();
    let mut view = View::default();

    ui.editor.set_line("half-typed");
    let asked = ui.key(&session, &mut view, ctrl('l'), false);
    assert!(matches!(asked, Asked::Own(Deed::Nothing)), "{asked:?}");
    assert!(ui.editor.is_empty(), "the line went on the one press");

    // Pressed again while it is still empty: the clearing press is not the
    // first of a pair, so this one only starts one.
    let asked = ui.key(&session, &mut view, ctrl('l'), false);
    assert!(
        matches!(asked, Asked::Own(Deed::Nothing)),
        "the press that cleared the line started nothing: {asked:?}"
    );
}

#[test]
fn an_empty_line_takes_two_presses_for_a_new_session() {
    let mut ui = test_ui(80, 24);
    let (_dir, session) = a_running_session();
    let mut view = View::default();

    let asked = ui.key(&session, &mut view, ctrl('l'), false);
    assert!(
        matches!(asked, Asked::Own(Deed::Nothing)),
        "the first press only arms it: {asked:?}"
    );

    let asked = ui.key(&session, &mut view, ctrl('l'), false);
    assert!(
        matches!(asked, Asked::Core(Intent::Builtin(Builtin::New))),
        "the second starts the session: {asked:?}"
    );
}

// `ctrl+c` never clears the line the way `ctrl+l` does; it goes straight
// to stopping the run instead.
#[test]
fn ctrl_c_stops_the_run_and_leaves_the_line() {
    let mut ui = test_ui(80, 24);
    let (_dir, session) = a_running_session();
    let mut view = View::default();

    ui.editor.set_line("half-typed");
    let asked = ui.key(&session, &mut view, ctrl('c'), false);
    assert!(matches!(asked, Asked::Own(Deed::Nothing)), "{asked:?}");
    assert_eq!(
        ui.editor.text(),
        "half-typed",
        "the line is not its to clear"
    );
}

// A page over an empty line in Normal takes the line's window keys: `k`
// a row, `K`/`J` half a screen, `G` and `gg` its two ends.
#[test]
fn a_page_takes_the_empty_lines_window_keys() {
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    let esc = crate::tui::TermEvent::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    let mut ui = vim_ui();
    let (_dir, session) = a_running_session();
    let mut view = View::default();
    // The page's own scroll; the transcript's stays where it was.
    let page = |ui: &crate::tui::Ui| match &ui.read {
        Some(read) => read.scroll.by,
        _ => usize::MAX,
    };
    ui.vim = Some(Mode::Normal);
    ui.open_page(
        (0..100)
            .map(|n| ratatui::text::Line::from(format!("line {n}")).into())
            .collect(),
    );
    ui.key(&session, &mut view, typed('G'), false);
    assert_eq!(page(&ui), 0, "G is the page's end");

    // The line is still Normal's: `x` deletes nothing from an empty line,
    // and `k` there scrolls the page back rather than reaching for history.
    ui.key(&session, &mut view, typed('x'), false);
    assert_eq!(ui.editor.text(), "");
    ui.key(&session, &mut view, typed('k'), false);
    assert!(page(&ui) > 0, "k walked the page back");

    let (walked, half) = (page(&ui), ui.half_scroll_step());
    ui.key(&session, &mut view, typed('K'), false);
    assert_eq!(page(&ui), walked + half, "K is half a window back");
    ui.key(&session, &mut view, typed('J'), false);
    assert_eq!(page(&ui), walked, "and J undoes it");

    // A lone `g` is half a pair: it moves nothing until the other half
    // arrives.
    ui.key(&session, &mut view, typed('g'), false);
    assert_eq!(page(&ui), walked, "one g moves nothing");
    ui.key(&session, &mut view, typed('g'), false);
    assert_eq!(page(&ui), screen::TOP, "gg is the top");
    ui.key(&session, &mut view, typed('G'), false);
    assert_eq!(page(&ui), 0, "G is the end again");

    // A key that is not the second `g` ends the pair: the `k` here scrolls
    // its own row and leaves the `g` before it a first half, no pair.
    ui.key(&session, &mut view, typed('g'), false);
    ui.key(&session, &mut view, typed('k'), false);
    ui.key(&session, &mut view, typed('g'), false);
    assert_eq!(page(&ui), 1, "a k between them is not a gg");

    // The half left armed in here goes with the page: a `g` on each side
    // of the esc is not a pair.
    ui.key(&session, &mut view, typed('g'), false);
    ui.key(&session, &mut view, esc, false);
    assert!(ui.read.is_none());
    assert_eq!(
        view.surface.scroll,
        Scroll::newest(),
        "and leaves the transcript where it was"
    );
    ui.key(&session, &mut view, typed('g'), false);
    assert_eq!(
        view.surface.scroll,
        Scroll::newest(),
        "a g made after the page is not its pair"
    );
}

// Turning vim off moves the mode without a keystroke, so switching back on
// must land in Insert rather than a stray Normal.
#[test]
fn turning_the_keys_off_drops_the_mode_rather_than_parking_it() {
    let mut ui = vim_ui();
    ui.vim = Some(Mode::Normal);

    ui.set_vim(&pi_store::config::Vim {
        enabled: false,
        ..Default::default()
    });
    assert!(ui.vim.is_none());

    ui.set_vim(&pi_store::config::Vim {
        enabled: true,
        ..Default::default()
    });
    assert_eq!(mode(&ui), Some(Mode::Insert));
}

// The query is typed on the line itself: what was being typed there is set
// aside and comes back, in the mode it was in, whether the query goes in or
// is let go.
#[test]
fn a_search_sets_the_line_aside_and_gives_it_back() {
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    let key = |code| crate::tui::TermEvent::Key(KeyEvent::new(code, KeyModifiers::NONE));
    let mut ui = vim_ui();
    let (_dir, session) = a_running_session();
    let mut view = View::default();
    view.surface.scrollback = (1..=5)
        .flat_map(|n| Row::answer(&format!("answer {n}"), &ui.paint))
        .collect();
    ui.flush(&session, &mut view);
    ui.editor.set_line("half a thought");
    ui.vim = Some(Mode::Normal);
    // Taken up again, the query that went in is back on the line to edit.
    for (closing, query, typing) in [
        (KeyCode::Enter, "", "answer 3"),
        (KeyCode::Esc, "answer 3", "0"),
    ] {
        ui.key(&session, &mut view, ctrl('s'), false);
        assert_eq!(ui.editor.text(), query, "{closing:?}");
        assert_eq!(ui.vim, Some(Mode::Insert), "and types");
        for c in typing.chars() {
            ui.key(&session, &mut view, typed(c), false);
        }
        ui.flush(&session, &mut view);
        ui.key(&session, &mut view, key(closing), false);
        assert_eq!(ui.editor.text(), "half a thought", "{closing:?}");
        assert_eq!(ui.vim, Some(Mode::Normal), "{closing:?}");
    }
    assert!(ui.search_prompt().is_none(), "esc let it go");
}

// `/` in Normal searches the transcript where it stands: no page opens, a
// hit comes up, `n` steps, and letting the search go puts the view back.
#[test]
fn slash_in_normal_searches_the_transcript() {
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    let esc = crate::tui::TermEvent::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    let enter = crate::tui::TermEvent::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    let mut ui = vim_ui();
    let (_dir, session) = a_running_session();
    let mut view = View::default();
    ui.vim = Some(Mode::Normal);
    view.surface.scrollback = (1..=40)
        .flat_map(|n| Row::answer(&format!("answer {n}"), &ui.paint))
        .collect();
    ui.flush(&session, &mut view);
    let bottom = ui.drawn[0].clone();
    let press = |ui: &mut crate::tui::Ui, view: &mut View, event| {
        ui.key(&session, view, event, false);
        ui.flush(&session, view);
        super::harness::current_hit(ui).map_or(String::new(), |(_, line)| line)
    };
    press(&mut ui, &mut view, typed('/'));
    assert!(ui.read.is_none(), "no page: the transcript itself");
    for c in "answer 1".chars() {
        press(&mut ui, &mut view, typed(c));
    }
    // None below the top line: round to the first.
    let first = super::harness::current_hit(&ui).map(|(_, line)| line);
    assert_eq!(first.as_deref(), Some("answer 1"));
    press(&mut ui, &mut view, enter);
    assert_eq!(press(&mut ui, &mut view, typed('n')), "answer 10");
    press(&mut ui, &mut view, esc);
    assert!(ui.search_prompt().is_none(), "esc let it go");
    assert_eq!(ui.drawn[0], bottom, "and the view is back where it was");
    assert_eq!(view.surface.scroll, Scroll::newest());
    // So does backing out of an empty `/`.
    let backspace =
        crate::tui::TermEvent::Key(KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE));
    press(&mut ui, &mut view, typed('/'));
    press(&mut ui, &mut view, backspace);
    assert!(
        ui.search_prompt().is_none(),
        "backspace is back on the line"
    );
}

// A page opened over an empty line in Insert puts it in Normal, so its letters
// move the page; closing the page puts the line back in Insert.
#[test]
fn a_page_borrows_normal_and_gives_it_back() {
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    let mut ui = vim_ui();
    let (_dir, session) = a_running_session();
    let mut view = View::default();
    assert_eq!(ui.vim, Some(Mode::Insert));
    let long = (0..100).map(|n| format!("row {n}"));
    ui.open_answer(pi_store::listing::Listing::say(long));
    ui.flush(&session, &mut view);
    assert_eq!(ui.vim, Some(Mode::Normal));
    let scroll = |ui: &crate::tui::Ui| ui.read.as_ref().map(|r| r.scroll);
    let before = scroll(&ui);
    ui.key(&session, &mut view, typed('j'), false);
    ui.flush(&session, &mut view);
    assert_ne!(scroll(&ui), before, "j moved the page");
    let esc = crate::tui::TermEvent::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    ui.key(&session, &mut view, esc, false);
    assert!(ui.read.is_none());
    assert_eq!(ui.vim, Some(Mode::Insert));
}

// A key that may be the first of a pair stays off the list until the pair
// is made or its time is up, so `jk` leaves a question's options as they
// were; any other key narrows them at once.
#[test]
fn a_key_that_may_open_a_pair_holds_off_the_list() {
    use pi_core::core::question::{Asker, Question};
    let mut ui = vim_ui();
    let (_dir, session) = a_running_session();
    let mut view = View::default();
    let from = Asker::Tool {
        name: "choose".into(),
    };
    let options = ["alpha".to_string(), "beta".to_string()];
    ui.sync_questions(vec![Question::new(from, "which?", &options).unwrap()]);
    let listed = |ui: &mut crate::tui::Ui| ui.menu().len();
    assert_eq!(listed(&mut ui), 2);
    ui.list.picked = Some(0);

    ui.key(&session, &mut view, typed('j'), false);
    assert_eq!(ui.editor.text(), "j", "it types");
    assert_eq!(listed(&mut ui), 2, "but the list holds");
    ui.key(&session, &mut view, typed('k'), false);
    assert_eq!(ui.vim, Some(Mode::Normal));
    assert_eq!(listed(&mut ui), 2);
    assert_eq!(ui.list.picked, Some(0), "the highlight where it was");

    ui.vim = Some(Mode::Insert);
    ui.key(&session, &mut view, typed('l'), false);
    assert_eq!(listed(&mut ui), 1, "a key opening no pair narrows at once");

    ui.editor.clear();
    ui.key(&session, &mut view, typed('j'), false);
    let last = ui.last_press.as_mut().expect("a press");
    last.at = last
        .at
        .checked_sub(std::time::Duration::from_secs(10))
        .expect("a past");
    assert_eq!(listed(&mut ui), 0, "its time up, the j counts");
}
