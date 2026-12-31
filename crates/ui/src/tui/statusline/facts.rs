use super::*;

pub(super) const MUTED: Look = Look::Tone(Tone::Muted);
// Team between the two sides of a row.
pub(super) const GAP: usize = 2;

/// What a statusline row reads off the session in front, and what its scripts are
/// told: one shape for both, so a value cannot drift between the two.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub(crate) struct Facts {
    /// The model as its endpoint names it; absent until a session names one.
    pub model: Option<String>,
    /// The provider its selection identity names, when it names one.
    pub provider: Option<String>,
    /// Absent when the model thinks at no level, `off` among them.
    pub effort: Option<&'static str>,
    pub tier: Option<String>,
    /// Whether a run is in flight, rather than the one that last ended.
    pub running: bool,
    /// What the agent is doing, in the words the `state` field draws.
    pub state: String,
    /// What is wrong and stays so until it is fixed, drawn where a flash
    /// goes whenever none is up; `/status` says why.
    pub alerts: Vec<String>,
    /// The version installed under this pi, while it is a different one.
    pub update: Option<String>,
    /// The latest release, while it is ahead of this pi.
    pub released: Option<String>,
    /// The session in front; absent on a one-shot line, which has no session.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session: Option<Session>,
    pub run: Run,
    /// The open sessions on the bar, in order: state the screen owns, and a
    /// script cannot read anywhere else.
    pub sessions: Vec<SessionMark>,
    pub team_view: bool,
    /// Where the checkout's background executions stand.
    pub jobs: Jobs,
    #[serde(skip)]
    pub jobs_label: Option<String>,
    /// What the session's services last reported, one line per connection;
    /// drawn joined by the `services` field.
    pub services: Vec<String>,
    /// The checkout's directory name; absent for a root with no name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
    /// Where the checkout stands in git; read once a second, and absent
    /// outside a repository.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub git: Option<pi_store::statusline::Git>,
    /// Whether this run's ceiling lets a script run at all: an outside command
    /// is the same power the `bash` tool asks for.
    #[serde(skip)]
    pub may_run_scripts: bool,
}

/// The session a row speaks for, as its scripts read it.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub(crate) struct Session {
    /// The id it is saved under.
    pub id: String,
    /// The part this pi plays in a team, from `--role`.
    pub role: Option<String>,
    /// What a row names it by: the title it goes by, else the first thing it
    /// was asked.
    pub title: Option<String>,
    /// When it began, in seconds since the epoch.
    pub started: u64,
    /// The checkout it works in, absolute.
    pub workspace: String,
    /// What the whole session has spent, children and compactions alike.
    pub spent: llm::Totals,
}

/// The run in flight, or the one that last ended.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub(crate) struct Run {
    /// Seconds it has run, or ran; absent before one starts.
    pub elapsed: Option<f64>,
    pub input: u64,
    pub output: u64,
    /// Percent of the prompt read from cache; absent until a request states it.
    pub cache: Option<u64>,
    /// In dollars; zero is an unpriced model rather than a free run.
    pub cost: f64,
    /// Tokens the last request occupied and the window it did so in, as the
    /// provider counted them.
    pub ctx: Option<(usize, usize)>,
    /// The model's window, known before any request states one.
    pub context_window: Option<usize>,
    pub speed: Option<f64>,
    pub compacted: usize,
    pub queued: usize,
    /// The retry it waits out; `state` says `retry` while one is set.
    pub retry: Option<Retry>,
    /// How the run that last ended went; absent while one runs.
    pub outcome: Option<Ending>,
}

/// A retry the run waits out, before it sends again.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub(crate) struct Retry {
    pub attempt: usize,
    /// Seconds until the next attempt.
    pub wait: f64,
}

/// One open session on the bar: its label and how its last run ended.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub(crate) struct SessionMark {
    pub name: String,
    pub mark: Mark,
}

