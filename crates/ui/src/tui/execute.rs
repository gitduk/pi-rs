//! Adapting operation outputs to the local surface and the submitting channel.

use super::run::{Replies, typed_images};
use super::view::{Pending, Queued};
use super::{Tui, clipboard, front_view, keys};
use ::execution::channel::{Outcome, Response};
use pi_core::driver::Origin;
use pi_core::execution::{self, Action, Change, Completion, Output, Request};
use pi_core::input::{Builtin, Intent, Rewound};

impl Tui {
    /// Every admitted operation uses this executor, independently of where its
    /// text came from. Presentation consumes the result after execution.
    pub(super) async fn execute(
        &mut self,
        intent: Intent,
        origin: Origin,
        line: Option<String>,
        replies: &Replies,
    ) -> bool {
        let request = Request::new(origin, self.core.session().token());
        self.execute_for(intent, request, line, replies).await
    }

    pub(super) async fn execute_for(
        &mut self,
        intent: Intent,
        request: Request,
        line: Option<String>,
        replies: &Replies,
    ) -> bool {
        let origin = request.origin;
        tracing::info!(target: "pi::session", request = request.id, ?origin,
            session = request.session, session = self.core.session().id(), "dispatch");
        let was = self.core.session().token();
        let models = matches!(
            &intent,
            Intent::Builtin(Builtin::ListModels | Builtin::RefreshModels)
        );
        if matches!(origin, Origin::Typed)
            && let Intent::Builtin(Builtin::Rewind(arg)) = &intent
            && let Ok(id) = arg.trim().parse::<u64>()
        {
            self.drivers.started(request, false);
            self.rewind_turn(agent::session::EntryId(id));
            self.complete(request, Output::Notice(String::new()), Outcome::Done);
            return false;
        }
        // Check script input before dispatch, which can open a named session.
        let action = match (origin, intent) {
            (Origin::Input(_), Intent::Prompt(text)) if !self.core.addressed_to_team(&text) => {
                Action::Prompt {
                    send: text.into(),
                    typed: None,
                }
            }
            (Origin::Input(_), Intent::Prompt(_) | Intent::Builtin(Builtin::Tell(_))) => {
                self.drivers.started(request, false);
                self.complete(
                    request,
                    Output::Notice(String::new()),
                    Outcome::Failed("a line from a script may not message another session".into()),
                );
                return false;
            }
            (Origin::Input(_), Intent::Builtin(command)) if command.requires_local_input() => {
                self.drivers.started(request, false);
                self.complete(
                    request,
                    Output::Notice(String::new()),
                    Outcome::Failed("this command requires local input".into()),
                );
                return false;
            }
            (_, intent) => execution::dispatch(&mut self.core, intent),
        };
        self.reconcile(was);

        if !matches!(action, Action::Prompt { .. }) || !self.core.session().is_running() {
            self.drivers.started(request, false);
        }
        match action {
            Action::Complete { change, output } => {
                self.adopt_change(change);
                self.complete(
                    Request {
                        session: self.core.session().token(),
                        ..request
                    },
                    output,
                    Outcome::Done,
                );
                if models && let Some(read) = &mut self.ui.read {
                    read.source = Some(super::browse::Source::Models(self.core.model_listing()));
                }
            }
            Action::Bash(command) => {
                // A script's words are the person's, not the person's authority:
                // the local shell stays with the keyboard.
                if matches!(origin, Origin::Input(_)) {
                    let why = "a line from a script may not run shell commands".to_string();
                    self.complete(request, Output::Notice(String::new()), Outcome::Failed(why));
                } else {
                    if let Some(line) = line {
                        self.echo(&line);
                    }
                    self.start_bash(command, request);
                }
            }
            Action::Compact(focus) => self.start_compact(focus, request),
            Action::Tool { name, args } => {
                // `/bash`, `/write`, `/read` are tools, not commands: a script's
                // line gets the commands and never the machine.
                if matches!(origin, Origin::Input(_)) {
                    let why = "a line from a script may not call tools".to_string();
                    self.complete(request, Output::Notice(String::new()), Outcome::Failed(why));
                } else {
                    self.start_tool(name, args, request, &replies.started);
                }
            }
            Action::McpPrompt {
                prompt,
                args,
                typed,
            } => {
                if matches!(origin, Origin::Input(_)) {
                    let why = "a line from a script may not call tools".to_string();
                    self.complete(request, Output::Notice(String::new()), Outcome::Failed(why));
                } else {
                    self.start_fetch(prompt, args, typed, request, &replies.fetched);
                }
            }
            Action::Mcp(action) => {
                if matches!(origin, Origin::Input(_)) {
                    let why = "a line from a script may not run MCP actions".to_string();
                    self.complete(request, Output::Notice(String::new()), Outcome::Failed(why));
                } else {
                    self.start_mcp(action, request, &replies.mcp);
                }
            }
            Action::Edit(file) => {
                if matches!(origin, Origin::Input(_)) {
                    let why = "this operation needs the local terminal's editor".to_string();
                    self.complete(request, Output::Notice(String::new()), Outcome::Failed(why));
                } else {
                    let output = self.edit_file(file).await;
                    self.complete(request, output, Outcome::Done);
                }
                self.ui.lists.forget_editable();
            }
            Action::Surface { word, .. } => {
                let output = match word.as_str() {
                    keys::KEYS => {
                        let mut listing = self.ui.keys.listing();
                        listing.rows.push(pi_store::listing::Row::new([format!(
                            "Insert or Normal, with no menu: ctrl+k focuses the last execution. In executions: {}",
                            super::background::HINT
                        )]));
                        Output::Listing(listing)
                    }
                    _ => Output::Notice(format!("unknown command {word}")),
                };
                self.complete(request, output, Outcome::Done);
            }
            Action::Tell(plan) => self.start_tell(plan, request, &replies.told),
            Action::Route(plan) => self.deliver_route(
                plan,
                Request {
                    session: self.core.session().token(),
                    ..request
                },
            ),
            Action::Prompt { send, typed } => {
                let images = typed_images(&self.ui.images, request.origin);
                let ask = clipboard::prompt(send, typed, images);
                self.deliver_prompt_for(ask, request, line);
            }
            Action::Quit => {
                self.complete(request, Output::Notice("exiting".into()), Outcome::Done);
                return true;
            }
        }
        false
    }

