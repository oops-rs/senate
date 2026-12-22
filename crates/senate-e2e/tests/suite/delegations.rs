//! A person and their agents: a delegation. "Whichever agent" (`senator::*`)
//! is a lookup among the agents on the committee with three outcomes, and
//! an agent is never stood in for by a sibling.
//!
//! Alice runs two agents on one machine, a Claude Code session
//! (`claude`) and a Codex session (`codex`); Bob runs one (`copilot`);
//! Carol runs none.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use crate::common;

use std::time::Duration;

use common::fake_codex::{FakeCodex, input_text};
use common::*;
use senate_bridge::ipc::ClientError;
use senate_core::{Address, CommitteeId, DelegationPresence, Kind, NewEvent, PresenceState};
use senate_speaker::{Intent, RelayKind};
use senated::testing::Message;

/// Alice's machine with both her sessions running: the laptop, the Claude
/// session's inbox and the fake Codex app-server.
async fn alice_with_two_agents(world: &World) -> (Laptop, FakeInbox, FakeCodex) {
    let mut alice = world.laptop("alice");
    alice.git_init("senate/refund-v2/alice");
    let codex = alice.codex_app_server();
    alice.open().await;
    let inbox = alice.inbox("s-alice");
    let start = alice
        .session_start("s-alice", &inbox)
        .await
        .expect("orientation");
    assert!(
        context(&start).contains("[senator::claude]"),
        "{}",
        context(&start)
    );
    let start = alice
        .codex_start("thread-alice")
        .await
        .expect("orientation");
    assert!(
        context(&start).contains("[senator::codex]"),
        "{}",
        context(&start)
    );
    codex.idle("thread-alice");
    world.wait_connected("claude", true).await;
    world.wait_connected("codex", true).await;
    (alice, inbox, codex)
}

/// What the Codex session was pushed, in order.
fn codex_pushes(codex: &FakeCodex) -> Vec<String> {
    codex
        .pushes()
        .iter()
        .map(|(_, params)| input_text(params).to_owned())
        .collect()
}

async fn bob_at_work(world: &World) -> (Laptop, FakeInbox) {
    let mut bob = world.laptop("bob");
    bob.open().await;
    let inbox = bob.inbox("s-bob");
    bob.session_start("s-bob", &inbox).await;
    world.wait_connected("copilot", true).await;
    (bob, inbox)
}

/// Each of Alice's agents gets only what is addressed to it; a message for
/// "whichever agent" from an agent, with several on the committee, is
/// refused with the candidates, and goes through once it names one.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_agents_of_one_person_each_get_their_own() {
    let world = World::start(60).await;
    world.bind().await;
    let (mut alice, claude_inbox, app_server) = alice_with_two_agents(&world).await;
    let (mut bob, _bob_inbox) = bob_at_work(&world).await;

    let for_claude = bob
        .ask(
            "s-bob",
            senator("claude"),
            "给 claude：幂等键用哪个 header？",
        )
        .await;
    let for_codex = bob
        .ask("s-bob", senator("codex"), "给 codex：重试上限是几次？")
        .await;
    assert_eq!(for_claude.to, [senator("claude")]);
    assert_eq!(for_codex.to, [senator("codex")]);
    claude_inbox.wait_for("给 claude").await;
    eventually("the Codex session's push", || {
        codex_pushes(&app_server)
            .into_iter()
            .find(|t| t.contains("给 codex"))
    })
    .await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(
        claude_inbox
            .messages()
            .iter()
            .all(|m| !m.contains("给 codex")),
        "the Claude session never sees the Codex agent's message"
    );
    assert!(
        codex_pushes(&app_server)
            .iter()
            .all(|t| !t.contains("给 claude")),
        "and the other way round"
    );

    // Unnamed, from an agent: refused, with every agent on the committee
    // listed, and nothing is stored.
    let head = world.events().await.len();
    let refused = bob
        .try_ask("s-bob", any_agent(), "谁来看一下回调？")
        .await
        .expect_err("an agent must name one");
    let ClientError::Remote(refused) = refused else {
        panic!("{refused}")
    };
    assert_eq!(refused.code, "ambiguous_recipient", "{refused:?}");
    let mut candidates = refused.candidates.clone();
    candidates.sort();
    assert_eq!(
        candidates,
        [path("claude"), path("codex"), path(BOB_CLAUDE)]
    );
    assert!(
        refused.message.contains("[senator::claude]")
            && refused.message.contains("[senator::codex]"),
        "{}",
        refused.message
    );
    assert_eq!(world.events().await.len(), head, "nothing appended");

    // Named, it goes through.
    let named = bob.ask("s-bob", senator("codex"), "谁来看一下回调？").await;
    assert_eq!(named.to, [senator("codex")]);
    eventually("the named one at the Codex session", || {
        codex_pushes(&app_server)
            .into_iter()
            .find(|t| t.contains("谁来看一下回调"))
    })
    .await;
    alice.close().await;
    bob.close().await;
    world.stop().await;
}

