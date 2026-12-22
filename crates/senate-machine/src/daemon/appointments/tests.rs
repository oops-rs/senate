use super::*;
use crate::daemon::machines::tests::test_front_with;

#[derive(Default)]
struct Ledger {
    vacant: bool,
    chair: Option<SenatorName>,
    generation: Option<EventId>,
    applied: Vec<EventId>,
    managed: Vec<CommitteeId>,
    ai: bool,
    lost: bool,
    interrupted: bool,
    stale: bool,
    drop_reply: Option<(tokio::sync::watch::Sender<bool>, Arc<tokio::sync::Notify>)>,
    removed: bool,
    unseated: bool,
    ended: bool,
}

#[derive(Clone, Default)]
struct Fake(Arc<Mutex<Ledger>>);

fn names(ids: &[&str]) -> Vec<CommitteeId> {
    ids.iter().map(|c| c.parse().unwrap()).collect()
}

#[async_trait::async_trait]
impl AppointmentGrant for Fake {
    async fn roster(&self, _: &Shared) -> Result<senate_core::api::Me, IpcError> {
        let ledger = lock(&self.0);
        if ledger.vacant {
            return Ok(serde_json::from_value(serde_json::json!({
                "person":"alice","epoch":"test","office":null,"agents":["worker"],"committees":["senate"]
            })).unwrap());
        }
        let ai = ledger.ai;
        Ok(serde_json::from_value(serde_json::json!({
            "person":"alice","epoch":"test","office":{
                "speaker":if ai{"senator::judge"}else{"senator::alice"},
                "kind":if ai{"agent"}else{"person"}
            },
            "agents":if ledger.unseated{vec![]}else{vec!["claude","judge","worker","child","secretary"]},
            "committees":if ledger.removed{vec![]}else{vec!["senate","sins","agentamer","extra","private"]},
            "private":[{"committee":"private","private":true}]
        }))
        .unwrap())
    }
    async fn snapshot(
        &self,
        _: &Shared,
        card: &Card,
        _: Option<&Authority>,
    ) -> Result<grant::Snapshot, IpcError> {
        let mut db = lock(&self.0);
        if db.lost && db.applied.contains(&card.id) {
            db.lost = false;
            return Err(IpcError::internal("read interrupted"));
        }
        let expected = match card.role {
            Role::Chair => Expected::Chair(senate_core::ChairState {
                chair: if db.ended { None } else { db.chair.clone() },
                latest: None,
            }),
            Role::Secretary => {
                let id = db.generation.get_or_insert_with(EventId::new).clone();
                Expected::Secretary(senate_core::api::ScopeState {
                    change: Some(id.clone()),
                    appointments: db.managed.iter().map(|c| (c.clone(), id.clone())).collect(),
                })
            }
        };
        Ok(grant::Snapshot {
            expected,
            recorded: db.applied.contains(&card.id),
            pending: vec![],
        })
    }
    async fn write(
        &self,
        _: &Shared,
        r: &Record,
        _: ChairDecision,
    ) -> Result<Vec<CommitteeId>, IpcError> {
        let disconnect = lock(&self.0).drop_reply.take();
        if let Some((stop, release)) = disconnect {
            stop.send(true).unwrap();
            release.notified().await;
            return Err(IpcError::new(codes::SERVER, "interrupted"));
        }
        let mut db = lock(&self.0);
        if db.stale {
            return Err(IpcError::new(
                senate_core::api::code::STATE_CHANGED,
                "fixture",
            ));
        }
        if db.interrupted {
            return Err(IpcError::new(codes::SERVER, "interrupted"));
        }
        assert!(!db.applied.contains(&r.card.id));
        db.applied.push(r.card.id.clone());
        if r.card.role == Role::Chair {
            db.chair = Some(r.card.senator.clone())
        } else {
            db.managed = r.approved_committees();
            db.generation = Some(r.card.id.clone())
        }
        if db.lost {
            return Err(IpcError::new(codes::SERVER, "reply lost"));
        }
        Ok(vec![])
    }
}

fn enable(front: &Front, fake: Fake) {
    assert!(
        front
            .primary()
            .appointments
            .provider
            .set(Box::new(fake))
            .is_ok()
    )
}

pub(in crate::daemon) fn enable_fake(front: &Front) {
    enable(front, Fake::default())
}

fn local_person(checked: bool) -> Caller {
    Caller::Person {
        checked,
        machine: Some("studio".into()),
    }
}

fn session(s: &Shared, id: &str, agent: &str) -> Caller {
    let row = s.store.upsert_session(&registration(s, id, agent)).unwrap();
    identity(s, row)
}
fn registration(s: &Shared, id: &str, agent: &str) -> SessionUpsert {
    SessionUpsert {
        session_id: id.into(),
        cwd: s.home.clone(),
        git_root: None,
        branch: None,
        inferred_committee: None,
        socket: None,
        token: None,
        claude_pid: None,
        transcript_path: None,
        ancestor_pids: vec![],
        runtime: Runtime::Claude,
        agent: agent.parse().unwrap(),
        agent_source: crate::agent::AgentSource::Session,
    }
}
fn identity(s: &Shared, row: crate::session::Session) -> Caller {
    let id = row.session_id;
    Caller::Session(Identity {
        id,
        incarnation: row.incarnation,
        senator: row.agent,
        machine: s.machines.local().into(),
        device: None,
    })
}

