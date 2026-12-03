use fl_mcp::catalog::{Catalog, VendorName};
use fl_mcp::sync::{self, Action, Check, Switches};
use fl_mcp::vendor::vendor;
use std::fs;

#[test]
fn built_in_project_mcp_works_in_an_unregistered_embedder() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let records = root.join("records");
    let catalog = Catalog::parse(
        r#"
[server.tool]
transport = "stdio"
command = "tool"
args = ["a", "b"]
env.MODE = "debug"
env.TOKEN = { secret = true }

[server.events]
transport = "sse"
url = "https://example.test/events"
vendors = ["claude", "muse"]
"#,
        &Catalog::path(&root),
    )
    .unwrap();

    for name in VendorName::ALL {
        let renderer = vendor(name);
        assert!(renderer.render("tool", &catalog.servers["tool"]).is_ok());
        assert!(!root.join(renderer.target()).exists());
    }

    let plan = sync::plan(&root, &catalog, &Switches::default(), &records, &[]).unwrap();
    assert!(plan.refusals().is_empty());
    assert!(!records.exists());
    assert_eq!(plan.targets().len(), VendorName::ALL.len());
    for target in plan.targets() {
        assert!(
            target
                .entries
                .iter()
                .any(|entry| entry.action == Action::Add)
        );
    }
    sync::apply(&plan).unwrap();

    let expected_toml = r#"[mcp_servers.tool]
command = "tool"
args = ["a", "b"]
env = { MODE = "debug" }
env_vars = ["TOKEN"]
"#;
    let expected_json = r#"{
  "mcpServers": {
    "events": {
      "type": "sse",
      "url": "https://example.test/events"
    },
    "tool": {
      "command": "tool",
      "args": [
        "a",
        "b"
      ],
      "env": {
        "MODE": "debug",
        "TOKEN": "${TOKEN}"
      }
    }
  }
}
"#;
    let expected_agy = r#"{
  "mcpServers": {
    "tool": {
      "command": "tool",
      "args": [
        "a",
        "b"
      ],
      "env": {
        "MODE": "debug"
      }
    }
  }
}
"#;
    let expected_muse = expected_json.replacen(
        "  \"mcpServers\":",
        "  \"schema_version\": 1,\n  \"mcp_servers\":",
        1,
    );
    for (path, expected) in [
        (".mcp.json", expected_json),
        (".agents/mcp_config.json", expected_agy),
        (".codex/config.toml", expected_toml),
        (".grok/config.toml", expected_toml),
        (".muse/settings.json", expected_muse.as_str()),
    ] {
        assert_eq!(
            fs::read(root.join(path)).unwrap(),
            expected.as_bytes(),
            "{path}"
        );
    }
    let already_applied = sync::plan(&root, &catalog, &Switches::default(), &records, &[]).unwrap();
    assert_eq!(already_applied.check(), Check::Matches);
    assert!(
        already_applied
            .targets()
            .iter()
            .flat_map(|target| &target.entries)
            .all(|entry| entry.action == Action::Unchanged)
    );

    let updated_catalog = Catalog::parse(
        "[server.tool]\ntransport = \"stdio\"\ncommand = \"updated\"\n",
        &Catalog::path(&root),
    )
    .unwrap();
    let update = sync::plan(&root, &updated_catalog, &Switches::default(), &records, &[]).unwrap();
    assert!(update.refusals().is_empty());
    for target in update.targets() {
        assert!(
            target
                .entries
                .iter()
                .any(|entry| { entry.name == "tool" && entry.action == Action::Update })
        );
    }
    assert_eq!(
        fs::read(root.join(".mcp.json")).unwrap(),
        expected_json.as_bytes()
    );
    sync::apply(&update).unwrap();
    for name in VendorName::ALL {
        let rendered = fs::read_to_string(root.join(vendor(name).target())).unwrap();
        assert!(rendered.contains("\"updated\""));
        assert!(!rendered.contains("example.test/events"));
    }

    let sse = &catalog.servers["events"];
    for (name, reason) in [
        (
            VendorName::Antigravity,
            "Antigravity does not support the legacy SSE transport; only a streamable \
             HTTP endpoint or a stdio server",
        ),
        (
            VendorName::Codex,
            "Codex connects to streamable HTTP servers only, not SSE",
        ),
        (
            VendorName::Grok,
            "Grok connects to streamable HTTP servers only, not SSE",
        ),
    ] {
        let refused = vendor(name).render("events", sse).unwrap_err();
        assert_eq!(refused.vendor, name);
        assert_eq!(refused.server, "events");
        assert_eq!(refused.reason, reason);
    }
}
