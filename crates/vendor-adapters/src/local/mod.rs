//! The `local` catalog vendor: models served by engines on this machine or a configured host
//! (#635 phase 2). Owner decision D-d puts Ollama and Lemonade under one `local` vendor, and
//! design decision D5 gives that adapter one module per engine ([`ollama`], [`lemonade`]).
//!
//! # Model ids
//!
//! A model id is `<engine>:<engine model id>`, for example `ollama:llama3.2:latest` or
//! `lemonade:Qwen3-8B-GGUF`. The engine prefix is the `fl-wire` launch vendor id (`ollama` or
//! `lemonade`) and ends at the first `:`, so an Ollama tag after it stays intact. The same name
//! can run on both engines; the prefix tells them apart. Labels show the engine:
//! `llama3.2:latest (Ollama)`.
//!
//! **Launch.** No launch adapter has the id `local` yet, so the Hub lists this vendor without
//! the `launch` capability. Launching a `local` model needs a Hub mapping from `local` and
//! `<engine>:<model>` to the engine's launch vendor and model (a follow-up). Launches with the
//! vendor ids `ollama` and `lemonade` work as before.
//!
//! # The live call
//!
//! [`Catalog::catalog`] asks each engine for its model list over HTTP, in parallel. Each
//! request has the time left before the context deadline, and at most 500 ms (the runtime
//! matrix's local-engine timeout). The engine addresses come from the settings the launch
//! reads, through the catalog context (see each engine module). Requests use `http` or
//! `https` only, never follow a redirect and never use a proxy. An answer may be at most 1 MiB.
//! No engine needs authentication. Error messages are fixed text: they name the engine or the
//! setting, never the setting's value or the answer's content.
//!
//! * **Not running** is only a clear "no" from the network: the connection is refused, or the
//!   host or network is unreachable. Such an engine is left out.
//! * **Not answering** is a failure of that engine: it accepts the connection and stalls, a
//!   connect or name lookup does not finish in time, the connection breaks, or the answer is
//!   not usable. ureq gives one timeout for the whole call and does not say which step timed
//!   out, so every timeout counts as not answering (see `http::classify`).
//! * **A host name that does not resolve** is a failure too, not "not running": the default
//!   addresses are loopback names that always resolve, so a failed lookup means a wrong host
//!   name in a setting or a DNS fault. As a failure, it keeps the Hub's last good list (with
//!   the error) and does not replace it with an empty one.
//! * When at least one engine answers (also with no models), its models are served as a `live`
//!   list. Each other engine that failed (not answering, or a setting that is not a usable
//!   address) is counted in the [`ParseReport`] and its log line (a count only).
//! * When no engine answers and every engine is not running, the answer is an empty `live`
//!   list: no local model is running. An empty list is a valid catalog.
//! * When no engine answers and one has failed, the call is an error, so the Hub serves the
//!   last good answer (or the built-in list), marked stale, with the error. A setting that is
//!   not a usable address is an `InvalidConfig` error; else an unusable answer (a redirect, an
//!   error status, more than 1 MiB, or JSON of the wrong shape) is a `Protocol` error; else an
//!   engine whose host name does not resolve, that did not answer in time or that broke the
//!   connection is a `Transport` error.
//! * Rows without a usable id (blank, too long, with a control character, or repeated) are
//!   skipped by the `catalog_parse` rules. Ids that the engine's launch adapter would replace
//!   with its default model are skipped too, so a chosen model is the model that runs.
//!
//! A live answer has `observed_at` = now and a maximum age of 60 s ([`LIVE_MAX_AGE`]): engines
//! load and remove models at any time, and the Hub then asks again (its own minimum interval
//! is 30 s). [`Catalog::reads_vendor_files`] is `false`: nothing is read from files.
//!
//! # Built in
//!
//! The built-in catalog has no models: without asking, the adapter cannot know which models
//! are installed. The Hub serves it only before the first answer or after a failed call.
//!
//! # Efforts and postures
//!
//! No efforts: neither launch adapter has a thinking-level option, and the Hub refuses a
//! `thinking_level` for them. The permission compiler has no Ollama or Lemonade vendor, so a
//! launch accepts only the `auto` posture (it runs the engine CLI without permission flags);
//! the catalog offers only `auto`.

mod http;
pub(crate) mod lemonade;
pub(crate) mod ollama;

use std::collections::BTreeSet;
use std::time::{Duration, SystemTime};

