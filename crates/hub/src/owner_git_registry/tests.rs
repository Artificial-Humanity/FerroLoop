use super::*;
use fl_core::agent::AreaRecord;
use fl_core::at::At;
use fl_core::ids::{AgentId, seq_iri};
use fl_core::store::AgentRegistry;
use std::fs;
use std::os::unix::fs::symlink;

const BRANCH: &str = "refs/heads/registry";
const AMBIENT_TEST_CHILD: &str = "FL_REGISTRY_AMBIENT_TEST_CHILD";

struct Fixture(TempDir);

impl Fixture {
    fn new() -> Self {
        let fixture = Self(tempfile::tempdir().unwrap());
        fixture.git(&[
            "init",
            "--template=",
            "--object-format=sha1",
            "--initial-branch=registry",
        ]);
        fixture.write("format", b"1\n");
        fixture
    }

    fn git(&self, args: &[&str]) -> String {
        let out = Command::new(GIT)
            .current_dir(self.0.path())
            .env_clear()
            .envs(hardened_env(OsStr::new(SYSTEM_PATH)))
            .args([
                "-c",
                "user.name=Registry Fixture",
                "-c",
                "user.email=fixture@example.invalid",
                "-c",
                "commit.gpgSign=false",
            ])
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap().trim().into()
    }

    fn write(&self, path: &str, bytes: &[u8]) {
        fs::write(self.0.path().join(path), bytes).unwrap();
    }

    fn event(&self, path: &str, events: &[&RegistryEvent]) {
        let mut raw = Vec::new();
        for event in events {
            serde_json::to_writer(&mut raw, event).unwrap();
            raw.push(b'\n');
        }
        self.write(path, &raw);
    }

    fn commit(&self, subject: &str) -> String {
        self.git(&["add", "--all"]);
        self.git(&["commit", "--quiet", "--allow-empty", "-m", subject]);
        self.git(&["rev-parse", "HEAD"])
    }

    fn read(
        &self,
        branch: &str,
        bootstrap: &str,
        checkpoint: Option<&str>,
    ) -> Result<VerifiedRegistryBatch, RegistryReadError> {
        let repo = IsolatedRepo::new()?;
        let url = format!("file://{}", self.0.path().display());
        repo.fetch(Transport::LocalFile, &url, branch)?;
        repo.verify(bootstrap, checkpoint)
    }
}

fn retire_event(id: u64) -> RegistryEvent {
    RegistryEvent {
        event_id: seq_iri(id),
        at: At::from_unix_millis(1),
        by: "fixture".into(),
        kind: RegistryEventKind::AgentRetire {
            id: AgentId(seq_iri(100)),
        },
    }
}

fn area_event(id: u64) -> RegistryEvent {
    RegistryEvent {
        kind: RegistryEventKind::AreaDelete {
            area_key: "old-area".into(),
        },
        ..retire_event(id)
    }
}

#[test]
fn exact_bootstrap_and_append_return_the_full_replay_batch() {
    let fixture = Fixture::new();
    let agent = retire_event(1);
    let area = area_event(2);
    fixture.event("agents.jsonl", &[&agent]);
    let bootstrap = fixture.commit("approved bootstrap");
    let initial = fixture.read(BRANCH, &bootstrap, None).unwrap();
    assert_eq!(initial.tip_oid, bootstrap);
    assert_eq!(initial.events.as_slice(), std::slice::from_ref(&agent));

    fixture.event("areas.jsonl", &[&area]);
    let pending = fixture.commit("append first area");
    let replay = fixture.read(BRANCH, &bootstrap, Some(&pending)).unwrap();
    assert_eq!(replay.tip_oid, pending);
    assert_eq!(replay.events, [agent.clone(), area.clone()]);

    let second_agent = retire_event(3);
    fixture.event("agents.jsonl", &[&agent, &second_agent, &agent]);
    let next = fixture.commit("append second agent and repeat identical event");
    let appended = fixture.read(BRANCH, &bootstrap, Some(&pending)).unwrap();
    assert_eq!(appended.tip_oid, next);
    assert_eq!(appended.events, [agent, second_agent, area]);
}

