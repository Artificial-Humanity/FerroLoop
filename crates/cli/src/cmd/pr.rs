//! `fl github pr` subcommands, Reviewer App brokering, and FerroWire routing (GitHub hierarchy spec §3).

use crate::config;
use crate::ctx::Ctx;
use anyhow::{Context, Result, bail};
use clap::{ArgGroup, Subcommand};
use fl_core::agent::{AgentRecord, AgentStatus};
use fl_core::authority::DirectorTree;
use fl_core::ferrowire::{MessageKind, MessageUrgency, SendWireArgs, WireAddress};
use fl_core::ids::AgentId;
use fl_core::pr_policy::{
    DEFAULT_OWNER_LOGIN, FlReviewMarker, PolicyRefusal, RequiredTier, ReviewVerdict,
    authorize_agent_action, authorize_agent_merge, evaluate_pr_policy_in_tree, format_review_body,
    verify_merge_approvals, verify_review_integrity,
};
use fl_core::store::{AgentRegistry, MessageStore};
use fl_github::{
    AppCredentials, Client, EnvToken, FileKeySigner, GithubTracker, JwtSigner, MergeMethod,
    create_pr, get_pr, list_pr_commits, list_pr_files, list_pr_reviews, merge_pr,
    request_pr_reviewers, submit_pr_review,
};
use fl_store::AnyStore;
use serde_json::json;
use std::path::PathBuf;
use std::sync::Arc;

