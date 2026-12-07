//! The `tell` tool and `/tell` plan: passing a notice to another pi session on this machine.

use std::path::Path;

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};

use tool::{Ctx, Tier, Tool, ToolError, ToolOutput};

use super::worktree;
use crate::driver::services;

pub struct Tell;

impl Tell {
    pub const NAME: &'static str = "tell";
}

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

fn pick_role(named: Vec<&services::Peer>, role: &str, scope: &str) -> Result<Target, String> {
    match named.len() {
        1 => Ok(target_of(named[0])),
        count => Err(format!(
            "role `{role}` names {count} sessions {scope}: {} — name one by id",
            named
                .iter()
                .map(|peer| peer.session.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        )),
    }
}

/// Resolve `name` (`all`, session id, or `@role`/`role`) prioritizing peers in `caller_repo`.
pub(crate) fn resolve_targets(
    name: &str,
    caller: Option<&str>,
    caller_repo: &Path,
    allow_all: bool,
) -> Result<(Vec<Target>, Option<String>), String> {
    let peers = services::peers();
    let mine = caller.and_then(|id| {
        peers
            .iter()
            .find(|peer| peer.session == id && !peer.role.is_empty())
            .map(|peer| peer.role.clone())
    });
    if allow_all && name == "all" {
        let targets: Vec<Target> = peers
            .iter()
            .filter(|peer| caller != Some(peer.session.as_str()))
            .filter(|peer| worktree::main_root(&peer.workspace) == caller_repo)
            .map(target_of)
            .collect();
        if targets.is_empty() {
            return Err("no other sessions are running in this repository".into());
        }
        return Ok((targets, mine));
    }
    if let Some(peer) = peers.iter().find(|peer| peer.session == name) {
        return Ok((vec![target_of(peer)], mine));
    }
    let role_name = name.strip_prefix('@').unwrap_or(name);
    let matching: Vec<&services::Peer> = peers
        .iter()
        .filter(|peer| !peer.role.is_empty() && peer.role == role_name)
        .collect();
    if matching.is_empty() {
        return Err(format!(
            "no session is `{name}`: run `peers` for the ids and roles on this machine"
        ));
    }
    let local: Vec<&services::Peer> = matching
        .iter()
        .copied()
        .filter(|peer| worktree::main_root(&peer.workspace) == caller_repo)
        .collect();
    let target = if local.is_empty() {
        pick_role(matching, role_name, "across other workspaces")?
    } else {
        pick_role(local, role_name, "in this repo")?
    };
    Ok((vec![target], mine))
}

fn default_expect_reply() -> bool {
    true
}

#[derive(Deserialize)]
struct Args {
    session: String,
    text: String,
    #[serde(default)]
    reply_to: Option<String>,
    #[serde(default = "default_expect_reply")]
    expect_reply: bool,
}

#[async_trait]
impl Tool for Tell {
    fn name(&self) -> &str {
        Self::NAME
    }

    fn description(&self) -> &str {
        "Notify another pi session on this machine, as an automatic \
         input that session's model reads on its next turn. The line is literal \
         text, never a command: it cannot run a shell there.\n\n\
         A notice is one-way — this call returns once the session has filed the \
         line, not when its model has answered, and a session that is not \
         running cannot be reached. Name the target with a role (matching the \
         same repository first) or with an id from `peers`: an id guessed from \
         memory is not a session.\n\n\
         Set `expect_reply: false` for one-way status updates or final handoffs \
         that need no acknowledgement. Never send a reply solely to acknowledge \
         receipt without new findings, a question, or a handoff.\n\n\
         A notice you receive names its sender as `source` and carries the \
         `event` it was filed under; when replying, `tell` back to that `source` \
         with `reply_to` set to that `event`. A reply names its own sender and \
         event the same way, so a thread is a chain of `reply_to` values."
    }

    fn schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "session": { "type": "string", "description": "The role to notify, or a session id from `peers`." },
                "text": { "type": "string", "description": "The line that session's model reads, in this session's voice." },
                "reply_to": { "type": "string", "description": "The `event` of the line this one answers, copied from the automatic input that carried it." },
                "expect_reply": { "type": "boolean", "description": "Whether the recipient should reply when finished. Set false for FYI/completion updates." },
            },
            "required": ["session", "text"],
            "additionalProperties": false,
        })
    }

    fn tier(&self) -> Tier {
        Tier::Read
    }

    async fn execute(&self, args: Value, ctx: &Ctx) -> Result<ToolOutput, ToolError> {
        let args: Args = tool::parse_args_hinted(
            args,
            "`tell` takes `session` (a role, or an id from `peers`), `text`, and optionally `reply_to` and `expect_reply`.",
        )?;
        let session = args.session.trim();
        let text = args.text.trim();
        if session.is_empty() {
            return Err(ToolError::Invalid("a tell needs a session id".into()));
        }
        if text.is_empty() {
            return Err(ToolError::Invalid("a tell needs text".into()));
        }
        let root = ctx.workspace.root().to_path_buf();
        let caller = ctx.session().map(str::to_string);
        let name = session.to_string();
        let (mut targets, mine) = tokio::task::spawn_blocking(move || {
            let caller_repo = worktree::main_root(&root);
            resolve_targets(&name, caller.as_deref(), &caller_repo, false)
        })
        .await
        .map_err(|e| ToolError::Invalid(format!("peer lookup failed: {e}")))?
        .map_err(ToolError::Invalid)?;
        let Target {
            session: target,
            role,
        } = targets.remove(0);
        let source = ctx.session().unwrap_or("peer").to_string();
        let base_reason = match mine {
            Some(my_role) => format!("from @{my_role}"),
            None => "from peer session".to_string(),
        };
        let reason = if args.expect_reply {
            base_reason
        } else {
            format!("{base_reason} (no reply)")
        };
        let reply_to = args.reply_to.as_deref().map(str::trim);
        let handed = services::tell(&target, text, &source, &reason, reply_to)
            .await
            .map_err(ToolError::Invalid)?;
        let dropped = match reply_to {
            Some(to) if !to.is_empty() && !handed.answered => {
                " That session speaks an older protocol, so `reply_to` was dropped."
            }
            _ => "",
        };
        // Whoever the caller named, the receipt says which role took it.
        let who = match role {
            Some(role) => format!("@{role} ({target})"),
            None => target.clone(),
        };
        let suffix = if args.expect_reply {
            format!(
                "It sees event `{}`; a reply comes back as a `tell` to {source} with `reply_to` set to that event.",
                handed.thread
            )
        } else {
            format!("Marked no reply needed (event `{}`).", handed.thread)
        };
        Ok(ToolOutput::text(format!(
            "notified {who} on {} as message {}. {suffix}{dropped}",
            handed.workspace.display(),
            handed.message,
        )))
    }
}
