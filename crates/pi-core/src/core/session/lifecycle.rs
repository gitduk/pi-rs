use super::*;

impl Core {
    fn becomes(&mut self, state: SessionState) {
        let old_id = self.session().id().to_owned();
        if state.id != old_id {
            crate::core::dial::forget_session(&old_id);
        }
        if let Some(services) = &self.services {
            services.unbind(&old_id);
        }
        let session = self.session_mut();
        session.close_inputs();
        session.state = state;
        // The old session's views are not the new one's, and binding only adds
        // the views a session left: drop these before it reads back its own.
        session.checkout.ctx.viewed = Default::default();
        session.checkout.ctx = session
            .checkout
            .ctx
            .clone()
            .with_session(&session.state.id, pi_store::spill_root());
        let resolved = self.session().resolved().clone();
        let archive = self.archive(self.session().root().to_path_buf());
        let retry = resolved.retry;
        let host = self.arm_host();
        self.session_mut()
            .rearm_host(resolved, archive, retry, host, |agent| {
                // Detached children retain the meter belonging to their original session.
                agent.meter = Arc::default();
            });
        tracing::debug!(target: "pi::session", session = self.session().id(), "session selected");
    }
    // The session being left has to survive the switch, or it is thrown
    // away: saved first, and the switch refused when that fails. An empty
    // one with nothing filed since its last save has nothing to keep; a run
    // in flight saves its own.
    pub(in crate::core) fn leave(&mut self, what: &str) -> Result<(), String> {
        let state = &self.session().state;
        let keep = state
            .transcript
            .home()
            .is_some_and(|s| state.filed || !s.is_empty());
        if !keep {
            return Ok(());
        }
        self.save().map_err(|e| {
            let why = refused(what, e);
            format!("still on this session — {}", crate::core::not_saved(&why))
        })
    }
    /// `/new`: leave the session in front for a fresh one on a fresh team,
    /// refused when the one being left cannot be saved.
    pub(in crate::core) fn new_session(&mut self) -> Result<String, String> {
        self.leave("new")?;
        let said = self.clear_team()?;
        let had_role = self.session().role().is_some();
        self.fresh_session_with_role(None);
        if had_role {
            let notes = self.apply_role();
            self.note_resolved(notes);
        }
        Ok(said)
    }

    // Fresh, unnamed session; the old transcript stays on disk. Says nothing:
    // the rebuilt screen is already empty and the id is the surface's business.
    pub(in crate::core) fn fresh_session(&mut self) {
        let role = self.session().role();
        self.fresh_session_with_role(role);
    }

    fn fresh_session_with_role(&mut self, role: Option<String>) {
        let id = session::new_id();
        let claim = self.store.claim(self.session().root(), &id).ok();
        self.becomes(SessionState::new(
            id,
            session::now(),
            Some(Chat::default()),
            None,
            role,
            claim,
            None,
        ));
    }
    // Take a stored transcript as the running one — entries, title and id.
    // Parting with what is being left is the caller's; they differ on when.
    fn adopt_session(
        &mut self,
        stored: Stored,
        claim: session::Claim,
    ) -> Result<Vec<String>, String> {
        self.adopt_session_in(stored, claim, true)
    }

