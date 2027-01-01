//! One line of text, turned into a call on the core, and what such a call
//! asks the surface to do.

pub mod commands;
pub mod complete;
pub mod mentions;

use std::collections::HashSet;

use skills::Skill;

use crate::input::commands::{Command, Source};
use pi_store::listing::Listing;

#[derive(Debug, PartialEq, Eq)]
pub enum Intent {
    // What `read` makes of a submitted line.
    // Prose for the model.
    Prompt(String),
    // What `!` named.
    Bash(String),
    // What `!!` named: run beside the turn rather than waited for.
    Background(String),
    // A word from the table.
    Builtin(Builtin),
    // A word the surface put in the table, for the surface to answer.
    Surface { word: String, args: String },
    // A live tool named directly, with its arguments still as typed.
    Tool { name: String, args: String },
    // Not a built-in word: the table's skill rows land here too, because what a
    // skill *is* — a line to expand — is `step_for`'s to say, not the door's.
    Other { word: String, args: String },
}

/// The built-in operations `read` answers by name, grouped apart from prose,
/// shell commands, live tools and words it does not know.
#[derive(Debug, PartialEq, Eq)]
pub enum Builtin {
    Help,
    Status,
    Context(String),
    // The word this session goes by, or empty to drop it.
    Title(String),
    // The part this pi plays on a machine full of them, or empty to drop it.
    Role(String),
    // The session to switch to, or empty to list what there is.
    Resume(String),
    // The id of something said to go back to.
    Rewind(String),
    // Everything after the word focuses the summary.
    Compact(String),
    ListModels,
    // The name to move to.
    Model(String),
    RefreshModels,
    // The thinking effort to run at, or empty to say the one in force.
    Effort(String),
    // What has been masked on its way to the model.
    Mask,
    // Open a session (optionally named or in its own worktree), or close/stop one.
    Session(String),
    CloseSession,
    // List live team members across tabs and same-repo processes.
    Peers,
    // Send a direct instruction to a teammate (@role, id, or all in this repo).
    Tell(String),
    // The directory this conversation carries on in, or empty to say the one now.
    Mv(String),
    // An editable file by its listed name, or empty to list them.
    Edit(String),
    // Bare, the MCP servers and their tools; `restart [name]` reconnects.
    Mcp(String),
    // Trust this project's current reaching settings, `.pi/.env`, and `.pi/tools/`.
    Trust(String),
    // Remove saved trust for this project.
    Untrust(String),
    // `/new` and whatever else the surface asks it by are one variant: a fresh
    // session on a fresh team, old one kept on disk, screen rebuilt empty.
    New,
    // Leave now — `/exit`, `/quit`, or the surface's own way of asking — one
    // intent, so none can answer differently.
    Quit,
}

impl Builtin {
    /// Check before dispatch, including commands that finish synchronously.
    pub fn requires_local_input(&self) -> bool {
        match self {
            Self::Trust(_) | Self::Untrust(_) | Self::Rewind(_) => true,
            Self::Mcp(arg) => !matches!(arg.split_whitespace().next(), None | Some("resources")),
            _ => false,
        }
    }
}

