use super::*;

pub(super) struct Written {
    save: Save,
    spent: Totals,
    session: Chat,
    messages: crate::execution::messages::Snapshot,
}

/// Captured destination for an execution's writes; never follows another session.
#[derive(Clone)]
pub(crate) struct Save {
    _claim: Option<Arc<session::Claim>>,
    store: Store,
    root: std::path::PathBuf,
    id: String,
    model: String,
    title: Arc<Mutex<Option<String>>>,
    role: Arc<Mutex<Role>>,
    team: Option<String>,
    created: u64,
    unsaved: Arc<Mutex<Option<String>>>,
}

impl Save {
    pub(crate) fn of(session: &Session, store: &Store) -> Self {
        Self {
            _claim: session.state._claim.clone(),
            store: store.clone(),
            root: session.root().to_path_buf(),
            id: session.state.id.clone(),
            model: session.model().into(),
            title: session.state.title.clone(),
            role: session.state.role.clone(),
            team: session.state.team.clone(),
            created: session.state.created,
            unsaved: session.state.unsaved.clone(),
        }
    }

    pub(crate) fn write(
        &self,
        session: &Chat,
        messages: &crate::execution::messages::Snapshot,
        spent: Totals,
    ) -> anyhow::Result<()> {
        let title = self
            .title
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let saved_role = self
            .role
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .preset();
        let header = session::Header {
            id: &self.id,
            model: &self.model,
            title: title.as_deref(),
            role: saved_role.as_deref(),
            created: self.created,
            spent,
        };
        let saved = self
            .store
            .save_with_team(
                &self.root,
                header,
                session,
                self.team.as_deref(),
                |tx, at| messages.write_in(tx, at),
            )
            .and_then(|at| messages.committed(&at));
        self.record(saved)
    }

    pub(crate) fn write_messages(
        &self,
        messages: &crate::execution::messages::Snapshot,
    ) -> anyhow::Result<()> {
        let at = self.store.path_of(&self.root, &self.id);
        let saved = match at.recorded() {
            Ok(true) => messages.save(&at),
            Ok(false) => return self.write(&Chat::new(), messages, Totals::default()),
            Err(error) => Err(error),
        };
        self.record(saved)
    }

    fn record(&self, saved: anyhow::Result<()>) -> anyhow::Result<()> {
        *self
            .unsaved
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            saved.as_ref().err().map(|e| format!("{e:#}"));
        if let Err(e) = &saved {
            tracing::warn!(target: "pi::session", id = %self.id, error = %format!("{e:#}"), "transcript not saved");
        }
        saved
    }
}

impl Written {
    pub(super) fn of(session: &Session, store: &Store) -> Option<Self> {
        let chat = session.state.transcript.home()?;
        Some(Self {
            save: Save::of(session, store),
            session: chat.clone(),
            spent: session.spent(),
            messages: session.state.messages.snapshot(),
        })
    }

    fn run(&self) -> anyhow::Result<()> {
        self.save.write(&self.session, &self.messages, self.spent)
    }
}

// What is running on the session, and the channel its events arrive on.

impl Core {
    /// Initialize interaction history before publishing a session's input endpoint.
    pub fn restore_messages(&mut self) -> anyhow::Result<()> {
        for session in self.sessions.all_mut() {
            anyhow::ensure!(
                !session.is_running()
                    && session.queue().is_empty()
                    && session.state.ingress.is_none(),
                "cannot restore message history after serving starts"
            );
            let path = self.store.path_of(session.root(), session.id());
            session.state.messages = crate::execution::messages::Messages::load(
                message::SessionId::new(session.id().to_owned())?,
                &path,
            )?;
        }
        Ok(())
    }

    /// Take a session out by its token, and its session record with it: a run
    /// that saved after its checkout went must not outlive it on disk.
    ///
    /// The token is what names a session here, not its place in the list: a place
    /// moves as its neighbours go, and a surface holding one would take out
    /// somebody else's session. `None` for the session in front, and for one gone.
    pub fn remove_session(&mut self, token: u64) -> Option<Session> {
        let session = self.take_session(token)?;
        let _ = self.store.remove(session.root(), session.id());
        Some(session)
    }

    pub(in crate::core) fn take_session(&mut self, token: u64) -> Option<Session> {
        let session = self.sessions.take(token)?;
        crate::core::dial::forget_session(session.id());
        session.close_inputs();
        if let Some(services) = &self.services {
            services.unbind(session.id());
        }
        Some(session)
    }
    /// Save the transcript, on disk before this returns: what a move, a rewind
    /// or a name depends on being written.
    pub fn save(&mut self) -> anyhow::Result<()> {
        self.save_session(self.sessions.front())
    }
    /// The same for a session that is not in front: a run that ended out of sight
    /// still has to reach disk, and it is not the screen's turn that decides.
    pub fn save_session(&mut self, at: usize) -> anyhow::Result<()> {
        let Some(written) = self.written_at(at) else {
            return Ok(());
        };
        // Written there, waited for here: one writer for every transcript, so a
        // save that follows a rename lands after the one the turn started.
        crate::core::saves::now(move || written.run())
    }