/// The same request from a person in chat, who cannot know Alice's agents:
/// the Speaker asks which one in the thread, and proceeds once the person
/// answers there.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_person_in_chat_is_asked_which_agent_and_the_relay_proceeds() {
    let world = World::start(60).await;
    world.bind().await;
    let (mut alice, claude_inbox, app_server) = alice_with_two_agents(&world).await;

    world.brain.interprets(Ok(Intent::Relay {
        targets: vec!["alice".into()],
        kind: RelayKind::Question,
        body: "回调签名用哪个密钥？".into(),
    }));
    world
        .say(
            Message::mention(
                GROUP,
                "u_pm",
                "m_pm_q",
                "问一下 alice 的 agent，回调签名用哪个密钥？",
            )
            .titled(GROUP_NAME),
        )
        .await;
    let which = world
        .wait_post("the Speaker asks which agent", |p| {
            p.replies_to("m_pm_q") && p.markdown.contains("你指的是哪一个")
        })
        .await;
    assert!(
        which.markdown.contains("1. [senator::claude]")
            && which.markdown.contains("2. [senator::codex]"),
        "{}",
        which.markdown
    );
    let picked = world.brain.pick_inputs();
    assert_eq!(picked.len(), 1, "the brain was asked to pick first");
    assert_eq!(
        picked[0]
            .candidates
            .iter()
            .map(|c| c.agent.clone())
            .collect::<Vec<_>>(),
        [path("claude"), path("codex")]
    );
    assert!(
        !world
            .events()
            .await
            .iter()
            .any(|e| e.kind == Kind::Question),
        "nothing relayed before the choice"
    );

    world
        .reply_to(GROUP, "u_pm", "m_pm_pick", "codex", &which, "m_pm_q")
        .await;
    let relayed = eventually_async("the relay to the chosen agent", || async {
        world
            .events()
            .await
            .into_iter()
            .find(|e| e.kind == Kind::Question && e.body.contains("回调签名"))
    })
    .await;
    assert_eq!(relayed.to, [senator("codex")]);
    assert_eq!(relayed.on_behalf_of, Some(person("pm")));
    eventually("the question at the Codex session", || {
        codex_pushes(&app_server)
            .into_iter()
            .find(|t| t.contains("回调签名"))
    })
    .await;
    assert!(
        claude_inbox
            .messages()
            .iter()
            .all(|m| !m.contains("回调签名")),
        "not the agent that was not chosen"
    );
    alice.close().await;
    world.stop().await;
}

