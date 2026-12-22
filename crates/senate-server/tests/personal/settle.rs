//! When a dispatched request may start, and what a refusal means, at each
//! point where the chair, the grant or the control plane can change.
use super::*;
use tokio::sync::Notify;

/// Holds the store once at a named point until the test lets go.
#[derive(Default)]
pub(super) struct Pause {
    point: std::sync::Mutex<Option<String>>,
    reached: Notify,
    resume: Notify,
}

impl Pause {
    fn arm(&self, point: &str) {
        *self.point.lock().unwrap() = Some(point.to_owned());
    }

    pub(super) async fn at(&self, point: &str) {
        let hit = self.point.lock().unwrap().take_if(|p| p == point);
        if hit.is_some() {
            self.reached.notify_one();
            self.resume.notified().await;
        }
    }
}

/// Arms the next pause only once the host check runs, so that nothing
/// earlier in the dispatch takes it.
struct Arm(Arc<Faulty>, &'static str);

#[async_trait::async_trait]
impl DispatchCheck for Arm {
    async fn before_send(&self, _: &SecretaryGrant) -> Result<(), PersonalError> {
        self.0.pause.arm(self.1);
        self.0.pause.at("check").await;
        Ok(())
    }
}

/// `None` while the control plane asks the caller to hold and ask again.
async fn permit(rig: &Rig, committee: &CommitteeId, root: Seq) -> Option<bool> {
    let url = format!(
        "{}{}",
        rig.running.base_url(),
        senate_core::api::delegation_path(committee, root)
    );
    let request = reqwest::Client::new().get(url).build().unwrap();
    let bridge = rig.running.local_bridge.clone().unwrap();
    let reply = bridge.send(request).await.unwrap();
    if reply.status().as_u16() == 503 {
        return None;
    }
    assert!(reply.status().is_success());
    Some(!reply.json::<serde_json::Value>().await.unwrap().is_null())
}

async fn round_trip(rig: &Rig, committee: &CommitteeId) {
    for agent in ["deputy", "lead"] {
        rig.chair(committee, agent).await;
    }
}

#[tokio::test]
async fn a_chair_round_trip_during_a_dispatch_never_leaves_a_request_that_can_start() {
    // Before the last scan nothing is sent. After it, a request can still
    // reach the log, and is ended before anyone may start it.
    for (point, sent) in [("check", 0), ("kernel", 1), ("settle", 1)] {
        let rig = open(Arc::new(MemoryStore::new()), on()).await;
        rig.prepare().await;
        let grant = line("alpha", 2, 1);
        let alpha = &grant.committee;
        rig.desk.issue(batch([grant.clone()])).await.unwrap();
        let me = path(SECRETARY);
        let send = rig.desk.dispatch(
            &me,
            intent(&grant, "first"),
            Arc::new(Arm(rig.store.clone(), point)),
        );
        let change = async {
            rig.store.pause.reached.notified().await;
            for root in rig.roots(alpha).await {
                assert_eq!(permit(&rig, alpha, root.seq).await, None, "{point}");
            }
            round_trip(&rig, alpha).await;
            rig.store.pause.resume.notify_one();
        };
        let (result, ()) = tokio::join!(send, change);
        let roots = rig.roots(alpha).await;
        assert_eq!(roots.len(), sent, "{point}: {result:?}");
        match result {
            Err(PersonalError::Refused(_)) => assert_eq!(sent, 0, "{point}"),
            Ok(receipt) => {
                assert_eq!(receipt.root, roots[0].seq, "{point}");
                assert!(receipt.ended, "{point}");
                assert_eq!(permit(&rig, alpha, receipt.root).await, Some(false));
            }
            other => panic!("{point}: {other:?}"),
        }
        let more = rig
            .desk
            .dispatch(&me, intent(&grant, "second"), Arc::new(Allow))
            .await;
        assert!(matches!(more, Err(PersonalError::Refused(_))), "{point}");
        assert_eq!(rig.roots(alpha).await.len(), sent, "{point}");
    }
}

#[tokio::test]
async fn a_request_whose_reply_was_lost_starts_only_after_its_operation_settles() {
    for changed in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let url = format!("sqlite:{}", dir.path().join("log.db").display());
        let grant = line("alpha", 2, 1);
        let alpha = &grant.committee;
        let me = path(SECRETARY);
        let lost = intent(&grant, "review");
        {
            let rig = open(sins::storage::connect(&url).await.unwrap(), on()).await;
            rig.prepare().await;
            rig.desk.issue(batch([grant.clone()])).await.unwrap();
            rig.store.replies.store(true, Ordering::SeqCst);
            let check = Arc::new(Arm(rig.store.clone(), "kernel"));
            let send = rig.desk.dispatch(&me, lost.clone(), check);
            let change = async {
                rig.store.pause.reached.notified().await;
                if changed {
                    round_trip(&rig, alpha).await;
                }
                rig.store.pause.resume.notify_one();
            };
            let (result, ()) = tokio::join!(send, change);
            assert!(matches!(result, Err(PersonalError::Unknown(_))));
            let root = rig.roots(alpha).await[0].seq;
            assert_eq!(permit(&rig, alpha, root).await, None);
            rig.running.shutdown().await.unwrap();
            rig.store.inner.close().await.unwrap();
        }
        let rig = open(sins::storage::connect(&url).await.unwrap(), on()).await;
        let root = rig.roots(alpha).await[0].seq;
        assert_eq!(permit(&rig, alpha, root).await, None);
        // The secretary sees which operation it has to repeat.
        let known = rig.desk.dispatched().await.unwrap();
        assert_eq!(
            (&known[0].operation, known[0].root),
            (&lost.operation, None)
        );
        let settled = rig
            .desk
            .dispatch(&me, lost.clone(), Arc::new(Allow))
            .await
            .unwrap();
        assert_eq!((settled.root, settled.ended), (root, changed));
        assert_eq!(permit(&rig, alpha, root).await, Some(!changed));
        assert_eq!(rig.roots(alpha).await.len(), 1);
    }
}

