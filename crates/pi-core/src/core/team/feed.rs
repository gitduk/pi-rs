//! One immutable timeline snapshot per queued delivery. Its reader advances
//! only when the input is taken, including inputs joining a running turn.
use super::*;
use agent::session::Prompt;

const DELTA_LIMIT_ENTRIES: usize = 20;
const DELTA_LIMIT_BYTES: usize = 8_192;
/// The ceiling for one `unread` page, and its default.
pub const UNREAD_LIMIT_BYTES: usize = 64_000;
const TEAM_HISTORY_CAP: usize = 500;

enum Page {
    Summary { before: Option<u64> },
    Unread { before: Option<u64>, limit: usize },
}

/// Who authored a public team message.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum TeamSender {
    User,
    Member {
        role: Option<String>,
        session: String,
    },
    System,
}

impl TeamSender {
    /// Human-readable display badge for this sender.
    pub fn label(&self) -> String {
        match self {
            Self::User => "You".to_string(),
            Self::Member {
                role: Some(role), ..
            } => format!("@{role}"),
            Self::Member { role: None, .. } => "pi".to_string(),
            Self::System => "system".to_string(),
        }
    }

    pub(super) fn session_id(&self) -> Option<&str> {
        match self {
            Self::Member { session, .. } => Some(session.as_str()),
            Self::User | Self::System => None,
        }
    }
}

/// Semantic kind of a public team entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum TeamKind {
    Message,
    /// A member put a question to the person; the text is the question.
    Ask,
    System,
}

/// One public entry in the team timeline.
#[derive(Debug, Serialize, Deserialize)]
pub struct TeamEntry {
    #[serde(skip)]
    withdrawn: AtomicBool,
    pub seq: u64,
    pub at: u64,
    pub sender: TeamSender,
    pub target: Option<String>,
    pub kind: TeamKind,
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tools_summary: Option<String>,
}

impl TeamEntry {
    fn withdrawn(&self) -> bool {
        self.withdrawn.load(Ordering::Acquire)
    }
}

/// Within one session only inputs for the same team and role can share a turn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TurnScope {
    team: String,
    pub(crate) role: Option<String>,
}

pub(crate) struct Delivery {
    pub(crate) scope: TurnScope,
    entries: Arc<Vec<Arc<TeamEntry>>>,
    through: u64,
    cursor: Arc<AtomicU64>,
    invalid: Arc<AtomicBool>,
    post: Option<Arc<Post>>,
}

/// A shared post can be withdrawn only if every copy was still queued.
/// A copy already taken by a run keeps the post in the conversation.
pub(super) struct Post {
    source: String,
    recipients: std::sync::atomic::AtomicUsize,
}

impl Delivery {
    pub(crate) fn valid(&self) -> bool {
        !self.invalid.load(Ordering::Acquire)
            && (self.post.is_none() || self.entries.last().is_some_and(|e| !e.withdrawn()))
    }

    pub(crate) fn recall(&self) {
        if let Some(post) = &self.post
            && post.recipients.fetch_sub(1, Ordering::AcqRel) == 1
            && let Some(entry) = self.entries.last()
        {
            entry.withdrawn.store(true, Ordering::Release);
        }
    }

    pub(crate) fn accept(self, session: &str, prompt: &mut Prompt) {
        let after = self.cursor.fetch_max(self.through, Ordering::AcqRel);
        let before = self.post.as_ref().map(|_| self.through);
        if let Some(delta) = page(&self.entries, session, after, Page::Summary { before }) {
            prepend_delta(prompt, delta);
        }
        if let Some(post) = self.post {
            prompt.context.push(post.source.clone());
        }
    }
}

impl Team {
    pub(super) fn post(&self, recipients: usize) -> Arc<Post> {
        Arc::new(Post {
            source: format!("team:{}:{}", self.id, self.next_seq - 1),
            recipients: recipients.into(),
        })
    }

    pub(super) fn delivery(&mut self, session: &str, post: Option<Arc<Post>>) -> Delivery {
        let through = self.next_seq - 1;
        Delivery {
            scope: TurnScope {
                team: self.id.clone(),
                role: self.member_for_session(session).map(|m| m.role.clone()),
            },
            entries: self.entries.clone(),
            through,
            invalid: self.invalid.clone(),
            cursor: self.seen.entry(session.to_owned()).or_default().clone(),
            post,
        }
    }

