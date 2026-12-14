//! The `Catalog` contract: what a vendor offers (models, efforts, context windows, permission
//! postures and permission presets), where each answer came from, and how the vendor is shown.
//!
//! The Hub serves these values as JSON (`GET /api/v1/vendors` and
//! `GET /api/v1/vendors/{id}/catalog`) and FerroDeck builds its menus from them, so the serialized
//! form is part of the contract and `tests/catalog.rs` pins it.
//!
//! **Adapters read the home directory and the environment only through [`CatalogContext`].**
//! A catalog implementation must not call `std::env::var`, `std::env::home_dir` or similar: the
//! Hub runs under a machine account and chooses which home and which settings a catalog reads,
//! and tests inject both. Adapters must also return by [`CatalogContext::deadline`].
//!
//! # Times in JSON
//!
//! [`Provenance::observed_at`] serializes as `observed_at_ms`, integer milliseconds since the
//! Unix epoch, and [`Provenance::max_age`] as `max_age_ms`, integer milliseconds. Both are
//! `null` when absent. Integers need no date library, sort and compare directly in JavaScript,
//! and carry their unit in the field name. Sub-millisecond precision is dropped. A missing field
//! reads as `null`. [`VendorCatalog::validate`] keeps both values at or below
//! [`MAX_JSON_SAFE_INTEGER`], so JavaScript reads them exactly. The same limit applies to
//! context windows.
//!
//! # Required and optional JSON fields
//!
//! Deserialization requires these fields: `id` in [`ModelOption`] and [`EffortOption`],
//! `posture` in [`PermissionModeOption`], `id`, `label`, `posture` and `sandbox` in
//! [`PermissionPreset`], `source` in [`Provenance`], and `models_source` and
//! `permission_source` in [`VendorCatalog`]. All other fields are optional; a catalog written
//! before `permission_presets` existed reads with no presets. A missing list
//! reads as empty, a missing flag reads as `false` and a missing `Option` reads as `null`.
//! Serialization always writes every field.
//!
//! # Order
//!
//! List order is display order: `models`, `efforts`, `selectable_windows`, `permission_modes`
//! and `permission_presets`. FerroDeck shows each list in the order it receives.
//!
//! # Presentation
//!
//! Labels and permission presets come from the adapter, like every other vendor fact: FerroDeck
//! and the Hub show what the catalog holds and add no vendor knowledge. An effort or model with
//! no label shows its id. The default effort is marked by [`ModelOption::default_effort`], never
//! in a label.
//!
//! # Size limits
//!
//! Catalogs can come from vendor cache files that FerroLoop does not control, so
//! [`VendorCatalog::validate`] limits their size: [`MAX_MODELS`], [`MAX_EFFORTS_PER_MODEL`],
//! [`MAX_SELECTABLE_WINDOWS`], [`MAX_PERMISSION_PRESETS`], [`MAX_ID_BYTES`],
//! [`MAX_LABEL_BYTES`] and [`MAX_DESCRIPTION_BYTES`].
//!
//! # Control characters
//!
//! Model, effort and permission preset ids, labels and descriptions must not contain control
//! characters ([`char::is_control`]:
//! C0, DEL and C1). FerroDeck shows these strings and the Hub writes them to its log, and a
//! control character there can change what an operator sees. The errors for these rules do not
//! repeat the bad string, and the control-character check runs before the whitespace check, so
//! an id padded with a newline is a control-character error. No [`CatalogError`] message prints
//! a string that may hold a control character: a string not yet checked (an untrimmed id, a
//! default effort that the model does not list) is printed escaped, with `{:?}`.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use serde::{Deserialize, Serialize};

use crate::{
    Adapter, AutoApproval, Posture, RulePreset, SandboxChoice, UnenforcedDefaults,
    VendorAdapterError,
};

/// The largest integer a catalog may carry in JSON (a millisecond value in a [`Provenance`] or a
/// context window): `2^53 - 1`, JavaScript's `Number.MAX_SAFE_INTEGER`. A larger value loses
/// precision when FerroDeck parses it.
pub const MAX_JSON_SAFE_INTEGER: u64 = (1 << 53) - 1;

/// The most models a [`VendorCatalog`] may list.
pub const MAX_MODELS: usize = 256;

/// The most efforts a [`ModelOption`] may list.
pub const MAX_EFFORTS_PER_MODEL: usize = 32;