#[tokio::test]
async fn a_settled_desk_adds_no_lookup_to_permits() {
    let rig = open(Arc::new(MemoryStore::new()), on()).await;
    rig.prepare().await;
    let grant = line("alpha", 1, 1);
    rig.desk.issue(batch([grant.clone()])).await.unwrap();
    let sent = rig
        .desk
        .dispatch(&path(SECRETARY), intent(&grant, "review"), Arc::new(Allow))
        .await
        .unwrap();
    // Checking a permit against the records starts with this read.
    let before = rig.store.by_id.load(Ordering::SeqCst);
    assert_eq!(permit(&rig, &grant.committee, sent.root).await, Some(true));
    assert_eq!(rig.store.by_id.load(Ordering::SeqCst), before);
}

/// Leaves the first attempt in the committee's writer, past the hub's limit.
async fn stall(rig: &Rig, request: &DispatchIntent) {
    rig.store.pause.arm("append");
    let timeout = rig
        .desk
        .dispatch(&path(SECRETARY), request.clone(), Arc::new(Allow))
        .await;
    assert!(
        matches!(&timeout, Err(PersonalError::Unknown(why)) if why.contains("timed out")),
        "{timeout:?}"
    );
    rig.store.pause.reached.notified().await;
}

#[tokio::test(start_paused = true)]
async fn a_late_write_then_a_dismissal_is_not_reported_as_refused() {
    let rig = open(Arc::new(MemoryStore::new()), on()).await;
    rig.prepare().await;
    let grant = line("alpha", 1, 0);
    rig.desk.issue(batch([grant.clone()])).await.unwrap();
    let request = intent(&grant, "review");
    stall(&rig, &request).await;
    assert!(rig.roots(&grant.committee).await.is_empty());
    // The repeat reads an empty log. Then the first attempt is written, and
    // the secretary dismissed, before the repeat reaches the kernel.
    let me = path(SECRETARY);
    let check = Arc::new(Arm(rig.store.clone(), "check"));
    let (outcome, ()) = tokio::join!(rig.desk.dispatch(&me, request, check), async {
        rig.store.pause.reached.notified().await;
        rig.store.pause.resume.notify_one();
        rig.appoint(false).await;
        rig.store.pause.resume.notify_one();
    });
    let roots = rig.roots(&grant.committee).await;
    assert_eq!(roots.len(), 1);
    assert_eq!(outcome.unwrap().root, roots[0].seq);
}

