use super::*;
use crate::ipc::{ConferenceRequest as C, Request};
use senate_core::{
    ConferenceSeatInput, ConferenceSummary, CreateConferenceRequest, Locator, Principal,
    RosterConfig, SeatedAgent,
};
use senate_server::{Administration, Server, ServerConfig, TokenConfig};

async fn fixture(
    home: &Path,
) -> anyhow::Result<(
    senate_server::Running,
    Arc<Shared>,
    SessionSelector,
    CommitteeId,
    CommitteeId,
)> {
    let office: CommitteeId = "office".parse()?;
    let project: CommitteeId = "project".parse()?;
    let actor = agent::session_name(Runtime::Claude, "conference-session");
    let chair: SenatorName = "lead".parse()?;
    let alice: Name = "alice".parse()?;
    let roster = RosterConfig {
        speaker: Some("senator::alice".parse().unwrap()),
        secretaries: Default::default(),
        execution_proxies: Default::default(),
        principals: vec![Principal::new(alice.clone())],
        agents: [actor.clone(), chair.clone()]
            .map(|agent| SeatedAgent::new(agent, alice.clone()))
            .into(),
    };
    let server = Server::builder(
        ServerConfig::new(
            roster,
            vec![TokenConfig::with_token(alice.clone(), "test-token")],
        ),
        Arc::new(senate_log::MemoryStore::new()),
    )
    .with_administration(Administration::ServicesAndGovernance)
    .local_person(alice)
    .start()
    .await?;
    let admin = server.admin().unwrap();
    for (committee, author) in [(&office, &actor), (&project, &chair)] {
        admin
            .append(NewEvent::new(
                committee.clone(),
                Kind::Note,
                Address::senator(author),
                "ready",
            ))
            .await?;
    }
    admin.set_chair(&project, chair).await?;
    let bridge = server.local_bridge.clone().unwrap();
    let mut shared = conference_fixture(home);
    Arc::get_mut(&mut shared).unwrap().api = ApiClient::with_local_transport(
        "http://fixture.invalid",
        Arc::new(move |request| {
            let bridge = bridge.clone();
            async move { bridge.send(request).await }.boxed()
        }),
    )?;
    let row = conference_session(home, &actor, &office);
    shared.store.upsert_session(&row)?;
    Ok((
        server,
        shared,
        SessionSelector {
            session_id: Some(row.session_id),
            claude_pid: None,
        },
        office,
        project,
    ))
}

fn seats(project: CommitteeId) -> Vec<ConferenceSeatInput> {
    vec![ConferenceSeatInput {
        target: Locator::on(project, Address::Chair),
    }]
}

fn review_of(
    project: CommitteeId,
    review: senate_core::conference::ConferenceReview,
) -> CreateConferenceRequest {
    CreateConferenceRequest {
        topic: "review".into(),
        seats: seats(project),
        review,
        profile: None,
        linked_threads: vec![],
        from: None,
    }
}

fn convened(reply: Reply) -> Result<ConferenceSummary, IpcError> {
    match reply.error {
        Some(error) => Err(error),
        None => {
            serde_json::from_value(reply.result.unwrap_or_default()).map_err(IpcError::internal)
        }
    }
}

