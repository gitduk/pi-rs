//! The `tell` tool and `/tell` plan: passing a notice to a teammate in this team
//! or to another pi session on this machine.

use crate::driver::services;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    pub session: String,
    pub role: Option<String>,
}

/// Resolved target list for a human `/tell` command, executed off the UI loop.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TellPlan {
    pub targets: Vec<Target>,
    pub text: String,
    pub source: String,
    pub reason: String,
}

fn target_of(peer: &services::Peer) -> Target {
    Target {
        session: peer.session.clone(),
        role: (!peer.role.is_empty()).then(|| peer.role.clone()),
    }
}

/// Resolve an external peer strictly by exact `peer.session` id so cross-process
/// messaging never collides on roles or `all` across independent `pi` teams.
pub(crate) fn resolve_external_session(id: &str) -> Result<Target, String> {
    pick_external(id, &services::peers())
}

fn pick_external(id: &str, peers: &[services::Peer]) -> Result<Target, String> {
    if id == "all" {
        return Err(
            "`all` only addresses teammates in this team; use an external session id from `peers` to reach another pi instance"
                .into(),
        );
    }
    if id.starts_with('@') {
        return Err(format!(
            "no active teammate or preset named {id} in this team"
        ));
    }
    peers
        .iter()
        .find(|peer| peer.session == id)
        .map(target_of)
        .ok_or_else(|| {
            format!(
                "no active teammate, preset, or external session id `{id}` — use `@role` for this team or run `peers` for external session ids"
            )
        })
}
