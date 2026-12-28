//! Checked input admission and ownership while an input waits for execution.

use super::{Error, Failure, LIMITS, Messages, Responder, Table, new_id};
use message::{Block, Kind, Message, MessageId, Request, RequestId, Status, WireKind, WireMessage};
use std::borrow::Cow;
use std::sync::Arc;

impl Messages {
    /// Inputs admitted after a stop wait for a fresh run.
    pub(crate) fn stop_joining(&self) {
        let mut table = self.lock();
        table.stopping = table.active.is_some();
    }

    pub fn admit(
        &self,
        origin: crate::driver::Origin,
        prompt: agent::session::Prompt,
    ) -> Result<AdmittedInput, Error> {
        let wire = self.input_wire(origin, &prompt)?;
        let message = wire.validate(None, LIMITS)?;
        match self.admit_message(message, prompt)? {
            Admission::Accepted(input) => Ok(input),
            Admission::Existing { .. } => Err(Error::Conflict),
        }
    }

    /// Semantic input bypasses text command parsing; its session and kind are explicit.
    pub fn admit_wire(&self, wire: WireMessage) -> Result<Admission, Error> {
        let message = wire.validate(None, LIMITS)?;
        let Kind::Request(Request::ToModel(kind)) = message.kind() else {
            return Err(Error::Parent);
        };
        let automatic = *kind == message::InputKind::Automatic;
        let mut text = Vec::new();
        let mut images = Vec::new();
        let mut envelope: Option<EventEnvelope<'_>> = None;
        for block in message.body() {
            match block {
                Block::Text(value) => text.push(Cow::Borrowed(value.as_str())),
                Block::Data(value) => {
                    if automatic
                        && envelope.is_none()
                        && let Some(parsed) = EventEnvelope::parse(value)
                    {
                        envelope = Some(parsed);
                    } else {
                        text.push(Cow::Owned(value.to_string()));
                    }
                }
                Block::Image(image) => images.push(image.clone()),
                Block::Reasoning(_) => return Err(Error::Parent),
            }
        }
        let body = text.join("\n");
        let (shown, relayed) = if automatic {
            match envelope {
                Some(meta) => (meta.shown(&body), meta.relayed()),
                None => (
                    "automatic input".into(),
                    "This input was submitted by a program.".into(),
                ),
            }
        } else {
            (String::new(), String::new())
        };
        let prompt = agent::session::Prompt {
            text: body,
            images,
            shown: automatic.then_some(shown),
            relayed: automatic.then_some(relayed),
            context: Vec::new(),
        };
        self.admit_message(message, prompt)
    }

    fn admit_message(
        &self,
        message: Message,
        prompt: agent::session::Prompt,
    ) -> Result<Admission, Error> {
        let mut table = self.lock();
        let (id, fresh) = table.insert_input(message)?;
        if !fresh {
            return Ok(Admission::Existing {
                response: table.requests[id.message()].response.clone(),
                request: id,
            });
        }
        let original = table.requests[id.message()].request.clone();
        Ok(Admission::Accepted(AdmittedInput {
            delivery: None,
            handoff_limits: None,
            prompt,
            ticket: PendingInput {
                messages: self.clone(),
                original,
                started: false,
            },
        }))
    }

    fn stop_waiting(&self, id: &MessageId, status: Status) {
        let path = {
            let mut table = self.lock();
            if table.active.as_ref() == Some(id)
                || table
                    .requests
                    .get(id)
                    .is_none_or(|record| record.response.is_some())
            {
                return;
            }
            if table.waiting.contains(id) {
                table.queued_bytes -= table.requests[id].request.encoded_bytes();
            }
            let wire = WireMessage {
                id: new_id(),
                session: table.session.clone(),
                by: Some(id.clone()),
                at: agent::session::now(),
                kind: WireKind::Response {
                    request: id.clone(),
                    status,
                },
                body: Vec::new(),
            };
            if let Err(error) = table.finish(id, wire) {
                table.waiting.retain(|queued| queued != id);
                if let Some(record) = table.requests.get_mut(id) {
                    record.abandoned = true;
                }
                tracing::warn!(target: "pi::session", request = id.as_str(), error = %error, "queued input could not be closed");
                return;
            }
            table.waiting.retain(|queued| queued != id);
            table.cancellation_epoch += 1;
            if table.cancellation_save {
                return;
            }
            let path = table
                .archive
                .as_ref()
                .map(|archive| archive.location().clone());
            if path.is_some() {
                table.cancellation_save = true;
            }
            path
        };
        if let Some(path) = path {
            let messages = self.clone();
            crate::core::saves::behind(move || {
                loop {
                    let epoch = messages.lock().cancellation_epoch;
                    let result = messages.snapshot().save(&path);
                    let mut table = messages.lock();
                    if let Err(error) = result {
                        table.cancellation_save = false;
                        tracing::warn!(target: "pi::session", session = table.session.as_str(), error = %error, "cancelled input was not saved");
                        break;
                    }
                    if epoch == table.cancellation_epoch {
                        table.cancellation_save = false;
                        break;
                    }
                }
            });
        }
    }

