//! A model name turned into something that can be talked to: its spec and the
//! client for its wire. Startup, `/model` and a reload all come through here.

use std::sync::{Arc, LazyLock};

use anyhow::{Context, Result};
use llm::mask::{Armed, Footprint, Mask, Masked};
use llm::model::{Format, ModelSpec};
use llm::transport::{Transport, anthropic::Anthropic, chat::ChatCompletions, openai::OpenAi};

use crate::args::Pinned;
use pi_store::config;

// All transports consult the same session-indexed masks.
static MASK: LazyLock<Arc<Armed>> = LazyLock::new(|| Arc::new(Armed::default()));

/// Enable masking with the persisted key and keep mappings across reloads.
pub(super) fn arm() -> bool {
    MASK.arm_if_empty(|| pi_store::mask::key().map(Mask::new))
}

pub(super) fn forget_session(session: &str) {
    MASK.forget_session(session);
}

/// What this session has masked so far, or `None` when nothing is armed.
pub fn footprints(session: &str) -> Option<Vec<Footprint>> {
    MASK.footprints(session)
}

fn transport_for(spec: &ModelSpec, config: &config::Config) -> Result<Arc<dyn Transport>> {
    let http = super::net::client().context("no HTTP client for this machine")?;
    let keys = config.connection_keys(spec);
    let wire: Arc<dyn Transport> = match spec.format {
        Format::Anthropic { .. } => Arc::new(Anthropic::new(keys.selected, http)),
        Format::OpenAi => Arc::new(OpenAi::new(keys.selected, http)),
        Format::Chat => Arc::new(ChatCompletions::new(keys.selected, http)),
    };
    Ok(Arc::new(
        Masked::new(wire, Arc::clone(&MASK)).with_credentials(keys.all),
    ))
}

/// One model, ready to talk to: what to send, and the client to send it with.
pub struct Dialled {
    pub spec: ModelSpec,
    pub transport: Arc<dyn Transport>,
    /// The guess made for a model the config does not describe. Said at
    /// startup (not under `--quiet`) and at every `/model`, which reports
    /// either way; a reload keeps the model and so has nothing new to say.
    pub assumed: Option<String>,
    /// Said even under `--quiet`: an exposed key is a fact about the
    /// machine, not progress chatter that silence should suppress.
    pub warning: Option<String>,
}

// A missing provider or incomplete connection names who selected the model.
fn unknown(model: &str, named_by: config::ModelOrigin) -> String {
    format!(
        "`{model}`, named by {}, cannot be reached — see examples/settings.toml",
        said_by(named_by)
    )
}

// Who named the model, as the user would recognise it.
fn said_by(origin: config::ModelOrigin) -> &'static str {
    use config::ModelOrigin as O;
    match origin {
        O::Flag => "-m",
        O::Command => "/model",
        O::Subagent => "the subagent's model argument",
        O::Resumed => "the resumed session",
        O::Project => "`model` in the project's .pi/settings.toml",
        O::Global => "`model` in ~/.pi/settings.toml",
        O::OnlyModel => "the only model in ~/.pi/settings.toml",
        O::Discovered => "the endpoint's model list",
    }
}

/// Resolve a model name; startup and `/model` share this so the two agree.
/// The config is the only source of truth.
pub fn dial(
    pinned: &Pinned,
    config: &config::Config,
    model: &str,
    named_by: config::ModelOrigin,
) -> Result<Dialled> {
    let mut spec = config
        .find(model)
        .with_context(|| unknown(model, named_by))?;
    if let Some(url) = &pinned.base_url {
        spec.base_url = config::expand_base_url(url);
    }
    if let Some(window) = pinned.context {
        spec.context_window = window;
    }

    // Every fact nobody stated is a guess. Naming them lets the user correct
    // the one that matters instead of debugging a 400 later.
    let assumed = assumed(pinned, config, &spec);
    let warning = config
        .written_keys(model)
        .into_iter()
        .find(|k| !k.starts_with('$'))
        .and_then(|_| {
            pinned
                .config
                .clone()
                .map(std::path::PathBuf::from)
                .or_else(config::global_path)
        })
        .and_then(|path| config::warn_if_exposed(&path));
    let transport = transport_for(&spec, config)?;
    Ok(Dialled {
        spec,
        transport,
        assumed,
        warning,
    })
}

// Every fact nobody stated, as one sentence; `None` when the files and the
// flags say all of them. A start and a list that never came share the rule.
pub fn assumed(pinned: &Pinned, config: &config::Config, spec: &ModelSpec) -> Option<String> {
    let entry = config.entry(&spec.model);
    let mut guessed: Vec<String> = Vec::new();
    let window_guessed = entry.context_window.is_none() && pinned.context.is_none();
    if window_guessed {
        guessed.push(format!("a {}-token window", spec.context_window));
    }
    if entry.max_output_tokens.is_none() {
        guessed.push(format!("{} max output", spec.max_output_tokens));
    }
    if entry.pricing == llm::model::Pricing::default() {
        guessed.push("no pricing".into());
    }
    (!guessed.is_empty()).then(|| {
        let hint = match window_guessed {
            true => ". Set --context if the server's window differs.",
            false => ".",
        };
        format!("assuming {} for `{}`{hint}", joined(&guessed), spec.model)
    })
}

