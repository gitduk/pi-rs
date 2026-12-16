//! What the run stands on, as the system prompt says it: every block pi
//! appends after the assistant's own prompt, in one order, from one place.
//!
//! The assistant's prompt may be replaced or emptied, so everything the run
//! needs to know about pi is said here. Blocks refer to each other ("below"),
//! which is why their order lives in one function: `Standing::blocks`.

use std::hash::{Hash, Hasher};
use std::path::PathBuf;

/// The default main-agent system prompt.
pub const DEFAULT_SYSTEM: &str = include_str!("../../prompts/system.md");

/// The default main-agent prompt. A replacement file replaces it whole.
pub fn default_system() -> String {
    DEFAULT_SYSTEM.trim().to_string()
}

/// Build a complete built-in prompt.
pub type DefaultPrompt = fn() -> String;

/// The built-in prompts a file of the same name under pi's `prompts/`
/// replaces whole, each with a description and its built-in text.
pub const REPLACEABLE: [(&str, &str, DefaultPrompt); 2] = [
    ("summarize", "Context compaction", || {
        agent::compaction::SUMMARIZE.to_string()
    }),
    (
        "subagent",
        "Subagent instructions",
        subagent::default_prompt,
    ),
];

/// A rendered system block, without another copy of its text.
#[derive(Debug, Clone)]
pub struct Block {
    pub name: &'static str,
    pub source: String,
    pub bytes: usize,
    /// A diagnostic fingerprint, not an integrity check.
    pub version: u64,
}

impl Block {
    pub fn new(name: &'static str, source: impl Into<String>, text: &str) -> Self {
        let mut hash = std::hash::DefaultHasher::new();
        text.hash(&mut hash);
        Self {
            name,
            source: source.into(),
            bytes: text.len(),
            version: hash.finish(),
        }
    }
}

/// The facts a run's blocks are drawn from. Empty fields leave their block out.
#[derive(Debug, Clone)]
pub struct Standing {
    /// Instructions files by path, most general first.
    pub instructions: Vec<(PathBuf, String)>,
    /// Memory text, with paths that are gone marked.
    pub memory: String,
    /// The day the run started, `YYYY-MM-DD`.
    pub day: String,
    pub tier: tool::Tier,
}

impl Standing {
    /// The blocks, each opened by a blank line, steadiest first: a provider
    /// caches the prompt by prefix, so what changes daily goes last.
    pub fn render(&self) -> String {
        self.blocks().into_iter().map(|(_, text)| text).collect()
    }

    /// The same blocks separately, for composition and inspection.
    pub fn blocks(&self) -> Vec<(Block, String)> {
        let mut blocks = Vec::new();
        for (name, source, render) in [
            (
                "instructions",
                self.instructions
                    .iter()
                    .map(|(p, _)| p.display().to_string())
                    .collect::<Vec<_>>()
                    .join(", "),
                Self::instructions as fn(&Self, &mut String),
            ),
            ("memory", "memory".to_string(), Self::memory),
            ("env", "runtime".to_string(), Self::env),
        ] {
            let mut text = String::new();
            render(self, &mut text);
            if !text.is_empty() {
                blocks.push((Block::new(name, source, &text), text));
            }
        }
        blocks
    }

    // Tagged rather than headed: the content is arbitrary markdown with
    // headings of its own, so a `#` delimiter would not delimit anything.
    fn instructions(&self, out: &mut String) {
        if self.instructions.is_empty() {
            return;
        }
        out.push_str(
            "\n\nFollow the standing instructions below. \
If they conflict, the instruction file nearest the workspace takes precedence. \
The user's current request takes precedence over standing instructions.",
        );
        for (path, body) in &self.instructions {
            out.push_str(&format!(
                "\n\n<instructions path=\"{}\">\n{}\n</instructions>",
                escaped(path.display()),
                body.trim_end()
            ));
        }
    }

    // After the instructions: what was learned is read in light of what the
    // user wrote down.
    fn memory(&self, out: &mut String) {
        if self.memory.is_empty() {
            return;
        }
        out.push_str(&format!(
            "\n\n<memory_context>\nNotes from earlier sessions may be outdated. \
Current user instructions take precedence.\n{}\n</memory_context>",
            self.memory.trim_end()
        ));
    }

    // The bash tool's shell, not `$SHELL`: it runs that whatever the login
    // shell is. Only the day, so runs an hour apart share a cache entry.
    fn env(&self, out: &mut String) {
        let tier = format!("{:?}", self.tier).to_lowercase();
        out.push_str(&format!(
            "\n\n<env date=\"{}\" platform=\"{}\" shell=\"{}\" pi=\"{}\" tier=\"{tier}\"/>",
            self.day,
            std::env::consts::OS,
            pi_tools::bash::SHELL,
            env!("CARGO_PKG_VERSION"),
        ));
    }
}

// An XML reader ends a node where a quote or a `<` says it does, so a path
// riding inside one loses those to the references first.
fn escaped(path: impl std::fmt::Display) -> String {
    path.to_string()
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}