#[tokio::test(start_paused = true)]
async fn an_expired_grant_with_a_late_write_cannot_yield_a_second_request() {
    let rig = open(Arc::new(MemoryStore::new()), on()).await;
    rig.prepare().await;
    let [first, second] = [line("alpha", 1, 0), line("alpha", 1, 0)];
    for grant in [&first, &second] {
        rig.desk.issue(batch([grant.clone()])).await.unwrap();
    }
    let lost = intent(&first, "review");
    stall(&rig, &lost).await;
    *rig.store.expired_grant.lock().unwrap() = Some(first.id.clone());
    let moved = DispatchIntent {
        operation: EventId::new(),
        grant: second.id.clone(),
        ..lost.clone()
    };
    let me = path(SECRETARY);
    let release = async {
        // Let the second send reach the point where it asks the log.
        for _ in 0..100 {
            tokio::task::yield_now().await;
        }
        rig.store.pause.resume.notify_one();
    };
    let (result, ()) = tokio::join!(rig.desk.dispatch(&me, moved, Arc::new(Allow)), release);
    assert_eq!(rig.roots(&first.committee).await.len(), 1, "{result:?}");
    assert!(
        matches!(&result, Err(PersonalError::Conflict(why)) if why.contains(&lost.operation.to_string())),
        "{result:?}"
    );
}

async fn over_http(running: &Running, committee: &CommitteeId, seq: Seq) -> bool {
    let path = senate_core::api::delegation_path(committee, seq);
    let reply = reqwest::Client::new()
        .get(format!("{}{path}", running.base_url()))
        .bearer_auth(ALICE)
        .send()
        .await
        .unwrap();
    assert!(reply.status().is_success());
    !reply.json::<serde_json::Value>().await.unwrap().is_null()
}

/// Bob's request to the lead, approved by Alice in person.
async fn approved(running: &Running, committee: &CommitteeId) -> Seq {
    use senate_core::api::{self, ThreadOperation};
    let post = async |event: NewEvent, token| {
        let path = api::events_path(committee);
        let request = reqwest::Client::new()
            .post(format!("{}{path}", running.base_url()))
            .bearer_auth(token)
            .json(&event);
        let reply = request.send().await.unwrap().error_for_status().unwrap();
        reply.json::<api::AppendResponse>().await.unwrap().event.seq
    };
    let ask = NewEvent::new(
        committee.clone(),
        Kind::Request,
        agent_addr("requester"),
        "review",
    );
    let root = post(ask.to(agent_addr("lead")), BOB).await;
    let approve = ThreadOperation::Authorize { refuse: false }.append_command(
        committee.clone(),
        person_addr("alice"),
        root,
        EventId::new(),
    );
    post(approve, ALICE).await
}

#[tokio::test]
async fn an_ordinary_permit_costs_a_lookup_only_where_personal_work_was_sent() {
    let dir = tempfile::tempdir().unwrap();
    let url = format!("sqlite:{}", dir.path().join("log.db").display());
    let rig = open(sins::storage::connect(&url).await.unwrap(), on()).await;
    rig.prepare().await;
    let [alpha, beta] = ["alpha", "beta"].map(at);
    let grant = line("alpha", 1, 1);
    rig.desk.issue(batch([grant.clone()])).await.unwrap();
    let sent = rig
        .desk
        .dispatch(&path(SECRETARY), intent(&grant, "review"), Arc::new(Allow))
        .await
        .unwrap();
    for (committee, lookups) in [(&alpha, 1), (&beta, 0)] {
        let decision = approved(&rig.running, committee).await;
        let before = rig.store.by_id.load(Ordering::SeqCst);
        assert!(over_http(&rig.running, committee, decision).await);
        let spent = rig.store.by_id.load(Ordering::SeqCst) - before;
        assert_eq!(spent, lookups, "{committee}");
    }
    assert!(!over_http(&rig.running, &alpha, sent.root).await);
    rig.running.shutdown().await.unwrap();
    rig.store.inner.close().await.unwrap();

    // The same log on a server that has no desk still lets none out.
    let mut roster = roster();
    roster.agents = AGENTS.map(|a| seated(a, "alice")).into();
    let store = sins::storage::connect(&url).await.unwrap();
    let running = Server::builder(ServerConfig::new(roster, tokens()), store)
        .start()
        .await
        .unwrap();
    assert!(!over_http(&running, &alpha, sent.root).await);
}