/// The most selectable context windows a [`ModelOption`] may list.
pub const MAX_SELECTABLE_WINDOWS: usize = 32;

/// The most permission presets a [`VendorCatalog`] may list.
pub const MAX_PERMISSION_PRESETS: usize = 8;

/// The longest model, effort or permission preset id, in UTF-8 bytes.
pub const MAX_ID_BYTES: usize = 128;

/// The longest model, effort or permission preset label, in UTF-8 bytes.
pub const MAX_LABEL_BYTES: usize = 256;

/// The longest permission preset description that a reader accepts, in UTF-8 bytes. Longer than
/// a label: a description carries every sentence about what the vendor cannot enforce, and
/// those are never dropped to fit. FerroDeck clients deployed before #699 still cap descriptions
/// at [`MAX_LABEL_BYTES`] and reject the whole catalog when one is longer, so the built-in
/// presets stay within 256 bytes (a registry test checks it); this larger limit is headroom.
pub const MAX_DESCRIPTION_BYTES: usize = 512;

/// Where a catalog answer came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CatalogSource {
    /// Asked the vendor (its CLI, daemon or service) during this call.
    Live,
    /// Read from a file that the vendor's own tools wrote earlier.
    Cache,
    /// Compiled into the adapter.
    BuiltIn,
}

/// Where a catalog answer came from and how long it stays valid.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Provenance {
    pub source: CatalogSource,
    /// When the vendor produced the answer (a live call, or the cache file's write time).
    /// `None` for built-in answers.
    #[serde(rename = "observed_at_ms", default, with = "unix_millis")]
    pub observed_at: Option<SystemTime>,
    /// How long after `observed_at` the answer stays valid. `None` means valid until the
    /// adapter or the vendor is upgraded.
    #[serde(rename = "max_age_ms", default, with = "millis")]
    pub max_age: Option<Duration>,
}

impl Provenance {
    /// An answer compiled into the adapter: no observation time, valid until upgrade.
    pub const fn built_in() -> Self {
        Self {
            source: CatalogSource::BuiltIn,
            observed_at: None,
            max_age: None,
        }
    }
}

/// A neutral palette colour that FerroDeck maps to its theme. Tokens name colours, never
/// vendors; an adapter picks one in its [`AdapterDescriptor`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ColourToken {
    Slate,
    Red,
    Orange,
    Amber,
    Green,
    Teal,
    Cyan,
    Blue,
    Indigo,
    Violet,
    Pink,
}

/// How FerroDeck shows a vendor.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct AdapterDescriptor {
    /// Human-readable name, for example in the spin-up dialog.
    pub label: String,
    pub colour: ColourToken,
}

/// One reasoning-effort (thinking level) choice for a model.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct EffortOption {
    /// The value passed to the vendor at launch.
    pub id: String,
    /// Display text; `None` shows `id`.
    pub label: Option<String>,
}

/// One model a vendor offers.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ModelOption {
    /// The value passed to the vendor at launch.
    pub id: String,
    /// Display text; `None` shows `id`.
    pub label: Option<String>,
    /// The vendor uses this model when none is chosen.
    #[serde(default)]
    pub is_default: bool,
    /// Effort choices in display order. Empty means the model has no effort choice.
    #[serde(default)]
    pub efforts: Vec<EffortOption>,
    /// The effort the vendor uses when none is chosen; one of `efforts`.
    pub default_effort: Option<String>,
    /// A launch must name an effort.
    #[serde(default)]
    pub effort_required: bool,
    /// The default context window in tokens, when known.
    pub context_window: Option<u64>,
    /// Context windows the user can choose, in tokens and in display order. Empty means no
    /// choice.
    #[serde(default)]
    pub selectable_windows: Vec<u64>,
}

/// One permission posture a vendor supports.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct PermissionModeOption {
    pub posture: Posture,
    /// The vendor uses this posture when none is chosen.
    #[serde(default)]
    pub is_default: bool,
}

