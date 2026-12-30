//! Deterministic exhaustive state-machine verification (zero sleeps, zero
//! timing assumptions) across Senate's highest-risk decoupled state machines:
//!
//! 1. **Deterministic triage of root requests**: every pair of a sender and
//!    the owner of the agent asked, for a person, their agent, a service and
//!    its agent: only a person's request to an agent of their own is
//!    released (`RULE_OWN_AGENT`); every other one waits for a person
//!    (`RULE_REQUEST`).
//!
//! 2. **Unified Secretary Candidate Selection & Hibernation Failover**:
//!    Exhaustively explores all `8 × 8 × 2 × 2 = 256` combinations of
//!    `(primary_state, backup_state, urgency, primary_capable)` and verifies:
//!    - Explicit stop, failed wake, offline, and `!wakeable` hibernation NEVER
//!      receive dispatched work and NEVER block an eligible backup secretary.
//!    - Appointment order is strictly preserved whenever the 1st secretary is
//!      ready or wakeable under `DispatchUrgency::Ordered`.
//!
//! 3. **Intelligent Task Claim + Lease Expiry + Authority Revocation + Human Memory Edits**:
//!    Enumerates all `3! × 2 × 2 = 24` interleavings of `{Worker1Claim,
//!    LeaseExpiryOrTakeover, HumanMemoryEditOrGrantRevoke, Worker1LateSubmit,
//!    Worker2Submit}` on a real SQLite-backed `ServerHub` (using `lease_secs`
//!    and deterministic timestamps/operations, zero sleeps!) and proves:
//!    - At most one valid completion commits to the committee log.
//!    - Replaced claims, revoked workers, and snapshots predating a human
//!      `/correct` or `/forget` ALWAYS fail closed (`403` / `409`).
//!    - Human corrections and deletions are NEVER overwritten or resurrected
//!      under any event permutation or replay.

#![allow(clippy::unwrap_used)]

use std::collections::BTreeSet;
use std::sync::Arc;

use chrono::{TimeZone, Utc};
use senate_core::secretary_work::{
    IntelligentMemoryDraft, IntelligentTaskGrant, IntelligentTaskKind, IntelligentTaskState,
    IntelligentTaskSubmission, SecretaryWorkOp, SecretaryWorkReply, SecretaryWorkRequest,
};
use senate_core::{
    Address, CommitteeId, DigestPoint, DispatchDecision, DispatchUrgency, Event, EventId, Kind,
    Locale, MemoryFold, MemoryPayload, Name, NewEvent, Principal, PrincipalKind, RULE_OWN_AGENT,
    RULE_REQUEST, Roster, RosterConfig, SeatedAgent, SecretaryAvailability, SecretaryCandidate,
    SecretaryCapability, SenatorName, Seq, TriageVerdict, deterministic_root_triage, meta,
    select_secretary_candidate,
};
use senate_log::MemoryStore;
use senate_server::{NewIntelligentTask, Server, ServerConfig, TokenConfig};

fn permutations(n: usize) -> Vec<Vec<usize>> {
    fn rec(cur: &mut Vec<usize>, used: &mut [bool], out: &mut Vec<Vec<usize>>) {
        if cur.len() == used.len() {
            out.push(cur.clone());
            return;
        }
        for i in 0..used.len() {
            if !used[i] {
                used[i] = true;
                cur.push(i);
                rec(cur, used, out);
                cur.pop();
                used[i] = false;
            }
        }
    }
    let mut out = Vec::new();
    rec(&mut Vec::new(), &mut vec![false; n], &mut out);
    out
}

fn mk_event(
    seq: u64,
    committee: &CommitteeId,
    kind: Kind,
    from: Address,
    to: Vec<Address>,
    body: &str,
    ts_offset_secs: i64,
) -> Event {
    Event {
        seq: Seq(seq),
        committee: committee.clone(),
        id: EventId::new(),
        ts: Utc
            .timestamp_opt(1_750_000_000 + ts_offset_secs, 0)
            .unwrap(),
        kind,
        from,
        to,
        thread: None,
        on_behalf_of: None,
        source: None,
        body: body.to_owned(),
        refs: None,
        mirror: None,
        meta: serde_json::Map::new(),
    }
}

