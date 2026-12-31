//! MCP servers as a source of tools, prompts, and resources.
//!
//! Each server starts in the background; its tools join the set once listed,
//! and leave when it stops. A server that cannot start, needs OAuth login, or
//! stopped stands in the set as a single tool whose description says why.

mod host;
pub mod oauth;
mod schema;

pub use host::{
    ElicitField, ElicitFieldKind, ElicitOutcome, ElicitRequest, Host, NoHost, SampleMessage,
    SampleRequest, SampleResponse, SampleRole,
};
pub use oauth::OAuthConfig;

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError, Weak};

use async_trait::async_trait;
use rmcp::model::{
    CallToolRequest, CallToolRequestParams, CancelledNotificationParam, ClientCapabilities,
    ClientConfig, ClientRequest, CreateMessageRequestMethod, ElicitRequestParams, ElicitResult,
    ElicitationAction, ElicitationCapability, ErrorData as McpError, FormElicitationCapability,
    GetPromptRequestParams, Implementation, NumberOrString, PaginatedRequestParams,
    ProgressNotificationParam, ProgressToken, ProtocolVersion, ReadResourceRequest,
    ReadResourceRequestParams, RequestParamsMeta, ResourceContents, RootsCapabilities,
    SamplingCapability, ServerResult, UrlElicitationCapability,
};
#[expect(
    deprecated,
    reason = "MCP roots, logging, and sampling remain supported protocol surfaces"
)]
use rmcp::model::{
    CreateMessageRequestParams, CreateMessageResult, ListRootsResult, LoggingLevel,
    LoggingMessageNotificationParam, Root, SamplingMessage, SamplingMessageContentBlock,
};
use rmcp::service::{
    ClientLifecycleMode, ClientServiceExt, NotificationContext, Peer, PeerRequestOptions,
    RequestContext, RoleClient,
};
use rmcp::transport::{StreamableHttpClientTransport, TokioChildProcess};
use serde_json::Value;
use tokio::io::AsyncReadExt;
use tool::{Ctx, Tier, Tool, ToolError, ToolOutput};

/// Shared mutable host handle for elicitation and sampling callbacks.
/// Updating the handle triggers reconnect for servers whose advertised
/// client capabilities change.
pub type HostSlot = Arc<Mutex<Arc<dyn Host>>>;

/// How a server is reached.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Spec {
    Stdio {
        command: String,
        args: Vec<String>,
        env: Vec<(String, String)>,
    },
    Http {
        url: String,
        headers: Vec<(String, String)>,
        oauth: Option<OAuthConfig>,
        oauth_dir: Option<PathBuf>,
    },
}

/// The servers of one config, running.
pub struct Servers {
    servers: Vec<Arc<Server>>,
    generation: Arc<AtomicU64>,
}

struct Server {
    name: String,
    spec: Spec,
    cwd: PathBuf,
    host: HostSlot,
    state: Mutex<State>,
    // Latest `WWW-Authenticate` challenge captured when an HTTP server returned 401.
    auth_challenge: Mutex<Option<String>>,
    // `(elicitation, sampling)` flags advertised on the current connection handshake.
    advertised_caps: Mutex<(bool, bool)>,
    // Active per-call progress callbacks keyed by numeric progress token string.
    progress: Mutex<HashMap<String, tool::Progress>>,
    next_progress: AtomicU64,
    // Monotonic sequence preventing slower earlier `list()` calls from overwriting newer ones.
    list_seq: AtomicU64,
    // Which connection may write `state`: a restart moves it on, so the one
    // it replaced cannot land a late word over the new one's.
    epoch: AtomicU64,
    task: Mutex<Option<tokio::task::AbortHandle>>,
    generation: Arc<AtomicU64>,
}

/// One server, as a person is shown it.
pub struct Shown {
    pub name: String,
    /// `starting`, `N tools`, `auth required — ...`, or `down: why`.
    pub status: String,
    /// Each tool's name as offered, and its description.
    pub tools: Vec<(String, String)>,
}

/// One resource advertised by a running server.
#[derive(Debug, Clone)]
pub struct Resource {
    pub server: String,
    pub uri: String,
    pub name: String,
    pub description: String,
    pub mime_type: Option<String>,
}

/// One RFC 6570 resource template advertised by a running server.
#[derive(Debug, Clone)]
pub struct ResourceTemplate {
    pub server: String,
    pub uri_template: String,
    pub name: String,
    pub description: String,
    pub mime_type: Option<String>,
}

/// One piece of content returned by `resources/read`.
#[derive(Debug, Clone)]
pub enum ResourceContent {
    Text {
        uri: String,
        mime_type: Option<String>,
        text: String,
    },
    Blob {
        uri: String,
        mime_type: Option<String>,
        bytes_len: usize,
    },
}

enum State {
    Starting,
    Up {
        tools: Vec<Arc<dyn Tool>>,
        prompts: Vec<Prompt>,
        resources: Vec<Resource>,
        templates: Vec<ResourceTemplate>,
        peer: Peer<RoleClient>,
    },
    AuthRequired(String),
    Down(String),
}

/// A prompt a server offers, run as `/<server>:<name>`.
#[derive(Clone)]
pub struct Prompt {
    pub server: String,
    pub name: String,
    pub description: String,
    // Its arguments' names, in the order typed words fill them.
    args: Vec<String>,
    peer: Peer<RoleClient>,
}

impl std::fmt::Debug for Prompt {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.word())
    }
}

impl Prompt {
    /// The word that runs it.
    pub fn word(&self) -> String {
        format!("/{}:{}", self.server, self.name)
    }

    /// The prompt's text with `typed` as its arguments: one argument takes
    /// all of it; with more, each takes a word and the last the rest.
    pub async fn text(&self, typed: &str) -> Result<String, String> {
        let mut params = GetPromptRequestParams::new(self.name.clone());
        let typed = typed.trim();
        if !typed.is_empty() && !self.args.is_empty() {
            params = params.with_arguments(fill(&self.args, typed));
        }
        let got = self
            .peer
            .get_prompt(params)
            .await
            .map_err(|e| format!("{}: {e}", self.word()))?;
        let texts: Vec<&str> = got
            .messages
            .iter()
            .filter_map(|m| m.content.as_text())
            .map(|t| t.text.as_str())
            .collect();
        if texts.is_empty() {
            return Err(format!("{} gave no text", self.word()));
        }
        Ok(texts.join("\n\n"))
    }
}

impl Servers {
    /// Start every server in the background without elicitation or sampling.
    pub fn start(specs: Vec<(String, Spec)>, cwd: PathBuf) -> Self {
        Self::start_with_host(specs, cwd, Arc::new(Mutex::new(Arc::new(NoHost))))
    }

    /// Start every server in the background, stdio ones in `cwd`, using `host`
    /// for elicitation and sampling callbacks.
    pub fn start_with_host(specs: Vec<(String, Spec)>, cwd: PathBuf, host: HostSlot) -> Self {
        let generation = Arc::new(AtomicU64::new(0));
        let servers = specs
            .into_iter()
            .map(|(name, spec)| {
                let initial_caps = {
                    let h = lock(&host).clone();
                    (h.supports_elicitation(), h.supports_sampling())
                };
                let server = Arc::new(Server {
                    name,
                    spec,
                    cwd: cwd.clone(),
                    host: host.clone(),
                    state: Mutex::new(State::Starting),
                    auth_challenge: Mutex::new(None),
                    advertised_caps: Mutex::new(initial_caps),
                    progress: Mutex::new(HashMap::new()),
                    next_progress: AtomicU64::new(1),
                    list_seq: AtomicU64::new(0),
                    epoch: AtomicU64::new(0),
                    task: Mutex::new(None),
                    generation: generation.clone(),
                });
                connect(&server);
                server
            })
            .collect();
        Self {
            servers,
            generation,
        }
    }

