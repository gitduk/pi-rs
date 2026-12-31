//! Present executions owned by the core: starting a turn, a `!` line, or a
//! `/compact`, and drawing their events and completed results.
//! Beside them, what is asked off the loop without lending the transcript:
//! a tool named directly, and an MCP prompt's text.

use agent::session::{Entry as LogEntry, Prompt};
use ratatui::text::{Line, Span};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};
use tokio_util::sync::CancellationToken;

use super::Tui;
use super::open;
use super::term::{ConfigDraft, Deafened, EXIT_GRACE, external_editor, scratch_file};
use super::view::{Doing, Ending, Work, front_view, tail_of, view_at};
use ::execution::channel::Outcome;
use pi_core::driver::Origin;
#[cfg(test)]
pub(super) use pi_core::execution::Done;
use pi_core::execution::{self, Completion, Output, Request, RunResult};
pub(super) use pi_core::execution::{Fetched, Kind, Started, Told};

pub(super) enum McpEvent {
    Notice { session: u64, text: String },
    Done(Completion),
}

// Where off-loop work reports back: one channel per kind of result.
pub(super) struct Replies {
    pub fetched: UnboundedSender<Fetched>,
    pub started: UnboundedSender<Started>,
    pub told: UnboundedSender<Told>,
    pub mcp: UnboundedSender<McpEvent>,
    /// A director's pick, on the way back to the loop that may wake a member.
    pub director: UnboundedSender<pi_core::core::director::Said>,
}

// The receiving halves of [`Replies`]; the loop reads them.
pub(super) struct RepliesIn {
    pub fetched: UnboundedReceiver<Fetched>,
    pub started: UnboundedReceiver<Started>,
    pub told: UnboundedReceiver<Told>,
    pub mcp: UnboundedReceiver<McpEvent>,
    pub director: UnboundedReceiver<pi_core::core::director::Said>,
}

impl Replies {
    pub(super) fn channels() -> (Self, RepliesIn) {
        let (fetched, fetched_rx) = tokio::sync::mpsc::unbounded_channel();
        let (started, started_rx) = tokio::sync::mpsc::unbounded_channel();
        let (told, told_rx) = tokio::sync::mpsc::unbounded_channel();
        let (mcp, mcp_rx) = tokio::sync::mpsc::unbounded_channel();
        let (director, director_rx) = tokio::sync::mpsc::unbounded_channel();
        (
            Self {
                fetched,
                started,
                told,
                mcp,
                director,
            },
            RepliesIn {
                fetched: fetched_rx,
                started: started_rx,
                told: told_rx,
                mcp: mcp_rx,
                director: director_rx,
            },
        )
    }
}

// The images a typed line carries; a line from anywhere else brings none.
pub(super) fn typed_images(images: &[std::path::PathBuf], origin: Origin) -> &[std::path::PathBuf] {
    match origin == Origin::Typed {
        true => images,
        false => &[],
    }
}

impl Tui {
    // Hands the view to a run about to start: clock running, run figures
    // at zero.
    pub(super) fn arm_view(&mut self, doing: Doing, input_chars: usize) {
        let view = front_view(&mut self.views, self.core.session());
        view.state.work = Some(Work::new(doing).with_input_len(input_chars));
        self.core.session_mut().seed_meter();
    }

    #[cfg(test)]
    pub(super) fn deliver_prompt(
        &mut self,
        ask: Prompt,
        origin: Origin,
        line: Option<String>,
    ) -> bool {
        let request = Request::new(origin, self.core.session().token());
        self.deliver_prompt_for(ask, request, line)
    }

    pub(super) fn deliver_prompt_for(
        &mut self,
        ask: Prompt,
        request: Request,
        line: Option<String>,
    ) -> bool {
        let admitted = match self.core.admit_prompt(request.origin, ask, line.as_deref()) {
            Ok(admitted) => admitted,
            Err(error) => {
                self.complete(
                    request,
                    Output::Notice(String::new()),
                    Outcome::Failed(error.to_string()),
                );
                return false;
            }
        };
        self.deliver_admitted(admitted, request, line)
    }

