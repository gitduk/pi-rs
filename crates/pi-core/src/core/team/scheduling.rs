//! Pure scheduling state (in-flight turns, director ticket, pause and handoff
//! limits) plus the host adapter that runs the director and wakes members.

use super::{Event, HandoffLimits, TeamKind, TeamMember, TeamSender};
use crate::core::{Core, director, latest_turn_summary};
use crate::driver::{Ended, Origin};
use crate::execution::messages::{Admission, new_id};
use pi_store::text::{clip, collapsed};
use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

const MAX_AUTO_HANDOFFS: usize = 6;
const MAX_CONSECUTIVE: usize = 3;
const NEEDS_PERMISSION: &str = "the recipient needs broader permissions";

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Handoff {
    pub from: TeamSender,
    pub limits: Arc<HandoffLimits>,
    pub task: String,
    pub candidates: Vec<TeamMember>,
}

impl Handoff {
    pub(super) fn announcement(&self) -> String {
        format!(
            "{} requested {} — {}",
            self.from.label(),
            self.targets(),
            collapsed(&self.task)
        )
    }

    fn targets(&self) -> String {
        if self.candidates.is_empty() {
            return "a teammate".into();
        }
        crate::core::at_list(self.candidates.iter().map(|m| &m.role))
    }

    fn involves(&self, id: &str) -> bool {
        self.from.session_id() == Some(id) || self.candidates.iter().any(|m| m.session == id)
    }

    fn ask(&self, reason: &str) -> String {
        format!(
            "{} needs help assigning “{}” to {} — {reason}. Please assign the task.",
            self.from.label(),
            clip(&collapsed(&self.task), 100),
            self.targets()
        )
    }
}

#[derive(Debug, Clone)]
struct Pending {
    ticket: String,
    cancel: CancellationToken,
    handoff: Handoff,
}

#[derive(Debug, Clone)]
pub(super) struct Turn {
    pub sender: TeamSender,
    pub proposals: Vec<Handoff>,
}

#[derive(Default, Debug, Clone)]
pub(super) struct Schedule {
    pub(super) instruction: u64,
    running: HashMap<u64, Turn>,
    ready: VecDeque<Handoff>,
    pending: Option<Pending>,
    paused: bool,
    hops: usize,
    consecutive: (String, usize),
}

impl Schedule {
    pub(super) fn invalidate(&mut self) -> bool {
        self.cancel_where(|_| true)
    }

    // Invalidate even if the same session later rejoins with the same name.
    pub(super) fn member_changed(&mut self, id: &str) -> bool {
        self.cancel_where(|job| job.involves(id))
    }

    fn cancel_where(&mut self, affected: impl Fn(&Handoff) -> bool) -> bool {
        let mut cancelled = false;
        let mut keep = |job: &Handoff| {
            let remove = affected(job);
            cancelled |= remove;
            !remove
        };
        self.ready.retain(&mut keep);
        for turn in self.running.values_mut() {
            turn.proposals.retain(&mut keep);
        }
        if let Some(pending) = self.pending.take_if(|p| affected(&p.handoff)) {
            pending.cancel.cancel();
            return true;
        }
        cancelled
    }

    pub(super) fn human(&mut self) -> bool {
        self.instruction = self.instruction.wrapping_add(1);
        let cancelled = self.invalidate();
        self.paused = false;
        self.hops = 0;
        self.consecutive = Default::default();
        cancelled
    }

    pub(super) fn pause(&mut self) -> bool {
        self.paused = true;
        self.invalidate()
    }

    pub(super) fn started(&mut self, request: u64, sender: TeamSender) {
        self.running.insert(
            request,
            Turn {
                sender,
                proposals: Vec::new(),
            },
        );
    }

    pub(super) fn run_for(&self, id: &str) -> Option<u64> {
        self.running
            .iter()
            .find_map(|(&request, turn)| (turn.sender.session_id() == Some(id)).then_some(request))
    }

    pub(super) fn propose(&mut self, request: u64, handoff: Handoff) -> Result<(), String> {
        let turn = self
            .running
            .get_mut(&request)
            .ok_or("team turn has ended")?;
        if self.paused || turn.sender != handoff.from {
            return Err("handoff requires an active team turn with its original role".into());
        }
        let proposals = &mut turn.proposals;
        if !proposals.contains(&handoff) {
            if proposals.len() >= MAX_AUTO_HANDOFFS {
                return Err("too many handoffs in this turn".into());
            }
            proposals.push(handoff);
        }
        Ok(())
    }

