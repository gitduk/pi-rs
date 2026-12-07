//! The Chat Completions wire (`POST /chat/completions`): OpenAI's older chat
//! shape, and the one DeepSeek's `deepseek-v4-*` family speaks natively.
//!
//! Responses is a different protocol from this one, not a newer version of it
//! — different message roles, different usage accounting, different tool
//! framing. Both are OpenAI-format in the config's sense, but the wire shapes
//! share only the auth header and the SSE transport, so this transport is its
//! own decoder rather than a mode on the Responses one.

use async_trait::async_trait;
use futures::stream::BoxStream;
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::sync::Mutex;

use super::{Call, Credentials, FAILED, Forced, Shared, Transport, forced, max_output_tokens};
use crate::error::{LlmError, Result};
use crate::message::{
    AssistantContent, Image, Message, Replay, ToolResult, ToolResultContent, UserContent,
};
use crate::model::{Format, ModelSpec};
use crate::request::{Effort, Request};
use crate::stream::{BlockKind, StopReason, StreamEvent, Usage};

pub struct ChatCompletions {
    http: reqwest::Client,
    keys: Credentials,
    gaps: Shared,
    without_thinking: Mutex<BTreeSet<(String, String)>>,
}

impl ChatCompletions {
    pub fn new(keys: Vec<String>, http: reqwest::Client) -> Self {
        Self {
            http,
            keys: Credentials::new(keys),
            gaps: Shared::new("chat"),
            without_thinking: Mutex::default(),
        }
    }
}

fn rejects_thinking(error: &LlmError) -> bool {
    let LlmError::Api {
        status: 400 | 422,
        body,
        ..
    } = error
    else {
        return false;
    };
    let message = serde_json::from_str::<Value>(body)
        .ok()
        .and_then(|value| value["error"]["message"].as_str().map(str::to_owned))
        .unwrap_or_else(|| body.clone())
        .to_ascii_lowercase();
    (message.contains("thinking") || message.contains("reasoning"))
        && [
            "cannot be represented",
            "unsupported",
            "not supported",
            "unknown parameter",
            "unrecognized",
        ]
        .iter()
        .any(|term| message.contains(term))
}
// Both spellings leave together: a host that rejects one rejects the request.
fn without_effort(body: &mut Value) {
    if let Some(object) = body.as_object_mut() {
        object.remove("thinking");
        object.remove("reasoning_effort");
    }
}

fn check_format(spec: &ModelSpec) -> Result<()> {
    match spec.format {
        Format::Chat => Ok(()),
        _ => Err(LlmError::Config(format!(
            "{} is not a chat-completions-format model",
            spec.model
        ))),
    }
}

fn encode_image(img: &Image) -> Value {
    let url = match img {
        Image::Url { url } => url.clone(),
        Image::Base64 { media_type, data } => format!("data:{media_type};base64,{data}"),
    };
    json!({ "type": "image_url", "image_url": { "url": url } })
}

// A tool result becomes a `tool` message keyed by the call id, per the Chat
// Completions schema. `flatten_text` renders it the way the other wires do.
fn encode_tool_result(r: &ToolResult) -> Value {
    let mut parts: Vec<String> = Vec::new();
    if r.is_error {
        parts.push(FAILED.to_string());
    }
    parts.push(r.flatten_text());
    json!({
        "role": "tool",
        "tool_call_id": r.call,
        "content": parts.join("\n"),
    })
}

// One stored assistant turn as the chat wire wants it: content and tool
// calls on the same message, merged losslessly up to their relative order.
fn encode_assistant(content: &[AssistantContent], spec: &ModelSpec, out: &mut Vec<Value>) {
    let mut text = String::new();
    let mut thinking = String::new();
    let mut calls: Vec<Value> = Vec::new();
    for b in content {
        match b {
            AssistantContent::Text(t) => text.push_str(&t.text),
            // DeepSeek's chat wire 400s a tools request whose earlier turns
            // omit the thinking it streamed, so the author's goes back.
            AssistantContent::Reasoning(r) => {
                if let Replay::Prose { text } = crate::message::replay_for(r, spec) {
                    thinking.push_str(&text);
                }
            }
            AssistantContent::ToolCall(call) => calls.push(json!({
                "id": call.id,
                "type": "function",
                "function": {
                    "name": call.name,
                    "arguments": call.args.to_string(),
                },
            })),
        }
    }
    if !text.is_empty() || !thinking.is_empty() || !calls.is_empty() {
        let mut msg = json!({
            "role": "assistant",
            "content": text,
        });
        if !thinking.is_empty() {
            msg["reasoning_content"] = json!(thinking);
        }
        if !calls.is_empty() {
            msg["tool_calls"] = Value::Array(calls);
        }
        out.push(msg);
    }
}