    pub(super) fn deliver_admitted(
        &mut self,
        admitted: pi_core::execution::messages::AdmittedInput,
        request: Request,
        line: Option<String>,
    ) -> bool {
        if admitted.message().session().as_str() != self.core.session().id() {
            self.cancel_queued(request, "the input belongs to a different session");
            if request.origin == Origin::Typed {
                self.ui
                    .flash("queued input stopped because its session changed");
            }
            return false;
        }
        if self.core.session().is_running() || !admitted.is_next() {
            self.enqueue(super::view::Queued {
                input: super::view::Pending::Prompt(admitted),
                request,
                line,
                note: String::new(),
            });
            return false;
        }
        if let Some(line) = line {
            self.echo(&line);
        } else if matches!(request.origin, Origin::Message(_)) {
            let prompt = admitted.prompt();
            match &prompt.shown {
                Some(label) => {
                    let view = front_view(&mut self.views, self.core.session());
                    self.ui.submit_relayed(view, label, &prompt.text);
                }
                None => self.echo(&prompt.text),
            }
        }
        self.start_turn_for(admitted, request)
    }

    #[cfg(test)]
    pub(super) fn start_turn(&mut self, ask: Prompt) {
        let request = Request::new(Origin::Typed, self.core.session().token());
        self.deliver_prompt_for(ask, request, None);
    }

    fn start_turn_for(
        &mut self,
        admitted: pi_core::execution::messages::AdmittedInput,
        request: Request,
    ) -> bool {
        self.drivers
            .respond(request, ::execution::channel::Response::Started);
        self.start_model_on(admitted, request)
    }

    fn start_model_on(
        &mut self,
        admitted: pi_core::execution::messages::AdmittedInput,
        request: Request,
    ) -> bool {
        let started = match self.core.start_model(admitted, request) {
            Ok(started) => started,
            Err(why) => {
                self.complete(request, Output::Notice(String::new()), Outcome::Failed(why));
                return false;
            }
        };
        self.present_started(started);
        true
    }

    fn present_started(&mut self, started: execution::host::Started) {
        let request = started.request;
        let Some(at) = self.core.position_of(request.session) else {
            return;
        };
        if at == self.core.sessions.front() {
            if started.reconfigured {
                self.adopt_reloaded_config();
            }
            for notice in &started.notices {
                self.notice(notice.clone());
            }
        }
        self.drivers.link(request, started.message.id().clone());
        let session = &self.core.sessions[at];
        let view = super::view::opened(
            &mut self.views,
            session,
            &self.ui.paint,
            self.ui.show_thinking,
        );
        view.queued = session.queue().clone();
        view.surface.scrollback.bind_prompt(started.input);
        let input_chars = started
            .entries
            .iter()
            .find_map(|entry| match entry {
                LogEntry::Ask { ask, .. } if entry.id() == started.input => {
                    Some(ask.text.chars().count())
                }
                _ => None,
            })
            .unwrap_or(0);
        let fresh: Vec<_> = started
            .entries
            .into_iter()
            .filter(|entry| !matches!(entry, LogEntry::Ask { .. }))
            .collect();
        self.ui.adopt(view, &fresh);
        view.state.work =
            Some(Work::new(Doing::Turn { committed: false }).with_input_len(input_chars));
        self.drivers.started(request, true);
    }

    pub(super) fn draw_agent(&mut self, token: u64, event: agent::Event) {
        let Some(at) = self.core.position_of(token) else {
            return;
        };
        let session = self.core.sessions.at_mut(at);
        self.drivers.observe_for(token, session.ctx(), &event);
        let view = super::view::opened(
            &mut self.views,
            session,
            &self.ui.paint,
            self.ui.show_thinking,
        );
        self.ui.render_event(session, view, event);
    }