/// A simple permission choice: a posture, sandbox choice and rule set under a plain name,
/// offered before the separate posture, sandbox and rule controls. With no `rules`, the vendor's
/// own default rules apply. The adapter offers a preset only when its permission compiler
/// accepts the posture, the sandbox choice and the rule set together, so every preset in a
/// catalog compiles for that vendor.
///
/// A preset with posture [`Posture::Bypass`] or sandbox [`SandboxChoice::Off`] must set
/// `requires_confirmation` and must not be the default ([`VendorCatalog::validate`]).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct PermissionPreset {
    /// Stable identifier, for example `workspace`. Not shown.
    pub id: String,
    /// Display text, for example "Work in the project".
    pub label: String,
    /// One or two short sentences that say what the preset allows, and what the vendor cannot
    /// enforce.
    pub description: Option<String>,
    pub posture: Posture,
    pub sandbox: SandboxChoice,
    /// The preset's reviewer choice for the auto posture. Absent: use the launcher's choice.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_approval: Option<AutoApproval>,
    /// A named rule set, or `None` (JSON `null` or absent) for the vendor's default rules.
    #[serde(default)]
    pub rules: Option<RulePreset>,
    /// [`UnenforcedDefaults::Acknowledge`] when the rule set compiles for this vendor only by
    /// acknowledging canonical defaults that the vendor cannot enforce; the description then
    /// names them. A launch of the preset must send this choice with the rules. Absent in JSON
    /// from an older Hub: [`UnenforcedDefaults::Refuse`].
    #[serde(default)]
    pub unenforced_defaults: UnenforcedDefaults,
    /// FerroDeck asks the user to confirm before it applies this preset.
    #[serde(default)]
    pub requires_confirmation: bool,
    /// FerroDeck selects this preset when the user has chosen none.
    #[serde(default)]
    pub is_default: bool,
}

/// A snapshot of what a vendor offers. Models and permission modes can come from different
/// sources (for example models from a cache file and postures built in), so each list carries
/// its own [`Provenance`].
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct VendorCatalog {
    /// Models in display order.
    #[serde(default)]
    pub models: Vec<ModelOption>,
    pub models_source: Provenance,
    /// Permission postures in display order.
    #[serde(default)]
    pub permission_modes: Vec<PermissionModeOption>,
    /// Permission presets in display order. Each preset's posture is one of
    /// `permission_modes`. [`Self::permission_source`] covers both lists.
    ///
    /// A launch that uses a preset must compile its posture, sandbox choice, rule set,
    /// `unenforced_defaults` and explicit `auto_approval` together. The FerroLoop Hub resolves
    /// them from the preset's id at spin-up (#667).
    ///
    /// An empty list means the vendor offers no simple choice (no compiler, or only a preset
    /// that needs confirmation would be left): the client shows the advanced controls.
    #[serde(default)]
    pub permission_presets: Vec<PermissionPreset>,
    pub permission_source: Provenance,
}

