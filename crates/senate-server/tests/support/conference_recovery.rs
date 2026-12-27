// Exercise the HTTP boundary and supervised writers with identical requests on
// both routes. The unkeyed retries here are controls, never client behaviour.
use super::*;
use eventsource_stream::Eventsource;
use senate_core::conference::{ConferenceList, conferences_path};
use serde_json::json;

const KEYED: &str = "/v1/conferences/by-key/ca4d2ba8-9187-4808-b2b5-fdb8abd982ba";

fn create(server: &TestServer, keyed: bool, topic: &str) -> reqwest::RequestBuilder {
    let (method, route) = if keyed {
        (Method::PUT, KEYED)
    } else {
        (Method::POST, conferences_path())
    };
    server.request(method, route, ALICE).json(&json!({
        "topic":topic, "seats":[{"target":"alpha::chair"},{"target":"beta::chair"}]
    }))
}

async fn setup(store: Arc<Faulty>) -> TestServer {
    let server = TestServer::start_with(store, None).await;
    for (c, chair) in [("alpha", "bob"), ("beta", "carol")] {
        server
            .running
            .admin()
            .unwrap()
            .set_chair(&CommitteeId::new(c).unwrap(), path(chair))
            .await
            .unwrap();
    }
    server
}

async fn invites(store: &dyn LogStore, seat: &str) -> Vec<Event> {
    store
        .read(&CommitteeId::new(seat).unwrap(), ZERO, 100)
        .await
        .unwrap()
        .into_iter()
        .filter(|e| e.meta.contains_key(meta::CONFERENCE_INVITE))
        .collect()
}

async fn counts(server: &TestServer, store: &dyn LogStore) -> [usize; 4] {
    let rooms: ConferenceList = server
        .request(Method::GET, conferences_path(), ALICE)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let mut openings = 0;
    for room in &rooms.conferences {
        let events = store
            .read(&room.id.as_committee_id(), ZERO, 100)
            .await
            .unwrap();
        assert!(events.len() <= 1, "duplicate opening in {}", room.id);
        openings += events.len();
    }
    let mut counts = [rooms.conferences.len(), openings, 0, 0];
    for (index, seat) in ["alpha", "beta"].iter().enumerate() {
        let mut ids = std::collections::HashSet::new();
        for event in invites(store, seat).await {
            let id = &event.meta[meta::CONFERENCE_ID];
            assert!(rooms.conferences.iter().any(|room| json!(room.id) == *id));
            assert!(
                ids.insert(id.to_string()),
                "duplicate invite for {seat} in {id}"
            );
        }
        counts[index + 2] = ids.len();
    }
    counts
}

#[tokio::test]
async fn conference_writer_crashes_and_lost_reply() {
    for keyed in [false, true] {
        for saved in 0..=3 {
            let store = Arc::new(Faulty::default());
            let server = setup(store.clone()).await;
            // Fail before the next append after the room, opening or first
            // invite. At three appends, discard the successful reply instead.
            if saved < 3 {
                store.skip.store(saved, Ordering::SeqCst);
                store.arm(CRASH_BEFORE_COMMIT);
            }
            let response = create(&server, keyed, "review").send().await.unwrap();
            if saved < 3 {
                assert!(response.status().is_server_error(), "{response:?}");
            } else {
                assert_eq!(response.status(), StatusCode::CREATED);
            }
            drop(response);
            let before = counts(&server, store.as_ref()).await;
            assert_eq!(
                before,
                [
                    1,
                    usize::from(saved >= 1),
                    usize::from(saved >= 2),
                    usize::from(saved >= 3)
                ]
            );
            server.running.shutdown().await.unwrap();
            let server = TestServer::start_with(store.clone(), None).await;
            let response = create(&server, keyed, "review").send().await.unwrap();
            assert_eq!(
                response.status(),
                if keyed {
                    StatusCode::OK
                } else {
                    StatusCode::CREATED
                }
            );
            let after = counts(&server, store.as_ref()).await;
            println!(
                "keyed={keyed} saved appends={saved} before={before:?} restart and retry={after:?}"
            );
            assert_eq!(after, if keyed { [1; 4] } else { before.map(|n| n + 1) });
            server.running.shutdown().await.unwrap();
        }
    }
}

