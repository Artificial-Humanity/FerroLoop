use ferrohost_contracts::{
    ComposerGeometry, ReadinessEvidence, ScreenActivityEvidence, ScreenBlockerEvidence,
    is_horizontal_rule_line, strip_dialog_box_prefix,
};

use crate::ClaudeTerminalAdapter;

const PASTE_MARKER: &str = "[Pasted text";
const COMPACT_PASTE_MARKER: &str = "[Pastedtext#";
const LINE_SUFFIXES: [&str; 2] = ["lines]", "line]"];
const EMPTY_COMPOSER_PROMPT_ROW: &str = "❯ ";

/// Line-count evidence from a Claude paste marker that may still be drawing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PartialPasteMarker {
    AwaitingLineCount,
    LineCount(usize),
}

pub(crate) fn readiness_evidence(normalized_screen: &str) -> ReadinessEvidence {
    let lines: Vec<_> = normalized_screen.lines().collect();
    ReadinessEvidence {
        blocker: ClaudeTerminalAdapter::is_workspace_trust_dialog(
            lines.iter().copied().map(strip_dialog_box_prefix),
        )
        .then_some(ScreenBlockerEvidence::DialogCandidate),
        activity: ClaudeTerminalAdapter::is_main_turn_busy(&lines)
            .then_some(ScreenActivityEvidence::Busy),
    }
}

impl ClaudeTerminalAdapter {
    /// Native geometry used to locate the terminal composer.
    pub const COMPOSER_GEOMETRY: ComposerGeometry = ComposerGeometry::RuleDelimited;

    /// Whether the composer expects bracketed paste for inserted text.
    pub const COMPOSER_PASTE_BRACKETED: bool = true;

    /// Rows that represent an empty composer between the surrounding rules.
    pub const EMPTY_COMPOSER_ROWS: &[&str] = &[EMPTY_COMPOSER_PROMPT_ROW];

    /// Recognize the native workspace-trust prompt in normalized screen rows, top to bottom.
    /// The caller strips leading whitespace and dialog-box prefixes before passing the rows.
    pub fn is_workspace_trust_dialog<'a>(rows: impl DoubleEndedIterator<Item = &'a str>) -> bool {
        let mut tail = rows
            .rev()
            .map(|row| row.trim_end().trim_end_matches(['│', '┃']).trim_end())
            .filter(|row| !row.is_empty())
            .take(12);
        tail.next() == Some("Enter to confirm · Esc to cancel")
            && tail
                .by_ref()
                .take(2)
                .map(|row| row.trim_start_matches('❯').trim_start())
                .eq(["Yes, I trust this folder", "No, exit"])
            && tail.any(|row| row.starts_with("Quick safety check:"))
    }

    /// Look for the native interruption hint in the footer below the last rule.
    pub fn is_main_turn_busy(lines: &[&str]) -> bool {
        framed_footer(lines).is_some_and(main_turn_busy)
    }

    /// Check the first suffix cell of a prompt row selected by the caller.
    pub fn prompt_suffix_starts_at_column(prompt: &str, col: u16) -> bool {
        let trimmed = prompt.trim_start_matches(' ');
        let Some(suffix) = trimmed
            .strip_prefix(EMPTY_COMPOSER_PROMPT_ROW)
            .or_else(|| trimmed.strip_prefix("❯\u{a0}"))
        else {
            return false;
        };
        usize::from(col) == prompt.len() - trimmed.len() + 2
            && suffix.starts_with(|c: char| !c.is_whitespace())
    }

    /// Find the literal marker opener anywhere in the supplied text.
    pub fn contains_paste_marker(text: &str) -> bool {
        text.contains(PASTE_MARKER)
    }

    /// Check for the literal marker opener at the start of the supplied text.
    pub fn starts_with_paste_marker(text: &str) -> bool {
        text.starts_with(PASTE_MARKER)
    }

    /// Parse a complete compact marker and return its line count and untouched remainder.
    pub fn strip_compact_paste_marker(compact: &str) -> Option<(usize, &str)> {
        let (id, count, tail) = compact_paste_marker_fields(compact)?;
        if id.parse::<usize>().ok()? == 0 {
            return None;
        }
        let count = count.parse::<usize>().ok()?;
        if count == 0 {
            return None;
        }
        let rest = LINE_SUFFIXES
            .into_iter()
            .find_map(|suffix| tail.strip_prefix(suffix))?;
        Some((count, rest))
    }

    /// Recognize a compact marker being drawn, including a fully drawn suffix.
    /// The ID only needs to be an ASCII digit run. The caller checks line-count ownership.
    pub fn partial_compact_paste_marker(compact: &str) -> Option<PartialPasteMarker> {
        let (_, count, tail) = compact_paste_marker_fields(compact)?;
        if count.is_empty() && tail.is_empty() {
            return Some(PartialPasteMarker::AwaitingLineCount);
        }
        if LINE_SUFFIXES
            .into_iter()
            .any(|suffix| suffix.starts_with(tail))
        {
            return count.parse().ok().map(PartialPasteMarker::LineCount);
        }
        None
    }

    /// Recognize a background-agent panel with no evidence of a running main turn.
    /// The caller must still locate the composer and confirm that it holds no draft or dialog.
    pub fn has_background_wait(lines: &[&str]) -> bool {
        framed_footer(lines)
            .is_some_and(|footer| has_background_panel(footer) && !main_turn_busy(footer))
    }

    /// Return the status rows below a known composer rule, excluding a verified panel.
    /// Unrecognized agent rows make the footer ambiguous.
    pub fn composer_footer_rows<'a>(footer: &'a [&'a str]) -> Option<&'a [&'a str]> {
        let status_rows = if has_background_panel(footer) {
            &footer[..1]
        } else {
            footer
        };
        let ambiguous = status_rows
            .iter()
            .any(|line| line.trim_start().starts_with(['●', '◯']));
        (!ambiguous).then_some(status_rows)
    }
}

