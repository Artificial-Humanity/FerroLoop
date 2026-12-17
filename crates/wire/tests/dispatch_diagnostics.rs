//! Real vendor-dispatch boundary checks, isolated in subprocesses with fixture-only paths.

#[used]
#[cfg_attr(
    target_vendor = "apple",
    unsafe(link_section = "__DATA,__mod_init_func")
)]
#[cfg_attr(not(target_vendor = "apple"), unsafe(link_section = ".init_array"))]
static INITIALIZE_ISOLATION: extern "C" fn() = {
    extern "C" fn enable() {
        fl_wire::test_isolation::enable();
    }
    enable
};

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;

use fl_core::at::At;
use fl_core::ferrowire::{DeliveryStatus, MessageKind, MessageUrgency, SendWireArgs, WireAddress};
use fl_core::ids::{RevisionId, StateId};
use fl_core::mem::MemStore;
use fl_core::state::{
    MemoryLifecycle, StateConcern, StateConflict, StateEntry, StateRevision, StateScope,
    StateSyncCursor, UpsertStateArgs,
};
use fl_core::store::MessageStore;
use fl_wire::dispatcher::dispatch_message_for_store;
use fl_wire::identity::{RouteTable, VendorRoute};
use tempfile::TempDir;

fn shell_quote(path: &Path) -> String {
    format!("'{}'", path.to_str().unwrap().replace('\'', "'\\''"))
}

fn executable(path: &Path, body: &str) {
    fs::write(path, body).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
}

#[test]
fn host_cli_dispatch_uses_registered_prompt_policy_and_records_receipts() {
    run_host_cli_fixture("host_cli_prompt_fixture");
}

#[test]
fn host_cli_session_only_routes_deliver_mail_and_operator_prompts() {
    run_host_cli_fixture("host_cli_session_fixture");
}

fn run_host_cli_fixture(name: &str) {
    let output = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", name, "--ignored", "--nocapture"])
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("FL_WIRE_DISABLE_HOST_DISCOVERY", "1")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "stdout={}\nstderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn install_fake_tmux(home: &Path) {
    let tmux = home.join("fake-tmux");
    executable(
        &tmux,
        r#"#!/bin/sh
echo "$*" >> "$HOME/calls"
case "$1" in
  display-message) [ "$4" != "%99" ] || exit 1; echo "$4" ;;
  capture-pane)
    if [ -f "$HOME/busy-$5" ]; then
      printf '❯ 1. Allow once\n  2. Deny\n'
    else
      printf '────────────────────────\n❯ \n────────────────────────\n'
    fi ;;
  load-buffer) cat >> "$HOME/input" ;;
esac
"#,
    );
    // Each subprocess runs just one fixture, with an empty inherited environment.
    unsafe {
        std::env::set_var("HOME", home);
        std::env::set_var("FL_WIRE_TMUX_BIN", &tmux);
    }
}

#[test]
#[ignore = "only run in the explicitly isolated fixture subprocess"]
fn host_cli_session_fixture() {
    use fl_wire::dispatcher::{dispatch_operator_prompt_to_route, probe_route_composer_ready};

    let fixture = TempDir::new().unwrap();
    let home = fixture.path();
    install_fake_tmux(home);
    let store = MemStore::default();
    for (vendor, session_id) in [("muse", "%17"), ("grok", "%18")] {
        let route = |id: &str| VendorRoute::HostCli {
            vendor: vendor.into(),
            session_id: id.into(),
            cwd: Some(home.into()),
            tmux_target: None,
            tmux_pane: None,
        };
        let mut routes = RouteTable::default();
        routes.upsert_explicit(
            "diagnostic-recipient",
            route(session_id),
            At::from_unix_millis(10),
        );
        let msg = fixture_mail(&store);
        let receipts = dispatch_message_for_store(
            &store,
            &mut routes,
            Some(home),
            &msg,
            At::from_unix_millis(20),
        );
        assert_eq!(receipts[0].status, DeliveryStatus::Acked, "{vendor}");
        assert_eq!(store.list_wire_receipts(&msg.id).unwrap(), receipts);
        assert_eq!(probe_route_composer_ready(&route(session_id)), Some(true));
        dispatch_operator_prompt_to_route(&route(session_id), "owner", "hello").unwrap();
        let log = fs::read_to_string(home.join("calls")).unwrap();
        assert_eq!(
            log.matches(&format!("send-keys -t {session_id} Enter"))
                .count(),
            2,
            "{log}"
        );
        let err = dispatch_operator_prompt_to_route(&route("%99"), "owner", "hello").unwrap_err();
        assert!(err.contains("not live"), "{err}");
        assert_eq!(probe_route_composer_ready(&route("%99")), None);
    }
}

