//! Native command and endpoint selection for AgentAPI message delivery.

use std::ffi::OsString;
use std::fmt;
use std::path::{Path, PathBuf};

use crate::{
    AGENTAPI_EXE_ENV, AGY_BINARY, CONVERSATION_ID_ENV, CSRF_TOKEN_ENV, LS_ADDRESS_ENV,
    loopback_ls_port,
};

/// A configured Antigravity executable path is usable when it points to a file,
/// unless its basename is valid UTF-8 and ends in `.old`.
pub fn agy_exe_is_usable(path: &Path) -> bool {
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
    !name.ends_with(".old") && path.is_file()
}

/// Pick an Antigravity `agentapi` binary.
///
/// `configured` (the route) wins when it is usable. Then `env_exe`
/// (`ANTIGRAVITY_AGENTAPI_EXE`) when that path is usable. Then
/// `$HOME/.local/bin/agy` when that file exists. Otherwise the bare `agy`
/// command name, which the caller resolves through `PATH`.
pub fn resolve_agy_exe(
    configured: Option<&Path>,
    env_exe: Option<&Path>,
    home: Option<&Path>,
) -> PathBuf {
    if let Some(path) = configured.filter(|path| agy_exe_is_usable(path)) {
        return path.to_path_buf();
    }
    if let Some(path) = env_exe.filter(|path| agy_exe_is_usable(path)) {
        return path.to_path_buf();
    }
    if let Some(home) = home {
        let local = home.join(".local").join("bin").join(AGY_BINARY);
        if local.is_file() {
            return local;
        }
    }
    PathBuf::from(AGY_BINARY)
}

/// Report label for a failed send process.
pub const SEND_MESSAGE_LABEL: &str = "agy send-message";

/// Source context that must be stripped after rebuilding an AgentAPI child's environment.
pub const SEND_MESSAGE_ENV_REMOVALS: [&str; 3] = [
    "ANTIGRAVITY_PROJECT_ID",
    "ANTIGRAVITY_TRAJECTORY_ID",
    "ANTIGRAVITY_SOURCE_METADATA",
];

/// Address and token supplied together by the registered route or process environment.
pub struct AgentApiEndpoint<'a> {
    pub address: Option<&'a str>,
    pub csrf_token: Option<&'a str>,
}

/// One command to enqueue a message. The caller owns execution, environment scrubbing and retry.
pub struct AgentApiSendPlan {
    pub executable: PathBuf,
    pub args: [OsString; 5],
    pub env_overrides: Vec<(OsString, OsString)>,
    /// Unset fields rejected by endpoint selection even if present in the inherited environment.
    pub env_removals: Vec<&'static str>,
}

impl fmt::Debug for AgentApiSendPlan {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("AgentApiSendPlan(<redacted>)")
    }
}

