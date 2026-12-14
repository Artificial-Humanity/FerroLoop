//! `--from-git` through the [`Builder`] seam: a fake builder stands in for `cargo`. (The
//! black-box tests in `crates/cli/tests/install_from_git.rs` run a fake `cargo` executable
//! through the real process-spawn path.)

use crate::fixture::{
    self,
    gitrepo::{self, Repo},
};
use crate::*;
use fl_core::install::{HostInfo, InstallReceipt, InstallRequest, Layout, Profile};
use std::cell::RefCell;
use std::ffi::OsString;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Duration;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Ok,
    ToolchainMissing,
    BuildFails,
    /// Reports the root commit instead of the one built.
    WrongCommit,
    /// Leaves no `target/release/fl`.
    NoOutput,
}

struct Fake {
    warnings: Rc<RefCell<Vec<String>>>,
    /// How many warnings had been given when the toolchain was queried (the build's start).
    warned_at_start: RefCell<Option<usize>>,
    mode: Mode,
    seen_env: RefCell<Vec<(OsString, OsString)>>,
    seen_src: RefCell<Option<PathBuf>>,
}

impl Fake {
    fn new(mode: Mode) -> Self {
        Self {
            warnings: Rc::new(RefCell::new(Vec::new())),
            warned_at_start: RefCell::new(None),
            mode,
            seen_env: RefCell::new(Vec::new()),
            seen_src: RefCell::new(None),
        }
    }
}