#[tokio::test]
async fn chair_round_trip_at_persistence_boundaries() {
    let mut early = vec![];
    for point in [
        "batch",
        "line",
        "reserved",
        "issued",
        "check",
        "operation",
        "appended",
        "root",
    ] {
        let rig = open(Arc::new(MemoryStore::new()), on()).await;
        rig.prepare().await;
        let grant = line("alpha", 2, 0);
        let mut b = batch([grant.clone()]);
        b.seen.insert(
            grant.committee.clone(),
            rig.desk.position(&grant.committee).await.unwrap(),
        );
        rig.store.pause.arm(point);
        let change = async {
            rig.store.pause.reached.notified().await;
            for name in ["deputy", "lead"] {
                rig.chair(&grant.committee, name).await;
            }
            rig.store.pause.resume.notify_one();
        };
        struct Check(Arc<Faulty>);
        #[async_trait::async_trait]
        impl DispatchCheck for Check {
            async fn before_send(&self, _: &SecretaryGrant) -> Result<(), PersonalError> {
                self.0.pause.at("check").await;
                Ok(())
            }
        }
        let send = async {
            let issued = rig.desk.issue(b).await.unwrap();
            rig.store.pause.at("issued").await;
            let result = rig
                .desk
                .dispatch(
                    &path(SECRETARY),
                    intent(&grant, "first"),
                    Arc::new(Check(rig.store.clone())),
                )
                .await;
            eprintln!(
                "{point}: {:?} {:?} {result:?}",
                issued.lines[0].line, issued.lines[0].standing
            );
            if matches!(point, "appended" | "root") {
                let sent = result.unwrap();
                assert_eq!(permit(&rig, &grant.committee, sent.root).await, Some(false));
                assert_eq!(rig.roots(&grant.committee).await.len(), 1);
            } else {
                assert!(
                    matches!(result, Err(PersonalError::Refused(_))),
                    "{point}: {result:?}"
                );
            }
        };
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            tokio::join!(send, change);
        })
        .await
        .expect(point);
        let roots = rig.roots(&grant.committee).await;
        eprintln!("{point}: {} roots", roots.len());
        if !matches!(point, "appended" | "root") && !roots.is_empty() {
            early.push(point);
        }
        for root in &roots {
            assert!(!rig.live(&grant.committee, root.seq).await, "{point}");
        }
        assert!(
            matches!(
                rig.desk
                    .dispatch(&path(SECRETARY), intent(&grant, "second"), Arc::new(Allow))
                    .await,
                Err(PersonalError::Refused(_))
            ),
            "{point}"
        );
        assert_eq!(rig.roots(&grant.committee).await.len(), roots.len());
    }
    assert!(
        early.is_empty(),
        "root appended after completed chair round trip at {early:?}"
    );
}

#[tokio::test]
async fn prior_candidate_receipts_are_unsupported() {
    let dir = tempfile::tempdir().unwrap();
    let url = format!("sqlite:{}", dir.path().join("old.db").display());
    let rig = open(sins::storage::connect(&url).await.unwrap(), on()).await;
    rig.prepare().await;
    let b = batch([line("alpha", 1, 0)]);
    rig.desk.issue(b.clone()).await.unwrap();
    // 464c29c7 persisted exactly these three batch fields.
    let mut old = serde_json::to_value(&b).unwrap();
    old.as_object_mut().unwrap().remove("seen").unwrap();
    rig.store
        .put_registry(&format!("senate-personal:v1:batch:{}", b.id), Some(old))
        .await
        .unwrap();
    rig.running.shutdown().await.unwrap();
    rig.store.inner.close().await.unwrap();
    let next = open(sins::storage::connect(&url).await.unwrap(), on()).await;
    assert!(matches!(
        next.desk.receipts().await,
        Err(PersonalError::Unknown(_))
    ));
}

