//! Redaction of sensitive state for readers who are not the owner.
//!
//! An entry marked `sensitive` keeps its identity (id, scope, slug, revision,
//! timestamps) but loses its content. A search hit also loses its snippet,
//! because the snippet is cut from the body.

use fl_core::state::{StateEntry, StatePayload, StateSearchHit};
use serde_json::json;

/// The text that replaces redacted content.
pub const REDACTED: &str = "[REDACTED]";

/// Return `entry` with its content replaced when it is `sensitive`; any other
/// entry is returned unchanged.
///
/// * `Memory`: summary and body.
/// * `Handoff`: summary and notes; the shipped, in-flight, blocker and
///   next-step lists are emptied.
/// * `Runtime`: the value.
pub fn redact_sensitive_entry(mut entry: StateEntry) -> StateEntry {
    if !entry.sensitive {
        return entry;
    }
    entry.payload = match entry.payload {
        StatePayload::Memory(mut m) => {
            m.summary = REDACTED.to_string();
            m.body = REDACTED.to_string();
            StatePayload::Memory(m)
        }
        StatePayload::Handoff(mut h) => {
            h.summary = REDACTED.to_string();
            h.notes = Some(REDACTED.to_string());
            h.shipped.clear();
            h.in_flight.clear();
            h.blockers.clear();
            h.next_steps.clear();
            StatePayload::Handoff(h)
        }
        StatePayload::Runtime(mut r) => {
            r.value = json!(REDACTED);
            StatePayload::Runtime(r)
        }
    };
    entry
}

/// Redact a search hit: the entry as in [`redact_sensitive_entry`], and the
/// snippet when the entry is `sensitive`. Score, matched terms and token
/// estimate are kept.
pub fn redact_sensitive_hit(mut hit: StateSearchHit) -> StateSearchHit {
    if hit.entry.sensitive {
        hit.snippet = REDACTED.to_string();
    }
    hit.entry = redact_sensitive_entry(hit.entry);
    hit
}
