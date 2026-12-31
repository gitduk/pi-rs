//! What a reload, `/edit` and `/model` do to the Core.
//!
//! The value itself is `pi_store::settings`; this is what the Core does to it.

use super::context::carries_reasoning;
use super::meter::{column_widths, summary};
use super::{Core, resolve};
use crate::input::commands::Choice;
use crate::input::{Step, refused};
use pi_store::args::EffortArg;
use pi_store::config::{self, Config};
use pi_store::icons;
use pi_store::listing::{Listing, Row};
use pi_store::settings::Settings;

impl Core {
    /// Re-read the config and everything it decides, whole or not at all:
    /// nothing is touched until it is all computed.
    ///
    /// Session-owned state (transcript, name, history, model) is untouched;
    /// only what the config decides is replaced.
    pub fn reload(&mut self) -> Vec<String> {
        self.try_reload().unwrap_or_else(|why| vec![why])
    }

    /// Before a run: read the prompt's files again if the session is new or
    /// compacted since. `Some` names the files that read differently.
    pub fn refresh_prompt_files(&mut self) -> Option<Vec<String>> {
        self.refresh_prompt_files_at(self.sessions.front())
    }

    pub(crate) fn refresh_prompt_files_at(&mut self, index: usize) -> Option<Vec<String>> {
        let at = self.sessions.at_mut(index).prompt_files_due()?;
        let session = self.sessions.at(index);
        let root = session.root().to_path_buf();
        let was = session.resolved().prompt_files.clone();
        let mut resolved = match resolve::resolve(
            &self.pinned,
            session.workspace(),
            &self.sessions[index].environment().config,
            &self.sessions[index].environment().settings,
            None,
            self.surface,
            &self.sessions[index].environment().mcp,
            session.preset_role().as_deref(),
        ) {
            Ok(r) => r,
            Err(e) => {
                let why = format!("{e:#}");
                tracing::warn!(target: "pi::session", error = %why, "prompt files not re-read");
                return Some(vec![format!("prompt files not re-read — {why}")]);
            }
        };
        let unchanged = *resolved.prompt_files == *was;
        // Resolved from the config in force, not the files on disk: their
        // stamps stay as last read, so an edit since is still a reload's to apply.
        resolved.watched = session.resolved().watched.clone();
        resolved.catalog_generation = session.resolved().catalog_generation;
        self.sessions.at_mut(index).prompt_files_read(at);
        if unchanged {
            return None;
        }
        let moved = was.moved(&resolved.prompt_files, &root);
        tracing::info!(target: "pi::session", moved = %moved.join(", "), "prompt files re-read");
        // Said as it changes, not on every read.
        let left_out = resolved.prompt_files.left_out(&root);
        let left_out = left_out.filter(|now| was.left_out(&root).as_ref() != Some(now));
        let archive = self.archive(root);
        let retry = crate::core::retry(&self.sessions[index].environment().config);
        let host = self.arm_host();
        self.sessions.at_mut(index).rearm_host(
            std::sync::Arc::new(resolved),
            archive,
            retry,
            host,
            |_| {},
        );
        // The shelf was read again with the rest, so a skill found on it is
        // put in force here, as `refresh_skills` would have.
        self.in_force_at(index);
        let said: Vec<String> = (!moved.is_empty())
            .then(|| format!("re-read — {}", moved.join(", ")))
            .into_iter()
            .chain(left_out)
            .collect();
        (!said.is_empty()).then_some(said)
    }

    /// The same, with a refusal as `Err`: why nothing was reloaded.
    pub fn try_reload(&mut self) -> Result<Vec<String>, String> {
        self.try_reload_at(self.sessions.front())
    }

