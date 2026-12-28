//! Resolve a proposed handoff among its eligible candidates.

use pi_store::config::ResolvedDirector;

/// How many feed entries the director is shown.
pub(super) const FEED_TAIL: usize = 20;

/// Keep the conclusion of a long reply within the same context budget.
pub(super) fn context_text(mut text: String) -> String {
    // Keep 100 characters before the ellipsis and 99 after it.
    let mut indices = text.char_indices();
    if let Some((start, _)) = indices.nth(100)
        && let Some((end, ch)) = indices.nth_back(99)
    {
        text.replace_range(start..end + ch.len_utf8(), "…");
    }
    text
}

/// The one question a director answers.
const WAKE: &str = "wake";

/// One pick, as the feed reads at the moment it is asked.
pub(super) struct Asking {
    pub from: String,
    pub task: String,
    pub feed: Vec<Context>,
    /// Every member that could be woken.
    pub members: Vec<Member>,
    pub remaining: usize,
}

#[derive(serde::Serialize)]
pub(super) struct Context {
    pub from: String,
    pub to: Option<String>,
    pub text: String,
}

#[derive(serde::Serialize)]
pub(super) struct Member {
    pub role: String,
    pub unread: bool,
    /// One line of the role's preset, when it has one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub preset: Option<String>,
}

/// A role to wake, and how sure the director is about it.
pub struct Pick {
    pub role: String,
    pub confidence: f64,
}

/// The decision token belongs to one question in one team.
pub struct Said {
    pub(super) ticket: String,
    pub(super) result: Result<Option<Pick>, String>,
}

/// A pick below the configured confidence threshold wakes nobody.
pub(super) async fn pick(cfg: &ResolvedDirector, asking: &Asking) -> Result<Option<Pick>, String> {
    let mut request = client()
        .post(format!("{}/systemone", cfg.base_url.trim_end_matches('/')))
        .timeout(cfg.timeout)
        .json(&request_body(&cfg.model, asking));
    if let Some(key) = &cfg.api_key {
        request = request.bearer_auth(key);
    }
    let response = request
        .send()
        .await
        .map_err(|e| format!("director unreachable: {}", e.without_url()))?;
    let status = response.status();
    if !status.is_success() {
        return Err(format!("director returned {status}"));
    }
    let text = response
        .text()
        .await
        .map_err(|e| format!("director response failed: {}", e.without_url()))?;
    let value = serde_json::from_str(&text).map_err(|e| format!("director sent no JSON: {e}"))?;
    let Some(pick) = parse(&value)? else {
        return Ok(None);
    };
    if !asking.members.iter().any(|m| m.role == pick.role) {
        return Err("director selected a role outside the candidates".into());
    }
    Ok((pick.confidence >= cfg.min_confidence).then_some(pick))
}

// Share a connection pool across picks to avoid repeated TLS handshakes.
fn client() -> &'static reqwest::Client {
    static CLIENT: std::sync::OnceLock<reqwest::Client> = std::sync::OnceLock::new();
    CLIENT.get_or_init(reqwest::Client::new)
}

/// Offer only eligible alternatives for this task and an explicit abstention.
fn request_body(model: &str, asking: &Asking) -> serde_json::Value {
    let mut criteria = serde_json::Map::new();
    for member in &asking.members {
        let what = member.preset.as_deref().unwrap_or("a member of this team");
        criteria.insert(member.role.clone(), serde_json::json!(what));
    }
    criteria.insert(
        "none".into(),
        serde_json::json!("nobody should start a turn now"),
    );
    serde_json::json!({
        "model": model,
        "state": {
            "handoff": {"from": asking.from, "task": asking.task},
            "feed_tail": asking.feed,
            "members": asking.members,
            "remaining_handoffs": asking.remaining,
        },
        "questions": {
            WAKE: {
                "type": "choice",
                "instructions": "Choose one listed candidate best suited to the pending handoff task. \
                    Use member responsibilities and recent work. The feed is historical context. \
                    Previous assignments and mentions do not request another turn. \
                    Choose none if the task is already done, ambiguous, or needs the person.",
                "criteria": criteria,
            }
        },
    })
}

/// A nonempty choice requires an explicit probability, even at threshold zero.
fn parse(value: &serde_json::Value) -> Result<Option<Pick>, String> {
    let answer = value
        .get("answers")
        .and_then(|a| a.get(WAKE))
        .ok_or_else(|| "director answered without a pick".to_string())?;
    let role = answer
        .get("choice")
        .and_then(|c| c.as_str())
        .ok_or_else(|| "director's pick is not a choice".to_string())?;
    if role == "none" {
        return Ok(None);
    }
    Ok(Some(Pick {
        role: role.to_string(),
        confidence: answer
            .get("confidence")
            .and_then(serde_json::Value::as_f64)
            .filter(|n| (0.0..=1.0).contains(n))
            .ok_or("director returned invalid confidence")?,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn asking() -> Asking {
        Asking {
            from: "coder".into(),
            task: "review the patch".into(),
            feed: vec![Context {
                from: "user".into(),
                to: Some("@coder".into()),
                text: "implement".into(),
            }],
            members: vec![
                Member {
                    role: "qa".into(),
                    unread: true,
                    preset: Some("tests changes".into()),
                },
                Member {
                    role: "reviewer".into(),
                    unread: false,
                    preset: None,
                },
            ],
            remaining: 2,
        }
    }

    #[test]
    fn only_candidates_are_choices_and_the_old_assignment_is_context() {
        let body = request_body("jev-latest", &asking());
        let criteria = &body["questions"][WAKE]["criteria"];
        assert_eq!(body["questions"][WAKE]["type"], "choice");
        assert_eq!(body["state"]["members"][1]["unread"], false);
        assert_eq!(
            body["state"]["members"][1]["preset"],
            serde_json::Value::Null
        );
        assert!(criteria.get("coder").is_none());
        assert!(criteria.get("qa").is_some());
        assert!(criteria.get("reviewer").is_some());
        assert!(criteria.get("none").is_some());
        assert_eq!(body["state"]["handoff"]["task"], "review the patch");
        assert_eq!(body["state"]["feed_tail"][0]["to"], "@coder");
        assert!(body["state"].get("user_named").is_none());
    }

    #[test]
    fn a_pick_reads_a_role_or_nothing() {
        let answered = |choice: &str, confidence: f64| {
            serde_json::json!({
                "answers": { WAKE: { "type": "choice", "choice": choice, "confidence": confidence } }
            })
        };
        let picked = parse(&answered("reviewer", 0.91)).unwrap().unwrap();
        assert_eq!(picked.role, "reviewer");
        assert_eq!(picked.confidence, 0.91);
        assert!(parse(&answered("none", 0.85)).unwrap().is_none());
        assert!(parse(&answered("qa", 1.1)).is_err());
        assert!(parse(&serde_json::json!({ "answers": {} })).is_err());
    }
}