/// An invariant of [`VendorCatalog`] that the Hub and FerroDeck rely on, and the first value
/// that breaks it.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CatalogError {
    #[error("the catalog lists {count} models; the limit is {MAX_MODELS}")]
    TooManyModels { count: usize },
    #[error("a model id is empty")]
    EmptyModelId,
    #[error("a model id is {len} bytes long; the limit is {MAX_ID_BYTES}")]
    ModelIdTooLong { len: usize },
    /// The id, printed escaped (`{:?}`), has no control character but has whitespace at an end.
    #[error("model id {0:?} has leading or trailing whitespace")]
    UntrimmedModelId(String),
    #[error("a model id contains a control character")]
    ControlCharacterInModelId,
    #[error("model `{model}` has a label that contains a control character")]
    ControlCharacterInModelLabel { model: String },
    #[error("model `{model}` has a label {len} bytes long; the limit is {MAX_LABEL_BYTES}")]
    ModelLabelTooLong { model: String, len: usize },
    #[error("model `{0}` is listed more than once")]
    DuplicateModelId(String),
    #[error("more than one model is the default")]
    MultipleDefaultModels,
    #[error("model `{model}` lists {count} efforts; the limit is {MAX_EFFORTS_PER_MODEL}")]
    TooManyEfforts { model: String, count: usize },
    #[error("model `{model}` has an empty effort id")]
    EmptyEffortId { model: String },
    #[error("model `{model}` has an effort id {len} bytes long; the limit is {MAX_ID_BYTES}")]
    EffortIdTooLong { model: String, len: usize },
    /// The effort id, printed escaped (`{:?}`), has no control character but has whitespace at
    /// an end.
    #[error("model `{model}` has effort id {effort:?} with leading or trailing whitespace")]
    UntrimmedEffortId { model: String, effort: String },
    #[error("model `{model}` has an effort id that contains a control character")]
    ControlCharacterInEffortId { model: String },
    #[error("model `{model}` has effort `{effort}` with a label that contains a control character")]
    ControlCharacterInEffortLabel { model: String, effort: String },
    #[error(
        "model `{model}` has effort `{effort}` with a label {len} bytes long; the limit is \
         {MAX_LABEL_BYTES}"
    )]
    EffortLabelTooLong {
        model: String,
        effort: String,
        len: usize,
    },
    #[error("model `{model}` lists effort `{effort}` more than once")]
    DuplicateEffortId { model: String, effort: String },
    /// The default effort is not checked for control characters, so it is printed escaped.
    #[error("model `{model}` defaults to effort {effort:?}, which it does not list")]
    UnknownDefaultEffort { model: String, effort: String },
    #[error("model `{model}` requires an effort but lists none")]
    EffortRequiredWithoutEfforts { model: String },
    #[error("model `{model}` defaults to context window {window}, which is not selectable")]
    ContextWindowNotSelectable { model: String, window: u64 },
    #[error("model `{model}` has a context window of 0 tokens")]
    ZeroContextWindow { model: String },
    #[error("model `{model}` lists context window {window} more than once")]
    DuplicateContextWindow { model: String, window: u64 },
    #[error("model `{model}` has context window {window}, past the JSON integer limit")]
    ContextWindowOutOfRange { model: String, window: u64 },
    #[error(
        "model `{model}` lists {count} selectable context windows; the limit is \
         {MAX_SELECTABLE_WINDOWS}"
    )]
    TooManySelectableWindows { model: String, count: usize },
    #[error("`{provenance}` has an observation time before the Unix epoch")]
    ObservedBeforeEpoch { provenance: &'static str },
    #[error("`{provenance}` has an observation time past the JSON millisecond limit")]
    ObservedAtOutOfRange { provenance: &'static str },
    #[error("`{provenance}` has a maximum age past the JSON millisecond limit")]
    MaxAgeOutOfRange { provenance: &'static str },
    #[error("posture `{0}` is listed more than once")]
    DuplicatePosture(Posture),
    #[error("more than one posture is the default")]
    MultipleDefaultPostures,
    #[error("the catalog lists {count} permission presets; the limit is {MAX_PERMISSION_PRESETS}")]
    TooManyPermissionPresets { count: usize },
    #[error("a permission preset id is empty")]
    EmptyPresetId,
    #[error("a permission preset id is {len} bytes long; the limit is {MAX_ID_BYTES}")]
    PresetIdTooLong { len: usize },
    /// The id, printed escaped (`{:?}`), has no control character but has whitespace at an end.
    #[error("permission preset id {0:?} has leading or trailing whitespace")]
    UntrimmedPresetId(String),
    #[error("a permission preset id contains a control character")]
    ControlCharacterInPresetId,
    #[error("permission preset `{0}` is listed more than once")]
    DuplicatePresetId(String),
    #[error("permission preset `{preset}` has an empty label")]
    EmptyPresetLabel { preset: String },
    #[error("permission preset `{preset}` has a label that contains a control character")]
    ControlCharacterInPresetLabel { preset: String },
    #[error(
        "permission preset `{preset}` has a label {len} bytes long; the limit is {MAX_LABEL_BYTES}"
    )]
    PresetLabelTooLong { preset: String, len: usize },
    #[error("permission preset `{preset}` has a description that contains a control character")]
    ControlCharacterInPresetDescription { preset: String },
    #[error(
        "permission preset `{preset}` has a description {len} bytes long; the limit is \
         {MAX_DESCRIPTION_BYTES}"
    )]
    PresetDescriptionTooLong { preset: String, len: usize },
    #[error("more than one permission preset is the default")]
    MultipleDefaultPresets,
    #[error(
        "permission preset `{preset}` uses posture `{posture}`, which the catalog does not list"
    )]
    PresetPostureNotListed { preset: String, posture: Posture },
    #[error(
        "permission preset `{preset}` uses the bypass posture or turns the sandbox off, but does \
         not ask for confirmation"
    )]
    UnconfirmedUnrestrictedPreset { preset: String },
    #[error(
        "permission preset `{preset}` uses the bypass posture or turns the sandbox off, so it \
         cannot be the default"
    )]
    UnrestrictedDefaultPreset { preset: String },
    #[error(
        "permission preset `{preset}` acknowledges unenforced defaults without a rule set or \
         under the bypass posture"
    )]
    MisplacedAcknowledgement { preset: String },
}

