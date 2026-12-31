//! The state a session owns, and the verbs that move it: `Core` is the root
//! — the store, config, commands, settings, open checkouts.
//!
//! Each verb lives with its state — see `settings.rs`, `session.rs`,
//! `status.rs`, `meter.rs`, `bash.rs`, `driver/`.

mod agents;
pub mod archive;
pub mod ask;
pub mod bash;
pub mod catalog;
pub mod context;
mod delivered;
pub mod dial;
pub mod director;
pub mod environment;
pub mod hooks;
pub mod instructions;
pub mod mask;
pub mod mcp;
pub mod memory;
pub mod meter;
mod models;
mod net;
pub mod peers;
pub mod prompt;
pub mod question;
pub mod resolve;
pub mod saves;
pub mod session;
pub mod sessions;
pub mod settings;
pub mod shells;
mod skill_paths;
pub mod status;
pub mod statusline;
pub mod team;
pub mod tell;
pub mod title;
pub mod tools;
pub mod unread;
pub mod update;
pub mod worktree;

use crate::core::session::Session;
use crate::input::commands::{Command, help, with_prompts};
use crate::input::{Builtin, Intent, Step, notice, refused, step_for};
use pi_store::config;
use pi_store::listing::Listing;
use pi_store::session::Store;
use pi_store::settings::Settings;

/// What the next pi is started with: every session as `(root, filed session)`
/// in order, the first in front, with the flags in force now (`/effort` moves
/// one).
pub struct Restart {
    pub sessions: Vec<(std::path::PathBuf, Option<String>)>,
    pub flags: Vec<String>,
}

/// Ask rtk what it is now, in the background, so `/status` can say before
/// the first command does.
pub fn warm_rtk() {
    tokio::spawn(pi_tools::rtk::warm());
}

/// The retry schedule, with the defaults the file may leave out. Read where
/// a run starts rather than kept on the agent, so a reload reaches it.
pub fn retry(config: &config::Config) -> agent::Retry {
    let mut retry = agent::Retry::default();
    if let Some(n) = config.retries {
        retry.attempts = n;
    }
    if let Some(secs) = config.idle_timeout {
        retry.idle = std::time::Duration::from_secs(secs.max(1));
    }
    retry
}

/// What every surface says when the transcript did not reach the disk: one
/// sentence, so a reworded copy cannot make one failure read as two.
pub fn not_saved(e: &impl std::fmt::Display) -> String {
    format!("the transcript was not saved: {e}")
}

/// Everything a run holds that outlives any one turn of it, and the one place
/// an intent is answered.
pub struct Core {
    pub runtime: crate::execution::host::Runtime,
    pub store: Store,
    pub catalog: catalog::Catalog,
    /// Command-line overrides shared by workspace configurations.
    pub pinned: crate::args::Pinned,
    /// Every checkout open in this run, in the order they were opened, and
    /// which of them is in front. One value: apart, the two can disagree.
    pub sessions: sessions::Sessions,
    /// Where calls that outlive their turn are kept, when a surface serves
    /// them; a run with nothing to come back to keeps no executions.
    pub executions: Option<std::sync::Arc<crate::driver::background::Table>>,
    /// Services the surface armed: each session's session gets a socket its
    /// services connect to. `None` keeps every session unbound.
    pub services: Option<std::sync::Arc<crate::driver::services::Services>>,
    /// Whether this run's session outlives it: a row nobody can come back to
    /// is not worth naming.
    pub naming: bool,
    /// Words the surface answers itself, listed beside the built-ins: each
    /// comes back as [`Step::Surface`]. Every resolve is handed them.
    pub surface: &'static [Command],
    /// Shared group-chat team timeline and incremental member context cursors.
    pub team: team::Team,
    /// The repository's main checkout, fixed where the process started: a
    /// session may move between worktrees without the team moving with it.
    pub team_root: std::path::PathBuf,
    pub team_store: team::TeamStore,
    pub director_reports: Option<tokio::sync::mpsc::UnboundedSender<director::Said>>,
}

impl Core {
    pub fn config(&self) -> &std::sync::Arc<config::Config> {
        &self.session().environment().config
    }
    #[cfg(any(test, feature = "testing"))]
    pub fn config_mut(&mut self) -> &mut std::sync::Arc<config::Config> {
        &mut self.session_mut().environment_mut().config
    }
    pub fn settings(&self) -> &Settings {
        &self.session().environment().settings
    }
    pub fn commands(&self) -> &std::sync::Arc<Vec<Command>> {
        &self.session().environment().commands
    }
    pub fn mcp(&self) -> &mcp::Live {
        &self.session().environment().mcp
    }

    // Put the session in front's command table in force: a skill belongs to one
    // tree, not another.
    fn in_force(&mut self) {
        self.in_force_at(self.sessions.front());
    }

    fn in_force_at(&mut self, at: usize) {
        let session = self.sessions.at_mut(at);
        let table = session.resolved().commands.clone();
        let environment = session.environment_mut();
        environment.prompts_seen = environment.mcp.generation();
        environment.commands = with_prompts(table, environment.mcp.prompts());
    }

    pub fn refresh_prompts(&mut self) -> bool {
        if self.mcp().generation() == self.session().environment().prompts_seen {
            return false;
        }
        self.in_force();
        true
    }

    fn model_config_changed_at(&self, at: usize) -> bool {
        let session = &self.sessions[at];
        session.resolved().catalog_generation != self.catalog.generation()
            || session.environment().settings.project()
                != config::project_file(session.root()).as_deref()
    }

    pub fn refresh_model_config(&mut self) -> Option<Vec<String>> {
        let at = self.sessions.front();
        self.model_config_changed_at(at)
            .then(|| self.refresh_config_at(at))
            .flatten()
    }

    pub fn refresh_config(&mut self) -> Option<Vec<String>> {
        self.refresh_config_at(self.sessions.front())
    }

    pub(crate) fn refresh_config_at(&mut self, at: usize) -> Option<Vec<String>> {
        let session = &self.sessions[at];
        let now = resolve::watched(&self.pinned, session.root());
        let was = &session.resolved().watched;
        let token = session.token();
        let files_changed = &now != was;
        let model_config_changed = self.model_config_changed_at(at);
        if (!files_changed && !model_config_changed)
            || session.environment().refused.as_ref() == Some(&now)
        {
            return None;
        }
        let root = session.root().to_path_buf();
        let moved: Vec<String> = now
            .iter()
            .filter(|s| !was.contains(s))
            .chain(was.iter().filter(|s| !now.iter().any(|n| n.0 == s.0)))
            .map(|(path, ..)| crate::core::instructions::short(path, &root))
            .collect();
        let reloaded = self.try_reload_at(at);
        tracing::info!(target: "pi::session", session=token, moved=%moved.join(", "), model_config_changed, refused=reloaded.as_ref().err().map(String::as_str), "workspace config checked");
        match reloaded {
            Ok(mut said) => {
                self.sessions.at_mut(at).environment_mut().refused = None;
                if files_changed {
                    said.insert(0, format!("reloaded — {}", moved.join(", ")));
                }
                Some(said)
            }
            Err(why) => {
                self.sessions.at_mut(at).environment_mut().refused = Some(now);
                Some(vec![why])
            }
        }
    }

    /// Give each session the skill commands its shelf now holds. `Some` when the
    /// table in force changed, with what is worth saying about the new skills;
    /// cheap when nothing did: one look at the directory, no parsing.
    pub fn refresh_skills(&mut self) -> Option<Vec<String>> {
        let mut moved = false;
        let mut said = Vec::new();
        for session in self.sessions.all_mut() {
            let resolved = session.resolved();
            let Some(shelf) = &resolved.shelf else {
                continue;
            };
            let (found, seen) = shelf.now();
            if seen == resolved.shelf_seen {
                continue;
            }
            let mut notes = Vec::new();
            let mut fresh = (**resolved).clone();
            fresh.commands = std::sync::Arc::new(crate::input::commands::commands(
                &found.skills,
                self.surface,
                &mut notes,
            ));
            fresh.shelf_seen = seen;
            said.extend(resolve::shelf_notes(&found));
            said.extend(notes);
            session.keep(std::sync::Arc::new(fresh));
            moved = true;
        }
        if !moved {
            return None;
        }
        self.in_force();
        said.sort();
        said.dedup();
        tracing::info!(target: "pi::session", said = %said.join("; "), "skills changed on disk");
        Some(said)
    }

    /// The session that holds the checkout at `root`, if one is open.
    pub fn session_at(&self, root: &std::path::Path) -> Option<usize> {
        self.sessions
            .iter()
            .position(|session| session.root() == root)
    }

    /// Offer background controls through each session's shell, writing into
    /// `table`, which the surface serves; re-arm sessions already open.
    pub fn enable_background(&mut self, table: std::sync::Arc<crate::driver::background::Table>) {
        self.executions = Some(table);
        for at in 0..self.sessions.len() {
            let session = &self.sessions[at];
            let retry = session.resolved().retry;
            let archive = self.archive(session.root().to_path_buf());
            let resolved = session.resolved().clone();
            self.sessions.at_mut(at).rearm(
                resolved,
                archive,
                retry,
                self.executions.clone(),
                self.services.clone(),
                |_| {},
            );
        }
    }

    /// Serve each session's services from `services`, which the surface armed;
    /// sessions already open bind their sessions' sockets from their inputs.
    pub fn enable_services(&mut self, services: std::sync::Arc<crate::driver::services::Services>) {
        for session in self.sessions.iter() {
            if let Some(ingress) = session.ingress() {
                services.bind(
                    session.id(),
                    ingress,
                    session.role(),
                    session.is_team_child(),
                );
            }
        }
        self.services = Some(services);
    }

    pub(super) fn team_id(&self) -> String {
        self.store.team_id(&self.team_root)
    }

    pub(super) fn arm_host(&self) -> session::ArmHost {
        session::ArmHost {
            executions: self.executions.clone(),
            services: self.services.clone(),
            team: self.runtime.team_bridge(),
        }
    }

    pub(super) fn sync_service_teammates(&self) {
        let Some(services) = &self.services else {
            return;
        };
        for session in self.sessions.iter() {
            services.set_teammate(session.id(), session.is_team_child());
        }
    }