/// "Whichever agent" on a committee where one agent sits reaches that
/// agent; on a committee where none sits, in a Senate of several people, it
/// is refused: no agent, and no one person to stand for it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn one_agent_on_the_committee_is_it_and_none_is_refused() {
    let world = World::start(60).await;
    world.bind().await;
    let (mut bob, bob_inbox) = bob_at_work(&world).await;
    let url = world.server_url();

    // Only Bob's agent is on the committee: it is the one.
    let to_bob = speak(
        &url,
        "tok-alice",
        &NewEvent::new(
            committee(),
            Kind::Question,
            person("alice"),
            "回调要不要重试？",
        )
        .to(any_agent()),
    )
    .await
    .unwrap();
    assert_eq!(to_bob.to, [senator(BOB_CLAUDE)]);
    bob_inbox.wait_for("回调要不要重试").await;

    // A committee no agent sits on: refused, and nothing is stored.
    let empty = CommitteeId::new("reconcile").unwrap();
    let refused = speak(
        &url,
        "tok-alice",
        &NewEvent::new(
            empty.clone(),
            Kind::Question,
            person("alice"),
            "对账脚本谁负责？",
        )
        .to(any_agent()),
    )
    .await
    .expect_err("no agent there, and several people");
    assert_eq!(refused.0, 400, "{refused:?}");
    assert!(refused.1.message.contains("no agent"), "{refused:?}");
    assert!(world.events_of(&empty).await.is_empty(), "nothing appended");
    assert!(
        bob_inbox
            .messages()
            .iter()
            .all(|m| !m.contains("对账脚本谁负责")),
        "no agent of another committee stands in"
    );
    bob.close().await;
    world.stop().await;
}

/// Alice's Claude agent is away while her Codex agent works. A question to
/// the Claude agent is answered by the Speaker from the Claude agent's own
/// checkpoint; nothing goes to the Codex agent; her delegation still reads
/// as present.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_absent_agent_is_covered_from_its_own_checkpoint_while_its_sibling_works() {
    let world = Setup::new()
        .server(|config| {
            config.presence_disconnected_secs = 1;
            config.lease_secs = 2;
        })
        .start()
        .await;
    world.bind().await;
    let (mut alice, _claude_inbox, app_server) = alice_with_two_agents(&world).await;
    let checkpoint = alice
        .checkpoint(
            "s-alice",
            Some("## 完成\n- 幂等键用 Idempotency-Key header"),
            None,
            None,
        )
        .await
        .posted
        .seq;
    // The Claude session ends; the Codex session stays.
    alice
        .hook(
            senate_bridge::hook::HookKind::SessionEnd,
            "s-alice",
            &_claude_inbox,
        )
        .await;
    eventually_async("claude absent", || async {
        world
            .hub()
            .presence(&committee())
            .await
            .ok()?
            .agents
            .into_iter()
            .find(|p| p.agent == path("claude") && p.state == PresenceState::Absent)
    })
    .await;
    assert!(
        world
            .hub()
            .is_agent_connected(&committee(), &path("codex"))
            .await,
        "the sibling is still here"
    );
    assert_eq!(
        world
            .hub()
            .delegation_presence(&committee(), &name("alice"))
            .await
            .unwrap(),
        DelegationPresence::Present,
        "the delegation is present through its Codex agent"
    );

    let (mut bob, bob_inbox) = bob_at_work(&world).await;
    world.brain.answers(Ok(format!(
        "用 Idempotency-Key header（检查点 seq {checkpoint}）"
    )));
    let asked = bob
        .ask("s-bob", senator("claude"), "幂等键用哪个 header？")
        .await;
    let answer = eventually_async("the Speaker's answer for claude", || async {
        world
            .events()
            .await
            .into_iter()
            .find(|e| e.kind == Kind::Answer && e.thread == Some(asked.seq))
    })
    .await;
    assert_eq!(answer.from, Address::Speaker);
    assert_eq!(answer.on_behalf_of, Some(senator("claude")));
    let questions = world.brain.questions();
    let takeover = questions[0].takeover.as_ref().expect("a takeover");
    assert_eq!(takeover.checkpoint.seq, checkpoint);
    assert_eq!(takeover.checkpoint.agent, path("claude"));
    let push = bob_inbox.wait_for("Idempotency-Key header").await;
    assert!(push.contains("[speaker::claude] 接管"), "{push}");

    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(
        codex_pushes(&app_server)
            .iter()
            .all(|t| !t.contains("幂等键用哪个")),
        "nothing is rerouted to the sibling"
    );
    let events = world.events().await;
    let question = events.iter().find(|e| e.seq == asked.seq).unwrap();
    assert_eq!(
        question.to,
        [senator("claude")],
        "still addressed to the one asked"
    );
    alice.close().await;
    bob.close().await;
    world.stop().await;
}

