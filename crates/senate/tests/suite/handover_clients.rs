//! Real CLI and stdio shim against a private socket with scripted replies.
#![allow(clippy::unwrap_used)]
use serde_json::{Value, json};
use std::{process::Stdio, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::UnixListener,
    process::Command,
};

const HANDOVER: &[&str] = &[
    "handover",
    "--name",
    "outside",
    "--key",
    "ticket",
    "--secretary",
    "codex-secretary",
    "review",
];
fn refusal(code: &str, message: &str) -> Value {
    json!({"ok":false,"error":{"code":code,"message":message}})
}
fn offline() -> Value {
    refusal("machine_offline", "Handover not sent")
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
        let outside = matches!(name, "handover" | "handover_result");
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
        if frames.is_empty() && matches!(args.first(), Some(&"ask" | &"thread")) {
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
            if request["op"] != "caller_session" && request["op"] != "ping" {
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
async fn handover(replies: Vec<Value>) -> String {
    client(
        &[],
        Some((
            "handover",
            json!({"name":"outside","secretary":"codex-secretary","key":"ticket","goal":"review"}),
        )),
        "en",
        replies,
    )
    .await
    .1
}

#[tokio::test]
async fn a_lost_reply_is_settled_only_by_the_record() {
    let text = handover(vec![Value::Null, offline()]).await;
    assert!(
        text.contains("handover_unknown") && !text.contains("not sent"),
        "{text}"
    );
    let text = handover(vec![offline()]).await;
    assert!(
        text.contains("not sent") && !text.contains("unknown"),
        "{text}"
    );
    // Only a conflict comes from the record. A refusal answers the repeat.
    let text = handover(vec![Value::Null, refusal("handover_conflict", "desk")]).await;
    assert!(text.contains("desk") && !text.contains("unknown"), "{text}");
    let text = handover(vec![refusal("handover_refused", "desk")]).await;
    assert!(text.contains("desk") && !text.contains("unknown"), "{text}");
    let text = handover(vec![Value::Null, refusal("handover_refused", "desk")]).await;
    assert!(text.contains("handover_unknown"), "{text}");
    let text=handover(vec![Value::Null,json!({"ok":true,"result":{"operation":senate_core::EventId::new(),"digest":"test","state":"created"}})]).await;
    assert!(text.contains("created"), "{text}");
}

#[tokio::test]
async fn lost_reply_is_explicit_even_without_a_retry() {
    let (code, text) = client(HANDOVER, None, "en", vec![Value::Null]).await;
    assert_eq!(code, 6, "{text}");
    assert!(
        text.contains("handover_unknown") && text.contains("same key and goal"),
        "{text}"
    );
    let text = handover(vec![Value::Null]).await;
    assert!(text.contains("handover_unknown"), "{text}");
    let (code, text) = client(
        HANDOVER,
        None,
        "en",
        vec![refusal("handover_unknown", "uncertain")],
    )
    .await;
    assert_eq!(code, 6, "{text}");
}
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
async fn missing_review_fields_are_bilingual() {
    for field in ["id", "state", "text", "operation", "digest"] {
        let mut args = json!({"action":"report_handover","state":"blocked","id":senate_core::EventId::new(),"text":"waiting","operation":senate_core::EventId::new(),"digest":"test"});
        args.as_object_mut().unwrap().remove(field);
        let (_, text) = client(&[], Some(("secretary_work", args)), "zh", vec![]).await;
        assert!(
            text.contains(field) && text.contains(|c: char| ('一'..='龥').contains(&c)),
            "{field}: {text}"
        );
    }
}

#[tokio::test]
async fn lookup_uses_no_session_and_old_peers_refuse() {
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
    assert!(
        handover(vec![refusal(
            "bad_request",
            "unreadable request: unknown variant outside_handover"
        )])
        .await
        .contains("not supported")
    );
}

#[tokio::test]
async fn personal_view_labels_claims_and_shows_open_and_refused_goals() {
    let row = |refusal: Option<&str>| {
        json!({
            "operation": senate_core::EventId::new(),
            "handover": {
                "source": {"name":"外 部\"\u{202e}\u{200b}\u{2066}\u{feff}","machine":"laptop"},
                "goal":"review the patch","secretary":"codex-secretary","key":"ticket","digest":"digest"
            },
            "refusal":refusal
        })
    };
    let reply = json!({"ok":true,"result":[[],[row(None),row(Some("outside scope"))]]});
    let (code, text) = client(&["personal", "view"], None, "en", vec![reply]).await;
    assert_eq!(code, 0, "{text}");
    for part in [
        r#"Claimed name "外 部\"\u{202e}\u{200b}\u{2066}\u{feff}""#,
        "laptop",
        "review the patch",
        "Open",
        "outside scope",
    ] {
        assert!(text.contains(part), "{text}");
    }
}

#[tokio::test]
async fn a_refused_repeat_never_hides_a_secretary_write_that_may_be_recorded() {
    let id = || json!(senate_core::EventId::new());
    let (item, report) = (id(), id());
    for args in [
        json!({"action":"accept_handover","operation":id(),"digest":"test"}),
        json!({"action":"refuse_handover","operation":id(),"digest":"test","text":"scope"}),
        json!({"action":"report_handover","operation":id(),"digest":"test","text":"done","id":report,"state":"answered"}),
        json!({"action":"create","id":id(),"title":"review"}),
        json!({"action":"note","id":id(),"item":item,"text":"record this"}),
        json!({"action":"dispatch","id":id(),"item":item,"grant":id(),"text":"record this"}),
    ] {
        let code = if args["digest"].is_null() {
            "bad_request"
        } else {
            "handover_refused"
        };
        // Refused, lost again, or nobody listening any more.
        for replies in [
            vec![Value::Null, refusal(code, "gone")],
            vec![Value::Null, Value::Null],
            vec![Value::Null],
        ] {
            let call = Some(("secretary_work", args.clone()));
            let (_, text) = client(&[], call, "en", replies).await;
            assert!(
                text.contains("Outcome unknown: the first attempt")
                    || text.contains("handover_unknown"),
                "{args}: {text}"
            );
        }
    }
}