fn stub(path: &Path, name: &str, commit: &str, time: &str) {
    let text = format!(
        "#!/bin/sh\nif [ \"$1\" = \"--version\" ] && [ \"$2\" = \"--json\" ]; then\n  echo '{{\"name\":\"{name}\",\"version\":\"0.1.0\",\"commit\":\"{commit}\",\"dirty\":false,\"build_time_unix\":{time},\"source\":\"source-build\",\"protocol\":{{\"ferrowire\":{{\"current\":2}}}},\"store_formats\":{{\"redb_schema\":{{\"min\":2,\"max\":8}}}}}}'\nfi\n"
    );
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

impl Builder for Fake {
    fn toolchain(&self, ctx: &BuildCtx<'_>) -> std::result::Result<Toolchain, BuildError> {
        *self.warned_at_start.borrow_mut() = Some(self.warnings.borrow().len());
        *self.seen_env.borrow_mut() = ctx.env.to_vec();
        *self.seen_src.borrow_mut() = Some(ctx.src.to_path_buf());
        if self.mode == Mode::ToolchainMissing {
            return Err(BuildError::Unavailable("cargo is not on PATH".into()));
        }
        Ok(Toolchain {
            rustc: "rustc 0.0.0 (fake)".into(),
            cargo: "cargo 0.0.0 (fake)".into(),
        })
    }

    fn build(&self, ctx: &BuildCtx<'_>, job: &BuildJob) -> std::result::Result<(), BuildError> {
        if self.mode == Mode::BuildFails {
            fs::write(ctx.log, "error: could not compile\n").unwrap();
            return Err(BuildError::Failed("cargo build: exit status 101".into()));
        }
        // The stamp a real build.rs would read: HEAD of the build tree's own repository.
        let head = fs::read_to_string(ctx.src.join(".git/HEAD")).unwrap();
        let mut commit = head.trim().to_string();
        if self.mode == Mode::WrongCommit {
            commit = "1".repeat(40);
        }
        let time = ctx
            .env
            .iter()
            .find(|(k, _)| k == "SOURCE_DATE_EPOCH")
            .map(|(_, v)| v.to_string_lossy().into_owned())
            .unwrap();
        if self.mode != Mode::NoOutput {
            for b in &job.bins {
                stub(&ctx.src.join("target/release").join(b), b, &commit, &time);
            }
        }
        Ok(())
    }
}

struct W {
    base: tempfile::TempDir,
    repo: Repo,
    prefix: PathBuf,
}

impl Drop for W {
    fn drop(&mut self) {
        make_tree_writable(self.base.path());
    }
}

impl W {
    fn new() -> Self {
        let base = tempfile::tempdir().unwrap();
        let repo = gitrepo::make_repo(&base.path().join("repo"));
        let prefix = base.path().join("prefix");
        Self { base, repo, prefix }
    }

    fn add_ferrohost_checkout(&self) -> Repo {
        let remote = gitrepo::make_repo(&self.base.path().join("ferrohost-origin"));
        gitrepo::git(
            &self.repo.dir,
            &[
                "-c",
                "protocol.file.allow=always",
                "submodule",
                "add",
                remote.dir.to_str().unwrap(),
                "submodules/FerroHost",
            ],
        );
        remote
    }

    fn stage_tracked_ferrohost(&self) {
        let host = self.repo.dir.join("components/FerroHost");
        fs::create_dir_all(&host).unwrap();
        fs::write(host.join("Cargo.toml"), "[workspace]\n").unwrap();
        gitrepo::git(&self.repo.dir, &["add", "components/FerroHost"]);
    }

    fn migrate_to_tracked_ferrohost(&self) {
        gitrepo::git(
            &self.repo.dir,
            &[
                "rm",
                "--cached",
                "--",
                "submodules/FerroHost",
                "submodules/Optional",
            ],
        );
        gitrepo::git(&self.repo.dir, &["rm", "--", ".gitmodules"]);
        self.stage_tracked_ferrohost();
        gitrepo::git(&self.repo.dir, &["commit", "-qm", "import FerroHost"]);
        gitrepo::git(
            &self.repo.dir,
            &["update-ref", "refs/remotes/origin/main", "HEAD"],
        );
    }

    fn repo_with_ferrohost(&self, ferrohost: &str) -> String {
        gitrepo::git(
            &self.repo.dir,
            &[
                "update-index",
                "--add",
                "--cacheinfo",
                &format!("160000,{ferrohost},submodules/FerroHost"),
                "--cacheinfo",
                &format!("160000,{ferrohost},submodules/Optional"),
            ],
        );
        gitrepo::git(&self.repo.dir, &["commit", "-qm", "pin submodules"]);
        let commit = gitrepo::git(&self.repo.dir, &["rev-parse", "HEAD"]);
        gitrepo::git(
            &self.repo.dir,
            &["update-ref", "refs/remotes/origin/main", &commit],
        );
        commit
    }

    fn run(
        &self,
        rev: &str,
        yes: bool,
        allow_unreviewed: bool,
        mode: Mode,
    ) -> (Fake, Result<(SourceInfo, FromGitResult)>) {
        let layout = Layout::explicit(self.prefix.to_str().unwrap()).unwrap();
        let request = InstallRequest {
            profile: Some(Profile::Minimal),
            add: vec![],
            remove: vec![],
            layout,
            adopt: false,
        };
        let env = Env::new(self.prefix.clone(), None);
        let host = HostInfo::from_consts(std::env::consts::OS, std::env::consts::ARCH).unwrap();
        let decisions = Decisions::default();
        let parent_env: Vec<(OsString, OsString)> = vec![
            ("PATH".into(), gitrepo::system_path().into()),
            ("FL_TOKEN".into(), "secret".into()),
            ("GITHUB_TOKEN".into(), "secret".into()),
            ("AWS_SECRET_ACCESS_KEY".into(), "secret".into()),
        ];
        let fake = Fake::new(mode);
        let warnings = fake.warnings.clone();
        let args = FromGitArgs {
            rev,
            repo: Some(&self.repo.dir),
            cwd: self.base.path(),
            allow_unreviewed,
            with_ui: false,
            npm_scripts: false,
            on_warning: &|m| warnings.borrow_mut().push(m.to_string()),
            build_timeout: Duration::from_secs(60),
            parent_env: &parent_env,
            request: &request,
            host,
            decisions: &decisions,
        };
        let r = if yes {
            install_from_git(&env, &args, &fake)
        } else {
            plan_from_git(&env, &args)
        };
        (fake, r)
    }
}

#[test]
fn the_seam_installs_a_reviewed_commit_and_records_a_source_build() {
    let w = W::new();
    let (fake, r) = w.run(&w.repo.commits[1], true, false, Mode::Ok);
    let (info, res) = r.unwrap();
    assert!(info.reviewed);
    let FromGitResult::Applied { report, built } = res else {
        panic!("applied")
    };
    assert!(built);
    assert_eq!(
        report.release,
        format!("0.1.0+{}", &w.repo.commits[1][..12])
    );
    let receipt =
        InstallReceipt::parse(&fs::read_to_string(w.prefix.join("receipt.json")).unwrap()).unwrap();
    assert_eq!(receipt.schema_version, 2);
    let b = receipt.release.build.unwrap();
    assert!(b.reviewed);
    assert_eq!(
        (b.rustc.as_str(), b.cargo.as_str()),
        ("rustc 0.0.0 (fake)", "cargo 0.0.0 (fake)")
    );
    assert_eq!(
        receipt.release.commit.as_deref(),
        Some(w.repo.commits[1].as_str())
    );
    assert!(!w.prefix.join("build").exists());
    // the build ran inside the build directory, never in the source repository
    let src = fake.seen_src.borrow().clone().unwrap();
    assert!(src.starts_with(w.prefix.join("build")));
    assert!(!src.starts_with(&w.repo.dir));
    // and its environment held no secret
    let names: Vec<String> = fake
        .seen_env
        .borrow()
        .iter()
        .map(|(k, _)| k.to_string_lossy().into_owned())
        .collect();
    for n in &names {
        assert!(env_name_allowed(n), "{n}");
    }
    assert!(
        !names
            .iter()
            .any(|n| n.contains("TOKEN") || n.contains("AWS"))
    );
}

#[test]
fn a_dry_run_through_the_seam_never_calls_the_builder() {
    let w = W::new();
    let (fake, r) = w.run(&w.repo.commits[1], false, false, Mode::Ok);
    let (_, res) = r.unwrap();
    assert!(matches!(res, FromGitResult::Planned { .. }));
    assert!(fake.seen_src.borrow().is_none());
    assert!(!w.prefix.exists());
}

#[test]
fn source_build_extracts_only_the_pinned_ferrohost_with_clean_git_stamps() {
    let w = W::new();
    let remote = w.add_ferrohost_checkout();
    let child = w.repo.dir.join("submodules/FerroHost");
    // The child is checked out at its newer commit when FerroLoop pins an older one.
    let pinned = &remote.commits[1];
    assert_eq!(
        gitrepo::git(&child, &["rev-parse", "HEAD"]),
        remote.commits[2]
    );
    fs::write(child.join("README.md"), "dirty source\n").unwrap();
    fs::write(child.join("untracked.txt"), "untracked source\n").unwrap();
    let commit = w.repo_with_ferrohost(pinned);

    // Keep the old checkout on disk after the current branch replaces the gitlink.
    w.migrate_to_tracked_ferrohost();

    let (_, plan) = w.run(&commit, false, false, Mode::Ok);
    let (info, _) = plan.unwrap();
    assert!(info.notes.iter().any(|note| note.contains(pinned)));
    assert!(!w.prefix.exists());

    let (_, error) = w.run(&commit, true, false, Mode::BuildFails);
    assert!(matches!(error, Err(InstallError::Kept { .. })), "{error:?}");

    let src = w.prefix.join("build").join(&commit[..12]).join("src");
    let extracted_child = src.join("submodules/FerroHost");
    assert!(!src.join("components/FerroHost").exists());
    assert_eq!(
        fs::read_to_string(extracted_child.join("README.md")).unwrap(),
        "two\n"
    );
    assert!(!extracted_child.join("untracked.txt").exists());
    assert_eq!(gitrepo::git(&src, &["rev-parse", "HEAD"]), commit);
    assert_eq!(gitrepo::git(&src, &["status", "--porcelain"]), "");
    assert_eq!(
        gitrepo::git(&extracted_child, &["rev-parse", "HEAD"]),
        *pinned
    );
    assert_eq!(
        gitrepo::git(&extracted_child, &["status", "--porcelain"]),
        ""
    );
    assert_eq!(
        fs::read_dir(src.join("submodules/Optional"))
            .unwrap()
            .count(),
        0
    );
    assert_eq!(
        fs::read_to_string(child.join("README.md")).unwrap(),
        "dirty source\n"
    );
}

#[test]
fn source_build_exports_tracked_ferrohost_and_expands_a_coexisting_gitlink() {
    let w = W::new();
    let remote = w.add_ferrohost_checkout();
    w.stage_tracked_ferrohost();
    let pinned = &remote.commits[1];
    let commit = w.repo_with_ferrohost(pinned);

    let (fake, error) = w.run(&commit, true, false, Mode::BuildFails);
    assert!(matches!(error, Err(InstallError::Kept { .. })), "{error:?}");
    let src = fake.seen_src.into_inner().unwrap();
    assert_eq!(
        fs::read_to_string(src.join("components/FerroHost/Cargo.toml")).unwrap(),
        "[workspace]\n"
    );
    assert!(!src.join("components/FerroHost/.git").exists());
    let legacy = src.join("submodules/FerroHost");
    assert_eq!(
        fs::read_to_string(legacy.join("README.md")).unwrap(),
        "two\n"
    );
    assert_eq!(gitrepo::git(&legacy, &["rev-parse", "HEAD"]), *pinned);
    assert_eq!(gitrepo::git(&src, &["status", "--porcelain"]), "");
}

#[test]
fn source_build_reselects_a_matching_legacy_release_after_ferrohost_migration() {
    let w = W::new();
    let remote = w.add_ferrohost_checkout();
    let pinned = &remote.commits[1];
    let commit = w.repo_with_ferrohost(pinned);

    let (_, installed) = w.run(&commit, true, false, Mode::Ok);
    assert!(matches!(
        installed.unwrap().1,
        FromGitResult::Applied { built: true, .. }
    ));
    let receipt = w.prefix.join("receipt.json");
    let before = fs::read(&receipt).unwrap();

    w.migrate_to_tracked_ferrohost();
    let child = w.repo.dir.join("submodules/FerroHost");
    let git_dir = gitrepo::git(&child, &["rev-parse", "--absolute-git-dir"]);
    fs::remove_dir_all(child).unwrap();
    fs::remove_dir_all(git_dir).unwrap();

    let (fake, reselected) = w.run(&commit, true, false, Mode::ToolchainMissing);
    let (info, result) = reselected.unwrap();
    assert!(info.notes.iter().any(|note| note.contains(pinned)));
    let FromGitResult::Applied {
        built: false,
        report,
    } = result
    else {
        panic!("expected the installed release to be reused: {result:?}");
    };
    assert_eq!(report.outcome, Outcome::AlreadyInstalled);
    assert!(fake.seen_src.borrow().is_none());
    assert!(!w.prefix.join("build").exists());
    assert_eq!(fs::read(receipt).unwrap(), before);
}

#[test]
fn source_plan_refuses_ferrohost_missing_its_checkout_or_pinned_commit() {
    let w = W::new();
    let pinned = w.repo.commits[1].clone();
    let commit = w.repo_with_ferrohost(&pinned);
    let child = w.repo.dir.join("submodules/FerroHost");
    let refuse = |yes| {
        let (fake, error) = w.run(&commit, yes, false, Mode::Ok);
        let error = error.unwrap_err().to_string();
        assert!(
            error.contains("git submodule update --init -- submodules/FerroHost")
                && error.contains(&pinned),
            "{error}"
        );
        assert!(fake.seen_src.borrow().is_none());
        assert!(!w.prefix.exists());
        error
    };
    refuse(false); // missing directory
    refuse(true); // fresh install must also refuse before writing anything
    fs::create_dir_all(&child).unwrap();
    refuse(false); // empty directory inside the parent checkout
    fs::write(child.join(".git"), "gitdir: ../../.git\n").unwrap();
    assert!(refuse(false).contains("parent-managed submodule"));
    fs::remove_file(child.join(".git")).unwrap();
    gitrepo::git(&child, &["init", "-q", "-b", "main"]);
    assert!(refuse(false).contains("does not name a commit"));
    assert!(refuse(true).contains("does not name a commit"));
}

#[test]
fn source_plan_refuses_symlinked_ferrohost_checkouts() {
    use std::os::unix::fs::symlink;

    let w = W::new();
    let remote = gitrepo::make_repo(&w.base.path().join("outside"));
    let commit = w.repo_with_ferrohost(&remote.commits[1]);
    let modules = w.repo.dir.join("submodules");
    fs::create_dir(&modules).unwrap();
    symlink(&remote.dir, modules.join("FerroHost")).unwrap();
    let (_, error) = w.run(&commit, false, false, Mode::Ok);
    assert!(error.unwrap_err().to_string().contains("symlink"));

    fs::remove_file(modules.join("FerroHost")).unwrap();
    fs::remove_dir(&modules).unwrap();
    let outside_modules = w.base.path().join("outside-modules");
    fs::create_dir(&outside_modules).unwrap();
    fs::rename(remote.dir, outside_modules.join("FerroHost")).unwrap();
    symlink(outside_modules, &modules).unwrap();
    let (_, error) = w.run(&commit, false, false, Mode::Ok);
    assert!(error.unwrap_err().to_string().contains("symlink"));
    assert!(!w.prefix.exists());
}

#[test]
fn source_plan_refuses_ferrohost_with_an_external_gitfile() {
    let w = W::new();
    let remote = gitrepo::make_repo(&w.base.path().join("unrelated"));
    let child = w.repo.dir.join("submodules/FerroHost");
    fs::create_dir_all(&child).unwrap();
    gitrepo::git(
        &remote.dir,
        &["config", "core.worktree", child.to_str().unwrap()],
    );
    fs::write(
        child.join(".git"),
        format!("gitdir: {}\n", remote.dir.join(".git").display()),
    )
    .unwrap();
    assert_eq!(
        gitrepo::git(&child, &["rev-parse", "--show-toplevel"]),
        child.canonicalize().unwrap().to_str().unwrap(),
    );
    let commit = w.repo_with_ferrohost(&remote.commits[1]);
    let (_, result) = w.run(&commit, false, false, Mode::Ok);
    let error = result.unwrap_err().to_string();
    assert!(error.contains("parent-managed submodule"), "{error}");
    assert!(!w.prefix.exists());
}

#[test]
fn source_plan_refuses_ferrohost_with_symlinked_objects() {
    use std::os::unix::fs::symlink;

    let w = W::new();
    let remote = gitrepo::make_repo(&w.base.path().join("standalone"));
    let child = w.repo.dir.join("submodules/FerroHost");
    fs::create_dir(child.parent().unwrap()).unwrap();
    gitrepo::git(
        child.parent().unwrap(),
        &["clone", remote.dir.to_str().unwrap(), "FerroHost"],
    );
    let commit = w.repo_with_ferrohost(&remote.commits[1]);
    let (_, valid) = w.run(&commit, false, false, Mode::Ok);
    valid.unwrap(); // A real inline child repository is supported.

    let objects = child.join(".git/objects");
    let outside = w.base.path().join("outside-objects");
    fs::rename(&objects, &outside).unwrap();
    symlink(outside, objects).unwrap();
    let (_, result) = w.run(&commit, false, false, Mode::Ok);
    let error = result.unwrap_err().to_string();
    assert!(error.contains("object directory"), "{error}");
    assert!(!w.prefix.exists());
}

#[test]
fn opens_ferrohost_in_a_linked_superproject_worktree() {
    let w = W::new();
    let remote = gitrepo::make_repo(&w.base.path().join("ferrohost-origin"));
    gitrepo::git(
        &w.repo.dir,
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            remote.dir.to_str().unwrap(),
            "submodules/FerroHost",
        ],
    );
    let pinned = &remote.commits[1];
    let commit = w.repo_with_ferrohost(pinned);
    let linked = w.base.path().join("worktree");
    gitrepo::git(
        &w.repo.dir,
        &[
            "worktree",
            "add",
            "--detach",
            linked.to_str().unwrap(),
            &commit,
        ],
    );
    gitrepo::git(
        &linked,
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "update",
            "--init",
            "--",
            "submodules/FerroHost",
        ],
    );
    let git = crate::git::Git::find(std::ffi::OsStr::new(&gitrepo::system_path())).unwrap();
    let parent = git.open(&linked).unwrap();
    let child = parent.open_submodule("submodules/FerroHost").unwrap();
    assert_eq!(child.resolve("HEAD").unwrap(), *pinned);
}