    pub(super) fn try_reload_at(&mut self, at: usize) -> Result<Vec<String>, String> {
        let root = self.sessions.at(at).root().to_path_buf();
        // Held apart until adopted: a reload refused leaves the files in force.
        let settings = Settings::load(self.pinned.config.as_deref(), &root)
            .map_err(|e| format!("nothing reloaded — {}", refused("reload", e)))?;
        let before = self.sessions.at(at).resolved().endpoint.clone();
        let mut said = self.rebuilt_at(at, Some(settings))?;
        // What the run stands on is shown once, so a moved endpoint is said here.
        // An edit needs no such line: it names the value it wrote.
        let after = &self.sessions.at(at).resolved().endpoint;
        if *after != before {
            said.extend(after.clone());
        }
        Ok(said)
    }
    // Take this config as the one in force, whole or not at all — nothing
    // is touched until it is all computed. `settings`, when given, replace the
    // ones in force with it; `prompt_files` as `resolve` takes them.
    pub(super) fn adopt(
        &mut self,
        config: Config,
        workspace: tool::Workspace,
        settings: Option<Settings>,
        prompt_files: Option<std::sync::Arc<resolve::PromptFiles>>,
    ) -> Result<Vec<String>, String> {
        self.adopt_at(
            self.sessions.front(),
            config,
            workspace,
            settings,
            prompt_files,
        )
    }

    fn adopt_at(
        &mut self,
        at: usize,
        config: Config,
        workspace: tool::Workspace,
        settings: Option<Settings>,
        prompt_files: Option<std::sync::Arc<resolve::PromptFiles>>,
    ) -> Result<Vec<String>, String> {
        let config = self
            .catalog
            .enrich(
                settings
                    .as_ref()
                    .unwrap_or(&self.sessions[at].environment().settings),
                &self.pinned,
                config,
            )
            .map_err(|e| format!("nothing reloaded — {}", refused("settings", e)))?;
        let root = workspace.root().to_path_buf();
        let failed = |e| Err(format!("nothing reloaded — {}", refused("reload", e)));
        let mut resolved = match crate::core::resolve::resolve(
            &self.pinned,
            &workspace,
            &config,
            settings
                .as_ref()
                .unwrap_or(&self.sessions[at].environment().settings),
            prompt_files,
            self.surface,
            &self.sessions[at].environment().mcp,
            self.sessions[at].preset_role().as_deref(),
        ) {
            Ok(r) => r,
            Err(e) => return failed(e),
        };
        // Without settings read afresh, the files were not read again: their
        // stamps stay as last read, so an edit since is still a reload's to apply.
        if settings.is_none() {
            resolved.watched = self.sessions.at(at).resolved().watched.clone();
        }
        resolved.catalog_generation = self.catalog.generation();
        // The model stays; its entry is re-read via the same `dial` path.
        // A failed dial keeps the old transport rather than refusing the file.
        let running = self.sessions.at(at).agent().spec().clone();
        let (replacement, notes) = super::dial::replacement(&self.pinned, &config, &running.model);
        let retarget = replacement.map(|dialled| (dialled.transport, dialled.spec));
        // The compactor holds the summarizer's connection, so it's rebuilt
        // here or `summarize_model`/`idle_timeout` never follow a reload.
        let retry = crate::core::retry(&config);
        let writer = crate::core::dial::summary_writer(&self.pinned, &config)
            .map_err(|e| format!("nothing reloaded — {}", refused("summarize_model", e)))?;

        // Only here, with everything computed, is anything touched — and in
        // one `rearm`, so the copy a run in flight forces is taken once.
        let archive = self.archive(root.clone());
        let idle = retry.idle;
        let allow_mcp = matches!(resolved.ceiling, tool::Tier::Exec);
        let workspace = workspace.with_fenced(!allow_mcp);
        self.sessions.at_mut(at).ctx_mut().workspace = workspace;
        let host = self.arm_host();
        self.sessions.at_mut(at).rearm_host(
            std::sync::Arc::new(resolved),
            archive,
            retry,
            host,
            |ag| {
                ag.compactor = std::sync::Arc::new(agent::Summarizing::new(writer, idle));
                if let Some((transport, spec)) = retarget {
                    ag.retarget(transport, spec);
                }
            },
        );
        self.sessions
            .at_mut(at)
            .environment_mut()
            .install(config, settings, &root, allow_mcp);
        self.in_force_at(at);
        tracing::info!(
            target: "pi::session",
            models = self.sessions[at].environment().config.names().len(),
            discovered_models = self.sessions[at].environment().config.discovered.len(),
            rebound_keys = self.sessions[at].environment().config.keys.len(),
            commands = self.sessions[at].environment().commands.len(),
            effort = ?self.sessions.at(at).agent().brief.effort,
            system_bytes = self.sessions.at(at).agent().brief.system.len(),
            "reloaded"
        );
        Ok(notes)
    }
    // Recompute the config from the file trees — `settings`', else those in
    // force — and adopt it, saying why when nothing could be adopted.
    pub(super) fn rebuilt(&mut self, settings: Option<Settings>) -> Result<Vec<String>, String> {
        self.rebuilt_at(self.sessions.front(), settings)
    }

