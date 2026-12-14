//! The default methods of the Launch, Session and Screen contracts (#635). The defaults moved
//! from `fl_core::VendorHostAdapter` and `fl_wire::vendor_adapter::VendorCliAdapter` with the
//! same text; an adapter that does not override a method returns exactly this.

use std::path::Path;

use ferrohost_contracts::{
    Adapter, AdapterIdentityBinding, AttachOrResumeRequest, AutoApproval, Launch, Posture, Screen,
    Session, TeardownTarget, VendorAdapterError, VendorLaunchRequest,
};

#[derive(Debug)]
struct Bare;

impl Adapter for Bare {
    fn vendor_id(&self) -> &'static str {
        "bare"
    }
}

impl Launch for Bare {
    fn default_binary(&self) -> &str {
        "bare-cli"
    }
}

impl Session for Bare {}

impl Screen for Bare {}

fn unsupported(operation: &str, reason: &str) -> VendorAdapterError {
    VendorAdapterError::Unsupported {
        vendor: "bare".into(),
        operation: operation.into(),
        reason: reason.into(),
    }
}

fn binding() -> AdapterIdentityBinding {
    AdapterIdentityBinding::new("bare:ada", 1, "fl:bare:ada", None)
}

#[test]
fn launch_defaults() {
    let bare = Bare;
    assert!(bare.tool_processes_descend_from_cli());
    assert_eq!(
        bare.check_thinking_level(None, "high"),
        Err("vendor `bare` does not support thinking_level; omit it".to_string())
    );
    let home = Path::new("/nonexistent");
    assert_eq!(bare.preflight_launch(Some(home)), Ok(()));
    assert_eq!(bare.preflight_launch_with_daemon(Some(home)), Ok(None));
    assert_eq!(bare.probe_launch_auth(home, home), None);

    let launch = VendorLaunchRequest {
        binding: binding(),
        persona: "ada".into(),
        model: None,
        thinking_effort: None,
        initial_prompt: String::new(),
        cwd: None,
        home_dir: None,
        remote_control: false,
        posture: Posture::Auto,
        auto_approval: Some(AutoApproval::AskHuman),
        permission_args: None,
    };
    assert_eq!(
        bare.prepare_launch(&launch),
        Err(unsupported(
            "prepare_launch",
            "vendor `bare` does not support host launch plans"
        ))
    );
    let resume = AttachOrResumeRequest {
        binding: binding(),
        vendor_session_id: "sid".into(),
        control_endpoint: None,
        cwd: None,
        home_dir: None,
        persona: None,
        model: None,
        thinking_effort: None,
        remote_control: false,
        posture: Posture::Auto,
        auto_approval: None,
        permission_args: None,
    };
    assert_eq!(
        bare.prepare_resume(&resume),
        Err(unsupported(
            "prepare_resume",
            "vendor `bare` does not support CLI resume launch plans"
        ))
    );
}

#[test]
fn session_and_screen_defaults() {
    let bare = Bare;
    let path = Path::new("/nonexistent");
    assert_eq!(
        bare.find_active_session_transcript_path(path, "sid"),
        Err(unsupported(
            "find_active_session_transcript_path",
            "vendor `bare` does not support active session transcript lookup"
        ))
    );
    assert_eq!(
        bare.repair_session_transcript_tail(path),
        Err(unsupported(
            "repair_session_transcript_tail",
            "vendor `bare` does not support session transcript tail repair"
        ))
    );
    assert_eq!(
        bare.estimate_post_compaction_context(path),
        Err(unsupported(
            "estimate_post_compaction_context",
            "vendor `bare` does not support post-compaction context estimation"
        ))
    );
    let target = TeardownTarget {
        binding: binding(),
        vendor_session_id: Some("sid".into()),
        control_endpoint: None,
        home_dir: None,
    };
    assert_eq!(
        bare.archive(&target),
        Err(unsupported(
            "archive",
            "vendor `bare` does not support session archive"
        ))
    );
    assert!(bare.startup_prompt_rules().is_empty());
    assert_eq!((&bare as &dyn Screen).readiness_evidence("a capture"), None);
}
