use super::{SandboxMode, render_execpolicy_prefix_rule};

/// The action requested for one native command rule.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExecpolicyIntent {
    Allow,
    Ask,
    Deny,
}

/// A normalized command pattern borrowed from the caller's policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExecpolicyPattern<'a> {
    Any,
    ArgvPrefix(&'a [String]),
    ShellGlob(&'a str),
}

/// Whether the native rule implements the request exactly or tightens it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExecpolicyFidelity {
    Exact,
    Stricter,
}

/// The native form of one rule, without deciding how to admit or combine rules.
#[derive(Debug, PartialEq, Eq)]
pub enum ExecpolicyTranslation {
    Rendered {
        line: String,
        fidelity: ExecpolicyFidelity,
        note: &'static str,
    },
    DroppedAllow(&'static str),
    UnsupportedAsk,
    UnsupportedDeny(&'static str),
}

impl ExecpolicyIntent {
    fn render(
        self,
        tokens: &[String],
        fidelity: ExecpolicyFidelity,
        note: &'static str,
    ) -> ExecpolicyTranslation {
        let decision = match self {
            Self::Allow => "allow",
            Self::Ask => "prompt",
            Self::Deny => "forbidden",
        };
        ExecpolicyTranslation::Rendered {
            line: render_execpolicy_prefix_rule(tokens, decision),
            fidelity,
            note,
        }
    }
}

/// Choose the native prefix rule under the caller's selected sandbox and admitted proof.
///
/// Raw argv elements are already literal tokens. Restrictive string globs can use only
/// their leading plain tokens, as determined by the caller's shared token predicate.
pub fn translate_execpolicy_rule(
    intent: ExecpolicyIntent,
    pattern: ExecpolicyPattern<'_>,
    sandbox: SandboxMode,
    allow_keeps_sandbox: bool,
    is_plain_token: impl Fn(&str) -> bool,
) -> ExecpolicyTranslation {
    use ExecpolicyFidelity::{Exact, Stricter};
    use ExecpolicyIntent::{Allow, Ask, Deny};
    use ExecpolicyTranslation::{DroppedAllow, UnsupportedAsk, UnsupportedDeny};

    let glob_tokens;
    let (prefix, from_glob) = match pattern {
        ExecpolicyPattern::ArgvPrefix(tokens) => (Some(tokens), false),
        ExecpolicyPattern::ShellGlob(glob) if intent != Allow => {
            glob_tokens = glob
                .split(' ')
                .take_while(|token| is_plain_token(token))
                .map(str::to_owned)
                .collect::<Vec<_>>();
            (
                (!glob_tokens.is_empty()).then_some(glob_tokens.as_slice()),
                true,
            )
        }
        ExecpolicyPattern::Any | ExecpolicyPattern::ShellGlob(_) => (None, false),
    };
    match (intent, prefix) {
        (Allow, Some(_)) if sandbox == SandboxMode::ReadOnly => {
            DroppedAllow("under the read-only sandbox a shell allow is never emitted")
        }
        (Allow, Some(tokens)) if allow_keeps_sandbox => Allow.render(
            tokens,
            Exact,
            "execpolicy prefix_rule over argv, compared token by token; the facts prove an allow keeps the sandbox",
        ),
        (Allow, Some(tokens)) => Ask.render(
            tokens,
            Stricter,
            "execpolicy allow may bypass the sandbox; unverified, so the command prompts instead",
        ),
        (Allow, None) => DroppedAllow("a string glob or an all-commands allow has no execpolicy form"),
        (_, Some(tokens)) if from_glob => intent.render(
            tokens,
            Stricter,
            "string glob reduced to its leading plain tokens: matches more (stricter)",
        ),
        (_, Some(tokens)) => intent.render(
            tokens,
            Exact,
            "execpolicy prefix_rule over argv, compared token by token",
        ),
        (Deny, None) => UnsupportedDeny(
            "execpolicy has no form for a command that is a pure glob or for all commands",
        ),
        (Ask, None) => UnsupportedAsk,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn globs_cut_at_the_first_nonplain_token_and_are_always_stricter() {
        let plain =
            |token: &str| !token.is_empty() && token.bytes().all(|byte| byte.is_ascii_alphabetic());
        for (glob, expected) in [
            (
                "git push",
                r#"prefix_rule(pattern=["git", "push"], decision="forbidden")"#,
            ),
            (
                "git  push",
                r#"prefix_rule(pattern=["git"], decision="forbidden")"#,
            ),
            (
                "git push*",
                r#"prefix_rule(pattern=["git"], decision="forbidden")"#,
            ),
        ] {
            let translated = translate_execpolicy_rule(
                ExecpolicyIntent::Deny,
                ExecpolicyPattern::ShellGlob(glob),
                SandboxMode::WorkspaceWrite,
                true,
                plain,
            );
            let ExecpolicyTranslation::Rendered { line, fidelity, .. } = translated else {
                panic!("expected a native deny for {glob}");
            };
            assert_eq!(line, expected);
            assert_eq!(fidelity, ExecpolicyFidelity::Stricter);
        }
        let translate = |intent| {
            translate_execpolicy_rule(
                intent,
                ExecpolicyPattern::ShellGlob("*cmd"),
                SandboxMode::WorkspaceWrite,
                true,
                plain,
            )
        };
        assert_eq!(
            translate(ExecpolicyIntent::Ask),
            ExecpolicyTranslation::UnsupportedAsk
        );
        assert!(matches!(
            translate(ExecpolicyIntent::Deny),
            ExecpolicyTranslation::UnsupportedDeny(_)
        ));
        assert!(matches!(
            translate(ExecpolicyIntent::Allow),
            ExecpolicyTranslation::DroppedAllow(_)
        ));
    }

    #[test]
    fn argv_allow_proof_is_needed_and_cannot_override_read_only() {
        let tokens = ["git".to_owned(), r#"a\b"c"#.to_owned(), "雪*".to_owned()];
        let translate = |sandbox, proof| {
            translate_execpolicy_rule(
                ExecpolicyIntent::Allow,
                ExecpolicyPattern::ArgvPrefix(&tokens),
                sandbox,
                proof,
                |_| panic!("raw argv needs no plain-token check"),
            )
        };
        assert!(matches!(
            translate(SandboxMode::ReadOnly, true),
            ExecpolicyTranslation::DroppedAllow(
                "under the read-only sandbox a shell allow is never emitted"
            )
        ));
        for (proof, decision, expected_fidelity) in [
            (false, "prompt", ExecpolicyFidelity::Stricter),
            (true, "allow", ExecpolicyFidelity::Exact),
        ] {
            let translated = translate(SandboxMode::WorkspaceWrite, proof);
            let ExecpolicyTranslation::Rendered { line, fidelity, .. } = translated else {
                panic!("expected a native rule under workspace-write");
            };
            assert_eq!(
                line,
                format!(r#"prefix_rule(pattern=["git", "a\\b\"c", "雪*"], decision="{decision}")"#)
            );
            assert_eq!(fidelity, expected_fidelity);
        }
    }
}