    fn rebuilt_at(&mut self, at: usize, settings: Option<Settings>) -> Result<Vec<String>, String> {
        let config = (settings
            .as_ref()
            .unwrap_or(&self.sessions[at].environment().settings))
        .config()
        .map_err(|e| format!("nothing reloaded — {}", refused("settings", e)))?;
        // The tier fences the workspace, so it is built again from the config.
        let workspace = tool::Workspace::new(self.sessions.at(at).root())
            .and_then(|ws| resolve::fence(ws, &config, &self.pinned))
            .map_err(|e| format!("nothing reloaded — {}", refused("reload", e.into())))?;
        let prompt_files = self.sessions.at(at).resolved().prompt_files.clone();
        self.adopt_at(at, config, workspace, settings, Some(prompt_files))
    }
    /// `/trust`: inspect, approve, or revoke trust for this project's reaching
    /// settings and `.pi/tools/` scripts.
    pub(super) fn trust_step(&mut self, arg: &str) -> Step {
        let root = self.session().root().to_path_buf();
        let project = match config::load_project(&root) {
            Ok(project) => project,
            Err(e) => return Step::Notice(refused("trust", e)),
        };
        let tools_dir = pi_store::trust::project_tools_dir(&root);
        let status = pi_store::trust::check(
            &root,
            project.as_ref().map(|(p, _)| p.as_path()),
            project.as_ref().map(|(_, tree)| tree),
            tools_dir.as_deref(),
        );
        match arg.trim() {
            "" => {
                let mut lines = vec![format!("root: {}", status.root.display())];
                let state = if let Some(err) = &status.error {
                    format!("not trusted (error: {err})")
                } else if !status.has_reaching {
                    "nothing to trust (no reaching project settings or tools)".to_string()
                } else if status.trusted {
                    "trusted".to_string()
                } else {
                    "not trusted (skipped)".to_string()
                };
                lines.push(format!("status: {state}"));
                if let Some((file, tree)) = &project {
                    let keys = config::reaching(tree);
                    if !keys.is_empty() {
                        lines.push(format!("settings: {}", file.display()));
                        for (k, v) in keys {
                            lines.push(format!("  {k} = {v}"));
                        }
                    }
                }
                if let Some(dir) = &tools_dir
                    && pi_store::trust::tools_or_env_present(dir)
                {
                    let env_path = pi_store::envfile::path(dir);
                    if env_path.is_file() {
                        lines.push(format!("env: {}", env_path.display()));
                    }
                    if let Ok(entries) = std::fs::read_dir(dir) {
                        let mut names: Vec<String> = entries
                            .flatten()
                            .map(|entry| {
                                let path = entry.path();
                                let name = entry.file_name().to_string_lossy().into_owned();
                                match std::fs::read_link(&path) {
                                    Ok(target) => format!("  {name} -> {}", target.display()),
                                    Err(_) => format!("  {name}"),
                                }
                            })
                            .collect();
                        names.sort();
                        if !names.is_empty() {
                            lines.push(format!("tools: {}", dir.display()));
                            lines.extend(names);
                        }
                    }
                }
                if status.has_reaching && status.error.is_none() {
                    lines.push(format!("digest: {}", status.digest));
                    lines.push(
                        if status.trusted {
                            "Run /trust revoke to remove approval."
                        } else {
                            "Run /trust allow to approve this project at this digest."
                        }
                        .to_string(),
                    );
                }
                Step::Handled(Listing::say(lines))
            }
            "allow" => {
                if let Some(err) = status.error {
                    return Step::Notice(format!("trust refused — {err}"));
                }
                if !status.has_reaching {
                    return Step::Notice(
                        "nothing to trust in this project (no reaching settings or tools)".into(),
                    );
                }
                if let Err(e) = pi_store::trust::allow(&status.root, &status.digest) {
                    return Step::Notice(refused("trust", e));
                }
                let mut lines = vec![format!(
                    "trusted {} ({})",
                    status.root.display(),
                    &status.digest[..12]
                )];
                lines.extend(self.reload());
                Step::Notice(lines.join("\n"))
            }
            "revoke" => {
                let removed = match pi_store::trust::revoke(&status.root) {
                    Ok(removed) => removed,
                    Err(e) => return Step::Notice(refused("trust", e)),
                };
                let mut lines = vec![if removed {
                    format!("revoked trust for {}", status.root.display())
                } else {
                    format!("no saved trust for {}", status.root.display())
                }];
                lines.extend(self.reload());
                Step::Notice(lines.join("\n"))
            }
            _ => Step::Notice("usage: /trust [allow|revoke]".into()),
        }
    }

