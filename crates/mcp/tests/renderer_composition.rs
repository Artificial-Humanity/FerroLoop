use ferrohost_contracts::{Adapter, Mcp, McpConfig, McpServer};
use fl_mcp::McpError;
use fl_mcp::catalog::{Catalog, VendorName};
use fl_mcp::sync::{self, Action, Owned, Record, Switches};
use fl_mcp::vendor::install_grok_mcp_adapter;
use sha2::{Digest, Sha256};
use std::fs;

#[test]
fn missing_renderer_refuses_the_plan_and_preserves_an_owned_grok_entry() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let records = root.join("records");
    let target = root.join(".grok/config.toml");
    fs::create_dir_all(target.parent().unwrap()).unwrap();
    fs::create_dir(&records).unwrap();
    let old_bytes = b"[mcp_servers.tool]\ncommand = \"old-command\"\n";
    fs::write(&target, old_bytes).unwrap();
    let record = Record {
        target: target.clone(),
        entries: [(
            "tool".into(),
            Owned {
                root: root.clone(),
                sha256: format!("{:x}", Sha256::digest(old_bytes)),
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
        "[server.tool]\ntransport = \"stdio\"\ncommand = \"new-command\"\n",
        &Catalog::path(&root),
    )
    .unwrap();

    let err = sync::plan(&root, &catalog, &Switches::default(), &records, &[]).unwrap_err();
    assert!(matches!(err, McpError::MissingRenderer { vendor: "Grok" }));
    assert_eq!(fs::read(&target).unwrap(), old_bytes);
    assert_eq!(fs::read(&record_file).unwrap(), record_bytes);
    assert!(!root.join(".mcp.json").exists());
}

#[test]
fn a_catalog_without_eligible_grok_servers_can_plan_and_sync() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let catalog = Catalog::parse(
        "[server.tool]\ntransport = \"stdio\"\ncommand = \"tool\"\nvendors = [\"claude\"]\n\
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
    let claude = plan
        .targets()
        .iter()
        .find(|t| t.vendor == VendorName::Claude)
        .unwrap();
    assert_eq!(claude.entries[0].action, Action::Add);
    sync::apply(&plan).unwrap();
    assert!(root.join(".mcp.json").is_file());
    assert!(!root.join(".grok/config.toml").exists());
}

#[test]
fn a_grok_renderer_with_the_wrong_target_is_refused() {
    #[derive(Debug)]
    struct WrongTarget;

    impl Adapter for WrongTarget {
        fn vendor_id(&self) -> &'static str {
            "grok"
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
        install_grok_mcp_adapter(&WrongTarget),
        Err("the Grok MCP renderer does not match the Grok project target")
    );
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let catalog = Catalog::parse(
        "[server.tool]\ntransport = \"stdio\"\ncommand = \"tool\"\n",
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