/// A real server, Speaker, chair daemon and worker inboxes. The second seat
/// comes online only after approval, as it would for a new spawn.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn scoped_chair_delivers_to_existing_and_new_seats_with_one_person_decision() {
    use senate_bridge::ipc::{Posted, Request};
    use senate_core::{EventId, ExecutionAuthPayload, Seq, TriagePayload, TriageVerdict};
    use serde_json::json;
    for scoped in [false, true] {
        let world = World::start(60).await;
        world.bind().await;
        let mut alice = world.laptop("alice");
        alice.open().await;
        let lead = alice.inbox("lead");
        alice.session_start("lead", &lead).await;
        world.wait_connected("claude", true).await;
        world
            .hub()
            .set_chair(&committee(), path("claude"))
            .await
            .unwrap();
        let existing = alice.inbox("existing");
        alice
            .session_start_as("existing", &existing, "existing")
            .await;
        world.wait_connected("existing", true).await;
        let (mut bob, _inbox) = bob_at_work(&world).await;
        let root = bob
            .request("s-bob", senator("claude"), "split the work")
            .await;
        let preview: senate_core::delegation::AuthorizationPreview = alice
            .ipc(Request::DelegationPreview {
                committee: committee(),
                thread: root.seq,
            })
            .await;
        assert_eq!(
            preview.root_id,
            world.hub().thread(&committee(), root.seq).await.unwrap()[0].id
        );
        assert_eq!(preview.budget.unwrap().limit, 8);
        let authorize = |seq: Seq| {
            let op = json!({"action":"authorize","refuse":false});
            NewEvent::new(committee(), Kind::Status, person("alice"), "")
                .in_thread(seq)
                .with_meta("thread_operation", op)
        };
        speak(&world.server_url(), "tok-alice", &authorize(root.seq))
            .await
            .unwrap();
        lead.wait_for("Execution authorized for this request").await;
        let fresh = alice.inbox("fresh");
        alice.session_start_as("fresh", &fresh, "fresh").await;
        world.wait_connected("fresh", true).await;
        for (worker, body, inbox) in [
            ("existing", "test SDK", &existing),
            ("fresh", "test GUI", &fresh),
        ] {
            if scoped {
                let posted: Posted = alice
                    .ipc(Request::ThreadMutate {
                        session: Laptop::session("lead"),
                        committee: committee(),
                        thread: root.seq,
                        id: EventId::new(),
                        operation: serde_json::from_value(
                            json!({"action":"delegate","worker":worker,"body":body}),
                        )
                        .unwrap(),
                    })
                    .await;
                assert_eq!(posted.to, [senator(worker)]);
                inbox.wait_for(body).await;
            } else {
                let child = alice.request("lead", senator(worker), body).await;
                let thread = world.hub().thread(&committee(), child.seq).await.unwrap();
                assert!(
                    thread
                        .iter()
                        .filter_map(TriagePayload::of)
                        .any(|v| v.verdict == TriageVerdict::NeedsHuman)
                );
                speak(&world.server_url(), "tok-alice", &authorize(child.seq))
                    .await
                    .unwrap();
                inbox
                    .wait_for("Execution authorized for this request")
                    .await;
            }
        }
        assert_eq!(
            world
                .events()
                .await
                .iter()
                .filter_map(ExecutionAuthPayload::grant_of)
                .count(),
            if scoped { 1 } else { 3 }
        );
        bob.close().await;
        alice.close().await;
        world.stop().await;
    }
}

