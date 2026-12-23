//! A reply can use a placeholder without the label that originally identified
//! the value. Keep the locations needed to recognize those echoes on replay.

use std::collections::HashSet;
use std::sync::{Arc, PoisonError, RwLock};

use crate::{AssistantContent, secret};

/// Byte offsets in one text field of the archived answer. No duplicate value.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct RestoredRange {
    field: usize,
    start: usize,
    end: usize,
}

/// Archived content whose text fields can carry a restored value.
#[derive(Clone, Copy)]
pub enum ReplayText<'a> {
    Answer(&'a [AssistantContent]),
    Text(&'a str),
}

impl ReplayText<'_> {
    fn fields(self, mut visit: impl FnMut(usize, &str)) {
        match self {
            Self::Text(text) => visit(0, text),
            Self::Answer(blocks) => {
                let mut field = 0;
                for block in blocks {
                    block.visit_text(|text| {
                        visit(field, text);
                        field += 1;
                    });
                }
            }
        }
    }

    /// Reject stale field numbers, invalid byte boundaries and empty ranges.
    pub fn valid(self, ranges: &[RestoredRange]) -> bool {
        self.visit_ranges(ranges, |_| {})
    }

    fn visit_ranges(self, ranges: &[RestoredRange], mut take: impl FnMut(&str)) -> bool {
        if ranges.is_empty() {
            return true;
        }
        let mut pending = ranges.iter().peekable();
        let mut count = 0;
        self.fields(|field, text| {
            while let Some(range) = pending.next_if(|r| r.field == field) {
                if let Some(value) = text.get(range.start..range.end)
                    && !value.is_empty()
                {
                    take(value);
                    count += 1;
                }
            }
        });
        count == ranges.len()
    }
}

/// Shared by calls in one conversation. Only restored values are remembered,
/// never a mapping that could authorize a replacement in a later response.
#[derive(Clone, Default)]
pub struct Restorations {
    values: Arc<RwLock<Arc<HashSet<String>>>>,
    history: Option<fn(&str) -> bool>,
}

impl std::fmt::Debug for Restorations {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Restorations").finish_non_exhaustive()
    }
}

impl Restorations {
    /// Remove credential spans when sharing text without a reply channel.
    /// Detect them on the complete text before any clipping or reformatting.
    pub fn redact(&self, text: &str, keys: &[String]) -> String {
        let mut ranges: Vec<_> = secret::findings(text, None, keys)
            .map(|hit| hit.range)
            .collect();
        for value in self.snapshot().iter() {
            ranges.extend(secret::occurrences(text, value));
        }
        ranges.sort_unstable_by_key(|r| r.start);
        let mut out = String::new();
        let mut at = 0;
        for range in ranges {
            if range.start >= at {
                out.push_str(&text[at..range.start]);
                out.push_str("[redacted]");
            }
            at = at.max(range.end);
        }
        out.push_str(&text[at..]);
        out
    }

    /// Some callers present a rendered history as a user text block.
    pub fn with_history(mut self, is_history: fn(&str) -> bool) -> Self {
        self.history = Some(is_history);
        self
    }

    pub(crate) fn is_history(&self, text: &str) -> bool {
        self.history.is_some_and(|matches| matches(text))
    }

    pub(super) fn remember(&self, value: &str) {
        let mut values = self.values.write().unwrap_or_else(PoisonError::into_inner);
        if !values.contains(value) {
            Arc::make_mut(&mut values).insert(value.to_owned());
        }
    }

    pub(super) fn snapshot(&self) -> Arc<HashSet<String>> {
        Arc::clone(&self.values.read().unwrap_or_else(PoisonError::into_inner))
    }

    /// One occurrence per distinct value is sufficient to reconstruct the set.
    pub fn locations(&self, source: ReplayText<'_>) -> Vec<RestoredRange> {
        let values = self.snapshot();
        let mut remaining: Vec<_> = values.iter().collect();
        let mut ranges = Vec::new();
        if !remaining.is_empty() {
            source.fields(|field, text| {
                remaining.retain(|value| {
                    let Some(range) = secret::occurrences(text, value).next() else {
                        return true;
                    };
                    ranges.push(RestoredRange {
                        field,
                        start: range.start,
                        end: range.end,
                    });
                    false
                });
            });
            ranges.sort_unstable_by_key(|r| (r.field, r.start, r.end));
        }
        ranges
    }

    pub fn recover(&self, source: ReplayText<'_>, ranges: &[RestoredRange]) {
        source.visit_ranges(ranges, |value| self.remember(value));
    }
}
