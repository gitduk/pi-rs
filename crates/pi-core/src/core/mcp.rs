//! MCP servers owned by one workspace, retained through configuration reloads.

use crate::input::commands::gist;
use futures::StreamExt;
use llm::transport::Transport as _;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

use pi_store::config::Config;
use pi_store::listing::{Listing, Row};

use crate::input::Step;

const USAGE: &str =
    "/mcp | restart [name] | resources [name] | read <server> <uri> | login <name> | logout <name>";
const MAX_CONCURRENT_SAMPLING: usize = 2;
const SAMPLE_PREVIEW_CHARS: usize = 120;

/// Asynchronous MCP command executed off the UI loop.
#[derive(Clone)]
pub enum McpAction {
    ReadResource {
        servers: Arc<mcp::Servers>,
        server: String,
        uri: String,
    },
    Login {
        live: Live,
        server: String,
        expected_url: String,
        oauth: mcp::OAuthConfig,
        oauth_dir: PathBuf,
        challenge: Option<String>,
    },
}

impl std::fmt::Debug for McpAction {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ReadResource { server, uri, .. } => f
                .debug_struct("ReadResource")
                .field("server", server)
                .field("uri", uri)
                .finish(),
            Self::Login {
                server,
                expected_url,
                ..
            } => f
                .debug_struct("Login")
                .field("server", server)
                .field("expected_url", expected_url)
                .finish(),
        }
    }
}

/// Guard releasing an in-flight per-server OAuth login slot on drop.
pub struct LoginGuard {
    logins: Arc<Mutex<HashSet<String>>>,
    server: String,
}

impl Drop for LoginGuard {
    fn drop(&mut self) {
        self.logins
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&self.server);
    }
}

/// Interactive host bridge wiring MCP elicitation and sampling to `Ask` and
/// the session's active model connection.
pub(crate) struct McpHost {
    ask: Arc<dyn ::execution::channel::Ask>,
    root: PathBuf,
    agent: Arc<agent::Agent>,
    idle: std::time::Duration,
    session_id: String,
    sampling_permits: Arc<tokio::sync::Semaphore>,
}

impl McpHost {
    pub(crate) fn new(
        ask: Arc<dyn ::execution::channel::Ask>,
        root: PathBuf,
        agent: Arc<agent::Agent>,
        idle: std::time::Duration,
        session_id: String,
    ) -> Self {
        Self {
            ask,
            root,
            agent,
            idle,
            session_id,
            sampling_permits: Arc::new(tokio::sync::Semaphore::new(MAX_CONCURRENT_SAMPLING)),
        }
    }

    fn scope(&self) -> ::execution::background::Scope {
        ::execution::background::Scope {
            root: self.root.clone(),
            owner: Some(::execution::background::Owner {
                session: self.session_id.clone(),
                request: None,
            }),
        }
    }

    async fn prompt_user(
        &self,
        server: &str,
        question: String,
        options: Vec<String>,
    ) -> Result<Option<String>, String> {
        let rx = self
            .ask
            .ask(
                self.scope(),
                &format!("mcp:{server}"),
                ::execution::channel::Asked {
                    question,
                    options,
                    back: true,
                },
            )?
            .ok_or_else(|| "host question channel unavailable".to_string())?;
        Ok(rx.await.ok().flatten())
    }

    async fn confirm_accept(
        &self,
        server: &str,
        message: String,
        accepted: Option<serde_json::Value>,
    ) -> mcp::ElicitOutcome {
        match self
            .prompt_user(server, message, vec!["Accept".into(), "Decline".into()])
            .await
        {
            Ok(Some(reply)) if reply == "Accept" => mcp::ElicitOutcome::Accept(accepted),
            Ok(Some(_)) => mcp::ElicitOutcome::Decline,
            Ok(None) => mcp::ElicitOutcome::Cancel,
            Err(why) => {
                tracing::warn!(target: "pi::mcp", server, error = %why, "elicitation prompt failed");
                mcp::ElicitOutcome::Cancel
            }
        }
    }
}

fn skip_label(existing: &[String]) -> String {
    let candidates = ["(skip)", "(skip field)"];
    for c in candidates {
        if !existing.iter().any(|o| o == c) {
            return c.to_string();
        }
    }
    let mut n = 2usize;
    loop {
        let candidate = format!("(skip-{n})");
        if !existing.iter().any(|o| o == &candidate) {
            return candidate;
        }
        n += 1;
    }
}