    pub(in crate::core) fn adopt_session_in(
        &mut self,
        stored: Stored,
        claim: session::Claim,
        resolve_role: bool,
    ) -> Result<Vec<String>, String> {
        let was_preset = self.session().preset_role();
        let (id, title, role, created) = (
            stored.id.clone(),
            stored.title.clone(),
            stored.role.clone(),
            stored.created,
        );
        let messages = crate::execution::messages::Messages::load(
            message::SessionId::new(id.clone()).map_err(|e| refused("resume", e.into()))?,
            &self.store.path_of(self.session().root(), &id),
        )
        .map_err(|e| refused("resume", e))?;
        let spent = stored.spent;
        let member = self.team.member_for_session(&id).cloned();
        let (role, default_role, team) = match member {
            Some(m) => (Some(m.role), m.default_role, Some(self.team_id())),
            None => (role, false, None),
        };
        let kept =
            pi_store::statusline::Shown::read(&self.store.session_dir(self.session().root(), &id));
        let mut state = SessionState::new(
            id,
            created,
            Some(stored.into_session()),
            title,
            role,
            Some(claim),
            kept,
        );
        if default_role {
            state
                .role
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .default = true;
        }
        state.team = team;
        state.messages = messages;
        // Only detach once the replacement has been fully validated.
        if self.team.contains(self.session().id()) && !self.team_store.read_only() {
            let was_id = self.session().id().to_owned();
            self.save_membership(self.sessions.front(), None)?;
            self.team_event(crate::core::team::Event::Leave(was_id));
        }
        self.becomes(state);
        self.session().checkout.agent.meter.reset(spent);
        let mut notes = if resolve_role && self.session().preset_role() != was_preset {
            self.apply_role()
        } else {
            Vec::new()
        };
        // The id (timestamp+pid) is nothing to read; only a title is worth a
        // line.
        if let Some(title) = self
            .session()
            .state
            .title
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_deref()
        {
            notes.insert(0, format!("resumed “{title}”"));
        }
        Ok(notes)
    }
    /// `/mv`: the conversation in front carries on in `dir`, and all the tree
    /// decides is decided again there; whole or not at all.
    pub(in crate::core) fn move_to(&mut self, dir: &str) -> Result<Step, String> {
        let from = self.session().root().to_path_buf();
        let failed = |e: anyhow::Error| format!("not moved — {}", refused("mv", e));
        let target = match dir.strip_prefix('~') {
            Some(rest) if rest.is_empty() || rest.starts_with('/') => {
                let home = crate::core::instructions::home()
                    .ok_or_else(|| failed(anyhow::anyhow!("$HOME is not set")))?;
                home.join(rest.trim_start_matches('/'))
            }
            _ => from.join(dir),
        };
        let settings = Settings::load(self.pinned.config.as_deref(), &target).map_err(failed)?;
        let config = settings.config().map_err(failed)?;
        let ws = tool::Workspace::new(&target)
            .and_then(|ws| crate::core::resolve::fence(ws, &config, &self.pinned))
            .map_err(|e| failed(anyhow::anyhow!("{}: {e}", target.display())))?;
        let to = ws.root().to_path_buf();
        if to == from {
            return Ok(Step::Notice(format!("already in {}", to.display())));
        }
        if self.team_active() && crate::core::worktree::main_root(&to) != self.team_root {
            return Err("cannot move a team conversation to another repository".into());
        }
        let Some(empty) = self.session().session().map(|s| s.is_empty()) else {
            return Err("a run has the transcript — wait for it to end".into());
        };
        // Filed under the root it was written in before anything moves.
        if !empty {
            self.save().map_err(failed)?;
        }

        let locks = self.file_locks_at(&to);
        let mut said = self.adopt(config, ws, Some(settings), None)?;
        // Built, not kept: a `Ctx`'s tables key on absolute paths in one tree.
        let id = self.session().state.id.clone();
        let ws = self.session().ctx().workspace.clone();
        let mut ctx = Ctx::new(ws).with_session(&id, pi_store::spill_root());
        if let Some(locks) = locks {
            ctx = ctx.with_file_locks(locks);
        }
        *self.session_mut().ctx_mut() = ctx;

        // The record follows under the same id, with its artifacts and children.
        let messages = self.session().messages();
        let previous_archive = messages.detach_archive();
        self.session_mut().state.reclaim(None);
        let claim = if self.store.filed(&from, &id) {
            match self.store.relocate(&to, &id) {
                Ok(claim) => Some(claim),
                Err(e) => {
                    tracing::warn!(target: "pi::session", error = %e, "the session record did not move");
                    said.push(format!("its record stays under {} — {e:#}", from.display()));
                    self.store.claim(&to, &id).ok()
                }
            }
        } else {
            self.store.claim(&to, &id).ok()
        };
        self.session_mut().state.reclaim(claim);
        if let Some(previous) = previous_archive {
            let moved = self.store.path_of(&to, &id);
            let path = if moved.exists() { &moved } else { &previous };
            messages.attach_archive(path).map_err(failed)?;
        }
        tracing::debug!(target: "pi::session", session = %id, workspace = %to.display(), "session moved");
        if let Some(executions) = self.executions.clone() {
            let services = self.services.clone();
            executions.rehome(&from, &to, &id);
            self.session_mut()
                .bind_inputs(&executions, services.as_ref());
        }
        // Earlier calls name paths against the old root; nothing rewrites them.
        self.session_mut().push_note(&format!(
            "The workspace moved from {} to {}: relative paths earlier in this \
             conversation are relative to {}.",
            from.display(),
            to.display(),
            from.display()
        ));
        said.insert(0, format!("now in {}", to.display()));
        if self.team.contains(&id) {
            self.join_member(self.sessions.front())?;
        }
        Ok(Step::Moved(crate::input::notice(said)))
    }
    /// Record startup notes on the front session before the surface renders its banner.
    pub fn note_resolved(&mut self, notes: impl IntoIterator<Item = String>) {
        let mut notes = notes.into_iter().peekable();
        if notes.peek().is_some() {
            Arc::make_mut(&mut self.session_mut().checkout.resolved)
                .notes
                .extend(notes);
        }
    }

