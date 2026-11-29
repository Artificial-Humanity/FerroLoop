//! The `Catalog` contract (#635 phase 2): registry lookup, the default `catalog`, the
//! `VendorCatalog::validate` invariants and the serialized JSON the Hub serves.

use std::ffi::OsString;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant, UNIX_EPOCH};

use ferrohost_contracts::{
    Adapter, AdapterDescriptor, Catalog, CatalogContext, CatalogError, CatalogRegistry,
    CatalogSource, ColourToken, EffortOption, MAX_JSON_MILLIS, ModelOption, PermissionModeOption,
    Posture, Provenance, VendorAdapterError, VendorCatalog,
};

/// A made-up vendor that only has a built-in catalog.
#[derive(Debug)]
struct Quill;

impl Adapter for Quill {
    fn vendor_id(&self) -> &'static str {
        "quill"
    }
}

impl Catalog for Quill {
    fn descriptor(&self) -> AdapterDescriptor {
        AdapterDescriptor {
            label: "Quill CLI".into(),
            colour: ColourToken::Teal,
        }
    }

    fn built_in(&self) -> VendorCatalog {
        catalog()
    }
}

/// A made-up vendor whose catalog reads a setting through the context.
#[derive(Debug)]
struct Ember;

impl Adapter for Ember {
    fn vendor_id(&self) -> &'static str {
        "ember"
    }
}

impl Catalog for Ember {
    fn descriptor(&self) -> AdapterDescriptor {
        AdapterDescriptor {
            label: "Ember".into(),
            colour: ColourToken::Amber,
        }
    }

    fn built_in(&self) -> VendorCatalog {
        VendorCatalog {
            models: Vec::new(),
            models_source: Provenance::built_in(),
            permission_modes: Vec::new(),
            permission_source: Provenance::built_in(),
        }
    }

    fn catalog(&self, cx: &CatalogContext<'_>) -> Result<VendorCatalog, VendorAdapterError> {
        let Some(model) = cx.var("EMBER_MODEL") else {
            return Err(VendorAdapterError::Transport {
                vendor: "ember".into(),
                reason: "no model setting".into(),
            });
        };
        let mut catalog = self.built_in();
        catalog.models.push(model_option(&model.to_string_lossy()));
        catalog.models_source = Provenance {
            source: CatalogSource::Live,
            observed_at: Some(UNIX_EPOCH + Duration::from_secs(1)),
            max_age: Some(Duration::from_secs(60)),
        };
        Ok(catalog)
    }
}

fn model_option(id: &str) -> ModelOption {
    ModelOption {
        id: id.into(),
        label: None,
        is_default: false,
        efforts: Vec::new(),
        default_effort: None,
        effort_required: false,
        context_window: None,
        selectable_windows: Vec::new(),
    }
}

fn effort(id: &str) -> EffortOption {
    EffortOption {
        id: id.into(),
        label: None,
    }
}

/// A catalog with every field set.
fn catalog() -> VendorCatalog {
    VendorCatalog {
        models: vec![
            ModelOption {
                id: "quill-large".into(),
                label: Some("Quill Large".into()),
                is_default: true,
                efforts: vec![
                    effort("low"),
                    EffortOption {
                        id: "high".into(),
                        label: Some("High".into()),
                    },
                ],
                default_effort: Some("low".into()),
                effort_required: true,
                context_window: Some(200_000),
                selectable_windows: vec![200_000, 1_000_000],
            },
            model_option("quill-small"),
        ],
        models_source: Provenance {
            source: CatalogSource::Cache,
            observed_at: Some(UNIX_EPOCH + Duration::from_millis(1_764_400_000_123)),
            max_age: Some(Duration::from_secs(3600)),
        },
        permission_modes: vec![
            PermissionModeOption {
                posture: Posture::Ask,
                is_default: false,
            },
            PermissionModeOption {
                posture: Posture::AcceptEdits,
                is_default: true,
            },
        ],
        permission_source: Provenance::built_in(),
    }
}

