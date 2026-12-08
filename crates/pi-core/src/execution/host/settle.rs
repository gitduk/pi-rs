//! Return executions to their owning conversation before rendering their outcome.

use crate::core::Core;
use crate::driver::Ended;
use crate::execution::{Completion, Done, Kind, Request, RunError, RunResult};

pub enum Settlement {
    Ignored,
    Removed(Option<Completion>),
    Returned(Returned),
}

pub struct Returned {
    pub session: usize,
    pub request: Request,
    pub kind: Kind,
    pub result: RunResult,
    pub ended: Ended,
    pub unsend: bool,
    pub returned: bool,
    pub recovery: Recovery,
}

pub enum Recovery {
    Unneeded,
    Restored,
    Failed(String),
}

impl Returned {
    pub fn completion(&self) -> Option<Completion> {
        super::super::operation_completion(self.request, &self.kind, Some(&self.result))
    }
}

impl Core {
    /// Restore ownership and persist state without consulting the selected session.
    pub fn settle_execution(&mut self, done: Done) -> Settlement {
        let peer_sender = self.runtime.peer_senders.remove(&done.request.id);
        let Some(at) = self.position_of(done.request.session) else {
            return Settlement::Removed(done.completion());
        };
        if !self.sessions[at].accepts_completion(done.request) {
            tracing::warn!(target:"pi::session",request=done.request.id,session=done.request.session,"ignored stale execution completion");
            return Settlement::Ignored;
        }
        let unsend = self.sessions.at_mut(at).finish();
        let ended = if unsend { Ended::Unsent } else { done.ended() };
        let Done { request, kind, ran } = done;
        let returned = ran.is_some();
        let (result, recovery) = match ran {
            Some((session, result)) => {
                self.sessions.at_mut(at).return_session(session);
                (result, Recovery::Unneeded)
            }
            None => {
                let session = &self.sessions[at];
                let path = self.store.path_of(session.root(), session.id());
                let recovery = match pi_store::session::Store::read(&path) {
                    Ok(stored) => {
                        self.sessions
                            .at_mut(at)
                            .return_session(stored.into_session());
                        tracing::info!(target:"pi::session",request=request.id,session=request.session,"execution recovered from archive");
                        Recovery::Restored
                    }
                    Err(error) => {
                        let why = format!("{error:#}");
                        tracing::warn!(target:"pi::session",request=request.id,session=request.session,%why,"execution archive unavailable");
                        Recovery::Failed(why)
                    }
                };
                (Err(RunError::Crashed), recovery)
            }
        };
        // A compaction's summary call is the session's spend, not the number
        // of the turn that ran last: counted past, so the row keeps saying
        // what that turn cost.
        if matches!(kind, Kind::Compact(_)) {
            self.sessions.at_mut(at).pass_by_spend();
        }
        let persist = match kind {
            Kind::Turn | Kind::Bash { .. } | Kind::BashBackground { .. } => true,
            Kind::Compact(report) => report.is_some(),
        };
        let turn = matches!(kind, Kind::Turn);
        if turn {
            self.record_team_turn(at, &ended);
            // A stop is the person saying "not now": the chain ends here, or
            // the director picks the same member straight back up. Nothing else
            // wakes a member: where a name sits in the text is not a rule.
            if !matches!(ended, Ended::Stopped) {
                self.ask_director(None);
            }
        }
        if persist && !matches!(recovery, Recovery::Failed(_)) {
            self.save_session_behind(at);
            if self.naming && turn {
                self.save_team_behind();
            }
        }
        match &ended {
            Ended::Done => {
                tracing::info!(target:"pi::session",request=request.id,session=request.session,"execution ended")
            }
            Ended::Stopped => {
                tracing::info!(target:"pi::session",request=request.id,session=request.session,"execution stopped")
            }
            Ended::Unsent => {
                tracing::info!(target:"pi::session",request=request.id,session=request.session,"execution unsent")
            }
            Ended::Failed(why) => {
                tracing::warn!(target:"pi::session",request=request.id,session=request.session,%why,"execution failed")
            }
        }
        if let Some((source, event)) = peer_sender
            && !self.runtime.closing
            && matches!(ended, Ended::Failed(_) | Ended::Stopped)
        {
            self.notice_delivery_failure(at, &source, &event, &ended);
        }
        Settlement::Returned(Returned {
            session: at,
            request,
            kind,
            result,
            ended,
            unsend,
            returned,
            recovery,
        })
    }

    /// Tell the peer that handed this turn off that it never finished.
    fn notice_delivery_failure(&mut self, at: usize, source: &str, event: &str, ended: &Ended) {
        if self.services.is_none() {
            return;
        }
        let my_id = self.sessions[at].id().to_string();
        if source == my_id {
            return;
        }
        let who = match self.sessions[at].role() {
            Some(role) => format!("@{role} ({my_id})"),
            None => my_id.clone(),
        };
        let notice = match ended {
            Ended::Stopped => format!("{who} was stopped before finishing event `{event}`"),
            Ended::Failed(why) => format!("{who} failed before finishing event `{event}`: {why}"),
            _ => unreachable!(),
        };
        if let Some(source_at) = self.sessions.iter().position(|s| s.id() == source) {
            if let Err(why) = self.notify_local_peer_failure(source_at, &my_id, event, notice) {
                tracing::warn!(
                    target: "pi::session",
                    %source,
                    %event,
                    %why,
                    "local delivery failure notice failed"
                );
            }
            return;
        }
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let (source, event) = (source.to_string(), event.to_string());
        handle.spawn(async move {
            if let Err(why) = crate::driver::services::tell(
                &source,
                &notice,
                &my_id,
                "delivery failure",
                Some(&event),
            )
            .await
            {
                tracing::warn!(
                    target: "pi::session",
                    %source,
                    %event,
                    %why,
                    "delivery failure notice failed"
                );
            }
        });
    }
}
