use super::*;

// The questions of one model input, their answers in the order asked: the
// request's one response is written when the last answer lands.
pub(super) struct Group {
    picks: Vec<Option<String>>,
}

impl Group {
    fn of(questions: usize) -> Self {
        Self {
            picks: vec![None; questions],
        }
    }

    // One line per answer, in the order asked; none until every question has
    // an answer.
    fn answered(&self) -> Option<String> {
        (self.picks.iter().all(Option::is_some)).then(|| {
            (self.picks.iter().flatten())
                .cloned()
                .collect::<Vec<_>>()
                .join("\n")
        })
    }
}

impl Inner {
    // Questions whose asker stopped waiting: void, shown or not.
    pub(super) fn sweep(&mut self) {
        let gone: Vec<u64> = (self.answers.iter())
            .filter(|(_, to)| to.is_closed())
            .map(|(id, _)| *id)
            .collect();
        for id in gone {
            self.answers.remove(&id);
            let request = self
                .standing
                .iter()
                .find(|(_, q)| q.id == id)
                .and_then(|(_, q)| q.request.clone());
            if let Some(request) = request {
                if let Err(error) = self.answer_text(&request, None) {
                    tracing::warn!(target: "pi::background", question = id, %error, "user input could not be stopped");
                    self.close(id, "its asker stopped waiting");
                }
            } else {
                self.close(id, "its asker stopped waiting");
            }
        }
    }

    // Put `question` up at `root`. Asking again is a change of mind: only an
    // asker's latest stands, where its last one stood. One an asker waits
    // on is never replaced: it would wait for good.
    fn put(&mut self, root: PathBuf, question: Question) {
        let told = Told::Question {
            id: question.id,
            asked: question.asked(),
            request: question.request.clone(),
        };
        let session = question.session.clone();
        let stale = (self.standing.iter()).position(|(at, q)| {
            *at == root
                && q.session == question.session
                && q.from == question.from
                && !q.back
                && !question.back
        });
        match stale {
            Some(at) => {
                let old = std::mem::replace(&mut self.standing[at].1, question).id;
                tracing::info!(target: "pi::background", question = old, why = "asked again", "closed");
                self.tell_followers(&root, session.as_deref(), Told::Closed(old));
            }
            None => self.standing.push((root.clone(), question)),
        }
        self.tell_followers(&root, session.as_deref(), told);
    }

    // Take question `id` down, if it is still up, and say so to every execution
    // that follows its checkout.
    pub(super) fn close(&mut self, id: u64, why: &str) -> Option<Question> {
        let at = self.standing.iter().position(|(_, q)| q.id == id)?;
        let (root, question) = self.standing.remove(at);
        tracing::info!(target: "pi::background", question = id, why, "closed");
        self.tell_followers(&root, question.session.as_deref(), Told::Closed(id));
        Some(question)
    }

    // Take question `id` down as answered: the pick goes to an asker that
    // waits on it. What comes back is the pick still to go out as typed.
    pub(super) fn answered(
        &mut self,
        id: u64,
        why: &str,
        picked: Option<String>,
    ) -> Option<String> {
        if picked.as_ref().is_some_and(|text| text.trim().is_empty()) {
            return None;
        }
        let asked = (self.standing.iter())
            .find(|(_, q)| q.id == id)
            .map(|(_, q)| (q.request.clone(), q.part));
        if let Some((Some(request), part)) = asked {
            self.answered_question(&request, part, id, why, picked);
            return None;
        }
        let waiting = self.answers.remove(&id);
        let question = self.close(id, why)?;
        match waiting {
            Some(to) => {
                let _ = to.send(picked);
                None
            }
            None => picked.filter(|_| !question.back),
        }
    }

