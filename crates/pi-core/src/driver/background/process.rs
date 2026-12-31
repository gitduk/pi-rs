use super::*;

/// A command a pi leaves behind that the next pi lists again, under the same
/// id where it is free, stopped, to be started over there.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Carried {
    pub id: u64,
    pub root: PathBuf,
    pub owner: Option<Owner>,
    pub invocation: Invocation,
    /// Stopped by the user or by pi leaving, not ended by itself.
    pub stopped: bool,
    pub started_at: SystemTime,
    pub again: Again,
}

/// Write `executions` to `path` for the next pi to take over; with none, what an
/// earlier pi left there goes, so it is not listed again later.
pub fn hand_over(path: &Path, executions: &[Carried]) -> anyhow::Result<()> {
    if executions.is_empty() {
        return match std::fs::remove_file(path) {
            Ok(()) => {
                tool::state::sync_parent(path)?;
                Ok(())
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e.into()),
        };
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    // Command lines can carry secrets, as transcripts can.
    tool::state::write_private(path, &serde_json::to_vec(executions)?)?;
    tracing::info!(target: "pi::background", executions = executions.len(), path = %path.display(), "handed over");
    Ok(())
}

/// The executions [`hand_over`] wrote to `path`, taken: the file goes once read
/// and parsed. A corrupt file is moved aside to `.json.corrupt` so startup does
/// not fail on it repeatedly while keeping it for inspection.
pub fn take_over(path: &Path) -> anyhow::Result<Vec<Carried>> {
    let read = match std::fs::read(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        read => read?,
    };
    let carried = match serde_json::from_slice(&read) {
        Ok(carried) => carried,
        Err(err) => {
            let corrupt = path.with_extension("json.corrupt");
            let _ = std::fs::rename(path, &corrupt);
            let _ = tool::state::sync_parent(path);
            anyhow::bail!(
                "corrupt handover file moved to {}: {err}",
                corrupt.display()
            );
        }
    };
    match std::fs::remove_file(path) {
        Ok(()) => tool::state::sync_parent(path)?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    Ok(carried)
}

impl Table {
    /// Stop `id` of `root`'s, waiting results and all: what it was. One
    /// that can be started over is kept among the latest ended; any other is
    /// forgotten.
    pub fn stop(&self, root: &Path, id: u64) -> Result<String, String> {
        let mut inner = self.lock();
        let at = inner
            .items
            .iter()
            .position(|i| i.id == id && i.root == root)
            .ok_or_else(|| format!("no command #{id} here"))?;
        let what = inner.stop(at, "requested")?;
        drop(inner);
        self.wake();
        Ok(what)
    }

    /// Stop only executions still running on `root`, returning their labels. The
    /// caller supplies the cause so it can be kept with the state change.
    pub fn stop_running(&self, root: &Path, why: &str) -> Vec<String> {
        let mut inner = self.lock();
        let mut stopped = Vec::new();
        for at in (0..inner.items.len()).rev() {
            let item = &inner.items[at];
            if item.root == root && item.running() {
                let id = item.id;
                let what = inner.stop(at, why).expect("the execution is running");
                stopped.push(format!("#{id} ({what})"));
            }
        }
        stopped.reverse();
        drop(inner);
        if !stopped.is_empty() {
            self.wake();
        }
        stopped
    }

    /// Start `id` of `root`'s over under the same id, stopping it first if
    /// it still runs: what it is. What the last run left unsaid is dropped.
    pub fn restart(self: &Arc<Self>, root: &Path, id: u64) -> Result<String, String> {
        let mut inner = self.lock();
        let item = (inner.items.iter_mut())
            .find(|i| i.id == id && i.root == root)
            .ok_or_else(|| format!("no command #{id} here"))?;
        let Some(Restart { how: rerun, .. }) = item.rerun.clone() else {
            return Err(format!(
                "#{id} ({}) cannot be started over",
                item.invocation.title()
            ));
        };
        if let Phase::Running { stop } = &item.phase {
            stop.cancel();
        }
        let stop = CancellationToken::new();
        let gone = std::mem::replace(&mut item.gone, CancellationToken::new());
        item.phase = Phase::Running { stop: stop.clone() };
        item.run += 1;
        item.clear_run();
        item.output = None;
        item.ended_last = None;
        item.listens = Listens::Never;
        item.started = Instant::now();
        item.started_at = SystemTime::now();
        let handle: Arc<dyn RunHandle> = Arc::new(Handle {
            id,
            run: item.run,
            gone: item.gone.clone(),
            table: self.clone(),
        });
        let what = item.invocation.title().into_owned();
        inner.withdraw(id, "its execution started over");
        drop(inner);
        tracing::info!(target: "pi::background", execution = id, "restarting");
        self.wake();
        tokio::spawn(async move {
            // What the last run held, a port say, is let go before the next.
            if tokio::time::timeout(LET_GO, gone.cancelled())
                .await
                .is_err()
            {
                let secs = LET_GO.as_secs();
                let why = format!("could not start again: the last run held on past {secs}s");
                handle.channel().result(why);
                handle.end();
                return;
            }
            // Stopped or restarted again meanwhile: this run never starts.
            if stop.is_cancelled() {
                return;
            }
            if let Err(e) = rerun(handle.clone(), stop) {
                handle
                    .channel()
                    .result(format!("could not start again: {e}"));
                handle.end();
            }
        });
        Ok(what)
    }

    /// Start each of `ids` of `root`'s over: a line for each not restarted,
    /// and those restarted, as `#id (what)`.
    pub fn restart_each(self: &Arc<Self>, root: &Path, ids: &[u64]) -> (Vec<String>, Vec<String>) {
        each(ids, |id| self.restart(root, id))
    }

    /// Every execution of `root`'s that says as data how it runs again, for the
    /// next pi; one still running counts as stopped, since leaving stops it.
    pub fn carried(&self, root: &Path) -> Vec<Carried> {
        (self.lock().items.iter())
            .filter(|i| i.root == root)
            .filter_map(|i| {
                let Some(restart) = &i.rerun else {
                    return None;
                };
                let stopped = match i.phase {
                    Phase::Running { .. } => true,
                    Phase::Over { stopped } => stopped,
                };
                Some(Carried {
                    id: i.id,
                    root: i.root.clone(),
                    owner: i.owner.clone(),
                    invocation: i.invocation.as_ref().clone(),
                    stopped,
                    started_at: i.started_at,
                    again: restart.again.clone(),
                })
            })
            .collect()
    }

    /// List `execution`, carried from the pi before this one, as it was there,
    /// started over through `rerun`. Ids given out later come after it.
    pub fn revive(&self, mut execution: Carried, rerun: Rerun) {
        let mut inner = self.lock();
        // Sessions reopened from different pis can bring the same id.
        if inner.items.iter().any(|i| i.id == execution.id) {
            inner.next_id += 1;
            execution.id = inner.next_id;
        }
        inner.next_id = inner.next_id.max(execution.id);
        let ago = execution.started_at.elapsed().unwrap_or_default();
        tracing::info!(
            target: "pi::background", execution = execution.id, invocation = ?execution.invocation,
            root = %execution.root.display(), owner = ?execution.owner, command_bytes = execution.again.command.len(), cwd = %execution.again.cwd.display(), "carried over"
        );
        let phase = Phase::Over {
            stopped: execution.stopped,
        };
        let item = Item {
            owner: execution.owner,
            started: Instant::now().checked_sub(ago).unwrap_or_else(Instant::now),
            started_at: execution.started_at,
            rerun: Some(Restart {
                how: rerun,
                again: execution.again,
            }),
            ..Item::blank(execution.id, execution.root, execution.invocation, phase)
        };
        // No last run here to let go of.
        item.gone.cancel();
        let root = item.root.clone();
        inner.items.push(item);
        inner.forget_ended(&root);
        drop(inner);
        self.wake();
    }

    /// Whether an execution for `root` is running or has something to deliver:
    /// one only kept to be started over holds nothing up.
    pub fn busy(&self, root: &Path) -> bool {
        (self.lock().items.iter())
            .filter(|i| i.root == root)
            .any(|i| i.state().busy())
    }

    /// Stop each of `ids` of `root`'s, or every one still running there when
    /// none are named: a line for each not stopped, and those stopped, as
    /// `#id (what)`.
    pub fn stop_each(&self, root: &Path, ids: &[u64]) -> (Vec<String>, Vec<String>) {
        let ids = if ids.is_empty() {
            (self.background(root).iter())
                .filter(|j| j.state.stoppable())
                .map(|j| j.id)
                .collect()
        } else {
            ids.to_vec()
        };
        if ids.is_empty() {
            return (
                vec!["nothing running in the background to stop".into()],
                Vec::new(),
            );
        }
        each(&ids, |id| self.stop(root, id))
    }

    /// Every execution of `from` belonging to `session` comes back to `to` from
    /// now on: the conversation it reports to moved there.
    pub fn rehome(&self, from: &Path, to: &Path, session: &str) {
        let mut inner = self.lock();
        for item in inner
            .items
            .iter_mut()
            .filter(|i| i.root == from && i.owner.as_ref().is_some_and(|o| o.session == session))
        {
            tracing::info!(target: "pi::background", execution = item.id, to = %to.display(), "rehomed");
            item.root = to.to_path_buf();
        }
        for input in inner.user_inputs.values_mut().filter(|input| {
            input.root == from && input.port.request().session().as_str() == session
        }) {
            input.root = to.to_path_buf();
        }
        for (at, _) in inner
            .standing
            .iter_mut()
            .filter(|(at, q)| at == from && q.session.as_deref() == Some(session))
        {
            *at = to.to_path_buf();
        }
        inner.forget_ended(to);
        drop(inner);
        self.wake();
    }

    /// Stop and forget every execution of checkouts at or under `root`, saying how
    /// many went: the checkout is gone, and a new one there is not it.
    pub fn drop_under(&self, root: &Path) -> usize {
        let mut inner = self.lock();
        let had = inner.items.len();
        inner.items.retain(|i| {
            let gone = i.root.starts_with(root);
            if gone {
                tracing::info!(target: "pi::background", execution = i.id, "stopped with its checkout");
                if let Phase::Running { stop } = &i.phase {
                    stop.cancel();
                }
            }
            !gone
        });
        // No one is left there to follow them, nor to show them; one that
        // waits hears none, and goes on.
        let (gone, kept) = std::mem::take(&mut inner.standing)
            .into_iter()
            .partition(|(at, _)| at.starts_with(root));
        inner.standing = kept;
        for (_, q) in gone {
            inner.answers.remove(&q.id);
        }
        let gone = had - inner.items.len();
        drop(inner);
        self.wake();
        gone
    }
}