    pub(super) fn finish(&mut self, request: u64) -> Option<Turn> {
        self.running.remove(&request)
    }

    pub(super) fn queue(&mut self, job: Handoff) {
        self.ready.push_back(job);
    }

    // Only successful turns release proposals. Leave active turns intact so
    // they can report their own tasks when they finish.
    fn take_excess(&mut self) -> VecDeque<Handoff> {
        if let Some(pending) = self.pending.take() {
            pending.cancel.cancel();
            self.ready.push_front(pending.handoff);
        }
        std::mem::take(&mut self.ready)
    }

    fn at_limit(&self, role: &str) -> bool {
        self.hops >= MAX_AUTO_HANDOFFS
            || (self.consecutive.0 == role && self.consecutive.1 >= MAX_CONSECUTIVE)
    }

    // The ticket owns the exact set offered to the director. A reply may
    // narrow the handoff to one candidate, never introduce another session.
    pub(super) fn decide(&mut self, said: director::Said) -> Option<String> {
        let pending = self
            .pending
            .take_if(|pending| pending.ticket == said.ticket)?;
        pending.cancel.cancel();
        let mut job = pending.handoff;
        let role = match said.result {
            Ok(Some(pick)) => pick.role,
            Ok(None) => return Some(job.ask("no confident choice")),
            Err(why) => return Some(job.ask(&format!("director unavailable — {why}"))),
        };
        if !job.candidates.iter().any(|m| m.role == role) {
            return Some(job.ask("invalid director choice"));
        }
        job.candidates.retain(|m| m.role == role);
        self.ready.push_front(job);
        None
    }

    fn woke(&mut self, role: &str) {
        let (previous, n) = &mut self.consecutive;
        *n = if previous == role { *n + 1 } else { 1 };
        role.clone_into(previous);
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
        self.enqueue_peer_wire(source_at, notice, envelope, None)
    }

    fn enqueue_peer_wire(
        &mut self,
        at: usize,
        text: String,
        trigger: serde_json::Value,
        limits: Option<Arc<HandoffLimits>>,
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
        if let Admission::Accepted(mut input) =
            messages.admit_wire(wire).map_err(|e| e.to_string())?
        {
            input.handoff_limits = limits;
            self.queue_team_inputs([(at, input)], Origin::Message(0), None, None);
        }
        Ok(())
    }