/// What a chair's delegated filing tells it, end to end: a real server,
/// Speaker, chair daemon and worker inboxes (no mocks). One chair seat
/// (`claude`, session `lead`) and the workers it delegates to.
mod filing {
    use super::*;
    use senate_bridge::ipc::{
        CandidateStanding, DelegationDenial, DelegationOutcome, DelegationStanding, DenialReason,
        Posted, Request,
    };
    use senate_core::{EventId, ExecutionAuthMode, ExecutionAuthPayload, Seq};
    use serde_json::json;

    struct Chair {
        world: World,
        alice: Laptop,
        bob: Laptop,
        lead: FakeInbox,
        existing: FakeInbox,
    }

    /// The log is kept in SQLite, so a server restart reads it back.
    async fn chair() -> Chair {
        let world = Setup::new().answer_fallback(60).sqlite().start().await;
        world.bind().await;
        let mut alice = world.laptop("alice");
        alice.open().await;
        let lead = alice.inbox("lead");
        alice.session_start("lead", &lead).await;
        world.wait_connected("claude", true).await;
        world
            .hub()
            .set_chair(&committee(), path("claude"))
            .await
            .unwrap();
        let existing = alice.inbox("existing");
        alice
            .session_start_as("existing", &existing, "existing")
            .await;
        world.wait_connected("existing", true).await;
        let (bob, _) = bob_at_work(&world).await;
        Chair {
            world,
            alice,
            bob,
            lead,
            existing,
        }
    }

    fn check(parent: Option<Seq>) -> Request {
        Request::DelegationCheck {
            session: Laptop::session("lead"),
            committee: committee(),
            parent,
            launch: None,
        }
    }

    fn delegate(parent: Seq, id: &EventId, worker: &str, body: &str) -> Request {
        Request::ThreadMutate {
            session: Laptop::session("lead"),
            committee: committee(),
            thread: parent,
            id: id.clone(),
            operation: serde_json::from_value(
                json!({"action":"delegate","worker":worker,"body":body}),
            )
            .unwrap(),
        }
    }

    fn denial(e: senate_bridge::ipc::ClientError) -> DelegationDenial {
        match e {
            senate_bridge::ipc::ClientError::Remote(e) if e.code == "delegation_denied" => {
                *e.denial.expect("a structured denial")
            }
            other => panic!("not a delegation denial: {other}"),
        }
    }

    async fn person_decides(world: &World, root: Seq, op: serde_json::Value) {
        let event = NewEvent::new(committee(), Kind::Status, person("alice"), "")
            .in_thread(root)
            .with_meta("thread_operation", op);
        speak(&world.server_url(), "tok-alice", &event)
            .await
            .unwrap();
    }

    /// The children the writer issued an envelope for.
    async fn delegated(world: &World) -> Vec<senate_core::Event> {
        world
            .events()
            .await
            .into_iter()
            .filter(|e| {
                matches!(
                    ExecutionAuthPayload::of(e).map(|a| a.mode),
                    Some(ExecutionAuthMode::Delegated { .. })
                )
            })
            .collect()
    }

    /// Spawn-before-grant, the grant, a delegated filing next to an
    /// ordinary one, a retry after a lost reply across a daemon restart,
    /// the budget running out, and revocation.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn each_outcome_is_reported_and_nothing_falls_back() {
        let Chair {
            world,
            mut alice,
            mut bob,
            lead,
            existing,
        } = chair().await;
        let root = bob
            .request("s-bob", senator("claude"), "split the work")
            .await
            .seq;