use fl_core::permissions::Posture;
use fl_core::vendor_adapter::{
    Adapter, AdapterDescriptor, Catalog, CatalogContext, CatalogSource, ColourToken, ModelOption,
    PermissionModeOption, Provenance, VendorAdapterError, VendorCatalog,
};
use serde_json::Value;

use crate::catalog_common::{ReportSource, log_parse_report};
use crate::catalog_parse::{ModelList, ParseError, ParseReport, SkipReason, SkippedRow, row_id};
use http::{BaseUrl, FetchError};

/// The catalog vendor id.
const VENDOR: &str = "local";

/// How long a live answer stays valid. See the module documentation.
pub(crate) const LIVE_MAX_AGE: Duration = Duration::from_secs(60);

/// The longest one engine request may take, as the runtime matrix's local-engine probe.
const ENGINE_TIMEOUT: Duration = Duration::from_millis(500);

/// One local engine.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Engine {
    Ollama,
    Lemonade,
}

/// The engines, in display order: their models are listed in this order.
const ENGINES: [Engine; 2] = [Engine::Ollama, Engine::Lemonade];

impl Engine {
    /// The model id prefix and the `fl-wire` launch vendor id.
    fn id(self) -> &'static str {
        match self {
            Self::Ollama => ollama::ENGINE,
            Self::Lemonade => lemonade::ENGINE,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Ollama => ollama::LABEL,
            Self::Lemonade => lemonade::LABEL,
        }
    }

    /// The engine address, or the name of the setting that is not usable.
    fn endpoint(self, cx: &CatalogContext<'_>) -> Result<BaseUrl, &'static str> {
        match self {
            Self::Ollama => ollama::endpoint(cx).map_err(|()| ollama::HOST_VAR),
            Self::Lemonade => lemonade::endpoint(cx),
        }
    }

    fn models_path(self) -> &'static str {
        match self {
            Self::Ollama => ollama::MODELS_PATH,
            Self::Lemonade => lemonade::MODELS_PATH,
        }
    }

    fn parse(self, bytes: &[u8], report: &mut ParseReport) -> Result<BTreeSet<String>, ParseError> {
        match self {
            Self::Ollama => ollama::parse_models(bytes, report),
            Self::Lemonade => lemonade::parse_models(bytes, report),
        }
    }

    fn launchable(self, name: &str) -> bool {
        match self {
            Self::Ollama => ollama::launchable(name),
            Self::Lemonade => lemonade::launchable(name),
        }
    }
}

