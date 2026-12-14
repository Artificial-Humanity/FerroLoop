//! Project MCP server rendering. The caller owns catalog policy and config file edits.

use crate::Adapter;
use std::borrow::Cow;

/// Validated catalog data for one server. Environment variables and headers retain their
/// caller-supplied order. Secret references contain environment variable names.
#[derive(Debug)]
pub enum McpServer<'a> {
    Stdio {
        command: &'a str,
        args: &'a [String],
        env: Vec<(&'a str, McpEnvValue<'a>)>,
    },
    Http {
        url: &'a str,
        headers: Vec<(&'a str, McpHeaderValue<'a>)>,
    },
    Sse {
        url: &'a str,
        headers: Vec<(&'a str, McpHeaderValue<'a>)>,
    },
}

#[derive(Debug)]
pub enum McpEnvValue<'a> {
    Literal(&'a str),
    Secret(&'a str),
}

#[derive(Debug)]
pub enum McpHeaderValue<'a> {
    Literal(&'a str),
    Secret {
        env: &'a str,
        scheme: Option<&'a str>,
    },
}

/// One server's vendor-native fields, in the order the caller serializes them.
pub type McpConfig<'a> = Vec<(&'static str, McpConfigValue<'a>)>;

#[derive(Debug, PartialEq, Eq)]
pub enum McpConfigValue<'a> {
    Text(&'a str),
    List(Vec<&'a str>),
    /// Ordered entries whose values may be borrowed or constructed by the renderer.
    Map(Vec<(&'a str, Cow<'a, str>)>),
}

pub trait Mcp: Adapter {
    /// MCP config paths relative to the project root.
    fn config_targets(&self) -> &'static [&'static str];

    /// Render one server from the supplied data. Return a clause explaining an unsupported
    /// transport or setting. Rendering uses neither files nor the process environment.
    fn write_config<'a>(&self, server: McpServer<'a>) -> Result<McpConfig<'a>, String>;
}
