//! FerroLoop's hosted Codex adapter. Launch admission and permission compilation are
//! composed here with the Codex implementation in FerroHost.

use std::path::{Path, PathBuf};
use std::time::Duration;

use ferrohost_adapter_codex::{
    CODEX_BINARY, CODEX_BINARY_ENV_VAR, CodexVersionAdapter, build_hosted_argv,
    preflight_hosted_codex_daemon, probe_codex_launch_auth, resolve_hosted_binary,
    validate_hosted_config,
};
pub use ferrohost_adapter_codex::{
    CODEX_CONTROL_SOCKET_REL, CODEX_RPC_TIMEOUT, archive_codex_thread, interrupt_codex_turn,
    probe_codex_thread_readiness, resolve_codex_control_socket, steer_codex_turn,
    submit_codex_turn,
};
use fl_core::vendor_adapter::{
    Adapter, ConfigEffectiveScope, Launch, LaunchPrerequisiteRefusal, LaunchSignInIssue, Session,
    TeardownOutcome, TeardownTarget, VendorAdapterError, VendorConfigSpec,
    VendorDaemonLaunchEvidence, VendorDoctorContext, VendorHostAdapter, VendorLaunchPlan,
    VendorLaunchRequest, VendorRuntimeFacts, VendorUpdateStatus,
};

#[derive(Debug, Clone)]
pub struct CodexHostAdapter {
    rpc_timeout: Duration,
}

impl Default for CodexHostAdapter {
    fn default() -> Self {
        Self::new()
    }
}

impl CodexHostAdapter {
    pub fn new() -> Self {
        Self {
            rpc_timeout: CODEX_RPC_TIMEOUT,
        }
    }

    pub fn with_rpc_timeout(rpc_timeout: Duration) -> Self {
        Self { rpc_timeout }
    }

    /// Resolve the `codex` binary path using `FL_WIRE_CODEX_BIN`, `<home>/.local/bin/codex`,
    /// or `"codex"`.
    pub fn resolve_binary(&self, home_dir: Option<&Path>) -> String {
        resolve_hosted_binary(home_dir)
    }

    /// Resolve the Codex `app-server` Unix control socket path from an explicit endpoint,
    /// an explicit `home_dir` override, or ambient `FL_WIRE_CODEX_CONTROL_SOCK`, `CODEX_HOME`,
    /// or `HOME`.
    pub fn resolve_control_socket_path(
        &self,
        explicit_endpoint: Option<&str>,
        home_dir: Option<&Path>,
    ) -> Result<PathBuf, String> {
        if let Some(ep) = explicit_endpoint.map(str::trim).filter(|s| !s.is_empty()) {
            let stripped = ep.strip_prefix("unix://").unwrap_or(ep);
            return Ok(PathBuf::from(stripped));
        }
        if let Some(h) = home_dir.filter(|p| !p.as_os_str().is_empty()) {
            return Ok(h.join(".codex").join(CODEX_CONTROL_SOCKET_REL));
        }
        let env_sock = std::env::var_os("FL_WIRE_CODEX_CONTROL_SOCK");
        let env_codex_home = std::env::var_os("CODEX_HOME");
        let env_home = std::env::var_os("HOME");
        resolve_codex_control_socket(
            env_sock.as_deref(),
            env_codex_home.as_deref(),
            env_home.as_deref(),
        )
    }
}

fn build_codex_launch_env(home_dir: Option<&Path>) -> Vec<(String, String)> {
    // Codex shares a single `codex app-server` across all personas, so `AGENT_PERSONA`
    // MUST NOT be injected into its environment (or the first persona to start the daemon
    // would poison `AGENT_PERSONA` for every subsequent Codex session).
    let mut env = Vec::new();
    let resolved_home = home_dir
        .map(Path::to_path_buf)
        .or_else(|| std::env::var_os("HOME").map(PathBuf::from));
    if let Some(h) = resolved_home {
        let local_bin = h.join(".local").join("bin");
        let path_val = match std::env::var("PATH") {
            Ok(curr) if !curr.is_empty() => format!("{}:{curr}", local_bin.display()),
            _ => format!("{}:/usr/local/bin:/usr/bin:/bin", local_bin.display()),
        };
        env.push(("PATH".to_string(), path_val));
    }
    env
}