#[derive(Subcommand)]
pub enum PrCmd {
    /// Open a pull request, evaluate its required reviewer tier, and route review requests.
    Create {
        #[arg(long)]
        title: String,
        #[arg(long)]
        body: String,
        #[arg(long)]
        head: String,
        #[arg(long, default_value = "main")]
        base: String,
        #[arg(long)]
        by: Option<String>,
        #[arg(long)]
        project: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Evaluate pull-request governance policy and merge-approval status.
    Policy {
        number: u64,
        #[arg(long)]
        project: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Submit a pull-request review via the Reviewer GitHub App with an embedded `fl-review` marker.
    #[command(group(
        ArgGroup::new("verdict")
            .required(true)
            .args(["approve", "request_changes", "comment"])
    ))]
    Review {
        number: u64,
        #[arg(long)]
        approve: bool,
        #[arg(long = "request-changes")]
        request_changes: bool,
        #[arg(long)]
        comment: bool,
        #[arg(long)]
        body: String,
        #[arg(long)]
        by: String,
        #[arg(long)]
        project: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Verify policy and merge approvals, then merge a pull request via the Reviewer GitHub App.
    Merge {
        number: u64,
        #[arg(long, default_value = "merge")]
        method: MergeMethod,
        #[arg(long)]
        by: String,
        #[arg(long)]
        project: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Verify commit attribution, review marker integrity, and optional merge approvals in CI.
    VerifyCi {
        number: u64,
        #[arg(long)]
        project: Option<String>,
        #[arg(long)]
        require_approval: bool,
        #[arg(long)]
        json: bool,
    },
}

fn resolve_api_url() -> Result<String> {
    resolve_api_url_with(&|k| std::env::var(k).ok())
}

fn resolve_api_url_with(get: &dyn Fn(&str) -> Option<String>) -> Result<String> {
    match get("FL_GITHUB_API_URL") {
        None => Ok(fl_github::DEFAULT_API.to_string()),
        Some(url) => {
            let _ = crate::api_override_host(&url)?;
            Ok(url)
        }
    }
}

/// Construct a dedicated Reviewer App `Client` (`<slug>[bot]`), or return `Ok(None)` when the
/// tracker binding already uses `Credential::App` (so `gh.client()` can be reused directly).
fn reviewer_client(
    gh: &GithubTracker,
    binding: Option<&config::TrackerBinding>,
    github_app: Option<&config::GithubApp>,
) -> Result<Option<Client>> {
    reviewer_client_with(&gh.repo().full_name, binding, github_app, &|k| {
        std::env::var(k).ok()
    })
}

/// [`reviewer_client`] with the environment passed in and the repository named.
fn reviewer_client_with(
    repo: &str,
    binding: Option<&config::TrackerBinding>,
    github_app: Option<&config::GithubApp>,
    get: &dyn Fn(&str) -> Option<String>,
) -> Result<Option<Client>> {
    if binding.is_some_and(|b| b.credential == config::Credential::App) {
        return Ok(None);
    }

    let nonblank = |k: &str| get(k).filter(|s| !s.trim().is_empty());
    let env_app_id = nonblank("FL_GITHUB_APP_ID");
    let env_key_path = nonblank("FL_GITHUB_PRIVATE_KEY_PATH");

    // A `private_key_ref` beside the variable is ambiguous, whatever else is set.
    crate::config::refuse_env_key_path_with_ref(github_app, env_key_path.is_some())?;
    let api = resolve_api_url_with(get)?;
    let (app_id, signer): (u64, Arc<dyn JwtSigner>) = match (env_app_id, env_key_path) {
        (Some(raw_id), Some(raw_path)) => {
            let id: u64 = raw_id
                .trim()
                .parse()
                .with_context(|| format!("invalid $FL_GITHUB_APP_ID `{raw_id}`"))?;
            (
                id,
                Arc::new(FileKeySigner::open(&PathBuf::from(raw_path.trim()))?),
            )
        }
        _ => match github_app {
            Some(app) => (
                app.app_id,
                // The JWT goes to `api`: the Vault is asked about that host.
                crate::gate_signer::signer_for(
                    app,
                    &crate::gate_signer::cli_caller(),
                    &crate::gate_signer::api_host(&api)?,
                )?,
            ),
            None => bail!(
                "agent pull-request review and merge require a GitHub App (`[github]` with \
                 `app_id` and `private_key` or `private_key_ref` in config.toml, or \
                 `$FL_GITHUB_APP_ID` + `$FL_GITHUB_PRIVATE_KEY_PATH`)"
            ),
        },
    };

    let creds = AppCredentials::with_signer(&api, app_id, signer, repo);
    Ok(Some(Client::new(&api, Box::new(creds))))
}

/// Environment variables that carry an author/user token for `pr create`,
/// in order. `FL_GITHUB_TOKEN` leads to match `credential = "env"`
/// (`fl_github::creds::ENV_VARS`); `GH_TOKEN` is `gh`'s own variable.
const AUTHOR_TOKEN_ENV_VARS: [&str; 3] = ["FL_GITHUB_TOKEN", "GITHUB_TOKEN", "GH_TOKEN"];

/// Resolve an author/user token for `pr create`: the first non-blank
/// [`AUTHOR_TOKEN_ENV_VARS`] value, else `gh auth token` output, else
/// `None` (the caller then falls back to the configured tracker client).
fn resolve_author_token_with(
    get_env: impl Fn(&str) -> Option<String>,
    gh_token: impl Fn() -> Option<String>,
) -> Option<(String, String)> {
    for var in AUTHOR_TOKEN_ENV_VARS {
        if let Some(t) = get_env(var).filter(|t| !t.trim().is_empty()) {
            return Some((format!("${var}"), t.trim().to_string()));
        }
    }
    gh_token()
        .filter(|t| !t.trim().is_empty())
        .map(|t| ("`gh auth token`".to_string(), t.trim().to_string()))
}

fn gh_auth_token() -> Option<String> {
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};
    let mut child = Command::new("gh")
        .args(["auth", "token"])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(50));
            }
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
            Err(_) => return None,
        }
    }
    let out = child.wait_with_output().ok()?;
    if !out.status.success() {
        return None;
    }
    String::from_utf8(out.stdout)
        .ok()
        .filter(|t| !t.trim().is_empty())
}

/// Construct the author/user `Client` for `pr create` only, or return
/// `Ok(None)` when no user token resolves (so `gh.client()` is reused).
/// Review and merge stay on the configured Reviewer App credential:
/// GitHub refuses an `APPROVE` from the PR's own author account, so a PR
/// opened by the App bot could never be approved through it.
fn author_client() -> Result<Option<Client>> {
    let Some((source, token)) = resolve_author_token_with(|k| std::env::var(k).ok(), gh_auth_token)
    else {
        return Ok(None);
    };
    let api = resolve_api_url()?;
    Ok(Some(Client::new(
        &api,
        Box::new(EnvToken::from_token(source, token)),
    )))
}

fn resolve_project_slug(
    explicit: Option<&str>,
    default_project: Option<&str>,
    repo_full_name: &str,
) -> String {
    if let Some(p) = explicit.map(str::trim).filter(|s| !s.is_empty()) {
        return p.to_ascii_lowercase();
    }
    if let Some(p) = default_project.map(str::trim).filter(|s| !s.is_empty()) {
        return p.to_ascii_lowercase();
    }
    repo_full_name
        .rsplit('/')
        .next()
        .unwrap_or(repo_full_name)
        .to_ascii_lowercase()
}