const CATALOG_JSON: &str = concat!(
    r#"{"models":["#,
    r#"{"id":"quill-large","label":"Quill Large","is_default":true,"#,
    r#""efforts":[{"id":"low","label":null},{"id":"high","label":"High"}],"#,
    r#""default_effort":"low","effort_required":true,"context_window":200000,"#,
    r#""selectable_windows":[200000,1000000]},"#,
    r#"{"id":"quill-small","label":null,"is_default":false,"efforts":[],"#,
    r#""default_effort":null,"effort_required":false,"context_window":null,"#,
    r#""selectable_windows":[]}],"#,
    r#""models_source":{"source":"cache","observed_at_ms":1764400000123,"max_age_ms":3600000},"#,
    r#""permission_modes":[{"posture":"ask","is_default":false},"#,
    r#"{"posture":"accept-edits","is_default":true}],"#,
    r#""permission_source":{"source":"built_in","observed_at_ms":null,"max_age_ms":null}}"#,
);

fn no_env(_: &str) -> Option<OsString> {
    None
}

fn context<'a>(env: &'a dyn Fn(&str) -> Option<OsString>) -> CatalogContext<'a> {
    CatalogContext::new(
        Some(Path::new("/nonexistent/home")),
        env,
        Instant::now() + Duration::from_secs(1),
    )
}

#[test]
fn registry_lookup_trims_and_ignores_ascii_case() {
    let mut registry = CatalogRegistry::default();
    assert!(registry.is_empty());
    registry.register(Arc::new(Quill));
    registry.register(Arc::new(Ember));
    for id in ["quill", "QUILL", " Quill\t"] {
        assert_eq!(
            registry.lookup(id).map(|a| a.vendor_id()),
            Some("quill"),
            "{id:?}"
        );
    }
    assert!(registry.lookup("qui").is_none());
    assert!(registry.lookup("").is_none());

    // Ordered by canonical id, not by registration order.
    let ids: Vec<_> = registry.iter().map(|a| a.vendor_id()).collect();
    assert_eq!(ids, ["ember", "quill"]);
    assert_eq!(registry.len(), 2);

    // Registering the same id again replaces the adapter.
    registry.register(Arc::new(Quill));
    assert_eq!(registry.len(), 2);
}

#[test]
fn default_catalog_is_the_built_in_catalog() {
    let quill = Quill;
    assert_eq!(quill.catalog(&context(&no_env)), Ok(quill.built_in()));
    assert_eq!(quill.built_in().validate(), Ok(()));
}

#[test]
fn catalog_reads_settings_through_the_context() {
    let env = |key: &str| (key == "EMBER_MODEL").then(|| OsString::from("ember-1"));
    let catalog = Ember.catalog(&context(&env)).unwrap();
    assert_eq!(catalog.models, [model_option("ember-1")]);
    assert_eq!(catalog.models_source.source, CatalogSource::Live);
    assert!(Ember.catalog(&context(&no_env)).is_err());

    let past = CatalogContext::new(None, &no_env, Instant::now());
    assert_eq!(past.remaining(), Duration::ZERO);
    assert!(context(&no_env).remaining() > Duration::ZERO);
}

#[test]
fn catalog_is_dyn_safe() {
    let adapters: Vec<Arc<dyn Catalog>> = vec![Arc::new(Quill), Arc::new(Ember)];
    let labels: Vec<_> = adapters.iter().map(|a| a.descriptor().label).collect();
    assert_eq!(labels, ["Quill CLI", "Ember"]);
    let shared: Arc<dyn Catalog> = Arc::new(Quill);
    let debug = format!("{shared:?}");
    assert_eq!(debug, "Quill");
    fn send_sync<T: Send + Sync + ?Sized>() {}
    send_sync::<dyn Catalog>();
    send_sync::<CatalogRegistry>();
}

