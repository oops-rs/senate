//! Isolated daemons, password CLI, legacy restricted grants and a real PTY host.
#![allow(clippy::unwrap_used)]
use crate::common;

use common::{Harness, committee, fast_timing, name, path};
use senate_bridge::daemon::{DaemonOptions, start_with_host_binary};
use senate_bridge::ipc::{self, HostedRuntime, Request, SpawnReply};
use senate_bridge::remote::{AppStream, Client, Control, Device, Scopes};
use senate_bridge::{Paths, testenv};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWriteExt};

const BIN: &str = env!("CARGO_BIN_EXE_senate");
const WAIT: Duration = Duration::from_secs(10);

fn senate(home: &Path) -> tokio::process::Command {
    let mut cmd = tokio::process::Command::new(BIN);
    let root = std::env::var_os(testenv::CONFINE_ENV).unwrap();
    testenv::isolate_async(&mut cmd, Path::new(&root));
    cmd.env("SENATE_HOME", home).kill_on_drop(true);
    cmd
}

#[tokio::test]
async fn remote_machines_loopback() {
    let temp = tempfile::tempdir_in("/tmp").unwrap();
    std::fs::set_permissions(temp.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let mut child = tokio::process::Command::new(std::env::current_exe().unwrap());
    child.args([
        "--exact",
        "remote_machines::remote_test_child",
        "--ignored",
        "--nocapture",
    ]);
    testenv::isolate_async(&mut child, temp.path());
    child.env("TMPDIR", temp.path()).kill_on_drop(true);
    assert!(
        tokio::time::timeout(Duration::from_secs(80), child.status())
            .await
            .unwrap()
            .unwrap()
            .success()
    );
}

async fn request<T: serde::de::DeserializeOwned>(target: &Harness, request: &Request) -> T {
    ipc::request(&target.socket(), request, WAIT, WAIT)
        .await
        .unwrap()
}

async fn control<T: serde::de::DeserializeOwned>(target: &Harness, command: Control) -> T {
    request(target, &Request::RemoteControl { command }).await
}

/// Restricted grants from the previous release.
struct PairGrant<'a> {
    attach: bool,
    watch: bool,
    valid_secs: u64,
    app: &'a [&'a str],
}

async fn legacy_device(
    target: &Harness,
    client: &Harness,
    alias: &str,
    grant: PairGrant<'_>,
) -> Device {
    let PairGrant {
        attach,
        watch,
        valid_secs,
        app,
    } = grant;
    // Exercise old, restricted grants independently of the password CLI.
    let app_speaker = app.contains(&"--app-speaker");
    let app_control = app_speaker || app.contains(&"--ios");
    let scopes = Scopes {
        watch: watch || attach || app.contains(&"--ios"),
        attach: attach || app.contains(&"--ios"),
        app_read: app_control || app.contains(&"--app-read"),
        app_control,
        app_speaker,
        node: false,
    };
    let at = control(target, Control::Listening).await;
    let device = senate_bridge::remote::fixture_device(
        &target.paths,
        &client.paths,
        &name(alias),
        at,
        scopes,
        valid_secs,
    )
    .unwrap();
    let _: Vec<Device> = control(target, Control::Devices).await;
    Client::open(&client.paths, &name(alias))
        .unwrap()
        .list()
        .await
        .unwrap();
    device
}

