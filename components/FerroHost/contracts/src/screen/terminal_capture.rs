//! Text and style observations from raw terminal captures.

/// `true` when `raw_ansi` applies ANSI dim/faint/gray SGR styling (`\x1b[2m`, `\x1b[90m`,
/// `\x1b[38;5;240..255m`, or muted `\x1b[38;2;...m`) to `ghost_text` at its last occurrence.
pub fn ansi_stream_styles_ghost_text(raw_ansi: &str, ghost_text: &str) -> bool {
    let prefix: Vec<char> = ghost_text.trim().chars().take(24).collect();
    if prefix.is_empty() || !raw_ansi.contains('\x1b') {
        return false;
    }
    let mut plain: Vec<char> = Vec::with_capacity(raw_ansi.len());
    let mut styled: Vec<bool> = Vec::with_capacity(raw_ansi.len());
    let mut dim = false;
    let mut gray_fg = false;
    let mut chars = raw_ansi.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch != '\x1b' {
            if ch == '\r' {
                if chars.peek() != Some(&'\n') {
                    plain.push('\n');
                    styled.push(false);
                }
            } else {
                plain.push(ch);
                styled.push(dim || gray_fg);
            }
            continue;
        }
        match chars.peek().copied() {
            Some('[') => {
                chars.next();
                let mut params = String::new();
                while let Some(&c) = chars.peek() {
                    if ('\x30'..='\x3f').contains(&c) {
                        params.push(c);
                        chars.next();
                    } else {
                        break;
                    }
                }
                let mut inter = String::new();
                while let Some(&c) = chars.peek() {
                    if ('\x20'..='\x2f').contains(&c) {
                        inter.push(c);
                        chars.next();
                    } else {
                        break;
                    }
                }
                let final_ch = chars.next();
                if inter.is_empty() {
                    match final_ch {
                        Some('m') => {
                            if params.is_empty() {
                                dim = false;
                                gray_fg = false;
                            } else {
                                let nums: Vec<u16> = params
                                    .split(';')
                                    .map(|p| p.parse::<u16>().unwrap_or(0))
                                    .collect();
                                let mut i = 0;
                                while i < nums.len() {
                                    match nums[i] {
                                        0 => {
                                            dim = false;
                                            gray_fg = false;
                                        }
                                        1 | 22 => dim = false,
                                        2 => dim = true,
                                        39 => gray_fg = false,
                                        90 => gray_fg = true,
                                        30..=37 | 91..=97 => gray_fg = false,
                                        38 => match nums.get(i + 1).copied() {
                                            Some(5) => {
                                                if let Some(&idx) = nums.get(i + 2) {
                                                    gray_fg = (240..=255).contains(&idx)
                                                        || (24..=25).contains(&idx);
                                                    i += 2;
                                                } else {
                                                    gray_fg = true;
                                                    i += 1;
                                                }
                                            }
                                            Some(2) => {
                                                if let (Some(&r), Some(&g), Some(&b)) = (
                                                    nums.get(i + 2),
                                                    nums.get(i + 3),
                                                    nums.get(i + 4),
                                                ) {
                                                    gray_fg = r <= 200 && g <= 200 && b <= 200;
                                                    i += 4;
                                                } else {
                                                    gray_fg = true;
                                                    i = nums.len();
                                                }
                                            }
                                            _ => {}
                                        },
                                        _ => {}
                                    }
                                    i += 1;
                                }
                            }
                        }
                        Some('C') => {
                            let n = params.parse::<usize>().unwrap_or(1).clamp(1, 16);
                            for _ in 0..n {
                                plain.push(' ');
                                styled.push(false);
                            }
                        }
                        Some('E') => {
                            plain.push('\n');
                            styled.push(false);
                        }
                        Some('H' | 'f') => {
                            plain.push('\n');
                            styled.push(false);
                        }
                        _ => {}
                    }
                }
            }
            Some(']') => {
                chars.next();
                while let Some(c) = chars.next() {
                    if c == '\x07' {
                        break;
                    }
                    if c == '\x1b' && chars.peek() == Some(&'\\') {
                        chars.next();
                        break;
                    }
                }
            }
            Some(c) if ('@'..='_').contains(&c) => {
                chars.next();
            }
            _ => {}
        }
    }
    plain
        .windows(prefix.len())
        .rposition(|win| win == prefix.as_slice())
        .is_some_and(|idx| styled[idx])
}

