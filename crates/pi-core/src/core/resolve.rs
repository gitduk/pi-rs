//! What the config and the workspace decide for one checkout: the tools, the
//! prompt, the ceiling, the commands. Startup, a reload and every new session
//! come through here.

use std::borrow::Cow;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result};
use llm::request::Effort;
use tool::stamp::Stamp;

use crate::args::Pinned;
use crate::core::instructions;
use crate::core::prompt::{DefaultPrompt, REPLACEABLE};
use crate::input::commands::{Command, commands};
use pi_store::args::EffortArg;
use pi_store::settings::Settings;
use pi_store::{config, text};

/// Everything the config and the workspace decide, as opposed to what the
/// command line fixed for the whole run. A reload recomputes exactly this.
#[derive(Clone)]
pub struct Resolved {
    /// Request policy resolved for this workspace, retained when another is selected.
    pub retry: agent::Retry,
    /// What the agent runs on: the tools, the prompt, the ceiling, the effort.
    /// A subagent derives its own from this one.
    pub brief: std::sync::Arc<agent::Briefing>,
    /// Main system blocks in wire order, with sources, sizes and fingerprints.
    pub prompt_blocks: Vec<crate::core::prompt::Block>,
    /// The config's hooks, which the brief carries once armed: before then
    /// its hooks can ask no one.
    pub hooks: crate::core::hooks::Declared,
    /// The tail of the prompt a child run stands on: the workspace anchor,
    /// what the run is, and the instructions files. Rendered apart from the
    /// session's own because the subagent has its own prompt and the same tree,
    /// machine and tier, but is addressed by neither of the tool-authoring
    /// blocks.
    pub standing: std::sync::Arc<str>,
    /// Model connections available to child calls, from this configuration snapshot.
    pub subagent_models: Option<subagent::ModelResolver>,
    /// Preconfigured child agent presets discovered under `.pi/agents/` and `~/.pi/agents/`.
    pub agents: Vec<subagent::Preset>,
    /// Tool allowlist from the active role preset, validated once host-offered tools are armed.
    pub role_tools: Option<Vec<String>>,
    pub(crate) models: Arc<super::models::Models>,
    /// How far this run may reach. The session needs it to decide whether the
    /// subagent, offered after this set is cut, belongs in it.
    pub ceiling: tool::Tier,
    /// The built-ins and the surface's words, plus one command per skill.
    /// Here rather than in the Core because a skill discovered at reload has
    /// to reach the prompt the same way everything else the config decides does.
    pub commands: std::sync::Arc<Vec<Command>>,
    /// The config files this was built from, as they stood: when one moves,
    /// the session is resolved again. Skills and scripts are read live, and the
    /// prompt's files are `prompt_files`, so neither is here.
    pub watched: Vec<Stamp>,
    /// The catalog snapshot used for this session's model connection.
    pub catalog_generation: super::catalog::Generation,
    /// The script directories `brief` reads, for a session to swap for ones whose
    /// background wrappers are armed: the subagent keeps these.
    pub scripts: Vec<Arc<pi_tools::scripts::Dir>>,
    /// What the prompt was told from files, held through every reload.
    pub prompt_files: Arc<PromptFiles>,
    /// Where skills are read from, live; `None` under `--no-skills`.
    pub shelf: Option<std::sync::Arc<skills::Shelf>>,
    /// Which state of the shelf `commands` was built from.
    pub shelf_seen: u64,
    /// Worth saying once, at startup and at each reload.
    pub notes: Vec<String>,
    /// Whether the run reads memory, and so may write it.
    pub remembers: bool,
    /// The file that replaced the built-in system prompt, if one did.
    pub system: Option<PathBuf>,
    /// The files that replaced other built-in prompts.
    pub prompts: Vec<PathBuf>,
    /// Where requests go and which source said so, for `/status`: two files
    /// can each name one now.
    pub endpoint: Option<String>,
    /// The MCP servers the config names, shown with what the run stands on.
    pub mcp: Vec<String>,
    /// What the checkout sets that reaches past it, as key and value — its
    /// project file's keys and its own scripts — said at startup: nothing refuses it.
    pub project: Vec<(String, String)>,
}

/// What the prompt carries from files — the system prompt, the instructions,
/// memory — and the day. Read for a new session and after a compaction, held
/// through reloads between: a prompt that moves mid-session contradicts what
/// the model already read, and throws away the cached prefix.
#[derive(Clone, Default, PartialEq)]
pub struct PromptFiles {
    system_file: Option<PathBuf>,
    system: String,
    prompts: Vec<(PathBuf, String)>,
    instructions: Vec<(PathBuf, String)>,
    memory: Vec<(String, String)>,
    // Memory files past the budget, by name: not in the prompt.
    left_out: Vec<String>,
    day: String,
}

impl PromptFiles {
    /// The files as they stand now in `root`.
    pub fn read(pinned: &Pinned, root: &Path) -> Result<Self> {
        // The flag's file has to be there; `SYSTEM.md` only when it is.
        let system_file =
            system_file(pinned).filter(|path| pinned.system.is_some() || path.is_file());
        let system = match &system_file {
            Some(path) => std::fs::read_to_string(path)
                .with_context(|| format!("cannot read system prompt {}", path.display()))?,
            None => crate::core::prompt::default_system(),
        };
        let prompts = replacements()
            .map(|(path, _, _)| path)
            .filter(|path| path.is_file())
            .map(|path| {
                let text = std::fs::read_to_string(&path)
                    .with_context(|| format!("cannot read prompt {}", path.display()))?;
                Ok((path, text))
            })
            .collect::<Result<_>>()?;
        let (instructions, (memory, left_out)) = if pinned.no_context_files {
            (Vec::new(), (Vec::new(), Vec::new()))
        } else {
            (
                instructions::load(root, pi_store::dir().as_deref()).files,
                crate::core::memory::kept(&pi_store::memory::Memory::default(), root),
            )
        };
        let stamp = text::rfc3339(std::time::SystemTime::now());
        let day = stamp.split_once('T').map_or(&*stamp, |(day, _)| day);
        Ok(Self {
            system_file,
            system,
            prompts,
            instructions,
            memory,
            left_out,
            day: day.to_string(),
        })
    }

