//! Parallel checkouts of one repository, and moving the session between them.
//!
//! A worktree lives at `<repo>/.pi/worktrees/<name>`, inside the repository's
//! `.pi` directory, on a branch of the same name — one word names the
//! directory, branch and arg.

use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Result, bail};

/// Inside the repository's `.pi` directory; git-excluded via `.git/info/exclude`
/// and skipped by workspace walks so sibling checkouts are never searched or
/// committed as part of the main one.
fn home(root: &Path) -> PathBuf {
    root.join(".pi").join("worktrees")
}

/// Ensure `.pi/worktrees/` is ignored by git in `root` without touching tracked `.gitignore`.
fn ensure_excluded(root: &Path) {
    let Some(gitdir) = git_dir(root) else {
        return;
    };
    let info = gitdir.join("info");
    let exclude = info.join("exclude");
    let current = match std::fs::read_to_string(&exclude) {
        Ok(text) => text,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(_) => return,
    };
    if current.lines().any(|line| {
        matches!(
            line.trim(),
            ".pi/worktrees" | ".pi/worktrees/" | "/.pi/worktrees" | "/.pi/worktrees/"
        )
    }) {
        return;
    }
    if let Ok(out) = git(root, &["check-ignore", "-q", ".pi/worktrees"])
        && out.status.success()
    {
        return;
    }
    if std::fs::create_dir_all(&info).is_err() {
        return;
    }
    let mut updated = current;
    if !updated.is_empty() && !updated.ends_with('\n') {
        updated.push('\n');
    }
    updated.push_str("/.pi/worktrees/\n");
    let _ = std::fs::write(exclude, updated);
}

/// One checkout of the repository.
#[derive(Debug, Clone)]
pub struct Tree {
    pub path: PathBuf,
    /// What `/session worktree` takes to reach it: the path under `home`, or the
    /// directory name for the main checkout, which lives outside it.
    pub name: String,
    /// None when the checkout is on a detached HEAD.
    pub branch: Option<String>,
    /// The repository's own working tree, the one that is not a worktree.
    pub main: bool,
}

/// Whether `path` sits inside the checkout rooted at `root` — that root
/// included, and by whole components: `/a/b` holds `/a/b/c`, never `/a/bc`.
///
/// The one definition of "beneath a checkout": `holding` picks among these,
/// and the guards that ask whether a run is under one call it too.
fn beneath(root: &Path, path: &Path) -> bool {
    path.starts_with(root)
}

impl Tree {
    /// Whether `path` sits inside this checkout.
    pub fn holds(&self, path: &Path) -> bool {
        beneath(&self.path, path)
    }

    /// The branch to name beside this checkout, or None when naming it would
    /// only repeat the worktree's own name back at the reader.
    pub fn branch_note(&self) -> Option<&str> {
        match self.branch.as_deref() {
            Some(b) if b != self.name => Some(b),
            Some(_) => None,
            None => Some("detached HEAD"),
        }
    }
}

fn git(dir: &Path, args: &[&str]) -> Result<std::process::Output> {
    // -C avoids resolving against a stale inherited cwd; GIT_ADVICE=0 drops
    // hints so refusals are shown exactly as git wrote them.
    let out = Command::new("git")
        .env("GIT_ADVICE", "0")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .map_err(|e| anyhow::anyhow!("git: {e}"))?;
    Ok(out)
}

fn stderr_of(out: &std::process::Output) -> String {
    let text = String::from_utf8_lossy(&out.stderr);
    let said: Vec<&str> = text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    if said.is_empty() {
        "git failed".to_string()
    } else {
        said.join("; ")
    }
}

fn checked(dir: &Path, args: &[&str]) -> Result<String> {
    let out = git(dir, args)?;
    if !out.status.success() {
        bail!("{}", stderr_of(&out));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}
// Whether the branch `name` exists in the repository `dir` belongs to.
fn branch_exists(dir: &Path, name: &str) -> Result<bool> {
    Ok(git(
        dir,
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("refs/heads/{name}"),
        ],
    )?
    .status
    .success())
}

