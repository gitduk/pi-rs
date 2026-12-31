use super::*;

/// What each script last said, and the one run of it in flight. The row reads
/// this every frame; a script that has not answered yet stands as its own
/// placeholder, so nothing waits and nothing moves.
#[derive(Default)]
pub(in crate::tui) struct Scripts {
    answers: std::collections::HashMap<String, Answer>,
    tx: Option<UnboundedSender<(String, Option<String>)>>,
    pub(in crate::tui) rx: Option<UnboundedReceiver<(String, Option<String>)>>,
}

#[derive(Default)]
struct Answer {
    text: Option<String>,
    ran: Option<Instant>,
    running: bool,
}

// How much of a script's answer is read: one line shows, so a flood is capped.
pub(super) const ANSWER_CAP: u64 = 4096;
// How many script runs may be out at once: a row is not a job queue.
const SCRIPT_RUNS: usize = 4;

/// What a script is told about where it runs: the session the row draws for,
/// the team that row has, and the facts it cannot read for itself.
pub(super) struct ScriptEnv {
    pub(super) session: std::path::PathBuf,
    pub(super) width: usize,
    pub(super) facts: String,
}

impl Scripts {
    pub(in crate::tui) fn new() -> Self {
        let (tx, rx) = unbounded_channel();
        Self {
            answers: Default::default(),
            tx: Some(tx),
            rx: Some(rx),
        }
    }

    /// One run of each script that is due, and none twice over.
    pub(in crate::tui) fn start_due(
        &mut self,
        layout: &statusline::Layout,
        may_run: bool,
        session: &std::path::Path,
        width: usize,
        facts: impl Fn() -> String,
    ) {
        let runnable = scripts_of(layout, session);
        // Keys the layout no longer names keep neither a slot nor an answer.
        self.answers
            .retain(|key, _| runnable.iter().any(|(_, k)| k == key));
        if !may_run {
            return;
        }
        let mut running = self.answers.values().filter(|a| a.running).count();
        // One document per call, however many scripts read it.
        let mut facts_once: Option<String> = None;
        for (script, key) in runnable {
            if running >= SCRIPT_RUNS {
                break;
            }
            let due = self.answers.get(&key).is_none_or(|a| {
                !a.running
                    && a.ran
                        .is_none_or(|at| at.elapsed().as_secs() >= script.every)
            });
            if !due {
                continue;
            }
            let (Ok(run), Some(tx)) = (script.runnable(), self.tx.clone()) else {
                continue;
            };
            let timeout =
                std::time::Duration::from_secs(script.timeout.clamp(1, statusline::TIMEOUT_MOST));
            let answer = self.answers.entry(key.clone()).or_default();
            answer.running = true;
            answer.ran = Some(Instant::now());
            running += 1;
            let env = ScriptEnv {
                session: session.to_path_buf(),
                width,
                facts: facts_once.get_or_insert_with(&facts).clone(),
            };
            tokio::spawn(async move {
                let said = run_once(run, timeout, env).await;
                let _ = tx.send((key, said));
            });
        }
    }

    /// An empty answer clears the cell. Without an answer, keep its last line.
    pub(in crate::tui) fn land(&mut self, key: String, said: Option<String>) {
        if said.is_none() {
            tracing::warn!(target: "pi::statusline", script = %key, "no answer");
        }
        let answer = self.answers.entry(key).or_default();
        answer.running = false;
        answer.ran = Some(Instant::now());
        if let Some(text) = said {
            answer.text = Some(text);
        }
    }

    /// What stands in this script's place: its answer, or its own placeholder.
    pub(super) fn shown(&self, script: &statusline::Script, session: &std::path::Path) -> String {
        let key = key_of(script, session);
        match self.answers.get(&key).and_then(|a| a.text.clone()) {
            Some(text) => text,
            None => script.waiting().to_string(),
        }
    }
}

// A successful read supplies the first line, even when it is blank.
pub(super) async fn run_once(
    run: statusline::Runnable,
    timeout: std::time::Duration,
    env: ScriptEnv,
) -> Option<String> {
    let mut command = match run {
        statusline::Runnable::Shell(line) => {
            let mut command = tokio::process::Command::new("sh");
            command.arg("-c").arg(&line);
            command
        }
        statusline::Runnable::File(path) => tokio::process::Command::new(path),
    };
    command
        .env("PI_SESSION_DIR", &env.session)
        .env("PI_COLUMNS", env.width.to_string())
        .env("PI_FACTS", &env.facts);
    let command = command.kill_on_drop(true);
    command
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null());
    let mut child = command.spawn().ok()?;
    let stdout = child.stdout.take()?;
    // One line is all that shows: a script that floods costs a few KiB, not
    // the heap, and the deadline still holds over the read.
    let mut reader = tokio::io::BufReader::new(stdout);
    let answer = async {
        let mut printed = String::new();
        let read = (&mut reader)
            .take(ANSWER_CAP)
            .read_line(&mut printed)
            .await
            .ok()?;
        if let Some(line) = spoken_line(&printed) {
            return Some(line);
        }
        // A blank prefix at the cap only clears the cell if the line ends here.
        if read as u64 == ANSWER_CAP && !printed.ends_with('\n') {
            let rest = reader.fill_buf().await.ok()?;
            if !matches!(rest.first(), None | Some(b'\n')) {
                return None;
            }
        }
        Some(String::new())
    };
    tokio::time::timeout(timeout, answer).await.ok().flatten()
}

// The one line a script printed, or none when it said nothing but colour and
// blanks.
pub(in crate::tui) fn spoken_line(found: &str) -> Option<String> {
    let spoken = sgr_runs(found)
        .iter()
        .any(|(text, _)| !text.trim().is_empty());
    spoken.then(|| found.trim().to_string())
}

// Every script in the layout, with the key its answer is kept under.
fn scripts_of<'a>(
    layout: &'a statusline::Layout,
    session: &std::path::Path,
) -> Vec<(&'a statusline::Script, String)> {
    layout
        .items()
        .filter_map(|item| match item {
            statusline::Item::Script(s) => Some((s, key_of(s, session))),
            _ => None,
        })
        .collect()
}

pub(super) fn key_of(script: &statusline::Script, session: &std::path::Path) -> String {
    let label = match script.name.is_some() {
        true => format!("name:{}", script.label()),
        false => format!("command:{}", script.label()),
    };
    // A script's answer belongs to the session it answered for: a session switch
    // must not pair one session's env with another's output.
    format!("{}|{label}", session.display())
}