    pub(in crate::core) fn withdraw<'a>(
        &mut self,
        sources: impl Iterator<Item = &'a String>,
    ) -> bool {
        let prefix = format!("team:{}:", self.id);
        let seqs: std::collections::HashSet<u64> = sources
            .filter_map(|s| s.strip_prefix(&prefix)?.parse().ok())
            .collect();
        if seqs.is_empty() {
            return false;
        }
        for entry in self.entries() {
            if matches!(entry.sender, TeamSender::User) && seqs.contains(&entry.seq) {
                entry.withdrawn.store(true, Ordering::Release);
            }
        }
        self.remove_withdrawn()
    }

    pub(super) fn remove_withdrawn(&mut self) -> bool {
        if !self.entries.iter().any(|e| e.withdrawn()) {
            return false;
        }
        Arc::make_mut(&mut self.entries).retain(|e| !e.withdrawn());
        self.generation += 1;
        self.schedule.invalidate();
        true
    }

    pub(super) fn system(&mut self, text: String) {
        self.push(TeamSender::System, None, TeamKind::System, text, None);
    }

    /// Append a public entry with a monotonic sequence number.
    pub(in crate::core) fn push(
        &mut self,
        sender: TeamSender,
        target: Option<String>,
        kind: TeamKind,
        text: String,
        tools_summary: Option<String>,
    ) {
        let seq = self.next_seq;
        self.next_seq += 1;
        self.schedule.invalidate();
        let entries = Arc::make_mut(&mut self.entries);
        entries.push(Arc::new(TeamEntry {
            withdrawn: AtomicBool::default(),
            seq,
            at: agent::session::now(),
            sender,
            target,
            kind,
            text,
            tools_summary,
        }));
        if entries.len() > TEAM_HISTORY_CAP {
            let excess = entries.len() - TEAM_HISTORY_CAP;
            entries.drain(..excess);
        }
    }

    fn seen(&self, id: &str) -> u64 {
        self.seen.get(id).map_or(0, |v| v.load(Ordering::Acquire))
    }

    #[cfg(test)]
    fn unseen_for(&self, session: &str) -> Option<String> {
        page(
            &self.entries,
            session,
            self.seen(session),
            Page::Summary { before: None },
        )
    }

    /// The `unread` tool's page: entries whole and in order, the newest page
    /// when `before` is `None` and else the one just older than it. Reading
    /// leaves the cursor alone.
    pub fn unread_page(
        &self,
        session_id: &str,
        before: Option<u64>,
        limit: usize,
    ) -> Option<String> {
        page(
            &self.entries,
            session_id,
            if before.is_some() {
                0
            } else {
                self.seen(session_id)
            },
            Page::Unread { before, limit },
        )
    }
}

impl Core {
    /// A recalled input has left its queue. Remove its post from the feed
    /// and invalidate any scheduling decision that depended on it.
    pub fn finish_recall(&mut self) {
        if self.team.remove_withdrawn() {
            self.persist_team();
        }
    }
}

fn page(entries: &[Arc<TeamEntry>], session_id: &str, after: u64, page: Page) -> Option<String> {
    let whole = matches!(page, Page::Unread { .. });
    let (before, limit, max_entries) = match page {
        Page::Summary { before } => (before, DELTA_LIMIT_BYTES, DELTA_LIMIT_ENTRIES),
        Page::Unread { before, limit } => (before, limit, usize::MAX),
    };
    let ceiling = before.unwrap_or(u64::MAX);
    let mut candidates = entries
        .iter()
        .rev()
        .take_while(|e| e.seq > after)
        .filter(|e| {
            e.seq < ceiling
                && !e.withdrawn()
                && e.sender.session_id() != Some(session_id)
                && matches!(e.kind, TeamKind::Message)
                && !e.text.trim().is_empty()
        })
        .peekable();
    let mut lines = Vec::new();
    let mut used = 0usize;
    let mut oldest = 0u64;
    let mut cut = false;
    while lines.len() < max_entries
        && let Some(entry) = candidates.peek()
    {
        let prefix = match &entry.target {
            Some(to) => format!("- [{} -> {to}] ", entry.sender.label()),
            None => format!("- [{}] ", entry.sender.label()),
        };
        let mut body = if whole {
            entry.text.trim().replace('\n', "\n  ")
        } else {
            pi_store::text::collapsed(&entry.text)
        };
        if used + prefix.len() + body.len() > limit {
            if !lines.is_empty() {
                break;
            }
            // The first entry alone is over the budget: cut it at a
            // grapheme boundary so the page still leads with it.
            cut = true;
            let room = limit.saturating_sub(prefix.len());
            let at = pi_store::text::floor_boundary(&body, room);
            body.truncate(at);
        }
        used += prefix.len() + body.len();
        lines.push((prefix, body));
        oldest = entry.seq;
        candidates.next();
    }
    if lines.is_empty() {
        return None;
    }
    let mut out = match (whole, before) {
        (true, None) => "Unread team messages:".to_string(),
        (true, Some(before)) => format!("Team messages before {before}:"),
        (false, _) => "Recent team messages since your last turn:".to_string(),
    };
    out.reserve(used + lines.len());
    for (prefix, body) in lines.iter().rev() {
        out.push('\n');
        out.push_str(prefix);
        out.push_str(body);
    }
    // Retry a cut entry only if a larger page can show more of it.
    // `before` is exclusive, so include that entry by adding one.
    let retry = cut && (!whole || limit < UNREAD_LIMIT_BYTES);
    let left = candidates.count() + usize::from(retry);
    let reach = oldest + u64::from(retry);
    if left > 0 {
        out.push_str(&if whole {
            format!("\n- …{left} more, whole: call `unread` with before={reach} for the next page")
        } else {
            format!("\n- …{left} more, whole: the `unread` tool pages back from before={reach}")
        });
    }
    if cut && !retry {
        out.push_str(&format!(
            "\n- …the first entry is over the {UNREAD_LIMIT_BYTES}-byte page ceiling and is shown cut"
        ));
    }
    Some(out)
}