#[test]
fn exact_bootstrap_can_replay_parent_links_beyond_64_levels() {
    let fixture = Fixture::new();
    let events = (0..=66)
        .rev()
        .map(|depth| {
            let mut area = AreaRecord::new(
                &format!("level-{depth:02}"),
                None,
                "test",
                At::from_unix_millis(1),
                "fixture",
            )
            .unwrap();
            area.parent = (depth > 0).then(|| format!("level-{:02}", depth - 1));
            RegistryEvent {
                kind: RegistryEventKind::AreaUpsert(area),
                ..retire_event(67 - depth)
            }
        })
        .collect::<Vec<_>>();
    fixture.event("areas.jsonl", &events.iter().collect::<Vec<_>>());
    let bootstrap = fixture.commit("approved deep registry bootstrap");
    let (tip_oid, events) = fixture.read(BRANCH, &bootstrap, None).unwrap().into_parts();
    assert_eq!(tip_oid, bootstrap);

    let data = tempfile::tempdir().unwrap();
    let path = data.path().join("workspace.fls");
    drop(fl_store::FerroStore::open(&path).unwrap());
    let store = fl_store::open_store_file(&path, fl_store::BackendKind::Ferro).unwrap();
    assert_eq!(
        store
            .import_owner_git_registry(&fl_store::OwnerRegistryImport {
                events: &events,
                source_id: "owner-fixture",
                tip_oid: &tip_oid,
                by: "owner",
                at: At::from_unix_millis(2),
                raise_format: true,
            })
            .unwrap(),
        67
    );
    assert_eq!(
        store
            .get_area("level-66")
            .unwrap()
            .unwrap()
            .parent
            .as_deref(),
        Some("level-65")
    );
}

#[test]
fn fetch_requires_the_exact_branch_and_refuses_other_first_parent_lines() {
    let fixture = Fixture::new();
    let bootstrap = fixture.commit("approved bootstrap");
    fixture.git(&["tag", "absent"]);
    assert!(matches!(
        fixture.read("refs/heads/absent", &bootstrap, None),
        Err(RegistryReadError::GitFailed("fetch"))
    ));

    let checkpoint = fixture.commit("known checkpoint");
    fixture.git(&["checkout", "--quiet", "-b", "side", &bootstrap]);
    let other = fixture.commit("other line before checkpoint");
    fixture.git(&["merge", "--quiet", "--no-ff", "--no-edit", "registry"]);
    fixture.git(&["branch", "--force", "registry", "HEAD"]);
    assert!(matches!(
        fixture.read(BRANCH, &bootstrap, Some(&checkpoint)),
        Err(RegistryReadError::CheckpointNotFirstParent)
    ));
    assert!(matches!(
        fixture.read(BRANCH, &checkpoint, None),
        Err(RegistryReadError::BootstrapNotFirstParent)
    ));
    let rewound = fixture.read(BRANCH, &bootstrap, Some(&other)).unwrap();
    assert_eq!(rewound.tip_oid, fixture.git(&["rev-parse", BRANCH]));
    assert!(matches!(
        fixture.read(BRANCH, &other, Some(&bootstrap)),
        Err(RegistryReadError::CheckpointNotFirstParent)
    ));
}

#[test]
fn refuses_a_rewritten_intermediate_snapshot_even_after_restoration() {
    let fixture = Fixture::new();
    let event = retire_event(1);
    fixture.event("agents.jsonl", &[&event]);
    let bootstrap = fixture.commit("approved bootstrap");
    fixture.event("agents.jsonl", &[&retire_event(2)]);
    fixture.commit("replace existing bytes");
    fixture.event("agents.jsonl", &[&event, &retire_event(3)]);
    let restored = fixture.commit("restore approved prefix");
    assert!(matches!(
        fixture.read(BRANCH, &bootstrap, Some(&restored)),
        Err(RegistryReadError::NotAppendOnly("agents.jsonl"))
    ));
}

#[test]
fn refuses_wrong_format_nonregular_and_aliased_registry_paths() {
    let fixture = Fixture::new();
    let bootstrap = fixture.commit("approved bootstrap");
    fixture.write("format", b"2\n");
    fixture.commit("unsupported format");
    assert!(matches!(
        fixture.read(BRANCH, &bootstrap, None),
        Err(RegistryReadError::UnsupportedFormat)
    ));

    fixture.git(&["reset", "--hard", &bootstrap]);
    symlink("format", fixture.0.path().join("agents.jsonl")).unwrap();
    fixture.commit("registry path is a symlink");
    assert!(matches!(
        fixture.read(BRANCH, &bootstrap, None),
        Err(RegistryReadError::InvalidRegistryObject("agents.jsonl"))
    ));

    fixture.git(&["reset", "--hard", &bootstrap]);
    fixture.write("Areas.jsonl", b"");
    fixture.commit("alternate spelling of registry path");
    assert!(matches!(
        fixture.read(BRANCH, &bootstrap, None),
        Err(RegistryReadError::InvalidRegistryObject("areas.jsonl"))
    ));
}

