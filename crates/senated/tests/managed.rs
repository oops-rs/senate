//! Exercise actual declarative startup, Senate traffic, restart, and shutdown.
#![allow(clippy::unwrap_used, clippy::expect_used)]
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use axum::{
    Json, Router,
    response::IntoResponse,
    routing::{get, post},
};
use senate_core::{Address, Event, Kind, NewEvent, Seq, managed::State};
use senated::{Assembly, SenatedConfig};
use serde_json::{Value, json};

const WAIT: Duration = Duration::from_secs(15);

fn question(to: &str, body: &str) -> NewEvent {
    NewEvent::new(
        "ops".parse().unwrap(),
        Kind::Question,
        "senator::alice".parse::<Address>().unwrap(),
        body,
    )
    .to(Address::senator(&to.parse().unwrap()))
}

async fn answer(events: &mut tokio::sync::broadcast::Receiver<Event>, root: Seq) -> Event {
    tokio::time::timeout(WAIT, async {
        loop {
            let event = events.recv().await.unwrap();
            if event.kind == Kind::Answer && event.thread == Some(root) {
                return event;
            }
        }
    })
    .await
    .expect("answer to the directed question")
}

async fn until<F: AsyncFnMut() -> bool>(mut condition: F) {
    tokio::time::timeout(WAIT, async {
        while !condition().await {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("expected supervision state");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn server_seats_streaming_a2a_and_rediscovers_after_a_disconnect() {
    let down = Arc::new(AtomicBool::new(false));
    let fail = down.clone();
    let discoveries = Arc::new(AtomicUsize::new(0));
    let count = discoveries.clone();
    let mock = Router::new().route("/.well-known/agent-card.json", get(move || {
        count.fetch_add(1, Ordering::SeqCst);
        async { Json(json!({"name":"Echo","version":"1","description":"echo replies",
            "supportedInterfaces":[{"protocolBinding":"JSONRPC","protocolVersion":"1.0","url":"/rpc"}],
            "capabilities":{"streaming":true},"skills":[]})) }
    })).route("/rpc", post(move |headers: axum::http::HeaderMap, Json(request): Json<Value>| {
        let fail = fail.clone();
        async move {
            assert_eq!(headers["authorization"], "Bearer fixture-secret");
            if request["method"] == "GetTask" {
                return Json(json!({"jsonrpc":"2.0", "id":request["id"], "error":{"code":-32001,"message":"No such task"}})).into_response();
            }
            if request.pointer("/params/message/parts/0/text") == Some(&json!("invalid input")) {
                return Json(json!({"jsonrpc":"2.0", "id":request["id"], "error":{"code":-32602,"message":"fixture-secret"}})).into_response();
            }
            if fail.load(Ordering::SeqCst) {
                // Drop the response body before the first complete SSE message.
                let broken = futures::stream::once(async {
                    Err::<String, _>(std::io::Error::new(std::io::ErrorKind::ConnectionReset, "fixture disconnected"))
                });
                return ([("Content-Type", "text/event-stream")], axum::body::Body::from_stream(broken)).into_response();
            }
            let reply = json!({"jsonrpc":"2.0","id":request["id"], "result":{"message":{
                "messageId":"reply","role":"ROLE_AGENT","parts":[{"text":"managed reply"}]}}});
            match request["method"].as_str() {
                Some("SendMessage") => Json(reply).into_response(),
                Some("SendStreamingMessage") => ([("Content-Type","text/event-stream")], format!("data: {reply}\n\n")).into_response(),
                other => panic!("unexpected RPC method {other:?}"),
            }
        }
    }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let mock = tokio::spawn(async move {
        axum::serve(listener, mock).await.unwrap();
    });
    let dir = tempfile::tempdir().unwrap();
    let token = dir.path().join("credential");
    std::fs::write(&token, "fixture-secret\n").unwrap();
    let config = SenatedConfig::from_toml_str(&format!(
        r#"
listen = "127.0.0.1:0"
database_url = "memory:"
data_dir = {:?}
[[roster.principals]]
handle = "alice"
[[tokens]]
person = "alice"
token = "fixture-senate"
[[a2a_senators]]
name = "echo"
url = "http://{addr}"
token_file = {token:?}
committee = "ops"
duty = "Answer questions"
reconnect_backoff_secs = 1
"#,
        dir.path()
    ))
    .unwrap();
    let mut disabled = config.clone();
    disabled.managed.a2a_senators[0].seat.enabled = false;
    let baseline = Assembly::new(disabled)
        .without_speaker()
        .start()
        .await
        .unwrap();
    let api =
        senate_machine::client::ApiClient::new(&baseline.base_url(), "fixture-senate").unwrap();
    assert!(api.me().await.unwrap().managed_senators.is_empty());
    baseline.shutdown().await.unwrap();
    assert_eq!(discoveries.load(Ordering::SeqCst), 0);

    let mut direct = config.clone();
    direct.managed.a2a_senators[0].url = format!("http://{addr}/rpc");
    let server = Assembly::new(config)
        .without_speaker()
        .start()
        .await
        .unwrap();
    let api = senate_machine::client::ApiClient::new(&server.base_url(), "fixture-senate").unwrap();
    until(async || {
        api.me()
            .await
            .unwrap()
            .managed_senators
            .iter()
            .any(|s| s.state == State::Online)
    })
    .await;
    let mut events = server.admin.subscribe();
    assert_eq!(
        api.presence(&"ops".parse().unwrap()).await.unwrap().duties[&"echo".parse().unwrap()],
        "Answer questions"
    );
    let root = api
        .append(&question("echo", "hello"))
        .await
        .unwrap()
        .event
        .seq;
    assert_eq!(answer(&mut events, root).await.body, "managed reply");
    let root = api
        .append(&question("echo", "invalid input"))
        .await
        .unwrap()
        .event
        .seq;
    let rejected = answer(&mut events, root).await.body;
    assert!(rejected.contains("-32602") && !rejected.contains("fixture-secret"));
    down.store(true, Ordering::SeqCst);
    let root = api
        .append(&question("echo", "while unavailable"))
        .await
        .unwrap()
        .event
        .seq;
    assert!(answer(&mut events, root).await.body.contains("Could not"));
    until(async || api.me().await.unwrap().managed_senators[0].state == State::Error).await;
    down.store(false, Ordering::SeqCst);
    until(async || {
        api.me()
            .await
            .unwrap()
            .managed_senators
            .iter()
            .any(|s| s.restarts == 1 && s.state == State::Online)
    })
    .await;
    let root = api
        .append(&question("echo", "after reconnect"))
        .await
        .unwrap()
        .event
        .seq;
    assert_eq!(answer(&mut events, root).await.body, "managed reply");
    assert_eq!(discoveries.load(Ordering::SeqCst), 2);
    server.shutdown().await.unwrap();
    let server = Assembly::new(direct)
        .without_speaker()
        .start()
        .await
        .unwrap();
    let api = senate_machine::client::ApiClient::new(&server.base_url(), "fixture-senate").unwrap();
    until(async || {
        api.me()
            .await
            .unwrap()
            .managed_senators
            .iter()
            .any(|s| s.state == State::Online)
    })
    .await;
    let mut events = server.admin.subscribe();
    let root = api
        .append(&question("echo", "direct endpoint"))
        .await
        .unwrap()
        .event
        .seq;
    assert_eq!(answer(&mut events, root).await.body, "managed reply");
    assert_eq!(discoveries.load(Ordering::SeqCst), 2);
    server.shutdown().await.unwrap();
    mock.abort();
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn machine_restarts_acp_and_reaps_the_process_on_shutdown() {
    use senate_machine::{Paths, daemon::Timing, status};
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let paths = Paths::new(dir.path());
    std::fs::write(dir.path().join("agent.sh"), r#"
set -eu
test "$TEST_SETTING" = configured
test -z "${CARGO_MANIFEST_DIR+x}"
echo "$$" >> pids
sleep 30 &
echo "$!" >> descendants
while IFS= read -r frame; do
    case "$frame" in
        *initialize*) result='{"protocolVersion":1,"agentCapabilities":{}}' ;;
        *session/new*) result='{"sessionId":"fake"}' ;;
        *disconnect*) exit 3 ;;
        *session/prompt*)
            echo '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"fake","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"ACP reply"}}}}'
            result='{"stopReason":"end_turn"}' ;;
        *) continue ;;
    esac
    id=$(echo "$frame" | sed -E 's/.*"id":([0-9]+).*/\1/')
    echo "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":$result}"
done
"#).unwrap();
    std::fs::write(
        paths.config(),
        r#"
person = "alice"
locale = "en"
[local]
[[acp_senators]]
name = "local-helper"
committee = "ops"
command = "/bin/sh"
args = ["agent.sh"]
cwd = "."
duty = "Local helper"
env = { TEST_SETTING = "configured" }
reconnect_backoff_secs = 1
[[acp_senators]]
name = "disabled"
committee = "ops"
command = "/bin/sh"
args = ["agent.sh"]
cwd = "."
env = { TEST_SETTING = "configured" }
enabled = false
"#,
    )
    .unwrap();
    let machine = senated::Machine::start(paths.clone(), Timing::default())
        .await
        .unwrap();
    let senate = machine.senate().unwrap();
    let mut events = senate.daemon.admin.subscribe();
    let api = senate.local_api().unwrap();
    until(async || {
        status::collect(&paths).await.is_ok_and(|view| {
            view.managed_senators
                .iter()
                .any(|s| s.state == State::Online)
        })
    })
    .await;
    let view = status::collect(&paths).await.unwrap();
    assert_eq!(view.managed_senators.len(), 1);
    assert!(status::render(&view, chrono::Utc::now()).contains("ACP local-helper @ ops  online"));
    let root = api
        .append(&question("local-helper", "hello"))
        .await
        .unwrap()
        .event
        .seq;
    assert_eq!(answer(&mut events, root).await.body, "ACP reply");
    let start = tokio::time::Instant::now();
    api.append(&question("local-helper", "disconnect"))
        .await
        .unwrap();
    until(async || {
        status::collect(&paths)
            .await
            .unwrap()
            .managed_senators
            .iter()
            .any(|s| s.restarts == 1 && s.state == State::Online)
    })
    .await;
    assert!(start.elapsed() >= Duration::from_secs(1));
    let root = api
        .append(&question("local-helper", "hello again"))
        .await
        .unwrap()
        .event
        .seq;
    assert_eq!(answer(&mut events, root).await.body, "ACP reply");
    let pids: Vec<u32> = std::fs::read_to_string(dir.path().join("pids"))
        .unwrap()
        .lines()
        .map(|s| s.parse().unwrap())
        .collect();
    assert_eq!(pids.len(), 2);
    machine.shutdown().await;
    let descendants = std::fs::read_to_string(dir.path().join("descendants")).unwrap();
    for pid in descendants.lines().map(|s| s.parse().unwrap()) {
        until(async || !senate_machine::session::pid_alive(pid)).await;
    }
    for pid in pids {
        assert!(!senate_machine::session::pid_alive(pid));
    }
}
