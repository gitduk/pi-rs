use super::*;

impl Inner {
    // The running executions on `root` told of every turn there.
    fn followers<'a>(
        &'a self,
        root: &'a Path,
        delivery: Delivery<'a>,
    ) -> impl Iterator<Item = &'a Item> {
        (self.items.iter()).filter(move |i| {
            i.root == root && delivery.accepts(i) && i.running() && i.listens.follows()
        })
    }

    pub(super) fn tell_followers(&self, root: &Path, session: Option<&str>, told: Told) {
        for to in self
            .items
            .iter()
            .filter(|i| {
                i.root == root
                    && i.running()
                    && Delivery::from_source(session).accepts(i)
                    && matches!(i.listens, Listens::Turns(_) | Listens::Prompts(_))
            })
            .filter_map(|i| i.listens.to())
        {
            let _ = to.send(told.clone());
        }
    }
}

impl Table {
    /// Tell execution `id` about a turn its input opened, if it is still here.
    pub fn tell(&self, id: u64, told: Told) {
        let to = {
            let mut inner = self.lock();
            let Some(item) = inner.items.iter_mut().find(|i| i.id == id) else {
                return;
            };
            if let Told::Response { request, event } = &told {
                use ::execution::channel::Response;
                match event {
                    Response::Queued => {
                        if let std::collections::hash_map::Entry::Vacant(entry) =
                            item.requests.entry(*request)
                        {
                            entry.insert(RequestPhase::Queued);
                        } else {
                            return;
                        }
                    }
                    Response::Started => {
                        if item.requests.get(request) == Some(&RequestPhase::Started) {
                            return;
                        }
                        item.requests.insert(*request, RequestPhase::Started);
                    }
                    Response::Progress(_) => {
                        if item.requests.get(request) != Some(&RequestPhase::Started) {
                            return;
                        }
                    }
                    Response::Finished { .. } => {
                        if item.requests.remove(request).is_none() {
                            return;
                        }
                    }
                }
            }
            item.listens.to().cloned()
        };
        match &told {
            Told::Response { request, event } => match event {
                ::execution::channel::Response::Queued => {
                    tracing::info!(target: "pi::background", execution = id, request, "request queued")
                }
                ::execution::channel::Response::Started => {
                    tracing::info!(target: "pi::background", execution = id, request, "request started")
                }
                ::execution::channel::Response::Progress(text) => {
                    tracing::info!(target: "pi::background", execution = id, request, chars = text.chars().count(), "request progress")
                }
                ::execution::channel::Response::Finished { text, outcome } => {
                    tracing::info!(target: "pi::background", execution = id, request, ?outcome, chars = text.chars().count(), "request finished")
                }
            },
            Told::Started => {
                tracing::info!(target: "pi::background", execution = id, "told started")
            }
            Told::Progress(text) => tracing::info!(
                target: "pi::background", execution = id, chars = text.chars().count(), "told progress"
            ),
            Told::Reply(text) => tracing::info!(
                target: "pi::background", execution = id, chars = text.chars().count(), "told reply"
            ),
            Told::Asked => tracing::info!(target: "pi::background", execution = id, "told asked"),
            Told::Answer(answer) => {
                tracing::info!(target: "pi::background", execution = id, accepted = answer.is_ok(), answered = matches!(answer, Ok(Some(_))), "told answer")
            }
            // Said where they happen: a question up or down, an answer refused.
            Told::Question { .. } | Told::Closed(_) | Told::Refused { .. } => {}
            Told::Linked { operation, request } => {
                tracing::info!(target:"pi::background", execution=id, operation, request=request.as_str(), "operation linked")
            }
        }
        if let Some(to) = to {
            let _ = to.send(told);
        }
    }