/// What one engine gave in a catalog call.
#[derive(Debug, Clone, PartialEq, Eq)]
enum EngineOutcome {
    /// The engine answered: its usable model names, sorted. Rows without a usable id, hidden
    /// rows and names that the launch adapter would not run as given are left out.
    Up(Vec<String>),
    /// Not running: the connection was refused, or there is no route.
    Down,
    /// No full answer: the host name did not resolve, the request timed out or the connection
    /// broke. Fixed text that completes "the <engine> engine ...".
    Silent(&'static str),
    /// The answer is not usable. Fixed text that completes "the <engine> engine ...".
    Failed(&'static str),
    /// The address setting with this name is not usable.
    Misconfigured(&'static str),
}

/// The outcome for each engine in [`ENGINES`] order.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Probe {
    outcomes: Vec<(Engine, EngineOutcome)>,
}

impl Probe {
    /// Engines that are not running.
    #[cfg(test)]
    fn down(&self) -> usize {
        self.outcomes
            .iter()
            .filter(|(_, outcome)| *outcome == EngineOutcome::Down)
            .count()
    }

    /// Engines that did not give a full answer in time.
    #[cfg(test)]
    fn silent(&self) -> usize {
        self.outcomes
            .iter()
            .filter(|(_, outcome)| matches!(outcome, EngineOutcome::Silent(_)))
            .count()
    }
}

/// Ask every engine for its models, in parallel, each request bounded by the context deadline
/// and [`ENGINE_TIMEOUT`]. `Err(Transport)` only when the deadline has already passed.
fn probe(cx: &CatalogContext<'_>) -> Result<Probe, VendorAdapterError> {
    let remaining = cx.remaining();
    if remaining.is_zero() {
        return Err(VendorAdapterError::Transport {
            vendor: VENDOR.to_owned(),
            reason: "the catalog deadline passed before the local engines were asked".to_owned(),
        });
    }
    let timeout = remaining.min(ENGINE_TIMEOUT);
    let targets: Vec<_> = ENGINES
        .into_iter()
        .map(|engine| (engine, engine.endpoint(cx)))
        .collect();
    let outcomes = std::thread::scope(|scope| {
        let running: Vec<_> = targets
            .into_iter()
            .map(|(engine, target)| {
                // A thread that cannot start runs the request here instead.
                let inline = target.clone();
                let handle = std::thread::Builder::new()
                    .name(format!("fl-catalog-{}", engine.id()))
                    .spawn_scoped(scope, move || ask(engine, target, timeout))
                    .map_err(|_| inline);
                (engine, handle)
            })
            .collect();
        running
            .into_iter()
            .map(|(engine, handle)| {
                let outcome = match handle {
                    Ok(handle) => handle
                        .join()
                        .unwrap_or(EngineOutcome::Failed("failed unexpectedly")),
                    Err(target) => ask(engine, target, timeout),
                };
                (engine, outcome)
            })
            .collect()
    });
    Ok(Probe { outcomes })
}

/// One engine request and the parse of its answer.
fn ask(engine: Engine, target: Result<BaseUrl, &'static str>, timeout: Duration) -> EngineOutcome {
    let base = match target {
        Ok(base) => base,
        Err(var) => return EngineOutcome::Misconfigured(var),
    };
    let bytes = match http::get(&base.join(engine.models_path()), timeout) {
        Ok(bytes) => bytes,
        Err(FetchError::NotRunning) => return EngineOutcome::Down,
        Err(FetchError::HostNotFound) => {
            return EngineOutcome::Silent("host name does not resolve");
        }
        Err(FetchError::TimedOut) => return EngineOutcome::Silent("did not answer in time"),
        Err(FetchError::ConnectionBroken) => {
            return EngineOutcome::Silent("broke the connection before a full answer");
        }
        Err(FetchError::Redirect) => {
            return EngineOutcome::Failed("answered with a redirect, which is not followed");
        }
        Err(FetchError::Status(_)) => {
            return EngineOutcome::Failed("answered with an HTTP error status");
        }
        Err(FetchError::TooLarge) => {
            return EngineOutcome::Failed("answered with more than 1 MiB");
        }
        Err(FetchError::Failed) => return EngineOutcome::Failed("gave a broken answer"),
    };
    let mut report = ParseReport::default();
    let names = match engine.parse(&bytes, &mut report) {
        Ok(names) => names,
        Err(ParseError::InvalidJson(_)) => {
            return EngineOutcome::Failed("answered with invalid JSON");
        }
        Err(ParseError::WrongShape(_)) => {
            return EngineOutcome::Failed("answered with a model list of the wrong shape");
        }
    };
    EngineOutcome::Up(
        names
            .into_iter()
            .filter(|name| engine.launchable(name))
            .collect(),
    )
}

/// The ids in `rows` that `field` gives, trimmed, sorted and without repeats, by the
/// [`row_id`] rules. Rows that `hidden` selects are left out and counted as hidden; rows without
/// a usable id and repeats are skipped and counted.
fn model_ids<'a>(
    rows: &'a [Value],
    field: impl Fn(&'a Value) -> Option<&'a Value>,
    hidden: impl Fn(&Value) -> bool,
    report: &mut ParseReport,
) -> BTreeSet<String> {
    let mut ids = BTreeSet::new();
    for (index, row) in rows.iter().enumerate() {
        let id = if !row.is_object() {
            Err(SkipReason::NotAnObject)
        } else if hidden(row) {
            report.hidden_rows += 1;
            continue;
        } else {
            row_id(field(row))
        };
        let reason = match id {
            Ok(id) if ids.contains(&id) => SkipReason::DuplicateId(id),
            Ok(id) => {
                ids.insert(id);
                continue;
            }
            Err(reason) => reason,
        };
        report.skipped_rows.push(SkippedRow {
            file: None,
            index,
            reason,
        });
    }
    ids
}

/// The only posture a launch accepts for a vendor that the permission compiler does not know
/// (`launch_permissions_with_auto_approval` in `fl-wire`): `auto`, the default.
fn permission_modes() -> Vec<PermissionModeOption> {
    vec![PermissionModeOption {
        posture: Posture::Auto,
        is_default: true,
    }]
}

/// The `local` [`Catalog`]: Ollama and Lemonade models, asked live. See the module
/// documentation.
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct LocalCatalogAdapter;

impl Adapter for LocalCatalogAdapter {
    fn vendor_id(&self) -> &'static str {
        VENDOR
    }
}

impl LocalCatalogAdapter {
    fn catalog_of(models: Vec<ModelOption>, models_source: Provenance) -> VendorCatalog {
        VendorCatalog {
            models,
            models_source,
            permission_modes: permission_modes(),
            // No presets: each preset carries a rule set (and a sandbox choice) that only the
            // permission compiler can apply, and local engines have none. A preset is never
            // offered without its rule set (`crate::catalog_common::default_presets`).
            permission_presets: Vec::new(),
            permission_source: Provenance::built_in(),
        }
    }
}

impl Catalog for LocalCatalogAdapter {
    /// FerroDeck has no label for local engines in its vendor list today. Slate is the neutral
    /// colour that no other vendor uses.
    fn descriptor(&self) -> AdapterDescriptor {
        AdapterDescriptor {
            label: "Local models".to_owned(),
            colour: ColourToken::Slate,
        }
    }

