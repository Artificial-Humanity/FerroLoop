use super::*;
use fl_core::vendor_adapter::VendorDaemonLaunchEvidence;
use std::io::ErrorKind;
use std::os::unix::net::UnixListener;

/// The allocation's daemon has its own socket, separate from Wire delivery.
#[derive(Debug)]
pub(super) struct FixtureDaemon {
    home: TempDir,
    socket: PathBuf,
    loaded: Arc<AtomicBool>,
    shutdown: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

impl FixtureDaemon {
    pub(super) fn start(thread: &str, cwd: &Path) -> Self {
        let home = TempDir::new().unwrap();
        let socket = home.path().join("launch.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let registration = fl_wire::test_isolation::register_unix_socket(&socket).unwrap();
        listener.set_nonblocking(true).unwrap();

        let loaded = Arc::new(AtomicBool::new(false));
        let shutdown = Arc::new(AtomicBool::new(false));
        let worker = {
            let thread = thread.to_owned();
            let cwd = cwd.to_path_buf();
            let loaded = loaded.clone();
            let shutdown = shutdown.clone();
            std::thread::spawn(move || {
                let _registration = registration;
                while !shutdown.load(Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((stream, _)) => {
                            stream.set_nonblocking(false).unwrap();
                            serve_mock_codex_control(stream, |request| {
                                let params = &request["params"];
                                Some(match request["method"].as_str().unwrap() {
                                    "initialize" => json!({}),
                                    "thread/read" => {
                                        assert_eq!(params["threadId"], thread);
                                        let status = if loaded.load(Ordering::Relaxed) {
                                            "idle"
                                        } else {
                                            "notLoaded"
                                        };
                                        json!({"thread":{"id":thread, "cwd":cwd, "status":{"type":status}}})
                                    }
                                    "thread/list" => {
                                        assert_eq!(params["archived"], true);
                                        assert_eq!(params["cwd"], cwd.to_str().unwrap());
                                        json!({"data":[{"id":thread, "cwd":cwd}],"nextCursor":null})
                                    }
                                    other => panic!("unexpected launch daemon method {other}"),
                                })
                            });
                        }
                        Err(error) if error.kind() == ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(2));
                        }
                        Err(error) => panic!("launch daemon fixture accept: {error}"),
                    }
                }
            })
        };
        Self {
            home,
            socket,
            loaded,
            shutdown,
            worker: Some(worker),
        }
    }

    pub(super) fn endpoint(&self) -> VendorDaemonLaunchEvidence {
        VendorDaemonLaunchEvidence {
            config_home: self.home.path().into(),
            socket: self.socket.clone(),
            socket_identity: Some(
                VendorDaemonLaunchEvidence::socket_identity(&self.socket).unwrap(),
            ),
            peer_pid: Some(std::process::id()),
        }
    }

    pub(super) fn unlink(&self) {
        fs::remove_file(&self.socket).unwrap();
    }
}

impl Drop for FixtureDaemon {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Relaxed);
        let result = self.worker.take().unwrap().join();
        if !std::thread::panicking() {
            result.unwrap();
        }
    }
}

#[test]
#[cfg_attr(not(target_os = "linux"), ignore = "requires Linux daemon credentials")]
fn hosted_handback_requires_launch_daemon_archive_only_while_exact_stop_is_needed() {
    let fixture = Fixture::new();
    let runtime = fixture.seed_handback();
    let original_route = fs::read(&fixture.routes).unwrap();

    runtime.launch_daemon.loaded.store(true, Ordering::Relaxed);
    let wire = fixture.prove_handback_from(OLD, NEW, vec![(true, "active"); 2]);
    let result = fixture.handback(&runtime, fixture.handback_request(), None);
    assert_eq!(runtime.exact_stop_calls.get(), 0);
    assert!(matches!(
        result,
        Err(LifecycleError::Conflict(message))
            if message.contains("Codex launch daemon") && message.contains("exact unloaded incumbent")
    ));
    assert_eq!(wire.join().unwrap().len(), 10);
    assert!(runtime.running.get());
    assert_eq!(fs::read(&fixture.routes).unwrap(), original_route);

    // Interrupt after the durable stop so the retry still has the allocation.
    runtime.launch_daemon.loaded.store(false, Ordering::Relaxed);
    TEST_HANDBACK_FAILURE.with(|fail| fail.set(Some(HandbackFailure::SaveReleasedRecord)));
    let wire = fixture.prove_handback_from(OLD, NEW, vec![(true, "active"); 2]);
    assert!(matches!(
        fixture.handback(&runtime, fixture.handback_request(), None),
        Err(LifecycleError::Store(message)) if message.contains("injected handback write failure")
    ));
    wire.join().unwrap();
    assert_eq!(runtime.exact_stop_calls.get(), 1);
    assert_eq!(fs::read(&fixture.routes).unwrap(), original_route);

    runtime.launch_daemon.unlink();
    runtime.vacancy_checked.store(false, Ordering::SeqCst);
    let wire = fixture.prove_handback(true);
    fixture
        .handback(&runtime, fixture.handback_request(), None)
        .unwrap();
    wire.join().unwrap();
    assert_eq!(runtime.exact_stop_calls.get(), 1);
    assert!(runtime.vacancy_checked.load(Ordering::SeqCst));
    assert_eq!(fixture.route(PERSONA).external_codex_thread_id(), Some(NEW));
}

#[test]
#[cfg_attr(not(target_os = "linux"), ignore = "requires Linux daemon credentials")]
fn hosted_handback_retries_same_host_after_stop_journal_write_fails() {
    let fixture = Fixture::new();
    let runtime = fixture.seed_handback();
    let original_route = fs::read(&fixture.routes).unwrap();
    runtime.fail_stop_stage_write.set(true);
    let wire = fixture.prove_handback_from(OLD, NEW, vec![(true, "active"); 2]);
    let result = fixture.handback(&runtime, fixture.handback_request(), None);
    TEST_RESPAWN_SAVE_FAILURE.with(|flag| flag.set(false));
    assert!(matches!(
        result,
        Err(LifecycleError::Store(message)) if message.contains("injected respawn-state save failure")
    ));
    assert_eq!(wire.join().unwrap().len(), 10);
    assert_eq!(runtime.exact_stop_calls.get(), 1);
    assert!(!runtime.running.get());
    assert_eq!(fs::read(&fixture.routes).unwrap(), original_route);

    runtime.launch_daemon.unlink();
    runtime.running.set(true);
    let wire = fixture.prove_handback_from(OLD, NEW, vec![(true, "active"); 2]);
    assert!(matches!(
        fixture.handback(&runtime, fixture.handback_request(), None),
        Err(LifecycleError::Conflict(message)) if message.contains("recorded Codex launch daemon is unavailable")
    ));
    assert_eq!(wire.join().unwrap().len(), 10);
    assert_eq!(runtime.exact_stop_calls.get(), 1);
    assert!(runtime.running.get());
    assert_eq!(fs::read(&fixture.routes).unwrap(), original_route);

    runtime.running.set(false);
    runtime.vacancy_checked.store(false, Ordering::SeqCst);
    let wire = fixture.prove_handback(true);
    fixture
        .handback(&runtime, fixture.handback_request(), None)
        .unwrap();
    assert_eq!(wire.join().unwrap().len(), 15);
    assert_eq!(runtime.exact_stop_calls.get(), 1);
    assert!(runtime.vacancy_checked.load(Ordering::SeqCst));
    assert!(load_decommissioned_session_ids(Some(&fixture.home)).contains(OLD));
    assert_eq!(fixture.route(PERSONA).external_codex_thread_id(), Some(NEW));
}