fn emit_refusal(refusal: &PolicyRefusal, json_out: bool) -> Result<i32> {
    if json_out {
        println!("{}", serde_json::to_string_pretty(refusal)?);
    } else {
        eprintln!("error: {refusal}");
    }
    Ok(2)
}

fn send_wire_notification(
    ws_store: &AnyStore,
    sender_id: Option<AgentId>,
    sender_name: &str,
    recipient_name: &str,
    subject: String,
    body: String,
) -> Result<()> {
    let norm_sender = fl_core::ferrowire::validate_sender_name(sender_name)
        .unwrap_or_else(|_| "system".to_string());
    let args = SendWireArgs {
        id: None,
        sender_id,
        sender_name: norm_sender,
        sender_host: None,
        to: WireAddress::AgentName(recipient_name.to_ascii_lowercase()),
        kind: MessageKind::Mail,
        urgency: MessageUrgency::Normal,
        durable: true,
        subject,
        body,
        reply_to: None,
        thread_id: None,
        deadline_at: None,
        at: crate::cmd::agent::now_at(),
    };
    let (_msg, _receipts) = ws_store.send_wire(args)?;
    Ok(())
}

/// The Director tree for review routing: areas from the workspace store, the Workspace area
/// from the workspace configuration on disk (never from a pull request head).
fn director_tree(ws_store: &AnyStore, agents: &[AgentRecord]) -> Result<DirectorTree> {
    let root = std::env::current_dir()
        .ok()
        .and_then(|dir| fl_core::find_workspace_root(&dir));
    DirectorTree::from_registry(ws_store, agents, root.as_deref())
        .context("could not read the area tree from the workspace store")
}