    /// Relay changed output from running executions to their checkout's followers.
    pub fn relay_progress(&self) {
        let watched: Vec<_> = {
            let mut inner = self.lock();
            let now = Instant::now();
            if inner
                .progress_at
                .is_some_and(|at| now.duration_since(at) < PROGRESS_EVERY)
            {
                return;
            }
            inner.progress_at = Some(now);
            let followed: HashSet<_> = inner
                .items
                .iter()
                .filter(|i| i.listens.follows())
                .map(|i| &i.root)
                .collect();
            inner
                .items
                .iter()
                .filter(|i| i.running() && i.listens.to().is_none())
                .filter(|i| followed.contains(&i.root))
                .filter_map(|i| {
                    i.output
                        .clone()
                        .map(|peek| (i.id, i.run, i.root.clone(), peek))
                })
                .collect()
        };
        for (id, run, root, peek) in watched {
            let latest = pi_store::text::last_line(&peek.latest());
            if latest.trim().is_empty() {
                continue;
            }
            let followers = {
                let mut inner = self.lock();
                let Some(at) = inner.mine(id, run) else {
                    continue;
                };
                if inner.items[at].last_output == latest {
                    continue;
                }
                inner.items[at].last_output = latest.clone();
                let session = inner.items[at]
                    .owner
                    .as_ref()
                    .map(|owner| owner.session.as_str());
                inner
                    .followers(&root, Delivery::from_source(session))
                    .map(|i| i.id)
                    .collect::<Vec<_>>()
            };
            let text = format!("#{id}: {latest}");
            for follower in followers {
                self.tell(follower, Told::Progress(text.clone()));
            }
        }
    }

    /// The running executions on `root` told of every turn there.
    pub fn followers(&self, root: &Path, session: Option<&str>) -> Vec<u64> {
        (self.lock().followers(root, Delivery::Session(session)))
            .map(|i| i.id)
            .collect()
    }
}

impl ::execution::channel::Channel for Handle {
    fn watch_prompts(&self) {
        let mut inner = self.table.lock();
        let Some(at) = inner.mine(self.id, self.run) else {
            return;
        };
        let item = &mut inner.items[at];
        let to = match &item.listens {
            Listens::Never => return,
            Listens::Inputs(to) | Listens::Turns(to) | Listens::Prompts(to) => to.clone(),
        };
        if !matches!(item.listens, Listens::Prompts(_)) {
            tracing::info!(target: "pi::background", execution = self.id, "watching runtime prompts");
        }
        item.listens = Listens::Prompts(to.clone());
        let root = item.root.clone();
        let session = item.owner.as_ref().map(|o| o.session.clone());
        let delivery = Delivery::from_source(session.as_deref());
        for (_, q) in inner
            .standing
            .iter()
            .filter(|(r, q)| *r == root && delivery.accepts_owner(q.session.as_deref()))
        {
            let _ = to.send(Told::Question {
                id: q.id,
                asked: q.asked(),
                request: q.request.clone(),
            });
        }
    }
    fn answer_text(&self, question: u64, text: String) {
        let mut inner = self.table.lock();
        let Some(at) = inner.mine(self.id, self.run) else {
            return;
        };
        let item = &inner.items[at];
        let delivery = Delivery::Session(item.owner.as_ref().map(|o| o.session.as_str()));
        if inner.standing.iter().any(|(r, q)| {
            r == &item.root
                && q.id == question
                && q.back
                && delivery.accepts_owner(q.session.as_deref())
        }) && !text.trim().is_empty()
        {
            tracing::info!(target: "pi::background", execution = self.id, question, chars = text.chars().count(), "runtime text answer");
            inner.answered(question, "answered through a channel", Some(text));
        } else {
            let why = if text.trim().is_empty() {
                "answer text must not be blank"
            } else {
                "input is no longer waiting"
            };
            tracing::warn!(target: "pi::background", execution = self.id, question, why, "runtime text answer refused");
            if let Some(to) = item.listens.to() {
                let _ = to.send(Told::Refused {
                    question,
                    why: why.into(),
                });
            }
        }
        drop(inner);
        self.table.wake();
    }

