//! Negative setup paths through the production adapter. No running daemon
//! should be needed to observe a native load error.
#![cfg(unix)]
#![allow(clippy::expect_used, clippy::unwrap_used)]

use agentamer::acp::{AcpEvent, Config, LoadFailure, PromptOrigin, PromptRefused, fake, start};
use senate_bridge::{
    acp::{self, Options, state},
    ipc::AcpLaunch,
    paths::Paths,
};
use std::{fs, time::Duration};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

const KEY: &str = "acp:historical";
const HISTORICAL: &str = r#"{"launch":{"command":["fake"],"permission_mode":"read_only","trust_senate_tools":true},"agent_session":"old","load_session":true}"#;
const HISTORY: &str = r#"{"timestamp":"2026-01-01T00:00:00Z","type":"assistant","text":"prior"}"#;

#[tokio::test]
async fn acp_failed_setup_never_publishes_or_replaces_history() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let paths = Paths::new(dir.path());
    fs::create_dir_all(state::dir(&paths)).unwrap();
    let record = state::record_path(&paths, KEY).unwrap();
    let transcript = state::transcript_path(&paths, KEY).unwrap();
    fs::write(&record, HISTORICAL).unwrap();
    fs::write(&transcript, HISTORY).unwrap();
    let old = state::load(&paths, KEY).unwrap();
    assert!(!old.launch.require_resume);
    assert_eq!(
        serde_json::to_value(old).unwrap(),
        serde_json::from_str::<serde_json::Value>(HISTORICAL).unwrap()
    );
    // The script receives only setup requests. A forbidden session/new
    // would create the sentinel below.
    let script = dir.path().join("setup.sh");
    fs::write(&script, r#"
set -eu
read -r init
case "$1" in
  invalid) echo '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":99,"agentCapabilities":{}}}'; exit ;;
  unsupported) echo '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1,"agentCapabilities":{}}}' ;;
  *) echo '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1,"agentCapabilities":{"loadSession":true,"private":"never-record"}}}' ;;
esac
read -r load
case "$load" in *session/new*) touch unexpected; exit ;; esac
case "$1" in
  prefer_missing)
    echo '{"jsonrpc":"2.0","id":2,"error":{"code":-32002,"message":"missing","data":{"sessionId":"old"}}}'
    read -r fresh
    case "$fresh" in *session/new*) touch authorized ;; *) touch unexpected; exit ;; esac
    echo '{"jsonrpc":"2.0","id":3,"result":{"sessionId":"replacement"}}'
    ;;
  missing) echo '{"jsonrpc":"2.0","id":2,"error":{"code":-32002,"message":"missing","data":{"sessionId":"old"}}}' ;;
  rejected) echo '{"jsonrpc":"2.0","id":2,"error":{"code":-32001,"message":"rejected"}}' ;;
  mismatch) echo '{"jsonrpc":"2.0","id":2,"result":{"sessionId":"another"}}' ;;
  partial)
    echo '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"old","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"earlier"}}}}'
    echo '{"jsonrpc":"2.0","id":2,"error":{"code":-32601,"message":"unsupported after replay"}}' ;;
  ambiguous) echo '{"jsonrpc":"2.0","id":2,"error":{"code":-32002,"message":"missing id"}}' ;;
  disconnected) exit ;;
  timeout) : ;;