    pub(super) fn runtime_event(&mut self, event: execution::host::Event) {
        use execution::host::Event;
        match event {
            Event::Activity => {}
            Event::Started(started) => {
                if let Some(at) = self.core.position_of(started.request.session) {
                    let session = &self.core.sessions[at];
                    let view = super::view::opened(
                        &mut self.views,
                        session,
                        &self.ui.paint,
                        self.ui.show_thinking,
                    );
                    if let Some(LogEntry::Ask { ask, .. }) = started
                        .entries
                        .iter()
                        .find(|entry| entry.id() == started.input)
                    {
                        match (&started.line, &ask.shown) {
                            (Some(line), _) => self.ui.submit(view, line),
                            (None, Some(label)) => self.ui.submit_relayed(view, label, &ask.text),
                            (None, None) => self.ui.submit(view, &ask.text),
                        }
                    }
                }
                self.present_started(started);
            }
            Event::Agent { session, event } => self.draw_agent(session, event),
            Event::Settled(settled) => self.present_settlement(settled),
            Event::Deferred(deferred) => {
                if let Some(at) = self.core.position_of(deferred.session) {
                    self.say_notice_of(
                        at,
                        &format!("background result is waiting: {}", deferred.message),
                    );
                }
            }
            Event::Rejected { request, message } => self.complete(
                request,
                Output::Notice(String::new()),
                Outcome::Failed(message),
            ),
            Event::Stopping { session } => {
                if let Some(work) = &mut view_at(&mut self.views, session).state.work {
                    work.stopping = true;
                }
            }
        }
    }

    // Runs a `!` command off the loop, so the screen stays live. Borrows
    // the transcript like a turn — the result is filed in it meanwhile.
    pub(super) fn start_bash(&mut self, command: String, request: Request) {
        let chars = command.chars().count();
        match self.core.start_bash(request, command) {
            Ok(()) => self.arm_view(Doing::Bash, chars),
            Err(why) => self.complete(request, Output::Notice(String::new()), Outcome::Failed(why)),
        }
    }

    // Runs the tool the user named off the loop, beside whatever turn is going.
    pub(super) fn start_tool(
        &mut self,
        name: String,
        args: serde_json::Value,
        request: Request,
        started: &UnboundedSender<Started>,
    ) {
        let Some(tool) = self.core.session().agent().brief.registry.get(&name) else {
            self.complete(
                request,
                Output::Notice(String::new()),
                Outcome::Failed(format!("{name} cannot start here")),
            );
            return;
        };
        self.ui.flash(format!("starting {name}…"));
        let ctx = self.core.session().ctx_for(CancellationToken::new());
        let started = started.clone();
        tokio::spawn(async move {
            let _ = started.send(execution::tool(request, tool, args, ctx).await);
        });
    }

    pub(super) fn land_started(&mut self, started: Started) {
        self.present(started);
    }

    pub(super) fn start_tell(
        &mut self,
        plan: pi_core::core::tell::TellPlan,
        request: Request,
        told: &UnboundedSender<Told>,
    ) {
        let told = told.clone();
        tokio::spawn(async move {
            let _ = told.send(execution::deliver_tell(request, plan).await);
        });
    }

    pub(super) fn deliver_route(&mut self, plan: pi_core::core::team::RoutePlan, request: Request) {
        let images = typed_images(&self.ui.images, request.origin);
        let prompt = super::clipboard::prompt(plan.body.clone().into(), None, images);
        let outcome = match self.core.deliver_route(&plan, prompt, request.origin) {
            Ok(()) => Outcome::Done,
            Err(why) => Outcome::Failed(why),
        };
        self.complete(
            request,
            Output::Notice(plan.notes.join(pi_store::icons::PART_SEP)),
            outcome,
        );
    }

    pub(super) fn land_told(&mut self, told: Told) {
        let Told { request, result } = told;
        let (output, outcome) = match result {
            Ok(summary) => (Output::Notice(summary), Outcome::Done),
            Err(why) => (Output::Notice(String::new()), Outcome::Failed(why)),
        };
        self.complete(request, output, outcome);
    }

