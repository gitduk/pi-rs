use super::{
    Event, Primary, Roster, Team, TeamMember, TeamMemberSnapshot, TeamPresetSnapshot, TeamRequest,
    TeamSnapshot,
};
use crate::core::{Core, session::Session, worktree};
use std::collections::HashSet;

impl Core {
    /// Load the repository team for the session in front when this process
    /// has not opened it yet; false when the session belongs to another repo.
    pub(in crate::core) fn load_team_for_session(&mut self) -> bool {
        if worktree::main_root(self.session().root()) != self.team_root {
            return false;
        }
        self.load_team();
        true
    }

    /// Load the saved team when the session in front belongs to it.
    pub(in crate::core) fn load_team_for_member(&mut self) {
        if !self.team_store.unopened()
            || worktree::main_root(self.session().root()) != self.team_root
        {
            return;
        }
        if self.session().is_team_child() || self.saved_session_in_team(self.session()) {
            self.load_team();
        }
    }

    pub(in crate::core) fn ensure_team(&mut self) -> Result<(), String> {
        if !self.load_team_for_session() {
            return Err("cannot join a team from another repository".into());
        }
        self.team_store.ensure_writable()
    }

    /// Bring back the primary in its own checkout, leaving the caller selected.
    pub(super) fn reopen_primary(&mut self) -> Result<(), String> {
        if self.team.members().is_empty() {
            return Ok(());
        }
        let Primary::Open {
            session: id,
            workspace: root,
        } = self.team.primary()
        else {
            return Ok(());
        };
        if self.sessions.iter().any(|s| s.id() == id.as_str())
            || !root.is_dir()
            || worktree::main_root(root) != self.team_root
        {
            return Ok(());
        }
        // Never relocate an archive on an implicit reopen.
        let at = self.store.path_of(root, id.as_str());
        if !at.path.try_exists().map_err(|e| e.to_string())? {
            return Ok(());
        }
        let claim = self
            .store
            .claim(root, id.as_str())
            .map_err(|e| format!("{e:#}"))?;
        let stored = pi_store::session::Store::read(&at).map_err(|e| format!("{e:#}"))?;
        if std::path::Path::new(&stored.workspace) != root
            || stored.role.is_some()
            || stored.team.is_some()
        {
            return Ok(());
        }
        let was = self.sessions.front();
        let ws = tool::Workspace::new(root).map_err(|e| e.to_string())?;
        self.open_session(ws, was)?;
        let token = self.session().token();
        let model = stored.model.clone();
        if let Err(why) = self.adopt_session_in(stored, claim, false) {
            self.sessions.show(was);
            self.take_session(token);
            return Err(why);
        }
        if self.pinned.model.is_none() && self.session().model() != model {
            let notes = self.rejoin(&model);
            self.note_resolved(notes);
        }
        self.sessions.show(was);
        Ok(())
    }

    pub(super) fn reopen_team_members(&mut self) {
        let members = self.team.members().to_vec();
        if members.is_empty() {
            return;
        }
        let was_front = self.sessions.ahead().token();
        let like = self.default_recipient();
        for member in members {
            if self.sessions.iter().any(|s| s.id() == member.session) {
                continue;
            }
            let who = format!("@{}", member.role);
            let reason = if !member.workspace.is_dir() {
                Some(format!("{who}'s workspace is gone — removed from the team"))
            } else if worktree::main_root(&member.workspace) != self.team_root {
                Some(format!("{who} is outside this repository — detached"))
            } else {
                None
            };
            if let Some(reason) = reason {
                let mut effects = self.team.apply(Event::Leave(member.session));
                effects.extend(self.team.apply(Event::System(reason)));
                self.execute_team_effects(effects);
                continue;
            }
            let Ok((stored, claim)) = self.store.take(&member.workspace, &member.session) else {
                self.team_event(Event::System(format!("{who} could not be reopened")));
                tracing::warn!(
                    target: "pi::session",
                    session = %member.session,
                    workspace = %member.workspace.display(),
                    "saved team teammate session could not be reopened"
                );
                continue;
            };
            let Ok(ws) = tool::Workspace::new(&member.workspace) else {
                continue;
            };
            if self
                .open_session_with_role(ws, like, Some(&member.role))
                .is_err()
            {
                continue;
            }
            if self.adopt_session_in(stored, claim, false).is_err() {
                let token = self.session().token();
                if let Some(pos) = self.sessions.position_of(was_front) {
                    self.sessions.show(pos);
                }
                self.take_session(token);
                continue;
            }
            let role = Some(member.role);
            if self.session().role() != role {
                self.grant_role(role);
            }
            let _ = self.apply_role_model();
        }
        if let Some(pos) = self.sessions.position_of(was_front) {
            self.sessions.show(pos);
        }
    }

