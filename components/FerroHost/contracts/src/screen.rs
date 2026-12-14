//! The `Screen` contract for startup prompts and native terminal observations.
//!
//! `StartupPromptRule` moved from `fl_wire::vendor_adapter` (#635), which re-exports it.

use crate::adapter::Adapter;

mod terminal_capture;

pub use terminal_capture::{ansi_stream_styles_ghost_text, normalize_terminal_screen};

/// Interactive startup modal or trust prompt that the host supervisor dismisses or accepts on
/// first launch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StartupPromptRule {
    pub match_text: &'static str,
    pub response_keys: &'static str,
    pub warn_on_miss: bool,
}

/// Native observations about a normalized terminal capture. A caller can evaluate the
/// blocker and activity separately and apply its own delivery policy.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ReadinessEvidence {
    pub blocker: Option<ScreenBlockerEvidence>,
    pub activity: Option<ScreenActivityEvidence>,
}

/// Native blocker observed on a terminal capture.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScreenBlockerEvidence {
    SignIn,
    Dialog,
    /// Native dialog rows are present. The caller must corroborate the active dialog.
    DialogCandidate,
}

/// Native activity or composer observation relevant before sending input.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScreenActivityEvidence {
    Busy,
    ComposerUnlocated,
}

/// Native layout of the terminal's input area.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ComposerGeometry {
    /// Horizontal rules frame the input area.
    RuleDelimited,
    /// A prompt marker starts the input area above the footer.
    PromptBeforeFooter,
}

/// Vendor interpretation of terminal screen text.
pub trait Screen: Adapter {
    /// Interactive startup prompts to poll and answer right after spawning.
    fn startup_prompt_rules(&self) -> &[StartupPromptRule] {
        &[]
    }

    /// Read vendor-specific facts from a capture whose terminal escapes and line endings the
    /// caller has normalized. `None` indicates unsupported observation. An empty
    /// `ReadinessEvidence` indicates that the adapter observed no relevant cues.
    fn readiness_evidence(&self, _normalized_screen: &str) -> Option<ReadinessEvidence> {
        None
    }
}

/// Observe whether the cursor is at the start of a caller-selected ruled prompt row.
///
/// A rendered capture can omit newlines for wrapped scrollback. Accept a later physical
/// cursor row only for the last composer row, with enough viewport space for every row below.
/// Prompt indentation and width use character counts as in the rendered text.
pub fn cursor_at_ruled_prompt_start(
    lines: &[&str],
    prompt_row: usize,
    last_composer_row: bool,
    (cursor_row, cursor_col): (u16, u16),
    dimensions: Option<(u16, u16)>,
) -> bool {
    let Some(line) = lines.get(prompt_row) else {
        return false;
    };
    let indentation = line.chars().take_while(|c| c.is_whitespace()).count();
    if usize::from(cursor_col) > indentation + 2
        || dimensions.is_some_and(|(_, cols)| cols > 0 && line.chars().count() >= usize::from(cols))
    {
        return false;
    }
    let cursor_row = usize::from(cursor_row);
    let lines_below = lines.len() - (prompt_row + 1);
    cursor_row == prompt_row
        || (last_composer_row
            && cursor_row > prompt_row
            && dimensions.is_some_and(|(rows, _)| {
                cursor_row.saturating_add(lines_below) < usize::from(rows)
            }))
}

/// Strip indentation and the optional light then heavy left dialog border from a row.
pub fn strip_dialog_box_prefix(line: &str) -> &str {
    let text = line.trim_start();
    let text = text.strip_prefix('│').map_or(text, str::trim_start);
    text.strip_prefix('┃').map_or(text, str::trim_start)
}

fn is_box_drawing_rule_char(ch: char) -> bool {
    matches!(ch, '─' | '━' | '═')
}

/// Recognize a full-width or titled box-drawing divider in a normalized terminal row.
pub fn is_horizontal_rule_line(line: &str) -> bool {
    let trimmed = line.trim();
    if trimmed.chars().any(char::is_control) {
        return false;
    }
    let total_chars = trimmed.chars().count();
    if total_chars < 8 {
        return false;
    }
    if trimmed.chars().all(is_box_drawing_rule_char) {
        return true;
    }
    let leading_box = trimmed
        .chars()
        .take_while(|&ch| is_box_drawing_rule_char(ch))
        .count();
    let ends_with_box = trimmed.chars().last().is_some_and(is_box_drawing_rule_char);
    let box_chars = trimmed
        .chars()
        .filter(|&ch| is_box_drawing_rule_char(ch))
        .count();
    leading_box >= 8 && ends_with_box && box_chars * 5 >= total_chars * 4
}

#[cfg(test)]
mod tests {
    use super::cursor_at_ruled_prompt_start;

    #[test]
    fn ruled_prompt_start_uses_the_selected_logical_row() {
        let lines = ["output", " ❯ draft", "footer"];
        assert!(cursor_at_ruled_prompt_start(&lines, 1, false, (1, 3), None));
        assert!(cursor_at_ruled_prompt_start(
            &lines,
            1,
            true,
            (2, 3),
            Some((4, 9))
        ));
        assert!(!cursor_at_ruled_prompt_start(
            &lines,
            usize::MAX,
            true,
            (0, 0),
            None
        ));
    }
}
