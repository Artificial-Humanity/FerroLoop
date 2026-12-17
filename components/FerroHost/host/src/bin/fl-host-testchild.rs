//! Containment fixture. Readiness is a `READY` line on stdout. Stdin EOF is not
//! treated as exit except by modes that copy stdin.

use std::io::{self, Read, Write};
use std::process::exit;

#[path = "../../tests/support/flood.rs"]
mod safety_flood;

fn main() {
    let mut args = std::env::args();
    let _argv0 = args.next();
    let mode = args.next().unwrap_or_default();
    let rest: Vec<String> = args.collect();
    #[cfg(target_os = "linux")]
    if mode == "--session-supervisor"
        && let Some(path) = _argv0.as_deref().map(std::path::Path::new)
        && path
            .file_name()
            .is_some_and(|name| name == "supervisor-status-relay")
    {
        relay_supervisor_status(path.with_file_name("relay.sock"));
        return;
    }
    match mode.as_str() {
        #[cfg(unix)]
        "cursor-query" => cursor_query(rest.first().map(std::path::Path::new)),
        #[cfg(unix)]
        "rendered-resize" => rendered_resize(std::path::Path::new(
            rest.first().expect("resize fixture directory"),
        )),
        #[cfg(unix)]
        "rendered-tui" => rendered_tui(std::path::Path::new(
            rest.first().expect("rendered fixture directory"),
        )),
        "safety-flood" => {
            ready();
            let gate = std::path::Path::new(rest.first().expect("producer gate"));
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
            while !gate.exists() {
                assert!(std::time::Instant::now() < deadline, "producer gate");
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            let mut out = io::stdout().lock();
            for index in 0..safety_flood::LINES {
                let line = safety_flood::line(index);
                if let Some(gate) = rest.get(2).filter(|_| index == safety_flood::LINES - 1) {
                    // Hold the suffix until the subscriber observes this partial record.
                    const SPLIT_BYTES: usize = 1174;
                    out.write_all(&line[..SPLIT_BYTES]).expect("flood prefix");
                    out.flush().expect("flood prefix flush");
                    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
                    while !std::path::Path::new(gate).exists() {
                        assert!(std::time::Instant::now() < deadline, "fragment gate");
                        std::thread::sleep(std::time::Duration::from_millis(1));
                    }
                    out.write_all(&line[SPLIT_BYTES..]).expect("flood suffix");
                } else {
                    out.write_all(&line).expect("flood line");
                }
                out.write_all(b"\n").expect("flood newline");
            }
            writeln!(out, "{}", safety_flood::FINAL).expect("final marker");
            out.flush().expect("flood flush");
            std::fs::write(rest.get(1).expect("completion file"), b"flushed").unwrap();
            park();
        }
        "reliable-controller" => reliable_controller(rest.first().expect("controller config")),
        "reliable-gated-maxline" => {
            ready();
            let wait = |path: &str| {
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
                while !std::path::Path::new(path).exists() {
                    assert!(std::time::Instant::now() < deadline, "fixture gate {path}");
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
            };
            wait(rest.first().expect("first gate"));
            let mut out = io::stdout();
            let chunk = [b'y'; 4096];
            for _ in 0..256 {
                out.write_all(&chunk).expect("max line");
            }
            out.write_all(b"\n").expect("newline");
            // This marker spans more than one journal read. Capturing its end
            // proves the host already admitted the preceding line and LF.
            replay_marker(&mut out);
            out.flush().expect("flush");
            wait(rest.get(1).expect("second gate"));
            out.write_all(b"TAIL\n").expect("tail");
            out.flush().expect("tail flush");
            park();
        }
        "raw-capture-output" => {
            let byte = if rest.first().is_some_and(|mode| mode == "escaped") {
                0
            } else {
                b'x'
            };
            let mut out = io::stdout().lock();
            out.write_all(&[byte; fl_host_proto::MAX_RAW_INPUT])
                .unwrap();
            out.write_all(b"!\n").unwrap();
            out.flush().unwrap();
            drop(out);
            park();
        }
        "stdout-fragments" => {
            let mut out = io::stdout();
            if rest.first().is_some_and(|s| s == "lines") {
                for i in 0..100_000 {
                    writeln!(out, "{i}").unwrap();
                }
            } else {
                for _ in 0..513 {
                    out.write_all(&[b'z'; 4096]).unwrap();
                }
                out.write_all(b"\n\r\x1b[0m\0\xfftail").unwrap();
            }
            if rest.iter().any(|s| s == "replay-marker") {
                replay_marker(&mut out);
            }
            out.flush().unwrap();
            std::fs::write(rest.get(1).expect("done marker"), b"done").unwrap();
            if !rest.iter().any(|s| s == "eof") {
                park();
            }
        }
        "echo" => echo(),
        #[cfg(unix)]
        "export-pipe-writers" => export_pipe_writers(&rest),
        "report" => report(&rest),
        "exit" => {
            ready();
            let code = rest.first().and_then(|text| text.parse().ok()).unwrap_or(0);
            exit(code);
        }
        "exit-with-survivor" => {
            // The inherited Job contains this child too; its open stdio and live
            // membership keep the leader's exit inspectable until explicit cleanup.
            let _child = std::process::Command::new(std::env::current_exe().expect("exe"))
                .arg("stall")
                .stdin(std::process::Stdio::null())
                .spawn()
                .expect("survivor");
            ready();
            exit(rest.first().and_then(|text| text.parse().ok()).unwrap_or(0));
        }
        "stall" => {
            ready();
            park();
        }
        #[cfg(unix)]
        "close-stdin-and-stall" => {
            // SAFETY: this fixture owns its stdin and never reads from it.
            assert_eq!(unsafe { libc::close(libc::STDIN_FILENO) }, 0);
            ready();
            park();
        }
        "stderr-flood" => {
            ready();
            let mut err = io::stderr();
            let chunk = vec![b'e'; 4096];
            for _ in 0..64 {
                let _ = err.write_all(&chunk);
            }
            let _ = err.flush();
            exit(0);
        }
        "grandchild" => grandchild(false),
        "detach" => grandchild(true),
        "orphan" => orphan(false, rest.first().map(String::as_str)),
        "orphan-linger" => orphan(true, rest.first().map(String::as_str)),
        "term-ignore" => term_ignore(),
        "dual-exit" => dual_exit(),
        #[cfg(target_os = "linux")]
        "orphan-exit-churn" => orphan_exit_churn(),
        "survive-eof" => {
            ready();
            park();
        }
        "fds" => fds(),
        "--session-supervisor" => stuck_supervisor(),
        "marker" => {
            ready();
            if let Some(path) = rest.first() {
                std::fs::write(path, b"ran").expect("marker");
            }
            park();
        }
        "record" => record(rest.first().map(String::as_str)),
        "record-survive-eof" => {
            record(rest.first().map(String::as_str));
            std::fs::write(rest.get(1).expect("EOF marker"), b"eof").expect("EOF marker");
            park();
        }
        "gated-line-burst" => {
            ready();
            let gate = std::path::Path::new(rest.first().expect("burst gate"));
            while !gate.exists() {
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            // One small, pipe-atomic write: no per-line flush or consumer pacing.
            let burst: String = (0..256).map(|i| format!("L{i:03}\n")).collect();
            io::stdout().write_all(burst.as_bytes()).expect("burst");
            io::stdout().flush().expect("burst flush");
            echo();
        }
        "gated-partial-line" => {
            ready();
            let mut out = io::stdout().lock();
            out.write_all(b"prefix").unwrap();
            out.flush().unwrap();
            let gate = std::path::Path::new(rest.first().expect("suffix gate"));
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            while !gate.exists() {
                assert!(std::time::Instant::now() < deadline, "suffix gate");
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            out.write_all(b"suffix\nafter-suffix\n").unwrap();
            out.flush().unwrap();
            park();
        }
        "gated-lines" => {
            ready();
            for (index, marker) in rest.iter().take(2).enumerate() {
                while !std::path::Path::new(marker).exists() {
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
                if index == 0 {
                    println!("HOLD");
                    io::stdout().flush().expect("hold flush");
                }
            }
            let mut out = io::stdout();
            let batches = std::path::Path::new(rest.get(2).expect("batch gates"));
            let mut producer_elapsed = std::time::Duration::ZERO;
            for batch in 0..20 {
                while !batches.join(batch.to_string()).exists() {
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
                // Measure the producer only after this batch is admitted. The
                // parent deliberately gates batches on healthy-peer observation.
                let started = std::time::Instant::now();
                for index in batch * 10..(batch + 1) * 10 {
                    writeln!(out, "L{index}").expect("line");
                }
                out.flush().expect("batch flush");
                producer_elapsed += started.elapsed();
            }
            std::fs::write(
                batches.join("producer-ns"),
                format!("{}\n", producer_elapsed.as_nanos()),
            )
            .expect("producer timing");
            park();
        }
        "lines" => {
            if let Some(gate) = rest.get(2) {
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
                while !std::path::Path::new(gate).exists() {
                    assert!(std::time::Instant::now() < deadline);
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
            }
            lines(
                rest.first().and_then(|text| text.parse().ok()).unwrap_or(1),
                rest.get(1).map(String::as_str),
            )
        }
        "flood-stdout" => flood_stdout(),
        "flood-empty" => flood_empty(),
        "overflow" => overflow_line(),
        "maxline" => max_line(),
        "stderr-and-stdout" => stderr_and_stdout(),
        _ => {
            let _ = writeln!(io::stderr(), "unknown mode");
            exit(2);
        }
    }
}

// Synthetic application owner used by native recovery tests. A single snapshot
// commits the applied records, exact stream mapping and cursor together.
fn reliable_controller(config_path: &str) {
    use fl_host_proto::{AsyncHostClient, Cursor, StreamId};
    use std::path::Path;
    let config: serde_json::Value =
        serde_json::from_slice(&std::fs::read(config_path).expect("config")).expect("config JSON");
    let endpoint = fl_host::socket_endpoint(config["endpoint"].as_str().expect("endpoint"))
        .expect("endpoint syntax");
    let stream: StreamId = serde_json::from_value(config["stream"].clone()).expect("stream");
    let state_path = Path::new(config["state"].as_str().expect("state path"));
    let point = config["point"].as_str().expect("crash point");
    let through = config["through"].as_u64().expect("through");
    assert!(through <= 64);
    let mut state = if state_path.exists() {
        let bytes = std::fs::read(state_path).expect("read durable snapshot");
        assert!(bytes.len() <= 64 * 1024);
        serde_json::from_slice::<serde_json::Value>(&bytes).expect("snapshot JSON")
    } else {
        serde_json::json!({"stream":stream,"cursor":0,"applied":[],"status":"active"})
    };
    assert_eq!(
        state["stream"], config["stream"],
        "different ownership mapping"
    );
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    rt.block_on(async {
        let mut rpc = AsyncHostClient::connect(&endpoint)
            .await
            .expect("controller RPC");
        match rpc
            .extension_request(fl_host_proto::ExtensionRequest::Capabilities)
            .await
            .expect("capabilities")
        {
            fl_host_proto::ExtensionResponse::Capabilities { host, .. } if host != stream.host => {
                state["status"] = "interrupted_uncertain".into();
                state["replacement"] = serde_json::Value::Null;
                durable_snapshot(
                    state_path,
                    &serde_json::to_vec(&state).expect("uncertain snapshot"),
                );
                return;
            }
            fl_host_proto::ExtensionResponse::Capabilities { .. } => {}
            other => panic!("capabilities {other:?}"),
        }
        let grant = rpc
            .claim_controller(stream.clone())
            .await
            .expect("controller claim");
        let after = state["cursor"].as_u64().expect("cursor");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let ticket = loop {
            match rpc
                .extension_request(fl_host_proto::ExtensionRequest::SubscribeReliable {
                    stream: stream.clone(),
                    lease: grant.lease,
                    after_seq: Some(after),
                })
                .await
                .expect("subscription RPC")
            {
                fl_host_proto::ExtensionResponse::Subscription { ticket, .. } => break ticket,
                fl_host_proto::ExtensionResponse::Refused {
                    code: fl_host_proto::ExtensionRefusal::Busy,
                } if std::time::Instant::now() < deadline => {
                    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                }
                other => panic!("recovered subscription {other:?}"),
            }
        };
        let mut events = AsyncHostClient::connect(&endpoint)
            .await
            .expect("event connection")
            .open_extension_stream(ticket)
            .await
            .expect("event stream");
        let mut reassembly = fl_host_proto::ReliableReassembler::for_stream(stream.clone(), after);
        for expected in after + 1..=through {
            let event = tokio::time::timeout(std::time::Duration::from_secs(5), async {
                loop {
                    let frame = events.next_frame().await.expect("event frame");
                    if let Some(event) = reassembly.push(&frame).expect("event reassembly") {
                        break event;
                    }
                }
            })
            .await
            .expect("event deadline");
            assert_eq!(event.seq, expected);
            if point == "before-commit" {
                std::fs::write(config["marker"].as_str().unwrap(), b"before-commit")
                    .expect("marker");
                park();
            }
            let row = serde_json::json!({
                "seq": event.seq,
                "kind": format!("{:?}", event.kind),
                "bytes": event.bytes.len()
            });
            state["applied"]
                .as_array_mut()
                .expect("application rows")
                .push(row);
            state["cursor"] = event.seq.into();
            durable_snapshot(
                state_path,
                &serde_json::to_vec(&state).expect("snapshot encoding"),
            );
            if point == "after-commit" {
                std::fs::write(config["marker"].as_str().unwrap(), b"after-commit")
                    .expect("marker");
                park();
            }
            rpc.ack(
                Cursor {
                    stream: stream.clone(),
                    seq: event.seq,
                },
                grant.lease,
            )
            .await
            .expect("explicit Ack after commit");
        }
    });
}

fn durable_snapshot(path: &std::path::Path, bytes: &[u8]) {
    assert!(bytes.len() <= 64 * 1024);
    let staged = path.with_extension("pending");
    let mut file = std::fs::File::create(&staged).expect("staged snapshot");
    file.write_all(bytes).expect("snapshot bytes");
    file.sync_all().expect("snapshot fsync");
    drop(file);
    #[cfg(unix)]
    {
        std::fs::rename(&staged, path).expect("atomic snapshot replacement");
        std::fs::File::open(path.parent().expect("snapshot directory"))
            .expect("directory")
            .sync_all()
            .expect("directory fsync");
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Storage::FileSystem::{
            MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW,
        };
        let old: Vec<u16> = staged.as_os_str().encode_wide().chain(Some(0)).collect();
        let new: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
        assert_ne!(
            unsafe {
                MoveFileExW(
                    old.as_ptr(),
                    new.as_ptr(),
                    MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
                )
            },
            0,
            "atomic snapshot replacement: {}",
            std::io::Error::last_os_error()
        );
    }
}

fn replay_marker(out: &mut impl Write) {
    out.write_all(&[b'r'; 8192])
        .expect("replay readiness marker");
    out.write_all(b"\n").expect("marker newline");
}

fn ready() {
    let mut out = io::stdout();
    let _ = out.write_all(b"READY\n");
    let _ = out.flush();
}

fn park() -> ! {
    loop {
        std::thread::park();
    }
}

fn record(path: Option<&str>) {
    ready();
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path.expect("record path"))
        .expect("record");
    let mut input = io::stdin();
    let mut buf = [0u8; 1024];
    loop {
        match input.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                let _ = file.write_all(&buf[..n]);
                let _ = file.flush();
            }
        }
    }
}

fn lines(count: usize, flushed: Option<&str>) {
    ready();
    let mut out = io::stdout();
    for index in 0..count {
        let _ = writeln!(out, "L{index}");
    }
    let _ = out.flush();
    if let Some(path) = flushed {
        std::fs::write(path, b"flushed").expect("flush marker");
    }
    park();
}

fn flood_stdout() {
    ready();
    let mut out = io::stdout();
    let chunk = vec![b'x'; 256 * 1024];
    for _ in 0..40 {
        let _ = out.write_all(&chunk);
        let _ = out.write_all(b"\n");
        let _ = out.flush();
    }
    let _ = out.write_all(b"TAIL\n");
    let _ = out.flush();
    park();
}

fn flood_empty() {
    ready();
    let mut out = io::stdout();
    let chunk = vec![b'\n'; 1024];
    for _ in 0..8 {
        let _ = out.write_all(&chunk);
        let _ = out.flush();
    }
    let _ = out.write_all(b"TAIL\n");
    let _ = out.flush();
    park();
}

fn overflow_line() {
    ready();
    let mut out = io::stdout();
    let chunk = vec![b'z'; 64 * 1024];
    let mut left = (1 << 20) + 2;
    while left > 0 {
        let n = left.min(chunk.len());
        let _ = out.write_all(&chunk[..n]);
        left -= n;
    }
    let _ = out.flush();
    park();
}

fn max_line() {
    ready();
    let mut out = io::stdout();
    let chunk = vec![b'y'; 64 * 1024];
    let mut left = 1 << 20;
    while left > 0 {
        let n = left.min(chunk.len());
        let _ = out.write_all(&chunk[..n]);
        left -= n;
    }
    let _ = out.write_all(b"\n");
    let _ = out.flush();
    park();
}

fn stderr_and_stdout() {
    ready();
    let mut err = io::stderr();
    let chunk = vec![b'e'; 64 * 1024];
    for _ in 0..64 {
        let _ = err.write_all(&chunk);
    }
    let _ = err.flush();
    let mut out = io::stdout();
    let _ = out.write_all(b"STDOUT_OK\n");
    let _ = out.flush();
    park();
}

fn echo() {
    ready();
    let mut input = io::stdin();
    let mut output = io::stdout();
    let mut buf = [0u8; 1024];
    loop {
        match input.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                if output.write_all(&buf[..n]).is_err() {
                    break;
                }
                let _ = output.flush();
            }
        }
    }
}

fn report(rest: &[String]) {
    ready();
    let mut argv = vec![std::env::args().next().unwrap_or_default(), "report".into()];
    argv.extend(rest.iter().cloned());
    let mut out = String::from("{\"argv\":[");
    for (index, arg) in argv.iter().enumerate() {
        if index > 0 {
            out.push(',');
        }
        out.push('"');
        out.push_str(&json_escape(arg));
        out.push('"');
    }
    out.push_str("],\"env\":{");
    let mut first = true;
    for (key, value) in std::env::vars() {
        if !first {
            out.push(',');
        }
        first = false;
        out.push('"');
        out.push_str(&json_escape(&key));
        out.push_str("\":\"");
        out.push_str(&json_escape(&value));
        out.push('"');
    }
    #[cfg(unix)]
    let sigpipe_blocked = {
        let mut set: libc::sigset_t = unsafe { std::mem::zeroed() };
        assert_eq!(
            unsafe { libc::pthread_sigmask(libc::SIG_SETMASK, std::ptr::null(), &mut set) },
            0
        );
        unsafe { libc::sigismember(&set, libc::SIGPIPE) == 1 }
    };
    #[cfg(not(unix))]
    let sigpipe_blocked = false;
    let tty = stdout_is_tty();
    out.push_str(&format!(
        "}},\"sigpipe_blocked\":{sigpipe_blocked},\"isatty\":{tty}}}\n"
    ));
    let mut stdout = io::stdout();
    let _ = stdout.write_all(out.as_bytes());
    let _ = stdout.flush();
}

fn json_escape(text: &str) -> String {
    let mut out = String::new();
    for ch in text.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            ch if ch.is_control() => out.push_str(&format!("\\u{:04x}", ch as u32)),
            ch => out.push(ch),
        }
    }
    out
}

