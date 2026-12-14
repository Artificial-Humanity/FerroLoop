//! Codex model catalog from the CLI's own `~/.codex/models_cache.json`.
//!
//! Models are kept in file order when their visibility is exactly `"list"`. The first listed
//! row for a trimmed, case-sensitive slug wins. The cache supplies display names, efforts and
//! context windows. Codex chooses its default model at launch, and its maximum context window
//! does not represent a selectable size.
//!
//! The adapter always reads the cache under the supplied home directory. Valid RFC 3339
//! `fetched_at` values supply the observation time, with the file mtime as a fallback.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use ferrohost_adapter_support::cache::{cache_provenance, read_cache_file};
use ferrohost_adapter_support::catalog::{
    ModelList, ParseError, ParseReport, ParsedCatalog, SkipReason, SkippedRow, context_window,
    effort, label, parse_efforts, trimmed_id,
};
use ferrohost_codex_model_evidence::{
    BUILT_IN_MODEL_IDS, DEFAULT_MODEL_CACHE_PATH, ModelCacheRow, model_rows,
};
use ferrohost_contracts::{
    Adapter, AdapterDescriptor, AutoApproval, Catalog, CatalogContext, CatalogPermissionMetadata,
    ColourToken, EffortOption, MAX_JSON_SAFE_INTEGER, ModelOption, PermissionAxis, Posture,
    Provenance, SandboxChoice, TailoredPermissionPreset, TailoredPresetNote, VendorAdapterError,
    VendorCatalog,
};
use serde_json::Value;

/// Efforts offered for each built-in model. Codex chooses an effort for an unpinned launch.
const CODEX_BUILT_IN_EFFORTS: [&str; 4] = ["low", "medium", "high", "xhigh"];

const CODEX_APPROVAL_NOTES: &[TailoredPresetNote] = &[
    TailoredPresetNote::HostedWritableRoots,
    TailoredPresetNote::Text("Codex settings govern MCP approvals."),
    TailoredPresetNote::VendorSettings,
];

/// Codex models and efforts from the CLI's model cache, with a built-in fallback.
/// The application supplies portable permission choices separately. The cache has no maximum
/// age because the CLI rewrites the file when it refreshes the list.
#[derive(Debug, Default, Clone, Copy)]
pub struct CodexCatalogAdapter {
    report_parse: Option<fn(&ParseReport)>,
}

impl CodexCatalogAdapter {
    /// Native launch facts and candidate presets for the permission catalog compiler.
    pub const PERMISSION_METADATA: CatalogPermissionMetadata = CatalogPermissionMetadata {
        remote_app_server: true,
        tailored_presets: &Self::TAILORED_PERMISSION_PRESETS,
    };

    /// Codex's workspace approval modes, including the original reviewer-inheriting preset. The
    /// pinned choices share a workspace sandbox and differ in who reviews eligible requests.
    /// None pins network access, writable roots or command rules.
    const TAILORED_PERMISSION_PRESETS: [TailoredPermissionPreset; 3] = [
        TailoredPermissionPreset {
            id: "codex-accept-edits",
            label: "Use Codex approval settings",
            description: "Edits files and runs commands in the workspace sandbox. The reviewer follows \
                          Codex settings.",
            notes: CODEX_APPROVAL_NOTES,
            posture: Posture::AcceptEdits,
            sandbox: SandboxChoice::VendorDefault,
            auto_approval: None,
            describes: &[
                (PermissionAxis::Posture, &["-a", "on-request"]),
                (PermissionAxis::Sandbox, &["-s", "workspace-write"]),
            ],
        },
        TailoredPermissionPreset {
            id: "codex-ask-for-approval",
            label: "Ask for approval",
            description: "Uses the workspace sandbox and asks you to review eligible approval requests.",
            notes: CODEX_APPROVAL_NOTES,
            posture: Posture::Auto,
            sandbox: SandboxChoice::VendorDefault,
            auto_approval: Some(AutoApproval::AskHuman),
            describes: &[
                (
                    PermissionAxis::ApprovalReviewer,
                    &["-c", r#"approvals_reviewer="user""#],
                ),
                (PermissionAxis::Sandbox, &["-s", "workspace-write"]),
            ],
        },
        TailoredPermissionPreset {
            id: "codex-approve-for-me",
            label: "Approve for me",
            description: "Uses the workspace sandbox and sends eligible approval requests to Codex's \
                          automatic reviewer.",
            notes: CODEX_APPROVAL_NOTES,
            posture: Posture::Auto,
            sandbox: SandboxChoice::VendorDefault,
            auto_approval: Some(AutoApproval::VendorReviewer),
            describes: &[
                (PermissionAxis::Posture, &["--approve-for-me"]),
                (PermissionAxis::Sandbox, &["--approve-for-me"]),
            ],
        },
    ];

    /// Send diagnostics after a successful parse, including an empty list that falls back to
    /// the built-in models. Missing caches, failed reads and failed parses do not report.
    pub fn with_parse_report(report_parse: fn(&ParseReport)) -> Self {
        Self {
            report_parse: Some(report_parse),
        }
    }
}

impl Adapter for CodexCatalogAdapter {
    fn vendor_id(&self) -> &'static str {
        "codex"
    }
}

