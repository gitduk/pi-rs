use super::*;

#[async_trait]
impl Controls for Commands {
    fn description(&self) -> &str {
        "Background controls: call without `command` to list. \
             `stop` stops commands; `restart` reruns one under its existing ID, \
             stopping the previous run first; `output` reads a command's latest output. \
             Tasks without restart support cannot be restarted."
    }

    fn parameters(&self) -> serde_json::Map<String, Value> {
        let which = |control: &Control| {
            json!({
                "description": format!(
                    "Name the command to {}: one id, a list of ids, or \"all\".",
                    control.what(),
                ),
                "oneOf": [
                    { "type": "integer" },
                    { "type": "array", "items": { "type": "integer" }, "minItems": 1 },
                    { "const": "all" },
                ],
            })
        };
        let mut fields: serde_json::Map<String, Value> = (Control::EVERY.iter())
            .map(|control| (control.key().to_string(), which(control)))
            .collect();
        fields.insert(
            WAIT.into(),
            json!({
                "type": "boolean",
                "description": format!(
                    "With `output`: wait until each named command prints new output, \
                     sends a result, or ends; read only what is new. At most {}.",
                    llm::figures::elapsed(tool::limit::MAX_CALL),
                ),
            }),
        );
        fields
    }

    async fn execute(&self, args: Value, ctx: &Ctx) -> Result<ToolOutput, ToolError> {
        let root = ctx.workspace.root();
        if let Some(fields) = args.as_object() {
            for (key, value) in fields {
                if !value.is_null() && key != WAIT && !Control::EVERY.iter().any(|c| c.key() == key)
                {
                    return Err(ToolError::Invalid(format!(
                        "unknown background control `{key}`"
                    )));
                }
            }
        }
        // A lone id still names one; so does `"#3"`.
        let id = |v: &Value| {
            v.as_u64()
                .or_else(|| parse_id(v.as_str()?))
                .ok_or_else(|| ToolError::Invalid(format!("`{v}` is not a command id or \"all\"")))
        };
        // No spelling means "nothing", so a filled-in control is always a real
        // request — never a stray value quietly reaching every command.
        let named = |control: &Control| -> Result<Option<Named>, ToolError> {
            let key = control.key();
            match args.get(key) {
                Some(Value::Null) | None => Ok(None),
                Some(Value::Array(ids)) if ids.is_empty() => Err(ToolError::Invalid(format!(
                    "`{key}` needs a command id, a list of ids, or \"all\""
                ))),
                Some(Value::Array(ids)) => Ok(Some(Named::Ids(
                    ids.iter().map(id).collect::<Result<_, _>>()?,
                ))),
                Some(Value::String(word)) if word.eq_ignore_ascii_case("all") => {
                    Ok(Some(Named::All))
                }
                Some(v) => Ok(Some(Named::Ids(vec![id(v)?]))),
            }
        };
        let mut asked = Vec::new();
        for control in Control::EVERY {
            if let Some(which) = named(&control)? {
                asked.push((control, which));
            }
        }
        if asked.len() > 1 {
            let keys: Vec<String> = (asked.iter())
                .map(|(control, _)| format!("`{}`", control.key()))
                .collect();
            return Err(ToolError::Invalid(format!(
                "one call does one thing: drop all but one of {}",
                keys.join(", ")
            )));
        }
        let wait = match args.get(WAIT) {
            Some(Value::Null) | None => false,
            Some(Value::Bool(wait)) => *wait,
            Some(_) => return Err(ToolError::Invalid("`wait` must be true or false".into())),
        };
        if wait && !matches!(asked.first(), Some((Control::Output, _))) {
            return Err(ToolError::Invalid("`wait` goes with `output`".into()));
        }
        let Some((control, which)) = asked.pop() else {
            let executions = self.table.listing(root);
            let out = match executions.is_empty() {
                true => "nothing in the background".to_string(),
                false => executions.join("\n"),
            };
            return Ok(ToolOutput::text(out).with_screen("list"));
        };
        let screen = match &which {
            Named::All => format!("{} all", control.key()),
            Named::Ids(ids) => {
                let ids: Vec<String> = ids.iter().map(|id| format!("#{id}")).collect();
                format!("{} {}", control.key(), ids.join(", "))
            }
        };
        // What was done, then each that was not; an error when none was.
        let reply = |verb: &str, (failed, done): (Vec<String>, Vec<String>)| {
            if done.is_empty() {
                return Err(ToolError::Invalid(failed.join("\n")));
            }
            let said = std::iter::once(format!("{verb} {}", done.join(", ")));
            Ok(
                ToolOutput::text(said.chain(failed).collect::<Vec<_>>().join("\n"))
                    .with_screen(screen.clone()),
            )
        };
        // Stopping passes none along instead: the table knows which of its own
        // are still worth stopping.
        let every = || -> Vec<u64> {
            (self.table.background(root).iter())
                .map(|command| command.id)
                .collect()
        };
        let ids = match (&control, which) {
            (Control::Stop, Named::All) => Vec::new(),
            (_, Named::All) => every(),
            (_, Named::Ids(ids)) => ids,
        };
        match control {
            Control::Stop => reply("stopped", self.table.stop_each(root, &ids)),
            Control::Restart if ids.is_empty() => Err(ToolError::Invalid(
                "nothing in the background to restart".into(),
            )),
            Control::Restart => reply("restarted", self.table.restart_each(root, &ids)),
            Control::Output if ids.is_empty() => {
                Ok(ToolOutput::text("nothing in the background").with_screen(screen))
            }
            Control::Output if wait => {
                let out = self.wait(root, &ids, ctx).await?;
                Ok(ToolOutput::text(out).with_screen(format!("{screen}, waited")))
            }
            Control::Output => {
                // One command answers for itself; several need telling apart.
                let mut silent = false;
                let mut read = |id: &u64| match self.table.read(root, *id) {
                    Ok((out, quiet)) => {
                        silent |= quiet;
                        match ids.len() {
                            1 => out,
                            _ => format!("#{id}:\n{out}"),
                        }
                    }
                    Err(why) => why,
                };
                let mut out = ids.iter().map(&mut read).collect::<Vec<_>>().join("\n\n");
                if silent {
                    out.push_str(QUIET);
                }
                Ok(ToolOutput::text(out).with_screen(screen))
            }
        }
    }
}