impl VendorCatalog {
    /// Check the invariants that the Hub and FerroDeck rely on: model ids are nonempty, have
    /// no leading or trailing whitespace and are unique, ids and labels of models and efforts
    /// have no control characters, at most one model is the default, each
    /// model's effort ids obey the same id rules, `default_effort` is one of `efforts`,
    /// `effort_required` implies some efforts, context windows are nonzero, at or below
    /// [`MAX_JSON_SAFE_INTEGER`] and `selectable_windows` has no repeats, a model with both a
    /// `context_window` and `selectable_windows` lists the default among the choices, postures
    /// are unique with at most one default, permission preset ids obey the model id rules,
    /// preset labels are nonblank, preset labels and descriptions have no control characters,
    /// at most one preset is the default, each preset's posture is one of
    /// `permission_modes` (so the presets and the posture list agree), a preset with the bypass
    /// posture or the sandbox off asks for confirmation and is not the default, a preset that
    /// acknowledges unenforced defaults has a rule set and is not under the bypass posture, each
    /// [`Provenance`] has no `observed_at` before the Unix epoch and no millisecond value above
    /// [`MAX_JSON_SAFE_INTEGER`], and the catalog is within the size limits in the module
    /// documentation.
    ///
    /// A catalog may have no default model: the vendor then picks. Ids are compared exactly;
    /// validation does not change case.
    ///
    /// The Hub must call this on every catalog that it receives from an adapter or reads from
    /// its own cache, before it serves or stores the catalog.
    pub fn validate(&self) -> Result<(), CatalogError> {
        self.models_source.validate("models_source")?;
        self.permission_source.validate("permission_source")?;
        if self.models.len() > MAX_MODELS {
            return Err(CatalogError::TooManyModels {
                count: self.models.len(),
            });
        }
        let mut model_ids = BTreeSet::new();
        for model in &self.models {
            if model.id.trim().is_empty() {
                return Err(CatalogError::EmptyModelId);
            }
            if model.id.len() > MAX_ID_BYTES {
                return Err(CatalogError::ModelIdTooLong {
                    len: model.id.len(),
                });
            }
            // Before the whitespace check: `\n` and `\t` are both, and the control-character
            // error does not repeat the id.
            if has_control(&model.id) {
                return Err(CatalogError::ControlCharacterInModelId);
            }
            if model.id.trim() != model.id {
                return Err(CatalogError::UntrimmedModelId(model.id.clone()));
            }
            if !model_ids.insert(model.id.as_str()) {
                return Err(CatalogError::DuplicateModelId(model.id.clone()));
            }
            model.validate()?;
        }
        if self.models.iter().filter(|m| m.is_default).count() > 1 {
            return Err(CatalogError::MultipleDefaultModels);
        }
        let mut postures = BTreeSet::new();
        for mode in &self.permission_modes {
            if !postures.insert(mode.posture) {
                return Err(CatalogError::DuplicatePosture(mode.posture));
            }
        }
        if self
            .permission_modes
            .iter()
            .filter(|m| m.is_default)
            .count()
            > 1
        {
            return Err(CatalogError::MultipleDefaultPostures);
        }
        self.validate_presets(&postures)
    }

