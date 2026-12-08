//! Named agent presets loaded from `~/.pi/agents/*.md` and `.pi/agents/*.md`.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use llm::request::Effort;
use pi_store::args::{EffortArg, TierArg};
use serde::Deserialize;
use subagent::{Preset, WorkspaceMode};
use tool::limit::{MAX_BYTES, MAX_TEXT, over_limit};
use tool::stamp::Stamp;

const DESCRIPTION_LIMIT: usize = 1_000;

#[derive(Debug, Default)]
pub(super) struct Found {
    pub agents: Vec<Preset>,
    pub problems: Vec<String>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum ModelField {
    One(String),
    Many(Vec<String>),
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "lowercase")]
enum WorkspaceArg {
    Shared,
    Worktree,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Header {
    name: Option<String>,
    description: Option<String>,
    model: Option<ModelField>,
    effort: Option<EffortArg>,
    tier: Option<TierArg>,
    tools: Option<Vec<String>>,
    #[serde(default)]
    skills: Vec<String>,
    workspace: Option<WorkspaceArg>,
}

/// Discover agent presets under `.pi/agents/*.md` and `~/.pi/agents/*.md`.
/// Project definitions override user definitions of the same name.
pub(super) fn discover(root: &Path) -> Found {
    discover_in(&super::tools::dirs(root, "agents"))
}

fn discover_in(dirs: &[(PathBuf, bool)]) -> Found {
    let mut found = Found::default();
    let mut claimed = HashSet::new();
    for (dir, _) in dirs {
        let mut seen_here: HashMap<String, PathBuf> = HashMap::new();
        for (path, _, len) in md_files(dir) {
            match read_one(&path, len) {
                Ok(agent) => {
                    if let Some(first) = seen_here.get(&agent.name) {
                        found.problems.push(format!(
                            "{}: `{}` is already defined by {}",
                            path.display(),
                            agent.name,
                            first.display()
                        ));
                    } else if claimed.insert(agent.name.clone()) {
                        seen_here.insert(agent.name.clone(), path);
                        found.agents.push(agent);
                    }
                }
                Err(why) => found.problems.push(why),
            }
        }
    }
    found.agents.sort_by(|a, b| a.name.cmp(&b.name));
    found
}

/// Stamps for existing `agents/` directories and their `.md` files so edits take
/// effect on reload without polling the whole filesystem.
pub(super) fn watched(root: &Path) -> Vec<Stamp> {
    let mut stamps = Vec::new();
    for (dir, _) in super::tools::dirs(root, "agents") {
        if let Some(stamp) = tool::stamp::of(dir.clone()) {
            stamps.push(stamp);
        }
        stamps.extend(md_files(&dir));
    }
    stamps
}

/// The files under `dir` a preset may come from, each as a stamp so neither
/// watching nor discovery stats a file twice.
fn md_files(dir: &Path) -> Vec<Stamp> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut files: Vec<Stamp> = entries.flatten().filter_map(preset_stamp).collect();
    files.sort_by(|a, b| a.0.cmp(&b.0));
    files
}

fn preset_stamp(entry: std::fs::DirEntry) -> Option<Stamp> {
    let name = entry.file_name();
    let name = name.to_str()?;
    if name.starts_with('.') || !name.ends_with(".md") {
        return None;
    }
    let path = entry.path();
    let meta = std::fs::metadata(&path).ok()?;
    if !meta.is_file() {
        return None;
    }
    Some(tool::stamp::from_meta(path, &meta))
}

fn read_one(path: &Path, len: u64) -> Result<Preset, String> {
    let shown = path.display().to_string();
    if len > MAX_BYTES {
        return Err(over_limit(&shown, len));
    }
    let text = std::fs::read_to_string(path).map_err(|e| format!("{shown}: {e}"))?;
    let (header, body) = parse(&text, &shown)?;
    let body = body.trim();
    if body.len() > MAX_TEXT {
        return Err(format!(
            "{shown}: {} bytes of instructions, over the {MAX_TEXT} a role prompt may hold. \
             Trim it to what the role needs.",
            body.len()
        ));
    }

    let description = header
        .description
        .as_deref()
        .map(|text| tool::fold_words(text, DESCRIPTION_LIMIT))
        .filter(|d| !d.is_empty())
        .ok_or_else(|| format!("{shown}: agent preset has no description"))?;

    let fallback = path
        .file_stem()
        .and_then(|n| n.to_str())
        .unwrap_or_default();
    let name = header
        .name
        .as_deref()
        .map(str::trim)
        .unwrap_or(fallback)
        .to_string();
    if !tool::usable_name(&name) {
        return Err(format!(
            "{shown}: `{name}` is not a usable agent name (a-z, 0-9, - and _, up to 64)"
        ));
    }

    let models = match header.model {
        None => Vec::new(),
        Some(ModelField::One(one)) => trim_list(vec![one], "model", &shown)?,
        Some(ModelField::Many(many)) if many.is_empty() => {
            return Err(format!("{shown}: `model` list must not be empty"));
        }
        Some(ModelField::Many(many)) => trim_list(many, "model", &shown)?,
    };

    let effort = match header.effort {
        None => None,
        Some(EffortArg::Off) => Some(Effort::Off),
        Some(EffortArg::Low) => Some(Effort::Low),
        Some(EffortArg::Medium) => Some(Effort::Medium),
        Some(EffortArg::High) => Some(Effort::High),
        Some(EffortArg::Unsupported) => {
            return Err(format!(
                "{shown}: effort `unsupported` is only valid in model entries"
            ));
        }
    };

    let tools = header
        .tools
        .map(|list| trim_list(list, "tool", &shown))
        .transpose()?;
    let skills = trim_list(header.skills, "skill", &shown)?;
    let workspace = match header.workspace {
        Some(WorkspaceArg::Worktree) => WorkspaceMode::Worktree,
        _ => WorkspaceMode::Shared,
    };

    Ok(Preset {
        name,
        description,
        models,
        effort,
        tier: header.tier.map(tool::Tier::from),
        tools,
        skills,
        workspace,
        prompt: body.to_string(),
    })
}