fn prepend_delta(prompt: &mut Prompt, mut delta: String) {
    delta.push_str("\n\n");
    delta.push_str(&prompt.text);
    let original = std::mem::replace(&mut prompt.text, delta);
    prompt.shown.get_or_insert(original);
}

#[cfg(test)]
mod tests {
    use super::*;
    // The summary is model context. Recall keeps the person’s original line.
    #[test]
    fn a_prepended_delta_leaves_the_persons_words_as_shown() {
        let mut ask = agent::session::Prompt {
            text: "改成 3.2.0".into(),
            ..agent::session::Prompt::default()
        };
        prepend_delta(&mut ask, "Recent team messages: - [pi] ok".into());
        assert!(ask.text.starts_with("Recent team messages"));
        assert_eq!(ask.shown_text(), "改成 3.2.0");

        // One the wire already presents keeps the label it was given.
        let mut relayed = agent::session::Prompt {
            text: "do it".into(),
            shown: Some("@coder asked for it".into()),
            ..agent::session::Prompt::default()
        };
        prepend_delta(&mut relayed, "Recent team messages: - [pi] ok".into());
        assert_eq!(relayed.shown_text(), "@coder asked for it");
    }

    #[test]
    fn accepting_a_delivery_advances_only_through_its_snapshot() {
        let mut team = Team::new();
        team.push(
            TeamSender::User,
            None,
            TeamKind::Message,
            "Let's add auth".into(),
            None,
        );
        team.push(
            TeamSender::Member {
                role: None,
                session: "front".into(),
            },
            None,
            TeamKind::Message,
            "Checking login.rs first".into(),
            None,
        );
        let delta = team.unseen_for("coder-1").expect("coder sees team history");
        assert!(delta.contains("[You] Let's add auth"), "{delta}");
        assert!(delta.contains("[pi] Checking login.rs first"), "{delta}");
        let delivery = team.delivery("coder-1", None);
        assert_eq!(team.seen("coder-1"), 0);
        delivery.accept("coder-1", &mut Prompt::default());
        assert!(
            team.unseen_for("coder-1").is_none(),
            "cursor advanced idempotently"
        );

        team.started(17, "coder-1", Some("coder".into()));
        team.push(
            TeamSender::Member {
                role: Some("qa".into()),
                session: "qa".into(),
            },
            None,
            TeamKind::Message,
            "new finding".into(),
            None,
        );
        team.apply(Event::Finished {
            request: 17,
            ended: &Ended::Done,
            text: "Done implementing".into(),
            tools: None,
        });
        let delta = team.unseen_for("coder-1").unwrap();
        assert!(delta.contains("new finding"));
        assert!(!delta.contains("Done implementing"));
        let front_delta = team
            .unseen_for("front")
            .expect("the front session sees the reply");
        assert!(
            front_delta.contains("[@coder] Done implementing"),
            "{front_delta}"
        );
    }