    fn validate_presets(&self, postures: &BTreeSet<Posture>) -> Result<(), CatalogError> {
        if self.permission_presets.len() > MAX_PERMISSION_PRESETS {
            return Err(CatalogError::TooManyPermissionPresets {
                count: self.permission_presets.len(),
            });
        }
        let mut ids = BTreeSet::new();
        for preset in &self.permission_presets {
            if preset.id.trim().is_empty() {
                return Err(CatalogError::EmptyPresetId);
            }
            if preset.id.len() > MAX_ID_BYTES {
                return Err(CatalogError::PresetIdTooLong {
                    len: preset.id.len(),
                });
            }
            // Before the whitespace check, as for model ids.
            if has_control(&preset.id) {
                return Err(CatalogError::ControlCharacterInPresetId);
            }
            if preset.id.trim() != preset.id {
                return Err(CatalogError::UntrimmedPresetId(preset.id.clone()));
            }
            if !ids.insert(preset.id.as_str()) {
                return Err(CatalogError::DuplicatePresetId(preset.id.clone()));
            }
            let name = || preset.id.clone();
            if has_control(&preset.label) {
                return Err(CatalogError::ControlCharacterInPresetLabel { preset: name() });
            }
            if preset.label.trim().is_empty() {
                return Err(CatalogError::EmptyPresetLabel { preset: name() });
            }
            if preset.label.len() > MAX_LABEL_BYTES {
                return Err(CatalogError::PresetLabelTooLong {
                    preset: name(),
                    len: preset.label.len(),
                });
            }
            if let Some(description) = &preset.description {
                if has_control(description) {
                    return Err(CatalogError::ControlCharacterInPresetDescription {
                        preset: name(),
                    });
                }
                if description.len() > MAX_DESCRIPTION_BYTES {
                    return Err(CatalogError::PresetDescriptionTooLong {
                        preset: name(),
                        len: description.len(),
                    });
                }
            }
            if !postures.contains(&preset.posture) {
                return Err(CatalogError::PresetPostureNotListed {
                    preset: name(),
                    posture: preset.posture,
                });
            }
            if preset.posture == Posture::Bypass || preset.sandbox == SandboxChoice::Off {
                if !preset.requires_confirmation {
                    return Err(CatalogError::UnconfirmedUnrestrictedPreset { preset: name() });
                }
                if preset.is_default {
                    return Err(CatalogError::UnrestrictedDefaultPreset { preset: name() });
                }
            }
            // Canonical defaults come from a rule set, and bypass applies none: there is nothing
            // to acknowledge.
            if preset.unenforced_defaults == UnenforcedDefaults::Acknowledge
                && (preset.rules.is_none() || preset.posture == Posture::Bypass)
            {
                return Err(CatalogError::MisplacedAcknowledgement { preset: name() });
            }
        }
        if self
            .permission_presets
            .iter()
            .filter(|p| p.is_default)
            .count()
            > 1
        {
            return Err(CatalogError::MultipleDefaultPresets);
        }
        Ok(())
    }
}

impl ModelOption {
    fn validate(&self) -> Result<(), CatalogError> {
        // `self.id` has passed the control-character check in `VendorCatalog::validate`.
        let model = || self.id.clone();
        if self.label.as_deref().is_some_and(has_control) {
            return Err(CatalogError::ControlCharacterInModelLabel { model: model() });
        }
        if let Some(label) = &self.label
            && label.len() > MAX_LABEL_BYTES
        {
            return Err(CatalogError::ModelLabelTooLong {
                model: model(),
                len: label.len(),
            });
        }
        if self.efforts.len() > MAX_EFFORTS_PER_MODEL {
            return Err(CatalogError::TooManyEfforts {
                model: model(),
                count: self.efforts.len(),
            });
        }
        let mut effort_ids = BTreeSet::new();
        for effort in &self.efforts {
            if effort.id.trim().is_empty() {
                return Err(CatalogError::EmptyEffortId { model: model() });
            }
            if effort.id.len() > MAX_ID_BYTES {
                return Err(CatalogError::EffortIdTooLong {
                    model: model(),
                    len: effort.id.len(),
                });
            }
            if has_control(&effort.id) {
                return Err(CatalogError::ControlCharacterInEffortId { model: model() });
            }
            if effort.id.trim() != effort.id {
                return Err(CatalogError::UntrimmedEffortId {
                    model: model(),
                    effort: effort.id.clone(),
                });
            }
            if !effort_ids.insert(effort.id.as_str()) {
                return Err(CatalogError::DuplicateEffortId {
                    model: model(),
                    effort: effort.id.clone(),
                });
            }
            if effort.label.as_deref().is_some_and(has_control) {
                return Err(CatalogError::ControlCharacterInEffortLabel {
                    model: model(),
                    effort: effort.id.clone(),
                });
            }
            if let Some(label) = &effort.label
                && label.len() > MAX_LABEL_BYTES
            {
                return Err(CatalogError::EffortLabelTooLong {
                    model: model(),
                    effort: effort.id.clone(),
                    len: label.len(),
                });
            }
        }
        if let Some(effort) = &self.default_effort
            && !effort_ids.contains(effort.as_str())
        {
            return Err(CatalogError::UnknownDefaultEffort {
                model: model(),
                effort: effort.clone(),
            });
        }
        if self.effort_required && self.efforts.is_empty() {
            return Err(CatalogError::EffortRequiredWithoutEfforts { model: model() });
        }
        if self.selectable_windows.len() > MAX_SELECTABLE_WINDOWS {
            return Err(CatalogError::TooManySelectableWindows {
                model: model(),
                count: self.selectable_windows.len(),
            });
        }
        if self.context_window == Some(0) || self.selectable_windows.contains(&0) {
            return Err(CatalogError::ZeroContextWindow { model: model() });
        }
        if let Some(&window) = self
            .context_window
            .iter()
            .chain(&self.selectable_windows)
            .find(|&&window| window > MAX_JSON_SAFE_INTEGER)
        {
            return Err(CatalogError::ContextWindowOutOfRange {
                model: model(),
                window,
            });
        }
        let mut windows = BTreeSet::new();
        for &window in &self.selectable_windows {
            if !windows.insert(window) {
                return Err(CatalogError::DuplicateContextWindow {
                    model: model(),
                    window,
                });
            }
        }
        if let Some(window) = self.context_window
            && !self.selectable_windows.is_empty()
            && !self.selectable_windows.contains(&window)
        {
            return Err(CatalogError::ContextWindowNotSelectable {
                model: model(),
                window,
            });
        }
        Ok(())
    }
}