    pub(crate) fn finish_team_turn(&mut self, at: usize, request: u64, ended: &Ended) {
        let Some(turn) = self.team.schedule.running.get_mut(&request) else {
            return;
        };
        let session = &self.sessions[at];
        let (text, tools) = session
            .session()
            .filter(|_| matches!(ended, Ended::Done))
            .map(|chat| {
                for job in &mut turn.proposals {
                    job.task = chat.restorations().redact(&job.task, &[]);
                }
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

    // Run just before input admission. A busy recipient blocks only its
    // own work. A director request can overlap independent direct handoffs.
    pub(crate) fn advance_handoffs(&mut self) -> bool {
        let mut published = false;
        // Visit each waiting task once, even if an earlier task requeues.
        for _ in 0..self.team.schedule.ready.len() {
            if self.team.schedule.hops >= MAX_AUTO_HANDOFFS {
                break;
            }
            let Some(job) = self.team.schedule.ready.pop_front() else {
                break;
            };
            if let Some(note) = self.dispatch_handoff(job) {
                self.team_event(Event::System(note));
                published = true;
            }
        }
        if self.team.schedule.hops >= MAX_AUTO_HANDOFFS {
            let mut effects = Vec::new();
            for job in self.team.schedule.take_excess() {
                let note = job.ask("automatic handoff limit reached");
                effects.extend(self.team.apply(Event::System(note)));
            }
            if !effects.is_empty() {
                self.execute_team_effects(effects);
                published = true;
            }
        }
        published
    }

    fn dispatch_handoff(&mut self, job: Handoff) -> Option<String> {
        let sender = job
            .from
            .session_id()
            .and_then(|id| self.team.sender_for(id));
        if self.team_store.read_only() || sender.as_ref() != Some(&job.from) {
            return Some(job.ask("team membership changed"));
        }

        let member = match job.candidates.as_slice() {
            [] => return Some(job.ask("no candidate")),
            [member] => member,
            _ => return self.consult_director(job).err(),
        };
        let Some(at) = self.candidate_at(member) else {
            return Some(job.ask("team membership changed"));
        };
        if !job.limits.permits(self.sessions[at].resolved()) {
            return Some(job.ask(NEEDS_PERMISSION));
        }
        let role = &member.role;
        if self.team.schedule.at_limit(role) {
            return Some(job.ask("consecutive handoff limit reached"));
        }
        if !self.member_idle(at) {
            self.team.schedule.queue(job);
            return None;
        }
        let text = format!("Handoff from {} to @{role}: {}", job.from.label(), job.task);
        if let Err(why) = self.enqueue_member_wire(at, "handoff", text, Some(job.limits.clone())) {
            return Some(job.ask(&why));
        }
        self.team.schedule.woke(role);
        Some(format!("{} handed off to @{role}", job.from.label()))
    }

    // Resolve the saved identity once per dispatch. The slot is only valid
    // until control returns to the host.
    fn candidate_at(&self, member: &TeamMember) -> Option<usize> {
        if self.team.member(&member.role) != Some(member) {
            return None;
        }
        self.sessions
            .iter()
            .position(|s| s.id() == member.session && s.role().as_ref() == Some(&member.role))
    }

    fn member_idle(&self, at: usize) -> bool {
        let session = &self.sessions[at];
        session.ready_for_input() && session.queue().is_empty() && !session.messages().is_busy()
    }

    fn consult_director(&mut self, mut job: Handoff) -> Result<(), String> {
        if self.team.schedule.pending.is_some() {
            self.team.schedule.queue(job);
            return Ok(());
        }
        let tx = self
            .director_reports
            .clone()
            .filter(|tx| !tx.is_closed())
            .ok_or_else(|| job.ask("director unavailable"))?;
        let at = self
            .team_recipient()
            .ok_or_else(|| job.ask("no team session"))?;
        let default = &self.sessions[at];
        let config = &default.environment().config;
        let director = config
            .team_director
            .as_ref()
            .ok_or_else(|| job.ask("director not configured"))?;
        let mut eligible = Vec::new();
        let mut waiting = false;
        let mut permitted = false;
        for member in &job.candidates {
            let at = self
                .candidate_at(member)
                .ok_or_else(|| job.ask("team membership changed"))?;
            if !job.limits.permits(self.sessions[at].resolved()) {
                continue;
            }
            permitted = true;
            if self.team.schedule.at_limit(&member.role) {
                continue;
            }
            if self.member_idle(at) {
                eligible.push((member, at));
            } else {
                waiting = true;
            }
        }
        if !permitted {
            return Err(job.ask(NEEDS_PERMISSION));
        }
        if eligible.is_empty() {
            if !waiting {
                return Err(job.ask("consecutive handoff limit reached"));
            }
            self.team.schedule.queue(job);
            return Ok(());
        }
        // Resolving credentials can read the environment file. Do it only
        // when there is an idle candidate to ask about.
        let cfg = director
            .resolved()
            .ok_or_else(|| job.ask("director not configured"))?;
        let redact = default.team_redactor();
        let mut candidates = Vec::new();
        let mut members = Vec::new();
        for (member, at) in eligible {
            if member.role == "none" || redact(&member.role) != member.role {
                continue;
            }
            let preset = self.sessions[at]
                .resolved()
                .agents
                .iter()
                .find(|a| a.name == member.role)
                .map(|a| {
                    redact(&a.description)
                        .lines()
                        .next()
                        .unwrap_or_default()
                        .chars()
                        .take(120)
                        .collect()
                });
            members.push(director::Member {
                role: member.role.clone(),
                unread: self.team.has_unread(&member.session),
                preset,
            });
            candidates.push(member.clone());
        }
        if members.is_empty() {
            return Err(job.ask("no eligible candidate"));
        }
        let mut feed = self
            .team
            .entries()
            .iter()
            .rev()
            .filter(|entry| entry.kind == TeamKind::Message)
            .take(director::FEED_TAIL)
            .map(|entry| director::Context {
                from: redact(&entry.sender.label()),
                to: entry.target.as_deref().map(&redact),
                text: director::context_text(redact(&entry.text)),
            })
            .collect::<Vec<_>>();
        feed.reverse();
        let asking = director::Asking {
            members,
            feed,
            from: redact(&job.from.label()),
            task: redact(&job.task),
            remaining: MAX_AUTO_HANDOFFS - self.team.schedule.hops,
        };
        let ticket = pi_store::session::new_id();
        let cancel = CancellationToken::new();
        job.candidates = candidates;
        self.team.schedule.pending = Some(Pending {
            ticket: ticket.clone(),
            cancel: cancel.clone(),
            handoff: job,
        });
        tokio::spawn(async move {
            tokio::select! {
                biased;
                () = cancel.cancelled() => {}
                result = director::pick(&cfg, &asking) => {
                    let _ = tx.send(director::Said { ticket, result });
                }
            }
        });
        Ok(())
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

    fn enqueue_member_wire(
        &mut self,
        at: usize,
        reason: &str,
        text: String,
        limits: Option<Arc<HandoffLimits>>,
    ) -> Result<(), String> {
        let trigger = serde_json::json!({
            "source": self.team.id(),
            "reason": reason,
            "event": new_id().as_str(),
        });
        self.enqueue_peer_wire(at, text, trigger, limits)
    }

    /// Wake a member the person named, even when it is busy: the input waits
    /// for the next turn, or joins the one in flight. Its delivery carries the
    /// feed since the member's last turn.
    pub(super) fn wake_mentioned(&mut self, role: &str) -> Result<(), String> {
        let at = self.member_at(role)?;
        let text =
            "You were mentioned in the team chat. Read the team messages and continue your work.\n";
        self.enqueue_member_wire(at, "mention", text.into(), None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::team::Team;
    use crate::input::mentions::Audience;

    #[test]
    fn a_decision_is_single_use_and_scoped_to_the_proposed_candidates() {
        let mut team = Team::new();
        let pending = || Pending {
            ticket: "pending".into(),
            cancel: CancellationToken::new(),
            handoff: Handoff {
                from: TeamSender::Member {
                    session: "c".into(),
                    role: Some("coder".into()),
                },
                limits: Arc::new(HandoffLimits {
                    ceiling: tool::Tier::Exec,
                    tools: None,
                }),
                task: "check login".into(),
                candidates: ["qa", "reviewer"]
                    .map(|role| TeamMember {
                        session: role.into(),
                        role: role.into(),
                        workspace: Default::default(),
                    })
                    .into(),
            },
        };
        let pick = |role: &str| {
            Event::Decision(director::Said {
                ticket: "pending".into(),
                result: Ok(Some(director::Pick {
                    role: role.into(),
                    confidence: 1.0,
                })),
            })
        };
        let prior = pending();
        let cancel = prior.cancel.clone();
        team.schedule.pending = Some(prior);
        assert!(team.schedule.pause());
        assert!(cancel.is_cancelled());
        assert!(team.apply(pick("qa")).is_empty());
        team.schedule.pending = Some(pending());
        team.apply(Event::UserMessage {
            audience: &Audience::Default,
            body: "new task".into(),
        });
        team.apply(pick("qa"));
        assert!(team.schedule.ready.is_empty());

        team.schedule.pending = Some(pending());
        team.apply(Event::Decision(director::Said {
            ticket: "pending".into(),
            result: Ok(None),
        }));
        assert!(team.schedule.ready.is_empty());
        assert!(team.entries().last().unwrap().text.contains("check login"));
        team.schedule.pending = Some(pending());
        assert!(!team.schedule.member_changed("unrelated"));
        assert!(team.schedule.member_changed("qa"));
        team.apply(pick("qa"));
        assert!(team.schedule.ready.is_empty());
        team.schedule.pending = Some(pending());
        team.apply(pick("coder"));
        assert!(team.schedule.ready.is_empty());
        team.schedule.pending = Some(pending());
        team.apply(pick("qa"));
        team.apply(pick("reviewer"));
        assert_eq!(team.schedule.ready.len(), 1);
        assert_eq!(team.schedule.ready[0].targets(), "@qa");
        for _ in 0..MAX_CONSECUTIVE {
            assert!(!team.schedule.at_limit("qa"));
            team.schedule.woke("qa");
        }
        assert!(team.schedule.at_limit("qa"));
        assert!(!team.schedule.at_limit("reviewer"));
    }
}