/// Every checkout of the repository `dir` belongs to, the main one first.
///
/// The main one leading is what lets a worktree find its way back out:
/// `--show-toplevel` would answer with the checkout asking, not the one that
/// the others hang off.
pub fn list(dir: &Path) -> Result<Vec<Tree>> {
    let listed = checked(dir, &["worktree", "list", "--porcelain"])?;
    // `prunable` (dir gone, metadata lingers until `worktree prune`) is kept
    // while parsing and dropped at the end, so reordered fields aren't stranded.
    let mut out: Vec<(Tree, bool)> = Vec::new();
    let mut root = PathBuf::new();
    // Records are blank-line separated, `worktree <path>` always first.
    for line in listed.lines() {
        if let Some(path) = line.strip_prefix("worktree ") {
            let path = PathBuf::from(path);
            let main = out.is_empty();
            if main {
                root = path.clone();
            }
            let name = name_of(&path, &root, main);
            out.push((
                Tree {
                    path,
                    name,
                    branch: None,
                    main,
                },
                false,
            ));
        } else if let Some(reference) = line.strip_prefix("branch ")
            && let Some((last, _)) = out.last_mut()
        {
            last.branch = Some(reference.trim_start_matches("refs/heads/").to_string());
        } else if line.starts_with("prunable")
            && let Some((_, gone)) = out.last_mut()
        {
            *gone = true;
        }
    }
    Ok(out
        .into_iter()
        .filter(|(_, gone)| !gone)
        .map(|(t, _)| t)
        .collect())
}

// Under `home` the name is the path below it (`feat/one`); any other
// checkout, main or made elsewhere, answers to its directory name.
fn name_of(path: &Path, root: &Path, main: bool) -> String {
    if !main && let Ok(rel) = path.strip_prefix(home(root)) {
        return rel.display().to_string();
    }
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string())
}

// Refuse a name that would not stay under `home`, or that git would not
// take as a branch; checked before joining so the error names the word.
fn vetted(name: &str) -> Result<&str> {
    let name = name.trim().trim_end_matches('/');
    if name.is_empty() {
        bail!("a worktree needs a name");
    }
    if name.starts_with('/') || name.starts_with('-') {
        bail!("`{name}` cannot start with `/` or `-`");
    }
    if name
        .split('/')
        .any(|part| part.is_empty() || part == ".." || part == ".")
    {
        bail!("`{name}` would leave the worktrees directory");
    }
    if let Some(bad) = name
        .chars()
        .find(|c| !(c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '/')))
    {
        bail!("`{bad}` is not allowed in a worktree name");
    }
    Ok(name)
}

/// Which of `trees` holds `path`.
///
/// By longest containing path rather than by equality: a run started in a
/// subdirectory is still in that checkout, and one added inside the main
/// checkout by hand is contained by both, so only the longest match answers.
pub fn holding<'a>(trees: &'a [Tree], path: &Path) -> Option<&'a Tree> {
    trees
        .iter()
        .filter(|t| t.holds(path))
        .max_by_key(|t| t.path.as_os_str().len())
}

/// The git directory a checkout works in: its own `.git`, or the one a linked
/// worktree's `.git` file names. A `.git` file of any other shape is refused
/// rather than followed, so the answer stays inside a repository.
pub fn git_dir(root: &Path) -> Option<std::path::PathBuf> {
    let dot = root.join(".git");
    if dot.is_dir() {
        return Some(dot);
    }
    let link = std::fs::read_to_string(&dot).ok()?;
    let named = link.trim().strip_prefix("gitdir: ")?;
    let gitdir = normalize_path(&root.join(named));
    let worktrees = gitdir.parent()?;
    let main = worktrees.parent()?;
    (worktrees.ends_with("worktrees") && main.ends_with(".git")).then_some(gitdir)
}

fn normalize_path(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                if matches!(out.components().next_back(), Some(Component::Normal(_))) {
                    out.pop();
                } else if !out.has_root() {
                    out.push(comp);
                }
            }
            other => out.push(other),
        }
    }
    out
}

/// The branch currently named by the checkout's `HEAD`, or `None` outside a
/// git repository or on a detached `HEAD`.
pub fn read_head(root: &Path) -> Option<String> {
    let gitdir = git_dir(root)?;
    let head = std::fs::read_to_string(gitdir.join("HEAD")).ok()?;
    Some(
        head.strip_prefix("ref: refs/heads/")?
            .trim_end()
            .to_string(),
    )
}

