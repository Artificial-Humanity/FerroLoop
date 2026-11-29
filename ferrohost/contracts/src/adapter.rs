//! The `Adapter` contract: what every vendor adapter contract shares.

use std::fmt;

/// The supertrait of [`crate::Catalog`], [`crate::Launch`], [`crate::Session`] and
/// [`crate::Screen`], so an adapter that implements several contracts has one `vendor_id`.
///
/// [`crate::Doctor`] keeps its own `vendor_id` in phase 1: its implementations are separate
/// types for three vendors, so making it an `Adapter` would change every Doctor implementation
/// and remove only two duplicates.
pub trait Adapter: fmt::Debug + Send + Sync {
    /// Canonical lowercase vendor identifier (for example `"codex"`, `"antigravity"` or
    /// `"claude"`).
    fn vendor_id(&self) -> &'static str;
}