    /// The revision of this set's lists; another set cannot advance it.
    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::SeqCst)
    }

    /// Reconnect servers whose advertised `(elicitation, sampling)`
    /// capabilities no longer match the current host.
    pub fn sync_host_capabilities(&self) {
        for server in &self.servers {
            let desired = {
                let host = lock(&server.host).clone();
                (host.supports_elicitation(), host.supports_sampling())
            };
            let current = *lock(&server.advertised_caps);
            if desired != current {
                let _ = self.restart(Some(&server.name));
            }
        }
    }

    /// Return a human-readable status for `name`, or an error if unknown.
    pub fn server_status(&self, name: &str) -> Result<String, String> {
        let target = self
            .servers
            .iter()
            .find(|s| s.name == name)
            .ok_or_else(|| format!("no MCP server `{name}`"))?;
        Ok(match &*lock(&target.state) {
            State::Starting => format!("MCP server `{name}` is still starting"),
            State::Up {
                resources,
                templates,
                ..
            } => format!(
                "{} resources, {} templates",
                resources.len(),
                templates.len()
            ),
            State::AuthRequired(_) => format!("MCP server `{name}` requires OAuth authentication"),
            State::Down(why) => format!("MCP server `{name}` is down: {why}"),
        })
    }

    /// Drop the connection to `name`, or to every server when `None`, and
    /// connect again. Says how many it restarted, or that `name` is unknown.
    pub fn restart(&self, name: Option<&str>) -> Result<usize, String> {
        let chosen: Vec<_> = self
            .servers
            .iter()
            .filter(|s| name.is_none_or(|n| s.name == n))
            .collect();
        if chosen.is_empty() {
            return Err(format!("no MCP server `{}`", name.unwrap_or_default()));
        }
        for server in &chosen {
            if let Some(task) = lock(&server.task).take() {
                task.abort();
            }
            lock(&server.progress).clear();
            *lock(&server.auth_challenge) = None;
            {
                let mut state = lock(&server.state);
                server.epoch.fetch_add(1, Ordering::SeqCst);
                *state = State::Starting;
                server.generation.fetch_add(1, Ordering::SeqCst);
            }
            connect(server);
        }
        Ok(chosen.len())
    }

    /// The names restart accepts, including servers that are not connected.
    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.servers.iter().map(|s| s.name.as_str())
    }

    /// Every server, its status and the tools it offers.
    pub fn shown(&self) -> Vec<Shown> {
        self.servers
            .iter()
            .map(|s| {
                let (status, tools) = match &*lock(&s.state) {
                    State::Starting => ("starting".to_string(), Vec::new()),
                    State::Up {
                        tools,
                        resources,
                        templates,
                        ..
                    } => {
                        let mut counts = vec![format!("{} tools", tools.len())];
                        if !resources.is_empty() {
                            counts.push(format!("{} resources", resources.len()));
                        }
                        if !templates.is_empty() {
                            counts.push(format!("{} templates", templates.len()));
                        }
                        (
                            counts.join(", "),
                            tools
                                .iter()
                                .map(|t| (t.name().to_string(), t.description().to_string()))
                                .collect(),
                        )
                    }
                    State::AuthRequired(_) => ("auth required".to_string(), Vec::new()),
                    State::Down(why) => (format!("down: {why}"), Vec::new()),
                };
                Shown {
                    name: s.name.clone(),
                    status,
                    tools,
                }
            })
            .collect()
    }

    /// Every prompt of every server that is up.
    pub fn prompts(&self) -> Vec<Prompt> {
        self.servers
            .iter()
            .flat_map(|s| match &*lock(&s.state) {
                State::Up { prompts, .. } => prompts.clone(),
                _ => Vec::new(),
            })
            .collect()
    }

    /// Every resource of every server that is up (optionally narrowed to `name`).
    pub fn resources(&self, name: Option<&str>) -> Vec<Resource> {
        self.servers
            .iter()
            .filter(|s| name.is_none_or(|n| s.name == n))
            .flat_map(|s| match &*lock(&s.state) {
                State::Up { resources, .. } => resources.clone(),
                _ => Vec::new(),
            })
            .collect()
    }

    /// Every resource template of every server that is up (optionally narrowed to `name`).
    pub fn templates(&self, name: Option<&str>) -> Vec<ResourceTemplate> {
        self.servers
            .iter()
            .filter(|s| name.is_none_or(|n| s.name == n))
            .flat_map(|s| match &*lock(&s.state) {
                State::Up { templates, .. } => templates.clone(),
                _ => Vec::new(),
            })
            .collect()
    }

    /// Read one resource URI from `server`.
    pub async fn read_resource(
        &self,
        server: &str,
        uri: &str,
    ) -> Result<Vec<ResourceContent>, String> {
        let target = self
            .servers
            .iter()
            .find(|s| s.name == server)
            .ok_or_else(|| format!("no MCP server `{server}`"))?;
        let peer = match &*lock(&target.state) {
            State::Up { peer, .. } => peer.clone(),
            State::Starting => return Err(format!("MCP server `{server}` is still starting")),
            State::AuthRequired(_) => {
                return Err(format!(
                    "MCP server `{server}` requires OAuth authentication"
                ));
            }
            State::Down(why) => return Err(format!("MCP server `{server}` is down: {why}")),
        };
        read_resource_with_peer(&peer, uri)
            .await
            .map_err(|e| format!("{server}: {e}"))
    }

    /// Return HTTP OAuth connection metadata for `server`.
    pub fn oauth_target(
        &self,
        server: &str,
    ) -> Result<(String, OAuthConfig, PathBuf, Option<String>), String> {
        let target = self
            .servers
            .iter()
            .find(|s| s.name == server)
            .ok_or_else(|| format!("no MCP server `{server}`"))?;
        match &target.spec {
            Spec::Http {
                url,
                headers,
                oauth,
                oauth_dir,
                ..
            } => {
                if has_auth_header(headers) {
                    return Err(format!(
                        "MCP server `{server}` uses a static Authorization header; remove it before using OAuth"
                    ));
                }
                let dir = oauth_dir.clone().ok_or_else(|| {
                    format!("no OAuth credential directory configured for `{server}`")
                })?;
                let challenge = lock(&target.auth_challenge).clone();
                Ok((
                    url.clone(),
                    oauth.clone().unwrap_or_default(),
                    dir,
                    challenge,
                ))
            }
            Spec::Stdio { .. } => Err(format!("MCP server `{server}` uses stdio, not HTTP/OAuth")),
        }
    }

    /// Whether these run exactly `specs`: the same names reached the same way.
    pub fn runs(&self, specs: &[(String, Spec)]) -> bool {
        self.servers.len() == specs.len()
            && self
                .servers
                .iter()
                .zip(specs)
                .all(|(s, (name, spec))| s.name == *name && s.spec == *spec)
    }

    /// Wait, up to `within`, for every server to be up or down: a one-shot run
    /// asks once, and a server still starting would have no tools to offer it.
    pub async fn settled(&self, within: std::time::Duration) {
        let deadline = tokio::time::Instant::now() + within;
        while tokio::time::Instant::now() < deadline
            && self
                .servers
                .iter()
                .any(|s| matches!(*lock(&s.state), State::Starting))
        {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    }

    /// One line per server, for a status listing.
    pub fn summary(&self) -> Vec<String> {
        self.shown()
            .into_iter()
            .map(|s| format!("{} {}", s.name, s.status))
            .collect()
    }
}

impl Drop for Servers {
    // A dropped connection stops its server: a stdio child is killed with it.
    fn drop(&mut self) {
        for server in &self.servers {
            if let Some(task) = lock(&server.task).take() {
                task.abort();
            }
        }
    }
}

