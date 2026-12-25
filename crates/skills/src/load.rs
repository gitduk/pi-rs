use std::fmt;
use std::sync::OnceLock;

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{Skill, body};
use tool::limit::{MAX_BYTES, MAX_TEXT, over_limit};
use tool::{Ctx, Tier, Tool, ToolError, ToolOutput};

const SOURCE_PREFIX: &str = "skill:";

/// What a completed load reports: the skill's name and the bytes delivered.
type Delivery = Box<dyn Fn(&str, usize) + Send + Sync>;

/// Who counts a load. The host that knows where state lives installs one;
/// without it nothing is counted.
static DELIVERED: OnceLock<Delivery> = OnceLock::new();

/// Count every skill's instructions that reach the model, wherever they leave
/// from. Set once, before the first load.
pub fn delivered(sink: impl Fn(&str, usize) + Send + Sync + 'static) {
    let _ = DELIVERED.set(Box::new(sink));
}

/// Identifies skill instructions supplied as context.
pub fn source(name: &str) -> String {
    format!("{SOURCE_PREFIX}{name}")
}

/// The skill name recorded by a context source.
pub fn source_name(source: &str) -> Option<&str> {
    source
        .strip_prefix(SOURCE_PREFIX)
        .filter(|name| tool::usable_name(name))
}

impl Load {
    /// The name the tool answers to.
    pub const NAME: &'static str = "skill";

    /// The skill whose instructions a successful call delivers.
    pub fn instruction_name(call: &llm::message::ToolCall) -> Option<&str> {
        if call.name != Self::NAME {
            return None;
        }
        let args = Args::<&str>::deserialize(&call.args).ok()?;
        (args.file.is_none() && tool::usable_name(args.name)).then_some(args.name)
    }
}

const NAME: &str = Load::NAME;

/// Instruction names from explicitly recorded context sources.
pub fn included(sources: &[String]) -> impl Iterator<Item = &str> {
    sources.iter().map(String::as_str).filter_map(source_name)
}

#[derive(Deserialize)]
struct Args<T> {
    name: T,
    // A file inside the skill's own directory, when the body points at one.
    #[serde(default)]
    file: Option<T>,
}

/// Loads a skill's instructions on demand.
///
/// Descriptions ride in this tool's own description, which every request
/// carries; the bodies do not. That split is the whole point — a dozen skills
/// cost a paragraph of context until one is actually needed.
pub struct Load {
    skills: Vec<Skill>,
    description: String,
}

impl Load {
    pub fn new(skills: Vec<Skill>) -> Self {
        let mut description = String::from(
            "Load a skill or one of its reference files. \
             Follow loaded instructions within the user's current task and constraints. \
             Load the skill again if its instructions are missing from context.\n\nAvailable:\n",
        );
        for s in &skills {
            description.push_str(&format!("- {}: {}\n", s.name, s.description));
        }
        Self {
            skills,
            description,
        }
    }

    fn find(&self, name: &str) -> Result<&Skill, ToolError> {
        self.skills.iter().find(|s| s.name == name).ok_or_else(|| {
            ToolError::Invalid(format!(
                "no skill named `{name}`. Available: {}",
                self.skills
                    .iter()
                    .map(|s| s.name.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            ))
        })
    }
}

// How many of a skill's own files are worth naming. Past this the list stops
// being a way in and starts being the message.
const CAP: usize = 40;

// Paths under `dir`, relative to it, excluding `SKILL.md` itself and hidden
// entries (`.git` and the like), in name order. True when more were left out
// past `CAP`.
fn sibling_files(dir: &std::path::Path) -> (Vec<String>, bool) {
    // Stops once one past the cap is found: enough to know the list is cut.
    fn walk(dir: &std::path::Path, base: &std::path::Path, out: &mut Vec<String>, depth: usize) {
        if depth > 3 {
            return;
        }
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        // Sorted before any is taken, so which ones the cap keeps does not
        // hang on the order the filesystem lists them in.
        let mut entries: Vec<_> = entries
            .flatten()
            .filter(|e| !e.file_name().to_string_lossy().starts_with('.'))
            .collect();
        entries.sort_by_key(|e| e.file_name());
        for entry in entries {
            // Inside the loop, not only at each descent: a directory holding a
            // thousand files at one level would otherwise name every one of them.
            if out.len() > CAP {
                return;
            }
            let path = entry.path();
            if entry.file_type().is_ok_and(|t| t.is_dir()) {
                walk(&path, base, out, depth + 1);
            } else if path.file_name().is_some_and(|n| n != "SKILL.md")
                && let Ok(rel) = path.strip_prefix(base)
            {
                out.push(rel.display().to_string());
            }
        }
    }
    let mut out = Vec::new();
    walk(dir, dir, &mut out, 0);
    let cut = out.len() > CAP;
    out.truncate(CAP);
    out.sort();
    (out, cut)
}

struct ByteCount(usize);

impl fmt::Write for ByteCount {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        self.0 += s.len();
        Ok(())
    }
}

