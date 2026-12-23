//! The roster and feed belong to the repository. A session can have a role
//! without belonging to the roster. Selection never grants membership.
//!
//! Team::apply decides what an event changes. Core executes the resulting
//! effect against live sessions, the director or the snapshot writer.
//! Queued deliveries hold their own feed snapshot and acknowledge it when
//! execution takes the input. Reset invalidates those deliveries together.
mod cancellation;
mod feed;
mod lifecycle;
mod routing;
mod scheduling;
mod store;

pub(crate) use feed::{Delivery, TurnScope};
pub use feed::{TeamEntry, TeamKind, TeamSender, UNREAD_LIMIT_BYTES};
pub use store::TeamStore;

use crate::core::{Core, director};
use crate::driver::Ended;
use crate::input::mentions::Audience;
use scheduling::Schedule;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicU64, Ordering},
};
use tokio::sync::{mpsc, oneshot};

/// Resolved local session target for a `@mention` or `/tell`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalTarget {
    pub token: u64,
    pub session_id: String,
    pub role: Option<String>,
    pub newly_spawned: bool,
}

impl LocalTarget {
    pub(in crate::core) fn existing(session: &crate::core::session::Session) -> Self {
        Self {
            token: session.token(),
            session_id: session.id().to_owned(),
            role: session.role(),
            newly_spawned: false,
        }
    }
}

/// Unified routing plan produced by in-team `@role`/`@all` mentions or `/tell`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoutePlan {
    pub audience: Audience,
    generation: String,
    pub body: String,
    pub local: Vec<LocalTarget>,
    pub notes: Vec<String>,
}

/// Snapshot of one active session inside this `pi` instance's Team.
#[derive(Debug, Clone)]
pub struct TeamMemberSnapshot {
    pub session: String,
    pub role: Option<String>,
    pub workspace: PathBuf,
    pub state: &'static str,
    pub is_self: bool,
}

/// Snapshot of an unspawned preset available to summon inside this Team.
#[derive(Debug, Clone)]
pub struct TeamPresetSnapshot {
    pub name: String,
    pub description: String,
}

/// Snapshot returned to the `peers` tool for the active Team.
#[derive(Debug, Clone)]
pub struct TeamSnapshot {
    pub team_id: String,
    pub members: Vec<TeamMemberSnapshot>,
    pub presets: Vec<TeamPresetSnapshot>,
}

/// Request sent by `peers` into the active host loop so in-team collaboration
/// stays cleanly bounded to this `pi` instance.
pub(crate) enum TeamRequest {
    Peers {
        caller_session: String,
        reply: oneshot::Sender<TeamSnapshot>,
    },
    /// A member put a question to the person, so the feed shows it.
    Asked { session: String, question: String },
    /// A member asked for a page of the entries it has not seen, whole.
    Unread {
        caller_session: String,
        before: Option<u64>,
        limit: usize,
        reply: oneshot::Sender<Option<String>>,
    },
}

#[derive(Clone)]
pub(crate) struct TeamBridge(pub(crate) mpsc::UnboundedSender<TeamRequest>);

/// A teammate session persisted as part of a Team so `/resume` and `pi -c`
/// can reopen the whole team with its conversation history intact.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TeamMember {
    pub session: String,
    pub role: String,
    pub workspace: PathBuf,
}

/// The roster and timeline are the durable facts. An execution and a director
/// request live only in the generation that started them.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Team {
    id: String,
    entries: Arc<Vec<Arc<TeamEntry>>>,
    next_seq: u64,
    seen: HashMap<String, Arc<AtomicU64>>,
    members: Vec<TeamMember>,
    #[serde(skip)]
    generation: u64,
    #[serde(skip)]
    primary: Option<u64>,
    #[serde(skip)]
    schedule: Schedule,
    #[serde(skip)]
    invalid: Arc<AtomicBool>,
    #[serde(skip)]
    unsaved: Arc<Mutex<Option<String>>>,
}

impl Default for Team {
    fn default() -> Self {
        Self::new()
    }
}

