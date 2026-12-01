use std::path::Path;

use fl_core::VendorVersionAdapter;
use fl_core::permissions::{Posture, ReceiptSubject, SandboxChoice, Vendor};
use fl_core::vendor_adapter::{
    Adapter, AdapterDescriptor, Catalog, ColourToken, ModelOption, Provenance, VendorCatalog,
    VendorCliVersionProbe,
};

use crate::catalog_common::{
    MCP_UNGATED_NOTE, TailoredPreset, VENDOR_DECIDES_REST_NOTE, efforts, permission_modes_for,
    presets_for,
};

const AUTO_UPDATE_DISABLED: (&str, &str) = ("AGY_CLI_DISABLE_AUTO_UPDATE", "true");

#[derive(Debug)]
pub(crate) struct AntigravityVersionAdapter;

impl VendorVersionAdapter for AntigravityVersionAdapter {
    fn vendor_id(&self) -> &'static str {
        "antigravity"
    }

    fn cli_binary_name(&self) -> &'static str {
        "agy"
    }

    fn auto_update_disable_env(&self) -> Option<(&'static str, &'static str)> {
        Some(AUTO_UPDATE_DISABLED)
    }

    fn version_from_executable(&self, _executable: &Path) -> Option<String> {
        // The native installer overwrites a plain `agy` executable. Its updater status
        // records the last check, which does not identify the currently selected image.
        None
    }

    fn manual_cli_version_probe(&self, executable: &Path) -> Option<VendorCliVersionProbe> {
        (executable.file_name()? == "agy").then_some(VendorCliVersionProbe {
            env: &[AUTO_UPDATE_DISABLED],
            parse: super::valid_release_version,
        })
    }
}

/// Antigravity models FerroDeck and the Hub offer today, in that order.
const AGY_BUILT_IN_MODELS: [&str; 5] = [
    "gemini-4-argon",
    "gemini-3.8-flash",
    "claude-opus-5-5",
    "claude-sonnet-5-5",
    "gpt-oss-120b",
];

/// The levels `agy` takes as a `-low|-medium|-high` model suffix.
const AGY_EFFORTS: [&str; 3] = ["low", "medium", "high"];

/// The level a launch appends when none is chosen.
const AGY_DEFAULT_EFFORT: &str = "medium";

/// The model that runs only at [`AGY_DEFAULT_EFFORT`].
const AGY_MEDIUM_ONLY_MODEL: &str = "gpt-oss-120b";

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

/// The Antigravity [`Catalog`]. Built in only in phase 2: the live model list needs a running
/// language server, so [`Catalog::catalog`] keeps its default and returns [`Catalog::built_in`].
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct AntigravityCatalogAdapter;

impl Adapter for AntigravityCatalogAdapter {
    fn vendor_id(&self) -> &'static str {
        "antigravity"
    }
}

impl Catalog for AntigravityCatalogAdapter {
    fn descriptor(&self) -> AdapterDescriptor {
        AdapterDescriptor {
            label: "Google Antigravity".to_owned(),
            colour: ColourToken::Violet,
        }
    }

    /// Every model takes `low`, `medium` or `high` and defaults to `medium`, as a launch does.
    /// The effort is part of the `agy` model id, so FerroDeck requires a choice for each model
    /// with more than one level; `gpt-oss-120b` runs only at `medium` and needs none. No model
    /// is the default and no context window is known (the Hub only assumes one).
    fn built_in(&self) -> VendorCatalog {
        VendorCatalog {
            models: AGY_BUILT_IN_MODELS
                .into_iter()
                .map(|id| {
                    let levels: &[&str] = if id == AGY_MEDIUM_ONLY_MODEL {
                        &[AGY_DEFAULT_EFFORT]
                    } else {
                        &AGY_EFFORTS
                    };
                    ModelOption {
                        id: id.to_owned(),
                        label: None,
                        is_default: false,
                        efforts: efforts(levels),
                        default_effort: Some(AGY_DEFAULT_EFFORT.to_owned()),
                        effort_required: levels.len() > 1,
                        context_window: None,
                        selectable_windows: Vec::new(),
                    }
                })
                .collect(),
            models_source: Provenance::built_in(),
            permission_modes: permission_modes_for(Vendor::Antigravity),
            permission_presets: presets_for(Vendor::Antigravity, &AGY_TAILORED_PRESETS),
            permission_source: Provenance::built_in(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manual_probe_requires_the_native_name_and_disables_updates() {
        let adapter = AntigravityVersionAdapter;
        assert!(
            adapter
                .manual_cli_version_probe(Path::new("/usr/bin/sh"))
                .is_none()
        );
        let probe = adapter
            .manual_cli_version_probe(Path::new("/home/owner/.local/bin/agy"))
            .unwrap();
        assert_eq!(probe.env, &[("AGY_CLI_DISABLE_AUTO_UPDATE", "true")]);
        assert_eq!((probe.parse)("1.5.18"), Some("1.5.18"));
        assert_eq!((probe.parse)("agy says 1.5.18"), None);
        assert_eq!((probe.parse)("1.5.invalid"), None);
    }
}
