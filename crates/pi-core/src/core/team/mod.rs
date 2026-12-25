//! The roster and feed belong to the repository. A session can have a role
//! without belonging to the roster. Selection never grants membership.
//!
//! `Team` is a pure state machine: `Team::apply` consumes an `Event` and
//! returns the `Effect`s to perform. `Core` acts as the host adapter that
//! executes those effects against live sessions, the director and disk I/O.
//! Queued deliveries hold their own feed snapshot and exact recalled entry,
//! advancing their cursor only when execution takes the input.
mod cancellation;
mod feed;
mod lifecycle;
mod roster;
mod routing;
mod scheduling;
mod store;

pub(crate) use feed::{Delivery, TurnScope};
use feed::{Feed, FeedWrite, Post};
pub use feed::{TeamEntry, TeamKind, TeamSender, UNREAD_LIMIT_BYTES};
pub use roster::TeamMember;
use roster::{MemberChange, Primary, Roster};
use scheduling::{Decision, Schedule};
pub use store::TeamStore;

use crate::core::{Core, director};
use crate::driver::Ended;
use crate::input::mentions::Audience;
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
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

/// Pure state machine combining the durable roster, append-only feed and
/// transient scheduling state. Mutations go through `apply`, except
/// `withdraw` (called on transcript rewind, persisted by the caller).
#[derive(Debug, Clone)]
pub struct Team {
    roster: Roster,
    feed: Feed,
    schedule: Schedule,
    generation: u64,
    invalid: Arc<AtomicBool>,
    unsaved: Arc<Mutex<Option<String>>>,
}

impl Default for Team {
    fn default() -> Self {
        Self::new()
    }
}

impl Team {
    pub fn new() -> Self {
        Self::from_parts(Roster::new(), Feed::default())
    }

    fn from_parts(roster: Roster, feed: Feed) -> Self {
        Self {
            roster,
            feed,
            schedule: Schedule::default(),
            generation: 0,
            invalid: Arc::default(),
            unsaved: Arc::default(),
        }
    }

