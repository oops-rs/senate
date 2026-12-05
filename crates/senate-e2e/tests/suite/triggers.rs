//! The CLI reads its own config for previews. Writes take the same IPC
//! request from a verified operator to the machine's private server.
#![allow(clippy::unwrap_used)]
use crate::common::{Desk, committee};
use senate_bridge::{
    ipc::{self, Request},
    testenv,
};
use senate_core::{Hub, Locale, Seq, trigger::Admin};
use serde_json::{Value, json};
use std::time::Duration;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn machine_trigger_cli_and_operator_delivery() {
    let root = tempfile::tempdir_in(std::env::temp_dir()).unwrap();
    let mut desk = Desk::new(
        root.path(),
        "alice",
        Locale::En,
        &format!(
            r#"
[local]
speaker = "senator::alice"
[[schedules]]
name = "nightly"
cron = "0 0 29 2 *"
committee = "{}"
prompt = "Check dependencies"
dedupe_window_secs = 3600
[[webhooks]]
name = "build"
committee = "{}"
secret_file = "webhook-key"
template = "Build {{{{title}}}}"
"#,
            committee(),
            committee()
        ),
    );
    let paths = desk.laptop.paths.clone();
    let payload = root.path().join("sample.json");
    std::fs::write(&payload, r#"{"title":"finished"}"#).unwrap();
    let cli = |args: &[&str]| {
        let mut cmd = std::process::Command::new(env!("CARGO_BIN_EXE_senate-e2e-cli"));
        testenv::isolate(&mut cmd, root.path());
        cmd.env("SENATE_HOME", paths.home())
            .args(args)
            .output()
            .unwrap()
    };
    // Preview works before the daemon or the signing credential exists.
    let preview = cli(&[
        "schedule",
        "test-webhook",
        "build",
        "--payload",
        payload.to_str().unwrap(),
    ]);
    assert!(preview.status.success(), "{preview:?}");
    assert_eq!(
        String::from_utf8(preview.stdout).unwrap().trim(),
        "Build finished"
    );
    std::fs::write(paths.home().join("webhook-key"), "fixture-secret").unwrap();
    desk.start().await;
    let listing = cli(&["schedule", "list"]);
    assert!(listing.status.success(), "{listing:?}");
    assert!(
        String::from_utf8(listing.stdout)
            .unwrap()
            .contains("/v1/webhooks/build")
    );
    // The daemon's in-process test client carries the fixture operator identity.
    let socket = paths.socket();
    let invoke = |command| {
        let socket = &socket;
        async move {
            ipc::request::<Value>(
                socket,
                &Request::Schedule { command },
                Duration::from_secs(2),
                Duration::from_secs(5),
            )
            .await
        }
    };
    assert_eq!(
        invoke(Admin::Run {
            name: "nightly".into()
        })
        .await
        .unwrap(),
        "posted"
    );
    assert_eq!(
        invoke(Admin::Run {
            name: "nightly".into()
        })
        .await
        .unwrap(),
        "cooldown"
    );
    assert_eq!(
        invoke(Admin::Send {
            name: "build".into(),
            payload: json!({"title":"sent"})
        })
        .await
        .unwrap(),
        "posted"
    );
    let endpoint = format!("{}/v1/webhooks/build", desk.senate().url);
    let received = reqwest::Client::new()
        .post(endpoint)
        .header("X-Gitlab-Token", "fixture-secret")
        .json(&json!({"title":"from HTTP"}))
        .send()
        .await
        .unwrap();
    assert!(received.status().is_success());
    let events = desk
        .senate()
        .daemon
        .hub
        .read(&committee(), Seq::ZERO, 100)
        .await
        .unwrap();
    let bodies: Vec<_> = events
        .iter()
        .filter(|e| e.meta.contains_key("trigger"))
        .map(|e| e.body.as_str())
        .collect();
    assert_eq!(
        bodies,
        ["Check dependencies", "Build sent", "Build from HTTP"]
    );
    desk.stop().await;
}