impl fl_core::VendorVersionAdapter for CodexHostAdapter {
    fn vendor_id(&self) -> &'static str {
        fl_core::VendorVersionAdapter::vendor_id(&CodexVersionAdapter)
    }

    fn apply_cli_update_policy(&self, argv: &mut Vec<String>, env: &mut Vec<(String, String)>) {
        fl_core::VendorVersionAdapter::apply_cli_update_policy(&CodexVersionAdapter, argv, env);
    }

    fn configured_cli_updates(&self, context: &VendorDoctorContext<'_>) -> VendorUpdateStatus {
        fl_core::VendorVersionAdapter::configured_cli_updates(&CodexVersionAdapter, context)
    }

    fn hosted_cli_updates(&self, context: &VendorDoctorContext<'_>) -> VendorUpdateStatus {
        fl_core::VendorVersionAdapter::hosted_cli_updates(&CodexVersionAdapter, context)
    }

    fn doctor_daemon_facts(&self, context: &VendorDoctorContext<'_>) -> Option<VendorRuntimeFacts> {
        fl_core::VendorVersionAdapter::doctor_daemon_facts(&CodexVersionAdapter, context)
    }

    fn version_from_executable(&self, executable: &Path) -> Option<String> {
        fl_core::VendorVersionAdapter::version_from_executable(&CodexVersionAdapter, executable)
    }

    fn daemon_version_from_executable(&self, executable: &Path) -> Option<String> {
        fl_core::VendorVersionAdapter::daemon_version_from_executable(
            &CodexVersionAdapter,
            executable,
        )
    }

    fn observe_daemon_version(&self, config_home: &Path) -> Option<String> {
        fl_core::VendorVersionAdapter::observe_daemon_version(&CodexVersionAdapter, config_home)
    }

    fn observe_launched_daemon_version(
        &self,
        config_home: &Path,
        expected_peer_pid: u32,
    ) -> Option<String> {
        fl_core::VendorVersionAdapter::observe_launched_daemon_version(
            &CodexVersionAdapter,
            config_home,
            expected_peer_pid,
        )
    }
}

impl Adapter for CodexHostAdapter {
    fn vendor_id(&self) -> &'static str {
        "codex"
    }
}

impl Launch for CodexHostAdapter {
    fn default_binary(&self) -> &str {
        CODEX_BINARY
    }

    fn preflight_launch(
        &self,
        config_home: Option<&Path>,
    ) -> Result<(), LaunchPrerequisiteRefusal> {
        self.preflight_launch_with_daemon(config_home).map(drop)
    }

    fn preflight_launch_with_daemon(
        &self,
        config_home: Option<&Path>,
    ) -> Result<Option<VendorDaemonLaunchEvidence>, LaunchPrerequisiteRefusal> {
        preflight_hosted_codex_daemon(config_home).map(Some)
    }

    fn probe_launch_auth(&self, config_home: &Path, cwd: &Path) -> Option<LaunchSignInIssue> {
        probe_codex_launch_auth(config_home, cwd)
    }

    fn prepare_launch(
        &self,
        request: &VendorLaunchRequest,
    ) -> Result<VendorLaunchPlan, VendorAdapterError> {
        let permission_args = crate::host_permission_args(
            fl_core::permissions::Vendor::Codex,
            self.vendor_id(),
            request.permission_args.as_deref(),
            request.posture,
            request.auto_approval,
        )?;
        let cfg =
            self.validate_config(request.model.as_deref(), request.thinking_effort.as_deref())?;
        let binary = self.resolve_binary(request.home_dir.as_deref());
        let argv = build_hosted_argv(
            &binary,
            &permission_args,
            request.remote_control,
            cfg.normalized_model.as_deref(),
            cfg.normalized_thinking_effort.as_deref(),
            &request.initial_prompt,
        );

        Ok(VendorLaunchPlan {
            vendor_id: self.vendor_id().to_string(),
            binary,
            argv,
            env: build_codex_launch_env(request.home_dir.as_deref()),
            cwd: request.cwd.clone(),
            remote_control: request.remote_control,
            permission_args,
        })
    }
}