// The `messages` array. System rides the top-level field; a user turn with a
// tool result splits into a user message and a `tool` message, in order.
fn encode(msgs: &[Message], spec: &ModelSpec) -> Vec<Value> {
    let mut out = Vec::new();
    for m in msgs {
        match m {
            Message::System { .. } => {}
            Message::User { content } => {
                let mut blocks: Vec<Value> = Vec::new();
                // A `tool` message holds text only, and a user message between
                // two of them breaks the run, so their images follow the run.
                let mut seen: Vec<Value> = Vec::new();
                for b in content {
                    match b {
                        UserContent::Text(t) => {
                            blocks.push(json!({ "type": "text", "text": t.text }));
                        }
                        UserContent::Image(img) => blocks.push(encode_image(img)),
                        UserContent::ToolResult(r) => {
                            if !blocks.is_empty() {
                                out.push(json!({ "role": "user", "content": blocks }));
                                blocks = Vec::new();
                            }
                            out.push(encode_tool_result(r));
                            for part in &r.content {
                                if let ToolResultContent::Image(img) = part {
                                    seen.push(json!({ "type": "text", "text": format!("[image from {}]", r.call) }));
                                    seen.push(encode_image(img));
                                }
                            }
                        }
                    }
                }
                blocks.splice(0..0, seen);
                if !blocks.is_empty() {
                    out.push(json!({ "role": "user", "content": blocks }));
                }
            }
            Message::Assistant { content } => encode_assistant(content, spec, &mut out),
        }
    }
    out
}

pub(crate) fn build_body(spec: &ModelSpec, req: &Request) -> Value {
    // Without it most hosts send no usage at all; DeepSeek's own sends it
    // either way, on the finishing chunk.
    let mut body = json!({
        "model": spec.wire_model(),
        "stream": true,
        "stream_options": { "include_usage": true },
        "messages": encode(&req.messages, spec),
        "max_tokens": max_output_tokens(spec, req),
    });

    let system = req.system_text();
    if let Some(system) = system {
        body["messages"]
            .as_array_mut()
            .unwrap()
            .insert(0, json!({ "role": "system", "content": system }));
    }
    // DeepSeek's chat wire takes `thinking: {type}` with `reasoning_effort`.
    // Off is said out loud in both places: a host may read only the top-level
    // effort and reason anyway, spending a 32-token answer on its own thoughts.
    if spec.accepts_effort {
        body["thinking"] = match req.effort.as_openai() {
            Some(effort) => json!({ "type": "enabled", "reasoning_effort": effort }),
            None => json!({ "type": "disabled" }),
        };
        if req.effort == Effort::Off {
            body["reasoning_effort"] = json!("none");
        }
    }

    if !req.tools.is_empty() {
        body["tools"] = json!(
            req.tools
                .iter()
                .map(|t| json!({
                    "type": "function",
                    "function": {
                        "name": t.name,
                        "description": t.description,
                        "parameters": t.input_schema,
                    },
                }))
                .collect::<Vec<_>>()
        );
        body["tool_choice"] = match forced(spec, req) {
            Forced::Auto => json!("auto"),
            Forced::None => json!("none"),
            Forced::Required => json!("required"),
            Forced::Named(name) => {
                json!({ "type": "function", "function": { "name": name } })
            }
        };
    }

    if spec.accepts_temperature
        && let Some(t) = req.finite_temperature()
    {
        body["temperature"] = json!(t);
    }

    body
}

// DeepSeek splits cached/uncached prompt halves (`prompt_tokens` is their
// sum), others count the hit under `prompt_tokens_details`; a missing usage
// block bills everything as fresh, the safe default.
fn usage_of(u: &Value) -> Usage {
    let cache_read = (u["prompt_cache_hit_tokens"].as_u64())
        .or_else(|| u["prompt_tokens_details"]["cached_tokens"].as_u64())
        .unwrap_or(0);
    let miss = u["prompt_cache_miss_tokens"].as_u64().unwrap_or_else(|| {
        u["prompt_tokens"]
            .as_u64()
            .unwrap_or(0)
            .saturating_sub(cache_read)
    });
    Usage {
        input: miss,
        output: u["completion_tokens"].as_u64().unwrap_or(0),
        cache_read,
        cache_write: 0,
    }
}