impl AgentApiSendPlan {
    /// Use a registered address when the caller admits it. Select the environment token
    /// as an explicit override for that address only when both sources name the same
    /// admitted endpoint.
    pub fn new(
        executable: PathBuf,
        conversation_id: &str,
        title: &str,
        body: &str,
        route: AgentApiEndpoint<'_>,
        environment: AgentApiEndpoint<'_>,
        mut address_is_live: impl FnMut(&str) -> bool,
    ) -> Self {
        let mut accept = |address: &&str| !address.is_empty() && address_is_live(address);
        let route_address = route.address.filter(&mut accept);
        let env_address = environment.address.filter(accept);
        let route_token = route.csrf_token.filter(|token| !token.trim().is_empty());
        let env_token = environment
            .csrf_token
            .filter(|token| !token.trim().is_empty());

        let (address, token) = if let Some(route_address) = route_address {
            let token = route_token.or_else(|| {
                env_address
                    .filter(|env_address| {
                        match (
                            loopback_ls_port(route_address),
                            loopback_ls_port(env_address),
                        ) {
                            (Some(route_port), Some(env_port)) => route_port == env_port,
                            (None, None) => route_address == *env_address,
                            _ => false,
                        }
                    })
                    .and(env_token)
            });
            (Some(route_address), token)
        } else if env_address.is_some() {
            (env_address, env_token)
        } else {
            (None, route_token.or(env_token))
        };

        let mut env_overrides = vec![
            (CONVERSATION_ID_ENV.into(), conversation_id.into()),
            (AGENTAPI_EXE_ENV.into(), executable.as_os_str().to_owned()),
        ];
        let mut env_removals = Vec::new();
        if let Some(address) = address {
            env_overrides.push((LS_ADDRESS_ENV.into(), address.into()));
        } else {
            env_removals.push(LS_ADDRESS_ENV);
        }
        if let Some(token) = token {
            env_overrides.push((CSRF_TOKEN_ENV.into(), token.into()));
        } else {
            env_removals.push(CSRF_TOKEN_ENV);
        }

        // A bare title would be read as the recipient. Keep exactly one title flag.
        let title = title.strip_prefix("--title=").unwrap_or(title);
        Self {
            executable,
            args: [
                "agentapi".into(),
                "send-message".into(),
                format!("--title={title}").into(),
                conversation_id.into(),
                body.into(),
            ],
            env_overrides,
            env_removals,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MAIN_ADDRESS: &str = "localhost:7101";
    const OTHER_ALIAS: &str = " [::1]:7101 ";
    const DIFFERENT_ADDRESS: &str = "127.0.0.1:7102";
    const DEAD_ADDRESS: &str = "127.0.0.1:7103";
    const MOCK_ENDPOINT: &str = "fixture-endpoint";
    const OTHER_MOCK_ENDPOINT: &str = "fixture-endpoint ";
    const FOREIGN_ADDRESS: &str = "foreign.invalid:7101";
    const ROUTE_TOKEN: &str = " route-token ";
    const ENV_TOKEN: &str = " env-token ";

    fn endpoint<'a>(address: Option<&'a str>, csrf_token: Option<&'a str>) -> AgentApiEndpoint<'a> {
        AgentApiEndpoint {
            address,
            csrf_token,
        }
    }

    fn env_value<'a>(plan: &'a AgentApiSendPlan, key: &str) -> Option<&'a str> {
        plan.env_overrides
            .iter()
            .find(|(name, _)| name == key)
            .map(|(_, value)| value.to_str().unwrap())
    }

