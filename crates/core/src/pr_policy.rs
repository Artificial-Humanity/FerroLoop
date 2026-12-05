//! Pure pull-request governance policy engine (spec §1).
//!
//! Deterministic evaluation of commit `Co-authored-by:` trailers, changed file
//! paths, `AgentRegistry` records, and `<!-- fl-review: ... -->` structured
//! review markers to enforce the tiered agent rights hierarchy:
//! `assistant` / other non-lead roles / `custom:<slug>` -> `lead(<project>)` -> `lab_manager` -> `owner`.
//!
//! Once the Owner turns the Director model on ([`DirectorTree::in_use`]), the chain comes from
//! the area tree instead: the Directors of the levels common to the project and to every
//! co-authoring Director, up to the Workspace, then `owner` (see [`evaluate_pr_policy_in_tree`]).

use crate::agent::{AgentRecord, AgentRole, AgentStatus};
use crate::at::At;
use crate::authority::{AreaTreeError, DirectorTree, Directs};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt;

/// Default GitHub login of the repository Owner (`lmcfarlin`).
pub const DEFAULT_OWNER_LOGIN: &str = "lmcfarlin";

/// Default GitHub user ids whose reviews may carry an `fl-review` marker: the Reviewer App's
/// bot user (`ferroloop[bot]`). A user id is stable identity; a login is not, because GitHub
/// frees an App's old slug when the App is renamed. `[github] reviewer_ids` in the fl config
/// replaces it.
pub const DEFAULT_REVIEWER_APP_IDS: &[u64] = &[341_521_384];

/// Default GitHub logins whose reviews may carry an `fl-review` marker: none. Login matching
/// is opt-in through `[github] reviewer_logins` in the fl config; prefer
/// [`DEFAULT_REVIEWER_APP_IDS`] and `reviewer_ids`.
pub const DEFAULT_REVIEWER_APP_LOGINS: &[&str] = &[];

/// The GitHub accounts that may speak for an agent in a review marker: the Reviewer App.
///
/// A review is from the Reviewer App when its `author_id` is in `ids`, or when its login
/// (trimmed, compared without case) is in `logins`. [`ReviewerApps::default`] is
/// [`DEFAULT_REVIEWER_APP_IDS`] and [`DEFAULT_REVIEWER_APP_LOGINS`]; [`ReviewerApps::none`]
/// lets no agent review count.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewerApps {
    pub ids: Vec<u64>,
    pub logins: Vec<String>,
}

impl Default for ReviewerApps {
    fn default() -> Self {
        Self {
            ids: DEFAULT_REVIEWER_APP_IDS.to_vec(),
            logins: DEFAULT_REVIEWER_APP_LOGINS
                .iter()
                .map(|l| (*l).to_string())
                .collect(),
        }
    }
}

impl ReviewerApps {
    /// The empty set: no review speaks for an agent.
    pub fn none() -> Self {
        Self {
            ids: Vec::new(),
            logins: Vec::new(),
        }
    }

    /// Whether `review` is from the Reviewer App: its `author_id` is in `ids`, or its login is
    /// in `logins`. An empty login (a deleted account) never matches.
    pub fn wrote(&self, review: &PrReviewSummary) -> bool {
        if review.author_id.is_some_and(|id| self.ids.contains(&id)) {
            return true;
        }
        let login = review.author_login.trim();
        !login.is_empty()
            && self
                .logins
                .iter()
                .any(|l| l.trim().eq_ignore_ascii_case(login))
    }
}

/// Default protected path patterns that always require `Owner` review and merge.
pub const DEFAULT_PROTECTED_PATTERNS: &[&str] = &[".github/**", ".fl/manifest.json", ".agents/**"];

const REVIEW_MARKER_PREFIX: &str = "<!-- fl-review:";
const REVIEW_MARKER_SUFFIX: &str = "-->";

/// Required authority tier for reviewing and merging a pull request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "tier", rename_all = "snake_case")]
pub enum RequiredTier {
    /// Project Lead for `project` (or `LabManager` / `Owner`).
    Lead { project: String },
    /// Workspace Lab Manager (or `Owner`).
    LabManager,
    /// Repository Owner (`lmcfarlin`).
    Owner,
    /// Any Director in `eligible` (Director model): the Directors of `area` and of every level
    /// above it, co-authors excluded. `area` is the nearest level with an eligible Director.
    Director { area: String, eligible: Vec<String> },
}

impl fmt::Display for RequiredTier {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Lead { project } => write!(f, "lead({project})"),
            Self::LabManager => f.write_str("lab_manager"),
            Self::Owner => f.write_str("owner"),
            Self::Director { area, .. } => write!(f, "director({area})"),
        }
    }
}

/// Parsed `Co-authored-by: <Name> <<email>>` trailer from a commit message.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommitTrailerAuthor {
    pub display_name: String,
    pub name_key: String,
    pub email: String,
}

/// Minimal commit metadata extracted from a pull request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrCommitSummary {
    pub sha: String,
    pub author_login: Option<String>,
    pub message: String,
    /// How many parents the commit has. A GitHub merge commit has two. A source that does not
    /// report it reads as `1`, so such a commit is still checked for attribution.
    #[serde(default = "default_parent_count")]
    pub parent_count: usize,
}

fn default_parent_count() -> usize {
    1
}

impl PrCommitSummary {
    /// A merge commit has more than one parent.
    pub fn is_merge(&self) -> bool {
        self.parent_count > 1
    }
}

/// Minimal review metadata extracted from a pull request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrReviewSummary {
    pub id: u64,
    pub author_login: String,
    /// The author's numeric GitHub user id; `None` for a deleted account or a source that
    /// does not report it.
    #[serde(default)]
    pub author_id: Option<u64>,
    pub state: String,
    pub body: String,
    pub commit_id: Option<String>,
}

/// Complete deterministic policy evaluation for a pull request.
///
/// The wire representation is informational. Enforcement requires the evaluator's local result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrPolicyEvaluation {
    pub project: String,
    pub co_authors: Vec<String>,
    pub unattributed_commits: Vec<String>,
    pub unknown_co_authors: Vec<String>,
    pub protected_files: Vec<String>,
    pub required_tier: RequiredTier,
    pub target_reviewer: String,
    pub escalation_reasons: Vec<String>,
    #[serde(skip)]
    source: PolicySource,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum PolicySource {
    #[default]
    Unverified,
    Legacy,
    Director,
}

/// Verdict recorded inside a structured `FlReviewMarker`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewVerdict {
    Approved,
    ChangesRequested,
    Commented,
}

crate::wire::wire_names!(ReviewVerdict as review_verdict_wire {
    Approved => "approved",
    ChangesRequested => "changes_requested",
    Commented => "commented",
});
crate::wire::wire_parse!(ReviewVerdict as review_verdict_parse);

impl fmt::Display for ReviewVerdict {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_wire())
    }
}

/// Structured machine-verifiable review marker embedded in a GitHub PR review body.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FlReviewMarker {
    pub reviewer: String,
    pub role: AgentRole,
    pub project: String,
    pub head_sha: String,
    pub verdict: ReviewVerdict,
    pub at: At,
}

/// Structured refusal reasons when an agent review, merge, or CI check violates policy.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "code", rename_all = "snake_case")]
pub enum PolicyRefusal {
    UnknownOrInactiveAgent {
        agent: String,
    },
    SelfReviewForbidden {
        agent: String,
    },
    ProtectedPathRequiresOwner {
        agent: String,
        files: Vec<String>,
    },
    UnattributedCommitsRequireOwner {
        commits: Vec<String>,
    },
    UnknownCoAuthorsRequireOwner {
        co_authors: Vec<String>,
    },
    InsufficientRole {
        agent: String,
        role: AgentRole,
        required: RequiredTier,
    },
    AuthenticatedDirectorCallerRequired,
    PrPolicyEvaluationRequired,
    MissingValidApproval {
        head_sha: String,
    },
}

impl fmt::Display for PolicyRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownOrInactiveAgent { agent } => {
                write!(
                    f,
                    "agent `{agent}` is not registered as an active agent in the workspace registry"
                )
            }
            Self::SelfReviewForbidden { agent } => {
                write!(
                    f,
                    "self-review forbidden: agent `{agent}` is a co-author on this pull request"
                )
            }
            Self::ProtectedPathRequiresOwner { agent, files } => {
                write!(
                    f,
                    "agent `{agent}` cannot approve or merge protected paths ({}); Owner review required",
                    files.join(", ")
                )
            }
            Self::UnattributedCommitsRequireOwner { commits } => {
                write!(
                    f,
                    "commits lacking `Co-authored-by:` trailers ({}) require Owner review",
                    commits.join(", ")
                )
            }
            Self::UnknownCoAuthorsRequireOwner { co_authors } => {
                write!(
                    f,
                    "unregistered or inactive co-authors ({}) require Owner review",
                    co_authors.join(", ")
                )
            }
            Self::InsufficientRole {
                agent,
                role,
                required,
            } => {
                write!(
                    f,
                    "agent `{agent}` (role `{role}`) lacks authority for required tier `{required}`"
                )
            }
            Self::AuthenticatedDirectorCallerRequired => {
                f.write_str("this pull request requires an authenticated Director caller or Owner")
            }
            Self::PrPolicyEvaluationRequired => {
                f.write_str("a fresh server-side pull request policy evaluation is required")
            }
            Self::MissingValidApproval { head_sha } => {
                write!(
                    f,
                    "pull request head `{head_sha}` does not have a valid approval from the required reviewer tier"
                )
            }
        }
    }
}

impl std::error::Error for PolicyRefusal {}

/// Parse all `Co-authored-by: <Name> <<email>>` trailers from a commit message.
pub fn parse_co_authors(message: &str) -> Vec<CommitTrailerAuthor> {
    let mut out = Vec::new();
    for line in message.lines() {
        let trimmed = line.trim();
        let Some((prefix, rest)) = trimmed.split_once(':') else {
            continue;
        };
        if !prefix.trim().eq_ignore_ascii_case("co-authored-by") {
            continue;
        }
        let rest = rest.trim();
        let Some((raw_name, email_part)) = rest.rsplit_once('<') else {
            continue;
        };
        let Some(raw_email) = email_part.strip_suffix('>') else {
            continue;
        };
        let display_name = raw_name.trim().to_string();
        let email = raw_email.trim().to_ascii_lowercase();
        if display_name.is_empty() || email.is_empty() || !email.contains('@') {
            continue;
        }
        let name_key = if display_name.chars().any(char::is_whitespace) {
            email
                .split_once('@')
                .map(|(local, _)| local.to_ascii_lowercase())
                .unwrap_or_else(|| display_name.to_ascii_lowercase())
        } else {
            display_name.to_ascii_lowercase()
        };
        out.push(CommitTrailerAuthor {
            display_name,
            name_key,
            email,
        });
    }
    out
}

/// Normalise a repository path for matching: `\` is a separator, `.` and empty
/// segments vanish, `..` pops, and case is folded (a case-insensitive checkout
/// writes `.GitHub/workflows/ci.yml` to the protected directory).
fn normalize_policy_path(raw: &str) -> String {
    let mut parts: Vec<String> = Vec::new();
    for seg in raw.trim().replace('\\', "/").split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            other => parts.push(other.to_lowercase()),
        }
    }
    parts.join("/")
}

/// The three shapes `matches_pattern` always took literally: `dir/**`,
/// `**/name` and a bare name or full path, each compared as plain text. Both
/// arguments are normalised.
fn literal_match(path: &str, pattern: &str) -> bool {
    if let Some(dir) = pattern.strip_suffix("/**") {
        return path == dir || path.starts_with(&format!("{dir}/"));
    }
    if let Some(suffix) = pattern.strip_prefix("**/") {
        return path == suffix || path.ends_with(&format!("/{suffix}"));
    }
    if !pattern.contains('/') {
        return path == pattern || path.ends_with(&format!("/{pattern}"));
    }
    path == pattern
}

fn matches_pattern(normalized_path: &str, raw_pattern: &str) -> bool {
    let pattern = normalize_policy_path(raw_pattern);
    if pattern.is_empty() {
        return false;
    }
    let path = normalize_policy_path(normalized_path);
    if !pattern.contains(['*', '?', '[', '{']) {
        return literal_match(&path, &pattern);
    }
    // A `dir/**` with no glob character before the `/**` is the old
    // directory form.
    if let Some(dir) = pattern.strip_suffix("/**")
        && !dir.contains(['*', '?', '[', '{'])
    {
        return literal_match(&path, &pattern);
    }
    // Anything else is a real glob. It also protects the literal path or
    // directory it spells (`app/[id]/**` the directory named `[id]`): every
    // path the plain-text matcher protected stays protected. A pattern that
    // does not compile protects its literal text rather than nothing.
    literal_match(&path, &pattern)
        || match globset::GlobBuilder::new(&pattern)
            .literal_separator(true)
            .build()
        {
            Ok(g) => {
                g.compile_matcher().is_match(&path)
                    || (!pattern.contains('/')
                        && globset::Glob::new(&format!("**/{pattern}"))
                            .is_ok_and(|g| g.compile_matcher().is_match(&path)))
            }
            Err(_) => false,
        }
}

/// Check whether `path` matches any default protected pattern or `extra_patterns`.
pub fn is_protected_path(path: &str, extra_patterns: &[String]) -> bool {
    let normalized = normalize_policy_path(path);
    if normalized.is_empty() {
        return false;
    }
    DEFAULT_PROTECTED_PATTERNS
        .iter()
        .any(|pat| matches_pattern(&normalized, pat))
        || extra_patterns
            .iter()
            .any(|pat| matches_pattern(&normalized, pat))
}

fn find_active_agent<'a>(
    agents: &'a [AgentRecord],
    author: &CommitTrailerAuthor,
) -> Option<&'a AgentRecord> {
    agents.iter().find(|a| {
        a.status == AgentStatus::Active
            && (a.name_key.eq_ignore_ascii_case(&author.name_key)
                || a.email.eq_ignore_ascii_case(&author.email))
    })
}

fn push_unique(vec: &mut Vec<String>, item: String) {
    if !vec.contains(&item) {
        vec.push(item);
    }
}

/// Evaluate pull-request governance policy deterministically from commits, files, and registry
/// state, with the legacy Lead / Lab Manager chain (no area tree).
pub fn evaluate_pr_policy(
    project: &str,
    commits: &[PrCommitSummary],
    changed_files: &[String],
    extra_protected_patterns: &[String],
    agents: &[AgentRecord],
    owner_login: &str,
) -> PrPolicyEvaluation {
    evaluate_pr_policy_in_tree(
        project,
        commits,
        changed_files,
        extra_protected_patterns,
        agents,
        &DirectorTree::default(),
        owner_login,
    )
}