    /// The text the built-in prompt `name` runs under: its replacement's, or
    /// its own.
    pub fn prompt(&self, name: &str) -> Cow<'_, str> {
        let path = config::prompt_file(name);
        self.prompts
            .iter()
            .find(|(p, _)| Some(p) == path.as_ref())
            .map(|(_, text)| Cow::Borrowed(text.as_str()))
            .or_else(|| {
                REPLACEABLE
                    .iter()
                    .find(|(n, _, _)| *n == name)
                    .map(|(_, _, text)| Cow::Owned(text()))
            })
            .unwrap_or_default()
    }

    fn system_blocks(&self) -> Vec<crate::core::prompt::Block> {
        use crate::core::prompt::{Block, DEFAULT_SYSTEM, default_system};
        match &self.system_file {
            Some(path) => vec![Block::new(
                "system",
                path.display().to_string(),
                &self.system,
            )],
            None if self.system == default_system() => vec![
                Block::new("role", "built-in system", DEFAULT_SYSTEM),
                Block::new(
                    "execution",
                    "built-in execution",
                    &format!("\n\n{}", agent::EXECUTION),
                ),
            ],
            None => vec![Block::new("system", "provided system", &self.system)],
        }
    }

    /// The files that read differently in `now`, named as a person would.
    pub fn moved(&self, now: &Self, root: &Path) -> Vec<String> {
        let mut moved = Vec::new();
        if self.system != now.system {
            let path = now.system_file.as_ref().or(self.system_file.as_ref());
            moved.push(path.map_or("system prompt".into(), |p| instructions::short(p, root)));
        }
        moved.extend(
            changed(&self.prompts, &now.prompts)
                .chain(changed(&self.instructions, &now.instructions))
                .map(|p| instructions::short(p, root)),
        );
        moved.extend(changed(&self.memory, &now.memory).map(|name| memory_path(name, root)));
        moved
    }

    /// What to tell a person of the memory past the budget, if any is: a
    /// fact the model stops seeing would otherwise look forgotten.
    pub fn left_out(&self, root: &Path) -> Option<String> {
        let names: Vec<String> = self.left_out.iter().map(|n| memory_path(n, root)).collect();
        (!names.is_empty()).then(|| {
            format!(
                "memory left out — over the prompt's budget: {}",
                names.join(", ")
            )
        })
    }
}

// A memory file named as a person would, from `root`.
fn memory_path(name: &str, root: &Path) -> String {
    let main = crate::core::worktree::main_root(root);
    instructions::short(
        &pi_store::memory::Memory::default().path_of(name, &main),
        root,
    )
}

// The files that differ between `was` and `now`, added and removed ones included.
fn changed<'a, K: PartialEq>(
    was: &'a [(K, String)],
    now: &'a [(K, String)],
) -> impl Iterator<Item = &'a K> {
    let gone = was.iter().filter(|w| !now.iter().any(|n| n.0 == w.0));
    now.iter()
        .filter(|n| !was.contains(n))
        .chain(gone)
        .map(|f| &f.0)
}

/// `workspace` held to the boundary the run's ceiling calls for. A run with a
/// shell reaches everywhere through it, so a fence would only make write and
/// edit refuse what bash then does without their checks.
pub fn fence(
    workspace: tool::Workspace,
    config: &config::Config,
    pinned: &Pinned,
) -> std::io::Result<tool::Workspace> {
    let settled = config.settle(config::Flags {
        effort: pinned.effort,
        tier: pinned.tier,
    });
    let workspace = workspace.with_write_roots(&config.writable())?;
    Ok(workspace.with_fenced(!matches!(tool::Tier::from(settled.tier), tool::Tier::Exec)))
}

/// Report any tool names requested by a role preset that are unavailable in `registry`.
pub fn missing_role_tools(registry: &tool::Registry, names: &[String]) -> Option<String> {
    let available: std::collections::BTreeSet<String> = registry.names().into_iter().collect();
    let missing: Vec<&str> = (names.iter())
        .map(String::as_str)
        .filter(|name| !available.contains(*name))
        .collect();
    (!missing.is_empty())
        .then(|| format!("role tool skipped — {}: no such tool", missing.join(", ")))
}

