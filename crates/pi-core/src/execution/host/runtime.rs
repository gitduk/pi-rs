//! The host event loop owns executions and advances every live conversation.

use super::{Deferred, Settlement};
use crate::core::Core;
use crate::driver::background::{Commands, Table};
use crate::execution::{Done, Kind, Request};
use agent::session::{Entry, EntryId};
use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::task::Poll;
use tokio::task::{Id, JoinError, JoinSet};

pub struct Runtime {
    tasks: JoinSet<Done>,
    owners: HashMap<Id, Owner>,
    events: VecDeque<Event>,
    completed: Option<Done>,
    fallback: Arc<Table>,
    pub(super) closing: bool,
    next_session: usize,
    // A title written off the run, waiting for the loop to file it: the
    // session's row has one writer, and this is where it writes.
    titles: tokio::sync::mpsc::UnboundedSender<crate::core::title::Titled>,
    titled: tokio::sync::mpsc::UnboundedReceiver<crate::core::title::Titled>,
    // Peer `(source_session, event_id)` to notify if an execution started by `tell` fails/stops.
    pub(super) peer_senders: HashMap<u64, (String, String)>,
    team_tx: tokio::sync::mpsc::UnboundedSender<crate::core::team::TeamRequest>,
    team_rx: tokio::sync::mpsc::UnboundedReceiver<crate::core::team::TeamRequest>,
    pub(crate) team_bridge_enabled: bool,
}

impl Default for Runtime {
    fn default() -> Self {
        let (titles, titled) = tokio::sync::mpsc::unbounded_channel();
        let (team_tx, team_rx) = tokio::sync::mpsc::unbounded_channel();
        Self {
            tasks: JoinSet::default(),
            owners: HashMap::default(),
            events: VecDeque::default(),
            completed: None,
            fallback: Arc::default(),
            closing: false,
            next_session: 0,
            titles,
            titled,
            peer_senders: HashMap::default(),
            team_tx,
            team_rx,
            team_bridge_enabled: false,
        }
    }
}

struct Owner {
    request: Request,
    kind: TaskKind,
}

enum TaskKind {
    Model,
    Bash,
    Compact,
}

pub struct Started {
    pub notices: Vec<String>,
    pub reconfigured: bool,
    pub request: Request,
    pub message: Arc<message::Message>,
    pub input: EntryId,
    pub entries: Vec<Entry>,
    pub line: Option<String>,
}

pub enum Event {
    Activity,
    Started(Started),
    Agent { session: u64, event: agent::Event },
    Settled(Settlement),
    Deferred(Deferred),
    Rejected { request: Request, message: String },
    Stopping { session: u64 },
}

impl Runtime {
    /// Where a title written off the run is handed back to the loop.
    pub(crate) fn titles(&self) -> tokio::sync::mpsc::UnboundedSender<crate::core::title::Titled> {
        self.titles.clone()
    }

    pub(crate) fn team_bridge(&self) -> Option<crate::core::team::TeamBridge> {
        self.team_bridge_enabled
            .then(|| crate::core::team::TeamBridge(self.team_tx.clone()))
    }

    fn spawn(&mut self, owner: Owner, future: impl Future<Output = Done> + Send + 'static) {
        let id = self.tasks.spawn(future).id();
        self.owners.insert(id, owner);
    }

    fn complete(&mut self, result: Result<(Id, Done), JoinError>) {
        let id = match &result {
            Ok((id, _)) => *id,
            Err(error) => error.id(),
        };
        let owner = self
            .owners
            .remove(&id)
            .expect("every execution has its original owner");
        self.completed = Some(match result {
            Ok((_, done)) => done,
            Err(error) => {
                tracing::error!(target:"pi::session",request=owner.request.id,session=owner.request.session,%error,"execution task exited unexpectedly");
                let kind = match owner.kind {
                    TaskKind::Model => Kind::Turn,
                    TaskKind::Bash => Kind::Bash { lines: Vec::new() },
                    TaskKind::Compact => Kind::Compact(None),
                };
                Done {
                    request: owner.request,
                    kind,
                    ran: None,
                }
            }
        });
    }
}