/// What a line may do while a turn is in flight.
///
/// Read off the parsed command rather than off the `Step` it produces:
/// `command` has already had its effect by the time it hands one back, so a
/// `Step` can say what happened but never whether it should have.
#[derive(Debug)]
pub enum Fate {
    // Touches nothing the run is standing on.
    Now,
    // Goes to the model, or needs the surface free, so it waits.
    Queued,
    // Would move what the run stands on. Says this rather than doing it.
    Refused(&'static str),
}

impl Intent {
    /// Exhaustive on purpose, with no catch-all arm: an intent added without an
    /// answer here should fail to compile rather than default to one.
    ///
    /// What it cannot check is an arm's body: `Model` is `Now` because it
    /// writes through `Arc::make_mut`, not because a rule says so.
    pub fn fate(&self) -> Fate {
        match self {
            // Answered from the config or the session's own tally — none of which
            // the run is holding.
            Intent::Builtin(
                Builtin::Help
                | Builtin::Status
                | Builtin::Context(_)
                | Builtin::Title(_)
                | Builtin::Role(_)
                | Builtin::ListModels
                | Builtin::Model(_)
                | Builtin::RefreshModels
                | Builtin::Effort(_)
                | Builtin::Mask
                | Builtin::Peers
                | Builtin::Tell(_),
            ) => Fate::Now,
            // A restart drops only the servers' connections, never the run's.
            Intent::Builtin(Builtin::Mcp(_)) => Fate::Now,
            // Bare, these only list what there is.
            Intent::Builtin(Builtin::Resume(name) | Builtin::Mv(name))
                if name.trim().is_empty() =>
            {
                Fate::Now
            }
            Intent::Builtin(Builtin::Trust(arg)) if arg.trim().is_empty() => {
                Fate::Refused("/trust changes project trust — stop the run first")
            }
            Intent::Builtin(Builtin::Untrust(arg)) if arg.trim().is_empty() => {
                Fate::Refused("/untrust changes project trust — stop the run first")
            }
            Intent::Builtin(Builtin::Trust(_) | Builtin::Untrust(_)) => Fate::Now,
            Intent::Builtin(Builtin::Resume(_)) => Fate::Refused(
                "/resume would replace the transcript this run is writing — stop the run first",
            ),
            Intent::Builtin(Builtin::Rewind(_)) => Fate::Refused(
                "/rewind needs the transcript this run is writing — stop the run first",
            ),
            Intent::Builtin(Builtin::CloseSession) => Fate::Refused(
                "/session close cannot close a session while a run is active — stop the run first",
            ),
            Intent::Builtin(Builtin::Session(_)) => Fate::Now,
            Intent::Builtin(Builtin::Mv(_)) => {
                Fate::Refused("/mv would move the tree this run is working in — stop the run first")
            }
            Intent::Builtin(Builtin::New) => Fate::Refused(
                "/new would replace the transcript this run is writing — stop the run first",
            ),
            Intent::Builtin(Builtin::Compact(_)) => Fate::Refused(
                "/compact rewrites the transcript this run is writing — stop the run first",
            ),
            // The editor takes the terminal while the run carries on, and the
            // reload re-arms through `Arc::make_mut`, as a file watched does.
            Intent::Builtin(Builtin::Edit(_)) => Fate::Now,
            Intent::Other { .. } | Intent::Prompt(_) => Fate::Queued,
            // The surface answers it from what it holds, not from the run.
            Intent::Surface { .. } => Fate::Now,
            // Beside the run: it touches neither the transcript nor the turn.
            Intent::Tool { .. } => Fate::Now,
            // A `!` files its result in the transcript, which the run has.
            Intent::Bash(_) => Fate::Queued,
            // A `!!` returns as soon as the command starts, with nothing to
            // file until it ends, by which time the run has let go.
            Intent::Background(_) => Fate::Now,
            // Both reach for the transcript, and the run is holding it.
            // Leaving is never refused: a hung run must not trap the user.
            Intent::Builtin(Builtin::Quit) => Fate::Now,
        }
    }