    /// `/edit`: bare, the files it offers; with a name, that file to open.
    pub(super) fn edit(&self, name: &str) -> Step {
        let files = resolve::editable(&self.pinned, self.session().root());
        if name.is_empty() {
            let mut rows: Vec<Row> = files
                .into_iter()
                .map(|f| Row::new([f.basename().into_owned(), f.note]))
                .collect();
            rows.push(Row::new(["Complete /edit <file> to open it in $EDITOR"]));
            return Step::Handled(Listing::of(rows));
        }
        match files.into_iter().find(|f| f.name == name) {
            Some(file) => match file.seed() {
                Ok(()) => Step::Edit(file),
                Err(e) => Step::Notice(format!("cannot start {name} from the built-in: {e}")),
            },
            None => Step::Notice(format!("`{name}` is not a file /edit offers")),
        }
    }

    /// After `/edit` closes the editor: reload, and name what
    /// the files now say that a flag still outranks.
    /// `Err` is why nothing was reloaded.
    pub fn config_edited(&mut self) -> Result<Vec<String>, String> {
        let mut said = self.try_reload()?;
        said.extend(self.shadowed());
        Ok(said)
    }
    // Each key the files set that this run takes from somewhere higher.
    fn shadowed(&self) -> Vec<String> {
        let flag = |on: bool, name: &str| on.then(|| name.to_string());
        let mut shadowed: Vec<String> = [
            ("effort", flag(self.pinned.effort.is_some(), "--effort")),
            ("tier", flag(self.pinned.tier.is_some(), "--tier")),
        ]
        .into_iter()
        .filter(|(path, _)| self.settings().sets(path))
        .filter_map(|(path, by)| {
            Some(format!(
                "{path}: {} outranks the files, so this run keeps it",
                by?
            ))
        })
        .collect();
        if self.pinned.base_url.is_some() {
            shadowed.extend(self.config().provider.keys().map(|name| {
                format!(
                    "provider.{name}.base_url: --base-url outranks the files, so this run keeps it"
                )
            }));
        }
        shadowed
    }
    /// The models `/model` can reach, with what tells them apart, ordered for
    /// a menu that reads upward from its line: unpriced first, then cheapest.
    pub fn choices(&self) -> Vec<Choice> {
        let rows: Vec<(&str, String, u32, &llm::model::Pricing)> = self
            .config()
            .models
            .iter()
            .map(|(name, entry)| {
                let format = self.config().find(name).ok().map(|s| s.format);
                (
                    format.map(|f| f.name()).unwrap_or_default(),
                    name.clone(),
                    entry.window(),
                    &entry.pricing,
                )
            })
            .collect();
        let widths = column_widths(rows.iter().map(|(format, _, window, _)| (*format, *window)));
        let mut choices: Vec<((f64, f64), Choice)> = rows
            .into_iter()
            .map(|(format, name, window, pricing)| {
                (
                    price_order(pricing),
                    Choice {
                        name,
                        note: summary(format, window, pricing, &widths),
                    },
                )
            })
            .collect();
        choices.sort_by(|(a, _), (b, _)| a.0.total_cmp(&b.0).then(a.1.total_cmp(&b.1)));
        choices.into_iter().map(|(_, choice)| choice).collect()
    }
    // The model `name` for the session in front, unless it is on it already;
    // the refusal is worded for the user.
    pub(super) fn dial_for(
        &self,
        name: &str,
        origin: config::ModelOrigin,
    ) -> Result<Option<crate::core::dial::Dialled>, String> {
        let held = self.session().model();
        let dialled = crate::core::dial::dial(&self.pinned, self.config(), name, origin)
            .map_err(|e| format!("still on {held} — {}", refused("switch", e)))?;
        // Bare IDs can resolve to the sole named provider's identity.
        Ok((dialled.spec.model != held).then_some(dialled))
    }
    // Rebuilds the subagent too: it snapshots the agent it was built from,
    // so stopping at the session would leave it on the old provider/key.
    pub(super) fn retarget(
        &mut self,
        transport: std::sync::Arc<dyn llm::Transport>,
        spec: llm::ModelSpec,
    ) {
        let archive = self.archive(self.session().root().to_path_buf());
        let resolved = self.session().resolved().clone();
        let retry = crate::core::retry(self.config());
        // The child is built from this agent, so the tool is hung again for it
        // to run on the model this session just moved to.
        let host = self.arm_host();
        self.session_mut()
            .rearm_host(resolved, archive, retry, host, |ag| {
                ag.retarget(transport, spec)
            });
    }
}

