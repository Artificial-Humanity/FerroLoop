//! The session identity that pins an adapter operation to one agent generation.
//!
//! Moved from `fl_core::vendor_adapter` (#635), which re-exports it.

use serde::{Deserialize, Serialize};

/// Exact session-identity binding pinning an adapter operation to a specific agent generation,
/// host session, optional OS `(pid, start_time_ticks)` birth tuple, and optional explicit vendor
/// session ID.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdapterIdentityBinding {
    pub agent_id: String,
    pub generation: u64,
    pub host_session: String,
    pub pid_birth: Option<(u32, u64)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vendor_session_id: Option<String>,
}

impl AdapterIdentityBinding {
    pub fn new(
        agent_id: impl Into<String>,
        generation: u64,
        host_session: impl Into<String>,
        pid_birth: Option<(u32, u64)>,
    ) -> Self {
        Self {
            agent_id: agent_id.into(),
            generation,
            host_session: host_session.into(),
            pid_birth,
            vendor_session_id: None,
        }
    }

    pub fn with_vendor_session_id(mut self, vendor_session_id: impl Into<String>) -> Self {
        self.vendor_session_id = Some(vendor_session_id.into());
        self
    }

    pub fn host_session_name(&self) -> &str {
        &self.host_session
    }
}