fn stop_of(finish: &str) -> StopReason {
    match finish {
        "tool_calls" => StopReason::ToolUse,
        "length" => StopReason::MaxTokens,
        "content_filter" => StopReason::Refusal,
        // "stop", an unrecognised reason, or a resource-interrupted turn: the
        // accumulator upgrades it to tool-use when calls are pending.
        _ => StopReason::EndTurn,
    }
}

// Block indices, synthesized in arrival order since the chat wire has none
// of its own; a block reuses its index for every later delta.
struct Decoder {
    gaps: Shared,
    text_index: Option<usize>,
    reasoning_index: Option<usize>,
    // Wire tool index → accumulator index, assigned on first sight.
    tools: std::collections::BTreeMap<usize, usize>,
    // Wire tool indexes that already got their `BlockStart` — resending it
    // would let a later delta overwrite the id/name the accumulator holds.
    started: std::collections::BTreeSet<usize>,
    next_free: usize,
    // How the turn finished, for a usage chunk that comes after it.
    stop: Option<StopReason>,
}

impl Decoder {
    fn new(gaps: Shared) -> Self {
        Self {
            gaps,
            text_index: None,
            reasoning_index: None,
            tools: std::collections::BTreeMap::new(),
            started: std::collections::BTreeSet::new(),
            next_free: 0,
            stop: None,
        }
    }

    fn take_index(&mut self) -> usize {
        let i = self.next_free;
        self.next_free += 1;
        i
    }

    fn frame(&mut self, data: &Value) -> Vec<StreamEvent> {
        let choice = data["choices"].as_array().and_then(|c| c.first());
        // A usage-only chunk can arrive during generation or after the finish;
        // after it, restate the ending with the counts it lacked.
        let Some(choice) = choice else {
            if !data["usage"].is_object() {
                return Vec::new();
            }
            let usage = usage_of(&data["usage"]);
            return vec![match self.stop {
                Some(stop) => StreamEvent::Done { stop, usage },
                None => StreamEvent::Usage { usage },
            }];
        };
        let delta = &choice["delta"];
        let mut events = Vec::new();

        if let Some(text) = delta["content"].as_str()
            && !text.is_empty()
        {
            let index = match self.text_index {
                Some(i) => i,
                None => {
                    let i = self.take_index();
                    self.text_index = Some(i);
                    i
                }
            };
            events.push(StreamEvent::TextDelta {
                index,
                delta: text.to_string(),
            });
        }

        if let Some(think) = delta["reasoning_content"].as_str()
            && !think.is_empty()
        {
            let index = match self.reasoning_index {
                Some(i) => i,
                None => {
                    let i = self.take_index();
                    self.reasoning_index = Some(i);
                    i
                }
            };
            events.push(StreamEvent::ReasoningDelta {
                index,
                delta: think.to_string(),
            });
        }

        // Id and name arrive on a call's first delta, arguments over the rest;
        // the block starts once, so a later delta can only add arguments.
        if let Some(calls) = delta["tool_calls"].as_array() {
            for call in calls {
                let wire = self.gaps.frame().owed_index(call, "tool_call", "index");
                let index = match self.tools.get(&wire) {
                    Some(&i) => i,
                    None => {
                        let i = self.take_index();
                        self.tools.insert(wire, i);
                        i
                    }
                };
                if self.started.insert(wire) {
                    events.push(StreamEvent::BlockStart {
                        index,
                        kind: BlockKind::ToolCall {
                            id: call["id"].as_str().map(str::to_string),
                            name: self
                                .gaps
                                .frame()
                                .owed(&call["function"], "tool_call", "name")
                                .unwrap_or_default()
                                .to_string(),
                        },
                    });
                }
                if let Some(args) = call["function"]["arguments"].as_str()
                    && !args.is_empty()
                {
                    events.push(StreamEvent::ToolArgsDelta {
                        index,
                        delta: args.to_string(),
                    });
                }
            }
        }

        // The finishing chunk states `finish_reason`, and on DeepSeek's own
        // host the usage too; others send it in a chunk of its own after.
        if let Some(finish) = choice["finish_reason"].as_str() {
            let stop = stop_of(finish);
            self.stop = Some(stop);
            events.push(StreamEvent::Done {
                stop,
                usage: usage_of(&data["usage"]),
            });
        } else if data["usage"].is_object() {
            events.push(StreamEvent::Usage {
                usage: usage_of(&data["usage"]),
            });
        }

        events
    }
}