pub fn run(
    _ctx: &Ctx<'_>,
    gh: &GithubTracker,
    ws_store: &AnyStore,
    binding: Option<&config::TrackerBinding>,
    github_app: Option<&config::GithubApp>,
    default_project: Option<&str>,
    cmd: PrCmd,
) -> Result<i32> {
    let repo = &gh.repo().full_name;
    // Which accounts may speak for an agent in a review marker (`[github] reviewer_ids` and
    // `reviewer_logins`).
    let reviewer_apps = config::reviewer_apps(github_app);
    match cmd {
        PrCmd::Create {
            title,
            body,
            head,
            base,
            by,
            project,
            json,
        } => {
            let project_slug = resolve_project_slug(project.as_deref(), default_project, repo);
            let owned_author = author_client()?;
            let client = owned_author.as_ref().unwrap_or_else(|| gh.client());
            let mut pr = create_pr(client, repo, &title, &body, &head, &base)?;
            let commits = list_pr_commits(gh.client(), repo, pr.number)?;
            let files = list_pr_files(gh.client(), repo, pr.number)?;
            let agents = ws_store.list_agents(None, true)?;
            let eval = evaluate_pr_policy_in_tree(
                &project_slug,
                &commits,
                &files,
                &[],
                &agents,
                &director_tree(ws_store, &agents)?,
                DEFAULT_OWNER_LOGIN,
            );

            if eval.required_tier == RequiredTier::Owner {
                let reviewers = vec![eval.target_reviewer.clone()];
                request_pr_reviewers(gh.client(), repo, pr.number, &reviewers)?;
                if !pr.requested_reviewers.contains(&eval.target_reviewer) {
                    pr.requested_reviewers.push(eval.target_reviewer.clone());
                }
            } else {
                let sender_name = by
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_ascii_lowercase)
                    .or_else(|| eval.co_authors.first().cloned())
                    .unwrap_or_else(|| "system".to_string());
                let sender_id = ws_store.agent_by_name(&sender_name)?.map(|a| a.id);
                let subject = format!(
                    "PR #{} ready for {} review: {}",
                    pr.number, eval.required_tier, pr.title
                );
                let wire_body = format!(
                    "Pull request #{} ({}) in `{}` is ready for `{}` review.\n\nTitle: {}\nBranch: {} -> {}\nHead SHA: {}\nCo-authors: {}",
                    pr.number,
                    pr.html_url,
                    repo,
                    eval.required_tier,
                    pr.title,
                    pr.head_ref,
                    pr.base_ref,
                    pr.head_sha,
                    if eval.co_authors.is_empty() {
                        "none".to_string()
                    } else {
                        eval.co_authors.join(", ")
                    }
                );
                send_wire_notification(
                    ws_store,
                    sender_id,
                    &sender_name,
                    &eval.target_reviewer,
                    subject,
                    wire_body,
                )?;
            }

            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({
                        "number": pr.number,
                        "html_url": pr.html_url,
                        "state": pr.state,
                        "title": pr.title,
                        "head_ref": pr.head_ref,
                        "head_sha": pr.head_sha,
                        "base_ref": pr.base_ref,
                        "requested_reviewers": pr.requested_reviewers,
                        "project": eval.project,
                        "co_authors": eval.co_authors,
                        "unattributed_commits": eval.unattributed_commits,
                        "unknown_co_authors": eval.unknown_co_authors,
                        "protected_files": eval.protected_files,
                        "required_tier": eval.required_tier,
                        "target_reviewer": eval.target_reviewer,
                        "escalation_reasons": eval.escalation_reasons,
                        "policy": eval,
                    }))?
                );
            } else {
                println!(
                    "{}\t{}\t{}\t{}\t{}",
                    pr.number, pr.state, eval.required_tier, eval.target_reviewer, pr.html_url
                );
            }
            Ok(0)
        }

        PrCmd::Policy {
            number,
            project,
            json,
        } => {
            let project_slug = resolve_project_slug(project.as_deref(), default_project, repo);
            let pr = get_pr(gh.client(), repo, number)?;
            let commits = list_pr_commits(gh.client(), repo, number)?;
            let files = list_pr_files(gh.client(), repo, number)?;
            let reviews = list_pr_reviews(gh.client(), repo, number)?;
            let agents = ws_store.list_agents(None, true)?;
            let eval = evaluate_pr_policy_in_tree(
                &project_slug,
                &commits,
                &files,
                &[],
                &agents,
                &director_tree(ws_store, &agents)?,
                DEFAULT_OWNER_LOGIN,
            );
            let approved_by = verify_merge_approvals(
                &pr.head_sha,
                &eval,
                &reviews,
                &agents,
                DEFAULT_OWNER_LOGIN,
                &reviewer_apps,
            )
            .ok();

            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({
                        "number": pr.number,
                        "head_sha": pr.head_sha,
                        "project": eval.project,
                        "co_authors": eval.co_authors,
                        "unattributed_commits": eval.unattributed_commits,
                        "unknown_co_authors": eval.unknown_co_authors,
                        "protected_files": eval.protected_files,
                        "required_tier": eval.required_tier,
                        "target_reviewer": eval.target_reviewer,
                        "escalation_reasons": eval.escalation_reasons,
                        "approved": approved_by.is_some(),
                        "approved_by": approved_by,
                    }))?
                );
            } else {
                println!("pr\t#{}", pr.number);
                println!("project\t{}", eval.project);
                println!("head_sha\t{}", pr.head_sha);
                println!(
                    "co_authors\t{}",
                    if eval.co_authors.is_empty() {
                        "none".to_string()
                    } else {
                        eval.co_authors.join(",")
                    }
                );
                println!("required_tier\t{}", eval.required_tier);
                println!("target_reviewer\t{}", eval.target_reviewer);
                if !eval.protected_files.is_empty() {
                    println!("protected_files\t{}", eval.protected_files.join(","));
                }
                println!("approved\t{}", approved_by.as_deref().unwrap_or("false"));
            }
            Ok(0)
        }

        PrCmd::Review {
            number,
            approve,
            request_changes,
            comment: _,
            body,
            by,
            project,
            json,
        } => {
            let (verdict, gh_event) = if approve {
                (ReviewVerdict::Approved, "APPROVE")
            } else if request_changes {
                (ReviewVerdict::ChangesRequested, "REQUEST_CHANGES")
            } else {
                (ReviewVerdict::Commented, "COMMENT")
            };

            let project_slug = resolve_project_slug(project.as_deref(), default_project, repo);
            let pr = get_pr(gh.client(), repo, number)?;
            let commits = list_pr_commits(gh.client(), repo, number)?;
            let files = list_pr_files(gh.client(), repo, number)?;
            let agents = ws_store.list_agents(None, true)?;
            let eval = evaluate_pr_policy_in_tree(
                &project_slug,
                &commits,
                &files,
                &[],
                &agents,
                &director_tree(ws_store, &agents)?,
                DEFAULT_OWNER_LOGIN,
            );

            let caller_key = by.trim().to_ascii_lowercase();
            let Some(caller) = ws_store.agent_by_name(&caller_key)? else {
                return emit_refusal(
                    &PolicyRefusal::UnknownOrInactiveAgent { agent: caller_key },
                    json,
                );
            };
            if caller.status != AgentStatus::Active {
                return emit_refusal(
                    &PolicyRefusal::UnknownOrInactiveAgent { agent: caller_key },
                    json,
                );
            }

            if matches!(
                verdict,
                ReviewVerdict::Approved | ReviewVerdict::ChangesRequested
            ) && let Err(refusal) = authorize_agent_action(&eval, &caller)
            {
                return emit_refusal(&refusal, json);
            }

            let marker = FlReviewMarker {
                reviewer: caller.name_key.clone(),
                role: caller.role.clone(),
                project: eval.project.clone(),
                head_sha: pr.head_sha.clone(),
                verdict,
                at: crate::cmd::agent::now_at(),
            };
            let formatted_body = format_review_body(&body, &marker);

            let review = if matches!(
                verdict,
                ReviewVerdict::Approved | ReviewVerdict::ChangesRequested
            ) {
                let owned_app = reviewer_client(gh, binding, github_app)?;
                let client = owned_app.as_ref().unwrap_or_else(|| gh.client());
                submit_pr_review(
                    client,
                    repo,
                    number,
                    &pr.head_sha,
                    gh_event,
                    &formatted_body,
                )?
            } else {
                // A comment review falls back to the tracker's own client when no Reviewer App is
                // configured. A `private_key_ref` is a configured App: whatever refuses it (the
                // key variable beside it, a bad API URL) is reported, never hidden by the fallback.
                let owned_app = match reviewer_client(gh, binding, github_app) {
                    Ok(app) => app,
                    Err(e) if github_app.is_some_and(|a| a.private_key_ref.is_some()) => {
                        return Err(e);
                    }
                    Err(_) => None,
                };
                let client = owned_app.as_ref().unwrap_or_else(|| gh.client());
                submit_pr_review(
                    client,
                    repo,
                    number,
                    &pr.head_sha,
                    gh_event,
                    &formatted_body,
                )?
            };

            for co_author in &eval.co_authors {
                if !co_author.eq_ignore_ascii_case(&caller.name_key) {
                    let subject = format!(
                        "PR #{} reviewed by {} ({}): {}",
                        pr.number, caller.name_key, verdict, pr.title
                    );
                    let wire_body = format!(
                        "Agent `{}` ({}) submitted a `{}` review on PR #{} ({}) at head `{}`:\n\n{}",
                        caller.name_key,
                        caller.role,
                        verdict,
                        pr.number,
                        pr.html_url,
                        pr.head_sha,
                        body.trim()
                    );
                    send_wire_notification(
                        ws_store,
                        Some(caller.id.clone()),
                        &caller.name_key,
                        co_author,
                        subject,
                        wire_body,
                    )?;
                }
            }

            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({
                        "number": pr.number,
                        "review_id": review.id,
                        "state": review.state,
                        "verdict": verdict,
                        "reviewer": caller.name_key,
                        "role": caller.role,
                        "head_sha": pr.head_sha,
                        "author_login": review.author_login,
                        "author_id": review.author_id,
                    }))?
                );
            } else {
                println!(
                    "reviewed\t{}\t{}\t{}\t{}",
                    pr.number, verdict, caller.name_key, pr.head_sha
                );
            }
            Ok(0)
        }

        PrCmd::Merge {
            number,
            method,
            by,
            project,
            json,
        } => {
            let project_slug = resolve_project_slug(project.as_deref(), default_project, repo);
            let pr = get_pr(gh.client(), repo, number)?;
            let commits = list_pr_commits(gh.client(), repo, number)?;
            let files = list_pr_files(gh.client(), repo, number)?;
            let reviews = list_pr_reviews(gh.client(), repo, number)?;
            let agents = ws_store.list_agents(None, true)?;
            let eval = evaluate_pr_policy_in_tree(
                &project_slug,
                &commits,
                &files,
                &[],
                &agents,
                &director_tree(ws_store, &agents)?,
                DEFAULT_OWNER_LOGIN,
            );

            let caller_key = by.trim().to_ascii_lowercase();
            let Some(caller) = ws_store.agent_by_name(&caller_key)? else {
                return emit_refusal(
                    &PolicyRefusal::UnknownOrInactiveAgent { agent: caller_key },
                    json,
                );
            };
            if let Err(refusal) = authorize_agent_merge(&eval, &caller) {
                return emit_refusal(&refusal, json);
            }
            let approved_by = match verify_merge_approvals(
                &pr.head_sha,
                &eval,
                &reviews,
                &agents,
                DEFAULT_OWNER_LOGIN,
                &reviewer_apps,
            ) {
                Ok(who) => who,
                Err(refusal) => return emit_refusal(&refusal, json),
            };

            let owned_app = reviewer_client(gh, binding, github_app)?;
            let client = owned_app.as_ref().unwrap_or_else(|| gh.client());
            let merge_sha = merge_pr(client, repo, number, &pr.head_sha, method, None)?;

            for co_author in &eval.co_authors {
                if !co_author.eq_ignore_ascii_case(&caller.name_key) {
                    let subject = format!(
                        "PR #{} merged by {}: {}",
                        pr.number, caller.name_key, pr.title
                    );
                    let wire_body = format!(
                        "Pull request #{} ({}) in `{}` was merged by `{}` ({}) via `{}` (merge SHA `{}`).",
                        pr.number,
                        pr.html_url,
                        repo,
                        caller.name_key,
                        caller.role,
                        method,
                        merge_sha
                    );
                    send_wire_notification(
                        ws_store,
                        Some(caller.id.clone()),
                        &caller.name_key,
                        co_author,
                        subject,
                        wire_body,
                    )?;
                }
            }

            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({
                        "number": pr.number,
                        "merged": true,
                        "merge_sha": merge_sha,
                        "method": method,
                        "merged_by": caller.name_key,
                        "approved_by": approved_by,
                        "head_sha": pr.head_sha,
                    }))?
                );
            } else {
                println!(
                    "merged\t{}\t{}\t{}\t{}",
                    pr.number, method, caller.name_key, merge_sha
                );
            }
            Ok(0)
        }

        PrCmd::VerifyCi {
            number,
            project,
            require_approval,
            json,
        } => {
            let project_slug = resolve_project_slug(project.as_deref(), default_project, repo);
            let pr = get_pr(gh.client(), repo, number)?;
            let commits = list_pr_commits(gh.client(), repo, number)?;
            let files = list_pr_files(gh.client(), repo, number)?;
            let reviews = list_pr_reviews(gh.client(), repo, number)?;
            let agents = ws_store.list_agents(None, true)?;
            let eval = evaluate_pr_policy_in_tree(
                &project_slug,
                &commits,
                &files,
                &[],
                &agents,
                &director_tree(ws_store, &agents)?,
                DEFAULT_OWNER_LOGIN,
            );

            if !eval.unattributed_commits.is_empty() {
                return emit_refusal(
                    &PolicyRefusal::UnattributedCommitsRequireOwner {
                        commits: eval.unattributed_commits.clone(),
                    },
                    json,
                );
            }
            if !agents.is_empty() && !eval.unknown_co_authors.is_empty() {
                return emit_refusal(
                    &PolicyRefusal::UnknownCoAuthorsRequireOwner {
                        co_authors: eval.unknown_co_authors.clone(),
                    },
                    json,
                );
            }

            if let Err(refusal) = verify_review_integrity(
                &pr.head_sha,
                &eval,
                &reviews,
                &agents,
                DEFAULT_OWNER_LOGIN,
                &reviewer_apps,
            ) {
                return emit_refusal(&refusal, json);
            }

            let approved_by = if require_approval {
                match verify_merge_approvals(
                    &pr.head_sha,
                    &eval,
                    &reviews,
                    &agents,
                    DEFAULT_OWNER_LOGIN,
                    &reviewer_apps,
                ) {
                    Ok(who) => Some(who),
                    Err(refusal) => return emit_refusal(&refusal, json),
                }
            } else {
                verify_merge_approvals(
                    &pr.head_sha,
                    &eval,
                    &reviews,
                    &agents,
                    DEFAULT_OWNER_LOGIN,
                    &reviewer_apps,
                )
                .ok()
            };

            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({
                        "number": pr.number,
                        "head_sha": pr.head_sha,
                        "verified": true,
                        "required_tier": eval.required_tier,
                        "target_reviewer": eval.target_reviewer,
                        "approved_by": approved_by,
                    }))?
                );
            } else {
                println!(
                    "verified\t{}\t{}\t{}",
                    pr.number, eval.required_tier, pr.head_sha
                );
            }
            Ok(0)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    #[test]
    fn author_token_prefers_env_then_gh_then_none() {
        // `FL_GITHUB_TOKEN` wins, and `gh` is never consulted.
        let gh_calls = Cell::new(0);
        let got = resolve_author_token_with(
            |k| match k {
                "FL_GITHUB_TOKEN" => Some(" fl-token ".into()),
                "GITHUB_TOKEN" => Some("github-token".into()),
                "GH_TOKEN" => Some("gh-token".into()),
                _ => None,
            },
            || {
                gh_calls.set(gh_calls.get() + 1);
                Some("gh-cli-token".into())
            },
        );
        assert_eq!(
            got,
            Some(("$FL_GITHUB_TOKEN".to_string(), "fl-token".to_string()))
        );
        assert_eq!(gh_calls.get(), 0);

        // Blank values are skipped, in `GITHUB_TOKEN` then `GH_TOKEN` order.
        let got = resolve_author_token_with(
            |k| match k {
                "GITHUB_TOKEN" => Some("  ".into()),
                "GH_TOKEN" => Some("gh-token".into()),
                _ => None,
            },
            || Some("gh-cli-token".into()),
        );
        assert_eq!(got, Some(("$GH_TOKEN".to_string(), "gh-token".to_string())));

        // With no env token, `gh auth token` output is used (trimmed).
        let got = resolve_author_token_with(|_| None, || Some(" gh-cli-token\n".into()));
        assert_eq!(
            got,
            Some(("`gh auth token`".to_string(), "gh-cli-token".to_string()))
        );

        // With neither, resolution is `None`: `pr create` falls back to
        // the configured tracker client.
        assert_eq!(resolve_author_token_with(|_| None, || None), None);
        assert_eq!(
            resolve_author_token_with(|_| Some(" ".into()), || Some("\n".into())),
            None
        );
    }
}

