//! Parsing `@role` addressing in user messages at the input boundary.

use std::collections::HashSet;

/// Who a message is addressed to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Audience {
    /// The primary team conversation.
    Default,
    /// Explicitly addressed `@role` targets (deduplicated, in mention order).
    Roles(Vec<String>),
    /// Broadcast `@all` to active teammates.
    All,
}

/// Result of parsing `@mentions` out of a submitted line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParsedLine {
    /// No `@` routing applies; use the selected session.
    Default,
    /// Only `@role` mentions with no message body (summon / ensure ready).
    Summon(Vec<String>),
    /// Addressed message to one or more roles or `@all`.
    Routed { audience: Audience, body: String },
    /// Leading `@name` is not `all` or a known role/preset.
    UnknownLeading(String),
}

const TRAILING_PUNCT: [char; 7] = [',', ':', ';', '，', '：', '、', '；'];

fn push_unique<'a>(out: &mut Vec<String>, seen: &mut HashSet<&'a str>, role: &'a str) {
    if seen.insert(role) {
        out.push(role.to_string());
    }
}

/// The name after an @ and the rest of the line. Paths and qualified
/// identifiers are literal text in both leading and inline positions.
fn mention(raw: &str) -> Option<(&str, &str)> {
    let end = raw.find(|c| !tool::name_char(c)).unwrap_or(raw.len());
    let (name, suffix) = raw.split_at(end);
    (!name.is_empty() && !next_is_qualified(suffix)).then_some((name, suffix))
}

fn parse_leading(line: &str, known: &HashSet<&str>) -> ParsedLine {
    let mut roles = Vec::new();
    let mut seen = HashSet::new();
    let mut all = false;
    let mut rest = line;
    while let Some((name, suffix)) = rest.strip_prefix('@').and_then(mention) {
        if name == "all" {
            all = true;
        } else if known.contains(name) {
            push_unique(&mut roles, &mut seen, name);
        } else if tool::usable_name(name) {
            return ParsedLine::UnknownLeading(name.to_owned());
        } else {
            break;
        }
        rest = suffix.trim_start_matches(TRAILING_PUNCT).trim_start();
    }

    let audience = if all {
        Audience::All
    } else if roles.is_empty() {
        return ParsedLine::Default;
    } else if rest.is_empty() {
        return ParsedLine::Summon(roles);
    } else {
        Audience::Roles(roles)
    };
    ParsedLine::Routed {
        audience,
        body: rest.to_owned(),
    }
}

fn next_is_qualified(after: &str) -> bool {
    let mut chars = after.chars();
    match chars.next() {
        Some(':') => chars.next() == Some(':'),
        Some('/' | '@') => true,
        Some('.') => chars
            .next()
            .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_'),
        _ => false,
    }
}

fn parse_inline(line: &str, known: &HashSet<&str>) -> ParsedLine {
    let mut roles = Vec::new();
    let mut seen = HashSet::new();
    for (at, _) in line.match_indices('@') {
        if line[..at].ends_with(|c| tool::name_char(c) || matches!(c, '@' | '.' | '/')) {
            continue;
        }
        let Some((name, _)) = mention(&line[at + 1..]) else {
            continue;
        };
        if name == "all" {
            return ParsedLine::Routed {
                audience: Audience::All,
                body: line.to_owned(),
            };
        }
        if known.contains(name) {
            push_unique(&mut roles, &mut seen, name);
        }
    }
    if roles.is_empty() {
        return ParsedLine::Default;
    }
    ParsedLine::Routed {
        audience: Audience::Roles(roles),
        body: line.to_string(),
    }
}

/// Parse `@mention` addressing from `line` against `known` live roles and presets.
///
/// - A leading space (`" @coder"`) always routes to `Default` as literal prose.
/// - Leading `@tokens` are strict: an unknown usable role name returns `UnknownLeading`.
/// - Inline `@tokens` (when there are no leading `@tokens`) only match `all` or names in
///   `known`, so pasted code annotations like `@override` or `user@example.com` stay prose.
pub fn parse(line: &str, known: &[&str]) -> ParsedLine {
    if line.is_empty() || line.starts_with(char::is_whitespace) {
        return ParsedLine::Default;
    }
    let known_set: HashSet<&str> = known.iter().copied().collect();
    if line.starts_with('@') {
        parse_leading(line, &known_set)
    } else {
        parse_inline(line, &known_set)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_leading_inline_and_escaped_mentions() {
        let known = ["coder", "reviewer"];

        assert_eq!(parse("hello world", &known), ParsedLine::Default);
        assert_eq!(
            parse("@coder，帮我看看", &known),
            parse("@coder 帮我看看", &known)
        );
        assert_eq!(
            parse("@coder\n@reviewer，检查", &known),
            parse("@coder @reviewer 检查", &known)
        );
        assert_eq!(parse(" @coder literal", &known), ParsedLine::Default);
        assert_eq!(
            parse("email user@coder or @override annotation", &known),
            ParsedLine::Default
        );
        assert_eq!(
            parse("@tokio::main fn main() {}", &known),
            ParsedLine::Default
        );

        assert_eq!(
            parse("@coder fix login", &known),
            ParsedLine::Routed {
                audience: Audience::Roles(vec!["coder".into()]),
                body: "fix login".into(),
            }
        );
        assert_eq!(
            parse("@coder, @reviewer: check login.rs", &known),
            ParsedLine::Routed {
                audience: Audience::Roles(vec!["coder".into(), "reviewer".into()]),
                body: "check login.rs".into(),
            }
        );
        assert_eq!(
            parse("@coder ask @reviewer to check", &known),
            ParsedLine::Routed {
                audience: Audience::Roles(vec!["coder".into()]),
                body: "ask @reviewer to check".into(),
            }
        );
        assert_eq!(
            parse("请 @coder 和 @reviewer 看一下", &known),
            ParsedLine::Routed {
                audience: Audience::Roles(vec!["coder".into(), "reviewer".into()]),
                body: "请 @coder 和 @reviewer 看一下".into(),
            }
        );
        assert_eq!(
            parse("我们来玩成语接龙，@coder 先，@reviewer 第二", &known),
            ParsedLine::Routed {
                audience: Audience::Roles(vec!["coder".into(), "reviewer".into()]),
                body: "我们来玩成语接龙，@coder 先，@reviewer 第二".into(),
            }
        );
        assert_eq!(
            parse("@all summarize status", &known),
            ParsedLine::Routed {
                audience: Audience::All,
                body: "summarize status".into(),
            }
        );
        assert_eq!(
            parse("@coder", &known),
            ParsedLine::Summon(vec!["coder".into()])
        );
        assert_eq!(
            parse("@nobody hi", &known),
            ParsedLine::UnknownLeading("nobody".into())
        );
    }
}