impl Core {
    fn execution_table(&self) -> Arc<Table> {
        self.executions
            .clone()
            .unwrap_or_else(|| self.runtime.fallback.clone())
    }

    pub fn start_model(
        &mut self,
        input: super::super::messages::AdmittedInput,
        request: Request,
    ) -> Result<Started, String> {
        if self.runtime.closing {
            return Err("host is stopping".into());
        }
        let at = self
            .position_of(request.session)
            .ok_or("session is no longer open")?;
        if !self.sessions[at].ready_for_input() || !input.is_next() {
            return Err("input is not ready to run".into());
        }
        if input.message().session().as_str() != self.sessions[at].id() {
            return Err("input belongs to a different session".into());
        }
        let previous = self.sessions[at].session().map_or(0, |s| s.entries().len());
        let (notices, reconfigured) = self.prepare_model_session(at);
        self.check_approval(at)?;
        // Reloading the recipient's preset may have expanded its permissions
        // since the handoff was queued.
        if let Some(limits) = &input.handoff_limits
            && !limits.permits(self.sessions[at].resolved())
        {
            let why = format!(
                "{} — recipient permissions changed. Please assign the task.",
                pi_store::text::clip(&input.prompt().text, 160)
            );
            self.team_event(crate::core::team::Event::System(why.clone()));
            return Err(why);
        }
        // The question this session opened with is what a row names it by
        // until someone names it: the model gets one go at a better line, on
        // the connection this turn ended up with. Only a person's own words
        // count — a program's input names nothing, and a session opened by one
        // would otherwise be called "automatic input" forever.
        let asked_by_person = matches!(
            input.message().kind(),
            message::Kind::Request(message::Request::ToModel(message::InputKind::User))
        );
        if asked_by_person && previous == 0 {
            self.start_title(at, input.prompt().shown_text().to_owned());
        }
        let peer_sender = matches!(request.origin, crate::driver::Origin::Message(_))
            .then(|| crate::execution::messages::peer_reply_target(input.message()))
            .flatten();
        let mut entries = self.sessions[at]
            .session()
            .map(|session| session.entries()[previous..].to_vec())
            .unwrap_or_default();
        let table = self.execution_table();
        let retry = self.sessions[at].resolved().retry;
        let scope = input.team_scope().cloned();
        if let Some(scope) = &scope
            && (!self.team_participant(at) || scope.role != self.sessions[at].role())
        {
            return Err("team recipient changed before execution".into());
        }
        let opened = super::prepare(
            self.sessions.at_mut(at),
            input,
            request,
            &self.store,
            table,
            retry,
        )?;
        if let Some(scope) = scope {
            self.team_event(crate::core::team::Event::TurnStarted {
                request: request.id,
                session: self.sessions[at].id().to_owned(),
                role: scope.role,
            });
        }
        let message = opened.run.message();
        entries.extend(opened.entries);
        if let Some(peer_sender) = peer_sender {
            self.runtime.peer_senders.insert(request.id, peer_sender);
        }
        self.runtime.spawn(
            Owner {
                request,
                kind: TaskKind::Model,
            },
            opened.run.run(),
        );
        Ok(Started {
            notices,
            reconfigured,
            request,
            message,
            input: opened.input,
            entries,
            line: None,
        })
    }

    fn prepare_model_session(&mut self, at: usize) -> (Vec<String>, bool) {
        let refreshed = self.refresh_config_at(at);
        let reconfigured = refreshed.is_some();
        let mut notices = refreshed.unwrap_or_default();
        notices.extend(self.refresh_prompt_files_at(at).unwrap_or_default());
        if let Some(note) = self.sessions[at].drift() {
            self.sessions.at_mut(at).push_note(&note);
        }
        (notices, reconfigured)
    }

