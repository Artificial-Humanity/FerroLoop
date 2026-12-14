use crate::VENDOR_ID;

const HOST_TARGET_PREFIX: &str = "claude:";

/// Recognize the vendor suffix of an ID reported by the host.
pub fn has_hosted_session_suffix(session_id: &str) -> bool {
    session_id
        .rsplit_once('.')
        .is_some_and(|(_, vendor)| vendor.eq_ignore_ascii_case(VENDOR_ID))
}

/// Qualify a lookup target as Claude so a bare persona cannot select another vendor's session.
pub fn qualified_host_target(raw: &str) -> Option<String> {
    let raw = raw.trim();
    let raw = raw.strip_prefix(HOST_TARGET_PREFIX).unwrap_or(raw);
    let persona = if let Some((persona, vendor)) = raw.rsplit_once('.') {
        if !vendor.eq_ignore_ascii_case(VENDOR_ID) {
            return None;
        }
        persona
    } else {
        raw
    };
    if persona.is_empty() || persona.contains(':') || persona.contains('.') {
        return None;
    }
    Some(format!("{HOST_TARGET_PREFIX}{persona}"))
}

/// Return the raw persona hint at the first separator, preferring the vendor prefix.
/// The caller handles target cleanup, persona normalization and transcript lookup.
pub fn transcript_target_persona_hint(target: &str) -> Option<&str> {
    let (first, second) = target.split_once(['.', ':'])?;
    if first.eq_ignore_ascii_case(VENDOR_ID) {
        Some(second)
    } else if second.eq_ignore_ascii_case(VENDOR_ID) {
        Some(first)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn qualified_host_targets_preserve_the_exact_prefix_and_suffix_rules() {
        for (raw, expected) in [
            ("\u{2002} Ferris \t", Some("claude:Ferris")),
            ("claude:Ferris", Some("claude:Ferris")),
            ("claude:Ferris.CLAUDE", Some("claude:Ferris")),
            ("Ferris.CLaUdE ", Some("claude:Ferris")),
            ("claude: Ferris", Some("claude: Ferris")),
            ("Ferris .claude", Some("claude:Ferris ")),
            ("", None),
            (" \t ", None),
            ("claude:", None),
            (".claude", None),
            ("Claude:Ferris", None),
            ("CLAUDE:Ferris.claude", None),
            ("claude:claude:Ferris", None),
            ("claude:Ferris.codex", None),
            ("project.Ferris.claude", None),
            ("Ferris.claude.extra", None),
        ] {
            assert_eq!(qualified_host_target(raw).as_deref(), expected, "{raw:?}");
        }
    }

    #[test]
    fn reported_hosted_suffix_uses_only_the_final_untrimmed_field() {
        for (session_id, expected) in [
            ("Ferris.CLAUDE", true),
            ("project.Ferris.claude", true),
            (".claude", true),
            ("claude:Ferris", false),
            ("Ferris.claude ", false),
            ("Ferris.claude.codex", false),
        ] {
            assert_eq!(
                has_hosted_session_suffix(session_id),
                expected,
                "{session_id:?}"
            );
        }
    }

    #[test]
    fn transcript_target_hint_uses_the_first_separator_and_preserves_raw_persona() {
        for (target, expected) in [
            ("CLAUDE:Ferris", Some("Ferris")),
            ("Ferris.CLaUdE", Some("Ferris")),
            ("Claude.CLAUDE", Some("CLAUDE")),
            ("Claude:Ferris.claude", Some("Ferris.claude")),
            ("Claude.Ferris:extra", Some("Ferris:extra")),
            ("Claude: Ferris", Some(" Ferris")),
            ("Ferris :Claude", Some("Ferris ")),
            ("Claude:", Some("")),
            (".claude", Some("")),
            ("Ferris", None),
            ("Ferris.claude.extra", None),
            ("project.Ferris.claude", None),
            (" Claude:Ferris", None),
            ("Ferris:Claude ", None),
        ] {
            assert_eq!(
                transcript_target_persona_hint(target),
                expected,
                "{target:?}"
            );
        }
    }
}