    /// Whether carrying this out opens a model turn: only a turn reads a note
    /// filed before it.
    pub fn starts_turn(&self, commands: &[Command]) -> bool {
        match self {
            Intent::Prompt(_) => true,
            Intent::Other { word, .. } => starts_turn(commands, word),
            Intent::Bash(_)
            | Intent::Builtin(_)
            | Intent::Surface { .. }
            | Intent::Tool { .. }
            | Intent::Background(_) => false,
        }
    }
}

// Report a refusal and retain its cause when diagnostics are enabled.
pub(crate) fn refused(what: &str, e: anyhow::Error) -> String {
    let detail = format!("{e:#}");
    tracing::warn!(target: "pi::session", command = what, error = %detail, "refused");
    detail
}

// Body goes in whole, not fetched later: `/commit` says the user already
// chose it. A session holding it gets back the line, not a second copy.
fn expanded(skill: &Skill, args: &str, again: bool) -> Result<agent::session::Prompt, String> {
    let mut out = if again {
        format!(
            "Run the `{}` skill again. Its instructions are already in the context above.",
            skill.name
        )
    } else {
        let text = skill.text().map_err(|e| {
            let why = refused(&skill.name, anyhow::anyhow!("{}: {e}", skill.dir.display()));
            format!("cannot run {} — {why}", skill.name)
        })?;
        let delivered = skills::delivery(skill, &text);
        format!(
            "Run the `{}` skill. Its instructions follow.\n\n{delivered}",
            skill.name
        )
    };
    if !args.is_empty() {
        // Below the instructions, so the skill is read as the standing order
        // and this as what it is being applied to.
        out.push_str(&format!("\n---\n{args}\n"));
    }
    tracing::info!(
        target: "pi::session",
        skill = %skill.name,
        bytes = out.len(),
        args = !args.is_empty(),
        again,
        "skill invoked"
    );
    Ok(agent::session::Prompt {
        // Only a run that sent the body names its source.
        context: (!again)
            .then(|| skills::source(&skill.name))
            .into_iter()
            .collect(),
        text: out,
        ..Default::default()
    })
}

// The skill a word names, if it names one. A built-in never reaches here —
// `read` has already turned those into their own variants.
pub(crate) fn skill_for<'a>(commands: &'a [Command], word: &str) -> Option<&'a Skill> {
    match &commands.iter().find(|c| c.word.as_ref() == word)?.source {
        Source::Skill(skill) => Some(skill),
        Source::Builtin | Source::Prompt(_) => None,
    }
}

/// Whether `word` names a command that becomes a turn: a skill or a prompt.
pub(crate) fn starts_turn(commands: &[Command], word: &str) -> bool {
    commands
        .iter()
        .find(|c| c.word.as_ref() == word)
        .is_some_and(|c| !matches!(c.source, Source::Builtin))
}

/// Whether `line` comes back with Up: what the user said, and a skill — a
/// skill command is a prompt wearing a slash. Built-ins are operations
/// rather than words to re-say, and a word pi does not know is nothing.
pub fn recallable(line: &str, commands: &[Command]) -> bool {
    command_word(line).is_none_or(|word| starts_turn(commands, word))
}

// Only a slash in the first column names a command: a leading space is how
// prose that opens with a path, like `/api/v1/users`, reaches the model.
fn command_word(line: &str) -> Option<&str> {
    line.split(char::is_whitespace)
        .next()
        .filter(|word| word.starts_with('/'))
}

// A word `read` did not know: a skill to run, or a typo to name. `delivered`
// names the skills the session already holds; `None` when it has none to ask.
pub(crate) fn step_for(
    commands: &[Command],
    word: &str,
    args: &str,
    delivered: Option<&HashSet<&str>>,
) -> Step {
    let typed = || format!("{word} {args}").trim_end().to_string();
    let skill = match commands
        .iter()
        .find(|c| c.word.as_ref() == word)
        .map(|c| &c.source)
    {
        Some(Source::Skill(skill)) => skill,
        Some(Source::Prompt(prompt)) => {
            return Step::McpPrompt {
                prompt: prompt.clone(),
                args: args.to_string(),
                typed: typed(),
            };
        }
        _ => {
            return Step::Notice(format!(
                "unknown command {word} — a leading space sends the line as text"
            ));
        }
    };
    let again = delivered.is_some_and(|names| names.contains(skill.name.as_str()));
    match expanded(skill, args, again) {
        Ok(send) => Step::Prompt {
            typed: Some(typed()),
            send,
        },
        Err(why) => Step::Notice(notice(why.lines())),
    }
}