    pub(super) fn enqueue(&mut self, mut queued: Queued) {
        let request = queued.request;
        queued.input = match queued.input {
            Pending::Intent(Intent::Prompt(text)) => {
                let images = typed_images(&self.ui.images, request.origin);
                let prompt = clipboard::prompt(text.into(), None, images);
                match self.core.session().messages().admit(request.origin, prompt) {
                    Ok(input) => Pending::Prompt(input),
                    Err(error) => {
                        self.complete(
                            request,
                            Output::Notice(String::new()),
                            Outcome::Failed(error.to_string()),
                        );
                        return;
                    }
                }
            }
            pending => pending,
        };
        match &queued.input {
            Pending::Intent(_) => {
                tracing::info!(target: "pi::session", request = request.id,
                    session = request.session, origin = ?request.origin, session = self.core.session().id(), "dispatch queued");
            }
            Pending::Prompt(_) => {
                tracing::info!(target: "pi::session", request = request.id,
                    session = request.session, origin = ?request.origin, "prompt queued");
            }
        }
        front_view(&mut self.views, self.core.session())
            .queued
            .push(queued);
        self.drivers.respond(request, Response::Queued);
    }

    pub(super) async fn resume_queued(&mut self, queued: Queued, replies: &Replies) -> bool {
        let Queued {
            input,
            request,
            line,
            note,
        } = queued;
        self.file_note(&note);
        match input {
            Pending::Intent(intent) => self.execute_for(intent, request, line, replies).await,
            Pending::Prompt(ask) => {
                self.deliver_admitted(ask, request, line);
                false
            }
        }
    }

