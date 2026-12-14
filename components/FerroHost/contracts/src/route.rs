use std::fmt;

use serde::{Deserialize, Serialize};

/// Adapter-owned route data. Debug output redacts binding details and credentials.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RouteEnvelope<P> {
    /// Canonical identifier of the adapter that owns the payload.
    pub vendor: String,
    /// Native session identifier, when it has been assigned.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native_id: Option<String>,
    /// Data understood by the owning adapter.
    pub payload: P,
}

impl<P> fmt::Debug for RouteEnvelope<P> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("RouteEnvelope(<redacted>)")
    }
}

#[cfg(test)]
mod tests {
    use super::RouteEnvelope;

    #[test]
    fn debug_redacts_route_fields() {
        let envelope = RouteEnvelope {
            vendor: "test-vendor-sentinel".into(),
            native_id: Some("test-native-id-sentinel".into()),
            payload: "test-payload-sentinel",
        };
        let debug = format!("{envelope:?}");

        assert!(!debug.contains("test-vendor-sentinel"));
        assert!(!debug.contains("test-native-id-sentinel"));
        assert!(!debug.contains("test-payload-sentinel"));
    }
}