#[async_trait]
impl Transport for ChatCompletions {
    fn gaps(&self) -> Vec<String> {
        self.gaps.drain()
    }

    async fn stream(
        &self,
        spec: &ModelSpec,
        req: &Request,
    ) -> Result<BoxStream<'static, Result<StreamEvent>>> {
        check_format(spec)?;
        let credential = self.keys.take();
        let mut body = build_body(spec, req);
        let key = (spec.base_url.clone(), spec.model.clone());
        if self
            .without_thinking
            .lock()
            .expect("thinking capability lock poisoned")
            .contains(&key)
        {
            without_effort(&mut body);
        }
        let url = format!("{}/chat/completions", spec.base_url.trim_end_matches('/'));
        let response = Call::to(&self.http, "chat", url.clone(), spec, req)
            .bearer(credential)
            .send(&body)
            .await;
        let resp = match response {
            Err(error) if body.get("thinking").is_some() && rejects_thinking(&error) => {
                without_effort(&mut body);
                let response = Call::to(&self.http, "chat", url, spec, req)
                    .bearer(credential)
                    .send(&body)
                    .await?;
                self.without_thinking
                    .lock()
                    .expect("thinking capability lock poisoned")
                    .insert(key);
                self.gaps
                    .frame()
                    .unsupported_option(&spec.model, "thinking");
                response
            }
            other => other?,
        };

        let mut dec = Decoder::new(self.gaps.clone());
        let events = super::sse(resp, "chat", move |data| {
            dec.frame(&data).into_iter().map(Ok).collect()
        });
        Ok(super::terminated("chat", self.gaps.clone(), events))
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::stream::Accumulator;

    #[test]
    fn a_tool_results_image_follows_the_run_of_tool_messages() {
        let result = |call: &str, image: bool| {
            let mut content = vec![ToolResultContent::Text(crate::message::Text {
                text: "seen".into(),
            })];
            if image {
                content.push(ToolResultContent::Image(Image::Base64 {
                    media_type: "image/png".into(),
                    data: "AAAA".into(),
                }));
            }
            UserContent::ToolResult(ToolResult {
                call: call.into(),
                name: "read".into(),
                content,
                is_error: false,
            })
        };
        let msgs = [Message::User {
            content: vec![result("a", true), result("b", false)],
        }];
        let out = encode(&msgs, &ModelSpec::test());
        let roles: Vec<_> = out.iter().map(|m| m["role"].as_str().unwrap()).collect();
        assert_eq!(roles, ["tool", "tool", "user"]);
        assert_eq!(out[2]["content"][0]["text"], "[image from a]");
        assert_eq!(
            out[2]["content"][1]["image_url"]["url"],
            "data:image/png;base64,AAAA"
        );
    }

    // Text and calls merge into one message in their order; a thought the
    // target did not write never replays, and a turn left with nothing else is
    // not sent at all.
    #[test]
    fn an_assistant_turn_is_one_message_of_text_and_calls() {
        let text = |t: &str| AssistantContent::Text(crate::message::Text { text: t.into() });
        let thought = AssistantContent::Reasoning(crate::message::Reasoning {
            id: None,
            content: Vec::new(),
            by: None,
        });
        let msgs = [
            Message::Assistant {
                content: vec![
                    text("Look"),
                    thought.clone(),
                    AssistantContent::ToolCall(crate::message::ToolCall {
                        id: "c1".into(),
                        name: "read".into(),
                        args: json!({ "path": "a" }),
                    }),
                    text("ing."),
                ],
            },
            Message::Assistant {
                content: vec![thought],
            },
            Message::Assistant {
                content: vec![text("plain")],
            },
        ];
        assert_eq!(
            encode(&msgs, &ModelSpec::test()),
            [
                json!({
                    "role": "assistant",
                    "content": "Looking.",
                    "tool_calls": [{
                        "id": "c1",
                        "type": "function",
                        "function": { "name": "read", "arguments": "{\"path\":\"a\"}" },
                    }],
                }),
                json!({ "role": "assistant", "content": "plain" }),
            ]
        );
    }