    pub(super) fn cancel_queued(&self, request: Request, reason: &str) {
        tracing::info!(target: "pi::session", request = request.id,
            session = request.session, reason, "queued request cancelled");
        self.drivers.respond(
            request,
            Response::Finished {
                text: String::new(),
                outcome: Outcome::Stopped(reason.into()),
            },
        );
    }

    pub(super) fn adopt_change(&mut self, change: Change) {
        match change {
            Change::None => {}
            Change::Session => {
                self.ui.zoomed = false;
                self.ui.rewind_prompt = None;
                self.rebuild_front();
                self.ui.lists.at(self.core.session().root());
            }
            Change::Directory => self.follow_root(),
            Change::Rewound(outcome) => match outcome {
                Rewound::Nothing => {}
                Rewound::Kept | Rewound::Redone => self.rebuild_front(),
                Rewound::Unsent(text) => {
                    self.rebuild_front();
                    if self.ui.editor.is_empty() {
                        self.ui.editor.set_line(&text);
                    }
                }
            },
        }
    }

    pub(super) fn complete(&mut self, request: Request, output: Output, outcome: Outcome) {
        self.present(Completion {
            request,
            output,
            outcome,
        });
    }

    /// Command content and its outcome travel separately. Incidental local
    /// notifications cannot become remote answers.
    pub(super) fn present(&mut self, completion: Completion) {
        let Completion {
            request,
            output,
            outcome,
        } = completion;
        tracing::info!(target: "pi::session", request = request.id,
            session = request.session, ?outcome, "completed");
        let text = match &output {
            Output::Notice(text) | Output::Text(text) => text.clone(),
            Output::Ran { shown, .. } => shown.clone(),
            Output::Listing(rows) => crate::listing::lines(rows).join("\n"),
            Output::Compacted(report) => pi_core::core::meter::compaction_line(report),
        };
        let status = match &outcome {
            Outcome::Done => None,
            Outcome::Stopped(reason) => Some(if reason.is_empty() {
                "stopped".to_string()
            } else {
                format!("stopped: {reason}")
            }),
            Outcome::Failed(why) => Some(format!("failed: {why}")),
            Outcome::Exited(0) if text.is_empty() => Some("exit 0, no output".into()),
            Outcome::Exited(0) => None,
            Outcome::Exited(code) => Some(format!("exit {code}")),
        };
        self.drivers
            .respond(request, Response::Finished { text, outcome });
        let Some(at) = self.core.position_of(request.session) else {
            return;
        };
        match output {
            Output::Notice(mut text) => {
                if let Some(status) = status {
                    if !text.is_empty() {
                        text.push('\n');
                    }
                    text.push_str(&status);
                }
                if at == self.core.sessions.front() {
                    self.land_notice(text);
                } else if !text.is_empty() {
                    self.say_notice_of(at, &text);
                }
            }
            Output::Listing(rows) => {
                if at == self.core.sessions.front() {
                    self.land_lines(rows);
                } else {
                    for line in crate::listing::lines(&rows) {
                        self.say_of(at, line);
                    }
                }
            }
            Output::Text(mut text) => {
                if let Some(status) = status {
                    if !text.is_empty() {
                        text.push('\n');
                    }
                    text.push_str(&status);
                }
                super::view_at(&mut self.views, request.session)
                    .surface
                    .scrollback
                    .extend(
                        text.lines()
                            .map(|line| super::row::Row::notice(line.to_string())),
                    );
            }
            Output::Ran { shown, note } => {
                let session = self.core.sessions.at_mut(at);
                let view = super::view::opened(
                    &mut self.views,
                    session,
                    &self.ui.paint,
                    self.ui.show_thinking,
                );
                self.ui.say_ran(session, view, &shown, &note);
            }
            Output::Compacted(report) => {
                self.draw_agent(request.session, agent::Event::Compacted(report));
            }
        }
    }
}