#[test]
fn refuses_malformed_jsonl_wrong_event_kind_and_conflicting_event_ids() {
    let fixture = Fixture::new();
    let bootstrap = fixture.commit("approved bootstrap");
    fixture.write("agents.jsonl", b"{ malformed }\n");
    fixture.commit("malformed event");
    assert!(matches!(
        fixture.read(BRANCH, &bootstrap, None),
        Err(RegistryReadError::InvalidRegistryJsonl("agents.jsonl"))
    ));

    fixture.git(&["reset", "--hard", &bootstrap]);
    fixture.event("agents.jsonl", &[&area_event(1)]);
    fixture.commit("area event in the agent log");
    assert!(matches!(
        fixture.read(BRANCH, &bootstrap, None),
        Err(RegistryReadError::InvalidRegistryJsonl("agents.jsonl"))
    ));

    fixture.git(&["reset", "--hard", &bootstrap]);
    fixture.event("agents.jsonl", &[&retire_event(1)]);
    fixture.event("areas.jsonl", &[&area_event(1)]);
    fixture.commit("different events reuse one ID");
    assert!(matches!(
        fixture.read(BRANCH, &bootstrap, None),
        Err(RegistryReadError::ConflictingEventId)
    ));
}

#[test]
fn accepts_format_one_and_complete_records_without_final_newlines() {
    let fixture = Fixture::new();
    let old_event = retire_event(1);
    let new_event = retire_event(2);
    fixture.write("format", b"1");
    fixture.write("agents.jsonl", &serde_json::to_vec(&old_event).unwrap());
    let bootstrap = fixture.commit("format one without final newlines");
    let (tip, events) = fixture.read(BRANCH, &bootstrap, None).unwrap().into_parts();
    assert_eq!(tip, bootstrap);
    assert_eq!(events.as_slice(), std::slice::from_ref(&old_event));

    fixture.write("format", b"1\n");
    fixture.event("agents.jsonl", &[&old_event, &new_event]);
    let next = fixture.commit("terminate the old line and append the next record");
    assert_eq!(
        fixture
            .read(BRANCH, &bootstrap, Some(&bootstrap))
            .unwrap()
            .into_parts(),
        (next, vec![old_event, new_event])
    );
}

#[test]
fn refuses_to_complete_an_unterminated_record_in_a_later_commit() {
    let fixture = Fixture::new();
    let bootstrap = fixture.commit("approved bootstrap");
    let event = retire_event(1);
    let complete = serde_json::to_vec(&event).unwrap();
    fixture.write("agents.jsonl", &complete[..complete.len() - 1]);
    fixture.commit("partial event");
    fixture.event("agents.jsonl", &[&event]);
    fixture.commit("complete the previous event");
    assert!(matches!(
        fixture.read(BRANCH, &bootstrap, None),
        Err(RegistryReadError::InvalidRegistryJsonl("agents.jsonl"))
    ));
}

#[test]
fn production_source_rejects_transport_and_ref_aliases() {
    let oid = "1234567890abcdef1234567890abcdef12345678";
    let key = Path::new("/protected/key");
    let hosts = Path::new("/protected/known_hosts");
    let create = |url, branch| OwnerGitRegistrySource::new(url, branch, hosts, key, oid);
    assert!(create("ssh://git@git.example.invalid/owner/registry.git", BRANCH).is_ok());
    assert!(create("ssh://git@[2001:db8::1]:2222/registry.git", BRANCH).is_ok());
    for url in [
        "https://git.example.invalid/owner/registry.git",
        "git@git.example.invalid:owner/registry.git",
        "file:///protected/registry.git",
        "ssh://git.example.invalid/registry.git",
        "ssh://git@Git.example.invalid/registry.git",
        "ssh://git@git.example.invalid:22/registry.git",
        "ssh://git@git.example.invalid/%72egistry.git",
        "ssh://git@git.example.invalid/a/../registry.git",
        "ssh://git@git.example.invalid/registry.git?mirror=1",
        "ssh://git@git.example.invalid/~/registry.git",
    ] {
        assert!(matches!(
            create(url, BRANCH),
            Err(RegistryReadError::InvalidSource("endpoint"))
        ));
    }
    for branch in [
        "registry",
        "refs/tags/registry",
        "refs/heads/*",
        "refs/heads/a:b",
    ] {
        assert!(matches!(
            create("ssh://git@git.example.invalid/registry.git", branch),
            Err(RegistryReadError::InvalidSource("branch ref"))
        ));
    }
}

