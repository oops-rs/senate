//! An embedder's daemon over loopback: every hook is in use, and a client
//! reaches it only through the real listener.

use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;

use assembly_consumer::{ALICE_TOKEN, ALICE_USER, Hooks, PLATFORM, STAMP, assemble, join_notice};
use futures::StreamExt;
use senate_core::{
    Address, BindingAction, BindingPayload, CommitteeId, GroupRole, Kind, NewEvent, PostTarget,
};
use senate_speaker::is_reserved_tool_name;
use senated::{Addressing, Delivered, Inbound};

const WAIT: Duration = Duration::from_secs(15);
const GROUP: &str = "g_contract";

fn contract() -> CommitteeId {
    CommitteeId::new("contract").unwrap()
}

async fn eventually<T>(what: &str, mut probe: impl FnMut() -> Option<T>) -> T {
    let deadline = tokio::time::Instant::now() + WAIT;
    loop {
        if let Some(found) = probe() {
            return found;
        }
        assert!(tokio::time::Instant::now() < deadline, "timed out: {what}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// An A2A agent that only serves its card, and keeps the stamp it was
/// fetched with.
async fn agent_card_stub() -> (String, Arc<Mutex<Option<String>>>) {
    let stamp: Arc<Mutex<Option<String>>> = Arc::default();
    let seen = stamp.clone();
    let app = axum::Router::new().route(
        "/.well-known/agent-card.json",
        axum::routing::get(move |headers: axum::http::HeaderMap| {
            let seen = seen.clone();
            async move {
                *seen.lock().unwrap() = headers
                    .get(STAMP)
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_owned);
                axum::Json(serde_json::json!({
                    "name": "Echo",
                    "description": "echoes",
                    "version": "1.0.0",
                    "supportedInterfaces": [
                        {"url": "/rpc", "protocolBinding": "JSONRPC", "protocolVersion": "1.0"}
                    ],
                    "capabilities": {"streaming": false},
                    "skills": []
                }))
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await });
    (url, stamp)
}

#[tokio::test]
async fn an_embedder_assembles_a_daemon_from_public_hooks() {
    let dir = tempfile::tempdir().unwrap();
    let (a2a_url, stamp) = agent_card_stub().await;
    let hooks = Hooks::new(a2a_url);
    let daemon = assemble(dir.path(), &hooks).await.unwrap();
    assert!(daemon.local_addr.ip().is_loopback());
    assert!(!daemon.has_speaker(), "no model: no built-in session");
    let base = daemon.base_url();
    let http = reqwest::Client::new();

    // Authentication: the embedder's directory, not `[[tokens]]`.
    let me = http
        .get(format!("{base}/v1/me"))
        .bearer_auth(ALICE_TOKEN)
        .send()
        .await
        .unwrap();
    assert_eq!(me.status(), 200);
    let me: serde_json::Value = me.json().await.unwrap();
    assert_eq!(me["person"], "alice");
    let stranger = http
        .get(format!("{base}/v1/me"))
        .bearer_auth("not-a-token")
        .send()
        .await
        .unwrap();
    assert_eq!(stranger.status(), 401);

    // Alice writes over HTTP, then reads it back from the SSE stream.
    let note = NewEvent::new(
        contract(),
        Kind::Note,
        Address::Senator("alice".parse().unwrap()),
        "hello from the embedder",
    );
    let wrote = http
        .post(format!("{base}/v1/committees/contract/events"))
        .bearer_auth(ALICE_TOKEN)
        .json(&note)
        .send()
        .await
        .unwrap();
    assert_eq!(wrote.status(), 200, "{}", wrote.text().await.unwrap());
    let stream = http
        .get(format!("{base}/v1/committees/contract/stream"))
        .bearer_auth(ALICE_TOKEN)
        .send()
        .await
        .unwrap();
    assert_eq!(stream.status(), 200);
    let mut body = stream.bytes_stream();
    let mut text = String::new();
    tokio::time::timeout(WAIT, async {
        while !text.contains("hello from the embedder") {
            let chunk = body.next().await.expect("stream ended").unwrap();
            text.push_str(&String::from_utf8_lossy(&chunk));
        }
    })
    .await
    .expect("the event on the stream");
    assert!(text.contains("event: event"), "{text}");
    drop(body);

    // The component read the roster and saw the write through its Admin.
    let seen = hooks.seen.clone();
    eventually("the component sees the write", || {
        let seen = seen.lock().unwrap();
        (seen.alice_on_roster
            && seen
                .events
                .iter()
                .any(|e| e.body == "hello from the embedder"))
        .then_some(())
    })
    .await;

    // The A2A component fetched the card with the customizer's header.
    let card_name = hooks.card_name.clone();
    let name = eventually("the agent card", || card_name.lock().unwrap().clone()).await;
    assert_eq!(name, "Echo");
    assert_eq!(stamp.lock().unwrap().as_deref(), Some("assembly-consumer"));
    assert!(*hooks.customizer.stamped.lock().unwrap() >= 1);

    // The host binds a group to the committee through `Senated.admin`.
    let binding = NewEvent::new(contract(), Kind::Binding, Address::Speaker, "binding")
        .with_binding(&BindingPayload {
            action: BindingAction::Bind,
            platform: PLATFORM.into(),
            group_id: GROUP.into(),
            group_name: None,
            role: GroupRole::People,
        });
    daemon.admin.append(binding).await.unwrap();

    // What the platform delivers from the bound group becomes a `chat` event.
    let inbound = Inbound {
        group_id: GROUP.into(),
        group_name: None,
        sender: ALICE_USER.into(),
        sender_is_bot: false,
        sender_bot_id: None,
        message_ref: "m1".into(),
        thread_ref: None,
        thread_root: None,
        reply_to: None,
        addressing: Addressing::Ambient,
        mentions: Vec::new(),
        text: "from the platform".into(),
        is_direct: false,
    };
    let delivered = hooks.gateway.deliver(inbound).await.unwrap();
    let Delivered::Recorded(event) = delivered else {
        panic!("not recorded: {delivered:?}");
    };
    assert_eq!(event.kind, Kind::Chat);
    assert_eq!(event.committee, contract());

    // Alice's agent `worker` joins over HTTP; the gateway posts the notice.
    let joined = http
        .post(format!("{base}/v1/committees/contract/heartbeat"))
        .bearer_auth(ALICE_TOKEN)
        .json(&serde_json::json!({"agent": "worker", "sessions": 1, "cursor": 0}))
        .send()
        .await
        .unwrap();
    assert!(
        joined.status().is_success(),
        "{}",
        joined.text().await.unwrap()
    );
    let chat = hooks.chat.clone();
    let notice = join_notice("worker", None);
    eventually("the join notice", || {
        chat.posts().into_iter().find(|(target, text)| {
            *target
                == PostTarget::NewRoot {
                    group_id: GROUP.into(),
                }
                && text.starts_with(&notice)
        })
    })
    .await;

    // The tools offered to the Speaker do not take its own names. Only a
    // built-in session with a model calls them, and this daemon has none.
    assert!(!is_reserved_tool_name("echo"));
    assert!(is_reserved_tool_name("speaker_turn"));

    daemon.shutdown().await.unwrap();
}