    pub(crate) fn handle_team_request(&mut self, req: TeamRequest) {
        match req {
            TeamRequest::Handoff {
                caller,
                call,
                limits,
                roles,
                task,
                reply,
            } => {
                if !reply.is_closed() {
                    let _ = reply.send(self.propose_handoff(&caller, &call, limits, roles, task));
                }
            }
            TeamRequest::Peers {
                caller_session,
                reply,
            } => {
                let _ = reply.send(self.team_snapshot(&caller_session));
            }
            TeamRequest::Unread {
                caller_session,
                before,
                limit,
                reply,
            } => {
                let page = if self.team.is_participant(&caller_session) {
                    self.team.unread_page(&caller_session, before, limit)
                } else {
                    None
                };
                let _ = reply.send(page);
            }
            TeamRequest::Asked { session, question } => {
                if let Some(sender) = self.team.sender_for(&session) {
                    self.team_event(Event::Question {
                        sender,
                        text: question,
                    });
                }
            }
        }
    }

    /// The primary conversation and open members in session order.
    pub fn team_sessions(&self) -> impl Iterator<Item = &Session> {
        let primary = self.team_recipient().map(|at| self.sessions[at].id());
        self.sessions
            .iter()
            .filter(move |s| Some(s.id()) == primary || self.team.contains(s.id()))
    }

    fn team_snapshot(&self, caller_session: &str) -> TeamSnapshot {
        let members = self
            .team_sessions()
            .map(|session| TeamMemberSnapshot {
                session: session.id().to_string(),
                role: session.role(),
                workspace: session.root().to_path_buf(),
                state: self.session_state(session),
                is_self: session.id() == caller_session,
            })
            .collect();
        let open: HashSet<_> = self.sessions.iter().filter_map(Session::role).collect();
        let presets = self.sessions[self.default_recipient()]
            .resolved()
            .agents
            .iter()
            .filter(|a| !open.contains(&a.name))
            .map(|a| TeamPresetSnapshot {
                name: a.name.clone(),
                description: a.description.clone(),
            })
            .collect();
        TeamSnapshot {
            team_id: self.team_id(),
            members,
            presets,
        }
    }

    pub(in crate::core) fn session_state(&self, session: &Session) -> &'static str {
        use crate::core::session::Run;
        let asking = self
            .executions
            .as_ref()
            .is_some_and(|table| table.has_questions_for(session.root(), session.ctx().session()));
        if asking {
            return "asking";
        }
        match session.run() {
            Run::Running { .. } => "working",
            Run::Ended { ok: true, .. } => "done",
            Run::Ended { ok: false, .. } => "failed",
            Run::Idle => "idle",
        }
    }
}

impl Core {
    pub(in crate::core) fn check_team_role(&self, at: usize, role: &str) -> Result<(), String> {
        if role == "all" {
            return Err("all is reserved for broadcasts".into());
        }
        if self
            .team
            .member(role)
            .is_some_and(|m| m.session != self.sessions[at].id())
        {
            return Err(format!("another member already plays @{role}"));
        }
        let root = self.sessions[at].root();
        let primary = self.sessions[self.default_recipient()].root();
        if worktree::main_root(root) != self.team_root
            || (primary != root && worktree::main_root(primary) != self.team_root)
        {
            return Err("cannot join a team from another repository".into());
        }
        Ok(())
    }

