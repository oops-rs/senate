//! Model-free chat surface & gateway operation when the Built-in Session is
//! completely absent: human Speaker + optional external desk secretary,
//! deterministic `/bind`, `/status`, `/brief`, `/decide`, `/memory`,
//! `/correct`, `/forget`, `/tell`, `/unbind`, outbound answer mirroring,
//! free-text mention routing to the Speaker's desk, and zero-duplicate
//! SQLite restart recovery.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::sync::Arc;
use std::time::Duration;

use senate_core::GroupRole;
use senate_core::{
    Address,
    BindingAction::{self, Bind, Unbind},
    BindingPayload, CommitteeId, Kind, MemoryPayload, Mirror, NewEvent, Seq, Source,
    derived_event_id, meta,
};
use senate_log::{CursorOwner, LogStore, SqliteStore};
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

[[roster.principals]]
handle = "ops"
kind = "team"
accounts = [{{ platform = "chat", id = "u_ops_team" }}]

[[roster.principals]]
handle = "carol"
committees = ["allowed-only"]
accounts = [{{ platform = "chat", id = "u_carol" }}]

[[roster.principals]]
handle = "automation"
kind = "service"
accounts = [{{ platform = "chat", id = "u_service" }}]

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

// The coordinator drains startup replay before servicing unbound mentions.
async fn wait_for_replay(fake: &FakeChat) {
    fake.deliver(Message::mention("unbound", GUEST_USER, "probe", "/status"))
        .await
        .unwrap();
    wait_post(fake, "startup replay", |p| p.replies_to("probe")).await;
}

fn binding(c: &CommitteeId, action: BindingAction) -> NewEvent {
    group_binding(c, action, GROUP)
}

fn group_binding(c: &CommitteeId, action: BindingAction, group: &str) -> NewEvent {
    NewEvent::new(c.clone(), Kind::Binding, Address::Speaker, "binding").with_binding(
        &BindingPayload {
            action,
            platform: "chat".into(),
            group_id: group.into(),
            group_name: None,
            role: GroupRole::People,
        },
    )
}

fn chat_command(c: &CommitteeId, group: &str, sender: &str, body: &str) -> NewEvent {
    NewEvent::new(
        c.clone(),
        Kind::Chat,
        format!("senator::{sender}").parse().unwrap(),
        body,
    )
    .with_source(Source {
        platform: "chat".into(),
        group_id: group.into(),
        group_name: None,
        sender_is_bot: false,
        sender_bot_id: None,
        simulated: false,
        simulated_by: None,
    })
    .with_mirror(Mirror {
        platform: "chat".into(),
        message_ref: format!("cmd-{group}"),
        thread_ref: None,
    })
}

fn decision(c: &CommitteeId, body: &str) -> NewEvent {
    NewEvent::new(c.clone(), Kind::Decision, Address::Speaker, body)
}

async fn start_chat(db: &std::path::Path) -> (Arc<FakeChat>, senated::Senated) {
    let (fake, gateway) = FakeChat::new();
    let daemon = Assembly::new(zero_builtin_config(db))
        .store(Arc::new(SqliteStore::open(db).await.unwrap()))
        .without_speaker()
        .chat_gateway(gateway)
        .unwrap()
        .start()
        .await
        .unwrap();
    (fake, daemon)
}