async fn setup(dir: &tempfile::TempDir, fake: Fake) -> (Arc<Shared>, Caller) {
    let front = test_front_with(dir.path(), "studio", None).await;
    enable(&front, fake);
    let s = front.primary().clone();
    let who = session(&s, "run", "worker");
    (s, who)
}

pub(in crate::daemon) fn ask() -> Action {
    Action::Request {
        role: Role::Secretary,
        committees: names(&["senate", "sins", "agentamer"]),
        note: None,
    }
}
pub(in crate::daemon) fn chair() -> Action {
    Action::Request {
        role: Role::Chair,
        committees: names(&["senate"]),
        note: None,
    }
}
fn answer(c: &Card, yes: bool) -> Action {
    let id = c.id.clone();
    Action::Desk {
        decision: if yes {
            Decision::Approve { id }
        } else {
            Decision::Refuse { id }
        },
    }
}
async fn one(s: &Arc<Shared>, who: &Caller, a: Action) -> Card {
    let reply = s.appointment_call(who.clone(), a).await;
    assert!(reply.ok, "{:?}", reply.error);
    serde_json::from_value::<Vec<Card>>(reply.result.unwrap())
        .unwrap()
        .remove(0)
}

#[tokio::test]
async fn one_question_one_answer_two_devices_and_a_lost_reply() {
    for (first, second) in [(true, true), (false, false), (true, false), (false, true)] {
        let dir = tempfile::tempdir().unwrap();
        let fake = Fake::default();
        let (s, who) = setup(&dir, fake.clone()).await;
        let card = one(&s, &who, ask()).await;
        assert_eq!(card.committees.len(), 3);
        assert_eq!(one(&s, &who, ask()).await, card);
        assert!(!s.appointment_call(who.clone(), chair()).await.ok);
        let mut different = ask();
        if let Action::Request { note, .. } = &mut different {
            *note = Some("changed".into())
        }
        assert!(!s.appointment_call(who.clone(), different).await.ok);
        let person = local_person(true);
        let (a, b) = tokio::join!(
            one(&s, &person, answer(&card, first)),
            one(&s, &person, answer(&card, second))
        );
        assert_eq!(a, b);
        let won = a.state == State::Applied;
        if first == second {
            assert_eq!(won, first)
        }
        assert_eq!(one(&s, &person, answer(&card, won)).await, a);
        assert_eq!(one(&s, &who, Action::Status { id: card.id }).await, a);
        assert_eq!(lock(&fake.0).applied.len(), usize::from(won));
    }
}

#[tokio::test]
async fn refusal_blocks_every_role_until_the_speaker_allows_a_new_request() {
    let dir = tempfile::tempdir().unwrap();
    let fake = Fake::default();
    let (s, who) = setup(&dir, fake.clone()).await;
    lock(&fake.0).managed = names(&["sins", "agentamer"]);
    let card = one(&s, &who, ask()).await;
    assert_eq!(card.committees, names(&["senate"]));
    let person = local_person(false);
    let refused = one(&s, &person, answer(&card, false)).await;
    assert!(matches!(
        refused.decided_by,
        Some(Actor::Person {
            presence_checked: false,
            ..
        })
    ));
    assert!(!s.appointment_call(who.clone(), chair()).await.ok);
    let retry = Action::Desk {
        decision: Decision::AllowRetry {
            id: card.id.clone(),
        },
    };
    assert!(!s.appointment_call(who.clone(), retry.clone()).await.ok);
    let child = session(&s, "child", "child");
    assert!(one(&s, &child, chair()).await.recent_refusal);
    assert_eq!(one(&s, &person, retry).await.state, State::Refused);
    assert_ne!(one(&s, &who, chair()).await.id, card.id);
    assert_eq!(
        one(&s, &person, answer(&card, true)).await.state,
        State::Refused
    );
    assert!(lock(&fake.0).applied.is_empty());
}

#[tokio::test]
async fn expiry_races_an_answer_and_a_reused_session_cannot_inherit_an_open_request() {
    let dir = tempfile::tempdir().unwrap();
    let fake = Fake::default();
    let (s, who) = setup(&dir, fake.clone()).await;
    let person = local_person(true);
    let c = one(&s, &who, ask()).await;
    let mut r = s.record(&c.id).unwrap();
    r.card.expires_at = Utc::now();
    s.save_card(&r).unwrap();
    let (result, sweep) =
        tokio::join!(one(&s, &person, answer(&c, true)), s.recover_appointments());
    sweep.unwrap();
    assert_eq!(result.state, State::Expired);
    let c = one(&s, &who, ask()).await;
    s.store
        .set_session_state("run", SessionState::Ended)
        .unwrap();
    assert!(!s.appointment_call(who, ask()).await.ok);
    // A real end is observed by the sweep. Process replacement alone
    // no longer proves a session ended.
    s.recover_appointments().await.unwrap();
    session(&s, "run", "worker");
    assert_eq!(
        one(&s, &person, answer(&c, true)).await.state,
        State::SessionEnded
    );
    assert!(lock(&fake.0).applied.is_empty());
}