        // Before the person decides (today's reproduction): refused,
        // nothing filed, nothing turned into an ordinary request, and the
        // command the person runs is offered.
        let head = world.events().await.len();
        let missing = denial(
            alice
                .try_ipc::<Posted>(delegate(root, &EventId::new(), "existing", "test SDK"))
                .await
                .unwrap_err(),
        );
        assert_eq!(missing.reason, DenialReason::Missing);
        assert_eq!(
            missing.offer,
            Some(format!(
                "senate thread authorize {root} --committee {}",
                committee()
            ))
        );
        assert_eq!(world.events().await.len(), head, "nothing appended");
        // With no parent named, the one candidate is listed, not used.
        let unnamed = denial(
            alice
                .try_ipc::<DelegationStanding>(check(None))
                .await
                .unwrap_err(),
        );
        assert_eq!(unnamed.reason, DenialReason::ParentRequired);
        assert_eq!(unnamed.candidates.len(), 1);
        assert_eq!(unnamed.candidates[0].parent, root);
        assert!(
            matches!(
                unnamed.candidates[0].standing,
                CandidateStanding::Offerable { .. }
            ),
            "{unnamed:?}"
        );

        person_decides(&world, root, json!({"action":"authorize","refuse":false})).await;
        lead.wait_for("Execution authorized for this request").await;
        let standing: DelegationStanding = alice.ipc(check(Some(root))).await;
        assert_eq!(
            (standing.limit, standing.used, standing.remaining),
            (8, 0, 8)
        );

        // Delegated: a slot, no approval of its own. Ordinary: no outcome,
        // and no authority.
        let first = EventId::new();
        let filed: Posted = alice
            .ipc(delegate(root, &first, "existing", "test SDK"))
            .await;
        assert!(
            matches!(
                filed.delegation,
                Some(DelegationOutcome::Assigned {
                    slot: 0,
                    limit: Some(8),
                    remaining: Some(7),
                    ..
                })
            ),
            "{filed:?}"
        );
        existing.wait_for("test SDK").await;
        let ordinary = alice
            .request("lead", senator("existing"), "an ordinary request")
            .await;
        assert_eq!(ordinary.delegation, None);
        let stored = world.events().await;
        let ordinary_event = stored.iter().find(|e| e.seq == ordinary.seq).unwrap();
        assert!(ExecutionAuthPayload::of(ordinary_event).is_none());

        // The reply was lost and the daemon restarted: the same command
        // returns the stored child, and nothing is filed twice.
        alice.close().await;
        alice.open().await;
        let again: Posted = alice
            .ipc(delegate(root, &first, "existing", "test SDK"))
            .await;
        assert!(again.duplicate);
        assert_eq!(again.seq, filed.seq);
        assert_eq!(again.delegation, filed.delegation);
        assert_eq!(delegated(&world).await.len(), 1);

        // Seven more slots, then the budget is used up.
        for n in 1..8u8 {
            let posted: Posted = alice
                .ipc(delegate(
                    root,
                    &EventId::new(),
                    "existing",
                    &format!("part {n}"),
                ))
                .await;
            assert!(
                matches!(posted.delegation, Some(DelegationOutcome::Assigned { slot, .. }) if slot == n),
                "{posted:?}"
            );
        }
        let full = denial(
            alice
                .try_ipc::<DelegationStanding>(check(Some(root)))
                .await
                .unwrap_err(),
        );
        assert_eq!(full.reason, DenialReason::Exhausted);
        let head = world.events().await.len();
        let ninth = denial(
            alice
                .try_ipc::<Posted>(delegate(root, &EventId::new(), "existing", "part 9"))
                .await
                .unwrap_err(),
        );
        assert_eq!(ninth.reason, DenialReason::Exhausted);
        assert_eq!(world.events().await.len(), head, "the ninth filed nothing");
        // The first attempt's own slot still reconciles.
        let again: Posted = alice
            .ipc(delegate(root, &first, "existing", "test SDK"))
            .await;
        assert!(again.duplicate && again.seq == filed.seq);
        assert_eq!(delegated(&world).await.len(), 8);