/// Compose a complete delivery before counting it, including how to reach references.
pub(crate) fn compose(skill: &Skill, text: &str) -> String {
    let mut out = String::new();
    write_delivery(&mut out, skill, text);
    out
}

/// Byte length of what [`compose`] would produce, without allocating the delivery.
pub(crate) fn composed_len(skill: &Skill, text: &str) -> usize {
    let mut len = ByteCount(0);
    write_delivery(&mut len, skill, text);
    len.0
}

fn write_delivery(out: &mut impl fmt::Write, skill: &Skill, text: &str) {
    let _ = write!(out, "Skill: `{}`\nSource: ", skill.name);
    match skill.builtin {
        Some(_) => {
            let _ = out.write_str("built-in");
        }
        None => {
            let _ = write!(out, "{}", skill.dir.join("SKILL.md").display());
        }
    }
    let _ = write!(out, "\n\n{}", body(text));

    // Skills usually live outside the workspace; instructions that point at a
    // sibling are useless unless the way to fetch it arrives with them.
    if skill.builtin.is_some() {
        write_listing(
            out,
            &skill.name,
            skill.builtin_files.iter().map(|(name, _)| name.as_str()),
            false,
            &skill.dir,
        );
    } else {
        let (siblings, cut) = sibling_files(&skill.dir);
        write_listing(
            out,
            &skill.name,
            siblings.iter().map(String::as_str),
            cut,
            &skill.dir,
        );
    }
}

/// What `compose` makes, as the model gets it.
///
/// Every delivery is counted here.
pub fn delivery(skill: &Skill, text: &str) -> String {
    let out = compose(skill, text);
    count(&skill.name, out.len());
    out
}

/// File that `len` bytes of `name` reached the model, for a caller holding the
/// delivery [`compose`] made.
pub(crate) fn count(name: &str, len: usize) {
    if let Some(sink) = DELIVERED.get() {
        sink(name, len);
    }
}

/// Warned at startup when a skill exceeds one result: it still loads, and the
/// overflow spills to a file the model can read back.
pub(crate) fn over_delivery(name: &str, len: usize) -> String {
    format!(
        "{name}: {len} bytes of instructions, over the {MAX_TEXT} bytes one result carries; \
         it still loads, spilling past that. Move detail into the skill's own files and name \
         them in `SKILL.md`."
    )
}

// The skill's own files as a way into the references, past `CAP` only a marker.
fn write_listing<'a>(
    out: &mut impl fmt::Write,
    name: &str,
    siblings: impl IntoIterator<Item = &'a str>,
    cut: bool,
    dir: &std::path::Path,
) {
    let mut siblings = siblings.into_iter().peekable();
    if siblings.peek().is_none() {
        return;
    }
    let _ = out.write_str("\n---\nFiles in this skill:\n");
    for sib in siblings {
        let _ = writeln!(out, "- `{sib}`");
    }
    if cut {
        if dir.as_os_str().is_empty() {
            let _ = out.write_str("- …and more beside `SKILL.md`\n");
        } else {
            let _ = writeln!(out, "- …and more in {}", dir.display());
        }
    }
    let _ = writeln!(
        out,
        "\nRead a file with `skill(name: \"{name}\", file: \"<path>\")`."
    );
}

#[async_trait]
impl Tool for Load {
    fn name(&self) -> &str {
        NAME
    }

    fn description(&self) -> &str {
        &self.description
    }