#[tokio::test]
async fn reminder_can_repeat_after_failed_ack_and_restart() {
    let dir = tempfile::tempdir().unwrap();
    let url = format!("sqlite:{}", dir.path().join("ack.db").display());
    let rig = open(sins::storage::connect(&url).await.unwrap(), on()).await;
    rig.prepare().await;
    let g = line("alpha", 1, 0);
    let agents = [path(SECRETARY)];
    rig.desk.issue(batch([g.clone()])).await.unwrap();
    let sent = rig
        .desk
        .dispatch(&agents[0], intent(&g, "review"), Arc::new(Allow))
        .await
        .unwrap();
    rig.running
        .admin()
        .unwrap()
        .append(
            NewEvent::new(g.committee, Kind::Answer, agent_addr("lead"), "private")
                .in_thread(sent.root),
        )
        .await
        .unwrap();
    let first = rig.desk.replies(&agents).await.unwrap().remove(0);
    let delivered = rig.desk.claim_reply(&first, None).await.unwrap().unwrap();
    // The transport accepted the reminder, but the store rejected the ack.
    rig.store.refuse_ack.store(true, Ordering::SeqCst);
    assert!(delivered.acknowledge().await.is_err());
    rig.running.shutdown().await.unwrap();
    rig.store.inner.close().await.unwrap();
    let next = open(sins::storage::connect(&url).await.unwrap(), on()).await;
    let pending = next.desk.replies(&agents).await.unwrap();
    assert!(pending.contains(&first));
    assert!(next.desk.claim_reply(&first, None).await.unwrap().is_some());
}

#[tokio::test]
async fn automatic_successor_then_original_chair_after_restart() {
    use senate_core::api;
    let dir = tempfile::tempdir().unwrap();
    let url = format!("sqlite:{}", dir.path().join("auto.db").display());
    let rig = open(sins::storage::connect(&url).await.unwrap(), on()).await;
    rig.prepare().await;
    let grants = [line("alpha", 2, 0), line("beta", 2, 0)];
    rig.desk.issue(batch(grants.clone())).await.unwrap();
    let me = path(SECRETARY);
    rig.desk
        .dispatch(&me, intent(&grants[0], "before"), Arc::new(Allow))
        .await
        .unwrap();
    let bridge = rig.running.local_bridge.clone().unwrap();
    let client = reqwest::Client::new();
    for grant in &grants {
        let c = &grant.committee;
        let send = |r: reqwest::RequestBuilder| bridge.send(r.build().unwrap());
        let seat = |action: &str| {
            client
                .put(format!(
                    "{}{}",
                    rig.running.base_url(),
                    api::committee_seat_path(c)
                ))
                .json(&serde_json::json!({"id":EventId::new(),"action":action,"senator":"lead"}))
        };
        send(seat("unseat"))
            .await
            .unwrap()
            .error_for_status()
            .unwrap();
        let info: api::ChairInfo =
            send(client.get(format!("{}{}", rig.running.base_url(), api::chair_path(c))))
                .await
                .unwrap()
                .json()
                .await
                .unwrap();
        eprintln!("successor {info:?}");
        assert!(info.chair.is_some_and(|chair| chair != grant.chair));
        send(seat("join"))
            .await
            .unwrap()
            .error_for_status()
            .unwrap();
        rig.chair(c, "lead").await;
    }
    drop(bridge);
    rig.running.shutdown().await.unwrap();
    rig.store.inner.close().await.unwrap();
    let next = open(sins::storage::connect(&url).await.unwrap(), on()).await;
    for grant in &grants {
        assert!(matches!(
            next.desk
                .dispatch(&me, intent(grant, "after"), Arc::new(Allow))
                .await,
            Err(PersonalError::Refused(_))
        ));
    }
    assert_eq!(next.roots(&at("alpha")).await.len(), 1);
    assert!(next.roots(&at("beta")).await.is_empty());
}

#[tokio::test]
async fn settled_replay_reports_chair_turnover() {
    let rig = open(Arc::new(MemoryStore::new()), on()).await;
    rig.prepare().await;
    let grant = line("alpha", 2, 0);
    let alpha = &grant.committee;
    rig.desk.issue(batch([grant.clone()])).await.unwrap();
    let op = intent(&grant, "review");
    let me = path(SECRETARY);
    let sent = rig
        .desk
        .dispatch(&me, op.clone(), Arc::new(Allow))
        .await
        .unwrap();
    assert!(!sent.ended);
    round_trip(&rig, alpha).await;
    let again = rig.desk.dispatch(&me, op, Arc::new(Allow)).await.unwrap();
    assert!(again.replayed);
    assert_eq!(again.root, sent.root);
    assert_eq!(permit(&rig, alpha, again.root).await, Some(false));
    assert_eq!(
        rig.desk.receipts().await.unwrap()[0].standing,
        Standing::ChairChanged
    );
    assert!(
        again.ended,
        "replayed receipt contradicts chair history: {again:?}"
    );
}

