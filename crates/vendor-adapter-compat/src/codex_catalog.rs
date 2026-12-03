use ferrohost_adapter_codex::CodexCatalogAdapter as NativeCatalog;
use fl_core::permissions::{AutoApproval, Posture, ReceiptSubject, SandboxChoice, Vendor};
use fl_core::vendor_adapter::{
    Adapter, AdapterDescriptor, Catalog, CatalogContext, Provenance, VendorAdapterError,
    VendorCatalog,
};

use crate::catalog_common::{
    HOSTED_CODEX_ROOTS_SENTENCE, ReportSource, TailoredPreset, VENDOR_DECIDES_REST_NOTE,
    log_parse_report, permission_modes_for, presets_for,
};

/// The native Codex catalog with FerroLoop permissions and parse diagnostics.
#[derive(Debug)]
pub(crate) struct CodexCatalogAdapter(NativeCatalog);

impl Default for CodexCatalogAdapter {
    fn default() -> Self {
        Self(NativeCatalog::with_parse_report(|report| {
            log_parse_report("codex", report, ReportSource::CacheFile);
        }))
    }
}

impl Adapter for CodexCatalogAdapter {
    fn vendor_id(&self) -> &'static str {
        self.0.vendor_id()
    }
}

impl Catalog for CodexCatalogAdapter {
    fn descriptor(&self) -> AdapterDescriptor {
        self.0.descriptor()
    }

    fn built_in(&self) -> VendorCatalog {
        with_permissions(self.0.built_in())
    }

    fn catalog(&self, context: &CatalogContext<'_>) -> Result<VendorCatalog, VendorAdapterError> {
        self.0.catalog(context).map(with_permissions)
    }

    fn reads_vendor_files(&self) -> bool {
        self.0.reads_vendor_files()
    }
}

fn with_permissions(mut catalog: VendorCatalog) -> VendorCatalog {
    catalog.permission_modes = permission_modes_for(Vendor::Codex);
    catalog.permission_presets = presets_for(Vendor::Codex, &CODEX_TAILORED_PRESETS);
    catalog.permission_source = Provenance::built_in();
    catalog
}

const CODEX_APPROVAL_NOTES: &[&str] = &[
    HOSTED_CODEX_ROOTS_SENTENCE,
    "Codex settings govern MCP approvals.",
    VENDOR_DECIDES_REST_NOTE,
];

/// Codex's workspace approval modes, including the original reviewer-inheriting preset. The
/// pinned choices share a workspace sandbox and differ in who reviews eligible requests.
/// None pins network access, writable roots or command rules.
pub(crate) const CODEX_TAILORED_PRESETS: [TailoredPreset; 3] = [
    TailoredPreset {
        id: "codex-accept-edits",
        label: "Use Codex approval settings",
        description: "Edits files and runs commands in the workspace sandbox. The reviewer follows \
                      Codex settings.",
        notes: CODEX_APPROVAL_NOTES,
        posture: Posture::AcceptEdits,
        sandbox: SandboxChoice::VendorDefault,
        auto_approval: None,
        describes: &[
            (ReceiptSubject::Posture, &["-a", "on-request"]),
            (ReceiptSubject::Sandbox, &["-s", "workspace-write"]),
        ],
    },
    TailoredPreset {
        id: "codex-ask-for-approval",
        label: "Ask for approval",
        description: "Uses the workspace sandbox and asks you to review eligible approval requests.",
        notes: CODEX_APPROVAL_NOTES,
        posture: Posture::Auto,
        sandbox: SandboxChoice::VendorDefault,
        auto_approval: Some(AutoApproval::AskHuman),
        describes: &[
            (
                ReceiptSubject::ApprovalReviewer,
                &["-c", r#"approvals_reviewer="user""#],
            ),
            (ReceiptSubject::Sandbox, &["-s", "workspace-write"]),
        ],
    },
    TailoredPreset {
        id: "codex-approve-for-me",
        label: "Approve for me",
        description: "Uses the workspace sandbox and sends eligible approval requests to Codex's \
                      automatic reviewer.",
        notes: CODEX_APPROVAL_NOTES,
        posture: Posture::Auto,
        sandbox: SandboxChoice::VendorDefault,
        auto_approval: Some(AutoApproval::VendorReviewer),
        describes: &[
            (ReceiptSubject::Posture, &["--approve-for-me"]),
            (ReceiptSubject::Sandbox, &["--approve-for-me"]),
        ],
    },
];
