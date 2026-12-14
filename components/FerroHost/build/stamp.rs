//! Build stamping: the commit, the dirty flag and the build time a build script embeds.
//!
//! This helper uses only `std`. The host build script and its integration test compile
//! the same module.
//!
//! A build script calls [`emit`]; it prints these `cargo:` lines:
//! - `rustc-env=FL_BUILD_COMMIT`: the full hex `HEAD` commit, or `unknown`.
//! - `rustc-env=FL_BUILD_DIRTY`: `true`, `false` or `unknown`. Dirty means: a file the binary is
//!   built from (the `src`, `build`, `build.rs` and `Cargo.toml` of every crate in the
//!   package's path-dependency closure, and the workspace `Cargo.toml` and `Cargo.lock`)
//!   differs from `HEAD`, staged or not, or is new and not ignored. Nothing else counts.
//! - `rustc-env=FL_BUILD_TIME`: unix seconds. `SOURCE_DATE_EPOCH` when it is set and valid,
//!   else the `HEAD` commit time, else (no git) the clock. The commit time, not the clock, so
//!   that the same sources always stamp the same bytes (a reproducible binary).
//! - `rustc-env=FL_RELEASE_ID`: only when `$FL_RELEASE_ID` is set and not empty AND the tree
//!   is known to be clean: a dirty or unreadable tree never reports a release id.
//!
//! ⚠ Cargo recompiles a package, and everything that depends on it, whenever its build script
//! RERUNS, even when the script prints exactly what it printed before. To avoid needless
//! rebuilds, each script names the sources of its own closure and `HEAD` as rerun inputs.
//!
//! A tree that is not a git checkout of this workspace (a tarball, `cargo publish`, a sandbox
//! without `git`, a copy under some unrelated repository) stamps `unknown` instead of failing
//! the build.

#![allow(dead_code)] // each consumer uses a subset

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Command;

/// What a stamp holds when git could not answer.
pub const UNKNOWN: &str = "unknown";

/// The values a build script embeds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stamp {
    /// A full lowercase hex commit id, or [`UNKNOWN`].
    pub commit: String,
    /// `None` when git could not say.
    pub dirty: Option<bool>,
    /// Unix seconds.
    pub time: u64,
}

/// `true` for a full object id: 40 (sha1) or 64 (sha256) lowercase hex digits.
pub fn is_commit_hash(s: &str) -> bool {
    matches!(s.len(), 40 | 64)
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// `git rev-parse HEAD` output → the commit, or `None` when it is not a full id.
pub fn parse_commit(out: &str) -> Option<String> {
    let c = out.trim();
    is_commit_hash(c).then(|| c.to_string())
}

/// `git status --porcelain` output → whether the tree is dirty (any line at all).
pub fn dirty_from_porcelain(out: &str) -> bool {
    !out.trim().is_empty()
}

/// `$SOURCE_DATE_EPOCH` → seconds, when it is a plain non-negative integer.
pub fn parse_epoch(v: Option<&str>) -> Option<u64> {
    let s = v?.trim();
    (!s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
        .then(|| s.parse().ok())
        .flatten()
}

/// The build time: `SOURCE_DATE_EPOCH` when valid, else the commit time when git gave one,
/// else `now`.
pub fn resolve_time(source_date_epoch: Option<&str>, commit_time: Option<&str>, now: u64) -> u64 {
    parse_epoch(source_date_epoch)
        .or_else(|| parse_epoch(commit_time))
        .unwrap_or(now)
}

/// The shared build helper identifying the FerroHost workspace.
pub const WORKSPACE_MARKER: &str = "build/stamp.rs";
const MONOREPO_COMPONENT: &str = "components/FerroHost";

/// Remove from `cmd` every git variable that would point it at another repository.
pub fn scrub_git_env(cmd: &mut Command) -> &mut Command {
    for var in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_INDEX_FILE",
        "GIT_COMMON_DIR",
        "GIT_OBJECT_DIRECTORY",
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
        "GIT_NAMESPACE",
    ] {
        cmd.env_remove(var);
    }
    cmd
}

/// The stamp from what git answered (`None` = git did not run or failed): `rev-parse HEAD`,
/// `status --porcelain` and `log -1 --format=%ct`; and the clock.
///
/// Dirty is only known when the commit is: `git status` in a tree with no commit, or output
/// from a failed `rev-parse`, says nothing about this build.
pub fn make_stamp(
    rev_parse: Option<&str>,
    porcelain: Option<&str>,
    commit_time: Option<&str>,
    source_date_epoch: Option<&str>,
    now: u64,
) -> Stamp {
    let commit = rev_parse.and_then(parse_commit);
    let dirty = match (&commit, porcelain) {
        (Some(_), Some(p)) => Some(dirty_from_porcelain(p)),
        _ => None,
    };
    // A commit time from a failed or missing `rev-parse` belongs to no known commit.
    let time = resolve_time(source_date_epoch, commit.as_ref().and(commit_time), now);
    Stamp {
        commit: commit.unwrap_or_else(|| UNKNOWN.to_string()),
        dirty,
        time,
    }
}

/// `"true"`, `"false"` or [`UNKNOWN`].
pub fn dirty_str(d: Option<bool>) -> &'static str {
    match d {
        Some(true) => "true",
        Some(false) => "false",
        None => UNKNOWN,
    }
}

