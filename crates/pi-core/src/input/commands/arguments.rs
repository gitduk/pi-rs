//! Parameter declarations and the argument currently being edited. Help,
//! candidates and placeholders all read the same declaration.

use super::{
    Candidate, Choice, Command, EditChoice, offer, params, session_facts, slash_tools, tool_args,
    tool_help,
};
use pi_store::session::ResumeChoice;
use std::sync::Arc;

/// Where a parameter's values come from. Text deliberately has no candidates.
#[derive(Clone, Copy, Debug)]
pub enum Values {
    Text,
    Directory,
    Fixed(fn() -> Vec<String>),
    Models,
    Sessions,
    Worktrees,
    /// A team role: an agent preset's name, plain or after `@`.
    Roles,
    StopScope,
    Editable,
    Said,
    Servers,
    Context,
}

#[derive(Clone, Copy, Debug)]
pub struct Parameter {
    pub name: &'static str,
    pub required: bool,
    pub values: Values,
}

impl Parameter {
    fn label(self) -> String {
        match self.values {
            Values::Fixed(names) => names().join("|"),
            Values::Text
            | Values::Directory
            | Values::Models
            | Values::Sessions
            | Values::Worktrees
            | Values::Roles
            | Values::StopScope
            | Values::Editable
            | Values::Said
            | Values::Servers
            | Values::Context => self.name.into(),
        }
    }

    fn usage(self) -> String {
        let name = self.label();
        if self.required {
            format!("<{name}>")
        } else {
            format!("[{name}]")
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Subcommand {
    pub word: &'static str,
    pub help: &'static str,
    pub args: Args,
}

/// Every command declares its parameter behavior, including no parameters.
#[derive(Clone, Copy, Debug)]
pub enum Args {
    None,
    Value(Parameter),
    Pair {
        first: Parameter,
        second: Parameter,
    },
    Subcommands {
        commands: &'static [Subcommand],
        /// A value accepted without a subcommand, as in a worktree name.
        fallback: Option<Parameter>,
    },
}

impl Args {
    pub const fn optional(name: &'static str, values: Values) -> Self {
        Self::Value(Parameter {
            name,
            required: false,
            values,
        })
    }

    pub const fn required(name: &'static str, values: Values) -> Self {
        Self::Value(Parameter {
            name,
            required: true,
            values,
        })
    }

    pub fn is_empty(self) -> bool {
        matches!(self, Self::None)
    }

    /// Required values use angle brackets; optional values use square brackets.
    pub fn usage(self) -> String {
        match self {
            Self::None => String::new(),
            Self::Value(p) => p.usage(),
            Self::Pair { first, second } => format!("{} {}", first.usage(), second.usage()),
            Self::Subcommands { commands, fallback } => {
                let mut choices: Vec<String> = fallback.into_iter().map(Parameter::label).collect();
                choices.extend(commands.iter().map(|c| {
                    format!("{} {}", c.word, c.args.usage())
                        .trim_end()
                        .to_string()
                }));
                format!("[{}]", choices.join("|"))
            }
        }
    }

    fn at(self, line: &str, mut start: usize, cursor: usize) -> Option<(Self, usize)> {
        let rest = &line[start..];
        start += rest.len() - rest.trim_start_matches([' ', '\t']).len();
        if cursor < start {
            return None;
        }
        if let Self::Pair { second, .. } = self
            && let Some((_, rest)) = line[start..].split_once(char::is_whitespace)
        {
            return Self::Value(second).at(line, line.len() - rest.len(), cursor);
        }
        if let Self::Subcommands { commands, .. } = self
            && let Some((word, rest)) = line[start..].split_once(char::is_whitespace)
            && let Some(command) = commands.iter().find(|c| c.word == word)
        {
            return command.args.at(line, line.len() - rest.len(), cursor);
        }
        Some((self, start))
    }
}

/// Dynamic candidates are requested only for the active parameter. In
/// particular, command-name completion does not scan archives or run git.
#[derive(Default)]
pub struct Sources<'a> {
    pub models: &'a [Choice],
    pub said: &'a [Choice],
    pub sessions: Option<&'a dyn Fn() -> &'a [ResumeChoice]>,
    /// All checkouts, with the main checkout first.
    pub worktrees: Option<&'a dyn Fn() -> &'a [Choice]>,
    pub editable: Option<&'a dyn Fn() -> &'a [EditChoice]>,
    pub servers: Option<&'a dyn Fn() -> Vec<Choice>>,
    pub prompt_blocks: &'a [Choice],
    /// Agent presets a role can name.
    pub agents: &'a [Choice],
    pub active_roles: &'a [Choice],
}

enum Target {
    None,
    Words,
    Argument {
        args: Args,
        start: usize,
    },
    Tool {
        tool: Arc<dyn tool::Tool>,
        start: usize,
    },
}

/// One interpretation of the input and caret, shared by candidate lookup,
/// directory lookup and the placeholder. It never changes submitted text.
pub struct Input<'a> {
    line: &'a str,
    cursor: usize,
    commands: &'a [Command],
    tools: Option<&'a tool::Registry>,
    target: Target,
}

impl<'a> Input<'a> {
    pub fn new(
        line: &'a str,
        cursor: usize,
        commands: &'a [Command],
        tools: Option<&'a tool::Registry>,
    ) -> Self {
        let mut input = Self {
            line,
            cursor,
            commands,
            tools,
            target: Target::None,
        };
        if !line.starts_with('/') || cursor == 0 || !line.is_char_boundary(cursor) {
            return input;
        }
        let Some((word, rest)) = line.split_once(char::is_whitespace) else {
            input.target = Target::Words;
            return input;
        };
        let start = line.len() - rest.len();
        if cursor < start {
            return input;
        }
        if let Some(command) = commands.iter().find(|c| c.word == word) {
            if let Some((args, start)) = command.args.at(line, start, cursor) {
                input.target = Target::Argument { args, start };
            }
        } else if let Some(tool) = tools.and_then(|t| t.get(&word[1..])) {
            input.target = Target::Tool { tool, start };
        }
        input
    }