/// [`evaluate_pr_policy`] with an explicitly supplied area tree. The CLI and Hub use the
/// legacy evaluator in slice 1. If [`DirectorTree::in_use`] is false, this evaluator makes the
/// same legacy decision. Otherwise an attributed, unprotected pull request goes to
/// [`RequiredTier::Director`]: the eligible levels are the common ancestors (self included) of
/// the project and of every level a co-author directs, and every non-co-author Director from
/// the lowest of them up to the Workspace is eligible (peers and level skips allowed; Directors
/// of lower levels or of other branches never). No eligible Director, or a broken tree, means
/// Owner.
pub fn evaluate_pr_policy_in_tree(
    project: &str,
    commits: &[PrCommitSummary],
    changed_files: &[String],
    extra_protected_patterns: &[String],
    agents: &[AgentRecord],
    tree: &DirectorTree,
    owner_login: &str,
) -> PrPolicyEvaluation {
    let owner = if owner_login.trim().is_empty() {
        DEFAULT_OWNER_LOGIN
    } else {
        owner_login.trim()
    };
    let project_slug = project.trim().to_ascii_lowercase();

    let mut co_authors = Vec::new();
    let mut co_author_roles = Vec::new();
    let mut co_author_levels = Vec::new();
    let mut unattributed_commits = Vec::new();
    let mut unknown_co_authors = Vec::new();
    let mut owner_authored_commits = false;

    // A merge commit (for example the one GitHub makes when a pull request merges into `uat`)
    // carries no trailer of its own; the commits it merged are on the pull request too. Exempt it
    // from the trailer check only while a non-merge commit remains to carry the attribution. A
    // pull request of merge commits alone is checked in full, so it cannot pass with no attributed
    // commit. An exempt merge commit is still parsed: its trailers raise the reviewer tier
    // (`co_authors`, `co_author_roles`) and flag unregistered names (`unknown_co_authors`), but it
    // attributes nothing, so it never enters `unattributed_commits` and never sets
    // `owner_authored_commits`.
    let skip_merge_commits = commits.iter().any(|c| !c.is_merge());

    for commit in commits {
        let exempt = skip_merge_commits && commit.is_merge();
        let trailers = parse_co_authors(&commit.message);
        let is_owner_commit = commit
            .author_login
            .as_deref()
            .is_some_and(|login| login.eq_ignore_ascii_case(owner));

        if trailers.is_empty() {
            if exempt {
                // Nothing to attribute and nothing to flag.
            } else if is_owner_commit {
                owner_authored_commits = true;
            } else {
                push_unique(&mut unattributed_commits, commit.sha.clone());
            }
            continue;
        }

        let mut attributed = false;
        for trailer in trailers {
            if trailer.name_key.eq_ignore_ascii_case(owner) {
                // A trailer is text anyone can write: it names the Owner only on
                // a commit the Owner's login authored. Otherwise it attributes
                // nothing (so it cannot launder an unattributed commit).
                if is_owner_commit && !exempt {
                    owner_authored_commits = true;
                    attributed = true;
                }
                continue;
            }
            match find_active_agent(agents, &trailer) {
                Some(agent) => {
                    attributed = true;
                    push_unique(&mut co_authors, agent.name_key.clone());
                    if !co_author_roles.contains(&agent.role) {
                        co_author_roles.push(agent.role.clone());
                    }
                    if let Some(level) = tree.directs(agent) {
                        co_author_levels.push(level);
                    }
                }
                None => {
                    push_unique(&mut unknown_co_authors, trailer.name_key);
                }
            }
        }
        if !attributed && !is_owner_commit && !exempt {
            push_unique(&mut unattributed_commits, commit.sha.clone());
        }
    }

    let mut protected_files = Vec::new();
    for file in changed_files {
        if is_protected_path(file, extra_protected_patterns) {
            push_unique(&mut protected_files, file.clone());
        }
    }

    let mut escalation_reasons = Vec::new();
    if !protected_files.is_empty() {
        escalation_reasons.push(format!(
            "touches protected path(s): {}",
            protected_files.join(", ")
        ));
    }
    if commits.is_empty() {
        escalation_reasons.push("pull request has no commits".to_string());
    }
    if !unattributed_commits.is_empty() {
        escalation_reasons.push(format!(
            "contains unattributed commit(s) without Co-authored-by trailer: {}",
            unattributed_commits.join(", ")
        ));
    }
    if !unknown_co_authors.is_empty() {
        escalation_reasons.push(format!(
            "contains unregistered or inactive co-author(s): {}",
            unknown_co_authors.join(", ")
        ));
    }
    if owner_authored_commits && co_authors.is_empty() {
        escalation_reasons.push("authored directly by repository Owner".to_string());
    }

    let owner_required = !protected_files.is_empty()
        || commits.is_empty()
        || !unattributed_commits.is_empty()
        || !unknown_co_authors.is_empty()
        || co_authors.is_empty();
    if tree.in_use() {
        let (required_tier, target_reviewer) = if owner_required {
            (RequiredTier::Owner, owner.to_string())
        } else {
            director_review(
                tree,
                &project_slug,
                &co_authors,
                &co_author_levels,
                &mut escalation_reasons,
            )
            .unwrap_or_else(|| (RequiredTier::Owner, owner.to_string()))
        };
        return PrPolicyEvaluation {
            project: project_slug,
            co_authors,
            unattributed_commits,
            unknown_co_authors,
            protected_files,
            required_tier,
            target_reviewer,
            escalation_reasons,
            source: PolicySource::Director,
        };
    }

    let has_lab_manager_co_author = co_author_roles.contains(&AgentRole::LabManager);
    let has_lead_co_author = co_author_roles.contains(&AgentRole::Lead);

    if has_lab_manager_co_author {
        escalation_reasons.push("co-authored by lab_manager".to_string());
    } else if has_lead_co_author {
        escalation_reasons.push("co-authored by project lead".to_string());
    }

    let active_lab_manager = agents.iter().find(|a| {
        a.status == AgentStatus::Active
            && a.role == AgentRole::LabManager
            && !co_authors.contains(&a.name_key)
    });

    let active_project_lead = agents.iter().find(|a| {
        a.status == AgentStatus::Active
            && a.role == AgentRole::Lead
            && a.covers_area(&project_slug)
            && !co_authors.contains(&a.name_key)
    });

    let (required_tier, target_reviewer) = if owner_required || has_lab_manager_co_author {
        (RequiredTier::Owner, owner.to_string())
    } else if has_lead_co_author {
        if let Some(lm) = active_lab_manager {
            (RequiredTier::LabManager, lm.name_key.clone())
        } else {
            escalation_reasons.push(
                "no active non-co-author lab_manager available; escalating to owner".to_string(),
            );
            (RequiredTier::Owner, owner.to_string())
        }
    } else if let Some(lead) = active_project_lead {
        (
            RequiredTier::Lead {
                project: project_slug.clone(),
            },
            lead.name_key.clone(),
        )
    } else if let Some(lm) = active_lab_manager {
        escalation_reasons.push(format!(
            "no active non-co-author lead for `{project_slug}`; escalating to lab_manager"
        ));
        (RequiredTier::LabManager, lm.name_key.clone())
    } else {
        escalation_reasons.push(format!(
            "no active lead or lab_manager available for `{project_slug}`; escalating to owner"
        ));
        (RequiredTier::Owner, owner.to_string())
    };

    PrPolicyEvaluation {
        project: project_slug,
        co_authors,
        unattributed_commits,
        unknown_co_authors,
        protected_files,
        required_tier,
        target_reviewer,
        escalation_reasons,
        source: PolicySource::Legacy,
    }
}

/// The Director review chain for an attributed, unprotected pull request in `project`: the
/// required tier and its first eligible Director, or `None` (Owner) with the reason pushed.
///
/// The eligible levels are the common ancestors (self included) of the PR's project and of
/// every level a co-author directs: a Director of a lower level, or of a level on another
/// branch, never reviews a request a Director above or beside it co-authored. When the only
/// common level is the Workspace, its Directors are eligible, then the Owner.
fn director_review(
    tree: &DirectorTree,
    project: &str,
    co_authors: &[String],
    co_author_levels: &[Directs],
    escalation_reasons: &mut Vec<String>,
) -> Option<(RequiredTier, String)> {
    let broken = |reasons: &mut Vec<String>, e: AreaTreeError| {
        reasons.push(format!("area tree is broken ({e}); escalating to owner"));
    };
    let levels = match tree.levels(project) {
        Ok(levels) => levels,
        Err(e) => {
            broken(escalation_reasons, e);
            return None;
        }
    };
    let mut co_author_chains = Vec::new();
    for level in co_author_levels {
        match tree.levels_of(level) {
            Ok(chain) => co_author_chains.push(chain),
            Err(e) => {
                broken(escalation_reasons, e);
                return None;
            }
        }
    }
    // Both walks end at the Workspace, so the common levels are a tail of `levels` and the
    // Workspace is always among them.
    let start = levels
        .iter()
        .position(|level| co_author_chains.iter().all(|chain| chain.contains(level)))
        .unwrap_or(levels.len() - 1);
    let mut eligible = Vec::new();
    let mut first_level = None;
    for level in &levels[start..] {
        for name in tree.directors_at(level) {
            if !co_authors.contains(name) {
                first_level.get_or_insert(level);
                push_unique(&mut eligible, name.clone());
            }
        }
    }
    let Some(level) = first_level else {
        escalation_reasons.push(format!(
            "no active non-co-author director for `{}` or above; escalating to owner",
            tree.label(&levels[start])
        ));
        return None;
    };
    if *level != levels[start] {
        escalation_reasons.push(format!(
            "no active non-co-author director at `{}`; escalating to `{}`",
            tree.label(&levels[start]),
            tree.label(level)
        ));
    }
    let target = eligible[0].clone();
    Some((
        RequiredTier::Director {
            area: tree.label(level),
            eligible,
        },
        target,
    ))
}

/// Format a GitHub pull-request review body with an embedded `FlReviewMarker` HTML comment.
pub fn format_review_body(prose: &str, marker: &FlReviewMarker) -> String {
    // `>` only occurs inside JSON strings, where `\u003e` is the same character;
    // it keeps a `-->` in a field from ending the HTML comment early.
    let json = serde_json::to_string(marker)
        .expect("FlReviewMarker serializes to JSON")
        .replace('>', "\\u003e");
    let trimmed = prose.trim();
    if trimmed.is_empty() {
        format!("{REVIEW_MARKER_PREFIX} {json} {REVIEW_MARKER_SUFFIX}")
    } else {
        format!("{trimmed}\n\n{REVIEW_MARKER_PREFIX} {json} {REVIEW_MARKER_SUFFIX}")
    }
}

/// Extract and deserialize an `FlReviewMarker` from a GitHub pull-request review body.
pub fn extract_review_marker(body: &str) -> Option<FlReviewMarker> {
    let start = body.rfind(REVIEW_MARKER_PREFIX)?;
    let after_prefix = &body[start + REVIEW_MARKER_PREFIX.len()..];
    let end = after_prefix.find(REVIEW_MARKER_SUFFIX)?;
    let json_slice = after_prefix[..end].trim();
    serde_json::from_str(json_slice).ok()
}

fn accepts_legacy_agent_evidence(eval: &PrPolicyEvaluation) -> Result<bool, PolicyRefusal> {
    match eval.source {
        PolicySource::Legacy => Ok(!matches!(eval.required_tier, RequiredTier::Director { .. })),
        PolicySource::Director => Ok(false),
        PolicySource::Unverified => Err(PolicyRefusal::PrPolicyEvaluationRequired),
    }
}

fn require_legacy_agent_caller(eval: &PrPolicyEvaluation) -> Result<(), PolicyRefusal> {
    if accepts_legacy_agent_evidence(eval)? {
        Ok(())
    } else {
        Err(PolicyRefusal::AuthenticatedDirectorCallerRequired)
    }
}

/// Authorize a state-changing review using the caller information available to legacy entry points.
///
/// A registry record proves eligibility. The caller name supplied to those entry points cannot
/// authenticate an agent. Actions under Director governance need a verified caller even when
/// the review tier is Owner.
pub fn authorize_agent_action(
    eval: &PrPolicyEvaluation,
    caller: &AgentRecord,
) -> Result<(), PolicyRefusal> {
    check_agent_review_eligibility(eval, caller)?;
    require_legacy_agent_caller(eval)
}

fn check_agent_review_eligibility(
    eval: &PrPolicyEvaluation,
    caller: &AgentRecord,
) -> Result<(), PolicyRefusal> {
    if caller.status != AgentStatus::Active {
        return Err(PolicyRefusal::UnknownOrInactiveAgent {
            agent: caller.name_key.clone(),
        });
    }
    if eval
        .co_authors
        .iter()
        .any(|c| c.eq_ignore_ascii_case(&caller.name_key))
    {
        return Err(PolicyRefusal::SelfReviewForbidden {
            agent: caller.name_key.clone(),
        });
    }
    if !eval.protected_files.is_empty() {
        return Err(PolicyRefusal::ProtectedPathRequiresOwner {
            agent: caller.name_key.clone(),
            files: eval.protected_files.clone(),
        });
    }
    if !eval.unattributed_commits.is_empty() {
        return Err(PolicyRefusal::UnattributedCommitsRequireOwner {
            commits: eval.unattributed_commits.clone(),
        });
    }
    if !eval.unknown_co_authors.is_empty() {
        return Err(PolicyRefusal::UnknownCoAuthorsRequireOwner {
            co_authors: eval.unknown_co_authors.clone(),
        });
    }

    match &eval.required_tier {
        RequiredTier::Lead { project } => {
            let authorized = (caller.role == AgentRole::Lead && caller.covers_area(project))
                || caller.role == AgentRole::LabManager;
            if !authorized {
                return Err(PolicyRefusal::InsufficientRole {
                    agent: caller.name_key.clone(),
                    role: caller.role.clone(),
                    required: eval.required_tier.clone(),
                });
            }
        }
        RequiredTier::LabManager => {
            if caller.role != AgentRole::LabManager {
                return Err(PolicyRefusal::InsufficientRole {
                    agent: caller.name_key.clone(),
                    role: caller.role.clone(),
                    required: eval.required_tier.clone(),
                });
            }
        }
        RequiredTier::Owner => {
            return Err(PolicyRefusal::InsufficientRole {
                agent: caller.name_key.clone(),
                role: caller.role.clone(),
                required: RequiredTier::Owner,
            });
        }
        RequiredTier::Director { eligible, .. } => {
            if !eligible
                .iter()
                .any(|name| name.eq_ignore_ascii_case(&caller.name_key))
            {
                return Err(PolicyRefusal::InsufficientRole {
                    agent: caller.name_key.clone(),
                    role: caller.role.clone(),
                    required: eval.required_tier.clone(),
                });
            }
        }
    }

    Ok(())
}

/// Verify whether `caller` is authorized to merge a pull request with policy `eval`
/// once required approvals (`verify_merge_approvals`) are satisfied.
///
/// Under the Author-Owned Merge rule (spec §4.3), a registered active co-author in
/// `eval.co_authors` may merge their own pull request across all tiers (`Lead`,
/// `LabManager`, and `Owner`-reviewed PRs) once the required reviewer tier has
/// approved `head_sha`. Under Director governance merges also need a verified caller, including
/// when the caller names a co-author. Non-co-author reviewers meeting `authorize_agent_action`
/// are accepted.
pub fn authorize_agent_merge(
    eval: &PrPolicyEvaluation,
    caller: &AgentRecord,
) -> Result<(), PolicyRefusal> {
    if caller.status != AgentStatus::Active {
        return Err(PolicyRefusal::UnknownOrInactiveAgent {
            agent: caller.name_key.clone(),
        });
    }
    if !eval.unattributed_commits.is_empty() {
        return Err(PolicyRefusal::UnattributedCommitsRequireOwner {
            commits: eval.unattributed_commits.clone(),
        });
    }
    if !eval.unknown_co_authors.is_empty() {
        return Err(PolicyRefusal::UnknownCoAuthorsRequireOwner {
            co_authors: eval.unknown_co_authors.clone(),
        });
    }
    if eval
        .co_authors
        .iter()
        .any(|c| c.eq_ignore_ascii_case(&caller.name_key))
    {
        return require_legacy_agent_caller(eval);
    }
    authorize_agent_action(eval, caller)
}

