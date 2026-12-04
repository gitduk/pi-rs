//! Admit automatic inputs for every idle session, without a selected-session policy.

use crate::core::{Core, session::Session};
use crate::driver::{Origin, background::Table};
use crate::execution::{
    Request,
    queue::{Pending, Queued},
};
use std::sync::Arc;

pub struct Deferred {
    pub session: u64,
    pub message: String,
}

impl Core {
    /// At most one completion per session per pass, queued in admission order.
    pub fn admit_background_results(&self) -> Vec<Deferred> {
        let Some(table) = &self.executions else {
            return Vec::new();
        };
        self.sessions
            .all()
            .iter()
            .filter_map(|session| admit(session, table))
            .collect()
    }
}

pub(super) fn admit(session: &Session, table: &Arc<Table>) -> Option<Deferred> {
    // A run holds the transcript but still reads what queues behind it.
    if session.session().is_none() && !session.is_running() {
        return None;
    }
    let delivery = table.claim_result(session.root(), session.id())?;
    let admitted = session
        .messages()
        .admit_wire(delivery.message(session.messages().session()));
    let input = match admitted {
        Ok(crate::execution::messages::Admission::Accepted(input)) => input.presentation(
            delivery.due.label.clone(),
            delivery.due.note_for(session.ctx()),
        ),
        Ok(crate::execution::messages::Admission::Existing { .. }) => {
            delivery.commit();
            return None;
        }
        Err(error) => {
            let message = error.to_string();
            return delivery.refused(&message).then_some(Deferred {
                session: session.token(),
                message,
            });
        }
    };
    if delivery.commit() {
        session.queue().push(Queued {
            input: Pending::Prompt(input),
            request: Request::new(Origin::Background, session.token()),
            line: None,
            note: String::new(),
        });
    }
    None
}