/// What a one-shot prompt turns into when it names a skill.
///
/// `pi "/commit ..."` means what it means at the terminal; everything else
/// starting with a slash is left alone — deliberately narrower.
///
/// An unknown word reads as prose, not a refused typo: refusing trades a
/// recoverable "what did you mean" for an unrecoverable one.
pub fn expand(commands: &[Command], line: &str) -> Option<Result<agent::session::Prompt, String>> {
    let Intent::Other { word, args } = read(line, commands, None) else {
        return None;
    };
    Some(expanded(skill_for(commands, &word)?, &args, false))
}

/// Whether `line` reaches the model as written, naming no command to run.
pub fn plain(line: &str) -> bool {
    command_word(line).is_none() && bang(line).is_none()
}

/// How many bangs `line` opens with: one for a shell command, two for one run
/// beside the turn. Counted here, so where the command starts is answered once
/// for the line that is read, the line that is drawn, and the one being typed.
pub fn bangs(line: &str) -> usize {
    match line.strip_prefix('!') {
        Some(rest) => 1 + usize::from(rest.starts_with('!')),
        None => 0,
    }
}

/// The shell command `line` names, and whether a second bang asked for it to
/// run beside the turn. Both bangs are read here, so `!!` naming nothing
/// cannot fall through to `!`'s reading and run a bare bang as a command.
fn bang(line: &str) -> Option<(&str, bool)> {
    let bangs = bangs(line);
    if bangs == 0 {
        return None;
    }
    let command = line[bangs..].trim();
    (!command.is_empty()).then_some((command, bangs == 2))
}

/// What a submitted line is asking for. Total on purpose: every line means
/// something, and a line naming no command is prose for the model.
///
/// `!` is read before the slash words, because a shell command is not one.
pub fn read(line: &str, commands: &[Command], tools: Option<&tool::Registry>) -> Intent {
    if let Some((command, beside)) = bang(line) {
        return match beside {
            true => Intent::Background(command.to_string()),
            false => Intent::Bash(command.to_string()),
        };
    }
    let Some(word) = command_word(line) else {
        return Intent::Prompt(line.to_string());
    };
    let args = rest(line);
    // Registered commands keep their words; only unclaimed words are looked
    // up in the live tools. A skill's row hands the line on to `step_for`.
    match commands.iter().find(|c| c.word == word) {
        Some(found) => (found.intent)(word, args),
        None if tools.is_some_and(|tools| tools.get(&word[1..]).is_some()) => Intent::Tool {
            name: word[1..].to_string(),
            args,
        },
        None => Intent::Other {
            word: word.to_string(),
            args,
        },
    }
}

// Whatever followed the command word.
fn rest(line: &str) -> String {
    line.trim_start()
        .split_once(char::is_whitespace)
        .map_or(String::new(), |(_, r)| r.trim().to_string())
}

/// What a rewind did. Which one it is says whether the entry was unsent,
/// kept, or restored from a redo snapshot.
#[derive(Debug)]
pub enum Rewound {
    // The id named nothing the transcript still holds.
    Nothing,
    // The entry stayed, and what followed it went.
    Kept,
    // The entry went too, and its text belongs back in the editor.
    Unsent(String),
    // The last rewind was undone and its entries returned.
    Redone,
}