fn compact_paste_marker_fields(compact: &str) -> Option<(&str, &str, &str)> {
    let after_open = compact.strip_prefix(COMPACT_PASTE_MARKER)?;
    let (id, after_id) = after_open.split_at(ascii_digit_run_len(after_open));
    if id.is_empty() {
        return None;
    }
    let after_plus = after_id.strip_prefix('+')?;
    let (count, tail) = after_plus.split_at(ascii_digit_run_len(after_plus));
    Some((id, count, tail))
}

fn ascii_digit_run_len(text: &str) -> usize {
    text.bytes().take_while(u8::is_ascii_digit).count()
}

fn framed_footer<'a>(lines: &'a [&'a str]) -> Option<&'a [&'a str]> {
    let bottom = lines
        .iter()
        .rposition(|line| is_horizontal_rule_line(line))?;
    Some(&lines[bottom + 1..])
}

fn main_turn_busy(footer: &[&str]) -> bool {
    footer.iter().any(|line| line.contains("esc to interrupt"))
}

// Match the captured panel shape from #545: a nonempty status row, blank, exact main row,
// and then only agent or blank rows.
fn has_background_panel(footer: &[&str]) -> bool {
    let [status, blank, main, agents @ ..] = footer else {
        return false;
    };
    !status.trim().is_empty()
        && blank.trim().is_empty()
        && main.trim() == "● main"
        && agents
            .iter()
            .all(|line| line.trim().is_empty() || line.trim_start().starts_with("◯ "))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workspace_trust_dialog_requires_the_native_heading_choices_and_footer() {
        let rows = [
            "Quick safety check: example workspace",
            "❯❯\u{a0}No, exit ┃│\t",
            "Yes, I trust this folder │",
            "Enter to confirm · Esc to cancel\u{2003}┃",
        ];
        let recognizes =
            |rows: &[&str]| ClaudeTerminalAdapter::is_workspace_trust_dialog(rows.iter().copied());
        assert!(recognizes(&rows));
        assert!(!recognizes(&rows[1..]));
        for (index, replacement) in [
            (0, "quick safety check: example workspace"),
            (1, "❯ ❯ No, exit"),
            (1, "› No, exit"),
            (2, "yes, I trust this folder"),
            (3, "Enter to confirm · Esc to cancel ┃ │"),
        ] {
            let mut changed = rows;
            changed[index] = replacement;
            assert!(!recognizes(&changed), "{changed:?}");
        }
        assert!(!recognizes(&[rows[0], rows[2], rows[1], rows[3]]));
        assert!(!recognizes(&[rows[0], rows[1], rows[2], rows[3], "Status"]));
    }

    #[test]
    fn workspace_trust_dialog_checks_the_bottom_twelve_nonempty_rows() {
        let heading = "Quick safety check:";
        let details = ["Details", "\u{2003}", "│┃", ""].repeat(8);
        let tail = [
            "No, exit",
            "❯ Yes, I trust this folder",
            "Enter to confirm · Esc to cancel",
            "│",
        ];
        let at_limit = [heading].into_iter().chain(details.iter().copied());
        assert!(ClaudeTerminalAdapter::is_workspace_trust_dialog(
            at_limit.clone().chain(tail)
        ));
        assert!(!ClaudeTerminalAdapter::is_workspace_trust_dialog(
            at_limit.chain(["Details"]).chain(tail)
        ));
    }

    #[test]
    fn paste_marker_opener_is_literal_and_has_distinct_prefix_and_contains_checks() {
        for (text, prefix, contains) in [
            ("[Pasted text", true, true),
            (" [Pasted text", false, true),
            ("x[Pasted text", false, true),
            ("[Pasted te\x1b[0mxt", false, false),
            ("[Pasted Text", false, false),
            ("[Pastedtext", false, false),
            ("[Pasted Content", false, false),
        ] {
            assert_eq!(
                ClaudeTerminalAdapter::starts_with_paste_marker(text),
                prefix
            );
            assert_eq!(ClaudeTerminalAdapter::contains_paste_marker(text), contains);
        }
    }

    #[test]
    fn main_turn_busy_uses_the_entire_footer_and_ignores_scrollback() {
        let rule = "────────────────────";
        let mut rows = [
            "Working · esc to interrupt",
            rule,
            "❯ ",
            rule,
            "  ← 1 agent · ↓ to manage",
            "",
            "  ● main",
            "  ◯ background agent",
        ];
        assert!(!ClaudeTerminalAdapter::is_main_turn_busy(&rows));
        assert!(ClaudeTerminalAdapter::has_background_wait(&rows));

        rows[7] = "  ◯ background agent · esc to interrupt";
        assert!(ClaudeTerminalAdapter::is_main_turn_busy(&rows));
        assert!(!ClaudeTerminalAdapter::has_background_wait(&rows));
        assert_eq!(
            ClaudeTerminalAdapter::composer_footer_rows(&rows[4..]),
            Some(&rows[4..5])
        );
    }
}
