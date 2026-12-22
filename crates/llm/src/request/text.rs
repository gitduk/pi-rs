//! The text a request exposes for inspection and rewriting. Protocol fields,
//! signatures and binary payloads stay outside both passes.

use std::borrow::Cow;

use serde_json::{Map, Value};

use super::{Request, ToolDef};
use crate::message::{
    AssistantContent, Image, Message, ReasoningContent, Replay, ToolResultContent, UserContent,
    replay_for,
};
use crate::model::ModelSpec;

type Object = Map<String, Value>;

// One field list for both borrows. Inspecting a clean request needs no copy,
// including when it carries large images.
macro_rules! fields {
    ($visitor:ident $(, $mutable:tt)?) => {
        impl $visitor<'_> {
            fn request(&mut self, request: &$($mutable)? Request, spec: Option<&ModelSpec>) {
                // New request fields must choose whether to expose text.
                let Request {
                    system, messages, tools,
                    max_output_tokens: _, temperature: _, effort: _, tool_choice: _, session_id: _, restorations,
                } = request;
                let mut sent_system = system.is_some();
                if let Some(system) = system {
                    self.field(system);
                }
                for message in messages {
                    match message {
                        Message::System { content } => {
                            if !sent_system {
                                self.field(content);
                                sent_system = true;
                            } else {
                                self.omit(content);
                            }
                        }
                        Message::User { content } => {
                            for part in content {
                                self.history(match &*part {
                                    UserContent::ToolResult(_) => true,
                                    UserContent::Text(t) => restorations.is_history(&t.text),
                                    UserContent::Image(_) => false,
                                });
                                self.user(part);
                            }
                        }
                        Message::Assistant { content } => {
                            self.history(true);
                            for part in content {
                                self.assistant(part, tools, spec);
                            }
                        }
                    }
                    self.history(false);
                }
                for tool in tools {
                    let ToolDef { name: _, description, input_schema } = tool;
                    self.field(description);
                    self.json(input_schema, Json::Schema);
                }
            }

            fn image(&mut self, image: &$($mutable)? Image) {
                match image {
                    Image::Url { url } => self.field(url),
                    Image::Base64 { .. } => {}
                }
            }

            fn user(&mut self, part: &$($mutable)? UserContent) {
                match part {
                    UserContent::Text(part) => self.field(&$($mutable)? part.text),
                    UserContent::Image(image) => self.image(image),
                    UserContent::ToolResult(result) => {
                        for part in &$($mutable)? result.content {
                            match part {
                                ToolResultContent::Text(part) => self.field(&$($mutable)? part.text),
                                ToolResultContent::Json { value } => self.json(value, Json::Data(None)),
                                ToolResultContent::Image(image) => self.image(image),
                            }
                        }
                    }
                }
            }

            fn assistant(
                &mut self,
                part: &$($mutable)? AssistantContent,
                tools: &[ToolDef],
                spec: Option<&ModelSpec>,
            ) {
                match part {
                    AssistantContent::Text(part) => self.field(&$($mutable)? part.text),
                    AssistantContent::ToolCall(call) => {
                        let schema = tools.iter()
                            .find(|tool| tool.name == call.name)
                            .map(|tool| &tool.input_schema);
                        self.json(&$($mutable)? call.args, Json::Data(schema));
                    }
                    AssistantContent::Reasoning(reasoning) => {
                        let sent = spec.is_none_or(|spec| matches!(
                            replay_for(reasoning, spec), Replay::Thinking { .. } | Replay::Prose { .. }
                        ));
                        for part in &$($mutable)? reasoning.content {
                            match part {
                                ReasoningContent::Text { text, .. } if sent => self.field(text),
                                ReasoningContent::Text { text, .. } => self.omit(text),
                                ReasoningContent::Encrypted(_) => {}
                            }
                        }
                    }
                }
            }

            fn json(&mut self, value: &$($mutable)? Value, role: Json<'_>) {
                match value {
                    Value::String(text) if matches!(role, Json::Data(_)) => self.field(text),
                    Value::Array(items) => {
                        let child = role.item();
                        for item in items {
                            self.json(item, child);
                        }
                    }
                    Value::Object(map) => {
                        for (key, item) in &$($mutable)? *map {
                            let child = role.child(key);
                            match (child, item) {
                                (Json::Data(_), Value::String(text)) => self.named(key, text),
                                (_, value) => self.json(value, child),
                            }
                        }
                        if let Json::Data(schema) = role {
                            self.keys(map, schema);
                        }
                    }
                    _ => {}
                }
            }
        }
    };
}