    // One question of a model input: its pick is kept until the last, whose
    // answer completes the request's one response.
    fn answered_question(
        &mut self,
        request: &message::MessageId,
        part: Part,
        id: u64,
        why: &str,
        picked: Option<String>,
    ) {
        let waiting = self.answers.remove(&id);
        self.close(id, why);
        let Some(pick) = picked else {
            // Declining one question ends the whole input.
            self.asking.remove(request);
            if let Some(to) = waiting {
                let _ = to.send(None);
            }
            if let Err(error) = self.answer_text(request, None) {
                tracing::warn!(target: "pi::background", question = id, %error, "answer rejected");
            }
            return;
        };
        let complete = self.asking.get_mut(request).and_then(|group| {
            group.picks[part.at] = Some(pick.clone());
            group.answered()
        });
        if let Some(text) = complete {
            self.asking.remove(request);
            if let Err(error) = self.answer_text(request, Some(text)) {
                tracing::warn!(target: "pi::background", question = id, %error, "answer rejected");
            }
        }
        if let Some(to) = waiting {
            let _ = to.send(Some(pick));
        }
    }

    // Take the question down unanswered: whoever waits on it is told so.
    pub(super) fn void(&mut self, id: u64, why: &str) {
        if let Some(to) = self.answers.remove(&id) {
            let _ = to.send(None);
        }
        self.close(id, why);
    }

    pub(super) fn withdraw(&mut self, id: u64, why: &str) {
        let asked: Vec<u64> = (self.standing.iter())
            .filter(|(_, q)| matches!(q.from, Asker::Background { id: of, .. } if of == id))
            .map(|(_, q)| q.id)
            .collect();
        for question in asked {
            self.void(question, why);
        }
    }
}

impl Table {
    /// The questions up at `root`, oldest first.
    pub fn questions(&self, root: &Path) -> Vec<Question> {
        self.questions_selected(root, Delivery::Checkout)
    }

    pub fn questions_for(&self, root: &Path, session: Option<&str>) -> Vec<Question> {
        self.questions_selected(root, Delivery::Session(session))
    }

    pub fn has_questions_for(&self, root: &Path, session: Option<&str>) -> bool {
        let mut inner = self.lock();
        inner.sweep();
        inner.standing.iter().any(|(at, q)| {
            at == root && Delivery::Session(session).accepts_owner(q.session.as_deref())
        })
    }

    fn questions_selected(&self, root: &Path, delivery: Delivery<'_>) -> Vec<Question> {
        let mut inner = self.lock();
        inner.sweep();
        (inner.standing.iter())
            .filter(|(at, q)| at == root && delivery.accepts_owner(q.session.as_deref()))
            .map(|(_, q)| q.clone())
            .collect()
    }

    /// The user answered question `id`: it comes down, and the pick goes
    /// to an asker that waits on it — `None` when they closed it. One that
    /// does not wait hears nothing: the pick was sent on as typed.
    pub fn answer(&self, id: u64, picked: Option<String>) {
        let mut inner = self.lock();
        inner.answered(id, "the user answered", picked);
        drop(inner);
        self.wake();
    }
}

impl Ask for Commands {
    fn response(
        &self,
        request: &message::RequestId,
    ) -> Result<Option<Arc<message::Message>>, String> {
        self.table.user_response(request.message())
    }

    fn ask(&self, scope: Scope, asker: &str, asked: Asked) -> Result<Option<Answer>, String> {
        self.put_question(scope, None, asker, asked)
    }

    fn user_input(
        &self,
        scope: Scope,
        request: &message::RequestId,
        asker: &str,
        asked: Asked,
    ) -> Result<Option<Answer>, String> {
        self.put_question(scope, Some(request), asker, asked)
    }
}

