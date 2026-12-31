use super::*;

pub(super) struct Runner {
    pub(super) run: Run,
    // Where this session's runs post what they are doing. One channel per session,
    // so an event needs no label to say which screen it belongs on.
    pub(super) events: Sender,
    // The other end, drained by the surface into this session's view whether or
    // not it is in front.
    pub(super) inbox: Receiver,
}

/// Arm an agent for one checkout: hang the subagent tool on the brief, put
/// that brief on the agent, and hand back the bundle the session keeps.
///
/// One place a brief is assembled, so startup, a reload and an opened
/// checkout arm an agent the same way.
pub fn arm(
    agent: &mut Agent,
    resolved: Arc<Resolved>,
    archive: Arc<dyn Archive>,
    retry: agent::Retry,
    executions: Option<Arc<crate::driver::background::Table>>,
) -> Arc<Resolved> {
    arm_with_team(agent, resolved, archive, retry, executions, None)
}

pub(crate) fn arm_with_team(
    agent: &mut Agent,
    resolved: Arc<Resolved>,
    archive: Arc<dyn Archive>,
    retry: agent::Retry,
    executions: Option<Arc<crate::driver::background::Table>>,
    team: Option<crate::core::team::TeamBridge>,
) -> Arc<Resolved> {
    let mut resolved = resolved;
    // The tools hung on below were not there when `resolve` read the script
    // directories, so a name one of them holds is a script's: it keeps it and
    // the built-in waits behind it, returning when the script releases it.
    let mut said = Vec::new();
    let executions =
        executions.map(|table| Arc::new(crate::driver::background::Commands::new(table)));
    // Hooks ask where executions are kept, a child's gates as the session's do.
    let ask: Arc<dyn ::execution::channel::Ask> = match &executions {
        Some(executions) => executions.clone(),
        None => Arc::new(::execution::channel::NoOne),
    };
    let mut brief = resolved.brief.clone();
    Arc::make_mut(&mut brief).hooks = resolved.hooks.arm(ask.clone(), resolved.shelf.clone());
    let mut subagent = Subagent::prompted(
        agent,
        brief.clone(),
        archive,
        &resolved.prompt_files.prompt("subagent"),
        &resolved.standing,
        retry,
    )
    .with_tools(Arc::new(|_, registry| {
        crate::core::shells::foreground(registry)
    }));
    if let Some(executions) = &executions {
        subagent = subagent.with_background(executions.clone());
    }
    if let Some(models) = &resolved.subagent_models {
        subagent = subagent.with_models(models.clone());
    }
    if let Some(shelf) = &resolved.shelf {
        subagent = subagent.with_skills(shelf.clone());
    }
    subagent = subagent.with_agents(
        resolved
            .local_agents
            .as_ref()
            .unwrap_or(&resolved.agents)
            .clone(),
    );
    // Changed from here on a fresh `Arc`, since the child holds this one: it
    // runs on the registry it came from, and only the session's copy carries the tool.
    offer_builtin(Arc::make_mut(&mut brief), Arc::new(subagent), &mut said);
    if executions.is_some() {
        let patch = Arc::make_mut(&mut brief);
        if let Some(bridge) = &team {
            offer_builtin(
                patch,
                Arc::new(crate::core::team::HandoffTool::new(
                    bridge.clone(),
                    &resolved,
                )),
                &mut said,
            );
        }
        offer_coordination(
            patch,
            Arc::new(crate::core::ask::AskUser::new(ask.clone()).with_team(team.clone())),
            &mut said,
        );
        offer_coordination(
            patch,
            Arc::new(crate::core::peers::Peers::with_bridge(team.clone())),
            &mut said,
        );
        offer_coordination(
            patch,
            Arc::new(crate::core::unread::Unread::with_bridge(team.clone())),
            &mut said,
        );
    }

    // A surface's row, but the layout it takes is a file: a headless run may
    // set it for the screen that opens next.
    offer_coordination(
        Arc::make_mut(&mut brief),
        Arc::new(crate::core::statusline::Statusline),
        &mut said,
    );

    // The session's copy only, as with the subagent: a child cannot reach the
    // session its prompt would come back to.
    if let Some(ref executions) = executions
        && tool::Tier::Exec.under(resolved.ceiling)
    {
        let patch = Arc::make_mut(&mut brief);
        let shell = Arc::new(
            pi_tools::bash::Bash::new(executions.clone()).with_controls(executions.clone()),
        );
        offer_builtin(patch, shell.clone(), &mut said);
        for dir in &resolved.scripts {
            let held: Arc<dyn tool::Source> = dir.clone();
            let swapped = (patch.registry)
                .swap_source(&held, Arc::new(dir.with_shell(shell.clone(), ask.clone())));
            debug_assert!(swapped, "a script dir the brief never read");
        }
    }
    if executions.is_some()
        && let Some(names) = &resolved.role_tools
        && let Some(note) = crate::core::resolve::missing_role_tools(&brief.registry, names)
    {
        said.push(note);
    }
    agent.apply(brief);
    // Re-armed as often as the config or the execution table moves; the same
    // script is skipped every time, so the note is kept once.
    for line in said {
        if !resolved.notes.contains(&line) {
            Arc::make_mut(&mut resolved).notes.push(line);
        }
    }
    resolved
}