#[test]
#[ignore = "only run in the explicitly isolated fixture subprocess"]
fn host_cli_prompt_fixture() {
    use ferrohost_contracts::{
        Adapter, RouteEnvelope, TerminalPromptFallback, TerminalPromptMode, TerminalPromptPlan,
        TerminalPromptRoute, TerminalPromptSubmission,
    };
    use fl_wire::dispatcher::{
        OperatorPromptError, OperatorPromptIntent, PushError, dispatch_operator_prompt_to_route,
        format_push_message, probe_route_composer_ready, push_operator_prompt_to_route,
        push_operator_prompt_with_intent, push_operator_prompt_with_receipt,
    };
    use fl_wire::vendor_adapter::HostVendorAdapterRegistry;

    #[derive(Debug)]
    struct Fixture;

    impl Adapter for Fixture {
        fn vendor_id(&self) -> &'static str {
            "quill"
        }
    }

    impl TerminalPromptRoute for Fixture {
        fn plan_prompt(
            &self,
            route: &RouteEnvelope<serde_json::Value>,
            mode: TerminalPromptMode,
            terminal_override_set: bool,
            _: Option<&std::ffi::OsStr>,
        ) -> Result<TerminalPromptPlan, String> {
            assert_eq!(route.vendor, self.vendor_id());
            assert_eq!(mode, TerminalPromptMode::LiveOnly);
            assert!(terminal_override_set);
            assert_eq!(route.payload["tmux_pane"], "%14");
            let targets = match route.native_id.as_deref() {
                // Both hints are live. Only the named target is permitted.
                Some("native-id") => {
                    vec![route.payload["tmux_target"].as_str().unwrap().to_owned()]
                }
                // No fallback paste is permitted, even when the session itself is live.
                Some("%16") => Vec::new(),
                _ => return Err("fixture refused this binding".into()),
            };
            Ok(TerminalPromptPlan {
                targets,
                submission: TerminalPromptSubmission::TargetDefault,
                fallback: TerminalPromptFallback::Refuse("fixture terminal unavailable"),
            })
        }
    }

    let fixture = TempDir::new().unwrap();
    let home = fixture.path();
    install_fake_tmux(home);
    let input = home.join("input");
    let calls = home.join("calls");
    HostVendorAdapterRegistry::install_global(
        HostVendorAdapterRegistry::default()
            .with_terminal_prompt_routes([Arc::new(Fixture) as Arc<dyn TerminalPromptRoute>]),
    )
    .unwrap();
    let route = |vendor: &str, id: &str| VendorRoute::HostCli {
        vendor: vendor.into(),
        session_id: id.into(),
        cwd: Some(home.into()),
        tmux_target: Some("%12".into()),
        tmux_pane: Some("%14".into()),
    };
    let store = MemStore::default();
    for (id, expected, refusal) in [
        (
            "refused",
            DeliveryStatus::Pending,
            Some("fixture refused this binding"),
        ),
        (
            "%16",
            DeliveryStatus::Pending,
            Some("fixture terminal unavailable"),
        ),
        ("native-id", DeliveryStatus::Acked, None),
    ] {
        let mut routes = RouteTable::default();
        let admitted = route("Quill", id);
        routes.upsert_explicit(
            "diagnostic-recipient",
            admitted.clone(),
            At::from_unix_millis(10),
        );
        let msg = fixture_mail(&store);
        let receipts = dispatch_message_for_store(
            &store,
            &mut routes,
            Some(home),
            &msg,
            At::from_unix_millis(20),
        );
        assert_eq!(receipts.len(), 1);
        assert_eq!(receipts[0].attempts, 1);
        assert_eq!(receipts[0].status, expected);
        assert_eq!(store.list_wire_receipts(&msg.id).unwrap(), receipts);
        if let Some(reason) = refusal {
            let error = push_operator_prompt_to_route(&admitted, "owner", "hello").unwrap_err();
            assert_eq!(error, PushError::PlanRefused(reason.into()));
            let expected = OperatorPromptError::Push(error);
            for intent in [
                OperatorPromptIntent::Ordinary,
                OperatorPromptIntent::OwnerSendNow,
            ] {
                assert_eq!(
                    push_operator_prompt_with_intent(&admitted, "owner", "hello", intent)
                        .unwrap_err(),
                    expected
                );
                assert_eq!(
                    push_operator_prompt_with_receipt(&admitted, "owner", "hello", intent)
                        .unwrap_err(),
                    expected
                );
            }
            assert_eq!(
                dispatch_operator_prompt_to_route(&admitted, "owner", "hello").unwrap_err(),
                reason
            );
            assert_eq!(probe_route_composer_ready(&admitted), None);
            assert!(!input.exists());
        } else {
            assert_eq!(
                fs::read_to_string(&input).unwrap(),
                format!("{}\n", format_push_message(&msg))
            );
            dispatch_operator_prompt_to_route(&admitted, "owner", "hello").unwrap();
            assert!(
                fs::read_to_string(&input)
                    .unwrap()
                    .ends_with("[Operator Prompt via FerroDeck — from owner]\n\nhello\n")
            );
        }
    }
    let log = fs::read_to_string(&calls).unwrap();
    assert_eq!(log.matches("send-keys -t %12 Enter").count(), 2, "{log}");
    assert!(!log.contains("send-keys -t %14"), "{log}");

    // A legacy terminal without prompt policy retains the original pane-first path.
    dispatch_operator_prompt_to_route(&route("unplanned", "native-id"), "owner", "legacy").unwrap();
    assert!(
        fs::read_to_string(calls)
            .unwrap()
            .contains("send-keys -t %14 Enter")
    );

    let planned = route("Quill", "native-id");
    fs::write(home.join("busy-%14"), "").unwrap();
    assert_eq!(probe_route_composer_ready(&planned), Some(true));
    assert_eq!(
        probe_route_composer_ready(&route("unplanned", "native-id")),
        Some(false)
    );
    fs::rename(home.join("busy-%14"), home.join("busy-%12")).unwrap();
    assert_eq!(probe_route_composer_ready(&planned), Some(false));
}

