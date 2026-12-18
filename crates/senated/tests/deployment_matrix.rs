//! Full 8-Group Deployment Matrix (`Groups A–H` + Built-in 2nd on desk + Model
//! unavailable + `Duty::Triage` off) and 1/10/50-committee performance & scale
//! verification for Built-in Session Decoupling.

#![allow(clippy::unwrap_used)]

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use senate_core::api::{self, AppendResponse, Heartbeat, Me};
use senate_core::secretary_work::{
    IntelligentMemoryDraft, IntelligentTaskItem, IntelligentTaskKind, IntelligentTaskState,
    IntelligentTaskSubmission, SecretaryWorkOp, SecretaryWorkReply, SecretaryWorkRequest,
};
use senate_core::{
    Account, Address, ChatSurface, CommitteeId, DigestPoint, DigestTrigger, DispatchDecision,
    DispatchUrgency, EventId, Kind, Name, NewEvent, PostTarget, Posted, Principal, RULE_OWN_AGENT,
    RULE_REQUEST, RosterConfig, SeatedAgent, SecretaryAvailability, SecretaryCandidate,
    SecretaryCapability, SenatorName, Seq, SurfaceError, TriagePayload, TriageVerdict,
    select_secretary_candidate,
};
use senated::{Addressing, Assembly, ChatGateway, Inbound, SenatedConfig};

const PLATFORM: &str = "matrix-chat";

#[derive(Default)]
struct MatrixSurface {
    posts: Mutex<Vec<(PostTarget, String, String)>>,
}

impl MatrixSurface {
    fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    fn count(&self) -> usize {
        self.posts.lock().unwrap().len()
    }
}

#[async_trait]
impl ChatSurface for MatrixSurface {
    fn platform(&self) -> &str {
        PLATFORM
    }

    async fn post(
        &self,
        target: PostTarget,
        markdown: &str,
        operation_id: &str,
    ) -> Result<Posted, SurfaceError> {
        let mut guard = self.posts.lock().unwrap();
        let idx = guard.len() + 1;
        guard.push((target, markdown.to_owned(), operation_id.to_owned()));
        Ok(Posted {
            message_ref: format!("mx_{idx}"),
            thread_ref: None,
            duplicate: false,
        })
    }
}

fn inbound(group: &str, sender: &str, msg_id: &str, text: &str, mentioned: bool) -> Inbound {
    Inbound {
        group_id: group.into(),
        group_name: Some("Matrix Room".into()),
        sender: sender.into(),
        sender_is_bot: false,
        sender_bot_id: None,
        message_ref: msg_id.into(),
        thread_ref: None,
        thread_root: None,
        reply_to: None,
        addressing: if mentioned {
            Addressing::Mention
        } else {
            Addressing::Ambient
        },
        mentions: Vec::new(),
        text: text.into(),
        is_direct: false,
    }
}

fn base_senated_config(
    data_dir: &std::path::Path,
    db_path: &std::path::Path,
    roster: RosterConfig,
) -> SenatedConfig {
    let mut server = senate_server::ServerConfig::new(
        roster,
        vec![
            senate_server::TokenConfig::with_token(Name::new("alice").unwrap(), "alice-tok"),
            senate_server::TokenConfig::with_token(Name::new("bob").unwrap(), "bob-tok"),
        ],
    );
    server.listen = "127.0.0.1:0".into();
    server.database_url = format!("sqlite:{}", db_path.display());
    server.data_dir = data_dir.to_path_buf();
    SenatedConfig {
        managed: Default::default(),
        server,
        #[cfg(feature = "builtin-speaker")]
        work: None,
    }
}

fn principal_with_chat(handle: &str, chat_id: &str) -> Principal {
    let mut p = Principal::new(Name::new(handle).unwrap());
    p.accounts.push(Account {
        platform: PLATFORM.into(),
        id: chat_id.into(),
    });
    p
}

async fn post_event_http(
    client: &reqwest::Client,
    base_url: &str,
    token: &str,
    ev: &NewEvent,
) -> AppendResponse {
    client
        .post(format!("{base_url}{}", api::events_path(&ev.committee)))
        .bearer_auth(token)
        .json(ev)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap()
}