fn default_hint(kind: &mcp::ElicitFieldKind) -> Option<String> {
    match kind {
        mcp::ElicitFieldKind::Text { default: Some(d) } => Some(d.clone()),
        mcp::ElicitFieldKind::Boolean { default: Some(d) } => Some(d.to_string()),
        mcp::ElicitFieldKind::Number {
            default: Some(d), ..
        } => Some(d.to_string()),
        mcp::ElicitFieldKind::Choice {
            default: Some(d), ..
        } => Some(d.clone()),
        _ => None,
    }
}

fn clipped_preview(text: &str, limit: usize) -> String {
    let flat = pi_store::text::collapsed(text);
    let mut chars = flat.chars();
    let head: String = chars.by_ref().take(limit).collect();
    if chars.next().is_some() {
        format!("{head}…")
    } else {
        head
    }
}

fn unquote_uri(raw: &str) -> String {
    if raw.len() >= 2
        && ((raw.starts_with('"') && raw.ends_with('"'))
            || (raw.starts_with('\'') && raw.ends_with('\'')))
    {
        raw[1..raw.len() - 1].to_string()
    } else {
        raw.to_string()
    }
}

fn parse_elicit_value(
    kind: &mcp::ElicitFieldKind,
    reply: &str,
) -> Result<serde_json::Value, &'static str> {
    match kind {
        mcp::ElicitFieldKind::Text { .. } | mcp::ElicitFieldKind::Choice { .. } => {
            Ok(serde_json::Value::String(reply.to_string()))
        }
        mcp::ElicitFieldKind::Boolean { .. } => match reply.to_lowercase().as_str() {
            "true" | "yes" | "y" | "1" => Ok(serde_json::Value::Bool(true)),
            "false" | "no" | "n" | "0" => Ok(serde_json::Value::Bool(false)),
            _ => Err("expected true/false"),
        },
        mcp::ElicitFieldKind::Number { integer: true, .. } => reply
            .parse::<i64>()
            .map(serde_json::Value::from)
            .map_err(|_| "expected an integer"),
        mcp::ElicitFieldKind::Number { integer: false, .. } => reply
            .parse::<f64>()
            .ok()
            .and_then(serde_json::Number::from_f64)
            .map(serde_json::Value::Number)
            .ok_or("expected a finite number"),
    }
}

#[async_trait::async_trait]
impl mcp::Host for McpHost {
    fn supports_elicitation(&self) -> bool {
        true
    }

    fn supports_sampling(&self) -> bool {
        true
    }

