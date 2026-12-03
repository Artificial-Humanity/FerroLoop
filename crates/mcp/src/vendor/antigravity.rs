//! Antigravity's `<root>/.agents/mcp_config.json`. Antigravity expands no
//! `${NAME}`, in `env` or in headers, but a stdio server inherits its
//! environment: so a secret variable is left out of the entry, and a server
//! with a secret header is refused for Antigravity alone (MCP spec §4.2).
//! Antigravity has no SSE; its remote key is `serverUrl`.

use super::native::ANTIGRAVITY;
use super::{Fields, FileRefusal, Rendered, Vendor, VendorFile, VendorRefusal};
use super::{json, open_project};
use crate::catalog::{Server, VendorName};
use ferrohost_antigravity_mcp_target::PROJECT_MCP_TARGET;
use std::path::Path;

pub struct Antigravity;

impl Vendor for Antigravity {
    fn name(&self) -> VendorName {
        VendorName::Antigravity
    }

    fn title(&self) -> &'static str {
        PROJECT_MCP_TARGET.title
    }

    fn target(&self) -> &'static str {
        PROJECT_MCP_TARGET.path
    }

    fn render(&self, name: &str, server: &Server) -> Result<Rendered, VendorRefusal> {
        let fields = Fields::from(ANTIGRAVITY.render(name, server)?);
        Ok(json::render(&fields.0))
    }

    fn open(&self, path: &Path, bytes: Option<&[u8]>) -> Result<VendorFile, FileRefusal> {
        open_project(PROJECT_MCP_TARGET, path, bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::Antigravity;
    use crate::vendor::fixtures::*;

    #[test]
    fn a_stdio_server_leaves_a_secret_out_for_the_server_to_inherit() {
        assert_eq!(
            file_with(&Antigravity, "files", STDIO),
            r#"{
  "mcpServers": {
    "files": {
      "command": "npx",
      "args": [
        "-y",
        "@example/files-mcp@1.4.2"
      ],
      "env": {
        "LOG_LEVEL": "debug"
      }
    }
  }
}
"#
        );
    }

    #[test]
    fn a_server_whose_env_is_all_secret_gets_no_env() {
        assert_eq!(
            file_with(&Antigravity, "files", ONLY_SECRET),
            r#"{
  "mcpServers": {
    "files": {
      "command": "files-mcp"
    }
  }
}
"#
        );
    }

    #[test]
    fn a_remote_is_written_under_server_url_with_its_literal_headers() {
        assert_eq!(
            file_with(&Antigravity, "docs", PLAIN_REMOTE),
            r#"{
  "mcpServers": {
    "docs": {
      "serverUrl": "https://mcp.example.com/mcp",
      "headers": {
        "X-Client": "fl"
      }
    }
  }
}
"#
        );
    }

    #[test]
    fn an_sse_remote_is_refused_for_antigravity() {
        assert_eq!(
            refusal(&Antigravity, SSE),
            "Antigravity does not support the legacy SSE transport; only a streamable HTTP \
             endpoint or a stdio server"
        );
    }

    #[test]
    fn any_secret_header_is_refused_for_antigravity() {
        for (body, header) in [(BEARER, "Authorization"), (WHOLE, "X-Api-Key")] {
            assert_eq!(
                refusal(&Antigravity, body),
                format!(
                    "the header `{header}` is a secret, and Antigravity expands no `${{…}}` in a \
                     header, so a secret header cannot reach the server"
                )
            );
        }
    }

    #[test]
    fn a_secret_under_another_name_is_refused_for_antigravity() {
        assert_eq!(
            refusal(&Antigravity, RENAMED),
            "`env.GITHUB_TOKEN` reads the variable `GH_PAT`, but a stdio server inherits \
             Antigravity's environment, so a secret cannot be read under another name"
        );
    }
}