    #[test]
    fn full_unseen_keeps_each_entry_whole_and_preview_points_at_it() {
        let mut team = Team::new();
        team.push(
            TeamSender::Member {
                role: Some("reviewer".into()),
                session: "reviewer-1".into(),
            },
            None,
            TeamKind::Message,
            "## Findings\n\n1. the delta clips\n2. this one is whole\n".into(),
            None,
        );
        let full = team
            .unread_page("front", None, UNREAD_LIMIT_BYTES)
            .expect("the front session sees it");
        assert!(full.starts_with("Unread team messages:"), "{full}");
        assert!(
            full.contains("1. the delta clips\n  2. this one is whole"),
            "{full}"
        );
        assert!(!full.contains("truncated"), "{full}");

        let preview = team.unseen_for("front").expect("preview exists");
        assert!(preview.contains("Recent team messages"), "{preview}");
        assert_eq!(
            preview.lines().count(),
            2,
            "header plus one clipped line: {preview}"
        );
    }

    #[test]
    fn unseen_budget_is_bytes_and_cuts_the_first_entry_to_fit() {
        let mut team = Team::new();
        let long = format!("head {}", "字".repeat(6000));
        team.push(
            TeamSender::Member {
                role: Some("coder".into()),
                session: "coder-1".into(),
            },
            None,
            TeamKind::Message,
            long.clone(),
            None,
        );

        let preview = team.unseen_for("front").expect("preview exists");
        assert!(
            preview.len() < DELTA_LIMIT_BYTES + 200,
            "{} bytes",
            preview.len()
        );
        assert!(
            preview.contains("1 more, whole: the `unread` tool pages back from before="),
            "{preview}"
        );
        assert!(preview.contains("head 字字字"), "{preview}");

        let full = team
            .unread_page("front", None, UNREAD_LIMIT_BYTES)
            .expect("unread exists");
        assert!(
            full.contains(&long),
            "whole under the unread budget: {full}"
        );
        assert!(!full.contains("dropped"), "{full}");
    }

    #[test]
    fn a_page_names_the_before_that_reaches_the_next_one() {
        let mut team = Team::new();
        for n in 1..=5 {
            team.push(
                TeamSender::User,
                None,
                TeamKind::Message,
                format!("m{n}"),
                None,
            );
        }

        let first = team.unread_page("front", None, 24).expect("a page");
        assert!(first.contains("- [You] m4\n- [You] m5"), "{first}");
        assert!(first.contains("3 more, whole"), "{first}");
        assert!(first.contains("before=4"), "{first}");

        // The wake passes the cursor over it; only the `before` reaches back.
        team.delivery("front", None)
            .accept("front", &mut Prompt::default());
        assert!(
            team.unread_page("front", None, 24).is_none(),
            "nothing unread once the cursor passed"
        );

        let second = team
            .unread_page("front", Some(4), 24)
            .expect("an older page");
        assert!(second.contains("- [You] m2\n- [You] m3"), "{second}");
        assert!(second.contains("1 more, whole"), "{second}");

        let third = team
            .unread_page("front", Some(2), 24)
            .expect("the last page");
        assert!(third.contains("- [You] m1"), "{third}");
        assert!(
            !third.contains("more, whole"),
            "nothing left behind: {third}"
        );
        assert!(
            team.unread_page("front", Some(1), 24).is_none(),
            "past the oldest entry there is nothing to page to"
        );
    }

    #[test]
    fn a_cut_entry_is_counted_and_the_page_back_starts_at_it() {
        let mut team = Team::new();
        let long = format!("head {}", "字".repeat(6000));
        team.push(
            TeamSender::User,
            None,
            TeamKind::Message,
            "first".into(),
            None,
        );
        team.push(
            TeamSender::User,
            None,
            TeamKind::Message,
            long.clone(),
            None,
        );

        let preview = team.unseen_for("front").expect("preview exists");
        assert!(preview.contains("2 more, whole"), "{preview}");
        assert!(preview.contains("before=3"), "{preview}");

        let whole = team
            .unread_page("front", Some(3), UNREAD_LIMIT_BYTES)
            .expect("the page the preview named");
        assert!(
            whole.contains(&long),
            "the cut entry comes back whole: {whole}"
        );
        assert!(whole.contains("- [You] first"), "{whole}");

        team.push(
            TeamSender::User,
            None,
            TeamKind::Message,
            "x".repeat(UNREAD_LIMIT_BYTES),
            None,
        );
        let cut = team
            .unread_page("front", Some(4), UNREAD_LIMIT_BYTES)
            .unwrap();
        assert!(cut.contains("before=3") && !cut.contains("before=4"));
    }
}