impl Team {
    pub fn new() -> Self {
        Self {
            id: pi_store::session::new_id(),
            entries: Default::default(),
            next_seq: 1,
            seen: Default::default(),
            members: Vec::new(),
            generation: 0,
            primary: None,
            schedule: Default::default(),
            invalid: Default::default(),
            unsaved: Default::default(),
        }
    }
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// Why the team file on disk is behind this feed, while it is.
    pub fn unsaved(&self) -> Option<String> {
        self.unsaved
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    fn replace_with(&mut self, mut next: Self) {
        self.schedule.invalidate();
        self.invalid.store(true, Ordering::Release);
        next.generation = self.generation.wrapping_add(1);
        *self = next;
    }

    pub fn entries(&self) -> &[Arc<TeamEntry>] {
        &self.entries
    }

    pub fn members(&self) -> &[TeamMember] {
        &self.members
    }

    fn member(&self, role: &str) -> Option<&TeamMember> {
        self.members.iter().find(|m| m.role == role)
    }

    fn member_for_session(&self, id: &str) -> Option<&TeamMember> {
        self.members.iter().find(|m| m.session == id)
    }

    pub fn contains(&self, id: &str) -> bool {
        self.member_for_session(id).is_some()
    }

    pub fn has_team_activity(&self) -> bool {
        !self.members.is_empty()
            || self.entries.iter().any(|entry| {
                entry.target.is_some()
                    || matches!(
                        entry.sender,
                        TeamSender::Member { role: Some(_), .. } | TeamSender::System
                    )
            })
    }
}

pub(in crate::core) enum Event<'a> {
    Join(TeamMember),
    Leave(String),
    UserMessage {
        audience: &'a Audience,
        body: String,
    },
    Question {
        sender: TeamSender,
        text: String,
    },
    Finished {
        request: u64,
        ended: &'a Ended,
        text: String,
        tools: Option<String>,
    },
    Decision(director::Said),
}

enum Effect {
    None,
    Persist,
    Consult,
    Wake(String),
}

impl Team {
    fn apply(&mut self, event: Event<'_>) -> Effect {
        match event {
            Event::Join(member) => {
                if let Some(old) = self
                    .members
                    .iter_mut()
                    .find(|m| m.session == member.session)
                {
                    if *old == member {
                        return Effect::None;
                    }
                    *old = member;
                    self.schedule.invalidate();
                } else {
                    let role = &member.role;
                    self.system(format!("@{role} joined"));
                    self.members.push(member);
                }
            }
            Event::Leave(id) => self.leave(&id),
            Event::UserMessage { audience, body } => {
                self.schedule.human(audience);
                let target = match audience {
                    Audience::Default => None,
                    Audience::All => Some("@all".into()),
                    Audience::Roles(roles) => Some(crate::core::at_list(roles)),
                };
                self.push(TeamSender::User, target, TeamKind::Message, body, None);
            }
            Event::Question { sender, text } => {
                self.push(sender, None, TeamKind::Ask, text, None);
            }
            Event::Finished {
                request,
                ended,
                text,
                tools,
            } => {
                let Some(sender) = self.schedule.finish(request) else {
                    return Effect::None;
                };
                match ended {
                    Ended::Done if !text.trim().is_empty() => {
                        self.push(sender, None, TeamKind::Message, text, tools);
                        if self.schedule.can_consult() && !self.members.is_empty() {
                            return Effect::Consult;
                        }
                    }
                    Ended::Unsent => {
                        self.schedule.pause();
                    }
                    Ended::Stopped => {
                        self.schedule.pause();
                        if self.has_team_activity() {
                            self.system(format!("{} stopped", sender.label()))
                        }
                    }
                    Ended::Failed(why) if self.has_team_activity() => {
                        self.system(format!("{} failed: {why}", sender.label()))
                    }
                    _ => {}
                }
            }
            Event::Decision(said) => return self.decide(said),
        }
        Effect::Persist
    }

    pub(in crate::core) fn leave(&mut self, session: &str) {
        self.members.retain(|member| member.session != session);
        self.schedule.invalidate();
    }
}

impl Core {
    pub(in crate::core) fn team_event(&mut self, event: Event<'_>) {
        match self.team.apply(event) {
            Effect::None => return,
            Effect::Persist => {}
            Effect::Consult => self.consult_director(),
            Effect::Wake(role) => self.wake_member(&role),
        }
        self.persist_team();
    }
}