/// Fails whole or not at all. A half-applied config is worse than a stale one,
/// which is why a reload computes all of this before touching anything.
///
/// `prompt_files` is the prompt's files as last read; `None` reads them now.
/// `words` are the surface's own, listed with the built-ins.
#[allow(clippy::too_many_arguments)]
pub fn resolve(
    pinned: &Pinned,
    workspace: &tool::Workspace,
    config: &config::Config,
    settings: &Settings,
    prompt_files: Option<Arc<PromptFiles>>,
    words: &[Command],
    mcp: &crate::core::mcp::Live,
    role: Option<&str>,
) -> Result<Resolved> {
    let root = workspace.root();
    let mut notes = Vec::new();
    if !super::dial::arm() {
        notes.push("mask off — no key to name values by, so nothing is masked".to_string());
    }
    // Before any of it is read, so a write landing meanwhile reads as a change.
    let read_from = watched(pinned, root);

    // Sources offer their tools in order, built-ins first.
    let models = Arc::new(super::models::Models::new(config));
    let mut registry = pi_tools::builtin();
    registry.read(models.clone());
    // Read live, like the scripts: a skill written while pi runs can be loaded
    // on the next turn, and typed once `Core::refresh_skills` has seen it.
    let shelf_dirs = super::tools::dirs(root, "skills");
    let project_skills = (shelf_dirs.iter())
        .find(|(_, project)| *project)
        .map(|(dir, _)| dir.clone());
    let skill_dirs: Vec<PathBuf> = shelf_dirs.into_iter().map(|(dir, _)| dir).collect();
    let shelf = (!pinned.no_skills).then(|| {
        let shelf = skills::Shelf::new(skill_dirs);
        let builtins = [ARCHITECTURE];
        Arc::new(
            builtins
                .into_iter()
                .filter_map(skills::Skill::builtin)
                .chain([tool_creator(), pi_usage()])
                .chain(pinned.skills.iter().cloned())
                .fold(shelf, skills::Shelf::with_builtin),
        )
    });
    let (found, shelf_seen) = shelf.as_ref().map(|s| s.now()).unwrap_or_default();
    // A skill that silently fails to appear is one the user goes looking
    // for in the wrong place.
    notes.extend(
        found
            .problems
            .iter()
            .map(|p| format!("skill skipped — {p}")),
    );
    // Named on the banner the way a project's own scripts are.
    let mut project_skill_names = Vec::new();
    if let Some(dir) = &project_skills {
        project_skill_names.extend(
            found
                .skills
                .iter()
                .filter(|s| s.dir.starts_with(dir))
                .map(|s| s.name.clone()),
        );
    }
    project_skill_names.sort();
    // A skill is two things at once, a command the user can type and a body
    // the model can load, and both read the same list.
    let commands = commands(&found.skills, words, &mut notes);
    if let Some(shelf) = &shelf {
        if registry.get(skills::Load::NAME).is_some() {
            notes.push("tool skipped — skill: the name is taken".to_string());
        }
        registry.read(shelf.clone());
    }

    // Read live: a script written while pi runs is a tool from the next turn,
    // the checkout's directory too, though it is not there yet.
    let dirs = super::tools::dirs(root, "tools");
    // Where a checkout's own tools belong, as the prompt names it: nothing
    // when that directory is pi's own, which the prompt already says.
    let project_tools = (dirs.iter())
        .find(|(_, project)| *project)
        .map(|(dir, _)| dir.clone());
    let script_dirs: Vec<(Arc<pi_tools::scripts::Dir>, bool)> = dirs
        .into_iter()
        .map(|(dir, project)| {
            notes.extend(pi_store::envfile::loose(&dir));
            (Arc::new(pi_tools::scripts::Dir::new(dir)), project)
        })
        .collect();
    let mut project_scripts = Vec::new();
    let mut named = std::collections::BTreeSet::new();
    for (scripts, project) in &script_dirs {
        notes.extend(
            scripts
                .skipped()
                .iter()
                .map(|p| format!("tool skipped — {p}")),
        );
        let whose = if *project { "project" } else { "user" };
        // Offered tools win a name; between directories, the one read earlier.
        // A tool offered after this (`bash`, `subagent`, `memory`) still keeps
        // its name, and says so where it is offered.
        for script in tool::Source::tools(&**scripts) {
            let name = script.name();
            let earlier = !named.insert(name.to_string());
            if registry.get(name).is_some() || earlier {
                notes.push(format!(
                    "tool skipped — {whose} script {name}: the name is taken"
                ));
            } else if *project {
                project_scripts.push(name.to_string());
            }
        }
    }
    let scripts: Vec<_> = script_dirs.into_iter().map(|(dir, _)| dir).collect();
    for dir in &scripts {
        registry.read(dir.clone());
    }
    // Read live like the scripts: a server's tools join once it has listed them.
    if !config.mcp.is_empty() {
        registry.read(Arc::new(mcp.clone()));
    }

    let settled = config.settle(config::Flags {
        effort: pinned.effort,
        tier: pinned.tier,
    });
    let tier = tool::Tier::from(settled.tier);
    let effort = match settled.effort {
        // `unsupported` is refused anywhere but a model's entry.
        EffortArg::Unsupported | EffortArg::Off => Effort::Off,
        EffortArg::Low => Effort::Low,
        EffortArg::Medium => Effort::Medium,
        EffortArg::High => Effort::High,
    };
    // A team role that names a preset takes that profile: the preset may only
    // tighten the run, never loosen what the flags and the config decided.
    let found_agents = super::agents::discover(root);
    notes.extend(
        found_agents
            .problems
            .iter()
            .map(|p| format!("agent skipped — {p}")),
    );
    let preset = role.and_then(|name| found_agents.agents.iter().find(|a| a.name == name));
    let tier = preset
        .and_then(|p| p.tier)
        .map_or(tier, |ceiling| tier.narrow(ceiling));
    let workspace = if !matches!(tier, tool::Tier::Exec) && workspace.write_roots().is_empty() {
        workspace
            .clone()
            .with_write_roots(&config.writable())?
            .with_fenced(true)
    } else {
        workspace
            .clone()
            .with_fenced(!matches!(tier, tool::Tier::Exec))
    };
    let effort = if pinned.effort.is_some() {
        effort
    } else {
        preset.and_then(|p| p.effort).unwrap_or(effort)
    };

    let prompt_files = match prompt_files {
        Some(files) => files,
        None => Arc::new(PromptFiles::read(pinned, root)?),
    };
    let mut system = prompt_files.system.clone();
    // Everything the run needs to know about pi rides here rather than in the
    // system prompt, so that a replaced or empty one loses none of it.
    // Said only where skills are offered and the home may be written; the
    // write tool's own check, so a symlinked home is judged as it is.
    let pi_home = pi_store::dir().filter(|home| {
        shelf.is_some()
            && tool::Tier::Write.under(tier)
            && home
                .to_str()
                .is_some_and(|h| workspace.resolve(h, tool::Tier::Write).is_ok())
    });
    notes.extend(prompt_files.left_out(root));
    // Appended rather than sent as a message: standing instructions don't
    // change within a run, and the system prompt is what a provider caches.
    let facts = crate::core::prompt::Standing {
        workspace: root.to_path_buf(),
        // Only a run that may write is told to put tools there.
        project_tools: project_tools.filter(|_| tool::Tier::Write.under(tier)),
        fenced: workspace.fenced(),
        pi_home,
        instructions: prompt_files.instructions.clone(),
        memory: prompt_files.memory.clone(),
        day: prompt_files.day.clone(),
        tier,
    };
    let mut prompt_blocks = prompt_files.system_blocks();
    for (block, text) in facts.blocks() {
        prompt_blocks.push(block);
        system.push_str(&text);
    }
    if let Some(preset) = preset.filter(|p| !p.prompt.is_empty()) {
        let block_text = format!("\n\n{}", preset.prompt);
        prompt_blocks.push(crate::core::prompt::Block::new(
            "role",
            format!("@{} preset", preset.name),
            &block_text,
        ));
        system.push_str(&block_text);
    } else if role.is_none() && !found_agents.agents.is_empty() {
        let list = found_agents
            .agents
            .iter()
            .map(|a| format!("- @{}: {}", a.name, a.description))
            .collect::<Vec<_>>()
            .join("\n");
        let block_text = format!(
            "\n\nAvailable team agent presets (the user can summon them with `@name`, or you can coordinate with `tell`):\n{list}"
        );
        prompt_blocks.push(crate::core::prompt::Block::new(
            "team",
            "agent presets",
            &block_text,
        ));
        system.push_str(&block_text);
    }
    // A child stands on the same tree, machine and tier, but not on the blocks
    // that address a run serving a user: nobody can ask it for a tool, and it
    // has no next turn for one to appear in.
    let for_child = crate::core::prompt::Standing {
        project_tools: None,
        pi_home: None,
        ..facts
    }
    .render();

    let mut registry = registry.within(tier);
    let role_tools = preset.and_then(|p| p.tools.clone());
    if let Some(names) = &role_tools {
        registry = registry.only(names);
    }

    let hooks = crate::core::hooks::Declared::new(&config.hooks, &workspace);
    Ok(Resolved {
        retry: crate::core::retry(config),
        brief: std::sync::Arc::new(agent::Briefing {
            registry,
            system,
            summarize: prompt_files.prompt("summarize").into_owned(),
            effort,
            approver: std::sync::Arc::new(agent::Ceiling(tier)),
            hooks: hooks.arm(
                std::sync::Arc::new(::execution::channel::NoOne),
                shelf.clone(),
            ),
        }),
        prompt_blocks,
        hooks,
        subagent_models: Some(super::dial::subagent_models(pinned, models.clone())),
        agents: found_agents.agents,
        role_tools,
        models,
        standing: for_child.into(),
        ceiling: tier,
        commands: std::sync::Arc::new(commands),
        watched: read_from,
        catalog_generation: Default::default(),
        scripts,
        shelf,
        shelf_seen,
        notes,
        remembers: !pinned.no_context_files,
        system: prompt_files.system_file.clone(),
        prompts: prompt_files
            .prompts
            .iter()
            .map(|(p, _)| p.clone())
            .collect(),
        prompt_files,
        endpoint: endpoint(pinned),
        mcp: mcp_names(config, settings),
        project: settings
            .project_reaching()
            .map(|(_, keys)| keys)
            .unwrap_or_default()
            .into_iter()
            .chain(
                (!project_scripts.is_empty()).then(|| ("tools".into(), project_scripts.join(", "))),
            )
            .chain(
                (!project_skill_names.is_empty())
                    .then(|| ("skills".into(), project_skill_names.join(", "))),
            )
            .collect(),
    })
}