    #[test]
    fn endpoint_and_token_overrides_follow_admitted_route_then_environment_precedence() {
        let cases = [
            (
                Some(MAIN_ADDRESS),
                Some(ROUTE_TOKEN),
                Some(OTHER_ALIAS),
                Some(ENV_TOKEN),
                Some(MAIN_ADDRESS),
                Some(ROUTE_TOKEN),
            ),
            (
                Some(MAIN_ADDRESS),
                Some(" \t "),
                Some(OTHER_ALIAS),
                Some(ENV_TOKEN),
                Some(MAIN_ADDRESS),
                Some(ENV_TOKEN),
            ),
            (
                Some(MAIN_ADDRESS),
                None,
                Some(DIFFERENT_ADDRESS),
                Some(ENV_TOKEN),
                Some(MAIN_ADDRESS),
                None,
            ),
            (
                Some(DEAD_ADDRESS),
                Some(ROUTE_TOKEN),
                Some(DIFFERENT_ADDRESS),
                Some(ENV_TOKEN),
                Some(DIFFERENT_ADDRESS),
                Some(ENV_TOKEN),
            ),
            (
                Some(FOREIGN_ADDRESS),
                Some(ROUTE_TOKEN),
                Some(DIFFERENT_ADDRESS),
                Some("\n"),
                Some(DIFFERENT_ADDRESS),
                None,
            ),
            (
                Some(MAIN_ADDRESS),
                None,
                Some(DEAD_ADDRESS),
                Some(ENV_TOKEN),
                Some(MAIN_ADDRESS),
                None,
            ),
            (
                Some(DEAD_ADDRESS),
                Some(ROUTE_TOKEN),
                None,
                Some(ENV_TOKEN),
                None,
                Some(ROUTE_TOKEN),
            ),
            (
                Some(""),
                None,
                Some(DEAD_ADDRESS),
                Some(ENV_TOKEN),
                None,
                Some(ENV_TOKEN),
            ),
            (None, Some("\t"), None, Some(" "), None, None),
            (
                Some(MOCK_ENDPOINT),
                None,
                Some(MOCK_ENDPOINT),
                Some(ENV_TOKEN),
                Some(MOCK_ENDPOINT),
                Some(ENV_TOKEN),
            ),
            (
                Some(MOCK_ENDPOINT),
                None,
                Some(OTHER_MOCK_ENDPOINT),
                Some(ENV_TOKEN),
                Some(MOCK_ENDPOINT),
                None,
            ),
            (
                Some(MOCK_ENDPOINT),
                None,
                Some(MAIN_ADDRESS),
                Some(ENV_TOKEN),
                Some(MOCK_ENDPOINT),
                None,
            ),
        ];

        for (route_address, route_token, env_address, env_token, address, token) in cases {
            let mut observed = Vec::new();
            let plan = AgentApiSendPlan::new(
                PathBuf::from("fake-agy"),
                "conversation",
                "title",
                "body",
                endpoint(route_address, route_token),
                endpoint(env_address, env_token),
                |candidate| {
                    observed.push(candidate.to_owned());
                    candidate != DEAD_ADDRESS && candidate != FOREIGN_ADDRESS
                },
            );
            assert_eq!(
                observed,
                [route_address, env_address]
                    .into_iter()
                    .flatten()
                    .filter(|candidate| !candidate.is_empty())
                    .collect::<Vec<_>>()
            );
            assert_eq!(env_value(&plan, LS_ADDRESS_ENV), address);
            assert_eq!(env_value(&plan, CSRF_TOKEN_ENV), token);
            assert_eq!(
                plan.env_removals,
                [
                    address.is_none().then_some(LS_ADDRESS_ENV),
                    token.is_none().then_some(CSRF_TOKEN_ENV),
                ]
                .into_iter()
                .flatten()
                .collect::<Vec<_>>()
            );
        }
    }

    #[test]
    fn the_plan_preserves_native_arguments_and_redacts_the_payload() {
        let plan = AgentApiSendPlan::new(
            PathBuf::from("fake-agy"),
            " conversation ",
            "--title=Test α",
            " raw\nbody ",
            endpoint(Some(MAIN_ADDRESS), Some(ROUTE_TOKEN)),
            endpoint(None, None),
            |_| true,
        );
        assert_eq!(plan.executable, PathBuf::from("fake-agy"));
        assert_eq!(
            plan.args,
            [
                "agentapi",
                "send-message",
                "--title=Test α",
                " conversation ",
                " raw\nbody "
            ]
            .map(OsString::from)
        );
        assert_eq!(
            plan.env_overrides,
            [
                (CONVERSATION_ID_ENV, " conversation "),
                (AGENTAPI_EXE_ENV, "fake-agy"),
                (LS_ADDRESS_ENV, MAIN_ADDRESS),
                (CSRF_TOKEN_ENV, ROUTE_TOKEN),
            ]
            .map(|(key, value)| (OsString::from(key), OsString::from(value)))
        );
        assert_eq!(format!("{plan:?}"), "AgentApiSendPlan(<redacted>)");
    }

    #[cfg(unix)]
    #[test]
    fn the_plan_copies_the_executable_as_native_os_bytes() {
        use std::os::unix::ffi::OsStringExt;

        let executable = OsString::from_vec(b"fake-agy-\xff".to_vec());
        let plan = AgentApiSendPlan::new(
            PathBuf::from(&executable),
            "conversation",
            "title",
            "body",
            endpoint(None, None),
            endpoint(None, None),
            |_| unreachable!(),
        );
        assert_eq!(plan.executable.as_os_str(), executable);
        assert_eq!(plan.env_overrides[1], (AGENTAPI_EXE_ENV.into(), executable));
    }
}