    pub fn hint(&self) -> Option<String> {
        if self.cursor != self.line.len() || self.line.contains('\n') {
            return None;
        }
        let hint = match &self.target {
            Target::Argument { args, start } if self.line[*start..].is_empty() => args.usage(),
            Target::Tool { tool, start } if self.line[*start..].trim().is_empty() => {
                params(&tool.schema())
                    .map(|p| {
                        if p.required {
                            format!("<{}=>", p.name)
                        } else {
                            format!("[{}=]", p.name)
                        }
                    })
                    .collect::<Vec<_>>()
                    .join(" ")
            }
            Target::None | Target::Words | Target::Argument { .. } | Target::Tool { .. } => {
                return None;
            }
        };
        (!hint.is_empty()).then_some(hint)
    }

    /// The complete directory argument, spaces included, up to the caret.
    pub fn directory(&self) -> Option<(usize, usize, &str)> {
        match self.target {
            Target::Argument {
                args:
                    Args::Value(Parameter {
                        values: Values::Directory,
                        ..
                    }),
                start,
            } => Some((start, self.cursor, &self.line[start..self.cursor])),
            _ => None,
        }
    }

    /// Whether this argument selects one of the editable files.
    pub fn edits_file(&self) -> bool {
        matches!(
            self.target,
            Target::Argument {
                args: Args::Value(Parameter {
                    values: Values::Editable,
                    ..
                }),
                ..
            }
        )
    }