fn trim_list(items: Vec<String>, kind: &str, shown: &str) -> Result<Vec<String>, String> {
    items
        .into_iter()
        .map(|item| {
            // A folded YAML value can carry line breaks; a name may not.
            let trimmed = item.split_whitespace().collect::<Vec<_>>().join(" ");
            if trimmed.is_empty() {
                Err(format!("{shown}: `{kind}` entries must not be empty"))
            } else {
                Ok(trimmed)
            }
        })
        .collect()
}

fn parse<'a>(text: &'a str, shown: &str) -> Result<(Header, &'a str), String> {
    let Some((raw_header, body)) = tool::fenced(text) else {
        return Ok((Header::default(), text));
    };
    if raw_header.is_empty() {
        return Ok((Header::default(), body));
    }
    let header = serde_yaml_ng::from_str(raw_header)
        .map_err(|e| format!("{shown}: not valid agent frontmatter: {e}"))?;
    Ok((header, body))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn project_overrides_user_and_parses_preset_fields() {
        let temp = tempfile::tempdir().unwrap();
        let proj = temp.path().join("proj-agents");
        let user = temp.path().join("user-agents");
        std::fs::create_dir_all(&proj).unwrap();
        std::fs::create_dir_all(&user).unwrap();

        std::fs::write(
            user.join("reviewer.md"),
            "---\ndescription: Global reviewer\nmodel: fallback-model\ntier: write\n---\nUser prompt\n",
        )
        .unwrap();
        std::fs::write(
            proj.join("reviewer.md"),
            "---\ndescription: Repo reviewer\nmodel: [claude-haiku-5-5, gpt-6-luna]\neffort: high\ntier: read\ntools: [read, grep]\nskills: [code-review]\n---\nFocus on diffs.\n",
        )
        .unwrap();
        std::fs::write(
            user.join("research.md"),
            "---\ndescription: Fast search\nmodel: hy4-flash-free\n---\n",
        )
        .unwrap();

        let found = discover_in(&[(proj, true), (user, false)]);
        assert!(found.problems.is_empty(), "{:?}", found.problems);
        assert_eq!(found.agents.len(), 2);

        let research = &found.agents[0];
        assert_eq!(research.name, "research");
        assert_eq!(research.models, ["hy4-flash-free"]);
        assert_eq!(research.prompt, "");

        let reviewer = &found.agents[1];
        assert_eq!(reviewer.name, "reviewer");
        assert_eq!(reviewer.description, "Repo reviewer");
        assert_eq!(reviewer.models, ["claude-haiku-5-5", "gpt-6-luna"]);
        assert_eq!(reviewer.effort, Some(Effort::High));
        assert_eq!(reviewer.tier, Some(tool::Tier::Read));
        assert_eq!(
            reviewer.tools.as_deref(),
            Some(["read".to_string(), "grep".to_string()].as_slice())
        );
        assert_eq!(reviewer.skills, ["code-review"]);
        assert_eq!(reviewer.prompt, "Focus on diffs.");
    }

    #[test]
    fn malformed_or_conflicting_presets_report_problems() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("agents");
        std::fs::create_dir_all(&dir).unwrap();

        std::fs::write(
            dir.join("a.md"),
            "---\nname: dup\ndescription: First\n---\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("b.md"),
            "---\nname: dup\ndescription: Second\n---\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("empty-model.md"),
            "---\ndescription: Bad\nmodel: []\n---\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("unknown-field.md"),
            "---\ndescription: Bad\nunknown: 1\n---\n",
        )
        .unwrap();

        let found = discover_in(&[(dir, false)]);
        assert_eq!(found.agents.len(), 1);
        assert_eq!(found.agents[0].description, "First");
        assert_eq!(found.problems.len(), 3, "{:?}", found.problems);
    }
}