    /// Connect team queries and questions from tools to the execution host.
    pub fn enable_team_bridge(&mut self) {
        self.runtime.team_bridge_enabled = true;
        for at in 0..self.sessions.len() {
            let session = &self.sessions[at];
            let retry = session.resolved().retry;
            let archive = self.archive(session.root().to_path_buf());
            let resolved = session.resolved().clone();
            let host = self.arm_host();
            self.sessions
                .at_mut(at)
                .rearm_host(resolved, archive, retry, host, |_| {});
        }
    }

    pub fn session(&self) -> &Session {
        self.sessions.ahead()
    }

    // Children file their work in the checkout they started in.
    fn archive(&self, root: std::path::PathBuf) -> std::sync::Arc<dyn agent::Archive> {
        archive::Filed::armed(self.store.clone(), root)
    }

    pub fn session_mut(&mut self) -> &mut Session {
        self.sessions.ahead_mut()
    }

    /// Where the session `token` names sits now; `None` once it is gone.
    pub fn position_of(&self, token: u64) -> Option<usize> {
        self.sessions.position_of(token)
    }
}

impl Core {
    /// Whether any session, queue, team handoff, runtime task, or background
    /// execution is still active or unfiled.
    pub fn has_pending_work(&self) -> bool {
        self.runtime_busy()
            || self.team.has_pending_work()
            || self.sessions.iter().any(|session| {
                session.is_running() || !session.queue().is_empty() || session.unsaved().is_some()
            })
            || self
                .executions
                .as_ref()
                .is_some_and(|ex| self.sessions.iter().any(|s| ex.busy(s.root())))
    }

    /// What to start the installed pi with, or `None` while it would lose
    /// something: it takes up every session's transcript, in order, and nothing
    /// else this one holds.
    pub fn restart(&mut self) -> Result<Option<Restart>, String> {
        if update::launcher().is_none() || self.has_pending_work() {
            return Ok(None);
        }
        self.restart_plan().map(Some)
    }

    fn restart_plan(&mut self) -> Result<Restart, String> {
        let mut flags = self.pinned.args();
        if !self.team.members().is_empty() && !self.team_store.read_only() {
            // Every open team member (including an empty `@pi`) must be filed
            // before restart so its ID survives and matches the saved roster.
            for at in 0..self.sessions.len() {
                let session = &self.sessions[at];
                if self.team.contains(session.id())
                    && !self.store.filed(session.root(), session.id())
                {
                    self.save_session(at).map_err(|e| not_saved(&e))?;
                }
            }
            flags.push("--restore-team".into());
        }
        let sessions: Vec<_> = (self.sessions.iter())
            .map(|session| {
                let filed = self.store.filed(session.root(), session.id());
                (
                    session.root().to_path_buf(),
                    filed.then(|| session.id().to_string()),
                )
            })
            .collect();
        // The chat in front is where the person was typing, not what they come
        // back to: the team belongs to the repository, so the first session is
        // the one the next pi opens on.
        if sessions[0].1.is_none()
            && let Some(role) = self.sessions.all()[0].preset_role()
        {
            flags.push(format!("--role={role}"));
        }
        Ok(Restart { sessions, flags })
    }

    /// Leave each saved session's executions beside its transcript, for the pi that
    /// opens that session next; an unsaved session has nowhere to keep them.
    pub fn hand_over_background(&self) {
        let Some(table) = &self.executions else {
            return;
        };
        for session in self.sessions.all() {
            let executions: Vec<_> = table
                .carried(session.root())
                .into_iter()
                .filter(|item| {
                    item.owner
                        .as_ref()
                        .is_none_or(|owner| owner.session == session.id())
                })
                .collect();
            if !self.store.filed(session.root(), session.id()) {
                if !executions.is_empty() {
                    tracing::warn!(target: "pi::background", executions = executions.len(), session = session.id(), "not carried: session never saved");
                }
                continue;
            }
            let path = self.store.background_path(session.root(), session.id());
            if let Err(e) = crate::driver::background::hand_over(&path, &executions) {
                tracing::warn!(target: "pi::background", error = %e, path = %path.display(), executions = executions.len(), "not carried");
            }
        }
    }

    /// List again the executions an earlier pi left with each session's session.
    pub fn revive_commands(&self) {
        let Some(table) = &self.executions else {
            return;
        };
        for session in self.sessions.all() {
            let path = self.store.background_path(session.root(), session.id());
            let carried = match crate::driver::background::take_over(&path) {
                Ok(carried) => carried,
                Err(e) => {
                    tracing::warn!(target: "pi::background", error = %e, path = %path.display(), "carried executions lost");
                    continue;
                }
            };
            for execution in carried {
                // A session moved here from another checkout: its executions ran there.
                if execution.root != session.root() {
                    tracing::warn!(target: "pi::background", execution = execution.id, root = %execution.root.display(), "no session to carry it to");
                    continue;
                }
                let rerun = pi_tools::bash::rerun(execution.again.clone(), session.ctx());
                table.revive(execution, rerun);
            }
        }
    }

    /// Carry out an intent, or say what the surface must do to carry it out.
    ///
    /// Exhaustive with no catch-all, like `Intent::fate`: the arms a surface
    /// answers for itself are named rather than swept up, so a new intent has
    /// to say which side of that line it falls on.
    pub fn dispatch(&mut self, intent: Intent) -> Step {
        match intent {
            Intent::Bash(command) => Step::Bash(command),
            // The shell already runs commands beside the turn, reports them
            // and carries them over; a `!!` is that, asked for by hand.
            Intent::Background(command) => Step::Tool {
                name: pi_tools::bash::Bash::NAME.to_string(),
                args: serde_json::json!({ "command": command, "background": true }),
            },
            Intent::Prompt(send) => self.prompt_step(send),
            Intent::Surface { word, args } => Step::Surface { word, args },
            Intent::Tool { name, args } => {
                match crate::input::commands::call_of(
                    &name,
                    &args,
                    &self.session().agent().brief.registry,
                ) {
                    Ok(args) => Step::Tool { name, args },
                    Err(why) => Step::Notice(why),
                }
            }
            Intent::Builtin(builtin) => self.builtin(builtin),
            Intent::Other { word, args } => {
                let delivered = self.session().session().map(delivered::names);
                step_for(self.commands(), &word, &args, delivered.as_ref())
            }
        }
    }

    // A built-in command, carried out. Exhaustive for the reason `dispatch` is.
    fn builtin(&mut self, builtin: Builtin) -> Step {
        match builtin {
            Builtin::Quit => Step::Quit,
            Builtin::Help => Step::Handled(help(
                self.commands(),
                &self.session().agent().brief.registry,
            )),
            Builtin::Status => Step::Handled(self.status()),
            Builtin::Mask => Step::Handled(mask::listing(self.session().id())),
            Builtin::Context(arg) => Step::Handled(self.context(&arg)),
            // Bare, it is asked; with a level, a change the surface shows.
            Builtin::Effort(arg) if arg.trim().is_empty() => {
                Step::Handled(Listing::say(self.effort("")))
            }
            Builtin::Effort(arg) => Step::Notice(notice(self.effort(&arg))),
            Builtin::Mcp(arg) => self.mcp().command(&arg),
            Builtin::Trust(arg) => self.trust_step(&arg),
            Builtin::Untrust(arg) => self.untrust_step(&arg),
            Builtin::New => match self.new_session() {
                Ok(said) => Step::Swap(said),
                Err(why) => Step::Notice(why),
            },
            Builtin::Resume(name) if name.trim().is_empty() => {
                Step::Notice("/resume takes the id of a session".into())
            }
            Builtin::Resume(name) => match self.resume(name.trim()) {
                Ok(said) => Step::Swap(notice(said)),
                Err(why) => Step::Notice(why),
            },
            Builtin::Rewind(id) => self.rewind_step(id.trim()),
            Builtin::Title(title) => self.title_step(title),
            Builtin::Role(role) => self.role_step(role),
            Builtin::Compact(focus) => Step::Compact(Some(focus).filter(|f| !f.is_empty())),
            Builtin::ListModels => Step::Handled(self.model_listing()),
            Builtin::RefreshModels => {
                let config = self.config().clone();
                self.catalog.refresh(&self.pinned, &config);
                self.catalog.publish_status(self.session().resolved());
                Step::Handled(self.model_listing())
            }
            Builtin::Model(name) => Step::Notice(notice(self.switch(&name))),
            Builtin::Mv(dir) => match dir.trim() {
                "" => Step::Handled(Listing::say([self.session().root().display().to_string()])),
                dir => self.move_to(dir).unwrap_or_else(Step::Notice),
            },
            Builtin::Session(names) => self.session_step(&names),
            Builtin::CloseSession => self.close_session().unwrap_or_else(Step::Notice),
            Builtin::Peers => Step::Handled(self.peers_listing()),
            Builtin::Tell(args) => self.tell_step(&args),
            Builtin::Edit(name) => self.edit(&name),
        }
    }

    fn rewind_step(&mut self, id: &str) -> Step {
        if let Some(policy) = match id {
            "redo" => Some(pi_store::session::checkpoints::RestorePolicy::SafeOnly),
            "redo overwrite" => {
                Some(pi_store::session::checkpoints::RestorePolicy::OverwriteConflicts)
            }
            _ => None,
        } {
            let (rewound, mut notes, saved) = self.rewind_redo(policy);
            if let Err(e) = saved {
                notes.push(not_saved(&e));
            }
            return Step::Rewound(rewound, notes);
        }
        match id.parse() {
            Ok(id) => {
                // Non-interactive fallback: when called directly without a UI
                // confirmation prompt, rewind transcript only so disk files are
                // never overwritten without explicit user selection.
                let (rewound, mut notes, saved) = self.rewind_to(
                    agent::session::EntryId(id),
                    crate::core::session::RewindMode::TranscriptOnly,
                );
                if let Err(e) = saved {
                    notes.push(not_saved(&e));
                }
                Step::Rewound(rewound, notes)
            }
            Err(_) => Step::Notice("/rewind takes the id of something you said, or `redo`".into()),
        }
    }

    fn title_step(&mut self, title: String) -> Step {
        let said = if title.is_empty() {
            self.session_mut().set_title(None);
            format!("{} is untitled again", self.session().id())
        } else {
            let said = format!("{} is now “{title}”", self.session().id());
            self.session_mut().set_title(Some(title));
            said
        };
        // `/resume` reads its row off the file, so the title has to land now;
        // a run in flight has the session away and saves it later.
        match self.save() {
            Ok(()) => Step::Notice(said),
            Err(e) => Step::Notice(notice([said, not_saved(&e)])),
        }
    }