    /// Equip the active one-shot session with a foreground shell and report any
    /// role-requested tool still missing afterward.
    pub fn arm_foreground_shell(&mut self) -> Option<String> {
        let session = self.session_mut();
        let agent = Arc::make_mut(&mut session.checkout.agent);
        let patch = Arc::make_mut(&mut agent.brief);
        patch.registry = crate::core::shells::foreground(std::mem::take(&mut patch.registry));
        session
            .checkout
            .resolved
            .role_tools
            .as_deref()
            .and_then(|names| crate::core::resolve::missing_role_tools(&patch.registry, names))
    }

    pub(in crate::core) fn open_session(
        &mut self,
        ws: tool::Workspace,
        like: usize,
    ) -> Result<(), String> {
        self.open_session_with_role(ws, like, None)
    }

    // Open a workspace as a new session in front, on session `like`'s agent; whole
    // or not at all. Which session it takes up is the caller's.
    pub(in crate::core) fn open_session_with_role(
        &mut self,
        ws: tool::Workspace,
        like: usize,
        role: Option<&str>,
    ) -> Result<(), String> {
        let root = ws.root().to_path_buf();
        let failed = |e| format!("nothing opened — {}", refused("session", e));
        let settings = Settings::load(self.pinned.config.as_deref(), &root).map_err(failed)?;
        let config = settings.config().map_err(failed)?;
        let config = self
            .catalog
            .enrich(&settings, &self.pinned, config)
            .map_err(failed)?;
        let ws = crate::core::resolve::fence(ws, &config, &self.pinned)
            .map_err(|e| failed(anyhow::anyhow!(e)))?;
        let mcp = crate::core::mcp::Live::default();
        let mut resolved = crate::core::resolve::resolve(
            &self.pinned,
            &ws,
            &config,
            &settings,
            None,
            self.surface,
            &mcp,
            role,
        )
        .map_err(failed)?;
        let ws = ws.with_fenced(!matches!(resolved.ceiling, tool::Tier::Exec));
        resolved.catalog_generation = self.catalog.generation();

        // The model travels; what the root decides does not. A switch changes
        // workspaces, and which model is answering was a decision made elsewhere.
        let agent = &self.sessions[like].checkout.agent;
        let archive = self.archive(root.clone());
        let mut ag = (**agent).clone();
        // Before `arm`, which hands the meter on to the subagent it builds.
        ag.meter = Arc::default();
        let (replacement, notes) = crate::core::dial::replacement(
            &self.pinned,
            &config,
            ag.spec(),
            self.sessions[like]
                .environment()
                .settings
                .loses_approval_to(&settings),
        );
        resolved.notes.extend(notes);
        if let Some(dialled) = replacement {
            ag.retarget(dialled.transport, dialled.spec);
        }
        let retry = crate::core::retry(&config);
        let writer = crate::core::dial::summary_writer(&self.pinned, &config).map_err(failed)?;
        ag.compactor = Arc::new(agent::Summarizing::new(writer, retry.idle));
        let resolved = arm_with_team(
            &mut ag,
            Arc::new(resolved),
            archive,
            retry,
            self.executions.clone(),
            self.runtime.team_bridge(),
        );

        // Built, not cloned from the session being left: a `Ctx`'s tables key on
        // absolute paths in one tree, and none of that session's describe this.
        // Share `FileLocks` with any open session already in the same workspace.
        let allow_mcp = matches!(resolved.ceiling, tool::Tier::Exec);
        let mut ctx = tool::Ctx::new(ws);
        if let Some(locks) = self.file_locks_at(&root) {
            ctx = ctx.with_file_locks(locks);
        }
        // Build environment with `mcp` before starting servers so `McpHost`
        // can be attached with the new session's ID before `initialize` runs.
        let environment = crate::core::environment::Environment::new(
            Arc::new(config),
            settings,
            resolved.commands.clone(),
            mcp,
        );
        self.sessions.push_ahead(Session::opened(Opening::new(
            Arc::new(ag),
            resolved,
            ctx,
            environment,
        )));
        if let Some(table) = self.executions.clone() {
            let services = self.services.clone();
            self.session_mut().bind_inputs(&table, services.as_ref());
            if allow_mcp {
                let ask: Arc<dyn ::execution::channel::Ask> =
                    Arc::new(crate::driver::background::Commands::new(table));
                let session = self.session();
                session.checkout.environment.mcp.set_host(Arc::new(
                    crate::core::mcp::McpHost::new(
                        ask,
                        session.root().to_path_buf(),
                        &session.checkout.agent,
                        retry.idle,
                        session.id().to_owned(),
                    ),
                ));
            }
        }
        {
            let session = self.session();
            let config = session.environment().config.clone();
            session.environment().mcp.sync_if(&config, &root, allow_mcp);
        }
        if let Some(notes) = self.refresh_model_config() {
            Arc::make_mut(&mut self.session_mut().checkout.resolved)
                .notes
                .extend(notes);
        }
        self.in_force();
        Ok(())
    }

