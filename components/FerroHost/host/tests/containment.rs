//! Pipe-child containment. Readiness is a pipe message. Sleeps are not a barrier.

use std::collections::{BTreeMap, BTreeSet};
#[cfg(unix)]
use std::io::Read;
use std::io::{BufRead, BufReader, Write};
#[cfg(unix)]
use std::path::Path;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
#[cfg(target_os = "linux")]
use std::sync::atomic::AtomicBool;
#[cfg(unix)]
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[cfg(target_os = "linux")]
use fl_host::check_pidfd_support;
use fl_host::{
    CLEANUP_DEADLINE, CleanupReport, ContainmentRefusal, HOSTED_LEADER_EXIT_GRACE, Host,
    OpenOptions, ProcessIdentity, SessionHandle, SessionPhase, TERM_GRACE, process_identity,
    read_registry,
};
#[cfg(unix)]
use fl_host::{
    CrashPoint, LeaderAnchor, STARTUP_CLEANUP_DEADLINE, SurvivorRecord, refusal,
    signal_anchored_group, write_raw_state, write_registry_fixture,
};
#[cfg(unix)]
use fl_host_proto::BlockingHostClient;
use fl_host_proto::{
    ChildState, HostConfig, HostEndpoint, SessionEpoch, SessionId, SpawnKind, SpawnSpec,
};

fn child_bin() -> String {
    env!("CARGO_BIN_EXE_fl-host-testchild").to_owned()
}

fn host_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_fl-host"))
}

fn harness() -> (tempfile::TempDir, HostEndpoint) {
    let dir = tempfile::tempdir().expect("tempdir");
    #[cfg(unix)]
    let endpoint = {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).expect("mode");
        HostEndpoint::unix(dir.path().join("h.sock")).expect("endpoint")
    };
    #[cfg(windows)]
    let endpoint = {
        use std::sync::atomic::AtomicU64;
        static SUFFIX: AtomicU64 = AtomicU64::new(0);
        let n = SUFFIX.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let suffix = format!("h-{}-{n}", std::process::id());
        HostEndpoint::windows(&suffix, &fl_host::current_user_sid().expect("sid"))
            .expect("endpoint")
    };
    #[cfg(not(any(unix, windows)))]
    let endpoint = HostEndpoint::unix(dir.path().join("h.sock")).expect("endpoint");
    (dir, endpoint)
}

fn base_opts(endpoint: &HostEndpoint) -> OpenOptions {
    let mut opts = OpenOptions::new(HostConfig::new(endpoint.clone()));
    opts.supervisor_bin = host_bin();
    opts
}

fn open_host(endpoint: &HostEndpoint) -> Host {
    Host::open(base_opts(endpoint)).expect("open")
}

fn spec(session: &str, args: &[&str]) -> SpawnSpec {
    SpawnSpec {
        session: SessionId::new(session).expect("session"),
        kind: SpawnKind::Pipe,
        argv: std::iter::once(child_bin())
            .chain(args.iter().map(|arg| (*arg).to_owned()))
            .collect(),
        cwd: std::env::temp_dir(),
        env: BTreeMap::new(),
        env_allow: BTreeSet::new(),
    }
}

#[cfg(unix)]
fn read_until(mut file: impl Read + Send + 'static, needle: &str, timeout: Duration) -> String {
    let (tx, rx) = std::sync::mpsc::channel();
    let needle = needle.to_owned();
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        let mut byte = [0u8; 1];
        loop {
            match file.read(&mut byte) {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    buf.push(byte[0]);
                    if buf
                        .windows(needle.len())
                        .any(|window| window == needle.as_bytes())
                    {
                        if byte[0] != b'\n' {
                            loop {
                                match file.read(&mut byte) {
                                    Ok(0) | Err(_) => break,
                                    Ok(_) => {
                                        buf.push(byte[0]);
                                        if byte[0] == b'\n' {
                                            break;
                                        }
                                    }
                                }
                            }
                        }
                        break;
                    }
                }
            }
        }
        let _ = tx.send(buf);
    });
    let buf = rx.recv_timeout(timeout).expect("readiness");
    String::from_utf8_lossy(&buf).into_owned()
}

fn home_var() -> &'static str {
    #[cfg(windows)]
    {
        "USERPROFILE"
    }
    #[cfg(not(windows))]
    {
        "HOME"
    }
}

fn child_pid(text: &str) -> u32 {
    let marker = "CHILD ";
    let start = text.find(marker).expect("child pid");
    let digits: String = text[start + marker.len()..]
        .chars()
        .take_while(|ch| ch.is_ascii_digit())
        .collect();
    digits.parse().expect("pid")
}

#[cfg(not(windows))]
fn same_process(pid: u32, start: u64) -> bool {
    matches!(process_identity(pid), Ok(ident) if ident.pid == pid && ident.start == start)
}

// A terminated Windows process object can still answer identity queries while a
// Session or Child holds its handle. Test execution through the process signal,
// not through object disappearance or the numeric STILL_ACTIVE exit code.
#[cfg(windows)]
struct WindowsProcessProbe {
    handle: std::os::windows::io::OwnedHandle,
    start: u64,
}

#[cfg(windows)]
impl WindowsProcessProbe {
    fn open(pid: u32) -> Option<Self> {
        use std::os::windows::io::FromRawHandle;
        use windows_sys::Win32::Foundation::{ERROR_INVALID_PARAMETER, FILETIME};
        use windows_sys::Win32::System::Threading::{
            GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
        };
        // SAFETY: OpenProcess returns a new owned handle or null.
        let raw = unsafe {
            OpenProcess(
                PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
                0,
                pid,
            )
        };
        if raw.is_null() {
            let err = std::io::Error::last_os_error();
            assert_eq!(
                err.raw_os_error(),
                Some(ERROR_INVALID_PARAMETER as i32),
                "OpenProcess({pid}) failed without proving absence: {err}"
            );
            return None;
        }
        let handle = unsafe { std::os::windows::io::OwnedHandle::from_raw_handle(raw) };
        let mut created: FILETIME = unsafe { std::mem::zeroed() };
        let mut exit: FILETIME = unsafe { std::mem::zeroed() };
        let mut kernel: FILETIME = unsafe { std::mem::zeroed() };
        let mut user: FILETIME = unsafe { std::mem::zeroed() };
        // SAFETY: the query handle is owned and all FILETIME pointers are writable.
        assert_ne!(
            unsafe { GetProcessTimes(raw, &mut created, &mut exit, &mut kernel, &mut user) },
            0,
            "GetProcessTimes({pid}): {}",
            std::io::Error::last_os_error()
        );
        let start = (u64::from(created.dwHighDateTime) << 32) | u64::from(created.dwLowDateTime);
        Some(Self { handle, start })
    }

    fn running(&self) -> bool {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Foundation::{WAIT_OBJECT_0, WAIT_TIMEOUT};
        use windows_sys::Win32::System::Threading::WaitForSingleObject;
        // SAFETY: the retained handle has SYNCHRONIZE access; timeout zero polls.
        match unsafe { WaitForSingleObject(self.handle.as_raw_handle() as _, 0) } {
            WAIT_TIMEOUT => true,
            WAIT_OBJECT_0 => false,
            other => panic!(
                "process wait failed ({other}): {}",
                std::io::Error::last_os_error()
            ),
        }
    }
}

#[cfg(windows)]
fn windows_process_running(pid: u32) -> bool {
    WindowsProcessProbe::open(pid).is_some_and(|probe| probe.running())
}

#[cfg(windows)]
fn same_process(pid: u32, start: u64) -> bool {
    WindowsProcessProbe::open(pid).is_some_and(|probe| probe.start == start && probe.running())
}

fn wait_gone(pid: u32, start: u64, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if !same_process(pid, start) {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(15));
    }
}

#[cfg(unix)]
fn kill_if_same(pid: u32, start: u64) {
    if same_process(pid, start) {
        let _ = Command::new("kill")
            .args(["-KILL", &pid.to_string()])
            .status();
    }
}

#[cfg(unix)]
struct Tracked {
    pid: u32,
    start: u64,
    reaper: Option<std::thread::JoinHandle<()>>,
}

#[cfg(unix)]
impl Tracked {
    fn spawn(mode: &str) -> (Self, String) {
        let mut cmd = Command::new(child_bin());
        cmd.arg(mode).stdout(Stdio::piped()).stderr(Stdio::null());
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            cmd.process_group(0);
        }
        let mut child = cmd.spawn().expect("canary");
        let stdout = child.stdout.take().expect("stdout");
        let needle = if mode == "grandchild" {
            " END"
        } else {
            "READY"
        };
        let text = read_until(stdout, needle, Duration::from_secs(5));
        let pid = child.id();
        let start = process_identity(pid).expect("identity").start;
        let reaper = std::thread::spawn(move || {
            let _ = child.wait();
        });
        (
            Self {
                pid,
                start,
                reaper: Some(reaper),
            },
            text,
        )
    }

    fn foreign(pid: u32) -> Self {
        let start = process_identity(pid).expect("identity").start;
        Self {
            pid,
            start,
            reaper: None,
        }
    }

    fn alive(&self) -> bool {
        same_process(self.pid, self.start)
    }
}

#[cfg(unix)]
impl Drop for Tracked {
    fn drop(&mut self) {
        kill_if_same(self.pid, self.start);
        if let Some(reaper) = self.reaper.take() {
            let _ = reaper.join();
        }
    }
}

// Unlike a saved identity, this fixture retains ownership of its child. EOF
// requests a normal exit; the owned Child also bounds failure-path cleanup.
#[cfg(target_os = "macos")]
struct EofChild {
    child: Child,
    input: Option<std::process::ChildStdin>,
    pid: u32,
    start: u64,
}

#[cfg(target_os = "macos")]
impl EofChild {
    fn spawn() -> Self {
        let mut child = Command::new(child_bin())
            .arg("echo")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("owned echo child");
        let input = child.stdin.take();
        let output = child.stdout.take().expect("stdout");
        let pid = child.id();
        let mut owned = Self {
            child,
            input,
            pid,
            start: 0,
        };
        read_until(output, "READY", Duration::from_secs(3));
        owned.start = process_identity(pid).expect("identity").start;
        owned
    }

    fn alive(&mut self) -> bool {
        self.child.try_wait().expect("child status").is_none() && same_process(self.pid, self.start)
    }