#[test]
fn ambient_git_settings_cannot_affect_the_isolated_fetch() {
    if std::env::var_os(AMBIENT_TEST_CHILD).is_some() {
        let fixture = Fixture::new();
        let event = retire_event(1);
        fixture.event("agents.jsonl", &[&event]);
        let bootstrap = fixture.commit("approved bootstrap");
        let batch = fixture.read(BRANCH, &bootstrap, None).unwrap();
        assert_eq!(batch.tip_oid, bootstrap);
        assert_eq!(batch.events, [event]);
        return;
    }
    let ambient = tempfile::tempdir().unwrap();
    let config = ambient.path().join("config");
    fs::write(&config, b"[protocol \"file\"]\n\tallow = never\n").unwrap();
    let out = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "owner_git_registry::tests::ambient_git_settings_cannot_affect_the_isolated_fetch",
            "--nocapture",
        ])
        .env(AMBIENT_TEST_CHILD, "1")
        .env("GIT_CONFIG_GLOBAL", config)
        .env("GIT_CONFIG_COUNT", "1")
        .env("GIT_CONFIG_KEY_0", "protocol.file.allow")
        .env("GIT_CONFIG_VALUE_0", "never")
        .env("GIT_ALLOW_PROTOCOL", "none")
        .env("GIT_DIR", ambient.path().join("unrelated.git"))
        .env("GIT_OBJECT_DIRECTORY", ambient.path().join("objects"))
        .env(
            "GIT_ALTERNATE_OBJECT_DIRECTORIES",
            ambient.path().join("alternates"),
        )
        .env("GIT_GRAFT_FILE", ambient.path().join("grafts"))
        .env("GIT_SHALLOW_FILE", ambient.path().join("shallow"))
        .env("GIT_SSH_COMMAND", "/usr/bin/false")
        .env("PATH", "/nonexistent-registry-test")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
    assert!(String::from_utf8_lossy(&out.stdout).contains("1 passed"));
}

#[test]
fn credential_copy_refuses_symlinks_and_unprotected_paths() {
    let fixture = tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir()
        .unwrap();
    let base = fixture.path();
    let key = base.join("key");
    let file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&key)
        .unwrap();
    (&file).write_all(b"fixture identity").unwrap();
    assert_eq!(
        read_credential_beneath(File::open(base).unwrap(), Path::new("key"), true).unwrap(),
        b"fixture identity"
    );
    assert!(read_credential(Path::new("/dev/null"), true).is_err());

    symlink("key", base.join("alias")).unwrap();
    assert!(read_credential_beneath(File::open(base).unwrap(), Path::new("alias"), true).is_err());
    let parent = base.join("subdir");
    fs::create_dir(&parent).unwrap();
    fs::set_permissions(&parent, fs::Permissions::from_mode(0o770)).unwrap();
    fs::rename(&key, parent.join("key")).unwrap();
    assert!(
        read_credential_beneath(File::open(base).unwrap(), Path::new("subdir/key"), true).is_err()
    );
    fs::set_permissions(&parent, fs::Permissions::from_mode(0o700)).unwrap();
    symlink("subdir", base.join("subdir-alias")).unwrap();
    assert!(
        read_credential_beneath(
            File::open(base).unwrap(),
            Path::new("subdir-alias/key"),
            true
        )
        .is_err()
    );
    fs::set_permissions(parent.join("key"), fs::Permissions::from_mode(0o644)).unwrap();
    assert!(
        read_credential_beneath(File::open(base).unwrap(), Path::new("subdir/key"), true).is_err()
    );
}

#[test]
fn production_ssh_uses_only_the_staged_key_and_pins() {
    let argv: Vec<_> = SSH_COMMAND.split_ascii_whitespace().collect();
    assert_eq!(&argv[..3], ["/usr/bin/ssh", "-F", "/dev/null"]);
    let options: Vec<_> = argv[3..]
        .windows(2)
        .filter(|args| args[0] == "-o")
        .map(|args| args[1])
        .collect();
    for expected in [
        "BatchMode=yes",
        "IdentityAgent=none",
        "IdentitiesOnly=yes",
        "CertificateFile=none",
        "GlobalKnownHostsFile=/dev/null",
        "UpdateHostKeys=no",
        "PreferredAuthentications=publickey",
        "StrictHostKeyChecking=yes",
        "ForwardAgent=no",
    ] {
        assert!(options.contains(&expected), "{expected}");
    }
    for (option, filename) in [
        ("IdentityFile=", DEPLOY_KEY),
        ("UserKnownHostsFile=", KNOWN_HOSTS),
    ] {
        assert_eq!(
            options
                .iter()
                .filter_map(|arg| arg.strip_prefix(option))
                .collect::<Vec<_>>(),
            [filename]
        );
    }
    assert!(
        !argv.contains(&"-i"),
        "an absent -i path triggers default identities"
    );
}

#[test]
fn git_output_cannot_exceed_the_read_limit() {
    let repo = IsolatedRepo::new().unwrap();
    assert_eq!(
        repo.dir.path().metadata().unwrap().permissions().mode() & 0o777,
        0o700
    );
    assert!(matches!(
        repo.git("rev-parse", &["rev-parse", "--is-bare-repository"], None, 4),
        Err(RegistryReadError::Limit)
    ));
}