#[tokio::test]
async fn conference_reads_follow_the_session() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let (_server, s, owner, office, project) = fixture(home.path()).await?;
    let request = review_of(project.clone(), Default::default());
    let room = convened(s.on_conference_convene(&owner, request, None).await)?;
    assert_eq!(room.origin.as_ref(), Some(&office));
    let mut chair = conference_session(home.path(), &"lead".parse()?, &project);
    chair.session_id = "lead".into();
    s.store.upsert_session(&chair)?;
    let seated = SessionSelector {
        session_id: Some(chair.session_id.clone()),
        claude_pid: None,
    };
    s.on_conference_rsvp(
        &seated,
        room.id.clone(),
        senate_core::ConferenceRsvpAction::Attend {
            target: Some(room.seats[0].target.clone()),
            participant: None,
        },
    )
    .await?;
    s.on_conference_start(&owner, room.id.clone()).await?;
    let post = s
        .on_conference_post(&owner, room.id.clone(), "seated only".into(), vec![])
        .await?;
    let stream = room.id.as_committee_id();
    for caller in [&owner, &seated, &SessionSelector::default()] {
        let reply = s
            .on_thread(caller, Some(stream.clone()), post.response.event.seq, false)
            .await?;
        assert_eq!(reply.events[0].body, "seated only");
    }
    let mut row = conference_session(home.path(), &"other".parse()?, &"elsewhere".parse()?);
    row.session_id = "other".into();
    s.store.upsert_session(&row)?;
    let session = SessionSelector {
        session_id: Some(row.session_id.clone()),
        claude_pid: None,
    };
    let get = || {
        s.dispatch(Request::Conference(C::Get {
            session: session.clone(),
            id: room.id.clone(),
        }))
    };
    let read = || {
        s.dispatch(Request::Conference(C::Read {
            session: session.clone(),
            id: room.id.clone(),
            after: Seq::ZERO,
        }))
    };
    // A room is a stream like a committee. The server keeps other reads out.
    let search = s
        .on_search(&session, Some(stream.clone()), "seated".into(), None)
        .await;
    let memory = s
        .on_memory(&session, Some(stream.clone()), "seated".into(), None, false)
        .await;
    for refused in [search.unwrap_err(), memory.unwrap_err()] {
        assert!(refused.message.contains("403"), "{}", refused.message);
    }
    assert!(s.on_conference_list(&session).await?.conferences.is_empty());
    let hidden = get().await.error.unwrap();
    let missing = s
        .on_conference_get(&session, senate_core::ConferenceId::fresh())
        .await
        .unwrap_err();
    assert_eq!(hidden.code, missing.code);
    assert_eq!(
        hidden.message.replace(room.id.as_str(), ""),
        missing.message.split("conf-").next().unwrap()
    );
    assert_eq!(
        s.on_thread(
            &session,
            Some(stream.clone()),
            post.response.event.seq,
            false
        )
        .await
        .unwrap_err(),
        hidden
    );
    assert_eq!(read().await.error, Some(hidden.clone()));
    assert!(s.on_conference_get(&owner, room.id.clone()).await.is_ok());
    assert!(
        s.on_conference_get(&Default::default(), room.id.clone())
            .await
            .is_ok()
    );
    let closed = s
        .on_conference_adjourn(
            &owner,
            room.id.clone(),
            "internal".into(),
            vec!["decision".into()],
            vec![],
            senate_core::conference::DecisionOptions {
                record_decision: true,
                decision_summary: Some("published".into()),
            },
        )
        .await?;
    let expected = serde_json::json!({
        "id":room.id, "topic":"review", "origin":office, "state":"adjourned",
        "adjourned_at":closed.adjourned_at, "summary":"published", "decisions":["decision"]
    });
    assert_eq!(get().await.result.as_ref(), Some(&expected));
    assert_eq!(read().await.result.as_ref(), Some(&expected));
    for c in [&project, &office] {
        s.store.set_joined_committee(&row.session_id, Some(c))?;
        assert!(
            s.on_thread(
                &session,
                Some(stream.clone()),
                post.response.event.seq,
                false
            )
            .await
            .is_err()
        );
        let detail = read().await.result.unwrap();
        assert!(detail["events"].as_array().unwrap().is_empty());
        assert_eq!(detail["seats"].as_array().unwrap().len(), 1);
    }
    s.store
        .set_joined_committee(&row.session_id, Some(&project))?;
    s.on_set_committee_visibility(
        office.clone(),
        ipc::CommitteeVisibilityOp::MakePrivate,
        None,
    )
    .await?;
    assert_eq!(get().await.error, Some(hidden));
    assert!(
        s.on_thread(
            &seated,
            Some(stream.clone()),
            post.response.event.seq,
            false
        )
        .await
        .is_ok()
    );
    assert!(s.on_conference_list(&session).await?.conferences.is_empty());
    let request = review_of(project, Default::default());
    assert!(!s.on_conference_convene(&owner, request, None).await.ok);
    Ok(())
}

#[test]
fn room_reads_without_session_require_the_operator() {
    let id = senate_core::ConferenceId::fresh();
    for session in [
        SessionSelector::default(),
        SessionSelector {
            session_id: Some("caller".into()),
            claude_pid: None,
        },
    ] {
        for request in [
            Request::Conference(C::List {
                session: session.clone(),
            }),
            Request::Conference(C::Get {
                session: session.clone(),
                id: id.clone(),
            }),
            Request::Conference(C::Read {
                session: session.clone(),
                id: id.clone(),
                after: Seq::ZERO,
            }),
            Request::Thread {
                session: session.clone(),
                committee: Some(id.as_committee_id()),
                thread: Seq(1),
                mark_seen: false,
            },
        ] {
            assert_eq!(
                approval_guard::person_only(&request).is_some(),
                session == SessionSelector::default()
            );
            assert!(!approval_guard::refused_behind_ssh(&request));
        }
    }
}

#[tokio::test]
async fn convening_needs_the_actual_origin() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let (_server, s, mut owner, _, project) = fixture(home.path()).await?;
    let mut review = senate_core::conference::ConferenceReview {
        origin: Some(project.clone()),
        ..Default::default()
    };
    for bound in [true, false] {
        if !bound {
            let mut row = conference_session(home.path(), &"unbound".parse()?, &project);
            row.inferred_committee = None;
            row.session_id = "unbound".into();
            s.store.upsert_session(&row)?;
            owner.session_id = Some(row.session_id);
            review.origin = None;
        }
        let request = review_of(project.clone(), review.clone());
        let err = convened(s.on_conference_convene(&owner, request, None).await).unwrap_err();
        assert_eq!(
            err.code,
            if bound {
                ipc::codes::BAD_REQUEST
            } else {
                ipc::codes::NOT_JOINED
            }
        );
    }
    Ok(())
}

