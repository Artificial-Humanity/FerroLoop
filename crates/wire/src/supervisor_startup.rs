//! Read-only proof for publishing a provisioned supervisor thread as its Wire route.
use fl_core::agent::{AgentRecord, AgentStatus};
use fl_core::state::{StateConcern, StatePayload, StateScope, hosted_respawn_state_slug};
use fl_core::store::StateStore;
use fl_core::vendor_adapter::VendorDaemonLaunchEvidence;
use fl_host_proto::{BlockingHostClient, StreamId};
use std::path::Path;
use std::time::Duration;

/// Verify the connected peer and the pathname recorded by the daemon readiness probe.
pub fn daemon_is_current(
    endpoint: &VendorDaemonLaunchEvidence,
    pid: u32,
    start_ticks: u64,
) -> bool {
    use socket2::{Domain, SockAddr, Socket, Type};
    let matches = || {
        endpoint.peer_pid == Some(pid)
            && endpoint.socket_identity.is_some()
            && endpoint.socket_identity
                == VendorDaemonLaunchEvidence::socket_identity(&endpoint.socket)
            && crate::identity::proc_start_time_ticks(pid) == Some(start_ticks)
    };
    if !matches() {
        return false;
    }
    let Ok(address) = SockAddr::unix(&endpoint.socket) else {
        return false;
    };
    let Ok(socket) = Socket::new(Domain::UNIX, Type::STREAM, None) else {
        return false;
    };
    if socket
        .connect_timeout(&address, Duration::from_millis(250))
        .is_err()
    {
        return false;
    }
    let fd: std::os::fd::OwnedFd = socket.into();
    let peer = crate::daemon::extract_peer_cred(&fd.into());
    peer.pid == Some(pid) && peer.start_time == Some(start_ticks) && matches()
}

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
    let Some((stream, daemon, pid, ticks)) = (|| {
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
        let daemon = &binding["daemon"];
        Some((
            serde_json::from_value::<StreamId>(launch["stream"].clone()).ok()?,
            serde_json::from_value(daemon["endpoint"].clone()).ok()?,
            u32::try_from(daemon["peer"]["pid"].as_u64()?).ok()?,
            daemon["peer"]["start_ticks"].as_u64()?,
        ))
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
                && daemon_is_current(&daemon, pid, ticks)
        })
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use std::os::unix::net::UnixListener;

    #[test]
    fn daemon_validation_requires_the_original_listener_and_process() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("daemon.sock");
        let listener = UnixListener::bind(&path).unwrap();
        let pid = std::process::id();
        let start = crate::identity::proc_start_time_ticks(pid).unwrap();
        let endpoint = VendorDaemonLaunchEvidence {
            config_home: root.path().to_owned(),
            socket: path.clone(),
            socket_identity: VendorDaemonLaunchEvidence::socket_identity(&path),
            peer_pid: Some(pid),
        };
        assert!(daemon_is_current(&endpoint, pid, start));
        assert!(!daemon_is_current(&endpoint, pid, start + 1));
        std::fs::rename(&path, root.path().join("original.sock")).unwrap();
        let _replacement = UnixListener::bind(&path).unwrap();
        assert!(!daemon_is_current(&endpoint, pid, start));
        drop(listener);
    }
}