    /// File the proposed role and its note before changing the live preset or roster.
    pub(in crate::core) fn save_role_change(
        &mut self,
        role: Option<String>,
        note: &str,
    ) -> Result<(), String> {
        let team = role.as_ref().map(|_| self.team_id());
        if let Some(mut written) = Written::of(self.session(), &self.store) {
            written.save.role = Arc::new(Mutex::new(Role {
                name: role.clone(),
                default: false,
            }));
            written.save.team = team.clone();
            written.save.unsaved = Arc::default();
            written.session.push_note(note.to_owned());
            let chat = crate::core::saves::now(move || written.run().map(|()| written.session))
                .map_err(|e| crate::core::not_saved(&e))?;
            let state = &mut self.session_mut().state;
            state.transcript = Transcript::Home(chat);
            state.filed = false;
        } else {
            // The active run files held notes when it returns the transcript.
            self.session_mut().push_note(note);
        }
        self.session_mut().set_team(team);
        self.grant_role(role);
        Ok(())
    }

    /// Keep membership in memory and on disk in sync if the write fails.
    pub(in crate::core) fn save_membership(
        &mut self,
        at: usize,
        team: Option<String>,
    ) -> Result<(), String> {
        let previous = std::mem::replace(&mut self.sessions.at_mut(at).state.team, team);
        self.save_session(at).map_err(|e| {
            self.sessions.at_mut(at).set_team(previous);
            crate::core::not_saved(&e)
        })
    }

    /// The save a turn ends with: the same write, handed to the saver thread.
    ///
    /// A turn is worth keeping even when it was interrupted, so this runs after
    /// every one — and serializing and syncing megabytes on the frame loop is a
    /// hitch the reader sees. Nothing waits for it here; a failure reaches the
    /// bar and `/status` through `Session::unsaved`.
    pub fn save_session_behind(&mut self, at: usize) {
        let Some(written) = self.written_at(at) else {
            return;
        };
        crate::core::saves::behind(move || {
            let _ = written.run();
        });
    }

    fn written_at(&mut self, at: usize) -> Option<Written> {
        let session = self.sessions.all_mut().get_mut(at)?;
        let written = Written::of(session, &self.store)?;
        session.state.filed = false;
        Some(written)
    }
    /// Save every session holding rows filed since its last save; one nothing
    /// was filed in stays as it is on disk, or off it.
    ///
    /// Waited for, unlike a turn's own save: this runs where the run is ending
    /// or the session is leaving, and nothing after it can retry.
    pub fn save_filed(&mut self) {
        for at in 0..self.sessions.len() {
            if self.sessions[at].state.filed {
                let _ = self.save_session(at);
            }
        }
    }
    /// Rewind the conversation to an entry and write the shorter transcript
    /// back.
    ///
    /// The entry decides which of the two it is; a stale pick falls
    /// through to removing nothing. A failed write still rewound: the
    /// outcome comes back beside the error, so an unsent prompt is not lost.
    pub fn rewind_to(&mut self, entry: agent::session::EntryId) -> (Rewound, anyhow::Result<()>) {
        // A rewind is refused while a run has the transcript, so this is the
        // idle path; without it there is nothing to go back through.
        let Some(session) = self.sessions.ahead_mut().state.transcript.home_mut() else {
            return (Rewound::Nothing, Ok(()));
        };
        let unsent = session.unsent_text(entry);
        let sources = session
            .entries()
            .iter()
            .skip_while(|e| e.id() != entry)
            .filter_map(|e| e.prompt())
            .flat_map(|p| &p.context);
        let withdrawn = self.team.withdraw(sources);
        let removed = match unsent {
            Some(_) => session.rollback_before(entry),
            None => session.rollback_to(entry),
        };
        if removed == 0 {
            return (Rewound::Nothing, Ok(()));
        }
        let mut saved = self.save();
        if withdrawn
            && self.naming
            && let Err(why) = self.save_team()
        {
            saved = Err(match saved {
                Ok(()) => anyhow::anyhow!("{why}"),
                Err(e) => anyhow::anyhow!("{e:#} / {why}"),
            });
        }
        let outcome = match unsent {
            Some(text) => Rewound::Unsent(text),
            None => Rewound::Kept,
        };
        (outcome, saved)
    }
    // Replace the conversation and spill namespace together.
}