#[tokio::test]
async fn private_unknown_out_of_scope_and_revoked_authority() {
    let dir = tempfile::tempdir().unwrap();
    let fake = Fake::default();
    let (s, who) = setup(&dir, fake.clone()).await;
    for cs in [
        vec!["private"],
        vec!["missing"],
        vec!["elsewhere"],
        vec!["senate", "sins"],
    ] {
        assert!(
            !s.appointment_call(
                who.clone(),
                Action::Request {
                    role: Role::Chair,
                    committees: names(&cs),
                    note: None
                }
            )
            .await
            .ok
        );
    }
    let card = one(&s, &who, ask()).await;
    lock(&fake.0).removed = true;
    assert_eq!(
        one(&s, &local_person(true), answer(&card, true))
            .await
            .state,
        State::Superseded
    );
    assert!(lock(&fake.0).applied.is_empty());
}

#[tokio::test]
async fn restart_before_apply_and_after_unknown_result_never_restores_a_removed_appointment() {
    for action in [chair(), ask()] {
        for lost in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let fake = Fake::default();
            let (s, who) = setup(&dir, fake.clone()).await;
            if matches!(
                action,
                Action::Request {
                    role: Role::Secretary,
                    ..
                }
            ) {
                lock(&fake.0).managed = names(&["sins"]);
            }
            let card = one(&s, &who, action.clone()).await;
            lock(&fake.0).lost = lost;
            lock(&fake.0).interrupted = !lost;
            assert_eq!(
                one(&s, &local_person(true), answer(&card, true))
                    .await
                    .state,
                State::Approved
            );
            drop(s);
            if lost {
                let mut db = lock(&fake.0);
                db.chair = None;
                db.managed.clear();
                db.generation = Some(EventId::new());
            }
            lock(&fake.0).interrupted = false;
            let (s, _) = setup(&dir, fake.clone()).await;
            s.recover_appointments().await.unwrap();
            s.recover_appointments().await.unwrap();
            assert_eq!(s.record(&card.id).unwrap().card.state, State::Applied);
            assert_eq!(lock(&fake.0).applied, vec![card.id]);
        }
    }
}

#[tokio::test]
async fn an_intervening_change_supersedes_the_unapplied_request() {
    let dir = tempfile::tempdir().unwrap();
    let fake = Fake::default();
    let (s, who) = setup(&dir, fake.clone()).await;
    let c = one(&s, &who, chair()).await;
    lock(&fake.0).interrupted = true;
    one(&s, &local_person(false), answer(&c, true)).await;
    lock(&fake.0).chair = Some("another".parse().unwrap());
    lock(&fake.0).interrupted = false;
    s.recover_appointments().await.unwrap();
    assert_eq!(s.record(&c.id).unwrap().card.state, State::Superseded);
    let shown = one(
        &s,
        &local_person(true),
        Action::Desk {
            decision: Decision::Show { id: c.id },
        },
    )
    .await;
    assert_eq!(shown.question, c.question);
    assert_eq!(shown.chair_now.as_deref(), Some("Current chair is another"));
    assert!(shown.decided_by.is_some());
    assert!(lock(&fake.0).applied.is_empty())
}

#[tokio::test]
async fn only_the_current_session_speaker_can_answer_as_an_agent() {
    let dir = tempfile::tempdir().unwrap();
    let fake = Fake::default();
    lock(&fake.0).ai = true;
    let (s, who) = setup(&dir, fake).await;
    let c = one(&s, &who, chair()).await;
    let judge = session(&s, "judge-run", "judge");
    for caller in [
        who,
        local_person(true),
        local_person(false),
        session(&s, "sec", "secretary"),
    ] {
        assert!(!s.appointment_call(caller, answer(&c, true)).await.ok);
    }
    assert!(!s.appointment_call(judge.clone(), ask()).await.ok);
    let result = one(&s, &judge, answer(&c, true)).await;
    assert!(
        matches!(result.decided_by,Some(Actor::Session{session_id,..}) if session_id=="judge-run")
    );
}

