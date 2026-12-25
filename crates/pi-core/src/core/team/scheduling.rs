//! Pure scheduling state (in-flight turns, director ticket, pause and handoff
//! limits) plus the host adapter that runs the director and wakes members.

use super::{Event, TeamSender};
use crate::core::{Core, director, latest_turn_summary};
use crate::driver::{Ended, Origin};
use crate::execution::messages::{Admission, new_id};
use crate::input::mentions::Audience;
use std::collections::HashMap;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

const MAX_AUTO_HANDOFFS: usize = 6;
const MAX_CONSECUTIVE: usize = 3;

pub(super) enum Decision {
    Ignore,
    System(String),
    Wake(String),
}

#[derive(Default, Debug, Clone)]
pub(super) struct Schedule {
    running: HashMap<u64, TeamSender>,
    pending: Option<(String, CancellationToken)>,
    paused: bool,
    hops: usize,
    consecutive: (String, usize),
    named: Option<String>,
}

impl Schedule {
    pub(super) fn invalidate(&mut self) -> bool {
        let Some((_, cancel)) = self.pending.take() else {
            return false;
        };
        cancel.cancel();
        true
    }

    pub(super) fn human(&mut self, audience: &Audience) {
        self.invalidate();
        self.named = match audience {
            Audience::Roles(roles) if roles.len() == 1 => Some(roles[0].clone()),
            _ => None,
        };
        self.paused = false;
        self.hops = 0;
        self.consecutive = Default::default();
    }

    pub(super) fn pause(&mut self) -> bool {
        self.paused = true;
        self.invalidate()
    }

    pub(super) fn started(&mut self, request: u64, sender: TeamSender) {
        self.invalidate();
        self.running.insert(request, sender);
    }

    fn is_running(&self, request: u64) -> bool {
        self.running.contains_key(&request)
    }

    pub(super) fn run_for(&self, id: &str) -> Option<u64> {
        self.running
            .iter()
            .find_map(|(&request, sender)| (sender.session_id() == Some(id)).then_some(request))
    }

    pub(super) fn can_consult(&self) -> bool {
        !self.paused && self.running.is_empty()
    }

    pub(super) fn finish(&mut self, request: u64) -> Option<TeamSender> {
        self.running.remove(&request)
    }

    fn named(&self) -> Option<&str> {
        self.named.as_deref()
    }

    fn set_pending(&mut self, ticket: String, cancel: CancellationToken) {
        self.pending = Some((ticket, cancel));
    }

    pub(super) fn decide(
        &mut self,
        said: director::Said,
        has_member: impl FnOnce(&str) -> bool,
    ) -> Decision {
        if self.pending.as_ref().map(|(ticket, _)| ticket) != Some(&said.ticket) {
            return Decision::Ignore;
        }
        self.invalidate();
        let role = match said.result {
            Ok(Some(pick)) => pick.role,
            Ok(None) => return Decision::Ignore,
            Err(why) => return Decision::System(format!("director unavailable — {why}")),
        };
        if !self.can_consult() || !has_member(&role) {
            return Decision::Ignore;
        }
        let (previous, n) = &self.consecutive;
        if self.hops >= MAX_AUTO_HANDOFFS || (previous == &role && *n >= MAX_CONSECUTIVE) {
            self.pause();
            return Decision::System("director paused — say who runs next".into());
        }
        Decision::Wake(role)
    }

    pub(super) fn woke(&mut self, role: &str) {
        let (previous, n) = &mut self.consecutive;
        *n = if previous == role { *n + 1 } else { 1 };
        *previous = role.to_owned();
        self.hops += 1;
    }
}

impl Core {
    pub(crate) fn notify_local_peer_failure(
        &mut self,
        source_at: usize,
        from_session: &str,
        event_id: &str,
        notice: String,
    ) -> Result<(), String> {
        let envelope = serde_json::json!({
            "source": from_session,
            "reason": "delivery failure",
            "event": event_id,
            "reply_to": event_id,
        });
        self.enqueue_peer_wire(source_at, notice, envelope)
    }

    fn enqueue_peer_wire(
        &mut self,
        at: usize,
        text: String,
        trigger: serde_json::Value,
    ) -> Result<(), String> {
        let messages = self.sessions[at].messages();
        let wire = message::WireMessage {
            id: new_id(),
            session: messages.session(),
            by: None,
            at: agent::session::now(),
            kind: message::WireKind::Request(message::Request::ToModel(
                message::InputKind::Automatic,
            )),
            body: vec![message::Block::Text(text), message::Block::Data(trigger)],
        };
        if let Admission::Accepted(input) = messages.admit_wire(wire).map_err(|e| e.to_string())? {
            self.queue_team_inputs([(at, input)], Origin::Message(0), None, None);
        }
        Ok(())
    }

    pub(crate) fn finish_team_turn(&mut self, at: usize, request: u64, ended: &Ended) {
        if !self.team.schedule.is_running(request) {
            return;
        }
        let session = &self.sessions[at];
        let (text, tools) = session
            .session()
            .filter(|_| matches!(ended, Ended::Done))
            .map(|chat| {
                let (text, tools) = latest_turn_summary(chat);
                (chat.restorations().redact(&text, &[]), tools)
            })
            .unwrap_or_default();
        self.team_event(Event::TurnFinished {
            request,
            ended,
            text,
            tools,
        });
    }

    pub fn set_director_reports(&mut self, reports: mpsc::UnboundedSender<director::Said>) {
        self.director_reports = Some(reports);
    }

    pub fn land_director(&mut self, said: director::Said) {
        self.team_event(Event::Decision(said));
    }

