//! The `peers` tool: every pi session running on this machine, so a model can
//! name another one instead of guessing that it is alone.

use async_trait::async_trait;
use serde_json::{Value, json};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tool::{Ctx, Tier, Tool, ToolError, ToolOutput};

use crate::driver::services;

pub struct Peers;

impl Peers {
    pub const NAME: &'static str = "peers";
}

#[async_trait]
impl Tool for Peers {
    fn name(&self) -> &str {
        Self::NAME
    }

    fn description(&self) -> &str {
        "List every pi session running on this machine: its session id, the \
         workspace it is open on, and how long it has been up. Mark the one \
         this call runs in.\n\n\
         Use it before naming another session: an id guessed from memory is \
         not a session, and the list is presence, not history — a session that \
         closed is gone. The machine is the whole boundary: sessions in other \
         workspaces appear too."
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
        let peers = tokio::task::spawn_blocking(services::peers)
            .await
            .map_err(|why| ToolError::Invalid(format!("reading peers failed: {why}")))?;
        if peers.is_empty() {
            return Ok(ToolOutput::text(
                "No pi session holds a socket on this machine.",
            ));
        }
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|since| since.as_secs())
            .unwrap_or_default();
        // The master is the session the person spoke to last; focus only breaks
        // a tie. A window that kept its focus report through a kill would
        // otherwise hold the title without anyone watching it.
        let master = peers
            .iter()
            .max_by_key(|peer| (peer.seen, peer.focused))
            .map(|peer| peer.session.as_str());
        let rows: Vec<String> = peers
            .iter()
            .map(|peer| {
                let age =
                    llm::figures::elapsed(Duration::from_secs(now.saturating_sub(peer.started)));
                let on = peer.workspace.display();
                let mut marks: Vec<String> = Vec::new();
                // `@` keeps a role named `master` apart from the master mark.
                if !peer.role.is_empty() {
                    marks.push(format!("@{}", peer.role));
                }
                if mine.as_deref() == Some(peer.session.as_str()) {
                    marks.push("this session".to_string());
                }
                if peer.focused {
                    marks.push("focused".to_string());
                }
                if master == Some(peer.session.as_str()) {
                    marks.push("master".to_string());
                }
                let marks = match marks.is_empty() {
                    true => String::new(),
                    false => format!(" ({})", marks.join(", ")),
                };
                format!("{} {}{} up {}", peer.session, on, marks, age)
            })
            .collect();
        Ok(ToolOutput::text(format!(
            "{} session(s) on this machine, oldest first:\n{}",
            peers.len(),
            rows.join("\n")
        )))
    }
}
