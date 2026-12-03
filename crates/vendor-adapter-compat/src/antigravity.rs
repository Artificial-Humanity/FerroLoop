use ferrohost_adapter_antigravity::AntigravityCatalogAdapter as NativeCatalog;
use fl_core::permissions::{Posture, ReceiptSubject, SandboxChoice, Vendor};
use fl_core::vendor_adapter::{Adapter, AdapterDescriptor, Catalog, VendorCatalog};

use crate::catalog_common::{
    MCP_UNGATED_NOTE, TailoredPreset, VENDOR_DECIDES_REST_NOTE, permission_modes_for, presets_for,
};

/// The presets Antigravity adds to the owner's presets (owner decision 2026-11-30): its plan
/// and accept-edits modes. A mode is where a session starts, not a permission boundary: the user
/// or the agent can change it in the chat, so neither text claims that anything is blocked.
/// With no rule set the plan emits only `--mode <mode>` (exact) and no sandbox flag; it sets no
/// `allowNonWorkspaceAccess`, so the text says nothing about access outside the project.
/// Antigravity never gates MCP tool calls, and an axes-only plan records no default ask to
/// leave ungated, so both carry the shared MCP note; Accept edits also says that the vendor's
/// settings decide the rest.
pub(crate) const AGY_TAILORED_PRESETS: [TailoredPreset; 2] = [
    TailoredPreset {
        id: "antigravity-plan-first",
        label: "Plan first",
        description: "Starts in plan mode, so the agent plans before it acts. This is a starting \
                      mode: you or the agent can leave it in the chat, and FerroLoop cannot stop \
                      writes.",
        notes: &[MCP_UNGATED_NOTE],
        posture: Posture::Plan,
        sandbox: SandboxChoice::VendorDefault,
        auto_approval: None,
        describes: &[(ReceiptSubject::Posture, &["--mode", "plan"])],
    },
    TailoredPreset {
        id: "antigravity-accept-edits",
        label: "Accept edits",
        description: "Starts in accept-edits mode, so file edits run without asking. This is a \
                      starting mode: you or the agent can change it in the chat.",
        notes: &[MCP_UNGATED_NOTE, VENDOR_DECIDES_REST_NOTE],
        posture: Posture::AcceptEdits,
        sandbox: SandboxChoice::VendorDefault,
        auto_approval: None,
        describes: &[(ReceiptSubject::Posture, &["--mode", "accept-edits"])],
    },
];

/// The native built-in catalog with FerroLoop's permission postures and presets.
#[derive(Debug)]
pub(crate) struct AntigravityCatalogAdapter;

impl Adapter for AntigravityCatalogAdapter {
    fn vendor_id(&self) -> &'static str {
        NativeCatalog.vendor_id()
    }
}

impl Catalog for AntigravityCatalogAdapter {
    fn descriptor(&self) -> AdapterDescriptor {
        NativeCatalog.descriptor()
    }

    fn built_in(&self) -> VendorCatalog {
        let mut catalog = NativeCatalog.built_in();
        catalog.permission_modes = permission_modes_for(Vendor::Antigravity);
        catalog.permission_presets = presets_for(Vendor::Antigravity, &AGY_TAILORED_PRESETS);
        catalog
    }
}