    fn built_in(&self) -> VendorCatalog {
        Self::catalog_of(Vec::new(), Provenance::built_in())
    }

    fn catalog(&self, cx: &CatalogContext<'_>) -> Result<VendorCatalog, VendorAdapterError> {
        let (catalog, report) = Self::assemble(probe(cx)?)?;
        log_parse_report(VENDOR, &report, ReportSource::LiveProbe);
        Ok(catalog)
    }

    /// Nothing is read from files: the models come from the engines' HTTP answers.
    fn reads_vendor_files(&self) -> bool {
        false
    }
}

impl LocalCatalogAdapter {
    /// The catalog (or the error) for the engines' outcomes, and what was left out. See the
    /// module documentation for the rules.
    fn assemble(probe: Probe) -> Result<(VendorCatalog, ParseReport), VendorAdapterError> {
        let observed_at = SystemTime::now();
        let mut list = ModelList::default();
        let mut report = ParseReport::default();
        let mut answered = false;
        let mut misconfigured = Vec::new();
        let mut failed = Vec::new();
        let mut silent = Vec::new();
        for (engine, outcome) in probe.outcomes {
            match outcome {
                EngineOutcome::Up(names) => {
                    answered = true;
                    for name in names {
                        let id = format!("{}:{name}", engine.id());
                        if list.contains(&id) {
                            continue;
                        }
                        list.push(
                            ModelOption {
                                id,
                                label: Some(format!("{name} ({})", engine.label())),
                                is_default: false,
                                efforts: Vec::new(),
                                default_effort: None,
                                effort_required: false,
                                context_window: None,
                                selectable_windows: Vec::new(),
                            },
                            &mut report,
                        );
                    }
                }
                EngineOutcome::Down => {}
                EngineOutcome::Silent(problem) => {
                    silent.push(format!("the {} engine {problem}", engine.label()));
                }
                EngineOutcome::Failed(problem) => {
                    failed.push(format!("the {} engine {problem}", engine.label()));
                }
                EngineOutcome::Misconfigured(var) => {
                    misconfigured.push(format!(
                        "`{var}` is not a usable {} address",
                        engine.label()
                    ));
                }
            }
        }
        if !answered && !misconfigured.is_empty() {
            return Err(VendorAdapterError::InvalidConfig {
                vendor: VENDOR.to_owned(),
                reason: misconfigured.join("; "),
            });
        }
        if !answered && !failed.is_empty() {
            return Err(VendorAdapterError::Protocol {
                vendor: VENDOR.to_owned(),
                reason: failed.join("; "),
            });
        }
        if !answered && !silent.is_empty() {
            return Err(VendorAdapterError::Transport {
                vendor: VENDOR.to_owned(),
                reason: silent.join("; "),
            });
        }
        // An engine answered: the others that failed are counted, not hidden.
        report.failed_engines = misconfigured.len() + failed.len() + silent.len();
        let catalog = Self::catalog_of(
            list.finish(&mut report),
            Provenance {
                source: CatalogSource::Live,
                observed_at: Some(observed_at),
                max_age: Some(LIVE_MAX_AGE),
            },
        );
        // The parsers give only valid models; this guards that promise without echoing ids.
        catalog
            .validate()
            .map_err(|_| VendorAdapterError::Protocol {
                vendor: VENDOR.to_owned(),
                reason: "the local engines gave an invalid catalog".to_owned(),
            })?;
        Ok((catalog, report))
    }
}

#[cfg(test)]
mod tests;
