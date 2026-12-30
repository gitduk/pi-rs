use super::{
    DEFAULT_ROLE, Event, LegacyOpen, Roster, Team, TeamMember, TeamMemberSnapshot,
    TeamPresetSnapshot, TeamRequest, TeamSnapshot,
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

    /// Migrate a legacy `primary_session.Open` entry into `roster.members` with
    /// the default role, preserving original IDs, workspaces and explicit roles.
    pub(super) fn migrate_legacy_primary(
        &mut self,
        legacy: LegacyOpen,
        recover_legacy: bool,
    ) -> Result<(), String> {
        let LegacyOpen {
            session: id,
            workspace: root,
        } = legacy;
        if self.team.contains(id.as_str()) {
            return Ok(());
        }
        if self.team.member(DEFAULT_ROLE).is_some() {
            return Err(format!(
                "another member already plays @{DEFAULT_ROLE}; legacy session {} left untouched",
                id.as_str()
            ));
        }
        if self.team_agents().iter().any(|a| a.name == DEFAULT_ROLE) {
            return Err(format!(
                "preset @{DEFAULT_ROLE} already exists; legacy session {} left untouched",
                id.as_str()
            ));
        }
        if !root.is_dir() || worktree::main_root(&root) != self.team_root {
            return Err(format!(
                "legacy session {} workspace {} is missing or outside this repository",
                id.as_str(),
                root.display()
            ));
        }
        let team_id = self.team_id();
        if let Some(at) = self.sessions.iter().position(|s| s.id() == id.as_str()) {
            let s = &self.sessions[at];
            if s.root() != root
                || s.preset_role().is_some()
                || s.team_id_opt().is_some_and(|t| t != team_id)
            {
                return Err(format!(
                    "open session {} does not match the legacy team record",
                    id.as_str()
                ));
            }
            return self.enroll_default_member(at);
        }
        // Never relocate an archive on an implicit migration.
        let at_path = self.store.path_of(&root, id.as_str());
        if !at_path.path.try_exists().map_err(|e| e.to_string())? {
            // Older restarts gave an unfiled primary a new ID. Only the sole
            // empty, unassigned session in the original checkout can replace it.
            let front = self.session();
            if recover_legacy
                && front.root() == root
                && front.role().is_none()
                && front.title().is_none()
                && front.team_id_opt().is_none()
                && !self.team.contains(front.id())
                && self
                    .sessions
                    .iter()
                    .all(|s| s.id() == front.id() || self.team.contains(s.id()))
            {
                return self.enroll_default_member(self.sessions.front());
            }
            return Err(format!(
                "legacy session {} archive is missing at {}",
                id.as_str(),
                at_path.path.display()
            ));
        }
        let claim = self
            .store
            .claim(&root, id.as_str())
            .map_err(|e| format!("{e:#}"))?;
        let stored = pi_store::session::Store::read(&at_path).map_err(|e| format!("{e:#}"))?;
        if std::path::Path::new(&stored.workspace) != root
            || stored.role.is_some()
            || stored.team.as_deref().is_some_and(|t| t != team_id)
        {
            return Err(format!(
                "legacy session {} metadata conflicts with migration",
                id.as_str()
            ));
        }
        let was_token = self.session().token();
        let like = self.first_team_member().unwrap_or(self.sessions.front());
        let ws = tool::Workspace::new(&root).map_err(|e| e.to_string())?;
        self.open_session_with_role(ws, like, None)?;
        let token = self.session().token();
        let model = stored.model.clone();
        if let Err(why) = self.adopt_session_in(stored, claim, false) {
            if let Some(pos) = self.sessions.position_of(was_token) {
                self.sessions.show(pos);
            }
            self.take_session(token);
            return Err(why);
        }
        if self.pinned.model.is_none() && self.session().model() != model {
            let notes = self.rejoin(&model);
            self.note_resolved(notes);
        }
        let opened_at = self.sessions.front();
        let result = self.enroll_default_member(opened_at);
        if let Some(pos) = self.sessions.position_of(was_token) {
            self.sessions.show(pos);
        }
        if result.is_err() {
            self.take_session(token);
        }
        result
    }

    fn enroll_default_member(&mut self, at: usize) -> Result<(), String> {
        self.check_default_available(at)?;
        self.save_joins(at, TeamMember::default_of(&self.sessions[at]), None)
    }

    fn check_default_available(&self, at: usize) -> Result<(), String> {
        if self
            .local_role(DEFAULT_ROLE, Some(self.sessions[at].id()))
            .is_some()
        {
            return Err(format!("another session already plays @{DEFAULT_ROLE}"));
        }
        Ok(())
    }

    /// Check before opening a target, and again when reusing an existing session.
    pub(in crate::core) fn default_initiator(
        &self,
        token: Option<u64>,
        role: &str,
    ) -> Result<Option<usize>, String> {
        let Some(at) = token.and_then(|token| self.position_of(token)) else {
            return Ok(None);
        };
        let session = &self.sessions[at];
        if !self.team.members().is_empty()
            || session.role().is_some()
            || worktree::main_root(session.root()) != self.team_root
        {
            return Ok(None);
        }
        if role == DEFAULT_ROLE {
            return Err(format!(
                "cannot assign @{DEFAULT_ROLE} to both sessions — assign a role with /role first"
            ));
        }
        self.check_default_available(at)?;
        Ok(Some(at))
    }

    pub(super) fn sync_open_team_members(&mut self) {
        let team_id = self.team_id();
        for session in self.sessions.all_mut() {
            if let Some(member) = self.team.member_for_session(session.id()) {
                session.set_team(Some(team_id.clone()));
                session.set_role_with_source(Some(member.role.clone()), member.default_role);
                if let Some(services) = &self.services {
                    services.set_role(session.id(), Some(&member.role));
                }
            } else {
                session.set_team(None);
            }
        }
        self.sync_service_teammates();
    }

    pub(super) fn reopen_team_members(&mut self) {
        let members = self.team.members().to_vec();
        if members.is_empty() {
            return;
        }
        let was_front = self.sessions.ahead().token();
        let like = self.first_team_member().unwrap_or(self.sessions.front());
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
                    "saved team member session could not be reopened"
                );
                continue;
            };
            let Ok(ws) = tool::Workspace::new(&member.workspace) else {
                continue;
            };
            let preset_role = (!member.default_role).then_some(member.role.as_str());
            if self.open_session_with_role(ws, like, preset_role).is_err() {
                continue;
            }
            let saved_model = stored.model.clone();
            if self.adopt_session_in(stored, claim, false).is_err() {
                let token = self.session().token();
                if let Some(pos) = self.sessions.position_of(was_front) {
                    self.sessions.show(pos);
                }
                self.take_session(token);
                continue;
            }
            if member.default_role {
                self.grant_default_role_at(self.sessions.front(), member.role);
                if self.pinned.model.is_none() && self.session().model() != saved_model {
                    let notes = self.rejoin(&saved_model);
                    self.note_resolved(notes);
                }
            } else {
                let _ = self.apply_role_model();
            }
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
                let page = if self.team.contains(&caller_session) {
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

    /// Open roster members in session order.
    pub fn team_sessions(&self) -> impl Iterator<Item = &Session> {
        self.sessions.iter().filter(|s| self.team.contains(s.id()))
    }

    pub(in crate::core) fn first_team_member(&self) -> Option<usize> {
        self.sessions
            .iter()
            .position(|s| self.team.contains(s.id()))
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
        let presets = self
            .team_agents()
            .into_iter()
            .filter(|a| !open.contains(&a.name))
            .map(|a| TeamPresetSnapshot {
                name: a.name,
                description: a.description,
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
        if worktree::main_root(root) != self.team_root {
            return Err("cannot join a team from another repository".into());
        }
        Ok(())
    }

    /// Join explicitly without enrolling a separate initiator session.
    pub(in crate::core) fn join_member(&mut self, at: usize) -> Result<bool, String> {
        self.join_member_from(at, None)
    }

    /// Join explicitly, enrolling `initiator_hint` under the default member name
    /// when this action starts a new team from an unroled session.
    pub(in crate::core) fn join_member_from(
        &mut self,
        at: usize,
        initiator_hint: Option<u64>,
    ) -> Result<bool, String> {
        self.team_store.ensure_writable()?;
        let session = &self.sessions[at];
        let Some(role) = session.role() else {
            return Ok(false);
        };
        self.check_team_role(at, &role)?;
        let member = TeamMember::of(session, role.clone());
        if self.team.members().contains(&member) && session.is_team_child() {
            return Ok(false);
        }
        let initiator = self.default_initiator(initiator_hint, &role)?;
        self.save_joins(at, member, initiator)?;
        Ok(true)
    }

    /// File both sessions before publishing either new address. The automatic
    /// name lives only in the roster, so it can wait for the write to succeed.
    fn save_joins(
        &mut self,
        at: usize,
        member: TeamMember,
        initiator: Option<usize>,
    ) -> Result<(), String> {
        let team_id = self.team_id();
        let mut previous = Vec::new();
        let default = initiator.or(member.default_role.then_some(at));
        let result = (|| {
            for index in std::iter::once(at).chain(initiator) {
                let old = self.sessions[index].team_id_opt().map(str::to_owned);
                self.save_membership(index, Some(team_id.clone()))?;
                previous.push((index, old));
            }
            let mut members = Vec::with_capacity(2);
            if let Some(index) = initiator {
                members.push(TeamMember::default_of(&self.sessions[index]));
            }
            members.push(member);
            self.save_team_joins(members)
        })();
        if let Err(mut why) = result {
            for (index, team) in previous {
                self.sessions.at_mut(index).set_team(team);
                if let Err(e) = self.save_session(index) {
                    why.push_str(&format!(
                        " — rollback failed: {}",
                        crate::core::not_saved(&e)
                    ));
                }
            }
            return Err(why);
        }
        if let Some(index) = default {
            self.grant_default_role_at(index, DEFAULT_ROLE.to_owned());
        }
        self.sync_service_teammates();
        Ok(())
    }

    pub(in crate::core) fn publish_member(&mut self, member: TeamMember) {
        self.sync_service_teammates();
        self.team_event(Event::Join(member));
    }

    pub fn join_initial_role(&mut self) -> Result<(), String> {
        let requested = self.session().role();
        self.ensure_team()?;
        let initial = self.session();
        if let Some(role) = requested.as_deref()
            && let Some(member) = self.team.member(role)
            && member.session != initial.id()
            && !self.store.filed(initial.root(), initial.id())
            && let Some(at) = self.sessions.iter().position(|s| s.id() == member.session)
        {
            let token = initial.token();
            self.sessions.show(at);
            self.take_session(token);
        }
        if requested.is_some() && self.session().preset_role() != requested {
            let notes = self.change_role(requested)?;
            self.note_resolved(notes);
            return Ok(());
        }
        self.join_member(self.sessions.front()).map(|_| ())
    }

    /// Whether the saved roster puts `session` in the repository team, as a
    /// member or as an unmigrated legacy `primary_session.Open`.
    pub(in crate::core) fn saved_session_in_team(&self, session: &Session) -> bool {
        let Ok(Some((roster, legacy))) = Roster::load(&self.team_roster_path()) else {
            return false;
        };
        roster.contains(session.id())
            || legacy.is_some_and(|old| {
                old.session.as_str() == session.id() && old.workspace.as_path() == session.root()
            })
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
                let id = self.sessions[at].id().to_owned();
                let session = self.sessions.at_mut(at);
                session.set_team(None);
                if session.is_default_role() {
                    session.set_role(None);
                    if let Some(services) = &self.services {
                        services.set_role(&id, None);
                    }
                }
                if let Err(e) = self.save_session(at) {
                    notes.push(crate::core::not_saved(&e));
                }
            }
        }
        self.sync_service_teammates();
        Ok(crate::input::notice(notes))
    }
}
