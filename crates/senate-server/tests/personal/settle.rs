//! When a dispatched request may start, and what a refusal means, at each
//! point where the chair, the grant or the control plane can change.
use super::*;
use tokio::sync::Notify;

/// Holds the store once at a named point until the test lets go.
#[derive(Default)]
pub(super) struct Pause {
    point: std::sync::Mutex<Option<&'static str>>,
    reached: Notify,
    resume: Notify,
}

impl Pause {
    fn arm(&self, point: &'static str) {
        *self.point.lock().unwrap() = Some(point);
    }

    pub(super) async fn at(&self, point: &str) {
        let hit = self.point.lock().unwrap().take_if(|p| *p == point);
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
