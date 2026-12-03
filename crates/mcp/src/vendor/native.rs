//! Composition and normalized catalog input for FerroHost project MCP renderers.

use super::{VendorRefusal, command, env, headers, refuse, url};
use crate::McpError;
use crate::catalog::{EnvValue, HeaderValue, Server, Transport, VendorName};
use ferrohost_contracts::{
    Mcp, McpConfig, McpEnvValue, McpHeaderValue, McpProjectTarget, McpServer,
};
use std::sync::OnceLock;

pub(super) static CLAUDE: Renderer = Renderer::new(
    VendorName::Claude,
    ferrohost_claude_mcp_target::PROJECT_MCP_TARGET,
);
pub(super) static ANTIGRAVITY: Renderer = Renderer::new(
    VendorName::Antigravity,
    ferrohost_antigravity_mcp_target::PROJECT_MCP_TARGET,
);
pub(super) static CODEX: Renderer = Renderer::new(
    VendorName::Codex,
    ferrohost_codex_mcp_target::PROJECT_MCP_TARGET,
);
pub(super) static GROK: Renderer = Renderer::new(
    VendorName::Grok,
    ferrohost_grok_mcp_target::PROJECT_MCP_TARGET,
);
pub(super) static MUSE: Renderer = Renderer::new(
    VendorName::Muse,
    ferrohost_muse_mcp_target::PROJECT_MCP_TARGET,
);

pub(super) struct Renderer {
    vendor: VendorName,
    target: McpProjectTarget,
    adapter: OnceLock<&'static dyn Mcp>,
}

enum InstallError {
    ConflictingTarget,
    AlreadyInstalled,
}

impl Renderer {
    const fn new(vendor: VendorName, target: McpProjectTarget) -> Self {
        Self {
            vendor,
            target,
            adapter: OnceLock::new(),
        }
    }

    fn install(&self, adapter: &'static dyn Mcp) -> Result<(), InstallError> {
        if adapter.vendor_id() != self.target.vendor_id
            || adapter.config_targets() != [self.target.path]
        {
            return Err(InstallError::ConflictingTarget);
        }
        self.adapter
            .set(adapter)
            .map_err(|_| InstallError::AlreadyInstalled)
    }

    fn get(&self) -> Result<&'static dyn Mcp, McpError> {
        self.adapter
            .get()
            .copied()
            .ok_or(McpError::MissingRenderer {
                vendor: self.target.title,
            })
    }

    pub(super) fn render<'a>(
        &self,
        name: &str,
        server: &'a Server,
    ) -> Result<McpConfig<'a>, VendorRefusal> {
        let adapter = self
            .get()
            .map_err(|error| refuse(self.vendor, name, error.to_string()))?;
        adapter
            .write_config(mcp_server(server))
            .map_err(|reason| refuse(self.vendor, name, reason))
    }
}

/// Installs the project MCP renderer once, before the application plans enabled Claude servers.
pub fn install_claude_mcp_adapter(adapter: &'static dyn Mcp) -> Result<(), &'static str> {
    CLAUDE.install(adapter).map_err(|error| match error {
        InstallError::ConflictingTarget => {
            "the Claude MCP renderer does not match the Claude project target"
        }
        InstallError::AlreadyInstalled => "the Claude MCP renderer is already installed",
    })
}

/// Installs the project MCP renderer once, before the application plans enabled Antigravity servers.
pub fn install_antigravity_mcp_adapter(adapter: &'static dyn Mcp) -> Result<(), &'static str> {
    ANTIGRAVITY.install(adapter).map_err(|error| match error {
        InstallError::ConflictingTarget => {
            "the Antigravity MCP renderer does not match the Antigravity project target"
        }
        InstallError::AlreadyInstalled => "the Antigravity MCP renderer is already installed",
    })
}

/// Installs the project MCP renderer once, before the application plans enabled Codex servers.
pub fn install_codex_mcp_adapter(adapter: &'static dyn Mcp) -> Result<(), &'static str> {
    CODEX.install(adapter).map_err(|error| match error {
        InstallError::ConflictingTarget => {
            "the Codex MCP renderer does not match the Codex project target"
        }
        InstallError::AlreadyInstalled => "the Codex MCP renderer is already installed",
    })
}

/// Installs the project MCP renderer once, before the application plans enabled Grok servers.
pub fn install_grok_mcp_adapter(adapter: &'static dyn Mcp) -> Result<(), &'static str> {
    GROK.install(adapter).map_err(|error| match error {
        InstallError::ConflictingTarget => {
            "the Grok MCP renderer does not match the Grok project target"
        }
        InstallError::AlreadyInstalled => "the Grok MCP renderer is already installed",
    })
}

/// Installs the project MCP renderer once, before the application plans enabled Muse servers.
pub fn install_muse_mcp_adapter(adapter: &'static dyn Mcp) -> Result<(), &'static str> {
    MUSE.install(adapter).map_err(|error| match error {
        InstallError::ConflictingTarget => {
            "the Muse MCP renderer does not match the Muse project target"
        }
        InstallError::AlreadyInstalled => "the Muse MCP renderer is already installed",
    })
}

/// A missing native renderer must stop planning before a refusal can be treated as a deletion.
pub(crate) fn require_renderer(vendor: VendorName) -> Result<(), McpError> {
    match vendor {
        VendorName::Claude => CLAUDE.get().map(|_| ()),
        VendorName::Antigravity => ANTIGRAVITY.get().map(|_| ()),
        VendorName::Codex => CODEX.get().map(|_| ()),
        VendorName::Grok => GROK.get().map(|_| ()),
        VendorName::Muse => MUSE.get().map(|_| ()),
        VendorName::Custom(_) => Ok(()),
    }
}

fn mcp_server(server: &Server) -> McpServer<'_> {
    match server.transport {
        Transport::Stdio => McpServer::Stdio {
            command: command(server),
            args: server.args.as_deref().unwrap_or_default(),
            env: env(server)
                .map(|(key, value)| {
                    let value = match value {
                        EnvValue::Literal(value) => McpEnvValue::Literal(value),
                        EnvValue::Secret { env } => {
                            McpEnvValue::Secret(env.as_deref().unwrap_or(key))
                        }
                    };
                    (key.as_str(), value)
                })
                .collect(),
        },
        Transport::Http | Transport::Sse => {
            let headers = headers(server)
                .map(|(key, value)| {
                    let value = match value {
                        HeaderValue::Literal(value) => McpHeaderValue::Literal(value),
                        HeaderValue::Secret { env, scheme } => McpHeaderValue::Secret {
                            env,
                            scheme: scheme.as_deref(),
                        },
                    };
                    (key.as_str(), value)
                })
                .collect();
            let url = url(server);
            match server.transport {
                Transport::Http => McpServer::Http { url, headers },
                Transport::Sse => McpServer::Sse { url, headers },
                Transport::Stdio => unreachable!(),
            }
        }
    }
}
