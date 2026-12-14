//! Muse Code's implementation of FerroHost adapter contracts.

mod catalog;
mod doctor;
mod mcp;
mod roster;

pub use catalog::{MUSE_BUILT_IN_EFFORTS, MuseCatalogAdapter, WITHHELD_TIERS};
pub use doctor::MuseVersionAdapter;
pub use ferrohost_muse_terminal::{
    MUSE_CATALOG_MODELS, MUSE_DEFAULT_MODEL, MuseTerminalAdapter, TIER_ORDER, normalize_muse_model,
    normalize_muse_reasoning_effort,
};
pub use mcp::MuseMcpAdapter;
pub use roster::prune_muse_restore_roster;
