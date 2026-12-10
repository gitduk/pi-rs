//! What the loop reaches the outside world through: the transport it sends on,
//! the gate it asks before a call, where a finished child run's work goes, what
//! shrinks a transcript that outgrows the window, and the lines said to a run
//! already working.

pub use llm::transport::Transport;

use crate::Report;
use crate::event::Reporter;
use crate::session::Session;
use async_trait::async_trait;
use llm::message::Message;
use llm::model::ModelSpec;
use llm::stream::Usage;
use serde_json::Value;
use tool::Tier;

/// Messages to read between model requests. Taking one transfers ownership;
/// callers keep unconsumed messages when a run ends.
pub trait Input: Send + Sync {
    fn take(&self) -> Option<crate::session::Prompt>;

    /// Retain a complete boundary before execution proceeds to external effects.
    fn checkpoint(&self, _session: &Session) -> futures::future::BoxFuture<'_, Result<(), String>> {
        Box::pin(async { Ok(()) })
    }

    /// Register a model call before its executor can run.
    fn tool_request(
        &self,
        _call: &llm::message::ToolCall,
        _kind: message::ModelRequest,
        _body: Vec<message::Block>,
    ) -> Result<Option<std::sync::Arc<message::Message>>, String> {
        Ok(None)
    }

    /// Deliver the complete result after it has been retained in native history.
    fn tool_response(&self, _result: &llm::message::ToolResult) -> Result<(), String> {
        Ok(())
    }

    /// User results accepted independently of an executing capability future.
    fn completed_calls(&self) -> Result<Vec<llm::message::ToolResult>, String> {
        Ok(vec![])
    }

    /// Seal unanswered user requests before native cancellation closes open calls.
    fn settle_calls(
        &self,
        _status: message::Status,
    ) -> Result<Vec<llm::message::ToolResult>, String> {
        Ok(vec![])
    }

    /// A note for the model, filed only on the way to a request so none sits
    /// unread at the end of a run.
    fn note(&self) -> Option<Note> {
        None
    }
}

/// Machine prose for the model, filed as the transcript's note.
pub struct Note {
    pub text: String,
    /// Whoever draws has shown it already: filed without being said again.
    pub shown: bool,
}

impl<F> Input for F
where
    F: Fn() -> Option<crate::session::Prompt> + Send + Sync,
{
    fn take(&self) -> Option<crate::session::Prompt> {
        self()
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Decision {
    Allow,
    // The model reads this and can pick another route; a denial is a result,
    // not the end of the turn.
    Deny(String),
}

/// Gate consulted before every call. Implementations may prompt, consult a
/// policy file, or decide statically.
pub trait Approver: Send + Sync {
    fn approve(&self, name: &str, tier: Tier, args: &Value) -> Decision;
}

/// Where a finished child run's work goes.
///
/// This layer says what it needs and the surface provides it; what a child
/// spent travels back on the tool result instead.
pub trait Archive: Send + Sync {
    /// One writer owns the archive state for the lifetime of a child run.
    fn open(&self, parent: &str, id: &str, model: &str) -> Box<dyn ArchiveWriter + '_>;
}

pub trait ArchiveWriter: Send + Sync {
    /// Retain an intermediate child boundary before tools execute.
    fn checkpoint(&self, _session: &Session) -> futures::future::BoxFuture<'_, Result<(), String>> {
        Box::pin(async { Ok(()) })
    }

    /// Await the final save, including interrupted runs, and report any failure.
    fn finish(&self, session: Session) -> futures::future::BoxFuture<'_, Result<(), String>>;
}

/// What a pass of the compactor left: what to send next, whether the transcript
/// is not what it was, and what the summary cost.
pub struct Fitted {
    pub context: Vec<Message>,
    pub changed: bool,
    /// Tokens, not money: what they cost is the surface's arithmetic.
    pub spent: Usage,
}

/// Who pays for a turn: the model doing the work, and the wire it goes out on.
///
/// Handed to the compactor rather than kept, because a summary is a model
/// call too — a spec held from startup would send it to the endpoint and key
/// a mid-session model switch already left behind.
#[derive(Clone, Copy)]
pub struct Working<'a> {
    pub wire: llm::meter::Metered<'a>,
    pub spec: &'a ModelSpec,
    /// The prompt the run's brief writes summaries under.
    pub summarize: &'a str,
    /// How a summary call that hits a passing fault is retried; `None` tries
    /// it once.
    pub retry: Option<&'a crate::Retry>,
    /// The conversation the summary call belongs to, as the turn's own does.
    pub session_id: Option<&'a str>,
}

/// What a transcript is shrunk by when it outgrows the window.
///
/// The loop measures and asks; the implementation decides what goes. Every
/// method defaults to touching nothing — a real contract, not a convenience,
/// since the loop only ever needs the budget met — so [`Untouched`] qualifies.
#[async_trait]
pub trait Compactor: Send + Sync {
    /// Fit `session` into `budget` tokens if it is over, reporting on
    /// `reporter` what went. `urgent` is a provider that has already refused the request:
    /// holding the working tail back is a preference, fitting is not.
    async fn compact(
        &self,
        session: &mut Session,
        run: Working<'_>,
        budget: usize,
        urgent: bool,
        reporter: &Reporter,
    ) -> Fitted {
        let _ = (run, budget, urgent, reporter);
        Fitted {
            context: session.context(),
            changed: false,
            spent: Usage::default(),
        }
    }

    /// The wire and the model a side question of the session's is asked on,
    /// when this compactor holds a model of its own for that kind of prose.
    fn writer(&self) -> Option<(&dyn Transport, &ModelSpec)> {
        None
    }

    /// Shrink it now, at the user's word rather than the window's: no budget is
    /// asked of it, and `focus` is what the person wants kept. Reports on
    /// `reporter` what went, as the automatic pass does.
    async fn compact_now(
        &self,
        session: &mut Session,
        run: Working<'_>,
        budget: usize,
        focus: Option<&str>,
        reporter: &Reporter,
    ) -> Option<Report> {
        let _ = (session, run, budget, focus, reporter);
        None
    }

    /// How much of the end the compactor leaves alone, against a window of
    /// `budget` tokens. The surface says so to whoever asked for a compaction.
    fn kept_tokens(&self, budget: usize) -> usize {
        let _ = budget;
        0
    }
}

/// A compactor with nothing to compact with: every method is the trait's own
/// default, so it is the identity by construction. It is what a run with none
/// installed — a test, or one that never outgrows its window — goes on.
pub struct Untouched;

#[async_trait]
impl Compactor for Untouched {}
