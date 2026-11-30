//! Universal cross-vendor permissions: one canonical [`PermissionPolicy`] per agent and a
//! pure, deterministic, fail-closed compiler into Claude Code, Codex, Muse, Grok and
//! Antigravity native forms.
//!
//! Design: `docs/superpowers/specs/2026-11-03-universal-permissions-design.md` (§0 to §2 are
//! what this module implements; §3 live interception and §4 UI are not here). User-facing
//! description: `docs/permissions.md`.
//!
//! This module is pure: no I/O, clock, environment, randomness or `unsafe`. A compile reads
//! only its three arguments, and the same arguments give the same bytes.

mod compile;
mod facts;
mod launch;
mod plan;
mod policy;

#[cfg(test)]
mod tests;

pub use compile::{CODEX_HOSTED_WRITABLE_ROOTS_NOTE, compile, compile_axes, compile_posture};
pub use facts::{
    ChangeField, MuseProfileFact, ProfileCeiling, ProvenFact, Surface, Transport, Vendor,
    VendorFacts,
};
pub use launch::{LaunchCompile, LaunchPermission, compile_launch, merge_claude_settings};
pub use plan::{
    ChangeClass, ChangeClassEntry, ChangeKey, CompileRefusal, CompiledPlan, ConfigBase,
    ConfigTarget, EvidenceClass, NativeFile, NativeFormat, Origin, ReceiptClass, ReceiptLine,
    ReceiptSubject, UnenforcedItem, evidence_for,
};
pub use policy::{
    AutoApproval, Capability, Effect, MAX_ARGV_TOKENS, MAX_PATH_SEGMENTS, MAX_PATTERN_BYTES,
    MAX_RULES, MAX_SHELL_GLOB_STARS, MAX_TOKEN_BYTES, PathClass, Pattern, PermissionPolicy,
    PolicyError, Posture, Preset, PresetPolicy, Rule, SCHEMA_VERSION, SandboxChoice,
    UnenforcedDefaults, canonical_default,
};
