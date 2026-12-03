use ferrohost_contracts::{Adapter, Mcp, McpConfig, McpServer};
use fl_mcp::catalog::{Catalog, VendorName};
use fl_mcp::sync::{self, Action, Switches};
use fl_mcp::vendor::{
    CustomTarget, install_antigravity_mcp_adapter, install_claude_mcp_adapter,
    install_codex_mcp_adapter, install_grok_mcp_adapter, install_muse_mcp_adapter, register_target,
    vendor,
};
use std::fs;

#[test]
fn a_catalog_with_only_an_eligible_custom_target_can_plan_and_sync() {
    let custom_target = ".custom/composition-mcp.json";
    register_target(
        CustomTarget::new(
            "compose-test",
            "Composition fixture",
            custom_target,
            "mcpServers",
            true,
        )
        .unwrap(),
    )
    .unwrap();
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let catalog = Catalog::parse(
        "[server.tool]\ntransport = \"stdio\"\ncommand = \"tool\"\nvendors = [\"compose-test\"]\n\
         [server.disabled]\nenabled = false\ntransport = \"stdio\"\ncommand = \"disabled\"\n",
        &Catalog::path(root),
    )
    .unwrap();
    let plan = sync::plan(
        root,
        &catalog,
        &Switches::default(),
        &root.join("records"),
        &[],
    )
    .unwrap();
    let custom = plan
        .targets()
        .iter()
        .find(|t| t.vendor.as_str() == "compose-test")
        .unwrap();
    assert_eq!(custom.entries[0].action, Action::Add);
    sync::apply(&plan).unwrap();
    assert!(root.join(custom_target).is_file());
    for name in VendorName::ALL {
        assert!(!root.join(vendor(name).target()).exists());
    }
}

#[test]
fn explicit_renderers_validate_the_target_and_override_the_built_in() {
    #[derive(Debug)]
    struct WrongTarget(VendorName);

    impl Adapter for WrongTarget {
        fn vendor_id(&self) -> &'static str {
            self.0.as_str()
        }
    }

    impl Mcp for WrongTarget {
        fn config_targets(&self) -> &'static [&'static str] {
            &[".grok/wrong.toml"]
        }

        fn write_config<'a>(&self, _: McpServer<'a>) -> Result<McpConfig<'a>, String> {
            panic!("a renderer for the wrong file must never be used")
        }
    }

    assert_eq!(
        install_claude_mcp_adapter(&WrongTarget(VendorName::Claude)),
        Err("the Claude MCP renderer does not match the Claude project target")
    );
    assert_eq!(
        install_antigravity_mcp_adapter(&WrongTarget(VendorName::Antigravity)),
        Err("the Antigravity MCP renderer does not match the Antigravity project target")
    );
    assert_eq!(
        install_codex_mcp_adapter(&WrongTarget(VendorName::Codex)),
        Err("the Codex MCP renderer does not match the Codex project target")
    );
    assert_eq!(
        install_grok_mcp_adapter(&WrongTarget(VendorName::Grok)),
        Err("the Grok MCP renderer does not match the Grok project target")
    );
    assert_eq!(
        install_muse_mcp_adapter(&WrongTarget(VendorName::Muse)),
        Err("the Muse MCP renderer does not match the Muse project target")
    );
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let catalog = Catalog::parse(
        "[server.tool]\ntransport = \"stdio\"\ncommand = \"tool\"\nvendors = [\"grok\"]\n",
        &Catalog::path(root),
    )
    .unwrap();
    let source = &catalog.servers["tool"];
    let grok = vendor(VendorName::Grok);
    let default = grok.render("tool", source).unwrap();
    assert!(String::from_utf8_lossy(default.bytes()).contains("\"tool\""));

    #[derive(Debug)]
    struct Override;

    impl Adapter for Override {
        fn vendor_id(&self) -> &'static str {
            "grok"
        }
    }

    impl Mcp for Override {
        fn config_targets(&self) -> &'static [&'static str] {
            &[".grok/config.toml"]
        }

        fn write_config<'a>(&self, server: McpServer<'a>) -> Result<McpConfig<'a>, String> {
            if matches!(
                server,
                McpServer::Stdio {
                    command: "refuse",
                    ..
                }
            ) {
                return Err("fixture refusal".into());
            }
            Ok(vec![(
                "command",
                ferrohost_contracts::McpConfigValue::Text("override"),
            )])
        }
    }

    install_grok_mcp_adapter(&Override).unwrap();
    assert_eq!(
        install_grok_mcp_adapter(&Override),
        Err("the Grok MCP renderer is already installed")
    );
    let plan = sync::plan(
        root,
        &catalog,
        &Switches::default(),
        &root.join("records"),
        &[],
    )
    .unwrap();
    sync::apply(&plan).unwrap();
    assert_eq!(
        fs::read_to_string(root.join(".grok/config.toml")).unwrap(),
        "[mcp_servers.tool]\ncommand = \"override\"\n",
    );

    let refused = Catalog::parse(
        "[server.tool]\ntransport = \"stdio\"\ncommand = \"refuse\"\n",
        &Catalog::path(root),
    )
    .unwrap();
    assert_eq!(
        grok.render("tool", &refused.servers["tool"])
            .unwrap_err()
            .reason,
        "fixture refusal"
    );
}