    pub(super) fn start_mcp(
        &mut self,
        action: pi_core::core::mcp::McpAction,
        request: Request,
        tx: &UnboundedSender<McpEvent>,
    ) {
        let tx = tx.clone();
        match action {
            pi_core::core::mcp::McpAction::ReadResource {
                servers,
                server,
                uri,
            } => {
                self.ui.flash(format!("reading {server} {uri}…"));
                tokio::spawn(async move {
                    let (output, outcome) = match servers.read_resource(&server, &uri).await {
                        Ok(contents) => (
                            Output::Text(mcp::format_resource_contents(&contents)),
                            Outcome::Done,
                        ),
                        Err(why) => (Output::Notice(String::new()), Outcome::Failed(why)),
                    };
                    let _ = tx.send(McpEvent::Done(Completion {
                        request,
                        output,
                        outcome,
                    }));
                });
            }
            pi_core::core::mcp::McpAction::Login {
                live,
                server,
                expected_url,
                oauth,
                oauth_dir,
                challenge,
            } => {
                let Some(login_guard) = live.try_begin_login(&server) else {
                    self.complete(
                        request,
                        Output::Notice(String::new()),
                        Outcome::Failed(format!("OAuth login already in progress for `{server}`")),
                    );
                    return;
                };
                self.ui.flash(format!("starting OAuth login for {server}…"));
                let session = request.session;
                tokio::spawn(async move {
                    let _login_guard = login_guard;
                    let url_tx = tx.clone();
                    let label = server.clone();
                    let res = mcp::oauth::login(
                        &oauth_dir,
                        &server,
                        &expected_url,
                        &oauth,
                        challenge.as_deref(),
                        move |auth_url| {
                            let _ = url_tx.send(McpEvent::Notice {
                                session,
                                text: format!("open this URL to authorize `{label}`: {auth_url}"),
                            });
                        },
                    )
                    .await;
                    let (output, outcome) =
                        match res.and_then(|()| live.finish_login(&server, &expected_url)) {
                            Ok(()) => (
                                Output::Notice(format!("authorized `{server}` — reconnecting")),
                                Outcome::Done,
                            ),
                            Err(why) => (Output::Notice(String::new()), Outcome::Failed(why)),
                        };
                    let _ = tx.send(McpEvent::Done(Completion {
                        request,
                        output,
                        outcome,
                    }));
                });
            }
        }
    }

    // Asks an MCP server for a prompt's text off the loop: a slow server
    // must not hold the screen.
    pub(super) fn start_fetch(
        &mut self,
        prompt: mcp::Prompt,
        args: String,
        typed: String,
        request: Request,
        fetched: &UnboundedSender<Fetched>,
    ) {
        self.ui.flash(format!("asking {}…", prompt.word()));
        let fetched = fetched.clone();
        tokio::spawn(async move {
            let _ = fetched.send(execution::fetch(request, prompt, args, typed).await);
        });
    }

    // A fetched prompt starts its turn only on the session it was asked on,
    // still in front and idle; otherwise it is dropped, and said so.
    pub(super) fn land_fetched(&mut self, fetched: Fetched) {
        let Fetched {
            request,
            typed,
            text,
        } = fetched;
        let token = request.session;
        let front = self.core.session().token() == token;
        match text {
            Err(why) => {
                self.complete(request, Output::Notice(String::new()), Outcome::Failed(why));
            }
            Ok(send) if front && !self.core.session().is_running() => {
                self.echo(&typed);
                let images = typed_images(&self.ui.images, request.origin);
                self.deliver_prompt_for(
                    super::clipboard::prompt(send.into(), Some(typed), images),
                    request,
                    None,
                );
            }
            Ok(_) if !front => {
                self.complete(
                    request,
                    Output::Notice(String::new()),
                    Outcome::Stopped(format!(
                        "{typed} came back after its session left the front; run it again"
                    )),
                );
            }
            Ok(_) => {
                self.complete(
                    request,
                    Output::Notice(String::new()),
                    Outcome::Stopped(format!(
                        "{typed} came back while another turn ran; run it again"
                    )),
                );
            }
        }
    }

    // Runs `/compact` off the loop — summarizing what it drops is a model
    // call — while the session keeps drawing and serving the others.
    pub(super) fn start_compact(&mut self, focus: Option<String>, request: Request) {
        let chars = focus.as_deref().map_or(0, |s| s.chars().count());
        match self.core.start_compact(request, focus) {
            Ok(()) => self.arm_view(Doing::Compact, chars),
            Err(why) => self.complete(request, Output::Notice(String::new()), Outcome::Failed(why)),
        }
    }