// The file that replaces the built-in system prompt: the flag's, else
// `SYSTEM.md` in pi's home, whether or not that one exists yet.
fn system_file(pinned: &Pinned) -> Option<PathBuf> {
    pinned
        .system
        .as_ref()
        .map(PathBuf::from)
        .or_else(config::system_file)
}

const TOOL_CREATOR: &str = include_str!("../../skills/tool-creator/SKILL.md");

// The parts few tools need stay out of the instructions until asked for.
const WRITING: (&str, &str) = ("writing.md", include_str!("../../skills/writing.md"));

// A script's fd 3 protocol: what it may say and what pi writes back. A script
// author and a driver of one read the same page.
const EVENTS: (&str, &str) = ("events.md", include_str!("../../skills/events.md"));

const TOOL_CREATOR_FILES: [(&str, &str); 4] = [
    (
        "interface.md",
        include_str!("../../skills/tool-creator/interface.md"),
    ),
    (
        "background.md",
        include_str!("../../skills/tool-creator/background.md"),
    ),
    EVENTS,
    WRITING,
];

fn tool_creator() -> skills::Skill {
    skills::Skill::builtin(TOOL_CREATOR)
        .expect("a valid built-in skill")
        .with_files(
            TOOL_CREATOR_FILES
                .iter()
                .map(|(name, text)| (name.to_string(), *text))
                .collect(),
        )
}
const ARCHITECTURE: &str = include_str!("../../skills/architecture/SKILL.md");

// What a session, a tool, a script or a file does: the pages the README no
// longer carries, so the model can answer for them.
const PI_USAGE: &str = include_str!("../../skills/pi-usage/SKILL.md");
// The field reference travels with the skill: it is the file a user copies,
// so the model edits the shape that user will read.
const PI_USAGE_FILES: [(&str, &str); 9] = [
    (
        "references/session.md",
        include_str!("../../skills/pi-usage/references/session.md"),
    ),
    (
        "references/team.md",
        include_str!("../../skills/pi-usage/references/team.md"),
    ),
    (
        "references/tools.md",
        include_str!("../../skills/pi-usage/references/tools.md"),
    ),
    ("references/events.md", EVENTS.1),
    (
        "references/context.md",
        include_str!("../../skills/pi-usage/references/context.md"),
    ),
    (
        "references/files.md",
        include_str!("../../skills/pi-usage/references/files.md"),
    ),
    ("settings.toml", pi_store::config::EXAMPLE_SETTINGS),
    (
        "references/provider.md",
        include_str!("../../skills/pi-usage/references/provider.md"),
    ),
    (
        "references/mcp.md",
        include_str!("../../skills/pi-usage/references/mcp.md"),
    ),
];