/// Protocol v5: the Senate app's requests and streams from paired devices,
/// each tier behind its own grant, Speaker acts behind the device's user
/// verification too, and every write in the app audit.
async fn app_protocol(target: &Harness, client: &Harness, session: &str) {
    let say = |body: &str| Request::Say {
        session: Default::default(),
        committee: Some(committee()),
        kind: ipc::SayKind::Note,
        to: Vec::new(),
        at: None,
        body: body.into(),
        thread: None,
        id: None,
    };
    legacy_device(
        target,
        client,
        "reader",
        PairGrant {
            attach: false,
            watch: false,
            valid_secs: 60,
            app: &["--app-read"],
        },
    )
    .await;
    let reader = Client::open(&client.paths, &name("reader")).unwrap();
    let status = reader
        .app_call(&Request::Status, false, WAIT)
        .await
        .unwrap();
    assert!(status.ok, "{:?}", status.error);
    let sessions = reader
        .app_call(&Request::Sessions, false, WAIT)
        .await
        .unwrap();
    assert!(
        sessions.result.unwrap().to_string().contains(session),
        "the person's session listing"
    );
    let refused = reader.app_call(&say("from the reader"), false, WAIT).await;
    assert!(
        refused
            .unwrap_err()
            .to_string()
            .contains("no app_control grant"),
        "a read grant writes nothing"
    );
    for local_only in [
        Request::RemoteControl {
            command: Control::Devices,
        },
        Request::PruneHosts,
        Request::Inbox {
            session: ipc::SessionSelector {
                session_id: Some(session.into()),
                claude_pid: None,
            },
            committee: None,
            agent: None,
            all: false,
        },
    ] {
        let error = reader.app_call(&local_only, true, WAIT).await.unwrap_err();
        assert!(
            error
                .to_string()
                .contains("not available from a paired device"),
            "{error}"
        );
    }
    // The v4 calls still work for a device paired with app grants only.
    assert_eq!(reader.list().await.unwrap().len(), 1);
    let mut watch = reader.app_stream(AppStream::Watch).await.unwrap();
    let mut first = String::new();
    tokio::time::timeout(WAIT, watch.read_line(&mut first))
        .await
        .unwrap()
        .unwrap();
    assert!(first.contains("\"watching\":true"), "{first}");
    let mut timeline = reader
        .app_stream(AppStream::Timeline {
            session_id: session.into(),
            after: 0,
        })
        .await
        .unwrap();
    let mut update = String::new();
    tokio::time::timeout(WAIT, timeline.read_line(&mut update))
        .await
        .unwrap()
        .unwrap();
    assert!(!update.trim().is_empty());
    drop((watch, timeline));

    legacy_device(
        target,
        client,
        "phone",
        PairGrant {
            attach: false,
            watch: true,
            valid_secs: 60,
            app: &["--ios"],
        },
    )
    .await;
    let phone = Client::open(&client.paths, &name("phone")).unwrap();
    let posted = phone
        .app_call(&say("from the phone"), false, WAIT)
        .await
        .unwrap();
    assert!(posted.ok, "{:?}", posted.error);
    let unsafe_off = Request::SetUnsafeMode { enabled: false };
    let error = phone.app_call(&unsafe_off, true, WAIT).await.unwrap_err();
    assert!(
        error.to_string().contains("no app_speaker grant"),
        "{error}"
    );

    legacy_device(
        target,
        client,
        "speaker",
        PairGrant {
            attach: false,
            watch: true,
            valid_secs: 60,
            app: &["--app-speaker"],
        },
    )
    .await;
    let speaker = Client::open(&client.paths, &name("speaker")).unwrap();
    let error = speaker
        .app_call(&unsafe_off, false, WAIT)
        .await
        .unwrap_err();
    assert!(error.to_string().contains("Face ID"), "{error}");
    let decided = speaker.app_call(&unsafe_off, true, WAIT).await.unwrap();
    assert!(decided.ok, "{:?}", decided.error);

    tokio::time::timeout(WAIT, async {
        loop {
            let audit = std::fs::read_to_string(target.paths.home().join("remote/audit-app.jsonl"))
                .unwrap_or_default();
            let records: Vec<serde_json::Value> = audit
                .lines()
                .filter_map(|line| serde_json::from_str(line).ok())
                .collect();
            let seen = |kind: &str, scope: &str, verified: bool, outcome: &str| {
                records.iter().any(|record| {
                    record["kind"] == kind
                        && record["scope"] == scope
                        && record["user_verified"] == verified
                        && record["outcome"] == outcome
                })
            };
            if seen("say", "control", false, "ok")
                && seen("say", "control", false, "no_grant")
                && seen("remote_control", "none", true, "not_remote")
                && seen("set_unsafe_mode", "speaker", false, "unverified")
                && seen("set_unsafe_mode", "speaker", true, "no_grant")
                && seen("set_unsafe_mode", "speaker", true, "ok")
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
}

async fn until(stream: &mut (impl AsyncRead + Unpin), needle: &[u8]) {
    tokio::time::timeout(WAIT, async {
        let mut bytes = Vec::new();
        while !bytes.windows(needle.len()).any(|part| part == needle) {
            let mut buf = [0u8; 1024];
            let len = stream.read(&mut buf).await.unwrap();
            assert!(len != 0, "stream ended before marker");
            bytes.extend_from_slice(&buf[..len]);
        }
    })
    .await
    .unwrap();
}

async fn closed(stream: &mut (impl AsyncRead + Unpin)) {
    tokio::time::timeout(WAIT, async {
        let mut buf = [0u8; 4096];
        while matches!(stream.read(&mut buf).await, Ok(1..)) {}
    })
    .await
    .unwrap();
}

async fn terminal(client: &Harness, args: &[&str], attach: bool) {
    let mut command = senate(client.paths.home());
    command.args(args);
    let (pty, pts) = pty_process::open().unwrap();
    pty.resize(pty_process::Size::new(24, 80)).unwrap();
    let mut child = pty_process::Command::from(command).spawn(pts).unwrap();
    let (mut output, mut input) = pty.into_split();
    if attach {
        until(&mut output, b"\x1b[c").await;
        input.write_all(b"\x1b[?0u\x1b[?62;22c").await.unwrap();
        until(&mut output, b"\x1b[=7u").await;
        input.write_all(b"remote keys \x1b[1;").await.unwrap();
        input.write_all(b"5:2A\r").await.unwrap();
        until(&mut output, b"got:remote keys \x1b[1;5:2A").await;
        input.write_all(b"\x1d").await.unwrap();
    } else {
        // Watch opens in Chat view on the session's tile (no sidebar at 80
        // columns); `t` shows its terminal.
        until(&mut output, b"refund-v2::main").await;
        input.write_all(b"t").await.unwrap();
        until(&mut output, b"terminal fixture").await;
        input.write_all(b"q").await.unwrap();
    }
    assert!(
        tokio::time::timeout(WAIT, child.wait())
            .await
            .unwrap()
            .unwrap()
            .success()
    );
}

#[tokio::test]
#[ignore = "called by the isolated loopback test"]
async fn remote_test_child() {
    assert!(std::env::var_os(testenv::CONFINE_ENV).is_some());
    let mut target = Harness::with_committees(&["refund-v2"]).await;
    let recording = senate_bridge::notify::Recording::new();
    target.desktop = Some(senate_bridge::notify::Desktop::new(recording.clone()));
    let mut client = Harness::new().await;
    let project = target.workdir("project", None);
    let program = target.dir.path().join("fixture");
    let test = std::env::current_exe().unwrap();
    std::fs::write(
        &program,
        format!(
            "#!/bin/sh\nprintf '\\033[>7uterminal fixture\\r\\n'\n\
        while IFS= read -r line; do\n\
        if [ \"$line\" = guard ]; then\n\
          {test:?} --exact remote_machines::remote_agent_child --ignored > guard-result 2>&1 && touch guard-passed\n\
        else printf 'got:%s\\r\\n' \"$line\"; fi\n\
        done\n"
        ),
    )
    .unwrap();
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700)).unwrap();
    std::fs::write(
        target.paths.config(),
        format!(
            "[remote]\nexperimental = true\nlisten = \"127.0.0.1:0\"\n[companion]\nclaude_bin = {:?}\n",
            program.to_str().unwrap()
        ),
    )
    .unwrap();
    let valid_config = std::fs::read(target.paths.config()).unwrap();
    std::fs::write(target.paths.config(), "[remote]\nexperimental = \"bad\"\n").unwrap();
    target.start().await;
    let _: ipc::StatusReply = request(&target, &Request::Status).await;
    target.stop().await;
    std::fs::write(target.paths.config(), valid_config).unwrap();
    // The old local listener flag alone cannot enable machine access.
    target.start().await;
    let unauthorized = ipc::request::<String>(
        &target.socket(),
        &Request::RemoteControl {
            command: Control::Devices,
        },
        WAIT,
        WAIT,
    )
    .await
    .unwrap_err();
    assert!(unauthorized.to_string().contains("disabled"));
    senate_bridge::remote::enable(&target.paths, "127.0.0.1:0".parse().unwrap(), false).unwrap();
    target.stop().await;

    // Isolated tests use a file-backed key. Withhold it across startup
    // and local IPC, then restore it only for the first TLS handshake.
    let remote_dir = target.paths.home().join("remote");
    let host_key = std::fs::read_dir(&remote_dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .find(|p| p.file_name().unwrap().to_string_lossy().starts_with("key-"))
        .unwrap();
    let withheld = remote_dir.join("withheld");
    std::fs::rename(&host_key, &withheld).unwrap();

    // A user-owned legacy registry is outside the authority store.
    std::fs::write(
        target.paths.home().join("remote/devices-v2.json"),
        "tampered user registry",
    )
    .unwrap();
    target.daemon = Some(
        start_with_host_binary(
            DaemonOptions {
                paths: target.paths.clone(),
                config: target.config.clone(),
                timing: fast_timing(),
                desktop: target.desktop.clone(),
            },
            BIN.into(),
        )
        .await
        .unwrap(),
    );
    client.start().await;
    let disabled = ipc::request::<String>(
        &client.socket(),
        &Request::RemoteControl {
            command: Control::Devices,
        },
        WAIT,
        WAIT,
    )
    .await
    .unwrap_err();
    assert!(disabled.to_string().contains("disabled"));

    let launched: SpawnReply = request(
        &target,
        &Request::Spawn {
            remote_caller: None,
            attempt_id: None,
            session: Default::default(),
            runtime: Some(HostedRuntime::Claude),
            profile: None,
            committee: committee(),
            alias: Some(path("main")),
            duty: None,
            cwd: project.clone().into(),
            chair: false,
            secretary: false,
            prompt: None,
            model: Default::default(),
            machine: None,
        },
    )
    .await;
    let devices: Vec<Device> = control(&target, Control::Devices).await;
    assert!(devices.is_empty());
    std::fs::rename(&withheld, &host_key).unwrap();
    let device = legacy_device(
        &target,
        &client,
        "target",
        PairGrant {
            attach: false,
            watch: true,
            valid_secs: 60,
            app: &[],
        },
    )
    .await;
    // Ordinary traffic must reuse the signer loaded during the first list.
    std::fs::rename(&host_key, &withheld).unwrap();
    let remote = Client::open(&client.paths, &name("target")).unwrap();
    let rows = remote.list().await.unwrap();
    std::fs::rename(&withheld, &host_key).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].label, "refund-v2::main");
    let session = rows[0].session.clone();
    assert_eq!(session, launched.session_id);
    client.server.state.inner.lock().unwrap().chair = Some((launched.senator.clone(), true));
    let role_elsewhere = senate(client.paths.home())
        .args(["attach", "refund-v2::chair"])
        .output()
        .await
        .unwrap();
    // The role's holder runs on the paired machine: attach goes there by
    // itself (and, with no terminal here, stops at needing one).
    assert!(!role_elsewhere.status.success());
    let said = String::from_utf8_lossy(&role_elsewhere.stderr);
    assert!(
        said.contains("Connecting to target") && !said.contains("--machine"),
        "{said}"
    );
    // `--local` never leaves this machine.
    let local_only = senate(client.paths.home())
        .args(["attach", "--local", "refund-v2::chair"])
        .output()
        .await
        .unwrap();
    assert!(!local_only.status.success());
    let said = String::from_utf8_lossy(&local_only.stderr);
    assert!(
        said.contains("has no Senate-owned session on this machine")
            && !said.contains("Connecting to"),
        "{said}"
    );
    legacy_device(
        &target,
        &client,
        "metadata",
        PairGrant {
            attach: false,
            watch: false,
            valid_secs: 60,
            app: &[],
        },
    )
    .await;
    let metadata = Client::open(&client.paths, &name("metadata")).unwrap();
    assert_eq!(metadata.list().await.unwrap().len(), 1);
    assert!(
        metadata
            .stream(session.clone(), false)
            .await
            .err()
            .unwrap()
            .to_string()
            .contains("no watch grant")
    );
    assert!(
        metadata
            .app_call(&Request::Status, false, WAIT)
            .await
            .unwrap_err()
            .to_string()
            .contains("no app_read grant")
    );
    app_protocol(&target, &client, &session).await;
    let mut input_watch = remote.stream(session.clone(), false).await.unwrap();
    until(&mut input_watch, b"terminal fixture").await;
    input_watch
        .write_all(b"unexpected watch input")
        .await
        .unwrap();
    closed(&mut input_watch).await;
    let mut viewer = remote.stream(session.clone(), false).await.unwrap();
    until(&mut viewer, b"terminal fixture").await;
    assert!(
        remote
            .stream(session.clone(), true)
            .await
            .err()
            .unwrap()
            .to_string()
            .contains("no attach grant")
    );

    terminal(&client, &["watch", "--machine", "target"], false).await;
    let mut list = senate(client.paths.home());
    let result = list
        .args(["session", "list", "--all-machines"])
        .output()
        .await
        .unwrap();
    assert!(result.status.success());
    let listed = String::from_utf8(result.stdout).unwrap();
    assert!(
        listed.contains("local:") && listed.contains("target · refund-v2::main"),
        "{listed}"
    );

    let machine_path = client.paths.home().join("remote/machines/target.json");
    let good = std::fs::read(&machine_path).unwrap();
    let mut wrong: serde_json::Value = serde_json::from_slice(&good).unwrap();
    wrong["host"] = wrong["identity"]["cert"].clone();
    std::fs::write(&machine_path, serde_json::to_vec(&wrong).unwrap()).unwrap();
    assert!(
        Client::open(&client.paths, &name("target"))
            .unwrap()
            .list()
            .await
            .is_err()
    );
    std::fs::write(&machine_path, &good).unwrap();

    let root = std::path::PathBuf::from(std::env::var_os(testenv::CONFINE_ENV).unwrap());
    let profile = root
        .join("authorization")
        .join(format!("{}.v3.json", senate_bridge::service::current_uid()));
    let older_profile = std::fs::read(&profile).unwrap();
    senate_bridge::remote::authority_for(&target.paths)
        .unwrap()
        .revoke(&device.id)
        .unwrap();
    closed(&mut viewer).await;
    assert!(
        remote.list().await.is_err(),
        "revoked client key must fail a new handshake"
    );

    let device = legacy_device(
        &target,
        &client,
        "interactive",
        PairGrant {
            attach: true,
            watch: true,
            valid_secs: 60,
            app: &[],
        },
    )
    .await;
    let remote = Client::open(&client.paths, &name("interactive")).unwrap();
    terminal(
        &client,
        &["attach", "--machine", "interactive", "refund-v2::chair"],
        true,
    )
    .await;
    let mut attached = remote.stream(session.clone(), true).await.unwrap();
    assert_eq!(attached.read_u8().await.unwrap(), 4);
    attached.write_all(b"\x01\0\x18\0\x50").await.unwrap();
    let mut busy = remote.stream(session.clone(), true).await.unwrap();
    assert_eq!(busy.read_u8().await.unwrap(), 0);
    until(&mut attached, b"terminal fixture").await;
    attached.write_all(b"\x02\0\x06guard\r").await.unwrap();
    tokio::time::timeout(WAIT, async {
        while !project.join("guard-passed").exists() {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .unwrap_or_else(|e| {
        panic!(
            "{e}: {:?}",
            std::fs::read_to_string(project.join("guard-result"))
        )
    });
    let audit_path = target.paths.home().join("remote/audit-important.jsonl");
    let audit_backup = audit_path.with_extension("saved");
    tokio::time::timeout(WAIT, async {
        loop {
            if std::fs::read_to_string(target.paths.home().join("remote/audit-attach.jsonl"))
                .is_ok_and(|log| log.contains("\"action\":\"attach\""))
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    std::fs::rename(&audit_path, &audit_backup).unwrap();
    std::fs::create_dir(&audit_path).unwrap();
    senate_bridge::remote::authority_for(&target.paths)
        .unwrap()
        .revoke(&device.id)
        .unwrap();
    closed(&mut attached).await;

    legacy_device(
        &target,
        &client,
        "short-lived",
        PairGrant {
            attach: false,
            watch: true,
            valid_secs: 3,
            app: &[],
        },
    )
    .await;
    let short = Client::open(&client.paths, &name("short-lived")).unwrap();
    let mut watch = short.stream(session, false).await.unwrap();
    until(&mut watch, b"terminal fixture").await;
    closed(&mut watch).await;

    let mut list = senate(client.paths.home());
    let result = list
        .args(["session", "list", "--all-machines"])
        .output()
        .await
        .unwrap();
    assert!(result.status.success());
    let listed = String::from_utf8(result.stdout).unwrap();
    assert!(listed.contains("target:\n  unreachable"), "{listed}");

    let audit = std::fs::read_to_string(audit_backup).unwrap()
        + &std::fs::read_to_string(target.paths.home().join("remote/audit.jsonl")).unwrap()
        + &std::fs::read_to_string(target.paths.home().join("remote/audit-attach.jsonl")).unwrap();
    for action in [
        "join",
        "connect",
        "list",
        "watch",
        "attach_denied",
        "attach",
        "revoke",
        "disconnect",
    ] {
        assert!(
            audit.contains(&format!("\"action\":\"{action}\"")),
            "{audit}"
        );
    }
    assert!(!audit.contains("enrollment_connect"), "{audit}");

    // The CLI reads only stdin. Refused rotation must leave the password valid.
    let store = senate_bridge::remote::authority_for(&target.paths).unwrap();
    let password = store.rotate_password().unwrap();
    let _: Vec<Device> = control(&target, Control::Devices).await;
    let refused = senate(target.paths.home())
        .args(["setup", "remote", "password", "--new"])
        .output()
        .await
        .unwrap();
    assert!(!refused.status.success());
    assert!(String::from_utf8_lossy(&refused.stderr).contains("password --new"));
    let at = remote.at().to_string();
    for presence in [true, false] {
        let home = client.dir.path().join(format!("joining-{presence}"));
        let paths = Paths::new(&home);
        paths.ensure_home().unwrap();
        std::fs::write(paths.config(),format!("person = \"fixture\"\n[remote]\nmachine_name = \"fixture\"\n[security]\nuser_presence_auth = {presence}\n")).unwrap();
        for args in [
            vec!["setup", "remote", "connect", "client", "--at", &at],
            vec!["setup", "node", "join", &at, "--name", "hub"],
        ] {
            use std::process::Stdio;
            let mut child = senate(&home)
                .args(args)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap();
            child
                .stdin
                .take()
                .unwrap()
                .write_all(format!("{password}\n").as_bytes())
                .await
                .unwrap();
            let output = child.wait_with_output().await.unwrap();
            for text in [&output.stdout, &output.stderr] {
                assert!(!String::from_utf8_lossy(text).contains(&password));
            }
            assert!(
                output.status.success(),
                "password join failed with {}: {}",
                output.status,
                String::from_utf8_lossy(&output.stderr)
            );
        }
        for alias in ["hub", "client"] {
            Client::open(&paths, &name(alias))
                .unwrap()
                .list()
                .await
                .unwrap();
        }
    }
    let output = senate(target.paths.home())
        .args(["setup", "remote", "devices"])
        .output()
        .await
        .unwrap();
    assert!(output.status.success());
    let listed = String::from_utf8_lossy(&output.stdout);
    assert!(listed.starts_with("Name  Kind  ID  Last connected"));
    assert!(listed.contains("fixture  node") && listed.contains("fixture  cli"));
    for device in store
        .read()
        .unwrap()
        .devices
        .values()
        .filter(|d| d.name == "fixture")
    {
        let status = senate(target.paths.home())
            .args(["setup", "remote", "revoke", &device.id[..16]])
            .status()
            .await
            .unwrap();
        assert!(status.success());
    }
    let latest_profile = std::fs::read(&profile).unwrap();
    std::fs::write(&profile, &older_profile).unwrap();
    tokio::time::timeout(WAIT, async {
        while metadata.list().await.is_ok() {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .unwrap();
    let _: ipc::StatusReply = request(&target, &Request::Status).await;
    std::fs::write(&profile, &latest_profile).unwrap();
    tokio::time::timeout(WAIT, async {
        while metadata.list().await.is_err() {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .unwrap();
    assert!(
        remote.list().await.is_err(),
        "restoring current policy must not restore the revoked grant"
    );
    store.disable().unwrap();
    tokio::time::timeout(WAIT, async {
        while metadata.list().await.is_ok() {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .unwrap();
    let _: ipc::StatusReply = request(&target, &Request::Status).await;
    tokio::time::timeout(WAIT, async {
        loop {
            let entries = recording.posted();
            if entries
                .iter()
                .any(|(_, body)| body.contains("listener was enabled"))
                && entries
                    .iter()
                    .any(|(_, body)| body.contains("Device joined"))
                && entries
                    .iter()
                    .any(|(_, body)| body.contains("listener was disabled"))
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
    })
    .await
    .unwrap();
    let status = senate(target.paths.home())
        .arg("status")
        .output()
        .await
        .unwrap();
    assert!(String::from_utf8_lossy(&status.stdout).contains("remote listener was disabled"));
    let doctor = senate(target.paths.home())
        .args(["setup", "doctor", "--json"])
        .output()
        .await
        .unwrap();
    assert!(String::from_utf8_lossy(&doctor.stdout).contains("remote.last_administration"));
    // A trusted disable also advances the rollback floor.
    std::fs::write(&profile, latest_profile).unwrap();
    tokio::time::sleep(Duration::from_millis(550)).await;
    assert!(metadata.list().await.is_err());
    client.stop().await;
    target.stop().await;
}

#[tokio::test]
#[ignore = "called from the hosted fixture's process tree"]
async fn remote_agent_child() {
    assert!(std::env::var_os(testenv::CONFINE_ENV).is_some());
    // This process has an actual hosted ancestor. Use another isolated
    // home and profile so testing disable cannot disrupt the original host.
    for presence in [true, false] {
        let root = tempfile::tempdir_in("/tmp").unwrap();
        std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let home = Paths::new(root.path().join("home"));
        home.ensure_home().unwrap();
        std::fs::write(
            home.config(),
            format!("[security]\nuser_presence_auth = {presence}\n"),
        )
        .unwrap();
        let store = senate_bridge::remote::authority::Store::isolated(root.path());
        let run = async |args: &[&str]| {
            let mut cmd = senate(home.home());
            testenv::isolate_async(&mut cmd, root.path());
            cmd.env("SENATE_HOME", home.home())
                .args(["setup", "remote"])
                .args(args)
                .output()
                .await
                .unwrap()
        };
        for args in [
            &["key-store", "file"][..],
            &["enable", "--listen", "127.0.0.1:0"][..],
        ] {
            let output = run(args).await;
            assert_eq!(output.status.success(), !presence);
            if args[0] == "enable" && !presence {
                assert!(
                    String::from_utf8_lossy(&output.stdout)
                        .contains("senate setup service restart")
                );
                assert!(
                    std::fs::read_to_string(home.config())
                        .unwrap()
                        .contains("experimental = true")
                );
            }
            assert!(!store.read().unwrap().joining());
        }
        assert!(!run(&["password", "--new"]).await.status.success());
        assert!(run(&["devices"]).await.status.success());
        assert!(run(&["status"]).await.status.success());
        assert!(run(&["disable"]).await.status.success());
    }
}

/// A paired-machine fixture for a live check of the iOS app on the
/// simulator: an isolated daemon with its remote listener on loopback, a
/// hosted session and an interactive password rotation in the local terminal.
#[tokio::test]
#[ignore = "a live check's machine; run by hand (apps/ios/README.md)"]
async fn ios_fixture() {
    let out = std::env::var("SENATE_IOS_FIXTURE_DIR").expect("SENATE_IOS_FIXTURE_DIR");
    let temp = tempfile::tempdir_in("/tmp").unwrap();
    std::fs::set_permissions(temp.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let mut child = tokio::process::Command::new(std::env::current_exe().unwrap());
    child.args([
        "--exact",
        "remote_machines::ios_fixture_child",
        "--ignored",
        "--nocapture",
    ]);
    testenv::isolate_async(&mut child, temp.path());
    child
        .env("TMPDIR", temp.path())
        .env("SENATE_IOS_FIXTURE_DIR", out)
        .kill_on_drop(true);
    assert!(child.status().await.unwrap().success());
}

#[tokio::test]
#[ignore = "called by ios_fixture"]
async fn ios_fixture_child() {
    assert!(std::env::var_os(testenv::CONFINE_ENV).is_some());
    let out = std::path::PathBuf::from(std::env::var("SENATE_IOS_FIXTURE_DIR").unwrap());
    let secs: u64 = std::env::var("SENATE_IOS_FIXTURE_SECS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(300);
    let mut target = Harness::with_committees(&["refund-v2"]).await;
    let project = target.workdir("project", None);
    let program = target.dir.path().join("fixture");
    std::fs::write(
        &program,
        "#!/bin/sh\nprintf 'terminal fixture on the Mac\\r\\n'\n\
         while IFS= read -r line; do printf 'got:%s\\r\\n' \"$line\"; done\n",
    )
    .unwrap();
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700)).unwrap();
    std::fs::write(
        target.paths.config(),
        format!(
            "[remote]\nexperimental = true\nlisten = \"127.0.0.1:0\"\n[companion]\nclaude_bin = {:?}\n",
            program.to_str().unwrap()
        ),
    )
    .unwrap();
    senate_bridge::remote::enable(&target.paths, "127.0.0.1:0".parse().unwrap(), false).unwrap();
    target.daemon = Some(
        start_with_host_binary(
            DaemonOptions {
                paths: target.paths.clone(),
                config: target.config.clone(),
                timing: fast_timing(),
                desktop: target.desktop.clone(),
            },
            BIN.into(),
        )
        .await
        .unwrap(),
    );
    let _: SpawnReply = request(
        &target,
        &Request::Spawn {
            remote_caller: None,
            attempt_id: None,
            session: Default::default(),
            runtime: Some(HostedRuntime::Claude),
            profile: None,
            committee: committee(),
            alias: Some(path("main")),
            duty: None,
            cwd: project.into(),
            chair: false,
            secretary: false,
            prompt: None,
            model: Default::default(),
            machine: None,
        },
    )
    .await;
    let at: std::net::SocketAddr = control(&target, Control::Listening).await;
    std::fs::write(out.join("address"), at.to_string()).unwrap();
    println!("Simulator fixture listening on {at}");
    assert!(
        senate(target.paths.home())
            .args(["setup", "remote", "password", "--new"])
            .status()
            .await
            .unwrap()
            .success()
    );
    let deadline = tokio::time::Instant::now() + Duration::from_secs(secs);
    loop {
        assert!(tokio::time::Instant::now() < deadline, "no device joined");
        let devices: Vec<Device> = control(&target, Control::Devices).await;
        if let Some(device) = devices.first() {
            std::fs::write(out.join("paired"), &device.name).unwrap();
            break;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    tokio::time::sleep_until(deadline).await;
    target.stop().await;
}
