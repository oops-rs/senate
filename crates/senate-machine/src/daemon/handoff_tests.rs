use super::appointed_tests::{enable, rig, rig_counted, rig_under};
use super::*;
use senate_core::{HandoffBasis, HandoffLapse};
use senate_server::Running;

fn here() -> CommitteeId {
    "studio".parse().unwrap()
}
fn there() -> CommitteeId {
    "web".parse().unwrap()
}
fn seat(id: &str) -> SenatorName {
    id.parse().unwrap()
}
fn caller(name: &str) -> SessionSelector {
    SessionSelector {
        session_id: Some(name.into()),
        claude_pid: None,
    }
}
fn join(s: &Shared, name: &str, c: &CommitteeId, home: &std::path::Path) {
    s.store
        .upsert_session(&crate::state::SessionUpsert {
            session_id: name.into(),
            cwd: home.into(),
            git_root: None,
            branch: None,
            inferred_committee: None,
            socket: None,
            token: None,
            claude_pid: None,
            transcript_path: None,
            ancestor_pids: vec![],
            runtime: Runtime::Claude,
            agent: seat(name),
            agent_source: crate::agent::AgentSource::Session,
        })
        .unwrap();
    s.store.join_session(name, c).unwrap();
}
async fn cover(server: &Running, committees: Vec<CommitteeId>) {
    set_scope(server, "worker", committees).await;
}
async fn set_scope(server: &Running, secretary: &str, committees: Vec<CommitteeId>) {
    server
        .local_bridge
        .as_ref()
        .unwrap()
        .personal()
        .unwrap()
        .fixture_secretary_scope(senate_core::api::SetSecretaryScope {
            id: EventId::new(),
            secretary: seat(secretary),
            committees,
            acted_by: None,
            expected: None,
            unverified: false,
        })
        .await
        .unwrap();
}
/// `name` has a session on `c`, as the server knows it.
async fn sits(s: &Shared, name: &str, c: &CommitteeId) {
    let alive = senate_core::api::Heartbeat {
        dir: None,
        branch: None,
        hosted: None,
        paused: false,
        agent: seat(name),
        sessions: 1,
        cursor: Seq::ZERO,
        left: false,
    };
    s.api.heartbeat(c, &alive).await.unwrap();
}
async fn chairs(front: &Front, home: &std::path::Path) {
    enable(front).await;
    let s = front.primary();
    for (name, c) in [("lead", here()), ("next", there())] {
        join(s, name, &c, home);
        sits(s, name, &c).await;
        s.appoint_current(&c, &seat(name), ChairDecision::Person { verified: true })
            .await
            .unwrap();
    }
    join(s, "worker", &here(), home);
}
fn ask(key: &str) -> super::roles::SendMessage {
    super::roles::SendMessage {
        kind: ipc::SayKind::Request,
        to: vec![],
        at: Some("web::chair".parse().unwrap()),
        body: "please check".into(),
        refs: None,
        id: Some(ipc::MessageId::new_work(Some(key.into()), None)),
    }
}
async fn received(s: &Shared) -> Seq {
    let inbox = s.on_inbox(&caller("next"), None, None, true).await.unwrap();
    assert_eq!(inbox.handoffs.len(), 1, "{inbox:?}");
    inbox.handoffs[0].0
}

/// The log took an answer and the link broke before its receipt came. The
/// daemon says that it may be there, and the same event ID finds it.
#[tokio::test]
async fn an_answer_with_a_lost_receipt_is_repeated_without_a_second_one() {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(senate_log::MemoryStore::new());
    let (server, front) = rig(dir.path(), store).await;
    chairs(&front, dir.path()).await;
    cover(&server, vec![here(), there()]).await;
    let s = front.primary();
    s.on_send(&caller("lead"), ask("abc")).await.unwrap();
    let root = received(s).await;
    let (id, next) = (EventId::new(), caller("next"));
    let answer = || {
        s.on_answer(
            &next,
            root,
            "lost-after-commit: done".into(),
            Some(id.clone()),
            Acting::default(),
        )
    };
    let lost = answer().await.unwrap_err();
    assert!(lost.may_be_recorded, "{lost:?}");
    assert_eq!(lost.code, codes::SERVER);
    assert!(lost.message.contains("Check before"), "{lost}");
    let found = answer().await.unwrap();
    assert!(found.duplicate);
    let thread = s
        .on_thread(&caller("next"), None, root, false)
        .await
        .unwrap();
    let answers = thread.events.iter().filter(|e| e.kind == Kind::Answer);
    assert_eq!(answers.map(|e| e.seq).collect::<Vec<_>>(), [found.seq]);
}

/// A worker reports back to its chair in the thread it has, by role: the
/// follow-up goes to whoever chairs now, by name.
#[tokio::test]
async fn a_follow_up_to_the_chair_goes_to_whoever_chairs_now() {
    let dir = tempfile::tempdir().unwrap();
    let (server, front) = rig(dir.path(), Arc::new(senate_log::MemoryStore::new())).await;
    chairs(&front, dir.path()).await;
    let s = front.primary();
    let put = |to: Vec<Address>, thread| super::committee_ops::AskMessage {
        to,
        body: "which one?".into(),
        refs: None,
        id: None,
        request: false,
        thread,
    };
    let lead = Address::senator(&seat("lead"));
    let worker = caller("worker");
    let root = s.on_ask(&worker, put(vec![lead.clone()], None)).await;
    let root = Some(root.unwrap().seq);
    for to in [vec![Address::Chair], vec![Address::Chair, lead.clone()]] {
        let more = s.on_ask(&worker, put(to, root)).await.unwrap();
        let event = s.fetch_event(&here(), more.seq).await.unwrap();
        assert_eq!(event.to, std::slice::from_ref(&lead));
        assert_eq!(event.thread, root);
    }
    // The chair itself has no one to ask by that name.
    let own = s
        .on_ask(&caller("lead"), put(vec![Address::Chair], root))
        .await
        .unwrap_err();
    assert!(own.message.contains("own agent"), "{own}");
    server.shutdown().await.unwrap();
}

/// The chair hears of a request put to it, with no permission to execute, and
/// only while the request waits. Without the server's mark a request from an
/// agent still needs a grant.
#[tokio::test]
async fn a_direct_request_is_announced_to_the_chair_while_it_waits() {
    let dir = tempfile::tempdir().unwrap();
    let (server, front) = rig(dir.path(), Arc::new(senate_log::MemoryStore::new())).await;
    chairs(&front, dir.path()).await;
    cover(&server, vec![here(), there()]).await;
    let s = front.primary();
    let chair = seat("next");
    let session = s.store.session("next").unwrap().unwrap();
    let hear = async |event: &Event| {
        s.store.enqueue(&chair, event).unwrap();
        let heard = s
            .hook_context(&session, HookEvent::UserPromptSubmit, false, None, None, 0)
            .await;
        let item = s.store.item(&chair, &there(), event.seq).unwrap().unwrap();
        (heard, item.status)
    };

    s.on_send(&caller("lead"), ask("first")).await.unwrap();
    let root = received(s).await;
    let first = s.fetch_event(&there(), root).await.unwrap();
    let (heard, status) = hear(&first).await;
    let (text, delivered) = heard.unwrap();
    let text = text.unwrap();
    assert_eq!(delivered, 1);
    assert_eq!(status, ItemStatus::Delivered);
    assert!(text.contains("please check"), "{text}");
    assert!(text.contains("No permission to execute"), "{text}");
    assert!(
        text.contains(&format!("chair(action=\"accept\", seq={root})")),
        "{text}"
    );
    s.on_chair_handoff(&caller("next"), root, None)
        .await
        .unwrap();

    let mut unmarked = first.clone();
    unmarked.meta.remove(senate_core::meta::HANDOFF);
    assert!(s.is_non_own_person_seat_request(&unmarked));

    // The secretary both rest on is gone before the chair hears of this one.
    s.on_send(&caller("lead"), ask("second")).await.unwrap();
    let root = received(s).await;
    let second = s.fetch_event(&there(), root).await.unwrap();
    cover(&server, vec![here()]).await;
    let (heard, status) = hear(&second).await;
    let text = heard.unwrap().0.unwrap_or_default();
    assert!(!text.contains("please check"), "{text}");
    assert_eq!(status, ItemStatus::Cancelled);
    assert_eq!(
        s.store.local_deliveries(&second).unwrap()[0].via.as_deref(),
        Some("handoff_settled")
    );
}