fn stdout_is_tty() -> bool {
    use std::io::IsTerminal;
    io::stdout().is_terminal()
}

#[cfg(unix)]
fn grandchild(detach: bool) {
    let mut fds = [0; 2];
    if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
        exit(2);
    }
    let pid = unsafe { libc::fork() };
    if pid < 0 {
        exit(2);
    }
    if pid == 0 {
        unsafe { libc::close(fds[0]) };
        if detach && unsafe { libc::setsid() } < 0 {
            unsafe { libc::_exit(2) };
        }
        let text = format!("{}\n", unsafe { libc::getpid() });
        let _ = unsafe { libc::write(fds[1], text.as_ptr().cast(), text.len()) };
        unsafe { libc::close(fds[1]) };
        park();
    }
    unsafe { libc::close(fds[1]) };
    let mut file = unsafe { std::fs::File::from_raw_fd(fds[0]) };
    let mut buf = String::new();
    let _ = io::Read::read_to_string(&mut file, &mut buf);
    ready();
    println!("CHILD {} END", buf.trim());
    let _ = io::stdout().flush();
    park();
}

#[cfg(not(unix))]
#[allow(clippy::zombie_processes)] // The fixture deliberately leaves a live descendant for containment.
fn grandchild(detach: bool) {
    let _ = detach;
    let child = std::process::Command::new(std::env::current_exe().unwrap_or_default())
        .arg("survive-eof")
        .spawn()
        .expect("grandchild");
    ready();
    println!("CHILD {} END", child.id());
    let _ = io::stdout().flush();
    park();
}

