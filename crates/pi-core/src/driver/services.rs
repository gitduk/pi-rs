//! Services: tools declared with `service = true`, run by pi itself rather
//! than offered to the model. One process serves every session on the
//! machine: each session puts a unix socket in `$PI_HOME`'s runtime place,
//! and the service, one per machine under a lock it holds, connects to every
//! socket and speaks the same fd 3 protocol. What a service sends becomes the
//! session's input; what it reports as status is drawn on the status line.

use std::collections::{BTreeMap, HashMap};
use std::os::fd::AsRawFd;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use message::{Block, InputKind, Request, WireKind, WireMessage};
use pi_tools::scripts::wire::{self, Id, Incoming, Stream as Listening};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::io::AsyncWriteExt;
use tokio::net::{UnixListener, UnixStream};
use tokio::process::Child;
use tokio::sync::mpsc;

use crate::execution::ingress::{Ingress, SubmitError};

/// Where the lock fd is handed to a service, named to it by this variable.
const LOCK_FD: i32 = 3;
/// How often a pi looks again for services no lock holds.
const HEAL: Duration = Duration::from_secs(60);
// Detach a peer that stops draining its frames.
const WRITE_TIMEOUT: Duration = Duration::from_secs(5);
/// What one sender may hand one session, and over what span: two sessions
/// answering each other every turn would otherwise spend the budget in a loop.
const PAIR_WINDOW: Duration = Duration::from_secs(60);
const PAIR_LIMIT: usize = 8;
const SERVICE_CAPABILITIES: &[&str] = &[
    "initialize",
    "info",
    "send",
    "event",
    "event:reply_to",
    "listen:session",
    "status",
    "peers",
];

/// The service side of pi: which services run, and what the sessions'
/// services last reported. Dormant until armed, so a surface that never arms it
/// — a test, a one-shot run — starts none.
#[derive(Default)]
pub struct Services {
    places: OnceLock<Places>,
    /// Session id → the socket bound for it, unlinked when dropped.
    sockets: Mutex<HashMap<String, Socket>>,
    /// Each session's status slots: a connection's latest text, kept only
    /// while it is up. A row draws its session's, never another session's.
    slots: Mutex<HashMap<String, Slots>>,
    /// Where the next connection's slot number comes from.
    next_slot: Arc<AtomicU64>,
    /// Services this pi started, reaped here so they leave no zombies.
    children: Mutex<Vec<Child>>,
    /// How many lines each sender has handed each session lately.
    pairs: Pairs,
}

struct Places {
    tools: PathBuf,
    /// Reads `tools` across heal rounds, so its stamps cache holds.
    discover: pi_tools::scripts::Dir,
    locks: PathBuf,
    logs: PathBuf,
    sessions: PathBuf,
}

/// A session's socket, unlinked and stopped when pi leaves it.
struct Socket {
    path: PathBuf,
    /// What `peers` lists: written at bind, removed with the socket.
    meta: PathBuf,
    accept: tokio::task::AbortHandle,
    conns: Arc<Mutex<Option<Vec<tokio::task::AbortHandle>>>>,
}

impl Drop for Socket {
    fn drop(&mut self) {
        self.accept.abort();
        if let Some(list) = self.conns.lock().expect("lock poisoned").take() {
            for handle in list {
                handle.abort();
            }
        }
        let _ = std::fs::remove_file(&self.path);
        let _ = std::fs::remove_file(&self.meta);
    }
}

/// One session on this machine another may reach: what `peers` returns.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Peer {
    pub session: String,
    pub workspace: PathBuf,
    /// Unix seconds when the session bound its socket; orders the list.
    pub started: u64,
    /// The part this pi plays in a team, when it was given one.
    #[serde(default)]
    pub role: String,
    /// Whether the team spawned this session, rather than it being a chat the
    /// person opened in another pi.
    #[serde(default)]
    pub teammate: bool,
    /// Whether the terminal last said this session has the person's attention.
    #[serde(default)]
    pub focused: bool,
    /// Unix seconds when the person last spoke here; `0` until they do.
    #[serde(default)]
    pub seen: u64,
    /// Whether this session is currently waiting on a human answer (`ask`).
    #[serde(default)]
    pub waiting: bool,
}

impl Peer {
    /// True when this peer is the top-level session of an external `pi` instance
    /// rather than an internal teammate spawned inside another instance's Team.
    pub fn is_external_root(&self) -> bool {
        !self.teammate
    }
}

/// Where each session puts its socket and its peer meta: the one place a
/// session on this machine is announced, and the only place `peers` looks.
pub(crate) fn sessions_dir() -> Option<PathBuf> {
    std::env::var_os("XDG_RUNTIME_DIR")
        .map(|dir| PathBuf::from(dir).join("pi").join("sessions"))
        .or_else(|| pi_store::dir().map(|home| home.join("run").join("sessions")))
}

