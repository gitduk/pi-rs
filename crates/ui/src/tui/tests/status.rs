use crate::tui::View;
use pi_store::statusline::Field;
use std::time::{Duration, Instant};

use super::harness::*;

// The time a run took outlives it: idle keeps the clock it stopped on rather
// than dropping the `elapsed` part from the row.
#[test]
fn an_ended_run_keeps_its_time() {
    let dir = tempfile::tempdir().expect("a checkout");
    let session = running_session(dir.path());
    let mut view = View::default();
    view.state.work = a_turn(false);
    view.state.work.as_mut().expect("a running turn").since =
        Instant::now() - Duration::from_secs(2);

    let facts =
        crate::tui::statusline::Facts::of(&session, &view, None, Vec::new(), &[], Vec::new());
    assert_eq!(facts.value(Field::State).as_deref(), Some("working"));
    assert!(facts.value(Field::Elapsed).is_some(), "timed while working");

    view.state.settle(crate::tui::view::Ending::Ok);
    let facts =
        crate::tui::statusline::Facts::of(&session, &view, None, Vec::new(), &[], Vec::new());
    assert_eq!(facts.value(Field::State).as_deref(), Some("idle"));
    assert!(
        facts.value(Field::Elapsed).is_some(),
        "the ended run's time stayed on the row"
    );
}

// A lone line said again folds into the row before it; a block, a QR's
// rows say, keeps every row even where two of its lines match.
#[test]
fn only_a_lone_line_folds_into_the_one_before() {
    let ui = test_ui(80, 24);
    let mut view = View::default();
    ui.say(&mut view, "reloaded");
    ui.say(&mut view, "reloaded");
    assert_eq!(drawn_rows(&view).len(), 1);

    let mut view = View::default();
    ui.say(&mut view, "██  ██\n██  ██\n\n\n██  ██");
    assert_eq!(drawn_rows(&view).len(), 5);
}
