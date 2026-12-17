//! Isolate the compatibility dispatcher's PATH, home and fake Codex executables.
#![cfg(unix)]

use fl_core::at::At;
use fl_hub::{
    HttpRequest, HubServerConfig, HubState, drain_ready_session_queues, handle_http_request,
};
use fl_wire::identity::{RouteTable, VendorRoute};
use serde_json::json;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;

fn script(path: &Path, body: &str) {
    fs::write(path, format!("#!/bin/sh\n{body}\n")).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
}

#[test]
fn queue_codex_timeout_does_not_try_another_binary() {
    run_case("timeout");
}

#[test]
fn queue_codex_unsuccessful_exit_does_not_try_another_binary() {
    run_case("exit");
}

#[test]
fn queue_codex_missing_binaries_retain_a_draft() {
    run_case("missing");
}

#[test]
fn queue_codex_can_fall_back_after_a_spawn_failure() {
    run_case("fallback");
}

fn run_case(case: &str) {
    if std::env::var_os("QUEUE_CODEX_CHILD").is_none() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().canonicalize().unwrap();
        let status = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", std::thread::current().name().unwrap()])
            .env_clear()
            .env("QUEUE_CODEX_CHILD", "1")
            .env("HOME", &home)
            .env("PATH", &home)
            .current_dir(&home)
            .status()
            .unwrap();
        assert!(status.success(), "{case}");
        return;
    }
    let home = std::env::current_dir().unwrap();
    assert_eq!(std::env::var_os("HOME").unwrap(), home);
    assert_eq!(std::env::var_os("PATH").unwrap(), home);
    let state = HubState::new(HubServerConfig {
        store_path: home.join("store.redb"),
        home_override: Some(home.clone()),
        owner_token: Some("test-owner".into()),
        ..Default::default()
    });
    let mut routes = RouteTable::default();
    routes.upsert(
        "ada",
        VendorRoute::Codex {
            thread_id: "native".into(),
            cwd: Some(home.clone()),
        },
        At::from_unix_millis(1),
    );
    routes
        .save(Some(&home.join(".cache/agent-bus/routes.json")))
        .unwrap();

    if case == "timeout" {
        script(
            &home.join("codex"),
            "echo first >> calls\nexec /bin/sleep 90",
        );
    }
    if case == "exit" {
        script(&home.join("codex"), "echo first >> calls\nexit 1");
    }
    if case != "missing" {
        fs::create_dir_all(home.join(".local/bin")).unwrap();
        script(&home.join(".local/bin/codex"), "echo \"$@\" >> calls");
    }
    let enqueue = || {
        state
            .enqueue_session_prompt(
                "native",
                Some("ada".into()),
                "draft".into(),
                "body".into(),
                "owner".into(),
                vec![],
            )
            .0
    };
    let row = enqueue();
    let request = HttpRequest::new(
        "POST",
        format!("/api/v1/sessions/ada/queue/{}/send-now", row.id),
    )
    .with_header("Authorization", "Bearer test-owner")
    .with_json_body(&json!({}));
    let receipt = handle_http_request(&state, &request).json_value().unwrap();
    match case {
        "timeout" | "exit" => {
            assert_eq!(fs::read_to_string("calls").unwrap(), "first\n");
            assert_eq!(receipt["delivery_stage"], "unconfirmed");
            assert_eq!(receipt["queue"][0]["delivery_state"], "unconfirmed");
            enqueue();
            drain_ready_session_queues(&state);
            assert_eq!(fs::read_to_string("calls").unwrap(), "first\n");
        }
        "missing" => {
            assert_eq!(receipt["delivery_stage"], "refused", "{receipt}");
            assert_eq!(receipt["failure_stage"], "QueueSpawn");
            assert_eq!(receipt["queue"][0]["retained_as_draft"], true);
            assert_eq!(receipt["queue"][0]["failure_stage"], "QueueSpawn");
            assert_eq!(receipt["in_flight_unconfirmed"], false);
            enqueue();
            script(&home.join("codex"), "echo \"$@\" >> calls");
            drain_ready_session_queues(&state);
            assert_eq!(state.session_queue("native").len(), 1);
            assert_eq!(
                fs::read_to_string("calls").unwrap(),
                "queue --thread native --message body\n"
            );
        }
        "fallback" => {
            assert_eq!(receipt["delivery_stage"], "vendor_queued", "{receipt}");
            assert_eq!(
                fs::read_to_string("calls").unwrap(),
                "queue --thread native --message body\n"
            );
        }
        _ => unreachable!(),
    }
}
