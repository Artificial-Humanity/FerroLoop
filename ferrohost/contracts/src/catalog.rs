//! The `Catalog` contract: what a vendor offers (models, efforts, context windows and
//! permission postures), where each answer came from, and how the vendor is shown.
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
//! [`MAX_JSON_MILLIS`], so JavaScript reads them exactly.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use serde::{Deserialize, Serialize};

use crate::{Adapter, Posture, VendorAdapterError};

/// The largest millisecond value a [`Provenance`] may carry: `2^53 - 1`, JavaScript's
/// `Number.MAX_SAFE_INTEGER`. A larger value loses precision when FerroDeck parses it.
pub const MAX_JSON_MILLIS: u64 = (1 << 53) - 1;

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
    pub is_default: bool,
    /// Effort choices in display order. Empty means the model has no effort choice.
    pub efforts: Vec<EffortOption>,
    /// The effort the vendor uses when none is chosen; one of `efforts`.
    pub default_effort: Option<String>,
    /// A launch must name an effort.
    pub effort_required: bool,
    /// The default context window in tokens, when known.
    pub context_window: Option<u64>,
    /// Context windows the user can choose, in tokens. Empty means no choice.
    pub selectable_windows: Vec<u64>,
}

/// One permission posture a vendor supports.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct PermissionModeOption {
    pub posture: Posture,
    /// The vendor uses this posture when none is chosen.
    pub is_default: bool,
}

/// A snapshot of what a vendor offers. Models and permission modes can come from different
/// sources (for example models from a cache file and postures built in), so each list carries
/// its own [`Provenance`].
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct VendorCatalog {
    pub models: Vec<ModelOption>,
    pub models_source: Provenance,
    pub permission_modes: Vec<PermissionModeOption>,
    pub permission_source: Provenance,
}

/// An invariant of [`VendorCatalog`] that the Hub and FerroDeck rely on, and the first value
/// that breaks it.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CatalogError {
    #[error("a model id is empty")]
    EmptyModelId,
    #[error("model `{0}` is listed more than once")]
    DuplicateModelId(String),
    #[error("more than one model is the default")]
    MultipleDefaultModels,
    #[error("model `{model}` has an empty effort id")]
    EmptyEffortId { model: String },
    #[error("model `{model}` lists effort `{effort}` more than once")]
    DuplicateEffortId { model: String, effort: String },
    #[error("model `{model}` defaults to effort `{effort}`, which it does not list")]
    UnknownDefaultEffort { model: String, effort: String },
    #[error("model `{model}` requires an effort but lists none")]
    EffortRequiredWithoutEfforts { model: String },
    #[error("model `{model}` defaults to context window {window}, which is not selectable")]
    ContextWindowNotSelectable { model: String, window: u64 },
    #[error("model `{model}` has a context window of 0 tokens")]
    ZeroContextWindow { model: String },
    #[error("model `{model}` lists context window {window} more than once")]
    DuplicateContextWindow { model: String, window: u64 },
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
}

impl VendorCatalog {
    /// Check the invariants that the Hub and FerroDeck rely on: model ids are nonempty and
    /// unique, at most one model is the default, each model's effort ids are nonempty and
    /// unique, `default_effort` is one of `efforts`, `effort_required` implies some efforts,
    /// context windows are nonzero and `selectable_windows` has no repeats, a model with both a
    /// `context_window` and `selectable_windows` lists the default among the choices, postures
    /// are unique with at most one default, and each [`Provenance`] has no `observed_at` before
    /// the Unix epoch and no millisecond value above [`MAX_JSON_MILLIS`].
    ///
    /// A catalog may have no default model: the vendor then picks.
    pub fn validate(&self) -> Result<(), CatalogError> {
        self.models_source.validate("models_source")?;
        self.permission_source.validate("permission_source")?;
        let mut model_ids = BTreeSet::new();
        for model in &self.models {
            if model.id.trim().is_empty() {
                return Err(CatalogError::EmptyModelId);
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
        Ok(())
    }
}

impl ModelOption {
    fn validate(&self) -> Result<(), CatalogError> {
        let model = || self.id.clone();
        let mut effort_ids = BTreeSet::new();
        for effort in &self.efforts {
            if effort.id.trim().is_empty() {
                return Err(CatalogError::EmptyEffortId { model: model() });
            }
            if !effort_ids.insert(effort.id.as_str()) {
                return Err(CatalogError::DuplicateEffortId {
                    model: model(),
                    effort: effort.id.clone(),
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
        if self.context_window == Some(0) || self.selectable_windows.contains(&0) {
            return Err(CatalogError::ZeroContextWindow { model: model() });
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

impl Provenance {
    /// `name` is the field that holds this provenance, for the error.
    fn validate(&self, name: &'static str) -> Result<(), CatalogError> {
        let within = |duration: Duration| duration.as_millis() <= u128::from(MAX_JSON_MILLIS);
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
    /// Read only named vendor settings, such as a config-directory override.
    pub env: &'a dyn Fn(&str) -> Option<OsString>,
    /// Return by this time; past it, return what is known or an error.
    pub deadline: Instant,
}

impl<'a> CatalogContext<'a> {
    pub fn new(
        home: Option<&'a Path>,
        env: &'a dyn Fn(&str) -> Option<OsString>,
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
    /// Add an adapter, replacing any adapter registered under the same id.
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