fields!(Inspect);
fields!(Rewrite, mut);

impl Request {
    pub(crate) fn visit_text(
        &self,
        spec: Option<&ModelSpec>,
        mut take: impl FnMut(&str, Option<&str>, bool),
    ) {
        Inspect {
            take: &mut take,
            history: false,
        }
        .request(self, spec);
    }

    pub(crate) fn rewrite_text(
        &mut self,
        spec: Option<&ModelSpec>,
        mut replace: impl FnMut(&str) -> Cow<'_, str>,
    ) {
        Rewrite(&mut replace).request(self, spec);
    }
}

impl AssistantContent {
    pub(crate) fn visit_text(&self, mut take: impl FnMut(&str)) {
        Inspect {
            take: &mut |text, _, _| take(text),
            history: true,
        }
        .assistant(self, &[], None);
    }

    pub(crate) fn rewrite_text(&mut self, mut replace: impl FnMut(&str) -> Cow<'_, str>) {
        Rewrite(&mut replace).assistant(self, &[], None);
    }
}

// A property called "description" is a schema in a property map, prose in
// a schema, and ordinary input in a call. Only data can have dynamic keys.
#[derive(Clone, Copy)]
enum Json<'a> {
    Schema,
    SchemaMap,
    Data(Option<&'a Value>),
}

impl Json<'_> {
    fn child(self, key: &str) -> Self {
        match self {
            Self::Schema => match key {
                "title" | "description" | "$comment" | "examples" | "example" | "default"
                | "enum" | "const" => Self::Data(None),
                "properties" | "patternProperties" | "definitions" | "$defs"
                | "dependentSchemas" | "dependencies" | "dependentRequired" => Self::SchemaMap,
                key if key.starts_with("x-") => Self::Data(None),
                _ => Self::Schema,
            },
            Self::SchemaMap => Self::Schema,
            Self::Data(schema) => Self::Data(property(schema, key)),
        }
    }

    fn item(self) -> Self {
        match self {
            Self::Data(schema) => Self::Data(schema.and_then(|s| s.get("items"))),
            _ => Self::Schema,
        }
    }
}

fn property<'a>(schema: Option<&'a Value>, key: &str) -> Option<&'a Value> {
    schema?.get("properties")?.get(key)
}

// A declared key is part of the call protocol. A dynamic key can itself
// carry a credential. Visit values before renaming their keys.
fn dynamic_keys<'a>(
    map: &'a Object,
    schema: Option<&'a Value>,
) -> impl Iterator<Item = &'a String> {
    map.keys()
        .filter(move |key| property(schema, key).is_none())
}

struct Inspect<'a> {
    take: &'a mut dyn FnMut(&str, Option<&str>, bool),
    history: bool,
}

impl Inspect<'_> {
    fn history(&mut self, history: bool) {
        self.history = history;
    }

    fn omit(&self, _: &str) {}

    fn field(&mut self, text: &str) {
        (self.take)(text, None, self.history);
    }

    fn named(&mut self, key: &str, text: &str) {
        (self.take)(text, Some(key), self.history);
    }

    fn keys(&mut self, map: &Object, schema: Option<&Value>) {
        for key in dynamic_keys(map, schema) {
            self.field(key);
        }
    }
}

struct Rewrite<'a>(&'a mut dyn FnMut(&str) -> Cow<'_, str>);

impl Rewrite<'_> {
    fn history(&self, _: bool) {}

    // Omitted text must neither reach a transport in clear nor authorize a
    // replacement in the reply. Only the outbound copy is touched.
    fn omit(&self, text: &mut String) {
        text.clear();
    }

    fn field(&mut self, text: &mut String) {
        if let Cow::Owned(changed) = (self.0)(text) {
            *text = changed;
        }
    }

    fn named(&mut self, _: &str, text: &mut String) {
        self.field(text);
    }

    fn keys(&mut self, map: &mut Object, schema: Option<&Value>) {
        let renamed: Vec<_> = dynamic_keys(map, schema)
            .filter_map(|key| match (self.0)(key) {
                Cow::Owned(changed) if key != &changed => Some((key.clone(), changed)),
                _ => None,
            })
            .collect();
        for (was, now) in renamed {
            if let Some(item) = map.remove(&was) {
                map.insert(now, item);
            }
        }
    }
}