impl tool::Source for Servers {
    fn tools(&self) -> Vec<Arc<dyn Tool>> {
        let mut out = Vec::new();
        for server in &self.servers {
            match &*lock(&server.state) {
                State::Starting => {}
                State::Up { tools, .. } => out.extend(tools.iter().cloned()),
                State::AuthRequired(why) => out.push(Arc::new(Down {
                    name: tool_name(&server.name, STAND_IN),
                    description: format!(
                        "MCP server `{}` requires OAuth authentication ({}).",
                        server.name,
                        sanitize_challenge(why)
                    ),
                })),
                State::Down(why) => out.push(Arc::new(Down {
                    name: tool_name(&server.name, STAND_IN),
                    description: format!(
                        "MCP server `{}` is not running: {why}. \
                         Its tools become available when the server starts. \
                         A call to this entry reports only this problem.",
                        server.name
                    ),
                })),
            }
        }
        out
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

fn connect(server: &Arc<Server>) {
    let epoch = server.epoch.load(Ordering::SeqCst);
    let task = tokio::spawn(run(server.clone(), epoch));
    *lock(&server.task) = Some(task.abort_handle());
}

// Write `state` only while `epoch` is still the server's connection.
fn set(server: &Server, epoch: u64, state: State) {
    let mut now = lock(&server.state);
    if server.epoch.load(Ordering::SeqCst) == epoch {
        *now = state;
        server.generation.fetch_add(1, Ordering::SeqCst);
    }
}

fn has_auth_header(headers: &[(String, String)]) -> bool {
    headers
        .iter()
        .any(|(k, _)| k.eq_ignore_ascii_case("authorization"))
}

// Connect, list, then wait for the connection to end, saying why it did.
async fn run(server: Arc<Server>, epoch: u64) {
    let handler = Handler {
        server: Arc::downgrade(&server),
        epoch,
    };
    let lifecycle = ClientLifecycleMode::Auto {
        preferred_versions: vec![ProtocolVersion::LATEST],
        legacy_version: Some(ProtocolVersion::LATEST_WITH_INITIALIZE),
    };
    let (running, stderr) = match &server.spec {
        Spec::Stdio { command, args, env } => {
            let mut cmd = tokio::process::Command::new(command);
            cmd.args(args)
                .envs(env.iter().cloned())
                .current_dir(&server.cwd);
            let spawned = TokioChildProcess::builder(cmd)
                .stderr(std::process::Stdio::piped())
                .spawn();
            let (transport, stderr) = match spawned {
                Ok(spawned) => spawned,
                Err(e) => return down(&server, epoch, format!("`{command}` did not start: {e}")),
            };
            let stderr = stderr.map(|s| tokio::spawn(tail(s, server.name.clone())));
            (
                answered(handler.serve_with_lifecycle(transport, lifecycle)).await,
                stderr,
            )
        }
        Spec::Http {
            url,
            headers,
            oauth,
            oauth_dir,
        } => {
            let mut config =
                rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig::with_uri(
                    url.as_str(),
                );
            let mut map = std::collections::HashMap::new();
            for (k, v) in headers {
                match (
                    http::HeaderName::try_from(k.as_str()),
                    http::HeaderValue::try_from(v.as_str()),
                ) {
                    (Ok(k), Ok(v)) => {
                        map.insert(k, v);
                    }
                    _ => {
                        return down(
                            &server,
                            epoch,
                            format!("header `{k}` is not a valid header"),
                        );
                    }
                }
            }
            config = config.custom_headers(map);
            let use_auth = !has_auth_header(headers)
                && oauth_dir.as_deref().is_some_and(|dir| {
                    oauth.is_some() || oauth::has_credentials(dir, &server.name, url)
                });
            let result = if use_auth {
                let dir = oauth_dir.as_deref().expect("checked");
                match oauth::build_auth_client(dir, &server.name, url).await {
                    Ok(client) => {
                        let transport = StreamableHttpClientTransport::with_client(client, config);
                        answered(handler.serve_with_lifecycle(transport, lifecycle)).await
                    }
                    Err(why) => Err(HandshakeError::Other(why)),
                }
            } else {
                let transport = StreamableHttpClientTransport::from_config(config);
                answered(handler.serve_with_lifecycle(transport, lifecycle)).await
            };
            (result, None)
        }
    };
    let running = match running {
        Ok(running) => {
            *lock(&server.auth_challenge) = None;
            running
        }
        Err(e) => {
            // What it left running may hold stderr open past the server's
            // own end, so its last words get a moment and no more.
            let said = match stderr {
                Some(mut t) => match tokio::time::timeout(STDERR_GRACE, &mut t).await {
                    Ok(said) => said.unwrap_or_default(),
                    Err(_) => {
                        t.abort();
                        String::new()
                    }
                },
                None => String::new(),
            };
            if let HandshakeError::Init(ref init_err) = e
                && let Some(challenge) = init_err.auth_challenge()
            {
                let challenge = challenge.to_string();
                *lock(&server.auth_challenge) = Some(challenge.clone());
                tracing::warn!(target: "pi::mcp", server = %server.name, "server requires OAuth");
                set(&server, epoch, State::AuthRequired(challenge));
                return;
            }
            return down(&server, epoch, with_stderr(e.to_string(), &said));
        }
    };
    list(&server, epoch, running.peer()).await;
    let ended = match running.waiting().await {
        Ok(reason) => format!("stopped ({reason:?})"),
        Err(e) => format!("stopped: {e}"),
    };
    down(&server, epoch, ended);
}

enum HandshakeError {
    Init(Box<rmcp::service::ClientInitializeError>),
    Other(String),
}

impl std::fmt::Display for HandshakeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Init(err) => write!(f, "{err}"),
            Self::Other(msg) => f.write_str(msg),
        }
    }
}

fn sanitize_challenge(raw: &str) -> String {
    let clean: String = raw
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(200)
        .collect();
    clean.trim().to_string()
}

// How long a server has to answer the handshake before it is taken as down.
const HANDSHAKE: std::time::Duration = std::time::Duration::from_secs(30);
const STDERR_GRACE: std::time::Duration = std::time::Duration::from_secs(1);
const LIST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);
const READ_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);
const MAX_PAGES: usize = 100;

// The handshake's outcome, preserving `ClientInitializeError` so OAuth
// challenges can be read structurally via `auth_challenge()`.
async fn answered<T>(
    handshake: impl std::future::Future<Output = Result<T, rmcp::service::ClientInitializeError>>,
) -> Result<T, HandshakeError> {
    match tokio::time::timeout(HANDSHAKE, handshake).await {
        Ok(Ok(done)) => Ok(done),
        Ok(Err(err)) => Err(HandshakeError::Init(Box::new(err))),
        Err(_) => Err(HandshakeError::Other(format!(
            "no answer to the handshake within {}s",
            HANDSHAKE.as_secs()
        ))),
    }
}

async fn list_paginated<T, F, Fut>(
    kind: &str,
    server_name: &str,
    mut fetch: F,
) -> Result<Vec<T>, String>
where
    F: FnMut(Option<PaginatedRequestParams>) -> Fut,
    Fut: std::future::Future<Output = Result<(Vec<T>, Option<String>), String>>,
{
    let mut items = Vec::new();
    let mut cursor: Option<String> = None;
    let mut seen_cursors = HashSet::new();
    for _ in 0..MAX_PAGES {
        let params = cursor
            .take()
            .map(|c| PaginatedRequestParams::default().with_cursor(Some(c)));
        let (page, next) = tokio::time::timeout(LIST_TIMEOUT, fetch(params))
            .await
            .map_err(|_| format!("{kind} timed out after {}s", LIST_TIMEOUT.as_secs()))??;
        items.extend(page);
        match next {
            Some(c) if !c.is_empty() => {
                if !seen_cursors.insert(c.clone()) {
                    tracing::warn!(target: "pi::mcp", server = %server_name, kind, "cyclic pagination cursor stopped");
                    break;
                }
                cursor = Some(c);
            }
            _ => return Ok(items),
        }
    }
    tracing::warn!(target: "pi::mcp", server = %server_name, kind, "pagination cap reached");
    Ok(items)
}