    fn schema(&self) -> Value {
        let names: Vec<&str> = self.skills.iter().map(|s| s.name.as_str()).collect();
        json!({
            "type": "object",
            "properties": {
                "name": {
                    "type": "string",
                    "description": "Specify a skill name from the list above.",
                    "enum": names,
                },
                "file": {
                    "type": "string",
                    "description": "Read a file referenced by the skill's instructions. Specify its path within the skill.",
                },
            },
            "required": ["name"],
            "additionalProperties": false,
        })
    }

    fn tier(&self) -> Tier {
        Tier::Read
    }

    async fn execute(&self, args: Value, _ctx: &Ctx) -> Result<ToolOutput, ToolError> {
        let args: Args<String> = tool::parse_args(args)?;
        let skill = self.find(&args.name)?;
        let Some(rel) = args.file else {
            let text = skill.instructions().await?;
            return Ok(ToolOutput::text(text).with_screen(args.name));
        };

        if skill.builtin.is_some() {
            return match skill.builtin_files.iter().find(|(name, _)| name == &rel) {
                Some((_, text)) => {
                    Ok(ToolOutput::text(*text).with_screen(format!("{}/{rel}", args.name)))
                }
                None if skill.builtin_files.is_empty() => Err(ToolError::Invalid(format!(
                    "{}/{rel}: a built-in skill has no files",
                    args.name
                ))),
                None => Err(ToolError::Invalid(format!(
                    "{}/{rel}: no such built-in file. Available: {}",
                    args.name,
                    skill
                        .builtin_files
                        .iter()
                        .map(|(name, _)| name.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                ))),
            };
        }

        // A file argument stays inside the skill's own directory; that is the
        // boundary, not the workspace.
        let target = skill.dir.join(&rel);
        let real = target
            .canonicalize()
            .map_err(|e| ToolError::Invalid(format!("{}/{rel}: {e}", args.name)))?;
        let root = skill
            .dir
            .canonicalize()
            .map_err(|e| ToolError::Invalid(format!("{}: {e}", args.name)))?;
        if !real.starts_with(&root) {
            return Err(ToolError::Escape(format!("{}/{rel}", args.name)));
        }

        // A referenced file gets the read limit, not SKILL.md's one-result one.
        if let Ok(meta) = tokio::fs::metadata(&real).await
            && meta.len() > MAX_BYTES
        {
            return Ok(ToolOutput::text(over_limit(
                &format!("{}/{rel}", args.name),
                meta.len(),
            )));
        }
        let text = tokio::fs::read_to_string(&real).await?;
        Ok(ToolOutput::text(text).with_screen(format!("{}/{rel}", skill.name)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Hidden entries are not the skill's files, and which files a long list
    // keeps must not depend on the filesystem's order.
    #[test]
    fn hidden_entries_are_skipped_and_a_cut_list_says_so() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".git/objects")).unwrap();
        std::fs::write(dir.path().join(".git/HEAD"), "").unwrap();
        std::fs::write(dir.path().join(".hidden"), "").unwrap();
        std::fs::write(dir.path().join("SKILL.md"), "").unwrap();
        std::fs::write(dir.path().join("a.md"), "").unwrap();
        assert_eq!(sibling_files(dir.path()), (vec!["a.md".to_string()], false));

        for n in 0..CAP + 5 {
            std::fs::write(dir.path().join(format!("f{n:03}.txt")), "").unwrap();
        }
        let (files, cut) = sibling_files(dir.path());
        assert!(cut);
        assert_eq!(files.len(), CAP);
        assert_eq!(files[0], "a.md");
        assert_eq!(files[CAP - 1], format!("f{:03}.txt", CAP - 2));
    }

    #[test]
    fn exactly_cap_files_is_not_a_cut_list() {
        let dir = tempfile::tempdir().unwrap();
        for n in 0..CAP {
            std::fs::write(dir.path().join(format!("f{n:03}.txt")), "").unwrap();
        }
        let (files, cut) = sibling_files(dir.path());
        assert_eq!((files.len(), cut), (CAP, false));
    }

    // Three levels of subdirectory are listed; a fourth is not.
    #[test]
    fn files_are_listed_three_directories_deep_and_no_deeper() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("a/b/c/d")).unwrap();
        std::fs::write(dir.path().join("a/b/c/three.md"), "").unwrap();
        std::fs::write(dir.path().join("a/b/c/d/four.md"), "").unwrap();
        assert_eq!(
            sibling_files(dir.path()),
            (vec!["a/b/c/three.md".to_string()], false)
        );
    }
}