// The flag that turns a read of `output` into a wait for what is new.
const WAIT: &str = "wait";
// How often a wait looks again, and how long new output must hold still
// before the wait answers with it.
pub(super) const POLL: Duration = Duration::from_millis(100);
const SETTLE: Duration = Duration::from_millis(200);
// Said under a read that found a running command with nothing to show.
const QUIET: &str = "\n\nWhat a running command reports arrives on its own, \
                     also after this run ends. If no other work remains, \
                     report and end this turn; do not read again to wait.";

/// One look at an execution for a wait: where it stands and what it printed
/// since the model last read it.
pub(super) struct Glance {
    pub(super) state: State,
    // A result of its is queued, to reach the model on its own.
    pub(super) back: bool,
    pub(super) printed: Printed,
    pub(super) run: u64,
}

impl Glance {
    fn running(&self) -> bool {
        self.state == State::Running
    }

    // Something for the wait to answer with.
    fn ready(&self) -> bool {
        !self.running() || self.back || !self.printed.text.is_empty()
    }
}

impl Commands {
    // Until each of `ids` has something new or the call's limit passes, then
    // what each printed since it was last read. Results and ends are named,
    // not repeated: those reach the model on their own.
    async fn wait(&self, root: &Path, ids: &[u64], ctx: &Ctx) -> Result<String, ToolError> {
        let began = Instant::now();
        let deadline = began + tool::limit::MAX_CALL;
        let look = || -> Vec<Result<Glance, String>> {
            ids.iter().map(|id| self.table.glance(root, *id)).collect()
        };
        let pause = |d: Duration| async move {
            tokio::select! {
                () = ctx.cancel.cancelled() => Err(ToolError::Cancelled),
                () = tokio::time::sleep(d) => Ok(()),
            }
        };
        let mut looks = look();
        while !looks.iter().all(|g| g.as_ref().map_or(true, Glance::ready)) {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            pause(POLL.min(left)).await?;
            looks = look();
        }
        // Output comes in bursts: let one finish before answering with it.
        let totals = |looks: &[Result<Glance, String>]| -> Vec<usize> {
            looks.iter().flatten().map(|g| g.printed.total).collect()
        };
        while (looks.iter().flatten()).any(|g| g.running() && !g.printed.text.is_empty())
            && Instant::now() + SETTLE < deadline
        {
            pause(SETTLE).await?;
            let again = look();
            let still = totals(&again) == totals(&looks);
            looks = again;
            if still {
                break;
            }
        }
        let waited = llm::figures::elapsed(began.elapsed());
        let mut quiet = false;
        let mut said = |id: &u64, glance: Result<Glance, String>| -> String {
            let g = match glance {
                Ok(g) => g,
                Err(why) => return why,
            };
            self.table.mark(*id, g.run, g.printed.total);
            let mut lines = Vec::new();
            // What an ended run printed comes back with its result.
            if g.running() && !g.printed.text.is_empty() {
                if g.printed.cut {
                    lines.push("(earlier lines dropped)".to_string());
                }
                lines.push(g.printed.text.trim_end().to_string());
            }
            match g.state {
                _ if g.back => lines.push("Its result follows on its own.".into()),
                State::Running if lines.is_empty() => {
                    quiet = true;
                    lines.push(format!("Still running; nothing new in {waited}."));
                }
                State::Running => {}
                State::Back => lines.push("Ended; what it sent follows on its own.".into()),
                State::Stopped => lines.push("Stopped.".into()),
                State::Exited => lines.push("Exited; its result was delivered already.".into()),
            }
            let text = lines.join("\n");
            match ids.len() {
                1 => text,
                _ => format!("#{id}:\n{text}"),
            }
        };
        let mut out = (ids.iter().zip(looks))
            .map(|(id, glance)| said(id, glance))
            .collect::<Vec<_>>()
            .join("\n\n");
        if quiet {
            out.push_str(QUIET);
        }
        Ok(out)
    }
}

/// What a control call asks of the commands it names.
enum Control {
    Stop,
    Restart,
    Output,
}

impl Control {
    const EVERY: [Control; 3] = [Control::Stop, Control::Restart, Control::Output];

    /// The parameter a caller fills in to ask for this.
    fn key(&self) -> &'static str {
        match self {
            Control::Stop => "stop",
            Control::Restart => "restart",
            Control::Output => "output",
        }
    }

    /// What it does, to finish "name the command to ...".
    fn what(&self) -> &'static str {
        match self {
            Control::Stop => "stop",
            Control::Restart => "restart",
            Control::Output => "read output from",
        }
    }
}

/// Which commands a control names.
enum Named {
    Ids(Vec<u64>),
    All,
}