async fn verify_deterministic_governance(
    client: &reqwest::Client,
    base_url: &str,
    committee: &CommitteeId,
    own_agent: &SenatorName,
    foreign_agent: &SenatorName,
) {
    // 1. Human own-agent request -> deterministic Agent (RULE_OWN_AGENT).
    let own = post_event_http(
        client,
        base_url,
        "alice-tok",
        &NewEvent::new(
            committee.clone(),
            Kind::Request,
            Address::Senator("alice".parse().unwrap()),
            "Run deterministic own-agent check",
        )
        .to(Address::senator(own_agent)),
    )
    .await;
    let own_page: api::EventsPage = client
        .get(format!("{base_url}{}", api::events_path(committee)))
        .bearer_auth("alice-tok")
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let triage = own_page
        .events
        .iter()
        .filter(|e| e.thread == Some(own.event.seq))
        .find_map(TriagePayload::of)
        .unwrap();
    assert_eq!(triage.verdict, TriageVerdict::Agent);
    assert_eq!(triage.rule.as_deref(), Some(RULE_OWN_AGENT));

    // 2. Cross-owner request without SeatGrant -> deterministic NeedsHuman (RULE_REQUEST).
    let unauth = post_event_http(
        client,
        base_url,
        "bob-tok",
        &NewEvent::new(
            committee.clone(),
            Kind::Request,
            Address::senator(foreign_agent),
            "Unauthorized cross-owner mutation",
        )
        .to(Address::senator(own_agent)),
    )
    .await;
    let unauth_page: api::EventsPage = client
        .get(format!("{base_url}{}", api::events_path(committee)))
        .bearer_auth("alice-tok")
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let triage_unauth = unauth_page
        .events
        .iter()
        .filter(|e| e.thread == Some(unauth.event.seq))
        .find_map(TriagePayload::of)
        .unwrap();
    assert_eq!(triage_unauth.verdict, TriageVerdict::NeedsHuman);
    assert_eq!(triage_unauth.rule.as_deref(), Some(RULE_REQUEST));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn groups_a_c_f_h_run_full_governance_gateway_and_memory_without_builtin() {
    let client = reqwest::Client::new();
    let orchard = CommitteeId::new("orchard").unwrap();
    let alice_agent: SenatorName = "codex-sec".parse().unwrap();
    let backup_agent: SenatorName = "claude-sec".parse().unwrap();
    let bob_agent: SenatorName = "bob-worker".parse().unwrap();

    // --- GROUP A: Human Speaker + No Secretary + Built-in Off + Model None ---
    {
        let dir = tempfile::tempdir().unwrap();
        let roster = RosterConfig {
            speaker: Some("senator::alice".parse().unwrap()),
            secretaries: Default::default(),
            execution_proxies: Default::default(),
            principals: vec![
                principal_with_chat("alice", "u_alice"),
                principal_with_chat("bob", "u_bob"),
            ],
            agents: vec![
                SeatedAgent::new(alice_agent.clone(), Name::new("alice").unwrap()),
                SeatedAgent::new(bob_agent.clone(), Name::new("bob").unwrap()),
            ],
        };
        let surface = MatrixSurface::new();
        let gateway = ChatGateway::new(surface.clone());
        let daemon = Assembly::new(base_senated_config(
            dir.path(),
            &dir.path().join("group_a.db"),
            roster,
        ))
        .without_speaker()
        .chat_gateway(gateway.clone())
        .unwrap()
        .start()
        .await
        .unwrap();
        assert!(daemon.built_in_session().is_none());
        let me: Me = client
            .get(format!("{}/v1/me", daemon.base_url()))
            .bearer_auth("alice-tok")
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(
            !me.triaged,
            "Group A: no semantic triager active -> zero-wait Question delivery"
        );

        verify_deterministic_governance(
            &client,
            &daemon.base_url(),
            &orchard,
            &alice_agent,
            &bob_agent,
        )
        .await;

        // ChatGateway deterministic /bind and /decide work with zero Built-in!
        gateway
            .deliver(inbound("g_a", "u_alice", "m1", "/bind orchard", true))
            .await
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while surface.count() < 1 && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        gateway
            .deliver(inbound(
                "g_a",
                "u_alice",
                "m2",
                "/decide Core governance runs without built-in",
                true,
            ))
            .await
            .unwrap();
        while surface.count() < 2 && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        let brief = daemon.admin.brief(&orchard).await.unwrap();
        assert_eq!(brief.decisions.len(), 1);

        // No-worker mode: scanning due memory tasks leaves tasks Pending without retry storms!
        let due = daemon
            .admin
            .scan_due_memory_tasks(Some(&orchard), DigestTrigger::Daily)
            .await
            .unwrap();
        assert!(due.iter().all(|t| t.state == IntelligentTaskState::Pending));
        daemon.shutdown().await.unwrap();
    }

    // --- GROUP C: Human Speaker + External Secretary + Built-in Off (Core Target Scenario) ---
    {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("group_c.db");
        let make_roster = || RosterConfig {
            speaker: Some("senator::alice".parse().unwrap()),
            secretaries: [(
                "alice".parse().unwrap(),
                vec![alice_agent.clone(), backup_agent.clone()],
            )]
            .into_iter()
            .collect(),
            execution_proxies: Default::default(),
            principals: vec![
                principal_with_chat("alice", "u_alice"),
                principal_with_chat("bob", "u_bob"),
            ],
            agents: vec![
                SeatedAgent::new(alice_agent.clone(), Name::new("alice").unwrap()),
                SeatedAgent::new(backup_agent.clone(), Name::new("alice").unwrap()),
                SeatedAgent::new(bob_agent.clone(), Name::new("bob").unwrap()),
            ],
        };
        let daemon = Assembly::new(base_senated_config(dir.path(), &db_path, make_roster()))
            .without_speaker()
            .start()
            .await
            .unwrap();
        assert!(daemon.built_in_session().is_none());

        let c_client = reqwest::Client::new();
        verify_deterministic_governance(
            &c_client,
            &daemon.base_url(),
            &orchard,
            &alice_agent,
            &bob_agent,
        )
        .await;

        let dec = post_event_http(
            &c_client,
            &daemon.base_url(),
            "alice-tok",
            &NewEvent::new(
                orchard.clone(),
                Kind::Decision,
                Address::Senator("alice".parse().unwrap()),
                "Human Speaker + External Codex Secretary requires zero model API keys.",
            ),
        )
        .await;

        // External Codex Secretary lists, claims, and submits MemoryDigest & BriefTop over HTTP!
        let tasks = daemon
            .admin
            .scan_due_memory_tasks(Some(&orchard), DigestTrigger::Quiet)
            .await
            .unwrap();
        assert_eq!(tasks.len(), 2);
        for t in &tasks {
            c_client
                .post(format!("{}{}", daemon.base_url(), api::SECRETARY_WORK_PATH))
                .bearer_auth("alice-tok")
                .json(&SecretaryWorkRequest {
                    actor: alice_agent.clone(),
                    principal: Some("alice".parse().unwrap()),
                    operation: SecretaryWorkOp::ClaimIntelligentTask {
                        task: t.id.clone(),
                        id: EventId::new(),
                        lease_secs: Some(60),
                    },
                })
                .send()
                .await
                .unwrap()
                .error_for_status()
                .unwrap();
            let submission = match t.kind {
                IntelligentTaskKind::MemoryDigest => IntelligentTaskSubmission::MemoryDigest {
                    points: vec![DigestPoint {
                        text: "Zero-API-key external secretary mode verified".into(),
                        refs: vec![dec.event.seq],
                    }],
                    memory: vec![IntelligentMemoryDraft {
                        text: "External Codex Secretary owns digest without built-in".into(),
                        refs: vec![dec.event.seq],
                        supersedes: vec![],
                    }],
                },
                IntelligentTaskKind::BriefTop => IntelligentTaskSubmission::BriefTop {
                    text: "1. External Codex Secretary active".into(),
                },
                other => panic!("unexpected task kind {other:?}"),
            };
            c_client
                .post(format!("{}{}", daemon.base_url(), api::SECRETARY_WORK_PATH))
                .bearer_auth("alice-tok")
                .json(&SecretaryWorkRequest {
                    actor: alice_agent.clone(),
                    principal: Some("alice".parse().unwrap()),
                    operation: SecretaryWorkOp::SubmitIntelligentTask {
                        task: t.id.clone(),
                        id: EventId::new(),
                        attempt: 1,
                        submission,
                    },
                })
                .send()
                .await
                .unwrap()
                .error_for_status()
                .unwrap();
        }
        let brief = daemon.admin.brief(&orchard).await.unwrap();
        assert_eq!(brief.memory.len(), 1);
        assert!(brief.top.is_some());
        drop(c_client);
        daemon.shutdown().await.unwrap();

        // Restart recovery check: zero duplicates after restart!
        let reopened = Assembly::new(base_senated_config(dir.path(), &db_path, make_roster()))
            .without_speaker()
            .start()
            .await
            .unwrap();
        let after_restart = reopened
            .admin
            .scan_due_memory_tasks(Some(&orchard), DigestTrigger::Daily)
            .await
            .unwrap();
        assert!(after_restart.is_empty());
        let replay = reopened.admin.brief(&orchard).await.unwrap();
        assert_eq!(replay.memory, brief.memory);
        assert_eq!(replay.top, brief.top);
        reopened.shutdown().await.unwrap();
    }

    // --- GROUP F (External Agent Speaker + External Secretary) & GROUP H (Hibernated Secretary) ---
    {
        let dir = tempfile::tempdir().unwrap();
        let presider: SenatorName = "presider-codex".parse().unwrap();
        let roster = RosterConfig {
            speaker: Some(format!("senator::{presider}").parse().unwrap()),
            secretaries: [(presider.clone(), vec![backup_agent.clone()])]
                .into_iter()
                .collect(),
            execution_proxies: Default::default(),
            principals: vec![
                principal_with_chat("alice", "u_alice"),
                principal_with_chat("bob", "u_bob"),
            ],
            agents: vec![
                SeatedAgent::new(presider.clone(), Name::new("alice").unwrap()),
                SeatedAgent::new(backup_agent.clone(), Name::new("alice").unwrap()),
                SeatedAgent::new(bob_agent.clone(), Name::new("bob").unwrap()),
            ],
        };
        let surface = MatrixSurface::new();
        let gateway = ChatGateway::new(surface);
        let daemon = Assembly::new(base_senated_config(
            dir.path(),
            &dir.path().join("group_f.db"),
            roster,
        ))
        .without_speaker()
        .chat_gateway(gateway)
        .unwrap()
        .start()
        .await
        .unwrap();
        assert!(daemon.built_in_session().is_none());
        let office = daemon.admin.office().unwrap();
        assert_eq!(
            office.desk,
            vec![presider.clone(), backup_agent.clone()],
            "Group F: External Agent Speaker + External backup secretary form the desk"
        );
        verify_deterministic_governance(
            &client,
            &daemon.base_url(),
            &orchard,
            &presider,
            &bob_agent,
        )
        .await;

        // Group H: Wakeable hibernated 1st secretary retains appointment order,
        // while Failed / !wakeable immediately fails over to backup_agent!
        let caps = [SecretaryCapability::Desk];
        let wakeable_pick = select_secretary_candidate(
            &[
                SecretaryCandidate::new(
                    presider.clone(),
                    SecretaryAvailability::Hibernated { wakeable: true },
                    caps,
                ),
                SecretaryCandidate::new(backup_agent.clone(), SecretaryAvailability::Idle, caps),
            ],
            Some(SecretaryCapability::Desk),
            DispatchUrgency::Ordered,
        );
        assert_eq!(
            wakeable_pick,
            DispatchDecision::WakeAndAssign {
                senator: presider.clone(),
                index: 0,
            }
        );

        let failed_pick = select_secretary_candidate(
            &[
                SecretaryCandidate::new(presider, SecretaryAvailability::Failed, caps),
                SecretaryCandidate::new(backup_agent.clone(), SecretaryAvailability::Idle, caps),
            ],
            Some(SecretaryCapability::Desk),
            DispatchUrgency::Ordered,
        );
        assert_eq!(
            failed_pick,
            DispatchDecision::Assign {
                senator: backup_agent,
                index: 1,
            }
        );

        daemon.shutdown().await.unwrap();
    }
}

#[cfg(feature = "builtin-speaker")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn groups_b_d_e_g_and_builtin_second_order_and_triage_duty_off() {
    use senate_speaker::{DigestOut, MemoryDraft, ScriptedBrain, SpeakerConfig};

    let client = reqwest::Client::new();
    let orchard = CommitteeId::new("orchard").unwrap();
    let ext_sec: SenatorName = "codex-sec".parse().unwrap();
    let clerk: SenatorName = "secretary".parse().unwrap();
    let bob_sec: SenatorName = "bob-personal-sec".parse().unwrap();

    // --- GROUP B & GROUP E: Human Speaker + Built-in Secretary (Model Available vs Unavailable + Triage off) ---
    {
        let dir = tempfile::tempdir().unwrap();
        let roster = RosterConfig {
            speaker: Some("senator::alice".parse().unwrap()),
            secretaries: [("alice".parse().unwrap(), vec![clerk.clone()])]
                .into_iter()
                .collect(),
            execution_proxies: Default::default(),
            principals: vec![
                Principal::new(Name::new("alice").unwrap()),
                Principal::new(Name::new("bob").unwrap()),
            ],
            agents: vec![
                SeatedAgent::new(ext_sec.clone(), Name::new("alice").unwrap()),
                SeatedAgent::new(bob_sec.clone(), Name::new("bob").unwrap()),
            ],
        };
        // Start with unscripted Brain (= Group E: Model Unavailable!)
        let brain = ScriptedBrain::new();
        let mut config = SpeakerConfig::new(dir.path());
        config.memory.busy_messages = 2;
        config.memory.quiet_mins = 0;
        // Keep the daily trigger away from this test even at the default digest hour.
        config.memory.digest_at = (chrono::Local::now() + chrono::Duration::hours(12))
            .format("%H:%M")
            .to_string();
        let daemon = Assembly::new(base_senated_config(
            dir.path(),
            &dir.path().join("group_be.db"),
            roster.clone(),
        ))
        .speaker(config)
        .secretary_dir(dir.path())
        .brain(brain.clone())
        .start()
        .await
        .unwrap();
        assert_eq!(daemon.built_in_session(), Some(&clerk));

        // Even with Model Unavailable (Group E), deterministic governance works identically!
        verify_deterministic_governance(&client, &daemon.base_url(), &orchard, &ext_sec, &bob_sec)
            .await;

        // Toggling Built-in Triage duty off dynamically updates Me::triaged to false!
        // Each event reloads duties, so a direct hub override races the actor.
        let duties = dir.path().join("secretary.toml");
        std::fs::write(
            &duties,
            r#"duties = ["route", "forward", "refuse", "cover"]"#,
        )
        .unwrap();
        daemon
            .admin
            .append(NewEvent::new(
                orchard.clone(),
                Kind::Note,
                Address::Senator("alice".parse().unwrap()),
                "Refresh secretary duties",
            ))
            .await
            .unwrap();
        daemon.settle_speaker().await;
        let me_off: Me = client
            .get(format!("{}/v1/me", daemon.base_url()))
            .bearer_auth("alice-tok")
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(!me_off.triaged);
        std::fs::write(&duties, "").unwrap();

        // Group B. Script the result before a second participant arms the quiet timer.
        let decision = post_event_http(
            &client,
            &daemon.base_url(),
            "alice-tok",
            &NewEvent::new(
                orchard.clone(),
                Kind::Decision,
                Address::Senator("alice".parse().unwrap()),
                "The committee approved the release",
            ),
        )
        .await;
        brain.digests(Ok(DigestOut {
            points: vec![DigestPoint {
                text: "Group B built-in digest".into(),
                refs: vec![decision.event.seq],
            }],
            memory: vec![MemoryDraft {
                text: "The committee approved the release".into(),
                refs: vec![decision.event.seq],
                supersedes: vec![],
            }],
        }));
        let mut events = daemon.admin.subscribe();
        let answer = post_event_http(
            &client,
            &daemon.base_url(),
            "bob-tok",
            &NewEvent::new(
                orchard.clone(),
                Kind::Answer,
                Address::Senator("bob".parse().unwrap()),
                "Release acknowledged",
            ),
        )
        .await;
        // Settle alone may return before the timer fires. Wait for the actual commit.
        let point = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let event = events.recv().await.unwrap();
                if event.committee == orchard && senate_core::MemoryPayload::of(&event).is_some() {
                    break event;
                }
            }
        })
        .await
        .expect("built-in digest did not commit memory");
        daemon.settle_speaker().await;
        assert!(daemon.admin.is_triaged(None));
        let inputs = brain.digest_inputs();
        assert_eq!(inputs.len(), 1);
        assert_eq!(inputs[0].trigger, DigestTrigger::Quiet);
        assert_eq!(
            inputs[0].events.iter().map(|e| e.seq).collect::<Vec<_>>(),
            [decision.event.seq, answer.event.seq]
        );
        daemon.shutdown().await.unwrap();

        // Read the persisted effect without a running Speaker or its in-memory fold.
        let reopened = Assembly::new(base_senated_config(
            dir.path(),
            &dir.path().join("group_be.db"),
            roster,
        ))
        .without_speaker()
        .start()
        .await
        .unwrap();
        let log = reopened
            .admin
            .read(&orchard, decision.event.seq, 100)
            .await
            .unwrap();
        let digests: Vec<_> = log
            .iter()
            .filter_map(senate_core::DigestPayload::of)
            .collect();
        assert_eq!(digests.len(), 1);
        assert_eq!(digests[0].through, answer.event.seq);
        assert_eq!(digests[0].points.len(), 1);
        assert_eq!(digests[0].points[0].refs, [decision.event.seq]);
        let brief = reopened.admin.brief(&orchard).await.unwrap();
        assert_eq!(brief.memory.len(), 1);
        let fact = &brief.memory[0];
        assert_eq!(fact.seq, point.seq);
        assert_eq!(fact.id, Some(point.id));
        assert_eq!(fact.by, Address::Speaker);
        assert_eq!(fact.text, "The committee approved the release");
        assert_eq!(fact.refs, [decision.event.seq]);
        reopened.shutdown().await.unwrap();
    }

    // --- GROUP D (External 1st + Built-in 2nd) & GROUP G (Personal Secretary Only) ---
    {
        let dir = tempfile::tempdir().unwrap();
        let roster = RosterConfig {
            speaker: Some("senator::alice".parse().unwrap()),
            secretaries: [
                // External codex-sec is 1st on Speaker's desk; Built-in secretary is 2nd!
                (
                    "alice".parse().unwrap(),
                    vec![ext_sec.clone(), clerk.clone()],
                ),
                // Group G: bob has a personal secretary NOT on Speaker's desk!
                ("bob".parse().unwrap(), vec![bob_sec.clone()]),
            ]
            .into_iter()
            .collect(),
            execution_proxies: Default::default(),
            principals: vec![
                Principal::new(Name::new("alice").unwrap()),
                Principal::new(Name::new("bob").unwrap()),
            ],
            agents: vec![
                SeatedAgent::new(ext_sec.clone(), Name::new("alice").unwrap()),
                SeatedAgent::new(bob_sec.clone(), Name::new("bob").unwrap()),
            ],
        };
        let brain = ScriptedBrain::new();
        let daemon = Assembly::new(base_senated_config(
            dir.path(),
            &dir.path().join("group_dg.db"),
            roster,
        ))
        .speaker(SpeakerConfig::new(dir.path()))
        .brain(brain)
        .start()
        .await
        .unwrap();
        assert_eq!(daemon.built_in_session(), Some(&clerk));
        let office = daemon.admin.office().unwrap();
        assert_eq!(office.desk, vec![ext_sec.clone(), clerk.clone()]);
        assert!(
            !office.desk.contains(&bob_sec),
            "Group G: personal secretary never inherits Speaker desk authority"
        );
        // Personal secretary bob_sec is denied Speaker intelligent task claims on orchard!
        let denied = client
            .post(format!("{}{}", daemon.base_url(), api::SECRETARY_WORK_PATH))
            .bearer_auth("bob-tok")
            .json(&SecretaryWorkRequest {
                actor: bob_sec.clone(),
                principal: Some("alice".parse().unwrap()),
                operation: SecretaryWorkOp::ListIntelligentTasks {
                    committee: Some(orchard.clone()),
                    kind: None,
                    include_closed: false,
                },
            })
            .send()
            .await
            .unwrap();
        assert_eq!(denied.status().as_u16(), 403);

        // Nor may non-Speaker non-Chair bob mint an IntelligentTaskGrant for bob_sec!
        let denied_grant = client
            .post(format!("{}{}", daemon.base_url(), api::SECRETARY_WORK_PATH))
            .bearer_auth("bob-tok")
            .json(&SecretaryWorkRequest {
                actor: "bob".parse().unwrap(),
                principal: None,
                operation: SecretaryWorkOp::SetIntelligentGrant {
                    worker: bob_sec,
                    grant: Some(senate_core::secretary_work::IntelligentTaskGrant {
                        kinds: [IntelligentTaskKind::BriefTop].into_iter().collect(),
                        committees: Some([orchard].into_iter().collect()),
                    }),
                },
            })
            .send()
            .await
            .unwrap();
        assert_eq!(denied_grant.status().as_u16(), 403);
        daemon.shutdown().await.unwrap();
    }
}

