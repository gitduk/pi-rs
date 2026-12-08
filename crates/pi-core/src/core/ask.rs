//! Model-directed user input, rendered through the host's input capability.

use std::sync::Arc;

use ::execution::channel::{Ask, Asked};
use async_trait::async_trait;
use message::{Block, ModelRequest};
use serde::Deserialize;
use serde_json::{Value, json};
use tool::{Ctx, Tier, Tool, ToolError, ToolOutput};

pub struct AskUser {
    ask: Arc<dyn Ask>,
    team: Option<super::team::TeamBridge>,
}

impl AskUser {
    pub fn new(ask: Arc<dyn Ask>) -> Self {
        Self { ask, team: None }
    }

    /// Announce each question on the team feed, where the person reads it.
    pub(crate) fn with_team(mut self, team: Option<super::team::TeamBridge>) -> Self {
        self.team = team;
        self
    }

    fn announce(&self, ctx: &Ctx, question: &str) {
        let Some(team) = &self.team else {
            return;
        };
        let scope: ::execution::background::Scope = ctx.into();
        let Some(owner) = &scope.owner else {
            return;
        };
        let _ = team.0.send(super::team::TeamRequest::Asked {
            session: owner.session.clone(),
            question: question.to_string(),
        });
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Args {
    questions: Vec<message::Ask>,
}

fn arguments(value: Value) -> Result<Args, ToolError> {
    let mut args: Args = tool::parse_args(value).map_err(|e| ToolError::Invalid(e.to_string()))?;
    for question in &mut args.questions {
        question.text = question.text.trim().to_string();
        question.options = question
            .options
            .drain(..)
            .map(|s| s.trim().to_string())
            .collect();
    }
    if !(1..=super::question::MAX_QUESTIONS).contains(&args.questions.len())
        || args.questions.iter().any(|question| {
            question.text.is_empty()
                || question.options.len() > super::question::MAX_OPTIONS
                || question
                    .options
                    .iter()
                    .any(|s| s.is_empty() || s.contains(['\n', '\r']))
                || question
                    .options
                    .iter()
                    .collect::<std::collections::HashSet<_>>()
                    .len()
                    != question.options.len()
        })
    {
        return Err(ToolError::Invalid(format!(
            "provide 1 to {} questions, each a nonempty text with distinct nonempty single-line options",
            super::question::MAX_QUESTIONS
        )));
    }
    Ok(args)
}

// The answer the session keeps, read back as the tool's result.
fn stored_answer(response: Arc<message::Message>) -> Result<ToolOutput, ToolError> {
    let message::Kind::Response { status, .. } = response.kind() else {
        unreachable!("accepted user response")
    };
    match status {
        message::Status::Stopped => return Err(ToolError::Cancelled),
        message::Status::Failed(failure) => {
            return Err(ToolError::Invalid(format!(
                "{} [code: {}]",
                failure.message, failure.code
            )));
        }
        message::Status::Done => {}
    }
    Ok(ToolOutput {
        content: crate::driver::input::answer_content(response.body()),
        screen: None,
        spent: Default::default(),
        warned: false,
    })
}

#[async_trait]
impl Tool for AskUser {
    fn name(&self) -> &str {
        "ask"
    }
    fn description(&self) -> &str {
        "Ask the user several questions at once and wait for their answers; the line puts them up one at a time. Options are suggestions; free text is always accepted."
    }
    fn tier(&self) -> Tier {
        Tier::Read
    }
    fn schema(&self) -> Value {
        json!({ "type": "object", "properties": {
            "questions": { "type": "array", "minItems": 1, "maxItems": super::question::MAX_QUESTIONS,
                "items": { "type": "object", "properties": {
                    "text": { "type": "string", "minLength": 1 },
                    "options": { "type": "array", "maxItems": super::question::MAX_OPTIONS, "uniqueItems": true,
                        "items": { "type": "string", "minLength": 1 } }
                }, "required": ["text"], "additionalProperties": false } }
        }, "required": ["questions"], "additionalProperties": false })
    }
    fn model_request(&self, args: &Value) -> (ModelRequest, Vec<Block>) {
        match arguments(args.clone()) {
            Ok(args) => (
                ModelRequest::Ask {
                    questions: args.questions.clone(),
                },
                (args.questions.iter())
                    .map(|question| Block::Text(question.text.clone()))
                    .collect(),
            ),
            // Malformed invocations return a native tool error without opening user input.
            Err(_) => (
                ModelRequest::Tool {
                    name: self.name().into(),
                },
                vec![Block::Data(args.clone())],
            ),
        }
    }
    async fn execute(&self, args: Value, ctx: &Ctx) -> Result<ToolOutput, ToolError> {
        let args = arguments(args)?;
        if ctx.cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }
        let request = ctx
            .request()
            .filter(|message| {
                matches!(
                    message.kind(),
                    message::Kind::Request(message::Request::FromModel(ModelRequest::Ask { .. }))
                )
            })
            .and_then(message::Message::request_id);
        let mut answers = Vec::with_capacity(args.questions.len());
        for question in args.questions {
            let asked = Asked {
                question: question.text,
                options: question.options,
                back: true,
            };
            self.announce(ctx, &asked.question);
            let answer = match &request {
                Some(request) => self.ask.user_input(ctx.into(), request, self.name(), asked),
                None => self.ask.ask(ctx.into(), self.name(), asked),
            }
            .map_err(ToolError::Invalid)?
            .ok_or_else(|| {
                ToolError::Invalid("user input handler returned no response port".into())
            })?;
            let answer = tokio::select! {
                _ = ctx.cancel.cancelled() => return Err(ToolError::Cancelled),
                answer = answer => answer.map_err(|_| ToolError::Invalid("user input handler closed".into()))?,
            };
            match answer {
                Some(text) if !text.trim().is_empty() => answers.push(text),
                Some(_) => return Err(ToolError::Invalid("user answer must not be blank".into())),
                None => return Err(ToolError::Cancelled),
            }
            // The whole input may have been answered before this question went
            // up: that answer stands for every question after it too.
            if let Some(request) = &request
                && let Some(response) = self.ask.response(request).map_err(ToolError::Invalid)?
            {
                return stored_answer(response);
            }
        }
        Ok(ToolOutput::text(answers.join("\n")))
    }
}

#[cfg(test)]
mod tests;
