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
    /// Per-session file checkpoint store for the front session.
    pub fn checkpoints(&self) -> session::checkpoints::Checkpoints {
        let session = self.session();
        session::checkpoints::Checkpoints::new(
            &self.store.session_dir(session.root(), session.id()),
            session.root().to_path_buf(),
        )
    }

    /// Cumulative checkpoint badges keyed by anchor id for `/rewind` choices.
    pub fn rewind_badges(
        &self,
        anchors: &[u64],
    ) -> anyhow::Result<std::collections::BTreeMap<u64, session::checkpoints::TurnBadge>> {
        self.checkpoints().badges_for(anchors)
    }

    /// Whether the most recent rewind saved a redo snapshot.
    pub fn has_redo(&self) -> bool {
        self.checkpoints().load_redo().ok().flatten().is_some()
    }

    /// Dry-run preview of what rewinding to `entry` would touch on disk.
    pub fn rewind_preview(
        &self,
        entry: agent::session::EntryId,
    ) -> anyhow::Result<Option<RewindPreview>> {
        let Some(session) = self.sessions.ahead().state.transcript.home() else {
            return Ok(None);
        };
        if !session.entries().iter().any(|e| e.id() == entry) {
            return Ok(None);
        }
        let unsent = session.unsent_text(entry).is_some();
        let cut = cut_for(entry, unsent);
        let root = self.session().root();
        let fenced = self.session().ctx().workspace.fenced();
        let plan = self.checkpoints().plan(cut, root, fenced)?;
        Ok(Some(RewindPreview {
            entry,
            unsent,
            plan,
        }))
    }

    /// Rewind the conversation to an entry, optionally restoring checkpointed
    /// files, and save a redo snapshot of what was undone.
    pub fn rewind_to(
        &mut self,
        entry: agent::session::EntryId,
        mode: RewindMode,
    ) -> (Rewound, Vec<String>, anyhow::Result<()>) {
        let Some(session) = self.sessions.ahead_mut().state.transcript.home_mut() else {
            return (Rewound::Nothing, Vec::new(), Ok(()));
        };
        let Some(pos) = session.entries().iter().position(|e| e.id() == entry) else {
            return (Rewound::Nothing, Vec::new(), Ok(()));
        };
        let unsent = session.unsent_text(entry);
        let cut_at = pos + usize::from(unsent.is_none());
        let cut = cut_for(entry, unsent.is_some());
        let removed_entries = session.entries()[cut_at..].to_vec();
        let prev_next_id = session.next_id();
        let prev_interrupted = session.stopped().cloned();
        let sources: Vec<_> = session.entries()[pos..]
            .iter()
            .filter_map(|e| e.prompt())
            .flat_map(|p| &p.context)
            .cloned()
            .collect();

        let cp = self.checkpoints();
        let root = self.session().root().to_path_buf();
        let fenced = self.session().ctx().workspace.fenced();
        let mut notes = Vec::new();
        let mut redo_files = Vec::new();
        let mut removed_records = Vec::new();
        let mut files_rewound = false;
        let mut cp_err: Option<anyhow::Error> = None;

        if let Some(policy) = mode.policy() {
            files_rewound = true;
            match cp.plan(cut, &root, fenced) {
                Ok(plan) => match cp.apply(&plan, policy, &root, fenced) {
                    Ok(report) => {
                        refresh_viewed(self.session().ctx(), &report.touched);
                        notes.extend(describe_apply(&report, &plan));
                        redo_files = report.redo_files;
                        match cp.take_cut(cut, &report.kept_paths) {
                            Ok(removed) => removed_records = removed,
                            Err(e) => cp_err = Some(e.context("checkpoint log update failed")),
                        }
                    }
                    Err(e) => cp_err = Some(e.context("checkpoint restore failed")),
                },
                Err(e) => cp_err = Some(e.context("checkpoint plan failed")),
            }
        }

        let withdrawn_entries = self.team.withdraw(sources.iter());
        let withdrawn = !withdrawn_entries.is_empty();
        let mut withdrawn_team = Vec::new();
        for entry in &withdrawn_entries {
            match serde_json::to_value(entry.as_ref()) {
                Ok(value) => withdrawn_team.push(value),
                Err(e) => {
                    cp_err = Some(match cp_err {
                        Some(prev) => anyhow::anyhow!("{prev:#} / team redo serialize: {e}"),
                        None => anyhow::anyhow!("team redo serialize: {e}"),
                    });
                }
            }
        }
        let Some(session) = self.sessions.ahead_mut().state.transcript.home_mut() else {
            return (Rewound::Nothing, notes, cp_err.map_or(Ok(()), Err));
        };
        let removed = match unsent {
            Some(_) => session.rollback_before(entry),
            None => session.rollback_to(entry),
        };
        if removed == 0 {
            return (Rewound::Nothing, notes, cp_err.map_or(Ok(()), Err));
        }
        let post_entries_len = session.entries().len();
        let post_next_id = session.next_id();

        let mut saved = self.save();
        if withdrawn
            && self.naming
            && let Err(why) = self.save_team()
        {
            saved = merge_err(saved, anyhow::anyhow!("{why}"));
        }
        let redo_saved = cp.save_redo(&session::checkpoints::RedoState {
            files: redo_files,
            removed_records,
            files_rewound,
            removed_entries,
            withdrawn_team,
            prev_next_id,
            prev_interrupted,
            post_entries_len,
            post_next_id,
        });
        match redo_saved {
            Ok(()) => {
                if let Err(e) = cp.prune_unreferenced() {
                    saved = merge_err(saved, e.context("checkpoint blob prune failed"));
                }
            }
            Err(e) => {
                saved = merge_err(saved, e.context("redo snapshot not saved"));
            }
        }
        if let Some(e) = cp_err {
            saved = merge_err(saved, e);
        }

        let outcome = match unsent {
            Some(text) => Rewound::Unsent(text),
            None => Rewound::Kept,
        };
        (outcome, notes, saved)
    }

    /// Undo the most recent rewind using its saved redo snapshot.
    pub fn rewind_redo(
        &mut self,
        policy: session::checkpoints::RestorePolicy,
    ) -> (Rewound, Vec<String>, anyhow::Result<()>) {
        let cp = self.checkpoints();
        let redo = match cp.load_redo() {
            Ok(Some(redo)) => redo,
            Ok(None) => return (Rewound::Nothing, vec!["nothing to redo".into()], Ok(())),
            Err(e) => return (Rewound::Nothing, Vec::new(), Err(e)),
        };
        let Some(session) = self.sessions.ahead().state.transcript.home() else {
            return (Rewound::Nothing, Vec::new(), Ok(()));
        };
        if session.entries().len() != redo.post_entries_len
            || session.next_id() != redo.post_next_id
        {
            return (
                Rewound::Nothing,
                vec!["conversation moved on since rewind — cannot redo".into()],
                Ok(()),
            );
        }

        let root = self.session().root().to_path_buf();
        let fenced = self.session().ctx().workspace.fenced();
        let mut notes = Vec::new();
        let mut cp_err: Option<anyhow::Error> = None;
        let mut remaining_files = Vec::new();

        if redo.files_rewound && !redo.files.is_empty() {
            match cp.restore_redo(&redo, policy, &root, fenced) {
                Ok(report) => {
                    refresh_viewed(self.session().ctx(), &report.touched);
                    let touched = report.restored.len() + report.removed.len();
                    let unfinished = !report.skipped.is_empty() || !report.failed.is_empty();
                    if touched == 0 && unfinished {
                        notes.extend(describe_files(&report));
                        let err = if report.failed.is_empty() {
                            Ok(())
                        } else {
                            Err(anyhow::anyhow!("redo file restore failed"))
                        };
                        return (Rewound::Nothing, notes, err);
                    }
                    notes.extend(describe_files(&report));
                    if !report.failed.is_empty() {
                        cp_err = Some(anyhow::anyhow!("some redo files failed to restore"));
                    }
                    if unfinished {
                        remaining_files = redo
                            .files
                            .iter()
                            .filter(|f| report.kept_paths.contains(&f.path))
                            .cloned()
                            .collect();
                    }
                }
                Err(e) => {
                    return (
                        Rewound::Nothing,
                        Vec::new(),
                        Err(e.context("redo file restore failed")),
                    );
                }
            }
        }

        let transcript_changed = !redo.removed_entries.is_empty()
            || !redo.removed_records.is_empty()
            || !redo.withdrawn_team.is_empty();
        let mut entries = session.entries().to_vec();
        entries.extend(redo.removed_entries);
        let restored_chat =
            Chat::from_parts(entries, redo.prev_next_id, redo.prev_interrupted.clone());
        let new_entries_len = restored_chat.entries().len();
        let new_next_id = restored_chat.next_id();
        if transcript_changed
            && let Some(slot) = self.sessions.ahead_mut().state.transcript.home_mut()
        {
            *slot = restored_chat;
        }
        let mut restored_team = false;
        if !redo.withdrawn_team.is_empty() {
            let mut decoded = Vec::new();
            for value in redo.withdrawn_team {
                match serde_json::from_value::<crate::core::team::TeamEntry>(value) {
                    Ok(entry) => decoded.push(Arc::new(entry)),
                    Err(e) => {
                        cp_err = Some(match cp_err {
                            Some(prev) => anyhow::anyhow!("{prev:#} / team redo restore: {e}"),
                            None => anyhow::anyhow!("team redo restore: {e}"),
                        });
                    }
                }
            }
            restored_team = self.team.restore_withdrawn(decoded);
        }
        if let Err(e) = cp.restore_records(redo.removed_records) {
            cp_err = Some(match cp_err {
                Some(prev) => anyhow::anyhow!("{prev:#} / checkpoint log restore failed: {e:#}"),
                None => e.context("checkpoint log restore failed"),
            });
        }
        let mut saved = if transcript_changed {
            self.save()
        } else {
            Ok(())
        };
        if restored_team
            && self.naming
            && let Err(why) = self.save_team()
        {
            saved = merge_err(saved, anyhow::anyhow!("{why}"));
        }
        if remaining_files.is_empty() {
            if let Err(e) = cp.clear_redo() {
                saved = merge_err(saved, e.context("redo snapshot cleanup failed"));
            }
        } else if let Err(e) = cp.save_redo(&session::checkpoints::RedoState {
            files: remaining_files,
            removed_records: Vec::new(),
            files_rewound: true,
            removed_entries: Vec::new(),
            withdrawn_team: Vec::new(),
            prev_next_id: new_next_id,
            prev_interrupted: redo.prev_interrupted,
            post_entries_len: new_entries_len,
            post_next_id: new_next_id,
        }) {
            saved = merge_err(saved, e.context("redo snapshot update failed"));
        }
        if let Some(e) = cp_err {
            saved = merge_err(saved, e);
        }
        (Rewound::Redone, notes, saved)
    }
    // Replace the conversation and spill namespace together.
}