    // DeepSeek 400s a tools request whose earlier turns omit the thinking it
    // streamed; a model handed none of it rewrites the question every turn.
    #[test]
    fn the_thinking_a_model_streamed_rides_back_as_reasoning_content() {
        let spec = ModelSpec {
            model: "local/deepseek".into(),
            format: Format::Chat,
            ..ModelSpec::test()
        };
        let thought = |by: &str| {
            AssistantContent::Reasoning(crate::message::Reasoning {
                id: None,
                content: vec![crate::message::ReasoningContent::Text {
                    text: "the plan".into(),
                    signature: None,
                }],
                by: Some(by.into()),
            })
        };
        let call = AssistantContent::ToolCall(crate::message::ToolCall {
            id: "c1".into(),
            name: "read".into(),
            args: json!({}),
        });
        let own = [Message::Assistant {
            content: vec![thought("local/deepseek"), call.clone()],
        }];
        let foreign = [Message::Assistant {
            content: vec![thought("other/host"), call],
        }];

        let req = Request {
            messages: own.to_vec(),
            ..Default::default()
        };
        let body = build_body(&spec, &req);
        assert_eq!(body["messages"][0]["reasoning_content"], "the plan");
        // What the encoder sends, the estimate pays for.
        assert!(
            crate::estimate::tokens(&own, &spec) > crate::estimate::tokens(&foreign, &spec),
            "a block that rides must cost more than one that does not"
        );
        assert!(
            encode(&foreign, &spec)[0]
                .get("reasoning_content")
                .is_none(),
            "another model's thinking stayed out"
        );
    }

    #[test]
    fn the_deepseek_cache_halves_split_into_usage() {
        // DeepSeek's chat wire reports hit and miss separately; the fresh
        // input is the miss half, not `prompt_tokens` (which is their sum).
        let u = usage_of(&json!({
            "prompt_tokens": 1_000,
            "prompt_cache_hit_tokens": 800,
            "prompt_cache_miss_tokens": 200,
            "completion_tokens": 500,
            "total_tokens": 1_500,
        }));
        assert_eq!(u.input, 200);
        assert_eq!(u.cache_read, 800);
        assert_eq!(u.cache_write, 0);
        assert_eq!(u.output, 500);
    }

    #[test]
    fn a_host_without_the_cache_split_bills_the_whole_prompt_fresh() {
        // Plain OpenAI reports only `prompt_tokens`; with no miss half, the
        // whole prompt counts as fresh — the safe direction for a budget.
        let u = usage_of(&json!({
            "prompt_tokens": 1_000,
            "completion_tokens": 42,
        }));
        assert_eq!(u.input, 1_000);
        assert_eq!(u.cache_read, 0);
        assert_eq!(u.output, 42);
    }

    #[test]
    fn usage_before_the_finish_is_reported_with_or_without_choices() {
        for choices in [json!([]), json!([{ "delta": {}, "finish_reason": null }])] {
            let mut dec = Decoder::new(Shared::new("chat"));
            let mut acc = Accumulator::new("test-model".into());
            for output in [5, 20] {
                let events = dec.frame(&json!({
                    "choices": choices,
                    "usage": { "prompt_tokens": 100, "completion_tokens": output },
                }));
                assert!(matches!(events.as_slice(), [StreamEvent::Usage { .. }]));
                for event in events {
                    acc.push(event);
                }
                assert_eq!(acc.usage().input, 100);
                assert_eq!(acc.usage().output, output);
            }
            for event in dec.frame(&json!({
                "choices": [{ "delta": {}, "finish_reason": "stop" }],
                "usage": null,
            })) {
                acc.push(event);
            }
            let done = acc.finish();
            assert_eq!((done.usage.input, done.usage.output), (100, 20));
        }
    }

