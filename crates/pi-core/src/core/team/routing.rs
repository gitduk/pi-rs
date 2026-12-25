use super::{Event, LocalTarget, RoutePlan, feed::Post};
use crate::core::{Core, at_list, tell};
use crate::driver::Origin;
use crate::execution::{
    Request,
    messages::AdmittedInput,
    queue::{Pending, Queued},
};
use crate::input::{
    Step,
    mentions::{self, Audience, ParsedLine},
    notice,
};
use agent::session::Prompt;
use std::sync::Arc;

impl Core {
    fn enter_team(&mut self) -> Result<(), String> {
        self.ensure_team()?;
        if self.team_active() || self.team.members().is_empty() {
            return Ok(());
        }
        let previous = self.session();
        let token = previous.token();
        let blank = previous.role().is_none()
            && previous.title().is_none()
            && !previous.is_running()
            && previous.queue().is_empty()
            && previous.session().is_some_and(|chat| chat.is_empty())
            && !self.store.filed(previous.root(), previous.id());
        self.select_session(self.default_recipient())?;
        if blank {
            self.take_session(token);
        }
        Ok(())
    }

    fn ensure_role_session(&mut self, role: &str) -> Result<LocalTarget, String> {
        if let Some(member) = self.team.member(role) {
            return self
                .sessions
                .iter()
                .find(|s| s.id() == member.session)
                .map(LocalTarget::existing)
                .ok_or_else(|| {
                    format!("@{role} is unavailable — its session could not be opened")
                });
        }
        // Resolve presets and worktrees against the default workspace even
        // while a different member is selected for inspection.
        let was = self.session().token();
        self.sessions.show(self.default_recipient());
        let result = self.open_role_session(role);
        if let Some(at) = self.position_of(was) {
            self.sessions.show(at);
        }
        result
    }

    fn known_roles(&self) -> Vec<String> {
        let mut known: Vec<String> = self.sessions.iter().filter_map(|s| s.role()).collect();
        let members = self.team.members().iter().map(|member| &member.role);
        let presets = &self.sessions[self.default_recipient()].resolved().agents;
        for role in members.chain(presets.iter().map(|preset| &preset.name)) {
            if !known.contains(role) {
                known.push(role.clone());
            }
        }
        known
    }

    fn parse_mentions(&self, line: &str) -> ParsedLine {
        if !line.contains('@') {
            return ParsedLine::Default;
        }
        let known = self.known_roles();
        let mut roles: Vec<_> = known.iter().map(String::as_str).collect();
        let parsed = mentions::parse(line, &roles);
        // Saved roles can outlive their presets. The roster is read once while
        // the store is unopened; a typo must not claim the team.
        if self.team_store.unopened()
            && (matches!(parsed, ParsedLine::UnknownLeading(_))
                || matches!(parsed, ParsedLine::Default)
                    && !line.starts_with(char::is_whitespace)
                    && mentions::has_mention_candidate(line))
        {
            let saved = self.team_store.saved_roles(&self.team_roster_path());
            if !saved.is_empty() {
                roles.extend(saved.iter().map(String::as_str));
                return mentions::parse(line, &roles);
            }
        }
        parsed
    }

    /// Whether `line` addresses a teammate or `@all` rather than the front session.
    pub fn addressed_to_team(&self, line: &str) -> bool {
        !matches!(self.parse_mentions(line), ParsedLine::Default)
    }

    pub(in crate::core) fn prompt_step(&mut self, send: String) -> Step {
        match self.parse_mentions(&send) {
            ParsedLine::Default => Step::Prompt {
                send: send.into(),
                typed: None,
            },
            ParsedLine::UnknownLeading(role) => {
                let list = at_list(&self.known_roles());
                let avail = if list.is_empty() {
                    String::new()
                } else {
                    format!(" — available: {list}")
                };
                Step::Notice(format!("no active teammate or preset named @{role}{avail}"))
            }
            ParsedLine::Summon(roles) => self.summon_roles_step(&roles, &send),
            ParsedLine::Routed { audience, body } => {
                if body.trim().is_empty() && matches!(audience, Audience::All) {
                    return Step::Notice("usage: @all <message>".into());
                }
                self.route_step(audience, body)
            }
        }
    }