    fn input_wire(
        &self,
        origin: crate::driver::Origin,
        prompt: &agent::session::Prompt,
    ) -> Result<WireMessage, Error> {
        let id = new_id();
        let mut body = vec![Block::Text(prompt.text.clone())];
        body.extend(prompt.images.iter().cloned().map(Block::Image));
        let kind = match origin {
            crate::driver::Origin::Message(_) => return Err(Error::Parent),
            crate::driver::Origin::Typed | crate::driver::Origin::Input(_) => {
                message::InputKind::User
            }
            crate::driver::Origin::Background => {
                body.push(Block::Data(serde_json::json!({ "source": "background", "reason": prompt.relayed.as_deref().unwrap_or("background result"), "event": id.as_str() })));
                message::InputKind::Automatic
            }
        };
        let wire = WireMessage {
            id,
            session: self.session(),
            by: None,
            at: agent::session::now(),
            kind: WireKind::Request(Request::ToModel(kind)),
            body,
        };
        Ok(wire)
    }
}

/// Retries report the original request without granting a second execution ticket.
pub enum Admission {
    Accepted(AdmittedInput),
    Existing {
        request: RequestId,
        response: Option<Arc<Message>>,
    },
}

/// An admitted immutable model input, owned by its queue until execution starts.
pub struct AdmittedInput {
    pub(crate) handoff_limits: Option<Arc<crate::core::team::HandoffLimits>>,
    delivery: Option<Box<crate::core::team::Delivery>>,
    prompt: agent::session::Prompt,
    ticket: PendingInput,
}

impl AdmittedInput {
    /// Check the same admission rules before dequeueing and again at attachment.
    fn in_line(&self, table: &Table, owner: Option<&MessageId>) -> bool {
        !table.stopping
            && table.active.as_ref() == owner
            && table.waiting.front() == Some(self.ticket.original.id())
            && (owner.is_none()
                || (self.handoff_limits.is_none()
                    && table.active_scope.as_ref() == self.team_scope()))
    }

    pub fn is_next(&self) -> bool {
        self.in_line(&self.ticket.messages.lock(), None)
    }

    /// Next in line for the request `parent` owns, the only one that may take it now.
    pub(crate) fn joins(&self, parent: &RequestId) -> bool {
        self.in_line(&self.ticket.messages.lock(), Some(parent.message()))
    }

    pub fn message(&self) -> &Message {
        &self.ticket.original
    }
    pub(crate) fn presentation(mut self, shown: String, relayed: String) -> Self {
        self.prompt.shown = Some(shown);
        self.prompt.relayed = Some(relayed);
        self
    }
    pub fn prompt(&self) -> &agent::session::Prompt {
        &self.prompt
    }

    pub(crate) fn recall(&self) {
        if let Some(delivery) = &self.delivery {
            delivery.recall();
        }
    }

    pub(crate) fn team_scope(&self) -> Option<&crate::core::team::TurnScope> {
        self.delivery.as_ref().map(|d| &d.scope)
    }

    pub(crate) fn set_delivery(&mut self, delivery: crate::core::team::Delivery) {
        self.delivery = Some(Box::new(delivery));
    }

    pub fn start(self) -> Result<(agent::session::Prompt, Responder), Error> {
        self.attach(None)
    }

    /// Join the conversation's running request instead of starting another.
    pub(crate) fn join(
        self,
        parent: &RequestId,
    ) -> Result<(agent::session::Prompt, Responder), Error> {
        self.attach(Some(parent))
    }

    /// Take the conversation's next request: a new one, or the running one `owner` names.
    fn attach(
        mut self,
        owner: Option<&RequestId>,
    ) -> Result<(agent::session::Prompt, Responder), Error> {
        if self.delivery.as_ref().is_some_and(|d| !d.valid()) {
            return Err(Error::Withdrawn);
        }
        let mut table = self.ticket.messages.lock();
        if !self.in_line(&table, owner.map(RequestId::message)) {
            return Err(Error::Busy);
        }
        table.waiting.pop_front();
        table.queued_bytes -= self.ticket.original.encoded_bytes();
        if owner.is_none() {
            table.active = Some(self.ticket.original.id().clone());
            table.active_scope = self.team_scope().cloned();
        }
        // A running turn may consume a newer user instruction. Calls already
        // created by that turn must not inherit the new instruction.
        if let Some(delivery) = &self.delivery
            && table
                .active_instruction
                .is_none_or(|(generation, _)| generation != delivery.instruction)
        {
            table.active_instruction = Some((delivery.instruction, table.base + table.order.len()));
        }
        self.ticket.started = true;
        let responder = Responder {
            messages: self.ticket.messages.clone(),
            original: self.ticket.original.clone(),
            finished: false,
        };
        drop(table);
        if let Some(delivery) = self.delivery {
            delivery.accept(self.ticket.original.session().as_str(), &mut self.prompt);
        }
        Ok((self.prompt, responder))
    }