    async fn elicit(&self, server: &str, request: mcp::ElicitRequest) -> mcp::ElicitOutcome {
        let prefix = format!("[mcp:{server}]");
        match request {
            mcp::ElicitRequest::Url { message, url } => {
                self.confirm_accept(server, format!("{prefix} {message}\n{url}"), None)
                    .await
            }
            mcp::ElicitRequest::Form { message, fields } => {
                if fields.is_empty() {
                    return self
                        .confirm_accept(
                            server,
                            format!("{prefix} {message}"),
                            Some(serde_json::json!({})),
                        )
                        .await;
                }
                let mut answers = serde_json::Map::new();
                for field in fields {
                    let label = field.title.as_deref().unwrap_or(&field.name);
                    let req_tag = if field.required {
                        "(required)"
                    } else {
                        "(optional)"
                    };
                    let mut prompt = format!("{prefix} {message}\n{label} {req_tag}");
                    if let Some(desc) = &field.description {
                        prompt.push_str(&format!(" — {desc}"));
                    }
                    if let Some(def) = default_hint(&field.kind) {
                        prompt.push_str(&format!(" (default: {def})"));
                    }
                    let (options, skip_token) = match &field.kind {
                        mcp::ElicitFieldKind::Choice { options, .. } => {
                            let mut opts = options.clone();
                            let skip = if !field.required
                                && opts.len() < crate::core::question::MAX_OPTIONS
                            {
                                let token = skip_label(&opts);
                                opts.push(token.clone());
                                Some(token)
                            } else {
                                None
                            };
                            (opts, skip)
                        }
                        mcp::ElicitFieldKind::Boolean { .. } => {
                            let mut opts = vec!["true".into(), "false".into()];
                            let skip = if !field.required {
                                let token = skip_label(&opts);
                                opts.push(token.clone());
                                Some(token)
                            } else {
                                None
                            };
                            (opts, skip)
                        }
                        mcp::ElicitFieldKind::Text { .. } | mcp::ElicitFieldKind::Number { .. } => {
                            if field.required {
                                (Vec::new(), None)
                            } else {
                                let token = "(skip)".to_string();
                                (vec![token.clone()], Some(token))
                            }
                        }
                    };

                    let mut current_prompt = prompt.clone();
                    let value = {
                        let mut parsed = None;
                        for attempt in 0..2 {
                            let reply = match self
                                .prompt_user(server, current_prompt.clone(), options.clone())
                                .await
                            {
                                Ok(Some(r)) => r,
                                Ok(None) => return mcp::ElicitOutcome::Cancel,
                                Err(why) => {
                                    tracing::warn!(target: "pi::mcp", server, field = %field.name, error = %why, "elicitation prompt failed");
                                    return mcp::ElicitOutcome::Cancel;
                                }
                            };
                            let reply = reply.trim();
                            if !field.required
                                && (reply.is_empty()
                                    || skip_token.as_deref().is_some_and(|s| s == reply))
                            {
                                break;
                            }
                            if field.required && reply.is_empty() {
                                if attempt == 0 {
                                    current_prompt = format!("{prompt}\n(value is required)");
                                    continue;
                                }
                                return mcp::ElicitOutcome::Decline;
                            }
                            match parse_elicit_value(&field.kind, reply) {
                                Ok(v) => {
                                    parsed = Some(v);
                                    break;
                                }
                                Err(reason) => {
                                    if attempt == 0 {
                                        current_prompt = format!("{prompt}\n(invalid: {reason})");
                                        continue;
                                    }
                                    return mcp::ElicitOutcome::Decline;
                                }
                            }
                        }
                        parsed
                    };
                    if let Some(v) = value {
                        answers.insert(field.name, v);
                    }
                }
                mcp::ElicitOutcome::Accept(Some(serde_json::Value::Object(answers)))
            }
        }
    }

    async fn sample(
        &self,
        server: &str,
        request: mcp::SampleRequest,
    ) -> Result<mcp::SampleResponse, String> {
        let _permit = self
            .sampling_permits
            .acquire()
            .await
            .map_err(|_| "sampling host closed".to_string())?;
        let max_tokens = request.max_tokens.clamp(1, 4096);
        let (wire, spec) = (self.agent.wire(), self.agent.spec());
        let model = spec.wire_model().to_string();
        let msg_count = request.messages.len();
        let input_bytes: usize = request.messages.iter().map(|m| m.text.len()).sum::<usize>()
            + request.system_prompt.as_deref().map_or(0, str::len);
        let system_note = if request.system_prompt.is_some() {
            ", with system prompt"
        } else {
            ""
        };
        let preview_src = request
            .messages
            .last()
            .map(|m| m.text.as_str())
            .unwrap_or_default();
        let preview = clipped_preview(preview_src, SAMPLE_PREVIEW_CHARS);
        let approval_prompt = format!(
            "[mcp:{server}] requests a model call on `{model}` ({msg_count} messages, {input_bytes} bytes, max {max_tokens} tokens{system_note}).\nPreview: {preview}\nAllow?"
        );
        let approval = self
            .prompt_user(
                server,
                approval_prompt,
                vec!["Allow".into(), "Decline".into()],
            )
            .await
            .map_err(|e| format!("sampling approval failed: {e}"))?;
        if approval.as_deref() != Some("Allow") {
            return Err("sampling request declined by user".into());
        }
        if !request.stop_sequences.is_empty() {
            tracing::debug!(
                target: "pi::mcp",
                server,
                count = request.stop_sequences.len(),
                "ignoring unsupported sampling stop_sequences"
            );
        }
        let messages = request
            .messages
            .into_iter()
            .map(|m| match m.role {
                mcp::SampleRole::User => llm::message::Message::user(m.text),
                mcp::SampleRole::Assistant => llm::message::Message::assistant_text(m.text),
            })
            .collect();
        let req = llm::request::Request {
            system: request.system_prompt,
            messages,
            tools: Vec::new(),
            max_output_tokens: Some(max_tokens.min(spec.max_output_tokens)),
            temperature: request.temperature.map(f64::from),
            effort: llm::request::Effort::Off,
            tool_choice: llm::request::ToolChoice::None,
            session_id: Some(self.session_id.clone()),
            restorations: Default::default(),
        };
        let mut acc = llm::stream::Accumulator::new(spec.model.clone());
        let mut stream = tokio::time::timeout(self.idle, wire.stream(spec, &req))
            .await
            .map_err(|_| "sampling failed: timed out waiting for response".to_string())?
            .map_err(|e| format!("sampling failed: {e}"))?;
        loop {
            let next = tokio::time::timeout(self.idle, stream.next())
                .await
                .map_err(|_| "sampling failed: stream stalled".to_string())?;
            let Some(ev) = next else {
                break;
            };
            acc.push(ev.map_err(|e| format!("sampling failed: {e}"))?);
        }
        let done = acc.finish();
        let stop_reason = match done.stop {
            llm::stream::StopReason::EndTurn => "endTurn",
            llm::stream::StopReason::MaxTokens => "maxTokens",
            llm::stream::StopReason::ToolUse => "toolUse",
            llm::stream::StopReason::Refusal => "refusal",
        };
        Ok(mcp::SampleResponse {
            model,
            text: done.message.text(),
            stop_reason: Some(stop_reason.into()),
        })
    }
}