    fn message(&self, wire: message::WireMessage) -> Result<::execution::channel::Receipt, String> {
        let id = wire.id.clone();
        let session = wire.session.clone();
        let result = self
            .table
            .ingress_for(self.id, self.run, &session)
            .and_then(|ingress| match &wire.kind {
                message::WireKind::Request(_) => {
                    ingress.submit(self.id, wire).map_err(|e| e.to_string())
                }
                message::WireKind::Response { .. } => {
                    self.table.accept_user_response(&ingress.messages, wire)
                }
            });
        match &result {
            Ok(receipt) => {
                tracing::info!(target: "pi::background", execution = self.id, input = id.as_str(), request = receipt.request.message().as_str(), session = session.as_str(), "model message accepted");
                self.table.wake();
            }
            Err(why) => {
                tracing::warn!(target: "pi::background", execution = self.id, input = id.as_str(), session = session.as_str(), %why, "model message rejected")
            }
        }
        result
    }

    fn observe(
        &self,
        session: message::SessionId,
        cursor: Option<::execution::channel::Cursor>,
    ) -> Result<Box<dyn ::execution::channel::Observation>, String> {
        let result = self
            .table
            .ingress_for(self.id, self.run, &session)
            .and_then(|ingress| ingress.messages.observe(cursor).map_err(|e| e.to_string()));
        match &result {
            Ok(observation) => {
                tracing::info!(target: "pi::background", execution = self.id, session = session.as_str(), next = observation.cursor().next, "observing model messages")
            }
            Err(why) => {
                tracing::warn!(target: "pi::background", execution = self.id, session = session.as_str(), %why, "model observation rejected")
            }
        }
        result
            .map(|observation| Box::new(observation) as Box<dyn ::execution::channel::Observation>)
    }

    fn listen(&self, to: Sender) {
        self.table
            .update(self.id, self.run, |i| i.listens = Listens::Inputs(to));
    }

    fn status(&self, text: String) {
        self.table.update_if(self.id, self.run, |i| {
            if i.progress == text {
                return false;
            }
            tracing::info!(target: "pi::background", execution = self.id, status_bytes = text.len(), "status");
            i.progress = text;
            true
        });
    }

    fn result(&self, text: String) {
        tracing::info!(target: "pi::background", execution = self.id, bytes = text.len(), "result");
        self.table.update(self.id, self.run, |i| {
            let due = i.due(&text);
            i.wait(Back::Result(due));
        });
    }

    // Writing instead of picking answers every question that does not wait:
    // what they wrote is the answer.
    fn input(&self, text: String, note: String) -> bool {
        tracing::info!(target: "pi::background", execution = self.id, bytes = text.len(), "input");
        let mut inner = self.table.lock();
        let Some(at) = inner.mine(self.id, self.run) else {
            return false;
        };
        let root = inner.items[at].root.clone();
        let session = inner.items[at]
            .owner
            .as_ref()
            .map(|owner| owner.session.as_str());
        let lapsed: Vec<u64> = (inner.standing.iter())
            .filter(|(r, q)| {
                *r == root
                    && !q.back
                    && Delivery::Session(session).accepts_owner(q.session.as_deref())
            })
            .map(|(_, q)| q.id)
            .collect();
        for id in lapsed {
            inner.void(id, "the person wrote instead");
        }
        let queued = inner.items[at].wait(Back::Input { text, note });
        drop(inner);
        if queued {
            self.table.wake();
        }
        queued
    }

    fn choose(&self, asked: Asked) {
        if let Err(why) = self.put_question(asked, None) {
            tracing::warn!(target: "pi::background", execution = self.id, %why, "a question dropped");
        }
    }

    fn ask(&self, asked: Asked) -> Result<Answer, String> {
        let (to, answer) = oneshot::channel();
        self.put_question(asked, Some(to))?;
        Ok(answer)
    }

    fn task(
        &self,
        text: String,
        source: String,
        reason: String,
        event: Option<String>,
        reply_to: Option<String>,
    ) -> Result<::execution::channel::Receipt, String> {
        let event =
            event.unwrap_or_else(|| crate::execution::messages::new_id().as_str().to_string());
        let mut said = json!({
            "source": source, "reason": reason, "event": event
        });
        if let Some(reply_to) = reply_to.filter(|to| !to.trim().is_empty()) {
            said["reply_to"] = json!(reply_to);
        }
        let wire = self.wire(
            message::WireKind::Request(message::Request::ToModel(message::InputKind::Automatic)),
            vec![message::Block::Text(text), message::Block::Data(said)],
        )?;
        self.message(wire)
    }

