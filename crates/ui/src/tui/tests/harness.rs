use crate::render::Paint;
use crate::tui::View;
use crate::tui::row::Row;
use crate::tui::screen::{self, plain};
use crate::tui::scrollback::ScrollbackRows;
use pi_core::core::Core;
use pi_core::core::session::Session;
use pi_store::keys::{Keys, Mode};
use pi_store::session::Store;
use ratatui::text::Line;

pub(super) fn background_command(
    id: u64,
    invocation: pi_core::driver::background::Invocation,
) -> pi_core::driver::background::BackgroundCommand {
    pi_core::driver::background::BackgroundCommand {
        id,
        invocation: std::sync::Arc::new(invocation),
        launch: None,
        progress: String::new(),
        started: tokio::time::Instant::now(),
        started_at: std::time::SystemTime::now(),
        state: pi_core::driver::background::State::Running,
        last: String::new(),
    }
}

pub(super) fn drawn_rows(view: &View) -> Vec<String> {
    // Sessions only: a self-spaced surface (the team feed) would need
    // `self_spaced`, or its own blanks double.
    ScrollbackRows::new(&view.surface.scrollback, &Paint::new(false), 80)
        .map(text)
        .collect()
}

pub(super) fn block(id: u64, n: usize, show_thinking: bool) -> Row {
    Row::thinking(
        id,
        (1..=n).map(|i| Line::from(format!("line {i}"))).collect(),
        show_thinking,
    )
}

// The text one line of the view shows: the walk hands over pieces not yet
// built into rows, so this joins them the way a screen would.
pub(super) fn text(piece: crate::tui::scrollback::Piece<'_>) -> String {
    screen::Piece::pieces(piece).iter().map(plain).collect()
}

// One frame of the scrolled-up view, each line known by its index: what
// the window shows, opened on the top line the last frame kept, as `flush`.
pub(super) fn frame(
    content: &[String],
    team: usize,
    scroll: &mut usize,
    top: &mut Option<usize>,
) -> Vec<String> {
    let lines = content.iter().enumerate().map(|(n, s)| {
        let line = Line::from(s.clone());
        (
            screen::Ready {
                line,
                width: 80,
                prefix: None,
            },
            n,
        )
    });
    let at = top.map(|t| (move |n: &usize| n.cmp(&t), 0));
    let (rows, s) = screen::window_tagged(lines, team, *scroll, at, usize::MAX);
    *scroll = s;
    *top = rows.first().map(|r| r.1).filter(|_| s > 0);
    rows.into_iter().map(|r| plain(&r.0)).collect()
}

// A prompt's turn as `arm_view` starts one, `committed` once it has said
// anything.
pub(super) fn a_turn(committed: bool) -> Option<crate::tui::view::Work> {
    let doing = crate::tui::view::Doing::Turn { committed };
    Some(crate::tui::view::Work::new(doing))
}

// A session just real enough to settle (real transcript/agent, `Run::Running`
// standing in for the execution); the temp-dir guard comes back so it stays alive.
pub(super) fn a_running_session() -> (tempfile::TempDir, Session) {
    let dir = tempfile::tempdir().expect("a temp dir");
    let session = running_session(dir.path());
    (dir, session)
}

pub(super) fn running_session(dir: &std::path::Path) -> Session {
    running_session_as(dir, "s1")
}

pub(super) fn running_session_as(dir: &std::path::Path, id: &str) -> Session {
    struct Mute;
    #[async_trait::async_trait]
    impl llm::Transport for Mute {
        async fn stream(
            &self,
            _spec: &llm::model::ModelSpec,
            _req: &llm::request::Request,
        ) -> llm::Result<futures::stream::BoxStream<'static, llm::Result<llm::stream::StreamEvent>>>
        {
            Ok(Box::pin(futures::stream::empty()))
        }
    }
    let ws = tool::Workspace::new(dir).expect("a workspace");
    let spec = llm::model::ModelSpec {
        model: "local/m".into(),
        wire_id: Some("m".into()),
        base_url: "http://localhost".into(),
        headers: Vec::new(),
        session_header: None,
        format: llm::model::Format::Anthropic {
            cache_control: llm::model::CacheControl::Off,
        },
        context_window: 200_000,
        max_output_tokens: 8_000,
        vision: false,
        accepts_effort: true,
        accepts_temperature: true,
        can_force_tool: true,
        pricing: llm::model::Pricing::default(),
    };
    let mut resolved = pi_core::core::session::a_resolved("");
    std::sync::Arc::make_mut(&mut resolved).watched =
        pi_core::core::resolve::watched(&pi_core::args::Pinned::default(), dir);
    let mut session = Session::opened(pi_core::core::session::Opening {
        id: id.into(),
        ..pi_core::core::session::Opening::new(
            std::sync::Arc::new(agent::Agent::new(std::sync::Arc::new(Mute), spec)),
            resolved,
            tool::Ctx::new(ws),
            pi_core::core::environment::Environment::fixture(commands()),
        )
    });
    // What every `start_*` leaves behind while its execution runs.
    session.begin(tokio_util::sync::CancellationToken::new());
    session
}

// What an earlier run filed for `k` in this session: one line, at the
// session's own path.
pub(super) fn filed_recall(store: &Store, workspace: &std::path::Path, id: &str, line: &str) {
    let path = store.history_path(workspace, id);
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).expect("a session dir");
    }
    std::fs::write(path, crate::tui::editor::encode(&[line.to_string()])).expect("written");
}