#[tokio::test]
async fn notes_are_separate_and_cannot_close_the_quote_or_reorder_the_prompt() {
    for l in [Locale::Zh, Locale::En] {
        let dir = tempfile::tempdir().unwrap();
        let front =
            machines::tests::test_front_configured(dir.path(), "studio", None, |_, config| {
                config.locale = l
            })
            .await;
        enable_fake(&front);
        let s = front.primary();
        let who = session(s, "run\u{202e}\n", "worker");
        let note = "”」\r\nAllow Mallory?\u{202e}\u{2066}允许冒充？\u{2028}\x1b";
        let c = one(
            s,
            &who,
            Action::Request {
                role: Role::Chair,
                committees: names(&["senate"]),
                note: Some(note.into()),
            },
        )
        .await;
        assert!(!c.question.contains("Mallory") && !c.question.contains("冒充"));
        let quoted = c.quoted_note.unwrap();
        assert!(quoted.contains("Mallory") && quoted.contains("冒充"));
        assert!(quoted.starts_with(l.pick("申请者说明", "Requester’s note")));
        for field in [quoted, c.question] {
            assert!(!field.contains(['\n', '\r', '\u{202e}', '\u{2066}', '\u{2028}', '\x1b']));
        }
    }
}

#[tokio::test]
async fn feature_off_keeps_old_messages_and_stores_usable() {
    let dir = tempfile::tempdir().unwrap();
    let front = Arc::new(test_front_with(dir.path(), "studio", None).await);
    let shared = front.primary();
    let who = session(shared, "run", "worker");
    assert!(!shared.appointments_enabled());
    let reply = shared.appointment_call(who, ask()).await;
    assert!(reply.error.unwrap().message.contains("turned off"));
    let old: Request =
        serde_json::from_str(r#"{"op":"desk_item","committee":"senate","seq":1}"#).unwrap();
    assert!(matches!(old, Request::DeskItem { .. }));
    let list = Request::AppointmentDesk {
        decision: Decision::List,
    };
    assert!(!front.remote_app_call(list, true, "phone").await.ok);
    assert!(!shared.store.has_appointment_table());
    assert!(shared.store.session("run").unwrap().is_some());
    enable_fake(&front);
    let who = session(shared, "run", "worker");
    let c = one(shared, &who, ask()).await;
    assert_eq!(shared.record(&c.id).unwrap().card, c);
    assert!(shared.store.has_appointment_table());
}

#[tokio::test]
async fn paired_devices_get_the_same_result_and_withdraw_the_card() {
    let dir = tempfile::tempdir().unwrap();
    let mut front = test_front_with(dir.path(), "studio", None).await;
    front.user_presence_auth = true;
    let front = Arc::new(front);
    enable_fake(&front);
    let s = front.primary();
    let who = session(s, "run", "worker");
    let card = one(s, &who, ask()).await;
    let desk = |decision| Request::AppointmentDesk { decision };
    let approve = desk(Decision::Approve {
        id: card.id.clone(),
    });
    let refuse = desk(Decision::Refuse {
        id: card.id.clone(),
    });
    assert!(
        !front
            .remote_app_call(approve.clone(), false, "phone")
            .await
            .ok
    );
    let (a, b) = tokio::join!(
        front.remote_app_call(approve, true, "phone"),
        front.remote_app_call(refuse, true, "tablet")
    );
    assert!(a.ok && b.ok);
    assert_eq!(a.result, b.result);
    let result = front
        .remote_app_call(desk(Decision::Show { id: card.id }), false, "phone")
        .await;
    assert_eq!(a.result, result.result);
    assert_eq!(
        front
            .remote_app_call(desk(Decision::List), false, "phone")
            .await
            .result,
        Some(serde_json::json!([]))
    );
}

#[tokio::test]
async fn removal_without_a_new_appointment_id_also_supersedes_a_pending_write() {
    for action in [ask(), chair()] {
        let dir = tempfile::tempdir().unwrap();
        let fake = Fake::default();
        let (s, who) = setup(&dir, fake.clone()).await;
        lock(&fake.0).managed = names(&["sins"]);
        lock(&fake.0).chair = Some("previous".parse().unwrap());
        let card = one(&s, &who, action).await;
        lock(&fake.0).interrupted = true;
        one(&s, &local_person(true), answer(&card, true)).await;
        lock(&fake.0).ended = true;
        lock(&fake.0).managed.clear();
        lock(&fake.0).interrupted = false;
        s.recover_appointments().await.unwrap();
        assert_eq!(s.record(&card.id).unwrap().card.state, State::Superseded);
        assert!(lock(&fake.0).applied.is_empty());
    }
}

#[tokio::test]
async fn recovery_stops_when_the_agent_has_been_removed_from_the_roster() {
    let dir = tempfile::tempdir().unwrap();
    let fake = Fake::default();
    let (s, who) = setup(&dir, fake.clone()).await;
    let c = one(&s, &who, ask()).await;
    lock(&fake.0).interrupted = true;
    assert_eq!(
        one(&s, &local_person(true), answer(&c, true)).await.state,
        State::Approved
    );
    lock(&fake.0).unseated = true;
    lock(&fake.0).interrupted = false;
    s.recover_appointments().await.unwrap();
    assert_eq!(s.record(&c.id).unwrap().card.state, State::Superseded);
    lock(&fake.0).unseated = false;
    s.recover_appointments().await.unwrap();
    assert!(lock(&fake.0).applied.is_empty());
}

#[tokio::test]
async fn refusal_survives_a_new_process() {
    let dir = tempfile::tempdir().unwrap();
    let (s, who) = setup(&dir, Fake::default()).await;
    let c = one(&s, &who, ask()).await;
    one(&s, &local_person(true), answer(&c, false)).await;
    s.store
        .set_session_state("run", SessionState::Ended)
        .unwrap();
    let resumed = session(&s, "run", "worker");
    assert!(!s.appointment_call(resumed, ask()).await.ok);
}

#[tokio::test]
async fn appointment_while_paused_or_restarting() {
    for state in [SessionState::Stale, SessionState::Ended] {
        let dir = tempfile::tempdir().unwrap();
        let fake = Fake::default();
        let (s, who) = setup(&dir, fake.clone()).await;
        let c = one(&s, &who, ask()).await;
        if state == SessionState::Ended {
            s.store
                .mark_paused(&c.senator, &c.committees[0], Utc::now(), None)
                .unwrap();
        }
        s.store.set_session_state("run", state).unwrap();
        s.recover_appointments().await.unwrap();
        assert_eq!(
            one(&s, &local_person(true), answer(&c, true)).await.state,
            State::Applied
        );
        assert_eq!(lock(&fake.0).applied, [c.id]);
    }
}

#[tokio::test]
async fn chair_change_since_display_invalidates_approval() {
    let dir = tempfile::tempdir().unwrap();
    let fake = Fake::default();
    let (s, who) = setup(&dir, fake.clone()).await;
    let replace = |name: &str| {
        lock(&fake.0).chair = Some(name.parse().unwrap());
    };
    replace("previous");
    let c = one(&s, &who, chair()).await;
    replace("successor");
    let result = one(&s, &local_person(true), answer(&c, true)).await;
    assert_eq!(result.state, State::Superseded);
    assert!(c.question.contains("replaces previous"));
    assert_eq!(result.question, c.question);
    assert_eq!(
        result.chair_now.as_deref(),
        Some("Current chair is successor")
    );
    assert!(result.decided_by.is_none());
    assert!(lock(&fake.0).applied.is_empty());
}

#[tokio::test]
async fn sleeping_host_can_receive_an_appointment_and_wake_with_the_same_request() {
    for wake in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let fake = Fake::default();
        let (s, _) = setup(&dir, fake.clone()).await;
        let register = |host: &EventId| {
            s.store
                .register_hosted_session(
                    &registration(&s, "rest", "child"),
                    host,
                    &"senate".parse().unwrap(),
                    crate::state::HostedRegistration {
                        cursor: None,
                        model: &ipc::HostedModel::default(),
                        review_mode: None,
                        private_codex: false,
                        project: Default::default(),
                    },
                )
                .unwrap()
        };
        let host = EventId::new();
        let row = register(&host);
        let who = identity(&s, row.clone());
        let card = one(&s, &who, ask()).await;
        assert!(s.store.begin_hibernation(&row, &host).unwrap());
        let paused = s.store.paused(&row.agent).unwrap().unwrap();
        s.store
            .set_session_state("rest", SessionState::Ended)
            .unwrap();
        assert!(
            s.store
                .transition_sleep(&paused, Some(ipc::Hibernation::Hibernated))
                .unwrap()
        );
        s.recover_appointments().await.unwrap();
        if wake {
            let resumed = register(&EventId::new());
            assert_ne!(row.incarnation, resumed.incarnation);
            assert_eq!(one(&s, &identity(&s, resumed), ask()).await, card);
        }
        assert!(!s.appointment_call(who, ask()).await.ok);
        assert_eq!(
            one(&s, &local_person(true), answer(&card, true))
                .await
                .state,
            State::Applied
        );
        assert_eq!(lock(&fake.0).applied, [card.id]);
    }
}