    pub fn complete(&self, sources: &Sources<'_>) -> Vec<Candidate> {
        match &self.target {
            Target::None => Vec::new(),
            Target::Words => {
                let prefix = self.line;
                let mut offered: Vec<Candidate> = self
                    .commands
                    .iter()
                    .filter(|c| c.word.starts_with(prefix))
                    .map(|c| Candidate {
                        show: c.word.to_string(),
                        line: c.word.to_string(),
                        help: c.help.to_string(),
                        more: !c.args.is_empty(),
                    })
                    .collect();
                if let Some(tools) = self.tools {
                    offered.extend(
                        slash_tools(self.commands, tools)
                            .filter(|t| t.name().starts_with(&prefix[1..]))
                            .map(|t| Candidate {
                                show: format!("/{}", t.name()),
                                line: format!("/{}", t.name()),
                                help: tool_help(t.as_ref()),
                                more: params(&t.schema()).next().is_some(),
                            }),
                    );
                }
                offered
            }
            Target::Tool { tool, start } => {
                let rest = &self.line[*start..];
                let last = rest
                    .rsplit_once(char::is_whitespace)
                    .map_or(rest, |(_, last)| last);
                tool_args(
                    tool.as_ref(),
                    &self.line[..self.line.len() - last.len()],
                    last,
                )
            }
            Target::Argument { args, start } => {
                let (head, typed) = (&self.line[..*start], &self.line[*start..]);
                match args {
                    Args::None => Vec::new(),
                    Args::Value(p) | Args::Pair { first: p, .. } => {
                        values(p.values, head, typed, sources, self.tools)
                    }
                    Args::Subcommands { commands, fallback } => {
                        // Keep ordinary values first to preserve their default rank;
                        // once a subcommand word is typed in full, hide it.
                        let mut offered = fallback.map_or_else(Vec::new, |p| {
                            values(p.values, head, typed, sources, self.tools)
                        });
                        offered.extend(
                            commands
                                .iter()
                                .filter(|c| c.word.starts_with(typed) && c.word != typed)
                                .map(|c| Candidate {
                                    show: c.word.into(),
                                    line: format!("{head}{}", c.word),
                                    help: c.help.into(),
                                    more: !c.args.is_empty(),
                                }),
                        );
                        offered
                    }
                }
            }
        }
    }
}

fn role_candidates(
    roles: &[Choice],
    head: &str,
    before: &str,
    word: &str,
) -> impl Iterator<Item = Candidate> {
    let (mark, prefix) = word
        .strip_prefix('@')
        .map_or(("", word), |name| ("@", name));
    roles
        .iter()
        .filter(move |role| role.name.starts_with(prefix) && role.name != prefix)
        .map(move |role| Candidate {
            show: format!("{mark}{}", role.name),
            line: format!("{head}{before}{mark}{}", role.name),
            help: role.note.clone(),
            more: false,
        })
}

fn values(
    source: Values,
    head: &str,
    typed: &str,
    sources: &Sources<'_>,
    tools: Option<&tool::Registry>,
) -> Vec<Candidate> {
    match source {
        Values::Text | Values::Directory => Vec::new(),
        Values::StopScope => {
            let mut candidates = Vec::new();
            if "all".starts_with(typed) && typed != "all" {
                candidates.push(Candidate::argument(head, "all", "all", ""));
            }
            let word = if typed.is_empty() { "@" } else { typed };
            if word.starts_with('@') {
                candidates.extend(role_candidates(sources.active_roles, head, "", word));
            }
            candidates
        }
        Values::Fixed(names) => {
            let choices: Vec<_> = names()
                .into_iter()
                .map(|name| Choice {
                    name,
                    note: String::new(),
                })
                .collect();
            offer(&choices, head, typed)
        }
        // Every word is a name of its own, so the one under the caret is sampled
        // and the ones before it are settled.
        Values::Worktrees | Values::Roles => {
            let word = typed
                .rsplit_once(char::is_whitespace)
                .map_or(typed, |(_, word)| word);
            let before = &typed[..typed.len() - word.len()];
            // The whole `@name` is the word, so the `@` rides on the choice;
            // a plain word names a role too, as `/role coder` does.
            if word.starts_with('@') || matches!(source, Values::Roles) {
                return role_candidates(sources.agents, head, before, word).collect();
            }
            if !before.is_empty() {
                return Vec::new();
            }
            offer(sources.worktrees.map_or(&[], |f| f()), head, typed)
        }
        Values::Models | Values::Servers | Values::Context
            if typed.contains(char::is_whitespace) =>
        {
            Vec::new()
        }
        Values::Models => {
            let mut choices: Vec<_> = sources
                .models
                .iter()
                .filter(|c| pi_store::text::matches(&c.name, typed))
                .collect();
            choices.sort_by_key(|c| {
                if c.name == typed {
                    0
                } else if c.name.rsplit_once('/').is_some_and(|(_, id)| id == typed) {
                    1
                } else {
                    2
                }
            });
            choices.into_iter().map(|c| c.candidate(head)).collect()
        }
        Values::Editable => edit_choices(sources.editable.map_or(&[], |f| f()), head, typed),
        Values::Context => {
            let choices: Vec<_> = super::context::items(sources.prompt_blocks, tools)
                .into_iter()
                .map(|item| item.choice)
                .collect();
            offer(&choices, head, typed)
        }

        Values::Servers => offer(&sources.servers.map_or_else(Vec::new, |f| f()), head, typed),
        Values::Said => {
            let named = sources.said.iter().any(|s| s.name == typed);
            sources
                .said
                .iter()
                .rev()
                .filter(|s| {
                    if named {
                        s.name == typed
                    } else {
                        pi_store::text::matches(&s.note, typed)
                            || (s.name == "redo" && pi_store::text::matches(&s.name, typed))
                    }
                })
                .map(|s| Candidate {
                    show: s.note.clone(),
                    line: format!("{head}{}", s.name),
                    help: String::new(),
                    more: false,
                })
                .collect()
        }
        Values::Sessions => {
            let sessions: &[ResumeChoice] = sources.sessions.map_or(&[], |f| f());
            let offered: Vec<_> = sessions
                .iter()
                .filter(|s| {
                    let holds = |text: &str| pi_store::text::matches(text, typed);
                    (s.title.is_some() || !s.prompt.is_empty())
                        && (s.title.as_deref().is_some_and(holds)
                            || holds(&s.prompt)
                            || holds(&s.id))
                })
                .collect();
            let facts = session_facts(&offered);
            offered
                .into_iter()
                .zip(facts)
                .map(|(s, help)| Candidate {
                    show: s.label(),
                    line: format!("{head}{}", s.id),
                    help,
                    more: false,
                })
                .collect()
        }
    }
}

fn edit_choices(files: &[EditChoice], head: &str, typed: &str) -> Vec<Candidate> {
    if files.iter().any(|file| file.name == typed) {
        // Preserve a fully typed path even when another file shares its basename.
        return Vec::new();
    }
    files
        .iter()
        .filter(|file| file.name.starts_with(typed) || file.basename.starts_with(typed))
        .map(|file| {
            let name = &file.name;
            // Keep the exact path when Enter or Session sends it back through the parser.
            let value = if name.trim() != name || name.starts_with('"') {
                std::borrow::Cow::Owned(
                    serde_json::to_string(name).expect("serializing a filename cannot fail"),
                )
            } else {
                std::borrow::Cow::Borrowed(name.as_str())
            };
            Candidate::argument(head, &value, &file.basename, &file.note)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::super::{BUILTIN, command_help};
    use super::*;

    #[test]
    fn declarations_provide_help_hints_and_candidates_under_any_command_name() {
        fn modes() -> Vec<String> {
            vec!["fast".into(), "slow".into()]
        }
        let commands = [
            Command::surface(
                "/speed",
                Args::optional("mode", Values::Fixed(modes)),
                "choose a mode",
            ),
            Command::surface(
                "/choose",
                Args::optional("name", Values::Models),
                "choose a model",
            ),
            Command::surface(
                "/visit",
                Args::optional("dir", Values::Directory),
                "choose a directory",
            ),
            Command::surface(
                "/say",
                Args::optional("text", Values::Text),
                "say something",
            ),
        ];
        let models = [Choice {
            name: "a-model".into(),
            note: String::new(),
        }];
        let sources = Sources {
            models: &models,
            ..Default::default()
        };
        let resolve = |line: &str| Input::new(line, line.len(), &commands, None).complete(&sources);
        let help = command_help(&commands);
        assert_eq!(help.rows[0].cells[0], "/speed [fast|slow]");
        assert_eq!(
            Input::new("/speed ", 7, &commands, None).hint().as_deref(),
            Some("[fast|slow]")
        );
        assert_eq!(resolve("/speed s")[0].line, "/speed slow");
        assert_eq!(resolve("/choose a")[0].line, "/choose a-model");
        assert_eq!(
            Input::new("/choose a", 8, &commands, None).complete(&sources)[0].line,
            "/choose a-model",
            "a whole-line candidate must retain text after the caret"
        );
        assert!(resolve("/say ").is_empty());
        assert_eq!(
            Input::new("/say ", 5, &commands, None).hint().as_deref(),
            Some("[text]")
        );

        let line = "/visit a long directory/中文";
        let input = Input::new(line, line.len(), &commands, None);
        assert_eq!(
            input.directory(),
            Some((7, line.len(), "a long directory/中文"))
        );
        assert_eq!(
            Input::new(line, 13, &commands, None).directory(),
            Some((7, 13, "a long"))
        );
        assert!(input.hint().is_none());
    }

    #[test]
    fn subcommands_select_the_next_parameter_and_only_query_its_source() {
        let calls = std::cell::Cell::new(0);
        let servers = || {
            calls.set(calls.get() + 1);
            vec![Choice {
                name: "alpha".into(),
                note: String::new(),
            }]
        };
        let sources = Sources {
            servers: Some(&servers),
            ..Default::default()
        };
        let resolve = |line: &str| Input::new(line, line.len(), BUILTIN, None).complete(&sources);
        let rows = resolve("/mcp ");
        assert_eq!(
            rows.iter().map(|r| r.line.as_str()).collect::<Vec<_>>(),
            vec![
                "/mcp restart",
                "/mcp resources",
                "/mcp read",
                "/mcp login",
                "/mcp logout",
            ]
        );
        assert!(rows.iter().all(|r| r.more));
        assert_eq!(calls.get(), 0);
        assert!(resolve("/mcp restart").is_empty());
        assert_eq!(resolve("/mcp restart ")[0].line, "/mcp restart alpha");
        assert_eq!(resolve("/mcp restart a")[0].line, "/mcp restart alpha");
        assert_eq!(resolve("/mcp read ")[0].line, "/mcp read alpha");
        assert_eq!(calls.get(), 3);
        assert!(resolve("/mcp restart alpha extra").is_empty());
        assert_eq!(calls.get(), 3, "a third word must not query servers");
        for (line, hint) in [
            (
                "/mcp ",
                "[restart [name]|resources [name]|read <server> <uri>|login <name>|logout <name>]",
            ),
            ("/mcp restart ", "[name]"),
            ("/mcp read ", "<server> <uri>"),
            ("/mcp read alpha ", "<uri>"),
            ("/session worktree ", "[names]"),
        ] {
            assert_eq!(
                Input::new(line, line.len(), BUILTIN, None)
                    .hint()
                    .as_deref(),
                Some(hint)
            );
        }
        for line in ["/mcp invalid ", "/mcp restart alpha", "/mcp restart \n"] {
            assert!(Input::new(line, line.len(), BUILTIN, None).hint().is_none());
        }
    }

    #[test]
    fn session_at_completes_agent_presets_for_roles_and_worktrees() {
        let agents = vec![
            Choice {
                name: "coder".into(),
                note: "Writes code".into(),
            },
            Choice {
                name: "reviewer".into(),
                note: "Reviews diffs".into(),
            },
        ];
        let worktree_choices = vec![Choice {
            name: "fix/bug".into(),
            note: String::new(),
        }];
        let worktrees = || worktree_choices.as_slice();
        let sources = Sources {
            agents: &agents,
            worktrees: Some(&worktrees),
            ..Default::default()
        };
        let resolve = |line: &str| Input::new(line, line.len(), BUILTIN, None).complete(&sources);

        let one: Vec<String> = resolve("/session @").into_iter().map(|c| c.line).collect();
        assert_eq!(one, vec!["/session @coder", "/session @reviewer"]);

        let second: Vec<String> = resolve("/session a @")
            .into_iter()
            .map(|c| c.line)
            .collect();
        assert_eq!(second, vec!["/session a @coder", "/session a @reviewer"]);

        let wt_role: Vec<String> = resolve("/session worktree @r")
            .into_iter()
            .map(|c| c.line)
            .collect();
        assert_eq!(wt_role, vec!["/session worktree @reviewer"]);

        let wt_branch: Vec<String> = resolve("/session worktree f")
            .into_iter()
            .map(|c| c.line)
            .collect();
        assert_eq!(wt_branch, vec!["/session worktree fix/bug"]);

        let plain: Vec<String> = resolve("/role co").into_iter().map(|c| c.line).collect();
        assert_eq!(plain, vec!["/role coder"]);
        let bare: Vec<String> = resolve("/role ").into_iter().map(|c| c.line).collect();
        assert_eq!(bare, vec!["/role coder", "/role reviewer"]);
        // A second name completes on its own word, not on the whole line.
        let third: Vec<String> = resolve("/session coder rev")
            .into_iter()
            .map(|c| c.line)
            .collect();
        assert_eq!(third, vec!["/session coder reviewer"]);
    }
}