/// The path a session's socket takes, refusing a name that could step outside
/// `dir`: a session name reaches here from a tool argument, not only from pi.
fn socket_path(dir: &std::path::Path, session: &str) -> Option<PathBuf> {
    let legal = !session.is_empty()
        && !session.starts_with('.')
        && !session.contains("..")
        && session
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'));
    legal.then(|| dir.join(format!("{session}.sock")))
}

/// Every session that holds a socket under `sessions`, oldest first.
fn peers_in(sessions: &std::path::Path) -> Vec<Peer> {
    let mut peers: Vec<Peer> = std::fs::read_dir(sessions)
        .map(|entries| {
            entries
                .flatten()
                .map(|entry| entry.path())
                .collect::<Vec<_>>()
        })
        .unwrap_or_default()
        .into_iter()
        .filter(|path| path.extension().is_some_and(|ext| ext == "json"))
        .filter(|path| {
            // Killed without unwinding, a session leaves its meta behind:
            // a socket that is gone means it is not here.
            let live = path.with_extension("sock").exists();
            if !live {
                let _ = std::fs::remove_file(path);
            }
            live
        })
        .filter_map(|path| std::fs::read_to_string(path).ok())
        .filter_map(|text| serde_json::from_str(&text).ok())
        .collect();
    peers.sort_by(|a, b| {
        a.started
            .cmp(&b.started)
            .then_with(|| a.session.cmp(&b.session))
    });
    peers
}

/// Every session that holds a socket on this machine, oldest first.
pub(crate) fn peers() -> Vec<Peer> {
    sessions_dir().map(|dir| peers_in(&dir)).unwrap_or_default()
}

/// How long one notice may take: connect, handshake, one event, its answer.
const TELL: Duration = Duration::from_secs(5);

/// Notify another session's socket of one event, returning what that session
/// filed. The line arrives as an automatic input, never as a command.
pub(crate) async fn tell(
    session: &str,
    text: &str,
    source: &str,
    reason: &str,
    reply_to: Option<&str>,
) -> Result<Handed, String> {
    let dir = sessions_dir().ok_or_else(|| "no place holds this machine's sessions".to_string())?;
    tell_in(&dir, session, text, source, reason, reply_to).await
}

/// What one notice left behind. `/tell` reports the message id; the rest is
/// what a test reads off the same call.
#[allow(dead_code)]
pub(crate) struct Handed {
    /// The workspace of the session that took the line.
    pub workspace: PathBuf,
    /// The message it filed.
    pub message: String,
    /// The value that session sees as `event`: a reply to this line names it
    /// in `reply_to`.
    pub thread: String,
    /// Whether the `reply_to` this call carried reached that session.
    pub answered: bool,
}

/// [`tell`] against `dir`, so a test can send a line without a real
/// session directory.
async fn tell_in(
    dir: &std::path::Path,
    session: &str,
    text: &str,
    source: &str,
    reason: &str,
    reply_to: Option<&str>,
) -> Result<Handed, String> {
    let sock = socket_path(dir, session).ok_or_else(|| {
        format!("`{session}` is not a session id: a `peers` id looks like `1796283887-2485585-0`")
    })?;
    match tokio::time::timeout(TELL, notice(&sock, session, text, source, reason, reply_to)).await {
        Ok(done) => done,
        Err(_) => Err(format!(
            "`{session}` did not answer within {} seconds",
            TELL.as_secs()
        )),
    }
}