// The server's tools, prompts, and resources, read again: at start, and
// whenever it says one changed.
async fn list(server: &Arc<Server>, epoch: u64, peer: &Peer<RoleClient>) {
    let seq = server.list_seq.fetch_add(1, Ordering::SeqCst) + 1;
    let info = peer.peer_info();
    let offers_prompts = info
        .as_ref()
        .is_some_and(|info| info.capabilities.prompts.is_some());
    let offers_resources = info
        .as_ref()
        .is_some_and(|info| info.capabilities.resources.is_some());
    let (prompts_res, resources_res, templates_res, tools) = tokio::join!(
        async {
            if offers_prompts {
                list_paginated("prompts/list", &server.name, |p| async move {
                    peer.list_prompts(p)
                        .await
                        .map(|r| (r.prompts, r.next_cursor))
                        .map_err(|e| e.to_string())
                })
                .await
            } else {
                Ok(Vec::new())
            }
        },
        async {
            if offers_resources {
                list_paginated("resources/list", &server.name, |p| async move {
                    peer.list_resources(p)
                        .await
                        .map(|r| (r.resources, r.next_cursor))
                        .map_err(|e| e.to_string())
                })
                .await
            } else {
                Ok(Vec::new())
            }
        },
        async {
            if offers_resources {
                list_paginated("resources/templates/list", &server.name, |p| async move {
                    peer.list_resource_templates(p)
                        .await
                        .map(|r| (r.resource_templates, r.next_cursor))
                        .map_err(|e| e.to_string())
                })
                .await
            } else {
                Ok(Vec::new())
            }
        },
        tokio::time::timeout(LIST_TIMEOUT, peer.list_all_tools())
    );
    let (prev_prompts, prev_resources, prev_templates) = match &*lock(&server.state) {
        State::Up {
            prompts,
            resources,
            templates,
            ..
        } => (prompts.clone(), resources.clone(), templates.clone()),
        _ => (Vec::new(), Vec::new(), Vec::new()),
    };
    let prompts: Vec<Prompt> = match prompts_res {
        Ok(list) => list
            .into_iter()
            .map(|p| Prompt {
                server: server.name.clone(),
                name: p.name,
                description: p.description.unwrap_or_default(),
                args: p
                    .arguments
                    .unwrap_or_default()
                    .into_iter()
                    .map(|a| a.name)
                    .collect(),
                peer: peer.clone(),
            })
            .collect(),
        Err(why) => {
            tracing::warn!(target: "pi::mcp", server = %server.name, %why, "prompt listing failed");
            prev_prompts
        }
    };
    let resources: Vec<Resource> = match resources_res {
        Ok(list) => list
            .into_iter()
            .map(|r| Resource {
                server: server.name.clone(),
                uri: r.uri,
                name: r.name,
                description: r.description.unwrap_or_default(),
                mime_type: r.mime_type,
            })
            .collect(),
        Err(why) => {
            tracing::warn!(target: "pi::mcp", server = %server.name, %why, "resource listing failed");
            prev_resources
        }
    };
    let templates: Vec<ResourceTemplate> = match templates_res {
        Ok(list) => list
            .into_iter()
            .map(|t| ResourceTemplate {
                server: server.name.clone(),
                uri_template: t.uri_template,
                name: t.name,
                description: t.description.unwrap_or_default(),
                mime_type: t.mime_type,
            })
            .collect(),
        Err(why) => {
            tracing::warn!(target: "pi::mcp", server = %server.name, %why, "resource template listing failed");
            prev_templates
        }
    };
    let tools = match tools {
        Ok(res) => res.map_err(|e| e.to_string()),
        Err(_) => Err(format!("timed out after {}s", LIST_TIMEOUT.as_secs())),
    };
    match tools {
        Ok(listed) => {
            if server.list_seq.load(Ordering::SeqCst) != seq {
                return;
            }
            let mut raw_names: Vec<String> = listed.iter().map(|t| t.name.to_string()).collect();
            if offers_resources {
                raw_names.push("list_resources".into());
                raw_names.push("read_resource".into());
            }
            let names = tool_names(&server.name, raw_names.iter().map(String::as_str));
            let mut tools: Vec<Arc<dyn Tool>> = listed
                .into_iter()
                .zip(names.iter())
                .map(|(t, name)| {
                    let (schema, described) = with_description(schema::inlined(&Value::Object(
                        (*t.input_schema).clone(),
                    )));
                    Arc::new(Remote {
                        name: name.clone(),
                        remote: t.name.to_string(),
                        description: format!(
                            "[{}] {}",
                            server.name,
                            t.description.as_deref().unwrap_or("")
                        ),
                        schema,
                        described,
                        server: Arc::downgrade(server),
                        peer: peer.clone(),
                    }) as Arc<dyn Tool>
                })
                .collect();
            if offers_resources {
                let extra = &names[tools.len()..];
                tools.push(Arc::new(ListResourcesTool {
                    name: extra[0].clone(),
                    server_name: server.name.clone(),
                    server: Arc::downgrade(server),
                }));
                tools.push(Arc::new(ReadResourceTool {
                    name: extra[1].clone(),
                    server_name: server.name.clone(),
                    peer: peer.clone(),
                }));
            }
            set(
                server,
                epoch,
                State::Up {
                    tools,
                    prompts,
                    resources,
                    templates,
                    peer: peer.clone(),
                },
            );
        }
        Err(e) => {
            if server.list_seq.load(Ordering::SeqCst) == seq {
                down(server, epoch, format!("could not list its tools: {e}"));
            }
        }
    }
}

async fn read_resource_with_peer(
    peer: &Peer<RoleClient>,
    uri: &str,
) -> Result<Vec<ResourceContent>, String> {
    let result = tokio::time::timeout(
        READ_TIMEOUT,
        peer.read_resource(ReadResourceRequestParams::new(uri.to_string())),
    )
    .await
    .map_err(|_| {
        format!(
            "reading `{uri}` timed out after {}s",
            READ_TIMEOUT.as_secs()
        )
    })?
    .map_err(|e| format!("failed to read `{uri}`: {e}"))?;
    convert_resource_contents(result)
}

fn convert_resource_contents(
    result: rmcp::model::ReadResourceResult,
) -> Result<Vec<ResourceContent>, String> {
    let max = tool::limit::MAX_BYTES as usize;
    let mut total = 0usize;
    let mut out = Vec::with_capacity(result.contents.len());
    for item in result.contents {
        match item {
            ResourceContents::TextResourceContents {
                uri,
                mime_type,
                text,
                ..
            } => {
                total = total.saturating_add(text.len());
                if total > max {
                    return Err(format!(
                        "resource `{uri}` exceeded {max}-byte limit while reading"
                    ));
                }
                out.push(ResourceContent::Text {
                    uri,
                    mime_type,
                    text,
                });
            }
            ResourceContents::BlobResourceContents {
                uri,
                mime_type,
                blob,
                ..
            } => {
                let bytes_len = blob.len();
                out.push(ResourceContent::Blob {
                    uri,
                    mime_type,
                    bytes_len,
                });
            }
            _ => {}
        }
    }
    Ok(out)
}

fn down(server: &Server, epoch: u64, why: String) {
    tracing::warn!(target: "pi::mcp", server = %server.name, %why, "server down");
    set(server, epoch, State::Down(why));
}

fn with_stderr(why: String, said: &str) -> String {
    let said = said.trim();
    if said.is_empty() {
        why
    } else {
        format!("{why}; it said: {said}")
    }
}

// Read a server's stderr to its end: every line to the log, the last few
// hundred bytes kept to say why it would not start.
async fn tail(mut stderr: tokio::process::ChildStderr, name: String) -> String {
    const KEEP: usize = 512;
    let mut kept: Vec<u8> = Vec::new();
    let mut chunk = [0u8; 4096];
    while let Ok(n) = stderr.read(&mut chunk).await {
        if n == 0 {
            break;
        }
        tracing::debug!(target: "pi::mcp", server = %name, said = %String::from_utf8_lossy(&chunk[..n]));
        kept.extend_from_slice(&chunk[..n]);
        if kept.len() > 2 * KEEP {
            kept.drain(..kept.len() - KEEP);
        }
    }
    let text = String::from_utf8_lossy(&kept);
    llm::slice::tail_bytes(&text, KEEP).to_string()
}

// The longest name every provider takes.
const NAME_MAX: usize = 64;