/// Normalize ANSI escape sequences in `screen` so both `CaptureRendered` and raw `CaptureOutput`
/// streams produce comparable line structure.
pub fn normalize_terminal_screen(screen: &str) -> String {
    let mut out = String::with_capacity(screen.len());
    let mut chars = screen.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch != '\x1b' {
            if ch == '\r' {
                if chars.peek() != Some(&'\n') {
                    out.push('\n');
                }
            } else {
                out.push(ch);
            }
            continue;
        }
        match chars.peek().copied() {
            Some('[') => {
                chars.next();
                let mut params = String::new();
                while let Some(&c) = chars.peek() {
                    if ('\x30'..='\x3f').contains(&c) {
                        params.push(c);
                        chars.next();
                    } else {
                        break;
                    }
                }
                let mut inter = String::new();
                while let Some(&c) = chars.peek() {
                    if ('\x20'..='\x2f').contains(&c) {
                        inter.push(c);
                        chars.next();
                    } else {
                        break;
                    }
                }
                let final_ch = chars.next();
                if inter.is_empty() {
                    match final_ch {
                        Some('E') => out.push('\n'),
                        Some('H' | 'f') => {
                            let moves_to_col_one = match params.split_once(';') {
                                Some((row, "" | "1")) => {
                                    !row.is_empty() && row.bytes().all(|b| b.is_ascii_digit())
                                }
                                None => {
                                    !params.is_empty() && params.bytes().all(|b| b.is_ascii_digit())
                                }
                                _ => false,
                            };
                            if moves_to_col_one {
                                out.push('\n');
                            }
                        }
                        _ => {}
                    }
                }
            }
            Some(']') => {
                chars.next();
                while let Some(c) = chars.next() {
                    if c == '\x07' {
                        break;
                    }
                    if c == '\x1b' && chars.peek() == Some(&'\\') {
                        chars.next();
                        break;
                    }
                }
            }
            Some(c) if ('@'..='_').contains(&c) => {
                chars.next();
            }
            _ => {}
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::{ansi_stream_styles_ghost_text, normalize_terminal_screen};

    #[test]
    fn normalization_preserves_unicode_and_capture_line_structure() {
        for (raw, expected) in [
            ("α\r\nβ\r界\nω", "α\nβ\n界\nω"),
            ("a\x1b[3Cb\x1b[2Ec\x1b[4;1Hd", "ab\nc\nd"),
            ("a\x1b[2;7Hb\x1b[Hc\x1b[4fd\x1b[5;fe", "abc\nd\ne"),
            ("a\x1b[;1Hb\x1b[3;01Hc\x1b[3 E界", "abc界"),
            ("a\x1b]title with 界\x07β\x1b]hyperlink\x1b\\γ", "aβγ"),
            ("a\x1b]hidden\x1b?still hidden", "a"),
            ("a\x1b[?12界β\x1b[4; \x1b[", "aβ["),
            ("a\x1bNβ\x1bpγ\x1b☔\x1b", "aβpγ☔"),
            ("a\x1b[38;5;244m書\x1b[mb", "a書b"),
        ] {
            assert_eq!(normalize_terminal_screen(raw), expected, "{raw:?}");
        }
    }

    #[test]
    fn ghost_style_uses_the_first_glyph_of_the_latest_trimmed_prefix() {
        for (raw, ghost, expected) in [
            ("suggestion", "suggestion", false),
            ("\x1b[2msuggestion", " \u{2003} ", false),
            (
                "\x1b[2msuggestion\x1b[0m\r\nsuggestion",
                "suggestion",
                false,
            ),
            ("suggestion\r\x1b[90msuggestion", " suggestion ", true),
            ("\x1b[2m予\x1b[0m測", "予測", true),
            ("予\x1b[2m測", "予測", false),
            (
                "\x1b[2mabcdefghijklmnopqrstuvwx",
                "abcdefghijklmnopqrstuvwx追記",
                true,
            ),
            ("\x1b[2m界\x1b[3C語", "界   語", true),
            ("\x1b[2ma\x1b[0m\x1b[3;9Hb", "a\nb", true),
            ("\x1b[2ma\x1b[0m\x1b[3fb", "a\nb", true),
            ("\x1b[2ma\x1b[0m\x1b[4Eb", "a\nb", true),
            ("\x1b[2ma\x1b[0m\r\nb", "a\nb", true),
            ("\x1b[2ma\x1b[3 Cb", "ab", true),
            ("\x1b[2ma\x1b[99Cb", "a                b", true),
            ("\x1b[2ma\x1b[0Cb", "a b", true),
            ("\x1b[2ma\x1b[?Cb", "a b", true),
            ("\x1b[2ma\x1b]x\x07b\x1b]x\x1b\\c", "abc", true),
            ("\x1b[2ma\x1b]hide b", "ab", false),
            ("\x1b[2ma\x1b?b", "a?b", true),
            ("\x1b[2ma\x1b[?12界b\x1b[", "ab", true),
        ] {
            assert_eq!(
                ansi_stream_styles_ghost_text(raw, ghost),
                expected,
                "{raw:?}, {ghost:?}"
            );
        }
    }

    #[test]
    fn ghost_style_keeps_the_current_sgr_reset_and_muted_color_rules() {
        for (params, expected) in [
            ("2", true),
            ("2;1", false),
            ("2;22", false),
            ("90;22", true),
            ("90;39", false),
            ("90;37", false),
            ("90;91", false),
            ("90;999", true),
            ("90;", false),
            ("90;?;2", true),
            ("38;5;23", false),
            ("38;5;24", true),
            ("38;5;25", true),
            ("38;5;26", false),
            ("38;5;239", false),
            ("38;5;240", true),
            ("38;5;255", true),
            ("38;5;256", false),
            ("38;5", true),
            ("38;2;200;199;200", true),
            ("38;2;201;199;200", false),
            ("38;2;20;201;20", false),
            ("38;2;20;20;201", false),
            ("38;2;200;200", true),
        ] {
            let raw = format!("\x1b[{params}m書");
            assert_eq!(
                ansi_stream_styles_ghost_text(&raw, "書"),
                expected,
                "{raw:?}"
            );
        }
    }
}