    // A bare mention brings a sleeping role into the team; a role already in
    // the team is woken to read the feed since its last turn and carry on.
    fn summon_roles_step(&mut self, roles: &[String], line: &str) -> Step {
        if let Err(why) = self.enter_team() {
            return Step::Notice(why);
        }
        let mut started = Vec::new();
        let mut awake = Vec::new();
        for role in roles {
            let unread = self
                .team
                .member(role)
                .map(|member| self.team.has_unread(&member.session));
            match self.ensure_role_session(role) {
                Ok(target) if target.newly_spawned => started.push(format!("@{role} is up")),
                Ok(_) => match unread {
                    Some(true) => awake.push(role.clone()),
                    Some(false) => {}
                    None => started.push(format!("@{role} is already up")),
                },
                Err(why) => return Step::Notice(why),
            }
        }
        if !awake.is_empty() {
            let audience = Audience::Roles(awake.clone());
            self.team_event(Event::UserMessage {
                audience: &audience,
                body: line.trim().to_owned(),
            });
            for role in &awake {
                if let Err(why) = self.wake_mentioned(role) {
                    self.team_event(Event::System(format!("could not wake @{role}: {why}")));
                }
            }
        }
        Step::Notice(notice(started))
    }

    fn route_step(&mut self, audience: Audience, body: String) -> Step {
        let mut notes = Vec::new();
        let local = match &audience {
            Audience::Default => {
                let target = LocalTarget::existing(&self.sessions[self.default_recipient()]);
                notes.push(
                    target
                        .role
                        .as_ref()
                        .map_or_else(|| "sent to pi".into(), |role| format!("sent to @{role}")),
                );
                vec![target]
            }
            Audience::All => {
                let has_members = if self.team_store.unopened() {
                    !self
                        .team_store
                        .saved_roles(&self.team_roster_path())
                        .is_empty()
                } else {
                    self.sessions.iter().any(|s| self.team.contains(s.id()))
                };
                if !has_members {
                    return Step::Notice(
                        "no teammates are active yet — mention e.g. @coder first".into(),
                    );
                }
                if let Err(why) = self.enter_team() {
                    return Step::Notice(why);
                }
                let targets: Vec<_> = self
                    .sessions
                    .iter()
                    .filter(|s| self.team.contains(s.id()))
                    .map(LocalTarget::existing)
                    .collect();
                if targets.is_empty() {
                    return Step::Notice(
                        "no teammates are active yet — mention e.g. @coder first".into(),
                    );
                }
                targets
            }
            Audience::Roles(roles) => {
                if !roles.is_empty() {
                    let known = self.known_roles();
                    let saved = if self.team_store.unopened() {
                        self.team_store.saved_roles(&self.team_roster_path())
                    } else {
                        &[]
                    };
                    if let Some(missing) = roles.iter().find(|role| {
                        self.team.member(role).is_none()
                            && !known.iter().any(|k| k == *role)
                            && !saved.iter().any(|s| s == *role)
                    }) {
                        return Step::Notice(format!(
                            "no active session or agent preset named @{missing}"
                        ));
                    }
                    if let Err(why) = self.enter_team() {
                        return Step::Notice(why);
                    }
                }
                let mut targets: Vec<LocalTarget> = Vec::with_capacity(roles.len());
                for role in roles {
                    let target = match self.ensure_role_session(role) {
                        Ok(target) => target,
                        Err(why) => return Step::Notice(why),
                    };
                    if target.newly_spawned {
                        notes.push(format!("@{role} is up"));
                    }
                    if !targets.iter().any(|t| t.token == target.token) {
                        targets.push(target);
                    }
                }
                targets
            }
        };
        Step::Route(RoutePlan {
            audience,
            generation: self.team.id().to_owned(),
            body,
            local,
            notes,
        })
    }

    pub(in crate::core) fn tell_step(&mut self, args: &str) -> Step {
        let Some((target, text)) = args.trim().split_once(char::is_whitespace) else {
            return Step::Notice("usage: /tell <role|id|all> <message>".into());
        };
        let text = text.trim_start();
        let audience = if matches!(target, "all" | "@all") {
            Audience::All
        } else if let Some(session) = self.sessions.iter().find(|s| s.id() == target) {
            if self.team.contains(target)
                && let Some(role) = session.role()
            {
                Audience::Roles(vec![role])
            } else if !self.team.members().is_empty()
                && self
                    .team_recipient()
                    .is_some_and(|at| target == self.sessions[at].id())
            {
                Audience::Default
            } else {
                return Step::Notice("that session is outside this team".into());
            }
        } else if let Some(role) = target
            .strip_prefix('@')
            .map(str::to_owned)
            .or_else(|| self.known_roles().into_iter().find(|known| known == target))
        {
            Audience::Roles(vec![role])
        } else {
            return self.external_tell_step(target, text);
        };
        self.route_step(audience, text.to_owned())
    }

    fn external_tell_step(&self, target_id: &str, text: &str) -> Step {
        if self.services.is_none() {
            return Step::Notice("peer messaging is not active".into());
        }
        let caller_id = self.session().id();
        let target = match tell::resolve_external_session(target_id) {
            Ok(found) => found,
            Err(err) => return Step::Notice(err),
        };
        if target.session == caller_id {
            return Step::Notice("that session id is already in this team".into());
        }
        let reason = match self.session().role() {
            Some(role) => format!("from user (@{role})"),
            None => "from user".to_string(),
        };
        Step::Tell(tell::TellPlan {
            targets: vec![target],
            text: text.to_string(),
            source: caller_id.to_string(),
            reason,
        })
    }

