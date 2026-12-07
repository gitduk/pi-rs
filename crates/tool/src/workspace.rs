use std::path::{Component, Path, PathBuf};

use crate::{Tier, ToolError};

/// The workspace root every relative tool path is resolved against. Absolute
/// paths pass through untouched; nothing else in this crate calls the
/// filesystem directly. Write roots widen the boundary every tier above
/// read is held to: where a command runs, and what a write touches.
#[derive(Debug, Clone)]
pub struct Workspace {
    root: PathBuf,
    write_roots: Vec<PathBuf>,
    fenced: bool,
}

// Collapse `.` and `..` without touching the filesystem, so a path that does
// not exist yet still resolves.
fn normalize(p: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

// Canonicalizes the deepest existing ancestor and returns the missing tail
// separately. None when nothing resolved — the caller must refuse outright.
fn real_until_missing(p: &Path) -> Option<(PathBuf, Vec<std::ffi::OsString>)> {
    let mut ancestor = p;
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    loop {
        match ancestor.canonicalize() {
            Ok(real) => return Some((real, tail)),
            Err(_) => match (ancestor.file_name(), ancestor.parent()) {
                (Some(name), Some(parent)) => {
                    tail.push(name.to_os_string());
                    ancestor = parent;
                }
                _ => return None,
            },
        }
    }
}

// The tail is stored deepest-first; walk it outward-in to what the rejoined
// path will be.
fn rejoin(real: PathBuf, tail: &[std::ffi::OsString]) -> PathBuf {
    let mut out = real;
    for name in tail.iter().rev() {
        out.push(name);
    }
    out
}

// A tail component on disk as a symlink would be crossed by whatever gets
// created under it, so that's refused; real directories are fine.
fn tail_crosses_a_link(real: &Path, tail: &[std::ffi::OsString]) -> bool {
    let mut prefix = real.to_path_buf();
    for name in tail.iter().rev() {
        prefix.push(name);
        match std::fs::symlink_metadata(&prefix) {
            Ok(md) if md.is_symlink() => return true,
            Ok(_) => {}
            Err(_) => break,
        }
    }
    false
}

impl Workspace {
    pub fn new(root: impl AsRef<Path>) -> std::io::Result<Self> {
        Ok(Self {
            root: root.as_ref().canonicalize()?,
            write_roots: Vec::new(),
            fenced: true,
        })
    }

    /// Drop the boundary: every tier may then change or run anywhere. For a
    /// run that has a shell, which reaches everywhere whatever this says.
    pub fn unfenced(self) -> Self {
        self.with_fenced(false)
    }

    /// Set whether writes and commands are held to the root and write roots.
    pub fn with_fenced(mut self, fenced: bool) -> Self {
        self.fenced = fenced;
        self
    }

    /// Whether writes and commands are held to the root and write roots.
    pub fn fenced(&self) -> bool {
        self.fenced
    }

    /// Widen the boundary to extra absolute directories, for every tier above
    /// read. Absolute, needn't exist yet, dangling
    /// symlinks refused; reduced like `resolve` so one can't sneak a root in.
    pub fn with_write_roots(mut self, extra: &[impl AsRef<Path>]) -> std::io::Result<Self> {
        for dir in extra {
            let dir = dir.as_ref();
            if !dir.is_absolute() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    format!("a write root must be absolute: {}", dir.display()),
                ));
            }
            let (real, tail) = real_until_missing(dir).ok_or_else(|| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    format!("a write root cannot be resolved: {}", dir.display()),
                )
            })?;
            if tail_crosses_a_link(&real, &tail) {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    format!(
                        "a write root goes through a symlink that does not resolve: {}",
                        dir.display()
                    ),
                ));
            }
            let reduced = rejoin(real, &tail);
            self.write_roots.push(reduced);
        }
        Ok(self)
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Resolves a model-supplied path against the workspace. `Tier::Read` may
    /// reach anywhere; write/exec must stay within the workspace or a write root.
    /// Symlinks are resolved first, so none can point the result outside it.
    pub fn resolve(&self, input: &str, tier: Tier) -> Result<PathBuf, ToolError> {
        if input.is_empty() {
            return Err(ToolError::Invalid("empty path".into()));
        }
        let raw = Path::new(input);
        let joined = if raw.is_absolute() {
            raw.to_path_buf()
        } else {
            self.root.join(raw)
        };
        let target = normalize(&joined);

        let (real, tail) =
            real_until_missing(&target).ok_or_else(|| ToolError::Escape(input.into()))?;
        if tail_crosses_a_link(&real, &tail) {
            let why = if tier.fenced() {
                "creating through a symlink is not safe"
            } else {
                "path goes through a symlink that does not resolve"
            };
            return Err(ToolError::Invalid(format!("{why}: `{input}`")));
        }
        let resolved = rejoin(real, &tail);
        if tier.fenced() && self.fenced && !self.allows(&resolved) {
            return Err(ToolError::Escape(input.into()));
        }
        Ok(resolved)
    }

    fn allows(&self, path: &Path) -> bool {
        path.starts_with(&self.root) || self.write_roots.iter().any(|root| path.starts_with(root))
    }

    /// The write roots beyond the workspace root, absolute and
    /// link-resolved. A symlinked root is already stored reduced to what it
    /// points at, so what is returned is what `resolve` actually admits.
    pub fn write_roots(&self) -> &[PathBuf] {
        &self.write_roots
    }

    /// Workspace-relative form for display. Absolute paths would let the model
    /// echo them back and pin the transcript to one machine.
    pub fn display(&self, path: &Path) -> String {
        path.strip_prefix(&self.root)
            .unwrap_or(path)
            .display()
            .to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ws() -> (tempfile::TempDir, Workspace) {
        let dir = tempfile::tempdir().unwrap();
        let ws = Workspace::new(dir.path()).unwrap();
        (dir, ws)
    }

    #[test]
    fn resolves_relative_and_nonexistent_paths() {
        let (_d, ws) = ws();
        let p = ws.resolve("a/b/c.txt", Tier::Write).unwrap();
        assert!(p.starts_with(ws.root()));
        assert_eq!(ws.display(&p), "a/b/c.txt");
    }

    #[test]
    fn rejects_paths_outside_the_workspace() {
        let (_d, ws) = ws();
        assert!(matches!(
            ws.resolve("../outside", Tier::Write),
            Err(ToolError::Escape(_))
        ));
        assert!(matches!(
            ws.resolve("a/../../outside", Tier::Write),
            Err(ToolError::Escape(_))
        ));
        assert!(matches!(
            ws.resolve("/etc/passwd", Tier::Write),
            Err(ToolError::Escape(_))
        ));
    }

    #[test]
    fn read_tier_allows_paths_outside_the_workspace() {
        let (_d, ws) = ws();
        let outside = ws.root().parent().unwrap().join("outside");
        assert_eq!(ws.resolve("../outside", Tier::Read).unwrap(), outside);
        assert_eq!(ws.resolve("a/../../outside", Tier::Read).unwrap(), outside);
        assert_eq!(
            ws.resolve("/etc/passwd", Tier::Read).unwrap(),
            Path::new("/etc/passwd")
        );
    }

    #[test]
    fn inner_traversal_that_stays_inside_is_allowed() {
        let (_d, ws) = ws();
        let p = ws.resolve("a/b/../c.txt", Tier::Write).unwrap();
        assert_eq!(ws.display(&p), "a/c.txt");
    }

    #[cfg(unix)]
    #[test]
    fn rejects_a_symlink_pointing_outside() {
        let (_d, ws) = ws();
        let outside = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(outside.path(), ws.root().join("escape")).unwrap();
        assert!(matches!(
            ws.resolve("escape/secret", Tier::Write),
            Err(ToolError::Escape(_))
        ));
    }

    #[cfg(unix)]
    #[test]
    fn read_tier_follows_a_symlink_outside() {
        let (_d, ws) = ws();
        let outside = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(outside.path(), ws.root().join("escape")).unwrap();
        assert_eq!(
            ws.resolve("escape/secret", Tier::Read).unwrap(),
            outside.path().join("secret")
        );
    }

    #[test]
    fn a_configured_write_root_is_reachable() {
        let (_d, ws) = ws();
        let outside = tempfile::tempdir().unwrap();
        let ws = ws.with_write_roots(&[outside.path()]).unwrap();
        let p = ws
            .resolve(&format!("{}/x.txt", outside.path().display()), Tier::Write)
            .unwrap();
        assert_eq!(p, outside.path().join("x.txt"));
    }

    #[test]
    fn a_path_under_no_configured_root_stays_refused() {
        let (_d, ws) = ws();
        let allowed = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        let ws = ws.with_write_roots(&[allowed.path()]).unwrap();
        assert!(matches!(
            ws.resolve(&format!("{}/x.txt", other.path().display()), Tier::Write),
            Err(ToolError::Escape(_))
        ));
    }

    #[test]
    fn an_unfenced_workspace_writes_anywhere() {
        let (_d, ws) = ws();
        let other = tempfile::tempdir().unwrap();
        let target = format!("{}/x.txt", other.path().display());
        assert!(ws.resolve(&target, Tier::Write).is_err());
        let p = ws.unfenced().resolve(&target, Tier::Write).unwrap();
        assert_eq!(p, other.path().join("x.txt"));
    }

    #[test]
    fn a_write_root_may_not_exist_yet() {
        let (_d, ws) = ws();
        let outside = tempfile::tempdir().unwrap();
        let root = outside.path().join("scratch");
        let ws = ws.with_write_roots(&[&root]).unwrap();
        let p = ws
            .resolve(&format!("{}/x.txt", root.display()), Tier::Write)
            .unwrap();
        assert_eq!(p, root.join("x.txt"));
    }

    // The boundary check is `tier != Read`, not `tier == Write` — that's why
    // exec widens too.
    #[test]
    fn a_write_root_widens_the_exec_tier_too() {
        let (_d, ws) = ws();
        let outside = tempfile::tempdir().unwrap();
        let ws = ws.with_write_roots(&[outside.path()]).unwrap();
        let named = format!("{}/sub", outside.path().display());
        assert!(
            ws.resolve(&named, Tier::Exec).is_ok(),
            "bash may work there"
        );
        assert!(ws.resolve(&named, Tier::Write).is_ok());
    }

    // The tail is rejoined after `real_until_missing`, so a dangling link in
    // it would be crossed by whatever gets created under the resolved path.
    #[cfg(unix)]
    #[test]
    fn a_dangling_symlink_in_the_tail_is_refused() {
        let (_d, ws) = ws();
        std::os::unix::fs::symlink("/nowhere-at-all", ws.root().join("dangle")).unwrap();

        assert!(matches!(
            ws.resolve("dangle/x.txt", Tier::Write),
            Err(ToolError::Invalid(_))
        ));
        // Reading is refused by the same check: the link exists, and the path
        // cannot resolve either way.
        assert!(matches!(
            ws.resolve("dangle/x.txt", Tier::Read),
            Err(ToolError::Invalid(_))
        ));
    }

    #[test]
    fn a_deep_missing_tail_still_resolves() {
        let (_d, ws) = ws();
        let p = ws.resolve("a/b/c/d.txt", Tier::Write).unwrap();
        assert_eq!(ws.display(&p), "a/b/c/d.txt");
    }

    // Mirrors the claim `with_write_roots` makes: a symlink can't widen the boundary.
    #[cfg(unix)]
    #[test]
    fn a_symlinked_write_root_is_reduced_to_what_it_points_at() {
        let (_d, ws) = ws();
        let real = tempfile::tempdir().unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        let link = real.path().join("link");
        std::os::unix::fs::symlink(elsewhere.path(), &link).unwrap();

        let ws = ws.with_write_roots(&[&link]).unwrap();
        // Named through the link or through its target, the same file is the
        // same decision — the boundary is the directory, not the spelling.
        let through_link = ws
            .resolve(&format!("{}/x.txt", link.display()), Tier::Write)
            .expect("the root it actually names");
        assert_eq!(
            through_link,
            elsewhere.path().canonicalize().unwrap().join("x.txt")
        );

        // And it widened to that target only, not to the link's own parent.
        assert!(matches!(
            ws.resolve(&format!("{}/y.txt", real.path().display()), Tier::Write),
            Err(ToolError::Escape(_))
        ));
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_inside_a_write_root_cannot_escape_it() {
        let (_d, ws) = ws();
        let allowed = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("secret"), "s").unwrap();
        std::os::unix::fs::symlink(outside.path(), allowed.path().join("out")).unwrap();

        let ws = ws.with_write_roots(&[allowed.path()]).unwrap();
        assert!(
            matches!(
                ws.resolve(
                    &format!("{}/out/secret", allowed.path().display()),
                    Tier::Write
                ),
                Err(ToolError::Escape(_))
            ),
            "a link out of the write root is still out of it"
        );
    }

    #[test]
    fn a_relative_write_root_is_refused() {
        let (_d, ws) = ws();
        let err = ws.with_write_roots(&["relative"]).unwrap_err();
        assert!(err.to_string().contains("absolute"), "{err}");
    }
}