#[test]
fn fake_transport_route_refresh_preserves_legacy_dispatch_decisions() {
    for changed in [true, false] {
        let output = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "fake_transport_fixture",
                "--ignored",
                "--nocapture",
            ])
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env(
                "DIAGNOSTIC_FIXTURE_CHANGED",
                if changed { "1" } else { "0" },
            )
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "changed={changed}\nstdout={}\nstderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

#[test]
#[ignore = "only run in the explicitly isolated fixture subprocess"]
fn fake_transport_fixture() {
    let changed = std::env::var("DIAGNOSTIC_FIXTURE_CHANGED").unwrap() == "1";
    let fixture = TempDir::new().unwrap();
    let home = fixture.path();
    let sessions = home.join(".local/share/muse/sessions");
    fs::create_dir_all(&sessions).unwrap();
    let transcript = sessions.join("session.jsonl");
    let call_log = home.join("calls");
    let before = serde_json::json!({
        "session_id": "before", "agentName": "diagnostic-recipient", "cwd": home,
    });
    let after = serde_json::json!({
        "session_id": "after", "agentName": "diagnostic-recipient", "cwd": home,
    });
    fs::write(&transcript, format!("{before}\n")).unwrap();
    let muse = home.join("fake-muse");
    executable(
        &muse,
        &format!(
            "#!/bin/sh\nset -eu\nprintf '%s\\n' \"$3\" >> {}\nif [ \"$3\" = before ]; then\n  {}\n  exit 1\nfi\n[ \"$3\" = after ]\n",
            shell_quote(&call_log),
            if changed {
                // Copy a JSON fixture rather than interpolate its contents into shell code.
                let replacement = home.join("replacement.jsonl");
                fs::write(&replacement, format!("{after}\n")).unwrap();
                format!(
                    "/bin/cp {} {}",
                    shell_quote(&replacement),
                    shell_quote(&transcript)
                )
            } else {
                ":".into()
            },
        ),
    );
    let tmux = home.join("fake-tmux");
    executable(&tmux, "#!/bin/sh\nexit 1\n");
    let _muse_fixture = fl_wire::test_isolation::register_executable(&muse).unwrap();

    // The parent never mutates its environment. Each child has one test and a clean,
    // fixture-only environment, so it cannot race other tests' TMUX_ENV_LOCK guards.
    // This subprocess runs one fixture and owns every path it exports.
    unsafe {
        std::env::set_var("HOME", home);
        std::env::set_var("XDG_CACHE_HOME", home.join(".cache"));
        std::env::set_var("XDG_CONFIG_HOME", home.join(".config"));
        std::env::set_var("XDG_DATA_HOME", home.join(".local/share"));
        std::env::set_var("FL_WIRE_MUSE_BIN", &muse);
        std::env::set_var("FL_WIRE_TMUX_BIN", &tmux);
        std::env::set_var("FL_WIRE_DISABLE_HOST_DISCOVERY", "1");
    }
    let store = MemStore::default();
    let msg = fixture_mail(&store);
    let mut routes = RouteTable::default();
    let updated = dispatch_message_for_store(
        &store,
        &mut routes,
        Some(home),
        &msg,
        At::from_unix_millis(20),
    );
    assert_eq!(updated.len(), 1);
    assert_eq!(
        updated[0].attempts, 1,
        "refresh must remain one receipt attempt"
    );
    assert_eq!(
        updated[0].status,
        if changed {
            DeliveryStatus::Acked
        } else {
            DeliveryStatus::Pending
        }
    );
    assert_eq!(store.list_wire_receipts(&msg.id).unwrap(), updated);
    assert!(matches!(&routes.get("diagnostic-recipient").unwrap().route,
        VendorRoute::Muse { session_id, .. } if session_id == if changed { "after" } else { "before" }));
    assert_eq!(
        fs::read_to_string(&call_log).unwrap(),
        if changed {
            "before\nafter\n"
        } else {
            "before\n"
        }
    );
}