#[derive(Debug)]
pub enum Step {
    // A word of the surface's own, with what followed it.
    Surface {
        word: String,
        args: String,
    },
    // Said in passing, not an answer asked for: a refusal, a warning, what
    // a change did that nothing else shows. Empty says nothing.
    Notice(String),
    // A `!` command to run. The surface runs and records it, because only it
    // can await; `run_bash` does the work and `record_bash` files it.
    Bash(String),
    // What to send, and the typed line when a skill expanded into it —
    // `rewind_nodes()` reads the latter so a pick list doesn't offer raw SKILL.md.
    Prompt {
        send: agent::session::Prompt,
        typed: Option<String>,
    },
    // Needs the network, so the surface runs it and reports.
    Compact(Option<String>),
    // A tool to run off the loop by name, as the user asked.
    Tool {
        name: String,
        args: serde_json::Value,
    },
    // An MCP prompt to ask its server for, then send as a turn showing
    // `typed`. Asked off the loop: a slow server must not hold the screen.
    McpPrompt {
        prompt: mcp::Prompt,
        args: String,
        typed: String,
    },
    // An async MCP operation (`/mcp read`, `/mcp login`) run off the UI loop.
    Mcp(crate::core::mcp::McpAction),
    // A file to open in `$EDITOR`, everything it feeds rebuilt after: the
    // editor takes the terminal, which only the surface can give away.
    Edit(crate::core::resolve::Editable),
    // Dealt with here; this is what there is to show for it. Returned rather
    // than laid out: the surface decides how wide the columns are.
    Handled(Listing),
    // The session was replaced — a `/new` or a `/resume` — so the surface
    // has to rebuild its view from the new one; with a notice.
    Swap(String),
    // The session in front now works in another directory, the transcript kept:
    // whatever the surface keys on its root follows; with a notice.
    Moved(String),
    // The transcript went back or redid: the surface rebuilds its view from it.
    // Carries checkpoint/file notices and any archive error.
    Rewound(Rewound, Vec<String>),
    // Dispatch a human `/tell` off the UI loop.
    Tell(crate::core::tell::TellPlan),
    // Route a `@mention` or `/tell` across local team sessions and/or external peers.
    Route(crate::core::team::RoutePlan),
    Quit,
}

/// Lines of a notice folded into one.
pub fn notice(lines: impl IntoIterator<Item = impl AsRef<str>>) -> String {
    (lines.into_iter())
        .map(|l| l.as_ref().trim().to_string())
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join(pi_store::icons::PART_SEP)
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    fn review_commands() -> Vec<crate::input::commands::Command> {
        let skill = skills::Skill::builtin(
            "---\nname: review\ndescription: Review code.\n---\nRead the changed code.\n",
        )
        .unwrap();
        let mut notes = Vec::new();
        crate::input::commands::commands(&[skill], &[], &mut notes)
    }

    #[test]
    fn both_skill_command_entries_keep_provenance_and_task_arguments() {
        let commands = review_commands();
        let super::Step::Prompt { send, typed } = super::step_for(
            &commands,
            "/review",
            "Review src/api.rs without edits.",
            None,
        ) else {
            panic!("a skill command must become a task");
        };
        let once = super::expand(&commands, "/review Review src/api.rs without edits.")
            .unwrap()
            .unwrap();
        assert_eq!(send, once);
        assert_eq!(
            typed.as_deref(),
            Some("/review Review src/api.rs without edits.")
        );
        assert!(send.text.contains("Skill: `review`\nSource: built-in"));
        assert!(send.text.contains("Read the changed code."));
        assert!(send.text.ends_with("Review src/api.rs without edits.\n"));
        assert!(!send.text.contains("description:"));
        assert_eq!(send.context, [skills::source("review")]);
    }

    #[test]
    fn a_skill_whose_instructions_reached_the_model_is_named_not_sent_again() {
        let commands = review_commands();
        let delivered: HashSet<&str> = ["review"].into_iter().collect();
        let super::Step::Prompt { send, .. } = super::step_for(
            &commands,
            "/review",
            "Review src/api.rs without edits.",
            Some(&delivered),
        ) else {
            panic!("a skill command must become a task");
        };
        assert!(!send.text.contains("Read the changed code."));
        assert!(send.text.ends_with("Review src/api.rs without edits.\n"));
        assert!(send.context.is_empty());
    }
}