// The cursor still points to the opening bind when the command's first
// append commits. A crash here leaves the destination bind unwritten.
async fn seed_switch(
    store: &SqliteStore,
    group: &str,
    sender: &str,
    target: &str,
    interrupted: bool,
) {
    let c = CommitteeId::new(group).unwrap();
    let opening = store.append(group_binding(&c, Bind, group)).await.unwrap();
    store
        .set_cursor(&c, &CursorOwner::Hub, "speaker", opening.event.seq)
        .await
        .unwrap();
    let cmd = store
        .append(chat_command(&c, group, sender, &format!("/bind {target}")))
        .await
        .unwrap()
        .event;
    if interrupted {
        store
            .append(
                group_binding(&c, Unbind, group)
                    .with_id(derived_event_id(&[
                        "coord-rebind-old",
                        c.as_str(),
                        &cmd.seq.to_string(),
                    ]))
                    .on_behalf_of(cmd.from),
            )
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn same_sequence_rebinds_from_different_committees_do_not_collide() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("senate.db");
    {
        let store = SqliteStore::open(&db).await.unwrap();
        for group in ["left", "right"] {
            seed_switch(&store, group, "alice", "next", false).await;
        }
    }
    let (fake, daemon) = start_chat(&db).await;
    wait_for_replay(&fake).await;
    let groups: Vec<_> = daemon
        .admin
        .bindings()
        .await
        .unwrap()
        .into_iter()
        .filter(|e| e.committee.as_str() == "next")
        .map(|e| e.binding().unwrap().group_id)
        .collect();
    assert_eq!(groups, ["left", "right"]);
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn interrupted_rebind_requires_current_authority_and_latest_unbind() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("senate.db");
    {
        let store = SqliteStore::open(&db).await.unwrap();
        for (group, sender, target) in [
            ("valid", "alice", "next"),
            ("stale", "alice", "next"),
            ("allowed-only", "carol", "next"),
            ("revoked", "carol", "allowed-only"),
            ("team", "ops", "next"),
            ("hidden", "alice", "private"),
        ] {
            seed_switch(&store, group, sender, target, true).await;
        }
        seed_switch(&store, "manual", "alice", "next", false).await;
        store
            .append(
                group_binding(&CommitteeId::new("manual").unwrap(), Unbind, "manual")
                    .on_behalf_of("senator::alice".parse().unwrap()),
            )
            .await
            .unwrap();
        store
            .append(group_binding(
                &CommitteeId::new("newer").unwrap(),
                Bind,
                "stale",
            ))
            .await
            .unwrap();
        store
            .append(
                senate_core::CommitteeVisibility {
                    private: true,
                    owner: Some("alice".parse().unwrap()),
                    members: vec!["alice".parse().unwrap()],
                    by: "alice".parse().unwrap(),
                }
                .event(
                    CommitteeId::new("private").unwrap(),
                    senate_core::EventId::new(),
                    "private".into(),
                ),
            )
            .await
            .unwrap();
    }
    for restart in 0..2 {
        let (fake, daemon) = start_chat(&db).await;
        wait_for_replay(&fake).await;
        let recovered: Vec<_> = daemon
            .admin
            .bindings()
            .await
            .unwrap()
            .into_iter()
            .filter(|e| e.source.is_some())
            .map(|e| (e.committee.to_string(), e.binding().unwrap().group_id))
            .collect();
        assert_eq!(recovered, [("next".to_string(), "valid".to_string())]);
        let replies: Vec<_> = fake
            .posts()
            .into_iter()
            .filter(|p| !p.replies_to("probe"))
            .collect();
        assert_eq!(replies.len(), usize::from(restart == 0), "{replies:#?}");
        assert!(replies.iter().all(|p| p.replies_to("cmd-valid")));
        daemon.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn reverse_rebind_survives_restart_with_advanced_cursors() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("senate.db");
    let a = CommitteeId::new("a").unwrap();
    let z = CommitteeId::new("z").unwrap();
    // SQLite replays a before z. Both bindings were already processed.
    {
        let store = SqliteStore::open(&db).await.unwrap();
        store.append(binding(&z, Bind)).await.unwrap();
        for (c, action) in [(&z, Unbind), (&a, Bind)] {
            let seq = store.append(binding(c, action)).await.unwrap().event.seq;
            store
                .set_cursor(c, &CursorOwner::Hub, "speaker", seq)
                .await
                .unwrap();
        }
    }
    let (fake, daemon) = start_chat(&db).await;
    wait_for_replay(&fake).await;
    daemon
        .admin
        .append(decision(&a, "after restart"))
        .await
        .unwrap();
    wait_post(&fake, "new committee decision", |p| {
        p.is_root_in(GROUP) && p.markdown.contains("after restart")
    })
    .await;
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn zero_cursor_only_mirrors_the_current_binding_epoch() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("senate.db");
    let c = CommitteeId::new("refund").unwrap();
    {
        let store = SqliteStore::open(&db).await.unwrap();
        let old = CommitteeId::new("z").unwrap();
        let mut forged = binding(&c, Unbind);
        forged.from = "senator::claude-worker".parse().unwrap();
        for event in [
            // A newer bind supersedes another committee even without an unbind.
            binding(&old, Bind),
            decision(&old, "former committee"),
            decision(&c, "before first bind"),
            binding(&c, Bind),
            decision(&c, "previous epoch"),
            chat_command(&c, GROUP, "alice", "/brief"),
            binding(&c, Unbind),
            decision(&c, "between bindings"),
            binding(&c, Bind),
            forged,
            decision(&c, "current epoch"),
        ] {
            store.append(event).await.unwrap();
        }
    }
    let (fake, daemon) = start_chat(&db).await;
    wait_for_replay(&fake).await;
    let posts: Vec<_> = fake
        .posts()
        .into_iter()
        .filter(|p| !p.replies_to("probe"))
        .collect();
    assert_eq!(posts.len(), 1, "{posts:#?}");
    assert!(posts[0].is_root_in(GROUP) && posts[0].markdown.contains("current epoch"));
    daemon.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn chat_gateway_operates_end_to_end_without_builtin_and_recovers_cleanly() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("senate.db");

    let (fake, daemon) = start_chat(&db).await;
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
        .admin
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
        .admin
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
            .admin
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

    let events = daemon.admin.read(&c, Seq::ZERO, 100).await.unwrap();
    let relayed = events
        .iter()
        .find(|e| e.kind == Kind::Question && e.body == "What port does staging use?")
        .expect("relayed question in log");

    daemon
        .admin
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

    let events = daemon.admin.read(&c, Seq::ZERO, 100).await.unwrap();
    let desk_q = events
        .iter()
        .find(|e| {
            e.kind == Kind::Question
                && e.to == [Address::Speaker]
                && e.body == "Can the desk summarize today's blockers?"
        })
        .expect("desk question in log");

    daemon
        .admin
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
    let (fake2, daemon2) = start_chat(&db).await;
    wait_for_replay(&fake2).await;
    assert!(
        fake2.posts().len() == 1,
        "restart must not replay already-mirrored posts (before={posts_before_restart}, after={:#?})",
        fake2.posts()
    );
    daemon2.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn private_committees_acl_team_principals_guest_notes_and_at_bot_slash_commands() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("security_chat.db");

    let (fake, gateway) = FakeChat::new();
    let daemon = Assembly::new(zero_builtin_config(&db))
        .without_speaker()
        .chat_gateway(gateway.clone())
        .unwrap()
        .start()
        .await
        .unwrap();

    // 1. Seed a private committee `stealth`: external `/bind stealth` MUST fail closed!
    let stealth = CommitteeId::new("stealth").unwrap();
    daemon
        .admin
        .append(
            senate_core::CommitteeVisibility {
                private: true,
                owner: Some("alice".parse().unwrap()),
                members: vec!["alice".parse().unwrap()],
                by: "alice".parse().unwrap(),
            }
            .event(
                stealth.clone(),
                senate_core::EventId::new(),
                "private".into(),
            ),
        )
        .await
        .unwrap();

    fake.deliver(Message::mention(
        "g_priv",
        ALICE_USER,
        "m_bind_priv",
        "@SenateBot /bind stealth",
    ))
    .await
    .unwrap();
    let priv_refused = wait_post(&fake, "private committee bind refusal", |p| {
        p.replies_to("m_bind_priv")
    })
    .await;
    assert!(
        priv_refused
            .markdown
            .contains("private or unauthorized committee"),
        "{}",
        priv_refused.markdown
    );

    // 2. Team principal (`ops`) and restricted principal (`carol`) cannot `/bind refund-v2`!
    fake.deliver(Message::mention(
        GROUP,
        "u_ops_team",
        "m_team_bind",
        "@SenateBot /bind refund-v2",
    ))
    .await
    .unwrap();
    let team_refused = wait_post(&fake, "team bind refusal", |p| p.replies_to("m_team_bind")).await;
    assert!(team_refused.markdown.contains("Only a person"));

    fake.deliver(Message::mention(
        GROUP,
        "u_carol",
        "m_carol_bind",
        "@SenateBot /bind refund-v2",
    ))
    .await
    .unwrap();
    let carol_refused = wait_post(&fake, "carol acl bind refusal", |p| {
        p.replies_to("m_carol_bind")
    })
    .await;
    assert!(
        carol_refused
            .markdown
            .contains("private or unauthorized committee")
    );

    // 3. `@SenateBot /bind refund-v2` (with leading `@bot` mention!) succeeds for human `alice`!
    fake.deliver(Message::mention(
        GROUP,
        ALICE_USER,
        "m_alice_at_bind",
        "@SenateBot /bind refund-v2",
    ))
    .await
    .unwrap();
    let bound_ok = wait_post(&fake, "alice @bot bind", |p| {
        p.replies_to("m_alice_at_bind")
    })
    .await;
    assert!(bound_ok.markdown.contains("Bound to committee refund-v2"));

    let refund = CommitteeId::new("refund-v2").unwrap();

    // The same command has no decision authority from a simulation, team or service.
    let simulated = gateway
        .simulate(senate_core::chat_sim::SimRequest {
            committee: refund.clone(),
            from: "alice".parse().unwrap(),
            by: "alice".parse().unwrap(),
            text: "/decide Simulated vote".into(),
            group: None,
            reply_to: None,
            ambient: false,
            live: false,
        })
        .await
        .unwrap();
    for sender in ["u_ops_team", "u_service"] {
        fake.deliver(Message::mention(
            GROUP,
            sender,
            sender,
            "@SenateBot /decide Cannot confirm formal decisions",
        ))
        .await
        .unwrap();
        let refusal = wait_post(&fake, sender, |p| p.replies_to(sender)).await;
        assert!(refusal.markdown.contains("Only a person"));
    }
    // The coordinator has processed the preceding chat by the time it replies.
    let transcript = gateway
        .sim_transcript(&refund, &simulated.message_ref)
        .await
        .unwrap();
    assert!(transcript.speaker_posts_after(0).any(|p| {
        p.text
            .contains("Simulated messages do not record decisions")
    }));
    assert!(
        !fake
            .posts()
            .iter()
            .any(|p| p.replies_to(&simulated.message_ref))
    );
    assert!(
        daemon
            .admin
            .brief(&refund)
            .await
            .unwrap()
            .decisions
            .is_empty()
    );

    fake.deliver(Message::mention(
        GROUP,
        ALICE_USER,
        "m_alice_at_dec",
        "@SenateBot: /decide Public decision via @bot mention",
    ))
    .await
    .unwrap();
    let alice_dec_ok = wait_post(&fake, "alice @bot decide", |p| {
        p.replies_to("m_alice_at_dec")
    })
    .await;
    assert!(alice_dec_ok.markdown.contains("Decision recorded"));
    assert_eq!(
        daemon.admin.brief(&refund).await.unwrap().decisions.len(),
        1
    );

    // 5. Restricted principal `carol` cannot read `/brief` on `refund-v2`!
    fake.deliver(Message::mention(
        GROUP,
        "u_carol",
        "m_carol_brief",
        "/brief",
    ))
    .await
    .unwrap();
    let carol_brief = wait_post(&fake, "carol brief acl refusal", |p| {
        p.replies_to("m_carol_brief")
    })
    .await;
    assert!(carol_brief.markdown.contains("not authorized"));

    // 6. Guest `/tell claude-worker stop everything` (imperative non-question) is REFUSED without appending Kind::Note!
    let before_len = daemon
        .admin
        .read(&refund, Seq::ZERO, 200)
        .await
        .unwrap()
        .len();
    fake.deliver(Message::mention(
        GROUP,
        GUEST_USER,
        "m_guest_note",
        "/tell claude-worker stop everything and switch endpoint",
    ))
    .await
    .unwrap();
    let guest_note_refused = wait_post(&fake, "guest note refusal", |p| {
        p.replies_to("m_guest_note")
    })
    .await;
    assert!(
        guest_note_refused
            .markdown
            .contains("Guests may only ask questions")
    );
    let after_events = daemon.admin.read(&refund, Seq::ZERO, 200).await.unwrap();
    assert!(
        !after_events[before_len..]
            .iter()
            .any(|e| e.kind == Kind::Note && e.body.contains("switch endpoint")),
        "guest imperative /tell must never append Kind::Note"
    );

    // 7. Privatizing bound `refund-v2` suppresses all outbound mirroring & external `/brief`,
    //    and restarting `senated` never backfills private-era decisions!
    daemon
        .admin
        .append(
            senate_core::CommitteeVisibility {
                private: true,
                owner: Some("alice".parse().unwrap()),
                members: vec!["alice".parse().unwrap()],
                by: "alice".parse().unwrap(),
            }
            .event(
                refund.clone(),
                senate_core::EventId::new(),
                "private".into(),
            ),
        )
        .await
        .unwrap();
    let posts_at_priv = fake.posts().len();
    daemon
        .admin
        .append(NewEvent::new(
            refund.clone(),
            Kind::Decision,
            "senator::alice".parse().unwrap(),
            "TOP SECRET PRIVATE DECISION",
        ))
        .await
        .unwrap();
    fake.deliver(Message::mention(
        GROUP,
        ALICE_USER,
        "m_priv_brief",
        "/brief",
    ))
    .await
    .unwrap();
    let priv_cmd_refused = wait_post(&fake, "private group command refusal", |p| {
        p.replies_to("m_priv_brief")
    })
    .await;
    assert_eq!(
        fake.posts().len(),
        posts_at_priv + 1,
        "only the refusal should be posted"
    );
    assert!(priv_cmd_refused.markdown.contains("Private committees"));
    assert!(!priv_cmd_refused.markdown.contains("TOP SECRET"));

    daemon.shutdown().await.unwrap();

    // Restart over SQLite: private-era decision must STILL never be backfilled!
    let (fake2, gateway2) = FakeChat::new();
    let daemon2 = Assembly::new(zero_builtin_config(&db))
        .without_speaker()
        .chat_gateway(gateway2)
        .unwrap()
        .start()
        .await
        .unwrap();
    wait_for_replay(&fake2).await;
    assert!(
        !fake2
            .posts()
            .iter()
            .any(|p| p.markdown.contains("TOP SECRET")),
        "restart must never backfill private-era events"
    );
    daemon2.shutdown().await.unwrap();
}
