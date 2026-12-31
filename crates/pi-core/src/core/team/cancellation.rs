//! Stop at the point the person asks. A late completion still returns its
//! transcript to the session, but cannot restart the team or pause a new task.
use super::{Core, Event};
use crate::execution::Request;
use crate::input::{Step, notice};
use ::execution::channel::{Outcome, Response};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Scope {
    Run { at: usize, unsend: bool },
    Session(usize),
    All,
    Reset,
    Shutdown,
}

#[derive(Default)]
struct Stopped {
    runs: usize,
    queued: Vec<Request>,
    handoffs: bool,
}

impl Core {
    fn cancel_work(&mut self, scope: Scope) -> Stopped {
        let mut stopped = Stopped::default();
        let mut effects = Vec::new();
        let targets = match scope {
            Scope::Run { at, .. } | Scope::Session(at) => at..at + 1,
            Scope::All | Scope::Reset | Scope::Shutdown => {
                stopped.handoffs = self.team.schedule.pause();
                0..self.sessions.len()
            }
        };
        let unsend = matches!(scope, Scope::Run { unsend: true, .. });
        for at in targets {
            let tracked = self.team.schedule.run_for(self.sessions[at].id());
            if matches!(scope, Scope::Run { .. } | Scope::Session(_))
                && (tracked.is_some() || self.team_participant(at))
            {
                stopped.handoffs = self.team.schedule.pause();
            }

            // Reset replaces the selected session and releases the other
            // members. A solo run already in progress stays with its owner.
            let session = self.sessions.at_mut(at);
            if (scope != Scope::Reset || tracked.is_some()) && session.stop(unsend) {
                stopped.runs += 1;
                if let Some(request) = tracked {
                    effects.extend(self.team.apply(Event::RunStopped {
                        request,
                        record: !unsend && scope != Scope::Reset,
                    }));
                }
            }
            if !matches!(scope, Scope::Run { .. }) {
                let team_only = scope == Scope::Reset && at != self.sessions.front();
                self.sessions[at]
                    .queue()
                    .lock()
                    .cancel(team_only, &mut stopped.queued);
            }
        }
        if scope != Scope::Reset {
            if stopped.handoffs {
                let note = if scope == Scope::Shutdown {
                    "pending handoffs cancelled on shutdown"
                } else {
                    "pending handoffs cancelled"
                };
                effects.extend(self.team.apply(Event::System(note.into())));
            }
            effects.extend(self.team.apply(Event::RemoveWithdrawn));
        }
        self.execute_team_effects(effects);
        if scope != Scope::Shutdown
            && let Some(table) = &self.executions
        {
            for &request in &stopped.queued {
                crate::driver::tell_operation(
                    table,
                    request,
                    Response::Finished {
                        text: String::new(),
                        outcome: Outcome::Stopped("cancelled before execution".into()),
                    },
                );
            }
        }
        stopped
    }

    /// An execution can interrupt its own turn without cancelling other submissions.
    pub(crate) fn interrupt_run(&mut self, at: usize) -> bool {
        self.cancel_work(Scope::Run { at, unsend: false }).runs != 0
    }

    /// Taking back one prompt leaves the rest of the queue alone.
    pub fn stop_current(&mut self, unsend: bool) -> bool {
        let at = self.sessions.front();
        let stopped = self.cancel_work(if unsend {
            Scope::Run { at, unsend }
        } else {
            Scope::Session(at)
        });
        stopped.runs != 0 || stopped.handoffs || !stopped.queued.is_empty()
    }

    pub(super) fn cancel_for_reset(&mut self) {
        self.cancel_work(Scope::Reset);
    }

    pub(crate) fn cancel_for_shutdown(&mut self) -> Vec<Request> {
        self.cancel_work(Scope::Shutdown).queued
    }

    pub(in crate::core) fn stop_session_step(&mut self, args: Vec<&str>) -> Step {
        let scope = match args.as_slice() {
            [] => Scope::Session(self.sessions.front()),
            ["all"] => Scope::All,
            [name] => {
                let role = name.strip_prefix('@').unwrap_or(name);
                let member = self.team.member(role);
                let Some(at) = self.sessions.iter().position(|s| {
                    s.id() == *name
                        || member.map_or_else(
                            || s.role().as_deref() == Some(role),
                            |m| m.session == s.id(),
                        )
                }) else {
                    return Step::Notice(format!("no open session named {name}"));
                };
                Scope::Session(at)
            }
            _ => return Step::Notice("usage: /session stop [all|@role]".into()),
        };
        let stopped = self.cancel_work(scope);
        let mut notes = Vec::new();
        if stopped.runs > 0 {
            notes.push(format!("stopping {} session(s)", stopped.runs));
        }
        if !stopped.queued.is_empty() {
            notes.push(format!(
                "cancelled {} queued operation(s)",
                stopped.queued.len()
            ));
        }
        if stopped.handoffs {
            notes.push("cancelled pending handoffs".into());
        }
        if notes.is_empty() {
            notes.push("nothing running or queued".into());
        }
        Step::Notice(notice(notes))
    }
}