fn pi_usage() -> skills::Skill {
    skills::Skill::builtin(PI_USAGE)
        .expect("a valid built-in skill")
        .with_files(
            PI_USAGE_FILES
                .iter()
                .map(|(name, text)| (name.to_string(), *text))
                .collect(),
        )
}

/// The files a resolve in `root` reads, as they stand now: missing ones are
/// left out, so one appearing is a change too. A tools directory's `.env` is
/// here because what it holds reaches the mask and the scripts per call, so an
/// edit takes effect without a restart.
pub fn watched(pinned: &Pinned, root: &Path) -> Vec<Stamp> {
    let mut paths: Vec<PathBuf> = Vec::new();
    paths.extend(
        pinned
            .config
            .as_ref()
            .map(PathBuf::from)
            .or_else(config::global_path),
    );
    paths.extend(config::project_file(root));
    paths.extend(
        (super::tools::dirs(root, "tools"))
            .into_iter()
            .map(|(dir, _)| pi_store::envfile::path(&dir)),
    );
    let mut stamps: Vec<Stamp> = paths.into_iter().filter_map(tool::stamp::of).collect();
    stamps.extend(super::agents::watched(root));
    stamps
}

/// A file `/edit` offers and how its changes take effect.
#[derive(Debug)]
pub struct Editable {
    pub path: PathBuf,
    pub name: String,
    pub note: String,
    prompt: bool,
}

impl Editable {
    /// The filename displayed when choosing among editable files.
    pub fn basename(&self) -> Cow<'_, str> {
        self.path
            .file_name()
            .unwrap_or(self.path.as_os_str())
            .to_string_lossy()
    }

    /// Whether changes affect the prompt at a new session or compaction.
    pub fn is_prompt(&self) -> bool {
        self.prompt
    }

    // Open a missing replacement on the built-in text it would replace.
    pub(super) fn seed(&self) -> std::io::Result<()> {
        if self.prompt
            && !self.path.exists()
            && let Some(default) = builtin_of(&self.path)
        {
            if let Some(dir) = self.path.parent() {
                std::fs::create_dir_all(dir)?;
            }
            std::fs::write(&self.path, default())?;
        }
        Ok(())
    }

    /// Remove a prompt replacement that still matches the built-in text.
    pub fn unseed(&self) -> bool {
        self.prompt
            && builtin_of(&self.path).is_some_and(|default| {
                std::fs::read_to_string(&self.path).is_ok_and(|now| now == default())
                    && std::fs::remove_file(&self.path).is_ok()
            })
    }
}

impl From<Editable> for crate::input::commands::EditChoice {
    fn from(e: Editable) -> Self {
        Self {
            basename: e.basename().into_owned(),
            name: e.name,
            note: e.note,
        }
    }
}

