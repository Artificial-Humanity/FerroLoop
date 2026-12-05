//! Read-only proof for publishing a provisioned supervisor thread as its Wire route.
use fl_core::agent::{AgentRecord, AgentStatus};
use fl_core::state::{StateConcern, StatePayload, StateScope, hosted_respawn_state_slug};
use fl_core::store::StateStore;
use fl_host_proto::{BlockingHostClient, StreamId};
use std::path::Path;

/// The surrounding transaction holds shared workspace assignment authority.
pub fn writable_thread<S: StateStore>(
    store: &S,
    agent: &AgentRecord,
    hosted_id: &str,
    generation: &str,
    thread: &str,
    cwd: Option<&Path>,
) -> bool {
    if agent.status != AgentStatus::Active || !agent.role.has_review_authority() {
        return false;
    }
    let Some(stream) = (|| {
        let row = store
            .get_state_by_key(
                &StateScope::Workspace,
                StateConcern::Runtime,
                &hosted_respawn_state_slug(hosted_id),
            )
            .ok()??;
        let StatePayload::Runtime(runtime) = row.payload else {
            return None;
        };
        let launch = &runtime.value["exit_evidence"]["launch"];
        let binding = &launch["startup"];
        if launch["generation"].as_str() != Some(generation)
            || binding["thread"].as_str() != Some(thread)
            || serde_json::from_value::<fl_core::AgentId>(binding["agent_id"].clone())
                .ok()
                .as_ref()
                != Some(&agent.id)
            || binding["project"].as_str() != Some(agent.project.as_str())
            || serde_json::from_value::<fl_core::agent::AgentRole>(binding["role"].clone())
                .ok()
                .as_ref()
                != Some(&agent.role)
            || cwd.is_none()
            || binding["cwd"].as_str().map(Path::new) != cwd
        {
            return None;
        }
        serde_json::from_value::<StreamId>(launch["stream"].clone()).ok()
    })() else {
        return false;
    };
    let Ok(endpoint) = crate::runtime_context::host_endpoint() else {
        return false;
    };
    BlockingHostClient::connect(&endpoint)
        .ok()
        .is_some_and(|mut client| {
            client
                .check_writable_session_owner(stream, hosted_id)
                .unwrap_or(false)
        })
}