    // Hands the terminal to `$EDITOR` on `path`, on its own thread (a
    // stream may still need serving), and takes it back.
    async fn in_editor(
        &mut self,
        path: &std::path::Path,
        loc: open::FileLoc,
    ) -> (
        Result<std::process::ExitStatus, String>,
        std::io::Result<()>,
    ) {
        let (program, args) = external_editor();
        let file_args = open::editor_args(&program, path, loc);
        let _parked = self.hold.park().await;
        let _deaf = Deafened::new();
        self.ui.screen.leave();
        let mut editor = tokio::task::spawn_blocking(move || {
            let mut cmd = std::process::Command::new(program);
            cmd.args(args).args(file_args);
            // SIG_IGN is inherited across exec, and an editor installing
            // no handler would be the one that could not be interrupted.
            #[cfg(unix)]
            unsafe {
                use std::os::unix::process::CommandExt;
                cmd.pre_exec(|| {
                    libc::signal(libc::SIGINT, libc::SIG_DFL);
                    libc::signal(libc::SIGQUIT, libc::SIG_DFL);
                    Ok(())
                });
            }
            cmd.status()
        });
        let ran = loop {
            tokio::select! {
                result = &mut editor => break result,
                event = self.core.next_runtime_event() => self.runtime_event(event),
            }
        };
        let resumed = self.ui.screen.resume();
        self.ui.show_mode();
        let ran = match ran {
            Err(e) => Err(format!("the editor did not run: {e}")),
            Ok(Err(e)) => Err(format!("could not run the editor: {e}")),
            Ok(Ok(status)) => Ok(status),
        };
        (ran, resumed)
    }

    // A config or prompt file in `$EDITOR`, then the reload that makes it
    // count. A non-zero exit (`:cq`) is "forget it": nothing is reloaded.
    pub(super) async fn edit_file(&mut self, file: pi_core::core::resolve::Editable) -> Output {
        let name = &file.name;
        let draft = if file.is_prompt() {
            if let Some(parent) = file.path.parent()
                && let Err(e) = tokio::fs::create_dir_all(parent).await
            {
                return Output::Notice(format!("could not prepare {name}: {e}"));
            }
            None
        } else {
            match ConfigDraft::for_missing(&file.path) {
                Ok(draft) => draft,
                Err(e) => return Output::Notice(format!("could not prepare {name}: {e}")),
            }
        };
        let path = draft.as_ref().map_or(file.path.as_path(), |d| &d.path);
        let (ran, resumed) = self.in_editor(path, open::FileLoc::default()).await;
        let unchanged = file.unseed();
        if let Err(e) = resumed {
            self.say_notice_of(
                self.core.sessions.front(),
                &format!("the screen did not come back: {e}"),
            );
        }
        let edited = match ran {
            Err(why) => Err(why),
            Ok(s) if !s.success() => Err(format!("editor exited {s} — nothing reloaded")),
            Ok(_) => Ok(()),
        };
        if let Some(draft) = draft {
            let saved = edited.and_then(|()| {
                draft
                    .publish(&file.path)
                    .map_err(|e| format!("could not save {name}: {e}"))
            });
            match saved {
                Ok(true) => {}
                Ok(false) => return Output::Notice(format!("{name} unchanged")),
                Err(why) => return Output::Notice(draft.report_failure(why)),
            }
        } else if let Err(why) = edited {
            return Output::Notice(why);
        }
        if unchanged {
            return Output::Notice(format!("{name} unchanged — the built-in stays"));
        }
        let notes = match self.core.config_edited() {
            Ok(notes) => notes,
            Err(why) => return Output::Notice(why),
        };
        let when = if file.is_prompt() {
            "the next session or compaction"
        } else {
            "the next turn"
        };
        let said = std::iter::once(format!("{name} — in force from {when}")).chain(notes);
        Output::Notice(pi_core::input::notice(said))
    }

    // With no desktop, hand the terminal to the editor for the existing file.
    pub(super) async fn open_in_editor(&mut self, target: &open::FileTarget) {
        let (ran, resumed) = self.in_editor(&target.path, target.loc).await;
        if let Err(e) = resumed {
            self.notice(format!("the screen did not come back: {e}"));
            return;
        }
        match ran {
            Err(e) => self.notice(format!("could not open {}: {e}", target.path.display())),
            Ok(status) if !status.success() => {
                self.notice(format!(
                    "editor exited {status} on {}",
                    target.path.display()
                ));
            }
            Ok(_) => {}
        }
    }

