//! Model-free chat surface & gateway operation when the Built-in Session is
//! completely absent: human Speaker + optional external desk secretary,
//! deterministic `/bind`, `/status`, `/brief`, `/decide`, `/memory`,
//! `/correct`, `/forget`, `/tell`, `/unbind`, outbound answer mirroring,
//! free-text mention routing to the Speaker's desk, and zero-duplicate
//! SQLite restart recovery.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::sync::Arc;
use std::time::Duration;

use senate_core::{Address, CommitteeId, Hub as _, Kind, MemoryPayload, NewEvent, Seq, meta};
use senate_log::SqliteStore;
use senated::testing::{FakeChat, Message, Post};
use senated::{Assembly, SenatedConfig};

const GROUP: &str = "g_refund";
const ALICE_USER: &str = "u_alice";
const GUEST_USER: &str = "u_stranger";

fn zero_builtin_config(db_path: &std::path::Path) -> SenatedConfig {
    SenatedConfig::from_toml_str(&format!(
        r#"
listen = "127.0.0.1:0"
database_url = 'sqlite:{}'
locale = "en"

[roster]
speaker = "senator::alice"

[roster.secretaries]
alice = ["codex-desk"]

[[roster.principals]]
handle = "alice"
accounts = [{{ platform = "chat", id = "{ALICE_USER}" }}]

[[roster.agents]]
name = "codex-desk"
owner = "alice"

[[roster.agents]]
name = "claude-worker"
owner = "alice"

[[tokens]]
person = "alice"
token = "tok-alice"
"#,
        db_path.display()
    ))
    .unwrap()
}

