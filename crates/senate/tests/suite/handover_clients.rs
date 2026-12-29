//! Real CLI and stdio shim against a private socket with scripted replies.
#![allow(clippy::unwrap_used)]
use serde_json::{Value, json};
use std::{process::Stdio, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::UnixListener,
    process::Command,
};

const ROOM: &[&str] = &[
    "thread",
    "conference",
    "convene",
    "review",
    "--origin",
    "alpha",
    "--seat",
    "alpha::chair",
];
fn refusal(code: &str, message: &str) -> Value {
    json!({"ok":false,"error":{"code":code,"message":message}})
}

async fn client(
    args: &[&str],
    tool: Option<(&str, Value)>,
    locale: &str,
    replies: Vec<Value>,
) -> (i32, String) {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    std::fs::write(
        dir.path().join("senate.toml"),
        format!("locale = \"{locale}\""),
    )
    .unwrap();
    let listener = UnixListener::bind(dir.path().join("bridge.sock")).unwrap();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_senate"));
    cmd.env_clear();
    senate_bridge::testenv::isolate_async(&mut cmd, dir.path());
    cmd.env("HOME", dir.path())
        .env("SENATE_HOME", dir.path())
        .env("PATH", "/usr/bin:/bin")
        .kill_on_drop(true)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut frames = Vec::new();
    if let Some((name, arguments)) = tool {
        cmd.arg("mcp");
        let outside = matches!(name, "handover_result");
        if !outside {
            cmd.args(["--runtime", "codex"]);
        }
        frames.push(json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"test","version":"1"}}}));
        frames.push(json!({"jsonrpc":"2.0","method":"notifications/initialized"}));
        if outside {
            frames.push(json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":name,"arguments":arguments}}));
        } else {
            frames.push(json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"_meta":{"threadId":"external","x-codex-turn-metadata":{"thread_id":"external"}},"name":name,"arguments":arguments}}));
        }
    } else {
        cmd.args(args);
    }
    let exchange = async {
        let mut child = cmd.spawn().unwrap();
        let mut out = BufReader::new(child.stdout.take().unwrap()).lines();
        for (i, frame) in frames.iter().enumerate() {
            child
                .stdin
                .as_mut()
                .unwrap()
                .write_all(format!("{frame}\n").as_bytes())
                .await
                .unwrap();
            if i == 0 {
                assert!(
                    out.next_line()
                        .await
                        .unwrap()
                        .unwrap()
                        .contains("serverInfo")
                );
            }
        }
        let mut last = None;
        let mut responses = replies;
        if args.starts_with(&["thread", "authorize"]) {
            responses.insert(0, json!({"ok":true,"result":null}));
        } else if frames.is_empty() && matches!(args.first(), Some(&"ask" | &"thread")) {
            responses.insert(0,json!({"ok":true,"result":{"session_id":"external","senator":"claude-external","committee":"alpha"}}));
        }
        for reply in responses {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut line = String::new();
            BufReader::new(&mut socket)
                .read_line(&mut line)
                .await
                .unwrap();
            let request: Value = serde_json::from_str(&line).unwrap();
            if request["op"] == "thread" {
                assert!(request.get("mark_seen").is_none());
                last = Some(reply["result"]["events"][0].clone());
            } else if request["op"] == "thread_mutate" {
                let shown = last.take().unwrap();
                assert_eq!(request["reviewed"]["event"], shown["id"]);
                assert_eq!(request["reviewed"]["chair"], "lead");
                assert_eq!(request["thread"], shown["seq"]);
            } else if request["op"] != "caller_session" && request["op"] != "ping" {
                if request["op"] == "conference" {
                    assert_eq!(request["do"], "convene_by_key");
                }
                if let Some(prior) = last {
                    assert_eq!(request, prior);
                }
                last = Some(request);
            }
            if !reply.is_null() {
                socket
                    .write_all(format!("{reply}\n").as_bytes())
                    .await
                    .unwrap();
            }
        }
        drop(listener);
        let mut text = String::new();
        if !frames.is_empty() {
            let response: Value =
                serde_json::from_str(&out.next_line().await.unwrap().unwrap()).unwrap();
            text = response["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .to_owned();
        }
        drop(child.stdin.take());
        while let Some(line) = out.next_line().await.unwrap() {
            text.push_str(&line);
        }
        let result = child.wait_with_output().await.unwrap();
        if frames.is_empty() {
            text.push_str(&String::from_utf8_lossy(&result.stderr));
        }
        (result.status.code().unwrap(), text)
    };
    tokio::time::timeout(Duration::from_secs(15), exchange)
        .await
        .unwrap()
}
#[tokio::test]
async fn old_conference_decoder_gets_upgrade_guidance() {
    let old = refusal(
        "bad_request",
        "unreadable request: unknown variant `convene_by_key`, expected one of `convene`, `list`",
    );
    let (_, text) = client(ROOM, None, "en", vec![old.clone()]).await;
    assert!(
        text.contains("does not support")
            && text.contains("nothing was created")
            && text.contains("update")
            && !text.contains("unknown variant"),
        "{text}"
    );
    let args = json!({"action":"convene","topic":"review","origin":"alpha","seats":["alpha::chair"],"idempotency_key":"ticket"});
    let (_, text) = client(&[], Some(("conference", args)), "zh", vec![old]).await;
    assert!(
        text.contains("不支持") && text.contains("升级") && !text.contains("unknown variant"),
        "{text}"
    );
}
#[tokio::test]
async fn keyed_work_and_conference_lost_replies_stay_unknown() {
    let ping = json!({"ok":true,"result":{"person":"alice","locale":"en","version":"0.40.1","pid":1,"protocol":1}});
    let (code, text) = client(
        &[
            "ask",
            "--work",
            "--committee",
            "alpha",
            "--idempotency-key",
            "ticket",
            "codex-secretary",
            "review",
        ],
        None,
        "en",
        vec![ping, Value::Null],
    )
    .await;
    assert_eq!(code, 6, "{text}");
    assert!(text.contains("Creation unknown"), "{text}");
    let (_,text)=client(&[],Some(("ask",json!({"to":"codex-secretary","body":"review","request":true,"idempotency_key":"ticket"}))),"en",vec![Value::Null]).await;
    assert!(text.contains("Creation unknown"), "{text}");
    let (_, text) = client(ROOM, None, "en", vec![Value::Null]).await;
    assert!(text.contains("Conference outcome unknown"), "{text}");
    let args = json!({"action":"convene","topic":"review","origin":"alpha","seats":["alpha::chair"],"idempotency_key":"ticket"});
    let (_, text) = client(&[], Some(("conference", args)), "en", vec![Value::Null]).await;
    assert!(
        text.contains("Conference outcome unknown") && text.contains("ticket"),
        "{text}"
    );
}
#[tokio::test]
async fn lookup_uses_no_session() {
    let saved = json!({"ok":true,"result":{"receipt":{"operation":senate_core::EventId::new(),"digest":"test","state":"created"},"statuses":[]}});
    let (_, mcp) = client(
        &[],
        Some(("handover_result", json!({"name":"outside","key":"ticket"}))),
        "en",
        vec![saved.clone()],
    )
    .await;
    let (code, cli) = client(
        &["handover-result", "--name", "outside", "--key", "ticket"],
        None,
        "en",
        vec![saved],
    )
    .await;
    assert_eq!(code, 0, "{cli}");
    assert!(
        cli.contains("created") && mcp.contains("created"),
        "{cli} {mcp}"
    );
}

