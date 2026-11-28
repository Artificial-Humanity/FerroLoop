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
//! re-exports each one under its old name, so FerroLoop call sites do not change.

mod doctor;

pub use doctor::{
    Doctor, VendorCliVersionProbe, VendorDoctorContext, VendorDoctorFacts, VendorInstalledVersion,
    VendorRuntimeFacts, VendorUpdateStatus, VendorVersionRegistry, valid_release_version,
};
