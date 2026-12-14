//! Ordered MCP fields shared by adapters with matching server schemas.

use ferrohost_contracts::{McpConfig, McpConfigValue, McpEnvValue, McpHeaderValue, McpServer};
use std::borrow::Cow;

/// Render the TOML server fields. The vendor title appears only in refusal messages.
pub fn render_mcp_servers<'a>(
    vendor: &str,
    server: McpServer<'a>,
) -> Result<McpConfig<'a>, String> {
    match server {
        McpServer::Stdio { command, args, env } => stdio(vendor, command, args, env),
        McpServer::Http { url, headers } => http(vendor, url, headers),
        McpServer::Sse { .. } => Err(format!(
            "{vendor} connects to streamable HTTP servers only, not SSE"
        )),
    }
}

fn stdio<'a>(
    vendor: &str,
    command: &'a str,
    args: &'a [String],
    env: Vec<(&'a str, McpEnvValue<'a>)>,
) -> Result<McpConfig<'a>, String> {
    use McpConfigValue::{List, Map, Text};

    let mut fields = vec![("command", Text(command))];
    if !args.is_empty() {
        fields.push(("args", List(args.iter().map(String::as_str).collect())));
    }
    let (mut literals, mut forwarded) = (Vec::new(), Vec::new());
    for (key, value) in env {
        match value {
            McpEnvValue::Literal(value) => literals.push((key, value.into())),
            McpEnvValue::Secret(var) if var == key => forwarded.push(var),
            McpEnvValue::Secret(var) => {
                return Err(format!(
                    "`env.{key}` reads the variable `{var}`, and {vendor} forwards \
                     a secret variable under its own name"
                ));
            }
        }
    }
    if !literals.is_empty() {
        fields.push(("env", Map(literals)));
    }
    if !forwarded.is_empty() {
        fields.push(("env_vars", List(forwarded)));
    }
    Ok(fields)
}

fn http<'a>(
    vendor: &str,
    url: &'a str,
    headers: Vec<(&'a str, McpHeaderValue<'a>)>,
) -> Result<McpConfig<'a>, String> {
    use McpConfigValue::{Map, Text};

    let mut fields = vec![("url", Text(url))];
    let (mut literals, mut from_env, mut bearer) = (Vec::new(), Vec::new(), None);
    for (header, value) in headers {
        match value {
            McpHeaderValue::Literal(value) => literals.push((header, value.into())),
            McpHeaderValue::Secret { env, scheme: None } => from_env.push((header, env.into())),
            McpHeaderValue::Secret {
                env,
                scheme: Some(scheme),
            } if header.eq_ignore_ascii_case("authorization")
                && scheme.eq_ignore_ascii_case("bearer") =>
            {
                bearer = Some(env);
            }
            McpHeaderValue::Secret {
                scheme: Some(scheme),
                ..
            } => {
                return Err(format!(
                    "the secret header `{header}` has the scheme `{scheme}`, and \
                     {vendor} sends a secret header either whole or as \
                     `Authorization: Bearer`"
                ));
            }
        }
    }
    if let Some(env) = bearer {
        fields.push(("bearer_token_env_var", Text(env)));
    }
    if !literals.is_empty() {
        fields.push(("http_headers", Map(literals)));
    }
    if !from_env.is_empty() {
        fields.push(("env_http_headers", Map(from_env)));
    }
    Ok(fields)
}

/// Render the JSON fields for CLIs with typed transports and template references.
pub fn render_json_mcp_servers(server: McpServer<'_>) -> McpConfig<'_> {
    use McpConfigValue::{List, Map, Text};

    match server {
        McpServer::Stdio { command, args, env } => {
            let mut fields = vec![("command", Text(command))];
            if !args.is_empty() {
                fields.push(("args", List(args.iter().map(String::as_str).collect())));
            }
            if !env.is_empty() {
                let env = env.into_iter().map(|(key, value)| {
                    let value = match value {
                        McpEnvValue::Literal(value) => Cow::Borrowed(value),
                        McpEnvValue::Secret(var) => Cow::Owned(format!("${{{var}}}")),
                    };
                    (key, value)
                });
                fields.push(("env", Map(env.collect())));
            }
            fields
        }
        McpServer::Http { url, headers } => json_remote("http", url, headers),
        McpServer::Sse { url, headers } => json_remote("sse", url, headers),
    }
}

fn json_remote<'a>(
    transport: &'static str,
    url: &'a str,
    headers: Vec<(&'a str, McpHeaderValue<'a>)>,
) -> McpConfig<'a> {
    use McpConfigValue::{Map, Text};

    let mut fields = vec![("type", Text(transport)), ("url", Text(url))];
    if !headers.is_empty() {
        let headers = headers.into_iter().map(|(name, value)| {
            let value = match value {
                McpHeaderValue::Literal(value) => Cow::Borrowed(value),
                McpHeaderValue::Secret { env, scheme: None } => Cow::Owned(format!("${{{env}}}")),
                McpHeaderValue::Secret {
                    env,
                    scheme: Some(scheme),
                } => Cow::Owned(format!("{scheme} ${{{env}}}")),
            };
            (name, value)
        });
        fields.push(("headers", Map(headers.collect())));
    }
    fields
}