    // A name alone is a session title. Under
    // `worktree`, each name enters `<repo>/.pi/worktrees/<name>` without
    // setting a role unless prefixed with `@` (`@coder`).
    fn session_step(&mut self, args: &str) -> Step {
        let mut tokens = args.split_whitespace();
        match tokens.next() {
            Some("close") => Step::Notice("usage: /session close".into()),
            Some("stop") => self.stop_session_step(tokens.collect()),
            Some("worktree") => {
                let names: Vec<&str> = tokens.collect();
                self.with_expanded_agents(&names, Self::worktree_session_step)
            }
            Some(first) => {
                let names: Vec<&str> = std::iter::once(first).chain(tokens).collect();
                self.with_expanded_agents(&names, Self::named_sessions_step)
            }
            None => match self.open_named_session(None) {
                Ok(()) => Step::Notice("new session".to_string()),
                Err(why) => Step::Notice(why),
            },
        }
    }

    // A bare `@` stands for every agent preset — the whole team in one line.
    fn with_expanded_agents(
        &mut self,
        words: &[&str],
        run: fn(&mut Self, &[&str]) -> Step,
    ) -> Step {
        if !words.contains(&"@") {
            return run(self, words);
        }
        let agents: Vec<String> = self
            .session()
            .resolved()
            .agents
            .iter()
            .map(|agent| format!("@{}", agent.name))
            .collect();
        if agents.is_empty() {
            return Step::Notice("no agent presets here — add `.pi/agents/<name>.md`".to_string());
        }
        let mut expanded = Vec::new();
        for &word in words {
            if word == "@" {
                expanded.extend(agents.iter().cloned());
            } else {
                expanded.push(word.to_string());
            }
        }
        let refs: Vec<&str> = expanded.iter().map(String::as_str).collect();
        run(self, &refs)
    }

    fn named_sessions_step(&mut self, names: &[&str]) -> Step {
        let mut unsaved = None;
        for (opened, raw) in names.iter().enumerate() {
            let name = raw.strip_prefix('@').unwrap_or(raw);
            if let Err(why) = self.open_named_session(Some(name)) {
                return Step::Notice(notice([format!(
                    "{opened} session(s) opened before “{raw}” failed: {why}"
                )]));
            }
            if let Err(e) = self.save()
                && unsaved.is_none()
            {
                unsaved = Some(not_saved(&e));
            }
        }
        let said = match names {
            [one] => format!("{} is open", one.strip_prefix('@').unwrap_or(one)),
            many => format!(
                "{} opened: {}",
                many.len(),
                many.iter()
                    .map(|name| name.strip_prefix('@').unwrap_or(name).to_string())
                    .collect::<Vec<_>>()
                    .join(" ")
            ),
        };
        Step::Notice(notice(std::iter::once(said).chain(unsaved)))
    }

    fn worktree_session_step(&mut self, names: &[&str]) -> Step {
        let origin = self.session().root().to_path_buf();
        if names.iter().any(|name| name.starts_with('@'))
            && let Err(why) = self.ensure_team()
        {
            return Step::Notice(why);
        }
        if names.is_empty() {
            let generated = match worktree::next_name(&origin) {
                Ok(name) => name,
                Err(e) => return Step::Notice(refused("session", e)),
            };
            let opened = match self.open_worktree_session(&origin, &generated, false) {
                Ok(opened) => opened,
                Err(why) => return Step::Notice(why),
            };
            let mut lines = vec![format!("new session in {}", opened.tree.name)];
            lines.extend(opened.notes);
            if let Err(e) = self.save() {
                lines.push(not_saved(&e));
            }
            return step_with_swap(opened.opened, notice(lines));
        }
        let mut notes = Vec::new();
        let mut unsaved = None;
        let mut any_opened = false;
        let caller = self.session().token();
        let mut results = Vec::with_capacity(names.len());
        for (i, raw) in names.iter().enumerate() {
            let outcome = parse_worktree_target(raw).and_then(|(name, set_role)| {
                if set_role {
                    self.default_initiator(Some(caller), name)?;
                }
                self.open_worktree_session(&origin, name, set_role)
            });
            match outcome {
                Ok(mut res) => {
                    any_opened |= res.opened;
                    let saved = if raw.starts_with('@') {
                        match self.join_member_from(self.sessions.front(), Some(caller)) {
                            Ok(saved) => saved,
                            Err(why) => return step_with_swap(any_opened, why),
                        }
                    } else {
                        false
                    };
                    if !saved
                        && let Err(e) = self.save()
                        && unsaved.is_none()
                    {
                        unsaved = Some(not_saved(&e));
                    }
                    notes.extend(
                        std::mem::take(&mut res.notes)
                            .into_iter()
                            .filter(|n| !n.is_empty()),
                    );
                    results.push(res);
                }
                Err(why) => {
                    let msg = if i == 0 {
                        why
                    } else {
                        format!("{i} session(s) opened before “{raw}” failed: {why}")
                    };
                    return step_with_swap(any_opened, msg);
                }
            }
        }
        let headline = match results.as_slice() {
            [only] => {
                if only.already_here {
                    format!("already in {}", only.tree.name)
                } else {
                    match &only.role {
                        Some(role) if *role == only.tree.name => format!("@{role} is up"),
                        Some(role) => format!("@{role} is up in {}", only.tree.name),
                        None => format!("in {}", only.tree.name),
                    }
                }
            }
            many => format!(
                "{}: {}",
                many.len(),
                many.iter()
                    .map(|res| match &res.role {
                        Some(role) => format!("@{role}"),
                        None => res.tree.name.clone(),
                    })
                    .collect::<Vec<_>>()
                    .join(" ")
            ),
        };
        let mut lines = vec![headline];
        lines.extend(notes);
        if let Some(err) = unsaved {
            lines.push(err);
        }
        step_with_swap(any_opened, notice(lines))
    }

    fn local_role(&self, role: &str, except: Option<&str>) -> Option<usize> {
        self.sessions.iter().position(|session| {
            Some(session.id()) != except
                && session.role().as_deref() == Some(role)
                && worktree::main_root(session.root()) == worktree::main_root(self.session().root())
        })
    }

    // One place decides what the session in front plays: `/role` goes through
    // here, and so does the socket the model is told about.
    pub(super) fn grant_role(&mut self, role: Option<String>) {
        let id = self.session().id().to_string();
        self.session_mut().set_role(role.clone());
        if let Some(services) = &self.services {
            services.set_role(&id, role.as_deref());
        }
    }

    pub(super) fn grant_default_role_at(&mut self, at: usize, role: String) {
        let id = self.sessions[at].id().to_string();
        self.sessions
            .at_mut(at)
            .set_role_with_source(Some(role.clone()), true);
        if let Some(services) = &self.services {
            services.set_role(&id, Some(&role));
        }
    }

    // The role rides with the session it was given to: `/role` refiles this
    // one and the next resume reads it back off the file.
    /// Dress the session in front as its role's preset: the brief is resolved
    /// again with the role, then the session moves onto the preset's model.
    pub fn apply_role(&mut self) -> Vec<String> {
        let mut said = match self.rebuilt(None) {
            Ok(said) => said,
            Err(why) => return vec![why],
        };
        said.extend(self.apply_role_model());
        said
    }

    /// Move the session in front onto its role's model, unless `--model` named one.
    pub fn apply_role_model(&mut self) -> Vec<String> {
        if self.pinned.model.is_some() {
            return Vec::new();
        }
        let session = self.session();
        let Some(resolve) = session.resolved().subagent_models.as_ref() else {
            return Vec::new();
        };
        let Some(role) = session.preset_role() else {
            return Vec::new();
        };
        let Some(preset) = session.resolved().role_preset(&role) else {
            return Vec::new();
        };
        if preset.models.is_empty() {
            return Vec::new();
        }
        let connection =
            match subagent::resolve_connection(resolve, &preset.models, Some(&preset.name)) {
                Ok(connection) => connection,
                Err(e) => return vec![format!("role model — {e}")],
            };
        let said = connection.notes;
        if connection.spec.model != self.session().model() {
            self.retarget(connection.transport, connection.spec);
        }
        said
    }

    fn role_step(&mut self, role: String) -> Step {
        // `/role @name` completes agent presets, so the mention mark rides along.
        let role = role.strip_prefix('@').unwrap_or(&role).trim();
        let role = (!role.is_empty()).then(|| role.to_string());
        Step::Notice(self.change_role(role).map(notice).unwrap_or_else(|why| why))
    }

    fn change_role(&mut self, role: Option<String>) -> Result<Vec<String>, String> {
        if let Some(name) = &role {
            self.ensure_team()?;
            if self.local_role(name, Some(self.session().id())).is_some() {
                return Err(format!("another session already plays @{name}"));
            }
            self.check_team_role(self.sessions.front(), name)?;
        } else {
            self.load_team_for_member();
            self.team_store.ensure_writable()?;
        }
        // Loading the roster may have assigned the session its default name.
        let id = self.session().id().to_owned();
        let mut said = vec![match &role {
            Some(role) => format!("{id} is now “{role}”"),
            None => format!("{id} plays no role again"),
        }];
        if role == self.session().role() && !self.session().is_default_role() {
            self.join_member(self.sessions.front())?;
            return Ok(said);
        }
        if !self.session().queue().is_empty() {
            return Err("wait for pending inputs before changing role".into());
        }
        let note = match &role {
            Some(name) => format!("This session's id is {id} and its team role is now @{name}."),
            None => format!("This session's team role was cleared (session {id})."),
        };
        self.save_role_change(role.clone(), &note)?;
        if let Some(role) = role {
            let member = team::TeamMember::of(self.session(), role);
            self.publish_member(member);
        } else if self.team.contains(&id) {
            self.sync_service_teammates();
            self.team_event(team::Event::Leave(id));
        }
        said.extend(self.rebuilt(None)?);
        said.extend(self.apply_role_model());
        Ok(said)
    }
}

fn at_list<'a>(roles: impl IntoIterator<Item = &'a String>) -> String {
    let mut list = String::new();
    for role in roles {
        if !list.is_empty() {
            list.push_str(", ");
        }
        list.push('@');
        list.push_str(role);
    }
    list
}