    pub fn id(&self) -> &str {
        self.roster.id()
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// Why the team files on disk are behind this state, while they are.
    pub fn unsaved(&self) -> Option<String> {
        self.unsaved
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    fn report_save(&self, error: Option<&str>) {
        record_save(&self.unsaved, error);
    }

    fn replace_with(&mut self, mut next: Self) {
        self.schedule.invalidate();
        self.invalid.store(true, Ordering::Release);
        next.generation = self.generation.wrapping_add(1);
        *self = next;
    }

    fn bump_generation(&mut self) {
        self.generation = self.generation.wrapping_add(1);
    }

    pub fn entries(&self) -> &[Arc<TeamEntry>] {
        self.feed.entries()
    }

    pub fn members(&self) -> &[TeamMember] {
        self.roster.members()
    }

    fn member(&self, role: &str) -> Option<&TeamMember> {
        self.roster.member(role)
    }

    fn member_for_session(&self, id: &str) -> Option<&TeamMember> {
        self.roster.member_for_session(id)
    }

    pub fn contains(&self, id: &str) -> bool {
        self.roster.contains(id)
    }

    fn primary(&self) -> &Primary {
        self.roster.primary()
    }

    fn is_primary_unset(&self) -> bool {
        self.roster.is_primary_unset()
    }

    pub(in crate::core) fn is_primary(&self, session_id: &str) -> bool {
        self.roster.is_primary(session_id)
    }

    fn is_participant(&self, session_id: &str) -> bool {
        !self.roster.members().is_empty()
            && (self.roster.contains(session_id) || self.roster.is_primary(session_id))
    }

    fn sender_for(&self, session_id: &str) -> Option<TeamSender> {
        if let Some(member) = self.roster.member_for_session(session_id) {
            Some(TeamSender::Member {
                role: Some(member.role.clone()),
                session: member.session.clone(),
            })
        } else if !self.roster.members().is_empty() && self.roster.is_primary(session_id) {
            Some(TeamSender::Member {
                role: None,
                session: session_id.to_owned(),
            })
        } else {
            None
        }
    }

    pub fn has_team_activity(&self) -> bool {
        !self.roster.members().is_empty() || self.feed.has_activity()
    }

    pub fn unread_page(
        &self,
        session_id: &str,
        before: Option<u64>,
        limit: usize,
    ) -> Option<String> {
        self.feed
            .unread_page(session_id, self.roster.seen(session_id), before, limit)
    }

    fn has_unread(&self, session_id: &str) -> bool {
        self.feed
            .has_unread(session_id, self.roster.seen(session_id))
    }

    fn run_for(&self, session_id: &str) -> Option<u64> {
        self.schedule.run_for(session_id)
    }

    fn post(&self, recipients: usize) -> Option<Arc<Post>> {
        self.feed
            .last()
            .cloned()
            .map(|target| Post::new(self.roster.id(), target, recipients))
    }

    fn delivery(&mut self, session: &str, post: Option<Arc<Post>>) -> Delivery {
        let through = self.roster.next_seq() - 1;
        let scope = TurnScope::new(
            self.roster.id().to_owned(),
            self.roster
                .member_for_session(session)
                .map(|m| m.role.clone()),
        );
        Delivery::new(
            scope,
            self.feed.snapshot(),
            through,
            self.roster.cursor(session),
            self.invalid.clone(),
            post,
        )
    }

    fn roster_snapshot(&self) -> Roster {
        self.roster.snapshot()
    }

    fn feed_snapshot(&self) -> Arc<Vec<Arc<TeamEntry>>> {
        self.feed.snapshot()
    }

    /// Withdraw user posts identified by `team:<id>:<seq>` rewind tags.
    /// Returns true when any entry was removed from the timeline.
    pub(in crate::core) fn withdraw<'a>(
        &mut self,
        sources: impl Iterator<Item = &'a String>,
    ) -> bool {
        let prefix = format!("team:{}:", self.roster.id());
        let seqs: HashSet<u64> = sources
            .filter_map(|s| s.strip_prefix(&prefix)?.parse().ok())
            .collect();
        if seqs.is_empty() {
            return false;
        }
        self.feed.mark_withdrawn(&seqs);
        self.remove_withdrawn_entries().is_some()
    }

    fn remove_withdrawn_entries(&mut self) -> Option<Arc<Vec<Arc<TeamEntry>>>> {
        let entries = self.feed.remove_withdrawn()?;
        self.bump_generation();
        self.schedule.invalidate();
        Some(entries)
    }

    #[cfg(test)]
    pub(super) fn seen(&self, id: &str) -> u64 {
        self.roster.seen(id)
    }

    #[cfg(test)]
    pub(super) fn unseen_for(&self, session: &str) -> Option<String> {
        self.feed.summary_for(session, self.roster.seen(session))
    }

    #[cfg(test)]
    pub(in crate::core) fn push(
        &mut self,
        sender: TeamSender,
        target: Option<String>,
        kind: TeamKind,
        text: String,
        tools_summary: Option<String>,
    ) {
        let seq = self.roster.allocate_seq();
        self.schedule.invalidate();
        let _ = self
            .feed
            .push(seq, sender, target, kind, text, tools_summary);
    }
}

pub(crate) enum Event<'a> {
    Join(TeamMember),
    Leave(String),
    SetPrimary {
        session: message::SessionId,
        workspace: PathBuf,
    },
    ClearPrimary,
    UserMessage {
        audience: &'a Audience,
        body: String,
    },
    Question {
        sender: TeamSender,
        text: String,
    },
    System(String),
    TurnStarted {
        request: u64,
        session: String,
        role: Option<String>,
    },
    TurnFinished {
        request: u64,
        ended: &'a Ended,
        text: String,
        tools: Option<String>,
    },
    TurnForgotten(u64),
    Pause,
    RunStopped {
        request: u64,
        record: bool,
    },
    RemoveWithdrawn,
    Decision(director::Said),
    Woke(String),
}

pub(in crate::core) enum Effect {
    SaveRoster,
    AppendFeed(Arc<TeamEntry>),
    CompactFeed(Arc<Vec<Arc<TeamEntry>>>),
    ConsultDirector,
    WakeMember(String),
    DirectorCancelled,
}

impl Team {
    fn push_entry(
        &mut self,
        effects: &mut Vec<Effect>,
        sender: TeamSender,
        target: Option<String>,
        kind: TeamKind,
        text: String,
        tools_summary: Option<String>,
    ) {
        let seq = self.roster.allocate_seq();
        self.schedule.invalidate();
        match self
            .feed
            .push(seq, sender, target, kind, text, tools_summary)
        {
            FeedWrite::Append(entry) => effects.push(Effect::AppendFeed(entry)),
            FeedWrite::Compact(entries) => effects.push(Effect::CompactFeed(entries)),
        }
        effects.push(Effect::SaveRoster);
    }

    fn push_system(&mut self, effects: &mut Vec<Effect>, text: String) {
        self.push_entry(
            effects,
            TeamSender::System,
            None,
            TeamKind::System,
            text,
            None,
        );
    }