fn fixture_mail(store: &MemStore) -> WireMessage {
    let (msg, initial) = store
        .send_wire(SendWireArgs {
            id: None,
            sender_id: None,
            sender_name: "synthetic-sender".into(),
            sender_host: None,
            to: WireAddress::AgentName("diagnostic-recipient".into()),
            kind: MessageKind::Mail,
            urgency: MessageUrgency::Normal,
            durable: false,
            subject: "fixture".into(),
            body: "fixture body".into(),
            reply_to: None,
            thread_id: None,
            deadline_at: None,
            at: At::from_unix_millis(10),
        })
        .unwrap();
    assert_eq!(initial.len(), 1);
    msg
}

use fl_core::agent::{AgentRecord, AreaRecord, RegisterAgentArgs, RegistryEvent};
use fl_core::ferrowire::{
    DeliveryReceipt, ThreadId, WireDeliveryAdmission, WireDeliveryClaim, WireDeliveryRuntime,
    WireFilter, WireImportReport, WireInboxItem, WireMessage,
};
use fl_core::ids::{AgentId, MessageId};
use fl_core::store::{AgentRegistry, StoreError};
use fl_store::RedbStore;
use fl_wire::daemon::{DaemonConfig, LocalClient, LocalRequest, LocalResponse, spawn_daemon};
use std::collections::VecDeque;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap()
}

#[derive(Clone, Copy, Default)]
enum Fault {
    #[default]
    Forward,
    Error,
}

struct FaultStore {
    inner: RedbStore,
    gets: Mutex<VecDeque<Fault>>,
    reads: Mutex<VecDeque<Fault>>,
    writes: Mutex<VecDeque<Fault>>,
    calls: Mutex<Vec<&'static str>>,
}