// What a server that is down stands in the set as.
const STAND_IN: &str = "unavailable";

/// `<server>__<tool>`, in the characters every provider takes, within 64.
fn tool_name(server: &str, tool: &str) -> String {
    format!("{server}__{tool}")
        .chars()
        .map(|c| if tool::name_char(c) { c } else { '_' })
        .take(NAME_MAX)
        .collect()
}

/// One server's tools' names, in order, each its own: `read.file` and
/// `read_file`, or two cut at the same 64 characters, would otherwise answer
/// to one name. The stand-in's name is never given to a real tool, so a call
/// to it never reaches a tool the server offered.
fn tool_names<'a>(server: &str, tools: impl Iterator<Item = &'a str>) -> Vec<String> {
    let mut taken = HashSet::from([tool_name(server, STAND_IN)]);
    tools
        .map(|tool| {
            let base = tool_name(server, tool);
            let mut name = base.clone();
            let mut n = 2;
            while !taken.insert(name.clone()) {
                let suffix = format!("_{n}");
                let kept: String = base.chars().take(NAME_MAX - suffix.len()).collect();
                name = format!("{kept}{suffix}");
                n += 1;
            }
            name
        })
        .collect()
}

fn file_uri(path: &Path) -> String {
    let abs = path.canonicalize().unwrap_or_else(|_| {
        if path.is_absolute() {
            path.to_path_buf()
        } else {
            std::env::current_dir()
                .map(|cwd| cwd.join(path))
                .unwrap_or_else(|_| path.to_path_buf())
        }
    });
    let raw = abs.to_string_lossy();
    let mut out = String::with_capacity(raw.len() + 8);
    out.push_str("file://");
    for byte in raw.bytes() {
        if byte.is_ascii_alphanumeric() || b"/-_.~".contains(&byte) {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

fn parse_elicit_request(params: ElicitRequestParams) -> Result<ElicitRequest, String> {
    match params {
        ElicitRequestParams::FormElicitationParams {
            message,
            requested_schema,
            ..
        } => {
            let value = serde_json::to_value(&requested_schema)
                .map_err(|e| format!("invalid elicitation schema: {e}"))?;
            let props = value
                .get("properties")
                .and_then(Value::as_object)
                .ok_or_else(|| "elicitation schema missing object `properties`".to_string())?;
            let required: HashSet<String> = value
                .get("required")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default();
            let mut fields = Vec::with_capacity(props.len());
            for (name, schema) in props {
                let title = schema
                    .get("title")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                let description = schema
                    .get("description")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                let is_required = required.contains(name);
                let kind = if let Some(opts) = schema.get("enum").and_then(Value::as_array) {
                    let mut options = Vec::with_capacity(opts.len());
                    for opt in opts {
                        let s = opt.as_str().ok_or_else(|| {
                            format!("elicitation enum field `{name}` contains non-string option")
                        })?;
                        options.push(s.to_string());
                    }
                    if options.is_empty() {
                        return Err(format!("elicitation enum field `{name}` is empty"));
                    }
                    let default = match schema.get("default") {
                        None => None,
                        Some(v) => {
                            let s = v.as_str().ok_or_else(|| {
                                format!("elicitation field `{name}` default must be a string")
                            })?;
                            if !options.iter().any(|o| o == s) {
                                return Err(format!(
                                    "elicitation field `{name}` default `{s}` is not in enum"
                                ));
                            }
                            Some(s.to_string())
                        }
                    };
                    ElicitFieldKind::Choice { options, default }
                } else {
                    match schema.get("type").and_then(Value::as_str) {
                        Some("boolean") => ElicitFieldKind::Boolean {
                            default: schema.get("default").and_then(Value::as_bool),
                        },
                        Some("integer") => {
                            let default = match schema.get("default") {
                                None => None,
                                Some(v) => {
                                    let n = v.as_i64().ok_or_else(|| {
                                        format!(
                                            "elicitation integer field `{name}` default must be an integer"
                                        )
                                    })?;
                                    Some(n as f64)
                                }
                            };
                            ElicitFieldKind::Number {
                                integer: true,
                                default,
                            }
                        }
                        Some("number") => ElicitFieldKind::Number {
                            integer: false,
                            default: schema.get("default").and_then(Value::as_f64),
                        },
                        Some("string") => ElicitFieldKind::Text {
                            default: schema
                                .get("default")
                                .and_then(Value::as_str)
                                .map(str::to_string),
                        },
                        other => {
                            return Err(format!(
                                "unsupported elicitation field type `{}` for `{name}`",
                                other.unwrap_or("<missing>")
                            ));
                        }
                    }
                };
                fields.push(ElicitField {
                    name: name.clone(),
                    title,
                    description,
                    required: is_required,
                    kind,
                });
            }
            Ok(ElicitRequest::Form { message, fields })
        }
        ElicitRequestParams::UrlElicitationParams { message, url, .. } => {
            let parsed = reqwest::Url::parse(&url)
                .map_err(|e| format!("invalid elicitation URL `{url}`: {e}"))?;
            if !matches!(parsed.scheme(), "http" | "https") {
                return Err(format!(
                    "refusing unsupported elicitation URL scheme `{}`",
                    parsed.scheme()
                ));
            }
            Ok(ElicitRequest::Url { message, url })
        }
        _ => Err("unsupported elicitation mode".into()),
    }
}

// Hears server requests and notifications.
#[derive(Clone)]
struct Handler {
    server: Weak<Server>,
    epoch: u64,
}

impl rmcp::ClientHandler for Handler {
    fn get_info(&self) -> ClientConfig {
        let mut caps = ClientCapabilities::default();
        caps.roots = Some(RootsCapabilities::default());
        if let Some(server) = self.server.upgrade() {
            let host = lock(&server.host).clone();
            let caps_pair = (host.supports_elicitation(), host.supports_sampling());
            *lock(&server.advertised_caps) = caps_pair;
            if caps_pair.0 {
                caps.elicitation = Some(
                    ElicitationCapability::new()
                        .with_form(FormElicitationCapability::new())
                        .with_url(UrlElicitationCapability::new()),
                );
            }
            if caps_pair.1 {
                caps.sampling = Some(SamplingCapability::default());
            }
        }
        ClientConfig::new(caps, Implementation::new("pi", env!("CARGO_PKG_VERSION")))
    }

    #[expect(deprecated, reason = "MCP roots remains a supported protocol surface")]
    async fn list_roots(
        &self,
        _context: RequestContext<RoleClient>,
    ) -> Result<ListRootsResult, McpError> {
        let Some(server) = self.server.upgrade() else {
            return Ok(ListRootsResult::default());
        };
        let uri = file_uri(&server.cwd);
        let name = server
            .cwd
            .file_name()
            .and_then(|n| n.to_str())
            .map(str::to_string);
        let root = match name {
            Some(name) => Root::new(uri).with_name(name),
            None => Root::new(uri),
        };
        Ok(ListRootsResult::new(vec![root]))
    }

    async fn create_elicitation(
        &self,
        request: ElicitRequestParams,
        context: RequestContext<RoleClient>,
    ) -> Result<ElicitResult, McpError> {
        let Some(server) = self.server.upgrade() else {
            return Ok(ElicitResult::new(ElicitationAction::Decline));
        };
        let host = lock(&server.host).clone();
        if !host.supports_elicitation() {
            return Ok(ElicitResult::new(ElicitationAction::Decline));
        }
        let parsed =
            parse_elicit_request(request).map_err(|why| McpError::invalid_params(why, None))?;
        let outcome = tokio::select! {
            out = host.elicit(&server.name, parsed) => out,
            _ = context.ct.cancelled() => ElicitOutcome::Cancel,
        };
        Ok(match outcome {
            ElicitOutcome::Accept(Some(content)) => {
                ElicitResult::new(ElicitationAction::Accept).with_content(content)
            }
            ElicitOutcome::Accept(None) => ElicitResult::new(ElicitationAction::Accept),
            ElicitOutcome::Decline => ElicitResult::new(ElicitationAction::Decline),
            ElicitOutcome::Cancel => ElicitResult::new(ElicitationAction::Cancel),
        })
    }

    #[expect(deprecated, reason = "MCP sampling support per user request")]
    async fn create_message(
        &self,
        params: CreateMessageRequestParams,
        context: RequestContext<RoleClient>,
    ) -> Result<CreateMessageResult, McpError> {
        let Some(server) = self.server.upgrade() else {
            return Err(McpError::method_not_found::<CreateMessageRequestMethod>());
        };
        let host = lock(&server.host).clone();
        if !host.supports_sampling() {
            return Err(McpError::method_not_found::<CreateMessageRequestMethod>());
        }
        if params.max_tokens == 0 {
            return Err(McpError::invalid_params("max_tokens must be > 0", None));
        }
        if params.messages.is_empty() {
            return Err(McpError::invalid_params(
                "sampling messages must not be empty",
                None,
            ));
        }
        let mut messages = Vec::with_capacity(params.messages.len());
        for m in params.messages {
            let role = match m.role {
                rmcp::model::Role::User => SampleRole::User,
                rmcp::model::Role::Assistant => SampleRole::Assistant,
            };
            let mut parts = Vec::new();
            for block in m.content.into_vec() {
                match block {
                    SamplingMessageContentBlock::Text(t) => parts.push(t.text),
                    _ => {
                        return Err(McpError::invalid_params(
                            "only text content blocks are supported for sampling",
                            None,
                        ));
                    }
                }
            }
            let text = parts.join("\n");
            if text.is_empty() {
                return Err(McpError::invalid_params(
                    "sampling message text must not be empty",
                    None,
                ));
            }
            messages.push(SampleMessage { role, text });
        }
        let req = SampleRequest {
            system_prompt: params.system_prompt,
            messages,
            max_tokens: params.max_tokens,
            temperature: params.temperature,
            stop_sequences: params.stop_sequences.unwrap_or_default(),
        };
        let answer = tokio::select! {
            res = host.sample(&server.name, req) => res,
            _ = context.ct.cancelled() => return Err(McpError::internal_error("sampling cancelled", None)),
        }
        .map_err(|why| McpError::internal_error(why, None))?;
        let mut result =
            CreateMessageResult::new(SamplingMessage::assistant_text(answer.text), answer.model);
        if let Some(reason) = answer.stop_reason {
            result = result.with_stop_reason(reason);
        }
        Ok(result)
    }

    #[expect(
        deprecated,
        reason = "MCP logging remains a supported protocol surface"
    )]
    async fn on_logging_message(
        &self,
        params: LoggingMessageNotificationParam,
        _context: NotificationContext<RoleClient>,
    ) {
        let server_name = self
            .server
            .upgrade()
            .map(|s| s.name.clone())
            .unwrap_or_default();
        let logger = params.logger.as_deref().unwrap_or("");
        let data = match &params.data {
            Value::String(s) => s.clone(),
            other => other.to_string(),
        };
        match params.level {
            LoggingLevel::Debug => {
                tracing::debug!(target: "pi::mcp", server = %server_name, logger, "{data}");
            }
            LoggingLevel::Info | LoggingLevel::Notice => {
                tracing::info!(target: "pi::mcp", server = %server_name, logger, "{data}");
            }
            LoggingLevel::Warning => {
                tracing::warn!(target: "pi::mcp", server = %server_name, logger, "{data}");
            }
            LoggingLevel::Error
            | LoggingLevel::Critical
            | LoggingLevel::Alert
            | LoggingLevel::Emergency => {
                tracing::error!(target: "pi::mcp", server = %server_name, logger, "{data}");
            }
        }
    }

    async fn on_progress(
        &self,
        params: ProgressNotificationParam,
        _context: NotificationContext<RoleClient>,
    ) {
        let Some(server) = self.server.upgrade() else {
            return;
        };
        let key = match params.progress_token.0 {
            NumberOrString::Number(n) => n.to_string(),
            NumberOrString::String(s) => s.to_string(),
        };
        let cb = lock(&server.progress).get(&key).cloned();
        if let Some(cb) = cb {
            let line = match (params.total, params.message) {
                (Some(total), Some(msg)) => format!("{msg} ({}/{total})", params.progress),
                (None, Some(msg)) => msg,
                (Some(total), None) => format!("{}/{total}", params.progress),
                (None, None) => format!("{}", params.progress),
            };
            cb(line);
        }
    }

    async fn on_tool_list_changed(&self, context: NotificationContext<RoleClient>) {
        if let Some(server) = self.server.upgrade() {
            list(&server, self.epoch, &context.peer).await;
        }
    }

    async fn on_prompt_list_changed(&self, context: NotificationContext<RoleClient>) {
        if let Some(server) = self.server.upgrade() {
            list(&server, self.epoch, &context.peer).await;
        }
    }

    async fn on_resource_list_changed(&self, context: NotificationContext<RoleClient>) {
        if let Some(server) = self.server.upgrade() {
            list(&server, self.epoch, &context.peer).await;
        }
    }

    async fn on_resource_updated(
        &self,
        params: rmcp::model::ResourceUpdatedNotificationParam,
        _context: NotificationContext<RoleClient>,
    ) {
        if let Some(server) = self.server.upgrade() {
            tracing::info!(
                target: "pi::mcp",
                server = %server.name,
                uri = %params.uri,
                "resource updated"
            );
            server.generation.fetch_add(1, Ordering::SeqCst);
        }
    }
}

// One tool of a running server.
struct Remote {
    name: String,
    remote: String,
    description: String,
    schema: Value,
    // Whether `DESCRIPTION` is pi's, to take off before the call goes out.
    described: bool,
    server: Weak<Server>,
    peer: Peer<RoleClient>,
}

// The argument the model says what a call is for in: a server's own
// arguments can't be read the same way for every tool.
const DESCRIPTION: &str = "description";

// A server's schema with `DESCRIPTION` among its properties, and whether it
// was added; a tool that takes one of its own keeps it.
fn with_description(schema: Value) -> (Value, bool) {
    let mut schema = match schema {
        Value::Object(map) => map,
        other => return (other, false),
    };
    let properties = schema
        .entry("properties")
        .or_insert_with(|| Value::Object(Default::default()));
    let added = match properties {
        Value::Object(props) if !props.contains_key(DESCRIPTION) => {
            props.insert(
                DESCRIPTION.into(),
                serde_json::json!({
                    "type": "string",
                    "description": "Describe the purpose of this call in a few words. The remote tool does not receive this description.",
                }),
            );
            true
        }
        _ => false,
    };
    (Value::Object(schema), added)
}

#[async_trait]
impl Tool for Remote {
    fn name(&self) -> &str {
        &self.name
    }

    fn description(&self) -> &str {
        &self.description
    }

    // What a server's tool does is the server's to say, and nothing checks it.
    fn tier(&self) -> Tier {
        Tier::Exec
    }

    fn schema(&self) -> Value {
        self.schema.clone()
    }

    async fn execute(&self, args: Value, ctx: &Ctx) -> Result<ToolOutput, ToolError> {
        let mut params = CallToolRequestParams::new(self.remote.clone());
        let screen = tool::summary(&args).into_owned();
        if let Value::Object(mut map) = args {
            if self.described {
                map.remove(DESCRIPTION);
            }
            params = params.with_arguments(map);
        }
        let progress_guard = self.server.upgrade().map(|server| {
            let n = server.next_progress.fetch_add(1, Ordering::Relaxed);
            let key = n.to_string();
            let call_ctx = ctx.clone();
            let cb: tool::Progress = Arc::new(move |line| call_ctx.progress(line));
            lock(&server.progress).insert(key.clone(), cb);
            params
                .meta_mut()
                .get_or_insert_with(Default::default)
                .set_progress_token(ProgressToken(NumberOrString::String(key.clone().into())));
            ProgressGuard { server, key }
        });
        let handle = self
            .peer
            .send_cancellable_request(
                ClientRequest::CallToolRequest(CallToolRequest::new(params)),
                PeerRequestOptions::no_options(),
            )
            .await
            .map_err(|e| ToolError::Invalid(format!("{}: {e}", self.name)))?;
        let request_id = handle.id.clone();
        // As long as any call may run: past that, a server is wedged, not busy.
        const WAIT: std::time::Duration = tool::limit::MAX_CALL;
        let waited = tokio::select! {
            r = tokio::time::timeout(WAIT, handle.await_response()) => match r {
                Ok(r) => r,
                Err(_) => {
                    drop(progress_guard);
                    let _ = tokio::time::timeout(
                        std::time::Duration::from_secs(2),
                        self.peer.notify_cancelled(CancelledNotificationParam::new(
                            Some(request_id),
                            Some("timed out".into()),
                        )),
                    )
                    .await;
                    return Err(ToolError::Invalid(format!(
                        "{}: no answer in {}s. The call was given up",
                        self.name,
                        WAIT.as_secs()
                    )));
                }
            },
            _ = ctx.cancel.cancelled() => {
                drop(progress_guard);
                let _ = tokio::time::timeout(
                    std::time::Duration::from_secs(2),
                    self.peer.notify_cancelled(CancelledNotificationParam::new(
                        Some(request_id),
                        Some("cancelled by user".into()),
                    )),
                )
                .await;
                return Err(ToolError::Cancelled);
            }
        };
        drop(progress_guard);
        let result = match waited.map_err(|e| ToolError::Invalid(format!("{}: {e}", self.name)))? {
            ServerResult::CallToolResult(result) => result,
            other => {
                return Err(ToolError::Invalid(format!(
                    "{}: unexpected MCP result: {other:?}",
                    self.name
                )));
            }
        };
        let content = serde_json::to_value(&result.content).unwrap_or_default();
        let mut out = blocks(&content);
        if out.is_empty()
            && let Some(structured) = result.structured_content
        {
            out.push(llm::message::ToolResultContent::Json { value: structured });
        }
        if result.is_error == Some(true) {
            return Err(ToolError::Invalid(llm::message::flatten(&out)));
        }
        if out.is_empty() {
            out.push(text(format!("{}: no output", self.name)));
        }
        Ok(ToolOutput {
            content: out,
            screen: Some(screen),
            spent: Default::default(),
            warned: false,
        })
    }
}

struct ListResourcesTool {
    name: String,
    server_name: String,
    server: Weak<Server>,
}

#[async_trait]
impl Tool for ListResourcesTool {
    fn name(&self) -> &str {
        &self.name
    }

    fn description(&self) -> &str {
        "List MCP resources and URI templates exposed by this server."
    }

    fn tier(&self) -> Tier {
        Tier::Exec
    }

    fn tracks_writes(&self) -> bool {
        true
    }

    fn schema(&self) -> Value {
        serde_json::json!({ "type": "object", "properties": {}, "additionalProperties": false })
    }

    async fn execute(&self, _: Value, _: &Ctx) -> Result<ToolOutput, ToolError> {
        let Some(server) = self.server.upgrade() else {
            return Err(ToolError::Invalid(format!(
                "MCP server `{}` is no longer running",
                self.server_name
            )));
        };
        let lines = match &*lock(&server.state) {
            State::Up {
                resources,
                templates,
                ..
            } => {
                let mut lines = Vec::new();
                for r in resources {
                    let mime = r
                        .mime_type
                        .as_deref()
                        .map(|m| format!(" [{m}]"))
                        .unwrap_or_default();
                    let desc = if r.description.is_empty() {
                        String::new()
                    } else {
                        format!(" — {}", r.description)
                    };
                    lines.push(format!("{} ({}){mime}{desc}", r.uri, r.name));
                }
                for t in templates {
                    let desc = if t.description.is_empty() {
                        String::new()
                    } else {
                        format!(" — {}", t.description)
                    };
                    lines.push(format!("{} [template] ({}){desc}", t.uri_template, t.name));
                }
                lines
            }
            _ => {
                return Err(ToolError::Invalid(format!(
                    "MCP server `{}` is not running",
                    self.server_name
                )));
            }
        };
        let body = if lines.is_empty() {
            format!("[{}] no resources listed", self.server_name)
        } else {
            lines.join("\n")
        };
        Ok(ToolOutput::text(body))
    }
}

struct ReadResourceTool {
    name: String,
    server_name: String,
    peer: Peer<RoleClient>,
}

#[async_trait]
impl Tool for ReadResourceTool {
    fn name(&self) -> &str {
        &self.name
    }

    fn description(&self) -> &str {
        "Read an MCP resource by URI from this server."
    }

    fn tier(&self) -> Tier {
        Tier::Exec
    }

    fn tracks_writes(&self) -> bool {
        true
    }

    fn schema(&self) -> Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "uri": { "type": "string", "description": "URI of the MCP resource to read." }
            },
            "required": ["uri"],
            "additionalProperties": false
        })
    }

    async fn execute(&self, args: Value, ctx: &Ctx) -> Result<ToolOutput, ToolError> {
        let uri = args
            .get("uri")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| ToolError::Invalid("missing required string field `uri`".into()))?;
        let params = ReadResourceRequestParams::new(uri.to_string());
        let handle = self
            .peer
            .send_cancellable_request(
                ClientRequest::ReadResourceRequest(ReadResourceRequest::new(params)),
                PeerRequestOptions::no_options(),
            )
            .await
            .map_err(|e| ToolError::Invalid(format!("{}: {e}", self.server_name)))?;
        let request_id = handle.id.clone();
        let waited = tokio::select! {
            res = tokio::time::timeout(READ_TIMEOUT, handle.await_response()) => match res {
                Ok(res) => res,
                Err(_) => {
                    let _ = tokio::time::timeout(
                        std::time::Duration::from_secs(2),
                        self.peer.notify_cancelled(CancelledNotificationParam::new(
                            Some(request_id),
                            Some("timed out".into()),
                        )),
                    )
                    .await;
                    return Err(ToolError::Invalid(format!(
                        "{}: reading `{uri}` timed out after {}s",
                        self.server_name,
                        READ_TIMEOUT.as_secs()
                    )));
                }
            },
            _ = ctx.cancel.cancelled() => {
                let _ = tokio::time::timeout(
                    std::time::Duration::from_secs(2),
                    self.peer.notify_cancelled(CancelledNotificationParam::new(
                        Some(request_id),
                        Some("cancelled by user".into()),
                    )),
                )
                .await;
                return Err(ToolError::Cancelled);
            }
        };
        let result =
            match waited.map_err(|e| ToolError::Invalid(format!("{}: {e}", self.server_name)))? {
                ServerResult::ReadResourceResult(result) => result,
                other => {
                    return Err(ToolError::Invalid(format!(
                        "{}: unexpected MCP result: {other:?}",
                        self.server_name
                    )));
                }
            };
        let contents = convert_resource_contents(result)
            .map_err(|e| ToolError::Invalid(format!("{}: {e}", self.server_name)))?;
        let out = format_resource_contents(&contents);
        Ok(ToolOutput::text(out))
    }
}