/// Settings and prompt files to edit in `root`. Settings, the system prompt,
/// and this checkout's `AGENTS.md` can be offered before they exist.
/// Related files stay together, with existing files first in each group.
pub fn editable(pinned: &Pinned, root: &Path) -> Vec<Editable> {
    const BUILT: &str = "[BUILT]";

    #[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
    enum Group {
        Settings,
        Instructions,
        Memory,
        Prompts,
    }

    let project = config::project_target(root);
    let user = pinned
        .config
        .as_deref()
        .map(PathBuf::from)
        .or_else(config::global_path)
        .map(|path| std::path::absolute(&path).unwrap_or(path));
    let shared_settings =
        matches!((&project, &user), (Some(project), Some(user)) if same_path(project, user));
    let user_settings = if pinned.config.is_some() {
        "Settings from --config"
    } else {
        "Defaults for all projects"
    };
    let settings = if shared_settings {
        [
            (project, "[USER+PROJ]", "Used as both settings files"),
            (None, "", ""),
        ]
    } else {
        [
            (project, "[PROJ]", "Overrides user settings"),
            (user, "[USER]", user_settings),
        ]
    };
    let mut files: Vec<(_, _, _, Cow<'_, str>)> = settings
        .into_iter()
        .filter_map(|(path, scope, about)| Some((path?, Group::Settings, scope, about.into())))
        .collect();
    if !pinned.no_context_files {
        let pi = pi_store::dir();
        let personal = pi.as_ref().map(|p| p.join("AGENTS.md"));
        let personal_is_here = pi.as_deref().is_some_and(|pi| same_path(pi, root));
        let here = root.join("AGENTS.md");
        let user_instructions = ("[USER]", "Instructions for all projects");
        let (scope, about) = if personal_is_here {
            user_instructions
        } else {
            ("[PROJ]", "Workspace instructions")
        };
        files.push((here.clone(), Group::Instructions, scope, about.into()));
        // Innermost first: the nearer a file, the likelier it is the one edited.
        files.extend(
            instructions::paths(root, instructions::home().as_deref(), pi.as_deref())
                .into_iter()
                .rev()
                .filter(|p| *p != here)
                .filter(|p| !personal_is_here || Some(p) != personal.as_ref())
                .map(|path| {
                    let (scope, about) = if personal.as_ref() == Some(&path) {
                        (user_instructions.0, user_instructions.1.into())
                    } else {
                        let inherited = path.parent().and_then(Path::file_name).map_or_else(
                            || "parent directory".into(),
                            |name| name.to_string_lossy(),
                        );
                        ("[PROJ]", format!("Inherited from {inherited}").into())
                    };
                    (path, Group::Instructions, scope, about)
                }),
        );
        let memory = pi_store::memory::Memory::default();
        let main = crate::core::worktree::main_root(root);
        let project = memory.project_path(&main);
        let mut paths = memory.paths(&main);
        paths.sort_by_key(|p| *p != project);
        files.extend(paths.into_iter().map(|path| {
            let about = if path == project {
                "Project memory"
            } else {
                "Shared across projects"
            };
            (path, Group::Memory, "[MEM]", about.into())
        }));
    }
    files.extend(system_file(pinned).map(|path| {
        let (scope, about) = if pinned.system.is_some() {
            ("[USER]", "System prompt from --system")
        } else {
            (BUILT, "System prompt")
        };
        (path, Group::Prompts, scope, about.into())
    }));
    files
        .extend(replacements().map(|(path, about, _)| (path, Group::Prompts, BUILT, about.into())));
    let mut ranked: Vec<_> = files
        .into_iter()
        .filter_map(|(path, group, scope, about)| {
            let prompt = group != Group::Settings;
            let meta = std::fs::metadata(&path);
            if group == Group::Memory && !meta.as_ref().is_ok_and(|meta| meta.is_file()) {
                return None;
            }
            let missing = meta.is_err();
            let state = match meta {
                Ok(meta) if scope == BUILT => {
                    format!("override · {}", pi_store::text::size(meta.len()))
                }
                Ok(meta) => pi_store::text::size(meta.len()),
                Err(_) if scope == BUILT => "starts from default".into(),
                Err(_) => "new on save".into(),
            };
            let file = Editable {
                name: instructions::short(&path, root),
                path,
                note: format!("{scope} {about} · {state}"),
                prompt,
            };
            Some(((group, missing), file))
        })
        .collect();
    ranked.sort_by_key(|(rank, _)| *rank);
    ranked.into_iter().map(|(_, file)| file).collect()
}

fn same_path(left: &Path, right: &Path) -> bool {
    left == right
        || matches!((left.canonicalize(), right.canonicalize()), (Ok(left), Ok(right)) if left == right)
}

// Where each replaceable prompt's file would be, with the text it replaces.
fn replacements() -> impl Iterator<Item = (PathBuf, &'static str, DefaultPrompt)> {
    REPLACEABLE
        .iter()
        .filter_map(|(name, about, text)| Some((config::prompt_file(name)?, *about, *text)))
}

// The built-in text the file at `path` replaces, when it replaces one. A
// `--system` file is not one: the flag needs it there, so it is never removed.
fn builtin_of(path: &Path) -> Option<DefaultPrompt> {
    if config::system_file().as_deref() == Some(path) {
        return Some(crate::core::prompt::default_system);
    }
    replacements()
        .find(|(p, _, _)| p == path)
        .map(|(_, _, default)| default)
}

// The servers in force the project file does not name: those it does are
// said with the rest of what it sets.
fn mcp_names(config: &config::Config, settings: &Settings) -> Vec<String> {
    let project = settings
        .project_tree()
        .and_then(|(_, tree)| tree.get("mcp")?.as_table());
    config
        .mcp
        .keys()
        .filter(|name| !project.is_some_and(|names| names.contains_key(*name)))
        .cloned()
        .collect()
}

// An explicit URL applies to every provider; otherwise the active model's
// connection is shown by the caller that owns its resolved specification.
fn endpoint(pinned: &Pinned) -> Option<String> {
    let url = config::expand_base_url(pinned.base_url.as_deref()?);
    Some(format!("endpoint: {url} (--base-url)"))
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    // A tools directory's `.env` is read by its wrapper on every call, so an
    // edit has to reach the mask the same turn: watching it is what makes a
    // reload happen at all, and a reload is what arms the new value.
    #[test]
    fn a_tools_env_file_is_watched() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("repo");
        let env = root.join(".pi/.env");
        std::fs::create_dir_all(env.parent().unwrap()).unwrap();
        std::fs::write(&env, "TOKEN=1234567890abcdef\n").unwrap();

        let stamps = super::watched(&crate::args::Pinned::default(), &root);
        assert!(stamps.iter().any(|(path, ..)| *path == env), "{stamps:?}");
    }

    #[test]
    fn the_prompt_names_the_project_directory_used_for_discovery() {
        let temp = tempfile::tempdir().unwrap();
        let repo = temp.path().join("repo");
        let root_tools = repo.join(".pi/tools");
        let nested = repo.join("packages/app");
        let near_tools = nested.join(".pi/tools");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::create_dir_all(&nested).unwrap();
        let workspace = tool::Workspace::new(&nested).unwrap().unfenced();
        let pinned = crate::args::Pinned {
            no_skills: true,
            no_context_files: true,
            tier: Some(pi_store::args::TierArg::Exec),
            ..Default::default()
        };
        let settings = pi_store::settings::Settings::new(toml::Table::new().into(), None);
        let files = std::sync::Arc::new(super::PromptFiles {
            system: "A custom system prompt.".into(),
            ..Default::default()
        });
        for (dir, create) in [
            (&root_tools, false),
            (&root_tools, true),
            (&near_tools, true),
        ] {
            if create {
                std::fs::create_dir_all(dir).unwrap();
                std::fs::write(
                    dir.join("project_tool.sh"),
                    "#!/bin/sh\n# ---\n# description = 'A project tool.'\n# ---\necho ok\n",
                )
                .unwrap();
            }
            let resolved = super::resolve(
                &pinned,
                &workspace,
                &Default::default(),
                &settings,
                Some(files.clone()),
                &[],
                &crate::core::mcp::Live::default(),
                None,
            )
            .unwrap();
            let block = format!("<project_tools path=\"{}\">", dir.display());
            assert!(
                resolved.brief.system.contains(&block),
                "{}",
                resolved.brief.system
            );
            // Nobody can ask a child for a tool, so it is not told where to put one.
            assert!(!resolved.standing.contains("<project_tools"));
            assert!(!resolved.standing.contains("<pi_home"));
            assert_eq!(
                resolved.brief.registry.get("project_tool").is_some(),
                create
            );
            assert_eq!(dir.exists(), create);
        }
        let read_only = crate::args::Pinned {
            tier: Some(pi_store::args::TierArg::Read),
            ..pinned
        };
        let resolved = super::resolve(
            &read_only,
            &workspace,
            &Default::default(),
            &settings,
            Some(files),
            &[],
            &crate::core::mcp::Live::default(),
            None,
        )
        .unwrap();
        assert!(!resolved.brief.system.contains("<project_tools"));
    }

    // A checkout's skill or script of a name an already-known one holds must
    // be the one offered: the reason to put one in the project is that it
    // belongs to that tree.
    #[test]
    fn a_project_directory_is_read_before_the_home_one() {
        let project = PathBuf::from("/repo/.pi/skills");
        let home = Some(PathBuf::from("/home/u/.pi/skills"));
        assert_eq!(
            crate::core::tools::project_first(Some(&project), home.clone()),
            [
                (PathBuf::from("/repo/.pi/skills"), true),
                (PathBuf::from("/home/u/.pi/skills"), false)
            ]
        );
        assert_eq!(
            crate::core::tools::project_first(None, home),
            [(PathBuf::from("/home/u/.pi/skills"), false)],
            "no project directory, the home alone"
        );
    }

    // A name the table and a lookup spell apart would run that part of pi
    // on an empty prompt, and nothing on screen would say so.
    #[test]
    fn every_replaceable_prompt_falls_back_to_its_built_in() {
        let files = super::PromptFiles::default();
        for (name, _, text) in crate::core::prompt::REPLACEABLE {
            let text = text();
            assert!(!text.trim().is_empty(), "{name}");
            assert_eq!(files.prompt(name), text, "{name}");
        }
    }

    #[test]
    fn defaults_share_execution_rules_but_replacements_replace_them_whole() {
        let dir = tempfile::tempdir().unwrap();
        let workspace = tool::Workspace::new(dir.path()).unwrap();
        let settings = pi_store::settings::Settings::new(toml::Table::new().into(), None);
        let pinned = crate::args::Pinned {
            no_skills: true,
            no_context_files: true,
            tier: Some(pi_store::args::TierArg::Read),
            ..Default::default()
        };
        for custom in [None, Some("Only answer the question."), Some("")] {
            let files = std::sync::Arc::new(super::PromptFiles {
                system: custom.map_or_else(crate::core::prompt::default_system, str::to_string),
                system_file: custom.map(|_| dir.path().join("system.md")),
                day: "2026-11-01".into(),
                ..Default::default()
            });
            let resolved = super::resolve(
                &pinned,
                &workspace,
                &Default::default(),
                &settings,
                Some(files.clone()),
                &[],
                &crate::core::mcp::Live::default(),
                None,
            )
            .unwrap();
            assert!(resolved.brief.system.starts_with(&files.system));
            assert_eq!(
                resolved.brief.system.matches(agent::EXECUTION).count(),
                usize::from(custom.is_none())
            );
            assert_eq!(
                resolved
                    .prompt_blocks
                    .iter()
                    .map(|b| b.bytes)
                    .sum::<usize>(),
                resolved.brief.system.len(),
            );
            assert!(files.prompt("subagent").contains(agent::EXECUTION));
            assert!(!files.prompt("summarize").contains(agent::EXECUTION));
        }

        let child_path = pi_store::config::prompt_file("subagent").unwrap();
        for text in ["Only return the answer.", ""] {
            let files = super::PromptFiles {
                prompts: vec![(child_path.clone(), text.into())],
                ..Default::default()
            };
            assert_eq!(files.prompt("subagent"), text);
        }
    }

    // A built-in skill is dropped without a word when its header does not parse.
    #[test]
    fn the_creators_and_connection_instructions_are_builtin_skills() {
        for (name, text) in [
            ("tool-creator", super::TOOL_CREATOR),
            ("pi-usage", super::PI_USAGE),
            ("architecture", super::ARCHITECTURE),
        ] {
            let skill = skills::Skill::builtin(text).expect("a valid built-in skill");
            assert_eq!(skill.name, name);
        }
    }

    // A file the instructions name but the skill cannot serve fails only when the model asks for it.
    #[test]
    fn the_creators_serve_every_file_their_instructions_name() {
        for skill in [super::tool_creator(), super::pi_usage()] {
            let text = skill.text().unwrap();
            // A reference is a `.md` file the instructions list, or a name they
            // ask for with `file:`. Files an example tells the model to create
            // are neither.
            let listed = text
                .split('`')
                .skip(1)
                .step_by(2)
                .filter(|word| word.ends_with(".md") && *word != "SKILL.md");
            let asked = text.match_indices("file: \"").filter_map(|(start, asked)| {
                let rest = &text[start + asked.len()..];
                let name = &rest[..rest.find('"')?];
                (!name.is_empty() && !name.contains('<') && name != "SKILL.md").then_some(name)
            });
            for file in listed.chain(asked) {
                assert!(
                    skill.builtin_files.iter().any(|(name, _)| name == file),
                    "{} names {file}",
                    skill.name
                );
            }
        }
    }

    #[test]
    fn the_creators_are_offered_as_skills_and_commands_unless_skills_are_disabled() {
        let dir = tempfile::tempdir().unwrap();
        let workspace = tool::Workspace::new(dir.path()).unwrap();
        let settings = pi_store::settings::Settings::new(toml::Table::new().into(), None);
        for no_skills in [false, true] {
            let pinned = crate::args::Pinned {
                no_skills,
                skills: vec![skills::Skill::builtin(
                    "---\nname: caller-skill\ndescription: Instructions supplied by the caller.\n---\n",
                ).unwrap().with_files(vec![("example.txt".into(), "example")])],
                no_context_files: true,
                ..Default::default()
            };
            let resolved = super::resolve(
                &pinned,
                &workspace,
                &Default::default(),
                &settings,
                Some(std::sync::Arc::new(super::PromptFiles::default())),
                &[],
                &crate::core::mcp::Live::default(),
                None,
            )
            .unwrap();
            let loader = resolved.brief.registry.get(skills::Load::NAME);
            assert_eq!(loader.is_some(), !no_skills);
            if let Some(shelf) = &resolved.shelf {
                let found = shelf.now().0;
                let supplied = found
                    .skills
                    .iter()
                    .find(|s| s.name == "caller-skill")
                    .unwrap();
                assert_eq!(
                    supplied.builtin_files,
                    vec![("example.txt".into(), "example")]
                );
            }
            for name in ["tool-creator", "architecture", "caller-skill"] {
                assert_eq!(
                    resolved
                        .commands
                        .iter()
                        .any(|command| command.word.strip_prefix('/') == Some(name)),
                    !no_skills,
                    "{name}"
                );
                if let Some(loader) = &loader {
                    assert!(loader.description().contains(name), "{name}");
                }
            }
        }
    }

    // A file the instructions never name is one the model never reads.
    #[test]
    fn the_tool_creator_names_each_of_its_files() {
        for (name, _) in super::TOOL_CREATOR_FILES {
            assert!(super::TOOL_CREATOR.contains(&format!("`{name}`")), "{name}");
        }
    }

    // Models copy these examples, so exercise them through tool discovery.
    #[test]
    fn the_tool_creator_examples_are_scripts_pi_accepts() {
        let dir = tempfile::tempdir().unwrap();
        for (language, filename) in [("rust", "count.rs"), ("sh", "count-shell")] {
            let example = super::TOOL_CREATOR
                .split(&format!("```{language}\n"))
                .nth(1)
                .and_then(|rest| rest.split("```").next())
                .expect("a tool example");
            std::fs::write(dir.path().join(filename), example).unwrap();
        }
        let (found, skipped) = pi_tools::scripts::discover_in(dir.path());
        assert!(skipped.is_empty(), "{skipped:?}");
        assert_eq!(found.len(), 2);
        for script in found {
            let schema = tool::Tool::schema(&script);
            assert_eq!(schema["required"], serde_json::json!(["file"]));
            assert_eq!(schema["properties"]["file"]["type"], "string");
        }
    }

    #[test]
    fn role_preset_narrows_tier_respects_pinned_effort_and_keeps_prompt_blocks_balanced() {
        let dir = tempfile::tempdir().unwrap();
        let agents = dir.path().join(".pi/agents");
        std::fs::create_dir_all(&agents).unwrap();
        std::fs::write(
            agents.join("reviewer.md"),
            "---\ndescription: Code reviewer\ntier: write\neffort: high\ntools: [read, bash, missing]\n---\nReview carefully.\n",
        )
        .unwrap();
        std::fs::write(
            agents.join("net-only.md"),
            "---\ndescription: Web lookup\ntier: net\n---\nFetch only.\n",
        )
        .unwrap();

        let workspace = tool::Workspace::new(dir.path()).unwrap().unfenced();
        let settings = pi_store::settings::Settings::new(toml::Table::new().into(), None);
        let pinned = crate::args::Pinned {
            no_skills: true,
            no_context_files: true,
            effort: Some(pi_store::args::EffortArg::Low),
            ..Default::default()
        };
        let resolved = super::resolve(
            &pinned,
            &workspace,
            &Default::default(),
            &settings,
            Some(std::sync::Arc::new(super::PromptFiles::default())),
            &[],
            &crate::core::mcp::Live::default(),
            Some("reviewer"),
        )
        .unwrap();
        assert_eq!(resolved.ceiling, tool::Tier::Write);
        assert_eq!(resolved.brief.effort, llm::request::Effort::Low);
        assert!(
            resolved
                .brief
                .system
                .contains("can change files only inside the workspace")
        );
        assert!(resolved.brief.system.ends_with("Review carefully."));
        let block_bytes: usize = resolved.prompt_blocks.iter().map(|b| b.bytes).sum();
        assert_eq!(block_bytes, resolved.brief.system.len());
        assert_eq!(
            resolved.role_tools.as_deref(),
            Some(
                [
                    "read".to_string(),
                    "bash".to_string(),
                    "missing".to_string()
                ]
                .as_slice()
            )
        );

        let mut registry = resolved.brief.registry.clone();
        registry.offer(std::sync::Arc::new(pi_tools::bash::Bash::foreground()));
        let note = super::missing_role_tools(&registry, resolved.role_tools.as_deref().unwrap());
        assert_eq!(
            note.as_deref(),
            Some("role tool skipped — bash, missing: no such tool")
        );

        std::fs::write(
            agents.join("coder.md"),
            "---\ndescription: Coder\ntools: [read, bash]\n---\nCode.\n",
        )
        .unwrap();
        let exec_resolved = super::resolve(
            &pinned,
            &workspace,
            &Default::default(),
            &settings,
            Some(std::sync::Arc::new(super::PromptFiles::default())),
            &[],
            &crate::core::mcp::Live::default(),
            Some("coder"),
        )
        .unwrap();
        let mut exec_registry = exec_resolved.brief.registry.clone();
        exec_registry.offer(std::sync::Arc::new(pi_tools::bash::Bash::foreground()));
        assert_eq!(
            super::missing_role_tools(&exec_registry, exec_resolved.role_tools.as_deref().unwrap()),
            None
        );

        // `Write` pinned + `net` preset meet at `Read` rather than failing open.
        let write_pinned = crate::args::Pinned {
            no_skills: true,
            no_context_files: true,
            tier: Some(pi_store::args::TierArg::Write),
            ..Default::default()
        };
        let net_resolved = super::resolve(
            &write_pinned,
            &workspace,
            &Default::default(),
            &settings,
            Some(std::sync::Arc::new(super::PromptFiles::default())),
            &[],
            &crate::core::mcp::Live::default(),
            Some("net-only"),
        )
        .unwrap();
        assert_eq!(net_resolved.ceiling, tool::Tier::Read);
    }
}