const SECRET_FAULT: &str = "ERROR_SECRET /private/token panic=PRIVATE_PAYLOAD";
impl FaultStore {
    fn fault(&self, queue: &Mutex<VecDeque<Fault>>) -> Fault {
        lock(queue).pop_front().unwrap_or_default()
    }
}
impl fl_core::store::StateStore for FaultStore {
    fn upsert_state(&self, args: UpsertStateArgs) -> Result<StateEntry, StoreError> {
        self.inner.upsert_state(args)
    }
    fn retire_memory(
        &self,
        scope: &StateScope,
        slug: &str,
        lifecycle: MemoryLifecycle,
        superseded_by: Option<StateId>,
        at: At,
        by: &str,
    ) -> Result<StateEntry, StoreError> {
        self.inner
            .retire_memory(scope, slug, lifecycle, superseded_by, at, by)
    }
    fn get_state(&self, id: &StateId) -> Result<Option<StateEntry>, StoreError> {
        self.inner.get_state(id)
    }
    fn get_state_by_key(
        &self,
        scope: &StateScope,
        concern: StateConcern,
        slug: &str,
    ) -> Result<Option<StateEntry>, StoreError> {
        self.inner.get_state_by_key(scope, concern, slug)
    }
    fn delete_state_by_key(
        &self,
        scope: &StateScope,
        concern: StateConcern,
        slug: &str,
    ) -> Result<bool, StoreError> {
        self.inner.delete_state_by_key(scope, concern, slug)
    }
    fn list_state(
        &self,
        scope: Option<&StateScope>,
        concern: Option<StateConcern>,
    ) -> Result<Vec<StateEntry>, StoreError> {
        self.inner.list_state(scope, concern)
    }
    fn state_revisions(&self, id: &StateId) -> Result<Vec<StateRevision>, StoreError> {
        self.inner.state_revisions(id)
    }
    fn list_conflicts(&self) -> Result<Vec<StateConflict>, StoreError> {
        self.inner.list_conflicts()
    }
    fn resolve_conflict(
        &self,
        id: &StateId,
        keep: &RevisionId,
        at: At,
        by: &str,
    ) -> Result<StateEntry, StoreError> {
        self.inner.resolve_conflict(id, keep, at, by)
    }
    fn state_revisions_after(
        &self,
        after_seq: u64,
    ) -> Result<Vec<(u64, StateRevision)>, StoreError> {
        self.inner.state_revisions_after(after_seq)
    }
    fn import_state_revisions(
        &self,
        revisions: &[StateRevision],
        merge_at: At,
    ) -> Result<(), StoreError> {
        self.inner.import_state_revisions(revisions, merge_at)
    }
    fn sync_cursor(&self, remote: &str) -> Result<Option<StateSyncCursor>, StoreError> {
        self.inner.sync_cursor(remote)
    }
    fn set_sync_cursor(&self, cursor: StateSyncCursor) -> Result<(), StoreError> {
        self.inner.set_sync_cursor(cursor)
    }
}
impl MessageStore for FaultStore {
    fn wire_queue_guarded(&self, receipt: &DeliveryReceipt) -> Result<bool, StoreError> {
        self.inner.wire_queue_guarded(receipt)
    }

    fn arm_wire_queue_guard(
        &self,
        receipt: &DeliveryReceipt,
        allow_format_raise: bool,
    ) -> Result<fl_core::ferrowire::WireQueueGuardArm, StoreError> {
        self.inner.arm_wire_queue_guard(receipt, allow_format_raise)
    }

    fn clear_wire_queue_guard_after_no_spawn(
        &self,
        receipt: &DeliveryReceipt,
    ) -> Result<bool, StoreError> {
        self.inner.clear_wire_queue_guard_after_no_spawn(receipt)
    }

    fn update_wire_receipt_for_recipient_id(
        &self,
        message_id: &MessageId,
        recipient_id: &fl_core::iri::Iri,
        status: DeliveryStatus,
        increment_attempts: bool,
        at: At,
    ) -> Result<Option<DeliveryReceipt>, StoreError> {
        self.update_wire_receipt(
            message_id,
            recipient_id.as_str(),
            status,
            increment_attempts,
            at,
        )
    }
    fn send_wire(
        &self,
        args: SendWireArgs,
    ) -> Result<(WireMessage, Vec<DeliveryReceipt>), StoreError> {
        lock(&self.calls).push("send");
        self.inner.send_wire(args)
    }
    fn send_wire_awaiting_daemon(
        &self,
        args: SendWireArgs,
    ) -> Result<(WireMessage, Vec<DeliveryReceipt>), StoreError> {
        lock(&self.calls).push("send");
        self.inner.send_wire_awaiting_daemon(args)
    }
    fn send_wire_recover_hosted(
        &self,
        args: SendWireArgs,
        queued_at: At,
    ) -> Result<(WireMessage, Vec<DeliveryReceipt>), StoreError> {
        lock(&self.calls).push("send");
        self.inner.send_wire_recover_hosted(args, queued_at)
    }

    fn list_wire_delivery_admissions(&self) -> Result<Vec<WireDeliveryAdmission>, StoreError> {
        self.inner.list_wire_delivery_admissions()
    }