impl VendorHostAdapter for CodexHostAdapter {
    fn binary_env_var(&self) -> Option<&str> {
        Some(CODEX_BINARY_ENV_VAR)
    }

    fn validate_config(
        &self,
        model: Option<&str>,
        thinking_effort: Option<&str>,
    ) -> Result<VendorConfigSpec, VendorAdapterError> {
        let (normalized_model, normalized_thinking_effort) =
            validate_hosted_config(model, thinking_effort)?;
        Ok(VendorConfigSpec {
            normalized_model,
            normalized_thinking_effort,
            model_scope: ConfigEffectiveScope::NextTurn,
            thinking_effort_scope: ConfigEffectiveScope::NextTurn,
        })
    }
}

impl Session for CodexHostAdapter {
    fn archive(&self, target: &TeardownTarget) -> Result<TeardownOutcome, VendorAdapterError> {
        let thread_id = target
            .vendor_session_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| VendorAdapterError::MissingSessionIdentity {
                vendor: "codex".into(),
                reason: "Codex archive requires an explicit owned thread_id".into(),
            })?;
        let sock = self
            .resolve_control_socket_path(
                target.control_endpoint.as_deref(),
                target.home_dir.as_deref(),
            )
            .map_err(|reason| VendorAdapterError::Transport {
                vendor: "codex".into(),
                reason,
            })?;
        archive_codex_thread(&sock, thread_id, self.rpc_timeout)
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use fl_core::vendor_adapter::AdapterIdentityBinding;
    use std::os::unix::net::{UnixListener, UnixStream};
    use tempfile::TempDir;

    fn sample_binding() -> AdapterIdentityBinding {
        AdapterIdentityBinding::new("codex:feira", 3, "Feira.codex", Some((4242, 999)))
    }

    #[test]
    fn precompiled_permission_args_are_used_as_they_are() {
        let tmp = TempDir::new().unwrap();
        let adapter = CodexHostAdapter::new();
        let args: Vec<String> = [
            "-a",
            "on-request",
            "-s",
            "workspace-write",
            "-c",
            "sandbox_workspace_write.network_access=true",
        ]
        .map(String::from)
        .to_vec();
        let req = VendorLaunchRequest {
            binding: AdapterIdentityBinding::new("codex:ada", 1, "Ada:codex", None),
            persona: "ada".into(),
            model: None,
            thinking_effort: None,
            initial_prompt: "Hydrate".into(),
            cwd: None,
            home_dir: Some(tmp.path().to_path_buf()),
            remote_control: false,
            posture: fl_core::permissions::Posture::Bypass,
            auto_approval: None,
            permission_args: Some(args.clone()),
        };
        let plan = adapter.prepare_launch(&req).unwrap();
        let mut expected = args.clone();
        expected.push("Hydrate".into());
        assert_eq!(&plan.argv[1..], expected.as_slice());
        assert_eq!(plan.permission_args, args);
    }

