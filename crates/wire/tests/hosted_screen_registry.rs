use fl_wire::dispatcher::{HostedScreenBlocker, classify_hosted_screen_blocker};
use fl_wire::vendor_adapter::HostVendorAdapterRegistry;

#[test]
fn hosted_screen_read_can_precede_registry_installation() {
    let onboarding = "Welcome to Codex\n> 1. Sign in with ChatGPT";
    let expected = Some(HostedScreenBlocker::VendorSignIn);

    assert_eq!(
        classify_hosted_screen_blocker("codex", onboarding),
        expected
    );
    HostVendorAdapterRegistry::install_global(HostVendorAdapterRegistry::default()).unwrap();
    assert_eq!(
        classify_hosted_screen_blocker("codex", onboarding),
        expected
    );
}