impl Commands {
    pub(super) fn put_question(
        &self,
        scope: Scope,
        request: Option<&message::RequestId>,
        asker: &str,
        asked: Asked,
    ) -> Result<Option<Answer>, String> {
        let Scope { mut root, owner } = scope;
        let from = Asker::Tool {
            name: asker.to_string(),
        };
        let mut question = Question::of(from, &asked)?;
        question.session = owner.as_ref().map(|owner| owner.session.clone());
        let mut inner = self.table.lock();
        inner.sweep();
        if let Some(request) = request {
            let owner = owner
                .as_ref()
                .ok_or("model input has no conversation scope")?;
            let id = request.message();
            if owner.request.as_ref() != Some(id) {
                return Err("model input does not match its invocation".into());
            }
            let (questions, answered) = {
                let input = inner
                    .model_input(&owner.session, id)
                    .ok_or("model input has no response port")?;
                let original = input.port.request();
                let message::Kind::Request(message::Request::FromModel(
                    message::ModelRequest::Ask { questions },
                )) = original.kind()
                else {
                    unreachable!("registered user input")
                };
                root = input.root.clone();
                let answered = input.port.response().map_err(|e| e.to_string())?;
                (questions.clone(), answered)
            };
            if let Some(response) = answered {
                let (to, answer) = oneshot::channel();
                let _ = to.send(answers::text(&response));
                return Ok(Some(answer));
            }
            if !asked.back {
                return Err("user input display does not match its request".into());
            }
            if inner
                .standing
                .iter()
                .any(|(_, q)| q.request.as_ref() == Some(id))
            {
                return Err("user input is already waiting".into());
            }
            let at = {
                let group = inner
                    .asking
                    .entry(id.clone())
                    .or_insert_with(|| Group::of(questions.len()));
                (questions.iter().enumerate())
                    .find(|(at, q)| {
                        group.picks[*at].is_none()
                            && q.text == asked.question
                            && q.options == asked.options
                    })
                    .map(|(at, _)| at)
                    .ok_or("user input display does not match its request")?
            };
            question.request = Some(id.clone());
            question.part = Part {
                at,
                of: questions.len(),
            };
        }
        let question = inner.number(question);
        match &question.request {
            Some(request) => {
                tracing::info!(target: "pi::background", tool = asker, question = question.id, request = request.as_str(), "user input displayed")
            }
            None => tracing::info!(
                target: "pi::background", tool = asker, question = question.id, owner = ?owner, back = asked.back,
                text_bytes = question.text.len(), options = question.options.len(), "ask"
            ),
        }
        let answer = asked.back.then(|| {
            let (to, answer) = oneshot::channel();
            inner.answers.insert(question.id, to);
            answer
        });
        inner.put(root, question);
        drop(inner);
        self.table.wake();
        Ok(answer)
    }
}

impl Handle {
    // Put `asked` up on this execution's checkout. A waiter makes it a
    // question whose answer comes back instead of going out as typed.
    pub(super) fn put_question(
        &self,
        asked: Asked,
        waiter: Option<oneshot::Sender<Option<String>>>,
    ) -> Result<(), String> {
        let mut inner = self.table.lock();
        let Some(at) = inner.mine(self.id, self.run) else {
            return Err("this execution is no longer running".into());
        };
        let item = &inner.items[at];
        let from = Asker::Background {
            id: item.id,
            name: item.name(),
        };
        let session = item.owner.as_ref().map(|owner| owner.session.clone());
        let root = item.root.clone();
        let mut question = Question::of(from, &asked)?;
        question.session = session;
        let question = inner.number(question);
        tracing::info!(
            target: "pi::background", execution = self.id, question = question.id,
            text_bytes = question.text.len(), options = question.options.len(), waits = waiter.is_some(),
            "question"
        );
        if let Some(waiter) = waiter {
            inner.answers.insert(question.id, waiter);
        }
        inner.put(root, question);
        drop(inner);
        self.table.wake();
        Ok(())
    }

    // A message this execution speaks into its own session.
    pub(super) fn wire(
        &self,
        kind: message::WireKind,
        body: Vec<message::Block>,
    ) -> Result<message::WireMessage, String> {
        let owner = self
            .owner()
            .ok_or("this execution captured no session to speak into")?;
        Ok(message::WireMessage {
            id: crate::execution::messages::new_id(),
            session: message::SessionId::new(owner.session).map_err(|e| e.to_string())?,
            by: None,
            at: agent::session::now(),
            kind,
            body,
        })
    }
}