/// How `/rewind` treats checkpointed files on disk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RewindMode {
    TranscriptOnly,
    RestoreSafe,
    OverwriteConflicts,
}

impl RewindMode {
    fn policy(self) -> Option<session::checkpoints::RestorePolicy> {
        match self {
            Self::TranscriptOnly => None,
            Self::RestoreSafe => Some(session::checkpoints::RestorePolicy::SafeOnly),
            Self::OverwriteConflicts => {
                Some(session::checkpoints::RestorePolicy::OverwriteConflicts)
            }
        }
    }
}

/// Dry-run preview of a rewind target.
#[derive(Debug, Clone)]
pub struct RewindPreview {
    pub entry: agent::session::EntryId,
    pub unsent: bool,
    pub plan: session::checkpoints::RestorePlan,
}

fn merge_err(current: anyhow::Result<()>, next: anyhow::Error) -> anyhow::Result<()> {
    Err(match current {
        Ok(()) => next,
        Err(e) => anyhow::anyhow!("{e:#} / {next:#}"),
    })
}

fn refresh_viewed(ctx: &tool::Ctx, touched: &[std::path::PathBuf]) {
    for path in touched {
        let content = std::fs::metadata(path)
            .ok()
            .filter(|m| m.is_file() && m.len() <= tool::limit::MAX_BYTES)
            .and_then(|_| std::fs::read_to_string(path).ok());
        match content {
            Some(text) => {
                ctx.note_view(path, &text);
            }
            None => ctx.forget_view(path),
        }
    }
}