/// Whether `text` contains a control character ([`char::is_control`]).
fn has_control(text: &str) -> bool {
    text.chars().any(char::is_control)
}

impl Provenance {
    /// `name` is the field that holds this provenance, for the error.
    fn validate(&self, name: &'static str) -> Result<(), CatalogError> {
        let within = |duration: Duration| duration.as_millis() <= u128::from(MAX_JSON_SAFE_INTEGER);
        if let Some(time) = self.observed_at {
            let since = time
                .duration_since(std::time::UNIX_EPOCH)
                .map_err(|_| CatalogError::ObservedBeforeEpoch { provenance: name })?;
            if !within(since) {
                return Err(CatalogError::ObservedAtOutOfRange { provenance: name });
            }
        }
        if let Some(age) = self.max_age
            && !within(age)
        {
            return Err(CatalogError::MaxAgeOutOfRange { provenance: name });
        }
        Ok(())
    }
}

/// What a catalog call may read, and when it must return. Adapters read the home directory and
/// the environment only through this context (see the module documentation).
pub struct CatalogContext<'a> {
    /// The home directory whose vendor caches the catalog may read. `None` reads none.
    pub home: Option<&'a Path>,
    /// Read only named vendor settings, such as a config-directory override. `Send + Sync`, so
    /// the Hub can move the context into a blocking task.
    pub env: &'a (dyn Fn(&str) -> Option<OsString> + Send + Sync),
    /// Return by this time; past it, return what is known or an error.
    pub deadline: Instant,
}

impl<'a> CatalogContext<'a> {
    pub fn new(
        home: Option<&'a Path>,
        env: &'a (dyn Fn(&str) -> Option<OsString> + Send + Sync),
        deadline: Instant,
    ) -> Self {
        Self {
            home,
            env,
            deadline,
        }
    }

    pub fn var(&self, key: &str) -> Option<OsString> {
        (self.env)(key)
    }

    /// Time left before [`Self::deadline`]; zero once it has passed.
    pub fn remaining(&self) -> Duration {
        self.deadline.saturating_duration_since(Instant::now())
    }
}

/// The vendor cache evidence for one exact model id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ModelContextLookup {
    /// No usable cache or model entry was available.
    Unreadable,
    /// The cache has no entry for this exact model id.
    Absent,
    /// The model's own window and its offered sizes, sorted and deduplicated.
    Found {
        window: Option<u64>,
        offered: Vec<u64>,
    },
}

/// What a vendor offers and how it is shown. The Hub calls it; FerroDeck shows the answers.
pub trait Catalog: Adapter {
    /// How FerroDeck shows this vendor. Constant for an adapter build.
    fn descriptor(&self) -> AdapterDescriptor;

    /// The catalog compiled into the adapter. Performs no I/O and cannot fail, so the Hub
    /// always has an answer.
    fn built_in(&self) -> VendorCatalog;