// What the team reads of a turn: its last non-empty text block — the closing
// text is the message, per the discipline the prompts state — plus how many
// tool calls it made. Interim narration between calls stays in the member's
// own transcript, off the feed.
fn latest_turn_summary(chat: &agent::session::Session) -> (String, Option<String>) {
    use agent::session::Entry;
    let entries = chat.entries();
    let start = entries
        .iter()
        .rposition(|e| matches!(e, Entry::Ask { .. }))
        .map_or(0, |i| i + 1);
    let mut text = String::new();
    let mut tool_calls = 0usize;
    for entry in &entries[start..] {
        if let Entry::Answer { blocks, .. } = entry {
            for block in blocks {
                match block {
                    llm::message::AssistantContent::Text(t) if !t.text.trim().is_empty() => {
                        text = t.text.trim().to_string();
                    }
                    llm::message::AssistantContent::ToolCall(_) => {
                        tool_calls += 1;
                    }
                    _ => {}
                }
            }
        }
    }
    let summary = match tool_calls {
        0 => None,
        1 => Some("1 tool call".to_string()),
        n => Some(format!("{n} tool calls")),
    };
    (text, summary)
}

fn parse_worktree_target(raw: &str) -> Result<(&str, bool), String> {
    let Some(role) = raw.strip_prefix('@') else {
        return Ok((raw, false));
    };
    if role.is_empty() {
        return Err(refused(
            "session",
            anyhow::anyhow!("a role after `@` cannot be empty"),
        ));
    }
    if role.contains('/') {
        return Err(refused(
            "session",
            anyhow::anyhow!("`{raw}`: role names cannot contain `/`"),
        ));
    }
    Ok((role, true))
}

fn step_with_swap(swap: bool, text: String) -> Step {
    if swap {
        Step::Swap(text)
    } else {
        Step::Notice(text)
    }
}

#[cfg(test)]
mod tests {

    use crate::input::commands::{BUILTIN, Choice, EditChoice, Input, Source, Sources, commands};
    use crate::input::{Builtin, Fate, Intent, Step, read};
    use agent::session::{Entry, Prompt, Session};
    use skills::Skill;

    #[test]
    fn a_line_asks_for_the_lists_only_when_it_completes_against_one() {
        let asked = std::cell::RefCell::new(Vec::new());
        let sessions = || -> &[pi_store::session::ResumeChoice] {
            asked.borrow_mut().push("sessions");
            &[]
        };
        let worktrees = || -> &[Choice] {
            asked.borrow_mut().push("worktrees");
            &[]
        };
        let editable = || -> &[EditChoice] {
            asked.borrow_mut().push("editable");
            &[]
        };
        let mut notes = Vec::new();
        let commands = commands(&[], &[], &mut notes);
        let line = |text: &str| {
            asked.borrow_mut().clear();
            Input::new(text, text.len(), &commands, None).complete(&Sources {
                sessions: Some(&sessions),
                worktrees: Some(&worktrees),
                editable: Some(&editable),
                ..Default::default()
            });
            asked.borrow().join(",")
        };

        assert_eq!(line("fix the flaky test"), "", "a prompt completes nothing");
        assert_eq!(line("/new"), "", "a command word needs no list");
        assert_eq!(line("/model "), "", "models are not one of the two");
        assert_eq!(line("/resume "), "sessions");
        assert_eq!(line("/session worktree "), "worktrees");
        assert_eq!(line("/edit "), "editable");

        // And what the call asks for is what it completes against.
        let one = [pi_store::session::ResumeChoice {
            id: "s1".into(),
            prompt: "fix the flaky test".into(),
            title: None,
            role: None,
            touched: 0,
            rounds: 1,
            bytes: 0,
        }];
        let sessions = || &one[..];
        let offered = Input::new("/resume f", 9, &commands, None).complete(&Sources {
            sessions: Some(&sessions),
            ..Default::default()
        });
        assert_eq!(offered.len(), 1);
        assert_eq!(offered[0].line, "/resume s1");
    }

    // Enter runs the row nearest the line: an accepted id must leave only its
    // own row there, not a newer message that happens to hold its digits.
    #[test]
    fn an_accepted_rewind_id_offers_only_its_own_row() {
        let mut notes = Vec::new();
        let commands = commands(&[], &[], &mut notes);
        let said = [
            Choice {
                name: "12".into(),
                note: "the first question".into(),
            },
            Choice {
                name: "40".into(),
                note: "retry issue 12".into(),
            },
        ];
        let offered = |text: &str| -> Vec<String> {
            Input::new(text, text.len(), &commands, None)
                .complete(&Sources {
                    said: &said,
                    ..Default::default()
                })
                .into_iter()
                .map(|c| c.line)
                .collect()
        };
        assert_eq!(offered("/rewind 12"), ["/rewind 12"]);
        assert_eq!(offered("/rewind issue"), ["/rewind 40"]);
        assert!(
            offered("/rewind ISSUE").is_empty(),
            "a capital asks for exact case"
        );
        assert_eq!(
            offered("/rewind "),
            ["/rewind 40", "/rewind 12"],
            "newest first"
        );
    }

    // `/role` names the session it is given to and opens nothing; `/session`
    // opens a session per name, each labelled by that name and none with a role.
    #[test]
    fn a_role_lands_on_the_session_it_was_given_to() {
        let dir = tempfile::tempdir().unwrap();
        let transport = std::sync::Arc::new(Recording::default());
        let mut core = a_repl(dir.path(), transport, "model-a");

        core.builtin(Builtin::Role("coder".into()));
        assert_eq!(core.sessions.all().len(), 1, "a role opens no session");
        assert_eq!(core.session().role().as_deref(), Some("coder"));

        let before = core.session().id().to_string();
        core.builtin(Builtin::Session("reviewer".into()));
        assert_eq!(core.sessions.all().len(), 2, "each name opens a session");
        assert_ne!(
            core.session().id(),
            before.as_str(),
            "the name opened a new session, not the old one"
        );
        assert_eq!(core.session().title().as_deref(), Some("reviewer"));
        assert_eq!(core.session().role(), None, "a name never becomes a role");
        assert_eq!(
            core.sessions.all()[0].role().as_deref(),
            Some("coder"),
            "the session left behind keeps its role"
        );

        core.builtin(Builtin::Session("writer reader".into()));
        assert_eq!(core.sessions.all().len(), 4, "two names open two sessions");
        assert_eq!(core.session().title().as_deref(), Some("reader"));
        assert_eq!(core.sessions.all()[2].title().as_deref(), Some("writer"));

        core.builtin(Builtin::Role(String::new()));
        assert_eq!(core.session().role(), None, "a bare `/role` clears it");
    }

    fn skill(name: &str, description: &str) -> Skill {
        Skill {
            name: name.to_string(),
            description: description.to_string(),
            dir: std::path::PathBuf::from("/nowhere").join(name),
            paths: Default::default(),
            builtin: None,
            builtin_files: Vec::new(),
        }
    }

    #[test]
    fn the_closing_text_is_what_the_feed_takes_from_a_turn() {
        let mut chat = Session::default();
        chat.send_prompt("go", None);
        chat.push_assistant(vec![
            llm::message::AssistantContent::Text(llm::message::Text {
                text: "working on it".into(),
            }),
            llm::message::AssistantContent::ToolCall(llm::message::ToolCall {
                id: "call-1".into(),
                name: "read".into(),
                args: serde_json::json!({}),
            }),
        ]);
        chat.push_assistant(vec![llm::message::AssistantContent::Text(
            llm::message::Text {
                text: "done — tests green".into(),
            },
        )]);
        let (text, tools) = super::latest_turn_summary(&chat);
        assert_eq!(text, "done — tests green");
        assert_eq!(tools.as_deref(), Some("1 tool call"));
    }