fn wait_exit_gate(exit_gate: Option<&str>) {
    if let Some(path) = exit_gate {
        let gate = std::path::Path::new(path);
        while !gate.exists() {
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
    }
}

#[cfg(unix)]
fn orphan(ignore_signals: bool, exit_gate: Option<&str>) {
    let mut fds = [0; 2];
    if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
        exit(2);
    }
    let pid = unsafe { libc::fork() };
    if pid < 0 {
        exit(2);
    }
    if pid == 0 {
        unsafe { libc::close(fds[0]) };
        if ignore_signals {
            unsafe {
                libc::signal(libc::SIGHUP, libc::SIG_IGN);
                libc::signal(libc::SIGTERM, libc::SIG_IGN);
            }
        }
        let text = format!("{}\n", unsafe { libc::getpid() });
        let _ = unsafe { libc::write(fds[1], text.as_ptr().cast(), text.len()) };
        unsafe { libc::close(fds[1]) };
        park();
    }
    unsafe { libc::close(fds[1]) };
    let mut file = unsafe { std::fs::File::from_raw_fd(fds[0]) };
    let mut buf = String::new();
    let _ = io::Read::read_to_string(&mut file, &mut buf);
    ready();
    println!("CHILD {} END", buf.trim());
    let _ = io::stdout().flush();
    wait_exit_gate(exit_gate);
    unsafe { libc::_exit(0) };
}