    #[test]
    fn prepare_launch_builds_expected_argv_and_omits_agent_persona() {
        let adapter = CodexHostAdapter::new();
        let req = VendorLaunchRequest {
            binding: sample_binding(),
            persona: "feira".into(),
            model: Some("gpt-5.4".into()),
            thinking_effort: Some("xhigh".into()),
            initial_prompt: "Bootstrap prompt".into(),
            cwd: Some(PathBuf::from("/tmp/work")),
            home_dir: Some(PathBuf::from("/tmp/home")),
            remote_control: true,
            posture: fl_core::permissions::Posture::Auto,
            auto_approval: None,
            permission_args: None,
        };
        let plan = adapter.prepare_launch(&req).unwrap();
        assert_eq!(plan.vendor_id, "codex");
        assert_eq!(
            &plan.argv[1..],
            &[
                "--approve-for-me",
                "--remote",
                "unix://",
                "--model",
                "gpt-5.4",
                "-c",
                "model_reasoning_effort=\"xhigh\"",
                "Bootstrap prompt"
            ]
        );
        assert!(
            plan.argv
                .iter()
                .all(|a| !matches!(a.as_str(), "-a" | "--ask-for-approval" | "-s" | "--sandbox")),
            "Codex vendor-reviewer argv must never include -a or -s alongside --approve-for-me"
        );

        let ask_human_req = VendorLaunchRequest {
            auto_approval: Some(fl_core::permissions::AutoApproval::AskHuman),
            ..req.clone()
        };
        let ask_human_plan = adapter.prepare_launch(&ask_human_req).unwrap();
        assert_eq!(
            &ask_human_plan.argv[1..],
            &[
                "-a",
                "on-request",
                "-s",
                "workspace-write",
                "-c",
                r#"approvals_reviewer="user""#,
                "--remote",
                "unix://",
                "--model",
                "gpt-5.4",
                "-c",
                "model_reasoning_effort=\"xhigh\"",
                "Bootstrap prompt"
            ]
        );
        assert!(
            plan.env.iter().all(|(k, _)| k != "AGENT_PERSONA"),
            "shared codex app-server must never receive AGENT_PERSONA"
        );

        let dash_req = VendorLaunchRequest {
            initial_prompt: "-m injected".into(),
            ..req.clone()
        };
        let dash_plan = adapter.prepare_launch(&dash_req).unwrap();
        assert_eq!(dash_plan.argv.last().unwrap(), "Prompt: -m injected");

        let ask_req = VendorLaunchRequest {
            posture: fl_core::permissions::Posture::Ask,
            ..req
        };
        assert!(matches!(
            adapter.prepare_launch(&ask_req),
            Err(VendorAdapterError::PermissionRefused { ref reason, .. }) if reason.contains("posture")
        ));
    }

    #[test]
    fn resolve_control_socket_path_prefers_hermetic_home_dir_over_ambient_env() {
        let adapter = CodexHostAdapter::new();
        let sock = adapter
            .resolve_control_socket_path(None, Some(Path::new("/tmp/hermetic-home")))
            .expect("hermetic home_dir resolves control socket path");
        assert_eq!(
            sock,
            PathBuf::from("/tmp/hermetic-home/.codex/app-server-control/app-server-control.sock")
        );
    }

    #[test]
    fn validate_config_rejects_window_tags_and_hostile_thinking_effort() {
        let adapter = CodexHostAdapter::new();
        assert!(adapter.validate_config(Some("gpt-5[1m]"), None).is_err());
        assert!(
            adapter
                .validate_config(Some("gpt-5"), Some("high; rm -rf /"))
                .is_err()
        );
        let ok = adapter
            .validate_config(Some("gpt-5"), Some("high"))
            .unwrap();
        assert_eq!(ok.normalized_model.as_deref(), Some("gpt-5"));
        assert_eq!(ok.normalized_thinking_effort.as_deref(), Some("high"));
        assert_eq!(ok.model_scope, ConfigEffectiveScope::NextTurn);
    }

    // CI only under #539: private socket and isolated test subprocess environment.
    #[test]
    fn launch_prerequisite_endpoint_is_pinned_not_delivery_override() {
        const CHILD_HOME: &str = "FL_TEST_CODEX_PINNED_PREREQUISITE_HOME";
        if let Some(pinned) = std::env::var_os(CHILD_HOME) {
            let delivery = std::env::var_os("FL_WIRE_CODEX_CONTROL_SOCK").unwrap();
            assert!(UnixStream::connect(Path::new(&delivery)).is_ok());
            let pinned = Path::new(&pinned);
            let refusal = CodexHostAdapter::default()
                .preflight_launch(Some(pinned))
                .unwrap_err();
            assert_eq!(refusal.code, "codex_app_server_unavailable");
            assert_eq!(
                refusal.detail,
                format!(
                    "{}: NotFound",
                    pinned.join(CODEX_CONTROL_SOCKET_REL).display()
                )
            );
            return;
        }
        let home = tempfile::tempdir().unwrap();
        let delivery = home.path().join("delivery.sock");
        let _listener = UnixListener::bind(&delivery).unwrap();
        let pinned = home.path().join("pinned");
        // Command-local environment prevents this regression from steering other tests.
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "codex::tests::launch_prerequisite_endpoint_is_pinned_not_delivery_override",
                "--nocapture",
            ])
            .env(CHILD_HOME, &pinned)
            .env("FL_WIRE_CODEX_CONTROL_SOCK", &delivery)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed; 0 failed"));
    }
}