impl Core {
    /// Move this session to another model; the transcript comes with it.
    ///
    /// A transport demotes reasoning blocks it did not write, so history
    /// stays sendable instead of a 400; switching back restores them.
    ///
    /// Past spend stays priced at the spec each turn ran under; a switch
    /// does not reprice turns already spent.
    pub fn switch(&mut self, name: &str) -> Vec<String> {
        let dialled = match self.dial_for(name, config::ModelOrigin::Command) {
            Ok(Some(d)) => d,
            Ok(None) => return vec![format!("already on {}", self.session().model())],
            Err(why) => return vec![why],
        };
        let mut said: Vec<String> = dialled.warning.into_iter().chain(dialled.assumed).collect();
        let spec = &dialled.spec;
        // The surface shows the model's name already; what it costs it does not.
        said.push(summary(
            spec.format.name(),
            spec.context_window,
            &spec.pricing,
            &column_widths(std::iter::once((spec.format.name(), spec.context_window))),
        ));
        // An absent transcript is one a run has, and it is writing this
        // model's reasoning into it as we speak — so say it either way.
        if self.session().session().is_none_or(carries_reasoning) {
            said.push("reasoning from the earlier turns is dropped rather than replayed".into());
        }
        tracing::info!(
            target: "pi::session",
            from = %self.session_mut().agent().spec().model,
            to = %spec.model,
            format = spec.format.name(),
            context_window = spec.context_window,
            "model switched"
        );
        self.retarget(dialled.transport, dialled.spec);
        said
    }
    /// `/effort`: bare, the effort in force; with a level, that level from
    /// the next request on, as `--effort` would have set it.
    pub(super) fn effort(&mut self, arg: &str) -> Vec<String> {
        use clap::ValueEnum;
        let now = |core: &Self| core.session().agent().brief.effort.name();
        let levels = EffortArg::names().join("|");
        let arg = arg.trim();
        if arg.is_empty() {
            return vec![format!("effort {} — /effort {levels}", now(self))];
        }
        let Ok(level) = EffortArg::from_str(arg, true) else {
            return vec![format!("unknown effort `{arg}` — /effort {levels}")];
        };
        let was = self.pinned.effort.replace(level);
        let mut said = match self.rebuilt(None) {
            Ok(said) => said,
            Err(why) => {
                self.pinned.effort = was;
                return vec![why];
            }
        };
        let spec = self.session().agent().spec();
        if !spec.accepts_effort {
            said.push(format!(
                "{} is marked effort = \"unsupported\", so this changes nothing on it",
                spec.model
            ));
        }
        said
    }
    /// Current model choices with the selected model marked.
    pub fn model_listing(&self) -> Listing {
        let here = &self.session().agent().spec().model;
        let choices = self.choices();
        if choices.is_empty() {
            return Listing::say([
                format!("on {here}, and no other models are known yet"),
                "model names can be entered directly; provider discovery fills this list".into(),
            ]);
        }
        Listing::of(choices.iter().map(|c| {
            let mark = if &c.name == here {
                icons::CURRENT_ITEM
            } else {
                " "
            };
            Row::new([format!("{mark} {}", c.name), c.note.clone()])
        }))
    }
}

// A menu's rows read upward from its line, so the first is the one nearest it.
// A price stated as zero states none, and joins the unpriced.
fn price_order(p: &llm::model::Pricing) -> (f64, f64) {
    match p.input_per_mtok > 0.0 || p.output_per_mtok > 0.0 {
        true => (p.input_per_mtok, p.output_per_mtok),
        false => (f64::NEG_INFINITY, f64::NEG_INFINITY),
    }
}