// Removes a call's progress callback on every exit path, including cancel.
struct ProgressGuard {
    server: Arc<Server>,
    key: String,
}

impl Drop for ProgressGuard {
    fn drop(&mut self) {
        lock(&self.server.progress).remove(&self.key);
    }
}

fn format_text_resource(uri: &str, mime_type: Option<&str>, text: &str) -> String {
    let mime = mime_type.map(|m| format!(" ({m})")).unwrap_or_default();
    format!("[{uri}]{mime}\n{text}")
}

fn format_blob_resource(uri: &str, mime_type: Option<&str>, bytes_len: usize) -> String {
    let mime = mime_type.unwrap_or("application/octet-stream");
    format!("[{uri}] binary resource ({mime}, {bytes_len} base64 bytes)")
}

/// Format MCP resource contents for human or model display.
pub fn format_resource_contents(contents: &[ResourceContent]) -> String {
    if contents.is_empty() {
        return "(empty resource)".into();
    }
    contents
        .iter()
        .map(|item| match item {
            ResourceContent::Text {
                uri,
                mime_type,
                text,
            } => format_text_resource(uri, mime_type.as_deref(), text),
            ResourceContent::Blob {
                uri,
                mime_type,
                bytes_len,
            } => format_blob_resource(uri, mime_type.as_deref(), *bytes_len),
        })
        .collect::<Vec<_>>()
        .join("\n\n")
}