    #[test]
    fn the_terminal_chunk_carries_the_usage_and_the_turn_folds() {
        let mut acc = Accumulator::new("test-model".into());
        let mut dec = Decoder::new(Shared::new("chat"));

        // Content and reasoning arrive on their own deltas.
        for d in [
            json!({ "choices": [{ "delta": { "role": "assistant", "content": "Hel" } }] }),
            json!({ "choices": [{ "delta": { "content": "lo" } }] }),
        ] {
            for e in dec.frame(&d) {
                acc.push(e);
            }
        }

        // A tool call streams across chunks: id and name on the first delta,
        // arguments on the next.
        for d in [
            json!({ "choices": [{ "delta": { "tool_calls": [{
                "index": 0, "id": "call_1", "type": "function",
                "function": { "name": "read", "arguments": "" },
            }] } }] }),
            json!({ "choices": [{ "delta": { "tool_calls": [{
                "index": 0, "function": { "arguments": "{\"path\":\"a" },
            }] } }] }),
            json!({ "choices": [{ "delta": { "tool_calls": [{
                "index": 0, "function": { "arguments": ".rs\"}" },
            }] } }] }),
        ] {
            for e in dec.frame(&d) {
                acc.push(e);
            }
        }

        // The terminal chunk states finish_reason and usage together.
        for e in dec.frame(&json!({
            "choices": [{ "delta": { "content": "" }, "finish_reason": "tool_calls" }],
            "usage": {
                "prompt_tokens": 17,
                "prompt_cache_hit_tokens": 0,
                "prompt_cache_miss_tokens": 17,
                "completion_tokens": 9,
            },
        })) {
            acc.push(e);
        }

        let done = acc.finish();
        assert_eq!(done.stop, StopReason::ToolUse);
        assert_eq!(done.usage.input, 17);
        assert_eq!(done.usage.output, 9);
        let Message::Assistant { content } = &done.message else {
            panic!("assistant")
        };
        assert!(content.iter().any(|c| matches!(
            c,
            AssistantContent::Text(t) if t.text == "Hello"
        )));
        assert!(content.iter().any(|c| matches!(
            c,
            AssistantContent::ToolCall(call) if call.name == "read" && call.args["path"] == "a.rs"
        )));
    }

    // As Bailian sends it: the finishing chunk's usage is null, and the
    // counts come after in a chunk with no choices; the ending must survive.
    #[test]
    fn usage_in_its_own_chunk_after_the_finish_reaches_the_turn() {
        let mut acc = Accumulator::new("test-model".into());
        let mut dec = Decoder::new(Shared::new("chat"));
        for d in [
            json!({ "choices": [{ "delta": { "tool_calls": [{
                "index": 0, "id": "call_1", "type": "function",
                "function": { "name": "read", "arguments": "{}" },
            }] } }] }),
            json!({
                "choices": [{ "delta": { "content": "" }, "finish_reason": "tool_calls" }],
                "usage": null,
            }),
            json!({
                "choices": [],
                "usage": {
                    "prompt_tokens": 32,
                    "prompt_tokens_details": { "cached_tokens": 30 },
                    "completion_tokens": 105,
                },
            }),
        ] {
            for e in dec.frame(&d) {
                acc.push(e);
            }
        }
        let done = acc.finish();
        assert_eq!(done.stop, StopReason::ToolUse);
        assert_eq!(done.usage.input, 2);
        assert_eq!(done.usage.cache_read, 30);
        assert_eq!(done.usage.output, 105);
    }

    #[test]
    fn reasoning_streams_first_and_keeps_its_position() {
        // The wire sends reasoning_content before content; indexes hand out
        // in arrival order, so the fold must put reasoning ahead of text.
        let mut acc = Accumulator::new("test-model".into());
        let mut dec = Decoder::new(Shared::new("chat"));
        for e in dec.frame(&json!({
            "choices": [{ "delta": { "reasoning_content": "think" } }]
        })) {
            acc.push(e);
        }
        for e in dec.frame(&json!({
            "choices": [{ "delta": { "content": "answer" } }]
        })) {
            acc.push(e);
        }
        let done = acc.finish();
        let Message::Assistant { content } = &done.message else {
            panic!("assistant")
        };
        assert!(matches!(&content[0], AssistantContent::Reasoning(_)));
        assert!(matches!(&content[1], AssistantContent::Text(t) if t.text == "answer"));
    }

    #[test]
    fn a_resent_tool_delta_does_not_reopen_the_block() {
        // Some hosts resend a call's id or name on a later delta; the block
        // starts once, so resent fields must not overwrite what came first.
        let mut acc = Accumulator::new("test-model".into());
        let mut dec = Decoder::new(Shared::new("chat"));
        for d in [
            json!({ "choices": [{ "delta": { "tool_calls": [{
                "index": 0, "id": "call_1", "type": "function",
                "function": { "name": "read", "arguments": "" },
            }] } }] }),
            json!({ "choices": [{ "delta": { "tool_calls": [{
                "index": 0, "function": { "arguments": "{}" },
            }] } }] }),
        ] {
            for e in dec.frame(&d) {
                acc.push(e);
            }
        }
        let done = acc.finish();
        let Message::Assistant { content } = &done.message else {
            panic!("assistant")
        };
        assert!(content.iter().any(|c| matches!(
            c,
            AssistantContent::ToolCall(call) if call.id == "call_1" && call.name == "read"
        )));
    }
}