// The facts as one list: `a`, `b` and `c`.
fn joined(facts: &[String]) -> String {
    match facts.split_last() {
        Some((last, [])) => last.clone(),
        Some((last, rest)) => format!("{} and {last}", rest.join(", ")),
        None => String::new(),
    }
}

/// The summarizer's own connection, when the config names a model for it: a
/// second dial, because a summary is a model call like any other and a cheaper
/// model for it is the point of the setting.
pub fn summary_writer(
    pinned: &Pinned,
    config: &config::Config,
) -> Result<Option<(Arc<dyn Transport>, ModelSpec)>> {
    match &config.summarize_model {
        Some(name) => {
            let summarizer = dial(pinned, config, name, config::ModelOrigin::Global)
                .with_context(|| format!("summarize_model = \"{name}\""))?;
            Ok(Some((summarizer.transport, summarizer.spec)))
        }
        _ => Ok(None),
    }
}

/// Resolve child connections against the same configuration snapshot as their caller.
pub(super) fn subagent_models(
    pinned: &Pinned,
    models: Arc<super::models::Models>,
) -> subagent::ModelResolver {
    let pinned = pinned.clone();
    Arc::new(move |name| {
        let config = models.config();
        let dialled = dial(&pinned, &config, name, config::ModelOrigin::Subagent)
            .map_err(|error| tool::ToolError::Invalid(format!("{error:#}")))?;
        Ok(subagent::ModelConnection {
            transport: dialled.transport,
            spec: dialled.spec,
            notes: dialled.assumed.into_iter().chain(dialled.warning).collect(),
        })
    })
}

/// A revoked connection must never be used as a fallback.
struct Disconnected;

#[async_trait::async_trait]
impl Transport for Disconnected {
    async fn stream(
        &self,
        _: &ModelSpec,
        _: &llm::request::Request,
    ) -> llm::error::Result<
        futures::stream::BoxStream<'static, llm::error::Result<llm::stream::StreamEvent>>,
    > {
        Err(llm::error::LlmError::Config(
            "project approval changed — select an available model".into(),
        ))
    }
}

/// A failed dial can keep the prior connection only while its approval still holds.
pub(super) fn replacement(
    pinned: &Pinned,
    config: &config::Config,
    running: &ModelSpec,
    approval_lost: bool,
) -> (Option<Dialled>, Vec<String>) {
    let model = &running.model;
    match dial(pinned, config, model, config::ModelOrigin::Command) {
        Ok(mut dialled) => {
            let warning = std::mem::take(&mut dialled.warning);
            (Some(dialled), warning.into_iter().collect())
        }
        Err(error) if approval_lost => {
            let mut spec = running.clone();
            spec.base_url.clear();
            spec.headers.clear();
            spec.session_header = None;
            let disabled = Dialled {
                transport: Arc::new(Disconnected),
                spec,
                assumed: None,
                warning: None,
            };
            (
                Some(disabled),
                vec![format!(
                    "`{model}` disconnected — {error}. Select an available model."
                )],
            )
        }
        Err(error) => (None, vec![format!("`{model}` not re-dialled — {error}")]),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(body: &str) -> config::Config {
        config::Config::in_force(toml::from_str(body).expect("a tree")).expect("a config")
    }

    fn assumed(config: &config::Config, model: &str) -> Option<String> {
        dial(
            &Pinned::default(),
            config,
            model,
            config::ModelOrigin::Command,
        )
        .expect("a model")
        .assumed
    }

    // Discovery states an ID and whatever limits the endpoint listed; the rest
    // falls back to built-in numbers, which must not read as measured.
    #[test]
    fn the_facts_nobody_stated_are_named_as_guesses() {
        let bare = config("[provider.local]\nbase_url = \":1/v1\"\nformat = \"chat\"\n");
        assert_eq!(
            assumed(&bare, "local/m").as_deref(),
            Some(
                "assuming a 128000-token window, 8192 max output and no pricing for `local/m`. \
                 Set --context if the server's window differs."
            )
        );

        let window_stated = config(
            "[provider.local]\nbase_url = \":1/v1\"\nformat = \"chat\"\n\
             [models.\"local/m\"]\ncontext_window = 500_000\n",
        );
        assert_eq!(
            assumed(&window_stated, "local/m").as_deref(),
            Some("assuming 8192 max output and no pricing for `local/m`.")
        );

        let stated = config(
            "[provider.local]\nbase_url = \":1/v1\"\nformat = \"chat\"\n\
             [models.\"local/m\"]\ncontext_window = 500_000\nmax_output_tokens = 4096\n\
             pricing = { input_per_mtok = 1.0 }\n",
        );
        assert_eq!(assumed(&stated, "local/m"), None);
    }

    // A window the flag states is not a guess, whatever the files say.
    #[test]
    fn a_flagged_window_is_not_assumed() {
        let bare = config("[provider.local]\nbase_url = \":1/v1\"\nformat = \"chat\"\n");
        let pinned = Pinned {
            context: Some(12_345),
            ..Pinned::default()
        };
        let dialled = dial(&pinned, &bare, "local/m", config::ModelOrigin::Command).unwrap();
        assert_eq!(dialled.spec.context_window, 12_345);
        assert_eq!(
            dialled.assumed.as_deref(),
            Some("assuming 8192 max output and no pricing for `local/m`.")
        );
    }
}
