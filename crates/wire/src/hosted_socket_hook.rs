//! Proof for a hosted Claude hook that can publish a route or acknowledge mail.

use std::path::Path;

#[cfg(target_os = "linux")]
use ferrohost_claude_route_evidence::sessions_root;
use fl_core::agent::AgentStatus;
use fl_core::state::{StateConcern, StatePayload, StateScope};
use fl_core::store::{AgentRegistry, StateStore};
use serde::{Deserialize, Serialize};

use crate::identity::{self, VendorRoute};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HostedClaudeHook {
    pub persona: String,
    pub generation: String,
    pub native_session_id: String,
}

impl HostedClaudeHook {
    /// The caller must hold the canonical workspace assignment guard through the
    /// resulting effect. The PID comes from the local process or the RPC peer.
    pub fn verify(
        &self,
        store: &(impl StateStore + AgentRegistry),
        caller_pid: u32,
        route: Option<&VendorRoute>,
        home: &Path,
    ) -> Result<(), String> {
        let refused = || "Claude hook does not match the active hosted launch".to_owned();
        let persona = identity::normalize_persona(&self.persona).ok_or_else(refused)?;
        let agent = store
            .agent_by_name(&persona)
            .map_err(|err| err.to_string())?
            .filter(|agent| agent.status == AgentStatus::Active)
            .ok_or_else(refused)?;
        let state = store
            .get_state_by_key(
                &StateScope::Workspace,
                StateConcern::Runtime,
                &format!("hosted-session-claude-{persona}"),
            )
            .map_err(|err| err.to_string())?
            .ok_or_else(refused)?;
        let StatePayload::Runtime(runtime) = state.payload else {
            return Err(refused());
        };
        let value = runtime.value;
        if value["session_id"].as_str() != Some(&format!("claude:{persona}"))
            || !value["persona"]
                .as_str()
                .is_some_and(|name| name.eq_ignore_ascii_case(&persona))
            || value["vendor"].as_str().map(identity::canonical_vendor_id) != Some("claude")
            || value["status"].as_str() != Some("running")
            || value["hosted"].as_bool() != Some(true)
            || !value["project"]
                .as_str()
                .is_some_and(|project| project.eq_ignore_ascii_case(&agent.project))
            || value["role"]
                .as_str()
                .and_then(|role| fl_core::agent::AgentRole::from_wire(role).ok())
                .as_ref()
                != Some(&agent.role)
            || self.generation.is_empty()
            || value["hydration_generation"].as_str() != Some(&self.generation)
            || !identity::is_native_session_id(&self.native_session_id)
        {
            return Err(refused());
        }
        // A member can use /clear in the same process. A
        // supervisor must keep the native session selected by the Owner.
        if agent.role.has_review_authority()
            && value["vendor_session_id"].as_str() != Some(&self.native_session_id)
        {
            return Err(refused());
        }

        #[cfg(not(target_os = "linux"))]
        {
            // Preserve ordinary hosted hooks on platforms without the Linux
            // process/socket probes. They still need the current generation.
            let _ = (caller_pid, home);
            return if !agent.role.has_review_authority()
                && route.is_none_or(|route| {
                    matches!(route, VendorRoute::Claude { session_id, .. }
                        if session_id == &self.native_session_id)
                }) {
                Ok(())
            } else {
                Err(refused())
            };
        }
        #[cfg(target_os = "linux")]
        {
            let pid = value["pid"]
                .as_u64()
                .and_then(|pid| u32::try_from(pid).ok())
                .filter(|pid| *pid > 0)
                .ok_or_else(refused)?;
            let start = value["pid_start_time"].as_u64().ok_or_else(refused)?;
            if !identity::proc_alive_matching_start(pid, Some(start)) {
                return Err(refused());
            }
            let vendor_pid = if identity::proc_is_shell_wrapper(pid) {
                identity::resolve_vendor_cli_pid(pid).ok_or_else(refused)?
            } else {
                pid
            };
            let vendor_start = identity::proc_start_time_ticks(vendor_pid).ok_or_else(refused)?;
            if !identity::pid_is_nearest_vendor_ancestor(caller_pid, vendor_pid, Some(vendor_start))
            {
                return Err(refused());
            }
            if let Some(route) = route {
                let VendorRoute::Claude {
                    pid,
                    session_id,
                    socket_path,
                    key_path,
                } = route
                else {
                    return Err(refused());
                };
                if *pid != vendor_pid
                    || session_id != &self.native_session_id
                    || !socket_listens_in_process(socket_path, vendor_pid, vendor_start)
                    || *key_path
                        != identity::resolve_claude_key_path(
                            &sessions_root(home),
                            vendor_pid,
                            socket_path,
                        )
                {
                    return Err(refused());
                }
            }
            Ok(())
        }
    }
}

/// Connect without sending data. Kernel peer credentials bind the listener to
/// the live process, including when `/proc/<pid>/fd` is unavailable to Wire.
#[cfg(target_os = "linux")]
fn socket_listens_in_process(path: &Path, pid: u32, start: u64) -> bool {
    use std::os::unix::fs::FileTypeExt;
    use std::os::unix::net::UnixStream;

    if !path.is_absolute()
        || !path
            .symlink_metadata()
            .is_ok_and(|meta| meta.file_type().is_socket())
    {
        return false;
    }
    let Ok(addr) = socket2::SockAddr::unix(path) else {
        return false;
    };
    let Ok(socket) = socket2::Socket::new(socket2::Domain::UNIX, socket2::Type::STREAM, None)
    else {
        return false;
    };
    if socket.set_nonblocking(true).is_err() || socket.connect(&addr).is_err() {
        return false;
    }
    let stream = UnixStream::from(std::os::fd::OwnedFd::from(socket));
    let cred = crate::daemon::extract_peer_cred(&stream);
    cred.pid == Some(pid) && cred.start_time == Some(start)
}