/// A live workspace source shared by its registry and configuration owner.
#[derive(Clone)]
pub struct Live {
    inner: Arc<Mutex<Current>>,
    host: mcp::HostSlot,
    logins: Arc<Mutex<HashSet<String>>>,
}

impl Default for Live {
    fn default() -> Self {
        Self {
            inner: Arc::default(),
            host: Arc::new(Mutex::new(Arc::new(mcp::NoHost))),
            logins: Arc::default(),
        }
    }
}

#[derive(Default)]
struct Current {
    running: Option<Running>,
    generation: u64,
}

struct Running {
    servers: Arc<mcp::Servers>,
    root: PathBuf,
    seen: u64,
}

impl Running {
    fn new(servers: Arc<mcp::Servers>, root: PathBuf) -> Self {
        let seen = servers.generation();
        Self {
            servers,
            root,
            seen,
        }
    }
}

impl Current {
    fn replace(&mut self, running: Option<Running>) -> Option<Running> {
        self.generation += 1;
        std::mem::replace(&mut self.running, running)
    }

    fn generation(&mut self) -> u64 {
        if let Some(running) = &mut self.running {
            let now = running.servers.generation();
            if now != running.seen {
                running.seen = now;
                self.generation += 1;
            }
        }
        self.generation
    }
}

impl tool::Source for Live {
    fn tools(&self) -> Vec<Arc<dyn tool::Tool>> {
        self.running().map_or_else(Vec::new, |servers| {
            tool::Source::tools(&*servers)
                .into_iter()
                .map(|tool| {
                    Arc::new(OwnedTool {
                        tool,
                        _servers: servers.clone(),
                    }) as Arc<dyn tool::Tool>
                })
                .collect()
        })
    }
}

impl Live {
    /// Apply the workspace's configured servers when `enabled`, else stop them.
    pub fn sync_if(&self, config: &Config, root: &Path, enabled: bool) {
        if enabled {
            self.sync(config, root);
        } else {
            self.sync(&Config::default(), root);
        }
    }

    /// Apply the workspace's configured servers, retaining unchanged connections.
    pub fn sync(&self, config: &Config, root: &Path) {
        let specs = specifications(config);
        let old = {
            let mut current = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
            if specs.is_empty() {
                if current.running.is_none() {
                    return;
                }
                current.replace(None)
            } else {
                if current
                    .running
                    .as_ref()
                    .is_some_and(|running| running.root == root && running.servers.runs(&specs))
                {
                    return;
                }
                let servers = Arc::new(mcp::Servers::start_with_host(
                    specs,
                    root.to_path_buf(),
                    self.host.clone(),
                ));
                current.replace(Some(Running::new(servers, root.to_path_buf())))
            }
        };
        // A selected capability retains its connection set until that call lets go.
        drop(old);
    }