#[tokio::test]
async fn a_refused_repeat_never_hides_a_secretary_write_that_may_be_recorded() {
    let id = || json!(senate_core::EventId::new());
    let item = id();
    let code = "bad_request";
    for args in [
        json!({"action":"create","id":id(),"title":"review"}),
        json!({"action":"note","id":id(),"item":item,"text":"record this"}),
    ] {
        // Refused, lost again, or nobody listening any more.
        for replies in [
            vec![Value::Null, refusal(code, "gone")],
            vec![Value::Null, Value::Null],
            vec![Value::Null],
        ] {
            let call = Some(("secretary_work", args.clone()));
            let (_, text) = client(&[], call, "en", replies).await;
            assert!(
                text.contains("Outcome unknown: ") && text.contains("may be recorded"),
                "{args}: {text}"
            );
        }
    }
}

#[tokio::test]
async fn cli_approval_forwards_the_reviewed_root_and_chair_and_reports_staleness() {
    use senate_core::{Address, Kind, NewEvent, Seq};
    let lead = Address::senator(&"lead".parse().unwrap());
    let root = NewEvent::new(
        "alpha".parse().unwrap(),
        Kind::Request,
        lead.clone(),
        "review ".repeat(30),
    )
    .to(lead)
    .into_event(Seq(4), chrono::Utc::now());
    let (code, text) = client(
        &["thread", "authorize", "4", "--committee", "alpha"],
        None,
        "en",
        vec![
            json!({"ok":true,"result":{"committee":"alpha","root":4,"events":[root]}}),
            refusal("confirmation_stale", "Review again"),
        ],
    )
    .await;
    assert_ne!(code, 0);
    for expected in ["Review again", "lead", "truncated"] {
        assert!(text.contains(expected), "{text}");
    }
}