    pub(super) fn consult_director(&mut self) {
        let Some(tx) = &self.director_reports else {
            return;
        };
        let Some(at) = self.team_recipient() else {
            return;
        };
        let default = &self.sessions[at];
        let config = &default.environment().config;
        let Some(director) = &config.team_director else {
            return;
        };
        if self
            .team_sessions()
            .any(|s| s.is_running() || !s.queue().is_empty())
        {
            return;
        }
        let Some(cfg) = director.resolved() else {
            return;
        };
        let mut keys = config.connection_keys(default.agent().spec()).all;
        keys.retain(|key| !key.is_empty());
        let restorations = llm::mask::Restorations::default();
        let redact = |s: &str| restorations.redact(s, &keys);
        let members: Vec<_> = self
            .team
            .members()
            .iter()
            .filter_map(|m| {
                let session = self.sessions.iter().find(|s| s.id() == m.session)?;
                let role = &m.role;
                if role == "none" || redact(role) != *role {
                    return None;
                }
                let preset = session
                    .resolved()
                    .agents
                    .iter()
                    .find(|a| a.name == *role)
                    .map(|a| {
                        redact(&a.description)
                            .lines()
                            .next()
                            .unwrap_or_default()
                            .chars()
                            .take(120)
                            .collect()
                    });
                Some(director::Member {
                    role: role.clone(),
                    idle: true,
                    preset,
                })
            })
            .collect();
        if members.is_empty() {
            return;
        }
        let feed = self
            .team
            .entries()
            .iter()
            .rev()
            .take(director::FEED_TAIL)
            .rev()
            .map(|entry| {
                (
                    redact(&entry.sender.label()),
                    redact(&entry.text).chars().take(200).collect(),
                )
            })
            .collect();
        let named = self.team.schedule.named().map(redact);
        let asking = director::Asking {
            members,
            feed,
            named,
        };
        // A single-use ticket is invalidated by every change to the feed,
        // roster or execution state, even if sequence numbers are reused.
        let ticket = pi_store::session::new_id();
        let cancel = CancellationToken::new();
        self.team
            .schedule
            .set_pending(ticket.clone(), cancel.clone());
        let tx = tx.clone();
        tokio::spawn(async move {
            tokio::select! {
                biased;
                () = cancel.cancelled() => {}
                result = director::pick(&cfg, &asking) => {
                    let _ = tx.send(director::Said { ticket, result });
                }
            }
        });
    }

    fn member_at(&self, role: &str) -> Result<usize, String> {
        let member = self
            .team
            .member(role)
            .ok_or_else(|| format!("@{role} is not in this team"))?;
        self.sessions
            .iter()
            .position(|s| s.id() == member.session)
            .ok_or_else(|| format!("@{role} has no open session"))
    }

    fn enqueue_member_wire(&mut self, at: usize, reason: &str, text: String) -> Result<(), String> {
        let trigger = serde_json::json!({
            "source": self.team.id(),
            "reason": reason,
            "event": new_id().as_str(),
        });
        self.enqueue_peer_wire(at, text, trigger)
    }

    pub(super) fn wake_member(&mut self, role: &str) {
        let Ok(at) = self.member_at(role) else {
            return;
        };
        let session = &self.sessions[at];
        if session.is_running() || !session.queue().is_empty() {
            return;
        }
        match self.enqueue_member_wire(at, "director", "You are next in the team chat.\n".into()) {
            Ok(()) => self.team_event(Event::Woke(role.to_owned())),
            Err(why) => self.team_event(Event::System(format!("could not wake @{role}: {why}"))),
        };
    }

    /// Wake a member the person named, even when it is busy: the input waits
    /// for the next turn, or joins the one in flight. Its delivery carries the
    /// feed since the member's last turn.
    pub(super) fn wake_mentioned(&mut self, role: &str) -> Result<(), String> {
        let at = self.member_at(role)?;
        let text =
            "You were mentioned in the team chat. Read the team messages and continue your work.\n";
        self.enqueue_member_wire(at, "mention", text.into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::team::{Effect, Team, TeamMember};
    use std::path::PathBuf;

    #[test]
    fn a_decision_is_single_use_and_only_current_until_the_next_event() {
        let mut team = Team::new();
        team.apply(Event::Join(TeamMember {
            session: "q".into(),
            role: "qa".into(),
            workspace: PathBuf::new(),
        }));
        let pick = || {
            Event::Decision(director::Said {
                ticket: "pending".into(),
                result: Ok(Some(director::Pick {
                    role: "qa".into(),
                    confidence: 1.0,
                })),
            })
        };
        let cancel = CancellationToken::new();
        team.schedule.set_pending("pending".into(), cancel.clone());
        team.apply(Event::Pause);
        assert!(cancel.is_cancelled());
        assert!(team.apply(pick()).is_empty());

        team.schedule
            .set_pending("pending".into(), CancellationToken::new());
        team.apply(Event::UserMessage {
            audience: &Audience::Default,
            body: "new task".into(),
        });
        assert!(team.apply(pick()).is_empty());

        for _ in 0..MAX_CONSECUTIVE {
            team.schedule
                .set_pending("pending".into(), CancellationToken::new());
            let effects = team.apply(pick());
            assert!(matches!(effects.as_slice(), [Effect::WakeMember(_)]));
            assert!(team.apply(pick()).is_empty());
            team.apply(Event::Woke("qa".into()));
        }
        team.schedule
            .set_pending("pending".into(), CancellationToken::new());
        let effects = team.apply(pick());
        assert!(
            effects
                .iter()
                .any(|e| matches!(e, Effect::AppendFeed(_) | Effect::CompactFeed(_)))
        );
        assert!(!team.schedule.can_consult());
    }
}