#[cfg(not(unix))]
#[allow(clippy::zombie_processes)] // The fixture deliberately orphans a live descendant.
fn orphan(ignore_signals: bool, exit_gate: Option<&str>) {
    let mode = if ignore_signals {
        "term-ignore"
    } else {
        "survive-eof"
    };
    let child = std::process::Command::new(std::env::current_exe().unwrap_or_default())
        .arg(mode)
        .spawn()
        .expect("grandchild");
    ready();
    println!("CHILD {} END", child.id());
    let _ = io::stdout().flush();
    wait_exit_gate(exit_gate);
    exit(0);
}

#[cfg(unix)]
fn term_ignore() {
    unsafe { libc::signal(libc::SIGTERM, libc::SIG_IGN) };
    ready();
    park();
}

#[cfg(target_os = "linux")]
fn orphan_exit_churn() {
    // The vendor reaps each generator. Its children are reaped by the subreaper.
    for _ in 0..4 {
        // SAFETY: The fixture is single-threaded. Generator children use only libc.
        let generator = unsafe { libc::fork() };
        assert!(generator >= 0, "fork generator");
        if generator == 0 {
            for _ in 0..20 {
                match unsafe { libc::fork() } {
                    0 => unsafe { libc::_exit(3) },
                    -1 => unsafe { libc::_exit(2) },
                    _ => {}
                }
            }
            unsafe { libc::_exit(0) };
        }
        let mut status = 0;
        loop {
            let waited = unsafe { libc::waitpid(generator, &mut status, 0) };
            if waited == generator {
                break;
            }
            assert_eq!(
                io::Error::last_os_error().kind(),
                io::ErrorKind::Interrupted
            );
        }
        assert!(libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0);
    }
    orphan(false, None);
}

