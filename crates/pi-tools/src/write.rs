use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

use tool::limit::MAX_BYTES;
use tool::{Ctx, Tier, Tool, ToolError, ToolOutput};

/// Drop the `[rel]` header if the content opens with the one `rel`'s views print.
pub fn undecorate<'a>(content: &'a str, rel: &str) -> &'a str {
    let mut rest = content;
    if let Some((first, tail)) = rest.split_once('\n')
        && is_header(first, rel)
    {
        rest = tail;
    }
    rest
}

// Only the file's own path: `[package]` opening a TOML is content, not a view.
fn is_header(line: &str, rel: &str) -> bool {
    let line = line.trim_end();
    if line == crate::rows::header(rel) {
        return true;
    }
    // Old sessions still carry a `#hex` tag after the path.
    (line.strip_prefix('[').and_then(|l| l.strip_suffix(']')))
        .and_then(|inner| inner.rsplit_once('#'))
        .is_some_and(|(path, tag)| {
            path == rel && tag.len() == 4 && tag.chars().all(|c| c.is_ascii_hexdigit())
        })
}

fn numbered_throughout(text: &str) -> bool {
    let mut any = false;
    for line in text.lines() {
        if line.is_empty() {
            continue;
        }
        // read's own output: every row opens with an address, and the shape of
        // one is `rows`'s to know.
        if crate::rows::split(line).is_none() {
            return false;
        }
        any = true;
    }
    any
}

// Drop the `N:` from every line, once every line is known to carry one.
fn strip_numbers(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    // split_inclusive keeps the line's own `\r` and its trailing newline —
    // what lines() strips and a blanket push('\n') would rewrite CRLF away.
    for line in text.split_inclusive('\n') {
        let (body, newline) = match line.strip_suffix('\n') {
            Some(body) => (body, "\n"),
            None => (line, ""),
        };
        match crate::rows::split(body) {
            Some((_, rest)) => out.push_str(rest),
            None => out.push_str(body),
        }
        out.push_str(newline);
    }
    out
}

#[derive(Deserialize)]
struct Args {
    path: String,
    content: String,
}

/// Undo whatever decoration `read` and `grep` put on their output.
///
/// The numbered format invites pasting it straight back, silently corrupting
/// a file. Both tests stay strict — a lone header, every line numbered — so
/// real content that merely resembles them survives untouched.
pub fn clean(content: &str, rel: &str) -> String {
    let body = undecorate(content, rel);
    if numbered_throughout(body) {
        strip_numbers(body)
    } else {
        body.to_string()
    }
}

pub struct Write;

