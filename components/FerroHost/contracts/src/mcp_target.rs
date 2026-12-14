//! Static target metadata for native MCP project files.

/// The top-level server container in a native project config file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum McpProjectLayout {
    Json {
        servers_key: &'static str,
        /// Defaults for a new file only, with values encoded as JSON.
        default_top: &'static [(&'static str, &'static str)],
    },
    Toml {
        servers_key: &'static str,
    },
}

impl McpProjectLayout {
    /// The JSON object or TOML table that holds the server entries.
    pub const fn servers_key(self) -> &'static str {
        match self {
            Self::Json { servers_key, .. } | Self::Toml { servers_key } => servers_key,
        }
    }
}

/// Project-relative destination and layout for a built-in vendor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct McpProjectTarget {
    pub vendor_id: &'static str,
    pub title: &'static str,
    pub path: &'static str,
    pub layout: McpProjectLayout,
}
