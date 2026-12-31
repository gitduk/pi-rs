//! Recognize paths and URLs in plain text, in display columns.

use super::split_location;

/// Whether a bare token looks enough like a file path or URL that open failures
/// should be reported and hover should underline it.
pub(in crate::tui) fn looks_like_path(raw: &str) -> bool {
    let (base, _) = split_location(raw.trim());
    if base.is_empty() {
        return false;
    }
    base.contains('/') || base.contains('\\') || has_file_extension(base)
}

fn has_file_extension(raw: &str) -> bool {
    let (base, _) = split_location(raw.trim());
    let name = base.rsplit(['/', '\\']).next().unwrap_or(base);
    name.rsplit_once('.').is_some_and(|(stem, ext)| {
        !stem.is_empty()
            && !ext.is_empty()
            && ext.len() <= 10
            && ext.bytes().all(|b| b.is_ascii_alphanumeric())
    })
}

/// Extracts a bare path or URL token (and its display-column span) at column `col`.
pub(in crate::tui) fn path_token_span(s: &str, col: usize) -> Option<(String, usize, usize)> {
    if let Some(hit) = wrapped_path_span(s, col) {
        return Some(hit);
    }
    if let Some(hit) = whole_line_path_span(s, col) {
        return Some(hit);
    }
    // Track the token's byte and display offsets together. Stop at the first
    // delimiter past the pointer, keeping tabs and wide graphemes intact.
    let (mut first, mut start, mut end, mut at) = (0, 0, s.len(), 0);
    for (i, g) in pi_store::text::graphemes(s) {
        let next = at + pi_store::text::grapheme_width(g, at);
        if is_path_delim(g) {
            if at > col {
                end = i;
                break;
            }
            if col < next {
                return None;
            }
            first = i + g.len();
            start = next;
        }
        at = next;
    }
    if at <= col {
        return None;
    }
    let raw = &s[first..end];
    let (trimmed, lead_cut) = trim_path_edges(raw);
    start += pi_store::text::width(&raw[..lead_cut]);
    let end = start + pi_store::text::width(trimmed);
    (start <= col && col < end).then(|| (trimmed.to_string(), start, end))
}

// A path inside paired `` `...` ``, `"..."`, `'...'`, or `<...>` may hold spaces.
fn wrapped_path_span(s: &str, col: usize) -> Option<(String, usize, usize)> {
    if !s.contains(['`', '"', '\'', '<']) {
        return None;
    }
    // Only measure a quoted span that contains the pointer. Measuring
    // the prefix of every pair is quadratic on long lists of paths.
    let hit = pi_store::text::byte_at_col(s, col);
    let mut best: Option<(String, usize, usize)> = None;
    let mut check = |raw_start: usize, raw_end: usize| {
        if !(raw_start..raw_end).contains(&hit) {
            return;
        }
        let inner = &s[raw_start..raw_end];
        if inner.contains(['\n', '|', '\t']) {
            return;
        }
        let (trimmed, lead_cut) = trim_path_edges(inner);
        if trimmed.is_empty() || !looks_like_path(trimmed) {
            return;
        }
        let start = pi_store::text::width(&s[..raw_start + lead_cut]);
        let end = start + pi_store::text::width(trimmed);
        if start <= col && col < end && best.as_ref().is_none_or(|b| end - start < b.2 - b.1) {
            best = Some((trimmed.to_string(), start, end));
        }
    };
    for quote in ['`', '"', '\''] {
        let mut open = None;
        for (idx, c) in s.char_indices() {
            if c != quote {
                continue;
            }
            match open.take() {
                None => open = Some(idx + c.len_utf8()),
                Some(start) => check(start, idx),
            }
        }
    }
    let mut open = None;
    for (idx, c) in s.char_indices() {
        if c == '<' {
            open = Some(idx + c.len_utf8());
        } else if c == '>'
            && let Some(start) = open.take()
        {
            check(start, idx);
        }
    }
    best
}

// A standalone line holding a single spaced path (e.g. `/dir/My File.jpg`).
fn whole_line_path_span(s: &str, col: usize) -> Option<(String, usize, usize)> {
    let trimmed_start = s.trim_start();
    let lead_bytes = s.len() - trimmed_start.len();
    let trimmed = trimmed_start.trim_end();
    if !trimmed.contains(' ') || trimmed.contains(['\n', '|', ';', '\t']) {
        return None;
    }
    let (candidate, lead_cut) = trim_path_edges(trimmed);
    let path_start = ["/", "./", "../", "~/"]
        .into_iter()
        .any(|prefix| candidate.starts_with(prefix));
    if !path_start || !has_file_extension(candidate) {
        return None;
    }
    let tail = &candidate[1..];
    if [" /", " ./", " ../", " ~/"]
        .into_iter()
        .any(|sep| tail.contains(sep))
    {
        return None;
    }
    let start = pi_store::text::width(&s[..lead_bytes + lead_cut]);
    let end = start + pi_store::text::width(candidate);
    (start <= col && col < end).then(|| (candidate.to_string(), start, end))
}

const BRACKET_PAIRS: [(char, char); 4] = [('(', ')'), ('（', '）'), ('[', ']'), ('【', '】')];

fn trim_path_edges(raw: &str) -> (&str, usize) {
    let mut s = raw;
    let mut lead_cut = 0;
    loop {
        let next = s.trim_end_matches(['.', ':', '：', '!', '?']);
        if next.len() != s.len() {
            s = next;
            continue;
        }
        if let Some((open, close)) = BRACKET_PAIRS
            .into_iter()
            .find(|&(open, close)| s.starts_with(open) && wraps_whole(s, open, close))
        {
            s = &s[open.len_utf8()..s.len() - close.len_utf8()];
            lead_cut += open.len_utf8();
            continue;
        }
        if let Some(open) = BRACKET_PAIRS
            .into_iter()
            .find(|&(open, close)| {
                s.starts_with(open) && count_char(s, open) > count_char(s, close)
            })
            .map(|(open, _)| open)
        {
            s = &s[open.len_utf8()..];
            lead_cut += open.len_utf8();
            continue;
        }
        if let Some(close) = BRACKET_PAIRS
            .into_iter()
            .find(|&(open, close)| s.ends_with(close) && count_char(s, close) > count_char(s, open))
            .map(|(_, close)| close)
        {
            s = &s[..s.len() - close.len_utf8()];
            continue;
        }
        break;
    }
    (s, lead_cut)
}

fn wraps_whole(s: &str, open: char, close: char) -> bool {
    let mut depth = 0usize;
    let last = s.len();
    for (idx, c) in s.char_indices() {
        if c == open {
            depth += 1;
        } else if c == close {
            depth = depth.saturating_sub(1);
            if depth == 0 {
                return idx + c.len_utf8() == last;
            }
        }
    }
    false
}

fn count_char(s: &str, target: char) -> usize {
    s.chars().filter(|&c| c == target).count()
}

fn is_path_delim(g: &str) -> bool {
    g.chars().all(|c| {
        c.is_whitespace()
            || matches!(
                c,
                '{' | '}'
                    | '<'
                    | '>'
                    | '`'
                    | '"'
                    | '\''
                    | ','
                    | ';'
                    | '|'
                    | '，'
                    | '。'
                    | '；'
                    | '「'
                    | '」'
                    | '、'
            )
    })
}