#[test]
fn a_failed_build_through_the_seam_exits_1_and_keeps_the_directory() {
    let w = W::new();
    let (_, r) = w.run(&w.repo.commits[1], true, false, Mode::BuildFails);
    let e = r.unwrap_err();
    assert_eq!(e.exit_code(), 1, "{e}");
    let dir = w.prefix.join("build").join(&w.repo.commits[1][..12]);
    assert!(matches!(e, InstallError::Kept { .. }), "{e}");
    assert!(e.to_string().contains("build.log"), "{e}");
    assert!(dir.join(MARKER).is_file());
    assert!(!w.prefix.join("receipt.json").exists());
    assert!(!w.prefix.join("current").exists());
}

#[test]
fn a_missing_tool_is_a_refusal_and_leaves_nothing() {
    let w = W::new();
    let (_, r) = w.run(&w.repo.commits[1], true, false, Mode::ToolchainMissing);
    let e = r.unwrap_err();
    assert_eq!(e.exit_code(), 3, "{e}");
    assert!(
        !w.prefix.exists(),
        "everything made for the build is removed again"
    );
}

#[test]
fn a_binary_of_another_commit_is_refused() {
    let w = W::new();
    let (_, r) = w.run(&w.repo.commits[1], true, false, Mode::WrongCommit);
    let e = r.unwrap_err();
    assert_eq!(e.exit_code(), 3, "{e}");
    assert!(e.to_string().contains("reports commit"), "{e}");
    assert!(!w.prefix.join("receipt.json").exists());
}

