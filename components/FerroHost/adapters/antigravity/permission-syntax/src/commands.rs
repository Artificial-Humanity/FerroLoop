//! Project caller-selected shell rules onto Antigravity's exact-command syntax.

/// The part of a caller's rule that can match a supplied command.
#[derive(Clone, Copy)]
pub enum CommandSelector<'a> {
    Any,
    ArgvPrefix(&'a [String]),
    ShellGlob(&'a str),
    Unsupported,
}

impl CommandSelector<'_> {
    fn work_width(self) -> usize {
        let width = match self {
            Self::ArgvPrefix(argv) => argv.len(),
            Self::ShellGlob(glob) => glob.len(),
            _ => 0,
        };
        width.saturating_add(1)
    }

    fn covers(self, command: &str) -> bool {
        match self {
            Self::Any => true,
            Self::ArgvPrefix(argv) => {
                let mut words = command.split(' ');
                argv.iter().all(|word| words.next() == Some(word.as_str()))
            }
            Self::ShellGlob(glob) => glob_could_match(glob, command) && wild_match(glob, command),
            Self::Unsupported => false,
        }
    }
}

/// A shell rule as seen by the native enumeration. The caller decides which rules
/// prevent a candidate from being included in the native allow list.
pub struct CommandRule<'a> {
    pub selector: CommandSelector<'a>,
    pub blocks: bool,
}

/// The native commands and counts for one caller-approved allow rule.
#[derive(Default)]
pub struct CommandMatches {
    pub commands: Vec<String>,
    pub matching: usize,
    pub skipped_not_plain: usize,
}

/// Enumerating the supplied commands exceeded the work budget for this compilation.
#[derive(Debug, PartialEq, Eq)]
pub struct MatchBudgetExceeded;

/// Accumulates matching work and native allow entries across one compilation.
#[derive(Default)]
pub struct ExactCommandEnumeration {
    work: usize,
    commands: Vec<String>,
}

/// Upper bound on matcher work one compilation may spend.
const MATCH_BUDGET: usize = 100_000_000;

impl ExactCommandEnumeration {
    /// Enumerate candidates for one allow rule. Call this only when caller policy
    /// reaches that allow; no commands are preselected for later rules.
    pub fn add(
        &mut self,
        allow: CommandSelector<'_>,
        rules: &[CommandRule<'_>],
        candidates: &[String],
        safe_token: impl Fn(&str) -> bool,
    ) -> Result<CommandMatches, MatchBudgetExceeded> {
        let mut matches = CommandMatches::default();
        // Charge the selected allow and every shell rule for every candidate,
        // even when a candidate can be rejected without matching those rules.
        let work_width = rules.iter().fold(allow.work_width(), |total, rule| {
            total.saturating_add(rule.selector.work_width())
        });
        for command in candidates {
            let work = work_width.saturating_mul(command.len().saturating_add(1));
            self.work = self.work.saturating_add(work);
            if self.work > MATCH_BUDGET {
                return Err(MatchBudgetExceeded);
            }
            if !allow.covers(command) {
                continue;
            }
            matches.matching += 1;
            if !plain_command(command, &safe_token) {
                matches.skipped_not_plain += 1;
                continue;
            }
            if !rules
                .iter()
                .any(|rule| rule.blocks && rule.selector.covers(command))
            {
                matches.commands.push(command.clone());
            }
        }
        matches.commands.sort();
        matches.commands.dedup();
        self.commands.extend(matches.commands.iter().cloned());
        Ok(matches)
    }

    /// Return the combined allow entries in native settings order.
    pub fn into_commands(mut self) -> Vec<String> {
        self.commands.sort();
        self.commands.dedup();
        self.commands
    }
}

fn plain_command(command: &str, safe_token: impl Fn(&str) -> bool) -> bool {
    !command.is_empty()
        && command.len() <= 512
        && !command.starts_with(' ')
        && !command.ends_with(' ')
        && !command.contains("  ")
        && command.split(' ').all(safe_token)
}

/// Cheap rejections before the matcher: the required literal bytes must fit, and
/// the literal head must be a prefix.
fn glob_could_match(glob: &str, command: &str) -> bool {
    let needed = glob.bytes().filter(|b| *b != b'*').count();
    let head = glob.split('*').next().unwrap_or("");
    needed <= command.len() && command.starts_with(head)
}

/// `*` is the only wildcard. Iterative byte matching is bounded by the product
/// of pattern and command lengths.
fn wild_match(pattern: &str, command: &str) -> bool {
    let (pattern, command) = (pattern.as_bytes(), command.as_bytes());
    let (mut pattern_pos, mut command_pos) = (0, 0);
    let mut star = None;
    let mut mark = 0;
    while command_pos < command.len() {
        if pattern.get(pattern_pos) == Some(&b'*') {
            star = Some(pattern_pos);
            mark = command_pos;
            pattern_pos += 1;
        } else if pattern.get(pattern_pos) == command.get(command_pos) {
            pattern_pos += 1;
            command_pos += 1;
        } else if let Some(star) = star {
            pattern_pos = star + 1;
            mark += 1;
            command_pos = mark;
        } else {
            return false;
        }
    }
    while pattern.get(pattern_pos) == Some(&b'*') {
        pattern_pos += 1;
    }
    pattern_pos == pattern.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enumeration_counts_before_filtering_duplicates_and_blocked_commands() {
        let prefix = ["git".to_owned()];
        let prefix = CommandSelector::ArgvPrefix(&prefix);
        let glob = CommandSelector::ShellGlob("git *");
        let rules = [
            CommandRule {
                selector: prefix,
                blocks: false,
            },
            CommandRule {
                selector: glob,
                blocks: false,
            },
            CommandRule {
                selector: CommandSelector::ShellGlob("git push*"),
                blocks: true,
            },
        ];
        let candidates = [
            "git status",
            "git push",
            "git status",
            "git branch",
            "git status;",
            "gitx status",
        ]
        .map(str::to_owned);
        let safe_token = |word: &str| word.bytes().all(|byte| byte.is_ascii_alphanumeric());
        let mut enumeration = ExactCommandEnumeration::default();
        for allow in [prefix, glob] {
            let matches = enumeration
                .add(allow, &rules, &candidates, safe_token)
                .unwrap();
            assert_eq!(matches.matching, 5);
            assert_eq!(matches.skipped_not_plain, 1);
            assert_eq!(matches.commands, ["git branch", "git status"]);
        }
        assert_eq!(enumeration.into_commands(), ["git branch", "git status"]);
    }

    #[test]
    fn enumeration_budget_is_shared_and_charges_nonmatching_commands() {
        let globs = ['a', 'b', 'c', 'd'].map(|ch| ch.to_string().repeat(399));
        let rules = globs.each_ref().map(|glob| CommandRule {
            selector: CommandSelector::ShellGlob(glob),
            blocks: false,
        });
        let candidates = vec!["x".repeat(499); 100];
        let mut enumeration = ExactCommandEnumeration::default();
        // 100 candidates × 500 command steps × 400 pattern steps × 5 selectors.
        let matches = enumeration
            .add(rules[0].selector, &rules, &candidates, |_| true)
            .unwrap();
        assert_eq!(matches.matching, 0);
        assert!(matches!(
            enumeration.add(rules[1].selector, &rules, &candidates, |_| true),
            Err(MatchBudgetExceeded)
        ));
    }
}