fn count_label(count: usize, one: &str, many: &str) -> String {
    format!("{count} {}", if count == 1 { one } else { many })
}

fn format_skipped(skipped: &[(String, String)]) -> String {
    let items: Vec<String> = skipped
        .iter()
        .take(4)
        .map(|(path, why)| format!("{path} ({why})"))
        .collect();
    let more = if skipped.len() > 4 {
        format!(" (+{} more)", skipped.len() - 4)
    } else {
        String::new()
    };
    format!("skipped: {}{more}", items.join(", "))
}

fn cut_for(entry: agent::session::EntryId, unsent: bool) -> session::checkpoints::Cut {
    if unsent {
        session::checkpoints::Cut::Before(entry.0)
    } else {
        session::checkpoints::Cut::After(entry.0)
    }
}

fn describe_files(report: &session::checkpoints::ApplyReport) -> Vec<String> {
    let mut notes = Vec::new();
    let mut done = Vec::new();
    if !report.restored.is_empty() {
        done.push(format!(
            "restored {}",
            count_label(report.restored.len(), "file", "files")
        ));
    }
    if !report.removed.is_empty() {
        done.push(format!(
            "removed {}",
            count_label(report.removed.len(), "file", "files")
        ));
    }
    if !done.is_empty() {
        notes.push(done.join(", "));
    }
    if !report.skipped.is_empty() {
        notes.push(format_skipped(&report.skipped));
    }
    if !report.failed.is_empty() {
        let items: Vec<String> = report
            .failed
            .iter()
            .take(4)
            .map(|(path, why)| format!("{path} ({why})"))
            .collect();
        notes.push(format!("failed: {}", items.join(", ")));
    }
    notes
}

fn describe_apply(
    report: &session::checkpoints::ApplyReport,
    plan: &session::checkpoints::RestorePlan,
) -> Vec<String> {
    let mut notes = describe_files(report);
    if !plan.untracked.is_empty() {
        notes.push(format!(
            "{} also ran in those turns — check disk changes",
            plan.untracked.join(", ")
        ));
    }
    if !plan.skipped.is_empty() {
        notes.push(format!(
            "{} had no snapshot",
            count_label(plan.skipped.len(), "file", "files")
        ));
    }
    if plan.evicted {
        notes.push("older checkpoint snapshots were evicted".into());
    }
    notes
}