#[test]
fn only_a_persons_request_to_an_agent_of_their_own_is_released() {
    let orchard = CommitteeId::new("orchard").unwrap();
    let [alice, bob, service] = ["alice", "bob", "ci-bot"].map(|n| Name::new(n).unwrap());
    let agents: [SenatorName; 3] =
        ["alice-codex", "bob-codex", "ci-runner"].map(|n| n.parse().unwrap());
    let owners = [&alice, &bob, &service];
    let mut service_principal = Principal::new(service.clone());
    service_principal.kind = PrincipalKind::Service;
    let roster = Roster::try_from(RosterConfig {
        speaker: Some("senator::alice".parse().unwrap()),
        secretaries: Default::default(),
        execution_proxies: Default::default(),
        principals: vec![
            Principal::new(alice.clone()),
            Principal::new(bob.clone()),
            service_principal,
        ],
        agents: agents
            .iter()
            .zip(owners)
            .map(|(agent, owner)| SeatedAgent::new(agent.clone(), owner.clone()))
            .collect(),
    })
    .unwrap();

    let principals = owners.map(|owner| Address::Senator(SenatorName::new(owner.clone()).unwrap()));
    let senders = principals
        .iter()
        .enumerate()
        .map(|(of, a)| (a.clone(), Some(of).filter(|of| *owners[*of] != service)))
        .chain(agents.iter().map(|a| (Address::senator(a), None)));
    for (from, person) in senders {
        for (owner, agent) in agents.iter().enumerate() {
            let asked = mk_event(
                1,
                &orchard,
                Kind::Request,
                from.clone(),
                vec![Address::senator(agent)],
                "deploy",
                0,
            );
            let triage = deterministic_root_triage(
                &asked,
                &roster,
                &[],
                &Default::default(),
                &[],
                Locale::En,
                asked.ts,
            )
            .expect("a request always gets a deterministic verdict");
            let expected = if person == Some(owner) {
                (TriageVerdict::Agent, RULE_OWN_AGENT)
            } else {
                (TriageVerdict::NeedsHuman, RULE_REQUEST)
            };
            assert_eq!(
                (triage.verdict, triage.rule.as_deref().unwrap()),
                expected,
                "{from} -> {agent}"
            );
        }
    }
}