    /// Join explicitly. Return whether this already saved the session.
    pub(in crate::core) fn join_member(&mut self, at: usize) -> Result<bool, String> {
        self.join_member_from(at, None)
    }

    /// Join explicitly, preserving `primary_hint` as the team primary when
    /// the team is still fresh and the caller opened a role session.
    pub(in crate::core) fn join_member_from(
        &mut self,
        at: usize,
        primary_hint: Option<usize>,
    ) -> Result<bool, String> {
        self.team_store.ensure_writable()?;
        let session = &self.sessions[at];
        let Some(role) = session.role() else {
            return Ok(false);
        };
        self.check_team_role(at, &role)?;
        let member = TeamMember::of(session, role);
        if self.team.members().contains(&member) && session.is_team_child() {
            return Ok(false);
        }
        self.save_membership(at, Some(self.team_id()))?;
        self.publish_member_from(member, primary_hint);
        Ok(true)
    }

    pub(in crate::core) fn primary_event(&self, at: usize) -> Event<'static> {
        Event::SetPrimary {
            session: self.sessions[at].messages().session(),
            workspace: self.sessions[at].root().to_owned(),
        }
    }

    pub(in crate::core) fn publish_member(&mut self, member: TeamMember) {
        self.publish_member_from(member, None);
    }

    fn publish_member_from(&mut self, member: TeamMember, primary_hint: Option<usize>) {
        self.sync_service_teammates();
        let mut effects = Vec::new();
        if self.team.is_primary_unset() {
            let at = primary_hint.unwrap_or_else(|| self.default_recipient());
            if self.sessions[at].role().is_none() {
                effects = self.team.apply(self.primary_event(at));
            }
        }
        effects.extend(self.team.apply(Event::Join(member)));
        self.execute_team_effects(effects);
    }

    pub fn join_initial_role(&mut self) -> Result<(), String> {
        self.ensure_team()?;
        let initial = self.session();
        if let Some(role) = initial.role()
            && let Some(member) = self.team.member(&role)
            && member.session != initial.id()
            && !self.store.filed(initial.root(), initial.id())
            && let Some(at) = self.sessions.iter().position(|s| s.id() == member.session)
        {
            let token = initial.token();
            self.sessions.show(at);
            self.take_session(token);
            return Ok(());
        }
        self.join_member(self.sessions.front()).map(|_| ())
    }

    /// Whether the saved roster puts `session` in the repository team, as a
    /// member or as its primary (which is not itself in the roster).
    pub(in crate::core) fn saved_session_in_team(&self, session: &Session) -> bool {
        let Ok(Some(roster)) = Roster::load(&self.team_roster_path()) else {
            return false;
        };
        roster.contains(session.id())
            || matches!(
                roster.primary(),
                Primary::Open { session: primary, workspace }
                    if primary.as_str() == session.id() && workspace.as_path() == session.root()
            )
    }

    pub(in crate::core) fn clear_team(&mut self) -> Result<String, String> {
        self.load_team_for_member();
        if self.team_store.unopened() {
            return Ok(String::new());
        }
        if self.team_store.read_only() {
            return Ok("new session — repository team is read-only, left as it is".into());
        }
        if !self.team.members().is_empty() && !self.team_active() {
            return Ok(String::new());
        }
        let empty = self.team.entries().is_empty() && self.team.members().is_empty();
        self.erase_team()?;
        self.cancel_for_reset();
        self.team.replace_with(Team::new());
        let mut notes = Vec::new();
        if !empty {
            notes.push("new team — the feed and roster start empty".to_string());
        }
        for at in 0..self.sessions.len() {
            if self.sessions[at].is_team_child() {
                self.sessions.at_mut(at).set_team(None);
                if let Err(e) = self.save_session(at) {
                    notes.push(crate::core::not_saved(&e));
                }
            }
        }
        self.sync_service_teammates();
        Ok(crate::input::notice(notes))
    }
}
