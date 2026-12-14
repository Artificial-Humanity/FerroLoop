#[path = "../../build/stamp.rs"]
mod stamp;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

fn output(cmd: &mut Command) -> String {
    let result = cmd.output().unwrap();
    assert!(
        result.status.success(),
        "{cmd:?}: {}",
        String::from_utf8_lossy(&result.stderr)
    );
    String::from_utf8(result.stdout).unwrap().trim().to_owned()
}

struct Fixture {
    tmp: tempfile::TempDir,
}

impl Fixture {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let fixture = Self { tmp };
        let repo = fixture.repo();
        let host = repo.join("components/FerroHost/host");
        let workspace = host.parent().unwrap();
        fs::create_dir_all(host.join("src")).unwrap();
        fs::create_dir_all(workspace.join("build")).unwrap();
        fs::write(
            workspace.join("build/stamp.rs"),
            include_str!("../../build/stamp.rs"),
        )
        .unwrap();
        fs::write(
            workspace.join("Cargo.toml"),
            "[workspace]\nmembers = [\"host\"]\nresolver = \"3\"\n",
        )
        .unwrap();
        fs::write(
            host.join("Cargo.toml"),
            "[package]\nname = \"stamp-fixture\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        )
        .unwrap();
        fs::write(
            host.join("build.rs"),
            r#"#[path = "../build/stamp.rs"]
mod stamp;

fn main() {
    stamp::emit(&["."]);
    let count_path = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap()).join("count");
    let count = std::fs::read_to_string(&count_path)
        .ok()
        .and_then(|value| value.parse::<u32>().ok())
        .unwrap_or(0) + 1;
    std::fs::write(count_path, count.to_string()).unwrap();
    println!("cargo:rustc-env=FIXTURE_BUILD_COUNT={count}");
}
"#,
        )
        .unwrap();
        fs::write(
            host.join("src/main.rs"),
            r#"fn main() {
    println!(
        "{} {} {}",
        env!("FL_BUILD_COMMIT"),
        env!("FL_BUILD_DIRTY"),
        env!("FIXTURE_BUILD_COUNT"),
    );
}
"#,
        )
        .unwrap();
        fixture.git(&["init", "-q", "-b", "fixture/packed"]);
        fs::write(repo.join("parent.txt"), "initial").unwrap();
        fixture.git(&["add", "parent.txt"]);
        fixture.git(&["commit", "-qm", "parent"]);
        fixture
    }

    fn repo(&self) -> PathBuf {
        self.tmp.path().join("repo")
    }

    fn git(&self, args: &[&str]) -> String {
        let mut cmd = Command::new("git");
        stamp::scrub_git_env(&mut cmd)
            .current_dir(self.repo())
            .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
            .args(["-c", "commit.gpgsign=false"])
            .args(args);
        output(&mut cmd)
    }

    fn cargo(&self, args: &[&str], manifest: &Path) -> String {
        output(
            Command::new(env!("CARGO"))
                .args(args)
                .arg("--offline")
                .arg("--manifest-path")
                .arg(manifest)
                .current_dir(self.repo())
                .env("SOURCE_DATE_EPOCH", "123")
                .env_remove("FL_RELEASE_ID"),
        )
    }

    fn run(&self) -> String {
        let manifest = self.repo().join("components/FerroHost/host/Cargo.toml");
        let target = self.tmp.path().join("target");
        self.cargo(
            &["run", "-q", "--target-dir", target.to_str().unwrap()],
            &manifest,
        )
    }

    fn import_host(&self) -> String {
        self.git(&["add", "components/FerroHost"]);
        self.git(&["commit", "-qm", "import host"]);
        self.git(&["rev-parse", "HEAD"])
    }
}

#[test]
fn cargo_refreshes_the_stamp_after_first_import() {
    let fixture = Fixture::new();
    assert_eq!(fixture.run(), "unknown unknown 1");
    let revision = fixture.import_host();
    assert_eq!(fixture.run(), format!("{revision} false 2"));
}

#[test]
fn cargo_refreshes_the_stamp_when_a_packed_branch_gets_a_loose_ref() {
    let fixture = Fixture::new();
    let manifest = fixture.repo().join("components/FerroHost/Cargo.toml");
    fixture.cargo(&["generate-lockfile"], &manifest);
    let revision = fixture.import_host();
    fixture.git(&["pack-refs", "--all", "--prune"]);
    let loose = fixture.repo().join(".git/refs/heads/fixture/packed");
    assert!(!loose.exists());
    let initial = format!("{revision} false 1");
    assert_eq!(fixture.run(), initial);
    assert_eq!(fixture.run(), initial);

    fs::write(fixture.repo().join("parent.txt"), "changed").unwrap();
    fixture.git(&["commit", "-qam", "change parent only"]);
    assert!(loose.is_file());
    let revision = fixture.git(&["rev-parse", "HEAD"]);
    let updated = format!("{revision} false 2");
    assert_eq!(fixture.run(), updated);
    assert_eq!(fixture.run(), updated);
}