async fn notice(
    sock: &std::path::Path,
    session: &str,
    text: &str,
    source: &str,
    reason: &str,
    reply_to: Option<&str>,
) -> Result<Handed, String> {
    use tokio::io::AsyncWriteExt;

    async fn say(
        write: &mut tokio::net::unix::OwnedWriteHalf,
        frame: &Value,
    ) -> Result<(), String> {
        let bytes = wire::encode(frame)?;
        write
            .write_all(&bytes)
            .await
            .map_err(|why| format!("write failed: {why}"))
    }

    fn opened(frame: &Value) -> Result<&Value, String> {
        frame.get("result").ok_or_else(|| {
            let code = frame["error"]["code"].as_str().unwrap_or("internal");
            let why = frame["error"]["message"]
                .as_str()
                .unwrap_or("no reason given");
            format!("{code}: {why}")
        })
    }

    let stream = UnixStream::connect(sock)
        .await
        .map_err(|why| format!("no session `{session}` is running: {why}"))?;
    let (read, mut write) = stream.into_split();
    let mut frames = wire::Frames::new(read);
    // One id per frame, never a constant: two lines to the same session would
    // otherwise answer to the same message id and be refused as a conflict.
    let handshake = crate::execution::messages::new_id().as_str().to_string();
    say(
        &mut write,
        &json!({
            "id": handshake,
            "op": "initialize",
            "protocol": wire::PROTOCOL,
            "client": source,
        }),
    )
    .await?;
    let hello = frames.next().await?;
    let hello = opened(&hello)?;
    let workspace = hello["workspace"].as_str().unwrap_or_default().to_string();
    // A pi from before this field rejects the frame outright, so a reply_to
    // goes only to a peer that named it; the caller is told it was dropped.
    let mut answered = reply_to;
    if answered.is_some()
        && !hello["capabilities"]
            .as_array()
            .is_some_and(|list| list.iter().any(|one| one == "event:reply_to"))
    {
        answered = None;
    }
    let thread = crate::execution::messages::new_id().as_str().to_string();
    let mut said = json!({
        "id": crate::execution::messages::new_id().as_str(),
        "op": "event",
        "text": text,
        "source": source,
        "reason": reason,
        "key": thread,
    });
    if let Some(reply_to) = answered {
        said["reply_to"] = json!(reply_to);
    }
    say(&mut write, &said).await?;
    let filed = frames.next().await?;
    let message = opened(&filed)?["message"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    Ok(Handed {
        workspace: PathBuf::from(workspace),
        message,
        thread,
        answered: answered.is_some(),
    })
}

/// One sender's recent lines to one session, by `(sender, session)`.
type Pairs = Arc<Mutex<HashMap<(String, String), std::collections::VecDeque<Instant>>>>;

/// Whether `sender` may hand `session` another line now, remembering this one.
fn admits(pairs: &Pairs, sender: &str, session: &str) -> bool {
    let now = Instant::now();
    let mut pairs = pairs.lock().expect("lock poisoned");
    let seen = pairs
        .entry((sender.to_string(), session.to_string()))
        .or_default();
    while seen
        .front()
        .is_some_and(|at| now.duration_since(*at) > PAIR_WINDOW)
    {
        seen.pop_front();
    }
    if seen.len() >= PAIR_LIMIT {
        return false;
    }
    seen.push_back(now);
    true
}

/// One session's status slots: each live connection's latest text, by
/// slot number.
type Slots = Arc<Mutex<BTreeMap<u64, String>>>;

/// One live connection's place among the statuses, given up when it ends.
struct Slot(Slots, u64);

impl Drop for Slot {
    fn drop(&mut self) {
        self.0.lock().expect("lock poisoned").remove(&self.1);
    }
}

impl Services {
    /// Refiling one session's role, for a `/role` that landed after its bind.
    pub fn set_role(&self, session: &str, role: Option<&str>) {
        let role = role.map(str::to_string).unwrap_or_default();
        self.remark(session, |peer| peer.role = role);
    }

    /// Update whether this bound session is one of its teammates.
    pub fn set_teammate(&self, session: &str, teammate: bool) {
        self.remark(session, |peer| peer.teammate = teammate);
    }

    /// Record whether the terminal says this session has the person's
    /// attention: what a `peers` reader picks a master by.
    pub fn set_focus(&self, session: &str, focused: bool) {
        self.remark(session, |peer| peer.focused = focused);
    }

    /// Record whether this session is waiting on a human answer.
    pub fn set_waiting(&self, session: &str, waiting: bool) {
        self.remark(session, |peer| peer.waiting = waiting);
    }

    /// Record that the person just spoke here.
    pub fn touch(&self, session: &str) {
        let at = agent::session::now();
        self.remark(session, |peer| peer.seen = at);
    }

    /// Change one session's meta as it stands, replacing it whole: a reader
    /// sees the old file or the new one, never a half-written line.
    fn remark(&self, session: &str, change: impl FnOnce(&mut Peer)) {
        let Some(places) = self.places.get() else {
            return;
        };
        let Some(path) =
            socket_path(&places.sessions, session).map(|sock| sock.with_extension("json"))
        else {
            return;
        };
        let Ok(text) = std::fs::read_to_string(&path) else {
            return;
        };
        let Ok(mut peer) = serde_json::from_str::<Peer>(&text) else {
            return;
        };
        change(&mut peer);
        let Ok(bytes) = serde_json::to_vec(&peer) else {
            return;
        };
        let temp = path.with_extension("json.tmp");
        if std::fs::write(&temp, bytes).is_ok() && std::fs::rename(&temp, &path).is_err() {
            let _ = std::fs::remove_file(&temp);
        }
    }

    /// The status texts this session's service connections last reported.
    pub fn statuses(&self, session: &str) -> Vec<String> {
        self.slots
            .lock()
            .expect("lock poisoned")
            .get(session)
            .map(|slots| {
                slots
                    .lock()
                    .expect("lock poisoned")
                    .values()
                    .filter(|text| !text.is_empty())
                    .cloned()
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Start every declared service no lock holds, and keep looking: a
    /// crashed service is restarted by whichever pi looks next.
    pub fn arm(self: &Arc<Self>) {
        let Some(home) = pi_store::dir() else {
            return;
        };
        let tools = home.join("tools");
        let Some(sessions) = sessions_dir() else {
            return;
        };
        let places = Places {
            sessions,
            discover: pi_tools::scripts::Dir::new(tools.clone()),
            tools,
            locks: home.join("services"),
            logs: home.join("logs").join("services"),
        };
        let made = [&places.tools, &places.locks, &places.logs, &places.sessions]
            .into_iter()
            .try_for_each(std::fs::create_dir_all);
        if let Err(why) = made {
            tracing::warn!(target: "pi::services", %why, "services stay off: no place for them");
            return;
        }
        if self.places.set(places).is_err() {
            return;
        }
        tracing::info!(target: "pi::services", "armed");
        let weak = Arc::downgrade(self);
        tokio::spawn(async move {
            while let Some(me) = weak.upgrade() {
                me.heal();
                // Only this task's own hold: the surface that armed it is gone.
                if Arc::strong_count(&me) == 1 {
                    return;
                }
                tokio::time::sleep(HEAL).await;
            }
        });
    }

    /// Serve `session` from `ingress`: a socket the session's services
    /// connect to, whose frames become this session's inputs.
    pub(crate) fn bind(
        &self,
        session: &str,
        ingress: Arc<Ingress>,
        role: Option<String>,
        teammate: bool,
    ) {
        let sessions = self.places.get().map(|places| places.sessions.clone());
        let Some(sessions) = sessions else {
            return;
        };
        let mut sockets = self.sockets.lock().expect("lock poisoned");
        sockets.remove(session);
        let Some(path) = socket_path(&sessions, session) else {
            tracing::warn!(target: "pi::services", session, "session name cannot name a socket");
            return;
        };
        let meta = path.with_extension("json");
        let _ = std::fs::remove_file(&path);
        let started = agent::session::now();
        let peer = Peer {
            session: session.to_string(),
            workspace: ingress.root.clone(),
            started,
            role: role.unwrap_or_default(),
            teammate,
            // Until the terminal says otherwise: a session that never reports
            // focus or receives human input is still reachable, never the master.
            focused: false,
            seen: 0,
            waiting: false,
        };
        match serde_json::to_vec(&peer) {
            Ok(bytes) => {
                if let Err(why) = std::fs::write(&meta, bytes) {
                    tracing::warn!(target: "pi::services", session, %why, "peer meta not written");
                }
            }
            Err(why) => {
                tracing::warn!(target: "pi::services", session, %why, "peer meta not encoded");
            }
        }
        let listener = match std::os::unix::net::UnixListener::bind(&path).and_then(|listener| {
            listener.set_nonblocking(true)?;
            UnixListener::from_std(listener)
        }) {
            Ok(listener) => listener,
            Err(why) => {
                let _ = std::fs::remove_file(&path);
                let _ = std::fs::remove_file(&meta);
                tracing::warn!(target: "pi::services", session, %why, "session socket not bound");
                return;
            }
        };
        tracing::info!(target: "pi::services", session, path = %path.display(), "session socket bound");
        let slots = self
            .slots
            .lock()
            .expect("lock poisoned")
            .entry(session.to_string())
            .or_default()
            .clone();
        let next_slot = self.next_slot.clone();
        let session_name = session.to_string();
        let sessions_for_serve = sessions.clone();
        let pairs_for_serve = self.pairs.clone();
        let conns = Arc::new(Mutex::new(Some(Vec::<tokio::task::AbortHandle>::new())));
        let accept_conns = conns.clone();
        let accept = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    return;
                };
                let slot = next_slot.fetch_add(1, Ordering::Relaxed);
                let handle = tokio::spawn(serve(
                    stream,
                    session_name.clone(),
                    ingress.clone(),
                    slots.clone(),
                    slot,
                    sessions_for_serve.clone(),
                    pairs_for_serve.clone(),
                ))
                .abort_handle();
                let mut guard = accept_conns.lock().expect("lock poisoned");
                match guard.as_mut() {
                    Some(list) => {
                        list.retain(|h| !h.is_finished());
                        list.push(handle);
                    }
                    None => handle.abort(),
                }
            }
        })
        .abort_handle();
        sockets.insert(
            session.to_string(),
            Socket {
                path,
                meta,
                accept,
                conns,
            },
        );
    }

    /// Stop serving `session` on its socket.
    pub(crate) fn unbind(&self, session: &str) {
        self.sockets.lock().expect("lock poisoned").remove(session);
    }

    /// One pass of the heal loop: reap what this pi started, and start what
    /// no lock holds.
    fn heal(&self) {
        let mut children = self.children.lock().expect("lock poisoned");
        children.retain_mut(|child| !matches!(child.try_wait(), Ok(Some(_))));
        drop(children);
        let Some(places) = self.places.get() else {
            return;
        };
        for service in places.discover.services() {
            self.start_if_free(places, &service);
        }
    }

    /// Hold the lock for a service, or leave it: the service itself holds
    /// the lock fd for its lifetime, so `flock` saying no elsewhere is the
    /// whole liveness answer.
    fn start_if_free(&self, places: &Places, service: &pi_tools::scripts::Service) {
        let lock = places.locks.join(format!("{}.lock", service.name));
        let Ok(file) = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock)
        else {
            return;
        };
        // SAFETY: flock only, no allocation between call and check.
        let held = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if held != 0 {
            let why = std::io::Error::last_os_error();
            if why.kind() != std::io::ErrorKind::WouldBlock {
                tracing::warn!(target: "pi::services", service = &service.name, %why, "lock not taken");
            }
            return;
        }
        let log = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(places.logs.join(format!("{}.log", service.name)))
            .ok();
        let mut cmd = service.command();
        cmd.env("PI_SERVICE_LOCK_FD", LOCK_FD.to_string())
            .env("PI_SESSIONS_DIR", &places.sessions)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(log.map(Stdio::from).unwrap_or(Stdio::null()));
        let lock_fd = file.as_raw_fd();
        // SAFETY: only async-signal-safe calls between fork and exec.
        unsafe {
            cmd.pre_exec(move || {
                // dup2 clears close-on-exec on the copy; a lock already at 3
                // has to have it cleared by hand.
                let ok = if lock_fd == LOCK_FD {
                    libc::fcntl(LOCK_FD, libc::F_SETFD, 0)
                } else {
                    libc::dup2(lock_fd, LOCK_FD)
                };
                if ok < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                if libc::setsid() < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        match cmd.spawn() {
            Ok(child) => {
                tracing::info!(target: "pi::services", service = &service.name, pid = child.id(), "service started");
                self.children.lock().expect("lock poisoned").push(child);
            }
            Err(why) => {
                tracing::warn!(target: "pi::services", service = &service.name, %why, "service not started");
            }
        }
    }
}

/// Spawned `Listen` tasks for one connection, aborted when the connection ends.
struct Listeners(Vec<tokio::task::AbortHandle>);

impl Drop for Listeners {
    fn drop(&mut self) {
        for handle in &self.0 {
            handle.abort();
        }
    }
}

/// One connection from a service: every frame it speaks, answered.
async fn serve(
    stream: UnixStream,
    session: String,
    ingress: Arc<Ingress>,
    slots: Slots,
    slot: u64,
    sessions: PathBuf,
    pairs: Pairs,
) {
    let _guard = Slot(slots.clone(), slot);
    let (read, mut write) = stream.into_split();
    let (to, mut from) = mpsc::channel::<Value>(16);
    let writer = tokio::spawn(async move {
        while let Some(frame) = from.recv().await {
            let Ok(bytes) = wire::encode(&frame) else {
                continue;
            };
            if !matches!(
                tokio::time::timeout(WRITE_TIMEOUT, write.write_all(&bytes)).await,
                Ok(Ok(()))
            ) {
                return;
            }
        }
    });
    let mut frames = wire::Frames::new(read);
    let mut conn = Conn {
        session,
        ingress,
        slots,
        slot,
        sessions,
        pairs,
        nonce: crate::execution::messages::new_id(),
        client: String::new(),
        to,
        listeners: Listeners(Vec::new()),
    };
    while let Ok(frame) = frames.next().await {
        // Whether the connection stays up: a frame pi will not serve ends it.
        if !conn.answer(frame).await {
            break;
        }
    }
    drop(conn);
    let _ = writer.await;
}

/// Per-connection state for serving frames from one connected service peer.
struct Conn {
    session: String,
    ingress: Arc<Ingress>,
    slots: Slots,
    slot: u64,
    /// The directory `peers` reads: every session's socket and meta live here.
    sessions: PathBuf,
    /// How many lines each sender has handed this session lately.
    pairs: Pairs,
    nonce: message::MessageId,
    client: String,
    to: mpsc::Sender<Value>,
    listeners: Listeners,
}

impl Conn {
    async fn send(&self, frame: Value) -> bool {
        self.to.send(frame).await.is_ok()
    }

    /// Answer a frame pi will not do, by id when it has one.
    async fn refuse(&self, id: Option<&Id>, code: &str, why: &str) -> bool {
        tracing::warn!(target: "pi::services", %why, "frame refused");
        self.send(wire::error(id, code, why)).await
    }

    /// One line from a service: a request, a notice, or a reply with no question
    /// behind it. Whether the connection stays up.
    async fn answer(&mut self, frame: Value) -> bool {
        if frame.get("op").is_none() {
            let closed = match frame.get("id") {
                Some(id) => match Id::deserialize(id) {
                    Ok(id) => wire::failure(&id, "closed", "no question is waiting under that id"),
                    Err(_) => wire::unreadable("frame", "a reply needs a usable id"),
                },
                None => wire::unreadable("frame", "a reply needs an id"),
            };
            return self.send(closed).await;
        }
        let incoming = match wire::decode(&frame) {
            Ok(incoming) => incoming,
            Err(err_frame) => {
                tracing::warn!(target: "pi::services", frame = %err_frame, "frame rejected");
                return self.send(err_frame).await;
            }
        };
        match incoming {
            Incoming::Initialize {
                id,
                protocol,
                client: name,
            } => {
                let frame = wire::initialize(
                    &id,
                    protocol,
                    "service",
                    Some(&self.session),
                    &self.ingress.root,
                    SERVICE_CAPABILITIES,
                );
                if protocol == wire::PROTOCOL {
                    let name = name.trim();
                    if !name.is_empty() {
                        self.client = name.to_string();
                    }
                    tracing::info!(
                        target: "pi::services",
                        session = %self.session,
                        client = %self.client,
                        "service initialized"
                    );
                }
                self.send(frame).await
            }
            Incoming::Info { id } => {
                self.send(wire::info(
                    &id,
                    Some(&self.session),
                    &self.ingress.root,
                    self.ingress.is_busy(),
                ))
                .await
            }
            Incoming::Send {
                id,
                text,
                note,
                more,
            } => {
                if more {
                    return self
                        .refuse(
                            id.as_ref(),
                            "frame",
                            "a service may not hold the checkout open",
                        )
                        .await;
                }
                if !note.is_empty() {
                    return self
                        .refuse(id.as_ref(), "frame", "a service may not attach turn notes")
                        .await;
                }
                // The person's words, not the person's authority: a service relays
                // what was said, never a command.
                if text.starts_with('!') {
                    return self
                        .refuse(
                            id.as_ref(),
                            "denied",
                            "a line from a service may not run shell commands",
                        )
                        .await;
                }
                self.submit_wire(
                    id.as_ref(),
                    WireKind::Request(Request::ToModel(InputKind::User)),
                    vec![Block::Text(text)],
                )
                .await
            }
            Incoming::Event {
                id,
                text,
                source,
                reason,
                key,
                reply_to,
            } => {
                if !admits(&self.pairs, &source, &self.session) {
                    return self
                        .refuse(
                            id.as_ref(),
                            "busy",
                            "too many lines from this sender; wait and try again",
                        )
                        .await;
                }
                let event = key
                    .filter(|k| !k.trim().is_empty())
                    .or_else(|| id.as_ref().map(ToString::to_string))
                    .unwrap_or_else(|| crate::execution::messages::new_id().as_str().to_string());
                let mut said = json!({
                    "source": source,
                    "reason": reason,
                    "event": event,
                });
                if let Some(reply_to) = reply_to.filter(|to| !to.trim().is_empty()) {
                    said["reply_to"] = json!(reply_to);
                }
                self.submit_wire(
                    id.as_ref(),
                    WireKind::Request(Request::ToModel(InputKind::Automatic)),
                    vec![Block::Text(text), Block::Data(said)],
                )
                .await
            }
            Incoming::Reply { id, .. } => {
                self.refuse(id.as_ref(), "frame", "a service may not answer questions")
                    .await
            }
            Incoming::Ask { id, .. } => {
                self.refuse(
                    id.as_ref(),
                    "frame",
                    "a service may not ask; it may send and report",
                )
                .await
            }
            Incoming::Listen {
                id,
                to: Listening::Session,
                cursor,
            } => match self.ingress.messages.observe(cursor) {
                Ok(observation) => {
                    let cursor = observation.cursor().clone();
                    if !self.send(wire::reply(&id, json!({"cursor": cursor}))).await {
                        return false;
                    }
                    let to = self.to.clone();
                    let task = tokio::spawn(async move {
                        let mut observation = observation;
                        while let Ok(event) = observation.next().await {
                            let frame = wire::message(&event.cursor, event.message.as_ref());
                            if to.send(frame).await.is_err() {
                                return;
                            }
                        }
                    });
                    self.listeners.0.push(task.abort_handle());
                    true
                }
                Err(why) => {
                    self.send(wire::failure(&id, "internal", why.to_string()))
                        .await
                }
            },
            Incoming::Listen {
                id,
                to: Listening::Questions,
                cursor: _,
            } => {
                self.send(wire::failure(
                    &id,
                    "frame",
                    "a service may not listen to questions",
                ))
                .await
            }
            Incoming::Peers { id } => {
                let peers = peers_in(&self.sessions);
                match serde_json::to_value(peers) {
                    Ok(peers) => self.send(wire::reply(&id, json!({ "peers": peers }))).await,
                    Err(why) => {
                        self.send(wire::failure(&id, "internal", why.to_string()))
                            .await
                    }
                }
            }
            Incoming::Status { text } => {
                let mut guard = self.slots.lock().expect("lock poisoned");
                match text {
                    Some(text) if !text.trim().is_empty() => {
                        guard.insert(self.slot, text);
                    }
                    _ => {
                        guard.remove(&self.slot);
                    }
                }
                true
            }
            Incoming::Stop {} => true,
        }
    }

    async fn submit_wire(&self, id: Option<&Id>, kind: WireKind, body: Vec<Block>) -> bool {
        let msg_id = match request_message_id(id, &self.client, &self.nonce) {
            Ok(msg_id) => msg_id,
            Err(why) => return self.refuse(id, "frame", &why).await,
        };
        let session = match message::SessionId::new(self.session.clone()) {
            Ok(session) => session,
            Err(why) => {
                tracing::warn!(target: "pi::services", %why, "send refused");
                return self.refuse(id, "frame", &why.to_string()).await;
            }
        };
        let wire = WireMessage {
            id: msg_id,
            session,
            by: None,
            at: agent::session::now(),
            kind,
            body,
        };
        let ingress = self.ingress.clone();
        let submitted = tokio::task::spawn_blocking(move || ingress.submit(0, wire))
            .await
            .map_err(|e| SubmitError::Rejected(e.to_string()))
            .and_then(|res| res);
        match submitted {
            Ok(receipt) => match id {
                Some(id) => {
                    self.send(wire::accepted(id, Some(receipt.request.message().as_str())))
                        .await
                }
                None => true,
            },
            Err(err) => {
                let code = match &err {
                    SubmitError::Closed => "session",
                    SubmitError::Rejected(_) => "frame",
                };
                self.refuse(id, code, &err.to_string()).await
            }
        }
    }
}

fn request_message_id(
    id: Option<&Id>,
    client: &str,
    nonce: &message::MessageId,
) -> Result<message::MessageId, String> {
    let Some(id) = id else {
        return Ok(crate::execution::messages::new_id());
    };
    let raw = if client.is_empty() {
        format!("conn:{}:{id}", nonce.as_str())
    } else {
        format!("svc:{client}:{id}")
    };
    message::MessageId::new(raw).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::execution::messages::Messages;
    use crate::execution::queue::Queue;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    fn test_services(dir: &std::path::Path) -> Arc<Services> {
        let services = Arc::new(Services::default());
        let _ = services.places.set(Places {
            tools: dir.join("tools"),
            discover: pi_tools::scripts::Dir::new(dir.join("tools")),
            locks: dir.join("locks"),
            logs: dir.join("logs"),
            sessions: dir.to_path_buf(),
        });
        services
    }

    async fn exchange(
        write: &mut tokio::net::unix::OwnedWriteHalf,
        read: &mut BufReader<tokio::net::unix::OwnedReadHalf>,
        frame: Value,
    ) -> Value {
        let mut line = serde_json::to_vec(&frame).unwrap();
        line.push(b'\n');
        write.write_all(&line).await.unwrap();
        let mut resp = String::new();
        read.read_line(&mut resp).await.unwrap();
        serde_json::from_str(&resp).unwrap()
    }

    #[tokio::test]
    async fn bind_serves_protocol_5_and_unbind_aborts_open_connections() {
        let dir = tempfile::tempdir().unwrap();
        let services = test_services(dir.path());
        let session = message::SessionId::new("svc-s1".into()).unwrap();
        let messages = Messages::new(session);
        let queue = Queue::default();
        let ingress = Arc::new(Ingress::new(
            dir.path().to_path_buf(),
            1,
            messages,
            queue.clone(),
        ));
        services.bind("svc-s1", ingress.clone(), None, false);
        let meta = dir.path().join("svc-s1.json");
        assert!(
            meta.exists(),
            "bind must leave a peer meta beside the socket"
        );
        services.set_teammate("svc-s1", true);
        let peer: Peer = serde_json::from_slice(&std::fs::read(&meta).unwrap()).unwrap();
        assert!(peer.teammate, "membership reaches other pi processes");
        assert!(!peer.is_external_root());

        let sock = dir.path().join("svc-s1.sock");
        let stream = UnixStream::connect(&sock).await.unwrap();
        let (r, mut w) = stream.into_split();
        let mut r = BufReader::new(r);

        let hello = exchange(
            &mut w,
            &mut r,
            json!({"id": 1, "op": "initialize", "protocol": 5, "client": "sensor"}),
        )
        .await;
        assert_eq!(hello["result"]["mode"], "service");
        assert_eq!(hello["result"]["session"], "svc-s1");

        let info = exchange(&mut w, &mut r, json!({"id": 2, "op": "info"})).await;
        assert_eq!(info["result"]["busy"], false);

        let peers = exchange(&mut w, &mut r, json!({"id": 4, "op": "peers"})).await;
        assert_eq!(peers["result"]["peers"][0]["session"], "svc-s1");
        assert_eq!(
            peers["result"]["peers"][0]["workspace"],
            dir.path().to_str().unwrap()
        );

        // A meta left by a killed session names no live socket, so it is not a peer.
        let stale = dir.path().join("dead.json");
        std::fs::write(
            &stale,
            json!({"session": "dead", "workspace": "/gone", "started": 0}).to_string(),
        )
        .unwrap();
        let peers = exchange(&mut w, &mut r, json!({"id": 5, "op": "peers"})).await;
        assert_eq!(peers["result"]["peers"].as_array().unwrap().len(), 1);
        assert!(
            !stale.exists(),
            "a peer list drops the meta of a dead session"
        );

        w.write_all(b"{\"op\":\"status\",\"text\":\"ok\"}\n")
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            while services.statuses("svc-s1") != vec!["ok".to_string()] {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();

        let sent = exchange(
            &mut w,
            &mut r,
            json!({"id": "r1", "op": "send", "text": "hello"}),
        )
        .await;
        assert_eq!(sent["result"]["accepted"], true);
        let msg_id = sent["result"]["message"].as_str().unwrap().to_string();

        // Retry with the same id succeeds idempotently and queues once.
        let retry = exchange(
            &mut w,
            &mut r,
            json!({"id": "r1", "op": "send", "text": "hello"}),
        )
        .await;
        assert_eq!(retry["result"]["message"], msg_id);
        assert_eq!(queue.lock().len(), 1);
        // A line handed over by another session lands once, as automatic input.
        let handed = tell_in(
            dir.path(),
            "svc-s1",
            "another session says hi",
            "sender",
            "cross-session",
            None,
        )
        .await
        .unwrap();
        assert_eq!(handed.workspace, dir.path());
        assert!(
            !handed.message.is_empty(),
            "a tell answers the message it filed"
        );
        assert!(
            !handed.thread.is_empty(),
            "a tell names the event a reply answers"
        );
        assert_eq!(
            queue.lock().len(),
            2,
            "the handed line joins the queue once"
        );

        // A name that could step outside the sessions directory is refused.
        assert!(
            tell_in(dir.path(), "../escape", "x", "sender", "test", None)
                .await
                .is_err()
        );

        // One sender gets so many lines a minute; the next is refused, not queued.
        let mut last = Value::Null;
        for i in 0..=PAIR_LIMIT {
            last = exchange(
                &mut w,
                &mut r,
                json!({"id": format!("f{i}"), "op": "event", "text": format!("flood {i}"),
                       "source": "flood", "reason": "test"}),
            )
            .await;
        }
        assert_eq!(last["error"]["code"], "busy");

        let info_busy = exchange(&mut w, &mut r, json!({"id": 3, "op": "info"})).await;
        assert_eq!(info_busy["result"]["busy"], true);

        // Clearing status removes the slot; unbinding drops socket and open connection.
        w.write_all(b"{\"op\":\"status\",\"text\":null}\n")
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            while !services.statuses("svc-s1").is_empty() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();

        ingress.close();
        let closed = exchange(
            &mut w,
            &mut r,
            json!({"id": "r2", "op": "event", "text": "x", "source": "sensor", "reason": "disk"}),
        )
        .await;
        assert_eq!(closed["error"]["code"], "session");

        services.unbind("svc-s1");
        let mut eof = String::new();
        let bytes = tokio::time::timeout(Duration::from_secs(2), r.read_line(&mut eof))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(bytes, 0, "unbind must close open service connections");
        assert!(!sock.exists());
        assert!(!meta.exists(), "unbind must remove the peer meta");
    }
}