    #[test]
    fn a_session_open_in_another_pi_is_not_resumed_here() {
        let dir = tempfile::tempdir().unwrap();
        let transport = std::sync::Arc::new(Recording::default());
        let mut core = a_repl(dir.path(), transport, "model-a");
        let root = dir.path().canonicalize().unwrap();
        let mut talk = agent::session::Session::default();
        talk.send_prompt("hi", None);
        core.store
            .save(
                &root,
                pi_store::session::Header {
                    id: "s2",
                    model: "model-a",
                    title: None,
                    role: None,
                    created: 0,
                    spent: Default::default(),
                },
                &talk,
            )
            .unwrap();

        let elsewhere = core.store.claim(&root, "s2").unwrap();
        let err = core.resume("s2").unwrap_err();
        assert!(err.contains("already open"), "{err}");
        drop(elsewhere);
        // A child another test is forking may hold the lock's descriptor a
        // moment longer: the release is eventual, not instant.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        let back = loop {
            match core.resume("s2") {
                Err(_) if std::time::Instant::now() < deadline => {
                    std::thread::sleep(std::time::Duration::from_millis(10))
                }
                back => break back,
            }
        };
        assert!(back.is_ok(), "{back:?}");
        assert_eq!(core.session().id(), "s2");
    }

    #[test]
    fn a_skill_written_mid_run_is_a_command_without_a_reload() {
        let dir = tempfile::tempdir().unwrap();
        let transport = std::sync::Arc::new(Recording::default());
        let mut core = a_repl(dir.path(), transport, "model-a");
        let shelf = dir.path().join("skills");
        let mut resolved = (**core.session().resolved()).clone();
        resolved.shelf = Some(std::sync::Arc::new(skills::Shelf::new([&shelf])));
        core.session_mut().keep(std::sync::Arc::new(resolved));
        core.refresh_skills();
        assert!(
            core.refresh_skills().is_none(),
            "nothing new, nothing to do"
        );

        std::fs::create_dir_all(shelf.join("haiku")).unwrap();
        std::fs::write(shelf.join("haiku/SKILL.md"), "---\ndescription: d\n---\n").unwrap();
        assert!(core.refresh_skills().is_some());
        assert!(core.commands().iter().any(|c| c.word == "/haiku"));
    }

    #[test]
    fn a_skill_cannot_take_a_built_in_word() {
        // A skill that could redefine /new would make a copied-in file the
        // owner of a word the session depends on.
        // A surface's own word holds the same way.
        let found = [
            skill("new", "not this one"),
            skill("look", "nor this"),
            skill("archify", "diagrams"),
        ];
        let words = [crate::input::commands::Command::surface(
            "/look",
            crate::input::commands::Args::None,
            "the surface's",
        )];
        let mut notes = Vec::new();
        let table = commands(&found, &words, &mut notes);
        for word in ["/new", "/look"] {
            let rows: Vec<_> = table.iter().filter(|c| c.word == word).collect();
            assert_eq!(rows.len(), 1, "{word}");
            assert!(matches!(rows[0].source, Source::Builtin), "{word}");
        }
        assert!(table.iter().any(|c| c.word == "/archify"));
        // Silently absent is how a user goes looking in the wrong place.
        assert_eq!(notes.len(), 2, "{notes:?}");
        assert!(notes[0].contains("/new"), "{}", notes[0]);
        assert!(notes[1].contains("/look"), "{}", notes[1]);
    }

    #[test]
    fn a_key_and_a_line_that_mean_the_same_thing_are_one_intent() {
        // The surface asks for it as `Intent::Builtin(Builtin::New)` too; the
        // typed word lands on the same variant, so `fate` sees one value.
        assert_eq!(read("/new", BUILTIN, None), Intent::Builtin(Builtin::New));
    }

    #[test]
    fn a_direct_tool_dispatches_beside_the_run_and_reports_bad_arguments() {
        let dir = tempfile::tempdir().unwrap();
        let mut core = a_repl(
            dir.path(),
            std::sync::Arc::new(Recording::default()),
            "model-a",
        );
        for (line, valid) in [("/read path=README.md", true), ("/read", false)] {
            let intent = read(line, BUILTIN, Some(&core.session().agent().brief.registry));
            assert!(matches!(intent.fate(), Fate::Now));
            match core.dispatch(intent) {
                super::Step::Tool { name, args } if valid => {
                    assert_eq!(name, "read");
                    assert_eq!(args, serde_json::json!({"path": "README.md"}));
                }
                super::Step::Notice(why) if !valid => assert!(why.contains("needs path")),
                step => panic!("unexpected step for {line}: {step:?}"),
            }
        }
    }

    #[test]
    fn leaving_is_never_refused() {
        // One intent for `/exit`, `/quit` and the surface's way of leaving; it
        // always proceeds — a wedged run must not trap the user.
        assert!(matches!(Intent::Builtin(Builtin::Quit).fate(), Fate::Now));
    }

    #[test]
    fn reaching_for_the_transcript_is_refused_while_a_run_holds_it() {
        for intent in [
            Intent::Builtin(Builtin::New),
            Intent::Builtin(Builtin::Resume("1756240000-1".into())),
            Intent::Builtin(Builtin::Compact(String::new())),
            Intent::Builtin(Builtin::Mv("~/elsewhere".into())),
        ] {
            assert!(
                matches!(intent.fate(), Fate::Refused(_)),
                "{intent:?} should be refused"
            );
        }
    }

    #[test]
    fn what_the_run_is_not_standing_on_goes_through() {
        for intent in [
            Intent::Builtin(Builtin::Status),
            Intent::Builtin(Builtin::Help),
            Intent::Builtin(Builtin::ListModels),
            Intent::Builtin(Builtin::Session("worktree tree".into())),
            Intent::Builtin(Builtin::Edit("AGENTS.md".into())),
            Intent::Tool {
                name: "wechat".into(),
                args: String::new(),
            },
        ] {
            assert!(
                matches!(intent.fate(), Fate::Now),
                "{intent:?} should proceed"
            );
        }
    }

    #[test]
    fn what_wants_the_model_or_the_surface_waits() {
        for intent in [
            Intent::Prompt("the bug is in parse.rs".into()),
            Intent::Bash("ls".into()),
            Intent::Other {
                word: "/commit".into(),
                args: String::new(),
            },
        ] {
            assert!(
                matches!(intent.fate(), Fate::Queued),
                "{intent:?} should wait"
            );
        }
    }

    #[test]
    fn a_bang_line_stores_what_was_typed_beside_what_was_sent() {
        let mut s = Session::new();
        s.push_bash(Prompt {
            text: "Ran `git status`\nnothing to commit".into(),
            images: Vec::new(),
            shown: Some("!git status".into()),
            relayed: None,
            context: Vec::new(),
        });

        let Entry::Bash { run: t, .. } = &s.entries()[0] else {
            panic!("a text entry")
        };
        assert!(
            t.text.contains("nothing to commit"),
            "the model reads the output"
        );
        assert_eq!(
            t.shown.as_deref(),
            Some("!git status"),
            "the reader sees the line"
        );
    }

    // One session that has spent nothing.
    pub(super) fn a_session(name: &str) -> crate::core::session::Session {
        let dir = std::env::temp_dir();
        let ws = tool::Workspace::new(&dir).expect("a workspace");
        let agent = std::sync::Arc::new(agent::Agent::new(
            std::sync::Arc::new(Recording::default()),
            test_spec("m"),
        ));
        let resolved = crate::core::session::a_resolved("");
        let environment = super::environment::Environment::fixture(resolved.commands.clone());
        crate::core::session::Session::opened(crate::core::session::Opening {
            id: name.into(),
            title: Some(name.to_string()),
            ..crate::core::session::Opening::new(agent, resolved, tool::Ctx::new(ws), environment)
        })
    }

    // A transport that records the model each request asks for, and answers
    // one empty turn.
    #[derive(Default)]
    pub(super) struct Recording {
        saw: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    }

    #[async_trait::async_trait]
    impl llm::Transport for Recording {
        async fn stream(
            &self,
            spec: &llm::model::ModelSpec,
            _req: &llm::request::Request,
        ) -> llm::Result<futures::stream::BoxStream<'static, llm::Result<llm::stream::StreamEvent>>>
        {
            self.saw.lock().unwrap().push(spec.model.clone());
            let done = Ok(llm::stream::StreamEvent::Done {
                stop: llm::stream::StopReason::EndTurn,
                usage: llm::stream::Usage::default(),
            });
            Ok(Box::pin(futures::stream::iter(std::iter::once(done))))
        }
    }

    pub(super) fn test_spec(model: &str) -> llm::model::ModelSpec {
        llm::model::ModelSpec {
            model: model.into(),
            wire_id: None,
            base_url: "http://localhost".into(),
            headers: Vec::new(),
            session_header: None,
            format: llm::model::Format::Anthropic {
                cache_control: llm::model::CacheControl::Off,
            },
            context_window: 200_000,
            max_output_tokens: 8_000,
            vision: true,
            accepts_effort: true,
            accepts_temperature: true,
            can_force_tool: true,
            pricing: llm::model::Pricing {
                input_per_mtok: 1.0,
                output_per_mtok: 2.0,
                ..Default::default()
            },
        }
    }

    fn preset(root: &std::path::Path, name: &str, content: &str) {
        let agents = root.join(".pi/agents");
        std::fs::create_dir_all(&agents).unwrap();
        std::fs::write(agents.join(format!("{name}.md")), content).unwrap();
    }

    // One session on the given transport, with a subagent hung off it.
    pub(super) fn a_repl(
        root: &std::path::Path,
        transport: std::sync::Arc<Recording>,
        model: &str,
    ) -> crate::core::Core {
        let ws = tool::Workspace::new(root).unwrap();
        let mut agent = agent::Agent::new(transport, test_spec(model));
        let store = pi_store::session::Store::new(root.join("state"));
        let file = root.join("test-settings.toml");
        std::fs::write(&file, "").unwrap();
        let pinned = crate::args::Pinned {
            config: Some(file.display().to_string()),
            ..Default::default()
        };
        let mut resolved = crate::core::session::a_resolved("standing");
        std::sync::Arc::make_mut(&mut resolved).watched = super::resolve::watched(&pinned, root);
        let resolved = crate::core::session::arm(
            &mut agent,
            resolved,
            super::archive::Filed::armed(
                pi_store::session::Store::new(root.join("state")),
                root.to_path_buf(),
            ),
            agent::Retry::default(),
            None,
        );

        let environment = super::environment::Environment::fixture(resolved.commands.clone());
        let ctx = tool::Ctx::new(ws).with_session("s1", root.join("spill"));
        let mut session = crate::core::session::Session::opened(crate::core::session::Opening {
            id: "s1".into(),
            ..crate::core::session::Opening::new(
                std::sync::Arc::new(agent),
                resolved,
                ctx,
                environment,
            )
        });
        session.return_session(agent::session::Session::default());
        crate::core::Core {
            runtime: Default::default(),
            store,
            catalog: Default::default(),
            pinned,
            sessions: crate::core::sessions::Sessions::of(session),
            executions: None,
            services: None,
            naming: false,
            surface: &[],
            team: Default::default(),
            team_root: root.to_path_buf(),
            team_store: Default::default(),
            director_reports: None,
        }
    }

    // What the child asked for, once.
    async fn run_the_child(core: &crate::core::Core) {
        let subagent = core
            .session()
            .agent()
            .brief
            .registry
            .get(subagent::Subagent::NAME)
            .unwrap();
        let ctx = tool::Ctx::new(core.session().workspace().clone());
        subagent
            .execute(
                serde_json::json!({ "description": "go", "prompt": "go" }),
                &ctx,
            )
            .await
            .unwrap();
    }

    // `/model` rebuilds the subagent with the new endpoint and model, or a
    // child called after the switch keeps talking to the old one.
    #[tokio::test]
    async fn retarget_rebuilds_the_subagent_on_the_new_model() {
        let dir = tempfile::tempdir().unwrap();
        let old_saw = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let old_transport = std::sync::Arc::new(Recording {
            saw: old_saw.clone(),
        });
        let mut core = a_repl(dir.path(), old_transport, "model-a");

        let new_saw = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let new_transport = std::sync::Arc::new(Recording {
            saw: new_saw.clone(),
        });
        core.retarget(new_transport, test_spec("model-b"));
        run_the_child(&core).await;

        let saw = new_saw.lock().unwrap();
        assert!(
            saw.iter().any(|m| m == "model-b"),
            "the child asks the new model: {saw:?}"
        );
        assert!(!saw.iter().any(|m| m == "model-a"), "{saw:?}");
        assert!(
            old_saw.lock().unwrap().is_empty(),
            "the old endpoint is gone"
        );
    }

    // A menu's rows read upward from its line: the first is nearest to it.
    #[tokio::test]
    async fn the_model_list_puts_the_unpriced_then_the_cheapest_nearest_the_line() {
        let dir = tempfile::tempdir().unwrap();
        let mut core = a_repl(dir.path(), std::sync::Arc::new(Recording::default()), "m");
        let tree: toml::Value = toml::from_str(
            r#"
[provider.local]
base_url = "http://localhost:7896/v1"
format   = "chat"

[provider.home]
base_url = "https://api.anthropic.com"
format   = "anthropic"

[models."home/pricey".pricing]
input_per_mtok = 20.0

[models."home/plain"]

[models."local/dear".pricing]
input_per_mtok = 10.0

[models."local/cheap"]
context_window = 262_100

[models."local/cheap".pricing]
input_per_mtok = 1.0

[models."local/deep".pricing]
input_per_mtok  = 1.0
output_per_mtok = 5.0
"#,
        )
        .unwrap();
        *core.config_mut() = std::sync::Arc::new(pi_store::config::Config::in_force(tree).unwrap());

        let choices = core.choices();
        let names: Vec<&str> = choices.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(
            names,
            [
                "home/plain",
                "local/cheap",
                "local/deep",
                "local/dear",
                "home/pricey"
            ]
        );
        // A format or a window of another width must not split the price column.
        let prices: Vec<usize> = choices.iter().filter_map(|c| c.note.find('$')).collect();
        assert_eq!(prices.len(), 4, "{:?}", choices);
        assert!(prices.iter().all(|at| *at == prices[0]), "{prices:?}");
    }

    #[test]
    fn edit_lists_and_opens_project_and_user_settings() {
        use crate::input::Step;
        use pi_store::config::PROJECT_FILE;

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        std::fs::create_dir(root.join(".git")).unwrap();
        let mut core = a_repl(&root, std::sync::Arc::new(Recording::default()), "m");
        let user = "personal config.toml ";
        std::fs::write(root.join(user), "").unwrap();
        core.pinned.config = Some(root.join(user).display().to_string());
        let system = root.join("system.md");
        std::fs::write(&system, "Test prompt").unwrap();
        core.pinned.system = Some(system.display().to_string());
        core.pinned.no_context_files = true;
        let commands = commands(&[], &[], &mut Vec::new());
        let edit = |core: &mut super::Core, name: &str| {
            let line = format!("/edit {name}");
            let intent = read(&line, &commands, None);
            core.dispatch(intent)
        };

        let Step::Handled(list) = edit(&mut core, "") else {
            panic!("bare /edit should list its files");
        };
        let choices: Vec<EditChoice> = super::resolve::editable(&core.pinned, &root)
            .into_iter()
            .map(EditChoice::from)
            .collect();
        assert_eq!(choices[0].name, user);
        assert_eq!(choices[1].name, PROJECT_FILE);
        assert_eq!(
            choices[1].note,
            "[PROJ] Overrides user settings · new on save"
        );
        assert_eq!(choices[2].name, "system.md");
        let editable = || choices.as_slice();
        let sources = Sources {
            editable: Some(&editable),
            ..Default::default()
        };
        for (prefix, name) in [
            (".pi/set", PROJECT_FILE),
            ("set", PROJECT_FILE),
            ("personal ", user),
        ] {
            let line = format!("/edit {prefix}");
            let offered = Input::new(&line, line.len(), &commands, None).complete(&sources);
            assert!(
                offered.iter().any(|c| read(&c.line, &commands, None)
                    == Intent::Builtin(Builtin::Edit(name.into()))),
                "{line:?} offered {offered:?} from {choices:?}"
            );
        }
        assert_eq!(list.rows[1].cells, ["settings.toml", &choices[1].note]);
        for (argument, name) in [
            (PROJECT_FILE, PROJECT_FILE),
            ("\"personal config.toml \"", user),
        ] {
            let Step::Edit(file) = edit(&mut core, argument) else {
                panic!("/edit should open {name}");
            };
            assert_eq!(file.path, root.join(name));
            assert!(!file.is_prompt());
        }
        let step = edit(&mut core, "reset");
        assert!(matches!(step, Step::Notice(_)), "{step:?}");
        assert!(!commands.iter().any(|c| c.word == "/settings"));

        core.pinned.config = Some(root.join(PROJECT_FILE).display().to_string());
        let files = super::resolve::editable(&core.pinned, &root);
        let mut shared = files.iter().filter(|f| f.name == PROJECT_FILE);
        assert!(shared.next().unwrap().note.starts_with("[USER+PROJ]"));
        assert!(shared.next().is_none());
    }

    #[test]
    fn role_presets_apply_on_role_resume_and_not_on_session_open() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        preset(
            &root,
            "reviewer",
            "---\ndescription: Code reviewer\nmodel: test/gpt-4o\ntier: write\n---\nReview carefully.\n",
        );
        preset(
            &root,
            "coder",
            "---\ndescription: Code author\n---\nWrite code.\n",
        );

        let transport = std::sync::Arc::new(Recording::default());
        let mut core = a_repl(&root, transport, "model-a");
        std::fs::write(
            root.join("test-settings.toml"),
            "[provider.test]\nbase_url = \"http://127.0.0.1:1\"\nformat = \"chat\"\napi_key = \"sk-test\"\n[models.\"test/gpt-4o\"]\ncontext_window = 128000\n",
        )
        .unwrap();
        let reload_notes = core.reload();
        assert!(
            !reload_notes
                .iter()
                .any(|n| n.starts_with("nothing reloaded")),
            "{reload_notes:?}"
        );

        // Save an unroled session for later `/resume` verification.
        let mut plain = agent::session::Session::default();
        plain.send_prompt("hi", None);
        core.store
            .save(
                &root,
                pi_store::session::Header {
                    id: "plain-1",
                    model: "model-a",
                    title: None,
                    role: None,
                    created: 0,
                    spent: Default::default(),
                },
                &plain,
            )
            .unwrap();

        // `--model` pin prevents `apply_role_model` from retargeting away from the active model.
        let before_model = core.session().model().to_string();
        core.pinned.model = Some(before_model.clone());
        core.builtin(Builtin::Role("reviewer".into()));
        assert_eq!(core.session().model(), before_model);
        core.pinned.model = None;
        core.builtin(Builtin::Role(String::new()));

        // `/session @reviewer` opens a named session without a role: no preset
        // prompt, tier, fence or role model — waking a member is `@role`'s job.
        core.builtin(Builtin::Session("@reviewer".into()));
        assert_eq!(core.session().role(), None);
        assert_eq!(core.session().title().as_deref(), Some("reviewer"));
        assert_eq!(core.session().resolved().ceiling, tool::Tier::Exec);
        assert!(!core.session().workspace().fenced());
        assert!(
            !core
                .session()
                .resolved()
                .brief
                .system
                .ends_with("Review carefully.")
        );

        // Resuming an unroled session drops the reviewer restrictions.
        core.resume("plain-1").unwrap();
        assert_eq!(core.session().role(), None);
        assert_eq!(core.session().resolved().ceiling, tool::Tier::Exec);
        assert!(!core.session().workspace().fenced());
        assert!(
            !core
                .session()
                .resolved()
                .brief
                .system
                .ends_with("Review carefully.")
        );

        // `/session @` expands to all presets.
        let agent_count = core.session().resolved().agents.len();
        let before = core.sessions.len();
        core.builtin(Builtin::Session("@".into()));
        assert_eq!(core.sessions.len(), before + agent_count);
        let titles: Vec<Option<String>> = core.sessions.iter().map(|s| s.title()).collect();
        assert!(titles.contains(&Some("coder".into())));
        assert!(titles.contains(&Some("reviewer".into())));
    }

    #[test]
    fn mention_lazily_spawns_role_without_stealing_focus_and_reuses_it_idempotently() {
        let repo = super::worktree::test_repo();
        let root = repo.path().canonicalize().unwrap();
        preset(
            &root,
            "coder",
            "---\ndescription: Code author\nworkspace: worktree\ntier: write\n---\nWrite code.\n",
        );

        let transport = std::sync::Arc::new(Recording::default());
        let mut core = a_repl(&root, transport, "model-a");
        let _ = core.reload();
        let front_token = core.session().token();
        let solo = core
            .admit_prompt(
                crate::driver::Origin::Typed,
                "Plan auth refactor".into(),
                None,
            )
            .unwrap();
        assert!(solo.team_scope().is_none());
        assert!(core.team.entries().is_empty());
        drop(solo);

        let crate::input::Step::Route(plan) =
            core.dispatch(Intent::Prompt("@coder implement login".into()))
        else {
            panic!("expected routed plan");
        };
        assert_eq!(core.session().token(), front_token, "front focus stays");
        assert_eq!(plan.local.len(), 1);
        assert!(plan.local[0].newly_spawned);
        assert_eq!(plan.local[0].role.as_deref(), Some("coder"));
        assert_eq!(core.sessions.len(), 2);
        let coder_pos = core.position_of(plan.local[0].token).unwrap();
        assert_eq!(
            core.sessions[coder_pos].resolved().ceiling,
            tool::Tier::Write
        );
        assert_ne!(
            core.sessions[coder_pos].root(),
            root.as_path(),
            "workspace: worktree spawns coder in its own worktree"
        );

        // Delivering puts the team delta in the prompt text without duplicating the new message.
        core.deliver_route(
            &plan,
            plan.body.clone().into(),
            crate::driver::Origin::Typed,
        )
        .unwrap();
        let ready = core.take_ready_inputs();
        assert_eq!(ready.len(), 1);
        let crate::execution::queue::Pending::Prompt(admitted) =
            ready.into_iter().next().unwrap().input
        else {
            panic!("prompt");
        };
        let (prompt, _owner) = admitted.start().unwrap();
        assert!(!prompt.text.contains("Plan auth refactor"));
        assert_eq!(prompt.text.matches("implement login").count(), 1);

        // Second mention reuses the exact same session idempotently.
        let crate::input::Step::Route(second) =
            core.dispatch(Intent::Prompt("@coder add tests".into()))
        else {
            panic!("expected routed plan");
        };
        assert_eq!(core.sessions.len(), 2);
        assert!(!second.local[0].newly_spawned);
        assert_eq!(second.local[0].token, plan.local[0].token);
        core.sessions.show(coder_pos);
        assert!(matches!(
            core.dispatch(Intent::Prompt("plain".into())),
            Step::Prompt { .. }
        ));
        assert_eq!(core.session().token(), plan.local[0].token);
        for (line, expected) in [("@coder，检查", 1), ("@all check", 2)] {
            let Step::Route(route) = core.dispatch(Intent::Prompt(line.into())) else {
                panic!("route {line}")
            };
            assert_eq!(route.local.len(), expected, "{line}");
            if expected == 1 {
                assert_eq!(route.local[0].token, plan.local[0].token);
            }
        }
        assert_eq!(core.sessions[0].role().as_deref(), Some("pi"));
        assert!(core.sessions[0].is_default_role());
        core.sessions.show(0);
        core.builtin(Builtin::New);
        core.save_team().unwrap();
        assert!(core.team.members().is_empty());
        assert!(
            core.deliver_route(&plan, "old task".into(), crate::driver::Origin::Typed)
                .is_err()
        );
        assert!(matches!(
            core.dispatch(Intent::Prompt("@all check".into())),
            Step::Notice(_)
        ));
    }

    #[test]
    fn a_bare_mention_wakes_an_awake_role_to_read_the_feed() {
        let repo = super::worktree::test_repo();
        let root = repo.path().canonicalize().unwrap();
        preset(
            &root,
            "coder",
            "---\ndescription: Code author\n---\nWrite code.\n",
        );

        let mut core = a_repl(&root, std::sync::Arc::new(Recording::default()), "model-a");
        let _ = core.reload();

        // Not awake yet: the mention brings the role in and starts no turn.
        let Step::Notice(_) = core.dispatch(Intent::Prompt("@coder".into())) else {
            panic!("expected a summon notice");
        };
        let coder = core
            .team
            .members()
            .iter()
            .find(|m| m.role == "coder")
            .unwrap()
            .session
            .clone();
        assert!(core.take_ready_inputs().is_empty());

        // With nothing unread, a bare mention reports it without posting or waking.
        let entries = core.team.entries().len();
        let Step::Notice(said) = core.dispatch(Intent::Prompt("@coder".into())) else {
            panic!("expected a notice");
        };
        assert_eq!(said, "@coder has no unread messages");
        assert_eq!(core.team.entries().len(), entries);
        assert!(core.take_ready_inputs().is_empty());

        core.team.push(
            super::team::TeamSender::User,
            None,
            super::team::TeamKind::Message,
            "carry on with the login work".into(),
            None,
        );
        let Step::Notice(said) = core.dispatch(Intent::Prompt("@coder".into())) else {
            panic!("expected nothing to say");
        };
        assert!(said.is_empty(), "{said}");
        let last = core.team.entries().last().unwrap();
        assert_eq!(last.target.as_deref(), Some("@coder"));
        assert_eq!(last.text, "@coder");

        let ready = core.take_ready_inputs();
        assert_eq!(ready.len(), 1);
        let crate::execution::queue::Pending::Prompt(admitted) =
            ready.into_iter().next().unwrap().input
        else {
            panic!("prompt");
        };
        let limit = crate::core::team::UNREAD_LIMIT_BYTES;
        assert!(core.team.unread_page(&coder, None, limit).is_some());
        let (prompt, _owner) = admitted.start().unwrap();
        assert!(
            prompt.text.contains("carry on with the login work"),
            "{}",
            prompt.text
        );
        assert!(core.team.unread_page(&coder, None, limit).is_none());
    }

    #[test]
    fn the_team_belongs_to_the_workspace_whichever_session_opens_it() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let other = dir.path().join("other");
        std::fs::create_dir_all(&other).unwrap();
        let transport = std::sync::Arc::new(Recording::default());

        let mut first = a_repl(&root, transport.clone(), "model-a");
        first.team.push(
            super::team::TeamSender::User,
            None,
            super::team::TeamKind::Message,
            "first pi task".into(),
            None,
        );
        first.save_team().unwrap();

        // Another session in the same checkout reads the workspace's one feed
        // back.
        let mut second = a_repl(&root, transport.clone(), "model-a");
        second.load_team();
        assert_eq!(second.team.entries().len(), 1, "one feed per repository");
        assert_eq!(first.team_roster_path(), second.team_roster_path());

        let mut elsewhere = a_repl(&other, transport, "model-a");
        elsewhere.load_team();
        assert!(
            elsewhere.team.entries().is_empty(),
            "another checkout's sessions are not this team"
        );
        assert_ne!(first.team_roster_path(), elsewhere.team_roster_path());
    }

    // One team has one writer: the pi that does not hold it leaves it, and
    // still opens a session.
    #[test]
    fn a_new_session_leaves_the_team_another_pi_holds() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let transport = std::sync::Arc::new(Recording::default());
        let mut first = a_repl(&root, transport.clone(), "model-a");
        first.team.push(
            super::team::TeamSender::User,
            None,
            super::team::TeamKind::Message,
            "start".into(),
            None,
        );
        first.save_team().unwrap();

        let mut second = a_repl(&root, transport, "model-a");
        second.load_team();
        let was = second.session().id().to_string();
        let crate::input::Step::Swap(said) = second.builtin(Builtin::New) else {
            panic!("a new session opens even when the team is elsewhere");
        };
        assert!(said.contains("left as it is"), "{said}");
        assert_eq!(second.team.entries().len(), 1, "the held team is untouched");
        assert!(second.team_roster_path().exists());
        assert_ne!(second.session().id(), was, "a fresh session all the same");
        first.team.push(
            super::team::TeamSender::User,
            None,
            super::team::TeamKind::Message,
            "another".into(),
            None,
        );
        first.save_team().unwrap();
        drop(first);
        assert!(second.save_team().is_err());
        assert!(second.team.unsaved().is_some());
        assert_eq!(
            super::team::Team::load(&second.team_roster_path(), &second.team_feed_path())
                .unwrap()
                .entries()
                .len(),
            2
        );
    }

    #[test]
    fn a_new_session_starts_the_feed_roster_and_file_over() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let transport = std::sync::Arc::new(Recording::default());
        let mut first = a_repl(&root, transport.clone(), "model-a");
        first.team.push(
            super::team::TeamSender::User,
            None,
            super::team::TeamKind::Message,
            "start".into(),
            None,
        );
        first.save_team().unwrap();
        assert!(first.team_roster_path().exists());
        assert!(first.team_feed_path().exists());

        first.builtin(Builtin::New);
        assert!(
            first.team.entries().is_empty() && first.team.members().is_empty(),
            "the feed and roster start empty"
        );
        assert!(
            !first.team_roster_path().exists() && !first.team_feed_path().exists(),
            "no team files left to reload"
        );

        let mut second = a_repl(&root, transport, "model-a");
        second.load_team();
        assert!(
            second.team.entries().is_empty(),
            "the reset survives the next open"
        );
    }

    #[test]
    fn worktrees_share_the_main_checkouts_team_file() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let worktree = dir.path().join("worktree");
        std::fs::create_dir_all(root.join(".git")).unwrap();
        std::fs::create_dir_all(&worktree).unwrap();
        std::fs::write(
            worktree.join(".git"),
            format!("gitdir: {}/.git/worktrees/worktree\n", root.display()),
        )
        .unwrap();

        let store = pi_store::session::Store::new(root.join("state"));
        let main = super::worktree::main_root(&worktree);
        assert_eq!(main, root);
        assert_eq!(store.team_roster_path(&main), store.team_roster_path(&root));
        assert_eq!(store.team_feed_path(&main), store.team_feed_path(&root));
        assert_eq!(store.team_id(&main), store.team_id(&root));
    }

    #[test]
    fn team_mentions_and_role_tells_stay_local_while_external_tell_requires_exact_id() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let transport = std::sync::Arc::new(Recording::default());
        let mut core = a_repl(&root, transport, "model-a");

        for step in [
            core.dispatch(Intent::Prompt("@all wake up".into())),
            core.builtin(Builtin::Tell("all wake up".into())),
        ] {
            let crate::input::Step::Notice(msg) = step else {
                panic!("expected Notice when no local teammate exists");
            };
            assert!(msg.contains("no teammates are active yet"), "{msg}");
        }

        let crate::input::Step::Notice(msg) = core.builtin(Builtin::Tell("@reviewer check".into()))
        else {
            panic!("expected Notice for unknown local @role");
        };
        assert!(msg.contains("no active session or agent preset"), "{msg}");

        assert!(super::tell::resolve_external_session("all").is_err());
        assert!(super::tell::resolve_external_session("@reviewer").is_err());
    }

    #[test]
    fn a_workspace_team_comes_back_whichever_session_opens_it() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        for name in ["qa", "coder"] {
            preset(
                &root,
                name,
                &format!(
                    "---\nname: {name}\ndescription: {name} helper\ntools: [read, grep, glob, bash]\n---\nYou are @{name}.\n"
                ),
            );
        }
        let transport = std::sync::Arc::new(Recording::default());
        let drivers = crate::driver::Drivers::default();
        let (team_id, member_id) = {
            let mut first = a_repl(&root, transport.clone(), "model-a");
            first.naming = true;
            first.enable_background(drivers.background());
            first.builtin(Builtin::New);
            let _ = first.reload();
            let team_id = first.team_id();
            let crate::input::Step::Route(plan) = first.dispatch(Intent::Prompt(
                "我们来玩成语接龙，@qa 先，@coder 第二，我最后".into(),
            )) else {
                panic!("expected routed plan");
            };
            assert_eq!(plan.local.len(), 2);
            let member_id = plan.local[0].session_id.clone();
            let qa_pos = first.position_of(plan.local[0].token).unwrap();
            let qa_tools = &first.sessions[qa_pos].agent().brief.registry;
            assert!(
                qa_tools.get("tell").is_none(),
                "no private line between members"
            );
            assert!(qa_tools.get(super::peers::Peers::NAME).is_some());
            assert!(qa_tools.get("write").is_none());
            first.team.push(
                super::team::TeamSender::User,
                Some("@qa, @coder".into()),
                super::team::TeamKind::Message,
                "我们来玩成语接龙，@qa 先，@coder 第二，我最后".into(),
                None,
            );
            first.team.push(
                super::team::TeamSender::Member {
                    role: Some("qa".into()),
                    session: plan.local[0].session_id.clone(),
                },
                None,
                super::team::TeamKind::Message,
                "first word".into(),
                None,
            );
            first.save_team().unwrap();

            let choices = first.store.choices(&root);
            assert!(
                choices.is_empty(),
                "a teammate is not a chat you resume by itself"
            );
            (team_id, member_id)
        };

        // No `--resume` needed: the repository's team is what a session opens on.
        let mut resumed = a_repl(&root, transport.clone(), "model-a");
        resumed.load_team();
        assert!(resumed.team.has_team_activity());
        assert_eq!(
            resumed.sessions.len(),
            4,
            "the feed reopens @pi, @qa and @coder beside the fresh session"
        );
        assert_eq!(resumed.team.members().len(), 3);
        assert_eq!(resumed.team_id(), team_id);
        assert!(
            resumed
                .team
                .entries()
                .iter()
                .any(|e| e.target.as_deref() == Some("@qa, @coder"))
        );
        drop(resumed);

        let mut explicit = a_repl(&root, transport.clone(), "model-a");
        explicit.resume(&member_id).expect("resume the teammate");
        assert!(
            !explicit.session().is_team_child(),
            "a role alone grants no membership"
        );
        explicit.load_team();
        assert!(
            explicit.session().is_team_child(),
            "the saved roster restores membership"
        );
        assert_eq!(
            explicit.sessions.len(),
            3,
            "the teammate and the rest of the team (@pi, @coder) reopen"
        );
        let default_id = explicit
            .team
            .members()
            .iter()
            .find(|member| member.default_role)
            .unwrap()
            .session
            .clone();
        drop(explicit);

        // A bare role clear must detach even when loading the roster is what
        // first assigns the default name to the resumed session.
        let mut private = a_repl(&root, transport.clone(), "model-a");
        private.resume(&default_id).unwrap();
        private.builtin(Builtin::Role(String::new()));
        assert!(!private.team_active());
        assert!(!private.team.contains(&default_id));
        drop(private);

        // An older roster recorded `primary_session.Open` without putting it in
        // `members`. A strict blank replacement recovers it into `@pi`.
        let roster_path = store_path_for_test(&root);
        let raw_roster = serde_json::json!({
            "id": team_id,
            "next_seq": 10,
            "primary_session": {
                "Open": {
                    "session": "missing-old-primary",
                    "workspace": root,
                }
            },
            "members": serde_json::from_slice::<serde_json::Value>(
                &std::fs::read(&roster_path).unwrap()
            ).unwrap()["members"].as_array().unwrap()
                .iter()
                .filter(|m| m["role"] != "pi")
                .cloned()
                .collect::<Vec<_>>(),
            "seen": {},
        });
        std::fs::write(
            &roster_path,
            serde_json::to_vec_pretty(&raw_roster).unwrap(),
        )
        .unwrap();
        let mut replacement = a_repl(&root, transport, "model-a");
        replacement.naming = true;
        replacement.restore_team(true);
        assert!(replacement.team_active());
        let primary = replacement.session().id().to_owned();
        assert_eq!(replacement.session().role().as_deref(), Some("pi"));
        let saved_json = std::fs::read_to_string(&roster_path).unwrap();
        assert!(!saved_json.contains("primary_session"), "{saved_json}");
        replacement.step_session(true).unwrap();
        assert!(replacement.team_active());
        let restart = replacement.restart_plan().unwrap();
        assert_eq!(restart.sessions[0].1.as_deref(), Some(primary.as_str()));
        assert!(replacement.store.filed(&root, &primary));
    }

    fn store_path_for_test(root: &std::path::Path) -> std::path::PathBuf {
        pi_store::session::Store::new(root.join("state")).team_roster_path(root)
    }

    #[test]
    fn closing_a_teammate_ends_its_part_in_the_team() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        for name in ["qa", "coder"] {
            preset(
                &root,
                name,
                &format!(
                    "---
name: {name}
description: {name} helper
tools: [read, grep, glob, bash]
---
You are @{name}.
"
                ),
            );
        }
        let transport = std::sync::Arc::new(Recording::default());
        let drivers = crate::driver::Drivers::default();
        {
            let mut first = a_repl(&root, transport.clone(), "model-a");
            first.naming = true;
            first.enable_background(drivers.background());
            first.builtin(Builtin::New);
            let _ = first.reload();
            let crate::input::Step::Route(plan) = first.dispatch(Intent::Prompt(
                "我们来玩成语接龙，@qa 先，@coder 第二，我最后".into(),
            )) else {
                panic!("expected routed plan");
            };
            assert_eq!(plan.local.len(), 2);
            let qa = first.position_of(plan.local[0].token).unwrap();
            first.sessions.show(qa);
            first.close_session().expect("close @qa");
            assert!(
                !first.team.members().iter().any(|m| m.role == "qa"),
                "@qa left the team"
            );
        }

        let mut resumed = a_repl(&root, transport, "model-a");
        resumed.load_team();
        assert_eq!(resumed.sessions.len(), 3, "@pi and @coder come back");
        assert!(resumed.team.members().iter().all(|m| m.role != "qa"));
        assert!(resumed.team.members().iter().any(|m| m.role == "pi"));
    }

    #[test]
    fn default_pi_enrollment_isolates_preset_supports_rename_close_and_peers() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        // A preset named `pi` must not tighten permissions or change model on auto-enrollment.
        preset(
            &root,
            "pi",
            "---\nname: pi\ndescription: Restricted pi preset\ntier: read\ntools: [read]\n---\nRestricted.\n",
        );
        preset(
            &root,
            "researcher",
            "---\nname: researcher\ndescription: Reads code\ntier: read\ntools: [read, grep]\n---\nResearch.\n",
        );

        let transport = std::sync::Arc::new(Recording::default());
        let mut core = a_repl(&root, transport, "model-a");
        core.naming = true;
        let _ = core.reload();
        let init_id = core.session().id().to_owned();
        assert_eq!(core.session().resolved().ceiling, tool::Tier::Exec);

        let Step::Route(plan) = core.dispatch(Intent::Prompt("@researcher discuss".into())) else {
            panic!("expected route");
        };
        assert_eq!(core.session().id(), init_id);
        assert_eq!(core.session().role().as_deref(), Some("pi"));
        assert!(core.session().is_default_role());
        assert_eq!(core.session().resolved().ceiling, tool::Tier::Exec);
        assert_eq!(core.team.members().len(), 2);
        let _ = plan;

        // `/peers` lists `@pi` and `@researcher` with empty branch outside Git.
        // External pi instances running on the host may append a summary row.
        let listing = core.peers_listing();
        assert!(listing.rows.len() >= 2, "{:?}", listing.rows);
        assert_eq!(listing.rows[0].cells[0], "* @pi");
        assert_eq!(listing.rows[0].cells[3], "");
        assert_eq!(listing.rows[1].cells[0], "  @researcher");
        assert_eq!(listing.rows[1].cells[3], "");

        // `@pi @researcher` and `@all` each deliver 2 copies and publish 1 shared post.
        let before = core.team.entries().len();
        let Step::Route(both) = core.dispatch(Intent::Prompt("@pi @researcher sync".into())) else {
            panic!("expected route");
        };
        assert_eq!(both.local.len(), 2);
        core.deliver_route(
            &both,
            both.body.clone().into(),
            crate::driver::Origin::Typed,
        )
        .unwrap();
        assert_eq!(core.team.entries().len(), before + 1);
        let _ = core.take_ready_inputs();

        let before = core.team.entries().len();
        let Step::Route(all) = core.dispatch(Intent::Prompt("@all status".into())) else {
            panic!("expected route");
        };
        assert_eq!(all.local.len(), 2);
        core.deliver_route(&all, all.body.clone().into(), crate::driver::Origin::Typed)
            .unwrap();
        assert_eq!(core.team.entries().len(), before + 1);
        let _ = core.take_ready_inputs();

        // Renaming `@pi` to `@dev` invalidates `@pi`.
        core.builtin(Builtin::Role("dev".into()));
        assert_eq!(core.session().role().as_deref(), Some("dev"));
        assert!(!core.session().is_default_role());
        assert!(core.team.members().iter().any(|m| m.role == "dev"));
        assert!(core.team.members().iter().all(|m| m.role != "pi"));
        // Closing `@dev` keeps `@researcher` active without electing a replacement.
        core.close_session().expect("close @dev");
        assert_eq!(core.team.members().len(), 1);
        assert_eq!(core.team.members()[0].role, "researcher");
        assert!(core.team.members().iter().all(|m| m.role != "dev"));
        assert!(
            core.store
                .choices(&root)
                .iter()
                .any(|row| row.id == init_id)
        );
    }

    #[test]
    fn legacy_roster_migration_handles_closed_and_conflicts_safely() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let store = pi_store::session::Store::new(root.join("state"));
        let roster_path = store.team_roster_path(&root);
        let feed_path = store.team_feed_path(&root);
        std::fs::create_dir_all(roster_path.parent().unwrap()).unwrap();
        std::fs::write(&feed_path, b"").unwrap();

        // Closed legacy primary with no members does not enroll anyone.
        let closed = serde_json::json!({
            "id": "team-closed",
            "next_seq": 2,
            "primary_session": "Closed",
            "members": [],
            "seen": {},
        });
        std::fs::write(&roster_path, serde_json::to_vec_pretty(&closed).unwrap()).unwrap();
        let transport = std::sync::Arc::new(Recording::default());
        let mut core = a_repl(&root, transport.clone(), "model-a");
        core.load_team();
        assert!(core.team.members().is_empty());
        drop(core);

        // Existing `@pi` member conflict stays read-only and preserves `primary_session`.
        let conflict = serde_json::json!({
            "id": "team-conflict",
            "next_seq": 3,
            "primary_session": { "Open": { "session": "old-p", "workspace": root } },
            "members": [{ "session": "taken-pi", "role": "pi", "workspace": root }],
            "seen": {},
        });
        let conflict_bytes = serde_json::to_vec_pretty(&conflict).unwrap();
        std::fs::write(&roster_path, &conflict_bytes).unwrap();
        let mut core = a_repl(&root, transport.clone(), "model-a");
        core.load_team();
        assert!(core.team_store.read_only());
        assert_eq!(std::fs::read(&roster_path).unwrap(), conflict_bytes);
        drop(core);

        // Existing preset named `pi` also preserves original roster read-only.
        preset(
            &root,
            "pi",
            "---\nname: pi\ndescription: Pi preset\n---\nPreset.\n",
        );
        let preset_conflict = serde_json::json!({
            "id": "team-preset-conflict",
            "next_seq": 3,
            "primary_session": { "Open": { "session": "old-p", "workspace": root } },
            "members": [{ "session": "res-1", "role": "researcher", "workspace": root }],
            "seen": {},
        });
        let preset_bytes = serde_json::to_vec_pretty(&preset_conflict).unwrap();
        std::fs::write(&roster_path, &preset_bytes).unwrap();
        let mut core = a_repl(&root, transport, "model-a");
        core.load_team();
        assert!(core.team_store.read_only());
        assert_eq!(std::fs::read(&roster_path).unwrap(), preset_bytes);
    }
}