    /// The workspace revision of its connection set and advertised lists.
    pub fn generation(&self) -> u64 {
        self.inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .generation()
    }

    /// Install or replace the interactive host callbacks used by connected servers.
    /// Reconnects any server whose advertised capabilities no longer match.
    pub fn set_host(&self, host: Arc<dyn mcp::Host>) {
        *self.host.lock().unwrap_or_else(PoisonError::into_inner) = host;
        if let Some(servers) = self.running() {
            servers.sync_host_capabilities();
        }
    }

    /// Reserve an in-flight OAuth login slot for `server`. Returns `None` if a
    /// login for that server is already running.
    pub fn try_begin_login(&self, server: &str) -> Option<LoginGuard> {
        let mut logins = self.logins.lock().unwrap_or_else(PoisonError::into_inner);
        if logins.insert(server.to_string()) {
            Some(LoginGuard {
                logins: self.logins.clone(),
                server: server.to_string(),
            })
        } else {
            None
        }
    }

    /// Finish an OAuth login against the currently running server set, refusing
    /// to reconnect if the server's configured URL changed while logging in.
    pub fn finish_login(&self, server: &str, expected_url: &str) -> Result<(), String> {
        let servers = self
            .running()
            .ok_or_else(|| "no MCP servers running".to_string())?;
        let (url, _, _, _) = servers.oauth_target(server)?;
        if url != expected_url {
            return Err(format!(
                "MCP server `{server}` URL changed during login; run /mcp login {server} again"
            ));
        }
        servers.restart(Some(server)).map(|_| ())
    }

    /// Wait, up to `within`, for the running servers to come up or fail.
    pub async fn settled(&self, within: std::time::Duration) {
        if let Some(servers) = self.running() {
            servers.settled(within).await;
        }
    }

    fn running(&self) -> Option<Arc<mcp::Servers>> {
        self.inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .running
            .as_ref()
            .map(|running| running.servers.clone())
    }

    /// `/mcp`: bare, every server with its tools; `restart [name]` connects one,
    /// or all, again.
    pub fn command(&self, arg: &str) -> Step {
        let Some(servers) = self.running() else {
            // Asked for, it says how to add one; refused, only that there is none.
            return match arg.trim() {
                "" => Step::Handled(Listing::say([
                    "no MCP servers — add an [mcp.<name>] to ~/.pi/settings.toml",
                ])),
                _ => Step::Notice("no MCP servers".into()),
            };
        };
        let trimmed = arg.trim();
        if let Some(rest) = trimmed.strip_prefix("read")
            && (rest.is_empty() || rest.starts_with(char::is_whitespace))
        {
            let rest = rest.trim_start();
            if let Some((server, raw_uri)) = rest.split_once(char::is_whitespace) {
                let uri = unquote_uri(raw_uri.trim());
                if !uri.is_empty() {
                    return Step::Mcp(McpAction::ReadResource {
                        servers,
                        server: server.to_string(),
                        uri,
                    });
                }
            }
            return Step::Handled(Listing::say([USAGE]));
        }
        match trimmed.split_whitespace().collect::<Vec<_>>().as_slice() {
            [] => Step::Handled(describe(&servers)),
            ["restart", rest @ ..] if rest.len() <= 1 => {
                Step::Notice(match servers.restart(rest.first().copied()) {
                    Ok(1) if !rest.is_empty() => format!("{} restarting", rest[0]),
                    Ok(n) => format!("{n} MCP servers restarting"),
                    Err(e) => e,
                })
            }
            ["resources", rest @ ..] if rest.len() <= 1 => {
                Step::Handled(describe_resources(&servers, rest.first().copied()))
            }
            ["login", server] => match servers.oauth_target(server) {
                Ok((expected_url, oauth, oauth_dir, challenge)) => Step::Mcp(McpAction::Login {
                    live: self.clone(),
                    server: (*server).to_string(),
                    expected_url,
                    oauth,
                    oauth_dir,
                    challenge,
                }),
                Err(e) => Step::Notice(e),
            },
            ["logout", server] => {
                let result = servers.oauth_target(server).and_then(|(url, _, dir, _)| {
                    let removed = mcp::oauth::logout(&dir, server, &url)?;
                    if removed {
                        servers.restart(Some(server))?;
                        Ok(format!("logged out `{server}` and reconnecting"))
                    } else {
                        Ok(format!("no saved OAuth credentials for `{server}`"))
                    }
                });
                Step::Notice(result.unwrap_or_else(|e| e))
            }
            _ => Step::Handled(Listing::say([USAGE])),
        }
    }

