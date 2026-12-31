use async_trait::async_trait;
use grep_regex::RegexMatcherBuilder;
use grep_searcher::SearcherBuilder;
use grep_searcher::sinks::UTF8;
use llm::figures::{count, plural};
use serde::Deserialize;
use serde_json::{Value, json};
use std::path::PathBuf;

use crate::walk::{excludes, globs, looks_binary, matches, roots_of, walker};
use tool::limit::MAX_BYTES;
use tool::{Ctx, Tier, Tool, ToolError, ToolOutput, output, spill};

const DEFAULT_LIMIT: usize = 200;
const PER_FILE_LIMIT: usize = 50;
// Cap total full-file text retained for `ctx.note_view` so broad matches over
// large files cannot exceed memory bounds.
const VIEW_BUDGET: usize = 32 << 20;
const BUDGET_NOTE: &str = "the search reached its size limit. Narrow the pattern";

/// One search target or several: a directory is walked, a file is searched alone.
#[derive(Deserialize)]
#[serde(untagged)]
enum OneOrMany {
    One(String),
    Many(Vec<String>),
}

impl OneOrMany {
    fn list(&self) -> Vec<&str> {
        match self {
            Self::One(p) => vec![p],
            Self::Many(ps) => ps.iter().map(String::as_str).collect(),
        }
    }
}

#[derive(Deserialize)]
struct Args {
    pattern: String,
    #[serde(default)]
    path: Option<OneOrMany>,
    // File-name globs; only matching files are searched.
    #[serde(default)]
    glob: Vec<String>,
    // Path globs; matching files are skipped. A bare name also excludes the
    // directory of that name, `__pycache__`-style.
    #[serde(default)]
    exclude: Vec<String>,
    #[serde(default)]
    insensitive: bool,
    #[serde(default)]
    files_only: bool,
    #[serde(default)]
    limit: Option<usize>,
}

struct Hit {
    path: String,
    text: Option<String>,
    lines: Vec<(u64, String)>,
    truncated: bool,
}

pub struct Grep;

impl Grep {
    pub const NAME: &'static str = "grep";
}

#[async_trait]
impl Tool for Grep {
    fn name(&self) -> &str {
        Self::NAME
    }

    fn description(&self) -> &str {
        "Search file contents by regular expression. \
         The tool respects `.gitignore` and skips binary files. \
         Use `path` for one or more files or directories. \
         Results contain `[path]` sections with numbered lines, in the same format as `read`. \
         You can edit a matching line without reading the file first. \
         Prefer this tool to `rg` or `find` through bash because it applies the ignore rules."
    }