#[tokio::test]
async fn scoped_reads_keep_the_callers_committee_when_targeting_another() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let (_server, s, caller, _, project) = fixture(home.path()).await?;
    let thread = || s.on_thread(&caller, Some(project.clone()), Seq(1), false);
    let inbox = || s.on_inbox(&caller, Some(project.clone()), None, false);
    let directory = || {
        s.dispatch(Request::Directory {
            session: caller.clone(),
            query: None,
            committee: Some(project.clone()),
        })
    };
    thread().await?;
    inbox().await?;
    assert_eq!(
        directory().await.result.unwrap()["committees"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    s.on_set_committee_visibility(
        project.clone(),
        ipc::CommitteeVisibilityOp::MakePrivate,
        None,
    )
    .await?;
    assert!(thread().await.is_err());
    assert!(inbox().await.is_err());
    assert_eq!(
        directory().await.result.unwrap()["committees"],
        serde_json::json!([])
    );
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn whoami_verifies_one_snapshot_without_naming_other_sessions() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let (_server, s, caller, office, _) = fixture(home.path()).await?;
    let front = Front::new(s.clone(), s.relay.clone(), s.watch.clone(), Arc::default());
    let pid = std::process::id();
    let owner =
        kernel_process::BoundProcess::capture(kernel_process::inspect(pid).unwrap().identity)
            .unwrap();
    let id = caller.session_id.as_deref().unwrap();
    s.store.claim_native_process(id, &owner, false)?;
    let verified = front.whoami(Some(pid), &caller, codes::BAD_REQUEST).await?;
    assert_eq!(verified.identity.caller.committee, Some(office.clone()));
    assert_eq!(verified.identity.reason, None);
    let mut other = conference_session(home.path(), &"unbound".parse()?, &office);
    other.inferred_committee = None;
    other.session_id = "unbound-secret".into();
    s.store.upsert_session(&other)?;
    s.store
        .claim_native_process(&other.session_id, &owner, false)?;
    let error = front.caller_session(Some(pid)).unwrap_err();
    assert_eq!(error.reason, Some(ipc::IdentityReason::Ambiguous));
    assert!(error.message.contains("Retry"));
    let denied = front
        .whoami(None, &caller, codes::BAD_REQUEST)
        .await
        .unwrap_err();
    assert_eq!(denied.reason, Some(ipc::IdentityReason::Unregistered));
    for err in [denied, error] {
        let json = serde_json::to_string(&err)?;
        for private in [office.as_str(), id, &other.session_id] {
            assert!(!json.contains(private));
        }
    }
    let explicit = SessionSelector {
        session_id: Some(other.session_id),
        claude_pid: None,
    };
    let identity = front
        .whoami(Some(pid), &explicit, codes::BAD_REQUEST)
        .await?
        .identity;
    assert_eq!(identity.reason, Some(ipc::IdentityReason::Unbound));
    assert!(identity.next_step.unwrap().contains("join(committee)"));
    s.store
        .set_joined_committee(explicit.session_id.as_deref().unwrap(), Some(&office))?;
    let permission = s.chairing(&explicit).await.err().unwrap();
    assert_eq!(permission.code, codes::NOT_CHAIRING);
    assert_eq!(
        permission.reason,
        Some(ipc::IdentityReason::PermissionDenied)
    );
    Ok(())
}

#[tokio::test]
async fn only_person_thread_reads_advance_seen() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let (_server, s, caller, office, _) = fixture(home.path()).await?;
    let agent = s.resolve_with_activity(&caller, false)?.agent;
    let read = |session, mark_seen| {
        s.dispatch(Request::Thread {
            session,
            committee: Some(office.clone()),
            thread: Seq(1),
            mark_seen,
        })
    };
    let session_read = read(caller.clone(), false).await;
    assert!(session_read.ok, "{:?}", session_read.error);
    assert!(s.store.seen(&office)?.is_empty());
    assert!(!s.store.has_cursor(&agent, &office)?);
    s.on_inbox(&caller, Some(office.clone()), None, true)
        .await?;
    assert!(s.store.seen(&office)?.is_empty());
    assert!(!s.store.has_cursor(&agent, &office)?);
    // Even a mixed request admitted by an operator must not turn a
    // session-scoped view into the person's read receipt.
    assert!(read(caller, true).await.ok);
    assert!(s.store.seen(&office)?.is_empty());
    assert!(read(SessionSelector::default(), false).await.ok);
    assert!(s.store.seen(&office)?.is_empty());
    let person_read = read(SessionSelector::default(), true).await;
    assert!(person_read.ok, "{:?}", person_read.error);
    let thread: ipc::ThreadReply = serde_json::from_value(person_read.result.unwrap())?;
    let last = thread.events.last().unwrap().seq;
    assert_eq!(s.store.seen(&office)?, vec![(thread.root, last)]);
    assert!(!s.store.has_cursor(&agent, &office)?);
    Ok(())
}