    // Hand the terminal to `$EDITOR` on a copy of the line, and take back what
    // was saved.
    pub(super) async fn edit_externally(&mut self) {
        let path = match scratch_file(self.ui.editor.text()) {
            Ok(path) => path,
            Err(e) => {
                self.notice(format!("no scratch file: {e}"));
                return;
            }
        };
        let (ran, resumed) = self.in_editor(&path, open::FileLoc::default()).await;

        let (mut keep, mut said) = match ran {
            Err(why) => (false, Some(why)),
            // `:cq` is how vim says "forget it". Git reads a non-zero exit the
            // same way, and the line the user had is worth more than the file.
            Ok(s) if !s.success() => (
                false,
                Some(format!("editor exited {s} — the line is unchanged")),
            ),
            Ok(_) => match std::fs::read_to_string(&path) {
                Ok(text) => {
                    self.ui.editor.set_line(text.trim_end());
                    (false, None)
                }
                // Kept: what was written is the only copy of it, and naming
                // the file beats deleting it.
                Err(e) => (
                    true,
                    Some(format!(
                        "saved at {} — could not read it back: {e}",
                        path.display()
                    )),
                ),
            },
        };
        // A surface that did not come back cannot show anything, so the file
        // stays as the way out and its name is what the message carries.
        if let Err(e) = resumed {
            keep = true;
            said = Some(format!(
                "the screen did not come back: {e} — line at {}",
                path.display()
            ));
        }
        if !keep {
            let _ = std::fs::remove_file(&path);
        }
        // A file left behind is the only copy of the line: its name stays
        // in the scrollback, where a flash's going cannot take it.
        if let Some(line) = said {
            if keep {
                self.say_notice_of(self.core.sessions.front(), &line);
            } else {
                self.notice(line);
            }
        }
    }

    // A run came home. Every kind settles on the session that lent it the
    // transcript, whichever session is on screen by the time it lands.
    #[cfg(test)]
    pub(super) async fn settle(&mut self, done: Done) {
        // Events arrive before the end that follows them, so both race;
        // take what's waiting first, or a tool row freezes mid-abandon.
        self.serve_sessions();
        let settled = self.core.settle_execution(done);
        self.present_settlement(settled);
    }

    pub(super) fn present_settlement(&mut self, settled: execution::host::Settlement) {
        use execution::host::Settlement;
        let settled = match settled {
            Settlement::Ignored => return,
            Settlement::Removed(completion) => {
                if let Some(completion) = completion {
                    self.present(completion);
                }
                return;
            }
            Settlement::Returned(settled) => settled,
        };
        let completion = settled.completion();
        self.show_recovery(&settled);
        match settled.kind {
            Kind::Turn | Kind::Bash { .. } | Kind::BashBackground { .. } => {
                self.settle_run(settled)
            }
            Kind::Compact(_) => self.settle_compact(settled),
        }
        if let Some(completion) = completion {
            self.present(completion);
        }
    }

    // Draw the end after the core has restored and saved the owning session.
    fn settle_run(&mut self, settled: execution::host::Returned) {
        let execution::host::Returned {
            session,
            kind,
            result: out,
            ended: how,
            unsend,
            returned: ran_back,
            ..
        } = settled;
        let was_turn = matches!(kind, Kind::Turn);
        let was_bash = matches!(kind, Kind::Bash { .. } | Kind::BashBackground { .. });

        // The view drew every row the run left, in front or not, so its cursor
        // is the end of what came home — or the next adopt draws them again.
        if ran_back {
            let chat = self.core.sessions[session].session();
            let surface =
                &mut view_at(&mut self.views, self.core.sessions[session].token()).surface;
            if was_bash
                && let Some(entry) = chat.and_then(|s| s.entries().last())
                && matches!(entry, LogEntry::Bash { .. })
                && surface.tail.is_none_or(|tail| entry.id() > tail)
            {
                surface.scrollback.bind_prompt(entry.id());
            }
            surface.tail = chat.and_then(tail_of);
        }

        // A `!` draws its own rows as it lands, so its cursor is wherever the
        // transcript that came home ends: the archive's end if it panicked.
        if was_bash && let Some(chat) = self.core.sessions[session].session() {
            view_at(&mut self.views, self.core.sessions[session].token())
                .surface
                .tail = tail_of(chat);
        }
        // Before the split, so an off-screen round still comes due. A run
        // that never came back is named the failure it stood in for.
        let token = self.core.sessions[session].token();
        self.drivers.turn_ended(token, &how);

        let ok = out.is_ok();
        let ending = Self::outcome_of(&out);
        // Non-model tasks have their ending in the operation output. The
        // streamed model run still closes its own live rows here.
        self.close_run(
            session,
            if was_turn {
                out
            } else {
                Ok(Default::default())
            },
            ending,
        );
        if session == self.core.sessions.front() {
            if unsend && let Some(id) = self.core.session().last_ask() {
                self.rewind_turn(id);
            }
        } else {
            // Out of sight: the session says so in the statusline until someone looks,
            // and a prompt asked back is taken back then.
            self.core.sessions.at_mut(session).end(ok, unsend);
        }
        // Last, and outside the split: a rewind rebuilds the whole surface, and
        // a row landed before it would go with the old drawing.
    }

