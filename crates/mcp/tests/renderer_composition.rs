use ferrohost_contracts::{Adapter, Mcp, McpConfig, McpServer};
use fl_mcp::McpError;
use fl_mcp::catalog::{Catalog, VendorName};
use fl_mcp::sync::{self, Action, Owned, Record, Switches};
use fl_mcp::vendor::{
    CustomTarget, install_antigravity_mcp_adapter, install_claude_mcp_adapter,
    install_codex_mcp_adapter, install_grok_mcp_adapter, install_muse_mcp_adapter, register_target,
    vendor,
};
use sha2::{Digest, Sha256};
use std::fs;

#[test]
fn missing_renderer_refuses_the_plan_and_preserves_an_owned_claude_entry() {
    missing_renderer_preserves_owned_entry(
        VendorName::Claude,
        br#"{"mcpServers":{"tool":{"command":"old-command"}}}"#,
    );
}

#[test]
fn missing_renderer_refuses_the_plan_and_preserves_an_owned_antigravity_entry() {
    missing_renderer_preserves_owned_entry(
        VendorName::Antigravity,
        br#"{"mcpServers":{"tool":{"command":"old-command"}}}"#,
    );
}

#[test]
fn missing_renderer_refuses_the_plan_and_preserves_an_owned_codex_entry() {
    missing_renderer_preserves_owned_entry(
        VendorName::Codex,
        b"[mcp_servers.tool]\ncommand = \"old-command\"\n",
    );
}

#[test]
fn missing_renderer_refuses_the_plan_and_preserves_an_owned_grok_entry() {
    missing_renderer_preserves_owned_entry(
        VendorName::Grok,
        b"[mcp_servers.tool]\ncommand = \"old-command\"\n",
    );
}

#[test]
fn missing_renderer_refuses_the_plan_and_preserves_an_owned_muse_entry() {
    missing_renderer_preserves_owned_entry(
        VendorName::Muse,
        br#"{"schema_version":1,"mcp_servers":{"tool":{"command":"old-command"}}}"#,
    );
}

fn missing_renderer_preserves_owned_entry(vendor_name: VendorName, old_bytes: &[u8]) {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let records = root.join("records");
    let renderer = vendor(vendor_name);
    let target = root.join(renderer.target());
    fs::create_dir_all(target.parent().unwrap()).unwrap();
    fs::create_dir(&records).unwrap();
    fs::write(&target, old_bytes).unwrap();
    let entry = renderer
        .open(&target, Some(old_bytes))
        .unwrap()
        .entry("tool")
        .unwrap();
    let record = Record {
        target: target.clone(),
        entries: [(
            "tool".into(),
            Owned {
                root: root.clone(),
                sha256: format!("{:x}", Sha256::digest(entry)),
            },
        )]
        .into(),
    };
    let record_file = records.join(format!(
        "{:x}.json",
        Sha256::digest(target.as_os_str().as_encoded_bytes())
    ));
    let record_bytes = serde_json::to_vec(&record).unwrap();
    fs::write(&record_file, &record_bytes).unwrap();
    let catalog = Catalog::parse(
        &format!(
            "[server.tool]\ntransport = \"stdio\"\ncommand = \"new-command\"\n\
             vendors = [\"{}\"]\n",
            vendor_name.as_str(),
        ),
        &Catalog::path(&root),
    )
    .unwrap();

    let err = sync::plan(&root, &catalog, &Switches::default(), &records, &[]).unwrap_err();
    assert!(
        matches!(err, McpError::MissingRenderer { vendor: missing } if missing == renderer.title())
    );
    assert_eq!(fs::read(&target).unwrap(), old_bytes);
    assert_eq!(fs::read(&record_file).unwrap(), record_bytes);
    for other in VendorName::ALL
        .into_iter()
        .filter(|&name| name != vendor_name)
    {
        assert!(!root.join(vendor(other).target()).exists());
    }
}

#[test]
fn a_catalog_without_eligible_native_renderers_can_plan_and_sync() {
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
fn a_renderer_with_the_wrong_target_is_refused() {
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
    let err = sync::plan(
        root,
        &catalog,
        &Switches::default(),
        &root.join("records"),
        &[],
    )
    .unwrap_err();
    assert!(matches!(err, McpError::MissingRenderer { vendor: "Grok" }));
}
