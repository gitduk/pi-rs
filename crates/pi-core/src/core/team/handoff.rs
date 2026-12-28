//! A model can propose work only for open members of its current team.
//! The host releases each proposal when the originating turn succeeds.

use super::{TeamBridge, TeamRequest, scheduling::Handoff};
use crate::core::{Core, resolve::Resolved};
use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};
use std::sync::Arc;
use tool::{Ctx, Tier, Tool, ToolError, ToolOutput};

/// Keep the issuing agent's limits even if its session is reconfigured
/// while the tool is running or its proposal is waiting.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct HandoffLimits {
    pub(super) ceiling: Tier,
    pub(super) tools: Option<Vec<String>>,
}

impl HandoffLimits {
    pub(crate) fn permits(&self, target: &Resolved) -> bool {
        target.ceiling.under(self.ceiling)
            && self.tools.as_ref().is_none_or(|allowed| {
                target
                    .role_tools
                    .as_ref()
                    .is_some_and(|tools| tools.iter().all(|name| allowed.contains(name)))
            })
    }
}

pub(in crate::core) struct HandoffTool {
    bridge: TeamBridge,
    limits: Arc<HandoffLimits>,
}

impl HandoffTool {
    pub(in crate::core) fn new(bridge: TeamBridge, source: &Resolved) -> Self {
        Self {
            bridge,
            limits: Arc::new(HandoffLimits {
                ceiling: source.ceiling,
                tools: source.role_tools.clone(),
            }),
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Args {
    task: String,
    role: Option<String>,
    candidates: Option<Vec<String>>,
}

#[async_trait]
impl Tool for HandoffTool {
    fn name(&self) -> &'static str {
        "handoff"
    }

    fn description(&self) -> &'static str {
        "Propose a public follow-up after this team turn succeeds. Check peers for open roles. \
         Give a concrete task and either one role for direct delivery or alternative candidates \
         for the director to choose one. Broader permissions require the person to assign the task. \
         Use separate calls only for independent tasks. Do not delegate to yourself, repeat a \
         request or hand off completed work. Finish your turn after proposing the work."
    }

    fn schema(&self) -> Value {
        json!({
            "type":"object",
            "properties":{
                "task":{"type":"string","minLength":1,"description":"Self-contained next action, context and expected result."},
                "role":{"type":"string","description":"One open teammate to take this task."},
                "candidates":{"type":"array","items":{"type":"string"},"description":"Alternative open roles for a single task. An empty list asks the person to assign it."}
            },
            "required":["task"],
            "additionalProperties":false
        })
    }

    fn tier(&self) -> Tier {
        Tier::Read
    }

    async fn execute(&self, args: Value, ctx: &Ctx) -> Result<ToolOutput, ToolError> {
        let args: Args = tool::parse_args(args).map_err(|e| ToolError::Invalid(e.to_string()))?;
        let roles = match (args.role, args.candidates) {
            (Some(role), None) => vec![role],
            (None, candidates) => candidates.unwrap_or_default(),
            _ => {
                return Err(ToolError::Invalid(
                    "provide role or candidates, not both".into(),
                ));
            }
        };
        if ctx.cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }
        let request = ctx
            .request()
            .ok_or_else(|| ToolError::Invalid("no active team turn".into()))?;
        let (reply, result) = tokio::sync::oneshot::channel();
        self.bridge
            .0
            .send(TeamRequest::Handoff {
                caller: request.session().as_str().to_owned(),
                call: request.id().clone(),
                limits: self.limits.clone(),
                roles,
                task: args.task,
                reply,
            })
            .map_err(|_| ToolError::Invalid("team host closed".into()))?;
        result
            .await
            .map_err(|_| ToolError::Invalid("team host closed".into()))?
            .map_err(ToolError::Invalid)?;
        Ok(ToolOutput::text(
            "Handoff proposed. Finish this turn to release it. Do not wait for a reply.",
        ))
    }
}

impl Core {
    pub(super) fn propose_handoff(
        &mut self,
        caller: &str,
        call: &message::MessageId,
        limits: Arc<HandoffLimits>,
        roles: Vec<String>,
        task: String,
    ) -> Result<(), String> {
        self.team_store.ensure_writable()?;
        let request = self
            .team
            .schedule
            .run_for(caller)
            .ok_or("handoff requires a team turn")?;
        let from = self.team.sender_for(caller).ok_or("sender left the team")?;
        let source = self
            .sessions
            .iter()
            .find(|s| s.id() == caller)
            .ok_or("sender session closed")?;
        if !source
            .messages()
            .owns_team_call(call, self.team.schedule.instruction)
        {
            return Err("handoff belongs to an earlier instruction or a closed turn".into());
        }
        let task = task.trim();
        if task.is_empty() {
            return Err("handoff requires a task".into());
        }
        let mut candidates = Vec::new();
        for raw in roles {
            let role = raw.trim();
            let role = role.strip_prefix('@').unwrap_or(role);
            let member = self
                .team
                .member(role)
                .filter(|m| self.sessions.iter().any(|s| s.id() == m.session))
                .ok_or_else(|| format!("@{role} is not an open teammate"))?;
            if member.session == caller {
                return Err("cannot hand off to yourself".into());
            }
            candidates.push(member);
        }
        candidates.sort_by(|a, b| a.role.cmp(&b.role));
        candidates.dedup();
        let redact = source.team_redactor();
        self.team.schedule.propose(
            request,
            Handoff {
                from,
                limits,
                task: redact(task),
                candidates: candidates.into_iter().cloned().collect(),
            },
        )
    }
}
