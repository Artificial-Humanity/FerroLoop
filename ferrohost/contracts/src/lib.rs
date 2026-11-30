//! FerroHost vendor adapter contracts.
//!
//! This crate holds the contracts that a vendor adapter implements, one for each FerroLoop
//! system it touches (catalog, launch, session, Wire delivery, screen, usage, state, Doctor and
//! MCP), and the data types those contracts use. Adapters depend on this crate, and FerroLoop
//! depends on this crate; only the composition root (`fl-cli`) links the concrete adapters.
//!
//! This crate depends on no FerroLoop crate (`fl-*`) and on no other FerroHost crate
//! (`ferrohost-*`). `fl_core::install::check_contracts_isolation` and the architecture model
//! (`ferrohost_contracts` has no outgoing edges) enforce that.
//!
//! The contracts move here one at a time in FerroHost migration phase 1 (#635). `fl-core`
//! re-exports each one under its old name, so FerroLoop call sites do not change. The `Catalog`
//! contract is new in phase 2; adapters read home and environment for it only through
//! [`CatalogContext`].

mod adapter;
mod catalog;
mod doctor;
mod error;
mod identity;
mod launch;
mod permissions;
mod screen;
mod session;

pub use adapter::Adapter;
pub use catalog::{
    AdapterDescriptor, Catalog, CatalogContext, CatalogError, CatalogRegistry, CatalogSource,
    ColourToken, EffortOption, MAX_DESCRIPTION_BYTES, MAX_EFFORTS_PER_MODEL, MAX_ID_BYTES,
    MAX_JSON_SAFE_INTEGER, MAX_LABEL_BYTES, MAX_MODELS, MAX_PERMISSION_PRESETS,
    MAX_SELECTABLE_WINDOWS, ModelOption, PermissionModeOption, PermissionPreset, Provenance,
    VendorCatalog,
};
pub use doctor::{
    Doctor, VendorCliVersionProbe, VendorDoctorContext, VendorDoctorFacts, VendorInstalledVersion,
    VendorRuntimeFacts, VendorUpdateStatus, VendorVersionRegistry, valid_release_version,
};
pub use error::VendorAdapterError;
pub use identity::AdapterIdentityBinding;
pub use launch::{
    AttachOrResumeRequest, Launch, LaunchPrerequisiteRefusal, LaunchSignInIssue, LaunchSpec,
    VendorDaemonLaunchEvidence, VendorLaunchOptions, VendorLaunchPlan, VendorLaunchRequest,
};
pub use permissions::{AutoApproval, Posture, RulePreset, SandboxChoice, UnenforcedDefaults};
pub use screen::{Screen, StartupPromptRule};
pub use session::{PostCompactionContext, Session, TeardownOutcome, TeardownTarget};