impl Catalog for CodexCatalogAdapter {
    fn descriptor(&self) -> AdapterDescriptor {
        AdapterDescriptor {
            label: "OpenAI Codex".to_owned(),
            colour: ColourToken::Teal,
        }
    }

    fn built_in(&self) -> VendorCatalog {
        codex_catalog(
            BUILT_IN_MODEL_IDS
                .into_iter()
                .map(|id| ModelOption {
                    id: id.to_owned(),
                    label: None,
                    is_default: false,
                    efforts: CODEX_BUILT_IN_EFFORTS.into_iter().map(effort).collect(),
                    default_effort: None,
                    effort_required: false,
                    context_window: None,
                    selectable_windows: Vec::new(),
                })
                .collect(),
            Provenance::built_in(),
        )
    }

    /// `<home>/.codex/models_cache.json`, parsed by `parse_codex_models_cache`. A missing file,
    /// no home, or a file with no listed model gives [`Catalog::built_in`]. A file that is not
    /// JSON or has no `models` array is a `Protocol` error with fixed text: no file content is
    /// ever put in an error.
    fn catalog(&self, cx: &CatalogContext<'_>) -> Result<VendorCatalog, VendorAdapterError> {
        let vendor = self.vendor_id();
        let Some((bytes, meta)) = read_cache_file(cx, vendor, DEFAULT_MODEL_CACHE_PATH)? else {
            return Ok(self.built_in());
        };
        let protocol = |problem: &str| VendorAdapterError::Protocol {
            vendor: vendor.to_owned(),
            reason: format!("codex model cache `~/{DEFAULT_MODEL_CACHE_PATH}` {problem}"),
        };
        let parsed = parse_codex_models_cache(&bytes).map_err(|error| {
            protocol(match error {
                ParseError::InvalidJson(_) => "is not valid JSON",
                ParseError::WrongShape(_) => "has the wrong shape",
            })
        })?;
        if let Some(report_parse) = self.report_parse {
            report_parse(&parsed.report);
        }
        if parsed.models.is_empty() {
            return Ok(self.built_in());
        }
        let observed_at = parsed.fetched_at.or_else(|| meta.modified().ok());
        let catalog = codex_catalog(parsed.models, cache_provenance(observed_at, None));
        // The parser only gives valid models; this guards that promise without echoing ids.
        catalog
            .validate()
            .map_err(|_| protocol("gives an invalid catalog"))?;
        Ok(catalog)
    }

    /// The CLI writes and rewrites `~/.codex/models_cache.json` at any time.
    fn reads_vendor_files(&self) -> bool {
        true
    }
}

fn codex_catalog(models: Vec<ModelOption>, models_source: Provenance) -> VendorCatalog {
    VendorCatalog {
        models,
        models_source,
        permission_modes: Vec::new(),
        permission_presets: Vec::new(),
        permission_source: Provenance::built_in(),
    }
}