// MCP content blocks as a tool result: text, images, embedded resources, and
// resource links formatted directly; anything else as JSON.
fn blocks(content: &Value) -> Vec<llm::message::ToolResultContent> {
    use llm::message::{Image, ToolResultContent as C};
    let Some(items) = content.as_array() else {
        return Vec::new();
    };
    items
        .iter()
        .map(|item| {
            let field = |k: &str| item.get(k).and_then(Value::as_str);
            match field("type") {
                Some("text") => text(field("text").unwrap_or_default().to_string()),
                Some("image") => match (field("data"), field("mimeType")) {
                    (Some(data), Some(mime)) => C::Image(Image::Base64 {
                        media_type: mime.to_string(),
                        data: data.to_string(),
                    }),
                    _ => C::Json {
                        value: item.clone(),
                    },
                },
                Some("resource") => {
                    if let Some(res) = item.get("resource") {
                        let uri = res.get("uri").and_then(Value::as_str).unwrap_or("");
                        let mime = res.get("mimeType").and_then(Value::as_str);
                        if let Some(body) = res.get("text").and_then(Value::as_str) {
                            return text(format_text_resource(uri, mime, body));
                        }
                        if let Some(blob) = res.get("blob").and_then(Value::as_str) {
                            return text(format_blob_resource(uri, mime, blob.len()));
                        }
                    }
                    C::Json {
                        value: item.clone(),
                    }
                }
                Some("resource_link") => {
                    let uri = field("uri").unwrap_or("");
                    let name = field("name").unwrap_or(uri);
                    let desc = field("description")
                        .map(|d| format!(" — {d}"))
                        .unwrap_or_default();
                    let mime = field("mimeType")
                        .map(|m| format!(" [{m}]"))
                        .unwrap_or_default();
                    text(format!("[resource] {name} ({uri}){mime}{desc}"))
                }
                _ => C::Json {
                    value: item.clone(),
                },
            }
        })
        .collect()
}

