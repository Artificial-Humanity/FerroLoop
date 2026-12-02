//! Read and verify an Owner-designated Git registry without consulting a checkout or the store.

use std::collections::BTreeMap;
use std::ffi::{CString, OsStr};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, Write};
use std::net::{Ipv4Addr, Ipv6Addr};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use fl_core::{RegistryEvent, RegistryEventKind};
use fl_exec::state_sync::decode_registry_jsonl;
use fl_install::{HARDENING, hardened_env};
use tempfile::TempDir;

use crate::runtime_matrix::{exited_unreaped, kill_group};

const GIT: &str = "/usr/bin/git";
const SYSTEM_PATH: &str = "/usr/bin:/bin";
const KNOWN_HOSTS: &str = "owner_registry_known_hosts";
const DEPLOY_KEY: &str = "owner_registry_identity";
// Git may run this through a shell. Every word is fixed, and the credential filenames are
// relative to the isolated repository. No config values are interpolated into shell text.
const SSH_COMMAND: &str = "/usr/bin/ssh -F /dev/null -T \
    -o BatchMode=yes -o PreferredAuthentications=publickey -o IdentitiesOnly=yes \
    -o IdentityAgent=none -o IdentityFile=owner_registry_identity -o CertificateFile=none \
    -o StrictHostKeyChecking=yes -o UserKnownHostsFile=owner_registry_known_hosts \
    -o GlobalKnownHostsFile=/dev/null -o UpdateHostKeys=no -o VerifyHostKeyDNS=no \
    -o CheckHostIP=no -o CanonicalizeHostname=no -o ConnectionAttempts=1 -o ConnectTimeout=10 \
    -o ProxyCommand=none -o ProxyJump=none -o ControlMaster=no -o ControlPath=none \
    -o ClearAllForwardings=yes -o ForwardAgent=no -o ForwardX11=no";

const FETCHED_REF: &str = "refs/fl-owner-registry/tip";
const READ_TIMEOUT: Duration = Duration::from_secs(90);
const MAX_FETCH_FILE_BYTES: usize = 128 * 1024 * 1024;
const MAX_CHILD_MEMORY: libc::rlim_t = 768 * 1024 * 1024;
const MAX_HISTORY_COMMITS: usize = 4096;
const MAX_TREE_LISTING_BYTES: usize = 512 * 1024;
const MAX_REGISTRY_BYTES: usize = 8 * 1024 * 1024;
const MAX_REGISTRY_EVENTS: usize = 50_000;
const MAX_CREDENTIAL_BYTES: usize = 64 * 1024;

/// Construct this only from server-owned settings. The value has no deserializer and its
/// credential paths are intentionally omitted from errors.
pub(crate) struct OwnerGitRegistrySource {
    endpoint: String,
    branch_ref: String,
    known_hosts: PathBuf,
    deploy_key: PathBuf,
    bootstrap_oid: String,
}