/// The checkout's background executions, counted by where each stands.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize)]
pub(crate) struct Jobs {
    pub running: usize,
    /// Ended, its results waiting to be delivered.
    pub back: usize,
    pub stopped: usize,
    pub exited: usize,
}

impl Jobs {
    pub(in crate::tui) fn of(
        executions: &[pi_core::driver::background::BackgroundCommand],
    ) -> Self {
        use pi_core::driver::background::State;
        let mut jobs = Jobs::default();
        for execution in executions {
            match execution.state {
                State::Running => jobs.running += 1,
                State::Back => jobs.back += 1,
                State::Stopped => jobs.stopped += 1,
                State::Exited => jobs.exited += 1,
            }
        }
        jobs
    }
}

impl Run {
    /// A snapshot's numbers, plus the window only the session knows.
    fn of(snapshot: &Snapshot, context_window: Option<usize>) -> Self {
        Self {
            elapsed: snapshot.elapsed.map(|d| d.as_secs_f64()),
            input: snapshot.input,
            output: snapshot.output,
            cache: snapshot.cached,
            cost: snapshot.cost,
            ctx: snapshot.ctx,
            context_window,
            speed: snapshot.speed,
            compacted: snapshot.compactions,
            queued: snapshot.queued,
            retry: None,
            outcome: None,
        }
    }
}

// What only the screen knows of the run: the retry it waits out, and how the
// run that last ended went.
fn screen_of(work: Option<&Work>, ended: Option<Ending>) -> (Option<Retry>, Option<Ending>) {
    let retry = work.and_then(Work::waiting_retry).map(|retry| Retry {
        attempt: retry.attempt,
        wait: retry.wait.as_secs_f64(),
    });
    // A run in flight has no outcome yet; the one that ended left its own.
    let outcome = match work {
        Some(_) => None,
        None => ended,
    };
    (retry, outcome)
}

// The endpoint's own name for the model, or nothing before a session names one.
fn endpoint_model(model: &str) -> Option<String> {
    (!model.is_empty()).then(|| model.to_string())
}

impl Facts {
    /// What a field reads as, None when it has nothing to say. One arm per
    /// field: its number has one source and its wording one place.
    pub(crate) fn value(&self, field: Field) -> Option<String> {
        let run = &self.run;
        Some(match field {
            Field::Model => self.model.clone()?,
            Field::Effort => self.effort?.to_string(),
            Field::Tier => self.tier.clone()?,
            Field::Update => match (&self.update, &self.released) {
                (Some(installed), _) => format!("restart for {installed}"),
                (None, Some(released)) => format!("{released} available"),
                (None, None) => return None,
            },
            Field::Spent => {
                let spent = self.session.as_ref()?.spent.cost;
                if spent <= 0.0 {
                    return None;
                }
                llm::figures::dollars(spent)
            }
            Field::State if self.state.is_empty() => return None,
            Field::State => self.state.clone(),
            Field::TeamView => self.team_view.then(|| "team".to_string())?,
            Field::Session => self.session.as_ref()?.title.clone()?,
            Field::Role => self.session.as_ref()?.role.clone()?,
            Field::Elapsed => {
                let seconds = std::time::Duration::from_secs_f64(run.elapsed?);
                return match self.running {
                    true => crate::status::running_time(seconds, crate::status::SHOWN),
                    false => Some(llm::figures::elapsed(seconds)),
                };
            }
            // Each half appears once the provider states it: most state both
            // only as the stream ends, and a waiting line of dashes reads as
            // broken.
            Field::InOut if run.input == 0 && run.output == 0 => return None,
            Field::InOut => llm::figures::in_out_so_far(run.input, run.output),
            Field::Speed => format!("{:.0} t/s", run.speed?),
            Field::Cache => format!("{}% cached", run.cache?),
            // An unpriced model reports no cost rather than $0.
            Field::Cost if run.cost <= 0.0 => return None,
            Field::Cost => llm::figures::dollars(run.cost),
            Field::Ctx => return crate::status::context(run.ctx?),
            Field::Compacted => return crate::status::compacted(run.compacted),
            Field::Queued if run.queued == 0 => return None,
            Field::Queued => format!("{} queued", run.queued),
            Field::Workspace => self.workspace.clone()?,
            Field::Jobs => self.jobs_label.clone()?,
            Field::Services if self.services.is_empty() => return None,
            Field::Services => self.services.join(" · "),
            // The surface renders these itself.
            Field::Sessions | Field::Flash | Field::Branch | Field::Diff => return None,
        })
    }

