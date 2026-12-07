//! The `peers` tool: every pi session running on this machine, so a model can
//! name another one instead of guessing that it is alone.

use async_trait::async_trait;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tool::{Ctx, Tier, Tool, ToolError, ToolOutput};

use super::worktree;
use crate::driver::services;

pub struct Peers;

impl Peers {
    pub const NAME: &'static str = "peers";
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|since| since.as_secs())
        .unwrap_or_default()
}

fn format_section(
    heading: String,
    peers: &[&services::Peer],
    mine: Option<&str>,
    master: Option<&str>,
    now: u64,
) -> String {
    let rows: Vec<String> = peers
        .iter()
        .map(|peer| format_peer(peer, mine, master, now))
        .collect();
    format!("{heading}:\n{}", rows.join("\n"))
}

fn peer_label(mark: &str, role: Option<&str>, id: &str) -> String {
    match role.filter(|r| !r.is_empty()) {
        Some(role) => format!("{mark} @{role}"),
        None => format!("{mark} {id}"),
    }
}

fn location_label(dir: &Path, trees: &[worktree::Tree]) -> String {
    dir.canonicalize()
        .ok()
        .and_then(|here| worktree::holding(trees, &here))
        .filter(|t| !t.main)
        .map(|t| t.name.clone())
        .unwrap_or_else(|| {
            dir.file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| dir.display().to_string())
        })
}

fn format_peer(
    peer: &services::Peer,
    mine: Option<&str>,
    master: Option<&str>,
    now: u64,
) -> String {
    let age = llm::figures::elapsed(Duration::from_secs(now.saturating_sub(peer.started)));
    let on = peer.workspace.display();
    let mut marks: Vec<String> = Vec::new();
    // `@` keeps a role named `master` apart from the master mark.
    if !peer.role.is_empty() {
        marks.push(format!("@{}", peer.role));
    }
    if mine == Some(peer.session.as_str()) {
        marks.push("this session".to_string());
    }
    if peer.focused {
        marks.push("focused".to_string());
    }
    if peer.waiting {
        marks.push("waiting".to_string());
    }
    if master == Some(peer.session.as_str()) {
        marks.push("master".to_string());
    }
    let marks = match marks.is_empty() {
        true => String::new(),
        false => format!(" ({})", marks.join(", ")),
    };
    format!("{} {}{} up {}", peer.session, on, marks, age)
}

#[async_trait]
impl Tool for Peers {
    fn name(&self) -> &str {
        Self::NAME
    }

    fn description(&self) -> &str {
        "List every pi session running on this machine, grouped by this \
         repository vs other workspaces: its session id, workspace, role, \
         presence/waiting flags, and uptime. Marks the current session and \
         this repo's master.\n\n\
         Use it before naming another session: an id guessed from memory is \
         not a session, and the list is presence, not history — a session that \
         closed is gone."
    }

    fn schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {},
            "additionalProperties": false,
        })
    }

    fn tier(&self) -> Tier {
        Tier::Read
    }

    async fn execute(&self, _args: Value, ctx: &Ctx) -> Result<ToolOutput, ToolError> {
        let mine = ctx.session();
        let my_repo = worktree::main_root(ctx.workspace.root());
        let peers = tokio::task::spawn_blocking(services::peers)
            .await
            .map_err(|why| ToolError::Invalid(format!("reading peers failed: {why}")))?;
        if peers.is_empty() {
            return Ok(ToolOutput::text(
                "No pi session holds a socket on this machine.",
            ));
        }
        let now = now_secs();
        let (local, remote): (Vec<&services::Peer>, Vec<&services::Peer>) = peers
            .iter()
            .partition(|peer| worktree::main_root(&peer.workspace) == my_repo);
        // The master is the session in this repository the person spoke to last;
        // focus only breaks a tie.
        let master = local
            .iter()
            .copied()
            .filter(|peer| peer.seen > 0 || peer.focused)
            .max_by_key(|peer| (peer.seen, peer.focused))
            .map(|peer| peer.session.as_str());

        let mut sections = Vec::new();
        if !local.is_empty() {
            sections.push(format_section(
                format!(
                    "This repository ({}, {} session(s))",
                    my_repo.display(),
                    local.len()
                ),
                &local,
                mine,
                master,
                now,
            ));
        }
        if !remote.is_empty() {
            sections.push(format_section(
                format!("Other workspaces ({} session(s))", remote.len()),
                &remote,
                mine,
                None,
                now,
            ));
        }
        Ok(ToolOutput::text(format!(
            "{} session(s) on this machine, oldest first:\n{}",
            peers.len(),
            sections.join("\n\n")
        )))
    }
}

impl super::Core {
    /// Human-facing team overview for `/peers`: sessions in this pi plus external
    /// live peers in the same repository.
    pub(super) fn peers_listing(&self) -> pi_store::listing::Listing {
        use crate::core::session::Run;
        use pi_store::listing::{Listing, Row};

        let my_repo = worktree::main_root(self.session().root());
        let front = self.sessions.front();
        let all_peers = services::peers();
        let now = now_secs();
        let mut trees_by_repo: HashMap<PathBuf, Vec<worktree::Tree>> = HashMap::new();
        let mut location_for = |dir: &Path, known_repo: Option<&Path>| {
            let repo = known_repo
                .map(Path::to_path_buf)
                .unwrap_or_else(|| worktree::main_root(dir));
            let trees = trees_by_repo
                .entry(repo)
                .or_insert_with(|| worktree::list(dir).unwrap_or_default());
            location_label(dir, trees)
        };

        let mut rows = Vec::new();
        let mut local_ids = HashSet::with_capacity(self.sessions.len());
        for (i, session) in self.sessions.iter().enumerate() {
            local_ids.insert(session.id());
            let mark = if i == front { "*" } else { " " };
            let role = session.role();
            let label = peer_label(mark, role.as_deref(), session.id());
            let asking = self.executions.as_ref().is_some_and(|table| {
                table.has_questions_for(session.root(), session.ctx().session())
            });
            let state = if asking {
                "asking"
            } else {
                match session.run() {
                    Run::Running { .. } => "working",
                    Run::Ended { ok: true, .. } => "done",
                    Run::Ended { ok: false, .. } => "failed",
                    Run::Idle => "idle",
                }
            };
            let known_repo = (i == front).then_some(my_repo.as_path());
            let where_at = location_for(session.root(), known_repo);
            rows.push(Row::new([
                label,
                state.to_string(),
                where_at,
                session.id().to_string(),
            ]));
        }

        let mut other_workspaces = 0usize;
        for peer in &all_peers {
            if local_ids.contains(peer.session.as_str()) {
                continue;
            }
            if worktree::main_root(&peer.workspace) != my_repo {
                other_workspaces += 1;
                continue;
            }
            let label = peer_label(" ", Some(&peer.role), &peer.session);
            let mut flags = Vec::new();
            if peer.waiting {
                flags.push("asking");
            }
            if peer.focused {
                flags.push("focused");
            }
            let state = if flags.is_empty() {
                "peer".to_string()
            } else {
                flags.join(",")
            };
            let where_at = location_for(&peer.workspace, Some(&my_repo));
            let age = llm::figures::elapsed(Duration::from_secs(now.saturating_sub(peer.started)));
            rows.push(Row::new([label, state, where_at, format!("up {age}")]));
        }

        if other_workspaces > 0 {
            rows.push(Row::new([format!(
                "{other_workspaces} peer session(s) in other workspaces"
            )]));
        }
        Listing::of(rows)
    }
}