async fn open_temp(path: &Path) -> std::io::Result<(PathBuf, tokio::fs::File)> {
    use std::hash::{BuildHasher, RandomState};
    use std::sync::atomic::{AtomicU64, Ordering};

    static WRITTEN: AtomicU64 = AtomicU64::new(0);
    let pid = std::process::id();
    for _ in 0..16 {
        let nth = WRITTEN.fetch_add(1, Ordering::Relaxed);
        let nonce = RandomState::new().hash_one((pid, nth));
        // Appended to the whole file name, extension or none: `Makefile` becomes
        // `Makefile.<nonce>.tmp`, not `Makefile..tmp`.
        let mut candidate = path.as_os_str().to_os_string();
        candidate.push(format!(".{nonce:012x}.tmp"));
        let candidate = PathBuf::from(candidate);
        match tokio::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
            .await
        {
            Ok(file) => return Ok((candidate, file)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        "could not allocate a unique temporary file",
    ))
}

/// Write `content` to `path` through a unique sibling `.pi-tmp` created with
/// `create_new`, then rename: a write interrupted halfway would otherwise leave
/// a truncated file where a whole one used to be, and a fixed name could be
/// pre-planted as a symlink. A failed step removes the temp file before
/// returning, so no `.pi-tmp` is left behind.
pub(crate) async fn atomic_write(path: &Path, content: &[u8]) -> std::io::Result<()> {
    use tokio::io::AsyncWriteExt;

    let (tmp, mut file) = open_temp(path).await?;
    let written = async {
        file.write_all(content).await?;
        file.flush().await
    }
    .await;
    drop(file);
    if let Err(e) = written {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    // A rename swaps the inode, so the original's mode does not carry over:
    // copy it, or an edited script comes back without its execute bit.
    if let Ok(mode) = std::fs::metadata(path).map(|m| m.permissions()) {
        let _ = std::fs::set_permissions(&tmp, mode);
    }
    if let Err(e) = tokio::fs::rename(&tmp, path).await {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    Ok(())
}

impl Write {
    pub const NAME: &'static str = "write";
}

#[async_trait]
impl Tool for Write {
    fn name(&self) -> &str {
        Self::NAME
    }

    fn description(&self) -> &str {
        "Create a file or replace its entire contents. \
         The tool creates missing parent directories. \
         Use `edit` to change part of an existing file. \
         If the existing file parses but the replacement does not, the tool refuses the write. \
         The file stays unchanged."
    }

    fn schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": { "type": "string", "description": "Specify the file path relative to the workspace." },
                "content": { "type": "string", "description": "Supply the complete file content." },
            },
            "required": ["path", "content"],
            "additionalProperties": false,
        })
    }

    fn tier(&self) -> Tier {
        Tier::Write
    }

    async fn execute(&self, args: Value, ctx: &Ctx) -> Result<ToolOutput, ToolError> {
        let args: Args = tool::parse_args(args)?;
        let path = ctx.workspace.resolve(&args.path, self.tier())?;
        let rel = ctx.workspace.display(&path);
        let _guard = ctx.lock_file(&path).await;

        let content = clean(&args.content, &rel);

        let existed = tokio::fs::symlink_metadata(&path).await.is_ok();
        let meta = tokio::fs::metadata(&path).await.ok();
        if meta.as_ref().is_some_and(|m| m.is_dir()) {
            return Err(ToolError::Invalid(format!("{rel} is a directory")));
        }
        // Only an overwrite is gated: a new file that fails to parse is just a
        // stub with nothing to lose, but an overwrite that fails is usually content that ran short.
        // Above the read limit the old text is not loaded to be compared: a
        // file too big to read is one whose parse check would cost its size.
        let fits = meta.as_ref().is_some_and(|m| m.len() <= MAX_BYTES);
        let was = if fits {
            tokio::fs::read(&path).await.ok()
        } else {
            None
        };
        if let Some(old) = was.as_deref().and_then(|b| std::str::from_utf8(b).ok())
            && let Some((row, text)) = crate::parses::broke(&rel, Some(old), &content)
        {
            return Err(ToolError::Invalid(format!(
                "{rel} would not parse: line {row} is `{text}`, and it did \
                 parse before this write. Content that ran short does exactly \
                 this — check that the end of what you sent is the end of the \
                 file. Nothing was written."
            )));
        }
        if let Some(parent) = path.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        atomic_write(&path, content.as_bytes()).await?;
        ctx.note_write(&path);

        let mut note = "";
        // A script the agent cannot run is one it will debug for a turn
        // before noticing why. Only a new file: an existing one keeps the mode
        // its owner gave it.
        #[cfg(unix)]
        if !existed
            && content.starts_with("#!")
            && let Ok(meta) = tokio::fs::metadata(&path).await
        {
            use std::os::unix::fs::PermissionsExt;
            // Execute wherever read is allowed, so the umask still decides who.
            let mode = meta.permissions().mode();
            let perms = std::fs::Permissions::from_mode(mode | ((mode & 0o444) >> 2));
            if tokio::fs::set_permissions(&path, perms).await.is_ok() {
                note = " · made executable";
            }
        }

        let lines = content.lines().count();
        let unit = if lines == 1 { "line" } else { "lines" };
        let hash = crate::rows::view_hash(&content);
        ctx.note_view(&path, &content);
        // Same split as read: the model's line names the version an edit matches
        // against; the log keeps the hash too, for when an edit goes wrong.
        tracing::info!(target: "pi::write", path = %rel, hash = %hash, "wrote");
        let mut screen = crate::edit::rewrite_sketch(
            &rel,
            &String::from_utf8_lossy(&was.unwrap_or_default()),
            &content,
            usize::MAX,
        );
        screen.insert_str(screen.find('\n').unwrap_or(screen.len()), note);
        Ok(ToolOutput::text(format!(
            "{} wrote {lines} {unit}, {} bytes{note}",
            crate::rows::header(&rel),
            content.len()
        ))
        .with_screen(screen))
    }
}
