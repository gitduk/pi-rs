use super::{
    Event, Team, TeamMember, TeamMemberSnapshot, TeamPresetSnapshot, TeamRequest, TeamSnapshot,
};
use crate::core::{Core, session::Session, worktree};
use std::collections::HashSet;

impl Core {
    pub(super) fn reopen_team_members(&mut self) {
        let members = self.team.members().to_vec();
        if members.is_empty() {
            return;
        }
        let mut detached = false;
        let was_front = self.sessions.ahead().token();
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
                self.team.leave(&member.session);
                self.team.system(reason);
                detached = true;
                continue;
            }
            let Ok((stored, claim)) = self.store.take(&member.workspace, &member.session) else {
                self.team.system(format!("{who} could not be reopened"));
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
                .open_session_with_role(ws, 0, Some(&member.role))
                .is_err()
            {
                continue;
            }
            if self.adopt_session_in(stored, claim, false).is_err() {
                let token = self.session().token();
                let _ = self.take_session(token);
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
        if detached {
            self.persist_team();
        }
    }

    pub(crate) fn handle_team_request(&mut self, req: TeamRequest) {
        match req {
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
                let page = if self.team.schedule.sender(&caller_session).is_some() {
                    self.team.unread_page(&caller_session, before, limit)
                } else {
                    None
                };
                let _ = reply.send(page);
            }
            TeamRequest::Asked { session, question } => {
                if let Some(sender) = self.team.schedule.sender(&session).cloned() {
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
        let primary = self.sessions[self.default_recipient()].id();
        self.sessions
            .iter()
            .filter(move |s| s.id() == primary || self.team.contains(s.id()))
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
        self.team_store.ensure_writable()?;
        let Some(role) = self.sessions[at].role() else {
            return Ok(false);
        };
        self.check_team_role(at, &role)?;
        let session = &self.sessions[at];
        let member = TeamMember {
            session: session.id().to_owned(),
            role,
            workspace: session.root().to_owned(),
        };
        if self.team.members.contains(&member) && session.is_team_child() {
            return Ok(false);
        }
        self.save_membership(at, Some(self.team_id()))?;
        self.sync_service_teammates();
        // A snapshot containing only solo messages predates explicit membership.
        if !self.team.entries().is_empty() && !self.team.has_team_activity() {
            self.team.replace_with(Team::new());
        }
        if self.team.primary.is_none() {
            self.team.primary = Some(self.sessions[self.default_recipient()].token());
        }
        self.team_event(Event::Join(member));
        Ok(true)
    }

    pub fn join_initial_role(&mut self) -> Result<(), String> {
        self.join_member(self.sessions.front()).map(|_| ())
    }

    pub(in crate::core) fn clear_team(&mut self) -> Result<String, String> {
        let empty = self.team.entries.is_empty() && self.team.members.is_empty();
        if !empty || self.team_path().exists() {
            if self.team_store.read_only() {
                return Ok("new session — repository team is read-only, left as it is".into());
            }
            self.erase_team()?;
        }
        self.cancel_for_reset();
        self.team.replace_with(Team::new());
        self.team.primary = Some(self.session().token());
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