    /// Every prompt the running servers offer.
    pub fn prompts(&self) -> Vec<mcp::Prompt> {
        self.running().map_or_else(Vec::new, |s| s.prompts())
    }

    /// Names accepted by the running set, including servers that are starting
    /// or failed. Requested only while a server-name argument is being edited.
    pub fn choices(&self) -> Vec<crate::input::commands::Choice> {
        self.running().map_or_else(Vec::new, |s| {
            s.names()
                .map(|name| crate::input::commands::Choice {
                    name: name.to_string(),
                    note: String::new(),
                })
                .collect()
        })
    }

    /// What each running server is doing, for `/status`.
    pub fn summary(&self) -> Vec<String> {
        self.running().map_or_else(Vec::new, |s| s.summary())
    }
}

fn describe(servers: &mcp::Servers) -> Listing {
    let prompts = servers.prompts();
    let resources = servers.resources(None);
    let templates = servers.templates(None);
    let mut rows = Vec::new();
    for s in servers.shown() {
        // The model reads `<server>__` and `[server]` on each tool;
        // here the server heads its own rows, so neither is repeated.
        let tag = format!("[{}] ", s.name);
        let prefix = format!("{}__", s.name);
        let status = if s.status == "auth required" {
            format!("auth required — run /mcp login {}", s.name)
        } else {
            s.status
        };
        rows.push(Row::new([s.name.clone(), status]));
        for (name, description) in s.tools {
            let name = name.strip_prefix(&prefix).unwrap_or(&name);
            let first = description.strip_prefix(&tag).unwrap_or(&description);
            rows.push(Row::new([format!("  {name}"), gist(first)]));
        }
        for p in prompts.iter().filter(|p| p.server == s.name) {
            rows.push(Row::new([format!("  {}", p.word()), gist(&p.description)]));
        }
        for r in resources.iter().filter(|r| r.server == s.name) {
            rows.push(Row::new([format!("  {}", r.uri), gist(&r.description)]));
        }
        for t in templates.iter().filter(|t| t.server == s.name) {
            rows.push(Row::new([
                format!("  {} [template]", t.uri_template),
                gist(&t.description),
            ]));
        }
    }
    Listing::of(rows)
}

fn describe_resources(servers: &mcp::Servers, name: Option<&str>) -> Listing {
    let resources = servers.resources(name);
    let templates = servers.templates(name);
    if resources.is_empty() && templates.is_empty() {
        return match name {
            Some(n) => match servers.server_status(n) {
                Ok(status) if status.contains("requires OAuth authentication") => {
                    Listing::say([format!("{status} — run /mcp login {n}")])
                }
                Ok(status) if status.starts_with("MCP server") => Listing::say([status]),
                Ok(status) => {
                    Listing::say([format!("no MCP resources listed for `{n}` ({status})")])
                }
                Err(e) => Listing::say([e]),
            },
            None => Listing::say(["no MCP resources listed"]),
        };
    }
    let mut rows = Vec::new();
    for r in resources {
        let mime = r
            .mime_type
            .as_deref()
            .map(|m| format!(" [{m}]"))
            .unwrap_or_default();
        rows.push(Row::new([
            format!("{} {}", r.server, r.uri),
            format!("{}{}", r.name, mime),
        ]));
    }
    for t in templates {
        rows.push(Row::new([
            format!("{} {} [template]", t.server, t.uri_template),
            gist(&t.description),
        ]));
    }
    Listing::of(rows)
}