    fn file_locks_at(&self, root: &Path) -> Option<tool::FileLocks> {
        self.session_at(root)
            .map(|existing| self.sessions[existing].ctx().file_locks.clone())
    }

    pub(in crate::core) fn refresh_front(&mut self) -> String {
        let notes = self.refresh_config().unwrap_or_default();
        self.in_force();
        crate::input::notice(notes)
    }

    /// Open a session in the current workspace on a fresh session. A name
    /// labels it as its title, never a role; why it is being opened is the
    /// caller's.
    pub(in crate::core) fn open_named_session(&mut self, name: Option<&str>) -> Result<(), String> {
        let title = match name.map(str::trim) {
            None => None,
            Some(raw) => {
                let trimmed = raw.strip_prefix('@').unwrap_or(raw).trim();
                if trimmed.is_empty() {
                    return Err(refused(
                        "session",
                        anyhow::anyhow!("a name cannot be empty"),
                    ));
                }
                Some(trimmed.to_string())
            }
        };
        self.leave("session")?;
        let ws = self.session().workspace().clone();
        self.open_session_with_role(ws, self.sessions.front(), None)?;
        self.fresh_session_with_role(None);
        if let Some(title) = title {
            self.session_mut().set_title(Some(title));
        }
        Ok(())
    }