    fn release(&mut self) {
        self.input.take();
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            if let Some(status) = self.child.try_wait().expect("child status") {
                assert!(status.success(), "owned child did not exit normally");
                return;
            }
            assert!(Instant::now() < deadline, "owned child ignored stdin EOF");
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

#[cfg(target_os = "macos")]
impl Drop for EofChild {
    fn drop(&mut self) {
        self.input.take();
        if !matches!(self.child.try_wait(), Ok(Some(_))) {
            let _ = self.child.kill();
            let deadline = Instant::now() + Duration::from_secs(1);
            while Instant::now() < deadline {
                if !matches!(self.child.try_wait(), Ok(None)) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        }
    }
}

#[cfg(unix)]
fn survivor(session: &str, epoch: u64, pid: u32, start: u64) -> SurvivorRecord {
    SurvivorRecord {
        session: session.to_owned(),
        epoch,
        phase: SessionPhase::Running,
        supervisor_pid: 0,
        supervisor_start: 0,
        vendor_pid: pid,
        vendor_start: start,
        pgid: pid,
        group_leader_pid: pid,
        group_leader_start: start,
        group_leader_reaped: false,
        leader_code: None,
        leader_signal: None,
    }
}

struct Spawned {
    epoch: u64,
    vendor_pid: u32,
    vendor_start: u64,
    #[cfg(unix)]
    supervisor_pid: u32,
    #[cfg(unix)]
    supervisor_start: u64,
    #[allow(dead_code)]
    pgid: u32,
}

struct Worker {
    child: Child,
    stdin: Option<std::process::ChildStdin>,
    stdout: BufReader<std::process::ChildStdout>,
}

impl Worker {
    fn start(endpoint: &HostEndpoint, extra: &[(&str, &str)]) -> Self {
        let mut cmd = Command::new(host_bin());
        cmd.arg("--containment-worker")
            .env("FL_HOST_SOCK", endpoint.socket_path())
            .env("FL_HOST_SUPERVISOR", host_bin())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());
        for (key, value) in extra {
            cmd.env(key, value);
        }
        let mut child = cmd.spawn().expect("worker");
        let mut worker = Self {
            stdout: BufReader::new(child.stdout.take().expect("stdout")),
            stdin: Some(child.stdin.take().expect("stdin")),
            child,
        };
        let ready = worker.line().expect("worker ready");
        assert_eq!(ready, "ready", "{ready}");
        worker
    }

    fn line(&mut self) -> Option<String> {
        let mut line = String::new();
        let n = self.stdout.read_line(&mut line).ok()?;
        if n == 0 {
            None
        } else {
            Some(line.trim_end().to_owned())
        }
    }

    fn cmd(&mut self, command: &str) -> String {
        let stdin = self.stdin.as_mut().expect("stdin");
        writeln!(stdin, "{command}").expect("write");
        stdin.flush().expect("flush");
        self.line().unwrap_or_default()
    }

    #[cfg(any(target_os = "linux", windows))]
    fn close_stdin(&mut self) {
        self.stdin.take();
    }

    fn spawn_spec(&mut self, spec: &SpawnSpec) -> Spawned {
        let line = self.cmd(&format!(
            "spawn {}",
            serde_json::to_string(spec).expect("json")
        ));
        assert!(line.starts_with("ok "), "{line}");
        let mut fields = line.split_whitespace();
        fields.next();
        let _session = fields.next().expect("session");
        let epoch = fields.next().expect("epoch").parse().expect("epoch");
        let vendor_pid = fields.next().expect("vendor").parse().expect("pid");
        let vendor_start = fields.next().expect("start").parse().expect("start");
        let supervisor_pid: u32 = fields.next().expect("supervisor").parse().expect("pid");
        let supervisor_start: u64 = fields
            .next()
            .expect("supervisor start")
            .parse()
            .expect("start");
        #[cfg(not(unix))]
        let _ = (supervisor_pid, supervisor_start);
        Spawned {
            epoch,
            vendor_pid,
            vendor_start,
            #[cfg(unix)]
            supervisor_pid,
            #[cfg(unix)]
            supervisor_start,
            pgid: fields.next().expect("pgid").parse().expect("pgid"),
        }
    }

    fn sigkill(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn stdout_text(session: &SessionHandle) -> String {
    let bytes = session
        .read_stdout_until(b"isatty", Duration::from_secs(5))
        .expect("report");
    String::from_utf8_lossy(&bytes).into_owned()
}

fn report_value(text: &str) -> serde_json::Value {
    let line = text
        .lines()
        .find(|line| line.starts_with('{'))
        .expect("report json");
    serde_json::from_str(line).expect("parse report")
}

#[cfg(target_os = "linux")]
fn linux_fds(pid: u32) -> Vec<(String, u32)> {
    let dir = format!("/proc/{pid}/fd");
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let target = std::fs::read_link(entry.path())
            .map(|path| path.display().to_string())
            .unwrap_or_default();
        let info =
            std::fs::read_to_string(format!("/proc/{pid}/fdinfo/{name}")).unwrap_or_default();
        let mut mode = 0u32;
        for line in info.lines() {
            if let Some(rest) = line.strip_prefix("flags:") {
                mode = u32::from_str_radix(rest.trim(), 8).unwrap_or(0) & 3;
            }
        }
        out.push((target, mode));
    }
    out
}

#[test]
fn argv_is_not_shell_code() {
    let dir = tempfile::tempdir().expect("tempdir");
    let marker = dir.path().join("keep-me");
    std::fs::write(&marker, b"safe").expect("marker");
    let (_root, endpoint) = harness();
    let host = open_host(&endpoint);
    let shell = format!("rm -rf {}", marker.display());
    let spec = spec(
        "argv",
        &["report", "ok; rm -rf /", "$(id)", "a && b", &shell],
    );
    let session = host.spawn(&spec).expect("spawn");
    let value = report_value(&stdout_text(&session));
    assert_eq!(value["isatty"], false);
    let argv = value["argv"].as_array().expect("argv");
    let args: Vec<&str> = argv.iter().filter_map(|item| item.as_str()).collect();
    assert_eq!(args[1], "report");
    assert_eq!(args[2], "ok; rm -rf /");
    assert_eq!(args[3], "$(id)");
    assert_eq!(args[4], "a && b");
    assert_eq!(args[5], shell);
    assert_eq!(std::fs::read(&marker).expect("kept"), b"safe");
    let _ = CleanupReport { complete: true };
}

#[test]
fn env_is_explicit_and_scrubbed() {
    let (_dir, endpoint) = harness();
    let host = open_host(&endpoint);
    let session = host.spawn(&spec("env", &["report"])).expect("spawn");
    let value = report_value(&stdout_text(&session));
    assert_eq!(value["isatty"], false);
    assert!(value["env"]["PATH"].is_string());
    assert!(value["env"][home_var()].is_string());
    assert!(value["env"].get("CARGO_MANIFEST_DIR").is_none());
    let mut allowed = spec("env-allow", &["report"]);
    allowed.env.insert("PATH".into(), "/only-sentinel".into());
    allowed.env.insert("FL_HOST_SENTINEL".into(), "kept".into());
    allowed.env_allow.insert("PATH".into());
    allowed.env_allow.insert("FL_HOST_SENTINEL".into());
    let session = host.spawn(&allowed).expect("allowed");
    let value = report_value(&stdout_text(&session));
    assert_eq!(value["env"]["PATH"], "/only-sentinel");
    assert_eq!(value["env"]["FL_HOST_SENTINEL"], "kept");
    assert!(value["env"][home_var()].is_string());
    assert!(value["env"].get("CARGO_MANIFEST_DIR").is_none());
    let mut denied = spec("env-denied", &["stall"]);
    denied.env.insert("FL_HOST_SENTINEL".into(), "nope".into());
    let err = host.spawn(&denied).expect_err("denied");
    assert!(err.to_string().contains("disallowed env override"), "{err}");
    assert!(host.session_phase(&denied.session).is_none());
    assert_eq!(host.epoch_high_water(), 2);
}

#[test]
fn bad_cwd_spawns_nothing() {
    let (dir, endpoint) = harness();
    let host = open_host(&endpoint);
    let mut spec = spec("bad-cwd", &["stall"]);
    spec.cwd = dir.path().join("missing-cwd");
    let err = host.spawn(&spec).expect_err("cwd");
    assert!(host.session_phase(&spec.session).is_none(), "{err}");
    assert!(host.epoch_high_water() >= 1);
    assert!(
        read_registry(host.endpoint())
            .expect("registry")
            .sessions
            .is_empty()
    );
}

#[test]
fn exit_code_is_preserved() {
    let (_dir, endpoint) = harness();
    let host = open_host(&endpoint);
    let session = host.spawn(&spec("exit", &["exit", "41"])).expect("spawn");
    let exit = session.wait_leader(Duration::from_secs(5)).expect("leader");
    assert_eq!(exit.code, Some(41));
    assert_eq!(exit.signal, None);
    assert!(matches!(session.state(), ChildState::LeaderExited(_)));
}

#[test]
fn kill_only_one_of_two_sessions() {
    let (_dir, endpoint) = harness();
    let host = open_host(&endpoint);
    let first = host.spawn(&spec("one", &["stall"])).expect("one");
    let second = host.spawn(&spec("two", &["stall"])).expect("two");
    first
        .read_stdout_until(b"READY", Duration::from_secs(5))
        .expect("ready");
    second
        .read_stdout_until(b"READY", Duration::from_secs(5))
        .expect("ready");
    let err = host.kill(
        first.session(),
        SessionEpoch(first.epoch().0.wrapping_sub(1)),
    );
    assert!(err.expect_err("stale").to_string().contains("stale epoch"));
    assert!(same_process(first.vendor_pid(), first.vendor_start()));
    host.kill(first.session(), first.epoch()).expect("kill");
    let report = first
        .wait_cleanup(CLEANUP_DEADLINE + Duration::from_secs(2))
        .expect("cleanup");
    assert!(report.complete);
    assert!(wait_gone(
        first.vendor_pid(),
        first.vendor_start(),
        Duration::from_secs(2)
    ));
    assert!(same_process(second.vendor_pid(), second.vendor_start()));
    assert!(matches!(second.state(), ChildState::Running(_)));
}

#[test]
fn immediate_grandchild_is_contained() {
    let (_dir, endpoint) = harness();
    let host = open_host(&endpoint);
    let session = host.spawn(&spec("grand", &["grandchild"])).expect("spawn");
    let text = session
        .read_stdout_until(b" END", Duration::from_secs(5))
        .expect("child");
    let text = String::from_utf8_lossy(&text);
    let pid = child_pid(&text);
    let start = process_identity(pid).expect("child identity").start;
    session
        .read_stdout_until(b"READY", Duration::from_secs(1))
        .expect("ready");
    host.kill(session.session(), session.epoch()).expect("kill");
    let report = session
        .wait_cleanup(CLEANUP_DEADLINE + Duration::from_secs(2))
        .expect("cleanup");
    assert!(report.complete);
    assert!(wait_gone(
        session.vendor_pid(),
        session.vendor_start(),
        Duration::from_secs(2)
    ));
    assert!(
        wait_gone(pid, start, Duration::from_secs(2)),
        "grandchild escaped the group"
    );
}

#[test]
fn leader_exit_keeps_cleanup_owner() {
    let (_dir, endpoint) = harness();
    let host = open_host(&endpoint);
    let session = host.spawn(&spec("orphan", &["orphan"])).expect("spawn");
    let text = session
        .read_stdout_until(b" END", Duration::from_secs(5))
        .expect("child");
    let pid = child_pid(&String::from_utf8_lossy(&text));
    let start = process_identity(pid).expect("grandchild").start;
    let exit = session.wait_leader(Duration::from_secs(5)).expect("leader");
    assert_eq!(exit.code, Some(0));
    assert!(matches!(session.state(), ChildState::LeaderExited(_)));
    assert_eq!(
        host.session_phase(session.session()),
        Some(SessionPhase::LeaderExited)
    );
    let registry = read_registry(host.endpoint()).expect("registry");
    assert!(registry.sessions.iter().any(|record| {
        record.session == session.session().as_str() && record.phase == SessionPhase::LeaderExited
    }));
    #[cfg(unix)]
    let supervisor_start = process_identity(session.supervisor_pid())
        .expect("supervisor")
        .start;
    assert!(same_process(pid, start));
    session.request_cleanup().expect("cleanup");
    let report = session
        .wait_cleanup(CLEANUP_DEADLINE + Duration::from_secs(2))
        .expect("report");
    assert!(report.complete);
    #[cfg(unix)]
    assert!(wait_gone(
        session.supervisor_pid(),
        supervisor_start,
        Duration::from_secs(2)
    ));
    #[cfg(target_os = "linux")]
    assert!(
        wait_gone(pid, start, Duration::from_secs(2)),
        "adopted orphan was not reaped"
    );
    #[cfg(target_os = "macos")]
    {
        // No subreaper: a reparented grandchild is a residual. Do not claim adoption.
        if same_process(pid, start) {
            kill_if_same(pid, start);
        }
    }
}

#[test]
fn daemon_death_obeys_platform_contract() {
    let (_dir, endpoint) = harness();
    let mut worker = Worker::start(&endpoint, &[]);
    let spawned = worker.spawn_spec(&spec("death", &["survive-eof"]));
    let started = Instant::now();
    worker.sigkill();
    assert!(
        wait_gone(
            spawned.vendor_pid,
            spawned.vendor_start,
            CLEANUP_DEADLINE + Duration::from_secs(2)
        ),
        "stdin-EOF survivor outlived daemon death"
    );
    assert!(started.elapsed() < CLEANUP_DEADLINE + Duration::from_secs(2));
    #[cfg(unix)]
    assert!(wait_gone(
        spawned.supervisor_pid,
        spawned.supervisor_start,
        CLEANUP_DEADLINE + Duration::from_secs(2)
    ));
}

#[cfg(unix)]
#[test]
fn detached_grandchild_obeys_platform_residual() {
    let (_dir, endpoint) = harness();
    let host = open_host(&endpoint);
    let session = host.spawn(&spec("detach", &["detach"])).expect("spawn");
    let text = session
        .read_stdout_until(b" END", Duration::from_secs(5))
        .expect("child");
    let pid = child_pid(&String::from_utf8_lossy(&text));
    let ident = process_identity(pid).expect("identity");
    host.kill(session.session(), session.epoch()).expect("kill");
    let _ = session.wait_cleanup(CLEANUP_DEADLINE + Duration::from_secs(2));
    #[cfg(target_os = "linux")]
    {
        assert!(
            wait_gone(pid, ident.start, CLEANUP_DEADLINE + Duration::from_secs(1)),
            "linux subreaper left a detached grandchild"
        );
    }
    #[cfg(target_os = "macos")]
    {
        // proc_pidinfo does not pin the process. launchd adoption is the residual.
        if let Ok(now) = process_identity(pid) {
            assert_eq!(now.start, ident.start);
            assert_ne!(now.ppid, session.supervisor_pid());
            kill_if_same(pid, ident.start);
        }
    }
}

#[cfg(target_os = "linux")]
#[test]
fn linux_adopted_orphans_stay_with_their_session() {
    let (_dir, endpoint) = harness();
    let host = open_host(&endpoint);
    let alpha = host.spawn(&spec("alpha", &["orphan"])).expect("alpha");
    let beta = host.spawn(&spec("beta", &["orphan"])).expect("beta");
    let alpha_text = alpha
        .read_stdout_until(b" END", Duration::from_secs(5))
        .expect("alpha child");
    let beta_text = beta
        .read_stdout_until(b" END", Duration::from_secs(5))
        .expect("beta child");
    let alpha_pid = child_pid(&String::from_utf8_lossy(&alpha_text));
    let beta_pid = child_pid(&String::from_utf8_lossy(&beta_text));
    let alpha_start = process_identity(alpha_pid).expect("alpha identity").start;
    let beta_start = process_identity(beta_pid).expect("beta identity").start;
    alpha
        .wait_leader(Duration::from_secs(5))
        .expect("alpha leader");
    beta.wait_leader(Duration::from_secs(5))
        .expect("beta leader");
    host.kill(alpha.session(), alpha.epoch())
        .expect("kill alpha");
    assert!(
        alpha
            .wait_cleanup(CLEANUP_DEADLINE + Duration::from_secs(2))
            .expect("cleanup")
            .complete
    );
    assert!(wait_gone(alpha_pid, alpha_start, Duration::from_secs(2)));
    assert!(same_process(beta_pid, beta_start));
    assert!(matches!(beta.state(), ChildState::LeaderExited(_)));
}

#[cfg(target_os = "linux")]
#[test]
fn linux_known_and_adopted_exits_report_exact_status_once() {
    let (_dir, endpoint) = harness();
    let host = open_host(&endpoint);
    let session = host.spawn(&spec("dual", &["dual-exit"])).expect("spawn");
    let leader = session.wait_leader(Duration::from_secs(5)).expect("leader");
    assert_eq!(leader.code, Some(7));
    assert_eq!(leader.signal, None);
    let again = session
        .wait_leader(Duration::from_secs(1))
        .expect("same leader");
    assert_eq!(leader, again);
    let deadline = Instant::now() + Duration::from_secs(2);
    let descendant = loop {
        let found = session
            .descendants()
            .into_iter()
            .find(|exit| exit.code == Some(3));
        if let Some(found) = found {
            break found;
        }
        if Instant::now() >= deadline {
            panic!("missing adopted status {:?}", session.descendants());
        }
        std::thread::sleep(Duration::from_millis(15));
    };
    assert_eq!(descendant.signal, None);
    assert_eq!(
        session
            .descendants()
            .iter()
            .filter(|exit| exit.code == Some(3))
            .count(),
        1
    );
    assert!(
        session
            .descendants()
            .iter()
            .all(|exit| exit.pid != session.vendor_pid())
    );
}

#[cfg(target_os = "linux")]
#[test]
fn linux_descendant_exit_history_stays_bounded_and_retains_cleanup_exit() {
    const CHURN_EXITS: u64 = 80;

    let (_dir, endpoint) = harness();
    let host = open_host(&endpoint);
    let session = host
        .spawn(&spec("churn", &["orphan-exit-churn"]))
        .expect("spawn");
    let output = session
        .read_stdout_until(b" END", Duration::from_secs(5))
        .expect("lingering child");
    let survivor = child_pid(&String::from_utf8_lossy(&output));
    let start = process_identity(survivor).expect("survivor identity").start;
    let leader = session.wait_leader(Duration::from_secs(5)).expect("leader");
    assert_eq!(leader.code, Some(0));
    assert_eq!(
        process_identity(survivor).expect("adopted survivor").ppid,
        session.supervisor_pid()
    );

    let deadline = Instant::now() + Duration::from_secs(8);
    let history = loop {
        let history = session.descendant_exit_history();
        assert!(history.exits.len() <= fl_host::MAX_DESCENDANT_EXITS);
        if history.exits.len() as u64 + history.truncated >= CHURN_EXITS {
            break history;
        }
        assert!(Instant::now() < deadline, "churn exits: {history:?}");
        std::thread::sleep(Duration::from_millis(15));
    };
    assert_eq!(history.exits.len(), fl_host::MAX_DESCENDANT_EXITS);
    assert_eq!(
        history.truncated,
        CHURN_EXITS - fl_host::MAX_DESCENDANT_EXITS as u64
    );
    assert_eq!(session.descendants(), history.exits);
    assert!(history.exits.iter().all(|exit| exit.adopted
        && exit.pid != session.vendor_pid()
        && exit.code == Some(3)
        && exit.signal.is_none()));

    session.request_cleanup().expect("request cleanup");
    assert!(
        session
            .wait_cleanup(CLEANUP_DEADLINE + Duration::from_secs(2))
            .expect("cleanup")
            .complete
    );
    assert!(wait_gone(survivor, start, Duration::from_secs(2)));
    let cleaned = session.descendant_exit_history();
    assert_eq!(cleaned.exits.len(), fl_host::MAX_DESCENDANT_EXITS);
    assert_eq!(cleaned.truncated, history.truncated + 1);
    let last = cleaned.exits.last().expect("cleanup exit");
    assert!(last.adopted);
    assert_eq!(last.pid, survivor);
    assert!(matches!(last.signal, Some(libc::SIGTERM | libc::SIGKILL)));
    assert_eq!(
        &cleaned.exits[..cleaned.exits.len() - 1],
        &history.exits[1..]
    );
}

#[cfg(unix)]
#[test]
fn term_ignoring_child_is_killed_within_deadline() {
    let (_dir, endpoint) = harness();
    let host = open_host(&endpoint);
    let session = host.spawn(&spec("term", &["term-ignore"])).expect("spawn");
    session
        .read_stdout_until(b"READY", Duration::from_secs(5))
        .expect("ready");
    let started = Instant::now();
    session.request_cleanup().expect("cleanup");
    let exit = session
        .wait_leader(CLEANUP_DEADLINE + Duration::from_secs(2))
        .expect("leader");
    assert!(started.elapsed() < CLEANUP_DEADLINE);
    assert_eq!(exit.signal, Some(9));
    assert_eq!(exit.code, None);
    assert!(
        session
            .wait_cleanup(Duration::from_secs(2))
            .expect("report")
            .complete
    );
}

#[cfg(unix)]
#[test]
fn concurrent_exit_and_kill_preserve_identity() {
    let (_dir, endpoint) = harness();
    let host = open_host(&endpoint);
    let session = host.spawn(&spec("race", &["exit", "0"])).expect("spawn");
    let other = session.clone();
    let killer = std::thread::spawn(move || other.request_cleanup());
    let exit = session.wait_leader(Duration::from_secs(5)).expect("leader");
    killer.join().expect("join").expect("kill");
    assert_eq!(
        session.wait_leader(Duration::from_secs(1)).expect("again"),
        exit
    );
    assert!(
        session
            .descendants()
            .iter()
            .all(|item| item.pid != session.vendor_pid())
    );
    let _ = session.wait_cleanup(CLEANUP_DEADLINE + Duration::from_secs(2));
    assert!(matches!(
        session.state(),
        ChildState::LeaderExited(_) | ChildState::CleanupComplete(_)
    ));
}

#[cfg(unix)]
#[test]
fn inherited_control_writer_cannot_delay_daemon_death_cleanup() {
    let (_dir, endpoint) = harness();
    let mut worker = Worker::start(&endpoint, &[]);
    let spawned = worker.spawn_spec(&spec("inherit", &["survive-eof"]));
    #[cfg(target_os = "linux")]
    {
        let control = std::fs::read_link(format!("/proc/{}/fd/3", spawned.supervisor_pid))
            .map(|path| path.display().to_string())
            .unwrap_or_default();
        assert!(control.starts_with("pipe:"), "{control}");
        let vendor_has = linux_fds(spawned.vendor_pid)
            .iter()
            .any(|(target, _)| target == &control);
        assert!(!vendor_has, "vendor inherited the control pipe");
        let daemon_writes = linux_fds(worker.child.id())
            .iter()
            .any(|(target, mode)| target == &control && *mode == 1);
        assert!(daemon_writes, "daemon lost the control writer");
    }
    let started = Instant::now();
    worker.sigkill();
    assert!(wait_gone(
        spawned.vendor_pid,
        spawned.vendor_start,
        CLEANUP_DEADLINE + Duration::from_secs(1)
    ));
    assert!(started.elapsed() < CLEANUP_DEADLINE + Duration::from_secs(1));
}

#[cfg(unix)]
#[test]
fn lock_listener_client_fds_not_inherited_by_child() {
    let (_dir, endpoint) = harness();
    let host = open_host(&endpoint);
    let client = BlockingHostClient::connect(host.endpoint()).expect("client");
    let holder = host.spawn(&spec("holder", &["stall"])).expect("holder");
    holder
        .read_stdout_until(b"READY", Duration::from_secs(5))
        .expect("holder ready");
    let session = host.spawn(&spec("fds", &["fds"])).expect("fds");
    let text = session
        .read_stdout_until(b"END", Duration::from_secs(5))
        .expect("fds");
    let text = String::from_utf8_lossy(&text);
    for path in [
        host.endpoint().socket_path().display().to_string(),
        host.endpoint().lock_path().display().to_string(),
        host.endpoint().token_path().display().to_string(),
        host.endpoint().state_path().display().to_string(),
    ] {
        assert!(!text.contains(&path), "{path}\n{text}");
    }
    #[cfg(target_os = "linux")]
    {
        for (target, _) in linux_fds(std::process::id()) {
            if target.starts_with("socket:") {
                assert!(!text.contains(&target), "inherited {target}");
            }
        }
        let own = format!("pipe:[{}]", session.control_inode());
        let sibling = format!("pipe:[{}]", holder.control_inode());
        assert!(!text.contains(&own), "{text}");
        assert!(!text.contains(&sibling), "{text}");
        assert!(
            linux_fds(std::process::id())
                .iter()
                .any(|(target, mode)| target == &own && *mode == 1)
        );
        assert!(
            !linux_fds(session.vendor_pid())
                .iter()
                .any(|(target, _)| target == &own || target == &sibling)
        );
        assert!(
            !linux_fds(session.supervisor_pid())
                .iter()
                .any(|(target, mode)| target == &own && *mode == 1)
        );
        assert!(
            !linux_fds(session.supervisor_pid())
                .iter()
                .any(|(target, _)| target == &sibling)
        );
    }
    drop(client);
}

#[cfg(target_os = "linux")]
#[test]
fn pidfd_unavailable_refuses_spawn() {
    check_pidfd_support().expect("this kernel has pidfds");
    let _probe = PidfdSeam::probe_unavailable();
    assert_eq!(
        check_pidfd_support(),
        Err(ContainmentRefusal::PidfdUnavailable)
    );
    let (_dir, endpoint) = harness();
    let (canary, _) = Tracked::spawn("survive-eof");
    let host = Host::open(base_opts(&endpoint)).expect("open");
    let err = host.spawn(&spec("refused", &["stall"])).expect_err("pidfd");
    assert_eq!(refusal(&err), Some(ContainmentRefusal::PidfdUnavailable));
    assert!(canary.alive());
    assert_eq!(host.epoch_high_water(), 0);
    assert!(
        host.session_phase(&SessionId::new("refused").unwrap())
            .is_none()
    );
}

#[cfg(unix)]
#[test]
fn epoch_high_water_survives_and_refuses_exhaustion() {
    let (dir, endpoint) = harness();
    write_registry_fixture(&endpoint, 7, &[]).expect("fixture");
    let host = open_host(&endpoint);
    let session = host.spawn(&spec("epoch", &["stall"])).expect("spawn");
    assert_eq!(session.epoch(), SessionEpoch(8));
    session
        .read_stdout_until(b"READY", Duration::from_secs(5))
        .expect("ready");
    let err = host
        .kill(session.session(), SessionEpoch(7))
        .expect_err("stale");
    assert!(err.to_string().contains("stale epoch"));
    assert!(same_process(session.vendor_pid(), session.vendor_start()));
    host.kill(session.session(), session.epoch()).expect("kill");
    assert!(
        session
            .wait_cleanup(CLEANUP_DEADLINE + Duration::from_secs(2))
            .expect("cleanup")
            .complete
    );
    let next = host
        .spawn(&spec("epoch-next", &["exit", "0"]))
        .expect("next");
    assert_eq!(next.epoch(), SessionEpoch(9));
    drop(host);
    assert_eq!(read_registry(&endpoint).expect("registry").high_water, 9);

    let exhausted = HostEndpoint::unix(dir.path().join("exhausted.sock")).expect("endpoint");
    write_registry_fixture(&exhausted, u64::MAX, &[]).expect("max");
    let host = open_host(&exhausted);
    let err = host
        .spawn(&spec("never", &["stall"]))
        .expect_err("exhausted");
    assert_eq!(refusal(&err), Some(ContainmentRefusal::EpochExhausted));
    assert_eq!(host.epoch_high_water(), u64::MAX);
    assert_eq!(
        read_registry(&exhausted).expect("registry").high_water,
        u64::MAX
    );
}

#[cfg(unix)]
#[test]
fn daemon_sigkill_restart_cleans_recorded_survivors() {
    let (_dir, endpoint) = harness();
    let (canary, _) = Tracked::spawn("survive-eof");
    let mut worker = Worker::start(&endpoint, &[]);
    let spawned = worker.spawn_spec(&spec("restart", &["survive-eof"]));
    worker.sigkill();
    let host = open_host(&endpoint);
    assert!(wait_gone(
        spawned.vendor_pid,
        spawned.vendor_start,
        Duration::from_secs(2)
    ));
    assert!(wait_gone(
        spawned.supervisor_pid,
        spawned.supervisor_start,
        Duration::from_secs(2)
    ));
    assert!(
        canary.alive(),
        "restart cleanup signalled an unrelated process"
    );
    assert!(
        host.session_phase(&SessionId::new("restart").unwrap())
            .is_none()
    );
    let again = host
        .spawn(&spec("restart-2", &["exit", "0"]))
        .expect("admitted");
    assert!(again.epoch().0 > spawned.epoch);
    assert!(canary.alive());
}

#[cfg(unix)]
#[test]
fn leader_exit_preserves_durable_cleanup_owner() {
    let (_dir, endpoint) = harness();
    let mut worker = Worker::start(&endpoint, &[]);
    let spawned = worker.spawn_spec(&spec("owner", &["orphan"]));
    let text = worker.cmd(&format!("stdout {} 5000 END", "owner"));
    assert!(text.contains("CHILD "), "{text}");
    let grandchild = child_pid(&text);
    let grandchild_start = process_identity(grandchild)
        .map(|ident| ident.start)
        .unwrap_or(0);
    let leader = worker.cmd("leader owner 5000");
    assert!(leader.contains("Some(0)"), "{leader}");
    let phase = worker.cmd("phase owner");
    assert_eq!(phase, "ok leader_exited");
    let before = read_registry(&endpoint).expect("registry");
    assert!(before.sessions.iter().any(|record| {
        record.session == "owner"
            && record.phase == SessionPhase::LeaderExited
            && record.epoch == spawned.epoch
    }));
    assert_eq!(before.high_water, spawned.epoch);
    worker.sigkill();
    let still = read_registry(&endpoint).expect("after death");
    assert!(
        still
            .sessions
            .iter()
            .any(|record| record.session == "owner")
    );
    let host = open_host(&endpoint);
    assert!(
        host.session_phase(&SessionId::new("owner").unwrap())
            .is_none()
    );
    assert_eq!(host.epoch_high_water(), spawned.epoch);
    assert!(wait_gone(
        spawned.supervisor_pid,
        spawned.supervisor_start,
        Duration::from_secs(2)
    ));
    #[cfg(target_os = "linux")]
    {
        let _reap = ReapIfAlive::new(grandchild, grandchild_start);
        assert!(
            wait_gone(grandchild, grandchild_start, Duration::from_secs(2)),
            "adopted orphan was still running after restart"
        );
    }
    #[cfg(not(target_os = "linux"))]
    kill_if_same(grandchild, grandchild_start);
}

#[cfg(unix)]
#[test]
fn stale_pid_or_identity_mismatch_never_signals() {
    let (_dir, endpoint) = harness();
    let (leader, text) = Tracked::spawn("grandchild");
    let grandchild = Tracked::foreign(child_pid(&text));
    let (stale, _) = Tracked::spawn("survive-eof");
    let (bystander, _) = Tracked::spawn("survive-eof");
    write_registry_fixture(
        &endpoint,
        2,
        &[
            survivor("proven", 1, leader.pid, leader.start),
            survivor("stale", 2, stale.pid, stale.start.wrapping_add(11)),
        ],
    )
    .expect("fixture");
    let seen = Arc::new(Mutex::new(Vec::new()));
    let extra: Arc<Mutex<Option<Tracked>>> = Arc::new(Mutex::new(None));
    let mut opts = base_opts(&endpoint);
    let seen_hook = Arc::clone(&seen);
    let extra_hook = Arc::clone(&extra);
    opts.before_signal = Some(Arc::new(move |pid| {
        seen_hook.lock().expect("seen").push(pid);
        let mut slot = extra_hook.lock().expect("extra");
        if slot.is_none() {
            let (tracked, _) = Tracked::spawn("survive-eof");
            *slot = Some(tracked);
        }
    }));
    let started = Instant::now();
    let err = Host::open(opts).expect_err("unproven");
    assert!(started.elapsed() < STARTUP_CLEANUP_DEADLINE + Duration::from_secs(2));
    assert_eq!(refusal(&err), Some(ContainmentRefusal::IdentityUnproven));
    #[cfg(target_os = "linux")]
    assert!(
        !leader.alive(),
        "proven leader was not signalled through its pidfd"
    );
    #[cfg(target_os = "macos")]
    {
        assert!(started.elapsed() >= STARTUP_CLEANUP_DEADLINE);
        assert!(leader.alive(), "saved matching PID was signalled");
    }
    assert!(grandchild.alive(), "saved process group was signalled");
    assert!(stale.alive(), "start mismatch was signalled");
    assert!(bystander.alive());
    let seen = seen.lock().expect("seen");
    #[cfg(target_os = "linux")]
    assert!(seen.contains(&leader.pid));
    #[cfg(target_os = "macos")]
    assert!(seen.is_empty(), "macOS recovery invoked a signal hook");
    assert!(!seen.contains(&stale.pid));
    assert!(!seen.contains(&grandchild.pid));
    let spawned = extra.lock().expect("extra");
    #[cfg(target_os = "linux")]
    assert!(spawned.as_ref().expect("hook spawn").alive());
    #[cfg(target_os = "macos")]
    assert!(spawned.is_none(), "signal hook spawned an extra process");
    assert_eq!(
        signal_anchored_group(None, 15),
        Err(ContainmentRefusal::UnanchoredGroup)
    );
    let reaped = LeaderAnchor {
        pid: bystander.pid,
        start: bystander.start,
        pgid: bystander.pid,
        reaped: true,
    };
    assert_eq!(
        signal_anchored_group(Some(&reaped), 15),
        Err(ContainmentRefusal::UnanchoredGroup)
    );
    assert!(bystander.alive());
    let registry = read_registry(&endpoint).expect("kept");
    assert!(
        registry
            .alerts
            .iter()
            .any(|alert| alert.contains("unproven ownership"))
    );
    assert!(
        registry
            .sessions
            .iter()
            .any(|record| record.session == "stale")
    );
    #[cfg(target_os = "linux")]
    assert!(
        registry
            .sessions
            .iter()
            .all(|record| record.session != "proven")
    );
    #[cfg(target_os = "macos")]
    {
        assert!(
            registry
                .sessions
                .iter()
                .any(|record| record.session == "proven")
        );
        assert_eq!(registry.sessions.len(), 2);
        assert!(
            registry
                .alerts
                .iter()
                .any(|alert| alert.contains("cleanup unresolved"))
        );
    }
}

#[cfg(target_os = "linux")]
#[test]
fn restart_cleanup_isolates_sibling_sessions() {
    let (dir, endpoint) = harness();
    let (alpha, _) = Tracked::spawn("survive-eof");
    let (beta, _) = Tracked::spawn("survive-eof");
    write_registry_fixture(
        &endpoint,
        2,
        &[
            survivor("alpha", 1, alpha.pid, alpha.start),
            survivor("beta", 2, beta.pid, beta.start),
        ],
    )
    .expect("fixture");
    let hold = dir.path().join("hold");
    std::fs::create_dir(&hold).expect("hold");
    let endpoint_for_open = endpoint.clone();
    let hold_for_open = hold.clone();
    let opened = std::thread::spawn(move || {
        let mut opts = base_opts(&endpoint_for_open);
        opts.recover_hold = Some(hold_for_open);
        Host::open(opts).map(|host| host.epoch_high_water())
    });
    wait_path(&hold.join("hold-alpha"), Duration::from_secs(4));
    assert!(alpha.alive());
    assert!(beta.alive());
    std::fs::write(hold.join("go-alpha"), b"1").expect("go");
    wait_path(&hold.join("hold-beta"), Duration::from_secs(4));
    assert!(!alpha.alive(), "sibling cleanup reached alpha late");
    assert!(
        beta.alive(),
        "beta was cleaned while alpha's hold was released"
    );
    std::fs::write(hold.join("go-beta"), b"1").expect("go");
    let high_water = opened.join().expect("thread").expect("recover");
    assert_eq!(high_water, 2);
    assert!(!beta.alive());
}

#[cfg(target_os = "macos")]
#[test]
fn restart_cleanup_isolates_sibling_sessions() {
    let (dir, endpoint) = harness();
    let mut alpha = EofChild::spawn();
    let mut beta = EofChild::spawn();
    write_registry_fixture(
        &endpoint,
        2,
        &[
            survivor("alpha", 1, alpha.pid, alpha.start),
            survivor("beta", 2, beta.pid, beta.start),
        ],
    )
    .expect("fixture");
    let hold = dir.path().join("hold");
    std::fs::create_dir(&hold).expect("hold");
    let endpoint_for_open = endpoint.clone();
    let hold_for_open = hold.clone();
    let signals = Arc::new(Mutex::new(Vec::new()));
    let signals_for_open = Arc::clone(&signals);
    let (tx, rx) = std::sync::mpsc::channel();
    let started = Instant::now();
    let opened = std::thread::spawn(move || {
        let mut opts = base_opts(&endpoint_for_open);
        opts.recover_hold = Some(hold_for_open);
        opts.before_signal = Some(Arc::new(move |pid| {
            signals_for_open.lock().expect("signals").push(pid);
        }));
        let result = Host::open(opts).map(|host| host.epoch_high_water());
        let _ = tx.send(result);
    });
    wait_path(&hold.join("hold-alpha"), Duration::from_secs(4));
    assert!(alpha.alive());
    assert!(beta.alive());
    // Recovery cannot signal these recorded PIDs. The owning harness requests
    // each normal exit, one at a time, before releasing that record's hold.
    alpha.release();
    std::fs::write(hold.join("go-alpha"), b"1").expect("go");
    wait_path(&hold.join("hold-beta"), Duration::from_secs(4));
    assert!(!alpha.alive());
    assert!(beta.alive(), "alpha's release reached the sibling");
    assert!(rx.try_recv().is_err(), "recovery skipped beta's ownership");
    assert!(signals.lock().expect("signals").is_empty());
    beta.release();
    std::fs::write(hold.join("go-beta"), b"1").expect("go");
    let high_water = rx
        .recv_timeout(STARTUP_CLEANUP_DEADLINE + Duration::from_secs(2))
        .expect("startup did not finish")
        .expect("recover");
    opened.join().expect("thread");
    assert!(started.elapsed() < STARTUP_CLEANUP_DEADLINE);
    assert_eq!(high_water, 2);
    assert!(!beta.alive());
    assert!(signals.lock().expect("signals").is_empty());
    let registry = read_registry(&endpoint).expect("retired registry");
    assert!(registry.sessions.is_empty());
    assert_eq!(registry.high_water, 2);
}

#[cfg(unix)]
fn wait_path(path: &Path, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    while !path.exists() {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for {}",
            path.display()
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[cfg(unix)]
#[test]
fn spawn_record_publication_survives_crash() {
    let (dir, endpoint) = harness();
    let (canary, _) = Tracked::spawn("survive-eof");
    plant_temp(
        dir.path(),
        &survivor("planted", 1, canary.pid, canary.start),
    );
    crash_spawn(&endpoint, "before_publish");
    assert!(
        read_registry(&endpoint)
            .expect("before")
            .sessions
            .is_empty()
    );
    assert!(!publication_temp(dir.path()));
    assert!(canary.alive());
    let host = open_host(&endpoint);
    assert!(canary.alive());
    drop(host);

    crash_spawn(&endpoint, "during_temp");
    assert!(
        read_registry(&endpoint)
            .expect("during")
            .sessions
            .is_empty()
    );
    assert!(publication_temp(dir.path()));
    assert!(canary.alive());
    let host = open_host(&endpoint);
    assert!(canary.alive());
    drop(host);

    let mut worker = Worker::start(&endpoint, &[("FL_HOST_CRASH_AT", "after_publish")]);
    let _ = worker.cmd(&format!(
        "spawn {}",
        serde_json::to_string(&spec("published", &["survive-eof"])).unwrap()
    ));
    wait_worker_exit(&mut worker, Duration::from_secs(5));
    let recorded = read_registry(&endpoint).expect("after");
    let record = recorded
        .sessions
        .iter()
        .find(|record| record.session == "published")
        .expect("durable record");
    let vendor_pid = record.vendor_pid;
    let vendor_start = record.vendor_start;
    let epoch = record.epoch;
    drop(recorded);
    let host = open_host(&endpoint);
    assert!(wait_gone(vendor_pid, vendor_start, Duration::from_secs(2)));
    assert!(canary.alive());
    let next = host
        .spawn(&spec("after", &["exit", "0"]))
        .expect("new spawn");
    assert!(next.epoch().0 > epoch);
    assert!(canary.alive());
}

#[cfg(target_os = "linux")]
#[test]
fn supervisor_cleans_vendor_when_exec_ack_has_no_reader() {
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::net::UnixStream;
    use std::os::unix::process::CommandExt;

    let dir = tempfile::tempdir().expect("tempdir");
    let (mut control, supervisor_control) = UnixStream::pair().expect("control");
    let (status, supervisor_status) = UnixStream::pair().expect("status");
    status
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("status timeout");
    let null = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/null")
        .expect("stdio");
    let fds = [
        supervisor_control.as_raw_fd(),
        supervisor_status.as_raw_fd(),
        null.as_raw_fd(),
    ]
    .map(|fd| {
        let fd = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 8) };
        assert!(fd >= 8);
        unsafe { OwnedFd::from_raw_fd(fd) }
    });
    drop((supervisor_control, supervisor_status, null));
    let mut command = Command::new(host_bin());
    command
        .arg("--session-supervisor")
        .env_clear()
        .stderr(Stdio::null());
    // Map only the disposable fixture sockets and stdio into the supervisor.
    unsafe {
        command.pre_exec(move || {
            let [control, status, stdio] = fds.each_ref().map(AsRawFd::as_raw_fd);
            for (from, to) in [
                (control, 3),
                (status, 4),
                (stdio, 5),
                (stdio, 6),
                (stdio, 7),
            ] {
                if libc::dup2(from, to) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
            }
            Ok(())
        });
    }
    let mut child = command.spawn().expect("supervisor");
    drop(command);
    let supervisor = PinFixture::new(child.id());
    let spawn = serde_json::json!({
        "op": "spawn",
        "argv": [child_bin(), "survive-eof"],
        "cwd": dir.path().as_os_str().as_bytes(),
        "env": [],
        "session": "ack-closed",
        "epoch": 1,
    });
    writeln!(control, "{spawn}").expect("spawn envelope");
    let mut status = BufReader::new(status);
    let mut line = String::new();
    status.read_line(&mut line).expect("identity");
    let identity: serde_json::Value = serde_json::from_str(&line).expect("identity JSON");
    assert_eq!(identity["op"], "identity");
    let pid = u32::try_from(identity["vendor_pid"].as_u64().expect("vendor pid")).unwrap();
    let start = identity["vendor_start"].as_u64().expect("vendor start");
    let vendor = PinFixture::new(pid);
    assert!(executing(pid, start));

    // Shut down the peer for every descriptor copy, including any briefly
    // inherited by a concurrent fork before close-on-exec takes effect.
    status
        .get_ref()
        .shutdown(std::net::Shutdown::Both)
        .expect("close acknowledgement reader");
    drop(status);
    writeln!(control, "{{\"op\":\"go\"}}").expect("release vendor");
    // Keep control open so only losing the acknowledgement can request cleanup.
    let deadline = Instant::now() + CLEANUP_DEADLINE + Duration::from_secs(1);
    loop {
        if let Some(result) = child.try_wait().expect("supervisor status") {
            assert!(
                !result.success(),
                "lost acknowledgement still reports an error"
            );
            break;
        }
        assert!(
            Instant::now() < deadline,
            "supervisor did not finish cleanup"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(
        !executing(pid, start),
        "supervisor left the fixture vendor running"
    );
    drop((control, vendor, supervisor));
}

#[cfg(target_os = "linux")]
#[test]
fn unavailable_reaper_refuses_go_and_retires_survivor_record() {
    delayed_supervisor_status(StatusRelay::ReaperUnavailable);
}

#[cfg(target_os = "linux")]
#[test]
fn post_go_late_exec_ack_waits_for_owned_cleanup() {
    delayed_supervisor_status(StatusRelay::LateAck);
}

#[cfg(target_os = "linux")]
#[test]
fn post_go_lost_cleanup_report_keeps_survivor_record() {
    delayed_supervisor_status(StatusRelay::LostCleanup);
}

#[cfg(target_os = "linux")]
#[test]
fn post_go_cleanup_report_without_exec_retires_survivor_record() {
    delayed_supervisor_status(StatusRelay::CleanupFirst);
}

#[cfg(target_os = "linux")]
#[test]
fn post_go_supervisor_is_reaped_after_host_shutdown() {
    delayed_supervisor_status(StatusRelay::LateExit);
}

#[cfg(target_os = "linux")]
#[derive(Clone, Copy)]
enum StatusRelay {
    ReaperUnavailable,
    LateAck,
    LostCleanup,
    CleanupFirst,
    LateExit,
}

#[cfg(target_os = "linux")]
fn delayed_supervisor_status(relay: StatusRelay) {
    use std::os::fd::AsRawFd;
    use std::os::unix::net::UnixListener;

    let (dir, endpoint) = harness();
    let supervisor_bin = dir.path().join("supervisor-status-relay");
    std::os::unix::fs::symlink(child_bin(), &supervisor_bin).expect("relay executable");
    let hold = dir.path().join("hold-supervisor-exit");
    if matches!(relay, StatusRelay::LateExit) {
        std::fs::write(&hold, b"hold").expect("hold supervisor exit");
    }
    let listener = UnixListener::bind(dir.path().join("relay.sock")).expect("relay socket");
    listener.set_nonblocking(true).expect("bounded accept");
    let mut opts = base_opts(&endpoint);
    opts.supervisor_bin = supervisor_bin;
    let reaper_unavailable = matches!(relay, StatusRelay::ReaperUnavailable);
    opts.fail_handshake_after_publish = reaper_unavailable;
    let host = Host::open(opts).expect("open");
    let marker = dir.path().join("vendor-executed");
    let vendor_spec = if reaper_unavailable {
        spec("late-ack", &["marker", marker.to_str().unwrap()])
    } else {
        spec("late-ack", &["detach"])
    };
    let late_supervisor = std::thread::scope(|scope| {
        let spawn = scope.spawn(|| host.spawn(&vendor_spec));
        let deadline = Instant::now() + Duration::from_secs(4);
        let (stream, _) = loop {
            match listener.accept() {
                Ok(pair) => break pair,
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                    assert!(Instant::now() < deadline, "relay connection");
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(err) => panic!("relay accept: {err}"),
            }
        };
        stream
            .set_read_timeout(Some(CLEANUP_DEADLINE + Duration::from_secs(1)))
            .expect("relay read deadline");
        let control = receive_fixture_descriptor(&stream);
        let mut status = std::fs::File::from(receive_fixture_descriptor(&stream));
        let mut stream = BufReader::new(stream);
        let (identity_line, identity) = relay_message(&mut stream).expect("identity");
        let pid = |field| u32::try_from(identity[field].as_u64().expect("fixture PID")).unwrap();
        let vendor_pid = pid("vendor_pid");
        let supervisor_pid = pid("supervisor_pid");
        let supervisor_start = identity["supervisor_start"]
            .as_u64()
            .expect("supervisor start");
        let supervisor = PinFixture::new(supervisor_pid);
        let _vendor = PinFixture::new(vendor_pid);
        assert_eq!(identity["op"], "identity");
        if reaper_unavailable {
            // Keep the supervisor from consuming a stray Go. The exported
            // control reader will observe any bytes Host writes after Spawn.
            supervisor.stop_and_wait(supervisor_pid, deadline);
        }
        status
            .write_all(identity_line.as_bytes())
            .expect("identity");
        if reaper_unavailable {
            let error = spawn.join().unwrap().expect_err("reaper admission");
            assert!(
                matches!(error, fl_host_proto::HostError::Io(ref detail) if detail.contains("handshake reaper reservation")),
                "{error}"
            );
            let mut pfd = libc::pollfd {
                fd: control.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            assert_eq!(unsafe { libc::poll(&mut pfd, 1, 1000) }, 1, "control EOF");
            assert_ne!(pfd.revents & libc::POLLHUP, 0, "control writer remains");
            assert_eq!(
                std::fs::File::from(control).read(&mut [0]).unwrap(),
                0,
                "Go was written"
            );
            assert!(!marker.exists(), "vendor reached exec");
            let registry = read_registry(&endpoint).expect("registry");
            assert!(registry.high_water > 0, "identity was not published");
            assert!(
                registry.sessions.is_empty(),
                "confirmed abort must retire the row"
            );
            return None;
        }
        let (ack_line, ack) = relay_message(&mut stream).expect("ack");
        assert_eq!(ack["op"], "exec");
        assert_eq!(ack["ok"], true);
        let detached = loop {
            if let Some(child) = task_children(vendor_pid)
                .into_iter()
                .find_map(|pid| process_identity(pid).ok().filter(|child| child.pgid == pid))
            {
                break child;
            }
            assert!(Instant::now() < deadline, "detached fixture child");
            std::thread::sleep(Duration::from_millis(5));
        };
        let _detached = PinFixture::new(detached.pid);
        assert!(executing(detached.pid, detached.start));
        assert!(
            read_registry(&endpoint)
                .unwrap()
                .sessions
                .iter()
                .any(|row| { row.session == "late-ack" && row.supervisor_pid == supervisor_pid })
        );

        if matches!(relay, StatusRelay::CleanupFirst) {
            supervisor.signal(libc::SIGTERM);
        } else {
            // Hold the genuine success ACK until Host has closed admission and
            // requested cleanup. The supervisor can still report its actual result.
            let mut pfd = libc::pollfd {
                fd: control.as_raw_fd(),
                events: 0,
                revents: 0,
            };
            assert_eq!(unsafe { libc::poll(&mut pfd, 1, 6000) }, 1, "control EOF");
            assert_ne!(pfd.revents & libc::POLLHUP, 0, "control writer remains");
            let _ = status.write_all(ack_line.as_bytes());
        }
        let mut cleaned = false;
        while let Some((line, report)) = relay_message(&mut stream) {
            if report["op"] == "cleanup" {
                cleaned = report["complete"] == true;
                if !matches!(relay, StatusRelay::LostCleanup | StatusRelay::LateExit) {
                    status.write_all(line.as_bytes()).expect("relay cleanup");
                }
                break;
            }
            if !matches!(relay, StatusRelay::CleanupFirst) {
                let _ = status.write_all(line.as_bytes());
            }
        }
        drop(status);
        let error = spawn.join().unwrap().expect_err("expired admission");
        assert!(
            !executing(detached.pid, detached.start),
            "detached child survived"
        );
        assert!(cleaned, "no supervisor cleanup proof");
        let retained = read_registry(&endpoint)
            .unwrap()
            .sessions
            .iter()
            .any(|row| row.session == "late-ack");
        match relay {
            StatusRelay::ReaperUnavailable => unreachable!(),
            StatusRelay::LateAck => {
                assert!(matches!(error, fl_host_proto::HostError::FrameTimeout));
                assert!(!retained, "confirmed cleanup must retire the row");
            }
            StatusRelay::LostCleanup | StatusRelay::LateExit => {
                assert_eq!(refusal(&error), Some(ContainmentRefusal::CleanupUnresolved));
                assert!(retained, "unconfirmed cleanup must retain the row");
            }
            StatusRelay::CleanupFirst => {
                assert!(matches!(error, fl_host_proto::HostError::Protocol(_)));
                assert!(!retained, "first-frame cleanup must retire the row");
            }
        }
        matches!(relay, StatusRelay::LateExit).then_some((
            supervisor_pid,
            supervisor_start,
            supervisor,
        ))
    });
    if let Some((pid, start, _supervisor)) = late_supervisor {
        host.shutdown().expect("bounded shutdown");
        assert!(
            executing(pid, start),
            "shutdown waited for unresolved supervisor"
        );
        std::fs::remove_file(hold).expect("release supervisor exit");
        let reaped = wait_gone(pid, start, Duration::from_secs(2));
        if !reaped {
            // This is a direct child of the fixture process. Collect the red
            // control's zombie without making a passing test depend on this wait.
            let _ = unsafe { libc::waitpid(pid as i32, std::ptr::null_mut(), libc::WNOHANG) };
        }
        assert!(reaped, "late supervisor exit was not reaped");
        assert!(
            read_registry(&endpoint)
                .unwrap()
                .sessions
                .iter()
                .any(|row| { row.session == "late-ack" && row.supervisor_pid == pid })
        );
    }
}

#[cfg(target_os = "linux")]
fn relay_message(
    stream: &mut BufReader<std::os::unix::net::UnixStream>,
) -> Option<(String, serde_json::Value)> {
    let mut line = String::new();
    if stream.read_line(&mut line).expect("read supervisor frame") == 0 {
        return None;
    }
    let value = serde_json::from_str(&line).expect("supervisor frame");
    Some((line, value))
}

#[cfg(unix)]
fn plant_temp(dir: &Path, record: &SurvivorRecord) {
    let body = serde_json::json!({
        "magic": 0x464C_4831u32,
        "epoch_high_water": 1,
        "sessions": [serde_json::to_value(record).expect("record")],
        "alerts": []
    });
    std::fs::write(
        dir.join(".flh-planted"),
        serde_json::to_vec(&body).expect("json"),
    )
    .expect("plant");
}

#[cfg(unix)]
fn publication_temp(dir: &Path) -> bool {
    std::fs::read_dir(dir).expect("dir").flatten().any(|entry| {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        name.starts_with(".flh-") && name != ".flh-planted"
    })
}

#[cfg(unix)]
fn crash_spawn(endpoint: &HostEndpoint, point: &str) {
    let mut worker = Worker::start(
        endpoint,
        &[
            ("FL_HOST_CRASH_AT", point),
            ("FL_HOST_CRASH_HOLD_MS", "100"),
        ],
    );
    #[cfg(target_os = "linux")]
    let watch = GateWatch::start(worker.child.id());
    let _ = worker.cmd(&format!(
        "spawn {}",
        serde_json::to_string(&spec("crash", &["survive-eof"])).unwrap()
    ));
    wait_worker_exit(&mut worker, Duration::from_secs(5));
    #[cfg(target_os = "linux")]
    {
        let observed = watch.finish().expect("gated vendor was not observed");
        let vendor = ReapIfAlive::new(observed.vendor_pid, observed.vendor_start);
        let supervisor = ReapIfAlive::new(observed.supervisor_pid, observed.supervisor_start);
        assert!(
            wait_gone(
                observed.vendor_pid,
                observed.vendor_start,
                Duration::from_secs(2)
            ),
            "gated vendor leaked without a test-side kill"
        );
        assert!(
            wait_gone(
                observed.supervisor_pid,
                observed.supervisor_start,
                Duration::from_secs(2)
            ),
            "supervisor leaked without a test-side kill"
        );
        vendor.disarm();
        supervisor.disarm();
    }
    let _ = CrashPoint::parse(point);
}

fn wait_worker_exit(worker: &mut Worker, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    loop {
        if worker.child.try_wait().expect("wait").is_some() {
            return;
        }
        assert!(Instant::now() < deadline, "worker did not crash");
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[cfg(unix)]
#[test]
fn invalid_registry_refuses_startup_within_deadline() {
    let (_dir, endpoint) = harness();
    let (canary, _) = Tracked::spawn("survive-eof");
    write_raw_state(&endpoint, b"{").expect("corrupt");
    let started = Instant::now();
    let err = Host::open(base_opts(&endpoint)).expect_err("corrupt");
    assert!(started.elapsed() < STARTUP_CLEANUP_DEADLINE);
    assert_eq!(refusal(&err), Some(ContainmentRefusal::CorruptRegistry));
    assert!(canary.alive());
}

#[cfg(windows)]
fn assert_windows_dead_handle_is_not_running(exit_code: u32) {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::System::Threading::{GetExitCodeProcess, TerminateProcess};
    let mut child = Command::new(child_bin())
        .arg("stall")
        .stdout(Stdio::piped())
        .spawn()
        .expect("child");
    let mut line = String::new();
    BufReader::new(child.stdout.take().expect("stdout"))
        .read_line(&mut line)
        .expect("read readiness");
    assert_eq!(line.trim(), "READY");
    let pid = child.id();
    let probe = WindowsProcessProbe::open(pid).expect("live process");
    assert!(probe.running());
    assert!(same_process(pid, probe.start));
    assert!(!same_process(pid, probe.start.wrapping_add(1)));
    // SAFETY: Child owns this live process handle with termination access.
    assert_ne!(
        unsafe { TerminateProcess(child.as_raw_handle() as _, exit_code) },
        0
    );
    let status = child.wait().expect("wait");
    assert_eq!(status.code(), Some(exit_code as i32));
    // The probe pins the exited object, so an identity query still succeeds.
    assert_eq!(
        process_identity(pid).expect("retained identity").start,
        probe.start
    );
    assert!(!probe.running(), "exit {exit_code} is signalled");
    let mut observed_code = 0;
    // SAFETY: the same retained query handle has already been proved signalled.
    assert_ne!(
        unsafe { GetExitCodeProcess(probe.handle.as_raw_handle() as _, &mut observed_code) },
        0
    );
    assert_eq!(observed_code, exit_code);
    assert!(!same_process(pid, probe.start), "identity is not liveness");
    assert!(wait_gone(pid, probe.start, Duration::from_secs(1)));
    let current = WindowsProcessProbe::open(std::process::id()).expect("current process");
    assert!(current.running());
}

#[cfg(windows)]
#[test]
fn windows_terminated_process_with_retained_handle_is_not_running() {
    assert_windows_dead_handle_is_not_running(0);
}

#[cfg(windows)]
#[test]
fn windows_exit_259_with_retained_handle_is_not_running() {
    assert_windows_dead_handle_is_not_running(259);
}

#[cfg(windows)]
fn win_endpoint(suffix: &str) -> HostEndpoint {
    HostEndpoint::windows(suffix, &fl_host::current_user_sid().expect("sid")).expect("endpoint")
}

#[cfg(windows)]
fn win_worker(suffix: &str, extra: &[(&str, &str)]) -> (HostEndpoint, Worker) {
    let endpoint = win_endpoint(suffix);
    let worker = Worker::start(&endpoint, extra);
    (endpoint, worker)
}

#[cfg(windows)]
#[test]
fn windows_fault_barriers_leave_no_job_member() {
    let root = tempfile::tempdir().expect("temp");
    for point in ["windows_created", "windows_contained", "windows_running"] {
        let pidfile = root.path().join(format!("{point}.pid"));
        let marker = root.path().join(format!("{point}.mark"));
        let suffix = format!("barrier-{point}");
        let (_endpoint, mut worker) = win_worker(
            &suffix,
            &[
                ("FL_HOST_CRASH_AT", point),
                ("FL_HOST_PIDFILE", &pidfile.display().to_string()),
            ],
        );
        let spec = spec(
            &format!("job-{point}"),
            &["marker", &marker.display().to_string()],
        );
        let _ = worker.cmd(&format!("spawn {}", serde_json::to_string(&spec).unwrap()));
        wait_worker_exit(&mut worker, Duration::from_secs(5));
        let pid: u32 = std::fs::read_to_string(&pidfile)
            .expect("pidfile")
            .trim()
            .parse()
            .expect("pid");
        assert!(
            !windows_process_running(pid),
            "{point} left a running child"
        );
        if point != "windows_running" {
            assert!(!marker.exists(), "{point} resumed the child");
        }
    }
}

#[cfg(windows)]
#[test]
fn windows_spawn_failures_kill_and_wait() {
    let root = tempfile::tempdir().expect("temp");
    for inject in ["create", "membership", "resume"] {
        let pidfile = root.path().join(format!("{inject}.pid"));
        let marker = root.path().join(format!("{inject}.mark"));
        let suffix = format!("fail-{inject}");
        let (endpoint, mut worker) = win_worker(
            &suffix,
            &[
                ("FL_HOST_INJECT", inject),
                ("FL_HOST_PIDFILE", &pidfile.display().to_string()),
            ],
        );
        let spec = spec(
            &format!("fail-{inject}"),
            &["marker", &marker.display().to_string()],
        );
        let reply = worker.cmd(&format!("spawn {}", serde_json::to_string(&spec).unwrap()));
        assert!(reply.starts_with("err "), "{inject}: {reply}");
        assert!(!marker.exists(), "{inject} reached user code");
        if inject == "create" {
            assert!(!pidfile.exists());
        } else {
            let pid: u32 = std::fs::read_to_string(&pidfile)
                .expect("pid")
                .trim()
                .parse()
                .expect("pid");
            assert!(!windows_process_running(pid), "{inject} left the child");
        }
        if inject == "resume" {
            assert!(
                read_registry(&endpoint)
                    .expect("registry")
                    .sessions
                    .is_empty()
            );
            assert!(read_registry(&endpoint).expect("registry").high_water >= 1);
        }
    }
}

#[cfg(windows)]
#[test]
fn windows_siblings_do_not_share_jobs() {
    let suffix = format!("sib-{}", std::process::id());
    let (endpoint, mut worker) = win_worker(&suffix, &[]);
    let first = worker.spawn_spec(&spec("win-one", &["stall"]));
    let second = worker.spawn_spec(&spec("win-two", &["stall"]));
    let _ = worker.cmd("stdout win-one 5000 READY");
    let _ = worker.cmd("stdout win-two 5000 READY");
    let reply = worker.cmd(&format!("kill win-one {}", first.epoch));
    assert!(reply.starts_with("ok"), "{reply}");
    let cleanup = worker.cmd("cleanup win-one 8000");
    assert_eq!(cleanup, "ok true");
    assert!(!same_process(first.vendor_pid, first.vendor_start));
    assert!(same_process(second.vendor_pid, second.vendor_start));
    let _ = endpoint;
}

#[cfg(windows)]
#[test]
fn windows_leader_exit_keeps_job_until_accounting() {
    let suffix = format!("lead-{}", std::process::id());
    let (endpoint, mut worker) = win_worker(&suffix, &[]);
    let spawned = worker.spawn_spec(&spec("win-orphan", &["orphan"]));
    let text = worker.cmd("stdout win-orphan 5000 END");
    let child = child_pid(&text.replace("\\n", "\n"));
    let child_start = process_identity(child).expect("child").start;
    let leader = worker.cmd("leader win-orphan 5000");
    assert!(leader.starts_with("ok "), "{leader}");
    let phase = worker.cmd("phase win-orphan");
    assert_eq!(phase, "ok leader_exited");
    assert!(same_process(child, child_start));
    assert!(
        read_registry(&endpoint)
            .expect("registry")
            .sessions
            .iter()
            .any(|record| {
                record.session == "win-orphan" && record.phase == SessionPhase::LeaderExited
            })
    );
    let reply = worker.cmd(&format!("kill win-orphan {}", spawned.epoch));
    assert!(reply.starts_with("ok"), "{reply}");
    let cleanup = worker.cmd("cleanup win-orphan 8000");
    assert_eq!(cleanup, "ok true", "CleanupComplete before job accounting");
    assert!(!same_process(child, child_start));
    assert_eq!(worker.cmd("phase win-orphan"), "ok absent");
}

#[cfg(windows)]
#[test]
fn windows_grandchild_exits_on_job_kill_and_daemon_death() {
    let suffix = format!("die-{}", std::process::id());
    let (_endpoint, mut worker) = win_worker(&suffix, &[]);
    let spawned = worker.spawn_spec(&spec("win-grand", &["grandchild"]));
    let text = worker.cmd("stdout win-grand 5000 END");
    let child = child_pid(&text.replace("\\n", "\n"));
    let child_start = process_identity(child).expect("child").start;
    let reply = worker.cmd(&format!("kill win-grand {}", spawned.epoch));
    assert!(reply.starts_with("ok"), "{reply}");
    let cleanup = worker.cmd("cleanup win-grand 8000");
    assert_eq!(cleanup, "ok true");
    assert!(wait_gone(
        spawned.vendor_pid,
        spawned.vendor_start,
        Duration::from_secs(2)
    ));
    assert!(wait_gone(child, child_start, Duration::from_secs(2)));

    let suffix = format!("dead-{}", std::process::id());
    let (_endpoint, mut worker) = win_worker(&suffix, &[]);
    let spawned = worker.spawn_spec(&spec("win-death", &["grandchild"]));
    let text = worker.cmd("stdout win-death 5000 END");
    let child = child_pid(&text.replace("\\n", "\n"));
    let child_start = process_identity(child).expect("child").start;
    worker.sigkill();
    assert!(wait_gone(
        spawned.vendor_pid,
        spawned.vendor_start,
        CLEANUP_DEADLINE
    ));
    assert!(wait_gone(child, child_start, CLEANUP_DEADLINE));
}

#[cfg(target_os = "linux")]
struct PidfdSeam {
    probe: bool,
    kill: bool,
}

#[cfg(target_os = "linux")]
impl PidfdSeam {
    fn probe_unavailable() -> Self {
        fl_host::set_pidfd_probe_unavailable(true);
        Self {
            probe: true,
            kill: false,
        }
    }

    fn kill_unavailable() -> Self {
        fl_host::set_pidfd_kill_unavailable(true);
        Self {
            probe: false,
            kill: true,
        }
    }
}

#[cfg(target_os = "linux")]
impl Drop for PidfdSeam {
    fn drop(&mut self) {
        if self.probe {
            fl_host::set_pidfd_probe_unavailable(false);
        }
        if self.kill {
            fl_host::set_pidfd_kill_unavailable(false);
        }
    }
}

#[cfg(target_os = "linux")]
struct ReapIfAlive {
    pid: u32,
    start: u64,
    armed: AtomicBool,
}

#[cfg(target_os = "linux")]
impl ReapIfAlive {
    fn new(pid: u32, start: u64) -> Self {
        Self {
            pid,
            start,
            armed: AtomicBool::new(true),
        }
    }

    fn disarm(&self) {
        self.armed
            .store(false, std::sync::atomic::Ordering::Relaxed);
    }
}

#[cfg(target_os = "linux")]
impl Drop for ReapIfAlive {
    fn drop(&mut self) {
        if self.armed.load(std::sync::atomic::Ordering::Relaxed) {
            kill_if_same(self.pid, self.start);
        }
    }
}

#[cfg(target_os = "linux")]
struct ObservedGate {
    vendor_pid: u32,
    vendor_start: u64,
    supervisor_pid: u32,
    supervisor_start: u64,
}

#[cfg(target_os = "linux")]
struct GateWatch {
    stop: Arc<AtomicBool>,
    join: Option<std::thread::JoinHandle<Option<ObservedGate>>>,
}

#[cfg(target_os = "linux")]
impl GateWatch {
    fn start(worker: u32) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let ready = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&stop);
        let ready_flag = Arc::clone(&ready);
        let join = std::thread::spawn(move || {
            ready_flag.store(true, std::sync::atomic::Ordering::Release);
            watch_children(worker, &flag)
        });
        let deadline = Instant::now() + Duration::from_secs(2);
        while !ready.load(std::sync::atomic::Ordering::Acquire) {
            assert!(Instant::now() < deadline, "gate watcher did not start");
            std::thread::yield_now();
        }
        Self {
            stop,
            join: Some(join),
        }
    }

    fn finish(mut self) -> Option<ObservedGate> {
        self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
        self.join.take()?.join().ok()?
    }
}

#[cfg(target_os = "linux")]
fn watch_children(worker: u32, stop: &AtomicBool) -> Option<ObservedGate> {
    let mut stopped_at = None;
    loop {
        if let Some(found) = gated_children(worker) {
            return Some(found);
        }
        if stop.load(std::sync::atomic::Ordering::Acquire) {
            let started = stopped_at.get_or_insert_with(Instant::now);
            if started.elapsed() > Duration::from_millis(200) {
                return None;
            }
        }
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// Child tids of every task. A fork is listed on the thread that created it.
#[cfg(target_os = "linux")]
fn task_children(pid: u32) -> Vec<u32> {
    let mut out = Vec::new();
    let Ok(tasks) = std::fs::read_dir(format!("/proc/{pid}/task")) else {
        return out;
    };
    for task in tasks.flatten() {
        let Ok(text) = std::fs::read_to_string(task.path().join("children")) else {
            continue;
        };
        for field in text.split_whitespace() {
            let Ok(child) = field.parse::<u32>() else {
                continue;
            };
            if child != 0 && !out.contains(&child) {
                out.push(child);
            }
        }
    }
    out
}

#[cfg(target_os = "linux")]
fn gated_children(worker: u32) -> Option<ObservedGate> {
    for supervisor in task_children(worker) {
        let Ok(supervisor_ident) = process_identity(supervisor) else {
            continue;
        };
        if supervisor_ident.pid != supervisor || supervisor_ident.start == 0 {
            continue;
        }
        for vendor in task_children(supervisor) {
            let Ok(ident) = process_identity(vendor) else {
                continue;
            };
            if ident.pid != vendor || ident.pgid != ident.pid || ident.ppid != supervisor {
                continue;
            }
            return Some(ObservedGate {
                vendor_pid: ident.pid,
                vendor_start: ident.start,
                supervisor_pid: supervisor,
                supervisor_start: supervisor_ident.start,
            });
        }
    }
    None
}

#[cfg(target_os = "linux")]
fn executing(pid: u32, start: u64) -> bool {
    let Ok(text) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
        return false;
    };
    let Ok(ident) = process_identity(pid) else {
        return false;
    };
    if ident.pid != pid || ident.start != start {
        return false;
    }
    let Some(close) = text.rfind(')') else {
        return false;
    };
    !matches!(
        text[close + 1..].trim_start().chars().next(),
        None | Some('Z')
    )
}

#[cfg(target_os = "linux")]
fn read_gated(dir: &Path) -> (u32, u64, u32, u64) {
    let text = std::fs::read_to_string(dir.join("gated.pids")).expect("gated vendor identity");
    let mut fields = text.split_whitespace();
    let vendor = fields.next().expect("vendor").parse().expect("vendor");
    let vendor_start = fields.next().expect("start").parse().expect("start");
    let supervisor = fields.next().expect("supervisor").parse().expect("pid");
    let supervisor_start = fields.next().expect("start").parse().expect("start");
    (vendor, vendor_start, supervisor, supervisor_start)
}

#[cfg(target_os = "linux")]
fn stuck_opts(endpoint: &HostEndpoint) -> OpenOptions {
    let mut opts = base_opts(endpoint);
    opts.supervisor_bin = PathBuf::from(child_bin());
    opts.fail_handshake_after_publish = true;
    opts
}

#[cfg(target_os = "linux")]
#[test]
fn failed_handshake_does_not_numeric_kill() {
    let (dir, endpoint) = harness();
    let (canary, _) = Tracked::spawn("survive-eof");
    let host = Host::open(stuck_opts(&endpoint)).expect("open");
    let mut spec = spec("stuck", &["stall"]);
    spec.cwd = dir.path().to_path_buf();
    let _seam = PidfdSeam::kill_unavailable();
    let err = host.spawn(&spec).expect_err("abort");
    assert_eq!(refusal(&err), Some(ContainmentRefusal::CleanupUnresolved));
    assert!(
        read_registry(&endpoint)
            .expect("registry")
            .sessions
            .iter()
            .any(|record| record.session == "stuck")
    );
    let (vendor, vendor_start, supervisor, supervisor_start) = read_gated(dir.path());
    let _vendor = ReapIfAlive::new(vendor, vendor_start);
    let _supervisor = ReapIfAlive::new(supervisor, supervisor_start);
    assert!(
        executing(supervisor, supervisor_start),
        "supervisor was numeric-killed"
    );
    assert!(
        executing(vendor, vendor_start),
        "gated vendor was numeric-killed"
    );
    assert_eq!(process_identity(vendor).expect("vendor").ppid, supervisor);
    assert!(canary.alive());
}

#[cfg(target_os = "linux")]
#[test]
fn failed_handshake_pidfd_kills_known_vendor() {
    let (dir, endpoint) = harness();
    let (canary, _) = Tracked::spawn("survive-eof");
    let host = Host::open(stuck_opts(&endpoint)).expect("open");
    let mut spec = spec("stuck-kill", &["stall"]);
    spec.cwd = dir.path().to_path_buf();
    let err = host.spawn(&spec).expect_err("handshake");
    assert!(err.to_string().contains("handshake"), "{err}");
    assert_eq!(refusal(&err), None);
    let (vendor, vendor_start, supervisor, supervisor_start) = read_gated(dir.path());
    let vendor_reap = ReapIfAlive::new(vendor, vendor_start);
    let supervisor_reap = ReapIfAlive::new(supervisor, supervisor_start);
    assert!(wait_gone(vendor, vendor_start, Duration::from_secs(2)));
    assert!(wait_gone(
        supervisor,
        supervisor_start,
        Duration::from_secs(2)
    ));
    vendor_reap.disarm();
    supervisor_reap.disarm();
    assert!(
        read_registry(&endpoint)
            .expect("registry")
            .sessions
            .iter()
            .all(|record| record.session != "stuck-kill")
    );
    assert!(canary.alive());
}

#[cfg(windows)]
#[test]
fn windows_cleanup_deadline_starts_when_cleanup_is_requested() {
    let hold = tempfile::NamedTempFile::new().expect("hold");
    let suffix = format!("clk-{}", std::process::id());
    let (endpoint, mut worker) = win_worker(
        &suffix,
        &[("FL_HOST_JOB_HOLD", &hold.path().display().to_string())],
    );
    let spawned = worker.spawn_spec(&spec("held", &["stall"]));
    let _ = worker.cmd("stdout held 5000 READY");
    std::thread::sleep(CLEANUP_DEADLINE + Duration::from_millis(300));
    let killed = worker.cmd(&format!("kill held {}", spawned.epoch));
    assert_eq!(killed, "ok", "{killed}");
    let early = worker.cmd("cleanup held 800");
    assert!(
        early.starts_with("err "),
        "cleanup clock was already expired at kill: {early}"
    );
    let later = worker.cmd(&format!(
        "cleanup held {}",
        CLEANUP_DEADLINE.as_millis() + 1500
    ));
    assert_eq!(later, "ok false", "{later}");
    assert_ne!(worker.cmd("phase held"), "ok absent");
    // The hold stays for shutdown. Dropping it would let accounting look quiet and hide a wedged join.
    worker.close_stdin();
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        if worker.child.try_wait().expect("wait").is_some() {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "shutdown joined unresolved windows cleanup forever"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    let registry = read_registry(&endpoint).expect("registry");
    assert!(
        registry
            .alerts
            .iter()
            .any(|alert| alert == "cleanup unresolved")
    );
    assert!(
        registry
            .sessions
            .iter()
            .any(|record| record.session == "held"),
        "unresolved cleanup retired the session"
    );
}

#[test]
fn containment_types_stay_public() {
    let _ = (
        Duration::from_secs(1),
        HOSTED_LEADER_EXIT_GRACE,
        CleanupReport { complete: false },
        ContainmentRefusal::PidfdUnavailable,
        Host::open,
        OpenOptions::new,
        SessionHandle::epoch,
        ProcessIdentity {
            pid: 1,
            ppid: 1,
            pgid: 1,
            start: 1,
        },
    );
}

#[cfg(target_os = "linux")]
#[test]
fn dead_supervisor_with_live_pipe_survivor_does_not_block_shutdown() {
    let (_dir, endpoint) = harness();
    let mut worker = Worker::start(&endpoint, &[]);
    let spawned = worker.spawn_spec(&spec("pipe-survivor", &["stall"]));
    assert!(
        worker
            .cmd("stdout pipe-survivor 5000 READY")
            .starts_with("ok ")
    );
    // Retained pidfds keep fixture cleanup from retargeting a reused numeric pid.
    let vendor = PinFixture::new(spawned.vendor_pid);
    let supervisor = PinFixture::new(spawned.supervisor_pid);
    supervisor.kill();
    assert_eq!(worker.cmd("cleanup pipe-survivor 3000"), "ok false");
    assert!(executing(spawned.vendor_pid, spawned.vendor_start));
    worker.close_stdin();
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        if worker.child.try_wait().expect("wait").is_some() {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "shutdown blocked on surviving stdout/stderr pipe"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(
        executing(spawned.vendor_pid, spawned.vendor_start),
        "shutdown must not claim or force unresolved cleanup"
    );
    let registry = read_registry(&endpoint).expect("registry");
    assert!(
        registry
            .sessions
            .iter()
            .any(|row| row.session == "pipe-survivor" && row.vendor_start == spawned.vendor_start)
    );
    assert!(
        registry
            .alerts
            .iter()
            .any(|alert| alert == "cleanup unresolved")
    );
    drop(vendor);
}

#[cfg(target_os = "linux")]
#[test]
fn stopped_supervisor_does_not_block_shutdown_and_is_reaped_after_resume() {
    let (_dir, endpoint) = harness();
    let host = open_host(&endpoint);
    let session = host
        .spawn(&spec("stopped-supervisor", &["stall"]))
        .expect("spawn standby fixture");
    session
        .read_stdout_until(b"READY", Duration::from_secs(3))
        .expect("standby readiness");
    let record = read_registry(&endpoint)
        .expect("registry")
        .sessions
        .into_iter()
        .next()
        .expect("survivor record");
    let _vendor = PinFixture::new(record.vendor_pid);
    let supervisor = PinFixture::new(record.supervisor_pid);
    supervisor.stop_and_wait(
        record.supervisor_pid,
        Instant::now() + Duration::from_secs(3),
    );

    let (done, result) = std::sync::mpsc::channel();
    let started = Instant::now();
    std::thread::spawn(move || {
        let _ = done.send(host.shutdown());
    });
    result
        .recv_timeout(CLEANUP_DEADLINE + Duration::from_secs(3))
        .expect("shutdown waited on a live supervisor")
        .expect("shutdown");
    assert!(started.elapsed() >= CLEANUP_DEADLINE);
    assert_eq!(
        session
            .wait_cleanup(Duration::ZERO)
            .expect("cleanup status"),
        CleanupReport { complete: false }
    );
    let retained = read_registry(&endpoint).expect("retained registry");
    assert_eq!(retained.sessions.as_slice(), std::slice::from_ref(&record));
    assert!(
        retained
            .alerts
            .iter()
            .any(|alert| alert == "cleanup unresolved")
    );
    assert!(executing(record.vendor_pid, record.vendor_start));
    assert!(executing(record.supervisor_pid, record.supervisor_start));

    // The embedded Host is gone. Its exact child still has a reaper, and
    // supervision can complete through the control EOF after it resumes.
    supervisor.signal(libc::SIGCONT);
    assert!(wait_gone(
        record.vendor_pid,
        record.vendor_start,
        CLEANUP_DEADLINE
    ));
    assert!(wait_gone(
        record.supervisor_pid,
        record.supervisor_start,
        CLEANUP_DEADLINE
    ));
    assert_eq!(
        read_registry(&endpoint)
            .expect("registry before reopen")
            .sessions,
        [record]
    );
    let reopened = open_host(&endpoint);
    assert!(
        read_registry(&endpoint)
            .expect("recovered registry")
            .sessions
            .is_empty()
    );
    reopened.shutdown().expect("shutdown reopened host");
}

#[cfg(target_os = "linux")]
struct PinFixture(std::os::fd::OwnedFd);
#[cfg(target_os = "linux")]
impl PinFixture {
    fn new(pid: u32) -> Self {
        use std::os::fd::FromRawFd;
        let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid as i32, 0) };
        assert!(fd >= 0, "pin fixture");
        Self(unsafe { std::os::fd::OwnedFd::from_raw_fd(fd as i32) })
    }
    fn signal(&self, signal: libc::c_int) {
        use std::os::fd::AsRawFd;
        unsafe {
            libc::syscall(
                libc::SYS_pidfd_send_signal,
                self.0.as_raw_fd(),
                signal,
                std::ptr::null::<libc::siginfo_t>(),
                0,
            );
        }
    }
    fn kill(&self) {
        self.signal(libc::SIGKILL);
    }

    fn stop_and_wait(&self, pid: u32, deadline: Instant) {
        self.signal(libc::SIGSTOP);
        let pid = i32::try_from(pid).expect("fixture pid");
        let mut status = 0;
        loop {
            // SAFETY: the caller owns the supervisor; WUNTRACED observes its stop.
            let result =
                unsafe { libc::waitpid(pid, &mut status, libc::WUNTRACED | libc::WNOHANG) };
            if result == pid {
                assert!(libc::WIFSTOPPED(status));
                break;
            }
            assert_eq!(result, 0, "waiting for supervisor stop");
            assert!(Instant::now() < deadline, "supervisor did not stop");
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}
#[cfg(target_os = "linux")]
impl Drop for PinFixture {
    fn drop(&mut self) {
        self.kill();
    }
}

// These writers live in the test process, outside the vendor's containment tree.
// Neither leader exit nor successful cleanup can close them. Worker Drop kills
// and reaps a stuck shutdown, so a regression cannot hang the test suite.
#[cfg(target_os = "linux")]
fn retained_epoch_shutdown(selection: &str) {
    use std::os::fd::AsRawFd;
    use std::os::unix::net::UnixListener;

    let (dir, endpoint) = harness();
    let socket = dir.path().join("writers.sock");
    let listener = UnixListener::bind(&socket).expect("writer receiver");
    listener.set_nonblocking(true).expect("nonblocking accept");
    let mut worker = Worker::start(&endpoint, &[]);
    let old = worker.spawn_spec(&spec(
        "reused",
        &[
            "export-pipe-writers",
            socket.to_str().expect("path"),
            selection,
        ],
    ));
    let deadline = Instant::now() + Duration::from_secs(5);
    let (mut stream, _) = loop {
        match listener.accept() {
            Ok(pair) => break pair,
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                assert!(Instant::now() < deadline, "descriptor sender readiness");
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(err) => panic!("accept sender: {err}"),
        }
    };
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("receive deadline");
    let mut writers = Vec::new();
    for _ in 0..if selection == "both" { 2 } else { 1 } {
        writers.push(receive_fixture_descriptor(&stream));
    }
    // Sender cannot exit until every external writer is safely owned here.
    stream.write_all(&[1]).expect("acknowledge writers");
    assert_eq!(worker.cmd("leader reused 5000"), "ok Some(0) None");
    assert_eq!(worker.cmd(&format!("kill reused {}", old.epoch)), "ok");
    assert_eq!(worker.cmd("cleanup reused 5000"), "ok true");
    let new = worker.spawn_spec(&spec("reused", &["exit", "0"]));
    assert!(
        new.epoch > old.epoch,
        "same name must replace the historical epoch"
    );
    assert_eq!(worker.cmd("leader reused 5000"), "ok Some(0) None");
    assert_eq!(worker.cmd(&format!("kill reused {}", new.epoch)), "ok");
    assert_eq!(worker.cmd("cleanup reused 5000"), "ok true");
    worker.close_stdin();
    let deadline = Instant::now() + Duration::from_secs(2);
    let status = loop {
        if let Some(status) = worker.child.try_wait().expect("worker status") {
            break status;
        }
        assert!(
            Instant::now() < deadline,
            "shutdown hung with historical {selection} writer open"
        );
        std::thread::sleep(Duration::from_millis(5));
    };
    assert!(status.success(), "shutdown: {status}");
    // Keep descriptors live until bounded shutdown has demonstrably finished.
    for writer in &writers {
        assert!(unsafe { libc::fcntl(writer.as_raw_fd(), libc::F_GETFD) } >= 0);
    }
}

#[cfg(target_os = "linux")]
fn receive_fixture_descriptor(stream: &std::os::unix::net::UnixStream) -> std::os::fd::OwnedFd {
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    let mut byte = [0u8];
    let mut iov = libc::iovec {
        iov_base: byte.as_mut_ptr().cast(),
        iov_len: 1,
    };
    let space = unsafe { libc::CMSG_SPACE(std::mem::size_of::<libc::c_int>() as _) } as usize;
    let mut control = vec![0usize; space.div_ceil(std::mem::size_of::<usize>())];
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = control.as_mut_ptr().cast();
    msg.msg_controllen = space as _;
    unsafe {
        assert_eq!(
            libc::recvmsg(stream.as_raw_fd(), &mut msg, libc::MSG_CMSG_CLOEXEC),
            1,
            "receive descriptor"
        );
        let header = libc::CMSG_FIRSTHDR(&msg);
        assert!(!header.is_null(), "fixture descriptor");
        assert_eq!((*header).cmsg_level, libc::SOL_SOCKET);
        assert_eq!((*header).cmsg_type, libc::SCM_RIGHTS);
        let fd = libc::CMSG_DATA(header).cast::<libc::c_int>().read();
        OwnedFd::from_raw_fd(fd)
    }
}

#[cfg(target_os = "linux")]
#[test]
fn shutdown_cancels_retained_epoch_stdout_pump() {
    retained_epoch_shutdown("stdout");
}

#[cfg(target_os = "linux")]
#[test]
fn shutdown_cancels_retained_epoch_stderr_pump() {
    retained_epoch_shutdown("stderr");
}

#[cfg(target_os = "linux")]
#[test]
fn shutdown_cancels_retained_epoch_both_pumps() {
    retained_epoch_shutdown("both");
}

#[test]
fn hosted_owner_leader_exit_cleans_up_lingering_descendants() {
    let (dir, endpoint) = harness();
    let host = open_host(&endpoint);
    for (idx, mode) in ["orphan", "orphan-linger"].into_iter().enumerate() {
        let name = format!("hosted-auto-{idx}");
        let gate = dir.path().join(format!("leader-exit-gate-{idx}"));
        let gate_str = gate.to_str().expect("utf-8 gate path");
        let mut child_spec = spec(&name, &[mode, gate_str]);
        child_spec
            .env
            .insert("FL_HOSTED_ID".into(), format!("hosted-owner-{idx}"));
        child_spec.env_allow.insert("FL_HOSTED_ID".into());
        let session = host.spawn(&child_spec).expect("spawn hosted");
        let text = session
            .read_stdout_until(b" END", Duration::from_secs(5))
            .expect("child");
        let pid = child_pid(&String::from_utf8_lossy(&text));
        let start = process_identity(pid).expect("grandchild").start;
        #[cfg(unix)]
        let supervisor_start = process_identity(session.supervisor_pid())
            .expect("supervisor")
            .start;
        assert!(
            same_process(pid, start),
            "lingering child ({mode}) exited before leader exit"
        );
        // Gate leader exit and stamp before releasing it so T_before_leader_exit < T_leader_exit <= T_daemon,
        // avoiding race undercounts when the daemon observes leader exit before wait_leader returns.
        let before_leader_exit = Instant::now();
        std::fs::write(&gate, b"go").expect("release leader exit gate");
        let exit = session.wait_leader(Duration::from_secs(5)).expect("leader");
        assert_eq!(exit.code, Some(0));
        let alive_after_leader = same_process(pid, start);
        if before_leader_exit.elapsed() < HOSTED_LEADER_EXIT_GRACE {
            assert!(
                alive_after_leader,
                "lingering child ({mode}) exited before post-leader-exit grace window"
            );
        }
        let report = session
            .wait_cleanup(HOSTED_LEADER_EXIT_GRACE + CLEANUP_DEADLINE + Duration::from_secs(2))
            .expect("auto cleanup after grace");
        let elapsed = before_leader_exit.elapsed();
        assert!(report.complete);
        assert!(
            elapsed >= HOSTED_LEADER_EXIT_GRACE,
            "hosted post-leader-exit cleanup completed in {elapsed:?}, before {HOSTED_LEADER_EXIT_GRACE:?} grace ({mode})"
        );
        assert!(matches!(session.state(), ChildState::CleanupComplete(_)));
        assert!(host.session_phase(session.session()).is_none());
        let registry = read_registry(host.endpoint()).expect("registry");
        assert!(
            registry
                .sessions
                .iter()
                .all(|record| record.session != session.session().as_str())
        );
        #[cfg(unix)]
        assert!(wait_gone(
            session.supervisor_pid(),
            supervisor_start,
            Duration::from_secs(2)
        ));
        #[cfg(any(target_os = "linux", windows))]
        assert!(
            wait_gone(pid, start, Duration::from_secs(2)),
            "lingering child ({mode}) was not reaped after hosted leader exit"
        );
        #[cfg(target_os = "macos")]
        {
            if same_process(pid, start) {
                kill_if_same(pid, start);
            }
        }
    }
}

#[test]
fn unmarked_and_invalid_hosted_id_keep_leader_exited_past_grace() {
    let (_dir, endpoint) = harness();
    let mut worker = Worker::start(&endpoint, &[("FL_HOSTED_ID", "inherited-parent-owner")]);

    let unmarked = spec("unmarked-linger", &["orphan"]);

    let mut inherited = spec("inherited-linger", &["orphan"]);
    inherited.env_allow.insert("FL_HOSTED_ID".into());

    let mut empty = spec("empty-linger", &["orphan"]);
    empty.env.insert("FL_HOSTED_ID".into(), String::new());
    empty.env_allow.insert("FL_HOSTED_ID".into());

    let mut oversized = spec("oversized-linger", &["orphan"]);
    oversized.env.insert(
        "FL_HOSTED_ID".into(),
        "x".repeat(fl_host_proto::MAX_HOSTED_OWNER_BYTES + 1),
    );
    oversized.env_allow.insert("FL_HOSTED_ID".into());

    let mut tracked = Vec::new();
    for case in [unmarked, inherited, empty, oversized] {
        let name = case.session.as_str().to_owned();
        let spawned = worker.spawn_spec(&case);
        let text = worker.cmd(&format!("stdout {name} 5000 END"));
        let pid = child_pid(&text.replace("\\n", "\n"));
        let start = process_identity(pid).expect("grandchild").start;
        let leader = worker.cmd(&format!("leader {name} 5000"));
        assert!(leader.contains("Some(0)"), "{name}: {leader}");
        tracked.push((name, spawned.epoch, pid, start));
    }

    std::thread::sleep(HOSTED_LEADER_EXIT_GRACE + TERM_GRACE + Duration::from_millis(300));

    let registry = read_registry(&endpoint).expect("registry");
    for (name, epoch, pid, start) in &tracked {
        assert_eq!(
            worker.cmd(&format!("phase {name}")),
            "ok leader_exited",
            "{name} auto-cleaned unexpectedly"
        );
        assert!(
            same_process(*pid, *start),
            "{name} lingering child was killed without explicit cleanup"
        );
        assert!(registry.sessions.iter().any(|record| {
            record.session == *name
                && record.epoch == *epoch
                && record.phase == SessionPhase::LeaderExited
        }));
    }

    for (name, epoch, pid, start) in tracked {
        assert_eq!(worker.cmd(&format!("kill {name} {epoch}")), "ok");
        assert_eq!(worker.cmd(&format!("cleanup {name} 8000")), "ok true");
        assert_eq!(worker.cmd(&format!("phase {name}")), "ok absent");
        #[cfg(any(target_os = "linux", windows))]
        assert!(wait_gone(pid, start, Duration::from_secs(2)));
        #[cfg(target_os = "macos")]
        {
            if same_process(pid, start) {
                kill_if_same(pid, start);
            }
        }
    }
}

#[cfg(unix)]
#[test]
fn unix_child_inherits_unblocked_default_sigpipe() {
    let (_dir, endpoint) = harness();
    let host = open_host(&endpoint);

    let report_spec = spec("sigpipe-report-pipe", &["report"]);
    let session = host.spawn(&report_spec).expect("spawn report");
    let value = report_value(&stdout_text(&session));
    assert_eq!(
        value["sigpipe_blocked"],
        serde_json::Value::Bool(false),
        "sigpipe-report-pipe inherited blocked SIGPIPE: {value}"
    );
    let exit = session.wait_leader(Duration::from_secs(5)).expect("leader");
    assert_eq!(exit.code, Some(0));

    let shell_spec = SpawnSpec {
        session: SessionId::new("sigpipe-default-sh").expect("session"),
        kind: SpawnKind::Pipe,
        argv: vec![
            "/bin/sh".into(),
            "-c".into(),
            "printf 'READY\\n'; kill -PIPE $$".into(),
        ],
        cwd: std::env::temp_dir(),
        env: BTreeMap::new(),
        env_allow: BTreeSet::new(),
    };
    let shell = host.spawn(&shell_spec).expect("spawn sh");
    let exit = shell
        .wait_leader(Duration::from_secs(5))
        .expect("sh leader");
    assert_eq!(
        exit.code, None,
        "expected SIGPIPE termination, got {exit:?}"
    );
    assert_eq!(exit.signal, Some(libc::SIGPIPE));

    let pipeline_spec = SpawnSpec {
        session: SessionId::new("sigpipe-pipeline-sh").expect("session"),
        kind: SpawnKind::Pipe,
        argv: vec![
            "/bin/sh".into(),
            "-c".into(),
            "yes x | head -c 16 >/dev/null".into(),
        ],
        cwd: std::env::temp_dir(),
        env: BTreeMap::new(),
        env_allow: BTreeSet::new(),
    };
    let pipeline = host.spawn(&pipeline_spec).expect("spawn pipeline");
    let exit = pipeline
        .wait_leader(Duration::from_secs(5))
        .expect("pipeline leader");
    assert_eq!(exit.code, Some(0));
    assert_eq!(exit.signal, None);
}