#[tokio::test]
async fn bind_errors_preserve_ordinary_work_and_retry_after_restart() {
    for point in [
        "operation",
        "after-operation",
        "append",
        "root",
        "after-root",
    ] {
        let dir = tempfile::tempdir().unwrap();
        let url = format!("sqlite:{}", dir.path().join("bind.db").display());
        let rig = open(sins::storage::connect(&url).await.unwrap(), on()).await;
        rig.prepare().await;
        let grant = line("alpha", 2, 0);
        let alpha = &grant.committee;
        let ordinary = approved(&rig.running, alpha).await;
        rig.desk.issue(batch([grant.clone()])).await.unwrap();
        let op = intent(&grant, "review");
        let me = path(SECRETARY);
        if point == "append" {
            rig.store.before_append.store(true, Ordering::SeqCst);
        } else {
            *rig.store.fail_bind.lock().unwrap() = Some(point);
        }
        assert!(matches!(
            rig.desk.dispatch(&me, op.clone(), Arc::new(Allow)).await,
            Err(PersonalError::Unknown(_))
        ));
        let roots = rig.roots(alpha).await;
        assert_eq!(
            roots.len(),
            usize::from(matches!(point, "root" | "after-root"))
        );
        if let Some(root) = roots.first() {
            assert_eq!(
                permit(&rig, alpha, root.seq).await,
                (point == "after-root").then_some(true)
            );
        }
        assert_eq!(permit(&rig, alpha, ordinary).await, Some(true));
        let before = rig.store.by_id.load(Ordering::SeqCst);
        assert!(over_http(&rig.running, alpha, ordinary).await);
        eprintln!(
            "{point} bind error: ordinary HTTP reads {}",
            rig.store.by_id.load(Ordering::SeqCst) - before
        );
        rig.running.shutdown().await.unwrap();
        rig.store.inner.close().await.unwrap();
        let next = open(sins::storage::connect(&url).await.unwrap(), on()).await;
        assert_eq!(permit(&next, alpha, ordinary).await, Some(true));
        if let Some(root) = roots.first() {
            assert_eq!(
                permit(&next, alpha, root.seq).await,
                (point == "after-root").then_some(true)
            );
        }
        let sent = next.desk.dispatch(&me, op, Arc::new(Allow)).await.unwrap();
        assert_eq!(sent.slot, 0);
        assert_eq!(permit(&next, alpha, sent.root).await, Some(true));
        assert_eq!(next.roots(alpha).await.len(), 1);
    }
}

#[tokio::test]
async fn handover_late_ack_cannot_follow_a_decision() {
    let rig = open(Arc::new(MemoryStore::new()), on()).await;
    let (_, review) = requested(&rig).await;
    let actor = path(SECRETARY);
    let pending = rig
        .desk
        .replies(std::slice::from_ref(&actor))
        .await
        .unwrap();
    let delivery = rig
        .desk
        .claim_reply(&pending[0], Some(&at("beta")))
        .await
        .unwrap()
        .unwrap();
    let root = rig
        .store
        .get(&review.committee, review.thread)
        .await
        .unwrap()
        .unwrap();
    let decision =
        senate_core::derived_ids::derived_event_id(&["handover-decision", &root.id.to_string()]);
    rig.store.pause.arm(&decision.to_string());
    let ack = tokio::spawn(delivery.acknowledge());
    rig.store.pause.reached.notified().await;
    // Freeze after the decision lookup. Run the review until it completes
    // or parks behind delivery. Virtual time advances only once idle.
    tokio::time::pause();
    let mut accept = rig.desk.review(&actor, review.clone(), Arc::new(Allow));
    let ready = tokio::time::timeout(std::time::Duration::from_secs(1), &mut accept).await;
    rig.store.pause.resume.notify_one();
    ack.await.unwrap().unwrap();
    let saved = match ready {
        Ok(result) => result,
        Err(_) => accept.await,
    }
    .unwrap();
    let events = rig
        .store
        .thread(&review.committee, review.thread)
        .await
        .unwrap();
    let states: Vec<_> = events
        .iter()
        .filter_map(|e| e.meta.get(senate_core::handover::STATUS))
        .map(|s| s["state"].as_str().unwrap())
        .collect();
    assert_eq!(states, ["delivered", "accepted"]);
    assert_eq!(events.last().unwrap().seq, saved.answer);
}
