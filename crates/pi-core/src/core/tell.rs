//! The `tell` tool: one notice passed to another pi session on this machine.

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};

use tool::{Ctx, Tier, Tool, ToolError, ToolOutput};

use crate::driver::services;

pub struct Tell;

impl Tell {
    pub const NAME: &'static str = "tell";
}

/// The session a `tell` names, and the role it named: an id that holds a
/// socket, or a role exactly one session answers to. A role two sessions
/// share is refused, not guessed at.
fn resolve(name: &str) -> Result<(String, Option<String>), String> {
    let peers = services::peers();
    if let Some(peer) = peers.iter().find(|peer| peer.session == name) {
        let role = (!peer.role.is_empty()).then(|| peer.role.clone());
        return Ok((peer.session.clone(), role));
    }
    let mut named: Vec<&services::Peer> = peers
        .iter()
        .filter(|peer| !peer.role.is_empty() && peer.role == name)
        .collect();
    match named.len() {
        0 => Err(format!(
            "no session is `{name}`: run `peers` for the ids and roles on this machine"
        )),
        1 => {
            let peer = named.remove(0);
            Ok((peer.session.clone(), Some(peer.role.clone())))
        }
        count => Err(format!(
            "role `{name}` names {count} sessions: {} — name one by id",
            named
                .iter()
                .map(|peer| peer.session.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        )),
    }
}

#[derive(Deserialize)]
struct Args {
    session: String,
    text: String,
    #[serde(default)]
    reply_to: Option<String>,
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
         running cannot be reached. Name the target with a role exactly one \
         session answers to, or with an id from `peers`: an id guessed from \
         memory is not a session.\n\n\
         A notice you receive names its sender as `source` and carries the \
         `event` it was filed under; to answer, `tell` back to that `source` \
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
            },
            "required": ["session", "text"],
            "additionalProperties": false,
        })
    }

    fn tier(&self) -> Tier {
        Tier::Write
    }

    async fn execute(&self, args: Value, ctx: &Ctx) -> Result<ToolOutput, ToolError> {
        let args: Args = tool::parse_args_hinted(
            args,
            "`tell` takes `session` (a role, or an id from `peers`), `text`, and optionally `reply_to`.",
        )?;
        let session = args.session.trim();
        let text = args.text.trim();
        if session.is_empty() {
            return Err(ToolError::Invalid("a tell needs a session id".into()));
        }
        if text.is_empty() {
            return Err(ToolError::Invalid("a tell needs text".into()));
        }
        let (target, role) = resolve(session).map_err(ToolError::Invalid)?;
        let source = ctx.session().unwrap_or("peer").to_string();
        let reason = format!("a line from session {source}");
        let handed = services::tell(
            &target,
            text,
            &source,
            &reason,
            args.reply_to.as_deref().map(str::trim),
        )
        .await
        .map_err(ToolError::Invalid)?;
        let dropped = match args.reply_to.as_deref().map(str::trim) {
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
        Ok(ToolOutput::text(format!(
            "notified {who} on {} as message {}. It sees event `{}`; a reply comes back \
             as a `tell` to {source} with `reply_to` set to that event.{dropped}",
            handed.workspace.display(),
            handed.message,
            handed.thread,
        )))
    }
}
