use super::*;
use crate::core::{Core, director, latest_turn_summary};
use crate::driver::Origin;
use crate::execution::messages::{Admission, new_id};
use tokio_util::sync::CancellationToken;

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
}

const MAX_AUTO_HANDOFFS: usize = 6;
const MAX_CONSECUTIVE: usize = 3;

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

    pub(super) fn run_for(&self, id: &str) -> Option<u64> {
        self.running
            .iter()
            .find_map(|(&request, sender)| (sender.session_id() == Some(id)).then_some(request))
    }

    pub(super) fn can_consult(&self) -> bool {
        !self.paused && self.running.is_empty()
    }

    pub(super) fn sender(&self, id: &str) -> Option<&TeamSender> {
        self.running
            .values()
            .find(|sender| sender.session_id() == Some(id))
    }

    pub(super) fn finish(&mut self, request: u64) -> Option<TeamSender> {
        self.running.remove(&request)
    }
}

impl Team {
    pub(crate) fn forget_request(&mut self, request: u64) {
        self.schedule.finish(request);
    }

    pub(crate) fn started(&mut self, request: u64, session: &str, role: Option<String>) {
        self.schedule.invalidate();
        self.schedule.running.insert(
            request,
            TeamSender::Member {
                session: session.to_owned(),
                role,
            },
        );
    }

    pub(super) fn decide(&mut self, said: director::Said) -> Effect {
        if self.schedule.pending.as_ref().map(|(ticket, _)| ticket) != Some(&said.ticket) {
            return Effect::None;
        }
        self.schedule.invalidate();
        let role = match said.result {
            Ok(Some(pick)) => pick.role,
            Ok(None) => return Effect::None,
            Err(why) => {
                self.system(format!("director unavailable — {why}"));
                return Effect::Persist;
            }
        };
        if !self.schedule.can_consult() || self.member(&role).is_none() {
            return Effect::None;
        }
        let (previous, n) = &self.schedule.consecutive;
        if self.schedule.hops >= MAX_AUTO_HANDOFFS || (previous == &role && *n >= MAX_CONSECUTIVE) {
            self.schedule.pause();
            self.system("director paused — say who runs next".into());
            return Effect::Persist;
        }
        Effect::Wake(role)
    }

    fn woke(&mut self, role: &str) {
        let (previous, n) = &mut self.schedule.consecutive;
        *n = if previous == role { *n + 1 } else { 1 };
        *previous = role.to_owned();
        self.schedule.hops += 1;
    }
}

impl Core {
    pub(crate) fn finish_team_turn(&mut self, at: usize, request: u64, ended: &Ended) {
        if !self.team.schedule.running.contains_key(&request) {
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
        self.team_event(Event::Finished {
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
        let default = &self.sessions[self.default_recipient()];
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
            .members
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
            .entries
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
        let named = self.team.schedule.named.as_deref().map(redact);
        let asking = director::Asking {
            members,
            feed,
            named,
        };
        // A single-use ticket is invalidated by every change to the feed,
        // roster or execution state, even if sequence numbers are reused.
        let ticket = pi_store::session::new_id();
        let cancel = CancellationToken::new();
        self.team.schedule.pending = Some((ticket.clone(), cancel.clone()));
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

    pub(super) fn wake_member(&mut self, role: &str) {
        let Some(member) = self.team.member(role) else {
            return;
        };
        let Some(at) = self.sessions.iter().position(|s| s.id() == member.session) else {
            return;
        };
        let session = &self.sessions[at];
        if session.is_running() || !session.queue().is_empty() {
            return;
        }
        let trigger = serde_json::json!({
            "source": self.team.id,
            "reason": "director",
            "event": new_id().as_str(),
        });
        match self.enqueue_peer_wire(at, "You are next in the team chat.\n".into(), trigger) {
            Ok(()) => self.team.woke(role),
            Err(why) => self.team.system(format!("could not wake @{role}: {why}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
        team.schedule.pending = Some(("pending".into(), cancel.clone()));
        assert!(team.schedule.pause());
        assert!(cancel.is_cancelled());
        assert!(matches!(team.apply(pick()), Effect::None));
        team.schedule.pending = Some(("pending".into(), CancellationToken::new()));
        team.apply(Event::UserMessage {
            audience: &Audience::Default,
            body: "new task".into(),
        });
        assert!(matches!(team.apply(pick()), Effect::None));
        for _ in 0..MAX_CONSECUTIVE {
            team.schedule.pending = Some(("pending".into(), CancellationToken::new()));
            assert!(matches!(team.apply(pick()), Effect::Wake(_)));
            assert!(matches!(team.apply(pick()), Effect::None));
            team.woke("qa");
        }
        team.schedule.pending = Some(("pending".into(), CancellationToken::new()));
        assert!(matches!(team.apply(pick()), Effect::Persist));
        assert!(team.schedule.paused);
    }
}