#[test]
fn a_build_that_produces_no_binary_fails_with_its_log() {
    let w = W::new();
    let (_, r) = w.run(&w.repo.commits[1], true, false, Mode::NoOutput);
    let e = r.unwrap_err();
    assert_eq!(e.exit_code(), 1, "{e}");
    assert!(e.to_string().contains("produced no regular file"), "{e}");
}

#[test]
fn the_review_rule_is_checked_before_the_builder_exists() {
    let w = W::new();
    let (fake, r) = w.run(&w.repo.commits[2], true, false, Mode::Ok);
    let e = r.unwrap_err();
    assert_eq!(e.exit_code(), 3);
    assert!(fake.seen_src.borrow().is_none());
    assert!(!w.prefix.exists());
    // with the flag it builds and says so
    let (_, r) = w.run(&w.repo.commits[2], true, true, Mode::Ok);
    let (info, _) = r.unwrap();
    assert!(!info.reviewed);
    let receipt =
        InstallReceipt::parse(&fs::read_to_string(w.prefix.join("receipt.json")).unwrap()).unwrap();
    assert!(!receipt.release.build.unwrap().reviewed);
}

#[test]
fn the_unreviewed_warning_is_given_before_the_build_starts() {
    let w = W::new();
    let (fake, r) = w.run(&w.repo.commits[2], true, true, Mode::Ok);
    r.unwrap();
    let w_at_start = fake.warned_at_start.borrow().unwrap();
    assert_eq!(
        w_at_start, 1,
        "the warning must precede the toolchain query and the build"
    );
    assert!(fake.warnings.borrow()[0].contains("NOT an ancestor of origin/main"));
    // a reviewed commit warns about nothing
    let w = W::new();
    let (fake, r) = w.run(&w.repo.commits[1], true, true, Mode::Ok);
    r.unwrap();
    assert!(fake.warnings.borrow().is_empty());
}