fn contention_roster(paused: usize) -> (RosterConfig, Vec<SenatorName>) {
    let mut agents = Vec::new();
    let mut secs = Vec::new();
    for i in 0..8 {
        let name: SenatorName = format!("sec-{i}").parse().unwrap();
        agents.push(SeatedAgent::new(name.clone(), Name::new("alice").unwrap()));
        secs.push(name);
    }
    for i in 0..paused {
        let sleep_seat: SenatorName = format!("hibernated-{i}").parse().unwrap();
        agents.push(SeatedAgent::new(sleep_seat, Name::new("alice").unwrap()));
    }
    let roster = RosterConfig {
        speaker: Some("senator::alice".parse().unwrap()),
        secretaries: [("alice".parse().unwrap(), secs.clone())]
            .into_iter()
            .collect(),
        execution_proxies: Default::default(),
        principals: vec![
            Principal::new(Name::new("alice").unwrap()),
            Principal::new(Name::new("bob").unwrap()),
        ],
        agents,
    };

    (roster, secs)
}

async fn memory_tasks(daemon: &senated::Senated) -> Vec<IntelligentTaskItem> {
    let mut tasks = daemon
        .admin
        .scan_due_memory_tasks(None, DigestTrigger::Quiet)
        .await
        .unwrap();
    sort_and_check_ids(&mut tasks);
    tasks
}