impl OwnerGitRegistrySource {
    pub(crate) fn new(
        endpoint: &str,
        branch_ref: &str,
        known_hosts: &Path,
        deploy_key: &Path,
        bootstrap_oid: &str,
    ) -> Result<Self, RegistryReadError> {
        if !valid_endpoint(endpoint) {
            return Err(RegistryReadError::InvalidSource("endpoint"));
        }
        if !valid_branch_ref(branch_ref) {
            return Err(RegistryReadError::InvalidSource("branch ref"));
        }
        if !known_hosts.is_absolute() || !deploy_key.is_absolute() {
            return Err(RegistryReadError::InvalidSource("credential paths"));
        }
        if !valid_oid(bootstrap_oid) {
            return Err(RegistryReadError::InvalidSource("bootstrap OID"));
        }
        Ok(Self {
            endpoint: endpoint.into(),
            branch_ref: branch_ref.into(),
            known_hosts: known_hosts.into(),
            deploy_key: deploy_key.into(),
            bootstrap_oid: bootstrap_oid.into(),
        })
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct VerifiedRegistryBatch {
    tip_oid: String,
    events: Vec<RegistryEvent>,
}

impl VerifiedRegistryBatch {
    pub(crate) fn into_parts(self) -> (String, Vec<RegistryEvent>) {
        (self.tip_oid, self.events)
    }
}

/// Messages include only fixed labels. Git/SSH diagnostics, pathnames and log bytes stay private.
#[derive(Debug, thiserror::Error)]
pub(crate) enum RegistryReadError {
    #[error("invalid Owner Git registry {0}")]
    InvalidSource(&'static str),
    #[error("Owner Git registry {0} is missing, unsafe or unreadable")]
    UnsafeCredential(&'static str),
    #[error("could not create or access the isolated Owner Git registry")]
    Isolation,
    #[error("Owner Git registry read timed out")]
    Deadline,
    #[error("Owner Git registry exceeds a read limit")]
    Limit,
    #[error("Owner Git registry git {0} failed")]
    GitFailed(&'static str),
    #[error("approved bootstrap is outside the fetched first-parent history")]
    BootstrapNotFirstParent,
    #[error("checkpoint is outside the approved first-parent history")]
    CheckpointNotFirstParent,
    #[error("unsupported Owner Git registry format")]
    UnsupportedFormat,
    #[error("invalid Owner Git registry object at {0}")]
    InvalidRegistryObject(&'static str),
    #[error("Owner Git registry {0} is not a byte-for-byte append")]
    NotAppendOnly(&'static str),
    #[error("invalid Owner Git registry JSONL at {0}")]
    InvalidRegistryJsonl(&'static str),
    #[error("Owner Git registry contains conflicting events with one event ID")]
    ConflictingEventId,
}

/// Verify the complete replay batch at one fetched tip. A prior committed or pending checkpoint
/// constrains ancestry, and all events remain available for an idempotent caller retry.
pub(crate) fn read_verified_registry(
    source: &OwnerGitRegistrySource,
    checkpoint_oid: Option<&str>,
) -> Result<VerifiedRegistryBatch, RegistryReadError> {
    if checkpoint_oid.is_some_and(|oid| !valid_oid(oid)) {
        return Err(RegistryReadError::InvalidSource("checkpoint OID"));
    }
    let repo = IsolatedRepo::new()?;
    for (source_path, filename, label, private_key) in [
        (
            source.known_hosts.as_path(),
            KNOWN_HOSTS,
            "host key pins",
            false,
        ),
        (source.deploy_key.as_path(), DEPLOY_KEY, "deploy key", true),
    ] {
        let bytes = read_credential(source_path, private_key)
            .map_err(|_| RegistryReadError::UnsafeCredential(label))?;
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(repo.dir.path().join(filename))
            .and_then(|mut file| file.write_all(&bytes))
            .map_err(|_| RegistryReadError::Isolation)?;
    }
    repo.fetch(Transport::Ssh, &source.endpoint, &source.branch_ref)?;
    for filename in [DEPLOY_KEY, KNOWN_HOSTS] {
        fs::remove_file(repo.dir.path().join(filename))
            .map_err(|_| RegistryReadError::Isolation)?;
    }
    repo.verify(&source.bootstrap_oid, checkpoint_oid)
}

fn valid_oid(oid: &str) -> bool {
    oid.len() == 40
        && oid
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

fn ascii_component(component: &str) -> bool {
    !component.is_empty()
        && component
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
}

fn valid_branch_ref(branch_ref: &str) -> bool {
    let Some(branch) = branch_ref.strip_prefix("refs/heads/") else {
        return false;
    };
    branch_ref.len() <= 255
        && !branch.contains("..")
        && !branch.ends_with('.')
        && branch
            .split('/')
            .all(|part| ascii_component(part) && !part.starts_with('.') && !part.ends_with(".lock"))
}

fn valid_endpoint(endpoint: &str) -> bool {
    if endpoint.len() > 1024 {
        return false;
    }
    let Some((authority, path)) = endpoint
        .strip_prefix("ssh://")
        .and_then(|rest| rest.split_once('/'))
    else {
        return false;
    };
    let Some((user, address)) = authority.split_once('@') else {
        return false;
    };
    user.len() <= 64
        && ascii_component(user)
        && !user.starts_with(['-', '.'])
        && valid_ssh_address(address)
        && path
            .split('/')
            .all(|part| ascii_component(part) && !matches!(part, "." | ".."))
}

fn valid_ssh_address(address: &str) -> bool {
    let port = if let Some(ipv6) = address.strip_prefix('[') {
        let Some((literal, port)) = ipv6.split_once(']') else {
            return false;
        };
        if !literal
            .parse::<Ipv6Addr>()
            .is_ok_and(|ip| ip.to_string() == literal)
        {
            return false;
        }
        port
    } else {
        let (host, port) = address.split_at(address.find(':').unwrap_or(address.len()));
        let valid_host = if host
            .bytes()
            .all(|byte| byte.is_ascii_digit() || byte == b'.')
        {
            host.parse::<Ipv4Addr>()
                .is_ok_and(|ip| ip.to_string() == host)
        } else {
            host.len() <= 253
                && host.split('.').all(|label| {
                    !label.is_empty()
                        && label.len() <= 63
                        && !label.starts_with('-')
                        && !label.ends_with('-')
                        && label.bytes().all(|byte| {
                            byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-'
                        })
                })
        };
        if !valid_host {
            return false;
        }
        port
    };
    port.is_empty()
        || port.strip_prefix(':').is_some_and(|port| {
            port.parse::<u16>()
                .is_ok_and(|number| number != 0 && number != 22 && number.to_string() == port)
        })
}

fn read_credential(path: &Path, private_key: bool) -> std::io::Result<Vec<u8>> {
    let relative = path.strip_prefix("/").map_err(std::io::Error::other)?;
    read_credential_beneath(File::open("/")?, relative, private_key)
}

fn read_credential_beneath(
    mut dir: File,
    path: &Path,
    private_key: bool,
) -> std::io::Result<Vec<u8>> {
    // SAFETY: geteuid takes no arguments and has no preconditions.
    let uid = unsafe { libc::geteuid() };
    let denied = || std::io::Error::from(std::io::ErrorKind::PermissionDenied);
    let protected = |metadata: &fs::Metadata| {
        (metadata.uid() == 0 || metadata.uid() == uid) && metadata.mode() & 0o022 == 0
    };
    let mut parts = path.components().peekable();
    while let Some(Component::Normal(part)) = parts.next() {
        if !protected(&dir.metadata()?) {
            return Err(denied());
        }
        let name = CString::new(part.as_bytes())?;
        let terminal = parts.peek().is_none();
        let kind = if terminal {
            libc::O_NONBLOCK
        } else {
            libc::O_DIRECTORY
        };
        // SAFETY: dir owns a live descriptor, and name is a NUL-terminated path component.
        let fd = unsafe {
            libc::openat(
                dir.as_raw_fd(),
                name.as_ptr(),
                libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC | kind,
            )
        };
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: a successful openat returned a new owned descriptor.
        let file = unsafe { File::from_raw_fd(fd) };
        if terminal {
            let metadata = file.metadata()?;
            if !metadata.is_file()
                || !protected(&metadata)
                || (private_key && metadata.mode() & 0o004 != 0)
            {
                return Err(denied());
            }
            let mut bytes = Vec::new();
            file.take(MAX_CREDENTIAL_BYTES as u64 + 1)
                .read_to_end(&mut bytes)?;
            if bytes.is_empty() || bytes.len() > MAX_CREDENTIAL_BYTES {
                return Err(denied());
            }
            return Ok(bytes);
        }
        dir = file;
    }
    Err(denied())
}

enum Transport {
    Ssh,
    #[cfg(test)]
    LocalFile,
}

struct IsolatedRepo {
    dir: TempDir,
    deadline: Instant,
}

impl IsolatedRepo {
    fn new() -> Result<Self, RegistryReadError> {
        let repo = Self {
            // An ambient TMPDIR must not put the Git database or SSH identity in a caller's
            // directory. The newly created directory is accessible only to the service UID.
            dir: tempfile::Builder::new()
                .prefix("fl-owner-registry-")
                .permissions(fs::Permissions::from_mode(0o700))
                .tempdir_in("/tmp")
                .map_err(|_| RegistryReadError::Isolation)?,
            deadline: Instant::now() + READ_TIMEOUT,
        };
        repo.git(
            "init",
            &["init", "--bare", "--template=", "--object-format=sha1", "."],
            None,
            4096,
        )?;
        Ok(repo)
    }

    fn fetch(
        &self,
        transport: Transport,
        endpoint: &str,
        branch_ref: &str,
    ) -> Result<(), RegistryReadError> {
        let refspec = format!("{branch_ref}:{FETCHED_REF}");
        self.git(
            "fetch",
            &[
                "-c",
                "fetch.fsckObjects=true",
                "-c",
                "fetch.unpackLimit=1",
                "-c",
                "pack.threads=1",
                "fetch",
                "--no-tags",
                "--no-auto-maintenance",
                "--no-write-fetch-head",
                "--no-recurse-submodules",
                "--refmap=",
                "--",
                endpoint,
                &refspec,
            ],
            Some(transport),
            4096,
        )?;
        Ok(())
    }

    fn verify(
        &self,
        bootstrap: &str,
        checkpoint: Option<&str>,
    ) -> Result<VerifiedRegistryBatch, RegistryReadError> {
        let tip_oid = self.tip_oid()?;
        let commits = self.git(
            "rev-list",
            &[
                "rev-list",
                "--first-parent",
                &format!("--max-count={}", MAX_HISTORY_COMMITS + 1),
                &tip_oid,
                "--",
            ],
            None,
            41 * (MAX_HISTORY_COMMITS + 1),
        )?;
        let log =
            std::str::from_utf8(&commits).map_err(|_| RegistryReadError::GitFailed("rev-list"))?;
        let mut history = Vec::new();
        for oid in log.lines() {
            if !valid_oid(oid) {
                return Err(RegistryReadError::GitFailed("rev-list"));
            }
            if history.len() == MAX_HISTORY_COMMITS {
                return Err(RegistryReadError::Limit);
            }
            history.push(oid);
            if oid == bootstrap {
                break;
            }
        }
        if history.first() != Some(&tip_oid.as_str()) {
            return Err(RegistryReadError::GitFailed("rev-list"));
        }
        if history.last() != Some(&bootstrap) {
            return Err(RegistryReadError::BootstrapNotFirstParent);
        }
        if checkpoint.is_some_and(|oid| !history.contains(&oid)) {
            return Err(RegistryReadError::CheckpointNotFirstParent);
        }

        let mut verified_format = None;
        let mut agents = RegistryLog::new("agents.jsonl");
        let mut areas = RegistryLog::new("areas.jsonl");
        for commit in history.into_iter().rev() {
            let tree = self.git(
                "ls-tree",
                &["ls-tree", "-z", "--full-tree", commit],
                None,
                MAX_TREE_LISTING_BYTES,
            )?;
            let registry = RegistryTree::parse(&tree)?;
            let format = registry
                .format
                .ok_or(RegistryReadError::UnsupportedFormat)?;
            if verified_format.as_deref() != Some(format) {
                let bytes = self.blob(format, 16)?;
                if !std::str::from_utf8(&bytes).is_ok_and(|marker| marker.trim() == "1") {
                    return Err(RegistryReadError::UnsupportedFormat);
                }
                verified_format = Some(format.to_owned());
            }
            agents.advance(self, registry.agents)?;
            areas.advance(self, registry.areas)?;
        }

        let mut events = Vec::new();
        let mut event_ids = BTreeMap::new();
        // Use the same log order as the format-1 writer's tree.
        for log in [agents, areas] {
            for event in log.decode()? {
                if let Some(&index) = event_ids.get(&event.event_id) {
                    if events[index] != event {
                        return Err(RegistryReadError::ConflictingEventId);
                    }
                    continue;
                }
                if events.len() == MAX_REGISTRY_EVENTS {
                    return Err(RegistryReadError::Limit);
                }
                event_ids.insert(event.event_id.clone(), events.len());
                events.push(event);
            }
        }
        Ok(VerifiedRegistryBatch { tip_oid, events })
    }

    fn tip_oid(&self) -> Result<String, RegistryReadError> {
        let bytes = self.git(
            "show-ref",
            &["show-ref", "--verify", "--hash", FETCHED_REF],
            None,
            41,
        )?;
        let oid = std::str::from_utf8(&bytes)
            .ok()
            .and_then(|text| text.strip_suffix('\n'))
            .filter(|oid| valid_oid(oid))
            .ok_or(RegistryReadError::GitFailed("show-ref"))?;
        Ok(oid.to_owned())
    }

    fn blob(&self, oid: &str, limit: usize) -> Result<Vec<u8>, RegistryReadError> {
        self.git("cat-file", &["cat-file", "blob", oid], None, limit)
    }

    fn git(
        &self,
        stage: &'static str,
        args: &[&str],
        transport: Option<Transport>,
        output_limit: usize,
    ) -> Result<Vec<u8>, RegistryReadError> {
        if Instant::now() >= self.deadline {
            return Err(RegistryReadError::Deadline);
        }
        let mut stdout =
            tempfile::tempfile_in(self.dir.path()).map_err(|_| RegistryReadError::Isolation)?;
        let mut command = Command::new(GIT);
        command
            .current_dir(self.dir.path())
            .env_clear()
            .envs(hardened_env(OsStr::new(SYSTEM_PATH)))
            .env("GIT_CEILING_DIRECTORIES", self.dir.path())
            .env("GIT_DISCOVERY_ACROSS_FILESYSTEM", "0")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .args([
                "--no-pager",
                "--no-replace-objects",
                "--no-optional-locks",
                "--git-dir=.",
            ]);
        for option in HARDENING {
            command.args(["-c", option]);
        }
        match transport {
            Some(Transport::Ssh) => {
                command
                    .env("GIT_ALLOW_PROTOCOL", "ssh")
                    .env("GIT_SSH_VARIANT", "ssh")
                    .env("GIT_SSH_COMMAND", SSH_COMMAND);
            }
            #[cfg(test)]
            Some(Transport::LocalFile) => {
                command.env("GIT_ALLOW_PROTOCOL", "file");
            }
            None => {}
        }
        command
            .args(args)
            .stdin(Stdio::null())
            .stdout(
                stdout
                    .try_clone()
                    .map_err(|_| RegistryReadError::Isolation)?,
            )
            .stderr(Stdio::null())
            .process_group(0);

        let file_limit = if transport.is_some() {
            MAX_FETCH_FILE_BYTES
        } else {
            (output_limit + 1).max(4096)
        };
        // SAFETY: the child hook only reads and sets process resource limits before exec.
        unsafe {
            command.pre_exec(move || {
                for (resource, limit) in [
                    (libc::RLIMIT_FSIZE, file_limit as libc::rlim_t),
                    (libc::RLIMIT_AS, MAX_CHILD_MEMORY),
                ] {
                    let mut limits = libc::rlimit {
                        rlim_cur: 0,
                        rlim_max: 0,
                    };
                    if libc::getrlimit(resource, &mut limits) != 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                    limits.rlim_max = limits.rlim_max.min(limit);
                    limits.rlim_cur = limits.rlim_cur.min(limits.rlim_max);
                    if libc::setrlimit(resource, &limits) != 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                }
                Ok(())
            });
        }
        let mut child = command
            .spawn()
            .map_err(|_| RegistryReadError::GitFailed(stage))?;
        let pid = child.id();
        let status = loop {
            match exited_unreaped(&mut child) {
                Ok(true) => break kill_group(pid, &mut child),
                Ok(false) if Instant::now() < self.deadline => {
                    std::thread::sleep(Duration::from_millis(5))
                }
                Ok(false) => {
                    let _ = kill_group(pid, &mut child);
                    return Err(RegistryReadError::Deadline);
                }
                Err(_) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(RegistryReadError::GitFailed(stage));
                }
            }
        };

        let mut bytes = Vec::new();
        stdout
            .rewind()
            .and_then(|_| stdout.take(output_limit as u64 + 1).read_to_end(&mut bytes))
            .map_err(|_| RegistryReadError::Isolation)?;
        if bytes.len() > output_limit {
            return Err(RegistryReadError::Limit);
        }
        if !status.is_ok_and(|status| status.success()) {
            return Err(RegistryReadError::GitFailed(stage));
        }
        Ok(bytes)
    }
}

#[derive(Default)]
struct RegistryTree<'a> {
    format: Option<&'a str>,
    agents: Option<&'a str>,
    areas: Option<&'a str>,
}

impl<'a> RegistryTree<'a> {
    fn parse(tree: &'a [u8]) -> Result<Self, RegistryReadError> {
        let mut result = Self::default();
        if tree.is_empty() {
            return Ok(result);
        }
        let entries = tree
            .strip_suffix(b"\0")
            .ok_or(RegistryReadError::GitFailed("ls-tree"))?;
        for entry in entries.split(|&byte| byte == 0) {
            let mut fields = entry.splitn(2, |&byte| byte == b'\t');
            let (Some(header), Some(path)) = (fields.next(), fields.next()) else {
                return Err(RegistryReadError::GitFailed("ls-tree"));
            };
            for (name, slot) in [
                ("format", &mut result.format),
                ("agents.jsonl", &mut result.agents),
                ("areas.jsonl", &mut result.areas),
            ] {
                if !path.eq_ignore_ascii_case(name.as_bytes()) {
                    continue;
                }
                let invalid = RegistryReadError::InvalidRegistryObject(name);
                if path != name.as_bytes() || slot.is_some() {
                    return Err(invalid);
                }
                let header = std::str::from_utf8(header).map_err(|_| invalid)?;
                let Some(oid) = header
                    .strip_prefix("100644 blob ")
                    .or_else(|| header.strip_prefix("100755 blob "))
                    .filter(|oid| valid_oid(oid))
                else {
                    return Err(RegistryReadError::InvalidRegistryObject(name));
                };
                *slot = Some(oid);
            }
        }
        Ok(result)
    }
}

struct RegistryLog {
    path: &'static str,
    oid: Option<String>,
    raw: Vec<u8>,
}

impl RegistryLog {
    fn new(path: &'static str) -> Self {
        Self {
            path,
            oid: None,
            raw: Vec::new(),
        }
    }

    fn advance(&mut self, repo: &IsolatedRepo, oid: Option<&str>) -> Result<(), RegistryReadError> {
        if oid == self.oid.as_deref() {
            return Ok(());
        }
        let oid = oid.ok_or(RegistryReadError::NotAppendOnly(self.path))?;
        let bytes = repo.blob(oid, MAX_REGISTRY_BYTES)?;
        let Some(appended) = bytes.strip_prefix(self.raw.as_slice()) else {
            return Err(RegistryReadError::NotAppendOnly(self.path));
        };
        // A format-1 log can omit its final newline. Any later append must still preserve that
        // final record as a separate line. This makes tip decoding cover every retained record.
        if !self.raw.is_empty()
            && !self.raw.ends_with(b"\n")
            && !appended.is_empty()
            && !appended.starts_with(b"\n")
            && !appended.starts_with(b"\r\n")
        {
            return Err(RegistryReadError::InvalidRegistryJsonl(self.path));
        }
        self.oid = Some(oid.to_owned());
        self.raw = bytes;
        Ok(())
    }

    fn decode(self) -> Result<Vec<RegistryEvent>, RegistryReadError> {
        let invalid = || RegistryReadError::InvalidRegistryJsonl(self.path);
        let events = decode_registry_jsonl(self.path, &self.raw).map_err(|_| invalid())?;
        for event in &events {
            let area = matches!(
                event.kind,
                RegistryEventKind::AreaUpsert(_) | RegistryEventKind::AreaDelete { .. }
            );
            if area != (self.path == "areas.jsonl") {
                return Err(invalid());
            }
        }
        Ok(events)
    }
}

#[cfg(test)]
mod tests;
