//! The team's director: an out-of-band model that picks which member starts
//! the next turn, so the team keeps moving without the person naming anyone.

use pi_store::config::ResolvedDirector;

/// How many feed entries the director is shown.
pub(super) const FEED_TAIL: usize = 20;

/// The one question a director answers.
const WAKE: &str = "wake";

/// One pick, as the feed reads at the moment it is asked.
pub(crate) struct Asking {
    /// The tail of the feed, oldest first: who said it, and what.
    pub feed: Vec<(String, String)>,
    /// Every member that could be woken.
    pub members: Vec<Member>,
    /// The role the person addressed by name in their last line, if any.
    pub named: Option<String>,
}

pub(crate) struct Member {
    pub role: String,
    pub idle: bool,
    /// One line of the role's preset, when it has one.
    pub preset: Option<String>,
}

/// A role to wake, and how sure the director is about it.
pub struct Pick {
    pub role: String,
    pub confidence: f64,
}

/// What a pick came back with, on its way to the loop that can wake someone.
pub struct Said {
    /// The feed as the pick saw it; a team that moved on since is not woken.
    pub seen: u64,
    pub result: Result<Option<Pick>, String>,
}

/// The team's director as one run holds it: where a pick reports back, and
/// how far the chain of its own wakes has gone.
#[derive(Default)]
pub struct Direction {
    /// `None` while no surface serves picks: no call is ever asked for.
    pub reports: Option<tokio::sync::mpsc::UnboundedSender<Said>>,
    /// Director wakes since the person last spoke: the team's own hop budget.
    pub(crate) hops: usize,
    /// The member picked last, and how many picks in a row named it.
    pub(crate) streak: (String, usize),
    /// Members the person stopped: out of the pick until they speak again.
    pub(crate) stopped: std::collections::HashSet<String>,
}

pub(crate) struct Director {
    cfg: ResolvedDirector,
}

impl Director {
    pub(crate) fn new(cfg: ResolvedDirector) -> Self {
        Self { cfg }
    }

    /// One call. `None` is the director picking nobody — a pick below its own
    /// confidence is one: waking the wrong member costs a whole model turn.
    pub(crate) async fn pick(&self, asking: &Asking) -> Result<Option<Pick>, String> {
        let body = request_body(&self.cfg.model, asking);
        let mut request = client()
            .post(format!(
                "{}/systemone",
                self.cfg.base_url.trim_end_matches('/')
            ))
            .timeout(self.cfg.timeout)
            .json(&body);
        if let Some(key) = &self.cfg.api_key {
            request = request.header("Authorization", format!("Bearer {key}"));
        }
        let response = request
            .send()
            .await
            .map_err(|e| format!("director unreachable: {e}"))?;
        let status = response.status();
        let text = response.text().await.unwrap_or_default();
        if !status.is_success() {
            let line: String = text.lines().next().unwrap_or_default().into();
            return Err(format!("director {}: {line}", status.as_u16()));
        }
        let value: serde_json::Value =
            serde_json::from_str(&text).map_err(|e| format!("director sent no JSON: {e}"))?;
        let pick = parse(&value)?;
        Ok(pick.filter(|p| p.confidence >= self.cfg.min_confidence))
    }
}

// One connection pool for every pick: a client per call would pay a TLS
// handshake each time, on a call that already has a 2s budget.
fn client() -> &'static reqwest::Client {
    static CLIENT: std::sync::OnceLock<reqwest::Client> = std::sync::OnceLock::new();
    CLIENT.get_or_init(reqwest::Client::new)
}

/// The judgement a pick is asked for: one choice, every idle member and
/// `none`, so the answer is a name or nothing at all.
fn request_body(model: &str, asking: &Asking) -> serde_json::Value {
    let feed: Vec<serde_json::Value> = asking
        .feed
        .iter()
        .map(|(who, text)| serde_json::json!({ "from": who, "text": text }))
        .collect();
    let members: Vec<serde_json::Value> = asking
        .members
        .iter()
        .map(|m| {
            let mut said = serde_json::json!({
                "role": m.role,
                "status": if m.idle { "idle" } else { "busy" },
            });
            if let Some(preset) = &m.preset {
                said["preset"] = serde_json::json!(preset);
            }
            said
        })
        .collect();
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
            "feed_tail": feed,
            "members": members,
            "user_named": asking.named,
        },
        "questions": {
            WAKE: {
                "type": "choice",
                "instructions": "Which member should start the next team turn now? \
                                 Pick exactly one role, or none. A member the last \
                                 message names by @role is that answer. A member \
                                 already busy is no answer; pick none when the work \
                                 can wait.",
                "criteria": criteria,
            }
        },
    })
}

/// The answer as a pick: `none` and any name the team does not have read as
/// nobody, so a misheard role never wakes a stranger.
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
            .unwrap_or(0.0),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn asking() -> Asking {
        Asking {
            feed: vec![("coder".into(), "改完了，等你复核".into())],
            members: vec![
                Member {
                    role: "coder".into(),
                    idle: true,
                    preset: Some("writes code".into()),
                },
                Member {
                    role: "reviewer".into(),
                    idle: false,
                    preset: None,
                },
            ],
            named: Some("reviewer".into()),
        }
    }

    #[test]
    fn the_question_offers_every_member_and_none() {
        let body = request_body("jev-latest", &asking());
        let criteria = &body["questions"][WAKE]["criteria"];
        assert_eq!(body["questions"][WAKE]["type"], "choice");
        assert_eq!(body["state"]["members"][1]["status"], "busy");
        assert_eq!(
            body["state"]["members"][1]["preset"],
            serde_json::Value::Null
        );
        assert!(criteria.get("coder").is_some());
        assert!(criteria.get("reviewer").is_some());
        assert!(criteria.get("none").is_some());
        assert_eq!(body["state"]["user_named"], "reviewer");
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
        assert!(parse(&serde_json::json!({ "answers": {} })).is_err());
    }
}
