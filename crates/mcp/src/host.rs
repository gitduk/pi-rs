//! Host callbacks injected into MCP servers for elicitation and sampling.
//!
//! Keeps `mcp` decoupled from the session runtime and user-interface crates.

use async_trait::async_trait;
use serde_json::Value;

/// One primitive field requested by a form-mode elicitation.
#[derive(Debug, Clone, PartialEq)]
pub enum ElicitFieldKind {
    Text {
        default: Option<String>,
    },
    Boolean {
        default: Option<bool>,
    },
    Number {
        integer: bool,
        default: Option<f64>,
    },
    Choice {
        options: Vec<String>,
        default: Option<String>,
    },
}

/// A named field in a form-mode elicitation request.
#[derive(Debug, Clone, PartialEq)]
pub struct ElicitField {
    pub name: String,
    pub title: Option<String>,
    pub description: Option<String>,
    pub required: bool,
    pub kind: ElicitFieldKind,
}

/// Server-initiated request for interactive user input.
#[derive(Debug, Clone, PartialEq)]
pub enum ElicitRequest {
    Form {
        message: String,
        fields: Vec<ElicitField>,
    },
    Url {
        message: String,
        url: String,
    },
}

/// User response to an elicitation request.
#[derive(Debug, Clone, PartialEq)]
pub enum ElicitOutcome {
    Accept(Option<Value>),
    Decline,
    Cancel,
}

/// Role of a message in a server-initiated sampling request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SampleRole {
    User,
    Assistant,
}

/// Text message carried inside a sampling request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SampleMessage {
    pub role: SampleRole,
    pub text: String,
}

/// Server-initiated model completion request.
#[derive(Debug, Clone, PartialEq)]
pub struct SampleRequest {
    pub system_prompt: Option<String>,
    pub messages: Vec<SampleMessage>,
    pub max_tokens: u32,
    pub temperature: Option<f32>,
    pub stop_sequences: Vec<String>,
}

/// Model completion returned to a server's sampling request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SampleResponse {
    pub model: String,
    pub text: String,
    pub stop_reason: Option<String>,
}

/// Capabilities supplied by the embedding host at runtime.
#[async_trait]
pub trait Host: Send + Sync {
    fn supports_elicitation(&self) -> bool {
        false
    }

    fn supports_sampling(&self) -> bool {
        false
    }

    async fn elicit(&self, _server: &str, _request: ElicitRequest) -> ElicitOutcome {
        ElicitOutcome::Decline
    }

    async fn sample(
        &self,
        _server: &str,
        _request: SampleRequest,
    ) -> Result<SampleResponse, String> {
        Err("sampling is not supported by this host".into())
    }
}

/// Default host that supports neither elicitation nor sampling.
pub struct NoHost;

#[async_trait]
impl Host for NoHost {}