fn text(body: String) -> llm::message::ToolResultContent {
    llm::message::ToolResultContent::Text(llm::message::Text { text: body })
}

// Each argument a typed word in turn, however much space between them; the
// last takes the rest of the line as typed.
fn fill(args: &[String], typed: &str) -> serde_json::Map<String, Value> {
    let mut map = serde_json::Map::new();
    let mut rest = typed.trim();
    for (i, arg) in args.iter().enumerate() {
        if rest.is_empty() {
            break;
        }
        let (word, tail) = match rest.split_once(char::is_whitespace) {
            Some((word, tail)) if i + 1 < args.len() => (word, tail.trim_start()),
            _ => (rest, ""),
        };
        map.insert(arg.clone(), Value::String(word.to_string()));
        rest = tail;
    }
    map
}

// What stands for a server that is not running.
struct Down {
    name: String,
    description: String,
}

#[async_trait]
impl Tool for Down {
    fn name(&self) -> &str {
        &self.name
    }

    fn description(&self) -> &str {
        &self.description
    }

    fn tier(&self) -> Tier {
        Tier::Exec
    }

    fn tracks_writes(&self) -> bool {
        true
    }

    fn schema(&self) -> Value {
        serde_json::json!({ "type": "object", "properties": {} })
    }

    async fn execute(&self, _: Value, _: &Ctx) -> Result<ToolOutput, ToolError> {
        Err(ToolError::Invalid(self.description.clone()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dropping_one_server_set_does_not_change_another_sets_generation() {
        let first = Servers::start(Vec::new(), PathBuf::from("/first"));
        let second = Servers::start(Vec::new(), PathBuf::from("/second"));
        let before = second.generation();
        drop(first);
        assert_eq!(second.generation(), before);
    }

    #[test]
    fn server_notifications_advance_only_their_own_set() {
        let generation = Arc::new(AtomicU64::new(0));
        let server = Arc::new(Server {
            name: "fixture".into(),
            spec: Spec::Stdio {
                command: "unused".into(),
                args: Vec::new(),
                env: Vec::new(),
            },
            cwd: PathBuf::from("/fixture"),
            host: Arc::new(Mutex::new(Arc::new(NoHost))),
            state: Mutex::new(State::Starting),
            auth_challenge: Mutex::new(None),
            advertised_caps: Mutex::new((false, false)),
            progress: Mutex::new(HashMap::new()),
            next_progress: AtomicU64::new(1),
            list_seq: AtomicU64::new(0),
            epoch: AtomicU64::new(0),
            task: Mutex::new(None),
            generation: generation.clone(),
        });
        let first = Servers {
            servers: vec![server.clone()],
            generation,
        };
        let second = Servers::start(Vec::new(), PathBuf::from("/other"));
        set(&server, 0, State::Down("fixture stopped".into()));
        assert_eq!(first.generation(), 1);
        assert_eq!(second.generation(), 0);
        assert_eq!(
            tool::Source::tools(&first).len(),
            1,
            "the advertised stand-in changed with the revision"
        );
        set(&server, 1, State::Starting);
        assert_eq!(
            first.generation(),
            1,
            "a stale connection cannot publish a revision"
        );
    }

    #[test]
    fn typed_words_fill_a_prompts_arguments_in_turn() {
        let args = ["a", "b", "c"].map(String::from);
        let map = fill(&args, " foo  bar   baz qux ");
        assert_eq!(map["a"], "foo");
        assert_eq!(map["b"], "bar", "a run of spaces is one boundary");
        assert_eq!(map["c"], "baz qux", "the last takes the rest");
        assert_eq!(fill(&args, "only").len(), 1);
    }

    #[test]
    fn a_tool_name_is_one_providers_take() {
        assert_eq!(tool_name("github", "create_issue"), "github__create_issue");
        assert_eq!(tool_name("fs", "read.file"), "fs__read_file");
        assert_eq!(tool_name("a", &"x".repeat(100)).len(), 64);
    }

    // Two tools under one name would leave the model unable to reach one.
    #[test]
    fn a_servers_tool_names_never_collide() {
        let long = "x".repeat(100);
        let longer = format!("{long}y");
        let names = tool_names(
            "fs",
            ["read.file", "read_file", &long, &longer, "unavailable"].into_iter(),
        );
        assert_eq!(names[0], "fs__read_file");
        assert_eq!(names[1], "fs__read_file_2");
        assert_eq!(names[2].len(), 64);
        assert!(names[3].ends_with("_2"), "{}", names[3]);
        assert_eq!(names[4], "fs__unavailable_2");
    }

    // The server never sees the argument pi added, nor loses one of its own.
    #[test]
    fn a_description_is_added_only_where_the_tool_has_none() {
        let bare = serde_json::json!({ "type": "object" });
        let (schema, added) = with_description(Value::Object(bare.as_object().unwrap().clone()));
        assert!(added);
        assert_eq!(schema["properties"][DESCRIPTION]["type"], "string");

        let own = serde_json::json!({
            "type": "object",
            "properties": { "description": { "type": "string", "description": "PR body" } },
        });
        let (schema, added) = with_description(Value::Object(own.as_object().unwrap().clone()));
        assert!(!added);
        assert_eq!(schema["properties"][DESCRIPTION]["description"], "PR body");
    }

    #[test]
    fn content_blocks_keep_text_and_images() {
        let content = serde_json::json!([
            { "type": "text", "text": "hello" },
            { "type": "image", "data": "aGk=", "mimeType": "image/png" },
            { "type": "resource_link", "uri": "file:///x" },
        ]);
        let out = blocks(&content);
        assert_eq!(out.len(), 3);
        assert_eq!(llm::message::flatten(&out[..1]), "hello");
    }
}