#[test]
fn the_engine_refuses_a_manifest_that_claims_a_source_build() {
    use fl_core::install::{BuildProvenance, ReleaseKind};
    let w = W::new();
    let art = tempfile::tempdir().unwrap();
    let mut m = fixture::release(art.path(), "0.1.0", "a");
    m.release.kind = ReleaseKind::SourceBuild;
    m.release.build = Some(BuildProvenance {
        reviewed: true,
        rustc: "rustc".into(),
        cargo: "cargo".into(),
        build_id: "forged".into(),
        build_time_unix: 1,
    });
    m.validate().expect("valid, so only the rule can refuse it");
    let request = InstallRequest {
        profile: Some(Profile::Minimal),
        add: vec![],
        remove: vec![],
        layout: Layout::explicit(w.prefix.to_str().unwrap()).unwrap(),
        adopt: false,
    };
    let env = Env::new(w.prefix.clone(), None);
    let host = HostInfo::from_consts(std::env::consts::OS, std::env::consts::ARCH).unwrap();
    let decisions = Decisions::default();
    let args = ApplyArgs {
        request: &request,
        manifest: &m,
        host,
        artifact_dir: Some(art.path()),
        decisions: &decisions,
    };
    let e = apply(&env, &args).unwrap_err();
    assert_eq!(e.exit_code(), 3, "{e}");
    assert!(
        e.to_string().contains("only `fl install --from-git`"),
        "{e}"
    );
    assert!(!w.prefix.exists(), "a refusal writes nothing");
    // without the claim the same artifact installs
    let mut ok = m.clone();
    ok.release.kind = ReleaseKind::Release;
    ok.release.build = None;
    let args = ApplyArgs {
        manifest: &ok,
        ..args
    };
    apply(&env, &args).unwrap();
    assert!(w.prefix.join("receipt.json").exists());
}

#[test]
fn text_from_a_repository_is_shown_escaped() {
    let s = crate::git::shown("a\x1b[31mred\nline\u{7}", 100);
    assert!(!s.chars().any(|c| c.is_control()), "{s:?}");
    assert!(s.contains("\\u{1b}") && s.contains("\\n"), "{s}");
    assert_eq!(crate::git::shown("abcdef", 3), "abc");
}