    /// The facts as its scripts read them: the same shape the fields draw
    /// from, so a script's value and the row's cannot disagree.
    pub(crate) fn json(&self) -> String {
        // A row holds no number JSON cannot carry; a line still must not fall
        // over if one ever turns up, so an empty object stands in.
        serde_json::to_string(self).unwrap_or_else(|error| {
            tracing::warn!(target: "pi::statusline", error = %error, "facts not written");
            "{}".into()
        })
    }

    /// The one-shot line's facts: a run's numbers with no session behind them,
    /// which is all `status.parts` reads.
    pub(crate) fn from_snapshot(run: Snapshot) -> Self {
        Self {
            model: endpoint_model(&run.model_name),
            provider: None,
            effort: None,
            tier: None,
            running: false,
            state: String::new(),
            alerts: Vec::new(),
            update: None,
            released: None,
            session: None,
            run: Run::of(&run, None),
            sessions: Vec::new(),
            team_view: false,
            jobs: Jobs::default(),
            jobs_label: None,
            services: Vec::new(),
            workspace: None,
            git: None,
            may_run_scripts: false,
        }
    }

    pub(in crate::tui) fn of(
        session: &OpenSession,
        view: &View,
        git: Option<statusline::Git>,
        sessions: Vec<SessionMark>,
        executions: &[pi_core::driver::background::BackgroundCommand],
        services: Vec<String>,
    ) -> Self {
        let snapshot = snapshot(session, view);
        let spec = session.agent().spec();
        let work = view.state.work.as_ref();
        let (retry, outcome) = screen_of(work, view.state.outcome);
        let jobs = Jobs::of(executions);
        Self {
            model: endpoint_model(&snapshot.model_name),
            provider: spec.provider().map(str::to_string),
            // A model that takes no effort thinks at no level the run sets.
            effort: Some(match spec.accepts_effort {
                true => session.agent().brief.effort,
                false => Effort::Off,
            })
            .filter(|effort| *effort != Effort::Off)
            .map(Effort::name),
            tier: Some(TierArg::name(session.resolved().ceiling.into())),
            running: session.is_running(),
            state: state_of(work, view),
            alerts: [
                session.unsaved().map(|_| "unsaved"),
                pi_store::diagnostics::failed().then_some("diagnostics stopped"),
            ]
            .into_iter()
            .flatten()
            .map(str::to_string)
            .collect(),
            update: pi_core::core::update::newer(),
            released: pi_core::core::update::released(),
            session: Some(Session {
                id: session.id().to_string(),
                title: session.called().or_else(|| view.state.first_ask.clone()),
                role: session.role(),
                started: session.created(),
                workspace: session.root().to_string_lossy().into_owned(),
                spent: session.spent(),
            }),
            run: Run {
                retry,
                outcome,
                ..Run::of(&snapshot, Some(spec.context_window as usize))
            },
            sessions,
            team_view: view.surface.team_feed,
            jobs,
            jobs_label: jobs_summary_of(executions, jobs),
            services,
            workspace: session
                .root()
                .file_name()
                .map(|name| name.to_string_lossy().into_owned()),
            git,
            may_run_scripts: pi_store::statusline::may_run_scripts(session.resolved().ceiling),
        }
    }
}