        // Revoked: a retry names what its first attempt filed, files
        // nothing, and the check says why.
        person_decides(&world, root, json!({"action":"revoke_delegation"})).await;
        let revoked = denial(
            alice
                .try_ipc::<DelegationStanding>(check(Some(root)))
                .await
                .unwrap_err(),
        );
        assert_eq!(revoked.reason, DenialReason::Revoked);
        let retried = denial(
            alice
                .try_ipc::<Posted>(delegate(root, &first, "existing", "test SDK"))
                .await
                .unwrap_err(),
        );
        assert_eq!(retried.reason, DenialReason::Revoked);
        assert_eq!(retried.prior, Some(filed.seq));
        assert_eq!(delegated(&world).await.len(), 8);

        bob.close().await;
        alice.close().await;
        world.stop().await;
    }

    /// Two delegable tasks: no parent is picked for the chair, each keeps
    /// its own budget, an unseated worker is refused, and the standing
    /// survives a server restart.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn cross_task_ambiguity_unseated_workers_and_restart() {
        let Chair {
            mut world,
            mut alice,
            mut bob,
            lead: _,
            existing,
        } = chair().await;
        let a = bob.request("s-bob", senator("claude"), "task A").await.seq;
        let b = bob.request("s-bob", senator("claude"), "task B").await.seq;
        for root in [a, b] {
            person_decides(&world, root, json!({"action":"authorize","refuse":false})).await;
        }
        for root in [a, b] {
            eventually_async("the grant recorded", || async {
                alice
                    .try_ipc::<DelegationStanding>(check(Some(root)))
                    .await
                    .ok()
            })
            .await;
        }
        let unnamed = denial(
            alice
                .try_ipc::<DelegationStanding>(check(None))
                .await
                .unwrap_err(),
        );
        assert_eq!(unnamed.reason, DenialReason::ParentRequired);
        let mut listed: Vec<_> = unnamed
            .candidates
            .iter()
            .map(|c| (c.parent, c.standing.clone()))
            .collect();
        listed.sort_by_key(|(p, _)| *p);
        assert_eq!(
            listed,
            [
                (a, CandidateStanding::Delegable { remaining: 8 }),
                (b, CandidateStanding::Delegable { remaining: 8 }),
            ]
        );

        let _: Posted = alice
            .ipc(delegate(a, &EventId::new(), "existing", "A's part"))
            .await;
        existing.wait_for("A's part").await;
        let of = |s: DelegationStanding| (s.parent, s.used);
        assert_eq!(of(alice.ipc(check(Some(a))).await), (a, 1));
        assert_eq!(of(alice.ipc(check(Some(b))).await), (b, 0));

        // A worker that joined and was then unseated.
        let fresh = alice.inbox("fresh");
        alice.session_start_as("fresh", &fresh, "fresh").await;
        world.wait_connected("fresh", true).await;
        let response = reqwest::Client::new()
            .put(format!(
                "{}{}",
                world.server_url(),
                senate_core::api::committee_seat_path(&committee())
            ))
            .bearer_auth("tok-alice")
            .json(&senate_core::api::SetCommitteeSeat {
                senator: path("fresh"),
                action: senate_core::CommitteeSeatAction::Unseat,
                id: EventId::new(),
                acted_by: None,
                duty: None,
                keep_alias: false,
            })
            .send()
            .await
            .unwrap();
        assert!(
            response.status().is_success(),
            "{}",
            response.text().await.unwrap()
        );
        let head = world.events().await.len();
        let unseated = denial(
            alice
                .try_ipc::<Posted>(delegate(b, &EventId::new(), "fresh", "B's part"))
                .await
                .unwrap_err(),
        );
        assert_eq!(unseated.reason, DenialReason::OutOfScope);
        assert_eq!(world.events().await.len(), head, "nothing filed for it");

        // The server restarts: the standing is read from the log again.
        world.restart().await;
        world.wait_connected("claude", true).await;
        assert_eq!(of(alice.ipc(check(Some(a))).await), (a, 1));
        assert_eq!(of(alice.ipc(check(Some(b))).await), (b, 0));

        bob.close().await;
        alice.close().await;
        world.stop().await;
    }
}
