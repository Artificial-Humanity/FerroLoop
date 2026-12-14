//! Codex row grammar for terminal captures that the caller has already normalized.

use std::ops::Range;

use ferrohost_contracts::{ReadinessEvidence, ScreenActivityEvidence, ScreenBlockerEvidence};

const PROMPT_GLYPH: char = '›';

/// Blank Codex composer prompt row.
pub const EMPTY_COMPOSER_PROMPT_ROW: &str = "› ";

/// Empty composer including the blank separator required above the footer.
pub const EMPTY_COMPOSER_ROWS: &[&str] = &[EMPTY_COMPOSER_PROMPT_ROW, ""];

pub(crate) fn readiness_evidence(normalized_screen: &str) -> ReadinessEvidence {
    let rows: Vec<_> = normalized_screen.lines().collect();
    let composer = composer_range(&rows);
    // A located composer bounds the busy scan so text in an owner's draft is excluded.
    let status_rows = &rows[..composer.as_ref().map_or(rows.len(), |range| range.start)];
    let activity = if has_busy_status(status_rows) {
        Some(ScreenActivityEvidence::Busy)
    } else {
        composer
            .is_none()
            .then_some(ScreenActivityEvidence::ComposerUnlocated)
    };
    ReadinessEvidence {
        blocker: (composer.is_none() && has_sign_in_rows(&rows))
            .then_some(ScreenBlockerEvidence::SignIn),
        activity,
    }
}

fn prompt_suffix(row: &str) -> Option<&str> {
    row.trim_start()
        .strip_prefix(PROMPT_GLYPH)
        .filter(|suffix| suffix.is_empty() || suffix.starts_with(' '))
}

/// Whether the row starts with the primary Codex composer glyph.
pub fn is_prompt_row(row: &str) -> bool {
    prompt_suffix(row).is_some()
}

/// Codex footers are indented at least two spaces and carry a middle dot.
pub fn is_footer_row(row: &str) -> bool {
    row.starts_with("  ") && row.contains('·')
}

/// Locate the last primary prompt above a contiguous footer block separated by a blank row.
/// The range includes the prompt, continuation rows, and the blank separator above the footer.
pub fn composer_range(rows: &[&str]) -> Option<Range<usize>> {
    let prompt = rows.iter().rposition(|row| is_prompt_row(row))?;
    let last = rows.iter().rposition(|row| !row.trim().is_empty())?;
    if last <= prompt {
        return None;
    }
    let mut footer_start = last;
    while footer_start > 0 && !rows[footer_start - 1].trim().is_empty() {
        footer_start -= 1;
    }
    if footer_start <= prompt
        || !rows[footer_start..=last]
            .iter()
            .all(|row| is_footer_row(row))
    {
        return None;
    }
    Some(prompt..footer_start)
}

/// Whether trimmed prompt text is the static Codex ghost placeholder.
pub fn is_ghost_placeholder(text: &str) -> bool {
    text == "Ask Codex to do anything"
}

/// Whether the composer rows contain only a blank prompt or the static ghost placeholder.
pub fn composer_is_empty(rows: &[&str]) -> bool {
    rows.split_first().is_some_and(|(prompt, following)| {
        prompt_suffix(prompt).is_some_and(|suffix| {
            let text = suffix.trim();
            (text.is_empty() || is_ghost_placeholder(text))
                && following.iter().all(|row| row.trim().is_empty())
        })
    })
}

/// The state of the Codex composer in a normalized terminal capture.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ComposerState {
    Empty,
    Occupied,
    Unlocatable,
}

/// Locate and classify the composer in normalized rows.
pub fn composer_state(rows: &[&str]) -> ComposerState {
    let Some(composer) = composer_range(rows) else {
        return ComposerState::Unlocatable;
    };
    if composer_is_empty(&rows[composer]) {
        ComposerState::Empty
    } else {
        ComposerState::Occupied
    }
}

/// Whether any of the supplied status rows show Codex working.
pub fn has_busy_status(rows: &[&str]) -> bool {
    rows.iter().any(|row| {
        let status = row.trim();
        status.starts_with("• Working (")
            || status.starts_with("• Working...")
            || status.starts_with("• Working…")
            || (row.starts_with("• ") && row.trim_end().ends_with("esc to interrupt)"))
    })
}

/// Whether a welcome heading is followed by the Codex sign-in choice within twelve rows.
pub fn has_sign_in_rows(rows: &[&str]) -> bool {
    rows.iter()
        .rposition(|row| {
            matches!(
                row.trim(),
                "Welcome to Codex" | "Welcome to Codex, OpenAI's command-line coding agent"
            )
        })
        .is_some_and(|heading| {
            rows[heading + 1..].iter().take(12).any(|row| {
                row.trim_start()
                    .trim_start_matches(['>', PROMPT_GLYPH])
                    .trim()
                    == "1. Sign in with ChatGPT"
            })
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn composer_range_includes_only_the_last_prompt_and_rows_before_the_footer() {
        let rows = [
            "› earlier prompt",
            "• Earlier reply",
            "  › Ask Codex to do anything",
            "   ",
            "  model·path",
            "  shortcuts · status",
            " ",
        ];
        let range = composer_range(&rows).expect("composer and footer");
        assert_eq!(range, 2..4);
        assert!(composer_is_empty(&rows[range]));
        assert!(!composer_is_empty(&[rows[2], "  /model"]));
        assert_eq!(composer_state(&rows), ComposerState::Empty);

        let mut occupied = rows;
        occupied[2] = "  › /model";
        assert_eq!(composer_state(&occupied), ComposerState::Occupied);

        let mut joined = rows;
        joined[3] = "  draft continuation";
        assert_eq!(composer_range(&joined), None);
        assert_eq!(composer_state(&joined), ComposerState::Unlocatable);
    }
}
