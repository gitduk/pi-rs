//! Parsing `@role` addressing in user messages at the input boundary.

use std::collections::HashSet;

/// Who a message is addressed to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Audience {
    /// Unmentioned message: delivered as a normal prompt to the session in front.
    Default,
    /// Explicitly addressed `@role` targets (deduplicated, in mention order).
    Roles(Vec<String>),
    /// Broadcast `@all` to active teammates.
    All,
}

/// Result of parsing `@mentions` out of a submitted line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParsedLine {
    /// No `@` routing applies; deliver as a normal prompt to the session in front.
    Default,
    /// Only `@role` mentions with no message body (summon / ensure ready).
    Summon(Vec<String>),
    /// Addressed message to one or more roles or `@all`.
    Routed { audience: Audience, body: String },
    /// Leading `@name` is not `all` or a known role/preset.
    UnknownLeading(String),
}

const TRAILING_PUNCT: [char; 7] = [',', ':', ';', '，', '：', '、', '；'];

fn strip_mention_token(token: &str) -> Option<&str> {
    let raw = token.strip_prefix('@')?;
    let trimmed = raw.trim_end_matches(TRAILING_PUNCT);
    (!trimmed.is_empty()).then_some(trimmed)
}

fn push_unique<'a>(out: &mut Vec<String>, seen: &mut HashSet<&'a str>, role: &'a str) {
    if seen.insert(role) {
        out.push(role.to_string());
    }
}

fn parse_leading(line: &str, known: &HashSet<&str>) -> Option<ParsedLine> {
    let mut roles = Vec::new();
    let mut seen = HashSet::new();
    let mut all = false;
    let mut rest = line;
    let mut had_leading = false;

    loop {
        let tail = rest.trim_start_matches([' ', '\t']);
        let Some(token) = tail.split_whitespace().next() else {
            break;
        };
        let Some(name) = strip_mention_token(token) else {
            break;
        };
        if name != "all" && !known.contains(name) {
            if tool::usable_name(name) {
                return Some(ParsedLine::UnknownLeading(name.to_string()));
            }
            if !had_leading {
                return Some(ParsedLine::Default);
            }
            break;
        }
        had_leading = true;
        if name == "all" {
            all = true;
        } else {
            push_unique(&mut roles, &mut seen, name);
        }
        rest = &tail[token.len()..];
    }

    if !had_leading {
        return None;
    }
    let body = rest.trim_start_matches([' ', '\t', '\n']).to_string();
    if body.is_empty() && !all {
        return Some(ParsedLine::Summon(roles));
    }
    let audience = if all {
        Audience::All
    } else {
        Audience::Roles(roles)
    };
    Some(ParsedLine::Routed { audience, body })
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
    let mut all = false;
    for (at, _) in line.match_indices('@') {
        if at > 0 {
            let Some(prev) = line[..at].chars().next_back() else {
                continue;
            };
            if tool::name_char(prev) || matches!(prev, '@' | '.' | '/') {
                continue;
            }
        }
        let rest = &line[at + 1..];
        let end = rest
            .char_indices()
            .find(|(_, c)| !tool::name_char(*c))
            .map_or(rest.len(), |(i, _)| i);
        if end == 0 || next_is_qualified(&rest[end..]) {
            continue;
        }
        let name = &rest[..end];
        if name == "all" {
            all = true;
        } else if known.contains(name) {
            push_unique(&mut roles, &mut seen, name);
        }
    }
    let audience = if all {
        Audience::All
    } else if !roles.is_empty() {
        Audience::Roles(roles)
    } else {
        return ParsedLine::Default;
    };
    ParsedLine::Routed {
        audience,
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
    parse_leading(line, &known_set).unwrap_or_else(|| parse_inline(line, &known_set))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_leading_inline_and_escaped_mentions() {
        let known = ["coder", "reviewer"];

        assert_eq!(parse("hello world", &known), ParsedLine::Default);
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