    fn settle_compact(&mut self, settled: execution::host::Returned) {
        let outcome = Self::outcome_of(&settled.result);
        view_at(&mut self.views, self.core.sessions[settled.session].token())
            .state
            .settle(outcome);
    }

    fn show_recovery(&mut self, settled: &execution::host::Returned) {
        use execution::host::Recovery;
        let verb = if matches!(settled.kind, Kind::Compact(_)) {
            "compaction"
        } else {
            "run"
        };
        let text = match &settled.recovery {
            Recovery::Unneeded => return,
            Recovery::Restored => {
                format!("the {verb} did not finish — back to the transcript as last saved")
            }
            Recovery::Failed(why) => format!(
                "the {verb} did not finish and its transcript could not be read back ({why}) — /new or /resume to use this checkout again"
            ),
        };
        self.say_notice_of(settled.session, &text);
    }

    // How a run ended, for the row's `outcome` part: a stop is not a failure.
    fn outcome_of(result: &RunResult) -> Ending {
        match result {
            Ok(_) => Ending::Ok,
            Err(error) if error.is_cancelled() => Ending::Stopped,
            Err(_) => Ending::Failed,
        }
    }

    // Draw the end of a run into its session's view, on screen or not.
    pub(super) fn close_run(&mut self, session: usize, out: RunResult, ending: Ending) {
        let token = self.core.sessions[session].token();
        let view = view_at(&mut self.views, token);
        self.ui.close(view);
        // A cancelled run's calls got no `ToolEnd`; their animated rows
        // need to reach scrollback before the next flush freezes them.
        self.ui.abandon_tools(view);
        view.state.settle(ending);
        match out {
            Ok(_) => {}
            Err(error) if error.is_cancelled() => {
                let stopped = Line::from(self.ui.paint.span(&self.ui.paint.theme.muted, "stopped"));
                self.ui.say(view, stopped);
            }
            Err(e) => {
                let mark = self.ui.paint.span(&self.ui.paint.theme.status.err, "error");
                let rest = Span::from(format!(" {e}"));
                self.ui.say(view, Line::from(vec![mark, rest]));
            }
        }
    }

    // Shutdown must preserve transcripts and the cause of stopped executions.
    pub(super) async fn settle_all(&mut self, why: &str) {
        for request in self.core.stop_runtime() {
            self.cancel_queued(request, why);
        }
        self.core.save_filed();
        if self.core.runtime_busy() {
            self.notice("stopping — saving what the runs have written".to_string());
            self.ui.flush(
                self.core.session(),
                front_view(&mut self.views, self.core.session()),
            );
            let waited = tokio::time::timeout(EXIT_GRACE, async {
                while self.core.runtime_busy() {
                    let event = self.core.next_runtime_event().await;
                    self.runtime_event(event);
                }
            })
            .await;
            if waited.is_err() {
                self.ui.screen.leave();
                eprintln!("some runs did not stop in time; their last save is what is on disk");
            }
        }
        self.core.finish_runtime_shutdown(why);
        if tokio::time::timeout(
            agent::STOP_GRACE + EXIT_GRACE,
            self.core.wait_background_shutdown(),
        )
        .await
        .is_err()
        {
            self.ui.screen.leave();
            eprintln!(
                "some background executions did not stop in time; their last save is what is on disk"
            );
        }
        pi_core::core::saves::flush().await;
        for session in self.core.sessions.all() {
            if let Some(why) = session.unsaved() {
                self.ui.screen.leave();
                eprintln!("not saved ({}): {why}", session.id());
            }
        }
        if let Some(why) = self.core.team.unsaved() {
            self.ui.screen.leave();
            eprintln!("not saved: {why}");
        }
    }
}
