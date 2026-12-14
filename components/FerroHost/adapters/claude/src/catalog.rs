use ferrohost_adapter_support::catalog::effort;
use ferrohost_claude_terminal::CLAUDE_STOCK_MODELS;
use ferrohost_contracts::{
    Adapter, AdapterDescriptor, Catalog, ColourToken, ModelOption, Provenance, VendorCatalog,
};

/// Claude Code's built-in model catalog. Claude Code chooses the model and effort when omitted.
/// The application supplies permission choices separately.
#[derive(Debug, Default, Clone, Copy)]
pub struct ClaudeCatalogAdapter;

impl Adapter for ClaudeCatalogAdapter {
    fn vendor_id(&self) -> &'static str {
        "claude"
    }
}

impl Catalog for ClaudeCatalogAdapter {
    fn descriptor(&self) -> AdapterDescriptor {
        AdapterDescriptor {
            label: "Claude Code CLI".to_owned(),
            colour: ColourToken::Orange,
        }
    }

    fn built_in(&self) -> VendorCatalog {
        VendorCatalog {
            models: CLAUDE_STOCK_MODELS
                .into_iter()
                .map(|model| ModelOption {
                    id: model.id.to_owned(),
                    label: None,
                    is_default: false,
                    efforts: model.efforts.iter().copied().map(effort).collect(),
                    default_effort: None,
                    effort_required: false,
                    context_window: Some(model.context_window),
                    selectable_windows: Vec::new(),
                })
                .collect(),
            models_source: Provenance::built_in(),
            permission_modes: Vec::new(),
            permission_presets: Vec::new(),
            permission_source: Provenance::built_in(),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::time::Instant;

    use ferrohost_contracts::CatalogContext;

    use super::*;

    #[test]
    fn built_in_catalog_preserves_the_claude_descriptor_and_model_choices() {
        let adapter = ClaudeCatalogAdapter;
        assert_eq!(adapter.vendor_id(), "claude");
        assert_eq!(
            adapter.descriptor(),
            AdapterDescriptor {
                label: "Claude Code CLI".to_owned(),
                colour: ColourToken::Orange,
            }
        );

        let catalog = adapter.built_in();
        assert_eq!(catalog.models_source, Provenance::built_in());
        assert_eq!(catalog.permission_source, Provenance::built_in());
        assert!(catalog.permission_modes.is_empty());
        assert!(catalog.permission_presets.is_empty());
        assert_eq!(catalog.validate(), Ok(()));

        let all_efforts = [
            ("low", Some("Low")),
            ("medium", Some("Medium")),
            ("high", Some("High")),
            ("xhigh", Some("Extra high")),
            ("max", Some("Maximum")),
        ];
        let expected = [
            ("claude-opus-5-5", 1_000_000, all_efforts.as_slice()),
            ("claude-sonnet-5-5", 1_000_000, all_efforts.as_slice()),
            ("claude-haiku-4-5", 200_000, &all_efforts[..3]),
        ];
        assert_eq!(catalog.models.len(), expected.len());
        for (model, (id, window, efforts)) in catalog.models.iter().zip(expected) {
            assert_eq!(model.id, id);
            assert_eq!(model.context_window, Some(window));
            assert!(model.selectable_windows.is_empty());
            assert!(model.label.is_none());
            assert!(!model.is_default);
            assert!(model.default_effort.is_none());
            assert!(!model.effort_required);
            assert_eq!(
                model
                    .efforts
                    .iter()
                    .map(|effort| (effort.id.as_str(), effort.label.as_deref()))
                    .collect::<Vec<_>>(),
                efforts,
                "{id}"
            );
        }
    }

    #[test]
    fn catalog_returns_built_in_models_without_vendor_access() {
        let adapter = ClaudeCatalogAdapter;
        let context = CatalogContext::new(
            Some(Path::new("unused-vendor-home")),
            &|_| panic!("the built-in catalog does not read the environment"),
            Instant::now(),
        );
        assert!(!adapter.reads_vendor_files());
        assert_eq!(adapter.catalog(&context).unwrap(), adapter.built_in());
    }
}