/// Check every approving review that GitHub reports on `head_sha` for integrity: the review
/// must carry a valid `fl-review` marker for an approving, active, authorized agent.
///
/// A review whose marker records an earlier head (`marker.head_sha != head_sha`) is accepted
/// without further action, but only after every other check passed. GitHub rewrites `commit_id` on older reviews when
/// `origin/main` is merged into the pull request branch, so such a review looks like it is on
/// `head_sha` while it was written for an earlier commit. Skipping it grants nothing:
/// [`verify_merge_approvals`] counts an approval only when its marker names `head_sha`, and a
/// pull request still needs one for `--require-approval`. The head comparison is the last step (it is
/// the only refusal a superseded marker escapes):
/// a marker with a non-approving verdict, or from an unknown, inactive, wrong-role, co-author
/// (self-review) or under-tier agent, is refused whichever head it names. A review with no
/// readable marker is also refused. The owner's own reviews are not checked.
///
/// Only a review from `reviewer_apps` (see [`ReviewerApps::wrote`]) is checked: the marker
/// names the agent, and only the Reviewer App can speak for one. An approval from any other
/// account is ignored here, so an outsider's approval can neither pass nor make this check
/// refuse.
/// Director governance disregards legacy App markers. The separate approval check still requires
/// an exact-head Owner review while authenticated agent reviews are unavailable.
pub fn verify_review_integrity(
    head_sha: &str,
    eval: &PrPolicyEvaluation,
    reviews: &[PrReviewSummary],
    agents: &[AgentRecord],
    owner_login: &str,
    reviewer_apps: &ReviewerApps,
) -> Result<(), PolicyRefusal> {
    if !accepts_legacy_agent_evidence(eval)? {
        return Ok(());
    }
    let owner = if owner_login.trim().is_empty() {
        DEFAULT_OWNER_LOGIN
    } else {
        owner_login.trim()
    };
    let missing = || PolicyRefusal::MissingValidApproval {
        head_sha: head_sha.to_string(),
    };
    for review in reviews {
        let on_head = review
            .commit_id
            .as_deref()
            .is_none_or(|cid| cid == head_sha);
        if !review.state.trim().eq_ignore_ascii_case("APPROVED")
            || !on_head
            || review.author_login.eq_ignore_ascii_case(owner)
            || !reviewer_apps.wrote(review)
        {
            continue;
        }
        let marker = extract_review_marker(&review.body).ok_or_else(missing)?;
        if marker.verdict != ReviewVerdict::Approved {
            return Err(missing());
        }
        let Some(agent) = agents.iter().find(|a| {
            a.status == AgentStatus::Active
                && a.name_key.eq_ignore_ascii_case(&marker.reviewer)
                && a.role == marker.role
        }) else {
            return Err(PolicyRefusal::UnknownOrInactiveAgent {
                agent: marker.reviewer,
            });
        };
        authorize_agent_action(eval, agent)?;
        // The head comparison is last, so it is the only refusal a superseded marker escapes.
        // Nothing follows it in this loop, so a marker that names an earlier head and passed
        // every check above needs no `continue`: it is accepted and skipped by falling through.
    }
    Ok(())
}

#[derive(Debug, Clone)]
struct FoldedReviewState {
    label: String,
    state: String,
    valid_for_head: bool,
    authorized_reviewer: bool,
}