    fn claim_wire_delivery_if_runtime(
        &self,
        receipt: &DeliveryReceipt,
        runtime: Option<&WireDeliveryRuntime>,
    ) -> Result<WireDeliveryClaim, StoreError> {
        self.inner.claim_wire_delivery_if_runtime(receipt, runtime)
    }

    fn mark_wire_awaiting_daemon(
        &self,
        _message_id: &MessageId,
        _queued_at: At,
    ) -> Result<(), StoreError> {
        unreachable!("diagnostic receipt test never queues a message")
    }

    fn list_wire_awaiting_daemon(&self) -> Result<Vec<(MessageId, At)>, StoreError> {
        self.inner.list_wire_awaiting_daemon()
    }
    fn clear_wire_awaiting_daemon(&self, message_id: &MessageId) -> Result<(), StoreError> {
        self.inner.clear_wire_awaiting_daemon(message_id)
    }
    fn get_wire_message(&self, id: &MessageId) -> Result<Option<WireMessage>, StoreError> {
        lock(&self.calls).push("get");
        match self.fault(&self.gets) {
            Fault::Error => Err(StoreError::Backend(SECRET_FAULT.into())),
            Fault::Forward => self.inner.get_wire_message(id),
        }
    }
    fn list_wire_receipts(&self, id: &MessageId) -> Result<Vec<DeliveryReceipt>, StoreError> {
        lock(&self.calls).push("receipts");
        match self.fault(&self.reads) {
            Fault::Error => Err(StoreError::Backend(SECRET_FAULT.into())),
            Fault::Forward => self.inner.list_wire_receipts(id),
        }
    }
    fn update_wire_receipt(
        &self,
        id: &MessageId,
        recipient: &str,
        status: DeliveryStatus,
        increment: bool,
        at: At,
    ) -> Result<Option<DeliveryReceipt>, StoreError> {
        lock(&self.calls).push("update");
        match self.fault(&self.writes) {
            Fault::Error => Err(StoreError::Backend(SECRET_FAULT.into())),
            Fault::Forward => self
                .inner
                .update_wire_receipt(id, recipient, status, increment, at),
        }
    }
    fn list_wire_inbox(&self, filter: &WireFilter) -> Result<Vec<WireInboxItem>, StoreError> {
        lock(&self.calls).push("inbox");
        self.inner.list_wire_inbox(filter)
    }
    fn list_wire_thread(&self, id: &ThreadId) -> Result<Vec<WireMessage>, StoreError> {
        lock(&self.calls).push("thread");
        self.inner.list_wire_thread(id)
    }
    fn list_wire_replies(&self, id: &MessageId) -> Result<Vec<WireMessage>, StoreError> {
        lock(&self.calls).push("replies");
        self.inner.list_wire_replies(id)
    }
    fn wire_messages_after(&self, seq: u64) -> Result<Vec<(u64, WireMessage)>, StoreError> {
        lock(&self.calls).push("messages_after");
        self.inner.wire_messages_after(seq)
    }
    fn wire_receipts_after(&self, seq: u64) -> Result<Vec<(u64, DeliveryReceipt)>, StoreError> {
        lock(&self.calls).push("receipts_after");
        self.inner.wire_receipts_after(seq)
    }
    fn import_wire_batch(
        &self,
        messages: &[WireMessage],
        receipts: &[DeliveryReceipt],
    ) -> Result<WireImportReport, StoreError> {
        lock(&self.calls).push("import");
        self.inner.import_wire_batch(messages, receipts)
    }
    fn prune_wire(&self, before: At) -> Result<usize, StoreError> {
        lock(&self.calls).push("prune");
        self.inner.prune_wire(before)
    }
}
impl AgentRegistry for FaultStore {
    fn upsert_area(&self, area: AreaRecord) -> Result<AreaRecord, StoreError> {
        self.inner.upsert_area(area)
    }
    fn get_area(&self, key: &str) -> Result<Option<AreaRecord>, StoreError> {
        self.inner.get_area(key)
    }
    fn list_areas(&self) -> Result<Vec<AreaRecord>, StoreError> {
        self.inner.list_areas()
    }
    fn delete_area(&self, key: &str, at: At, by: &str) -> Result<bool, StoreError> {
        self.inner.delete_area(key, at, by)
    }
    fn register_agent(&self, args: RegisterAgentArgs) -> Result<AgentRecord, StoreError> {
        self.inner.register_agent(args)
    }
    fn retire_agent(&self, id: &AgentId, at: At, by: &str) -> Result<AgentRecord, StoreError> {
        self.inner.retire_agent(id, at, by)
    }
    fn get_agent(&self, id: &AgentId) -> Result<Option<AgentRecord>, StoreError> {
        self.inner.get_agent(id)
    }
    fn agent_by_name(&self, key: &str) -> Result<Option<AgentRecord>, StoreError> {
        self.inner.agent_by_name(key)
    }
    fn list_agents(
        &self,
        project: Option<&str>,
        retired: bool,
    ) -> Result<Vec<AgentRecord>, StoreError> {
        self.inner.list_agents(project, retired)
    }
    fn registry_events_after(&self, seq: u64) -> Result<Vec<(u64, RegistryEvent)>, StoreError> {
        self.inner.registry_events_after(seq)
    }
    fn import_registry_events(&self, events: &[RegistryEvent]) -> Result<(), StoreError> {
        self.inner.import_registry_events(events)
    }
}