#[cfg(not(unix))]
fn term_ignore() {
    ready();
    park();
}

#[cfg(unix)]
fn dual_exit() {
    let mut ready_pipe = [0; 2];
    let mut go_pipe = [0; 2];
    if unsafe { libc::pipe(ready_pipe.as_mut_ptr()) } != 0
        || unsafe { libc::pipe(go_pipe.as_mut_ptr()) } != 0
    {
        exit(2);
    }
    let pid = unsafe { libc::fork() };
    if pid < 0 {
        exit(2);
    }
    if pid == 0 {
        unsafe {
            libc::close(ready_pipe[0]);
            libc::close(go_pipe[1]);
            let _ = libc::write(ready_pipe[1], b"1".as_ptr().cast(), 1);
            libc::close(ready_pipe[1]);
            let mut byte = [0u8; 1];
            let _ = libc::read(go_pipe[0], byte.as_mut_ptr().cast(), 1);
            libc::_exit(3);
        }
    }
    unsafe {
        libc::close(ready_pipe[1]);
        libc::close(go_pipe[0]);
        let mut byte = [0u8; 1];
        let _ = libc::read(ready_pipe[0], byte.as_mut_ptr().cast(), 1);
    }
    ready();
    unsafe {
        let _ = libc::write(go_pipe[1], b"1".as_ptr().cast(), 1);
        libc::close(go_pipe[1]);
        libc::_exit(7);
    }
}