/// The main checkout of the repository holding `dir`, or `dir` outside one.
/// Read off `.git` rather than asked of git: it runs on every resolve.
pub fn main_root(dir: &Path) -> PathBuf {
    for here in dir.ancestors() {
        let git = here.join(".git");
        if git.is_dir() {
            return here.to_path_buf();
        }
        // A worktree's `.git` is a file naming `<main>/.git/worktrees/<name>`.
        if git.exists() {
            let main = git_dir(here)
                .and_then(|gitdir| gitdir.parent()?.parent()?.parent().map(Path::to_path_buf));
            return main.unwrap_or_else(|| here.to_path_buf());
        }
    }
    dir.to_path_buf()
}

/// The worktree `dir` sits in, or None in the repository's own checkout and
/// None outside a repository, where there is nothing to name.
pub fn current(dir: &Path) -> Option<String> {
    let here = dir.canonicalize().ok()?;
    let trees = list(&here).ok()?;
    holding(&trees, &here)
        .filter(|t| !t.main)
        .map(|t| t.name.clone())
}

/// The checkout `name` refers to, creating the worktree and the branch if they
/// are not there yet. Idempotent: running it twice means "go there".
pub fn enter(dir: &Path, name: &str) -> Result<Tree> {
    let name = vetted(name)?;
    let mut trees = list(dir)?;

    if let Some(i) = trees.iter().position(|t| t.name == name) {
        return Ok(trees.swap_remove(i));
    }

    // `home` hangs off the repository, not off whichever checkout asked,
    // so a worktree created from inside another is its sibling.
    let root = match trees.first() {
        Some(main) => main.path.clone(),
        None => bail!("not a git repository"),
    };
    ensure_excluded(&root);
    let path = home(&root).join(name);
    let target = path.to_string_lossy().into_owned();
    // An existing branch is checked out rather than re-created: `-b` on one
    // that exists fails, and asking twice means the same feature both times.
    let added = if branch_exists(dir, name)? {
        checked(dir, &["worktree", "add", &target, name])
    } else {
        checked(dir, &["worktree", "add", "-b", name, &target])
    };
    if let Err(e) = added {
        // Git speaks for the path it owns; an unregistered directory sitting
        // there is the one case worth naming ourselves.
        if path.exists() {
            bail!("{} exists but is not a registered worktree", path.display());
        }
        return Err(e);
    }
    // Read back rather than assembled here: one place decides what a checkout
    // is called and which branch it is on, and git canonicalizes the path.
    let found = list(dir)?
        .into_iter()
        .find(|t| t.name == name)
        .ok_or_else(|| {
            // Reached when git resolved the path elsewhere — a symlinked
            // worktrees directory does that. Left registered rather than adopted.
            anyhow::anyhow!(
                "git put the checkout somewhere other than {} — is its parent a symlink?",
                path.display()
            )
        })?;
    Ok(found)
}

/// First unused `wt-<n>` worktree/branch name beside the repository.
pub(crate) fn next_name(dir: &Path) -> Result<String> {
    let trees = list(dir)?;
    let Some(main) = trees.first() else {
        bail!("not a git repository");
    };
    let worktrees_dir = home(&main.path);
    let branches_out = checked(
        dir,
        &[
            "for-each-ref",
            "--format=%(refname:short)",
            "refs/heads/wt-*",
        ],
    )?;
    let branches: std::collections::HashSet<&str> = branches_out.lines().collect();
    for n in 1usize.. {
        let candidate = format!("wt-{n}");
        if !trees.iter().any(|t| t.name == candidate)
            && !branches.contains(candidate.as_str())
            && !worktrees_dir.join(&candidate).exists()
        {
            return Ok(candidate);
        }
    }
    unreachable!("unbounded integer range exhausted")
}

// A repository one level inside a temp dir, so the worktrees kept beside it
// land inside that dir too and go with it.
#[cfg(test)]
pub(crate) struct TestRepo {
    _dir: tempfile::TempDir,
    root: PathBuf,
}

#[cfg(test)]
impl TestRepo {
    pub(crate) fn path(&self) -> &Path {
        &self.root
    }
}