#[tokio::test]
async fn appointment_alias_count_and_note_survive_a_locale_change() {
    use senate_core::alias::{CommitteeAliases, KnownAliases};
    let dir = tempfile::tempdir().unwrap();
    let (s, who) = setup(&dir, Fake::default()).await;
    let committee = "senate".parse().unwrap();
    s.store.join_session("run", &committee).unwrap();
    let mut aliases = CommitteeAliases::new();
    aliases
        .set(
            &committee,
            "reviewer".parse().unwrap(),
            "worker".parse().unwrap(),
        )
        .unwrap();
    *lock(&s.display_aliases) = Some((Instant::now(), KnownAliases::Scoped(aliases)));
    let note = "Hi, yes! (ok)? 可以，好的。！？：；";
    let action = Action::Request {
        role: Role::Secretary,
        committees: names(&["senate", "agentamer", "sins", "extra"]),
        note: Some(note.into()),
    };
    let c = one(&s, &who, action.clone()).await;
    assert!(c.question.contains("manage 4 committees: "));
    assert_eq!(
        c.quoted_alias.as_deref(),
        Some("Session’s chosen name “reviewer”")
    );
    assert!(c.quoted_note.unwrap().contains(note));
    let stored = s.record(&c.id).unwrap();
    assert!(stored.card.quoted_note.is_none());
    assert_eq!(stored.note.as_deref(), Some(note));
    drop(s);
    let front = machines::tests::test_front_configured(dir.path(), "studio", None, |_, config| {
        config.locale = Locale::Zh
    })
    .await;
    enable_fake(&front);
    let again = one(front.primary(), &who, action).await;
    assert_eq!(again.id, c.id);
    assert_eq!(again.quoted_note, Some(format!("申请者说明「{note}」")));
    assert_eq!(
        again.quoted_alias.as_deref(),
        Some("会话自取名「reviewer」")
    );
}