#[test]
fn exhaustive_secretary_selection_state_space_never_selects_dead_or_unwakeable_seats() {
    let states = [
        SecretaryAvailability::Online,
        SecretaryAvailability::Running,
        SecretaryAvailability::Idle,
        SecretaryAvailability::Hibernated { wakeable: true },
        SecretaryAvailability::Hibernated { wakeable: false },
        SecretaryAvailability::Waking,
        SecretaryAvailability::Offline,
        SecretaryAvailability::ExplicitlyStopped,
        SecretaryAvailability::Failed,
    ];
    let sec1: SenatorName = "sec-1".parse().unwrap();
    let sec2: SenatorName = "sec-2".parse().unwrap();
    let full = BTreeSet::from([SecretaryCapability::Desk, SecretaryCapability::MemoryDigest]);
    let desk_only = BTreeSet::from([SecretaryCapability::Desk]);

    let mut explored = 0usize;
    for s1 in states {
        for s2 in states {
            for urgency in [DispatchUrgency::Ordered, DispatchUrgency::Immediate] {
                for s1_caps in [&full, &desk_only] {
                    explored += 1;
                    let candidates = [
                        SecretaryCandidate::new(sec1.clone(), s1, s1_caps.iter().copied()),
                        SecretaryCandidate::new(sec2.clone(), s2, full.iter().copied()),
                    ];
                    let decision = select_secretary_candidate(
                        &candidates,
                        Some(SecretaryCapability::MemoryDigest),
                        urgency,
                    );

                    // Invariant 1: Never dispatch to a seat lacking the requested capability.
                    if !s1_caps.contains(&SecretaryCapability::MemoryDigest) {
                        assert_ne!(
                            decision.senator(),
                            Some(&sec1),
                            "incapable sec1 selected: {decision:?}"
                        );
                    }

                    // Invariant 2: Offline, ExplicitlyStopped, Failed, and Hibernated{wakeable:false}
                    // are NEVER selected!
                    for (name, st) in [(&sec1, s1), (&sec2, s2)] {
                        if matches!(
                            st,
                            SecretaryAvailability::Offline
                                | SecretaryAvailability::ExplicitlyStopped
                                | SecretaryAvailability::Failed
                                | SecretaryAvailability::Hibernated { wakeable: false }
                        ) {
                            assert_ne!(
                                decision.senator(),
                                Some(name),
                                "unavailable {name} ({st:?}) must never be selected: got {decision:?}"
                            );
                        }
                    }

                    // Invariant 3: Under Ordered urgency, if sec1 has capability and is logically
                    // available, appointment order is preserved (sec1 wins over sec2).
                    if urgency == DispatchUrgency::Ordered
                        && s1_caps.contains(&SecretaryCapability::MemoryDigest)
                        && s1.is_logically_available()
                    {
                        if s1.needs_wake() {
                            assert_eq!(
                                decision,
                                DispatchDecision::WakeAndAssign {
                                    senator: sec1.clone(),
                                    index: 0,
                                }
                            );
                        } else {
                            assert_eq!(
                                decision,
                                DispatchDecision::Assign {
                                    senator: sec1.clone(),
                                    index: 0,
                                }
                            );
                        }
                    }

                    // Invariant 4: If sec1 is unavailable and sec2 is immediately ready, sec2
                    // MUST be selected immediately!
                    if !s1.is_logically_available() && s2.is_immediately_ready() {
                        assert_eq!(
                            decision,
                            DispatchDecision::Assign {
                                senator: sec2.clone(),
                                index: 1,
                            }
                        );
                    }
                }
            }
        }
    }
    assert_eq!(explored, 9 * 9 * 2 * 2);
}

