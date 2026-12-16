//! What the prompt carries of memory: the user's `MEMORY.md`, with a
//! backticked path that no longer exists marked, and left out past a byte
//! budget.

use std::path::{Path, PathBuf};

use pi_store::memory::Memory;

/// What the prompt may carry of memory. Past it memory is left out of the
/// prompt rather than letting the prompt grow without bound.
const BUDGET: usize = 16 * 1024;

/// The memory text the prompt carries, marked, and whether it was left out
/// for passing the budget. A line naming a path that is gone is marked,
/// never dropped.
pub fn kept(memory: &Memory) -> (String, bool) {
    let Some(body) = memory.body() else {
        return (String::new(), false);
    };
    let body = marked(&body);
    // Measured as the prompt carries it: a stale mark lengthens the text.
    if body.len() > BUDGET {
        return (String::new(), true);
    }
    (body, false)
}

// Each line with the backticked paths it names that no longer exist noted
// after it: the fact may still hold, but it is no longer to be taken on trust.
fn marked(body: &str) -> String {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let mut out = String::with_capacity(body.len());
    for line in body.lines() {
        out.push_str(line);
        let gone: Vec<&str> = line
            .split('`')
            .skip(1)
            .step_by(2)
            .filter(|span| gone(span, home.as_deref()))
            .collect();
        if !gone.is_empty() {
            out.push_str(&format!(
                " [possibly stale: `{}` no longer exists]",
                gone.join("`, `")
            ));
        }
        out.push('\n');
    }
    out
}

// Whether `span` reads as a path whose first part is here but which is not.
// Its first part has to exist so that a route like `/v1/messages` or a
// package name is never taken for a file that went missing. No checkout is in
// hand, so only absolute and `~/` paths are read.
fn gone(span: &str, home: Option<&Path>) -> bool {
    let looks_like_path = span.contains('/')
        && !span.starts_with('@')
        && !span.contains("://")
        && !span
            .chars()
            .any(|c| c.is_whitespace() || "<>*{}$".contains(c));
    if !looks_like_path {
        return false;
    }
    let path = span.split("::").next().unwrap_or(span);
    let path = match path.rsplit_once(':') {
        Some((file, line)) if !line.is_empty() && line.bytes().all(|b| b.is_ascii_digit()) => file,
        _ => path,
    };
    let (base, rest) = match path.strip_prefix("~/") {
        Some(rest) => match home {
            Some(home) => (home, rest),
            None => return false,
        },
        None => match path.strip_prefix('/') {
            Some(rest) => (Path::new("/"), rest),
            None => return false,
        },
    };
    let Some(first) = rest.split('/').find(|part| !part.is_empty()) else {
        return false;
    };
    base.join(first).exists() && !base.join(rest).exists()
}

#[cfg(test)]
mod tests {
    use super::*;

    // Only the model reads the mark, so a wrong one goes unseen either way:
    // a live path called stale, or a dead one passed as fact.
    #[test]
    fn only_paths_that_were_here_and_went_are_marked() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("src/tools")).unwrap();
        std::fs::write(root.join("src/tools/registry.py"), "").unwrap();
        let home = root.join("home");
        std::fs::create_dir_all(home.join(".pi/tools")).unwrap();
        let gone = |span: &str| gone(span, Some(&home));
        let live = root.join("src/tools/registry.py").display().to_string();
        let dead = root.join("src/tools/gone.py").display().to_string();

        assert!(gone(&dead));
        assert!(gone("~/.pi/tools/image-to-text"));
        assert!(gone(&format!("{dead}::Provider")));
        assert!(gone(&format!("{dead}:42")));

        assert!(!gone(&live));
        assert!(!gone(&format!("{live}:42")));
        assert!(!gone(&format!("{live}::RequestToolProvider")));
        // No checkout is in hand: a relative path is never called gone.
        assert!(!gone("src/tools/gone.py"));
        // Their first part was never here: not paths of this tree.
        assert!(!gone("/v1/messages"));
        assert!(!gone("scripts/load_law_index.py"));
        assert!(!gone("@upstash/context7-mcp"));
        assert!(!gone("law-{id}/x"));
        assert!(!gone("npx -y a/b"));
        assert!(!gone("https://example.com/a"));
        assert!(!gone("blocks.rs::extents"));

        let body = format!("- uses `{live}` and `{dead}`\n- plain\n");
        assert_eq!(
            marked(&body),
            format!(
                "- uses `{live}` and `{dead}` \
                 [possibly stale: `{dead}` no longer exists]\n- plain\n"
            )
        );
    }

    // The budget bounds what the prompt carries, so it is the marked text
    // that is measured: marks can carry a file within it on disk past it.
    #[test]
    fn the_budget_counts_the_marks() {
        let dir = tempfile::tempdir().unwrap();
        let memory = Memory::new(dir.path().join("MEMORY.md"));
        let dead = dir.path().join("gone.py").display().to_string();
        let line = format!("- `{dead}`\n");
        let body = line.repeat(BUDGET / line.len());
        assert!(body.len() <= BUDGET);
        std::fs::write(memory.path(), &body).unwrap();

        let (kept, left_out) = kept(&memory);
        assert!(kept.is_empty(), "{kept}");
        assert!(left_out);
    }
}