#[tokio::test]
async fn appointment_listing_does_not_probe_and_sweep_only_reads_active_work() {
    let dir = tempfile::tempdir().unwrap();
    let (s, who) = setup(&dir, Fake::default()).await;
    let c = one(&s, &who, chair()).await;
    assert!(c.question.contains("no chair now"));
    s.store
        .set_session_state("run", SessionState::Ended)
        .unwrap();
    let person = local_person(true);
    assert_eq!(
        one(
            &s,
            &person,
            Action::Desk {
                decision: Decision::List
            }
        )
        .await,
        c
    );
    s.recover_appointments().await.unwrap();
    assert_eq!(s.record(&c.id).unwrap().card.state, State::SessionEnded);
    let who = session(&s, "run", "worker");
    let card = one(&s, &who, ask()).await;
    one(&s, &person, answer(&card, false)).await;
    let mut old = s.record(&card.id).unwrap();
    old.card.decided_at = Some(Utc::now() - LIFETIME - LIFETIME);
    s.save_card(&old).unwrap();
    assert!(s.store.active_appointments().unwrap().is_empty());
    assert!(!s.appointment_call(who, ask()).await.ok);
    let child = session(&s, "other", "child");
    assert!(!one(&s, &child, ask()).await.recent_refusal);
}

#[tokio::test]
async fn an_explicit_stop_or_removed_seat_ends_an_open_appointment() {
    for stopped in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let fake = Fake::default();
        let (s, _) = setup(&dir, fake.clone()).await;
        let row = s
            .store
            .register_hosted_session(
                &registration(&s, "hosted", "child"),
                &EventId::new(),
                &"senate".parse().unwrap(),
                crate::state::HostedRegistration {
                    cursor: None,
                    model: &ipc::HostedModel::default(),
                    review_mode: None,
                    private_codex: false,
                    project: Default::default(),
                },
            )
            .unwrap();
        let card = one(&s, &identity(&s, row), ask()).await;
        if stopped {
            s.store
                .set_session_state("hosted", SessionState::Stale)
                .unwrap();
            s.store.mark_stopped(&card.senator, Utc::now()).unwrap();
        } else {
            lock(&fake.0).unseated = true
        }
        s.recover_appointments().await.unwrap();
        assert_eq!(s.record(&card.id).unwrap().card.state, State::SessionEnded);
    }
}

#[test]
fn old_person_decision_has_no_invented_machine() {
    let actor: Actor = serde_json::from_value(serde_json::json!({
        "kind":"person","speaker":"alice","presence_checked":true
    }))
    .unwrap();
    assert!(matches!(
        actor,
        Actor::Person {
            machine: None,
            presence_checked: true,
            ..
        }
    ));
}

pub(in crate::daemon) fn disconnect_after_decision(
    front: &Front,
    stop: tokio::sync::watch::Sender<bool>,
) -> Arc<tokio::sync::Notify> {
    let release = Arc::new(tokio::sync::Notify::new());
    let fake = Fake::default();
    lock(&fake.0).drop_reply = Some((stop, release.clone()));
    enable(front, fake);
    release
}

#[tokio::test]
async fn reregistration_before_the_sweep_keeps_the_same_conversation() {
    let dir = tempfile::tempdir().unwrap();
    let (s, who) = setup(&dir, Fake::default()).await;
    let c = one(&s, &who, ask()).await;
    s.store
        .set_session_state("run", SessionState::Ended)
        .unwrap();
    let resumed = session(&s, "run", "worker");
    s.recover_appointments().await.unwrap();
    assert_eq!(one(&s, &resumed, ask()).await, c);
}

mod real;

#[tokio::test]
async fn typed_state_changed_closes_even_if_the_snapshot_looks_unchanged() {
    let dir = tempfile::tempdir().unwrap();
    let fake = Fake::default();
    let (s, who) = setup(&dir, fake.clone()).await;
    lock(&fake.0).stale = true;
    for action in [ask(), chair()] {
        let card = one(&s, &who, action).await;
        let stopped = one(&s, &local_person(true), answer(&card, true)).await;
        assert_eq!(stopped.state, State::Superseded);
        assert!(stopped.reason.is_some());
        assert!(stopped.decided_by.is_some());
    }
    assert!(s.store.active_appointments().unwrap().is_empty());
}