    pub fn start_bash(&mut self, request: Request, command: String) -> Result<(), String> {
        if self.runtime.closing {
            return Err("host is stopping".into());
        }
        let at = self
            .position_of(request.session)
            .ok_or("session is no longer open")?;
        let table = self.execution_table();
        let session = self.sessions.at_mut(at);
        if !session.ready_for_input() {
            return Err("session is not ready to run".into());
        }
        let chat = session
            .take_session()
            .ok_or("session transcript is unavailable")?;
        let cancel = session.ctx().cancel.child_token();
        let ctx = session.ctx_for(cancel.clone());
        let checkpoints = pi_store::session::checkpoints::Checkpoints::new(
            &self.store.session_dir(session.root(), session.id()),
            session.root().to_path_buf(),
        );
        session.begin_for(request, cancel);
        let shell = pi_tools::bash::Bash::new(Arc::new(Commands::new(table)));
        self.runtime.spawn(
            Owner {
                request,
                kind: TaskKind::Bash,
            },
            crate::execution::bash(request, chat, ctx, command, shell, checkpoints),
        );
        Ok(())
    }

    pub fn start_compact(&mut self, request: Request, focus: Option<String>) -> Result<(), String> {
        if self.runtime.closing {
            return Err("host is stopping".into());
        }
        let at = self
            .position_of(request.session)
            .ok_or("session is no longer open")?;
        self.check_approval(at)?;
        let session = self.sessions.at_mut(at);
        if !session.ready_for_input() {
            return Err("session is not ready to run".into());
        }
        let chat = session
            .take_session()
            .ok_or("session transcript is unavailable")?;
        let cancel = session.ctx().cancel.child_token();
        let agent = session.agent().clone();
        let session_id = Some(session.id().to_owned());
        let tx = session.sender().clone();
        session.begin_for(request, cancel.clone());
        self.runtime.spawn(
            Owner {
                request,
                kind: TaskKind::Compact,
            },
            crate::execution::compact(request, chat, agent, tx, focus, session_id, cancel),
        );
        Ok(())
    }

    fn advance_inputs(&mut self) {
        if self.runtime.closing {
            return;
        }
        let deferred = self.admit_background_results();
        self.runtime
            .events
            .extend(deferred.into_iter().map(Event::Deferred));
        let published = self.advance_handoffs();
        for queued in self.take_ready_inputs() {
            let crate::execution::queue::Pending::Prompt(input) = queued.input else {
                unreachable!("model input selection")
            };
            let note = self.position_of(queued.request.session).and_then(|at| {
                let session = self.sessions.at_mut(at);
                if queued.note.is_empty() {
                    return None;
                }
                session.push_note(&queued.note)?;
                session.session()?.entries().last().cloned()
            });
            let event = match self.start_model(input, queued.request) {
                Ok(mut started) => {
                    if let Some(note) = note {
                        started.entries.insert(0, note);
                    }
                    started.line = queued.line;
                    Event::Started(started)
                }
                Err(message) => Event::Rejected {
                    request: queued.request,
                    message,
                },
            };
            self.runtime.events.push_back(event);
        }
        if published && self.runtime.events.is_empty() {
            self.runtime.events.push_back(Event::Activity);
        }
    }

    pub fn interrupt_session(&mut self, scope: &::execution::background::Scope) -> Option<u64> {
        let at = match &scope.owner {
            Some(owner) => self
                .sessions
                .iter()
                .position(|session| session.id() == owner.session),
            None => self.session_at(&scope.root),
        }?;
        self.interrupt_run(at).then(|| self.sessions[at].token())
    }

    /// Stop admission before cancellation, so completion cannot launch another run.
    pub fn stop_runtime(&mut self) -> Vec<Request> {
        if !self.runtime.closing {
            tracing::info!(target:"pi::session",executions=self.runtime.owners.len(),"host stopping");
            self.runtime.closing = true;
        }
        for session in self.sessions.all_mut() {
            session.close_inputs();
            if let Some(services) = &self.services {
                services.unbind(session.id());
            }
        }
        self.cancel_for_shutdown()
    }

    pub fn finish_runtime_shutdown(&mut self, why: &str) {
        let table = self.execution_table();
        for session in self.sessions.all_mut() {
            let stopped = table.stop_running(session.root(), why);
            if !stopped.is_empty() {
                session.push_note(&format!("{why} pi stopped running background commands {} during shutdown. They did not finish normally; their results will not be reported.",stopped.join(", ")));
            }
        }
        self.save_filed();
    }

