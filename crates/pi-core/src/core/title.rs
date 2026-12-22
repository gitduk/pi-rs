//! The one line a model writes from a session's first question, so a row reads
//! as a subject rather than as a truncated paragraph.

use crate::core::Core;

/// Written under, not asked with: the question is the body, and this is the
/// same string on every session — which is what makes it worth caching.
const PROMPT: &str = "Name the session this opening question began, in at most \
six words, in the language it is written in. Answer with the name alone: no \
quotes, no full stop, no explanation.\n\n\
Question: How do I reset my wifi router?\n\
Name: Wifi router reset\n\n\
Question: 帮我看看这个报错\n\
Name: 报错排查";

/// A title is a handful of words; past this the model is explaining itself.
const MAX_TOKENS: u32 = 32;

/// How much of the question the model needs to name the session: a pasted file
/// or a stack trace says nothing more about the subject after the first lines.
const ASK: usize = 2_000;

/// A title a model wrote, on its way back to the session it is for.
pub struct Titled {
    pub token: u64,
    /// The session the question came from: a `/new` or `/resume` in the
    /// meantime leaves this session holding another one.
    pub session: String,
    pub title: String,
}

impl Core {
    /// Have the summary model name `at` from the first thing it was asked.
    ///
    /// Off the run, never inside it: a title may take a moment to arrive and
    /// none of that moment belongs to the turn, nor may a run in flight wait
    /// for a name it does not use.
    pub(crate) fn start_title(&mut self, at: usize, ask: String) {
        let session = self.sessions.at(at);
        if !self.naming || session.title().is_some() {
            return;
        }
        if ask.trim().is_empty() {
            return;
        }
        let agent = session.agent().clone();
        let idle = session.resolved().retry.idle;
        let token = session.token();
        let id = session.id().to_owned();
        let titles = self.runtime.titles();
        tokio::spawn(async move {
            // A model that hands the question back is asked once more: a row
            // showing the question twice is a row with no name at all.
            let mut title = None;
            for attempt in 0..2 {
                let (wire, spec) = agent.side();
                let asked = agent::compaction::ask(
                    wire,
                    spec,
                    PROMPT,
                    format!("Question: {}\n\nName:", pi_store::text::clip(&ask, ASK)),
                    MAX_TOKENS,
                    idle,
                    Some(&id),
                )
                .await;
                title = match asked {
                    Ok((text, ..)) => {
                        let row = for_row(&text).filter(|title| !echoes(title, &ask));
                        tracing::debug!(target: "pi::session", session = %id, accepted = row.is_some(), "title answer");
                        row
                    }
                    Err(error) => {
                        tracing::info!(target: "pi::session", session = %id, %error, "no title this time");
                        None
                    }
                };
                if title.is_some() || attempt == 1 {
                    break;
                }
            }
            if let Some(title) = title {
                let _ = titles.send(Titled {
                    token,
                    session: id,
                    title,
                });
            }
        });
    }

    /// Put a title on the session it was written for, and file it: `/resume`
    /// reads its row off the file, so the row has to be able to show it now.
    pub(crate) fn land_title(&mut self, titled: Titled) {
        let Some(at) = self.position_of(titled.token) else {
            return;
        };
        // The session has to hold the session that asked, and a title the user
        // gave while the model was thinking is the one that stands.
        if self.sessions[at].id() != titled.session || self.sessions[at].title().is_some() {
            return;
        }
        self.sessions.at_mut(at).set_title(Some(titled.title));
        self.save_session_behind(at);
    }
}

/// A title as a row can take it: one line, no wrapping quotes, within what a
/// list or a completion shows. Nothing to say leaves no title at all.
fn for_row(text: &str) -> Option<String> {
    let one: String = pi_store::text::collapsed(text)
        .chars()
        .filter(|c| !c.is_control())
        .collect();
    let one = one.trim_matches(|c: char| {
        matches!(
            c,
            '"' | '\'' | '`' | '“' | '”' | '‘' | '’' | '*' | '#' | ':' | '.' | '-' | '—'
        )
    });
    (!one.is_empty()).then(|| pi_store::text::clip(one, pi_store::session::RESUME_WIDTH))
}

/// Whether `title` gives the question back rather than naming it: over half of
/// it, verbatim, is a copy.
fn echoes(title: &str, ask: &str) -> bool {
    let title = pi_store::text::collapsed(title);
    let ask = pi_store::text::collapsed(ask);
    !ask.is_empty() && ask.contains(&title) && title.chars().count() * 2 >= ask.chars().count()
}