esac
if read -r unexpected; then touch unexpected; fi
"#).unwrap();
    use LoadFailure::*;
    for (case, strict, expected) in [
        ("spawn", false, None),
        ("invalid", false, None),
        ("unsupported", true, Some(Unsupported)),
        ("missing", true, Some(Missing)),
        ("rejected", false, Some(Rejected)),
        ("partial", false, Some(PartialReplay)),
        ("mismatch", false, Some(IdentityMismatch)),
        ("ambiguous", false, Some(Ambiguous)),
        ("disconnected", false, Some(Ambiguous)),
        ("timeout", false, Some(Timeout)),
        // The fresh conversation succeeds but daemon registration fails.
        // The previous native ID must remain available for recovery.
        ("prefer_missing", false, None),
    ] {
        let command = if case == "spawn" {
            vec![dir.path().join("absent").display().to_string()]
        } else {
            vec!["/bin/sh".into(), "setup.sh".into(), case.into()]
        };
        let options = Options {
            session: Some(KEY.into()),
            resume: true,
            require_resume: strict,
            setup_timeout: Some(Duration::from_secs(1)),
            launch: AcpLaunch {
                command,
                ..Default::default()
            },
            ..Default::default()
        };
        let error = tokio::time::timeout(
            Duration::from_secs(5),
            acp::run(&paths, dir.path(), options),
        )
        .await
        .unwrap()
        .unwrap_err();
        assert_eq!(
            error.downcast_ref::<LoadFailure>(),
            expected.as_ref(),
            "{case}: {error:#}"
        );
        assert!(!dir.path().join("unexpected").exists(), "{case}");
        assert_eq!(
            dir.path().join("authorized").exists(),
            case == "prefer_missing"
        );
        assert_eq!(fs::read_to_string(&record).unwrap(), HISTORICAL);
        assert_eq!(fs::read_to_string(&transcript).unwrap(), HISTORY);
        assert!(
            !fs::read_dir(dir.path())
                .unwrap()
                .flatten()
                .any(|f| f.path().extension().is_some_and(|ext| ext == "sock"))
        );
    }
}

#[tokio::test]
async fn acp_saturation_closes_instead_of_blocking_shutdown() {
    let dir = tempfile::tempdir().unwrap();
    let (client, server) = tokio::io::duplex(65536);
    let (read, write) = tokio::io::split(client);
    let mut app = start(read, write, Config::new(dir.path().into()), None);
    let mut peer = BufReader::new(server);
    let mut line = String::new();
    for response in [
        r#"{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1,"agentCapabilities":{}}}"#,
        r#"{"jsonrpc":"2.0","id":2,"result":{"sessionId":"s"}}"#,
    ] {
        peer.read_line(&mut line).await.unwrap();
        peer.write_all(format!("{response}\n").as_bytes())
            .await
            .unwrap();
    }
    assert!(matches!(app.events.recv().await, Some(AcpEvent::Ready(_))));
    app.handle
        .prompt("test".into(), PromptOrigin::Host)
        .await
        .unwrap();
    peer.read_line(&mut line).await.unwrap();
    let update = r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"x"}}}}"#;
    peer.write_all(
        format!("{update}\n")
            .repeat(app.events.max_capacity())
            .as_bytes(),
    )
    .await
    .unwrap();
    assert!(
        tokio::time::timeout(Duration::from_secs(3), app.task)
            .await
            .unwrap()
            .unwrap()
            .is_err()
    );
    let mut last = None;
    while let Some(event) = app.events.recv().await {
        last = Some(event);
    }
    assert!(matches!(last, Some(AcpEvent::Closed { error: Some(_) })));
}

#[tokio::test]
async fn acp_busy_and_dropped_receiver_end_the_pending_peer() {
    let dir = tempfile::tempdir().unwrap();
    let (client, server) = tokio::io::duplex(65536);
    let (read, write) = tokio::io::split(client);
    let (sr, sw) = tokio::io::split(server);
    let peer = tokio::spawn(fake::serve(sr, sw, fake::FakeOptions::default()));
    let mut app = start(read, write, Config::new(dir.path().into()), None);
    assert!(matches!(app.events.recv().await, Some(AcpEvent::Ready(_))));
    app.handle
        .prompt("wait".into(), PromptOrigin::Host)
        .await
        .unwrap();
    assert_eq!(
        app.handle
            .prompt("duplicate".into(), PromptOrigin::Host)
            .await,
        Err(PromptRefused::Busy)
    );
    drop(app.events);
    tokio::time::timeout(Duration::from_secs(3), async {
        let _ = app.task.await.unwrap();
        let _ = peer.await.unwrap();
    })
    .await
    .unwrap();
    assert_eq!(
        app.handle.prompt("late".into(), PromptOrigin::Person).await,
        Err(PromptRefused::Closed)
    );
}
