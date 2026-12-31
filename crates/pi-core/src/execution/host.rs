//! Preparing and saving model runs without a rendering or input frontend.

mod background;
mod runtime;
mod settle;
pub use background::Deferred;
pub use runtime::{Event, Runtime, Started};
pub use settle::{Recovery, Returned, Settlement};

use super::messages::AdmittedInput;
use super::{Done, Request, Turn};
use crate::core::session::{Save, Session};
use crate::driver::{Ended, background::Table};
use agent::session::{Entry, EntryId};
use std::sync::Arc;

/// A run owns the transcript and its captured save destination until completion.
#[must_use = "a prepared model run owns the session transcript"]
pub struct ModelRun {
    turn: Turn,
    save: Save,
}

/// Facts a frontend may use to bind its view before polling the execution.
pub struct Opened {
    pub input: EntryId,
    pub entries: Vec<Entry>,
    pub run: ModelRun,
}

/// Move one admitted request into execution on its original session.
pub fn prepare(
    session: &mut Session,
    input: AdmittedInput,
    request: Request,
    store: &pi_store::session::Store,
    executions: Arc<Table>,
    retry: agent::Retry,
) -> Result<Opened, String> {
    if request.session != session.token() || input.message().session().as_str() != session.id() {
        return Err("input belongs to a different session".into());
    }
    if !session.ready_for_input() || !input.is_next() {
        return Err("input is not ready to run".into());
    }
    let Some(mut chat) = session.take_session() else {
        input.reject(super::messages::Failure {
            code: "SESSION_UNAVAILABLE".into(),
            message: "session transcript is unavailable".into(),
        });
        return Err("session transcript is unavailable".into());
    };
    let (prompt, responder) = match input.start() {
        Ok(started) => started,
        Err(error) => {
            session.return_session(chat);
            return Err(error.to_string());
        }
    };
    let previous = chat.entries().len();
    let entry = chat.send(prompt);
    let entries = chat.entries()[previous..].to_vec();
    let cancel = session.ctx().cancel.child_token();
    let checkpoints = pi_store::session::checkpoints::Checkpoints::new(
        &store.session_dir(session.root(), session.id()),
        session.root().to_path_buf(),
    );
    let ctx = session
        .ctx_for(cancel.clone())
        .with_recorder(Arc::new(checkpoints.bind(entry.0)));
    let save = Save::of(session, store);
    let turn = Turn {
        responder,
        request,
        session: chat,
        agent: session.agent().clone(),
        ctx,
        events: session.sender().clone(),
        input: crate::driver::input::Input::new(
            session.root().to_path_buf(),
            executions,
            session.notes(),
        )
        .with_queue(session.queue().clone())
        .with_checkpoint(save.clone(), session.agent().meter.clone()),
        retry,
    };
    session.seed_meter();
    session.begin_for(request, cancel);
    tracing::info!(target: "pi::session", request = request.id, token = request.session, message_id = turn.responder.request().id().as_str(), session = session.id(), "model execution started");
    Ok(Opened {
        input: entry,
        entries,
        run: ModelRun { turn, save },
    })
}

impl ModelRun {
    pub fn request(&self) -> Request {
        self.turn.request
    }

    pub fn message(&self) -> Arc<message::Message> {
        self.turn.responder.request()
    }

    /// Save before returning the completion. Dropping a receiver cannot skip it.
    pub async fn run(self) -> Done {
        let Self { turn, save } = self;
        let messages = turn.responder.messages();
        let meter = turn.agent.meter.clone();
        let mut done = turn.run().await;
        let ended = done.ended();
        if let Some((session, _)) = &mut done.ran {
            match ended {
                Ended::Done | Ended::Unsent => {}
                Ended::Stopped => session.note_user_stop(),
                Ended::Failed(why) => session.note_failure(why),
            }
        }
        let snapshot = messages.snapshot();
        crate::core::saves::wait(move || {
            if let Some((session, _)) = &done.ran {
                let _ = save.write(session, &snapshot, meter.read());
            } else {
                // Preserve the last native archive when an execution unwinds.
                let _ = save.write_messages(&snapshot);
            }
            done
        })
        .await
        .expect("the transcript saver returns its completed execution")
    }
}

impl crate::core::Core {
    /// One eligible input per idle session. Selection does not depend on a frontend.
    pub fn take_ready_inputs(&self) -> Vec<super::queue::Queued> {
        ready(self.sessions.all())
    }
}

fn ready(sessions: &[Session]) -> Vec<super::queue::Queued> {
    sessions
        .iter()
        .filter(|session| session.ready_for_input())
        .filter_map(|session| session.queue().pop_ready())
        .collect()
}

#[cfg(test)]
mod tests;
