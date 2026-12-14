//! Native tool-rule syntax used by Claude Code and Grok Build.

/// A read or write through the native file tools.
#[derive(Clone, Copy)]
pub enum FileAccess {
    Read,
    Write,
}

/// The protected path groups named by the caller.
#[derive(Clone, Copy)]
pub enum ProtectedPath {
    Settings,
    Git,
    ToolConfig,
}

/// The part of the rule's effect that affects native syntax.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Effect {
    Allow,
    Restrict,
}

/// One native syntax request. The caller selects and validates rules before rendering them.
pub enum Rule<'a> {
    WorkspaceFile(FileAccess, Option<&'a str>),
    ExternalFile(FileAccess, Option<&'a str>),
    ProtectedWrite(&'a [ProtectedPath]),
    ShellTool,
    ShellPrefix {
        /// The initial arguments that can be written without quoting or escaping.
        safe: &'a [String],
        /// The safe prefix covers all requested arguments.
        complete: bool,
    },
    ShellGlob(&'a str),
    WebTools,
    WebDomain(&'a str),
    Mcp {
        server: &'a str,
        tool: Option<&'a str>,
    },
    McpWithoutTarget,
    UnsupportedPattern,
}

/// What one native rendering represents.
#[derive(Clone, Copy)]
pub enum Fidelity {
    Exact,
    ToolScoped,
    BroaderRestriction,
}

/// Entries and their scope, or the reason a request has no native form.
pub enum Translation {
    Native {
        entries: Vec<String>,
        fidelity: Fidelity,
        detail: &'static str,
    },
    Unsupported(&'static str),
}

/// Adapter-specific write tools and protected paths for the shared rule grammar.
pub struct Dialect {
    write_tools: &'static [&'static str],
    settings_globs: &'static [&'static str],
    tool_config_globs: &'static [&'static str],
    protected_detail: &'static str,
}

impl Dialect {
    pub const fn new(
        write_tools: &'static [&'static str],
        settings_globs: &'static [&'static str],
        tool_config_globs: &'static [&'static str],
        protected_detail: &'static str,
    ) -> Self {
        Self {
            write_tools,
            settings_globs,
            tool_config_globs,
            protected_detail,
        }
    }

    fn file_entries(&self, access: FileAccess, path: &str) -> Vec<String> {
        match access {
            FileAccess::Read => vec![read_rule(path)],
            FileAccess::Write => self
                .write_tools
                .iter()
                .map(|tool| file_tool_rule(tool, path))
                .collect(),
        }
    }

    fn protected_entries(&self, classes: &[ProtectedPath]) -> Vec<String> {
        classes
            .iter()
            .flat_map(|class| match class {
                ProtectedPath::Settings => self.settings_globs,
                ProtectedPath::Git => &[".git/**"],
                ProtectedPath::ToolConfig => self.tool_config_globs,
            })
            .flat_map(|glob| {
                self.write_tools
                    .iter()
                    .map(move |tool| file_tool_rule(tool, glob))
            })
            .collect()
    }

    /// Render a single request using the supplied adapter dialect.
    pub fn render(&self, rule: Rule<'_>, effect: Effect) -> Translation {
        use Fidelity::{BroaderRestriction, Exact, ToolScoped};
        use Rule::*;

        let (tool_scope, tool_detail) = if effect == Effect::Allow {
            (Exact, "tool rule")
        } else {
            (
                ToolScoped,
                "tool-scoped: binds this tool only, not shell, MCP or plugins",
            )
        };
        let native = |entries, fidelity, detail| Translation::Native {
            entries,
            fidelity,
            detail,
        };
        let unsupported = Translation::Unsupported;

        match rule {
            WorkspaceFile(access, glob) => {
                // Anchor even bare names so a vendor's any-depth match cannot widen an allow.
                let glob = glob.unwrap_or("**");
                native(
                    self.file_entries(access, &format!("./{glob}")),
                    tool_scope,
                    tool_detail,
                )
            }
            ExternalFile(access, Some(glob)) => native(
                self.file_entries(access, &format!("/{glob}")),
                tool_scope,
                tool_detail,
            ),
            ExternalFile(_, None) => unsupported(
                "every path outside the workspace cannot be separated from workspace paths in a tool rule",
            ),
            ProtectedWrite(classes) => native(
                self.protected_entries(classes),
                ToolScoped,
                self.protected_detail,
            ),
            ShellTool => native(vec![BASH_TOOL_RULE.to_owned()], Exact, "whole Bash tool"),
            ShellPrefix {
                safe,
                complete: true,
            } => native(
                Vec::from(bash_prefix_rules(safe)),
                Exact,
                "argv prefix as `prefix` and `prefix *`",
            ),
            ShellPrefix {
                safe,
                complete: false,
            } if effect == Effect::Allow || safe.is_empty() => unsupported(
                "an argv token needs shell quoting or holds a wildcard, which a Bash rule cannot state exactly",
            ),
            ShellPrefix {
                safe,
                complete: false,
            } => native(
                Vec::from(bash_prefix_rules(safe)),
                BroaderRestriction,
                "truncated at the first token that needs quoting: matches more than requested (stricter)",
            ),
            // The legacy prefix form would match every command that starts with the prefix.
            ShellGlob(glob) if glob.ends_with(":*") => {
                unsupported("a trailing `:*` reads as a legacy prefix and matches more")
            }
            ShellGlob(glob) => native(vec![bash_rule(glob)], Exact, "string glob"),
            WebTools => native(
                vec![
                    WEB_FETCH_TOOL_RULE.to_owned(),
                    WEB_SEARCH_TOOL_RULE.to_owned(),
                ],
                tool_scope,
                tool_detail,
            ),
            WebDomain(domain) if domain.starts_with("*.") && effect == Effect::Allow => {
                unsupported("a wildcard domain has no documented WebFetch form")
            }
            WebDomain(domain) if domain.starts_with("*.") => native(
                vec![WEB_FETCH_TOOL_RULE.to_owned()],
                ToolScoped,
                "a wildcard domain has no documented form: every WebFetch is covered (stricter); tool-scoped",
            ),
            WebDomain(domain) => {
                native(vec![web_fetch_domain_rule(domain)], tool_scope, tool_detail)
            }
            Mcp { server, tool } => native(vec![mcp_rule(server, tool)], Exact, "MCP rule"),
            McpWithoutTarget => unsupported("every MCP server has no documented wildcard form"),
            UnsupportedPattern => unsupported("pattern kind"),
        }
    }
}