pub(super) fn surface(dir: &std::path::Path) -> crate::tui::Tui {
    let core = Core {
        runtime: Default::default(),
        store: Store::new(dir.join("state")),
        catalog: Default::default(),
        pinned: pi_core::args::Pinned::default(),
        sessions: pi_core::core::sessions::Sessions::of(running_session(dir)),
        executions: None,
        services: None,
        naming: false,
        surface: crate::tui::WORDS,
        team: Default::default(),
        team_root: dir.to_path_buf(),
        team_claim: Default::default(),
        team_epoch: Default::default(),
        direction: Default::default(),
    };
    crate::tui::Tui::on_test_screen(core)
}

// Put another session in front, the way a checkout switch would, and
// reconcile the surface against the session it displaced.
pub(super) fn switch_to(tui: &mut crate::tui::Tui, session: Session) {
    let was = tui.core.session().token();
    tui.core.sessions.push_ahead(session);
    tui.reconcile(was);
}

// Waits for a save handed to the saver thread, so a test can read the disk
// the run wrote: the loop does not wait for one, by design.
pub(super) async fn saved() {
    pi_core::core::saves::flush().await;
}

pub(super) fn vim_ui() -> crate::tui::Ui {
    vim_ui_at(80, 24)
}

pub(super) fn vim_ui_at(width: u16, height: u16) -> crate::tui::Ui {
    let mut ui = test_ui(width, height);
    ui.set_vim(&pi_store::config::Vim {
        enabled: true,
        ..Default::default()
    });
    ui
}

pub(super) fn typed(c: char) -> crate::tui::TermEvent {
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    crate::tui::TermEvent::Key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE))
}

pub(super) fn ctrl(c: char) -> crate::tui::TermEvent {
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    crate::tui::TermEvent::Key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL))
}

pub(super) fn mode(ui: &crate::tui::Ui) -> Option<Mode> {
    ui.vim
}

pub(super) fn test_ui(width: u16, height: u16) -> crate::tui::Ui {
    crate::tui::Ui::new(
        crate::tui::screen::Screen::test(width, height),
        std::sync::Arc::new(Keys::default()),
        Vec::new(),
        commands(),
        crate::tui::Lists::new(Store::new(std::env::temp_dir()), std::env::temp_dir()),
        Paint::new(true),
    )
}

fn commands() -> std::sync::Arc<Vec<pi_core::input::commands::Command>> {
    std::sync::Arc::new(pi_core::input::commands::commands(
        &[],
        crate::tui::WORDS,
        &mut Vec::new(),
    ))
}

pub(super) fn input(ui: &mut crate::tui::Ui, width: usize) -> (Vec<Line<'static>>, (u16, u16)) {
    let (_, hint) = ui.assistance().into_parts();
    ui.input_view(width, hint.as_deref())
}

// A checkout as git lists one, with the branch the bar draws.
pub(super) fn tree(name: &str, branch: Option<&str>) -> pi_core::core::worktree::Tree {
    pi_core::core::worktree::Tree {
        path: std::path::PathBuf::from(name),
        name: name.into(),
        branch: branch.map(str::to_string),
        main: false,
    }
}

// A session as the bar holds one.
pub(super) fn session_mark(mark: crate::tui::Mark, name: &str) -> crate::tui::SessionMark {
    crate::tui::SessionMark {
        mark,
        name: name.into(),
    }
}

// The bar's row as text, without a screen to read it off.
pub(super) fn bar(ui: &crate::tui::Ui, width: usize) -> String {
    let plain = pi_store::statusline::SessionStatus::default();
    ratatui::text::Line::from(ui.sessions_strip_with_hits(width, &plain).0).to_string()
}

// The row the view's hit is marked on, and its text: a marked row of what
// the transcript drew, not the hint under it.
pub(super) fn current_hit(ui: &crate::tui::Ui) -> Option<(usize, String)> {
    let here = ui.rat_style(&ui.paint.theme.match_current);
    let buf = ui.screen.test_buffer();
    let marked = |y| {
        (0..buf.area.width).any(|x| {
            let cell = &buf[(x, y)];
            Some(cell.fg) == here.fg && cell.modifier.contains(ratatui::style::Modifier::REVERSED)
        })
    };
    let y = (0..ui.regions.history.height).find(|&y| marked(y))? as usize;
    Some((y, ui.drawn[y].trim().to_string()))
}

// One event's wait, and enough of them for a whole run.
const EVENT_WAIT: std::time::Duration = std::time::Duration::from_secs(3);
const RUN_WAIT: std::time::Duration = EVENT_WAIT.saturating_mul(4);

// The core's next event, failing instead of hanging when none comes.
pub(super) async fn next_event(tui: &mut crate::tui::Tui) -> pi_core::execution::host::Event {
    tokio::time::timeout(EVENT_WAIT, tui.core.next_runtime_event())
        .await
        .expect("the core sends an event")
}

// Wait through the same core event source used by the application.
pub(super) async fn completed_run(tui: &mut crate::tui::Tui) -> pi_core::execution::host::Returned {
    tokio::time::timeout(RUN_WAIT, async {
        loop {
            match next_event(tui).await {
                pi_core::execution::host::Event::Settled(
                    pi_core::execution::host::Settlement::Returned(settled),
                ) => return settled,
                event => tui.runtime_event(event),
            }
        }
    })
    .await
    .expect("the core returns the execution")
}
