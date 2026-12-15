//! Exercise the HTTP spin-up path, including the runtime call that unit tests disable.
#![cfg(unix)]

use std::os::unix::fs::PermissionsExt;
use std::process::Command;
use std::{env, fs};

use fl_hub::lifecycle::SPIN_UP_VENDORS;
use fl_hub::{HttpRequest, HubServerConfig, HubState, handle_http_request};
use serde_json::json;
use tempfile::TempDir;

#[test]
fn legacy_spin_up_only_opens_the_named_tmux_shell() {
    // Only the child process sees the fake tmux on PATH.
    if env::var_os("FL_TEST_STANDALONE_TMUX").is_none() {
        let fixture = TempDir::new().unwrap();
        let home = fixture.path().canonicalize().unwrap();
        let tmux = home.join("tmux");
        fs::write(
            &tmux,
            "#!/bin/sh\nprintf '%s\\n' \"$@\" >> \"$HOME/args\"\n",
        )
        .unwrap();
        fs::set_permissions(&tmux, fs::Permissions::from_mode(0o700)).unwrap();
        let status = Command::new(env::current_exe().unwrap())
            .args(["--exact", "legacy_spin_up_only_opens_the_named_tmux_shell"])
            .env_clear()
            .env("FL_TEST_STANDALONE_TMUX", "1")
            .env("FL_WIRE_DISABLE_HOST_DISCOVERY", "1")
            .env("PATH", &home)
            .env("HOME", &home)
            .current_dir(&home)
            .status()
            .unwrap();
        assert!(status.success());
        let expected: String = SPIN_UP_VENDORS
            .iter()
            .map(|id| format!("new-session\n-d\n-s\nFixture-{id}\n-n\n{id}\n"))
            .collect();
        assert_eq!(fs::read_to_string(home.join("args")).unwrap(), expected);
        return;
    }

    let home = env::current_dir().unwrap();
    assert_eq!(env::var_os("PATH").unwrap(), home.as_os_str());
    let state = HubState::new(HubServerConfig {
        home_override: Some(home.clone()),
        repo_root: home.clone(),
        store_path: home.join("store.redb"),
        owner_token: Some("fixture-owner".into()),
        ..Default::default()
    });
    for id in SPIN_UP_VENDORS {
        let request = HttpRequest::new("POST", "/api/v1/sessions/spin-up")
            .with_header("Authorization", "Bearer fixture-owner")
            .with_json_body(&json!({
                "persona": format!("fixture-{id}"), "project": "fixture", "role": "assistant",
                "vendor": id, "model": "record-only", "hosted": true
            }));
        let response = handle_http_request(&state, &request);
        assert_eq!(response.status, 200, "{id}");
        let body = response.json_value().unwrap();
        assert_eq!(body["session_id"], format!("{id}:fixture-{id}"));
        assert_eq!(body["tmux_target"], format!("Fixture-{id}:{id}"));
        assert_eq!(body["model"], "record-only");
    }
}