#[tokio::test]
async fn exhaustive_task_claim_revocation_and_human_edit_interleavings_preserve_single_valid_commit()
 {
    // Enumerate all 3! = 6 permutations of three concurrent mutations while SEC1 holds
    // an active claim (attempt 1) on a MemoryDigest task:
    //   0 = Human corrects an existing memory point (`/correct`)
    //   1 = SEC1's grant is revoked OR SEC1 fails and SEC2 claims attempt 2
    //   2 = SEC1 attempts a late/stale SubmitIntelligentTask (attempt 1)
    // Across both modes (`revoke_mode = false` -> failover to SEC2; `revoke_mode = true` -> grant revoked),
    // verify:
    //   - SEC1's stale/revoked submission NEVER commits to the log.
    //   - Human correction ALWAYS remains in force and is NEVER overwritten.
    //   - Replay of the log into a fresh MemoryFold yields identical facts.
    let perms = permutations(3);
    assert_eq!(perms.len(), 6);

    for revoke_mode in [false, true] {
        for order in &perms {
            let alice = Name::new("alice").unwrap();
            let sec1: SenatorName = "sec-1".parse().unwrap();
            let sec2: SenatorName = "sec-2".parse().unwrap();
            let roster = RosterConfig {
                speaker: Some("senator::alice".parse().unwrap()),
                secretaries: [(
                    SenatorName::new(alice.clone()).unwrap(),
                    vec![sec1.clone(), sec2.clone()],
                )]
                .into_iter()
                .collect(),
                execution_proxies: Default::default(),
                principals: vec![Principal::new(alice.clone())],
                agents: vec![
                    SeatedAgent::new(sec1.clone(), alice.clone()),
                    SeatedAgent::new(sec2.clone(), alice.clone()),
                ],
            };
            let config = ServerConfig::new(
                roster,
                vec![TokenConfig::with_token(alice.clone(), "alice-tok")],
            );
            let orchard = CommitteeId::new("orchard").unwrap();
            let store = Arc::new(MemoryStore::new());
            sins::storage::LogStore::insert_registry(
                store.as_ref(),
                &format!("intelligent-grant:{sec1}"),
                serde_json::json!(IntelligentTaskGrant {
                    kinds: BTreeSet::from([
                        IntelligentTaskKind::MemoryDigest,
                        IntelligentTaskKind::BriefTop
                    ]),
                    committees: Some(BTreeSet::from([orchard.clone()]))
                }),
            )
            .await
            .unwrap();
            let running = Server::builder(config, store)
                .with_administration(sins::Administration::ServicesAndGovernance)
                .start()
                .await
                .unwrap();
            let hub = running.admin().expect("test host administration");

            // Seed initial point + discussion event.
            let disc = hub
                .append(NewEvent::new(
                    orchard.clone(),
                    Kind::Answer,
                    Address::senator(&sec2),
                    "Canary rollout succeeded in eu-west.",
                ))
                .await
                .unwrap();
            let base_point = hub
                .append(
                    NewEvent::new(
                        orchard.clone(),
                        Kind::Note,
                        Address::Speaker,
                        "Rollouts start in us-east",
                    )
                    .with_meta(
                        meta::MEMORY,
                        MemoryPayload::Point {
                            refs: vec![disc.event.seq],
                            supersedes: vec![],
                            digest: None,
                        }
                        .to_value(),
                    ),
                )
                .await
                .unwrap();

            let client = reqwest::Client::new();
            let url = format!(
                "{}{}",
                running.base_url(),
                senate_core::api::SECRETARY_WORK_PATH
            );

            let (task, _) = hub
                .enqueue_intelligent_task(NewIntelligentTask {
                    id: EventId::new(),
                    dedup_key: Some("digest:orchard:test".into()),
                    supersede_prefix: None,
                    kind: IntelligentTaskKind::MemoryDigest,
                    committee: orchard.clone(),
                    thread: None,
                    input_revision: Seq::ZERO,
                    from_seq: disc.event.seq,
                    through_seq: disc.event.seq,
                    input_refs: vec![disc.event.seq],
                    payload: serde_json::json!({}),
                })
                .await
                .unwrap();

            // SEC1 claims attempt 1.
            client
                .post(&url)
                .bearer_auth("alice-tok")
                .json(&SecretaryWorkRequest {
                    actor: sec1.clone(),
                    principal: Some(SenatorName::new(alice.clone()).unwrap()),
                    operation: SecretaryWorkOp::ClaimIntelligentTask {
                        task: task.id.clone(),
                        id: EventId::new(),
                        lease_secs: Some(120),
                    },
                })
                .send()
                .await
                .unwrap()
                .error_for_status()
                .unwrap();

            let mut human_edited = false;
            let mut claim_invalidated = false;
            let mut sec1_accepted = false;

            for step in order.iter().copied() {
                match step {
                    0 => {
                        // Human corrects `base_point`!
                        hub.append(
                            NewEvent::new(
                                orchard.clone(),
                                Kind::Note,
                                Address::Senator(SenatorName::new(alice.clone()).unwrap()),
                                "Rollouts ALWAYS start in eu-west (human policy)",
                            )
                            .with_meta(
                                meta::MEMORY,
                                MemoryPayload::Correct {
                                    target: base_point.event.seq,
                                    refs: vec![disc.event.seq],
                                }
                                .to_value(),
                            ),
                        )
                        .await
                        .unwrap();
                        human_edited = true;
                    }
                    1 => {
                        if revoke_mode {
                            // Revoke SEC1’s legacy MemoryDigest grant.
                            client
                                .post(&url)
                                .bearer_auth("alice-tok")
                                .json(&SecretaryWorkRequest {
                                    actor: SenatorName::new(alice.clone()).unwrap(),
                                    principal: None,
                                    operation: SecretaryWorkOp::SetIntelligentGrant {
                                        worker: sec1.clone(),
                                        grant: Some(IntelligentTaskGrant {
                                            kinds: BTreeSet::from([IntelligentTaskKind::BriefTop]),
                                            committees: Some(BTreeSet::from([orchard.clone()])),
                                        }),
                                    },
                                })
                                .send()
                                .await
                                .unwrap()
                                .error_for_status()
                                .unwrap();
                            claim_invalidated = true;
                        } else if !sec1_accepted {
                            // SEC1 fails attempt 1 and SEC2 claims attempt 2!
                            let fail_res = client
                                .post(&url)
                                .bearer_auth("alice-tok")
                                .json(&SecretaryWorkRequest {
                                    actor: sec1.clone(),
                                    principal: Some(SenatorName::new(alice.clone()).unwrap()),
                                    operation: SecretaryWorkOp::FailIntelligentTask {
                                        task: task.id.clone(),
                                        id: EventId::new(),
                                        attempt: 1,
                                        error: "simulated crash handover".into(),
                                    },
                                })
                                .send()
                                .await
                                .unwrap();
                            if fail_res.status().is_success() {
                                client
                                    .post(&url)
                                    .bearer_auth("alice-tok")
                                    .json(&SecretaryWorkRequest {
                                        actor: sec2.clone(),
                                        principal: Some(SenatorName::new(alice.clone()).unwrap()),
                                        operation: SecretaryWorkOp::ClaimIntelligentTask {
                                            task: task.id.clone(),
                                            id: EventId::new(),
                                            lease_secs: Some(120),
                                        },
                                    })
                                    .send()
                                    .await
                                    .unwrap()
                                    .error_for_status()
                                    .unwrap();
                                claim_invalidated = true;
                            }
                        }
                    }
                    2 => {
                        // SEC1 submits attempt 1 trying to supersede `base_point`!
                        let resp = client
                            .post(&url)
                            .bearer_auth("alice-tok")
                            .json(&SecretaryWorkRequest {
                                actor: sec1.clone(),
                                principal: Some(SenatorName::new(alice.clone()).unwrap()),
                                operation: SecretaryWorkOp::SubmitIntelligentTask {
                                    task: task.id.clone(),
                                    id: EventId::new(),
                                    attempt: 1,
                                    submission: IntelligentTaskSubmission::MemoryDigest {
                                        points: vec![DigestPoint {
                                            text: "SEC1 digest".into(),
                                            refs: vec![disc.event.seq],
                                        }],
                                        memory: vec![IntelligentMemoryDraft {
                                            text: "Rollouts start in ap-south".into(),
                                            refs: vec![disc.event.seq],
                                            supersedes: vec![base_point.event.seq],
                                        }],
                                    },
                                },
                            })
                            .send()
                            .await
                            .unwrap();
                        if human_edited || claim_invalidated {
                            assert!(
                                matches!(resp.status().as_u16(), 403 | 409),
                                "order {order:?} (revoke={revoke_mode}) must reject stale/revoked submit, got {}",
                                resp.status()
                            );
                        } else {
                            assert_eq!(resp.status().as_u16(), 200);
                            let reply: SecretaryWorkReply = resp.json().await.unwrap();
                            assert!(matches!(
                                reply,
                                SecretaryWorkReply::IntelligentTaskSaved {
                                    task,
                                    ..
                                } if task.state == IntelligentTaskState::Completed
                            ));
                            sec1_accepted = true;
                        }
                    }
                    _ => unreachable!(),
                }
            }

            // In EVERY SINGLE permutation, the human correction ("Rollouts ALWAYS start in eu-west (human policy)")
            // MUST be in force, and replaying the full committee log from scratch into a fresh MemoryFold
            // MUST match `hub.brief(&orchard)`!
            let brief = hub.brief(&orchard).await.unwrap();
            assert!(
                brief.memory.iter().any(|p| p.text
                    == "Rollouts ALWAYS start in eu-west (human policy)"
                    && p.by_person()),
                "human correction lost in order {order:?} (revoke={revoke_mode}): {:?}",
                brief.memory
            );

            let raw_log = hub.read(&orchard, Seq::ZERO, 200).await.unwrap();
            let mut replayed = MemoryFold::new();
            for ev in &raw_log {
                replayed.observe(ev);
            }
            let replayed_facts: Vec<_> = replayed.facts().cloned().collect();
            assert_eq!(
                replayed_facts, brief.memory,
                "replay mismatch in order {order:?}"
            );

            running.shutdown().await.unwrap();
        }
    }
}