struct Checkout {
    root: PathBuf,
    git_dir: PathBuf,
    embedded: bool,
}

/// Find metadata for a possible FerroHost checkout, regardless of whether HEAD contains it.
/// Stop at the first `.git` entry, even when it is malformed.
fn checkout_candidate(start: &Path, ceilings: &[PathBuf]) -> Option<Checkout> {
    for root in start.ancestors() {
        if root != start && ceilings.iter().any(|c| c == root) {
            break;
        }
        let dot = root.join(".git");
        let metadata = match dot.symlink_metadata() {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => return None,
            Ok(metadata) => metadata,
        };
        let component = root.join(MONOREPO_COMPONENT);
        let embedded = start.starts_with(&component);
        let workspace = if embedded { &component } else { root };
        if !workspace.join(WORKSPACE_MARKER).is_file() {
            return None;
        }
        let git_dir = if metadata.is_dir() {
            dot
        } else if metadata.is_file() {
            let text = std::fs::read_to_string(&dot).ok()?;
            let target = text
                .strip_prefix("gitdir: ")?
                .trim_end_matches(['\r', '\n']);
            if target.is_empty() {
                return None;
            }
            root.join(target)
        } else {
            return None;
        };
        return Some(Checkout {
            root: root.to_path_buf(),
            git_dir,
            embedded,
        });
    }
    None
}

struct VerifiedCheckout {
    // Keep canonical paths for filesystem operations and Git's own spellings for its
    // arguments. Windows canonicalization adds a verbatim prefix Git need not accept.
    root: PathBuf,
    git_dir: PathBuf,
    git_worktree_arg: String,
    git_dir_arg: String,
    embedded: bool,
}

impl Checkout {
    fn verified(self) -> Option<VerifiedCheckout> {
        // Git can walk past an invalid .git directory. Accept discovery only if both
        // paths match our candidate, then pin all subsequent commands to those paths.
        let identity = run_git(
            &self.root,
            &["rev-parse", "--absolute-git-dir", "--show-toplevel"],
        )?;
        let mut paths = identity.lines();
        let git_dir_arg = paths.next()?;
        let git_worktree_arg = paths.next()?;
        let git_dir = self.git_dir.canonicalize().ok()?;
        let root = self.root.canonicalize().ok()?;
        if Path::new(git_dir_arg).canonicalize().ok()? != git_dir
            || Path::new(git_worktree_arg).canonicalize().ok()? != root
            || paths.next().is_some()
        {
            return None;
        }
        let checkout = VerifiedCheckout {
            root,
            git_dir,
            git_worktree_arg: git_worktree_arg.to_owned(),
            git_dir_arg: git_dir_arg.to_owned(),
            embedded: self.embedded,
        };
        let dot = checkout.root.join(".git");
        if dot.is_file() {
            // Git may infer this root from a gitfile that points at someone else's
            // metadata. Require the metadata to identify this worktree in return.
            if checkout.git_dir.join("commondir").is_file() {
                let backlink = std::fs::read_to_string(checkout.git_dir.join("gitdir")).ok()?;
                let backlink = checkout
                    .git_dir
                    .join(backlink.trim_end_matches(['\r', '\n']));
                if backlink.canonicalize().ok()? != dot {
                    return None;
                }
            } else {
                let worktree =
                    checkout.git(&["config", "--local", "--path", "--get", "core.worktree"])?;
                let worktree = checkout
                    .git_dir
                    .join(worktree.trim_end_matches(['\r', '\n']));
                if worktree.canonicalize().ok()? != checkout.root {
                    return None;
                }
            }
        }
        Some(checkout)
    }
}

impl VerifiedCheckout {
    fn git_command(&self) -> Command {
        let mut cmd = git_command(Path::new(&self.git_worktree_arg));
        cmd.arg("--git-dir")
            .arg(&self.git_dir_arg)
            .arg("--work-tree")
            .arg(&self.git_worktree_arg);
        cmd
    }

    fn git(&self, args: &[&str]) -> Option<String> {
        let mut cmd = self.git_command();
        cmd.args(args);
        git_output(cmd)
    }

    fn status(&self, inputs: &[PathBuf]) -> Option<String> {
        let mut cmd = self.git_command();
        // An inherited pathspec mode can conflict with literal paths.
        cmd.env_remove("GIT_GLOB_PATHSPECS")
            .env_remove("GIT_NOGLOB_PATHSPECS")
            .env_remove("GIT_ICASE_PATHSPECS");
        cmd.args([
            "--no-optional-locks",
            "--literal-pathspecs",
            "status",
            "--porcelain",
            "--untracked-files=normal",
        ]);
        if !inputs.is_empty() {
            cmd.arg("--");
            for input in inputs {
                let relative = input.strip_prefix(&self.root).ok()?;
                let mut pathspec = OsString::from(".");
                for part in relative.iter() {
                    pathspec.push("/");
                    pathspec.push(part);
                }
                cmd.arg(pathspec);
            }
        }
        git_output(cmd)
    }

