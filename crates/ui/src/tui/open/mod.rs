//! Resolve a click without I/O. Validate files and launch handlers off the UI loop.

mod editor;
mod token;

use std::path::{Path, PathBuf};

pub(super) use editor::editor_args;
pub(super) use token::{looks_like_path, path_token_span};

/// Optional 1-based line and column to jump to when opening a file.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct FileLoc {
    pub(crate) line: Option<usize>,
    pub(crate) col: Option<usize>,
}

/// A resolved local file and optional cursor position.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FileTarget {
    pub(crate) path: PathBuf,
    pub(crate) loc: FileLoc,
}

/// A successful desktop open, or the file to hand to the terminal editor.
pub(super) type FileOpen = Result<Option<FileTarget>, String>;

/// What a clicked link opens.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Target {
    Url(String),
    File(FileTarget),
}

/// Resolves a Markdown or autolinked target against `root`.
/// Only `http`/`https`/`mailto` URLs, local `file://` URIs, and local paths are accepted.
pub(super) fn resolve_link(raw: &str, root: Option<&Path>) -> Option<Target> {
    let raw = raw.trim();
    if raw.is_empty() || raw.starts_with('#') || raw.starts_with("//") {
        return None;
    }
    let (stripped, loc) = split_location(raw);
    if let Some((scheme, rest)) = raw.split_once(':')
        && is_scheme(scheme)
    {
        if is_url_scheme(scheme) {
            return Some(Target::Url(raw.to_string()));
        }
        if scheme.eq_ignore_ascii_case("file") {
            let (path, loc) = split_location(rest.strip_prefix("//")?);
            let (host, abs) = path.split_once('/')?;
            if !host.is_empty() && !host.eq_ignore_ascii_case("localhost") {
                return None;
            }
            return Some(Target::File(FileTarget {
                path: PathBuf::from(percent_decode(&format!("/{abs}"))),
                loc,
            }));
        }
        // A basename such as main.rs also fits URI scheme syntax. Only
        // accept it as a local file when the entire suffix is a location.
        if stripped != scheme || loc.line.is_none() {
            return None;
        }
    }
    if stripped.is_empty() {
        return None;
    }
    let path = if let Some(rest) = stripped.strip_prefix("~/") {
        let home = std::env::var_os("HOME").filter(|v| !v.is_empty())?;
        PathBuf::from(home).join(percent_decode(rest))
    } else {
        PathBuf::from(percent_decode(stripped))
    };
    let resolved = if path.is_absolute() {
        path
    } else {
        root?.join(path)
    };
    Some(Target::File(FileTarget {
        path: resolved,
        loc,
    }))
}

fn is_url_scheme(scheme: &str) -> bool {
    scheme.eq_ignore_ascii_case("http")
        || scheme.eq_ignore_ascii_case("https")
        || scheme.eq_ignore_ascii_case("mailto")
}

fn is_scheme(s: &str) -> bool {
    let mut chars = s.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    first.is_ascii_alphabetic()
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
}

pub(super) fn split_location(s: &str) -> (&str, FileLoc) {
    let no_query = s.split('?').next().unwrap_or(s);
    let (mut base, frag_loc) = match no_query.split_once('#') {
        Some((head, frag)) => (head, parse_fragment_loc(frag)),
        None => (no_query, FileLoc::default()),
    };
    let mut suffix: Option<FileLoc> = None;
    // Read up to three parts from the right, keeping the start of a line or column range.
    for _ in 0..3 {
        let Some((head, tail)) = base.rsplit_once(':') else {
            break;
        };
        if head.is_empty() || !is_location_part(tail) {
            break;
        }
        let loc = suffix.get_or_insert_default();
        loc.col = loc.line;
        loc.line = first_pos_num(tail);
        base = head;
    }
    (base, suffix.unwrap_or(frag_loc))
}

fn is_location_part(s: &str) -> bool {
    let digits = |part: &str| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit());
    match s.split_once('-') {
        Some((start, end)) => digits(start) && digits(end),
        None => digits(s),
    }
}

fn first_pos_num(part: &str) -> Option<usize> {
    let head = part.split_once('-').map_or(part, |(a, _)| a);
    head.parse::<usize>().ok().filter(|&n| n > 0)
}

fn parse_fragment_loc(frag: &str) -> FileLoc {
    // Support `#L615`, `#L615C10`, `#L615-L619`, `#L615C10-L619C20`, and `#615`.
    let head = frag.split('-').next().unwrap_or(frag);
    let body = head.strip_prefix(['L', 'l']).unwrap_or(head);
    let (line, col) = body
        .split_once(['C', 'c'])
        .map_or((body, None), |(l, c)| (l, Some(c)));
    let line = first_pos_num(line);
    let col = line.and(col).and_then(first_pos_num);
    FileLoc { line, col }
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (
                (bytes[i + 1] as char).to_digit(16),
                (bytes[i + 2] as char).to_digit(16),
            )
        {
            out.push(((hi << 4) | lo) as u8);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).unwrap_or_else(|_| s.to_string())
}

async fn check_file(path: &Path) -> Result<(), String> {
    if !path.is_absolute() {
        return Err(format!("{} must be an absolute path", path.display()));
    }
    let meta = tokio::fs::metadata(path)
        .await
        .map_err(|e| format!("could not open {}: {e}", path.display()))?;
    if !meta.is_file() {
        return Err(format!("{} is not a regular file", path.display()));
    }
    Ok(())
}

/// Only ordinary words can fail a file lookup silently.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Missing {
    Ignore,
    Report,
}

impl Target {
    pub(super) async fn open(self, missing: Missing) -> FileOpen {
        match self {
            Self::Url(url) => editor::open_url(url).await,
            Self::File(file) => match check_file(&file.path).await {
                Ok(()) => editor::open_file(file).await,
                Err(_) if missing == Missing::Ignore => Ok(None),
                Err(error) => Err(error),
            },
        }
    }
}