#[cfg(test)]
pub(in crate::tui) fn jobs_summary(
    executions: &[pi_core::driver::background::BackgroundCommand],
) -> Option<String> {
    jobs_summary_of(executions, Jobs::of(executions))
}

fn jobs_summary_of(
    executions: &[pi_core::driver::background::BackgroundCommand],
    jobs: Jobs,
) -> Option<String> {
    use pi_core::driver::background::State;
    if jobs.running == 0 && jobs.back == 0 {
        return None;
    }
    if jobs.running == 1
        && jobs.back == 0
        && let Some(job) = executions.iter().find(|j| j.state == State::Running)
    {
        let title = pi_store::text::clip(job.invocation.title().as_ref(), 20);
        let elapsed = crate::status::running_time(job.started.elapsed(), crate::status::SHOWN);
        return Some(match elapsed {
            Some(time) => format!("#{} {title}{}{time}", job.id, icons::PART_SEP),
            None => format!("#{} {title}", job.id),
        });
    }
    Some(match (jobs.running, jobs.back) {
        (r, 0) => crate::tui::row::count(r, "job"),
        (0, b) => format!("{} waiting", crate::tui::row::count(b, "job")),
        (r, b) => format!("{r} running{}{b} waiting", icons::PART_SEP),
    })
}

// Where the checkout stands in git: the branch it is on, then the lines its
// worktree has changed against `HEAD`.
pub(in crate::tui) fn git_of(root: &std::path::Path) -> Option<statusline::Git> {
    let git = |args: &[&str]| -> Option<String> {
        let out = std::process::Command::new("git")
            .arg("--no-optional-locks")
            .args(args)
            .current_dir(root)
            .output()
            .ok()?;
        out.status
            .success()
            .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
    };
    // `symbolic-ref` still names the branch where `rev-parse` cannot resolve a
    // `HEAD` with no commit behind it; only a detached head reaches the latter.
    let branch = pi_core::core::worktree::read_head(root)
        .or_else(|| git(&["symbolic-ref", "--short", "HEAD"]))
        .or_else(|| git(&["rev-parse", "--abbrev-ref", "HEAD"]))?;
    let diff = git(&["diff", "--numstat", "HEAD"]).unwrap_or_default();
    let mut added = 0;
    let mut removed = 0;
    for line in diff.lines() {
        let mut cols = line.split('\t');
        added += cols.next().and_then(|n| n.parse::<u64>().ok()).unwrap_or(0);
        removed += cols.next().and_then(|n| n.parse::<u64>().ok()).unwrap_or(0);
    }
    Some(statusline::Git {
        branch,
        added,
        removed,
    })
}

// What the agent is doing, as a row says it: the run in flight's own word,
// and `idle` between runs, so the part never goes blank.
pub(super) fn state_of(work: Option<&Work>, view: &View) -> String {
    let Some(work) = work else {
        return "idle".to_string();
    };
    match work {
        _ if matches!(work.doing, crate::tui::view::Doing::Compact) => "compacting".to_string(),
        _ if work.stopping => "stopping".to_string(),
        _ if let Some(retry) = work.waiting_retry() => {
            format!(
                "retry {} in {}",
                retry.attempt,
                llm::figures::elapsed(retry.wait)
            )
        }
        // Nothing on screen moving: the row says the turn waits rather than
        // works, so the transcript has no line to grow and take back. How long
        // it has waited is `elapsed`'s to say, not this word's.
        _ if matches!(work.doing, crate::tui::view::Doing::Turn { .. })
            && view.surface.stream.is_empty()
            && !crate::tui::call::running(&view.state.tools)
            && work.quiet.elapsed() >= crate::status::SHOWN =>
        {
            "waiting".to_string()
        }
        _ => "working".to_string(),
    }
}

// A part of a row before the row is fitted: the checkouts take whatever
// team the rest leaves, so they are drawn last.