    /// The best current catalog: live or cached where the adapter can read them, otherwise
    /// [`Self::built_in`]. Reads home and environment only through `cx`, and returns by
    /// `cx.deadline`. On `Err` the Hub keeps its last good answer for this vendor, or uses
    /// [`Self::built_in`] if it has none; return [`VendorAdapterError::Transport`] when the
    /// deadline passes before an answer.
    fn catalog(&self, _cx: &CatalogContext<'_>) -> Result<VendorCatalog, VendorAdapterError> {
        Ok(self.built_in())
    }

    /// `true` when [`Self::catalog`] reads files that the vendor CLI may write or rewrite. The
    /// Hub then calls [`Self::catalog`] again about every 30 s, even when the last answer was
    /// built-in (for example, because the file did not exist yet). Constant for an adapter
    /// build, performs no I/O and must not panic. The default is `false`.
    fn reads_vendor_files(&self) -> bool {
        false
    }

    /// Exact model context evidence for launch validation and session discovery.
    ///
    /// The adapter requests a file by name relative to the vendor's data directory. The
    /// caller supplies a bounded reader and returns `None` if it cannot read the file.
    /// The result is native cache evidence and can exceed the presentation catalog's limits.
    fn lookup_model_context(
        &self,
        _model_id: &str,
        _read_cache: &dyn Fn(&str) -> Option<String>,
    ) -> ModelContextLookup {
        ModelContextLookup::Unreadable
    }
}

/// Catalog adapters composed at the application boundary, keyed by vendor id.
///
/// Registration and lookup trim the id and lowercase ASCII, like the host and CLI adapter
/// registries in `fl-core`. Lookup ids come from request paths and stored session records,
/// which the host registries already accept in any case; the Doctor registry's exact match only
/// sees ids that FerroLoop wrote itself.
#[derive(Clone, Debug, Default)]
pub struct CatalogRegistry {
    adapters: BTreeMap<String, Arc<dyn Catalog>>,
}

impl CatalogRegistry {
    /// Add an adapter, replacing any adapter registered under the same id. The key is trimmed
    /// and lowercased like a [`Self::lookup`] id, so an adapter is found under any case.
    pub fn register(&mut self, adapter: Arc<dyn Catalog>) {
        self.adapters
            .insert(canonical_id(adapter.vendor_id()), adapter);
    }

    pub fn lookup(&self, vendor_id: &str) -> Option<Arc<dyn Catalog>> {
        self.adapters.get(&canonical_id(vendor_id)).cloned()
    }

    /// Every registered adapter, ordered by canonical vendor id.
    pub fn iter(&self) -> impl ExactSizeIterator<Item = &Arc<dyn Catalog>> {
        self.adapters.values()
    }

    pub fn len(&self) -> usize {
        self.adapters.len()
    }

    pub fn is_empty(&self) -> bool {
        self.adapters.is_empty()
    }
}

fn canonical_id(vendor_id: &str) -> String {
    vendor_id.trim().to_ascii_lowercase()
}

/// `Option<SystemTime>` as integer milliseconds since the Unix epoch.
mod unix_millis {
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    use serde::{Deserialize, Deserializer, Serializer, de, ser};

    pub fn serialize<S: Serializer>(
        value: &Option<SystemTime>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        match value {
            None => serializer.serialize_none(),
            Some(time) => {
                let since = time
                    .duration_since(UNIX_EPOCH)
                    .map_err(|_| ser::Error::custom("time precedes the Unix epoch"))?;
                super::millis::serialize(&Some(since), serializer)
            }
        }
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Option<SystemTime>, D::Error> {
        Option::<u64>::deserialize(deserializer)?
            .map(|ms| {
                UNIX_EPOCH
                    .checked_add(Duration::from_millis(ms))
                    .ok_or_else(|| de::Error::custom("time out of range"))
            })
            .transpose()
    }
}

/// `Option<Duration>` as integer milliseconds.
mod millis {
    use std::time::Duration;

    use serde::{Deserialize, Deserializer, Serializer, ser};

    pub fn serialize<S: Serializer>(
        value: &Option<Duration>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        match value {
            None => serializer.serialize_none(),
            Some(duration) => {
                let ms = u64::try_from(duration.as_millis())
                    .map_err(|_| ser::Error::custom("duration out of range"))?;
                serializer.serialize_some(&ms)
            }
        }
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Option<Duration>, D::Error> {
        Ok(Option::<u64>::deserialize(deserializer)?.map(Duration::from_millis))
    }
}
