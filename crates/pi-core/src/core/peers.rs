//! The `peers` tool: the teammates of this pi team and the standalone pi
//! instances on this machine, so a model can name one instead of guessing.

use async_trait::async_trait;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tool::{Ctx, Tier, Tool, ToolError, ToolOutput};

use super::team::{TeamBridge, TeamRequest, TeamSnapshot};
use super::worktree;
use crate::driver::services;

#[derive(Default)]
pub struct Peers {
    bridge: Option<TeamBridge>,
}

impl Peers {
    pub const NAME: &'static str = "peers";

    pub(crate) fn with_bridge(bridge: Option<TeamBridge>) -> Self {
        Self { bridge }
    }
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|since| since.as_secs())
        .unwrap_or_default()
}

/// Ask the host loop for this team's members; `None` without a hosted team.
async fn team_snapshot(bridge: &Option<TeamBridge>, caller: Option<&str>) -> Option<TeamSnapshot> {
    let (bridge, caller) = (bridge.as_ref()?, caller?);
    let (tx, rx) = tokio::sync::oneshot::channel();
    bridge
        .0
        .send(TeamRequest::Peers {
            caller_session: caller.to_string(),
            reply: tx,
        })
        .ok()?;
    rx.await.ok()
}

/// A peer is external when it is neither a session of this team nor an internal
/// teammate of another one.
fn is_external_peer(peer: &services::Peer, local: &HashSet<&str>) -> bool {
    !local.contains(peer.session.as_str()) && peer.is_external_root()
}

fn format_external_section(heading: String, peers: &[&services::Peer], now: u64) -> String {
    let rows: Vec<String> = peers
        .iter()
        .map(|peer| format_external_peer(peer, now))
        .collect();
    format!("{heading}:\n{}", rows.join("\n"))
}

fn format_team_section(snapshot: &TeamSnapshot) -> String {
    let mut lines = Vec::new();
    for member in &snapshot.members {
        let who = member
            .role
            .as_deref()
            .map_or_else(|| member.session.clone(), |role| format!("@{role}"));
        let branch =
            worktree::read_head(&member.workspace).map_or_else(String::new, |b| format!(" ({b})"));
        let mut tags = vec![member.state];
        if member.is_self {
            tags.push("this session");
        }
        lines.push(format!(
            "{} ({}) on {}{} [{}]",
            who,
            member.session,
            member.workspace.display(),
            branch,
            tags.join(", "),
        ));
    }
    if !snapshot.presets.is_empty() {
        let presets: Vec<String> = snapshot
            .presets
            .iter()
            .map(|p| format!("@{} ({})", p.name, p.description))
            .collect();
        lines.push(format!(
            "Available presets to summon: {}",
            presets.join("; ")
        ));
    }
    format!(
        "This team ({} active):\n{}",
        snapshot.members.len(),
        lines.join("\n")
    )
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

fn format_external_peer(peer: &services::Peer, now: u64) -> String {
    let age = llm::figures::elapsed(Duration::from_secs(now.saturating_sub(peer.started)));
    let on = peer.workspace.display();
    let mut marks: Vec<String> = Vec::new();
    if !peer.role.is_empty() {
        marks.push(format!("@{}", peer.role));
    }
    if peer.focused {
        marks.push("focused".to_string());
    }
    if peer.waiting {
        marks.push("waiting".to_string());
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
        "List teammates in the current pi team and other standalone pi instances \
         running on this machine.\n\n\
         Use handoff when available to assign a follow-up to an open local teammate. \
         Writing @role in a reply only shares text. Other pi instances cannot receive handoffs."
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
        let mine = ctx.session().map(str::to_string);
        let my_repo = worktree::main_root(ctx.workspace.root());
        let team = team_snapshot(&self.bridge, mine.as_deref()).await;
        let peers = tokio::task::spawn_blocking(services::peers)
            .await
            .map_err(|why| ToolError::Invalid(format!("reading peers failed: {why}")))?;

        let local_ids: HashSet<&str> = team
            .as_ref()
            .map(|snap| snap.members.iter().map(|m| m.session.as_str()).collect())
            .unwrap_or_else(|| mine.iter().map(String::as_str).collect());
        let external: Vec<&services::Peer> = peers
            .iter()
            .filter(|peer| is_external_peer(peer, &local_ids))
            .collect();

        let mut sections = Vec::new();
        if let Some(snap) = &team {
            sections.push(format_team_section(snap));
        }

        let now = now_secs();
        let (same_repo, other_ws): (Vec<&services::Peer>, Vec<&services::Peer>) = external
            .into_iter()
            .partition(|peer| worktree::main_root(&peer.workspace) == my_repo);
        for (scope, group) in [
            ("in this repository", same_repo),
            ("in other workspaces", other_ws),
        ] {
            if group.is_empty() {
                continue;
            }
            sections.push(format_external_section(
                format!(
                    "Other pi instances {scope} ({}, another pi on this machine)",
                    group.len()
                ),
                &group,
                now,
            ));
        }

        if sections.is_empty() {
            return Ok(ToolOutput::text(
                "No teammates in this team and no other pi instances running on this machine.",
            ));
        }
        Ok(ToolOutput::text(sections.join("\n\n")))
    }
}

impl super::Core {
    /// Human-facing team overview for `/peers`: sessions in this pi plus external
    /// live peers in the same repository.
    pub(super) fn peers_listing(&self) -> pi_store::listing::Listing {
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
            let in_team = self.team.contains(session.id());
            let label = peer_label(mark, role.as_deref(), session.id());
            let state = self.session_state(session);
            let state = if !in_team {
                format!("detached,{state}")
            } else {
                state.to_owned()
            };
            let known_repo = (i == front).then_some(my_repo.as_path());
            let where_at = location_for(session.root(), known_repo);
            let branch = worktree::read_head(session.root()).unwrap_or_default();
            rows.push(Row::new([label, state, where_at, branch]));
        }

        let mut other_workspaces = 0usize;
        for peer in &all_peers {
            if !is_external_peer(peer, &local_ids) {
                continue;
            }
            if worktree::main_root(&peer.workspace) != my_repo {
                other_workspaces += 1;
                continue;
            }
            let mut state = String::from("external");
            if !peer.role.is_empty() {
                state.push_str(&format!(",@{}", peer.role));
            }
            if peer.waiting {
                state.push_str(",asking");
            }
            if peer.focused {
                state.push_str(",focused");
            }
            let where_at = location_for(&peer.workspace, Some(&my_repo));
            let age = llm::figures::elapsed(Duration::from_secs(now.saturating_sub(peer.started)));
            rows.push(Row::new([
                format!("  {}", peer.session),
                state,
                where_at,
                format!("up {age}"),
            ]));
        }

        if other_workspaces > 0 {
            rows.push(Row::new([format!(
                "{other_workspaces} external pi instance(s) in other workspaces"
            )]));
        }
        Listing::of(rows)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn peer(session: &str, teammate: bool) -> services::Peer {
        services::Peer {
            session: session.into(),
            workspace: std::path::PathBuf::from("/repo"),
            started: 0,
            role: String::new(),
            teammate,
            focused: false,
            seen: 0,
            waiting: false,
        }
    }

    #[test]
    fn another_pis_chats_are_external_but_its_teammates_are_not() {
        let local = HashSet::from(["local"]);
        assert!(is_external_peer(&peer("other-chat", false), &local));
        assert!(!is_external_peer(&peer("other-teammate", true), &local));
        assert!(!is_external_peer(&peer("local", false), &local));
    }
}