fn specifications(config: &Config) -> Vec<(String, mcp::Spec)> {
    let oauth_dir = pi_store::mcp_oauth_dir();
    config
        .mcp
        .iter()
        .map(|(name, server)| {
            let spec = match (&server.command, &server.url) {
                (Some(command), _) => mcp::Spec::Stdio {
                    command: command.clone(),
                    args: server.args.clone(),
                    env: server.env(),
                },
                (None, url) => {
                    let oauth = server.oauth.as_ref().map(|o| {
                        let (client_id, client_secret, scopes) = o.resolved();
                        mcp::OAuthConfig {
                            client_id,
                            client_secret,
                            scopes,
                        }
                    });
                    mcp::Spec::Http {
                        url: url.clone().unwrap_or_default(),
                        headers: server.headers(),
                        oauth,
                        oauth_dir: oauth_dir.clone(),
                    }
                }
            };
            (name.clone(), spec)
        })
        .collect()
}

struct OwnedTool {
    tool: Arc<dyn tool::Tool>,
    _servers: Arc<mcp::Servers>,
}

#[async_trait::async_trait]
impl tool::Tool for OwnedTool {
    fn name(&self) -> &str {
        self.tool.name()
    }
    fn description(&self) -> &str {
        self.tool.description()
    }
    fn schema(&self) -> serde_json::Value {
        self.tool.schema()
    }
    fn tier(&self) -> tool::Tier {
        self.tool.tier()
    }
    fn tracks_writes(&self) -> bool {
        self.tool.tracks_writes()
    }
    fn model_request(
        &self,
        args: &serde_json::Value,
    ) -> (message::ModelRequest, Vec<message::Block>) {
        self.tool.model_request(args)
    }
    fn concurrency(&self) -> tool::Concurrency {
        self.tool.concurrency()
    }
    async fn execute(
        &self,
        args: serde_json::Value,
        ctx: &tool::Ctx,
    ) -> Result<tool::ToolOutput, tool::ToolError> {
        self.tool.execute(args, ctx).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clones_share_one_workspace_and_other_workspaces_remain_independent() {
        let first = Live::default();
        let clone = first.clone();
        let second = Live::default();
        let servers = Arc::new(mcp::Servers::start(Vec::new(), PathBuf::from("/first")));
        first
            .inner
            .lock()
            .unwrap()
            .replace(Some(Running::new(servers.clone(), "/first".into())));
        assert!(Arc::ptr_eq(&clone.running().unwrap(), &servers));
        assert!(second.running().is_none());
        assert_eq!(first.generation(), clone.generation());
        assert_eq!(second.generation(), 0);
        let before = first.generation();
        clone.sync(&Config::default(), Path::new("/first"));
        assert!(first.running().is_none());
        assert!(first.generation() > before);
        assert_eq!(second.generation(), 0);
        let cleared = first.generation();
        clone.sync(&Config::default(), Path::new("/first"));
        assert_eq!(
            first.generation(),
            cleared,
            "an unchanged empty set has no new revision"
        );
    }

    #[test]
    fn configuration_specs_are_pure_and_keep_workspace_launch_settings() {
        let config = Config::in_force(toml::from_str(
            "[mcp.local]\ncommand='fixture'\nargs=['arg']\n[mcp.remote]\nurl='https://fixture.invalid/mcp'\n",
        ).unwrap()).unwrap();
        let specs = specifications(&config);
        assert!(specs.iter().any(|(name, spec)| name == "local"
            && matches!(spec,
            mcp::Spec::Stdio { command, args, .. } if command == "fixture" && args == &["arg"])));
        assert!(specs.iter().any(|(name, spec)| name == "remote"
            && matches!(spec,
            mcp::Spec::Http { url, .. } if url == "https://fixture.invalid/mcp")));
    }

    #[test]
    fn a_selected_tool_keeps_its_connection_owner_after_reload() {
        let live = Live::default();
        let servers = Arc::new(mcp::Servers::start(Vec::new(), PathBuf::from("/workspace")));
        let weak = Arc::downgrade(&servers);
        live.inner
            .lock()
            .unwrap()
            .replace(Some(Running::new(servers.clone(), "/workspace".into())));
        let call = OwnedTool {
            tool: Arc::new(pi_tools::read::Read),
            _servers: servers,
        };
        live.sync(&Config::default(), Path::new("/workspace"));
        assert!(live.running().is_none());
        assert!(
            weak.upgrade().is_some(),
            "the selected call still owns its connections"
        );
        assert_eq!(tool::Tool::name(&call), "read");
        drop(call);
        assert!(
            weak.upgrade().is_none(),
            "the retired set closes after the call releases it"
        );
    }
}