    /// Enter (or create) `name`'s worktree relative to `origin` and switch to
    /// or open a session in it. When `set_role` is true and the checkout is a
    /// linked worktree whose active session has no role yet, assign `@tree.name`.
    pub(in crate::core) fn open_worktree_session(
        &mut self,
        origin: &std::path::Path,
        name: &str,
        set_role: bool,
    ) -> Result<WorktreeOpened, String> {
        let tree = Self::session_tree(origin, name, set_role)?;
        let ws = tool::Workspace::new(&tree.path).map_err(|e| {
            crate::input::refused("session", anyhow::anyhow!("{}: {e}", tree.path.display()))
        })?;
        let check_role = |role: Option<&str>| -> Result<(), String> {
            if set_role
                && let Some(existing) = role
                && existing != name
            {
                return Err(format!(
                    "worktree {name} already has role @{existing}, cannot join as @{name}"
                ));
            }
            Ok(())
        };
        let already_here = ws.root() == self.session().root();
        let (opened, mut notes) = if already_here && set_role && self.session().role().is_none() {
            self.open_session_with_role(ws, self.sessions.front(), Some(name))?;
            self.fresh_session_with_role(None);
            (true, Vec::new())
        } else if already_here {
            check_role(self.session().role().as_deref())?;
            (false, Vec::new())
        } else {
            self.leave("session")?;
            if let Some(i) = self.session_at(ws.root()) {
                check_role(self.sessions[i].role().as_deref())?;
                self.sessions.show(i);
                let reload = self.refresh_front();
                let notes = (!reload.is_empty()).then_some(reload).into_iter().collect();
                (false, notes)
            } else {
                let saved = self.store.take_latest(ws.root()).inspect_err(|e| {
                    tracing::debug!(target: "pi::session", error = %e, "no session to resume in this workspace");
                }).ok();
                let stored_role = saved
                    .as_ref()
                    .and_then(|(stored, _)| stored.role.as_deref());
                check_role(stored_role)?;
                let target = stored_role.or(set_role.then_some(tree.name.as_str()));
                self.open_session_with_role(ws, self.sessions.front(), target)?;
                let mut notes = Vec::new();
                if let Some((stored, claim)) = saved {
                    let had_role = stored.role.is_some();
                    notes = self
                        .adopt_session_in(stored, claim, false)
                        .unwrap_or_else(|why| {
                            self.fresh_session();
                            vec![why]
                        });
                    if had_role && self.session().role().is_some() {
                        notes.extend(self.apply_role_model());
                    }
                } else {
                    self.fresh_session();
                }
                (true, notes)
            }
        };
        let role = self.assign_worktree_role(&tree, set_role, opened, &mut notes);
        Ok(WorktreeOpened {
            tree,
            role,
            opened,
            already_here,
            notes,
        })
    }

    fn session_tree(
        origin: &Path,
        name: &str,
        set_role: bool,
    ) -> Result<crate::core::worktree::Tree, String> {
        let tree = crate::core::worktree::enter(origin, name)
            .map_err(|e| crate::input::refused("session", e))?;
        if set_role && tree.main {
            return Err(format!(
                "cannot isolate @{name}: {name} names the main checkout"
            ));
        }
        Ok(tree)
    }

    fn assign_worktree_role(
        &mut self,
        tree: &crate::core::worktree::Tree,
        set_role: bool,
        pre_resolved: bool,
        notes: &mut Vec<String>,
    ) -> Option<String> {
        if !set_role {
            return self.session().role();
        }
        if let Some(existing) = self.session().role() {
            return Some(existing);
        }
        let role = tree.name.clone();
        self.grant_role(Some(role.clone()));
        self.push_role_note(&role);
        if pre_resolved {
            notes.extend(self.apply_role_model());
        } else {
            notes.extend(self.apply_role());
        }
        Some(role)
    }