#[test]
fn vendor_catalog_json_is_stable() {
    let value = catalog();
    assert_eq!(serde_json::to_string(&value).unwrap(), CATALOG_JSON);
    assert_eq!(
        serde_json::from_str::<VendorCatalog>(CATALOG_JSON).unwrap(),
        value
    );
}

#[test]
fn descriptor_and_source_json_is_stable() {
    assert_eq!(
        serde_json::to_string(&Quill.descriptor()).unwrap(),
        r#"{"label":"Quill CLI","colour":"teal"}"#
    );
    for (source, text) in [
        (CatalogSource::Live, "\"live\""),
        (CatalogSource::Cache, "\"cache\""),
        (CatalogSource::BuiltIn, "\"built_in\""),
    ] {
        assert_eq!(serde_json::to_string(&source).unwrap(), text);
        assert_eq!(serde_json::from_str::<CatalogSource>(text).unwrap(), source);
    }
    assert!(serde_json::from_str::<ColourToken>("\"Teal\"").is_err());
}

#[test]
fn provenance_rejects_times_it_cannot_represent() {
    let early = Provenance {
        source: CatalogSource::Live,
        observed_at: Some(UNIX_EPOCH - Duration::from_secs(1)),
        max_age: None,
    };
    assert!(serde_json::to_string(&early).is_err());
    // Sub-millisecond precision is dropped.
    let precise = Provenance {
        source: CatalogSource::Live,
        observed_at: Some(UNIX_EPOCH + Duration::from_micros(1_500)),
        max_age: Some(Duration::from_micros(2_500)),
    };
    assert_eq!(
        serde_json::to_string(&precise).unwrap(),
        r#"{"source":"live","observed_at_ms":1,"max_age_ms":2}"#
    );
}