fn sort_and_check_ids(tasks: &mut [IntelligentTaskItem]) {
    tasks.sort_by(|a, b| a.id.cmp(&b.id));
    assert!(tasks.windows(2).all(|pair| pair[0].id != pair[1].id));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_claim_has_one_winner_and_survives_restart() {
    let client = reqwest::Client::new();
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("claims.db");
    let (roster, secs) = contention_roster(0);
    let start = || {
        Assembly::new(base_senated_config(dir.path(), &db_path, roster.clone()))
            .without_speaker()
            .start()
    };
    let daemon = start().await.unwrap();
    daemon
        .admin
        .append(NewEvent::new(
            CommitteeId::new("claims").unwrap(),
            Kind::Decision,
            Address::Senator("alice".parse().unwrap()),
            "Baseline charter",
        ))
        .await
        .unwrap();
    let mut expected = memory_tasks(&daemon).await;
    let digest = expected
        .iter_mut()
        .find(|t| t.kind == IntelligentTaskKind::MemoryDigest)
        .unwrap();
    assert_eq!(digest.state, IntelligentTaskState::Pending);
    let base_url = daemon.base_url();
    let task_id = digest.id.clone();
    let mut handles = Vec::new();
    let ready = Arc::new(tokio::sync::Barrier::new(secs.len()));
    for worker in &secs {
        let ready = ready.clone();
        let c = client.clone();
        let url = format!("{base_url}{}", api::SECRETARY_WORK_PATH);
        let w = worker.clone();
        let tid = task_id.clone();
        handles.push(tokio::spawn(async move {
            ready.wait().await;
            let response = c
                .post(url)
                .bearer_auth("alice-tok")
                .json(&SecretaryWorkRequest {
                    actor: w.clone(),
                    principal: Some("alice".parse().unwrap()),
                    operation: SecretaryWorkOp::ClaimIntelligentTask {
                        task: tid,
                        id: EventId::new(),
                        lease_secs: Some(60),
                    },
                })
                .send()
                .await
                .unwrap();
            (w, response)
        }));
    }
    let mut winners = 0;
    let mut conflicts = 0;
    for handle in handles {
        let (worker, response) = handle.await.unwrap();
        match response.status().as_u16() {
            200 => {
                let SecretaryWorkReply::IntelligentTaskSaved {
                    task,
                    duplicate: false,
                } = response.json().await.unwrap()
                else {
                    panic!("expected fresh claim")
                };
                assert_eq!(task.id, task_id);
                assert_eq!(task.state, IntelligentTaskState::Claimed);
                assert_eq!(task.claim.as_ref().unwrap().worker, worker);
                assert_eq!(task.attempts, 1);
                *digest = task;
                winners += 1;
            }
            409 => conflicts += 1,
            code => panic!("unexpected contention status {code}"),
        }
    }
    assert_eq!((winners, conflicts), (1, 7));
    assert_eq!(memory_tasks(&daemon).await, expected);
    daemon.shutdown().await.unwrap();
    let restarted = start().await.unwrap();
    assert_eq!(memory_tasks(&restarted).await, expected);
    restarted.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "SQLite scale measurements, run with --ignored --nocapture"]
async fn performance_and_scale_across_1_10_50_committees_large_log() {
    for committee_count in [1usize, 10, 50] {
        let client = reqwest::Client::new();
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join(format!("perf_{committee_count}.db"));
        let (roster, secs) = contention_roster(38);
        let t_start = Instant::now();
        let daemon = Assembly::new(base_senated_config(dir.path(), &db_path, roster.clone()))
            .without_speaker()
            .start()
            .await
            .unwrap();
        let startup_ms = t_start.elapsed().as_secs_f64() * 1000.0;

        for idx in 0..committee_count {
            let cid = CommitteeId::new(format!("c-{idx}")).unwrap();
            daemon
                .admin
                .append(NewEvent::new(
                    cid.clone(),
                    Kind::Decision,
                    Address::Senator("alice".parse().unwrap()),
                    format!("Baseline charter for {cid}"),
                ))
                .await
                .unwrap();
            if committee_count == 50 && idx == 0 {
                // Record 38 hibernated/paused heartbeats on c-0
                for h in 0..38 {
                    daemon
                        .admin
                        .record_heartbeat(
                            &cid,
                            Heartbeat {
                                dir: None,
                                branch: None,
                                hosted: Some(true),
                                paused: true,
                                agent: format!("hibernated-{h}").parse().unwrap(),
                                sessions: 0,
                                cursor: Seq(1),
                                left: false,
                            },
                        )
                        .await
                        .unwrap();
                }
                // Append 2,500 substantive history events on hotspot committee c-0
                for n in 0..2_500 {
                    let who = if n % 2 == 0 { &secs[0] } else { &secs[1] };
                    daemon
                        .admin
                        .append(NewEvent::new(
                            cid.clone(),
                            Kind::Answer,
                            Address::senator(who),
                            format!("Historical delivery record #{n}"),
                        ))
                        .await
                        .unwrap();
                }
            }
        }

        // Measure deterministic HTTP append + triage latency (100 samples per scale)
        let hot = CommitteeId::new("c-0").unwrap();
        let mut latencies_us = Vec::with_capacity(100);
        for n in 0..100 {
            let t0 = Instant::now();
            post_event_http(
                &client,
                &daemon.base_url(),
                "bob-tok",
                &NewEvent::new(
                    hot.clone(),
                    Kind::Question,
                    Address::Senator("bob".parse().unwrap()),
                    format!("Zero-wait deterministic question #{n}"),
                )
                .to(Address::senator(&secs[0])),
            )
            .await;
            latencies_us.push(t0.elapsed().as_micros() as u64);
        }
        latencies_us.sort_unstable();
        // Nearest ranks for 100 samples.
        let p50_us = latencies_us[49];
        let p95_us = latencies_us[94];
        let p99_us = latencies_us[98];

        // Measure bounded memory task discovery across all `committee_count` committees
        let t_scan = Instant::now();
        let mut due_tasks = daemon
            .admin
            .scan_due_memory_tasks(None, DigestTrigger::Quiet)
            .await
            .unwrap();
        let scan_ms = t_scan.elapsed().as_secs_f64() * 1000.0;
        sort_and_check_ids(&mut due_tasks);
        let before_count = due_tasks.len();
        assert_eq!(before_count, committee_count * 2);
        for idx in 0..committee_count {
            let cid = CommitteeId::new(format!("c-{idx}")).unwrap();
            let digest = due_tasks
                .iter()
                .find(|t| t.committee == cid && t.kind == IntelligentTaskKind::MemoryDigest)
                .unwrap();
            let batch_size = if committee_count == 50 && cid == hot {
                senate_core::memory::DIGEST_WINDOW
            } else {
                1
            };
            assert_eq!(digest.input_refs.len(), batch_size);
            assert!(
                due_tasks
                    .iter()
                    .any(|t| t.committee == cid && t.kind == IntelligentTaskKind::BriefTop)
            );
        }
        let sqlite_main_bytes = std::fs::metadata(&db_path).unwrap().len();
        drop(client);
        daemon.shutdown().await.unwrap();

        // Measure cold restart time on the populated SQLite DB!
        let t_restart = Instant::now();
        let restarted = Assembly::new(base_senated_config(dir.path(), &db_path, roster))
            .without_speaker()
            .start()
            .await
            .unwrap();
        let restart_ms = t_restart.elapsed().as_secs_f64() * 1000.0;

        assert_eq!(memory_tasks(&restarted).await, due_tasks);
        println!(
            "[PERF_METRICS] committees={committee_count} startup_ms={startup_ms:.2} p50_us={p50_us} p95_us={p95_us} p99_us={p99_us} scan_ms={scan_ms:.2} restart_ms={restart_ms:.2} sqlite_main_bytes={sqlite_main_bytes} due_tasks={before_count}"
        );

        restarted.shutdown().await.unwrap();
    }
}