#[tokio::test]
async fn conference_sixteen_concurrent_calls_and_changed_intent() {
    for keyed in [false, true] {
        let store = Arc::new(Faulty::default());
        let server = setup(store.clone()).await;
        let responses =
            futures::future::join_all((0..16).map(|_| create(&server, keyed, "review").send()))
                .await;
        let statuses: Vec<_> = responses.into_iter().map(|r| r.unwrap().status()).collect();
        assert!(statuses.iter().all(StatusCode::is_success));
        let expected = if keyed { 1 } else { 16 };
        assert_eq!(
            statuses
                .iter()
                .filter(|&&s| s == StatusCode::CREATED)
                .count(),
            expected
        );
        let before = counts(&server, store.as_ref()).await;
        assert_eq!(before, [expected; 4]);
        let response = create(&server, keyed, "changed").send().await.unwrap();
        assert_eq!(
            response.status(),
            if keyed {
                StatusCode::CONFLICT
            } else {
                StatusCode::CREATED
            }
        );
        let after = counts(&server, store.as_ref()).await;
        println!("keyed={keyed} concurrent={before:?} changed={after:?}");
        assert_eq!(after, if keyed { [1; 4] } else { [17; 4] });
        server.running.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn conference_second_invitation_follows_a_chair_change_during_the_first() {
    for keyed in [false, true] {
        let store = Arc::new(Faulty::default());
        let server = setup(store.clone()).await;
        store.skip.store(1, Ordering::SeqCst);
        store.arm(HOLD_IN_STORE);
        let pending = tokio::spawn(create(&server, keyed, "review").send());
        tokio::time::timeout(WAIT, store.entered.notified())
            .await
            .unwrap();
        server
            .running
            .admin()
            .unwrap()
            .set_chair(&CommitteeId::new("beta").unwrap(), path("bob"))
            .await
            .unwrap();
        store.release.notify_one();
        assert_eq!(
            pending.await.unwrap().unwrap().status(),
            StatusCode::CREATED
        );
        let after = counts(&server, store.as_ref()).await;
        println!("keyed={keyed} chair changed={after:?}");
        assert_eq!(after, [1; 4]);
        assert_eq!(
            invites(store.as_ref(), "beta").await[0].to,
            vec![person_addr("bob")]
        );
        server.running.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn conference_private_seat_refuses_the_whole_creation() {
    for keyed in [false, true] {
        let store = Arc::new(Faulty::default());
        let server = TestServer::start_with(store.clone(), None).await;
        server
            .running
            .admin()
            .unwrap()
            .set_chair(&CommitteeId::new("alpha").unwrap(), path("bob"))
            .await
            .unwrap();
        server
            .request(
                Method::PUT,
                &senate_core::api::committee_visibility_path(&CommitteeId::new("beta").unwrap()),
                CAROL,
            )
            .json(&json!({"private":true,"id":senate_core::EventId::new()}))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap();
        // As for a committee that does not exist: which it is, is not said.
        let response = create(&server, keyed, "private").send().await.unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let actual = counts(&server, store.as_ref()).await;
        println!("keyed={keyed} private={actual:?}");
        assert_eq!(actual, [0; 4]);
        server.running.shutdown().await.unwrap();
    }
}

async fn late_seat(keyed: Option<bool>) {
    let tmp = tempfile::tempdir().unwrap();
    let file = tmp.path().join("log.db");
    if keyed.is_none() {
        // Senate 82003243 with SINS 0.4.0, synthetic chairs as below.
        // Preserve the whole store without depending on private record layouts.
        let mut db = std::fs::File::create(&file).unwrap();
        let bytes = include_bytes!("conference-0.4.0.db.gz");
        std::io::copy(&mut flate2::read::GzDecoder::new(&bytes[..]), &mut db).unwrap();
    }
    let store = Arc::new(senate_log::SqliteStore::open(&file).await.unwrap());
    let server = TestServer::start_configured(store.clone(), |config| {
        config.roster.agents.push(seated("audit-bot", "carol"))
    })
    .await;
    if let Some(keyed) = keyed {
        let admin = server.running.admin().unwrap();
        for (seat, holder) in [("alpha", "bob"), ("beta", "audit-bot")] {
            admin
                .set_chair(&CommitteeId::new(seat).unwrap(), path(holder))
                .await
                .unwrap();
        }
        let response = create(&server, keyed, "late").send().await.unwrap();
        assert_eq!(response.status(), StatusCode::CREATED);
        if keyed {
            let reply: serde_json::Value = response.json().await.unwrap();
            assert_eq!(reply["delivery"][0]["invite"], "written");
            assert_eq!(reply["delivery"][1]["invite"], "awaiting_presence");
        }
    }
    let before = counts(&server, store.as_ref()).await;
    assert_eq!(before, [1, 1, 1, 0]);
    for _ in 0..2 {
        let mut stream = connect(&server).await;
        stream.invitation(None).await;
        // Check the committee log before anyone reads or retries the room.
        let written = invites(store.as_ref(), "beta").await;
        println!(
            "keyed={keyed:?} before={before:?} beta on connect={}",
            written.len()
        );
        assert_eq!(
            written.len(),
            1,
            "late seat must get one invitation on connection"
        );
        assert_eq!(written[0].to, vec![agent_addr("audit-bot")]);
        assert_eq!(counts(&server, store.as_ref()).await, [1; 4]);
        drop(stream);
    }
    server.running.shutdown().await.unwrap();
}

#[tokio::test]
async fn conference_late_keyed() {
    late_seat(Some(true)).await;
}

#[tokio::test]
async fn conference_late_unkeyed() {
    late_seat(Some(false)).await;
}

#[tokio::test]
async fn conference_late_from_0_4_0() {
    late_seat(None).await;
}

async fn connect(server: &TestServer) -> Sse {
    let response = server
        .request(
            Method::GET,
            &senate_core::api::stream_path(&CommitteeId::new("beta").unwrap()),
            CAROL,
        )
        .query(&[("senator", "audit-bot")])
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    Sse(Box::pin(response.bytes_stream().eventsource()))
}

#[tokio::test]
async fn conference_overlapping_connections_and_appointment() {
    for (appointed, reconnect) in [(true, true), (false, false), (false, true)] {
        let store = Arc::new(MemoryStore::new());
        let server = TestServer::start_configured(store.clone(), |config| {
            config.roster.agents.push(seated("audit-bot", "carol"));
            config.roster.agents.push(seated("away", "bob"));
        })
        .await;
        let beta = CommitteeId::new("beta").unwrap();
        let admin = server.running.admin().unwrap();
        admin
            .set_chair(&CommitteeId::new("alpha").unwrap(), path("bob"))
            .await
            .unwrap();
        admin
            .set_chair(&beta, path(if appointed { "audit-bot" } else { "away" }))
            .await
            .unwrap();
        // The convener has no stream. Only Carol's agent connects.
        if appointed {
            create(&server, true, "review")
                .send()
                .await
                .unwrap()
                .error_for_status()
                .unwrap();
            let (mut first, mut second) = tokio::join!(connect(&server), connect(&server));
            let (a, b) = tokio::join!(first.invitation(None), second.invitation(None));
            assert_eq!(a.id, b.id);
        } else {
            let mut first = connect(&server).await;
            // Before the room exists the connected agent does not hold
            // the chair. Even a delayed initial scan cannot invite it yet.
            create(&server, true, "review")
                .send()
                .await
                .unwrap()
                .error_for_status()
                .unwrap();
            assert_eq!(counts(&server, store.as_ref()).await, [1, 1, 1, 0]);
            // Bob appoints Carol's agent. The appointer is not the holder.
            let appoint = server
                .request(Method::PUT, &senate_core::api::chair_path(&beta), BOB)
                .json(&json!({"senator":"audit-bot"}))
                .send();
            if reconnect {
                let (result, mut second) = tokio::join!(appoint, connect(&server));
                result.unwrap().error_for_status().unwrap();
                let (a, b) = tokio::join!(first.invitation(None), second.invitation(None));
                assert_eq!(a.id, b.id);
            } else {
                appoint.await.unwrap().error_for_status().unwrap();
                first.invitation(None).await;
            }
        }
        assert_eq!(counts(&server, store.as_ref()).await, [1; 4]);
        assert_eq!(
            invites(store.as_ref(), "beta").await[0].to,
            vec![agent_addr("audit-bot")]
        );
        server.running.shutdown().await.unwrap();
    }
}
