//! A request has two kinds of evidence. Credentials can also occur earlier
//! in the same request. A contextual match owns just its byte range.

use super::{Armed, Entry, Mask, next_candidate};
use crate::{LlmError, ModelSpec, Request, Result, secret};
use std::borrow::Cow;
use std::cell::LazyCell;
use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::sync::Arc;

struct Span {
    range: Range<usize>,
    name: Option<String>,
}

#[derive(Default)]
struct Discovery {
    persistent: Vec<secret::Found>,
    local: HashMap<usize, Vec<Span>>,
    values: HashSet<String>,
}

impl Discovery {
    fn scan(
        req: &Request,
        spec: &ModelSpec,
        known: &Mask,
        configured: &[String],
        echoes: &HashSet<String>,
    ) -> Option<Self> {
        let mut found = Self::default();
        let mut field = 0;
        let mut learned = HashSet::new();
        let mut needs_cover = false;
        req.visit_text(Some(spec), |text, name, history| {
            let index = field;
            field += 1;
            let tokens = LazyCell::new(|| known.token_spans(text));
            for hit in secret::findings(text, name, configured) {
                let value = &text[hit.range.clone()];
                if known.contains(value) || (hit.source.persistent() && learned.contains(value)) {
                    needs_cover = true;
                    continue;
                }
                if tokens
                    .iter()
                    .any(|span| span.start <= hit.range.start && hit.range.end <= span.end)
                {
                    continue;
                }
                needs_cover = true;
                if hit.source.persistent() {
                    learned.insert(value.to_owned());
                    found
                        .persistent
                        .push((hit.name.map(str::to_owned), value.to_owned()));
                } else {
                    if !found.values.contains(value) {
                        found.values.insert(value.to_owned());
                    }
                    found.local.entry(index).or_default().push(Span {
                        range: hit.range,
                        name: hit.name.map(str::to_owned),
                    });
                }
            }
            if history {
                for value in echoes {
                    for range in secret::occurrences(text, value) {
                        needs_cover = true;
                        found.values.insert(value.clone());
                        found
                            .local
                            .entry(index)
                            .or_default()
                            .push(Span { range, name: None });
                    }
                }
            }
            // A previous turn's credential may now appear without context.
            needs_cover = needs_cover || known_spans(text, known).next().is_some();
        });
        needs_cover.then_some(found)
    }
}

/// Only entries actually substituted in this call are available to its reply.
/// No session mapping is reachable from the returned stream.
pub(super) struct RequestMask {
    pub(super) request: Request,
    pub(super) issued: Arc<Mask>,
}

impl RequestMask {
    pub(super) fn prepare(
        req: &Request,
        spec: &ModelSpec,
        armed: &Armed,
        configured: &[String],
    ) -> Result<Option<Self>> {
        let session = req.session_id.as_deref().unwrap_or_default();
        let echoes = req.restorations.snapshot();
        let Some(current) = armed.current_for(session) else {
            let mut needs_key = false;
            req.visit_text(Some(spec), |text, name, history| {
                needs_key = needs_key
                    || secret::findings(text, name, configured).next().is_some()
                    || (history
                        && echoes
                            .iter()
                            .any(|value| secret::occurrences(text, value).next().is_some()));
            });
            return if needs_key {
                Err(LlmError::Config(
                    "cannot send credentials without a masking key".into(),
                ))
            } else {
                Ok(None)
            };
        };
        let Some(Discovery {
            persistent,
            mut local,
            values,
        }) = Discovery::scan(req, spec, &current, configured, &echoes)
        else {
            return Ok(None);
        };
        let known = if persistent.is_empty() {
            current
        } else {
            armed
                .absorb_for(session, persistent, &values)?
                .ok_or_else(|| {
                    LlmError::Config("credential masking was disabled during a request".into())
                })?
        };
        let mut pending: HashSet<_> = values.iter().map(String::as_str).collect();
        for entry in &known.entries {
            pending.insert(entry.value.as_str());
            pending.insert(entry.token.as_str());
        }
        let mut issued = Mask::new(known.key);
        issued.restorations = Some(req.restorations.clone());
        let mut request = req.clone();
        let mut field = 0;
        let mut failure = None;
        request.rewrite_text(Some(spec), |text| {
            let spans = local.remove(&field).unwrap_or_default();
            field += 1;
            if failure.is_some() {
                return Cow::Borrowed(text);
            }
            match cover_field(text, spans, &known, &mut issued, &pending) {
                Ok(out) => out,
                Err(err) => {
                    failure = Some(err);
                    Cow::Borrowed(text)
                }
            }
        });
        if let Some(err) = failure {
            return Err(err);
        }
        debug_assert!(local.is_empty());
        Ok((!issued.is_empty()).then(|| Self {
            request,
            issued: Arc::new(issued),
        }))
    }
}

fn known_spans(text: &str, known: &Mask) -> impl Iterator<Item = Span> {
    let mut from = 0;
    std::iter::from_fn(move || {
        if known.is_empty() {
            return None;
        }
        while let Some(start) = next_candidate(text, from, &known.value_buckets) {
            from = start + 1;
            if let Some(entry) = known.longest_at(text, &known.value_buckets, start, |e| &e.value) {
                let range = start..start + entry.value.len();
                if entry.value.chars().nth(5).is_none() && !secret::whole_word(text, range.clone())
                {
                    continue;
                }
                return Some(Span { range, name: None });
            }
        }
        None
    })
}

fn cover_field<'a>(
    text: &'a str,
    mut spans: Vec<Span>,
    known: &Mask,
    issued: &mut Mask,
    pending: &HashSet<&str>,
) -> Result<Cow<'a, str>> {
    spans.extend(known_spans(text, known));
    if spans.is_empty() {
        return Ok(Cow::Borrowed(text));
    }

    // Cover the union even for partially overlapping credentials. Adjacent
    // values keep their individual tokens.
    spans.sort_by_key(|span| span.range.start);
    let mut spans = spans.into_iter().peekable();
    let mut out = String::with_capacity(text.len());
    let mut copied = 0;
    while let Some(Span { mut range, name }) = spans.next() {
        while let Some(next) = spans.next_if(|next| next.range.start < range.end) {
            range.end = range.end.max(next.range.end);
        }
        let value = &text[range.clone()];
        let entry = if let Some(entry) = issued.entry(value) {
            entry
        } else {
            if let Some(entry) = known.entry(value) {
                issued.push(Entry {
                    hits: Arc::default(),
                    ..entry.clone()
                });
            } else {
                issued.insert(name.as_deref(), value, pending)?;
            }
            issued.entries.last().expect("a token was allocated")
        };
        out.push_str(&text[copied..range.start]);
        out.push_str(&entry.token);
        entry
            .hits
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        copied = range.end;
    }
    out.push_str(&text[copied..]);
    Ok(Cow::Owned(out))
}