    fn busy(&self) -> bool {
        let ingress = {
            let inner = self.table.lock();
            let Some(at) = inner.mine(self.id, self.run) else {
                return false;
            };
            let Some(session) = inner.items[at]
                .owner
                .as_ref()
                .and_then(|owner| message::SessionId::new(owner.session.clone()).ok())
            else {
                return false;
            };
            inner
                .inputs
                .get(&session)
                .and_then(std::sync::Weak::upgrade)
        };
        ingress.is_some_and(|ingress| ingress.is_busy())
    }

    fn respond(
        &self,
        to: message::MessageId,
        text: String,
        stop: bool,
    ) -> Result<::execution::channel::Receipt, String> {
        let wire = self.wire(
            message::WireKind::Response {
                request: to,
                status: if stop {
                    message::Status::Stopped
                } else {
                    message::Status::Done
                },
            },
            vec![message::Block::Text(text)],
        )?;
        self.message(wire)
    }

    fn answer(&self, question: u64, picks: Vec<usize>) {
        let mut inner = self.table.lock();
        inner.sweep();
        let Some(at) = inner.mine(self.id, self.run) else {
            return;
        };
        let item = &inner.items[at];
        let delivery = match &item.owner {
            Some(owner) => Delivery::Session(Some(&owner.session)),
            None => Delivery::Checkout,
        };
        let picked = (inner.standing.iter())
            .find(|(r, q)| {
                r == &item.root && delivery.accepts_owner(q.session.as_deref()) && q.id == question
            })
            .ok_or_else(|| "it is no longer up".to_string())
            .and_then(|(_, q)| q.picked(&picks));
        let picked = match picked {
            Ok(picked) => picked,
            Err(why) => {
                tracing::warn!(
                    target: "pi::background", execution = self.id, question, ?picks, %why, "an answer refused"
                );
                if let Some(to) = inner.items[at].listens.to() {
                    let _ = to.send(Told::Refused { question, why });
                }
                return;
            }
        };
        tracing::info!(target: "pi::background", execution = self.id, question, ?picks, "answer");
        if let Some(text) = inner.answered(question, "answered through an execution", picked) {
            inner.items[at].wait(Back::Input {
                text,
                note: String::new(),
            });
        }
        drop(inner);
        self.table.wake();
    }

    fn interrupt(&self) {
        tracing::info!(target: "pi::background", execution = self.id, "interrupt");
        self.table.update(self.id, self.run, |i| i.interrupt = true);
    }

    fn follow(&self) {
        tracing::info!(target: "pi::background", execution = self.id, "follows");
        let mut inner = self.table.lock();
        let Some(at) = inner.mine(self.id, self.run) else {
            return;
        };
        let item = &mut inner.items[at];
        // One that never listens has nowhere to be told.
        let (Listens::Inputs(to) | Listens::Turns(to) | Listens::Prompts(to)) =
            std::mem::replace(&mut item.listens, Listens::Never)
        else {
            return;
        };
        item.listens = Listens::Turns(to.clone());
        let root = item.root.clone();
        let session = item.owner.as_ref().map(|owner| owner.session.clone());
        let delivery = Delivery::from_source(session.as_deref());
        for (_, q) in inner
            .standing
            .iter()
            .filter(|(at, q)| *at == root && delivery.accepts_owner(q.session.as_deref()))
        {
            let _ = to.send(Told::Question {
                id: q.id,
                asked: q.asked(),
                request: q.request.clone(),
            });
        }
        drop(inner);
        self.table.wake();
    }

    fn drive(&self, on: bool) {
        tracing::info!(target: "pi::background", execution = self.id, on, "drives");
        self.table.update(self.id, self.run, |i| i.driving = on);
    }
}
