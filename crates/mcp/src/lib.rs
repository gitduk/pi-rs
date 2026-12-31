//! MCP servers as a source of tools: each server's tools, offered as
//! `<server>__<tool>` while its connection is up.
//!
//! A server starts in the background; its tools join the set once it has
//! listed them, and leave when it stops. One that cannot start, or stopped,
//! stands in the set as a single tool whose description says why.

mod schema;

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError, Weak};

use async_trait::async_trait;
use rmcp::model::{
    CallToolRequestParams, ClientConfig, GetPromptRequestParams, Implementation, ProtocolVersion,
};
use rmcp::service::{ClientLifecycleMode, ClientServiceExt, NotificationContext, Peer, RoleClient};
use rmcp::transport::{StreamableHttpClientTransport, TokioChildProcess};
use serde_json::Value;
use tokio::io::AsyncReadExt;
use tool::{Ctx, Tier, Tool, ToolError, ToolOutput};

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
    state: Mutex<State>,
    // Which connection may write `state`: a restart moves it on, so the one
    // it replaced cannot land a late word over the new one's.
    epoch: AtomicU64,
    task: Mutex<Option<tokio::task::AbortHandle>>,
    generation: Arc<AtomicU64>,
}

/// One server, as a person is shown it.
pub struct Shown {
    pub name: String,
    /// `starting`, `N tools` or `down: why`.
    pub status: String,
    /// Each tool's name as offered, and its description.
    pub tools: Vec<(String, String)>,
}

enum State {
    Starting,
    Up(Vec<Arc<dyn Tool>>, Vec<Prompt>),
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
    /// Start every server in the background, stdio ones in `cwd`.
    pub fn start(specs: Vec<(String, Spec)>, cwd: PathBuf) -> Self {
        let generation = Arc::new(AtomicU64::new(0));
        let servers = specs
            .into_iter()
            .map(|(name, spec)| {
                let server = Arc::new(Server {
                    name,
                    spec,
                    cwd: cwd.clone(),
                    state: Mutex::new(State::Starting),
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
                    State::Up(tools, _) => (
                        format!("{} tools", tools.len()),
                        tools
                            .iter()
                            .map(|t| (t.name().to_string(), t.description().to_string()))
                            .collect(),
                    ),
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
                State::Up(_, prompts) => prompts.clone(),
                _ => Vec::new(),
            })
            .collect()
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
                State::Up(tools, _) => out.extend(tools.iter().cloned()),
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
        Spec::Http { url, headers } => {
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
            let transport = StreamableHttpClientTransport::from_config(config);
            (
                answered(handler.serve_with_lifecycle(transport, lifecycle)).await,
                None,
            )
        }
    };
    let running = match running {
        Ok(running) => running,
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
            return down(&server, epoch, with_stderr(e, &said));
        }
    };
    list(&server, epoch, running.peer()).await;
    let ended = match running.waiting().await {
        Ok(reason) => format!("stopped ({reason:?})"),
        Err(e) => format!("stopped: {e}"),
    };
    down(&server, epoch, ended);
}

// How long a server has to answer the handshake before it is taken as down.
const HANDSHAKE: std::time::Duration = std::time::Duration::from_secs(30);
const STDERR_GRACE: std::time::Duration = std::time::Duration::from_secs(1);

// The handshake's outcome, or why there was none: one that never answers is
// a server that will not start, not one still starting.
async fn answered<T, E: std::fmt::Display>(
    handshake: impl std::future::Future<Output = Result<T, E>>,
) -> Result<T, String> {
    match tokio::time::timeout(HANDSHAKE, handshake).await {
        Ok(done) => done.map_err(|e| e.to_string()),
        Err(_) => Err(format!(
            "no answer to the handshake within {}s",
            HANDSHAKE.as_secs()
        )),
    }
}

// The server's tools and prompts, read again: at start, and whenever it says
// either changed. A server without prompts, or failing to list them, has none.
async fn list(server: &Arc<Server>, epoch: u64, peer: &Peer<RoleClient>) {
    let offers_prompts = peer
        .peer_info()
        .is_some_and(|info| info.capabilities.prompts.is_some());
    let (prompts, tools) = tokio::join!(
        async {
            if offers_prompts {
                peer.list_all_prompts().await.unwrap_or_default()
            } else {
                Vec::new()
            }
        },
        peer.list_all_tools()
    );
    let prompts: Vec<Prompt> = prompts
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
        .collect();
    match tools {
        Ok(listed) => {
            let names = tool_names(&server.name, listed.iter().map(|t| t.name.as_ref()));
            let tools = listed
                .into_iter()
                .zip(names)
                .map(|(t, name)| {
                    let (schema, described) = with_description(schema::inlined(&Value::Object(
                        (*t.input_schema).clone(),
                    )));
                    Arc::new(Remote {
                        name,
                        remote: t.name.to_string(),
                        description: format!(
                            "[{}] {}",
                            server.name,
                            t.description.as_deref().unwrap_or("")
                        ),
                        schema,
                        described,
                        peer: peer.clone(),
                    }) as Arc<dyn Tool>
                })
                .collect();
            set(server, epoch, State::Up(tools, prompts));
        }
        Err(e) => down(server, epoch, format!("could not list its tools: {e}")),
    }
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
    let mut taken = std::collections::HashSet::from([tool_name(server, STAND_IN)]);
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

// Hears a server say its tools changed.
#[derive(Clone)]
struct Handler {
    server: Weak<Server>,
    epoch: u64,
}

impl rmcp::ClientHandler for Handler {
    fn get_info(&self) -> ClientConfig {
        ClientConfig::new(
            Default::default(),
            Implementation::new("pi", env!("CARGO_PKG_VERSION")),
        )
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
}

// One tool of a running server.
struct Remote {
    name: String,
    remote: String,
    description: String,
    schema: Value,
    // Whether `DESCRIPTION` is pi's, to take off before the call goes out.
    described: bool,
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
        // As long as any call may run: past that, a server is wedged, not busy.
        const WAIT: std::time::Duration = tool::limit::MAX_CALL;
        let result = tokio::select! {
            r = tokio::time::timeout(WAIT, self.peer.call_tool(params)) => match r {
                Ok(r) => r,
                Err(_) => {
                    return Err(ToolError::Invalid(format!(
                        "{}: no answer in {}s. The call was given up",
                        self.name,
                        WAIT.as_secs()
                    )));
                }
            },
            _ = ctx.cancel.cancelled() => return Err(ToolError::Cancelled),
        }
        .map_err(|e| ToolError::Invalid(format!("{}: {e}", self.name)))?;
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

// MCP content blocks as a tool result: text and images as they are,
// anything else (resources, audio) as the JSON it came as.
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
            state: Mutex::new(State::Starting),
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
        assert_eq!(names[3].len(), 64);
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
        assert!(matches!(&out[1], llm::message::ToolResultContent::Image(_)));
        assert!(llm::message::flatten(&out[2..]).contains("file:///x"));
    }
}