    fn schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "pattern": { "type": "string", "description": "Specify a regular expression in Rust regex syntax." },
                "path": {
                    "type": ["string", "array"],
                    "items": { "type": "string" },
                    "description": "Specify up to 64 file or directory paths. An absolute path may access files outside the workspace. Omit `path` to search the workspace root.",
                },
                "glob": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "Search only files that match these patterns, such as [\"*.rs\"].",
                },
                "exclude": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "Skip files that match these patterns, such as [\"*_test.go\"]. A name without path separators also excludes that directory.",
                },
                "insensitive": { "type": "boolean" },
                "files_only": { "type": "boolean", "description": "List paths instead of matching lines." },
                "limit": { "type": "integer", "description": "Limit the number of matching lines, or matching files when `files_only=true`. The default is 200." },
            },
            "required": ["pattern"],
            "additionalProperties": false,
        })
    }

    fn tier(&self) -> Tier {
        Tier::Read
    }

    async fn execute(&self, args: Value, ctx: &Ctx) -> Result<ToolOutput, ToolError> {
        let args: Args = tool::parse_args(args)?;
        let targets: Vec<&str> = args.path.as_ref().map(|p| p.list()).unwrap_or_default();
        let roots = roots_of(&ctx.workspace, &targets, self.tier())?;
        let set = globs(&args.glob)?;
        let skip = excludes(&args.exclude)?;
        let limit = args.limit.unwrap_or(DEFAULT_LIMIT).max(1);
        let files_only = args.files_only;
        let ws = ctx.workspace.clone();
        let cancel = ctx.cancel.clone();
        let budget = output::Budget::new();
        let view_bytes = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));

        let matcher = RegexMatcherBuilder::new()
            .case_insensitive(args.insensitive)
            .line_terminator(Some(b'\n'))
            .build(&args.pattern)
            .map_err(|e| ToolError::Invalid(format!("bad pattern `{}`: {e}", args.pattern)))?;

        // Reading and searching are blocking; the parallel walker needs its own
        // threads either way, so the whole sweep goes off the async runtime.
        let (mut hits, skipped, clipped, cancelled) = tokio::task::spawn_blocking(move || {
            let (tx, rx) = std::sync::mpsc::channel::<Result<Hit, PathBuf>>();
            for root in &roots {
                if cancel.is_cancelled() {
                    break;
                }
                walker(&ws, root, skip.clone()).build_parallel().run(|| {
                    let tx = tx.clone();
                    let matcher = matcher.clone();
                    let set = set.clone();
                    let ws = ws.clone();
                    let cancel = cancel.clone();
                    let budget = budget.clone();
                    let view_bytes = view_bytes.clone();
                    Box::new(move |entry| {
                        // Quit rather than search files the budget or cancellation would throw away.
                        if cancel.is_cancelled() || budget.spent() {
                            return ignore::WalkState::Quit;
                        }
                        let Ok(entry) = entry else {
                            return ignore::WalkState::Continue;
                        };
                        if !entry.file_type().is_some_and(|t| t.is_file()) {
                            return ignore::WalkState::Continue;
                        }
                        if set
                            .as_ref()
                            .is_some_and(|s| !matches(s, entry.path(), root, Some(ws.root())))
                        {
                            return ignore::WalkState::Continue;
                        }
                        if entry.metadata().is_ok_and(|m| m.len() > MAX_BYTES) {
                            let _ = tx.send(Err(entry.path().to_path_buf()));
                            return ignore::WalkState::Continue;
                        }
                        let Ok(bytes) = std::fs::read(entry.path()) else {
                            return ignore::WalkState::Continue;
                        };
                        if looks_binary(&bytes) {
                            return ignore::WalkState::Continue;
                        }

                        // Searched lossily: a stray byte would make the UTF-8 sink
                        // error out and drop the file silently; also matches read's tag.
                        let text = String::from_utf8_lossy(&bytes);

                        let mut lines: Vec<(u64, String)> = Vec::new();
                        let mut truncated = false;
                        let mut searcher = SearcherBuilder::new().line_number(true).build();
                        let _ = searcher.search_slice(
                            &matcher,
                            text.as_bytes(),
                            UTF8(|n, line| {
                                if cancel.is_cancelled() {
                                    return Ok(false);
                                }
                                if lines.len() >= PER_FILE_LIMIT {
                                    truncated = true;
                                    return Ok(false);
                                }
                                let line = line.trim_end_matches('\n');
                                // The budget ends mid-file, not mid-line: the line
                                // that crosses it is dropped whole.
                                if !budget.admits(line.len()) {
                                    truncated = true;
                                    return Ok(false);
                                }
                                lines.push((n, line.to_string()));
                                Ok(true)
                            }),
                        );

                        if !lines.is_empty() && !cancel.is_cancelled() {
                            // The view is the same bytes that were searched,
                            // so an edit anchored on it cannot be racing this read.
                            // Skip keeping full text for `files_only` or past `VIEW_BUDGET`.
                            let keep_text = !files_only && {
                                use std::sync::atomic::Ordering;
                                let len = text.len();
                                let mut used = view_bytes.load(Ordering::Relaxed);
                                loop {
                                    let Some(next) =
                                        used.checked_add(len).filter(|&n| n <= VIEW_BUDGET)
                                    else {
                                        break false;
                                    };
                                    match view_bytes.compare_exchange_weak(
                                        used,
                                        next,
                                        Ordering::Relaxed,
                                        Ordering::Relaxed,
                                    ) {
                                        Ok(_) => break true,
                                        Err(actual) => used = actual,
                                    }
                                }
                            };
                            let _ = tx.send(Ok(Hit {
                                path: ws.display(entry.path()),
                                text: keep_text.then(|| text.into_owned()),
                                lines,
                                truncated,
                            }));
                        }
                        ignore::WalkState::Continue
                    })
                });
            }
            drop(tx);

            let mut hits = Vec::new();
            let mut skipped: Vec<PathBuf> = Vec::new();
            for msg in rx {
                match msg {
                    Ok(h) => hits.push(h),
                    Err(p) => skipped.push(p),
                }
            }
            // One file can sit over the limit under two covering roots; count it once.
            skipped.sort_unstable();
            skipped.dedup();
            (hits, skipped.len(), budget.spent(), cancel.is_cancelled())
        })
        .await
        .map_err(|e| ToolError::Invalid(format!("search failed: {e}")))?;

        if cancelled {
            return Err(ToolError::Cancelled);
        }

        // Parallel walking returns files in completion order; the transcript
        // should not change between identical searches.
        hits.sort_by(|a, b| a.path.cmp(&b.path));
        // Overlapping roots search one file twice; keep one copy.
        hits.dedup_by(|a, b| a.path == b.path);

        if hits.is_empty() {
            let mut note = String::new();
            if clipped {
                note.push_str(&format!(" ({BUDGET_NOTE})"));
            }
            if skipped > 0 {
                note.push_str(&format!(
                    " ({skipped} files over the size limit were skipped)"
                ));
            }
            return Ok(ToolOutput::text(format!(
                "no match for `{}`{note}",
                args.pattern
            )));
        }

        let total: usize = hits.iter().map(|h| h.lines.len()).sum();
        // The pattern leads, the tallies are ranked under it: a row saying
        // only how much it found names nothing the caller can recognise.
        let screen = format!(
            "{} [{} · {}]",
            args.pattern,
            count(hits.len(), "file"),
            count(total, "match")
        );
        // The two lines that close either view: what the limit left out, and
        // what the sweep could not read. Spelt once because both views owe both.
        let over = |left: usize, unit: &str| {
            let mut note = String::new();
            if left > 0 {
                note.push_str(&format!(
                    "… {left} more {}. Narrow the pattern or raise limit\n",
                    plural(left, unit)
                ));
            }
            if skipped > 0 {
                note.push_str(&format!(
                    "… {skipped} files over the size limit were not searched\n"
                ));
            }
            if clipped {
                note.push_str(&format!("… {BUDGET_NOTE}\n"));
            }
            note
        };

        if args.files_only {
            let rows: Vec<String> = hits
                .iter()
                .take(limit)
                .map(|h| {
                    let plus = if h.truncated { "+" } else { "" };
                    let n = h.lines.len();
                    format!("{} ({n}{plus} {})\n", h.path, plural(n, "match"))
                })
                .collect();
            let notice = over(hits.len() - rows.len(), "file");
            return Ok(
                ToolOutput::text(spill::fit(ctx, &rows, "files", &notice)?).with_screen(screen)
            );
        }

        // One per hit file, so a body over budget drops whole sections: a row
        // parted from the `[path]` above it names nothing to edit.
        let mut sections: Vec<String> = Vec::new();
        let mut shown = 0usize;
        for h in &hits {
            if shown >= limit {
                break;
            }
            if let Some(text) = &h.text {
                ctx.note_view(&ctx.workspace.root().join(&h.path), text);
            }
            let mut section = format!("{}\n", crate::rows::header(&h.path));
            // Prints addresses without spans: a match is rarely a construct's
            // opening row, and parsing every hit file would cost more than it's worth.
            let spans = std::collections::HashMap::new();
            for (n, text) in &h.lines {
                if shown >= limit {
                    break;
                }
                crate::rows::line(&mut section, *n as usize, &spans, text);
                shown += 1;
            }
            if h.truncated {
                section.push_str("… more matches in this file\n");
            }
            sections.push(section);
        }
        let notice = over(total - shown, "match");

        Ok(ToolOutput::text(spill::fit(ctx, &sections, "files", &notice)?).with_screen(screen))
    }
}