    pub fn reject(mut self, failure: Failure) {
        self.ticket
            .messages
            .stop_waiting(self.ticket.original.id(), Status::Failed(failure));
        self.ticket.started = true;
    }
}

struct PendingInput {
    messages: Messages,
    original: Arc<Message>,
    started: bool,
}

impl Drop for PendingInput {
    fn drop(&mut self) {
        if !self.started {
            self.messages
                .stop_waiting(self.original.id(), Status::Stopped);
        }
    }
}

struct EventEnvelope<'a> {
    source: &'a str,
    reason: &'a str,
    event: &'a str,
    reply_to: Option<&'a str>,
}

impl<'a> EventEnvelope<'a> {
    fn parse(value: &'a serde_json::Value) -> Option<Self> {
        let obj = value.as_object()?;
        let source = obj.get("source")?.as_str().filter(|s| !s.is_empty())?;
        let reason = obj.get("reason")?.as_str().filter(|s| !s.is_empty())?;
        let event = obj.get("event")?.as_str().filter(|s| !s.is_empty())?;
        let reply_to = obj
            .get("reply_to")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty());
        Some(Self {
            source,
            reason,
            event,
            reply_to,
        })
    }

    fn no_reply(&self) -> bool {
        self.reason.ends_with(" (no reply)")
    }

    fn base_reason(&self) -> &str {
        self.reason
            .strip_suffix(" (no reply)")
            .unwrap_or(self.reason)
    }

    fn is_peer(&self) -> bool {
        let base = self.base_reason();
        base.starts_with("from @") || base == "from peer session"
    }

    fn is_user_tell(&self) -> bool {
        self.reason == "from user" || self.reason.starts_with("from user (")
    }

    fn is_delivery_failure(&self) -> bool {
        self.reason == "delivery failure"
    }

    fn shown(&self, body: &str) -> String {
        let base = self.base_reason();
        let sender = if self.is_delivery_failure() {
            "delivery failure"
        } else if self.is_user_tell() {
            base.strip_prefix("from ").unwrap_or("user")
        } else {
            base.strip_prefix("from ")
                .filter(|role| role.starts_with('@'))
                .unwrap_or(self.source)
        };
        let preview = body.lines().map(str::trim).find(|line| !line.is_empty());
        match preview {
            Some(line) => format!("{sender}: {}", pi_store::text::clip(line, 72)),
            None if self.is_peer() || self.is_user_tell() || self.is_delivery_failure() => {
                sender.to_string()
            }
            None => format!("{sender} — {base}"),
        }
    }

    fn relayed(&self) -> String {
        let reply = self
            .reply_to
            .map(|id| format!(", reply_to: `{id}`"))
            .unwrap_or_default();
        if self.is_delivery_failure() {
            format!(
                "Delivery failure notice from `{}` (event: `{}`{reply}). Informational only; do not reply back.",
                self.source, self.event,
            )
        } else if self.is_user_tell() {
            format!(
                "Direct instruction from the user ({}, source session: `{}`, event: `{}`{reply}). Reply in this session. Your answer is not automatically shared with the team.",
                self.reason, self.source, self.event,
            )
        } else if self.is_peer() && self.no_reply() {
            format!(
                "Message {} (source: `{}`, event: `{}`{reply}). No reply needed unless you hit a blocker or have a concrete question.",
                self.base_reason(),
                self.source,
                self.event,
            )
        } else if self.is_peer() {
            format!(
                "Message {} (source: `{}`, event: `{}`{reply}). Reply in this session. Your answer is not automatically shared with the team.",
                self.reason, self.source, self.event,
            )
        } else {
            format!(
                "Automatic event from `{}` (reason: {}, event: `{}`{reply}).",
                self.source, self.reason, self.event,
            )
        }
    }
}

/// Extract `(source_session, event_id)` when `message` carries a peer `tell`
/// whose unexpected failure/stop should notify the sender.
pub(crate) fn peer_reply_target(message: &Message) -> Option<(String, String)> {
    if !matches!(
        message.kind(),
        Kind::Request(Request::ToModel(message::InputKind::Automatic))
    ) {
        return None;
    }
    let meta = message.body().iter().find_map(|block| match block {
        Block::Data(value) => EventEnvelope::parse(value),
        _ => None,
    })?;
    (meta.is_peer() && !meta.is_delivery_failure())
        .then(|| (meta.source.to_string(), meta.event.to_string()))
}