    pub(in crate::core) fn apply(&mut self, event: Event<'_>) -> Vec<Effect> {
        let mut effects = Vec::new();
        match event {
            Event::Join(member) => match self.roster.upsert_member(member) {
                MemberChange::Unchanged => {}
                MemberChange::Joined(role) => {
                    self.push_system(&mut effects, format!("@{role} joined"));
                }
                MemberChange::Updated => {
                    self.schedule.invalidate();
                    effects.push(Effect::SaveRoster);
                }
            },
            Event::Leave(id) => {
                if self.roster.remove_member(&id) {
                    self.schedule.invalidate();
                    effects.push(Effect::SaveRoster);
                }
            }
            Event::SetPrimary { session, workspace } => {
                if self.roster.set_primary(session, workspace) {
                    effects.push(Effect::SaveRoster);
                }
            }
            Event::ClearPrimary => {
                if self.roster.clear_primary() {
                    effects.push(Effect::SaveRoster);
                }
            }
            Event::UserMessage { audience, body } => {
                self.schedule.human(audience);
                let target = match audience {
                    Audience::Default => None,
                    Audience::All => Some("@all".into()),
                    Audience::Roles(roles) => Some(crate::core::at_list(roles)),
                };
                self.push_entry(
                    &mut effects,
                    TeamSender::User,
                    target,
                    TeamKind::Message,
                    body,
                    None,
                );
            }
            Event::Question { sender, text } => {
                self.push_entry(&mut effects, sender, None, TeamKind::Ask, text, None);
            }
            Event::System(text) => {
                self.push_system(&mut effects, text);
            }
            Event::TurnStarted {
                request,
                session,
                role,
            } => {
                self.schedule
                    .started(request, TeamSender::Member { session, role });
            }
            Event::TurnFinished {
                request,
                ended,
                text,
                tools,
            } => {
                let Some(sender) = self.schedule.finish(request) else {
                    return effects;
                };
                match ended {
                    Ended::Done if !text.trim().is_empty() => {
                        self.push_entry(&mut effects, sender, None, TeamKind::Message, text, tools);
                        if self.schedule.can_consult() && !self.roster.members().is_empty() {
                            effects.push(Effect::ConsultDirector);
                        }
                    }
                    Ended::Unsent => {
                        self.schedule.pause();
                    }
                    Ended::Stopped => {
                        self.schedule.pause();
                        if self.has_team_activity() {
                            self.push_system(&mut effects, format!("{} stopped", sender.label()));
                        }
                    }
                    Ended::Failed(why) if self.has_team_activity() => {
                        self.push_system(&mut effects, format!("{} failed: {why}", sender.label()));
                    }
                    _ => {}
                }
            }
            Event::TurnForgotten(request) => {
                self.schedule.finish(request);
            }
            Event::Pause => {
                if self.schedule.pause() {
                    effects.push(Effect::DirectorCancelled);
                }
            }
            Event::RunStopped { request, record } => {
                if self.schedule.pause() {
                    effects.push(Effect::DirectorCancelled);
                }
                if let Some(sender) = self.schedule.finish(request)
                    && record
                {
                    self.push_system(&mut effects, format!("{} stopped", sender.label()));
                }
            }
            Event::RemoveWithdrawn => {
                if let Some(entries) = self.remove_withdrawn_entries() {
                    effects.push(Effect::CompactFeed(entries));
                }
            }
            Event::Decision(said) => {
                match self
                    .schedule
                    .decide(said, |role| self.roster.member(role).is_some())
                {
                    Decision::Ignore => {}
                    Decision::System(text) => self.push_system(&mut effects, text),
                    Decision::Wake(role) => effects.push(Effect::WakeMember(role)),
                }
            }
            Event::Woke(role) => {
                self.schedule.woke(&role);
            }
        }
        effects
    }
}

fn record_save(slot: &Mutex<Option<String>>, error: Option<&str>) {
    if let Some(why) = error {
        tracing::warn!(target: "pi::team", error = %why, "team not saved");
    }
    *slot
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) =
        error.map(|why| format!("team state: {why}"));
}

impl Core {
    /// Apply an event to the team state machine and execute every resulting effect.
    /// Returns true when the event cancelled a pending director decision.
    pub(crate) fn team_event(&mut self, event: Event<'_>) -> bool {
        let effects = self.team.apply(event);
        self.execute_team_effects(effects)
    }

    /// A recalled input has left its queue. Remove its post from the feed
    /// and invalidate any scheduling decision that depended on it.
    pub fn finish_recall(&mut self) {
        self.team_event(Event::RemoveWithdrawn);
    }
}