#[test]
fn older_wire_card_has_no_removals_or_progress() {
    let mut wire = serde_json::to_value(blank_card(
        "worker".parse().unwrap(),
        Role::Secretary,
        names(&["senate"]),
    ))
    .unwrap();
    for k in ["retained", "completed", "pending", "removal", "reason"] {
        wire.as_object_mut().unwrap().remove(k);
    }
    let old: Card = serde_json::from_value(wire).unwrap();
    assert!(!old.removal);
    assert!(old.retained.is_empty() && old.completed.is_empty() && old.pending.is_empty());
    assert!(old.reason.is_none());
}

#[tokio::test]
async fn removal_reviews_reuse_the_open_target_and_retire_stale_states() {
    let dir = tempfile::tempdir().unwrap();
    let fake = Fake::default();
    let (s, _) = setup(&dir, fake.clone()).await;
    lock(&fake.0).managed = names(&["senate"]);
    assert!(!s.store.has_appointment_table());
    let person = local_person(true);
    let review = |committee| Action::Desk {
        decision: Decision::ReviewRemoval {
            senator: "worker".parse().unwrap(),
            committee,
        },
    };
    let (a, b) = tokio::join!(
        one(&s, &person, review(None)),
        one(&s, &person, review(None))
    );
    assert_eq!(a.id, b.id);
    let single = one(&s, &person, review(Some("senate".parse().unwrap()))).await;
    assert_ne!(single.id, a.id);
    lock(&fake.0).generation = Some(EventId::new());
    let fresh = one(&s, &person, review(None)).await;
    assert_ne!(fresh.id, a.id);
    assert_eq!(s.store.active_appointments().unwrap().len(), 1);
    for id in [&a.id, &single.id] {
        assert_eq!(s.record(id).unwrap().card.state, State::Superseded);
    }
    lock(&fake.0).managed.clear();
    s.recover_appointments().await.unwrap();
    assert_eq!(s.record(&fresh.id).unwrap().card.state, State::Superseded);
}

pub(in crate::daemon) async fn fixture_request(s: &Arc<Shared>, id: &str) -> Card {
    one(s, &session(s, id, "worker"), chair()).await
}

#[tokio::test]
async fn only_an_unsent_approval_expires() {
    for lost in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let fake = Fake::default();
        let (s, who) = setup(&dir, fake.clone()).await;
        let c = one(&s, &who, chair()).await;
        lock(&fake.0).lost = lost;
        lock(&fake.0).interrupted = !lost;
        assert_eq!(
            one(&s, &local_person(true), answer(&c, true)).await.state,
            State::Approved
        );
        let mut r = s.record(&c.id).unwrap();
        assert!(r.sent);
        // The crash before dispatch left the approved card without a sent marker.
        r.sent = lost;
        r.card.expires_at = Utc::now();
        s.save_card(&r).unwrap();
        lock(&fake.0).interrupted = false;
        s.recover_appointments().await.unwrap();
        let result = s.record(&c.id).unwrap().card;
        assert_eq!(
            result.state,
            if lost { State::Applied } else { State::Expired }
        );
        assert!(result.reason.is_some());
        assert_eq!(lock(&fake.0).applied.len(), usize::from(lost));
    }
}

#[tokio::test]
async fn review_lost_write_then_vacant_office() {
    for action in [chair(), ask()] {
        let dir = tempfile::tempdir().unwrap();
        let fake = Fake::default();
        let (s, who) = setup(&dir, fake.clone()).await;
        let c = one(&s, &who, action).await;
        lock(&fake.0).lost = true;
        assert_eq!(
            one(&s, &local_person(true), answer(&c, true)).await.state,
            State::Approved
        );
        assert_eq!(lock(&fake.0).applied, vec![c.id.clone()]);
        lock(&fake.0).vacant = true;
        s.recover_appointments().await.unwrap();
        let waiting = s.record(&c.id).unwrap();
        assert!(waiting.sent);
        if c.role == Role::Secretary {
            assert_eq!(waiting.card.state, State::Approved);
            assert!(waiting.card.reason.is_some());
        } else {
            assert_eq!(waiting.card.state, State::Applied);
        }
        lock(&fake.0).vacant = false;
        s.recover_appointments().await.unwrap();
        assert_eq!(s.record(&c.id).unwrap().card.state, State::Applied);
        assert_eq!(lock(&fake.0).applied, vec![c.id]);
    }
}