#[test]
fn successful_push_then_store_fault_exposes_status_without_resend() {
    for fault in ["write", "final_read"] {
        let output = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "daemon_store_fault_fixture",
                "--ignored",
                "--nocapture",
            ])
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("DIAGNOSTIC_STORE_FAULT", fault)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{fault}\nstdout={}\nstderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        let stderr = String::from_utf8(output.stderr).unwrap();
        let warning = stderr
            .lines()
            .find(|line| line.contains("dispatch hold: "))
            .unwrap();
        let (_, row) = warning.split_once("dispatch hold: ").unwrap();
        let row: serde_json::Value = serde_json::from_str(row).unwrap();
        assert_eq!(row["route_observations"][0]["outcome"], "returned_ok");
        for secret in [
            "ERROR_SECRET",
            "PRIVATE_PAYLOAD",
            "BODY_SECRET",
            "SUBJECT_SECRET",
            "SESSION_SECRET",
            "/private/token",
        ] {
            assert!(!warning.contains(secret), "{warning}");
        }
    }
}

struct FixtureClient(std::path::PathBuf);
impl FixtureClient {
    fn request(&mut self, request: &LocalRequest) -> Result<LocalResponse, String> {
        // Local RPC serves one request per connection.
        LocalClient::connect(&self.0, Duration::from_secs(3))
            .unwrap()
            .request(request)
    }
}

fn status(client: &mut FixtureClient) -> serde_json::Value {
    let LocalResponse::Status(status) = client
        .request(&LocalRequest::Status {
            include_codex_queues: false,
        })
        .unwrap()
    else {
        panic!("expected Status")
    };
    serde_json::to_value(status).unwrap()
}