#[cfg(test)]
mod reviewer_client_tests {
    use super::*;

    fn app(key: Option<&str>, key_ref: Option<&str>) -> config::GithubApp {
        config::GithubApp {
            app_id: 42,
            private_key: key.map(PathBuf::from),
            private_key_ref: key_ref.map(str::to_string),
            reviewer_ids: None,
            reviewer_logins: None,
        }
    }

    fn env<'a>(pairs: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
        move |k| {
            pairs
                .iter()
                .find(|(n, _)| *n == k)
                .map(|(_, v)| v.to_string())
        }
    }

    #[test]
    fn the_reviewer_client_refuses_the_key_variable_beside_a_private_key_ref() {
        let with_ref = app(None, Some("vault://APP_KEY"));
        // The variable alone, or with the App id: ambiguous either way.
        for pairs in [
            &[("FL_GITHUB_PRIVATE_KEY_PATH", "/env/key.pem")][..],
            &[
                ("FL_GITHUB_APP_ID", "9"),
                ("FL_GITHUB_PRIVATE_KEY_PATH", "/env/key.pem"),
            ][..],
        ] {
            let err = reviewer_client_with("a/b", None, Some(&with_ref), &env(pairs))
                .err()
                .expect("refused");
            let msg = err.to_string();
            assert!(
                msg.contains("FL_GITHUB_PRIVATE_KEY_PATH") && msg.contains("private_key_ref"),
                "{msg}"
            );
        }
        // A blank variable is unset; with a ref the client is built, and opens no Vault.
        let ok = reviewer_client_with(
            "a/b",
            None,
            Some(&with_ref),
            &env(&[("FL_GITHUB_PRIVATE_KEY_PATH", "  ")]),
        );
        assert!(ok.unwrap().is_some());
    }

    #[test]
    fn a_non_github_api_url_reaches_the_vault_as_that_host() {
        // The ref's signer is told the host of the API the JWT will go to. A URL that is not
        // https or loopback is refused before any signer is built.
        let with_ref = app(None, Some("vault://APP_KEY"));
        let bad = reviewer_client_with(
            "a/b",
            None,
            Some(&with_ref),
            &env(&[("FL_GITHUB_API_URL", "http://evil.example")]),
        );
        assert!(bad.is_err());
    }
}