    /// Join background cleanup before the final transcript flush.
    pub async fn wait_background_shutdown(&mut self) {
        self.execution_table().wait_tasks().await;
        self.save_filed();
    }

    pub fn runtime_busy(&self) -> bool {
        !self.runtime.owners.is_empty() || self.runtime.completed.is_some()
    }

    fn record_agent(&mut self, session: u64, event: agent::Event) -> Event {
        if let Some(at) = self.position_of(session) {
            self.sessions.at_mut(at).note(&event);
        }
        Event::Agent { session, event }
    }

    /// Drain live events without moving execution ownership to a consumer.
    pub fn try_agent_event(&mut self) -> Option<Event> {
        // A queued start must reach the consumer before any event from its run.
        if !self.runtime.events.is_empty() {
            return None;
        }
        let count = self.sessions.len();
        for offset in 0..count {
            let at = (self.runtime.next_session + offset) % count;
            let session = self.sessions.at_mut(at);
            if let Ok(event) = session.inbox().try_recv() {
                let token = session.token();
                self.runtime.next_session = (at + 1) % count;
                return Some(self.record_agent(token, event));
            }
        }
        None
    }

    /// Cancel-safe host loop. State changes commit before an event is returned.
    pub async fn next_runtime_event(&mut self) -> Event {
        loop {
            if let Some(done) = &self.runtime.completed {
                if let Some(at) = self.position_of(done.request.session) {
                    let session = self.sessions.at_mut(at);
                    if let Ok(event) = session.inbox().try_recv() {
                        let token = session.token();
                        return self.record_agent(token, event);
                    }
                }
                let done = self.runtime.completed.take().expect("completed execution");
                return Event::Settled(self.settle_execution(done));
            }
            if let Some(event) = self.runtime.events.pop_front() {
                return event;
            }
            let table = self.execution_table();
            while let Ok(req) = self.runtime.team_rx.try_recv() {
                self.handle_team_request(req);
            }
            for scope in table.take_interrupts() {
                if let Some(session) = self.interrupt_session(&scope) {
                    self.runtime.events.push_back(Event::Stopping { session });
                }
            }
            table.relay_progress();
            self.advance_inputs();
            if let Some(event) = self.runtime.events.pop_front() {
                return event;
            }
            if let Some(result) = self.runtime.tasks.try_join_next_with_id() {
                self.runtime.complete(result);
                continue;
            }
            if let Some(event) = self.try_agent_event() {
                return event;
            }
            let due = table.progress_due();
            let sessions = &mut self.sessions;
            tokio::select! {
                Some(result) = self.runtime.tasks.join_next_with_id(), if !self.runtime.owners.is_empty() => self.runtime.complete(result),
                (session,event) = std::future::poll_fn(|cx| {
                    for session in sessions.all_mut() {
                        if let Poll::Ready(Some(event)) = session.inbox().poll_recv(cx) {return Poll::Ready((session.token(),event));}
                    }
                    Poll::Pending
                }) => return self.record_agent(session,event),
                Some(titled) = self.runtime.titled.recv() => {
                    self.land_title(titled);
                    return Event::Activity;
                }
                Some(req) = self.runtime.team_rx.recv() => {
                    self.handle_team_request(req);
                    return Event::Activity;
                }
                () = table.changed().notified() => return Event::Activity,
                () = tokio::time::sleep_until(due.unwrap_or_else(tokio::time::Instant::now)), if due.is_some() => {},
            }
        }
    }

    #[cfg(any(test, feature = "testing"))]
    pub fn fixture_completion(&mut self, done: Done) {
        let kind = match done.kind {
            Kind::Turn => TaskKind::Model,
            Kind::Bash { .. } | Kind::BashBackground { .. } => TaskKind::Bash,
            Kind::Compact(_) => TaskKind::Compact,
        };
        self.runtime.spawn(
            Owner {
                request: done.request,
                kind,
            },
            async move { done },
        );
    }
}
