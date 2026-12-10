//! The `unread` tool: the team-feed entries this session has not read yet,
//! whole and a page at a time — the wake summary keeps only the newest.

use async_trait::async_trait;
use serde_json::{Value, json};

use tool::{Ctx, Tier, Tool, ToolError, ToolOutput};

use super::team::{self, TeamBridge, TeamRequest};

/// The smallest page the tool takes, so a stray `limit` cannot ask for a
/// sliver of a line.
const MIN_PAGE_BYTES: usize = 1_000;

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

// Absent, empty and null all mean "the newest page"; anything else must be a
// seq, so a mistyped argument cannot silently page the wrong way.
fn page_before(args: &Value) -> Result<Option<u64>, ToolError> {
    match args.get("before").filter(|value| !value.is_null()) {
        None => Ok(None),
        Some(value) => value
            .as_u64()
            .filter(|seq| *seq >= 1)
            .map(Some)
            .ok_or_else(|| {
                ToolError::Invalid("`before` is a team-feed seq: a whole number, 1 or more".into())
            }),
    }
}

fn page_bytes(args: &Value) -> Result<usize, ToolError> {
    let Some(value) = args.get("limit").filter(|value| !value.is_null()) else {
        return Ok(team::UNREAD_LIMIT_BYTES);
    };
    let bytes = value
        .as_u64()
        .filter(|bytes| (*bytes as usize) <= team::UNREAD_LIMIT_BYTES)
        .filter(|bytes| *bytes as usize >= MIN_PAGE_BYTES)
        .ok_or_else(|| {
            ToolError::Invalid(format!(
                "`limit` is {MIN_PAGE_BYTES} to {} bytes",
                team::UNREAD_LIMIT_BYTES
            ))
        })?;
    Ok(bytes as usize)
}

#[async_trait]
impl Tool for Unread {
    fn name(&self) -> &str {
        Self::NAME
    }

    fn description(&self) -> &str {
        "Return this session's unread team-feed messages in full, a page at a \
         time: the newest page first, each page in feed order. The wake summary \
         keeps only the newest entries and says how many it left, with the \
         `before` that reaches them. Reading does not mark the messages seen."
    }

    fn schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "before": {
                    "type": "integer",
                    "minimum": 1,
                    "description": "Return the entries older than this seq — the \
                                    `before=` a summary or the last page ended with. \
                                    Omit for the newest page."
                },
                "limit": {
                    "type": "integer",
                    "minimum": MIN_PAGE_BYTES,
                    "maximum": team::UNREAD_LIMIT_BYTES,
                    "description": format!(
                        "Byte budget for this page, {MIN_PAGE_BYTES} to {} (the default).",
                        team::UNREAD_LIMIT_BYTES
                    )
                }
            },
            "additionalProperties": false,
        })
    }

    fn tier(&self) -> Tier {
        Tier::Read
    }

    async fn execute(&self, args: Value, ctx: &Ctx) -> Result<ToolOutput, ToolError> {
        let Some((bridge, session)) = self.bridge.as_ref().zip(ctx.session()) else {
            return Ok(ToolOutput::text("no team feed here".to_string()));
        };
        let before = page_before(&args)?;
        let limit = page_bytes(&args)?;
        let (tx, rx) = tokio::sync::oneshot::channel();
        bridge
            .0
            .send(TeamRequest::Unread {
                caller_session: session.to_string(),
                before,
                limit,
                reply: tx,
            })
            .map_err(|why| ToolError::Invalid(format!("the team feed is closed: {why}")))?;
        let said = rx
            .await
            .map_err(|why| ToolError::Invalid(format!("the team feed never answered: {why}")))?
            .unwrap_or_else(|| {
                if before.is_some() {
                    "Nothing older than that on the team feed.".to_string()
                } else {
                    "Nothing unread on the team feed.".to_string()
                }
            });
        Ok(ToolOutput::text(said))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // A mistyped page must not quietly become the newest one: the model would
    // think it paged back and read the same entries again.
    #[test]
    fn a_page_argument_that_is_not_a_seq_is_refused() {
        for wrong in [
            json!({"before": "4"}),
            json!({"before": 0}),
            json!({"before": 4.5}),
        ] {
            assert!(page_before(&wrong).is_err(), "{wrong}");
        }
        assert_eq!(page_before(&json!({})).unwrap(), None);
        assert_eq!(page_before(&json!({"before": 4})).unwrap(), Some(4));

        for wrong in [
            json!({"limit": 999}),
            json!({"limit": 64_001}),
            json!({"limit": "8000"}),
        ] {
            assert!(page_bytes(&wrong).is_err(), "{wrong}");
        }
        assert_eq!(page_bytes(&json!({})).unwrap(), team::UNREAD_LIMIT_BYTES);
        assert_eq!(page_bytes(&json!({"limit": 8_000})).unwrap(), 8_000);
    }
}