/// A rule for the whole Bash tool.
pub const BASH_TOOL_RULE: &str = "Bash";

/// A rule for the whole WebFetch tool.
pub const WEB_FETCH_TOOL_RULE: &str = "WebFetch";

/// A rule for the whole WebSearch tool.
pub const WEB_SEARCH_TOOL_RULE: &str = "WebSearch";

/// Render a native file rule for a tool and path pattern chosen by the caller.
pub fn file_tool_rule(tool: &str, path: &str) -> String {
    format!("{tool}({path})")
}

/// Render a file-read rule for a path pattern chosen by the caller.
pub fn read_rule(path: &str) -> String {
    file_tool_rule("Read", path)
}

/// Render a Bash rule for a command pattern chosen by the caller.
pub fn bash_rule(pattern: &str) -> String {
    format!("{BASH_TOOL_RULE}({pattern})")
}

/// Render the exact and trailing-arguments forms of a caller-selected argument prefix.
pub fn bash_prefix_rules(argv: &[String]) -> [String; 2] {
    let prefix = argv.join(" ");
    [bash_rule(&prefix), bash_rule(&format!("{prefix} *"))]
}

/// Render a WebFetch rule for an exact domain.
pub fn web_fetch_domain_rule(domain: &str) -> String {
    format!("{WEB_FETCH_TOOL_RULE}(domain:{domain})")
}

/// Render a rule for an MCP server or for one of its tools.
pub fn mcp_rule(server: &str, tool: Option<&str>) -> String {
    match tool {
        Some(tool) => format!("mcp__{server}__{tool}"),
        None => format!("mcp__{server}"),
    }
}
