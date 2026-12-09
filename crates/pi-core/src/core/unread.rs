//! The `unread` tool: the team-feed entries this session has not read yet,
//! whole — the wake summary clips each one to a preview line.

use async_trait::async_trait;
use serde_json::{Value, json};

use tool::{Ctx, Tier, Tool, ToolError, ToolOutput};

use super::team::{TeamBridge, TeamRequest};

#[derive(Default)]
pub struct Unread {
    bridge: Option<TeamBridge>,
}

impl Unread {
    pub const NAME: &'static str = "unread";

    pub(crate) fn with_bridge(bridge: Option<TeamBridge>) -> Self {
        Self { bridge }
    }
}

#[async_trait]
impl Tool for Unread {
    fn name(&self) -> &str {
        Self::NAME
    }

    fn description(&self) -> &str {
        "Return this session's unread team-feed messages in full. The wake \
         summary clips each message to one line; use this when a summary was \
         cut short or a message's whole text matters. Reading does not mark \
         the messages seen."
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
        let Some((bridge, session)) = self.bridge.as_ref().zip(ctx.session()) else {
            return Ok(ToolOutput::text("no team feed here".to_string()));
        };
        let (tx, rx) = tokio::sync::oneshot::channel();
        bridge
            .0
            .send(TeamRequest::Unread {
                caller_session: session.to_string(),
                reply: tx,
            })
            .map_err(|why| ToolError::Invalid(format!("the team feed is closed: {why}")))?;
        let said = rx
            .await
            .map_err(|why| ToolError::Invalid(format!("the team feed never answered: {why}")))?
            .unwrap_or_else(|| "Nothing unread on the team feed.".to_string());
        Ok(ToolOutput::text(said))
    }
}