    fn contains_workspace(&self, commit: &str) -> bool {
        // A source copy can have the expected path and marker on disk. Before stamping
        // with the parent commit, require its tree to contain both identifying files.
        !self.embedded
            || [WORKSPACE_MARKER, "host/Cargo.toml"].iter().all(|file| {
                let object = format!("{commit}:{MONOREPO_COMPONENT}/{file}");
                self.git(&["cat-file", "-t", &object])
                    .is_some_and(|kind| kind.trim() == "blob")
            })
    }
}

/// The directory that holds `refs/` and `packed-refs`: `commondir` of a linked worktree
/// (a path in the file `commondir`), else the git dir itself.
pub fn common_dir(git_dir: &Path) -> PathBuf {
    match std::fs::read_to_string(git_dir.join("commondir")) {
        Ok(t) if !t.trim().is_empty() => {
            let p = Path::new(t.trim());
            if p.is_absolute() {
                p.to_path_buf()
            } else {
                git_dir.join(p)
            }
        }
        _ => git_dir.to_path_buf(),
    }
}

/// Watch the metadata that can move HEAD. Only watch paths that exist, since Cargo
/// reruns the script on every build for a missing path.
pub fn watch_paths(git_dir: &Path) -> Vec<PathBuf> {
    let common = common_dir(git_dir);
    let mut out = vec![git_dir.join("HEAD"), common.join("packed-refs")];
    if let Ok(head) = std::fs::read_to_string(git_dir.join("HEAD"))
        && let Some(reference) = head.trim().strip_prefix("ref:").map(str::trim)
        && reference.starts_with("refs/")
        && !reference.contains('\\')
        && !reference
            .split('/')
            .any(|part| matches!(part, "" | "." | ".."))
    {
        let loose = common.join(reference);
        if loose.is_file() {
            out.push(loose);
        } else if let Some(dir) = loose
            .ancestors()
            .skip(1)
            .take_while(|path| path.starts_with(&common))
            .find(|path| path.is_dir())
        {
            // A commit on a packed branch can create a loose ref without touching
            // HEAD or packed-refs. Watch the nearest existing ref directory.
            out.push(dir.to_path_buf());
        }
    }
    out.retain(|p| p.exists());
    out
}

/// What of a crate's directory the compiler reads; the dirty flag and the rerun list use
/// exactly these.
pub const CRATE_INPUTS: [&str; 4] = ["src", "build", "build.rs", "Cargo.toml"];
/// Workspace files every stamped crate builds with, including this shared build helper.
pub const WORKSPACE_INPUTS: [&str; 3] = ["Cargo.toml", "Cargo.lock", WORKSPACE_MARKER];

/// The source paths of `crates` (directories relative to `manifest_dir`, such as
/// `"."` and `"../proto"`) plus the shared workspace inputs rooted one level above
/// `manifest_dir`: absolute, without `..`, sorted. Include missing inputs so Git can
/// report deletions.
pub fn inputs(manifest_dir: &Path, crates: &[&str]) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = crates
        .iter()
        .map(|c| (manifest_dir.join(c), CRATE_INPUTS.as_slice()))
        .chain(std::iter::once((
            manifest_dir.join(".."),
            WORKSPACE_INPUTS.as_slice(),
        )))
        .filter_map(|(dir, files)| Some((std::fs::canonicalize(dir).ok()?, files)))
        .flat_map(|(dir, files)| files.iter().map(move |file| dir.join(file)))
        .collect();
    out.sort();
    out.dedup();
    out
}

fn git_command(dir: &Path) -> Command {
    let mut cmd = Command::new("git");
    scrub_git_env(&mut cmd)
        .env("GIT_NO_LAZY_FETCH", "1")
        .current_dir(dir);
    cmd
}