/// While the command chain is on a request waits for the office of the chair. It
/// goes where the chair goes, also back to one that had not heard of it yet.
#[tokio::test]
async fn what_waits_for_the_chair_goes_where_the_chair_goes() {
    let dir = tempfile::tempdir().unwrap();
    let (server, front) = rig(dir.path(), Arc::new(senate_log::MemoryStore::new())).await;
    chairs(&front, dir.path()).await;
    let admin = server.admin().unwrap();
    admin.set_command_chain(true).await.unwrap();
    let s = front.primary();
    s.refresh_me().await;
    let request = super::roles::SendMessage {
        to: vec![Address::senator(&seat("next"))],
        at: None,
        ..ask("chained")
    };
    let sent = s.on_send(&caller("worker"), request).await.unwrap();
    let root = sent.posted.seq;
    let known = |agent: &str| {
        let item = s.store.item(&seat(agent), &here(), root).unwrap();
        item.map(|item| item.status)
    };
    let hears = async |agent: &str| {
        let session = s.store.session(agent).unwrap().unwrap();
        let heard = s
            .hook_context(&session, HookEvent::UserPromptSubmit, false, None, None, 0)
            .await;
        heard.unwrap().0.is_some_and(|text| {
            text.contains("please check") && text.contains("chair(action=\"accept\"")
        })
    };
    let moved = async |to: &str| {
        s.appoint_current(&here(), &seat(to), ChairDecision::Person { verified: true })
            .await
            .unwrap();
        lock(&s.chair_moved).insert(here());
    };

    let event = s.fetch_event(&here(), root).await.unwrap();
    s.store.enqueue(&seat("lead"), &event).unwrap();
    moved("next").await;
    assert!(!hears("lead").await, "it chairs no more");
    s.chair_pass().await;
    assert_eq!(known("lead"), Some(ItemStatus::Cancelled));
    assert_eq!(known("next"), Some(ItemStatus::Pending));
    moved("lead").await;
    s.chair_pass().await;
    assert_eq!(known("next"), Some(ItemStatus::Cancelled));
    assert!(hears("lead").await, "it chairs once more");
    s.on_chair_handoff(&caller("lead"), root, Some("Not now"))
        .await
        .unwrap();
    server.shutdown().await.unwrap();
}

/// What the Speaker passes on starts work by itself while the command chain is
/// on. The log took it and the link broke before its receipt came.
#[tokio::test]
async fn a_forward_with_a_lost_receipt_is_repeated_without_a_second_one() {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(senate_log::MemoryStore::new());
    let (server, front) = rig_counted(dir.path(), store, Arc::default(), "worker", false).await;
    let admin = server.admin().unwrap();
    admin.set_appointed_authority(true).await.unwrap();
    admin.set_command_chain(true).await.unwrap();
    let s = front.primary();
    s.refresh_me().await;
    sits(s, "next", &there()).await;
    let lead = Address::senator(&seat("lead"));
    let asked = NewEvent::new(here(), Kind::Request, lead, "lost-after-commit: check it")
        .to(Address::Speaker)
        .with_meta(meta::INTENDED, serde_json::json!("web::senator::next"));
    let asked = admin.append(asked).await.unwrap().event;
    let (speaker, id) = (seat("worker"), EventId::new());
    let forward = || s.on_forward(&speaker, here(), asked.seq, false, None, Some(id.clone()));
    let lost = forward().await.unwrap_err();
    assert!(lost.may_be_recorded, "{lost:?}");
    let done = forward().await.unwrap();
    assert!(done.posted.duplicate);
    assert_eq!(done.execution_authorized, Some(true));
    let note = s.fetch_event(&here(), done.note.seq).await.unwrap();
    assert_eq!(note.thread, Some(asked.seq));
    assert!(note.body.ends_with("Execution authorized."), "{note:?}");
    server.shutdown().await.unwrap();
}

#[tokio::test]
async fn handoff_restart_and_repeated_accept() {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(senate_log::MemoryStore::new());
    let (server, front) = rig(dir.path(), store.clone()).await;
    chairs(&front, dir.path()).await;
    cover(&server, vec![here(), there()]).await;
    let s = front.primary();
    let posted = s.on_send(&caller("lead"), ask("abc")).await.unwrap().posted;
    assert!(posted.handoff.as_ref().unwrap().delivered);
    let root = received(s).await;
    let sent = s
        .on_inbox(&caller("lead"), None, None, false)
        .await
        .unwrap();
    assert_eq!(sent.handoffs.len(), 1);
    assert_eq!(sent.handoffs[0].0, posted.seq);
    assert!(
        crate::mcp::render_inbox(&sent, Locale::En, crate::mcp::ShowAll::Param)
            .contains("waiting for the chair")
    );
    let thread = s
        .on_thread(&caller("next"), None, root, false)
        .await
        .unwrap();
    assert!(senate_core::ExecutionAuthPayload::of(&thread.events[0]).is_none());
    drop(front);
    server.shutdown().await.unwrap();
    let (server, front) = rig(dir.path(), store).await;
    let s = front.primary();
    let retry = s.on_send(&caller("lead"), ask("abc")).await.unwrap().posted;
    assert!(retry.duplicate);
    assert_eq!(retry.seq, posted.seq);
    assert_eq!(received(s).await, root);
    let local = super::roles::SendMessage {
        to: vec![Address::Chair],
        at: None,
        ..ask("abc")
    };
    assert_eq!(
        s.on_send(&caller("lead"), local).await.unwrap_err().code,
        "work_conflict"
    );
    let mut other = ask("abc");
    other.body = "changed".into();
    assert!(s.on_send(&caller("lead"), other).await.is_err());
    assert!(
        s.on_chair_handoff(&caller("worker"), root, None)
            .await
            .is_err()
    );
    let accepted = s
        .on_chair_handoff(&caller("next"), root, None)
        .await
        .unwrap();
    let again = s
        .on_chair_handoff(&caller("next"), root, None)
        .await
        .unwrap();
    assert_eq!(accepted.seq, again.seq);
    let received = s
        .on_inbox(&caller("next"), None, None, false)
        .await
        .unwrap();
    assert!(received.handoffs.is_empty());
    assert!(received.threads.iter().any(|t| t.root == root));
    let inbox = s
        .on_inbox(&caller("lead"), None, None, false)
        .await
        .unwrap();
    assert!(
        inbox
            .handoffs
            .iter()
            .any(|(r, h)| *r == posted.seq && h.accepted.is_some())
    );
    let later = (chrono::Utc::now() + chrono::TimeDelta::hours(1)).timestamp();
    let expired = s.api.inbox_page(&here(), later, None).await.unwrap();
    assert!(expired.handoffs.is_empty());
    assert!(
        s.on_chair_handoff(&caller("next"), root, Some("late"))
            .await
            .is_err()
    );
    for (who, seq) in [("next", root), ("lead", posted.seq)] {
        let thread = s.on_thread(&caller(who), None, seq, false).await.unwrap();
        assert!(thread.handoff.unwrap().accepted.is_some());
    }
    let actor = ipc::RemoteSpawnCaller::Session {
        senator: seat("next"),
        committee: Some(there()),
        managed_acp: false,
    };
    let permit = s
        .authorize_spawn(&SessionSelector::default(), Some(&actor))
        .await
        .unwrap();
    assert_eq!(
        permit.appointment.as_ref(),
        Some(&posted.handoff.unwrap().handoff.term)
    );
    server.shutdown().await.unwrap();
}

