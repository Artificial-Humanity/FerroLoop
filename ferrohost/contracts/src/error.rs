//! The error that vendor adapter operations return.
//!
//! Moved from `fl_core::vendor_adapter` (#635), which re-exports it. The messages are part of
//! the contract: Hub tests compare them byte for byte.

use serde::{Deserialize, Serialize};

/// Pure errors returned by vendor adapter operations (the `Launch` and `Session` contracts, and
/// `RuntimePort` in `fl-core`).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum VendorAdapterError {
    #[error("permission policy refused for vendor `{vendor}`: {reason}")]
    PermissionRefused { vendor: String, reason: String },
    #[error("invalid configuration for vendor `{vendor}`: {reason}")]
    InvalidConfig { vendor: String, reason: String },
    #[error("generation mismatch: expected {expected}, actual {actual}")]
    GenerationMismatch { expected: u64, actual: u64 },
    #[error("missing session identity for vendor `{vendor}`: {reason}")]
    MissingSessionIdentity { vendor: String, reason: String },
    #[error("transport error on vendor `{vendor}`: {reason}")]
    Transport { vendor: String, reason: String },
    #[error("protocol error on vendor `{vendor}`: {reason}")]
    Protocol { vendor: String, reason: String },
    #[error("operation `{operation}` is unsupported by vendor `{vendor}`: {reason}")]
    Unsupported {
        vendor: String,
        operation: String,
        reason: String,
    },
}