fn git_output(mut cmd: Command) -> Option<String> {
    let out = cmd.output().ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

fn run_git(dir: &Path, args: &[&str]) -> Option<String> {
    let mut cmd = git_command(dir);
    cmd.args(args);
    git_output(cmd)
}

/// Collect a stamp with explicit ceilings, `SOURCE_DATE_EPOCH` and clock.
pub fn collect_in(
    manifest_dir: &Path,
    ceilings: &[PathBuf],
    inputs: &[PathBuf],
    source_date_epoch: Option<&str>,
    now: u64,
) -> Stamp {
    let checkout = checkout_candidate(manifest_dir, ceilings).and_then(Checkout::verified);
    collect_checkout(checkout.as_ref(), inputs, source_date_epoch, now)
}

fn collect_checkout(
    checkout: Option<&VerifiedCheckout>,
    inputs: &[PathBuf],
    source_date_epoch: Option<&str>,
    now: u64,
) -> Stamp {
    let Some((checkout, rev)) = checkout.and_then(|checkout| {
        let rev = parse_commit(&checkout.git(&["rev-parse", "--verify", "HEAD^{commit}"])?)?;
        checkout.contains_workspace(&rev).then_some((checkout, rev))
    }) else {
        return make_stamp(None, None, None, source_date_epoch, now);
    };
    // Dirty is the state of the binary's own inputs; with none given, of the whole tree.
    let status = checkout.status(inputs);
    let ct = checkout.git(&["log", "-1", "--format=%ct", &rev]);
    make_stamp(
        Some(&rev),
        status.as_deref(),
        ct.as_deref(),
        source_date_epoch,
        now,
    )
}

/// The `cargo:` lines for `stamp`. `release_id` is `$FL_RELEASE_ID`; `watch` are the paths
/// cargo reruns the script for.
pub fn cargo_lines(stamp: &Stamp, release_id: Option<&str>, watch: &[PathBuf]) -> Vec<String> {
    let mut lines = vec![
        format!("cargo:rustc-env=FL_BUILD_COMMIT={}", stamp.commit),
        format!("cargo:rustc-env=FL_BUILD_DIRTY={}", dirty_str(stamp.dirty)),
        format!("cargo:rustc-env=FL_BUILD_TIME={}", stamp.time),
    ];
    // Env values are one line: a newline would inject a cargo directive. A release id needs
    // a tree known to be clean.
    if let Some(id) = release_id.map(str::trim).filter(|s| !s.is_empty())
        && !id.contains(['\n', '\r'])
        && stamp.dirty == Some(false)
    {
        lines.push(format!("cargo:rustc-env=FL_RELEASE_ID={id}"));
    }
    lines.push("cargo:rerun-if-env-changed=SOURCE_DATE_EPOCH".to_string());
    lines.push("cargo:rerun-if-env-changed=FL_RELEASE_ID".to_string());
    for p in watch {
        lines.push(format!("cargo:rerun-if-changed={}", p.display()));
    }
    lines
}

/// The whole build script: stamp the checkout holding `$CARGO_MANIFEST_DIR` and print the
/// `cargo:` lines. `crates` are the directories (relative to the manifest directory) of the
/// package and of every crate it depends on by path, such as `[".", "../core"]`: their sources
/// decide the dirty flag and are what cargo reruns the script for, with `HEAD` and its ref.
pub fn emit(crates: &[&str]) {
    let manifest_dir = PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").unwrap_or_default());
    let inputs = inputs(&manifest_dir, crates);
    let ceilings: Vec<PathBuf> = std::env::var_os("GIT_CEILING_DIRECTORIES")
        .map(|v| std::env::split_paths(&v).collect())
        .unwrap_or_default();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let epoch = std::env::var("SOURCE_DATE_EPOCH").ok();
    let checkout = checkout_candidate(&manifest_dir, &ceilings).and_then(Checkout::verified);
    let stamp = collect_checkout(checkout.as_ref(), &inputs, epoch.as_deref(), now);
    // Even before the import is in HEAD, the first commit must invalidate the stamp.
    let mut watch = checkout
        .as_ref()
        .map(|checkout| watch_paths(&checkout.git_dir))
        .unwrap_or_default();
    // Cargo reruns on every build for a watch path that does not exist.
    watch.extend(inputs.into_iter().filter(|path| path.exists()));
    let release = std::env::var("FL_RELEASE_ID").ok();
    for line in cargo_lines(&stamp, release.as_deref(), &watch) {
        println!("{line}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const C: &str = "0123456789abcdef0123456789abcdef01234567";

    #[test]
    fn commit_must_be_a_full_lowercase_id() {
        assert!(is_commit_hash(C));
        assert!(is_commit_hash(&"a".repeat(64)));
        assert!(!is_commit_hash("0123456"));
        assert!(!is_commit_hash(&C.to_uppercase()));
        assert!(!is_commit_hash(&format!("{}g", &C[..39])));
        assert_eq!(parse_commit(&format!("{C}\n")), Some(C.to_string()));
        assert_eq!(parse_commit("fatal: not a git repository"), None);
    }

    #[test]
    fn porcelain_output_decides_dirty() {
        assert!(!dirty_from_porcelain(""));
        assert!(!dirty_from_porcelain("\n"));
        assert!(dirty_from_porcelain(" M host/src/main.rs\n"));
        assert!(dirty_from_porcelain("?? new.rs\n"));
    }

    fn git_dir(start: &Path) -> Option<PathBuf> {
        checkout_candidate(start, &[]).map(|checkout| checkout.git_dir)
    }

    /// Make `root` look like a possible checkout of this workspace.
    fn add_marker(root: &Path) {
        let m = root.join(WORKSPACE_MARKER);
        std::fs::create_dir_all(m.parent().unwrap()).unwrap();
        std::fs::write(m, "// marker\n").unwrap();
    }

    /// Run git in `dir` with a clean git environment; `false` when it failed or is missing.
    fn git(dir: &Path, args: &[&str]) -> bool {
        let mut cmd = git_command(dir);
        cmd.args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
            .args(["-c", "commit.gpgsign=false"])
            .args(args);
        cmd.output().is_ok_and(|o| o.status.success())
    }

    #[test]
    fn source_date_epoch_then_commit_time_then_the_clock() {
        assert_eq!(
            resolve_time(Some("1700000000"), Some("9"), 5),
            1_700_000_000
        );
        assert_eq!(resolve_time(Some(" 42\n"), None, 5), 42);
        assert_eq!(resolve_time(Some("0"), Some("9"), 5), 0);
        // Not valid: fall to the commit time (with git's trailing newline), then the clock.
        for bad in ["", "abc", "-1", "1.5", "99999999999999999999999"] {
            assert_eq!(resolve_time(Some(bad), Some("9\n"), 5), 9, "{bad:?}");
            assert_eq!(resolve_time(Some(bad), None, 5), 5, "{bad:?}");
        }
        assert_eq!(resolve_time(None, Some("9\n"), 5), 9);
        assert_eq!(resolve_time(None, Some("junk"), 5), 5);
        assert_eq!(resolve_time(None, None, 5), 5);
    }

    #[test]
    fn clean_dirty_and_no_git_stamps() {
        let clean = make_stamp(Some(&format!("{C}\n")), Some(""), Some("1234\n"), None, 9);
        assert_eq!(
            clean,
            Stamp {
                commit: C.into(),
                dirty: Some(false),
                time: 1234
            }
        );
        let dirty = make_stamp(Some(C), Some(" M a.rs\n"), Some("1234"), Some("7"), 9);
        assert_eq!(dirty.dirty, Some(true));
        assert_eq!(dirty.time, 7);
        // No git at all, or a failed git: unknown, and the build still gets the clock.
        let none = make_stamp(None, None, None, None, 9);
        assert_eq!(none.commit, UNKNOWN);
        assert_eq!(none.dirty, None);
        assert_eq!(none.time, 9);
        // A commit time is only believed with the commit it belongs to.
        assert_eq!(make_stamp(None, None, Some("1234"), None, 9).time, 9);
        // A commit without a status answer is not "clean"; a status without a commit is not
        // "dirty" either.
        assert_eq!(make_stamp(Some(C), None, None, None, 1).dirty, None);
        assert_eq!(make_stamp(None, Some(" M a\n"), None, None, 1).dirty, None);
        assert_eq!(
            make_stamp(Some("garbage"), Some(""), None, None, 1).commit,
            UNKNOWN
        );
    }

    #[test]
    fn the_output_does_not_depend_on_the_clock_when_the_commit_is_known() {
        // The same HEAD, a different `now` (a rerun after a `git add`, a branch switch, an
        // edit elsewhere): byte-identical cargo lines, so cargo has nothing to rebuild.
        let watch = [PathBuf::from("/x/HEAD")];
        let at = |now| {
            let s = make_stamp(Some(C), Some(""), Some("1234"), None, now);
            cargo_lines(&s, None, &watch)
        };
        assert_eq!(at(1), at(999_999));
        // Without a commit there is only the clock to stamp.
        let nogit = |now| cargo_lines(&make_stamp(None, None, None, None, now), None, &watch);
        assert_ne!(nogit(1), nogit(2));
    }

    #[test]
    fn cargo_lines_carry_the_stamp_and_never_inject() {
        let s = make_stamp(Some(C), Some(""), None, Some("5"), 9);
        let lines = cargo_lines(&s, None, &[PathBuf::from("/x/HEAD")]);
        assert!(lines.contains(&format!("cargo:rustc-env=FL_BUILD_COMMIT={C}")));
        assert!(lines.contains(&"cargo:rustc-env=FL_BUILD_DIRTY=false".to_string()));
        assert!(lines.contains(&"cargo:rustc-env=FL_BUILD_TIME=5".to_string()));
        assert!(lines.contains(&"cargo:rerun-if-changed=/x/HEAD".to_string()));
        assert!(!lines.iter().any(|l| l.contains("FL_RELEASE_ID=")));
        let with = cargo_lines(&s, Some(" 2026.11 "), &[]);
        assert!(with.contains(&"cargo:rustc-env=FL_RELEASE_ID=2026.11".to_string()));
        for bad in ["", "  ", "a\ncargo:rustc-cfg=evil"] {
            let l = cargo_lines(&s, Some(bad), &[]);
            assert!(!l.iter().any(|x| x.contains("FL_RELEASE_ID=")), "{bad:?}");
            assert!(!l.iter().any(|x| x.contains("evil")));
        }
        let unknown = cargo_lines(&make_stamp(None, None, None, None, 1), None, &[]);
        assert!(unknown.contains(&"cargo:rustc-env=FL_BUILD_COMMIT=unknown".to_string()));
        assert!(unknown.contains(&"cargo:rustc-env=FL_BUILD_DIRTY=unknown".to_string()));
    }

    #[test]
    fn a_release_id_needs_a_tree_known_to_be_clean() {
        let has_release = |s: &Stamp| {
            cargo_lines(s, Some("2026.11"), &[])
                .iter()
                .any(|l| l.contains("FL_RELEASE_ID="))
        };
        assert!(has_release(&make_stamp(Some(C), Some(""), None, None, 1)));
        assert!(!has_release(&make_stamp(
            Some(C),
            Some(" M a\n"),
            None,
            None,
            1
        )));
        assert!(!has_release(&make_stamp(Some(C), None, None, None, 1)));
        assert!(!has_release(&make_stamp(None, None, None, None, 1)));
    }

    #[test]
    fn git_env_variables_are_scrubbed() {
        let mut cmd = Command::new("true");
        for var in [
            "GIT_DIR",
            "GIT_WORK_TREE",
            "GIT_INDEX_FILE",
            "GIT_COMMON_DIR",
            "GIT_OBJECT_DIRECTORY",
            "GIT_ALTERNATE_OBJECT_DIRECTORIES",
            "GIT_NAMESPACE",
        ] {
            cmd.env(var, "/elsewhere");
        }
        scrub_git_env(&mut cmd);
        // `get_envs` lists an `env_remove`d variable as `(name, None)`.
        let removed: Vec<_> = cmd
            .get_envs()
            .filter(|(k, v)| k.to_string_lossy().starts_with("GIT_") && v.is_none())
            .collect();
        assert_eq!(removed.len(), 7, "{removed:?}");
    }

    #[test]
    fn git_dir_finds_directories_files_and_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let plain = tmp.path().join("repo");
        std::fs::create_dir_all(plain.join(".git/refs/heads")).unwrap();
        std::fs::create_dir_all(plain.join("host")).unwrap();
        add_marker(&plain);
        assert_eq!(git_dir(&plain.join("host")), Some(plain.join(".git")));

        // A linked worktree: `.git` is a file naming the per-worktree dir, which names the
        // common dir.
        let main = tmp.path().join("main");
        let wt_git = main.join(".git/worktrees/w");
        std::fs::create_dir_all(main.join(".git/refs/heads")).unwrap();
        std::fs::create_dir_all(&wt_git).unwrap();
        std::fs::write(wt_git.join("commondir"), "../..\n").unwrap();
        std::fs::write(wt_git.join("HEAD"), "ref: refs/heads/feat\n").unwrap();
        std::fs::write(wt_git.join("index"), "").unwrap();
        std::fs::write(main.join(".git/refs/heads/feat"), format!("{C}\n")).unwrap();
        let wt = tmp.path().join("wt");
        std::fs::create_dir_all(wt.join("sub")).unwrap();
        add_marker(&wt);
        std::fs::write(wt.join(".git"), format!("gitdir: {}\n", wt_git.display())).unwrap();
        let found = git_dir(&wt.join("sub")).unwrap();
        assert_eq!(found, wt_git);
        let watch = watch_paths(&found);
        assert!(watch.contains(&wt_git.join("HEAD")));
        // Not the index: a `git add` must not rerun the script (a rerun rebuilds).
        assert!(!watch.contains(&wt_git.join("index")));
        // The branch ref lives in the COMMON dir, not the worktree's own.
        assert!(
            watch
                .iter()
                .any(|p| p.ends_with("refs/heads/feat") && p.starts_with(wt_git.join("../..")))
        );

        // A relative `gitdir:` resolves from the directory holding the file.
        let rel = tmp.path().join("rel");
        std::fs::create_dir_all(rel.join("real-git")).unwrap();
        add_marker(&rel);
        std::fs::write(rel.join(".git"), "gitdir: real-git\n").unwrap();
        assert_eq!(git_dir(&rel), Some(rel.join("real-git")));
    }

    #[test]
    fn a_git_root_without_the_workspace_marker_is_not_our_checkout() {
        // A source copy (registry, tarball) under a git-tracked home directory.
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        std::fs::create_dir_all(home.join(".git")).unwrap();
        let pkg = home.join(".cargo/registry/src/fl-cli-0.1.0");
        std::fs::create_dir_all(&pkg).unwrap();
        assert_eq!(git_dir(&pkg), None);
        assert_eq!(git_dir(&home), None);
        // Even a `.git` file is refused without the marker...
        let wt = tmp.path().join("wt");
        std::fs::create_dir_all(&wt).unwrap();
        std::fs::write(wt.join(".git"), "gitdir: /nowhere\n").unwrap();
        assert_eq!(git_dir(&wt), None);
        // ...and the marker alone, with no `.git`, is not a checkout.
        let loose = tmp.path().join("loose");
        add_marker(&loose);
        assert!(checkout_candidate(&loose, &[tmp.path().to_path_buf()]).is_none());
        // The stamp of such a tree is unknown even though git would answer for `home`.
        let s = collect_in(&pkg, &[], &[], None, 5);
        assert_eq!((s.commit.as_str(), s.dirty, s.time), (UNKNOWN, None, 5));
        // With the marker the same `.git` counts.
        add_marker(&home);
        assert_eq!(git_dir(&pkg), Some(home.join(".git")));
    }

    #[test]
    fn watch_paths_refuse_a_ref_that_climbs_out_and_skip_missing_files() {
        let tmp = tempfile::tempdir().unwrap();
        let g = tmp.path().join("g");
        std::fs::create_dir_all(&g).unwrap();
        std::fs::write(g.join("HEAD"), "ref: refs/../../secret\n").unwrap();
        assert_eq!(watch_paths(&g), vec![g.join("HEAD")]);
        // A detached HEAD names no ref.
        std::fs::write(g.join("HEAD"), format!("{C}\n")).unwrap();
        assert_eq!(watch_paths(&g), vec![g.join("HEAD")]);
    }

    #[test]
    fn collect_outside_a_checkout_is_unknown_not_a_failure() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("tarball/host");
        std::fs::create_dir_all(&dir).unwrap();
        // The ceiling keeps the search inside the temp tree, whatever sits above it.
        let s = collect_in(&dir, &[tmp.path().to_path_buf()], &[], Some("123"), 1);
        assert_eq!((s.commit.as_str(), s.dirty, s.time), (UNKNOWN, None, 123));
        let s = collect_in(&dir, &[tmp.path().to_path_buf()], &[], None, 77);
        assert_eq!((s.commit.as_str(), s.dirty, s.time), (UNKNOWN, None, 77));
    }

    #[test]
    fn collect_reads_a_real_checkout_clean_then_dirty() {
        let tmp = tempfile::tempdir().unwrap();
        let ceil = [tmp.path().to_path_buf()];
        let repo = tmp.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        if !git(&repo, &["init", "-q"]) {
            eprintln!("SKIP collect_reads_a_real_checkout_clean_then_dirty: `git init` failed");
            return;
        }
        add_marker(&repo);
        std::fs::write(repo.join("a.txt"), "a").unwrap();
        assert!(git(&repo, &["add", "."]));
        assert!(git(&repo, &["commit", "-q", "-m", "one"]));
        // No SOURCE_DATE_EPOCH: the commit time, not the clock.
        let clean = collect_in(&repo, &ceil, &[], None, 5);
        assert!(is_commit_hash(&clean.commit), "{clean:?}");
        assert_eq!(clean.dirty, Some(false));
        assert!(clean.time > 1_600_000_000 && clean.time != 5, "{clean:?}");
        // A rerun on the same HEAD with another clock reads the same stamp.
        assert_eq!(clean, collect_in(&repo, &ceil, &[], None, 999_999_999_999));
        // SOURCE_DATE_EPOCH wins over the commit time.
        assert_eq!(collect_in(&repo, &ceil, &[], Some("1000"), 5).time, 1000);
        std::fs::write(repo.join("a.txt"), "changed").unwrap();
        let dirty = collect_in(&repo, &ceil, &[], Some("1000"), 5);
        assert_eq!(dirty.commit, clean.commit);
        assert_eq!(dirty.dirty, Some(true));
        // A subdirectory of the checkout is stamped with the checkout's commit.
        let host = repo.join("host");
        std::fs::create_dir_all(&host).unwrap();
        let sub = collect_in(&host, &ceil, &[], None, 5);
        assert_eq!(sub.commit, clean.commit);
        // A linked worktree reads its own HEAD, and its watch list names the shared ref.
        let wt = tmp.path().join("wt");
        assert!(git(
            &repo,
            &["worktree", "add", "-q", "-b", "side", wt.to_str().unwrap()]
        ));
        let g = checkout_candidate(&wt, &ceil).unwrap().git_dir;
        let watch = watch_paths(&g);
        assert!(
            watch.iter().any(|p| p.ends_with("refs/heads/side")),
            "{watch:?}"
        );
        assert!(watch.iter().any(|p| p.ends_with("HEAD")));
        let w = collect_in(&wt, &ceil, &[], None, 5);
        assert_eq!(
            (w.commit.clone(), w.dirty),
            (clean.commit.clone(), Some(false))
        );
        assert_eq!(w.time, clean.time);
    }

    #[test]
    fn collect_stamps_committed_ferrohost_in_a_parent_repo() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().canonicalize().unwrap();
        if !git(&repo, &["init", "-q"]) {
            eprintln!(
                "SKIP collect_stamps_committed_ferrohost_in_a_parent_repo: `git init` failed"
            );
            return;
        }
        let unrelated = repo.join("Cargo.toml");
        std::fs::write(&unrelated, "[workspace]\n").unwrap();
        assert!(git(&repo, &["add", "."]));
        assert!(git(&repo, &["commit", "-qm", "parent workspace"]));

        let component = repo.join(MONOREPO_COMPONENT);
        add_marker(&component);
        for (file, contents) in [
            ("Cargo.lock", ""),
            (
                "Cargo.toml",
                "[workspace]\nmembers = [\"host\", \"proto\"]\n",
            ),
            ("host/Cargo.toml", "[package]\nname = \"fl-host\"\n"),
            ("host/src/main.rs", "fn main() {}\n"),
            ("proto/src/lib.rs", ""),
        ] {
            let path = component.join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, contents).unwrap();
        }

        let host = component.join("host");
        let collect = || collect_in(&host, &[], &inputs(&host, &[".", "../proto"]), None, 5);
        let unknown = make_stamp(None, None, None, None, 5);
        // A tarball copied into an unrelated repo can even have the canonical path.
        assert_eq!(collect(), unknown);
        assert!(git(&repo, &["add", MONOREPO_COMPONENT]));
        assert_eq!(collect(), unknown);
        assert!(git(&repo, &["commit", "-qm", "import FerroHost"]));

        let commit = run_git(&repo, &["rev-parse", "HEAD"]).unwrap();
        let clean = collect();
        assert_eq!(clean.commit, commit.trim());
        assert_eq!(clean.dirty, Some(false));
        assert_eq!(git_dir(&host), Some(repo.join(".git")));

        std::fs::write(&unrelated, "[workspace]\n# edited\n").unwrap();
        assert_eq!(collect(), clean);
        std::fs::write(component.join("proto/src/new.rs"), "").unwrap();
        assert_eq!(collect().dirty, Some(true));
        std::fs::remove_file(component.join("proto/src/new.rs")).unwrap();
        std::fs::remove_file(component.join("Cargo.lock")).unwrap();
        assert_eq!(collect().dirty, Some(true));

        std::fs::write(host.join(".git"), "gitdir: ../../../.git\n").unwrap();
        assert_eq!(collect(), unknown);
    }

    #[test]
    fn malformed_nested_git_directory_cannot_stamp_the_outer_checkout() {
        let tmp = tempfile::tempdir().unwrap();
        let outer = tmp.path();
        assert!(git(outer, &["init", "-q"]));
        let nested = outer.join("nested");
        for root in [outer, nested.as_path()] {
            let component = root.join(MONOREPO_COMPONENT);
            add_marker(&component);
            std::fs::create_dir_all(component.join("host")).unwrap();
            std::fs::write(component.join("host/Cargo.toml"), "").unwrap();
        }
        assert!(git(outer, &["add", "."]));
        assert!(git(outer, &["commit", "-qm", "outer checkout"]));
        std::fs::create_dir(nested.join(".git")).unwrap();

        let host = nested.join(MONOREPO_COMPONENT).join("host");
        let stamp = collect_in(&host, &[], &[], None, 5);
        assert_eq!(stamp, make_stamp(None, None, None, None, 5));
        assert!(
            !cargo_lines(&stamp, Some("outer-release"), &[])
                .iter()
                .any(|line| line.contains("FL_RELEASE_ID="))
        );
    }

    #[test]
    fn a_gitfile_cannot_claim_another_worktrees_metadata() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        assert!(git(&repo, &["init", "-q"]));
        add_marker(&repo);
        assert!(git(&repo, &["add", "."]));
        assert!(git(&repo, &["commit", "-qm", "standalone Host"]));
        let linked = tmp.path().join("linked");
        assert!(git(
            &repo,
            &["worktree", "add", "-qd", linked.to_str().unwrap()]
        ));
        assert_eq!(collect_in(&linked, &[], &[], None, 5).dirty, Some(false));

        let copy = tmp.path().join("copy");
        add_marker(&copy);
        for git_dir in [repo.join(".git"), git_dir(&linked).unwrap()] {
            std::fs::write(
                copy.join(".git"),
                format!("gitdir: {}\n", git_dir.display()),
            )
            .unwrap();
            assert_eq!(
                collect_in(&copy, &[], &[], None, 5),
                make_stamp(None, None, None, None, 5),
                "{git_dir:?}"
            );
        }
    }

    #[test]
    fn dirty_is_the_state_of_the_binarys_own_inputs() {
        let tmp = tempfile::tempdir().unwrap();
        let ceil = [tmp.path().to_path_buf()];
        let repo = tmp.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        if !git(&repo, &["init", "-q"]) {
            eprintln!("SKIP dirty_is_the_state_of_the_binarys_own_inputs: `git init` failed");
            return;
        }
        add_marker(&repo);
        for f in [
            "a/src/lib.rs",
            "b/src/lib.rs",
            "a/tests/t.rs",
            "owned[1]/src/lib.rs",
            "owned1/src/lib.rs",
            "Cargo.toml",
            "Cargo.lock",
        ] {
            let p = repo.join(f);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, "").unwrap();
        }
        assert!(git(&repo, &["add", "."]));
        assert!(git(&repo, &["commit", "-q", "-m", "one"]));
        let a = repo.join("a");
        let in_a = inputs(&a, &["."]);
        // The existing sources of the crate and the workspace files, absolute and normalised.
        assert!(
            in_a.iter()
                .all(|p| p.is_absolute() && !p.to_string_lossy().contains(".."))
        );
        assert!(in_a.iter().any(|p| p.ends_with("a/src")));
        assert!(in_a.iter().any(|p| p.ends_with("Cargo.lock")));
        assert!(!in_a.iter().any(|p| p.ends_with("b/src")));
        let dirty = |dir: &Path, crates: &[&str]| {
            collect_in(dir, &ceil, &inputs(dir, crates), None, 1).dirty
        };
        assert_eq!(dirty(&a, &["."]), Some(false));
        // A change in a crate this binary does not build from does not count...
        std::fs::write(repo.join("b/src/lib.rs"), "// edit").unwrap();
        assert_eq!(dirty(&a, &["."]), Some(false));
        // ...nor does one in its tests...
        std::fs::write(repo.join("a/tests/t.rs"), "// edit").unwrap();
        assert_eq!(dirty(&a, &["."]), Some(false));
        // ...but it does once that crate is in the closure.
        assert_eq!(dirty(&a, &[".", "../b"]), Some(true));
        // Own source, staged or not, and the lock file count; a new file counts.
        std::fs::write(repo.join("b/src/lib.rs"), "").unwrap();
        std::fs::write(repo.join("Cargo.lock"), "# edit").unwrap();
        assert_eq!(dirty(&a, &["."]), Some(true));
        assert!(git(&repo, &["checkout", "--", "Cargo.lock"]));
        assert_eq!(dirty(&a, &["."]), Some(false));
        std::fs::write(repo.join("a/src/new.rs"), "").unwrap();
        assert_eq!(dirty(&a, &["."]), Some(true));
        assert!(git(&repo, &["add", "a/src/new.rs"]));
        assert_eq!(dirty(&a, &["."]), Some(true));

        let literal = repo.join("owned[1]");
        std::fs::write(repo.join("owned1/src/lib.rs"), "// unrelated").unwrap();
        assert_eq!(dirty(&literal, &["."]), Some(false));
        std::fs::write(literal.join("src/lib.rs"), "// own input").unwrap();
        assert_eq!(dirty(&literal, &["."]), Some(true));
    }
}