#[test]
fn provenance_missing_times_read_as_none() {
    let value: Provenance = serde_json::from_str(r#"{"source":"built_in"}"#).unwrap();
    assert_eq!(value, Provenance::built_in());
    // Serialization still writes the absent times as `null`.
    assert_eq!(
        serde_json::to_string(&value).unwrap(),
        r#"{"source":"built_in","observed_at_ms":null,"max_age_ms":null}"#
    );
}

fn invalid(change: impl FnOnce(&mut VendorCatalog)) -> CatalogError {
    let mut value = catalog();
    change(&mut value);
    value.validate().unwrap_err()
}

#[test]
fn validate_accepts_a_full_and_an_empty_catalog() {
    assert_eq!(catalog().validate(), Ok(()));
    assert_eq!(Ember.built_in().validate(), Ok(()));
    // No default model is allowed: the vendor then picks.
    let mut value = catalog();
    value.models[0].is_default = false;
    assert_eq!(value.validate(), Ok(()));
    // Selectable windows without a known default window are allowed.
    value.models[0].context_window = None;
    assert_eq!(value.validate(), Ok(()));
    // A default window without a choice of windows is allowed.
    value.models[1].context_window = Some(128_000);
    assert_eq!(value.validate(), Ok(()));
}

#[test]
fn validate_rejects_bad_model_ids() {
    assert_eq!(
        invalid(|c| c.models[1].id = " ".into()),
        CatalogError::EmptyModelId
    );
    assert_eq!(
        invalid(|c| c.models[1].id = "quill-large".into()),
        CatalogError::DuplicateModelId("quill-large".into())
    );
}

#[test]
fn validate_rejects_two_default_models() {
    assert_eq!(
        invalid(|c| c.models[1].is_default = true),
        CatalogError::MultipleDefaultModels
    );
}

#[test]
fn validate_rejects_bad_efforts() {
    let model = || "quill-large".to_string();
    assert_eq!(
        invalid(|c| c.models[0].efforts.push(effort(""))),
        CatalogError::EmptyEffortId { model: model() }
    );
    assert_eq!(
        invalid(|c| c.models[0].efforts.push(effort("low"))),
        CatalogError::DuplicateEffortId {
            model: model(),
            effort: "low".into()
        }
    );
    assert_eq!(
        invalid(|c| c.models[0].default_effort = Some("max".into())),
        CatalogError::UnknownDefaultEffort {
            model: model(),
            effort: "max".into()
        }
    );
    assert_eq!(
        invalid(|c| c.models[1].effort_required = true),
        CatalogError::EffortRequiredWithoutEfforts {
            model: "quill-small".into()
        }
    );
}

#[test]
fn validate_rejects_a_default_window_that_is_not_selectable() {
    assert_eq!(
        invalid(|c| c.models[0].context_window = Some(64_000)),
        CatalogError::ContextWindowNotSelectable {
            model: "quill-large".into(),
            window: 64_000
        }
    );
}

#[test]
fn validate_rejects_a_zero_context_window() {
    let zero = || CatalogError::ZeroContextWindow {
        model: "quill-large".into(),
    };
    assert_eq!(invalid(|c| c.models[0].context_window = Some(0)), zero());
    assert_eq!(invalid(|c| c.models[0].selectable_windows.push(0)), zero());
    // A zero default window is rejected even without a choice of windows.
    assert_eq!(
        invalid(|c| {
            c.models[0].selectable_windows.clear();
            c.models[0].context_window = Some(0);
        }),
        zero()
    );
}

#[test]
fn validate_rejects_duplicate_selectable_windows() {
    assert_eq!(
        invalid(|c| c.models[0].selectable_windows.push(1_000_000)),
        CatalogError::DuplicateContextWindow {
            model: "quill-large".into(),
            window: 1_000_000
        }
    );
}

#[test]
fn validate_rejects_provenance_json_cannot_carry() {
    let limit = Duration::from_millis(MAX_JSON_MILLIS);
    let over = limit + Duration::from_millis(1);
    type Field = fn(&mut VendorCatalog) -> &mut Provenance;
    let fields: [(&str, Field); 2] = [
        ("models_source", |c| &mut c.models_source),
        ("permission_source", |c| &mut c.permission_source),
    ];
    for (name, field) in fields {
        assert_eq!(
            invalid(|c| field(c).observed_at = Some(UNIX_EPOCH - Duration::from_millis(1))),
            CatalogError::ObservedBeforeEpoch { provenance: name }
        );
        assert_eq!(
            invalid(|c| field(c).observed_at = Some(UNIX_EPOCH + over)),
            CatalogError::ObservedAtOutOfRange { provenance: name }
        );
        assert_eq!(
            invalid(|c| field(c).max_age = Some(over)),
            CatalogError::MaxAgeOutOfRange { provenance: name }
        );

        // The limit itself is accepted.
        let mut value = catalog();
        *field(&mut value) = Provenance {
            source: CatalogSource::Live,
            observed_at: Some(UNIX_EPOCH + limit),
            max_age: Some(limit),
        };
        assert_eq!(value.validate(), Ok(()));
    }
}

#[test]
fn validate_rejects_bad_postures() {
    assert_eq!(
        invalid(|c| c.permission_modes.push(PermissionModeOption {
            posture: Posture::Ask,
            is_default: false,
        })),
        CatalogError::DuplicatePosture(Posture::Ask)
    );
    assert_eq!(
        invalid(|c| c.permission_modes[0].is_default = true),
        CatalogError::MultipleDefaultPostures
    );
}

#[test]
fn catalog_errors_name_the_value() {
    assert_eq!(
        CatalogError::UnknownDefaultEffort {
            model: "m".into(),
            effort: "e".into()
        }
        .to_string(),
        "model `m` defaults to effort `e`, which it does not list"
    );
    assert_eq!(
        CatalogError::DuplicatePosture(Posture::AcceptEdits).to_string(),
        "posture `accept-edits` is listed more than once"
    );
}
