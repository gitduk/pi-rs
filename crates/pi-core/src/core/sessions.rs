//! Every checkout open in this run, and which of them is in front.
//!
//! One value rather than a list and a separate index: the front is a position
//! in that list, and apart they can disagree — a removal that moved one and not
//! the other left the next turn in somebody else's session.

use super::session::Session;

pub struct Sessions {
    open: Vec<Session>,
    front: usize,
}

impl Sessions {
    /// A run that starts in `session`, which is in front.
    pub fn of(session: Session) -> Self {
        Self {
            open: vec![session],
            front: 0,
        }
    }

    /// The sessions, in the order they were opened.
    pub fn all(&self) -> &[Session] {
        &self.open
    }

    /// The same, mutable; a slice cannot reorder, add or drop one.
    pub fn all_mut(&mut self) -> &mut [Session] {
        &mut self.open
    }

    /// Where the front session stands in `all`.
    pub fn front(&self) -> usize {
        self.front
    }

    /// The session in front: what a surface shows and a typed line answers to.
    pub fn ahead(&self) -> &Session {
        &self.open[self.front]
    }

    pub fn ahead_mut(&mut self) -> &mut Session {
        &mut self.open[self.front]
    }

    /// The session at `at`, for a position from `front`, `position_of` or `all`.
    pub fn at(&self, at: usize) -> &Session {
        &self.open[at]
    }

    pub fn at_mut(&mut self, at: usize) -> &mut Session {
        &mut self.open[at]
    }

    /// Where the session `token` names sits now; `None` once it is gone.
    pub fn position_of(&self, token: u64) -> Option<usize> {
        self.open
            .iter()
            .position(|session| session.token() == token)
    }

    /// Add a session behind the others, leaving the front where it was.
    pub fn push(&mut self, session: Session) -> usize {
        self.open.push(session);
        self.open.len() - 1
    }

    /// Add a session and put it in front: what opening a checkout does.
    pub fn push_ahead(&mut self, session: Session) {
        let at = self.push(session);
        self.front = at;
    }

    /// Put a session at `at`, moving the front down with it when it lands ahead
    /// of the one in front.
    pub fn insert(&mut self, at: usize, session: Session) {
        self.open.insert(at, session);
        if at <= self.front {
            self.front += 1;
        }
    }

    /// Put the session at `at` in front.
    pub fn show(&mut self, at: usize) {
        self.front = at;
    }

    /// Reorder around the session `front`, which stays in front: a restart brings
    /// the checkouts back in one order and the front one back to the same place.
    pub fn sort_keeping<K: Ord>(&mut self, front: u64, mut key: impl FnMut(&Session) -> K) {
        self.open.sort_by_cached_key(|session| key(session));
        self.front = self.position_of(front).unwrap_or(0);
    }

    /// Take a session out by its token, and answer it so the caller can say what
    /// went with it.
    ///
    /// The front session stays: a run always has one in front, and `ahead()` names
    /// it. A token that is gone, or that is in front, answers `None`.
    pub fn take(&mut self, token: u64) -> Option<Session> {
        let at = self.position_of(token)?;
        if at == self.front {
            return None;
        }
        let session = self.open.remove(at);
        // Only the positions after it moved; the front keeps naming the session
        // it named.
        if at < self.front {
            self.front -= 1;
        }
        Some(session)
    }
}

impl core::ops::Deref for Sessions {
    type Target = [Session];

    fn deref(&self) -> &[Session] {
        &self.open
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::tests::a_session;

    /// Three sessions, the middle one in front — the shape a removal has to keep
    /// straight.
    fn three() -> (Sessions, [u64; 3]) {
        let mut sessions = Sessions::of(a_session("first"));
        let a = sessions.ahead().token();
        let b = sessions.push(a_session("second"));
        let b = sessions.at(b).token();
        let c = sessions.push(a_session("third"));
        let c = sessions.at(c).token();
        sessions.show(1);
        (sessions, [a, b, c])
    }

    #[test]
    fn the_front_keeps_naming_the_session_it_named() {
        let (mut sessions, [a, b, c]) = three();
        // One taken out ahead of it: the front moves down with the session that
        // went, and names the same session it named.
        sessions.take(a).expect("the first session goes");
        assert_eq!(sessions.ahead().token(), b);
        assert_eq!(sessions.front(), 0);
        // One taken out behind it: the front does not move at all.
        sessions.take(c).expect("the last session goes");
        assert_eq!(sessions.ahead().token(), b);
        assert_eq!(sessions.front(), 0);
        assert_eq!(sessions.all().len(), 1);
    }

    #[test]
    fn the_session_in_front_is_never_taken_out() {
        let (mut sessions, [_, b, _]) = three();
        assert!(sessions.take(b).is_none(), "the front session went");
        assert_eq!(sessions.all().len(), 3);
    }

    #[test]
    fn a_token_that_is_gone_answers_none() {
        let (mut sessions, [a, _, _]) = three();
        sessions.take(a).expect("the first session goes");
        assert!(
            sessions.take(a).is_none(),
            "a gone token was taken out twice"
        );
        assert!(sessions.take(0).is_none(), "a token no session holds");
    }

    #[test]
    fn a_reorder_keeps_the_front_session_in_front() {
        let (mut sessions, [_, b, _]) = three();
        let before = sessions.all().len();
        sessions.sort_keeping(b, |session| std::cmp::Reverse(session.token()));
        assert_eq!(sessions.ahead().token(), b);
        assert_eq!(sessions.all().len(), before);
    }
}