#[cfg(test)]
pub(crate) fn test_repo() -> TestRepo {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("repo");
    std::fs::create_dir(&root).unwrap();
    let at = root.as_path();
    checked(at, &["init", "-q", "--initial-branch=main", "."]).unwrap();
    checked(at, &["config", "user.email", "t@example.com"]).unwrap();
    checked(at, &["config", "user.name", "t"]).unwrap();
    std::fs::write(at.join("a.txt"), "hi").unwrap();
    checked(at, &["add", "-A"]).unwrap();
    checked(at, &["commit", "-qm", "init"]).unwrap();
    TestRepo { _dir: dir, root }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn repo() -> TestRepo {
        test_repo()
    }

    #[test]
    fn a_new_name_gets_a_branch_and_a_checkout() {
        let dir = repo();
        let tree = enter(dir.path(), "feature-one").unwrap();
        assert_eq!(tree.branch.as_deref(), Some("feature-one"));
        assert!(!tree.main);
        assert!(tree.path.join("a.txt").is_file());
        assert_eq!(tree.path, home(dir.path()).join("feature-one"));
    }

    // A worktree answering for itself would split the repository's team and
    // peers into two.
    #[test]
    fn a_worktree_and_a_subdirectory_answer_with_the_main_checkout() {
        let dir = repo();
        let tree = enter(dir.path(), "feature-one").unwrap();
        std::fs::create_dir(tree.path.join("sub")).unwrap();
        assert_eq!(main_root(&tree.path.join("sub")), dir.path());
        assert_eq!(main_root(dir.path()), dir.path());
        let outside = tempfile::tempdir().unwrap();
        assert_eq!(main_root(outside.path()), outside.path());
    }

    #[test]
    fn entering_the_same_name_twice_goes_back_to_it() {
        let dir = repo();
        let first = enter(dir.path(), "feature-one").unwrap();
        let again = enter(dir.path(), "feature-one").unwrap();
        assert_eq!(first.path, again.path);
        assert_eq!(again.branch.as_deref(), Some("feature-one"));
    }

    #[test]
    fn an_existing_branch_is_checked_out_rather_than_recreated() {
        let dir = repo();
        checked(dir.path(), &["branch", "already"]).unwrap();
        let tree = enter(dir.path(), "already").unwrap();
        assert_eq!(tree.branch.as_deref(), Some("already"));
    }

    #[test]
    fn the_main_checkout_leads_the_list_and_answers_to_its_directory_name() {
        let dir = repo();
        enter(dir.path(), "feature-one").unwrap();
        let trees = list(dir.path()).unwrap();
        assert_eq!(trees.len(), 2);
        assert!(trees[0].main);
        assert_eq!(
            trees[0].name,
            dir.path().file_name().unwrap().to_string_lossy()
        );
        assert_eq!(trees[0].branch.as_deref(), Some("main"));
        assert_eq!(trees[1].name, "feature-one");
    }

    #[test]
    fn a_nested_name_keeps_both_halves() {
        let dir = repo();
        let tree = enter(dir.path(), "feat/one").unwrap();
        assert_eq!(tree.path, home(dir.path()).join("feat/one"));
        assert_eq!(tree.branch.as_deref(), Some("feat/one"));
        let trees = list(dir.path()).unwrap();
        assert!(trees.iter().any(|t| t.name == "feat/one"));
    }

    #[test]
    fn a_worktree_reaches_the_main_checkout_and_its_siblings() {
        let dir = repo();
        let inside = enter(dir.path(), "feature-one").unwrap();
        // From within a worktree the main checkout is still the first listed,
        // which is what lets `/session worktree <repo>` get back out.
        let trees = list(&inside.path).unwrap();
        assert_eq!(trees.len(), 2);
        assert_eq!(trees[0].path, dir.path().canonicalize().unwrap());
        assert!(trees[0].main);
    }

    // Deleted from the shell (not git), it stays registered as `prunable`
    // until `worktree prune` runs; listing it would offer a dead directory.
    #[test]
    fn a_checkout_deleted_behind_gits_back_stops_being_listed() {
        let dir = repo();
        enter(dir.path(), "fix-1").unwrap();
        let gone = enter(dir.path(), "fix-2").unwrap();
        assert_eq!(list(dir.path()).unwrap().len(), 3);

        std::fs::remove_dir_all(&gone.path).expect("the directory goes");
        let trees = list(dir.path()).unwrap();
        assert_eq!(
            trees.len(),
            2,
            "{:?}",
            trees.iter().map(|t| &t.name).collect::<Vec<_>>()
        );
        assert!(!trees.iter().any(|t| t.name == "fix-2"));
        // The one beside it is untouched, and the main checkout still leads.
        assert!(trees[0].main);
        assert!(trees.iter().any(|t| t.name == "fix-1"));
    }

    #[test]
    fn a_worktree_lives_under_dot_pi_in_the_repository() {
        let dir = repo();
        let tree = enter(dir.path(), "one").unwrap();
        assert!(tree.path.starts_with(dir.path()), "{}", tree.path.display());
        assert_eq!(
            tree.path.parent(),
            Some(dir.path().join(".pi").join("worktrees").as_path())
        );
        let status = checked(dir.path(), &["status", "--short"]).unwrap();
        assert!(
            status.is_empty(),
            "worktree should be git-ignored: {status}"
        );
    }

    #[test]
    fn a_checkout_made_elsewhere_answers_to_its_directory_name() {
        // By hand, or where an older pi kept them: still reached by a word.
        let dir = repo();
        let old = dir.path().join(".worktrees/legacy");
        let target = old.to_string_lossy().into_owned();
        checked(dir.path(), &["worktree", "add", "-b", "legacy", &target]).unwrap();
        let tree = enter(dir.path(), "legacy").unwrap();
        assert_eq!(tree.path, old);
    }

    #[test]
    fn a_worktree_created_from_inside_another_is_its_sibling() {
        // Not nested under the one it was asked from: `home` hangs off the
        // repository, and asking from anywhere in it means the same place.
        let dir = repo();
        let first = enter(dir.path(), "one").unwrap();
        let second = enter(&first.path, "two").unwrap();
        assert_eq!(second.path.parent(), first.path.parent());
        assert_eq!(list(dir.path()).unwrap().len(), 3);
    }

    #[test]
    fn a_branch_another_worktree_holds_is_refused_by_git() {
        // Git will not check one branch out twice, and the reason it gives is
        // better than anything this could say for it.
        let dir = repo();
        enter(dir.path(), "one").unwrap();
        checked(dir.path(), &["worktree", "add", "--detach", "elsewhere"]).unwrap();
        std::fs::remove_dir_all(home(dir.path()).join("one")).unwrap();
        checked(dir.path(), &["worktree", "prune"]).unwrap();
        checked(dir.path(), &["-C", "elsewhere", "checkout", "-q", "one"]).unwrap();
        assert!(enter(dir.path(), "one").is_err());
    }

    // Containment by whole components: a sibling whose name starts the same
    // is not inside, and a checkout holds its own root.
    #[test]
    fn a_checkout_holds_its_root_and_never_a_sibling() {
        let tree = Tree {
            path: PathBuf::from("/repo/work"),
            name: "work".into(),
            branch: None,
            main: false,
        };
        assert!(tree.holds(Path::new("/repo/work")));
        assert!(tree.holds(Path::new("/repo/work/src/deep")));
        assert!(!tree.holds(Path::new("/repo/working")));
        assert!(!tree.holds(Path::new("/repo")));
    }

    #[test]
    fn a_subdirectory_is_held_by_the_checkout_it_is_in() {
        let dir = repo();
        let tree = enter(dir.path(), "one").unwrap();
        let deep = tree.path.join("crates/pi");
        std::fs::create_dir_all(&deep).unwrap();
        let trees = list(dir.path()).unwrap();
        // Equality would miss: the run is below the checkout's root.
        let held = holding(&trees, &deep).expect("a checkout holds it");
        assert_eq!(held.name, "one");
        assert_eq!(current(&deep).as_deref(), Some("one"));
        assert_eq!(current(dir.path()), None, "the main checkout names nothing");
    }

    #[test]
    fn a_name_that_would_leave_the_worktrees_directory_is_refused() {
        let dir = repo();
        for bad in ["", "..", "../escape", "/etc", "a//b", "-b", "a b", "a;rm"] {
            assert!(enter(dir.path(), bad).is_err(), "accepted `{bad}`");
        }
    }

    #[test]
    fn a_directory_in_the_way_is_reported_rather_than_entered() {
        let dir = repo();
        let squatting = home(dir.path()).join("taken");
        std::fs::create_dir_all(&squatting).unwrap();
        // A file inside makes it something git would have to displace; an
        // empty directory it would simply take over in place.
        std::fs::write(squatting.join("keep"), b"").unwrap();
        assert!(enter(dir.path(), "taken").is_err());
    }
}