#[cfg(not(unix))]
fn dual_exit() {
    ready();
    exit(7);
}

fn fds() {
    ready();
    let dir = if cfg!(target_os = "linux") {
        "/proc/self/fd"
    } else {
        "/dev/fd"
    };
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name == "." || name == ".." {
                continue;
            }
            let path = format!("{dir}/{name}");
            let target = std::fs::read_link(&path)
                .map(|path| path.display().to_string())
                .unwrap_or_default();
            println!("FD {name} {target}");
        }
    }
    println!("END");
    let _ = io::stdout().flush();
    let mut byte = [0u8; 1];
    let _ = io::stdin().read(&mut byte);
}

#[cfg(unix)]
use std::os::fd::FromRawFd;

/// Supervisor stand-in that publishes a gated vendor and then ignores control EOF.
/// The vendor calls `setsid` and parks. It does not wait on the release pipe, so a
/// numeric kill of this process would reparent it.
#[cfg(unix)]
fn stuck_supervisor() -> ! {
    use std::os::unix::ffi::OsStringExt;
    use std::time::{Duration, Instant};

    if unsafe { libc::setsid() } < 0 {
        exit(2);
    }
    let vendor = unsafe { libc::fork() };
    if vendor < 0 {
        exit(2);
    }
    if vendor == 0 {
        if unsafe { libc::setsid() } < 0 {
            unsafe { libc::_exit(2) };
        }
        for fd in 0..64 {
            unsafe { libc::close(fd) };
        }
        park();
    }
    let mut control = unsafe { std::fs::File::from_raw_fd(3) };
    let mut buf = Vec::new();
    let mut byte = [0u8; 1];
    loop {
        match control.read(&mut byte) {
            Ok(0) => exit(2),
            Ok(_) if byte[0] == b'\n' => break,
            Ok(_) => {
                buf.push(byte[0]);
                if buf.len() > 1024 * 1024 {
                    exit(2);
                }
            }
            Err(_) => exit(2),
        }
    }
    drop(control);
    let value: serde_json::Value = serde_json::from_slice(&buf).unwrap_or_default();
    let cwd_bytes: Vec<u8> = value["cwd"]
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item.as_u64().and_then(|n| u8::try_from(n).ok()))
                .collect()
        })
        .unwrap_or_default();
    if cwd_bytes.is_empty() {
        exit(2);
    }
    let cwd = std::path::PathBuf::from(std::ffi::OsString::from_vec(cwd_bytes));
    let vendor_pid = u32::try_from(vendor).unwrap_or(0);
    let deadline = Instant::now() + Duration::from_secs(2);
    let (vendor_start, pgid) = loop {
        if let Ok(ident) = fl_host::process_identity(vendor_pid)
            && ident.pid == vendor_pid
            && ident.pgid == vendor_pid
        {
            break (ident.start, ident.pgid);
        }
        if Instant::now() >= deadline {
            exit(2);
        }
        std::thread::sleep(Duration::from_millis(5));
    };
    let supervisor_pid = std::process::id();
    let Ok(supervisor) = fl_host::process_identity(supervisor_pid) else {
        exit(2);
    };
    let note = format!(
        "{vendor_pid} {vendor_start} {supervisor_pid} {}\n",
        supervisor.start
    );
    if std::fs::write(cwd.join("gated.pids"), note).is_err() {
        exit(2);
    }
    let line = format!(
        "{{\"op\":\"identity\",\"vendor_pid\":{vendor_pid},\"vendor_start\":{vendor_start},\"pgid\":{pgid},\"supervisor_pid\":{supervisor_pid},\"supervisor_start\":{}}}\n",
        supervisor.start
    );
    let mut status = unsafe { std::fs::File::from_raw_fd(4) };
    if status.write_all(line.as_bytes()).is_err() || status.flush().is_err() {
        exit(2);
    }
    drop(status);
    park();
}