#[test]
#[ignore = "only run in the explicitly isolated fixture subprocess"]
fn daemon_store_fault_fixture() {
    let fault = std::env::var("DIAGNOSTIC_STORE_FAULT").unwrap();
    let fixture = TempDir::new().unwrap();
    let home = fixture.path();
    let muse = home.join("fake-muse");
    executable(
        &muse,
        &format!(
            "#!/bin/sh\nset -eu\nprintf 'push\\n' >> {}\n",
            shell_quote(&home.join("calls"))
        ),
    );
    let tmux = home.join("fake-tmux");
    executable(&tmux, "#!/bin/sh\nexit 1\n");
    let _muse_fixture = fl_wire::test_isolation::register_executable(&muse).unwrap();
    // The subprocess owns all fixture paths; no inherited path can authorize access.
    unsafe {
        std::env::set_var("HOME", home);
        std::env::set_var("XDG_RUNTIME_DIR", home);
        std::env::set_var("XDG_CACHE_HOME", home.join("cache"));
        std::env::set_var("XDG_CONFIG_HOME", home.join("config"));
        std::env::set_var("XDG_DATA_HOME", home.join("data"));
        std::env::set_var("FL_WIRE_ROUTES", home.join("routes.json"));
        std::env::set_var("FL_WIRE_SOCKET", home.join("wire.sock"));
        std::env::set_var("FL_WIRE_MUSE_BIN", &muse);
        std::env::set_var("FL_WIRE_TMUX_BIN", &tmux);
        std::env::set_var("FL_WIRE_DISABLE_HOST_DISCOVERY", "1");
    }
    let store = Arc::new(FaultStore {
        inner: RedbStore::open(&home.join("fault.redb")).unwrap(),
        gets: Mutex::new(VecDeque::new()),
        reads: Mutex::new(VecDeque::new()),
        writes: Mutex::new(VecDeque::new()),
        calls: Mutex::new(Vec::new()),
    });
    if fault == "write" {
        lock(&store.writes).push_back(Fault::Error);
    } else {
        lock(&store.reads).extend([Fault::Forward, Fault::Error]);
    }
    let mut daemon = spawn_daemon(
        Arc::clone(&store),
        DaemonConfig {
            node_id: "fixture-node".into(),
            host: "fixture-host".into(),
            socket_path: home.join("wire.sock"),
            routes_path: Some(home.join("routes.json")),
            home_override: Some(home.to_path_buf()),
            listen_addr: None,
            peers: vec![],
            psk: vec![],
        },
    )
    .unwrap();
    let mut client = FixtureClient(daemon.socket_path().to_path_buf());
    let initial = status(&mut client);
    assert_eq!(
        initial["dispatch_diagnostics"]["records"],
        serde_json::json!([])
    );
    assert!(matches!(
        client
            .request(&LocalRequest::register(
                "diagnostic-recipient",
                VendorRoute::Muse {
                    session_id: "SESSION_SECRET".into(),
                    cwd: Some(home.to_path_buf()),
                    tmux_target: None,
                    tmux_pane: None
                },
                true,
            ))
            .unwrap(),
        LocalResponse::RouteRegistered
    ));
    let args = || SendWireArgs {
        id: None,
        sender_id: None,
        sender_name: "synthetic-sender".into(),
        sender_host: None,
        to: WireAddress::AgentName("diagnostic-recipient".into()),
        kind: MessageKind::Mail,
        urgency: MessageUrgency::Normal,
        durable: false,
        subject: "SUBJECT_SECRET".into(),
        body: "BODY_SECRET".into(),
        reply_to: None,
        thread_id: None,
        deadline_at: None,
        at: At::from_unix_millis(10),
    };
    let LocalResponse::Sent { message, .. } = client
        .request(&LocalRequest::Send { args: args() })
        .unwrap()
    else {
        panic!("expected sent")
    };
    let deadline = Instant::now() + Duration::from_secs(3);
    let first = loop {
        let value = status(&mut client);
        if value["dispatch_diagnostics"]["records"]
            .as_array()
            .unwrap()
            .len()
            == 1
        {
            break value["dispatch_diagnostics"].clone();
        }
        assert!(Instant::now() < deadline, "no fence observed");
        std::thread::sleep(Duration::from_millis(10));
    };
    let json = first.to_string();
    for secret in [
        "ERROR_SECRET",
        "PRIVATE_PAYLOAD",
        "BODY_SECRET",
        "SUBJECT_SECRET",
        "SESSION_SECRET",
        "/private/token",
    ] {
        assert!(!json.contains(secret), "{json}");
    }
    let row = &first["records"][0];
    assert_eq!(
        row["first_reason"],
        if fault == "write" {
            "receipt_write_error"
        } else {
            "final_receipt_read_error"
        }
    );
    assert_eq!(row["route_dispatch_calls"], 1);
    assert_eq!(row["route_observations"][0]["outcome"], "returned_ok");
    assert!(row["registration_generation"].is_null());
    let LocalResponse::Sent {
        message: later,
        receipts,
    } = client
        .request(&LocalRequest::Send { args: args() })
        .unwrap()
    else {
        panic!("expected sent")
    };
    assert_eq!(receipts[0].attempts, 0);
    assert_eq!(
        store.inner.list_wire_receipts(&later.id).unwrap()[0].attempts,
        0
    );
    client
        .request(&LocalRequest::Ack {
            message_ids: vec![message.id],
            recipient: "diagnostic-recipient".into(),
        })
        .unwrap();
    let before = lock(&store.calls).clone();
    for _ in 0..5 {
        assert_eq!(status(&mut client)["dispatch_diagnostics"], first);
    }
    assert_eq!(*lock(&store.calls), before);
    assert_eq!(fs::read_to_string(home.join("calls")).unwrap(), "push\n");
    daemon.stop();
}