#[tokio::test]
async fn handoff_secretary_removal_and_joint() {
    let dir = tempfile::tempdir().unwrap();
    let (server, front) = rig(dir.path(), Arc::new(senate_log::MemoryStore::new())).await;
    chairs(&front, dir.path()).await;
    let s = front.primary();
    cover(&server, vec![here()]).await;
    set_scope(&server, "lead", vec![there()]).await;
    let sent = s.on_send(&caller("lead"), ask("desk")).await.unwrap();
    assert!(sent.on_the_desk());
    set_scope(&server, "lead", vec![]).await;
    assert!(s.chair_relay(&caller("worker")).await.is_err());
    let actor = ipc::RemoteSpawnCaller::Session {
        senator: seat("worker"),
        committee: Some(here()),
        managed_acp: false,
    };
    assert!(
        s.authorize_spawn(&SessionSelector::default(), Some(&actor))
            .await
            .is_err()
    );
    cover(&server, vec![here(), there()]).await;
    let sent = s.on_send(&caller("worker"), ask("direct")).await.unwrap();
    assert!(matches!(
        sent.posted.handoff.unwrap().handoff.basis,
        HandoffBasis::Secretary { .. }
    ));
    let root = received(s).await;
    cover(&server, vec![here()]).await;
    assert!(
        s.on_chair_handoff(&caller("next"), root, None)
            .await
            .is_err()
    );
    for (who, seq) in [("next", root), ("worker", sent.posted.seq)] {
        let thread = s.on_thread(&caller(who), None, seq, false).await.unwrap();
        assert_eq!(
            thread.handoff.unwrap().lapsed,
            Some(HandoffLapse::SecretaryRemoved)
        );
    }
    let name: CommitteeId = "together".parse().unwrap();
    s.api
        .open_joint(&senate_core::joint::JointMandate {
            name: name.clone(),
            committees: vec![here(), there()],
            participants: Default::default(),
            scope: Default::default(),
            ttl_secs: None,
            goal: None,
        })
        .await
        .unwrap();
    let sent = s.on_send(&caller("lead"), ask("joint")).await.unwrap();
    assert!(matches!(
        sent.posted.handoff.unwrap().handoff.basis,
        HandoffBasis::Joint { .. }
    ));
    s.api.dissolve_joint(&name, None).await.unwrap();
    let state = s
        .on_thread(&caller("lead"), None, sent.posted.seq, false)
        .await
        .unwrap();
    assert_eq!(
        state.handoff.unwrap().lapsed,
        Some(HandoffLapse::JointEnded)
    );
    server.shutdown().await.unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn handoff_node_sender() -> anyhow::Result<()> {
    let dir = crate::testenv::short_tempdir()?;
    let (server, front) = rig(dir.path(), Arc::new(senate_log::MemoryStore::new())).await;
    chairs(&front, dir.path()).await;
    cover(&server, vec![here(), there()]).await;
    let front = Arc::new(front);
    let (node, stop) = super::appointed_tests::paired(&server, front.clone(), dir.path()).await?;
    join(node.primary(), "lead", &here(), dir.path());
    let sent = node
        .primary()
        .on_send(&caller("lead"), ask("remote"))
        .await?;
    assert!(sent.posted.handoff.unwrap().delivered);
    let root = received(front.primary()).await;
    front
        .primary()
        .on_chair_handoff(&caller("next"), root, None)
        .await?;
    let state = node
        .primary()
        .on_thread(&caller("lead"), None, sent.posted.seq, false)
        .await?;
    assert!(state.handoff.unwrap().accepted.is_some());
    stop.send(true)?;
    server.shutdown().await?;
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn a_secretary_on_a_node_replaces_the_chair() -> anyhow::Result<()> {
    let dir = crate::testenv::short_tempdir()?;
    let (server, front) = rig(dir.path(), Arc::new(senate_log::MemoryStore::new())).await;
    chairs(&front, dir.path()).await;
    cover(&server, vec![here()]).await;
    let front = Arc::new(front);
    let (node, stop) = super::appointed_tests::paired(&server, front.clone(), dir.path()).await?;
    for shared in [front.primary(), node.primary()] {
        shared
            .machines
            .require_appointed
            .store(true, Ordering::SeqCst);
    }
    join(node.primary(), "worker", &here(), dir.path());
    let session = node.primary().resolve(&caller("worker"))?;
    let id = EventId::new();
    let from = |incarnation, committee| ipc::Request::AppointmentRelay {
        session_id: session.session_id.clone(),
        incarnation,
        action: ipc::AppointmentAction::Chair {
            id: id.clone(),
            committee,
            senator: seat("next"),
        },
    };
    let name = |committee| from(session.incarnation, committee);
    let hub = node.hub.clone().unwrap();
    // `there` is not in its scope, and another run of the session has none.
    assert!(!hub.call(&name(there()), true).await.ok);
    let stale = from(session.incarnation + 1, here());
    assert!(!hub.call(&stale, true).await.ok);
    let reply = hub.call(&name(here()), true).await;
    assert!(reply.ok, "{:?}", reply.error);
    let info = front.primary().verified_chair_info(&here()).await?;
    let term = info.appointment().unwrap();
    assert_eq!(term.chair, seat("next"));
    assert!(matches!(
        &term.basis,
        senate_core::AppointmentBasis::Secretary { secretary, .. } if secretary == &seat("worker")
    ));
    // The reply was lost and the Speaker has decided otherwise since. The
    // late retry returns what stands now and changes nothing.
    let s = front.primary();
    let decision = ChairDecision::Person { verified: true };
    s.appoint_current(&here(), &seat("lead"), decision).await?;
    let before = s.verified_chair_info(&here()).await?;
    let retry = hub.call(&name(here()), true).await;
    assert!(retry.ok, "{:?}", retry.error);
    let after = s.verified_chair_info(&here()).await?;
    assert_eq!(after.chair, Some(seat("lead")));
    assert_eq!(after.appointments, before.appointments);
    // An ended session appoints nobody.
    node.primary()
        .store
        .set_session_state(&session.session_id, crate::session::SessionState::Ended)?;
    assert!(!hub.call(&name(here()), true).await.ok);
    stop.send(true)?;
    server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn handoff_secretary_automatic_tasks_are_term_bound() {
    use senate_core::secretary_work::{
        IntelligentTaskKind as Task, IntelligentTaskSubmission as Submission,
        SecretaryWorkOp as Op, SecretaryWorkReply as Reply,
    };
    let dir = tempfile::tempdir().unwrap();
    let (server, front) = rig(dir.path(), Arc::new(senate_log::MemoryStore::new())).await;
    chairs(&front, dir.path()).await;
    cover(&server, vec![here()]).await;
    let s = front.primary();
    let worker = caller("worker");
    let mut claimed = None;
    for c in [here(), there()] {
        let root = s
            .api
            .append(
                &NewEvent::new(
                    c.clone(),
                    Kind::Question,
                    Address::senator(&seat("worker")),
                    "which?",
                )
                .to(Address::Committee),
            )
            .await
            .unwrap()
            .event
            .seq;
        for kind in [
            Task::RouteSelection,
            Task::MemoryDigest,
            Task::AgreementCheck,
            Task::BriefTop,
            Task::SemanticTriage,
            Task::OfflineCover,
        ] {
            let (task, _) = server
                .admin()
                .unwrap()
                .enqueue_intelligent_task(senate_server::NewIntelligentTask {
                    id: EventId::new(),
                    dedup_key: None,
                    supersede_prefix: None,
                    kind,
                    committee: c.clone(),
                    thread: Some(root),
                    input_revision: Seq::ZERO,
                    from_seq: root,
                    through_seq: root,
                    input_refs: vec![root],
                    payload: serde_json::Value::Null,
                })
                .await
                .unwrap();
            let result = s
                .on_secretary_work(
                    &worker,
                    None,
                    Op::ClaimIntelligentTask {
                        task: task.id,
                        id: EventId::new(),
                        lease_secs: None,
                    },
                )
                .await;
            assert_eq!(
                result.is_ok(),
                c == here() && !matches!(kind, Task::SemanticTriage | Task::OfflineCover),
                "{c} {kind:?}: {result:?}"
            );
            if kind == Task::BriefTop
                && let Ok(Reply::IntelligentTaskSaved { task, .. }) = result
            {
                claimed = Some(task);
            }
        }
    }
    let task = claimed.unwrap();
    cover(&server, vec![]).await;
    cover(&server, vec![here()]).await;
    assert!(
        s.on_secretary_work(
            &worker,
            None,
            Op::SubmitIntelligentTask {
                task: task.id,
                id: EventId::new(),
                attempt: task.attempts,
                submission: Submission::BriefTop {
                    text: "brief".into()
                }
            }
        )
        .await
        .is_err()
    );
    server.shutdown().await.unwrap();
}

#[tokio::test]
async fn handoff_replay_sender_only_then_finish_once_and_refuse() {
    use senate_log::LogStore;
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(senate_log::MemoryStore::new());
    let (server, front) = rig(dir.path(), store.clone()).await;
    chairs(&front, dir.path()).await;
    cover(&server, vec![here(), there()]).await;
    let sent = front
        .primary()
        .on_send(&caller("lead"), ask("template"))
        .await
        .unwrap();
    let template = store.get(&here(), sent.posted.seq).await.unwrap().unwrap();
    drop(front);
    server.shutdown().await.unwrap();
    // Recreate a crash immediately after persisting the sending side. The
    // second receipt has a distinct ID and no corresponding receiving copy.
    let id = EventId::new();
    let mut receipt =
        NewEvent::new(here(), Kind::Request, template.from, template.body).with_id(id.clone());
    receipt.meta = template.meta;
    let mut cancelled = receipt.clone();
    cancelled.id = EventId::new();
    let cancelled = store.append(cancelled).await.unwrap().event.seq;
    store
        .append(
            NewEvent::new(here(), Kind::Status, Address::senator(&seat("lead")), "")
                .in_thread(cancelled)
                .with_meta(
                    meta::STATUS,
                    senate_core::StatusPayload::new(senate_core::StatusState::Archived).value(),
                ),
        )
        .await
        .unwrap();
    let seq = store.append(receipt).await.unwrap().event.seq;
    let (server, front) = rig(dir.path(), store).await;
    let s = front.primary();
    let before = s
        .on_thread(&caller("lead"), None, seq, false)
        .await
        .unwrap();
    assert!(!before.handoff.unwrap().delivered);
    let list = s
        .on_inbox(&caller("lead"), None, None, false)
        .await
        .unwrap();
    assert!(!list.handoffs.iter().any(|(r, _)| *r == cancelled));
    assert!(list.handoffs.iter().any(|(r, h)| *r == seq && !h.delivered));
    let old = received(s).await;
    for _ in 0..2 {
        let mut request = ask("unused");
        request.id = Some(id.clone().into());
        let posted = s.on_send(&caller("lead"), request).await.unwrap().posted;
        assert_eq!(posted.seq, seq);
        assert!(posted.handoff.unwrap().delivered);
    }
    let inbox = s.on_inbox(&caller("next"), None, None, true).await.unwrap();
    assert_eq!(inbox.handoffs.len(), 2);
    let root = inbox.handoffs.iter().find(|(r, _)| *r != old).unwrap().0;
    s.on_answer(
        &caller("next"),
        root,
        "cannot take this".into(),
        None,
        Acting::default(),
    )
    .await
    .unwrap();
    let answered = s
        .on_thread(&caller("lead"), None, seq, false)
        .await
        .unwrap();
    assert!(
        answered
            .events
            .iter()
            .any(|e| e.kind == Kind::Answer && e.body == "cannot take this")
    );
    assert!(answered.handoff.unwrap().lapsed.is_none());
    let pending = s
        .on_inbox(&caller("lead"), None, None, false)
        .await
        .unwrap();
    assert!(
        pending
            .handoffs
            .iter()
            .any(|(r, h)| *r == seq && h.accepted.is_none() && h.refusal.is_none())
    );
    for _ in 0..2 {
        s.on_chair_handoff(&caller("next"), root, Some("too busy"))
            .await
            .unwrap();
    }
    assert!(
        s.api
            .decide_handoff(&there(), root, &seat("next"), None)
            .await
            .is_err()
    );
    for (who, n) in [("lead", seq), ("next", root)] {
        let closed = s.on_thread(&caller(who), None, n, false).await.unwrap();
        let info = closed.handoff.unwrap();
        assert_eq!(info.lapsed, Some(HandoffLapse::Closed));
        assert_eq!(info.refusal.as_deref(), Some("too busy"));
        let inbox = s.on_inbox(&caller(who), None, None, false).await.unwrap();
        assert_eq!(
            inbox
                .handoffs
                .iter()
                .any(|(r, h)| *r == n && h.refusal.is_some()),
            who == "lead"
        );
    }
    server.shutdown().await.unwrap();
}

#[tokio::test]
async fn handoff_local_secretary_and_replaced_chair() {
    let dir = tempfile::tempdir().unwrap();
    let (server, front) = rig(dir.path(), Arc::new(senate_log::MemoryStore::new())).await;
    let s = front.primary();
    join(s, "lead", &here(), dir.path());
    assert!(
        s.on_chair_handoff(&caller("lead"), Seq(1), None)
            .await
            .is_err()
    );
    chairs(&front, dir.path()).await;
    cover(&server, vec![here()]).await;
    let request = super::roles::SendMessage {
        to: vec![Address::Chair],
        at: None,
        ..ask("local")
    };
    let sent = s.on_send(&caller("worker"), request).await.unwrap();
    assert_eq!(sent.posted.handoff.unwrap().chair, seat("lead"));
    let root = sent.posted.seq;
    s.appoint_current(
        &here(),
        &seat("next"),
        ChairDecision::Person { verified: true },
    )
    .await
    .unwrap();
    let outcomes = s
        .on_inbox(&caller("worker"), None, None, false)
        .await
        .unwrap();
    assert!(
        outcomes
            .handoffs
            .iter()
            .any(|(seq, h)| *seq == root && h.lapsed.is_some())
    );
    let state = s
        .on_thread(&caller("worker"), None, root, false)
        .await
        .unwrap();
    assert_eq!(
        state.handoff.unwrap().lapsed,
        Some(HandoffLapse::ChairReplaced)
    );
    assert!(
        s.api
            .decide_handoff(&here(), root, &seat("next"), None)
            .await
            .is_err()
    );
    server.shutdown().await.unwrap();
}

#[tokio::test]
async fn handoff_simultaneous_accept_and_refuse() {
    let dir = tempfile::tempdir().unwrap();
    let (server, front) = rig(dir.path(), Arc::new(senate_log::MemoryStore::new())).await;
    chairs(&front, dir.path()).await;
    cover(&server, vec![here(), there()]).await;
    let s = front.primary();
    let sent = s.on_send(&caller("lead"), ask("race")).await.unwrap();
    let root = received(s).await;
    let chair = caller("next");
    assert!(s.on_chair_handoff(&chair, root, Some(" ")).await.is_err());
    let (accepted, refused) = tokio::join!(
        s.on_chair_handoff(&chair, root, None),
        s.on_chair_handoff(&chair, root, Some("busy"))
    );
    assert_ne!(
        accepted.is_ok(),
        refused.is_ok(),
        "{accepted:?} {refused:?}"
    );
    for (who, seq) in [("lead", sent.posted.seq), ("next", root)] {
        let info = s
            .on_thread(&caller(who), None, seq, false)
            .await
            .unwrap()
            .handoff
            .unwrap();
        assert_eq!(info.accepted.is_some(), accepted.is_ok());
        assert_eq!(info.refusal.is_some(), refused.is_ok());
    }
    server.shutdown().await.unwrap();
}

#[tokio::test]
async fn handoff_disabled_stays_on_desk() {
    let dir = tempfile::tempdir().unwrap();
    let (server, front) = rig(dir.path(), Arc::new(senate_log::MemoryStore::new())).await;
    let s = front.primary();
    for (name, c) in [("lead", here()), ("next", there())] {
        join(s, name, &c, dir.path());
        s.on_set_chair(&SessionSelector::default(), Some(c), seat(name), None)
            .await
            .unwrap();
    }
    assert!(!s.verified_me().await.unwrap().appointed_authority);
    let sent = s.on_send(&caller("lead"), ask("off")).await.unwrap();
    assert!(sent.on_the_desk());
    assert!(sent.posted.handoff.is_none());
    assert!(
        s.on_chair_handoff(&caller("next"), sent.posted.seq, None)
            .await
            .is_err()
    );
    assert!(
        s.on_inbox(&caller("lead"), None, None, true)
            .await
            .unwrap()
            .handoffs
            .is_empty()
    );
    server.shutdown().await.unwrap();
}

#[tokio::test]
async fn handoff_refusal_distinguishes_a_failed_return_from_a_failed_close() {
    let dir = tempfile::tempdir().unwrap();
    let (server, front) = rig(dir.path(), Arc::new(senate_log::MemoryStore::new())).await;
    chairs(&front, dir.path()).await;
    cover(&server, vec![here(), there()]).await;
    let s = front.primary();
    s.on_send(&caller("lead"), ask("blocked-answer"))
        .await
        .unwrap();
    let root = received(s).await;
    // Force only the second append to fail, without racing the close.
    let id = EventId::derived(0, &format!("handoff-answer:{}:{root}", there()));
    let conflict = NewEvent::new(
        there(),
        Kind::Note,
        Address::senator(&seat("next")),
        "occupied",
    )
    .with_id(id)
    .to(Address::Committee);
    s.api.append(&conflict).await.unwrap();
    let error = s
        .on_chair_handoff(&caller("next"), root, Some("busy"))
        .await
        .unwrap_err();
    let state = s
        .on_thread(&caller("next"), None, root, false)
        .await
        .unwrap()
        .handoff
        .unwrap();
    assert_eq!(state.refusal.as_deref(), Some("busy"));
    assert_eq!(error.code, "handoff_return_pending", "{error:?}");
    assert!(
        error.message.contains("recorded") && error.message.contains("same reason"),
        "{error:?}"
    );
    server.shutdown().await.unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn handoff_history_keeps_inbox_and_status_calls_bounded() -> anyhow::Result<()> {
    assert_eq!(history_calls(20).await?, history_calls(2500).await?);
    Ok(())
}

#[cfg(unix)]
async fn history_calls(size: usize) -> anyhow::Result<usize> {
    use senate_log::LogStore;
    let dir = crate::testenv::short_tempdir()?;
    let store = Arc::new(senate_log::MemoryStore::new());
    let (server, front) = rig(dir.path(), store.clone()).await;
    chairs(&front, dir.path()).await;
    cover(&server, vec![here(), there()]).await;
    let local = super::roles::SendMessage {
        to: vec![Address::Chair],
        at: None,
        ..ask("local-template")
    };
    let first = front
        .primary()
        .on_send(&caller("worker"), local)
        .await?
        .posted;
    // The still-waiting sending receipt must outlive any discussion page.
    let sent = front
        .primary()
        .on_send(&caller("lead"), ask("old-sent"))
        .await?
        .posted;
    let template = store.get(&here(), first.seq).await?.unwrap();
    drop(front);
    server.shutdown().await?;
    // Replay a busy committee without making thousands of transport calls
    // while building the fixture. Include more than two former 128-root batches.
    for i in 0..size {
        let mut event = NewEvent::new(
            here(),
            Kind::Request,
            template.from.clone(),
            format!("past {i}"),
        )
        .to(Address::senator(&seat("lead")));
        if i < 320 {
            event.meta = template.meta.clone();
        }
        let root = store.append(event).await?.event.seq;
        let closed = senate_core::StatusPayload::new(senate_core::StatusState::Archived);
        store
            .append(
                NewEvent::new(here(), Kind::Status, Address::senator(&seat("lead")), "")
                    .in_thread(root)
                    .with_meta(meta::STATUS, closed.value()),
            )
            .await?;
    }
    let reads = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let (server, front) = rig_counted(dir.path(), store, reads.clone(), "alice", false).await;
    let front = Arc::new(front);
    let s = front.primary();
    s.verified_chair_info(&here()).await?;
    // The memory log stamps appends with the current time. Move the
    // cutoff beyond all 320 closures and check both waiting directions.
    let cutoff = (chrono::Utc::now() + chrono::TimeDelta::days(1)).timestamp();
    let aged = s.api.inbox_page(&here(), cutoff, None).await?;
    let notices = s.api.handoff_status(&here(), cutoff).await?;
    assert_eq!(notices.len(), aged.handoffs.len());
    for (root, view) in &notices {
        let (_, full) = aged.handoffs.iter().find(|(r, _)| r == root).unwrap();
        assert_eq!(full.info, view.info);
        assert_eq!(full.refusal, view.refusal);
    }
    assert_eq!(aged.handoffs.len(), 2);
    assert!(
        aged.handoffs
            .iter()
            .any(|(root, h)| *root == sent.seq && h.delivered)
    );

    reads.store(0, Ordering::SeqCst);
    let inbox = s.on_inbox(&caller("lead"), None, None, false).await?;
    let calls = reads.swap(0, Ordering::SeqCst);
    assert!(inbox.handoffs.iter().any(|(r, _)| *r == sent.seq));
    assert!(inbox.handoffs.iter().any(|(r, _)| *r == first.seq));
    assert_eq!(inbox.handoffs.len(), 2);
    eprintln!("inbox calls: {calls}");
    assert!(calls <= 3, "{calls} server calls for inbox");
    let rendered =
        crate::mcp::render_inbox(&inbox, senate_core::Locale::En, crate::mcp::ShowAll::Param);
    assert!(
        rendered.contains(&format!("studio#{}", sent.seq)),
        "{rendered}"
    );
    let paths = crate::paths::Paths::new(dir.path());
    let listener = crate::local::Listener::bind(paths.socket())?;
    let (stop, rx) = tokio::sync::watch::channel(false);
    let task = tokio::spawn(super::serve_ipc(front.clone(), listener, rx));
    let view = crate::status::collect_for(&paths, Some(&here())).await?;
    let calls = reads.load(Ordering::SeqCst);
    let roles = view.roles.unwrap();
    assert!(
        roles
            .chairs
            .iter()
            .any(|c| c.committee == here() && c.handoffs.iter().any(|(r, _)| *r == sent.seq))
    );
    eprintln!("status calls: {calls}");
    assert!(calls <= 4, "{calls} server calls for status");
    assert!(roles.chairs.iter().all(|c| !c.handoffs_unavailable));
    server.shutdown().await?;
    let failed = crate::status::collect_for(&paths, Some(&here())).await?;
    let roles = failed.roles.unwrap();
    let chair = roles.chairs.iter().find(|c| c.committee == here()).unwrap();
    assert!(chair.handoffs_unavailable);
    let one = roles.handoff_error(senate_core::Locale::En).unwrap();
    assert_eq!(one, format!("{} · Could not read handoffs", here()));
    stop.send(true)?;
    task.await?;
    Ok(calls)
}

#[tokio::test]
async fn handoff_comment_then_normal_close_is_not_a_refusal() {
    let dir = tempfile::tempdir().unwrap();
    let (server, front) = rig(dir.path(), Arc::new(senate_log::MemoryStore::new())).await;
    chairs(&front, dir.path()).await;
    cover(&server, vec![here(), there()]).await;
    let s = front.primary();
    let sent = s
        .on_send(&caller("lead"), ask("comment"))
        .await
        .unwrap()
        .posted;
    let root = received(s).await;
    s.on_answer(
        &caller("next"),
        root,
        "Request refused / 已拒绝 · sample".into(),
        None,
        Acting::default(),
    )
    .await
    .unwrap();
    s.on_thread_mutate(
        &caller("next"),
        there(),
        root,
        EventId::new(),
        None,
        api::ThreadOperation::Close {
            hold: false,
            decision: None,
            reason: Some("ordinary close".into()),
        },
    )
    .await
    .unwrap();
    let a = s
        .on_thread(&caller("lead"), None, sent.seq, false)
        .await
        .unwrap()
        .handoff
        .unwrap();
    let b = s
        .on_thread(&caller("next"), None, root, false)
        .await
        .unwrap()
        .handoff
        .unwrap();
    server.shutdown().await.unwrap();
    assert_eq!(a.refusal, b.refusal);
    assert!(a.refusal.is_none());
}

/// Once a chair had handed over its work for acceptance, none of its answers
/// reached the chair who asked.
#[tokio::test]
async fn work_awaiting_acceptance_is_answered_across_committees() {
    let dir = tempfile::tempdir().unwrap();
    let (server, front) = rig(dir.path(), Arc::new(senate_log::MemoryStore::new())).await;
    chairs(&front, dir.path()).await;
    cover(&server, vec![here(), there()]).await;
    let s = front.primary();
    let sent = s
        .on_send(&caller("lead"), ask("work"))
        .await
        .unwrap()
        .posted;
    let root = received(s).await;
    let mut done = senate_core::StatusPayload::new(senate_core::StatusState::Active);
    done.awaiting_acceptance = true;
    s.on_task(&caller("next"), root, done, None, Acting::default(), None)
        .await
        .unwrap();
    for body in ["implemented", "released"] {
        s.on_answer(&caller("next"), root, body.into(), None, Acting::default())
            .await
            .unwrap();
    }
    let asked = s
        .on_thread(&caller("lead"), None, sent.seq, false)
        .await
        .unwrap();
    server.shutdown().await.unwrap();
    let answers: Vec<_> = asked
        .events
        .iter()
        .filter(|e| e.kind == Kind::Answer)
        .map(|e| (e.body.as_str(), e.to.clone()))
        .collect();
    let lead = vec![Address::senator(&seat("lead"))];
    assert_eq!(answers, [("implemented", lead.clone()), ("released", lead)]);
}

/// A question to another committee's chair may call the secretary too. It is
/// the same discussion: a retry finds it, and so does the asker's reply.
#[tokio::test]
async fn a_question_that_calls_the_secretary_crosses_and_can_be_repeated() {
    let dir = tempfile::tempdir().unwrap();
    let (server, front) = rig(dir.path(), Arc::new(senate_log::MemoryStore::new())).await;
    chairs(&front, dir.path()).await;
    let s = front.primary();
    let clerk = "claude-clerk";
    join(s, clerk, &here(), dir.path());
    s.on_set_alias(clerk.parse().unwrap(), seat("secretary"), Some(here()))
        .await
        .unwrap();
    let question = || super::roles::SendMessage {
        kind: ipc::SayKind::Question,
        body: "shall we, @secretary?".into(),
        ..ask("both")
    };
    let sent = s.on_send(&caller("lead"), question()).await.unwrap().posted;
    assert_eq!(sent.to, [Address::senator(&seat(clerk))]);
    let again = s.on_send(&caller("lead"), question()).await.unwrap().posted;
    assert!(again.duplicate);
    assert_eq!(again.seq, sent.seq);
    s.on_answer(
        &caller("lead"),
        sent.seq,
        "never mind".into(),
        None,
        Acting::default(),
    )
    .await
    .unwrap();
    let there = s.api.events(&there(), Seq::ZERO, None).await.unwrap();
    let bodies: Vec<_> = there
        .events
        .into_iter()
        .filter_map(|value| match client::decode_event(value) {
            Decoded::Event(e) if e.is_chair_discussion() => Some(e.body),
            _ => None,
        })
        .collect();
    server.shutdown().await.unwrap();
    assert_eq!(bodies, ["shall we, @secretary?", "never mind"]);
}

/// A chair can be the secretary of the Speaker's office too. Once a thread has
/// called the secretary, its replies there are signed as the office. One it
/// sends again is still the same message, whichever way it was signed.
#[tokio::test]
async fn a_reply_signed_as_the_office_can_be_repeated() {
    let dir = tempfile::tempdir().unwrap();
    let (server, front) = rig(dir.path(), Arc::new(senate_log::MemoryStore::new())).await;
    chairs(&front, dir.path()).await;
    let s = front.primary();
    let office = CommitteeId::new(senate_core::api::OFFICE_COMMITTEE).unwrap();
    // An alias stands for a coding session, whose name says its runtime.
    let chair = "claude-lead";
    join(s, chair, &here(), dir.path());
    for committee in [&here(), &office] {
        sits(s, chair, committee).await;
    }
    s.appoint_current(
        &here(),
        &seat(chair),
        ChairDecision::Person { verified: true },
    )
    .await
    .unwrap();
    // Whoever works at the person's desk works in their office.
    let person: SenatorName = s.config.person.as_str().parse().unwrap();
    s.api
        .set_secretaries(&person, vec![seat(chair)], None)
        .await
        .unwrap();
    s.on_set_alias(seat(chair).into(), seat("secretary"), Some(office))
        .await
        .unwrap();
    let sent = s
        .on_send(
            &caller(chair),
            super::roles::SendMessage {
                kind: ipc::SayKind::Question,
                ..ask("signed")
            },
        )
        .await
        .unwrap()
        .posted;
    let answer = async |who: &str, body: &str, id: &EventId| {
        s.on_answer(
            &caller(who),
            sent.seq,
            body.into(),
            Some(id.clone()),
            Acting::default(),
        )
        .await
        .unwrap()
    };
    let (early, late) = (EventId::new(), EventId::new());
    let before = answer(chair, "early", &early).await;
    answer("worker", "a word, @secretary", &EventId::new()).await;
    let after = answer(chair, "late", &late).await;
    for (body, id, first) in [("early", &early, &before), ("late", &late, &after)] {
        let again = answer(chair, body, id).await;
        assert!(again.duplicate, "{body}");
        assert_eq!(again.seq, first.seq, "{body}");
    }
    let signed = s.fetch_event(&here(), after.seq).await.unwrap();
    assert_eq!(signed.from, Address::Speaker);
    assert!(super::committee_ops::filed_across(&signed));
    let there = s.api.events(&there(), Seq::ZERO, None).await.unwrap();
    let bodies: Vec<_> = there
        .events
        .into_iter()
        .filter_map(|value| match client::decode_event(value) {
            Decoded::Event(e) if e.kind == Kind::Answer => Some(e.body),
            _ => None,
        })
        .collect();
    server.shutdown().await.unwrap();
    assert_eq!(bodies, ["early", "late"]);
}

#[tokio::test]
async fn handoff_local_retry_after_chair_change() {
    let dir = tempfile::tempdir().unwrap();
    let (server, front) = rig(dir.path(), Arc::new(senate_log::MemoryStore::new())).await;
    chairs(&front, dir.path()).await;
    cover(&server, vec![here()]).await;
    let s = front.primary();
    let request = || super::roles::SendMessage {
        to: vec![Address::Chair],
        at: None,
        ..ask("local")
    };
    let first = s
        .on_send(&caller("worker"), request())
        .await
        .unwrap()
        .posted;
    s.appoint_current(
        &here(),
        &seat("next"),
        ChairDecision::Person { verified: true },
    )
    .await
    .unwrap();
    let again = s.on_send(&caller("worker"), request()).await;
    let receipt = &again.as_ref().unwrap().posted;
    assert!(receipt.duplicate);
    assert_eq!(receipt.to, first.to);
    assert_eq!(
        receipt.handoff.as_ref().unwrap().lapsed,
        Some(HandoffLapse::ChairReplaced)
    );
    for changed in [
        ask("local"),
        super::roles::SendMessage {
            body: "changed".into(),
            ..request()
        },
        super::roles::SendMessage {
            to: first.to.clone(),
            ..request()
        },
        super::roles::SendMessage {
            to: vec![Address::senator(&seat("next"))],
            ..request()
        },
    ] {
        let error = s.on_send(&caller("worker"), changed).await.unwrap_err();
        assert_eq!(error.code, "work_conflict", "{error:?}");
    }
    server.shutdown().await.unwrap();
    assert_eq!(again.unwrap().posted.seq, first.seq);
}

#[tokio::test]
async fn handoff_review_assigned_waiting() {
    let dir = tempfile::tempdir().unwrap();
    let (server, front) = rig(dir.path(), Arc::new(senate_log::MemoryStore::new())).await;
    chairs(&front, dir.path()).await;
    cover(&server, vec![here(), there()]).await;
    let s = front.primary();
    s.on_send(&caller("lead"), ask("assigned")).await.unwrap();
    let root = received(s).await;
    s.on_thread_mutate(
        &SessionSelector::default(),
        there(),
        root,
        EventId::new(),
        None,
        api::ThreadOperation::Assign {
            to: "senator::worker".parse().unwrap(),
        },
    )
    .await
    .unwrap();
    let state = s
        .on_thread(&caller("next"), None, root, false)
        .await
        .unwrap()
        .handoff
        .unwrap();
    assert!(state.accepted.is_none() && state.lapsed.is_none());
    let chair = s
        .on_inbox(&caller("next"), None, None, false)
        .await
        .unwrap();
    join(s, "worker", &there(), dir.path());
    let assigned = s
        .on_inbox(&caller("worker"), None, None, false)
        .await
        .unwrap();
    // The chair's secretary no longer manages both: nobody waits for it any
    // more, however long ago that was.
    cover(&server, vec![here()]).await;
    for since in [0, chrono::Utc::now().timestamp() + 1] {
        let page = s
            .api
            .inbox_page(&there(), since, Some(&seat("worker")))
            .await
            .unwrap();
        assert!(
            page.threads.iter().all(|t| t.root != root),
            "{since}: {page:?}"
        );
    }
    server.shutdown().await.unwrap();
    assert!(assigned.handoffs.is_empty());
    assert!(assigned.threads.iter().any(|t| t.root == root));
    assert!(
        crate::mcp::render_inbox(&assigned, Locale::En, crate::mcp::ShowAll::Param)
            .contains("chair has not accepted")
    );
    assert!(chair.handoffs.iter().any(|(n, _)| *n == root), "{chair:?}");
}

#[tokio::test]
async fn handoff_role_request_from_041_replays_across_enablement() {
    let dir = tempfile::tempdir().unwrap();
    let (server, front) = rig(dir.path(), Arc::new(senate_log::MemoryStore::new())).await;
    let s = front.primary();
    for name in ["lead", "worker"] {
        join(s, name, &here(), dir.path());
    }
    s.on_set_chair(
        &SessionSelector::default(),
        Some(here()),
        seat("lead"),
        None,
    )
    .await
    .unwrap();
    let caller_ref = caller("worker");
    let send = || {
        s.on_send(
            &caller_ref,
            super::roles::SendMessage {
                to: vec![Address::Chair],
                at: None,
                ..ask("legacy")
            },
        )
    };
    let first = send().await.unwrap().posted;
    let stored = s.fetch_event(&here(), first.seq).await.unwrap();
    assert_eq!(stored.to, [Address::Chair]);
    assert!(!stored.meta.contains_key(super::committee_ops::CHAIR_TARGET));
    for on in [false, true] {
        if on {
            enable(&front).await;
            cover(&server, vec![here()]).await;
        }
        assert_eq!(s.verified_me().await.unwrap().appointed_authority, on);
        let again = send().await.unwrap().posted;
        assert!(again.duplicate);
        assert_eq!(again.seq, first.seq);
        assert!(again.handoff.is_none());
    }
    server.shutdown().await.unwrap();
}

#[tokio::test]
async fn handoff_person_approval_and_chair_acceptance_are_independent() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let (server, front) = rig(dir.path(), Arc::new(senate_log::MemoryStore::new())).await;
    chairs(&front, dir.path()).await;
    cover(&server, vec![here(), there()]).await;
    let s = front.primary();
    s.on_send(&caller("lead"), ask("review")).await?;
    let root = received(s).await;
    let person = SessionSelector::default();
    let shown = s.fetch_event(&there(), root).await?;
    let approve = || {
        s.on_thread_mutate(
            &person,
            there(),
            root,
            EventId::new(),
            Some(ipc::ReviewedTask::of(&shown)),
            senate_core::api::ThreadOperation::Authorize { refuse: false },
        )
    };
    let approval = approve().await?;
    let decision = s.fetch_event(&there(), approval.seq).await?;
    let request = s.fetch_event(&there(), root).await?;
    assert_eq!(
        senate_core::ExecutionAuthPayload::grant_of(&decision)
            .unwrap()
            .target_event_id,
        Some(request.id)
    );
    assert_eq!(received(s).await, root);
    let accepted = s.on_chair_handoff(&caller("next"), root, None).await?;
    assert_ne!(accepted.seq, approval.seq);
    assert_eq!(approve().await?.seq, approval.seq);
    assert_eq!(
        s.on_chair_handoff(&caller("next"), root, None).await?.seq,
        accepted.seq
    );
    let inbox = s.on_inbox(&caller("next"), None, None, false).await?;
    assert!(inbox.handoffs.is_empty());
    server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn handoff_closing_accepted_work_does_not_repeat_the_outcome() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let (server, front) = rig(dir.path(), Arc::new(senate_log::MemoryStore::new())).await;
    chairs(&front, dir.path()).await;
    cover(&server, vec![here(), there()]).await;
    let s = front.primary();
    let sent = s.on_send(&caller("lead"), ask("finish")).await?.posted;
    let root = received(s).await;
    s.on_set_committee_visibility(there(), ipc::CommitteeVisibilityOp::MakePrivate, None)
        .await?;
    for (who, seq) in [("lead", sent.seq), ("next", root)] {
        let inbox = s.on_inbox(&caller(who), None, None, false).await?;
        let (_, view) = inbox.handoffs.iter().find(|(r, _)| *r == seq).unwrap();
        assert!(view.listing.as_ref().unwrap().settled.is_none());
        assert_eq!(view.lapsed, Some(HandoffLapse::Private));
        assert!(ipc::handoff_label(view, senate_core::Locale::En).contains("waiting"));
    }
    s.on_set_committee_visibility(there(), ipc::CommitteeVisibilityOp::MakePublic, None)
        .await?;
    s.on_chair_handoff(&caller("next"), root, None).await?;
    let list = s.on_inbox(&caller("lead"), None, None, false).await?;
    let (_, view) = list.handoffs.iter().find(|(r, _)| *r == sent.seq).unwrap();
    assert!(view.accepted.is_some());
    assert_eq!(view.listing.as_ref().unwrap().settled, view.accepted);
    s.on_thread_mutate(
        &caller("next"),
        there(),
        root,
        EventId::new(),
        None,
        api::ThreadOperation::Close {
            hold: false,
            decision: None,
            reason: Some("done".into()),
        },
    )
    .await?;
    let list = s.on_inbox(&caller("lead"), None, None, false).await?;
    assert!(!list.handoffs.iter().any(|(r, _)| *r == sent.seq));
    server.shutdown().await?;
    Ok(())
}

/// One standing mandate opened by the person carries work and notes between
/// the chairs of their committees, also where the Speaker is written as the
/// parent's senator. Nothing waits on the desk, and nothing is authorized:
/// the receiving chair accepts the request.
#[tokio::test]
async fn a_standing_mandate_carries_work_and_notes_under_a_parent() {
    let dir = tempfile::tempdir().unwrap();
    let (server, front) = rig_under(
        dir.path(),
        Arc::default(),
        Arc::default(),
        "alice",
        false,
        Some("/acme"),
    )
    .await;
    chairs(&front, dir.path()).await;
    let s = front.primary();
    sits(s, "worker", &here()).await;
    let desk = async || {
        let page = s.api.docket(&here()).await.unwrap();
        page.items.len()
    };
    let before = s.on_send(&caller("lead"), ask("before")).await.unwrap();
    assert!(before.posted.handoff.is_none());
    assert_eq!(desk().await, 1, "without a mandate it waits on the person");

    let reply = s
        .dispatch(Request::Joint(ipc::JointRequest::Open {
            mandate: senate_core::joint::JointMandate {
                name: "work".parse().unwrap(),
                committees: vec![here(), there()],
                scope: senate_core::joint::JointScope::Execute,
                participants: senate_core::joint::JointParticipants::AllMembers,
                ttl_secs: None,
                goal: None,
            },
        }))
        .await;
    assert!(reply.ok, "{:?}", reply.error);

    for (from, key) in [("lead", "by-chair"), ("worker", "by-member")] {
        let posted = s.on_send(&caller(from), ask(key)).await.unwrap().posted;
        assert!(posted.handoff.as_ref().unwrap().delivered, "{from}");
    }
    let mut note = ask("note");
    note.kind = ipc::SayKind::Note;
    note.id = None;
    s.on_send(&caller("lead"), note).await.unwrap();
    assert_eq!(desk().await, 1, "only the one from before the mandate");

    let inbox = s.on_inbox(&caller("next"), None, None, true).await.unwrap();
    assert_eq!(inbox.handoffs.len(), 2, "{inbox:?}");
    let root = inbox.handoffs[0].0;
    let thread = s
        .on_thread(&caller("next"), None, root, false)
        .await
        .unwrap();
    assert!(senate_core::ExecutionAuthPayload::of(&thread.events[0]).is_none());
    server.shutdown().await.unwrap();
}

/// The person's laptop is where both are set up: its own session asks to be
/// the secretary, the person decides there, and either way work then reaches
/// the other chair directly.
#[cfg(unix)]
#[tokio::test]
async fn a_node_under_a_parent_sets_up_a_secretary_and_a_mandate() -> anyhow::Result<()> {
    let dir = crate::testenv::short_tempdir()?;
    let (server, mut front) = rig_under(
        dir.path(),
        Arc::default(),
        Arc::default(),
        "alice",
        false,
        Some("/acme"),
    )
    .await;
    front.user_presence_auth = false;
    chairs(&front, dir.path()).await;
    let front = Arc::new(front);
    let (node, stop) = super::appointed_tests::paired(&server, front.clone(), dir.path()).await?;
    for shared in [front.primary(), node.primary()] {
        shared
            .machines
            .require_appointed
            .store(true, Ordering::SeqCst);
    }
    for (name, c) in [("lead", here()), ("worker", here())] {
        join(node.primary(), name, &c, dir.path());
    }
    let session = node.primary().resolve(&caller("worker"))?;
    let hub = node.hub.clone().unwrap();
    let asked = hub
        .call(
            &ipc::Request::AppointmentRelay {
                session_id: session.session_id.clone(),
                incarnation: session.incarnation,
                action: ipc::AppointmentAction::Request {
                    role: ipc::AppointmentRole::Secretary,
                    committees: vec![here(), there()],
                    note: None,
                },
            },
            true,
        )
        .await;
    assert!(asked.ok, "{:?}", asked.error);
    let person = async |decision| {
        let reply = approval_guard::VERIFIED_ORIGIN
            .scope("person-terminal", node.appointment_desk(decision))
            .await;
        assert!(reply.ok, "{:?}", reply.error);
        serde_json::from_value::<Vec<ipc::AppointmentCard>>(reply.result.unwrap())
            .unwrap()
            .remove(0)
    };
    let card = person(ipc::AppointmentDecision::List).await;
    assert_eq!(card.committees, [here(), there()]);
    let done = person(ipc::AppointmentDecision::Approve { id: card.id }).await;
    assert_eq!(done.state, ipc::AppointmentState::Applied, "{done:?}");
    let sent = node
        .primary()
        .on_send(&caller("worker"), ask("one"))
        .await?;
    let by = sent.posted.handoff.unwrap();
    assert!(by.delivered && matches!(by.handoff.basis, HandoffBasis::Secretary { .. }));

    set_scope(&server, "worker", vec![]).await;
    let opened = node
        .primary()
        .dispatch(Request::Joint(ipc::JointRequest::Open {
            mandate: senate_core::joint::JointMandate {
                name: "work".parse()?,
                committees: vec![here(), there()],
                scope: Default::default(),
                participants: Default::default(),
                ttl_secs: None,
                goal: None,
            },
        }))
        .await;
    assert!(opened.ok, "{:?}", opened.error);
    let sent = node.primary().on_send(&caller("lead"), ask("two")).await?;
    let by = sent.posted.handoff.unwrap();
    assert!(by.delivered && matches!(by.handoff.basis, HandoffBasis::Joint { .. }));
    stop.send(true)?;
    server.shutdown().await?;
    Ok(())
}

/// The person approves one request for its task. Until that task ends,
/// everything else between the two committees goes there directly.
#[tokio::test]
async fn one_approval_covers_a_task_until_it_ends() {
    let dir = tempfile::tempdir().unwrap();
    let (server, mut front) = rig_under(
        dir.path(),
        Arc::default(),
        Arc::default(),
        "alice",
        false,
        Some("/acme"),
    )
    .await;
    front.user_presence_auth = false;
    chairs(&front, dir.path()).await;
    let s = front.primary();
    let waiting = async || s.api.docket(&here()).await.unwrap().items.len();
    let approve = async |seq: Seq, id: EventId| {
        let item = s.fetch_event(&here(), seq).await.unwrap();
        s.on_desk_decide(
            here(),
            seq,
            item.id,
            id,
            ipc::DeskDecision::ForwardForTask,
            None,
        )
        .await
    };
    let open = async || {
        let all = s.api.joints().await.unwrap();
        all.into_iter()
            .filter(|j| j.status == senate_core::joint::JointStatus::Active)
            .map(|j| j.joint.mandate.name.to_string())
            .collect::<Vec<_>>()
    };

    let first = s.on_send(&caller("lead"), ask("first")).await.unwrap();
    let root = first.posted.seq;
    assert!(first.posted.handoff.is_none());
    assert_eq!(waiting().await, 1);
    let detail = s.on_desk_item(here(), root, None).await.unwrap();
    assert!(detail.for_task);
    // A secretary working the desk cannot open a mandate.
    let by_agent = s
        .on_desk_item(here(), root, Some(&seat("worker")))
        .await
        .unwrap();
    assert!(!by_agent.for_task);

    let id = EventId::new();
    let outcome = approve(root, id.clone()).await.unwrap();
    let ipc::DeskOutcome::Delivered { committee, seq, .. } = &outcome else {
        panic!("{outcome:?}")
    };
    assert_eq!(committee, &there());
    let delivered = s.fetch_event(committee, *seq).await.unwrap();
    assert!(senate_core::ExecutionAuthPayload::of(&delivered).is_some());
    assert_eq!(open().await, [format!("task-{}-studio", root.0)]);
    // The reply was lost: the same decision again changes nothing.
    assert_eq!(approve(root, id).await.unwrap(), outcome);
    assert_eq!(waiting().await, 0);

    // Both ways, a request and a note, nothing waits on the person.
    let more = s.on_send(&caller("lead"), ask("more")).await.unwrap();
    assert!(more.posted.handoff.unwrap().delivered);
    let mut note = ask("note");
    note.kind = ipc::SayKind::Note;
    note.id = None;
    note.at = Some("studio::chair".parse().unwrap());
    s.on_send(&caller("next"), note).await.unwrap();
    assert_eq!(waiting().await, 0);
    assert_eq!(s.api.docket(&there()).await.unwrap().items.len(), 0);

    // It stands while the task does.
    let now = chrono::Utc::now();
    s.end_task_joints(now + chrono::Duration::days(6))
        .await
        .unwrap();
    assert_eq!(open().await.len(), 1);
    // The person closes the task, and the mandate with it.
    let closed = s
        .dispatch(Request::Task {
            session: SessionSelector::default(),
            thread: root,
            status: StatusPayload::new(StatusState::Archived),
            id: None,
            committee: Some(here()),
            agent: None,
            as_person: true,
        })
        .await;
    assert!(closed.ok, "{:?}", closed.error);
    s.end_task_joints(now).await.unwrap();
    assert!(open().await.is_empty());
    let after = s.on_send(&caller("lead"), ask("after")).await.unwrap();
    assert!(after.posted.handoff.is_none());
    assert_eq!(waiting().await, 1);

    // One nobody closes ends after a quiet week.
    approve(after.posted.seq, EventId::new()).await.unwrap();
    s.end_task_joints(now + chrono::Duration::days(6))
        .await
        .unwrap();
    assert_eq!(open().await.len(), 1);
    s.end_task_joints(now + chrono::Duration::days(8))
        .await
        .unwrap();
    assert!(open().await.is_empty());
    server.shutdown().await.unwrap();
}

/// A chair asks ahead of its first request. The person approves it with the
/// same decision, and closing the chair's thread ends it. A note held at the
/// desk can be sent on too.
#[tokio::test]
async fn a_chair_asks_for_a_task_mandate_and_a_held_note_is_forwarded() {
    let dir = tempfile::tempdir().unwrap();
    let (server, mut front) = rig(dir.path(), Arc::default()).await;
    front.user_presence_auth = false;
    chairs(&front, dir.path()).await;
    let s = front.primary();
    let decide = async |seq: Seq, decision| {
        let item = s.fetch_event(&here(), seq).await.unwrap();
        s.on_desk_decide(here(), seq, item.id, EventId::new(), decision, None)
            .await
            .unwrap()
    };
    let propose = |who: &str, committees| {
        s.dispatch(Request::Joint(ipc::JointRequest::Propose {
            session: caller(who),
            mandate: senate_core::joint::JointMandate {
                name: crate::joint::TASK.parse().unwrap(),
                committees,
                scope: Default::default(),
                participants: Default::default(),
                ttl_secs: None,
                goal: Some("Ship file messages".into()),
            },
            reason: "The interface needs both sides.".into(),
        }))
    };
    assert!(!propose("worker", vec![here(), there()]).await.ok);

    // A note to the other chair goes straight there. One to a member waits.
    sits(s, "worker", &there()).await;
    let mut note = ask("note");
    note.kind = ipc::SayKind::Note;
    note.id = None;
    note.at = Some("web::senator::worker".parse().unwrap());
    let held = s.on_send(&caller("lead"), note).await.unwrap().posted;
    let detail = s.on_desk_item(here(), held.seq, None).await.unwrap();
    assert!(
        detail.actions.contains(&ipc::DeskAction::Forward),
        "{detail:?}"
    );
    assert!(
        !detail
            .actions
            .contains(&ipc::DeskAction::ForwardAndAuthorize)
    );
    let sent = decide(held.seq, ipc::DeskDecision::Forward).await;
    let ipc::DeskOutcome::Delivered { committee, seq, .. } = sent else {
        panic!("{sent:?}")
    };
    let delivered = s.fetch_event(&committee, seq).await.unwrap();
    assert_eq!(
        (delivered.kind, delivered.body.as_str()),
        (Kind::Note, "please check")
    );

    let reply = propose("lead", vec![here(), there()]).await;
    assert!(reply.ok, "{:?}", reply.error);
    let asked: crate::joint::Proposed = serde_json::from_value(reply.result.unwrap()).unwrap();
    let root = asked.posted.seq;
    assert!(
        s.api.joints().await.unwrap().is_empty(),
        "asking grants nothing"
    );
    let detail = s.on_desk_item(here(), root, None).await.unwrap();
    assert!(detail.for_task);
    assert_eq!(detail.destination.as_deref(), Some("web"));
    assert!(!detail.item.body.contains("senate committee joint open"));
    let done = decide(root, ipc::DeskDecision::ForwardForTask).await;
    assert!(
        matches!(done, ipc::DeskOutcome::Answered { .. }),
        "{done:?}"
    );
    let work = s.on_send(&caller("lead"), ask("work")).await.unwrap();
    assert!(work.posted.handoff.unwrap().delivered);
    let closed = s
        .dispatch(Request::Task {
            session: caller("lead"),
            thread: root,
            status: StatusPayload::new(StatusState::Archived),
            id: None,
            committee: None,
            agent: None,
            as_person: false,
        })
        .await;
    assert!(closed.ok, "{:?}", closed.error);
    s.end_task_joints(chrono::Utc::now()).await.unwrap();
    let after = s.on_send(&caller("lead"), ask("after")).await.unwrap();
    assert!(after.posted.handoff.is_none());
    server.shutdown().await.unwrap();
}