/// Parse the bytes of a Codex `models_cache.json`. Fails only when the bytes are not JSON or the
/// top level is not an object with a `models` array; bad rows are left out and reported.
fn parse_codex_models_cache(bytes: &[u8]) -> Result<ParsedCatalog, ParseError> {
    let root: Value =
        serde_json::from_slice(bytes).map_err(|error| ParseError::InvalidJson(error.classify()))?;
    let root = root
        .as_object()
        .ok_or(ParseError::WrongShape("the top level is not a JSON object"))?;
    let rows = model_rows(root).ok_or(ParseError::WrongShape(
        "`models` is missing or not an array",
    ))?;

    let mut report = ParseReport::default();
    let fetched_at = match root.get("fetched_at").filter(|v| !v.is_null()) {
        None => None,
        Some(value) => {
            let time = value.as_str().and_then(parse_fetched_at);
            report.invalid_fetched_at = time.is_none();
            time
        }
    };

    let mut list = ModelList::default();
    for (index, row) in rows.iter().enumerate() {
        let skip = |reason| SkippedRow {
            file: None,
            index,
            reason,
        };
        let Some(row) = row.as_object() else {
            report.skipped_rows.push(skip(SkipReason::NotAnObject));
            continue;
        };
        let evidence = ModelCacheRow::from_object(row);
        if !evidence.is_listed {
            report.hidden_rows += 1;
            continue;
        }
        let id = match trimmed_id(evidence.slug) {
            Ok(id) => id,
            Err(reason) => {
                report.skipped_rows.push(skip(reason));
                continue;
            }
        };
        if list.contains(&id) {
            report.skipped_rows.push(skip(SkipReason::DuplicateId(id)));
            continue;
        }
        let levels = row
            .get("supported_reasoning_levels")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or_default();
        let efforts = parse_efforts(levels.iter().map(effort_id), &mut report);
        let default_effort =
            default_effort(row.get("default_reasoning_level"), &efforts, &mut report);
        let model = ModelOption {
            id,
            label: label(row.get("display_name"), &mut report),
            is_default: false,
            efforts,
            default_effort,
            effort_required: false,
            context_window: context_window(evidence.context_window, &mut report),
            selectable_windows: Vec::new(),
        };
        list.push(model, &mut report);
    }
    Ok(ParsedCatalog {
        models: list.finish(&mut report),
        fetched_at,
        report,
    })
}

/// A `supported_reasoning_levels` entry: `{"effort": "low", "description": …}`, or a bare
/// string.
fn effort_id(entry: &Value) -> Option<String> {
    entry
        .as_str()
        .or_else(|| entry.get("effort").and_then(Value::as_str))
        .map(ToOwned::to_owned)
}

/// Keep the cache's default only if the resulting effort list includes it.
fn default_effort(
    value: Option<&Value>,
    efforts: &[EffortOption],
    report: &mut ParseReport,
) -> Option<String> {
    let default = value
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())?;
    if efforts.iter().any(|effort| effort.id == default) {
        Some(default.to_owned())
    } else {
        report.unlisted_default_efforts += 1;
        None
    }
}

