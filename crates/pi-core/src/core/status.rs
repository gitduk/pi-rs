//! Runtime configuration, spending, diagnostics and session storage.

use crate::core::instructions::{home_relative, short};
use agent::Totals;

use super::Core;
use pi_store::diagnostics;
use pi_store::icons;
use pi_store::listing::{Listing, Row};

impl Core {
    /// What `/status` shows: what the session runs on, what it holds and has
    /// spent, how far it may reach, and where it keeps its records.
    pub(super) fn status(&self) -> Listing {
        let session = self.session();
        let resolved = session.resolved();
        let spec = session.agent().spec();
        let root = session.root();
        let sep = icons::PART_SEP;
        let mut rows = Vec::new();

        let effort = match spec.accepts_effort {
            true => session.agent().brief.effort.name(),
            false => "unsupported",
        };
        rows.push(Row::new([
            "model".into(),
            format!("{}{sep}effort {effort}", spec.model),
        ]));
        // An explicit URL names its flag; otherwise use the active model's
        // provider identity alongside the host its requests actually reach.
        match &resolved.endpoint {
            Some(endpoint)
                if endpoint
                    .strip_prefix("endpoint: ")
                    .and_then(|e| e.split_once(" ("))
                    .is_some_and(|(url, _)| url == spec.base_url) =>
            {
                let endpoint = endpoint.strip_prefix("endpoint: ").unwrap_or(endpoint);
                rows.push(Row::new(["endpoint", endpoint]));
            }
            _ => {
                let provider = spec.provider();
                let endpoint = provider.map_or_else(
                    || spec.base_url.clone(),
                    |name| format!("{} ([provider.{name}])", spec.base_url),
                );
                rows.push(Row::new(["endpoint".into(), endpoint]));
            }
        }
        // Filed under the reply it cut; gathered here for the whole run.
        let tally = session.tally();
        if !tally.gaps().is_empty() {
            rows.push(Row::new([
                "incomplete reply".into(),
                tally.gaps().join("; "),
            ]));
        }

        // Behind the usage line's `compacted ×N` and `↓`.
        if let Some(report) = tally.compacted() {
            let line = super::meter::compaction_line(report);
            let line = line
                .strip_prefix(&format!("compacted{}", pi_store::icons::PART_SEP))
                .unwrap_or(&line);
            rows.push(Row::new(["compaction", line]));
        }
        if !tally.refits().is_empty() {
            rows.push(Row::new(["refit".into(), tally.refits().join("; ")]));
        }
        // Left out until something has been spent: a session nothing has been
        // asked of yet has no figure, and a row of dashes is not one.
        let spent = session.spent();
        if spent != Totals::default() {
            rows.push(Row::new(["spent".into(), pi_store::text::spent(&spent)]));
        }

        let tier = format!("{:?}", resolved.ceiling).to_lowercase();
        rows.push(Row::new(["tier", &tier]));
        rows.push(Row::new(["workspace".into(), home_relative(root)]));
        match super::settings::project_trust(root) {
            Ok((project, tools_dir, trust)) if trust.has_reaching || trust.error.is_some() => {
                let state = if let Some(err) = &trust.error {
                    format!("error: {err}")
                } else if trust.trusted {
                    format!("trusted ({})", &trust.digest[..12])
                } else {
                    "not trusted — run /trust to enable".to_string()
                };
                rows.push(Row::new(["trust".into(), state]));
                for line in super::settings::trust_details(project.as_ref(), tools_dir.as_deref()) {
                    rows.push(Row::new([String::new(), line]));
                }
            }
            Ok(_) => {}
            Err(why) => {
                rows.push(Row::new(["trust".into(), why]));
            }
        }
        let extra = session.workspace().write_roots();
        if tool::Tier::Write.under(resolved.ceiling)
            && session.workspace().fenced()
            && !extra.is_empty()
        {
            let extra: Vec<_> = extra.iter().map(|p| short(p, root)).collect();
            rows.push(Row::new(["also writes".into(), extra.join(", ")]));
        }
        rows.push(Row::new(["pi", concat!("v", env!("CARGO_PKG_VERSION"))]));
        rows.push(match pi_tools::rtk::state() {
            pi_tools::rtk::State::On(version) => Row::new(["rtk".into(), version]),
            pi_tools::rtk::State::Off => Row::new(["rtk", "off"]).noting("RTK_DISABLED=1"),
            pi_tools::rtk::State::Missing => {
                Row::new(["rtk", "not found"]).noting("commands run as written")
            }
            pi_tools::rtk::State::Unknown => Row::new(["rtk", "not asked yet"]),
        });
        let servers = self.mcp().summary();
        if !servers.is_empty() {
            rows.push(Row::new(["mcp".into(), servers.join(", ")]));
        }

        let row = Row::new([
            "session".into(),
            format!(
                "{} · {}",
                session.id(),
                short(&self.store.path_of(root, session.id()).path, root)
            ),
        ]);
        rows.push(match session.unsaved() {
            Some(why) => row.noting(format!("not saved: {why}")),
            None => row,
        });
        if let Some(why) = self.team.unsaved() {
            rows.push(Row::new(["team"]).noting(format!("not saved: {why}")));
        }
        if let Some(path) = diagnostics::path() {
            let row = Row::new(["diagnostics".into(), short(&path, root)]);
            rows.push(match diagnostics::failure() {
                Some(why) => row.noting(format!("stopped: {why}")),
                None => row,
            });
        }
        if let Some(version) = crate::core::update::newer() {
            rows.push(Row::new(["update".into(), format!("{version} installed")]));
        } else if let Some(version) = crate::core::update::released() {
            rows.push(Row::new(["update".into(), format!("{version} available")]));
        }
        Listing::of(rows)
    }
}