/// Verify that `reviews` contain an active, unrevoked approval for `head_sha` from a reviewer
/// meeting `eval.required_tier` (folding reviews chronologically per logical reviewer).
///
/// An agent marker names the reviewer, and only a review from `reviewer_apps` (see
/// [`ReviewerApps::wrote`]) may speak for an agent: an `APPROVED` review from any other
/// non-owner account is ignored for every tier, whatever its marker says. A `CHANGES_REQUESTED`
/// or `DISMISSED` review that carries a marker is still folded whoever wrote it, so a rejection
/// keeps blocking; from an account outside `reviewer_apps` it is folded under its login, not
/// under the agent the marker names, so it cannot erase the agent's own review. The owner's
/// reviews are matched by login and need no marker.
/// Under Director governance, only reviews GitHub attributes to the Owner can affect the decision.
pub fn verify_merge_approvals(
    head_sha: &str,
    eval: &PrPolicyEvaluation,
    reviews: &[PrReviewSummary],
    agents: &[AgentRecord],
    owner_login: &str,
    reviewer_apps: &ReviewerApps,
) -> Result<String, PolicyRefusal> {
    let use_legacy_agent_reviews = accepts_legacy_agent_evidence(eval)?;
    let owner = if owner_login.trim().is_empty() {
        DEFAULT_OWNER_LOGIN
    } else {
        owner_login.trim()
    };

    let mut latest_by_reviewer: BTreeMap<String, FoldedReviewState> = BTreeMap::new();

    // Fold oldest first whatever order the caller listed them in: review ids
    // only grow, and a stale review must not overwrite a later one.
    let mut ordered: Vec<&PrReviewSummary> = reviews.iter().collect();
    ordered.sort_by_key(|r| r.id);

    for review in ordered {
        let state = review.state.trim().to_ascii_uppercase();
        if !matches!(
            state.as_str(),
            "APPROVED" | "CHANGES_REQUESTED" | "DISMISSED"
        ) {
            // `COMMENTED` or `PENDING` reviews do not overwrite an earlier state-changing review.
            continue;
        }

        if review.author_login.eq_ignore_ascii_case(owner) {
            let key = format!("owner:{}", owner.to_ascii_lowercase());
            let valid_for_head =
                state == "APPROVED" && review.commit_id.as_deref() == Some(head_sha);
            latest_by_reviewer.insert(
                key,
                FoldedReviewState {
                    label: owner.to_string(),
                    state,
                    valid_for_head,
                    authorized_reviewer: true,
                },
            );
            continue;
        }

        if !use_legacy_agent_reviews {
            continue;
        }
        let from_reviewer_app = reviewer_apps.wrote(review);
        if state == "APPROVED" && !from_reviewer_app {
            continue;
        }

        if let Some(marker) = extract_review_marker(&review.body) {
            let reviewer_key = marker.reviewer.to_ascii_lowercase();
            let key = if from_reviewer_app {
                format!("agent:{reviewer_key}")
            } else {
                format!("login:{}", review.author_login.trim().to_ascii_lowercase())
            };
            let matched_agent = agents.iter().find(|a| {
                a.status == AgentStatus::Active
                    && a.name_key.eq_ignore_ascii_case(&marker.reviewer)
                    && a.role == marker.role
            });
            let authorized = matched_agent
                .map(|agent| authorize_agent_action(eval, agent).is_ok())
                .unwrap_or(false);
            let commit_matches = review
                .commit_id
                .as_deref()
                .is_none_or(|cid| cid == head_sha);
            let valid_for_head = state == "APPROVED"
                && marker.verdict == ReviewVerdict::Approved
                && marker.head_sha == head_sha
                && commit_matches
                && authorized;

            latest_by_reviewer.insert(
                key,
                FoldedReviewState {
                    label: marker.reviewer,
                    state,
                    valid_for_head,
                    authorized_reviewer: authorized,
                },
            );
        }
    }

    // If any authorized reviewer's latest state-changing review is CHANGES_REQUESTED, block merge.
    if latest_by_reviewer
        .values()
        .any(|r| r.authorized_reviewer && r.state == "CHANGES_REQUESTED")
    {
        return Err(PolicyRefusal::MissingValidApproval {
            head_sha: head_sha.to_string(),
        });
    }

    if let Some(approved) = latest_by_reviewer
        .values()
        .find(|r| r.state == "APPROVED" && r.valid_for_head)
    {
        return Ok(approved.label.clone());
    }

    Err(PolicyRefusal::MissingValidApproval {
        head_sha: head_sha.to_string(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::authority::{DirectorModel, DirectorSetting};
    use crate::ids::{AgentId, seq_iri};

    /// The Reviewer App's login and user id; the default set allows the id, not the login.
    const APP_LOGIN: &str = "ferroloop[bot]";
    const APP_ID: u64 = DEFAULT_REVIEWER_APP_IDS[0];

    /// The default reviewer set: the Reviewer App's user id, no logins.
    fn apps() -> ReviewerApps {
        ReviewerApps::default()
    }

    /// A reviewer set that matches only `logins`, by login.
    fn by_logins(logins: &[&str]) -> ReviewerApps {
        ReviewerApps {
            ids: Vec::new(),
            logins: logins.iter().map(|l| (*l).to_string()).collect(),
        }
    }

    /// The user id a test review by `login` carries: the App's id for the App's login, none
    /// otherwise.
    fn id_of(login: &str) -> Option<u64> {
        (login == APP_LOGIN).then_some(APP_ID)
    }

    fn make_agent(
        seq: u64,
        name: &str,
        project: &str,
        role: AgentRole,
        extra_areas: &[&str],
    ) -> AgentRecord {
        let name_key = name.to_ascii_lowercase();
        AgentRecord {
            id: AgentId(seq_iri(seq)),
            email: format!("{name_key}@artificialhumanity.io"),
            name_key,
            display_name: name.to_string(),
            project: project.to_string(),
            role,
            extra_areas: extra_areas.iter().map(|s| (*s).to_string()).collect(),
            status: AgentStatus::Active,
            updated_at: At::from_unix_millis(1_000),
            by: "owner".to_string(),
        }
    }

    fn commit(sha: &str, login: Option<&str>, message: &str) -> PrCommitSummary {
        PrCommitSummary {
            parent_count: 1,
            sha: sha.into(),
            author_login: login.map(str::to_string),
            message: message.into(),
        }
    }

    #[test]
    fn owner_trailer_on_a_foreign_commit_does_not_launder_it() {
        let roster = sample_roster();
        let commits = vec![
            commit(
                "good",
                Some("machine"),
                "x\n\nCo-authored-by: Felicia <felicia@artificialhumanity.io>",
            ),
            commit(
                "forged",
                Some("mallory"),
                "y\n\nCo-authored-by: Some Body <lmcfarlin@evil.example>",
            ),
        ];
        let eval = evaluate_pr_policy(
            "ferroloop",
            &commits,
            &["src/a.rs".into()],
            &[],
            &roster,
            "lmcfarlin",
        );
        assert_eq!(eval.unattributed_commits, vec!["forged".to_string()]);
        assert_eq!(eval.required_tier, RequiredTier::Owner);
    }

    fn merge_commit(sha: &str, login: Option<&str>, message: &str) -> PrCommitSummary {
        PrCommitSummary {
            parent_count: 2,
            ..commit(sha, login, message)
        }
    }

    const PROMOTION_MERGE_MESSAGE: &str = "Merge pull request #43 from acme/wesley/feature";
    const WESLEY_TRAILER: &str =
        "feat: page\n\nCo-authored-by: Wesley <wesley@artificialhumanity.io>";

    #[test]
    fn promotion_pr_skips_the_github_merge_commit_when_an_agent_commit_is_present() {
        let mut roster = sample_roster();
        roster.push(make_agent(6, "Wesley", "website", AgentRole::Lead, &[]));
        // uat -> main: the agent commit, then the 2-parent commit GitHub made merging #43 into uat.
        let commits = vec![
            commit("e135141", Some("machine"), WESLEY_TRAILER),
            merge_commit("edb5e67", Some("machine"), PROMOTION_MERGE_MESSAGE),
        ];
        let eval = evaluate_pr_policy(
            "website",
            &commits,
            &["src/a.rs".into()],
            &[],
            &roster,
            "lmcfarlin",
        );
        assert!(eval.unattributed_commits.is_empty(), "{eval:?}");
        assert_eq!(eval.co_authors, vec!["wesley".to_string()]);
        assert_eq!(eval.required_tier, RequiredTier::LabManager);
    }

    #[test]
    fn merge_commit_listed_before_the_agent_commit_is_skipped_too() {
        let mut roster = sample_roster();
        roster.push(make_agent(6, "Wesley", "website", AgentRole::Lead, &[]));
        let commits = vec![
            merge_commit("edb5e67", Some("machine"), PROMOTION_MERGE_MESSAGE),
            commit("e135141", Some("machine"), WESLEY_TRAILER),
        ];
        let eval = evaluate_pr_policy("website", &commits, &[], &[], &roster, "lmcfarlin");
        assert!(eval.unattributed_commits.is_empty(), "{eval:?}");
    }

    #[test]
    fn a_non_merge_commit_without_a_trailer_still_escalates_beside_a_merge_commit() {
        let roster = sample_roster();
        let commits = vec![
            commit("bare", Some("machine"), "fix: no trailer"),
            merge_commit("edb5e67", Some("machine"), PROMOTION_MERGE_MESSAGE),
        ];
        let eval = evaluate_pr_policy("ferroloop", &commits, &[], &[], &roster, "lmcfarlin");
        assert_eq!(eval.unattributed_commits, vec!["bare".to_string()]);
        assert_eq!(eval.required_tier, RequiredTier::Owner);
    }

    #[test]
    fn a_pr_of_merge_commits_alone_fails_closed() {
        let roster = sample_roster();
        let commits = vec![merge_commit(
            "edb5e67",
            Some("machine"),
            PROMOTION_MERGE_MESSAGE,
        )];
        let eval = evaluate_pr_policy("ferroloop", &commits, &[], &[], &roster, "lmcfarlin");
        assert_eq!(eval.unattributed_commits, vec!["edb5e67".to_string()]);
        assert_eq!(eval.required_tier, RequiredTier::Owner);
    }

    #[test]
    fn a_merge_commit_does_not_launder_an_unattributed_commit_beside_it() {
        // The skipped merge commit attributes nothing, and an unattributed non-merge commit
        // beside it still escalates.
        let roster = sample_roster();
        let commits = vec![
            commit(
                "forged",
                Some("mallory"),
                "y\n\nCo-authored-by: Some Body <lmcfarlin@evil.example>",
            ),
            merge_commit("m", Some("machine"), PROMOTION_MERGE_MESSAGE),
        ];
        let eval = evaluate_pr_policy("ferroloop", &commits, &[], &[], &roster, "lmcfarlin");
        assert_eq!(eval.unattributed_commits, vec!["forged".to_string()]);
    }

    const FELICIA_TRAILER: &str =
        "feat: x\n\nCo-authored-by: Felicia <felicia@artificialhumanity.io>";

    #[test]
    fn a_skipped_merge_commit_trailer_still_raises_the_tier() {
        let roster = sample_roster();
        let commits = vec![
            commit("felicia", Some("machine"), FELICIA_TRAILER),
            merge_commit(
                "m",
                Some("machine"),
                "Merge x\n\nCo-authored-by: Jarvis <jarvis@artificialhumanity.io>",
            ),
        ];
        let eval = evaluate_pr_policy("ferroloop", &commits, &[], &[], &roster, "lmcfarlin");
        assert!(eval.unattributed_commits.is_empty(), "{eval:?}");
        assert!(eval.co_authors.contains(&"jarvis".to_string()), "{eval:?}");
        assert!(eval.co_authors.contains(&"felicia".to_string()), "{eval:?}");
        assert!(
            eval.escalation_reasons
                .contains(&"co-authored by lab_manager".to_string()),
            "{eval:?}"
        );
    }

    #[test]
    fn a_skipped_merge_commit_by_the_owner_does_not_set_owner_authored() {
        let roster = sample_roster();
        for merge in [
            merge_commit("m", Some("lmcfarlin"), "Merge x"),
            merge_commit(
                "m",
                Some("lmcfarlin"),
                "Merge x\n\nCo-authored-by: lmcfarlin <lmcfarlin@gmail.com>",
            ),
            merge_commit(
                "m",
                Some("machine"),
                "Merge x\n\nCo-authored-by: lmcfarlin <lmcfarlin@gmail.com>",
            ),
        ] {
            let commits = vec![
                commit("felicia", Some("machine"), FELICIA_TRAILER),
                merge.clone(),
            ];
            let eval = evaluate_pr_policy("ferroloop", &commits, &[], &[], &roster, "lmcfarlin");
            assert!(eval.unattributed_commits.is_empty(), "{eval:?}");
            assert_eq!(eval.co_authors, vec!["felicia".to_string()]);
            assert_eq!(
                eval.required_tier,
                RequiredTier::Lead {
                    project: "ferroloop".into()
                }
            );

            // With no registered co-author the Owner-authored flag would add a reason; it must not.
            let commits = vec![commit("bare", Some("machine"), "fix: no trailer"), merge];
            let eval = evaluate_pr_policy("ferroloop", &commits, &[], &[], &roster, "lmcfarlin");
            assert_eq!(eval.unattributed_commits, vec!["bare".to_string()]);
            assert!(
                !eval
                    .escalation_reasons
                    .iter()
                    .any(|r| r.contains("authored directly by repository Owner")),
                "{eval:?}"
            );
        }
    }

    #[test]
    fn a_skipped_merge_commit_with_an_unregistered_co_author_is_flagged() {
        let roster = sample_roster();
        let commits = vec![
            commit("felicia", Some("machine"), FELICIA_TRAILER),
            merge_commit(
                "m",
                Some("machine"),
                "Merge x\n\nCo-authored-by: Ghost <ghost@example.com>",
            ),
        ];
        let eval = evaluate_pr_policy("ferroloop", &commits, &[], &[], &roster, "lmcfarlin");
        assert_eq!(eval.unknown_co_authors, vec!["ghost".to_string()]);
        assert!(eval.unattributed_commits.is_empty(), "{eval:?}");
        assert_eq!(eval.required_tier, RequiredTier::Owner);
    }

    #[test]
    fn a_commit_summary_without_parent_count_reads_as_one_parent() {
        let c: PrCommitSummary =
            serde_json::from_str(r#"{"sha":"a","author_login":null,"message":"m"}"#).unwrap();
        assert_eq!(c.parent_count, 1);
        assert!(!c.is_merge());
    }

    #[test]
    fn protected_patterns_cover_globs_case_and_dot_segments() {
        assert!(is_protected_path("keys/server.pem", &["*.pem".into()]));
        assert!(is_protected_path("docs/a.md", &["docs/*.md".into()]));
        assert!(!is_protected_path("docs/sub/a.md", &["docs/*.md".into()]));
        assert!(is_protected_path(
            "ci/x/y.yml",
            &[".GITHUB/**".into(), "ci/**/*.yml".into()]
        ));
        assert!(is_protected_path(".GitHub/workflows/ci.yml", &[]));
        assert!(is_protected_path("./a/../.github/x.yml", &[]));
        assert!(is_protected_path(".github\\workflows\\ci.yml", &[]));
        assert!(!is_protected_path("src/main.rs", &["*.pem".into()]));
    }

    #[test]
    fn a_pattern_with_a_literal_glob_character_still_protects_that_literal_path() {
        // The plain-text matcher protected these; routing them through the
        // glob matcher must not narrow that.
        let p = |path: &str, pattern: &str| is_protected_path(path, &[pattern.to_string()]);
        assert!(p("app/[id]/x", "app/[id]/**"));
        assert!(p("app/[id]/x/deep.rs", "app/[id]/**"));
        assert!(p("app/[id]", "app/[id]/**"));
        assert!(p("app/i/x", "app/[id]/**"));
        assert!(!p("app/other/x", "app/[id]/**"));
        assert!(p("cfg/{a,b}/x", "cfg/{a,b}/**"));
        assert!(p("cfg/a/x", "cfg/{a,b}/**"));
        assert!(p("cfg/{a,b}.toml", "cfg/{a,b}.toml"));
        assert!(p("cfg/b.toml", "cfg/{a,b}.toml"));
        assert!(p("docs/what?.md", "docs/what?.md"));
        assert!(p("docs/whatx.md", "docs/what?.md"));
        assert!(p("deep/docs/[x].md", "**/[x].md"));
        assert!(!p("docs/other.md", "docs/what?.md"));
    }

    #[test]
    fn review_marker_survives_an_arrow_in_a_field() {
        let marker = FlReviewMarker {
            project: "a-->b".into(),
            reviewer: "ferris".into(),
            role: AgentRole::Lead,
            verdict: ReviewVerdict::Approved,
            head_sha: "abc".into(),
            at: At::from_unix_millis(5),
        };
        let body = format_review_body("ok", &marker);
        assert_eq!(extract_review_marker(&body), Some(marker));
    }

    #[test]
    fn approvals_fold_by_review_id_not_by_list_order() {
        let roster = sample_roster();
        let commits = vec![commit(
            "c",
            Some("machine"),
            "x\n\nCo-authored-by: Felicia <felicia@artificialhumanity.io>",
        )];
        let eval = evaluate_pr_policy(
            "ferroloop",
            &commits,
            &["src/a.rs".into()],
            &[],
            &roster,
            "lmcfarlin",
        );
        let mk = |id: u64, state: &str| PrReviewSummary {
            id,
            author_login: "lmcfarlin".into(),
            author_id: None,
            state: state.into(),
            body: String::new(),
            commit_id: Some("head".into()),
        };
        // Owner approved (id 2) after requesting changes (id 1); newest listed first.
        assert!(
            verify_merge_approvals(
                "head",
                &eval,
                &[mk(2, "APPROVED"), mk(1, "CHANGES_REQUESTED")],
                &roster,
                "lmcfarlin",
                &apps()
            )
            .is_ok()
        );
        // Owner changed their mind (id 2) after approving (id 1); newest listed first.
        assert!(
            verify_merge_approvals(
                "head",
                &eval,
                &[mk(2, "CHANGES_REQUESTED"), mk(1, "APPROVED")],
                &roster,
                "lmcfarlin",
                &apps()
            )
            .is_err()
        );
    }

    fn sample_roster() -> Vec<AgentRecord> {
        vec![
            make_agent(1, "Jarvis", "ai-lab-amd", AgentRole::LabManager, &[]),
            make_agent(2, "Ferris", "ferroloop", AgentRole::Lead, &[]),
            make_agent(3, "Felicia", "ferroloop", AgentRole::Assistant, &[]),
            make_agent(4, "Kacey", "ferroloop", AgentRole::Journalist, &[]),
            make_agent(5, "Sonya", "sonora", AgentRole::Lead, &[]),
        ]
    }

    #[test]
    fn parse_co_authors_handles_single_multiple_and_case_variations() {
        let msg = "\
feat(cli): add github pr subcommands

Implemented policy engine and broker.

Co-authored-by: Felicia <felicia@artificialhumanity.io>
co-authored-by: Ferris <ferris@artificialhumanity.io>
CO-AUTHORED-BY: Special Agent <special@artificialhumanity.io>
Signed-off-by: Someone <someone@example.com>
";
        let authors = parse_co_authors(msg);
        assert_eq!(
            authors,
            vec![
                CommitTrailerAuthor {
                    display_name: "Felicia".into(),
                    name_key: "felicia".into(),
                    email: "felicia@artificialhumanity.io".into(),
                },
                CommitTrailerAuthor {
                    display_name: "Ferris".into(),
                    name_key: "ferris".into(),
                    email: "ferris@artificialhumanity.io".into(),
                },
                CommitTrailerAuthor {
                    display_name: "Special Agent".into(),
                    name_key: "special".into(),
                    email: "special@artificialhumanity.io".into(),
                },
            ]
        );
        assert!(parse_co_authors("chore: commit without trailers").is_empty());
    }

    #[test]
    fn is_protected_path_matches_governance_ci_and_manifest_files() {
        let extra = vec!["secrets/**".to_string(), "config/prod.toml".to_string()];
        assert!(is_protected_path(".github/workflows/ci.yml", &extra));
        assert!(is_protected_path("./.github/CODEOWNERS", &extra));
        assert!(is_protected_path(".fl/manifest.json", &extra));
        assert!(is_protected_path(".agents/AGENTS.md", &extra));
        assert!(is_protected_path(".agents/roles/lead.md", &extra));
        assert!(is_protected_path("secrets/token.txt", &extra));
        assert!(is_protected_path("config/prod.toml", &extra));

        // Repo-level instruction files follow the normal tiered hierarchy (Assistant -> Lead -> LabManager).
        assert!(!is_protected_path("AGENTS.md", &extra));
        assert!(!is_protected_path("crates/core/AGENTS.md", &extra));
        assert!(!is_protected_path("CLAUDE.md", &extra));
        assert!(!is_protected_path("WORKFLOW.md", &extra));
        assert!(!is_protected_path("PERSONA.md", &extra));
        assert!(!is_protected_path("CONTRIBUTING.md", &extra));
        assert!(!is_protected_path("crates/core/src/pr_policy.rs", &extra));
        assert!(!is_protected_path("README.md", &extra));
        assert!(!is_protected_path("docs/AGENTS_GUIDE.md", &extra));
    }

    #[test]
    fn escalation_ladder_routes_assistant_to_lead_to_lab_manager_to_owner() {
        let agents = sample_roster();

        // 1. Assistant PR -> Project Lead (ferris)
        let eval_assistant = evaluate_pr_policy(
            "ferroloop",
            &[PrCommitSummary {
                parent_count: 1,
                sha: "sha1".into(),
                author_login: Some("artificially-human".into()),
                message: "feat: task\n\nCo-authored-by: Felicia <felicia@artificialhumanity.io>"
                    .into(),
            }],
            &["crates/core/src/lib.rs".into()],
            &[],
            &agents,
            DEFAULT_OWNER_LOGIN,
        );
        assert_eq!(
            eval_assistant.required_tier,
            RequiredTier::Lead {
                project: "ferroloop".into()
            }
        );
        assert_eq!(eval_assistant.target_reviewer, "ferris");
        assert_eq!(eval_assistant.co_authors, vec!["felicia"]);

        // 2. Assistant PR in a project with no active Lead -> LabManager (jarvis)
        let eval_no_lead = evaluate_pr_policy(
            "prosodia",
            &[PrCommitSummary {
                parent_count: 1,
                sha: "sha1".into(),
                author_login: Some("artificially-human".into()),
                message: "feat: task\n\nCo-authored-by: Felicia <felicia@artificialhumanity.io>"
                    .into(),
            }],
            &["src/main.rs".into()],
            &[],
            &agents,
            DEFAULT_OWNER_LOGIN,
        );
        assert_eq!(eval_no_lead.required_tier, RequiredTier::LabManager);
        assert_eq!(eval_no_lead.target_reviewer, "jarvis");

        // 3. Lead PR (or mixed Assistant + Lead) -> LabManager (jarvis)
        let eval_lead = evaluate_pr_policy(
            "ferroloop",
            &[
                PrCommitSummary {
                    parent_count: 1,
                    sha: "sha1".into(),
                    author_login: Some("artificially-human".into()),
                    message:
                        "feat: part 1\n\nCo-authored-by: Felicia <felicia@artificialhumanity.io>"
                            .into(),
                },
                PrCommitSummary {
                    parent_count: 1,
                    sha: "sha2".into(),
                    author_login: Some("artificially-human".into()),
                    message:
                        "feat: part 2\n\nCo-authored-by: Ferris <ferris@artificialhumanity.io>"
                            .into(),
                },
            ],
            &["crates/core/src/lib.rs".into()],
            &[],
            &agents,
            DEFAULT_OWNER_LOGIN,
        );
        assert_eq!(eval_lead.required_tier, RequiredTier::LabManager);
        assert_eq!(eval_lead.target_reviewer, "jarvis");

        // 4. LabManager PR -> Owner (lmcfarlin)
        let eval_lm = evaluate_pr_policy(
            "ai-lab-amd",
            &[PrCommitSummary {
                parent_count: 1,
                sha: "sha1".into(),
                author_login: Some("artificially-human".into()),
                message: "feat: infra\n\nCo-authored-by: Jarvis <jarvis@artificialhumanity.io>"
                    .into(),
            }],
            &["scripts/setup.sh".into()],
            &[],
            &agents,
            DEFAULT_OWNER_LOGIN,
        );
        assert_eq!(eval_lm.required_tier, RequiredTier::Owner);
        assert_eq!(eval_lm.target_reviewer, "lmcfarlin");

        // 5. Protected path touched by Assistant -> Owner (lmcfarlin)
        let eval_protected = evaluate_pr_policy(
            "ferroloop",
            &[PrCommitSummary {
                parent_count: 1,
                sha: "sha1".into(),
                author_login: Some("artificially-human".into()),
                message: "ci: tweak\n\nCo-authored-by: Felicia <felicia@artificialhumanity.io>"
                    .into(),
            }],
            &[".github/workflows/ci.yml".into()],
            &[],
            &agents,
            DEFAULT_OWNER_LOGIN,
        );
        assert_eq!(eval_protected.required_tier, RequiredTier::Owner);
        assert_eq!(eval_protected.target_reviewer, "lmcfarlin");
        assert_eq!(
            eval_protected.protected_files,
            vec![".github/workflows/ci.yml"]
        );

        // 6. Unattributed commit -> Owner (lmcfarlin)
        let eval_unattributed = evaluate_pr_policy(
            "ferroloop",
            &[PrCommitSummary {
                parent_count: 1,
                sha: "deadbeef".into(),
                author_login: Some("artificially-human".into()),
                message: "chore: mystery commit".into(),
            }],
            &["crates/core/src/lib.rs".into()],
            &[],
            &agents,
            DEFAULT_OWNER_LOGIN,
        );
        assert_eq!(eval_unattributed.required_tier, RequiredTier::Owner);
        assert_eq!(eval_unattributed.unattributed_commits, vec!["deadbeef"]);
    }

    #[test]
    fn authorize_agent_action_enforces_self_review_and_role_boundaries() {
        let agents = sample_roster();
        let jarvis = &agents[0];
        let ferris = &agents[1];
        let felicia = &agents[2];
        let sonya = &agents[4];

        // Assistant PR on ferroloop
        let eval_assistant = evaluate_pr_policy(
            "ferroloop",
            &[PrCommitSummary {
                parent_count: 1,
                sha: "sha1".into(),
                author_login: Some("artificially-human".into()),
                message: "feat: work\n\nCo-authored-by: Felicia <felicia@artificialhumanity.io>"
                    .into(),
            }],
            &["crates/core/src/lib.rs".into()],
            &[],
            &agents,
            DEFAULT_OWNER_LOGIN,
        );

        // Self-review by felicia -> SelfReviewForbidden
        assert_eq!(
            authorize_agent_action(&eval_assistant, felicia),
            Err(PolicyRefusal::SelfReviewForbidden {
                agent: "felicia".into()
            })
        );

        // Lead of another project (sonya) -> InsufficientRole
        assert_eq!(
            authorize_agent_action(&eval_assistant, sonya),
            Err(PolicyRefusal::InsufficientRole {
                agent: "sonya".into(),
                role: AgentRole::Lead,
                required: RequiredTier::Lead {
                    project: "ferroloop".into()
                },
            })
        );

        // Project Lead (ferris) and LabManager (jarvis) are both authorized
        assert_eq!(authorize_agent_action(&eval_assistant, ferris), Ok(()));
        assert_eq!(authorize_agent_action(&eval_assistant, jarvis), Ok(()));

        // Lead PR by ferris -> ferris cannot self-review; sonya lacks role; jarvis succeeds
        let eval_lead = evaluate_pr_policy(
            "ferroloop",
            &[PrCommitSummary {
                parent_count: 1,
                sha: "sha2".into(),
                author_login: Some("artificially-human".into()),
                message: "feat: lead work\n\nCo-authored-by: Ferris <ferris@artificialhumanity.io>"
                    .into(),
            }],
            &["crates/core/src/lib.rs".into()],
            &[],
            &agents,
            DEFAULT_OWNER_LOGIN,
        );
        assert_eq!(
            authorize_agent_action(&eval_lead, ferris),
            Err(PolicyRefusal::SelfReviewForbidden {
                agent: "ferris".into()
            })
        );
        assert_eq!(
            authorize_agent_action(&eval_lead, sonya),
            Err(PolicyRefusal::InsufficientRole {
                agent: "sonya".into(),
                role: AgentRole::Lead,
                required: RequiredTier::LabManager,
            })
        );
        assert_eq!(authorize_agent_action(&eval_lead, jarvis), Ok(()));
    }

    #[test]
    fn review_marker_round_trip_and_chronological_merge_approval_folding() {
        let agents = sample_roster();
        let ferris = &agents[1];

        let eval = evaluate_pr_policy(
            "ferroloop",
            &[PrCommitSummary {
                parent_count: 1,
                sha: "head-1".into(),
                author_login: Some("artificially-human".into()),
                message: "feat: item\n\nCo-authored-by: Felicia <felicia@artificialhumanity.io>"
                    .into(),
            }],
            &["crates/core/src/lib.rs".into()],
            &[],
            &agents,
            DEFAULT_OWNER_LOGIN,
        );

        let marker = FlReviewMarker {
            reviewer: ferris.name_key.clone(),
            role: ferris.role.clone(),
            project: "ferroloop".into(),
            head_sha: "head-1".into(),
            verdict: ReviewVerdict::Approved,
            at: At::from_unix_millis(5_000),
        };
        let body = format_review_body("Looks good to me!", &marker);
        assert_eq!(extract_review_marker(&body), Some(marker.clone()));

        let approve_review = PrReviewSummary {
            id: 10,
            author_login: APP_LOGIN.into(),
            author_id: Some(APP_ID),
            state: "APPROVED".into(),
            body: body.clone(),
            commit_id: Some("head-1".into()),
        };

        // 1. Valid approval on matching head_sha passes
        assert_eq!(
            verify_merge_approvals(
                "head-1",
                &eval,
                std::slice::from_ref(&approve_review),
                &agents,
                DEFAULT_OWNER_LOGIN,
                &apps()
            ),
            Ok("ferris".to_string())
        );

        // 2. Stale head_sha fails
        assert_eq!(
            verify_merge_approvals(
                "head-2",
                &eval,
                std::slice::from_ref(&approve_review),
                &agents,
                DEFAULT_OWNER_LOGIN,
                &apps()
            ),
            Err(PolicyRefusal::MissingValidApproval {
                head_sha: "head-2".into()
            })
        );

        // 3. Approval followed by COMMENTED still passes
        let comment_marker = FlReviewMarker {
            verdict: ReviewVerdict::Commented,
            ..marker.clone()
        };
        let comment_review = PrReviewSummary {
            id: 11,
            author_login: APP_LOGIN.into(),
            author_id: Some(APP_ID),
            state: "COMMENTED".into(),
            body: format_review_body("One minor note", &comment_marker),
            commit_id: Some("head-1".into()),
        };
        assert_eq!(
            verify_merge_approvals(
                "head-1",
                &eval,
                &[approve_review.clone(), comment_review],
                &agents,
                DEFAULT_OWNER_LOGIN,
                &apps()
            ),
            Ok("ferris".to_string())
        );

        // 4. Approval followed by CHANGES_REQUESTED fails
        let changes_marker = FlReviewMarker {
            verdict: ReviewVerdict::ChangesRequested,
            ..marker.clone()
        };
        let changes_review = PrReviewSummary {
            id: 12,
            author_login: APP_LOGIN.into(),
            author_id: Some(APP_ID),
            state: "CHANGES_REQUESTED".into(),
            body: format_review_body("Wait, found a bug", &changes_marker),
            commit_id: Some("head-1".into()),
        };
        assert_eq!(
            verify_merge_approvals(
                "head-1",
                &eval,
                &[approve_review.clone(), changes_review],
                &agents,
                DEFAULT_OWNER_LOGIN,
                &apps()
            ),
            Err(PolicyRefusal::MissingValidApproval {
                head_sha: "head-1".into()
            })
        );

        // 5. Approval followed by DISMISSED fails
        let dismissed_review = PrReviewSummary {
            id: 13,
            author_login: APP_LOGIN.into(),
            author_id: Some(APP_ID),
            state: "DISMISSED".into(),
            body,
            commit_id: Some("head-1".into()),
        };
        assert_eq!(
            verify_merge_approvals(
                "head-1",
                &eval,
                &[approve_review, dismissed_review],
                &agents,
                DEFAULT_OWNER_LOGIN,
                &apps()
            ),
            Err(PolicyRefusal::MissingValidApproval {
                head_sha: "head-1".into()
            })
        );
    }

    #[test]
    fn author_owned_merge_allows_co_author_across_tiers_while_forbidding_self_review() {
        let agents = sample_roster();
        let jarvis = &agents[0];
        let ferris = &agents[1];
        let felicia = &agents[2];
        let kacey = &agents[3];
        let sonya = &agents[4];

        // 1. Assistant PR (`felicia` co-author, required_tier = Lead(ferroloop))
        let eval_assistant = evaluate_pr_policy(
            "ferroloop",
            &[PrCommitSummary {
                parent_count: 1,
                sha: "sha1".into(),
                author_login: Some("artificially-human".into()),
                message: "feat: task\n\nCo-authored-by: Felicia <felicia@artificialhumanity.io>"
                    .into(),
            }],
            &["crates/core/src/lib.rs".into()],
            &[],
            &agents,
            DEFAULT_OWNER_LOGIN,
        );
        // `felicia` cannot self-review, but IS authorized to merge her own PR once approved.
        assert_eq!(
            authorize_agent_action(&eval_assistant, felicia),
            Err(PolicyRefusal::SelfReviewForbidden {
                agent: "felicia".into()
            })
        );
        assert_eq!(authorize_agent_merge(&eval_assistant, felicia), Ok(()));
        // Non-co-author subordinate `kacey` or foreign lead `sonya` cannot merge.
        assert!(matches!(
            authorize_agent_merge(&eval_assistant, kacey),
            Err(PolicyRefusal::InsufficientRole { .. })
        ));
        assert!(matches!(
            authorize_agent_merge(&eval_assistant, sonya),
            Err(PolicyRefusal::InsufficientRole { .. })
        ));
        // Authorized reviewers (`ferris`, `jarvis`) can also merge.
        assert_eq!(authorize_agent_merge(&eval_assistant, ferris), Ok(()));
        assert_eq!(authorize_agent_merge(&eval_assistant, jarvis), Ok(()));

        // 2. Lead PR (`ferris` co-author, required_tier = LabManager)
        let eval_lead = evaluate_pr_policy(
            "ferroloop",
            &[PrCommitSummary {
                parent_count: 1,
                sha: "sha2".into(),
                author_login: Some("artificially-human".into()),
                message: "feat: lead work\n\nCo-authored-by: Ferris <ferris@artificialhumanity.io>"
                    .into(),
            }],
            &["crates/core/src/lib.rs".into()],
            &[],
            &agents,
            DEFAULT_OWNER_LOGIN,
        );
        assert_eq!(
            authorize_agent_action(&eval_lead, ferris),
            Err(PolicyRefusal::SelfReviewForbidden {
                agent: "ferris".into()
            })
        );
        assert_eq!(authorize_agent_merge(&eval_lead, ferris), Ok(()));

        // 3. Protected-path / Owner-tier PR (`felicia` co-author, required_tier = Owner)
        // Once `lmcfarlin` approves on GitHub (`verify_merge_approvals`), co-author `felicia` can merge.
        let eval_protected = evaluate_pr_policy(
            "ferroloop",
            &[PrCommitSummary {
                parent_count: 1,
                sha: "sha3".into(),
                author_login: Some("artificially-human".into()),
                message: "ci: update\n\nCo-authored-by: Felicia <felicia@artificialhumanity.io>"
                    .into(),
            }],
            &[".github/workflows/ci.yml".into()],
            &[],
            &agents,
            DEFAULT_OWNER_LOGIN,
        );
        assert_eq!(authorize_agent_merge(&eval_protected, felicia), Ok(()));
        assert_eq!(
            authorize_agent_merge(&eval_protected, ferris),
            Err(PolicyRefusal::ProtectedPathRequiresOwner {
                agent: "ferris".into(),
                files: vec![".github/workflows/ci.yml".into()],
            })
        );
    }

    // ---- `verify_review_integrity`: superseded reviews ----------------------------------

    const HEAD: &str = "head-new";
    const OLD: &str = "head-old";

    fn integrity_eval(agents: &[AgentRecord]) -> PrPolicyEvaluation {
        evaluate_pr_policy(
            "ferroloop",
            &[PrCommitSummary {
                parent_count: 1,
                sha: HEAD.into(),
                author_login: Some("artificially-human".into()),
                message: "feat: item\n\nCo-authored-by: Felicia <felicia@artificialhumanity.io>"
                    .into(),
            }],
            &["crates/core/src/lib.rs".into()],
            &[],
            agents,
            DEFAULT_OWNER_LOGIN,
        )
    }

    /// A review by `reviewer` whose marker records `marker_head` and `verdict`, which GitHub
    /// reports as `state` on `commit_id`.
    fn marked_review(
        id: u64,
        reviewer: &AgentRecord,
        state: &str,
        verdict: ReviewVerdict,
        marker_head: &str,
        commit_id: Option<&str>,
    ) -> PrReviewSummary {
        let marker = FlReviewMarker {
            reviewer: reviewer.name_key.clone(),
            role: reviewer.role.clone(),
            project: "ferroloop".into(),
            head_sha: marker_head.into(),
            verdict,
            at: At::from_unix_millis(id * 1_000),
        };
        PrReviewSummary {
            id,
            author_login: APP_LOGIN.into(),
            author_id: Some(APP_ID),
            state: state.into(),
            body: format_review_body("review", &marker),
            commit_id: commit_id.map(str::to_string),
        }
    }

    fn missing() -> PolicyRefusal {
        PolicyRefusal::MissingValidApproval {
            head_sha: HEAD.into(),
        }
    }

    fn current_owner_approval(id: u64) -> PrReviewSummary {
        PrReviewSummary {
            id,
            author_login: DEFAULT_OWNER_LOGIN.into(),
            author_id: Some(900),
            state: "APPROVED".into(),
            body: String::new(),
            commit_id: Some(HEAD.into()),
        }
    }

    /// What `fl github pr verify-ci --require-approval` decides: the integrity check, then a
    /// valid approval on the head.
    fn verify_ci_requiring_approval(
        eval: &PrPolicyEvaluation,
        reviews: &[PrReviewSummary],
        agents: &[AgentRecord],
    ) -> Result<String, PolicyRefusal> {
        verify_review_integrity(HEAD, eval, reviews, agents, DEFAULT_OWNER_LOGIN, &apps())?;
        verify_merge_approvals(HEAD, eval, reviews, agents, DEFAULT_OWNER_LOGIN, &apps())
    }

    #[test]
    fn integrity_skips_a_superseded_review_but_a_head_approval_is_still_required() {
        let agents = sample_roster();
        let (ferris, jarvis) = (&agents[1], &agents[0]);
        let eval = integrity_eval(&agents);

        // Merging `origin/main` made GitHub report the round-1 reviews on the new head, while
        // their markers still name the old one. Round 2 re-approves on the new head.
        let round1_approval = marked_review(
            1,
            ferris,
            "APPROVED",
            ReviewVerdict::Approved,
            OLD,
            Some(HEAD),
        );
        let round1_changes = marked_review(
            2,
            ferris,
            "CHANGES_REQUESTED",
            ReviewVerdict::ChangesRequested,
            OLD,
            Some(HEAD),
        );
        let round2_approval = marked_review(
            3,
            ferris,
            "APPROVED",
            ReviewVerdict::Approved,
            HEAD,
            Some(HEAD),
        );
        let all = [round1_approval.clone(), round1_changes, round2_approval];
        assert_eq!(
            verify_review_integrity(HEAD, &eval, &all, &agents, DEFAULT_OWNER_LOGIN, &apps()),
            Ok(())
        );
        assert_eq!(
            verify_ci_requiring_approval(&eval, &all, &agents),
            Ok("ferris".to_string())
        );

        // A superseded approval alone is skipped by the integrity check, and it is not an
        // approval of the head: `--require-approval` still fails.
        let stale_only = [round1_approval];
        assert_eq!(
            verify_review_integrity(
                HEAD,
                &eval,
                &stale_only,
                &agents,
                DEFAULT_OWNER_LOGIN,
                &apps()
            ),
            Ok(())
        );
        assert_eq!(
            verify_ci_requiring_approval(&eval, &stale_only, &agents),
            Err(missing())
        );

        // Another reviewer's approval of the head does not rescue a stale approval's author:
        // it is the head approval that counts.
        let stale_plus_other = [
            stale_only[0].clone(),
            marked_review(
                4,
                jarvis,
                "APPROVED",
                ReviewVerdict::Approved,
                HEAD,
                Some(HEAD),
            ),
        ];
        assert_eq!(
            verify_ci_requiring_approval(&eval, &stale_plus_other, &agents),
            Ok("jarvis".to_string())
        );
    }

    #[test]
    fn integrity_still_fails_on_a_changes_requested_review_for_the_head() {
        let agents = sample_roster();
        let ferris = &agents[1];
        let eval = integrity_eval(&agents);

        // A head approval followed by a head-matching CHANGES_REQUESTED blocks the pull
        // request, with or without a skipped superseded review before them.
        let old_approval = marked_review(
            1,
            ferris,
            "APPROVED",
            ReviewVerdict::Approved,
            OLD,
            Some(HEAD),
        );
        let head_approval = marked_review(
            2,
            ferris,
            "APPROVED",
            ReviewVerdict::Approved,
            HEAD,
            Some(HEAD),
        );
        let head_changes = marked_review(
            3,
            ferris,
            "CHANGES_REQUESTED",
            ReviewVerdict::ChangesRequested,
            HEAD,
            Some(HEAD),
        );
        assert_eq!(
            verify_ci_requiring_approval(
                &eval,
                &[old_approval, head_approval.clone(), head_changes],
                &agents
            ),
            Err(missing())
        );

        // GitHub's `APPROVED` with a marker for the head that says `changes_requested` is a
        // contradiction, and is refused by the integrity check itself.
        let contradictory = marked_review(
            4,
            ferris,
            "APPROVED",
            ReviewVerdict::ChangesRequested,
            HEAD,
            Some(HEAD),
        );
        assert_eq!(
            verify_review_integrity(
                HEAD,
                &eval,
                &[contradictory],
                &agents,
                DEFAULT_OWNER_LOGIN,
                &apps()
            ),
            Err(missing())
        );
    }

    #[test]
    fn integrity_handles_missing_forged_and_unauthorized_markers_as_before() {
        let agents = sample_roster();
        let (jarvis, ferris, felicia) = (&agents[0], &agents[1], &agents[2]);
        let eval = integrity_eval(&agents);
        let check = |reviews: &[PrReviewSummary]| {
            verify_review_integrity(HEAD, &eval, reviews, &agents, DEFAULT_OWNER_LOGIN, &apps())
        };
        let approval = |body: &str, author: &str, commit_id: Option<&str>| PrReviewSummary {
            id: 9,
            author_login: author.into(),
            author_id: id_of(author),
            state: "APPROVED".into(),
            body: body.into(),
            commit_id: commit_id.map(str::to_string),
        };

        // No marker, and a marker that does not parse: refused, including after a skipped one.
        let skipped = marked_review(
            1,
            ferris,
            "APPROVED",
            ReviewVerdict::Approved,
            OLD,
            Some(HEAD),
        );
        for body in [
            "approved, trust me",
            "<!-- fl-review: {not json} -->",
            "<!-- fl-review: -->",
        ] {
            let forged = approval(body, APP_LOGIN, Some(HEAD));
            assert_eq!(
                check(std::slice::from_ref(&forged)),
                Err(missing()),
                "{body}"
            );
            assert_eq!(check(&[skipped.clone(), forged]), Err(missing()), "{body}");
        }
        // A forged approval with no commit id is on the head too.
        assert_eq!(
            check(&[approval("no marker", APP_LOGIN, None)]),
            Err(missing())
        );

        // A marker for the head from an agent that is not on the roster, or has the wrong role.
        let mut ghost = marked_review(
            2,
            ferris,
            "APPROVED",
            ReviewVerdict::Approved,
            HEAD,
            Some(HEAD),
        );
        ghost.body = ghost.body.replace("\"ferris\"", "\"ghost\"");
        assert_eq!(
            check(&[ghost]),
            Err(PolicyRefusal::UnknownOrInactiveAgent {
                agent: "ghost".into()
            })
        );
        let mut wrong_role = marked_review(
            3,
            ferris,
            "APPROVED",
            ReviewVerdict::Approved,
            HEAD,
            Some(HEAD),
        );
        wrong_role.body = wrong_role.body.replace("\"lead\"", "\"lab_manager\"");
        assert_eq!(
            check(&[wrong_role]),
            Err(PolicyRefusal::UnknownOrInactiveAgent {
                agent: "ferris".into()
            })
        );

        // A co-author approving the pull request, and an assistant below the required tier.
        assert_eq!(
            check(&[marked_review(
                4,
                felicia,
                "APPROVED",
                ReviewVerdict::Approved,
                HEAD,
                Some(HEAD)
            )]),
            Err(PolicyRefusal::SelfReviewForbidden {
                agent: "felicia".into()
            })
        );

        // The owner's own approval is not checked, a review on another commit is not on the
        // head, and a valid approval passes.
        assert_eq!(
            check(&[approval("no marker", DEFAULT_OWNER_LOGIN, Some(HEAD))]),
            Ok(())
        );
        assert_eq!(
            check(&[approval("no marker", APP_LOGIN, Some("other-sha"))]),
            Ok(())
        );
        assert_eq!(
            check(&[marked_review(
                5,
                jarvis,
                "APPROVED",
                ReviewVerdict::Approved,
                HEAD,
                Some(HEAD)
            )]),
            Ok(())
        );
    }

    #[test]
    fn integrity_refuses_a_superseded_marker_that_fails_any_other_check() {
        let mut agents = sample_roster();
        let (ferris, felicia, kacey) = (agents[1].clone(), agents[2].clone(), agents[3].clone());
        let eval = integrity_eval(&agents);
        // A marker naming the old head, which GitHub reports on the new one.
        let stale = |reviewer: &AgentRecord, verdict: ReviewVerdict| {
            let state = if verdict == ReviewVerdict::Approved {
                "APPROVED"
            } else {
                "CHANGES_REQUESTED"
            };
            marked_review(1, reviewer, state, verdict, OLD, Some(HEAD))
        };
        let check = |reviews: &[PrReviewSummary], agents: &[AgentRecord]| {
            verify_review_integrity(HEAD, &eval, reviews, agents, DEFAULT_OWNER_LOGIN, &apps())
        };

        // An agent that is not on the roster.
        let mut ghost = stale(&ferris, ReviewVerdict::Approved);
        ghost.body = ghost.body.replace("\"ferris\"", "\"ghost\"");
        assert_eq!(
            check(&[ghost], &agents),
            Err(PolicyRefusal::UnknownOrInactiveAgent {
                agent: "ghost".into()
            })
        );

        // The wrong role for the named agent.
        let mut wrong_role = stale(&ferris, ReviewVerdict::Approved);
        wrong_role.body = wrong_role.body.replace("\"lead\"", "\"lab_manager\"");
        assert_eq!(
            check(&[wrong_role], &agents),
            Err(PolicyRefusal::UnknownOrInactiveAgent {
                agent: "ferris".into()
            })
        );

        // A co-author reviewing their own pull request.
        assert_eq!(
            check(&[stale(&felicia, ReviewVerdict::Approved)], &agents),
            Err(PolicyRefusal::SelfReviewForbidden {
                agent: "felicia".into()
            })
        );

        // An agent below the required tier.
        assert!(
            matches!(
                check(&[stale(&kacey, ReviewVerdict::Approved)], &agents),
                Err(PolicyRefusal::InsufficientRole { .. })
            ),
            "{:?}",
            check(&[stale(&kacey, ReviewVerdict::Approved)], &agents)
        );

        // A non-approving verdict, even though GitHub reports `APPROVED`.
        let contradictory = marked_review(
            1,
            &ferris,
            "APPROVED",
            ReviewVerdict::ChangesRequested,
            OLD,
            Some(HEAD),
        );
        assert_eq!(check(&[contradictory], &agents), Err(missing()));

        // A deactivated agent.
        agents[1].status = AgentStatus::Retired;
        assert_eq!(
            check(&[stale(&ferris, ReviewVerdict::Approved)], &agents),
            Err(PolicyRefusal::UnknownOrInactiveAgent {
                agent: "ferris".into()
            })
        );
    }

    // ---- reviewer logins: markers speak for an agent only from the Reviewer App ----------

    /// `review`, written by `login` instead of the Reviewer App.
    fn written_by(mut review: PrReviewSummary, login: &str) -> PrReviewSummary {
        review.author_login = login.into();
        review.author_id = id_of(login);
        review
    }

    /// A pull request co-authored by the lead `ferris`, so it needs a lab manager (`jarvis`).
    fn lab_manager_eval(agents: &[AgentRecord]) -> PrPolicyEvaluation {
        let eval = evaluate_pr_policy(
            "ferroloop",
            &[PrCommitSummary {
                parent_count: 1,
                sha: HEAD.into(),
                author_login: Some("artificially-human".into()),
                message: "feat: item\n\nCo-authored-by: Ferris <ferris@artificialhumanity.io>"
                    .into(),
            }],
            &["crates/core/src/lib.rs".into()],
            &[],
            agents,
            DEFAULT_OWNER_LOGIN,
        );
        assert_eq!(eval.required_tier, RequiredTier::LabManager);
        eval
    }

    fn approval_by_tier(agents: &[AgentRecord], lab_manager: bool, id: u64) -> PrReviewSummary {
        let reviewer = if lab_manager { &agents[0] } else { &agents[1] };
        marked_review(
            id,
            reviewer,
            "APPROVED",
            ReviewVerdict::Approved,
            HEAD,
            Some(HEAD),
        )
    }

    /// `review`, with its author's user id replaced by `id`.
    fn with_id(mut review: PrReviewSummary, id: Option<u64>) -> PrReviewSummary {
        review.author_id = id;
        review
    }

    #[test]
    fn an_agent_approval_counts_only_from_a_reviewer_app_id() {
        let agents = sample_roster();
        for lab_manager in [false, true] {
            let eval = if lab_manager {
                lab_manager_eval(&agents)
            } else {
                integrity_eval(&agents)
            };
            let who = if lab_manager { "jarvis" } else { "ferris" };
            let approval = approval_by_tier(&agents, lab_manager, 1);
            let merge = |review: PrReviewSummary, set: &ReviewerApps| {
                verify_merge_approvals(HEAD, &eval, &[review], &agents, DEFAULT_OWNER_LOGIN, set)
            };
            let integrity = |review: PrReviewSummary, set: &ReviewerApps| {
                verify_review_integrity(HEAD, &eval, &[review], &agents, DEFAULT_OWNER_LOGIN, set)
            };

            // The same valid marker: counted from the App, ignored from anyone else.
            assert_eq!(
                merge(approval.clone(), &apps()),
                Ok(who.to_string()),
                "lab_manager={lab_manager}"
            );
            for outsider in [
                "mallory",
                "lmcfarlin-fan",
                "ferroloop-test",
                "ferroloop-test[bot]x",
            ] {
                assert_eq!(
                    merge(written_by(approval.clone(), outsider), &apps()),
                    Err(missing()),
                    "{outsider} lab_manager={lab_manager}"
                );
            }
            // The default set matches the App's user id whatever the login, so a renamed App
            // still counts.
            let renamed = with_id(
                written_by(approval.clone(), "renamed-app[bot]"),
                Some(APP_ID),
            );
            assert_eq!(merge(renamed, &apps()), Ok(who.to_string()));
            // The App's login, or a login it used before, from another account does not count:
            // GitHub frees an App's old slug, so anyone can register an App under it.
            for lookalike in [APP_LOGIN, "FerroLoop[BOT]", "ferroloop-test[bot]"] {
                for id in [None, Some(APP_ID + 1)] {
                    let forged = with_id(written_by(approval.clone(), lookalike), id);
                    assert_eq!(
                        merge(forged.clone(), &apps()),
                        Err(missing()),
                        "{lookalike} {id:?} lab_manager={lab_manager}"
                    );
                    // Integrity ignores it, so it cannot make `--require-approval` pass.
                    assert_eq!(integrity(forged.clone(), &apps()), Ok(()));
                    let mut bad = forged;
                    bad.body = "lgtm".into();
                    assert_eq!(integrity(bad.clone(), &apps()), Ok(()));
                    // From the App's id the same marker-less approval is refused.
                    assert_eq!(
                        integrity(with_id(bad, Some(APP_ID)), &apps()),
                        Err(missing())
                    );
                }
            }
            // A configured id list replaces the default, and may name several ids.
            let custom = ReviewerApps {
                ids: vec![7, 8],
                logins: Vec::new(),
            };
            assert_eq!(
                merge(with_id(approval.clone(), Some(8)), &custom),
                Ok(who.to_string())
            );
            assert_eq!(
                merge(approval.clone(), &custom),
                Err(missing()),
                "the default id is not allowed once the list is replaced"
            );
            // An empty set means no agent approval counts at all.
            assert_eq!(
                merge(approval.clone(), &ReviewerApps::none()),
                Err(missing())
            );
        }
    }

    #[test]
    fn a_review_summary_without_an_author_id_still_deserializes() {
        let review: PrReviewSummary = serde_json::from_str(
            r#"{"id":1,"author_login":"x","state":"APPROVED","body":"","commit_id":null}"#,
        )
        .unwrap();
        assert_eq!(review.author_id, None);
    }

    #[test]
    fn a_configured_login_matches_without_case_and_is_the_only_match_without_an_id() {
        let agents = sample_roster();
        for lab_manager in [false, true] {
            let eval = if lab_manager {
                lab_manager_eval(&agents)
            } else {
                integrity_eval(&agents)
            };
            let who = if lab_manager { "jarvis" } else { "ferris" };
            let approval = approval_by_tier(&agents, lab_manager, 1);
            let merge = |review: PrReviewSummary, set: &ReviewerApps| {
                verify_merge_approvals(HEAD, &eval, &[review], &agents, DEFAULT_OWNER_LOGIN, set)
            };

            // A review that carries no user id matches only through `logins`.
            let no_id = with_id(approval.clone(), None);
            assert_eq!(merge(no_id.clone(), &apps()), Err(missing()));
            assert_eq!(
                merge(no_id.clone(), &by_logins(&[APP_LOGIN])),
                Ok(who.to_string())
            );
            // An empty login, as GitHub reports for a deleted account, is never a reviewer.
            assert_eq!(
                merge(written_by(approval.clone(), ""), &by_logins(&[""])),
                Err(missing())
            );
            // The login match trims and ignores case.
            assert_eq!(
                merge(
                    written_by(approval.clone(), " FerroLoop[BOT] "),
                    &by_logins(&[APP_LOGIN])
                ),
                Ok(who.to_string())
            );
            assert_eq!(
                merge(no_id.clone(), &by_logins(&["FERROLOOP[Bot]"])),
                Ok(who.to_string())
            );
            // A configured login list replaces the default, and may name several logins.
            assert_eq!(
                merge(
                    written_by(approval.clone(), "other-app[bot]"),
                    &by_logins(&["other-app[bot]"])
                ),
                Ok(who.to_string())
            );
            assert_eq!(
                merge(approval.clone(), &by_logins(&["other-app[bot]"])),
                Err(missing()),
                "the default id is not allowed once only logins are configured"
            );
            assert_eq!(
                merge(
                    written_by(approval.clone(), "second[bot]"),
                    &by_logins(&["first[bot]", "second[bot]"])
                ),
                Ok(who.to_string())
            );
            // Ids and logins together: either one matches.
            let both = ReviewerApps {
                ids: vec![APP_ID],
                logins: vec!["other-app[bot]".into()],
            };
            assert_eq!(merge(approval.clone(), &both), Ok(who.to_string()));
            assert_eq!(
                merge(written_by(approval.clone(), "other-app[bot]"), &both),
                Ok(who.to_string())
            );
            assert_eq!(
                merge(written_by(approval.clone(), "mallory"), &both),
                Err(missing())
            );
        }
    }

    #[test]
    fn an_outsider_approval_does_not_replace_the_agent_review_that_is_missing() {
        let agents = sample_roster();
        let eval = integrity_eval(&agents);
        // The App's `felicia` approval is a self-review and does not count; `mallory` posts a
        // perfect `ferris` approval beside it.
        let forged = written_by(approval_by_tier(&agents, false, 2), "mallory");
        let felicia = marked_review(
            1,
            &agents[2],
            "APPROVED",
            ReviewVerdict::Approved,
            HEAD,
            Some(HEAD),
        );
        assert_eq!(
            verify_merge_approvals(
                HEAD,
                &eval,
                &[felicia, forged],
                &agents,
                DEFAULT_OWNER_LOGIN,
                &apps()
            ),
            Err(missing())
        );
    }

    #[test]
    fn a_rejection_from_any_login_still_blocks_and_an_outsider_cannot_lift_one() {
        let agents = sample_roster();
        let eval = integrity_eval(&agents);
        let merge = |reviews: &[PrReviewSummary]| {
            verify_merge_approvals(HEAD, &eval, reviews, &agents, DEFAULT_OWNER_LOGIN, &apps())
        };
        let ferris = &agents[1];
        let jarvis = &agents[0];
        let changes = |id: u64, who: &AgentRecord| {
            marked_review(
                id,
                who,
                "CHANGES_REQUESTED",
                ReviewVerdict::ChangesRequested,
                HEAD,
                Some(HEAD),
            )
        };
        let dismissed = |id: u64, who: &AgentRecord| {
            marked_review(
                id,
                who,
                "DISMISSED",
                ReviewVerdict::ChangesRequested,
                HEAD,
                Some(HEAD),
            )
        };
        let approval = approval_by_tier(&agents, false, 1);
        assert_eq!(merge(std::slice::from_ref(&approval)), Ok("ferris".into()));

        // A rejection that names an authorized agent blocks, written by an outsider too.
        assert_eq!(
            merge(&[approval.clone(), written_by(changes(2, ferris), "mallory")]),
            Err(missing())
        );
        assert_eq!(
            merge(&[approval.clone(), written_by(changes(2, jarvis), "mallory")]),
            Err(missing())
        );

        // An outsider cannot lift the App's rejection with a DISMISSED review or an approval
        // that names the same agent: those do not fold under the agent. Another agent's App
        // approval is not enough while the rejection stands.
        let jarvis_approval = approval_by_tier(&agents, true, 3);
        for lifter in [
            written_by(dismissed(4, ferris), "mallory"),
            written_by(approval_by_tier(&agents, false, 4), "mallory"),
        ] {
            assert_eq!(
                merge(&[changes(2, ferris), jarvis_approval.clone(), lifter]),
                Err(missing())
            );
        }
        // The App's own later approval does lift it, as before.
        assert_eq!(
            merge(&[changes(2, ferris), approval_by_tier(&agents, false, 5)]),
            Ok("ferris".into())
        );
    }

    #[test]
    fn the_owner_is_matched_by_login_whatever_the_reviewer_apps() {
        let agents = sample_roster();
        for eval in [integrity_eval(&agents), lab_manager_eval(&agents)] {
            let owner_approval = PrReviewSummary {
                id: 1,
                author_login: DEFAULT_OWNER_LOGIN.into(),
                author_id: None,
                state: "APPROVED".into(),
                body: String::new(),
                commit_id: Some(HEAD.into()),
            };
            for set in [apps(), ReviewerApps::none(), by_logins(&[APP_LOGIN])] {
                assert_eq!(
                    verify_merge_approvals(
                        HEAD,
                        &eval,
                        std::slice::from_ref(&owner_approval),
                        &agents,
                        DEFAULT_OWNER_LOGIN,
                        &set
                    ),
                    Ok(DEFAULT_OWNER_LOGIN.to_string())
                );
                assert_eq!(
                    verify_review_integrity(
                        HEAD,
                        &eval,
                        std::slice::from_ref(&owner_approval),
                        &agents,
                        DEFAULT_OWNER_LOGIN,
                        &set
                    ),
                    Ok(())
                );
            }
        }
    }

    #[test]
    fn integrity_ignores_a_marker_less_approval_from_an_outsider_but_not_from_the_app() {
        let agents = sample_roster();
        let eval = integrity_eval(&agents);
        let check = |review: &PrReviewSummary, set: &ReviewerApps| {
            verify_review_integrity(
                HEAD,
                &eval,
                std::slice::from_ref(review),
                &agents,
                DEFAULT_OWNER_LOGIN,
                set,
            )
        };
        let bare = |login: &str, body: &str| PrReviewSummary {
            id: 7,
            author_login: login.into(),
            author_id: id_of(login),
            state: "APPROVED".into(),
            body: body.into(),
            commit_id: Some(HEAD.into()),
        };

        // An outsider can neither pass nor stop `verify-ci`, whatever the body says.
        for body in ["lgtm", "<!-- fl-review: {not json} -->"] {
            assert_eq!(check(&bare("mallory", body), &apps()), Ok(()));
            assert_eq!(check(&bare(APP_LOGIN, body), &apps()), Err(missing()));
            // The same account is an outsider under another list, and the App is not.
            assert_eq!(
                check(&bare("mallory", body), &by_logins(&["other[bot]"])),
                Ok(())
            );
            assert_eq!(
                check(&bare("mallory", body), &by_logins(&["MALLORY"])),
                Err(missing())
            );
            assert_eq!(
                check(&bare(APP_LOGIN, body), &by_logins(&["other[bot]"])),
                Ok(())
            );
            assert_eq!(check(&bare(APP_LOGIN, body), &ReviewerApps::none()), Ok(()));
        }
        // A marker from an outsider is ignored, even one that fails every other check.
        let mut ghost = written_by(approval_by_tier(&agents, false, 8), "mallory");
        ghost.body = ghost.body.replace("\"ferris\"", "\"ghost\"");
        assert_eq!(check(&ghost, &apps()), Ok(()));
        // The same marker from the App is refused.
        let ghost = written_by(ghost, APP_LOGIN);
        assert_eq!(
            check(&ghost, &apps()),
            Err(PolicyRefusal::UnknownOrInactiveAgent {
                agent: "ghost".into()
            })
        );
        // An outsider's approval does not make a `--require-approval` run pass either.
        let forged = written_by(approval_by_tier(&agents, false, 9), "mallory");
        assert_eq!(
            verify_review_integrity(
                HEAD,
                &eval,
                std::slice::from_ref(&forged),
                &agents,
                DEFAULT_OWNER_LOGIN,
                &apps()
            )
            .and_then(|()| verify_merge_approvals(
                HEAD,
                &eval,
                std::slice::from_ref(&forged),
                &agents,
                DEFAULT_OWNER_LOGIN,
                &apps()
            )),
            Err(missing())
        );
    }

    #[test]
    fn integrity_from_a_reviewer_login_keeps_every_refusal_and_the_head_check_last() {
        let agents = sample_roster();
        let (ferris, felicia) = (&agents[1], &agents[2]);
        let eval = integrity_eval(&agents);
        let set = by_logins(&["custom-app[bot]"]);
        let check = |review: PrReviewSummary| {
            verify_review_integrity(
                HEAD,
                &eval,
                &[written_by(review, "Custom-App[bot]")],
                &agents,
                DEFAULT_OWNER_LOGIN,
                &set,
            )
        };
        let marked = |reviewer: &AgentRecord, verdict: ReviewVerdict, marker_head: &str| {
            marked_review(1, reviewer, "APPROVED", verdict, marker_head, Some(HEAD))
        };

        // Each refusal holds for a custom login, on the head and for a superseded marker.
        for marker_head in [HEAD, OLD] {
            let mut ghost = marked(ferris, ReviewVerdict::Approved, marker_head);
            ghost.body = ghost.body.replace("\"ferris\"", "\"ghost\"");
            assert_eq!(
                check(ghost),
                Err(PolicyRefusal::UnknownOrInactiveAgent {
                    agent: "ghost".into()
                })
            );
            assert_eq!(
                check(marked(felicia, ReviewVerdict::Approved, marker_head)),
                Err(PolicyRefusal::SelfReviewForbidden {
                    agent: "felicia".into()
                })
            );
            assert_eq!(
                check(marked(ferris, ReviewVerdict::ChangesRequested, marker_head)),
                Err(missing())
            );
        }
        // A bad marker on a review that is not on the head is not checked; a superseded valid
        // one passes (the head comparison escapes nothing else).
        let mut elsewhere = marked(ferris, ReviewVerdict::Approved, HEAD);
        elsewhere.commit_id = Some("other-sha".into());
        elsewhere.body = "no marker".into();
        assert_eq!(check(elsewhere), Ok(()));
        assert_eq!(check(marked(ferris, ReviewVerdict::Approved, OLD)), Ok(()));
        assert_eq!(check(marked(ferris, ReviewVerdict::Approved, HEAD)), Ok(()));
    }

    // ----- Director model (slice 1) -----

    fn area(key: &str, parent: Option<&str>) -> crate::agent::AreaRecord {
        crate::agent::AreaRecord {
            area_key: key.into(),
            name: key.into(),
            path: None,
            parent: parent.map(str::to_string),
            purpose: "p".into(),
            updated_at: At::from_unix_millis(1),
            by: "owner".into(),
        }
    }

    fn by(names: &[&str]) -> Vec<PrCommitSummary> {
        names
            .iter()
            .enumerate()
            .map(|(i, name)| {
                commit(
                    &format!("sha{i}"),
                    Some("machine"),
                    &format!("feat\n\nCo-authored-by: {name} <{name}@artificialhumanity.io>"),
                )
            })
            .collect()
    }

    const WS: &str = "artificial-humanity";

    /// The Owner's Director setting with the model on.
    fn opt_in(ws: Option<&str>) -> DirectorSetting {
        DirectorSetting {
            director_model: DirectorModel::Enabled,
            workspace_node: ws.map(str::to_string),
        }
    }

    /// The setting with the model off (the stored default, or an explicit `disabled`).
    fn opt_out(ws: Option<&str>) -> DirectorSetting {
        DirectorSetting {
            director_model: DirectorModel::Disabled,
            workspace_node: ws.map(str::to_string),
        }
    }

    /// Workspace (Jarvis, WsDir) > a (ADir1, ADir2) > b (BDir), c; members in a and b.
    fn director_roster() -> Vec<AgentRecord> {
        vec![
            make_agent(1, "Jarvis", WS, AgentRole::LabManager, &[]),
            make_agent(2, "WsDir", WS, AgentRole::Director, &[]),
            make_agent(3, "ADir1", "a", AgentRole::Director, &[]),
            make_agent(4, "ADir2", "a", AgentRole::Director, &[]),
            make_agent(5, "BDir", "b", AgentRole::Director, &[]),
            make_agent(6, "EngA", "a", AgentRole::Tester, &[]),
            make_agent(7, "EngB", "b", AgentRole::Tester, &[]),
        ]
    }

    fn director_tree(agents: &[AgentRecord]) -> DirectorTree {
        DirectorTree::new(
            agents,
            vec![
                area(WS, None),
                area("a", None),
                area("b", Some("a")),
                area("c", Some("a")),
            ],
            &opt_in(Some(WS)),
        )
    }

    fn eval_in(project: &str, authors: &[&str], files: &[&str]) -> PrPolicyEvaluation {
        let agents = director_roster();
        let files: Vec<String> = files.iter().map(|f| (*f).to_string()).collect();
        evaluate_pr_policy_in_tree(
            project,
            &by(authors),
            &files,
            &[],
            &agents,
            &director_tree(&agents),
            DEFAULT_OWNER_LOGIN,
        )
    }

    fn director_tier(area: &str, eligible: &[&str]) -> RequiredTier {
        RequiredTier::Director {
            area: area.into(),
            eligible: eligible.iter().map(|n| (*n).to_string()).collect(),
        }
    }

    fn can_approve(eval: &PrPolicyEvaluation, name: &str) -> bool {
        let agents = director_roster();
        let agent = agents.iter().find(|a| a.name_key == name).unwrap();
        check_agent_review_eligibility(eval, agent).is_ok()
    }

    #[test]
    fn director_peers_may_review_each_other() {
        let eval = eval_in("a", &["ADir1"], &["src/x.rs"]);
        assert_eq!(
            eval.required_tier,
            director_tier("a", &["adir2", "jarvis", "wsdir"])
        );
        assert_eq!(eval.target_reviewer, "adir2");
        assert!(can_approve(&eval, "adir2"));
        assert_eq!(
            authorize_agent_action(&eval, &director_roster()[2]),
            Err(PolicyRefusal::SelfReviewForbidden {
                agent: "adir1".into()
            })
        );
    }

    #[test]
    fn director_tier_rejects_registry_labels_at_review_and_merge() {
        let agents = director_roster();
        let (author, peer) = (&agents[2], &agents[3]);
        let eval = eval_in("a", &["ADir1"], &["src/x.rs"]);

        // The peer is eligible. Registry assignment alone is the evidence available from
        // a legacy caller label. The author-owned merge path also takes such a label.
        assert_eq!(check_agent_review_eligibility(&eval, peer), Ok(()));
        for action in [
            authorize_agent_action(&eval, peer),
            authorize_agent_merge(&eval, peer),
            authorize_agent_merge(&eval, author),
        ] {
            assert_eq!(
                action,
                Err(PolicyRefusal::AuthenticatedDirectorCallerRequired)
            );
        }
        assert_eq!(
            authorize_agent_action(&eval, author),
            Err(PolicyRefusal::SelfReviewForbidden {
                agent: "adir1".into()
            })
        );
    }

    #[test]
    fn director_governance_requires_a_verified_merge_caller_when_owner_review_is_required() {
        let agents = [make_agent(1, "EngA", "a", AgentRole::Tester, &[])];
        let tree = DirectorTree::new(&agents, vec![area("a", None)], &opt_in(None));
        let commits = by(&["EngA"]);
        let owner = current_owner_approval(1);
        let stale = PrReviewSummary {
            commit_id: Some(OLD.into()),
            ..owner.clone()
        };

        // Owner review follows either from a protected path or from no eligible reviewer.
        for path in [".github/workflows/ci.yml", "src/a.rs"] {
            let files = [path.to_owned()];
            let legacy =
                evaluate_pr_policy("a", &commits, &files, &[], &agents, DEFAULT_OWNER_LOGIN);
            let director = evaluate_pr_policy_in_tree(
                "a",
                &commits,
                &files,
                &[],
                &agents,
                &tree,
                DEFAULT_OWNER_LOGIN,
            );
            for eval in [&legacy, &director] {
                assert_eq!(eval.required_tier, RequiredTier::Owner, "{path}");
                assert_eq!(
                    verify_ci_requiring_approval(eval, std::slice::from_ref(&stale), &agents),
                    Err(missing()),
                    "{path}"
                );
                assert_eq!(
                    verify_ci_requiring_approval(eval, std::slice::from_ref(&owner), &agents),
                    Ok(DEFAULT_OWNER_LOGIN.into()),
                    "{path}"
                );
            }
            assert_eq!(authorize_agent_merge(&legacy, &agents[0]), Ok(()), "{path}");
            assert_eq!(
                authorize_agent_merge(&director, &agents[0]),
                Err(PolicyRefusal::AuthenticatedDirectorCallerRequired),
                "{path}"
            );
        }
    }

    #[test]
    fn a_decoded_policy_summary_cannot_supply_enforcement_provenance() {
        let agents = sample_roster();
        let eval = integrity_eval(&agents);
        let reviewer = &agents[1];
        let owner = current_owner_approval(1);
        let reviews = [owner];
        assert_eq!(authorize_agent_action(&eval, reviewer), Ok(()));
        assert_eq!(
            verify_ci_requiring_approval(&eval, &reviews, &agents),
            Ok(DEFAULT_OWNER_LOGIN.into())
        );
        let mut wire = serde_json::to_value(eval).unwrap();
        assert!(wire.get("source").is_none());
        wire["source"] = serde_json::json!("legacy");
        let decoded: PrPolicyEvaluation = serde_json::from_value(wire).unwrap();
        for result in [
            authorize_agent_action(&decoded, reviewer),
            authorize_agent_merge(&decoded, reviewer),
            verify_review_integrity(
                HEAD,
                &decoded,
                &reviews,
                &agents,
                DEFAULT_OWNER_LOGIN,
                &apps(),
            ),
        ] {
            assert_eq!(result, Err(PolicyRefusal::PrPolicyEvaluationRequired));
        }
        assert_eq!(
            verify_merge_approvals(
                HEAD,
                &decoded,
                &reviews,
                &agents,
                DEFAULT_OWNER_LOGIN,
                &apps()
            ),
            Err(PolicyRefusal::PrPolicyEvaluationRequired)
        );
    }

    #[test]
    fn director_tier_disregards_app_markers_and_accepts_only_a_current_owner_approval() {
        let agents = director_roster();
        let eval = eval_in("a", &["ADir1"], &["src/x.rs"]);
        let app = marked_review(
            1,
            &agents[3],
            "APPROVED",
            ReviewVerdict::Approved,
            HEAD,
            Some(HEAD),
        );
        let app_changes = marked_review(
            3,
            &agents[1],
            "CHANGES_REQUESTED",
            ReviewVerdict::ChangesRequested,
            HEAD,
            Some(HEAD),
        );
        let owner = current_owner_approval(2);
        assert_eq!(
            verify_ci_requiring_approval(&eval, std::slice::from_ref(&app), &agents),
            Err(missing())
        );
        for commit_id in [None, Some(OLD.into())] {
            let stale = PrReviewSummary {
                commit_id,
                ..owner.clone()
            };
            assert_eq!(
                verify_ci_requiring_approval(&eval, &[app.clone(), stale], &agents),
                Err(missing())
            );
        }
        let outside = PrReviewSummary {
            author_login: "another-maintainer".into(),
            ..owner.clone()
        };
        assert_eq!(
            verify_ci_requiring_approval(&eval, &[app.clone(), outside], &agents),
            Err(missing())
        );
        let dismissal = PrReviewSummary {
            id: 4,
            state: "DISMISSED".into(),
            ..owner.clone()
        };
        let mut reviews = vec![app, owner, app_changes];
        assert_eq!(
            verify_ci_requiring_approval(&eval, &reviews, &agents),
            Ok(DEFAULT_OWNER_LOGIN.into())
        );
        reviews.push(dismissal);
        assert_eq!(
            verify_ci_requiring_approval(&eval, &reviews, &agents),
            Err(missing())
        );
    }

    #[test]
    fn a_lower_director_never_reviews_a_higher_directors_request() {
        // In a's own project and in its child b alike, b's Director is below the author.
        for project in ["a", "b"] {
            let eval = eval_in(project, &["ADir1"], &["src/x.rs"]);
            assert_eq!(
                eval.required_tier,
                director_tier("a", &["adir2", "jarvis", "wsdir"]),
                "{project}"
            );
            assert!(!can_approve(&eval, "bdir"), "{project}");
            assert!(matches!(
                authorize_agent_action(&eval, &director_roster()[4]),
                Err(PolicyRefusal::InsufficientRole { .. })
            ));
        }
        // A member PR in a: b's Director (a descendant level) is never eligible.
        let eval = eval_in("a", &["EngA"], &["src/x.rs"]);
        assert_eq!(
            eval.required_tier,
            director_tier("a", &["adir1", "adir2", "jarvis", "wsdir"])
        );
        assert!(!can_approve(&eval, "bdir"));
    }

    #[test]
    fn an_ancestor_director_may_approve_directly() {
        let eval = eval_in("b", &["EngB"], &["src/x.rs"]);
        assert_eq!(
            eval.required_tier,
            director_tier("b", &["bdir", "adir1", "adir2", "jarvis", "wsdir"])
        );
        assert_eq!(eval.target_reviewer, "bdir");
        for name in ["bdir", "adir1", "jarvis", "wsdir"] {
            assert!(can_approve(&eval, name), "{name}");
        }
        assert!(!can_approve(&eval, "enga"));
        // c has no Director of its own: a's Directors cover it.
        let eval = eval_in("c", &["EngA"], &["src/x.rs"]);
        assert_eq!(
            eval.required_tier,
            director_tier("a", &["adir1", "adir2", "jarvis", "wsdir"])
        );
    }

    #[test]
    fn co_authors_are_excluded_and_the_chain_climbs() {
        let eval = eval_in("b", &["EngB", "BDir"], &["src/x.rs"]);
        assert_eq!(
            eval.required_tier,
            director_tier("a", &["adir1", "adir2", "jarvis", "wsdir"])
        );
        assert!(
            eval.escalation_reasons
                .iter()
                .any(|r| r.contains("no active non-co-author director at `b`")),
            "{eval:?}"
        );
        assert!(!can_approve(&eval, "bdir"));
    }

    #[test]
    fn the_owner_is_the_fallback_after_the_workspace() {
        let eval = eval_in(WS, &["Jarvis", "WsDir"], &["src/x.rs"]);
        assert_eq!(eval.required_tier, RequiredTier::Owner);
        assert_eq!(eval.target_reviewer, DEFAULT_OWNER_LOGIN);
        // A Workspace Director's peer reviews it while one is left.
        let eval = eval_in(WS, &["WsDir"], &["src/x.rs"]);
        assert_eq!(eval.required_tier, director_tier(WS, &["jarvis"]));
        // Protected paths still need the Owner.
        let eval = eval_in("b", &["EngB"], &[".agents/AGENTS.md"]);
        assert_eq!(eval.required_tier, RequiredTier::Owner);
        assert!(!can_approve(&eval, "jarvis"));
    }

    #[test]
    fn a_broken_area_tree_fails_closed_to_the_owner() {
        let agents = director_roster();
        let tree = DirectorTree::new(
            &agents,
            vec![area("a", Some("b")), area("b", Some("a"))],
            &opt_in(Some(WS)),
        );
        let eval = evaluate_pr_policy_in_tree(
            "b",
            &by(&["EngB"]),
            &["src/x.rs".into()],
            &[],
            &agents,
            &tree,
            DEFAULT_OWNER_LOGIN,
        );
        assert_eq!(eval.required_tier, RequiredTier::Owner);
        assert!(eval.escalation_reasons[0].contains("area tree is broken"));
    }

    #[test]
    fn legacy_roles_join_the_tree_once_it_is_in_use() {
        // The Owner opt-in turns the model on with no `director` agent: Ferris (lead) directs
        // ferroloop, Jarvis (lab_manager) the Workspace.
        let agents = sample_roster();
        let tree = DirectorTree::new(
            &agents,
            vec![
                area(WS, None),
                area("ferroloop", None),
                area("sub", Some("ferroloop")),
            ],
            &opt_in(None),
        );
        let eval = evaluate_pr_policy_in_tree(
            "sub",
            &by(&["Felicia"]),
            &["src/x.rs".into()],
            &[],
            &agents,
            &tree,
            DEFAULT_OWNER_LOGIN,
        );
        assert_eq!(
            eval.required_tier,
            director_tier("ferroloop", &["ferris", "jarvis"])
        );
        assert!(check_agent_review_eligibility(&eval, &agents[1]).is_ok());
        assert!(check_agent_review_eligibility(&eval, &agents[0]).is_ok());
        assert!(check_agent_review_eligibility(&eval, &agents[4]).is_err());
    }

    /// The legacy scenarios: the existing fixtures' rosters, commits and files.
    /// Roster, project, commits and changed files of one legacy scenario.
    type Scenario = (
        Vec<AgentRecord>,
        &'static str,
        Vec<PrCommitSummary>,
        Vec<String>,
    );

    fn legacy_scenarios() -> Vec<Scenario> {
        let mut with_wesley = sample_roster();
        with_wesley.push(make_agent(6, "Wesley", "website", AgentRole::Lead, &[]));
        let mut extra_area_lead = sample_roster();
        extra_area_lead.push(make_agent(
            7,
            "Kayla",
            "kaggle",
            AgentRole::Lead,
            &["prosodia"],
        ));
        let mut retired_lm = sample_roster();
        retired_lm[0].status = AgentStatus::Retired;
        let mut custom = sample_roster();
        custom.push(make_agent(
            8,
            "Cass",
            "ferroloop",
            AgentRole::Custom("x".into()),
            &[],
        ));
        let src = vec!["src/a.rs".to_string()];
        let rosters = [
            sample_roster(),
            with_wesley,
            extra_area_lead,
            retired_lm,
            custom,
        ];
        let commit_sets = vec![
            by(&["Felicia"]),
            by(&["Felicia", "Ferris"]),
            by(&["Jarvis"]),
            by(&["Ferris"]),
            by(&["Sonya"]),
            by(&["Wesley"]),
            by(&["Kayla"]),
            by(&["Cass"]),
            by(&["Kacey", "Felicia"]),
            by(&["Nobody"]),
            vec![commit("bare", Some("machine"), "fix: no trailer")],
            vec![commit("own", Some(DEFAULT_OWNER_LOGIN), "owner work")],
            vec![
                commit("e135141", Some("machine"), WESLEY_TRAILER),
                merge_commit("edb5e67", Some("machine"), PROMOTION_MERGE_MESSAGE),
            ],
            vec![merge_commit(
                "edb5e67",
                Some("machine"),
                PROMOTION_MERGE_MESSAGE,
            )],
            Vec::new(),
        ];
        let mut out = Vec::new();
        for roster in &rosters {
            for project in ["ferroloop", "prosodia", "website", "ai-lab-amd", "sonora"] {
                for commits in &commit_sets {
                    for files in [src.clone(), vec![".github/workflows/ci.yml".to_string()]] {
                        out.push((roster.clone(), project, commits.clone(), files));
                    }
                }
            }
        }
        out
    }

    /// Areas for the legacy scenarios, with parent links: links alone never turn the model on.
    fn linked_legacy_areas() -> Vec<crate::agent::AreaRecord> {
        vec![
            area(WS, None),
            area("ai-lab-amd", None),
            area("ferroloop", None),
            area("prosodia", Some("ferroloop")),
            area("sonora", Some("prosodia")),
            area("website", Some("ai-lab-amd")),
        ]
    }

    /// The gate, not the legacy rule: with the opt-in off, a `director` registration and parent
    /// links change nothing, so the tree-aware evaluation equals the legacy one for every legacy
    /// scenario. `legacy_tiers_hold_with_the_opt_in_off` pins the legacy tiers themselves.
    #[test]
    fn with_the_opt_in_off_the_tree_is_ignored() {
        let settings = [
            DirectorSetting::default(),
            opt_out(Some(WS)),
            opt_out(Some("ai-lab-amd")),
        ];
        for setting in &settings {
            for (mut agents, project, commits, files) in legacy_scenarios() {
                agents.push(make_agent(
                    20,
                    "Dina",
                    "ferroloop",
                    AgentRole::Director,
                    &[],
                ));
                let tree = DirectorTree::new(&agents, linked_legacy_areas(), setting);
                assert!(!tree.in_use());
                for commits in [commits, by(&["Dina"])] {
                    let legacy =
                        evaluate_pr_policy(project, &commits, &files, &[], &agents, "lmcfarlin");
                    let in_tree = evaluate_pr_policy_in_tree(
                        project,
                        &commits,
                        &files,
                        &[],
                        &agents,
                        &tree,
                        "lmcfarlin",
                    );
                    assert_eq!(legacy, in_tree, "{project} {commits:?}");
                    for caller in &agents {
                        assert_eq!(
                            authorize_agent_action(&legacy, caller),
                            authorize_agent_action(&in_tree, caller)
                        );
                        assert_eq!(
                            authorize_agent_merge(&legacy, caller),
                            authorize_agent_merge(&in_tree, caller)
                        );
                    }
                }
            }
        }
    }

    /// The expected legacy tiers, asserted directly, through the tree-aware entry point with a
    /// `director` registration and parent links but the opt-in off.
    #[test]
    fn legacy_tiers_hold_with_the_opt_in_off() {
        let lead = |p: &str| RequiredTier::Lead { project: p.into() };
        let mut roster = sample_roster();
        roster.push(make_agent(
            20,
            "Dina",
            "ferroloop",
            AgentRole::Director,
            &[],
        ));
        let mut retired_lm = roster.clone();
        retired_lm[0].status = AgentStatus::Retired;
        let src = "src/a.rs";
        let ci = ".github/workflows/ci.yml";
        /// Roster, project, commits, changed file, expected tier, expected target reviewer.
        type Case<'a> = (
            &'a Vec<AgentRecord>,
            &'a str,
            Vec<PrCommitSummary>,
            &'a str,
            RequiredTier,
            &'a str,
        );
        let cases: Vec<Case> = vec![
            (
                &roster,
                "ferroloop",
                by(&["Felicia"]),
                src,
                lead("ferroloop"),
                "ferris",
            ),
            (
                &roster,
                "ferroloop",
                by(&["Felicia", "Ferris"]),
                src,
                RequiredTier::LabManager,
                "jarvis",
            ),
            (
                &roster,
                "ferroloop",
                by(&["Ferris"]),
                src,
                RequiredTier::LabManager,
                "jarvis",
            ),
            (
                &roster,
                "ferroloop",
                by(&["Jarvis"]),
                src,
                RequiredTier::Owner,
                DEFAULT_OWNER_LOGIN,
            ),
            (
                &roster,
                "sonora",
                by(&["Felicia"]),
                src,
                lead("sonora"),
                "sonya",
            ),
            (
                &roster,
                "prosodia",
                by(&["Felicia"]),
                src,
                RequiredTier::LabManager,
                "jarvis",
            ),
            (
                &roster,
                "ferroloop",
                by(&["Felicia"]),
                ci,
                RequiredTier::Owner,
                DEFAULT_OWNER_LOGIN,
            ),
            (
                &roster,
                "ferroloop",
                by(&["Nobody"]),
                src,
                RequiredTier::Owner,
                DEFAULT_OWNER_LOGIN,
            ),
            (
                &roster,
                "ferroloop",
                Vec::new(),
                src,
                RequiredTier::Owner,
                DEFAULT_OWNER_LOGIN,
            ),
            // A `director` is a plain member while the opt-in is off.
            (
                &roster,
                "ferroloop",
                by(&["Dina"]),
                src,
                lead("ferroloop"),
                "ferris",
            ),
            (
                &retired_lm,
                "ferroloop",
                by(&["Ferris"]),
                src,
                RequiredTier::Owner,
                DEFAULT_OWNER_LOGIN,
            ),
            (
                &retired_lm,
                "prosodia",
                by(&["Felicia"]),
                src,
                RequiredTier::Owner,
                DEFAULT_OWNER_LOGIN,
            ),
        ];
        for (agents, project, commits, file, tier, target) in cases {
            let tree = DirectorTree::new(agents, linked_legacy_areas(), &opt_out(Some(WS)));
            let eval = evaluate_pr_policy_in_tree(
                project,
                &commits,
                &[file.to_string()],
                &[],
                agents,
                &tree,
                DEFAULT_OWNER_LOGIN,
            );
            assert_eq!(eval.required_tier, tier, "{project} {commits:?} {file}");
            assert_eq!(eval.target_reviewer, target, "{project} {commits:?} {file}");
        }
        // With the opt-in off, Dina's `director` role grants nothing.
        let tree = DirectorTree::new(&roster, linked_legacy_areas(), &opt_out(Some(WS)));
        let eval = evaluate_pr_policy_in_tree(
            "ferroloop",
            &by(&["Felicia"]),
            &[src.to_string()],
            &[],
            &roster,
            &tree,
            DEFAULT_OWNER_LOGIN,
        );
        assert!(matches!(
            authorize_agent_action(&eval, &roster[5]),
            Err(PolicyRefusal::InsufficientRole { .. })
        ));
        assert!(authorize_agent_action(&eval, &roster[1]).is_ok());
    }

    #[test]
    fn the_opt_in_switches_the_same_registry_to_tree_decisions() {
        let mut roster = sample_roster();
        roster.push(make_agent(
            20,
            "Dina",
            "ferroloop",
            AgentRole::Director,
            &[],
        ));
        let eval = |setting: &DirectorSetting, project: &str, authors: &[&str]| {
            let tree = DirectorTree::new(&roster, linked_legacy_areas(), setting);
            evaluate_pr_policy_in_tree(
                project,
                &by(authors),
                &["src/a.rs".to_string()],
                &[],
                &roster,
                &tree,
                DEFAULT_OWNER_LOGIN,
            )
        };
        // Off: legacy. On: Directors of the area tree (prosodia sits under ferroloop).
        let off = eval(&opt_out(Some(WS)), "prosodia", &["Felicia"]);
        assert_eq!(off.required_tier, RequiredTier::LabManager);
        let on = eval(&opt_in(Some(WS)), "prosodia", &["Felicia"]);
        assert_eq!(
            on.required_tier,
            director_tier("ferroloop", &["dina", "ferris", "jarvis"])
        );
        assert!(check_agent_review_eligibility(&on, &roster[5]).is_ok());
        let off = eval(&opt_out(Some(WS)), "ferroloop", &["Dina"]);
        assert_eq!(
            off.required_tier,
            RequiredTier::Lead {
                project: "ferroloop".into()
            }
        );
        let on = eval(&opt_in(Some(WS)), "ferroloop", &["Dina"]);
        assert_eq!(
            on.required_tier,
            director_tier("ferroloop", &["ferris", "jarvis"])
        );
    }

    /// Workspace (Jarvis, WsDir) > a (ADir1) ; Workspace > x (XDir) > y (YDir) > z (ZDir), and
    /// x > w (WDir).
    fn two_branches() -> (Vec<AgentRecord>, DirectorTree) {
        let agents = vec![
            make_agent(1, "Jarvis", WS, AgentRole::LabManager, &[]),
            make_agent(2, "WsDir", WS, AgentRole::Director, &[]),
            make_agent(3, "ADir1", "a", AgentRole::Director, &[]),
            make_agent(4, "XDir", "x", AgentRole::Director, &[]),
            make_agent(5, "YDir", "y", AgentRole::Director, &[]),
            make_agent(6, "ZDir", "z", AgentRole::Director, &[]),
            make_agent(7, "WDir", "w", AgentRole::Director, &[]),
            make_agent(8, "EngZ", "z", AgentRole::Tester, &[]),
        ];
        let tree = DirectorTree::new(
            &agents,
            vec![
                area(WS, None),
                area("a", None),
                area("x", None),
                area("y", Some("x")),
                area("z", Some("y")),
                area("w", Some("x")),
            ],
            &opt_in(Some(WS)),
        );
        (agents, tree)
    }

    fn eval_branches(project: &str, authors: &[&str]) -> (Vec<AgentRecord>, PrPolicyEvaluation) {
        let (agents, tree) = two_branches();
        let eval = evaluate_pr_policy_in_tree(
            project,
            &by(authors),
            &["src/x.rs".to_string()],
            &[],
            &agents,
            &tree,
            DEFAULT_OWNER_LOGIN,
        );
        (agents, eval)
    }

    #[test]
    fn a_director_filing_under_another_branch_gets_only_common_ancestors() {
        // ADir1 directs `a`; the PR names `z`, deep in the `x` branch. Only the Workspace is
        // common, so z's, y's and x's Directors are not eligible.
        let (agents, eval) = eval_branches("z", &["ADir1"]);
        assert_eq!(eval.required_tier, director_tier(WS, &["jarvis", "wsdir"]));
        for name in ["zdir", "ydir", "xdir"] {
            let caller = agents.iter().find(|a| a.name_key == name).unwrap();
            assert!(
                matches!(
                    authorize_agent_action(&eval, caller),
                    Err(PolicyRefusal::InsufficientRole { .. })
                ),
                "{name}"
            );
        }
        // A member of z with ADir1 as co-author: the same.
        let (_, eval) = eval_branches("z", &["EngZ", "ADir1"]);
        assert_eq!(eval.required_tier, director_tier(WS, &["jarvis", "wsdir"]));
        // Workspace Directors are co-authors too: the Owner.
        let (_, eval) = eval_branches("z", &["ADir1", "Jarvis", "WsDir"]);
        assert_eq!(eval.required_tier, RequiredTier::Owner);
        assert!(
            eval.escalation_reasons
                .iter()
                .any(|r| r.contains("escalating to owner")),
            "{eval:?}"
        );
    }

    #[test]
    fn sibling_directors_meet_at_their_common_parent() {
        // WDir (w, under x) files under z (x > y > z): the common levels are x and the
        // Workspace, so y's and z's Directors are not eligible.
        let (_, eval) = eval_branches("z", &["WDir"]);
        assert_eq!(
            eval.required_tier,
            director_tier("x", &["xdir", "jarvis", "wsdir"])
        );
        // Two co-authoring Directors on one branch: the higher one sets the start.
        let (_, eval) = eval_branches("z", &["ZDir", "YDir"]);
        assert_eq!(
            eval.required_tier,
            director_tier("x", &["xdir", "jarvis", "wsdir"])
        );
        // A member PR in z still starts at z.
        let (_, eval) = eval_branches("z", &["EngZ"]);
        assert_eq!(
            eval.required_tier,
            director_tier("z", &["zdir", "ydir", "xdir", "jarvis", "wsdir"])
        );
    }

    #[test]
    fn required_tier_json_round_trips_including_the_old_variants() {
        let cases = [
            (
                r#"{"tier":"lead","project":"ferroloop"}"#,
                RequiredTier::Lead {
                    project: "ferroloop".into(),
                },
            ),
            (r#"{"tier":"lab_manager"}"#, RequiredTier::LabManager),
            (r#"{"tier":"owner"}"#, RequiredTier::Owner),
            (
                r#"{"tier":"director","area":"a","eligible":["adir2","jarvis"]}"#,
                director_tier("a", &["adir2", "jarvis"]),
            ),
        ];
        for (json, tier) in cases {
            assert_eq!(serde_json::to_string(&tier).unwrap(), json);
            assert_eq!(serde_json::from_str::<RequiredTier>(json).unwrap(), tier);
        }
        assert_eq!(director_tier("a", &[]).to_string(), "director(a)");
    }
}