    /// Reuse a local role or open its preset against `team_root`. The caller restores focus.
    pub(in crate::core) fn open_role_session(
        &mut self,
        role: &str,
        initiator: Option<u64>,
    ) -> Result<crate::core::team::LocalTarget, String> {
        use crate::core::team::LocalTarget;
        self.default_initiator(initiator, role)?;
        if let Some(at) = self.local_role(role, None) {
            self.join_member_from(at, initiator)?;
            return Ok(LocalTarget::existing(&self.sessions[at]));
        }
        let preset = self
            .team_agents()
            .into_iter()
            .find(|a| a.name == role)
            .ok_or_else(|| format!("no active session or agent preset named @{role}"))?;
        // A worktree selects the files for a new role. The current session
        // and unrelated archives in that directory keep their own histories.
        let root = if preset.workspace == subagent::WorkspaceMode::Worktree {
            Self::session_tree(&self.team_root, role, true)?.path
        } else {
            self.team_root.clone()
        };
        let ws = tool::Workspace::new(&root)
            .map_err(|e| refused("session", anyhow::anyhow!("{}: {e}", root.display())))?;
        let caller = self.session().token();
        let like = self.first_team_member().unwrap_or(self.sessions.front());
        self.open_session_with_role(ws, like, Some(role))?;
        let token = self.session().token();
        let opened = self
            .session()
            .resolved()
            .agents
            .iter()
            .find(|a| a.name == role);
        let result = if opened != Some(&preset) {
            Err(format!(
                "preset @{role} changed while opening the session — reload and try again"
            ))
        } else {
            self.fresh_session_with_role(Some(role.to_string()));
            self.push_role_note(role);
            let _ = self.apply_role_model();
            self.join_member_from(self.sessions.front(), initiator)
        };
        if let Err(mut why) = result {
            if let Some(at) = self.position_of(caller) {
                self.sessions.show(at);
            }
            // Only the fresh target can be discarded. A reused role returns
            // above and its original archive must survive a failed join.
            if let Some(target) = self.take_session(token)
                && target.queue().is_empty()
                && self.store.filed(target.root(), target.id())
                && let Err(e) = self.store.remove(target.root(), target.id())
            {
                why.push_str(&format!(" — could not discard unused session: {e:#}"));
            }
            return Err(why);
        }
        Ok(LocalTarget {
            newly_spawned: true,
            ..LocalTarget::existing(self.session())
        })
    }

    fn push_role_note(&mut self, role: &str) {
        let id = self.session().id().to_string();
        self.session_mut().push_note(&format!(
            "This session's id is {id} and its team role is @{role}."
        ));
    }

    /// Close the active session, preserving its saved session on disk.
    pub(in crate::core) fn close_session(&mut self) -> Result<Step, String> {
        if self.sessions.len() <= 1 {
            return Err("only one session is open".into());
        }
        if self.session().is_running() {
            return Err("a run is active in this session — stop it first".into());
        }
        // Closing a teammate ends the part it played, so the team it leaves
        // keeps one feed rather than a member nobody can reach.
        self.load_team_for_member();
        let id = self.session().id().to_string();
        let member = self.team.contains(&id) && !self.team_store.read_only();
        if member {
            self.save_membership(self.sessions.front(), None)?;
        } else {
            self.leave("session")?;
        }
        let closing = self.session().token();
        let front = self.sessions.front();
        let next = if front + 1 < self.sessions.len() {
            front + 1
        } else {
            front - 1
        };
        self.sessions.show(next);
        self.take_session(closing);
        if member {
            self.save_team_event(crate::core::team::Event::Leave(id))?;
        }
        Ok(Step::Notice(self.refresh_front()))
    }

    /// Switch to the next or previous open session, wrapping around.
    pub fn step_session(&mut self, forward: bool) -> Result<Option<String>, String> {
        let n = self.sessions.len();
        if n < 2 {
            return Ok(None);
        }
        let at = self.sessions.front();
        let next = if forward {
            (at + 1) % n
        } else {
            (at + n - 1) % n
        };
        self.switch_session(next)
    }

    /// Switch directly to the open session at `next`.
    pub fn select_session(&mut self, next: usize) -> Result<Option<String>, String> {
        if next >= self.sessions.len() || next == self.sessions.front() {
            return Ok(None);
        }
        self.switch_session(next)
    }