// Offered after the scripts are read, yet it keeps its name over them. Say
// so here, where the name is known, rather than in resolve.
fn offer_builtin(brief: &mut agent::Briefing, tool: Arc<dyn tool::Tool>, said: &mut Vec<String>) {
    offer_with(brief, tool, said, tool::Registry::offer);
}

fn offer_coordination(
    brief: &mut agent::Briefing,
    tool: Arc<dyn tool::Tool>,
    said: &mut Vec<String>,
) {
    offer_with(brief, tool, said, tool::Registry::offer_coordination);
}

fn offer_with(
    brief: &mut agent::Briefing,
    tool: Arc<dyn tool::Tool>,
    said: &mut Vec<String>,
    insert: fn(&mut tool::Registry, Arc<dyn tool::Tool>) -> bool,
) {
    let name = tool.name().to_string();
    let shadows = brief.registry.sourced_holds(&name);
    if insert(&mut brief.registry, tool) && shadows {
        said.push(format!(
            "tool skipped — script {name}: the name is taken by the built-in"
        ));
    }
}

/// The half of a session the config decides, for tests that build one directly —
/// the one fixture, since a session cannot be opened without it.
#[cfg(any(test, feature = "testing"))]
pub fn a_resolved(standing: &str) -> Arc<Resolved> {
    Arc::new(Resolved {
        retry: agent::Retry::default(),
        brief: Arc::new(agent::Briefing {
            registry: pi_tools::builtin(),
            system: String::new(),
            summarize: agent::compaction::SUMMARIZE.to_string(),
            effort: llm::request::Effort::Off,
            approver: Arc::new(agent::Ceiling(tool::Tier::Exec)),
            hooks: Arc::new(agent::NoHooks),
        }),
        prompt_blocks: Vec::new(),
        hooks: Default::default(),
        subagent_models: None,
        agents: Vec::new(),
        local_agents: None,
        role_tools: None,
        models: Arc::new(crate::core::models::Models::new(&Default::default())),
        standing: standing.into(),
        ceiling: tool::Tier::Exec,
        commands: Arc::new(Vec::new()),
        watched: Vec::new(),
        catalog_generation: Default::default(),
        scripts: Vec::new(),
        prompt_files: Default::default(),
        shelf: None,
        shelf_seen: 0,
        notes: Vec::new(),
        system: None,
        prompts: Vec::new(),
        endpoint: None,
        mcp: Vec::new(),
        project: Vec::new(),
    })
}
