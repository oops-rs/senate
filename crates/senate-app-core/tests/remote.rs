//! The core of the phone and tablet app: a paired Mac over the network.
//! The bridge's stand-in machine speaks remote protocol v5 on loopback
//! with real TLS and pinned keys, admits the app's requests as the Mac's
//! listener does, and serves them from the fake daemon.

#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "support/common.rs"]
mod common;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use senate_app_core::{
    AppCore, AppState, ApprovalDecision, ApprovalRequest, CoreError, CoreListener, HostedSession,
    RemoteConfig,
};
use senate_machine::ipc::Request;
use senate_machine::remote::{Scopes, fake};

use common::{FakeDaemon, setup};

#[derive(Default)]
struct Listener {
    last: Mutex<Option<AppState>>,
}

impl CoreListener for Listener {
    fn on_state(&self, state: AppState) {
        *self.last.lock().unwrap() = Some(state);
    }
    fn on_approval_requested(&self, _: ApprovalRequest) {}
    fn on_for_person(&self, _: senate_app_core::ffi::PersonNote) {}
    fn on_prompt_waiting(&self, _: HostedSession) {}
}

async fn until(listener: &Listener, what: &str, ok: impl Fn(&AppState) -> bool) -> AppState {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(s) = listener.last.lock().unwrap().clone()
            && ok(&s)
        {
            return s;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for {what}; last: {:#?}",
            listener.last.lock().unwrap()
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[derive(Default)]
struct Timeline {
    deltas: Mutex<Vec<senate_app_core::TimelineDelta>>,
}

impl senate_app_core::TimelineListener for Timeline {
    fn on_delta(&self, delta: senate_app_core::TimelineDelta) {
        self.deltas.lock().unwrap().push(delta);
    }
    fn on_end(&self, _: Option<String>) {}
}

fn grant(read: bool, control: bool, speaker: bool) -> Scopes {
    Scopes {
        app_read: read,
        app_control: control,
        app_speaker: speaker,
        ..Scopes::default()
    }
}

#[tokio::test]
async fn a_paired_device_reads_writes_and_streams_within_its_grant() {
    let (_dir, socket, world) = setup();
    {
        let mut w = world.lock().unwrap();
        common::busy_senate(&mut w);
        common::session_tree(&mut w);
        w.grow_every = Some(Duration::from_millis(50));
    }
    let _daemon = FakeDaemon::start(&socket, world.clone());
    let (credentials, machine) = fake::listen(socket.clone(), grant(true, true, false))
        .await
        .unwrap();
    let core = AppCore::new_remote(RemoteConfig::from(credentials), Some("en".into())).unwrap();
    assert!(core.is_remote());
    let listener = Arc::new(Listener::default());
    core.start(listener.clone()).unwrap();

    // The watch stream and the reads it sets off, over TLS.
    let s = until(&listener, "online with the inbox", |s| {
        s.online && !s.inbox.is_empty()
    })
    .await;
    assert!(!s.groups.is_empty());

    // A write the grant covers.
    core.reply("refund-v2".into(), 118, "from the phone".into())
        .await
        .unwrap();
    assert!(world.lock().unwrap().requests.iter().any(|r| matches!(
        r,
        Request::Answer { body, .. } if body == "from the phone"
    )));

    // A Speaker act: no grant, verified or not.
    for verified in [false, true] {
        let refused = core
            .approve("019a-thread:7".into(), ApprovalDecision::Allow, verified)
            .await
            .unwrap_err();
        assert!(
            matches!(&refused, CoreError::Failed { message } if message.contains("no app_speaker grant")),
            "{refused:?}"
        );
    }

    // A session's timeline streams too.
    let page = core
        .timeline("s-claude".into(), None, Some(20))
        .await
        .unwrap();
    assert!(!page.items.is_empty());
    let seen = Arc::new(Timeline::default());
    core.watch_timeline("s-claude".into(), page.last_seq.unwrap(), seen.clone())
        .unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while seen.deltas.lock().unwrap().is_empty() {
        assert!(tokio::time::Instant::now() < deadline, "no timeline delta");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    core.stop_timeline("s-claude".into());

    // Terminals and attachments are the Mac's own business here.
    assert!(
        core.session_drop("fixture".into(), "a.png".into(), vec![1])
            .await
            .is_err()
    );

    // Found again elsewhere: the same keys, a new address.
    let elsewhere = "127.0.0.1:9".to_string();
    assert!(core.update_endpoint(elsewhere.clone()).unwrap());
    assert!(!core.update_endpoint(elsewhere).unwrap());
    until(&listener, "offline at the wrong address", |s| !s.online).await;
    machine.abort();
}

#[tokio::test]
async fn speaker_acts_need_the_grant_and_the_devices_verification() {
    let (_dir, socket, world) = setup();
    let _daemon = FakeDaemon::start(&socket, world.clone());
    let (credentials, machine) = fake::listen(socket.clone(), grant(true, true, true))
        .await
        .unwrap();
    let core = AppCore::new_remote(RemoteConfig::from(credentials), Some("en".into())).unwrap();
    let listener = Arc::new(Listener::default());
    core.start(listener.clone()).unwrap();
    until(&listener, "an approval", |s| s.approvals.len() == 1).await;

    let unverified = core
        .approve("019a-thread:7".into(), ApprovalDecision::Allow, false)
        .await
        .unwrap_err();
    assert!(
        matches!(&unverified, CoreError::Failed { message } if message.contains("Face ID")),
        "{unverified:?}"
    );
    assert!(
        !world
            .lock()
            .unwrap()
            .requests
            .iter()
            .any(|r| matches!(r, Request::Approve { .. }))
    );
    core.approve("019a-thread:7".into(), ApprovalDecision::Allow, true)
        .await
        .unwrap();
    assert!(
        world
            .lock()
            .unwrap()
            .requests
            .iter()
            .any(|r| matches!(r, Request::Approve { .. }))
    );
    until(&listener, "approval answered", |s| s.approvals.is_empty()).await;
    machine.abort();
}

#[tokio::test]
async fn a_read_only_device_writes_nothing_and_a_bad_code_is_refused() {
    let (_dir, socket, world) = setup();
    let _daemon = FakeDaemon::start(&socket, world.clone());
    let (credentials, machine) = fake::listen(socket.clone(), grant(true, false, false))
        .await
        .unwrap();
    let core = AppCore::new_remote(RemoteConfig::from(credentials), Some("en".into())).unwrap();
    let listener = Arc::new(Listener::default());
    core.start(listener.clone()).unwrap();
    until(&listener, "online", |s| s.online).await;
    let refused = core
        .reply("refund-v2".into(), 118, "nope".into())
        .await
        .unwrap_err();
    assert!(
        matches!(&refused, CoreError::Failed { message } if message.contains("no app_control grant")),
        "{refused:?}"
    );
    assert!(
        !world
            .lock()
            .unwrap()
            .requests
            .iter()
            .any(|r| matches!(r, Request::Answer { .. }))
    );
    assert!(senate_app_core::parse_offer_code("senate://pair?code=nonsense".into()).is_err());
    machine.abort();
}

#[tokio::test]
async fn a_device_without_any_app_grant_stays_offline() {
    let (_dir, socket, world) = setup();
    let _daemon = FakeDaemon::start(&socket, world);
    let (credentials, machine) = fake::listen(socket.clone(), grant(false, false, false))
        .await
        .unwrap();
    let core = AppCore::new_remote(RemoteConfig::from(credentials), Some("en".into())).unwrap();
    let listener = Arc::new(Listener::default());
    core.start(listener.clone()).unwrap();
    let s = until(&listener, "an offline reason", |s| {
        !s.online
            && s.offline_reason
                .as_deref()
                .is_some_and(|o| o.contains("app_read"))
    })
    .await;
    assert!(!s.online);
    machine.abort();
}

async fn online(core: &Arc<AppCore>) -> Arc<Listener> {
    let listener = Arc::new(Listener::default());
    core.start(listener.clone()).unwrap();
    until(&listener, "online", |s| s.online).await;
    listener
}

#[tokio::test]
async fn concurrent_requests_share_one_session_and_it_is_made_again_when_lost() {
    let (_dir, socket, world) = setup();
    common::busy_senate(&mut world.lock().unwrap());
    let _daemon = FakeDaemon::start(&socket, world.clone());
    let (credentials, machine) = fake::listen_with(
        socket.clone(),
        grant(true, true, false),
        fake::Options::default(),
    )
    .await
    .unwrap();
    let core = AppCore::new_remote(RemoteConfig::from(credentials), Some("en".into())).unwrap();
    let _listener = online(&core).await;
    let before = machine.session_calls();

    // Eight at once: one connection carries them all, answered by id.
    let calls = (0..8).map(|_| core.default_secretary());
    for result in futures::future::join_all(calls).await {
        result.unwrap();
    }
    assert_eq!(machine.sessions(), 1, "one session for every request");
    assert_eq!(machine.single_calls(), 0, "no single calls to a v6 machine");
    assert!(machine.session_calls() >= before + 8);

    // The network drops it: the next request makes another.
    machine.sever();
    tokio::time::sleep(Duration::from_millis(200)).await;
    core.reply("refund-v2".into(), 118, "after the drop".into())
        .await
        .unwrap();
    assert_eq!(machine.sessions(), 2);
    assert!(world.lock().unwrap().requests.iter().any(|r| matches!(
        r,
        Request::Answer { body, .. } if body == "after the drop"
    )));

    // Back from the background: dropped on purpose, and made again.
    core.restart_connection();
    core.default_secretary().await.unwrap();
    assert_eq!(machine.sessions(), 3);
    assert_eq!(machine.single_calls(), 0);
}

#[tokio::test]
async fn an_older_mac_gets_single_calls_and_plain_streams() {
    let (_dir, socket, world) = setup();
    {
        let mut w = world.lock().unwrap();
        common::busy_senate(&mut w);
        common::session_tree(&mut w);
        w.grow_every = Some(Duration::from_millis(50));
    }
    let _daemon = FakeDaemon::start(&socket, world.clone());
    let options = fake::Options {
        v6: false,
        ..fake::Options::default()
    };
    let (credentials, machine) =
        fake::listen_with(socket.clone(), grant(true, true, false), options)
            .await
            .unwrap();
    let core = AppCore::new_remote(RemoteConfig::from(credentials), Some("en".into())).unwrap();
    let listener = online(&core).await;
    until(&listener, "the inbox", |s| !s.inbox.is_empty()).await;
    core.reply("refund-v2".into(), 118, "from an old mac".into())
        .await
        .unwrap();
    core.default_secretary().await.unwrap();
    assert_eq!(machine.sessions(), 0);
    assert!(machine.single_calls() >= 2);
    assert!(world.lock().unwrap().requests.iter().any(|r| matches!(
        r,
        Request::Answer { body, .. } if body == "from an old mac"
    )));
}

#[tokio::test]
async fn keepalive_lines_leave_the_streams_and_the_answers_alone() {
    let (_dir, socket, world) = setup();
    {
        let mut w = world.lock().unwrap();
        common::busy_senate(&mut w);
        common::session_tree(&mut w);
        w.grow_every = Some(Duration::from_millis(50));
    }
    let _daemon = FakeDaemon::start(&socket, world.clone());
    // A keepalive every few frames' time, on every stream and the session.
    let options = fake::Options {
        keepalive: Duration::from_millis(20),
        ..fake::Options::default()
    };
    let (credentials, machine) =
        fake::listen_with(socket.clone(), grant(true, true, false), options)
            .await
            .unwrap();
    let core = AppCore::new_remote(RemoteConfig::from(credentials), Some("en".into())).unwrap();
    let listener = online(&core).await;
    until(&listener, "the inbox", |s| !s.inbox.is_empty()).await;

    let page = core
        .timeline("s-claude".into(), None, Some(20))
        .await
        .unwrap();
    let seen = Arc::new(Timeline::default());
    core.watch_timeline("s-claude".into(), page.last_seq.unwrap(), seen.clone())
        .unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while seen.deltas.lock().unwrap().len() < 2 {
        assert!(tokio::time::Instant::now() < deadline, "no timeline deltas");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    core.stop_timeline("s-claude".into());

    // Many keepalives later: still online, and requests still answered.
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(listener.last.lock().unwrap().as_ref().unwrap().online);
    core.reply("refund-v2".into(), 118, "between keepalives".into())
        .await
        .unwrap();
    assert_eq!(machine.sessions(), 1);
}