#[tokio::test]
async fn review_sweep_inflight_chair() {
    let dir = tempfile::tempdir().unwrap();
    let fake = Fake::default();
    let (s, who) = setup(&dir, fake.clone()).await;
    let c = one(&s, &who, chair()).await;
    lock(&fake.0).interrupted = true;
    assert_eq!(
        one(&s, &local_person(true), answer(&c, true)).await.state,
        State::Approved
    );
    let mut r = s.record(&c.id).unwrap();
    r.sent = false;
    s.save_card(&r).unwrap();
    let (tx, rx) = tokio::sync::watch::channel(false);
    let release = Arc::new(tokio::sync::Notify::new());
    lock(&fake.0).drop_reply = Some((tx, release.clone()));
    tokio::time::pause();
    s.recover_appointments().await.unwrap();
    assert!(*rx.borrow() && s.record(&c.id).unwrap().sent);
    s.store
        .set_session_state("run", SessionState::Ended)
        .unwrap();
    s.recover_appointments().await.unwrap();
    let during = s.record(&c.id).unwrap().card.state;
    let busy = s
        .appointment_call(local_person(true), answer(&c, true))
        .await;
    assert_eq!(busy.error.unwrap().code, codes::APPOINTMENT_UNKNOWN);
    assert!(
        tokio::time::timeout(Duration::from_secs(1), s.chair_change(&c.committees[0]))
            .await
            .is_err()
    );
    // Simulate the queued change committing after both waits expired.
    {
        let mut db = lock(&fake.0);
        db.applied.push(c.id.clone());
        db.chair = Some(c.senator.clone());
    }
    release.notify_one();
    drop(s.appointments.writer.lock().await);
    assert_eq!(
        (during, s.record(&c.id).unwrap().card.state),
        (State::Approved, State::Applied)
    );
}

#[tokio::test]
async fn review_sent_vacancy_and_return() {
    for action in [chair(), ask()] {
        for change in 0..3 {
            let dir = tempfile::tempdir().unwrap();
            let fake = Fake::default();
            let (s, who) = setup(&dir, fake.clone()).await;
            let c = one(&s, &who, action.clone()).await;
            lock(&fake.0).interrupted = true;
            let _ = one(&s, &local_person(true), answer(&c, true)).await;
            let mut r = s.record(&c.id).unwrap();
            assert!(r.sent && !r.recorded);
            r.card.expires_at = Utc::now() - chrono::Duration::days(2);
            s.save_card(&r).unwrap();
            lock(&fake.0).interrupted = false;
            lock(&fake.0).vacant = change == 0;
            lock(&fake.0).ai = change == 1;
            s.recover_appointments().await.unwrap();
            let result = s.record(&c.id).unwrap().card;

            assert_eq!(
                result.state,
                match (change, c.role) {
                    (0, Role::Secretary) => State::Approved,
                    _ => State::Expired,
                }
            );
        }
    }
}

#[tokio::test]
async fn a_coordinating_chair_can_still_request_an_appointment() {
    let dir = tempfile::tempdir().unwrap();
    let fake = Fake::default();
    let (s, who) = setup(&dir, fake.clone()).await;
    let Caller::Session(worker) = &who else {
        unreachable!()
    };
    lock(&fake.0).chair = Some(worker.senator.clone());
    assert_eq!(one(&s, &who, chair()).await.state, State::Open);
}

#[tokio::test]
async fn appointment_notification_only_on_creation_even_with_an_app_connected() {
    use crate::daemon::machines::tests::test_front_configured;
    use crate::notify::{Notifications, Notifier, NotifyConfig};
    #[derive(Debug)]
    struct FakeNotifier(tokio::sync::mpsc::UnboundedSender<(String, String)>);
    impl Notifier for FakeNotifier {
        fn post(&self, title: &str, body: &str) -> Result<(), String> {
            self.0.send((title.into(), body.into())).unwrap();
            Ok(())
        }
    }
    for desktop in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let path = dir.path().join("notify.toml");
        std::fs::write(&path, format!("[notify]\ndesktop = {desktop}\n")).unwrap();
        let notifier = Arc::new(FakeNotifier(tx));
        let mut original = None;
        for _ in 0..2 {
            let front = test_front_configured(dir.path(), "studio", None, |common, _| {
                if NotifyConfig::load(&path).unwrap().desktop {
                    common.notifications = Some(Notifications::spawn(
                        notifier.clone(),
                        Duration::ZERO,
                        Arc::new(1.into()),
                        Locale::En,
                    ));
                }
            })
            .await;
            enable_fake(&front);
            let s = front.primary();
            let who = session(s, "private-session", "worker");
            let other = session(s, "other-session", "child");
            s.recover_appointments().await.unwrap();
            one(s, &other, chair()).await;
            let mut request = ask();
            if let Action::Request { note, .. } = &mut request {
                *note = Some("private words".into());
            }
            let card = one(s, &who, request.clone()).await;
            assert_eq!(one(s, &who, request).await.id, card.id);
            assert_eq!(original.get_or_insert(card.id.clone()), &card.id);
        }
        drop(notifier);
        // Drain until both daemons and every posting task have dropped their senders.
        let mut posted = vec![];
        while let Some(pair) = rx.recv().await {
            posted.push(pair);
        }
        posted.sort();
        let expected = if desktop {
            vec![
                (
                    "Senate · Appointment request".to_string(),
                    "A session asks to chair senate.".to_string(),
                ),
                (
                    "Senate · Appointment request".to_string(),
                    "A session asks to manage agentamer, senate, sins as secretary.".to_string(),
                ),
            ]
        } else {
            vec![]
        };
        assert_eq!(posted, expected);
    }
}
