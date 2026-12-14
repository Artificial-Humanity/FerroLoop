//! The `Catalog` contract (#635 phase 2): registry lookup, the default `catalog`, the
//! `VendorCatalog::validate` invariants and the serialized JSON the Hub serves.

use std::ffi::OsString;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant, UNIX_EPOCH};

use ferrohost_contracts::{
    Adapter, AdapterDescriptor, AutoApproval, Catalog, CatalogContext, CatalogError,
    CatalogRegistry, CatalogSource, ColourToken, EffortOption, MAX_DESCRIPTION_BYTES,
    MAX_EFFORTS_PER_MODEL, MAX_ID_BYTES, MAX_JSON_SAFE_INTEGER, MAX_LABEL_BYTES, MAX_MODELS,
    MAX_PERMISSION_PRESETS, MAX_SELECTABLE_WINDOWS, ModelOption, PermissionModeOption,
    PermissionPreset, Posture, Provenance, RulePreset, SandboxChoice, UnenforcedDefaults,
    VendorAdapterError, VendorCatalog,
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
            permission_presets: Vec::new(),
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

fn preset(id: &str, posture: Posture) -> PermissionPreset {
    PermissionPreset {
        id: id.into(),
        label: format!("Preset {id}"),
        description: None,
        posture,
        sandbox: SandboxChoice::VendorDefault,
        auto_approval: None,
        rules: None,
        unenforced_defaults: UnenforcedDefaults::Refuse,
        requires_confirmation: false,
        is_default: false,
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
        permission_presets: vec![
            PermissionPreset {
                id: "careful".into(),
                label: "Careful".into(),
                description: Some("Asks first.".into()),
                posture: Posture::Ask,
                sandbox: SandboxChoice::VendorDefault,
                auto_approval: None,
                rules: Some(RulePreset::ReadOnly),
                unenforced_defaults: UnenforcedDefaults::Acknowledge,
                requires_confirmation: false,
                is_default: true,
            },
            PermissionPreset {
                id: "loose".into(),
                label: "Loose".into(),
                description: None,
                posture: Posture::AcceptEdits,
                sandbox: SandboxChoice::Off,
                auto_approval: None,
                rules: None,
                unenforced_defaults: UnenforcedDefaults::Refuse,
                requires_confirmation: true,
                is_default: false,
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
    r#""permission_presets":[{"id":"careful","label":"Careful","description":"Asks first.","#,
    r#""posture":"ask","sandbox":"vendor-default","rules":"read-only","#,
    r#""unenforced_defaults":"acknowledge","requires_confirmation":false,"is_default":true},"#,
    r#"{"id":"loose","label":"Loose","description":null,"posture":"accept-edits","#,
    r#""sandbox":"off","rules":null,"unenforced_defaults":"refuse","requires_confirmation":true,"#,
    r#""is_default":false}],"#,
    r#""permission_source":{"source":"built_in","observed_at_ms":null,"max_age_ms":null}}"#,
);

fn no_env(_: &str) -> Option<OsString> {
    None
}

type Env = dyn Fn(&str) -> Option<OsString> + Send + Sync;

fn context(env: &Env) -> CatalogContext<'_> {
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

/// A made-up vendor whose id is not in canonical form.
#[derive(Debug)]
struct Inkwell;

impl Adapter for Inkwell {
    fn vendor_id(&self) -> &'static str {
        " InkWell "
    }
}

impl Catalog for Inkwell {
    fn descriptor(&self) -> AdapterDescriptor {
        AdapterDescriptor {
            label: "Inkwell".into(),
            colour: ColourToken::Indigo,
        }
    }

    fn built_in(&self) -> VendorCatalog {
        Ember.built_in()
    }
}

#[test]
fn registry_canonicalizes_the_registered_id() {
    let mut registry = CatalogRegistry::default();
    registry.register(Arc::new(Inkwell));
    for id in ["inkwell", "INKWELL", " InkWell "] {
        assert!(registry.lookup(id).is_some(), "{id:?}");
    }
}

#[test]
fn default_catalog_is_the_built_in_catalog() {
    let quill = Quill;
    assert_eq!(quill.catalog(&context(&no_env)), Ok(quill.built_in()));
    assert_eq!(quill.built_in().validate(), Ok(()));
}

#[test]
fn reads_vendor_files_is_false_by_default() {
    assert!(!Quill.reads_vendor_files());
    assert!(!Ember.reads_vendor_files());
    let shared: Arc<dyn Catalog> = Arc::new(Quill);
    assert!(!shared.reads_vendor_files());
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
    // The Hub moves a context into a blocking task.
    send_sync::<CatalogContext<'_>>();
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
fn explicit_preset_reviewer_is_serialized() {
    let pinned = PermissionPreset {
        auto_approval: Some(AutoApproval::AskHuman),
        ..preset("review", Posture::Auto)
    };
    let json = serde_json::to_value(&pinned).unwrap();
    assert_eq!(json["auto_approval"], "ask-human");
    assert_eq!(
        serde_json::from_value::<PermissionPreset>(json).unwrap(),
        pinned
    );
}

#[test]
fn minimal_json_reads_defaults() {
    let model: ModelOption = serde_json::from_str(r#"{"id":"m"}"#).unwrap();
    assert_eq!(model, model_option("m"));

    let effort: EffortOption = serde_json::from_str(r#"{"id":"low"}"#).unwrap();
    assert_eq!(effort, self::effort("low"));

    let mode: PermissionModeOption = serde_json::from_str(r#"{"posture":"ask"}"#).unwrap();
    assert_eq!(
        mode,
        PermissionModeOption {
            posture: Posture::Ask,
            is_default: false
        }
    );

    let minimal = concat!(
        r#"{"models_source":{"source":"built_in"},"#,
        r#""permission_source":{"source":"built_in"}}"#,
    );
    let catalog: VendorCatalog = serde_json::from_str(minimal).unwrap();
    assert_eq!(catalog, Ember.built_in());

    // Absent and `null` rules both read as the vendor's default rules.
    for json in [
        r#"{"id":"p","label":"Preset p","posture":"ask","sandbox":"vendor-default"}"#,
        r#"{"id":"p","label":"Preset p","posture":"ask","sandbox":"vendor-default","rules":null}"#,
    ] {
        let preset: PermissionPreset = serde_json::from_str(json).unwrap();
        assert_eq!(preset, self::preset("p", Posture::Ask), "{json}");
    }
    let preset: PermissionPreset = serde_json::from_str(
        r#"{"id":"p","label":"Preset p","posture":"ask","sandbox":"vendor-default","rules":"workspace"}"#,
    )
    .unwrap();
    assert_eq!(preset.rules, Some(RulePreset::Workspace));
    // A preset serialized before `unenforced_defaults` existed refuses unenforced defaults.
    assert_eq!(preset.unenforced_defaults, UnenforcedDefaults::Refuse);
    let mut old = serde_json::to_value(self::catalog()).unwrap();
    for preset in old["permission_presets"].as_array_mut().unwrap() {
        preset
            .as_object_mut()
            .unwrap()
            .remove("unenforced_defaults");
    }
    let old: VendorCatalog = serde_json::from_value(old).unwrap();
    assert!(
        old.permission_presets
            .iter()
            .all(|p| p.unenforced_defaults == UnenforcedDefaults::Refuse)
    );
    assert!(
        serde_json::from_str::<PermissionPreset>(
            r#"{"id":"p","label":"P","posture":"ask","sandbox":"off","unenforced_defaults":"ignore"}"#,
        )
        .is_err()
    );

    // A catalog serialized before `permission_presets` existed reads with none.
    let mut value = serde_json::to_value(catalog_without_presets()).unwrap();
    value.as_object_mut().unwrap().remove("permission_presets");
    assert_eq!(
        serde_json::from_value::<VendorCatalog>(value).unwrap(),
        catalog_without_presets()
    );
}

fn catalog_without_presets() -> VendorCatalog {
    let mut value = catalog();
    value.permission_presets.clear();
    value
}

#[test]
fn json_requires_ids_postures_and_provenance() {
    assert!(serde_json::from_str::<ModelOption>(r#"{"label":"M"}"#).is_err());
    assert!(serde_json::from_str::<EffortOption>(r#"{"label":"Low"}"#).is_err());
    assert!(serde_json::from_str::<PermissionModeOption>(r#"{"is_default":true}"#).is_err());
    assert!(serde_json::from_str::<Provenance>("{}").is_err());
    for missing in ["id", "label", "posture", "sandbox"] {
        let mut value = serde_json::to_value(&catalog().permission_presets[0]).unwrap();
        value.as_object_mut().unwrap().remove(missing);
        assert!(
            serde_json::from_value::<PermissionPreset>(value).is_err(),
            "{missing}"
        );
    }
    for bad in [
        r#"{"id":"p","label":"P","posture":"yolo","sandbox":"off","rules":"custom"}"#,
        r#"{"id":"p","label":"P","posture":"ask","sandbox":"on","rules":"custom"}"#,
        r#"{"id":"p","label":"P","posture":"ask","sandbox":"off","rules":"full"}"#,
    ] {
        assert!(
            serde_json::from_str::<PermissionPreset>(bad).is_err(),
            "{bad}"
        );
    }
    for missing in ["models_source", "permission_source"] {
        let mut value = serde_json::to_value(catalog()).unwrap();
        value.as_object_mut().unwrap().remove(missing);
        assert!(
            serde_json::from_value::<VendorCatalog>(value).is_err(),
            "{missing}"
        );
    }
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
    // Whitespace that is not a control character (a tab or newline is; see
    // `validate_checks_control_characters_before_whitespace`).
    for id in [
        " quill-small",
        "quill-small ",
        "\u{3000}quill-small",
        "quill-small\u{2028}",
    ] {
        assert_eq!(
            invalid(|c| c.models[1].id = id.into()),
            CatalogError::UntrimmedModelId(id.into())
        );
    }
    // The message prints the id escaped.
    assert_eq!(
        CatalogError::UntrimmedModelId("quill-small\u{2028}".into()).to_string(),
        "model id \"quill-small\\u{2028}\" has leading or trailing whitespace"
    );
    // Ids are compared exactly: case is not folded.
    let mut value = catalog();
    value.models[1].id = "Quill-Large".into();
    assert_eq!(value.validate(), Ok(()));
}

/// Control characters (C0, DEL and C1) are refused in model and effort ids and labels, and the
/// error does not repeat the string. Other non-ASCII text is allowed.
#[test]
fn validate_rejects_control_characters() {
    for bad in [
        "quill\u{0}small",
        "quill\u{1b}[31msmall",
        "quill\u{7f}",
        "quill\u{9b}small",
        "a\tb",
    ] {
        assert_eq!(
            invalid(|c| c.models[1].id = bad.into()),
            CatalogError::ControlCharacterInModelId,
            "{bad:?}"
        );
        assert_eq!(
            invalid(|c| c.models[1].label = Some(bad.into())),
            CatalogError::ControlCharacterInModelLabel {
                model: "quill-small".into()
            },
            "{bad:?}"
        );
        assert_eq!(
            invalid(|c| c.models[0].efforts[1].id = bad.into()),
            CatalogError::ControlCharacterInEffortId {
                model: "quill-large".into()
            },
            "{bad:?}"
        );
        assert_eq!(
            invalid(|c| c.models[0].efforts[1].label = Some(bad.into())),
            CatalogError::ControlCharacterInEffortLabel {
                model: "quill-large".into(),
                effort: "high".into()
            },
            "{bad:?}"
        );
    }
    assert!(
        !CatalogError::ControlCharacterInModelId
            .to_string()
            .contains('\u{1b}')
    );
    let mut value = catalog();
    value.models[1].id = "quill-petite-é".into();
    value.models[1].label = Some("Quill «Petite» 小".into());
    value.models[0].efforts[1].label = Some("High — default".into());
    assert_eq!(value.validate(), Ok(()));
}

/// An id or label padded with a control character that is also whitespace (`\n`, `\t`,
/// `\u{85}`) is a control-character error, which does not repeat the string, not a whitespace
/// error. No message prints a raw control character.
#[test]
fn validate_checks_control_characters_before_whitespace() {
    for bad in [
        "quill-small\n",
        "\tquill-small",
        "quill-small\u{85}",
        "\u{1b}[31mquill-small\n",
        "quill\u{1b}]0;x\u{7}small\t",
    ] {
        let errors = [
            (
                invalid(|c| c.models[1].id = bad.into()),
                CatalogError::ControlCharacterInModelId,
            ),
            (
                invalid(|c| c.models[1].label = Some(bad.into())),
                CatalogError::ControlCharacterInModelLabel {
                    model: "quill-small".into(),
                },
            ),
            (
                invalid(|c| c.models[0].efforts[1].id = bad.into()),
                CatalogError::ControlCharacterInEffortId {
                    model: "quill-large".into(),
                },
            ),
            (
                invalid(|c| c.models[0].efforts[1].label = Some(bad.into())),
                CatalogError::ControlCharacterInEffortLabel {
                    model: "quill-large".into(),
                    effort: "high".into(),
                },
            ),
        ];
        for (error, expected) in errors {
            assert_eq!(error, expected, "{bad:?}");
            assert!(!error.to_string().contains(char::is_control), "{bad:?}");
        }
    }
    // A label that is both too long and holds a control character is a control-character error.
    let long = format!("{}\u{1b}", "x".repeat(MAX_LABEL_BYTES + 1));
    assert_eq!(
        invalid(|c| c.models[1].label = Some(long.clone())),
        CatalogError::ControlCharacterInModelLabel {
            model: "quill-small".into()
        }
    );
    // Strings not checked for control characters are printed escaped.
    for error in [
        CatalogError::UntrimmedModelId("x\u{1b} ".into()),
        CatalogError::UntrimmedEffortId {
            model: "quill-large".into(),
            effort: "x\u{1b} ".into(),
        },
        CatalogError::UnknownDefaultEffort {
            model: "quill-large".into(),
            effort: "x\u{1b}[31m\n".into(),
        },
    ] {
        let message = error.to_string();
        assert!(!message.contains(char::is_control), "{message:?}");
        assert!(message.contains("\\u{1b}"), "{message:?}");
    }
    assert!(
        !invalid(|c| c.models[0].default_effort = Some("max\u{1b}[2J".into()))
            .to_string()
            .contains(char::is_control)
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
        invalid(|c| c.models[0].efforts.push(effort(" \t "))),
        CatalogError::EmptyEffortId { model: model() }
    );
    assert_eq!(
        invalid(|c| c.models[0].efforts.push(effort("max "))),
        CatalogError::UntrimmedEffortId {
            model: model(),
            effort: "max ".into()
        }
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
fn validate_rejects_context_windows_json_cannot_carry() {
    let over = MAX_JSON_SAFE_INTEGER + 1;
    let out_of_range = |window| CatalogError::ContextWindowOutOfRange {
        model: "quill-large".into(),
        window,
    };
    assert_eq!(
        invalid(|c| c.models[0].selectable_windows.push(over)),
        out_of_range(over)
    );
    assert_eq!(
        invalid(|c| {
            c.models[0].selectable_windows.clear();
            c.models[0].context_window = Some(u64::MAX);
        }),
        out_of_range(u64::MAX)
    );

    // The limit itself is accepted.
    let mut value = catalog();
    value.models[0].context_window = Some(MAX_JSON_SAFE_INTEGER);
    value.models[0].selectable_windows = vec![MAX_JSON_SAFE_INTEGER];
    assert_eq!(value.validate(), Ok(()));
}

#[test]
fn validate_limits_the_number_of_models() {
    let with_models = |count: usize| {
        let mut value = catalog();
        value.models = (0..count).map(|i| model_option(&format!("m{i}"))).collect();
        value.validate()
    };
    assert_eq!(with_models(MAX_MODELS), Ok(()));
    assert_eq!(
        with_models(MAX_MODELS + 1),
        Err(CatalogError::TooManyModels {
            count: MAX_MODELS + 1
        })
    );
}

#[test]
fn validate_limits_the_number_of_efforts() {
    let with_efforts = |count: usize| {
        let mut value = catalog();
        value.models[0].efforts = (0..count).map(|i| effort(&format!("e{i}"))).collect();
        value.models[0].default_effort = None;
        value.validate()
    };
    assert_eq!(with_efforts(MAX_EFFORTS_PER_MODEL), Ok(()));
    assert_eq!(
        with_efforts(MAX_EFFORTS_PER_MODEL + 1),
        Err(CatalogError::TooManyEfforts {
            model: "quill-large".into(),
            count: MAX_EFFORTS_PER_MODEL + 1
        })
    );
}

#[test]
fn validate_limits_the_number_of_selectable_windows() {
    let with_windows = |count: u64| {
        let mut value = catalog();
        value.models[0].context_window = None;
        value.models[0].selectable_windows = (1..=count).collect();
        value.validate()
    };
    let limit = MAX_SELECTABLE_WINDOWS as u64;
    assert_eq!(with_windows(limit), Ok(()));
    assert_eq!(
        with_windows(limit + 1),
        Err(CatalogError::TooManySelectableWindows {
            model: "quill-large".into(),
            count: MAX_SELECTABLE_WINDOWS + 1
        })
    );
}

#[test]
fn validate_limits_the_length_of_ids() {
    let at = "m".repeat(MAX_ID_BYTES);
    let over = "m".repeat(MAX_ID_BYTES + 1);

    let mut value = catalog();
    value.models[1].id = at.clone();
    assert_eq!(value.validate(), Ok(()));
    assert_eq!(
        invalid(|c| c.models[1].id = over.clone()),
        CatalogError::ModelIdTooLong {
            len: MAX_ID_BYTES + 1
        }
    );

    let mut value = catalog();
    value.models[0].efforts.push(effort(&at));
    assert_eq!(value.validate(), Ok(()));
    assert_eq!(
        invalid(|c| c.models[0].efforts.push(effort(&over))),
        CatalogError::EffortIdTooLong {
            model: "quill-large".into(),
            len: MAX_ID_BYTES + 1
        }
    );
}

#[test]
fn validate_limits_the_length_of_labels() {
    let at = "l".repeat(MAX_LABEL_BYTES);
    let over = "l".repeat(MAX_LABEL_BYTES + 1);

    let mut value = catalog();
    value.models[1].label = Some(at.clone());
    assert_eq!(value.validate(), Ok(()));
    assert_eq!(
        invalid(|c| c.models[1].label = Some(over.clone())),
        CatalogError::ModelLabelTooLong {
            model: "quill-small".into(),
            len: MAX_LABEL_BYTES + 1
        }
    );

    let mut value = catalog();
    value.models[0].efforts[1].label = Some(at.clone());
    assert_eq!(value.validate(), Ok(()));
    assert_eq!(
        invalid(|c| c.models[0].efforts[1].label = Some(over.clone())),
        CatalogError::EffortLabelTooLong {
            model: "quill-large".into(),
            effort: "high".into(),
            len: MAX_LABEL_BYTES + 1
        }
    );
}

#[test]
fn validate_rejects_provenance_json_cannot_carry() {
    let limit = Duration::from_millis(MAX_JSON_SAFE_INTEGER);
    let over = limit + Duration::from_millis(1);
    // Windows SystemTime runs out of range before the JSON safe-integer limit.
    let observed_at_limit = UNIX_EPOCH.checked_add(limit);
    let observed_at_over = UNIX_EPOCH.checked_add(over);
    let decoded_over = serde_json::from_value::<Provenance>(serde_json::json!({
        "source": "live",
        "observed_at_ms": MAX_JSON_SAFE_INTEGER + 1,
    }));
    match observed_at_over {
        Some(time) => assert_eq!(decoded_over.unwrap().observed_at, Some(time)),
        None => assert!(decoded_over.is_err()),
    }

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
        if let Some(time) = observed_at_over {
            assert_eq!(
                invalid(|c| field(c).observed_at = Some(time)),
                CatalogError::ObservedAtOutOfRange { provenance: name }
            );
        }
        assert_eq!(
            invalid(|c| field(c).max_age = Some(over)),
            CatalogError::MaxAgeOutOfRange { provenance: name }
        );

        // The limit is accepted for max age and any representable timestamp.
        let mut value = catalog();
        *field(&mut value) = Provenance {
            source: CatalogSource::Live,
            observed_at: observed_at_limit,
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
fn validate_rejects_bad_preset_ids() {
    for (bad, want) in [
        ("", CatalogError::EmptyPresetId),
        ("  ", CatalogError::EmptyPresetId),
        (" loose", CatalogError::UntrimmedPresetId(" loose".into())),
        ("loose\n", CatalogError::ControlCharacterInPresetId),
        ("lo\u{1b}[31mose", CatalogError::ControlCharacterInPresetId),
        ("careful", CatalogError::DuplicatePresetId("careful".into())),
    ] {
        assert_eq!(
            invalid(|c| c.permission_presets[1].id = bad.into()),
            want,
            "{bad:?}"
        );
    }
    let mut value = catalog();
    value.permission_presets[1].id = "l".repeat(MAX_ID_BYTES);
    assert_eq!(value.validate(), Ok(()));
    assert_eq!(
        invalid(|c| c.permission_presets[1].id = "l".repeat(MAX_ID_BYTES + 1)),
        CatalogError::PresetIdTooLong {
            len: MAX_ID_BYTES + 1
        }
    );
}

#[test]
fn validate_rejects_bad_preset_labels_and_descriptions() {
    let loose = || "loose".to_string();
    assert_eq!(
        invalid(|c| c.permission_presets[1].label = " ".into()),
        CatalogError::EmptyPresetLabel { preset: loose() }
    );
    assert_eq!(
        invalid(|c| c.permission_presets[1].label = "Lo\u{7f}ose".into()),
        CatalogError::ControlCharacterInPresetLabel { preset: loose() }
    );
    assert_eq!(
        invalid(|c| c.permission_presets[1].description = Some("No\nlimits.".into())),
        CatalogError::ControlCharacterInPresetDescription { preset: loose() }
    );
    let at = "l".repeat(MAX_LABEL_BYTES);
    let over = "l".repeat(MAX_LABEL_BYTES + 1);
    // A description has its own, larger limit (#697): a label-sized overflow is still valid there.
    assert_eq!(MAX_LABEL_BYTES, 256);
    assert_eq!(MAX_DESCRIPTION_BYTES, 512);
    let description_at = "d".repeat(MAX_DESCRIPTION_BYTES);
    let description_over = "d".repeat(MAX_DESCRIPTION_BYTES + 1);
    let mut value = catalog();
    value.permission_presets[1].label = at.clone();
    value.permission_presets[1].description = Some(description_at);
    assert_eq!(value.validate(), Ok(()));
    let mut value = catalog();
    value.permission_presets[1].description = Some(over.clone());
    assert_eq!(value.validate(), Ok(()));
    assert_eq!(
        invalid(|c| c.permission_presets[1].label = over.clone()),
        CatalogError::PresetLabelTooLong {
            preset: loose(),
            len: MAX_LABEL_BYTES + 1
        }
    );
    assert_eq!(
        invalid(|c| c.permission_presets[1].description = Some(description_over.clone())),
        CatalogError::PresetDescriptionTooLong {
            preset: loose(),
            len: MAX_DESCRIPTION_BYTES + 1
        }
    );
}

#[test]
fn validate_rejects_two_default_presets() {
    assert_eq!(
        invalid(|c| {
            // A sandbox-off preset cannot be the default at all; keep the sandbox on here.
            c.permission_presets[1].sandbox = SandboxChoice::VendorDefault;
            c.permission_presets[1].is_default = true;
        }),
        CatalogError::MultipleDefaultPresets
    );
    // No default preset is allowed.
    let mut value = catalog();
    value.permission_presets[0].is_default = false;
    assert_eq!(value.validate(), Ok(()));
}

#[test]
fn validate_limits_the_number_of_presets() {
    let postures = [Posture::Ask, Posture::AcceptEdits];
    let presets = |count: usize| {
        (0..count)
            .map(|i| preset(&format!("p{i}"), postures[i % 2]))
            .collect::<Vec<_>>()
    };
    let mut value = catalog();
    value.permission_presets = presets(MAX_PERMISSION_PRESETS);
    assert_eq!(value.validate(), Ok(()));
    assert_eq!(
        invalid(|c| c.permission_presets = presets(MAX_PERMISSION_PRESETS + 1)),
        CatalogError::TooManyPermissionPresets {
            count: MAX_PERMISSION_PRESETS + 1
        }
    );
}

/// The limit is pinned as a literal: the other tests use the constant, so changing it would
/// not fail them.
#[test]
fn the_preset_limit_is_eight() {
    assert_eq!(MAX_PERMISSION_PRESETS, 8);
}

/// A bypass or sandbox-off preset asks for confirmation and is never the default.
#[test]
fn validate_guards_unrestricted_presets() {
    // Pass: `loose` turns the sandbox off, asks for confirmation and is not the default; a
    // confirmed bypass preset that is not the default passes too.
    assert_eq!(catalog().validate(), Ok(()));
    let mut value = catalog();
    value.permission_modes.push(PermissionModeOption {
        posture: Posture::Bypass,
        is_default: false,
    });
    let mut full = preset("full", Posture::Bypass);
    full.requires_confirmation = true;
    value.permission_presets.push(full);
    assert_eq!(value.validate(), Ok(()));

    // Sandbox off without confirmation.
    assert_eq!(
        invalid(|c| c.permission_presets[1].requires_confirmation = false),
        CatalogError::UnconfirmedUnrestrictedPreset {
            preset: "loose".into()
        }
    );
    // Sandbox off as the default, even when confirmed and the only default.
    assert_eq!(
        invalid(|c| {
            c.permission_presets[0].is_default = false;
            c.permission_presets[1].is_default = true;
        }),
        CatalogError::UnrestrictedDefaultPreset {
            preset: "loose".into()
        }
    );
    // Bypass with the sandbox on: the same two rules apply.
    let bypass = |confirm: bool, default: bool| {
        let mut value = catalog();
        value.permission_modes.push(PermissionModeOption {
            posture: Posture::Bypass,
            is_default: false,
        });
        value.permission_presets[0].is_default = false;
        let mut full = preset("full", Posture::Bypass);
        full.requires_confirmation = confirm;
        full.is_default = default;
        value.permission_presets.push(full);
        value.validate()
    };
    assert_eq!(bypass(true, false), Ok(()));
    assert_eq!(
        bypass(false, false),
        Err(CatalogError::UnconfirmedUnrestrictedPreset {
            preset: "full".into()
        })
    );
    assert_eq!(
        bypass(true, true),
        Err(CatalogError::UnrestrictedDefaultPreset {
            preset: "full".into()
        })
    );
}

/// Acknowledging unenforced defaults needs a rule set and a posture that applies defaults.
#[test]
fn validate_refuses_a_misplaced_acknowledgement() {
    // Pass: `careful` acknowledges with a rule set under `ask`.
    assert_eq!(
        catalog().permission_presets[0].unenforced_defaults,
        UnenforcedDefaults::Acknowledge
    );
    assert_eq!(catalog().validate(), Ok(()));
    // No rule set.
    assert_eq!(
        invalid(|c| c.permission_presets[0].rules = None),
        CatalogError::MisplacedAcknowledgement {
            preset: "careful".into()
        }
    );
    // The bypass posture, with a rule set (confirmed and not the default, so only this fails).
    let mut value = catalog();
    value.permission_modes.push(PermissionModeOption {
        posture: Posture::Bypass,
        is_default: false,
    });
    let mut full = preset("full", Posture::Bypass);
    full.rules = Some(RulePreset::Workspace);
    full.requires_confirmation = true;
    full.unenforced_defaults = UnenforcedDefaults::Acknowledge;
    value.permission_presets.push(full.clone());
    assert_eq!(
        value.validate(),
        Err(CatalogError::MisplacedAcknowledgement {
            preset: "full".into()
        })
    );
    // The same preset without the acknowledgement passes.
    value
        .permission_presets
        .last_mut()
        .unwrap()
        .unenforced_defaults = UnenforcedDefaults::Refuse;
    assert_eq!(value.validate(), Ok(()));
    assert_eq!(
        CatalogError::MisplacedAcknowledgement { preset: "p".into() }.to_string(),
        "permission preset `p` acknowledges unenforced defaults without a rule set or under the \
         bypass posture"
    );
}

#[test]
fn validate_requires_preset_postures_to_be_listed() {
    assert_eq!(
        invalid(|c| c.permission_presets[1].posture = Posture::Bypass),
        CatalogError::PresetPostureNotListed {
            preset: "loose".into(),
            posture: Posture::Bypass
        }
    );
    // With no permission modes, no preset can be offered.
    assert_eq!(
        invalid(|c| c.permission_modes.clear()),
        CatalogError::PresetPostureNotListed {
            preset: "careful".into(),
            posture: Posture::Ask
        }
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
        "model `m` defaults to effort \"e\", which it does not list"
    );
    assert_eq!(
        CatalogError::DuplicatePosture(Posture::AcceptEdits).to_string(),
        "posture `accept-edits` is listed more than once"
    );
    assert_eq!(
        CatalogError::TooManyModels { count: 300 }.to_string(),
        "the catalog lists 300 models; the limit is 256"
    );
    assert_eq!(
        CatalogError::PresetPostureNotListed {
            preset: "p".into(),
            posture: Posture::Bypass
        }
        .to_string(),
        "permission preset `p` uses posture `bypass`, which the catalog does not list"
    );
    assert_eq!(
        CatalogError::UnconfirmedUnrestrictedPreset { preset: "p".into() }.to_string(),
        "permission preset `p` uses the bypass posture or turns the sandbox off, but does not \
         ask for confirmation"
    );
    assert_eq!(
        CatalogError::UnrestrictedDefaultPreset { preset: "p".into() }.to_string(),
        "permission preset `p` uses the bypass posture or turns the sandbox off, so it cannot be \
         the default"
    );
    assert_eq!(
        CatalogError::UntrimmedPresetId(" p".into()).to_string(),
        "permission preset id \" p\" has leading or trailing whitespace"
    );
}