    fn switch_session(&mut self, next: usize) -> Result<Option<String>, String> {
        self.leave("session")?;
        self.sessions.show(next);
        Ok(Some(self.refresh_front()))
    }
    /// The sessions a restart left open, `(root, filed session)` in the order they
    /// were in, opened again around the one in front, each on its own session
    /// and model. What does not come back is said under the front one's banner,
    /// not fatal.
    pub fn reopen(&mut self, sessions: &[(std::path::PathBuf, Option<String>)]) {
        let front = self.sessions.ahead().token();
        let like = self.sessions.front();
        let claimed: std::collections::HashSet<&str> = sessions
            .iter()
            .filter_map(|(_, id)| id.as_deref())
            .collect();
        let mut order: Vec<u64> = Vec::new();
        let mut said = Vec::new();
        for (root, id) in sessions {
            let ws = match tool::Workspace::new(root) {
                Ok(ws) => ws,
                Err(e) => {
                    said.push(format!("{}: not reopened — {e}", root.display()));
                    continue;
                }
            };
            let existing = match id.as_deref() {
                Some(existing_id) => self.sessions.iter().find(|session| {
                    session.root() == ws.root()
                        && session.id() == existing_id
                        && !order.contains(&session.token())
                }),
                None => self.sessions.iter().find(|session| {
                    session.root() == ws.root()
                        && !order.contains(&session.token())
                        && !claimed.contains(session.id())
                }),
            };
            if let Some(existing) = existing {
                order.push(existing.token());
                continue;
            }
            if let Some(id) = id {
                // Carried over, not chosen: nothing to say about which one it is.
                match self.store.take(ws.root(), id) {
                    Ok((stored, claim)) => {
                        let model = stored.model.clone();
                        let role = stored.role.clone();
                        if let Err(why) = self.open_session_with_role(ws, like, role.as_deref()) {
                            said.push(format!("{}: {why}", root.display()));
                            continue;
                        }
                        match self.adopt_session_in(stored, claim, false) {
                            Ok(notes) => {
                                said.extend(notes);
                                said.extend(self.rejoin(&model));
                            }
                            Err(why) => {
                                self.fresh_session();
                                said.push(why);
                            }
                        }
                    }
                    Err(e) => {
                        if let Err(why) = self.open_session(ws, like) {
                            said.push(format!("{}: {why}", root.display()));
                            continue;
                        }
                        self.fresh_session();
                        said.push(format!("{}: started afresh — {e:#}", root.display()));
                    }
                }
            } else {
                if let Err(why) = self.open_session(ws, like) {
                    said.push(format!("{}: {why}", root.display()));
                    continue;
                }
                self.fresh_session();
            }
            order.push(self.session().token());
        }
        self.sessions.sort_keeping(front, |session| {
            order
                .iter()
                .position(|&token| token == session.token())
                .unwrap_or(usize::MAX)
        });
        said.extend(self.refresh_model_config().unwrap_or_default());
        self.in_force();
        for line in &said {
            tracing::warn!(target: "pi::session", said = %line, "reopen");
        }
        if !said.is_empty() {
            let session = self.session_mut();
            Arc::make_mut(&mut session.checkout.resolved)
                .notes
                .extend(said);
        }
    }
    // Back on the model the session last ran, as a `--resume` start is; says
    // only what that start would.
    pub(in crate::core) fn rejoin(&mut self, model: &str) -> Vec<String> {
        let root = self.session().root().display().to_string();
        match self.dial_for(model, pi_store::config::ModelOrigin::Resumed) {
            Ok(None) => Vec::new(),
            Ok(Some(dialled)) => {
                let said = dialled.warning.iter().chain(&dialled.assumed);
                let said = said.map(|line| format!("{root}: {line}")).collect();
                self.retarget(dialled.transport, dialled.spec);
                said
            }
            Err(why) => vec![format!("{root}: {why}")],
        }
    }
    // Switches transcript, name and id; the model does not change — reasoning
    // from a different model is demoted the same way as after `/model`.
    pub(in crate::core) fn resume(&mut self, id: &str) -> Result<Vec<String>, String> {
        message::SessionId::new(id.to_owned()).map_err(|e| refused("resume", e.into()))?;
        // Same id is normally a no-op (else totals would zero); unless the
        // transcript itself is gone (a panicked execution), which must be reported.
        if id == self.session().state.id {
            if self.session().session().is_none() {
                return Err(
                    "this session's transcript is gone — /new starts a session here".to_string(),
                );
            }
            return Ok(Vec::new());
        }
        if self.sessions.iter().enumerate().any(|(i, session)| {
            i != self.sessions.front()
                && session.root() == self.session().root()
                && session.id() == id
        }) {
            return Err(format!("session `{id}` is already open in another session"));
        }
        self.leave("resume")?;
        let (stored, claim) = self
            .store
            .take(self.session().root(), id)
            .map_err(|e| refused("resume", e))?;
        self.adopt_session(stored, claim)
    }
}