#[cfg(not(unix))]
fn stuck_supervisor() -> ! {
    exit(2);
}

// Transfer writers outside containment, then wait for the receiver's readiness
// acknowledgement before exiting. The test harness owns the received descriptors.
#[cfg(unix)]
fn export_pipe_writers(args: &[String]) {
    use std::os::unix::net::UnixStream;
    let mut stream = UnixStream::connect(&args[0]).expect("descriptor receiver");
    stream
        .set_read_timeout(Some(std::time::Duration::from_secs(5)))
        .expect("timeout");
    for fd in match args[1].as_str() {
        "stdout" => vec![libc::STDOUT_FILENO],
        "stderr" => vec![libc::STDERR_FILENO],
        "both" => vec![libc::STDOUT_FILENO, libc::STDERR_FILENO],
        _ => panic!("pipe selection"),
    } {
        send_fixture_descriptor(&stream, fd);
    }
    let mut ack = [0u8];
    stream.read_exact(&mut ack).expect("receiver ready");
    assert_eq!(ack, [1]);
}

#[cfg(target_os = "linux")]
fn relay_supervisor_status(path: std::path::PathBuf) {
    use std::os::fd::AsRawFd;
    use std::os::unix::net::UnixStream;
    use std::time::{Duration, Instant};
    let stream = UnixStream::connect(&path).expect("status relay");
    // The test observes control EOF without reading from the supervisor's pipe.
    send_fixture_descriptor(&stream, 3);
    send_fixture_descriptor(&stream, 4);
    assert_eq!(unsafe { libc::dup2(stream.as_raw_fd(), 4) }, 4);
    drop(stream);
    fl_host::session_supervisor().expect("session supervisor");
    let hold = path.with_file_name("hold-supervisor-exit");
    let deadline = Instant::now() + Duration::from_secs(15);
    while hold.exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[cfg(unix)]
fn send_fixture_descriptor(stream: &std::os::unix::net::UnixStream, fd: libc::c_int) {
    use std::os::fd::AsRawFd;
    let mut byte = [1u8];
    let mut iov = libc::iovec {
        iov_base: byte.as_mut_ptr().cast(),
        iov_len: 1,
    };
    // usize storage gives cmsghdr its required alignment.
    let space = unsafe { libc::CMSG_SPACE(std::mem::size_of_val(&fd) as _) } as usize;
    let mut control = vec![0usize; space.div_ceil(std::mem::size_of::<usize>())];
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = control.as_mut_ptr().cast();
    msg.msg_controllen = space as _;
    unsafe {
        let header = libc::CMSG_FIRSTHDR(&msg);
        (*header).cmsg_level = libc::SOL_SOCKET;
        (*header).cmsg_type = libc::SCM_RIGHTS;
        (*header).cmsg_len = libc::CMSG_LEN(std::mem::size_of_val(&fd) as _) as _;
        libc::CMSG_DATA(header).cast::<libc::c_int>().write(fd);
        assert_eq!(
            libc::sendmsg(stream.as_raw_fd(), &msg, 0),
            1,
            "send descriptor"
        );
    }
}

#[cfg(unix)]
fn cursor_query(gate: Option<&std::path::Path>) {
    use std::os::fd::AsRawFd;
    use std::time::{Duration, Instant};

    let fd = io::stdin().as_raw_fd();
    // SAFETY: termios is valid once tcgetattr succeeds; the fixture owns this PTY.
    unsafe {
        let mut termios = std::mem::MaybeUninit::uninit();
        assert_eq!(libc::tcgetattr(fd, termios.as_mut_ptr()), 0);
        let mut termios = termios.assume_init();
        libc::cfmakeraw(&mut termios);
        assert_eq!(libc::tcsetattr(fd, libc::TCSANOW, &termios), 0);
    }

    if let Some(gate) = gate {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !gate.exists() {
            assert!(Instant::now() < deadline, "client did not attach");
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    let mut out = io::stdout().lock();
    out.write_all(b"\x1b[4;9H\x1b[6n\x1b[1;1H").unwrap();
    out.flush().unwrap();
    let readable = |timeout: Duration| {
        let mut pollfd = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: pollfd describes the open stdin of this fixture.
        let result = unsafe { libc::poll(&mut pollfd, 1, timeout.as_millis() as i32) };
        assert!(result >= 0, "poll stdin: {}", io::Error::last_os_error());
        result > 0
    };
    const EXPECTED: &[u8] = b"\x1b[4;9R";
    let mut reply = [0; EXPECTED.len()];
    let mut received = 0;
    let deadline = Instant::now() + Duration::from_secs(2);
    while received < reply.len() {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if !readable(remaining) {
            eprintln!("timed out waiting for cursor report");
            exit(1);
        }
        let rest = &mut reply[received..];
        // SAFETY: stdin is this PTY and rest is a writable slice. Read
        // directly so buffered input cannot hide a duplicate from poll.
        let count = unsafe { libc::read(fd, rest.as_mut_ptr().cast(), rest.len()) };
        assert!(count > 0, "stdin closed or unreadable before cursor report");
        received += count as usize;
    }
    assert_eq!(&reply, EXPECTED);
    assert!(
        !readable(Duration::from_millis(250)),
        "received duplicate cursor report or unexpected input"
    );
}

// Finite redraw producer. Gates split actual PTY writes at escape and UTF-8
// boundaries; checkpoints count original bytes independently of the host parser.
#[cfg(unix)]
fn rendered_gate(root: &std::path::Path, name: &str) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    while !root.join(name).exists() {
        assert!(std::time::Instant::now() < deadline, "rendered gate {name}");
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
}

#[cfg(unix)]
fn rendered_emit(out: &mut impl Write, total: &mut u64, bytes: &[u8]) {
    out.write_all(bytes).expect("rendered output");
    *total += bytes.len() as u64;
}

#[cfg(unix)]
fn rendered_checkpoint(out: &mut impl Write, total: u64, root: &std::path::Path, name: &str) {
    out.flush().expect("rendered flush");
    std::fs::write(root.join(name), total.to_string()).expect("rendered checkpoint");
}

#[cfg(unix)]
fn rendered_tui(root: &std::path::Path) {
    let mut out = io::stdout().lock();
    let mut total = 0;
    // PRIMARY is never emitted again. Reconstructing the last replay bytes
    // cannot restore this cell or the saved primary-screen state.
    rendered_emit(
        &mut out,
        &mut total,
        b"\x1b[2J\x1b[HPRIMARY\x1b[?1049h\x1b[2J\x1b[HALTSEED",
    );
    rendered_checkpoint(&mut out, total, root, "ready");
    rendered_gate(root, "run");
    let redraws = b"\r\x1b[3;1H\x1b[32mchanging frame\x1b[0m".repeat(128);
    for _ in 0..1024 {
        rendered_emit(&mut out, &mut total, &redraws);
    }
    // Neither payload is allowed to accumulate in the screen projection.
    let hidden = [b'x'; 4096];
    rendered_emit(&mut out, &mut total, b"\x1b]52;c;hidden");
    for _ in 0..768 {
        rendered_emit(&mut out, &mut total, &hidden);
    }
    rendered_emit(&mut out, &mut total, b"\x07\x1bPhidden");
    for _ in 0..768 {
        rendered_emit(&mut out, &mut total, &hidden);
    }
    rendered_emit(&mut out, &mut total, b"\x1b\\\x1b");
    rendered_checkpoint(&mut out, total, root, "escape-ready");
    rendered_gate(root, "escape-go");
    rendered_emit(&mut out, &mut total, b"[?1049l\x1b[2;1HFINAL \xe2");
    rendered_checkpoint(&mut out, total, root, "utf8-ready");
    rendered_gate(root, "utf8-go");
    // U+2713 includes 0x9c, which must not be misclassified as a C1 ST.
    rendered_emit(&mut out, &mut total, b"\x9c\x93");
    rendered_checkpoint(&mut out, total, root, "done");
    park();
}

#[cfg(unix)]
fn rendered_resize(root: &std::path::Path) {
    let mut out = io::stdout().lock();
    let mut total = 0;
    for step in 0..=2 {
        if step > 0 {
            rendered_gate(root, &format!("report-{step}"));
        }
        let mut size: libc::winsize = unsafe { std::mem::zeroed() };
        assert_eq!(
            unsafe { libc::ioctl(libc::STDOUT_FILENO, libc::TIOCGWINSZ, &mut size) },
            0
        );
        let text = format!("\x1b[2J\x1b[HSIZE {} {}", size.ws_row, size.ws_col);
        rendered_emit(&mut out, &mut total, text.as_bytes());
        let checkpoint = if step == 0 {
            "ready".to_string()
        } else {
            format!("reported-{step}")
        };
        rendered_checkpoint(&mut out, total, root, &checkpoint);
    }
    park();
}