async fn wait_post(fake: &FakeChat, label: &str, pred: impl Fn(&Post) -> bool) -> Post {
    for _ in 0..200 {
        if let Some(found) = fake.posts().into_iter().find(|p| pred(p)) {
            return found;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("timed out waiting for {label}; posts={:#?}", fake.posts());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn chat_gateway_operates_end_to_end_without_builtin_and_recovers_cleanly() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("senate.db");

    let (fake, gateway) = FakeChat::new();
    let store = Arc::new(SqliteStore::open(&db).await.unwrap());
    let daemon = Assembly::new(zero_builtin_config(&db))
        .store(store)
        .without_speaker()
        .chat_gateway(gateway)
        .unwrap()
        .start()
        .await
        .unwrap();
    assert!(daemon.built_in_session().is_none());

    // 1. Guest cannot bind an unbound group; roster person binds deterministically.
    fake.deliver(Message::mention(
        GROUP,
        GUEST_USER,
        "m_guest_bind",
        "/bind refund-v2",
    ))
    .await
    .unwrap();
    let refused = wait_post(&fake, "guest bind refusal", |p| {
        p.replies_to("m_guest_bind")
    })
    .await;
    assert!(
        refused.markdown.contains("Only a person on the roster"),
        "{}",
        refused.markdown
    );

    fake.deliver(Message::mention(
        GROUP,
        ALICE_USER,
        "m_bind",
        "/bind refund-v2",
    ))
    .await
    .unwrap();
    let bound = wait_post(&fake, "bind confirmation", |p| p.replies_to("m_bind")).await;
    assert!(bound.markdown.contains("Bound to committee refund-v2."));

    let c = CommitteeId::new("refund-v2").unwrap();

    // 2. `/decide`, `/brief`, and `/status` work with zero model calls.
    fake.deliver(Message::mention(
        GROUP,
        ALICE_USER,
        "m_decide",
        "/decide Retries cap at 3",
    ))
    .await
    .unwrap();
    let decided = wait_post(&fake, "decision confirmation", |p| p.replies_to("m_decide")).await;
    assert!(decided.markdown.contains("Decision recorded"));

    fake.deliver(Message::mention(GROUP, ALICE_USER, "m_brief", "/brief"))
        .await
        .unwrap();
    let brief_post = wait_post(&fake, "brief reply", |p| p.replies_to("m_brief")).await;
    assert!(brief_post.markdown.contains("Retries cap at 3"));

    fake.deliver(Message::mention(GROUP, ALICE_USER, "m_status", "/status"))
        .await
        .unwrap();
    let status_post = wait_post(&fake, "status reply", |p| p.replies_to("m_status")).await;
    assert!(status_post.markdown.contains("Committee `refund-v2`"));

    // 3. Seed a memory point, then test `/memory`, `/correct`, and `/forget`.
    let mem_point = daemon
        .hub
        .append(
            NewEvent::new(c.clone(), Kind::Note, Address::Speaker, "Cache TTL is 60s").with_meta(
                meta::MEMORY,
                MemoryPayload::Point {
                    refs: vec![Seq(1)],
                    supersedes: Vec::new(),
                    digest: None,
                }
                .to_value(),
            ),
        )
        .await
        .unwrap()
        .event;

    fake.deliver(Message::mention(
        GROUP,
        ALICE_USER,
        "m_mem",
        "/memory cache",
    ))
    .await
    .unwrap();
    let mem_post = wait_post(&fake, "memory search reply", |p| p.replies_to("m_mem")).await;
    assert!(mem_post.markdown.contains("Cache TTL is 60s"));

    fake.deliver(Message::mention(
        GROUP,
        ALICE_USER,
        "m_corr",
        &format!("/correct {} Cache TTL is 300s", mem_point.seq),
    ))
    .await
    .unwrap();
    let corr_post = wait_post(&fake, "memory correct reply", |p| p.replies_to("m_corr")).await;
    assert!(corr_post.markdown.contains("Memory updated"));

    let hits = daemon
        .hub
        .memory_search(&c, "300s", 10, false)
        .await
        .unwrap();
    assert_eq!(hits.len(), 1);
    let corrected_seq = hits[0].point.seq;

    fake.deliver(Message::mention(
        GROUP,
        ALICE_USER,
        "m_forget",
        &format!("/forget {corrected_seq}"),
    ))
    .await
    .unwrap();
    let forget_post = wait_post(&fake, "memory forget reply", |p| p.replies_to("m_forget")).await;
    assert!(forget_post.markdown.contains("Memory updated"));
    assert!(
        daemon
            .hub
            .memory_search(&c, "300s", 10, false)
            .await
            .unwrap()
            .is_empty()
    );

    // 4. `/tell claude-worker ...` relays a Question and mirrors the agent's Answer back to chat.
    fake.deliver(Message::mention(
        GROUP,
        ALICE_USER,
        "m_tell",
        "/tell claude-worker What port does staging use?",
    ))
    .await
    .unwrap();
    let tell_ack = wait_post(&fake, "tell relay ack", |p| p.replies_to("m_tell")).await;
    assert!(
        tell_ack
            .markdown
            .contains("Relayed to [senator::claude-worker]")
    );

    let events = daemon.hub.read(&c, Seq::ZERO, 100).await.unwrap();
    let relayed = events
        .iter()
        .find(|e| e.kind == Kind::Question && e.body == "What port does staging use?")
        .expect("relayed question in log");

    daemon
        .hub
        .append(
            NewEvent::new(
                c.clone(),
                Kind::Answer,
                "senator::claude-worker".parse().unwrap(),
                "Staging uses port 8443.",
            )
            .in_thread(relayed.seq)
            .to("senator::alice".parse().unwrap()),
        )
        .await
        .unwrap();
    let mirrored_answer = wait_post(&fake, "agent answer mirrored to chat", |p| {
        p.replies_to("m_tell") && p.markdown.contains("Staging uses port 8443.")
    })
    .await;
    assert!(
        mirrored_answer
            .markdown
            .contains("[senator::claude-worker]")
    );

    // 5. Free-text @bot mention posts an idempotent Question to Address::Speaker so an external
    // desk secretary (`codex-desk`) can answer and have its answer mirrored back into chat!
    fake.deliver(Message::mention(
        GROUP,
        ALICE_USER,
        "m_free",
        "Can the desk summarize today's blockers?",
    ))
    .await
    .unwrap();
    let queued_reply = wait_post(&fake, "desk queued receipt", |p| {
        p.replies_to("m_free") && p.markdown.contains("Queued on the Speaker's desk")
    })
    .await;
    assert!(!queued_reply.markdown.is_empty());

    let events = daemon.hub.read(&c, Seq::ZERO, 100).await.unwrap();
    let desk_q = events
        .iter()
        .find(|e| {
            e.kind == Kind::Question
                && e.to == [Address::Speaker]
                && e.body == "Can the desk summarize today's blockers?"
        })
        .expect("desk question in log");

    daemon
        .hub
        .append(
            NewEvent::new(
                c.clone(),
                Kind::Answer,
                Address::Speaker,
                "No open blockers on refund-v2.",
            )
            .in_thread(desk_q.seq)
            .to("senator::alice".parse().unwrap())
            .with_meta(meta::ACTED_BY, serde_json::json!("codex-desk")),
        )
        .await
        .unwrap();
    let desk_answer = wait_post(&fake, "external desk secretary answer mirrored", |p| {
        p.replies_to("m_free") && p.markdown.contains("No open blockers on refund-v2.")
    })
    .await;
    assert!(desk_answer.markdown.contains("[speaker::codex-desk]"));

    let posts_before_restart = fake.posts().len();
    daemon.shutdown().await.unwrap();

    // 6. Restart over the same SQLite database: zero duplicate posts re-emitted!
    let (fake2, gateway2) = FakeChat::new();
    let store2 = Arc::new(SqliteStore::open(&db).await.unwrap());
    let daemon2 = Assembly::new(zero_builtin_config(&db))
        .store(store2)
        .without_speaker()
        .chat_gateway(gateway2)
        .unwrap()
        .start()
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert!(
        fake2.posts().is_empty(),
        "restart must not replay already-mirrored posts (before={posts_before_restart}, after={:#?})",
        fake2.posts()
    );
    daemon2.shutdown().await.unwrap();
}