/// An RFC 3339 time within the range a `Provenance::observed_at` accepts.
fn parse_fetched_at(text: &str) -> Option<SystemTime> {
    let time = chrono::DateTime::parse_from_rfc3339(text.trim()).ok()?;
    let millis = u64::try_from(time.timestamp_millis()).ok()?;
    if millis > MAX_JSON_SAFE_INTEGER {
        return None;
    }
    let nanos = time.timestamp_subsec_nanos() % 1_000_000;
    UNIX_EPOCH.checked_add(Duration::from_millis(millis) + Duration::from_nanos(u64::from(nanos)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ferrohost_contracts::{MAX_EFFORTS_PER_MODEL, MAX_LABEL_BYTES, MAX_MODELS};
    use serde_json::error::Category;
    use serde_json::json;

    const FIXTURE: &[u8] = include_bytes!("../tests/fixtures/models_cache.json");

    fn efforts(ids: &[&str]) -> Vec<EffortOption> {
        ids.iter().map(|id| effort(id)).collect()
    }

    fn assert_valid(models: Vec<ModelOption>, observed_at: Option<SystemTime>) {
        codex_catalog(models, cache_provenance(observed_at, None))
            .validate()
            .expect("parsed catalog validates");
    }

    fn model(id: &str, label: Option<&str>) -> ModelOption {
        ModelOption {
            id: id.to_owned(),
            label: label.map(ToOwned::to_owned),
            is_default: false,
            efforts: Vec::new(),
            default_effort: None,
            effort_required: false,
            context_window: None,
            selectable_windows: Vec::new(),
        }
    }

    #[test]
    fn fixture_parses_to_the_listed_models_in_cache_order() {
        let parsed = parse_codex_models_cache(FIXTURE).unwrap();
        let all = ["low", "medium", "high", "xhigh", "max", "ultra"];
        let expected = vec![
            ModelOption {
                efforts: efforts(&all),
                default_effort: Some("low".into()),
                context_window: Some(500_000),
                ..model("gpt-9-sol", Some("GPT-9-Sol"))
            },
            ModelOption {
                // `default_reasoning_level` is `max`, which this model does not list.
                efforts: efforts(&["low", "medium", "high"]),
                context_window: Some(272_000),
                ..model("gpt-9-astra", None)
            },
            ModelOption {
                // A repeated `medium` and a blank effort are dropped; the window is 0.
                efforts: efforts(&["low", "medium", "high"]),
                default_effort: Some("medium".into()),
                ..model("gpt-8-luna", Some("GPT-8 Luna"))
            },
            ModelOption {
                // Bare-string levels are read too; the padded slug is trimmed.
                efforts: efforts(&["low", "high"]),
                default_effort: Some("high".into()),
                context_window: Some(128_000),
                ..model("gpt-8-terra", Some("GPT-8 Terra"))
            },
        ];
        assert_eq!(parsed.models, expected);
        assert_eq!(
            parsed.fetched_at,
            Some(
                UNIX_EPOCH
                    + Duration::from_millis(1_795_867_200_123)
                    + Duration::from_nanos(456_789)
            )
        );
        let report = &parsed.report;
        assert_eq!(
            report.hidden_rows, 2,
            "a `hide` row and a row with no visibility"
        );
        assert_eq!(
            report.skipped_rows,
            vec![
                SkippedRow {
                    file: None,
                    index: 3,
                    reason: SkipReason::DuplicateId("gpt-9-sol".into()),
                },
                SkippedRow {
                    file: None,
                    index: 4,
                    reason: SkipReason::MissingId,
                },
                SkippedRow {
                    file: None,
                    index: 6,
                    reason: SkipReason::NotAnObject,
                },
            ]
        );
        assert_eq!(report.skipped_efforts, 2);
        assert_eq!(report.unlisted_default_efforts, 1);
        assert_eq!(report.invalid_context_windows, 1);
        assert_eq!(report.extra_default_models, 0);
        assert_eq!(report.truncated_models, 0);
        assert!(!report.invalid_fetched_at);
        assert_valid(parsed.models, parsed.fetched_at);
    }

    #[test]
    fn malformed_json_is_an_error() {
        assert_eq!(
            parse_codex_models_cache(b"{ \"models\": [ ").err(),
            Some(ParseError::InvalidJson(Category::Eof))
        );
        assert_eq!(
            parse_codex_models_cache(b"").err(),
            Some(ParseError::InvalidJson(Category::Eof))
        );
        // The error keeps serde's category, never the file content that serde's message quotes.
        let error = parse_codex_models_cache(b"{\"models\": [TOPSECRET-token-abc]}").unwrap_err();
        assert_eq!(error, ParseError::InvalidJson(Category::Syntax));
        assert_eq!(
            error.to_string(),
            "the file is not valid JSON (Syntax error)"
        );
    }

    #[test]
    fn wrong_top_level_shape_is_an_error() {
        for bytes in [
            &b"[]"[..],
            b"\"models\"",
            b"{}",
            b"{\"models\": {}}",
            b"{\"models\": null}",
        ] {
            assert!(
                matches!(
                    parse_codex_models_cache(bytes),
                    Err(ParseError::WrongShape(_))
                ),
                "{}",
                String::from_utf8_lossy(bytes)
            );
        }
    }

    #[test]
    fn an_empty_model_list_is_an_empty_catalog() {
        let parsed = parse_codex_models_cache(br#"{"models": []}"#).unwrap();
        assert_eq!(parsed, ParsedCatalog::default());
    }

    #[test]
    fn bad_fetched_at_is_dropped_and_reported() {
        for fetched_at in [json!("yesterday"), json!(12), json!("1960-01-01T00:00:00Z")] {
            let bytes = json!({"fetched_at": fetched_at, "models": []}).to_string();
            let parsed = parse_codex_models_cache(bytes.as_bytes()).unwrap();
            assert_eq!(parsed.fetched_at, None, "{fetched_at}");
            assert!(parsed.report.invalid_fetched_at, "{fetched_at}");
        }
        let parsed = parse_codex_models_cache(br#"{"fetched_at": null, "models": []}"#).unwrap();
        assert!(!parsed.report.invalid_fetched_at);
    }

    #[test]
    fn over_limit_input_is_truncated_and_still_validates() {
        let long_label = "é".repeat(MAX_LABEL_BYTES); // 2 bytes per character
        let mut rows = vec![
            json!({"slug": "x".repeat(200), "visibility": "list"}),
            json!({
                "slug": "many-efforts",
                "visibility": "list",
                "display_name": long_label,
                "supported_reasoning_levels": (0..40).map(|i| json!({"effort": format!("e{i}")})).collect::<Vec<_>>(),
                "default_reasoning_level": "e39",
                "context_window": MAX_JSON_SAFE_INTEGER + 1,
            }),
        ];
        rows.extend((0..300).map(|i| json!({"slug": format!("m{i:03}"), "visibility": "list"})));
        let bytes = json!({"models": rows}).to_string();
        let parsed = parse_codex_models_cache(bytes.as_bytes()).unwrap();

        assert_eq!(parsed.models.len(), MAX_MODELS);
        assert_eq!(parsed.models[0].id, "many-efforts");
        assert_eq!(parsed.models[1].id, "m000");
        assert_eq!(parsed.models[MAX_MODELS - 1].id, "m254");
        let first = &parsed.models[0];
        assert_eq!(first.efforts.len(), MAX_EFFORTS_PER_MODEL);
        assert_eq!(first.efforts[31].id, "e31");
        assert_eq!(first.default_effort, None, "e39 was cut");
        assert_eq!(first.context_window, None);
        assert_eq!(first.label.as_deref(), Some("é".repeat(128).as_str()));

        let report = &parsed.report;
        assert_eq!(
            report.skipped_rows,
            vec![SkippedRow {
                file: None,
                index: 0,
                reason: SkipReason::IdTooLong { len: 200 },
            }]
        );
        assert_eq!(report.truncated_models, 301 - MAX_MODELS);
        assert_eq!(report.skipped_efforts, 40 - MAX_EFFORTS_PER_MODEL);
        assert_eq!(report.unlisted_default_efforts, 1);
        assert_eq!(report.invalid_context_windows, 1);
        assert_eq!(report.truncated_labels, 1);
        assert_valid(parsed.models, None);
    }

    #[test]
    fn a_hidden_row_does_not_claim_its_slug() {
        let bytes = json!({"models": [
            {"slug": "a", "visibility": "hide", "display_name": "Hidden A"},
            {"slug": "a", "visibility": "list", "display_name": "Listed A"},
        ]})
        .to_string();
        let parsed = parse_codex_models_cache(bytes.as_bytes()).unwrap();
        assert_eq!(parsed.models, vec![model("a", Some("Listed A"))]);
        assert_eq!(parsed.report.hidden_rows, 1);
        assert!(parsed.report.skipped_rows.is_empty());
    }

    /// `validate()` refuses control characters, so a row whose slug has one is skipped, an
    /// effort with one is left out and a label with one is dropped; the rest still validates.
    #[test]
    fn control_characters_are_left_out() {
        let bytes = json!({"models": [
            {"slug": "gpt-\u{1b}[2J", "visibility": "list"},
            {"slug": "gpt-a", "visibility": "list", "display_name": "GPT\u{7}A",
             "supported_reasoning_levels": [{"effort": "low"}, {"effort": "hi\u{0}gh"}],
             "default_reasoning_level": "hi\u{0}gh"},
        ]})
        .to_string();
        let parsed = parse_codex_models_cache(bytes.as_bytes()).unwrap();
        assert_eq!(
            parsed.models,
            vec![ModelOption {
                efforts: efforts(&["low"]),
                ..model("gpt-a", None)
            }]
        );
        assert_eq!(
            parsed.report.skipped_rows,
            vec![SkippedRow {
                file: None,
                index: 0,
                reason: SkipReason::ControlCharacter,
            }]
        );
        assert_eq!(parsed.report.control_character_labels, 1);
        assert_eq!(parsed.report.skipped_efforts, 1);
        assert_eq!(parsed.report.unlisted_default_efforts, 1);
        assert_valid(parsed.models, None);
    }
}