    pub(crate) fn team_participant(&self, at: usize) -> bool {
        !self.team.members().is_empty()
            && !self.team_store.read_only()
            && (self.team.contains(self.sessions[at].id()) || Some(at) == self.team_recipient())
    }

    pub fn team_active(&self) -> bool {
        self.team_participant(self.sessions.front())
    }

    /// Primary session for team configuration and explicit delivery by ID.
    pub fn default_recipient(&self) -> usize {
        self.team_recipient().unwrap_or(self.sessions.front())
    }

    // Closing the primary must never promote a detached conversation.
    pub(super) fn team_recipient(&self) -> Option<usize> {
        let mut fallback = None;
        for (at, s) in self.sessions.iter().enumerate() {
            if self.team.is_primary(s.id()) && s.role().is_none() {
                return Some(at);
            }
            if fallback.is_none() && self.team.contains(s.id()) {
                fallback = Some(at);
            }
        }
        fallback
    }

    pub fn admit_prompt(
        &mut self,
        origin: Origin,
        prompt: Prompt,
        line: Option<&str>,
    ) -> Result<AdmittedInput, String> {
        let mut admitted = self
            .session()
            .messages()
            .admit(origin, prompt)
            .map_err(|e| e.to_string())?;
        if origin == Origin::Typed && admitted.prompt().relayed.is_none() && self.team_active() {
            let shown = line
                .unwrap_or_else(|| admitted.prompt().shown_text())
                .to_owned();
            let audience = self
                .team
                .member_for_session(self.session().id())
                .map_or(Audience::Default, |member| {
                    Audience::Roles(vec![member.role.clone()])
                });
            self.team_event(Event::UserMessage {
                audience: &audience,
                body: shown,
            });
            let post = self.team.post(1);
            admitted.set_delivery(self.team.delivery(self.sessions.ahead().id(), post));
        }
        Ok(admitted)
    }

    /// Reserve all recipients before publishing one shared post. A failed
    /// reservation drops its tickets without delivering a partial broadcast.
    pub fn deliver_route(
        &mut self,
        plan: &RoutePlan,
        prompt: Prompt,
        origin: Origin,
    ) -> Result<(), String> {
        if origin != Origin::Typed {
            return Err("only the person can address another session".into());
        }
        self.team_store.ensure_writable()?;
        if plan.generation != self.team.id() {
            return Err("team changed before delivery".into());
        }
        if plan.local.is_empty() {
            return Err("no active recipient".into());
        }
        let mut ready = Vec::with_capacity(plan.local.len());
        let prompts = std::iter::repeat_n(prompt, plan.local.len());
        for (target, prompt) in plan.local.iter().zip(prompts) {
            let at = self
                .position_of(target.token)
                .filter(|&i| self.sessions[i].id() == target.session_id)
                .ok_or("target session changed")?;
            let current = match plan.audience {
                Audience::Default => {
                    !self.team.members().is_empty() && Some(at) == self.team_recipient()
                }
                _ => {
                    self.team.contains(&target.session_id)
                        && self.sessions[at].role() == target.role
                }
            };
            if !current {
                return Err("team recipient changed before delivery".into());
            }
            let input = self.sessions[at]
                .messages()
                .admit(origin, prompt)
                .map_err(|e| format!("{}: {e}", target.session_id))?;
            ready.push((at, input));
        }
        // One recipient can recall a pending line. A broadcast may already
        // be running elsewhere, so no single queue can take it back.
        let recall = match &plan.audience {
            Audience::Default => Some(plan.body.clone()),
            Audience::Roles(roles) if roles.len() == 1 => {
                Some(format!("@{} {}", roles[0], plan.body))
            }
            _ => None,
        };
        self.team_event(Event::UserMessage {
            audience: &plan.audience,
            body: plan.body.clone(),
        });
        let post = self.team.post(ready.len());
        self.queue_team_inputs(ready, origin, post, recall);
        Ok(())
    }

    pub(super) fn queue_team_inputs(
        &mut self,
        ready: impl IntoIterator<Item = (usize, AdmittedInput)>,
        origin: Origin,
        post: Option<Arc<Post>>,
        mut recall: Option<String>,
    ) {
        for (at, mut input) in ready {
            let session = &self.sessions[at];
            if post.is_some() || self.team_participant(at) {
                input.set_delivery(self.team.delivery(session.id(), post.clone()));
            }
            session.queue().push(Queued {
                input: Pending::Prompt(input),
                request: Request::new(origin, session.token()),
                line: recall.take(),
                note: String::new(),
            });
        }
        if let Some(table) = &self.executions {
            table.changed().notify_one();
        }
    }
}
