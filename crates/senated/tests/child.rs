//! A machine under a parent, at the daemon's level: `[local]` together with
//! `server_url` and `token` hosts the machine's Senate and registers it with
//! the Senate above as a child. A Senate above that does not answer at
//! start leaves the machine's Senate with no parent, and the machine says
//! so instead of failing.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::time::Duration;

use senate_core::{
    Address, CommitteeId, Event, Kind, Locale, NewEvent, Seq, StatusPayload, StatusState,
    TaskBoard, ThreadSummary, meta,
};
use senate_machine::client::ApiClient;
use senate_machine::config::Hosted;
use senate_machine::daemon::Timing;
use senate_machine::ipc::{Registration, UplinkStatus};
use senate_machine::{BridgeConfig, Paths};
use senate_server::Admin;
use senated::{Assembly, HostedSenate, Machine, Senated, SenatedConfig};

/// The Senate above: `acme`, alice and bob its people, no built-in session.
async fn acme() -> senated::Senated {
    acme_in("memory:").await
}

/// The same, with its log in `database`.
async fn acme_in(database: &str) -> senated::Senated {
    let config = SenatedConfig::from_toml_str(&format!(
        r#"
listen = "127.0.0.1:0"
database_url = '{database}'
name = "acme"

[roster]
speaker = "senator::bob"

[[roster.principals]]
handle = "alice"

[[roster.principals]]
handle = "bob"

[[tokens]]
person = "alice"
token = "tok-alice"

[[tokens]]
person = "bob"
token = "tok-bob"
"#
    ))
    .unwrap();
    Assembly::new(config)
        .without_speaker()
        .start()
        .await
        .unwrap()
}

fn quick() -> Timing {
    Timing {
        sweep: Duration::from_millis(200),
        ..Timing::default()
    }
}

/// What the machine's uplink last wrote, once it is no longer pending.
async fn registration(paths: &Paths) -> UplinkStatus {
    let dir = paths.hosted("top");
    for _ in 0..200 {
        if let Some(status) = UplinkStatus::read(&dir)
            && status.registration != Registration::Pending
        {
            return status;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("the uplink never wrote where the registration stands");
}

async fn wait_for_event(
    hub: &senate_core::Admin,
    committee: &senate_core::CommitteeId,
    body: &str,
) -> senate_core::Event {
    tokio::time::timeout(Duration::from_secs(8), async {
        loop {
            if let Some(e) = hub
                .read(committee, senate_core::Seq::ZERO, 100)
                .await
                .unwrap()
                .into_iter()
                .find(|e| e.body == body)
            {
                return e;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("missing event {body}"))
}

/// `probe` until it finds what it looks for.
async fn eventually<T, F, Fut>(what: &str, mut probe: F) -> T
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Option<T>>,
{
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let Some(found) = probe().await {
                return found;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("never: {what}"))
}

/// The whole log of `committee`.
async fn all(hub: &senate_core::Admin, committee: &CommitteeId) -> Vec<Event> {
    let mut events = Vec::new();
    let mut after = Seq::ZERO;
    loop {
        let page = hub.read(committee, after, 100).await.unwrap();
        let Some(last) = page.last() else {
            return events;
        };
        after = last.seq;
        events.extend(page);
    }
}

/// The event that says `body`, once it is there.
async fn arrives(hub: &senate_core::Admin, committee: &CommitteeId, body: &str) -> Event {
    eventually(body, || async {
        all(hub, committee)
            .await
            .into_iter()
            .find(|event| event.body == body)
    })
    .await
}

/// The statuses a child Senate's desk wrote in the thread `root`.
async fn child_statuses(
    hub: &senate_core::Admin,
    committee: &CommitteeId,
    root: Seq,
) -> Vec<(Event, StatusPayload)> {
    hub.thread(committee, root)
        .await
        .unwrap()
        .into_iter()
        .filter(|event| event.kind == Kind::Status && event.from.as_child().is_some())
        .filter_map(|event| {
            let status = StatusPayload::of(&event)?;
            Some((event, status))
        })
        .collect()
}

/// The thread `root` as the task fold of its Senate sees it.
async fn folded(hub: &Admin, committee: &CommitteeId, root: Seq) -> ThreadSummary {
    let mut board = TaskBoard::new(hub.roster_now().people());
    for event in hub.thread(committee, root).await.unwrap() {
        board.observe(&event);
    }
    board
        .get(root)
        .unwrap_or_else(|| panic!("{root} is no task thread"))
        .clone()
}

fn person(handle: &str) -> Address {
    format!("senator::{handle}").parse().unwrap()
}

fn name(handle: &str) -> senate_core::Name {
    handle.parse().unwrap()
}

/// The committees these tests share, unless they say otherwise.
const SHARED: [&str; 10] = [
    "aaa", "closed", "demo", "desk", "ledger", "one", "open", "relay", "two", "work",
];

/// alice named `committees`, and no other, for the Senate at `url` before
/// anything was said on them. Once `machine` is registered there: until then
/// it may still write the list that it starts with.
async fn shares(machine: &Machine, url: &str, committees: &[&str]) {
    let named = committees.iter().map(|c| ((*c).to_owned(), 0.into()));
    let named: serde_json::Map<String, serde_json::Value> = named.collect();
    let list = serde_json::json!({"above": url, "committees": named});
    let admin = &machine.senate().unwrap().daemon.admin;
    let kept = admin.save_checkpoint("uplink:shared", Some(list)).await;
    kept.unwrap();
}

/// alice's machine under `above`, its Senate registered there.
async fn machine_under(above: &Senated, paths: &Paths) -> Machine {
    machine_at(&above.base_url(), paths).await
}

/// alice's machine under the Senate that answers at `url`, with which it
/// shares [`SHARED`].
async fn machine_at(url: &str, paths: &Paths) -> Machine {
    let machine = machine_alone(url, paths).await;
    shares(&machine, url, &SHARED).await;
    machine
}

/// The same, as it starts: nobody named a committee.
async fn machine_alone(url: &str, paths: &Paths) -> Machine {
    let text = format!(
        "person = \"alice\"\nserver_url = \"{url}\"\ntoken = \"tok-alice\"\n[local]\nsecretaries = [\"claude\"]\n",
    );
    let config: BridgeConfig = toml::from_str(&text).unwrap();
    let hosted: Hosted = toml::from_str(&text).unwrap();
    // An earlier run left its own there.
    let before = UplinkStatus::read(&paths.hosted("top"));
    let machine = Machine::start_with(paths.clone(), config, hosted, quick())
        .await
        .unwrap();
    eventually("its Senate is registered above", || async {
        let status = UplinkStatus::read(&paths.hosted("top"))?;
        let now = before.as_ref().is_none_or(|before| before.at < status.at);
        (now && status.registration == Registration::Registered).then_some(())
    })
    .await;
    machine
}

/// One committee of a Senate above and of alice's Senate below it, whose
/// desk there is `alice-desk::<committee>::speaker` and whose worker here
/// is claude.
struct Desk<'a> {
    above: &'a Senated,
    top: &'a HostedSenate,
    committee: CommitteeId,
}

impl Desk<'_> {
    fn address(&self) -> Address {
        format!("alice-desk::{}::speaker", self.committee)
            .parse()
            .unwrap()
    }

    fn claude() -> Address {
        person("claude")
    }

    fn here(&self) -> &Admin {
        self.top.daemon.admin.as_ref()
    }

    /// `event` above, as the person `token` is for wrote it over HTTP.
    async fn says(&self, token: &str, event: NewEvent) -> Event {
        ApiClient::new(&self.above.base_url(), token)
            .unwrap()
            .append(&event)
            .await
            .unwrap()
            .event
    }

    /// A request above, from `handle`, put to this desk.
    async fn asked_by(&self, handle: &str, body: &str) -> Event {
        let request = NewEvent::new(self.committee.clone(), Kind::Request, person(handle), body)
            .to(self.address());
        self.says(&format!("tok-{handle}"), request).await
    }

    /// `root` above brought down here, and the task the desk here made of
    /// it for claude: (as it arrived, the task).
    async fn handed(&self, root: &Event) -> (Event, Event) {
        let incoming = arrives(self.here(), &self.committee, &root.body).await;
        assert_eq!(incoming.from, Address::Committee);
        let task = self
            .top
            .local_api()
            .unwrap()
            .append(
                &NewEvent::new(
                    self.committee.clone(),
                    Kind::Request,
                    Address::Speaker,
                    &root.body,
                )
                .with_meta(meta::ACTED_BY, serde_json::json!("alice"))
                .with_meta(meta::RELAYED_FROM, serde_json::json!(incoming.seq))
                .to(Self::claude()),
            )
            .await
            .unwrap()
            .event;
        (incoming, task)
    }

    /// claude parks its task `thread` on `handle`.
    async fn parks(&self, thread: Seq, handle: &str, reason: &str) -> Event {
        let mut status = StatusPayload::new(StatusState::Suspended);
        status.escalated_to = Some(name(handle));
        status.reason = Some(reason.into());
        self.here()
            .append(
                NewEvent::new(self.committee.clone(), Kind::Status, Self::claude(), "")
                    .in_thread(thread)
                    .with_meta(meta::STATUS, status.value()),
            )
            .await
            .unwrap()
            .event
    }

    /// The status above that parks the thread `root` there for `reason`.
    async fn passed_up(&self, root: Seq, reason: &str) -> (Event, StatusPayload) {
        eventually(reason, || async {
            child_statuses(self.above.admin.as_ref(), &self.committee, root)
                .await
                .into_iter()
                .find(|(_, status)| {
                    status.state == StatusState::Suspended
                        && status.reason.as_deref() == Some(reason)
                })
        })
        .await
    }

    /// The times this desk took an escalation back in the thread `root`
    /// above, once there are `count` of them.
    async fn taken_back(&self, root: Seq, count: usize) -> Vec<(Event, StatusPayload)> {
        eventually("the escalation is taken back above", || async {
            let back: Vec<_> = child_statuses(self.above.admin.as_ref(), &self.committee, root)
                .await
                .into_iter()
                .filter(|(_, status)| status.withdraw)
                .collect();
            (back.len() >= count).then_some(back)
        })
        .await
    }

    /// The task `thread` here, once it waits on nobody.
    async fn resumed(&self, thread: Seq) -> ThreadSummary {
        eventually("the seat no longer waits on a person", || async {
            let task = folded(self.here(), &self.committee, thread).await;
            task.escalation.is_none().then_some(task)
        })
        .await
    }

    async fn above_thread(&self, root: Seq) -> ThreadSummary {
        folded(self.above.admin.as_ref(), &self.committee, root).await
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_machine_under_a_parent_hosts_its_senate_and_registers_it_there() {
    let above = acme().await;
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::new(dir.path().join("h"));
    let text = format!(
        "person = \"alice\"\nserver_url = \"{}\"\ntoken = \"tok-alice\"\n[local]\nsecretaries = [\"claude\"]\n",
        above.base_url()
    );
    let config: BridgeConfig = toml::from_str(&text).unwrap();
    let hosted: Hosted = toml::from_str(&text).unwrap();
    let machine = Machine::start_with(paths.clone(), config, hosted, quick())
        .await
        .unwrap();

    // Its own Senate, under acme.
    let top = machine.senate().unwrap();
    assert_eq!(
        top.daemon
            .admin
            .senate_path()
            .expect("hosted Senate path")
            .to_string(),
        "/acme/alice-desk"
    );
    let office = top.daemon.admin.office().unwrap();
    assert_eq!(office.speaker.to_string(), "/acme::senator::alice");
    assert_eq!(
        office.desk,
        ["claude".parse::<senate_core::SenatorName>().unwrap()]
    );
    // The developer-machine side serves it, with acme as its uplink.
    let bridge = machine.bridge_config();
    assert_eq!(bridge.server_url, top.url);
    let uplink = bridge.uplink.as_ref().expect("an uplink");
    assert_eq!(uplink.url, above.base_url());
    assert!(!format!("{bridge:?}").contains("tok-alice"), "redacted");

    // Registered above, alice its Speaker.
    let status = registration(&paths).await;
    assert_eq!(status.registration, Registration::Registered);
    assert_eq!(status.speaker.to_string(), "/acme::senator::alice");
    shares(&machine, &above.base_url(), &SHARED).await;
    let children = ApiClient::new(&above.base_url(), "tok-bob")
        .unwrap()
        .children()
        .await
        .unwrap();
    assert_eq!(children.len(), 1);
    assert_eq!(children[0].name.as_str(), "alice-desk");
    assert_eq!(children[0].speaker.as_str(), "alice");
    // The hosted prompt for a child task travels as a note under the original request.
    {
        use senate_core::{Address, CommitteeId, Kind, NewEvent, Origin, Seq, meta};
        let committee = CommitteeId::new("demo").unwrap();
        let asked = above
            .admin
            .append(
                NewEvent::new(committee.clone(), Kind::Request, Address::Speaker, "check")
                    .to("alice-desk::demo::speaker".parse().unwrap()),
            )
            .await
            .unwrap()
            .event;
        let worker = "claude".parse().unwrap();
        let origin = Origin {
            locator: "/acme::demo::speaker".parse().unwrap(),
            thread: asked.seq,
        };
        let local = arrives(top.daemon.admin.as_ref(), &committee, "check").await;
        let client = top.local_api().unwrap();
        let forwarded = client
            .append(
                &NewEvent::new(committee.clone(), Kind::Request, Address::Speaker, "review")
                    .to(Address::senator(&worker))
                    .with_meta(meta::ACTED_BY, serde_json::json!("alice"))
                    .with_meta(meta::RELAYED_FROM, serde_json::json!(local.seq)),
            )
            .await
            .unwrap()
            .event;
        let unrelated_chat = top
            .daemon
            .admin
            .append(
                NewEvent::new(
                    committee.clone(),
                    Kind::Chat,
                    Address::Committee,
                    "unrelated chat",
                )
                .with_meta(meta::ORIGIN, origin.value()),
            )
            .await
            .unwrap()
            .event;
        let chat_relay = client
            .append(
                &NewEvent::new(
                    committee.clone(),
                    Kind::Request,
                    Address::Speaker,
                    "chat relay",
                )
                .to(Address::senator(&worker))
                .with_meta(meta::ACTED_BY, serde_json::json!("alice"))
                .with_meta(meta::RELAYED_FROM, serde_json::json!(unrelated_chat.seq)),
            )
            .await
            .unwrap()
            .event;
        let requester: Address = "senator::alice".parse().unwrap();
        let local_request = client
            .append(
                &NewEvent::new(
                    committee.clone(),
                    Kind::Request,
                    requester.clone(),
                    "local request",
                )
                .to(Address::senator(&worker)),
            )
            .await
            .unwrap()
            .event;
        for (root, label) in [
            (chat_relay.seq, "unrelated-chat-wait"),
            (local_request.seq, "local-only-wait"),
        ] {
            let notice = client
                .append(
                    &NewEvent::new(
                        committee.clone(),
                        Kind::Question,
                        Address::senator(&worker),
                        "prompt",
                    )
                    .to(requester.clone())
                    .in_thread(root)
                    .with_meta(meta::HOSTED_APPROVAL, serde_json::json!(true))
                    .with_meta(
                        meta::APPROVAL_WAIT,
                        serde_json::json!({"thread": root, "label": label}),
                    ),
                )
                .await
                .unwrap()
                .event;
            assert_eq!(notice.thread, Some(root));
        }
        for (decision, dismissed, expected) in [
            (Some("allow"), false, "Approved: "),
            (Some("allow_for_session"), false, "Approved: "),
            (Some("deny"), false, "Denied: "),
            (None, false, "No longer waiting: "),
            (None, true, "Prompt went away unanswered: "),
        ] {
            let root = if decision.is_some() {
                local.seq
            } else {
                forwarded.seq
            };
            let label = format!(
                "cargo test {}",
                decision.unwrap_or(if dismissed { "dismissed" } else { "gone" })
            );
            let actor = if decision.is_some() {
                " (by [senator::alice])"
            } else {
                ""
            };
            let notice = client
                .append(
                    &NewEvent::new(
                        committee.clone(),
                        Kind::Question,
                        Address::senator(&worker),
                        "permission prompt",
                    )
                    .to("senator::alice".parse().unwrap())
                    .in_thread(root)
                    .with_meta(meta::HOSTED_APPROVAL, serde_json::json!(true))
                    .with_meta(
                        meta::APPROVAL_WAIT,
                        serde_json::json!({"thread":root, "label":label}),
                    ),
                )
                .await
                .unwrap()
                .event;
            let mut archive = NewEvent::new(
                committee.clone(),
                Kind::Status,
                Address::senator(&worker),
                "",
            )
            .in_thread(notice.seq)
            .with_meta(
                meta::STATUS,
                senate_core::StatusPayload::new(senate_core::StatusState::Archived).value(),
            )
            .with_meta(meta::HOSTED_APPROVAL, serde_json::json!(notice.id));
            if let Some(decision) = decision {
                archive = archive.with_meta(
                    meta::APPROVAL_WAIT,
                    serde_json::json!({"decision":decision,"actor":"[senator::alice]"}),
                );
            } else if dismissed {
                archive =
                    archive.with_meta(meta::APPROVAL_WAIT, serde_json::json!({"dismissed":true}));
            }
            client.append(&archive).await.unwrap();
            let ended = wait_for_event(
                above.admin.as_ref(),
                &committee,
                &format!("{expected}{label}{actor}"),
            )
            .await;
            let notes: Vec<_> = above
                .admin
                .read(&committee, Seq::ZERO, 100)
                .await
                .unwrap()
                .into_iter()
                .filter(|e| e.body.contains(&label) && e.meta.contains_key(meta::APPROVAL_WAIT))
                .collect();
            assert_eq!(notes.len(), 2);
            assert_eq!(notes[0].body, format!("Waiting for approval: {label}"));
            assert_eq!(notes[1].seq, ended.seq);
            for note in notes {
                assert_eq!(note.thread, Some(asked.seq));
                assert_eq!(note.kind, Kind::Note);
                assert!(!note.meta.contains_key(meta::RELAY_ASKED_PERSON));
                assert_eq!(
                    note.meta[meta::ANSWERED_BY],
                    "/acme/alice-desk::demo::senator::claude"
                );
            }
        }
        // The valid waits above passed through the same ordered uplink,
        // so the two earlier notices have already been handled.
        let above_events = above.admin.read(&committee, Seq::ZERO, 100).await.unwrap();
        assert!(above_events.iter().all(|event| {
            !event.body.contains("unrelated-chat-wait") && !event.body.contains("local-only-wait")
        }));
    }
    // Exercise the two logs and their persisted thread mapping, including
    // the local desk routing the request before its recipient escalates.
    {
        use senate_core::{Address, Kind, NewEvent, Source, StatusPayload, StatusState, meta};
        let committee = senate_core::CommitteeId::new("relay").unwrap();
        let child: Address = "alice-desk::relay::speaker".parse().unwrap();
        let alice: Address = "senator::alice".parse().unwrap();
        let claude: Address = "senator::claude".parse().unwrap();
        let source = Source {
            platform: "chat".into(),
            group_id: "team".into(),
            group_name: None,
            simulated: false,
            sender_is_bot: false,
            sender_bot_id: None,
            simulated_by: None,
        };
        let parent_root = above
            .admin
            .append(
                NewEvent::new(committee.clone(), Kind::Request, Address::Speaker, "review")
                    .on_behalf_of(alice.clone())
                    .to(child.clone())
                    .with_source(source.clone()),
            )
            .await
            .unwrap()
            .event;
        let incoming = wait_for_event(top.daemon.admin.as_ref(), &committee, "review").await;
        assert_eq!(incoming.uplink_chat_sender(), Some(&alice));
        let local = top.local_api().unwrap();
        let forwarded = local
            .append(
                &NewEvent::new(committee.clone(), Kind::Request, Address::Speaker, "review")
                    .with_meta(meta::ACTED_BY, serde_json::json!("alice"))
                    .with_meta(meta::RELAYED_FROM, serde_json::json!(incoming.seq))
                    .to(claude.clone()),
            )
            .await
            .unwrap()
            .event;
        assert_eq!(forwarded.uplink_chat_sender(), Some(&alice));
        let mut status = StatusPayload::new(StatusState::Suspended);
        status.escalated_to = Some("alice".parse().unwrap());
        status.reason = Some("which branch?".into());
        top.daemon
            .admin
            .append(
                NewEvent::new(committee.clone(), Kind::Status, claude.clone(), "")
                    .in_thread(forwarded.seq)
                    .with_meta(meta::STATUS, status.value()),
            )
            .await
            .unwrap();
        // The seat parking the thread on alice goes up as the status it
        // is, in the thread above, from this Senate's desk there.
        let asked = wait_for_event(above.admin.as_ref(), &committee, "which branch?").await;
        assert_eq!(asked.kind, Kind::Status);
        assert_eq!(asked.thread, Some(parent_root.seq));
        assert_eq!(asked.from, child);
        assert!(!asked.meta.contains_key(meta::RELAY_ASKED_PERSON));
        assert_eq!(
            asked.meta[meta::ANSWERED_BY],
            "/acme/alice-desk::relay::senator::claude"
        );
        let parked = StatusPayload::of(&asked).unwrap();
        assert_eq!(parked.state, StatusState::Suspended);
        assert_eq!(parked.escalated_to, Some("alice".parse().unwrap()));
        assert_eq!(parked.reason.as_deref(), Some("which branch?"));
        above
            .admin
            .append(
                NewEvent::new(
                    committee.clone(),
                    Kind::Answer,
                    Address::Speaker,
                    "use main",
                )
                .in_thread(parent_root.seq)
                .on_behalf_of(alice.clone())
                .to(child.clone())
                .with_source(source.clone()),
            )
            .await
            .unwrap();
        let answer = wait_for_event(top.daemon.admin.as_ref(), &committee, "use main").await;
        assert_eq!(answer.thread, Some(forwarded.seq));
        assert_eq!(answer.to, std::slice::from_ref(&claude));
        assert_eq!(answer.uplink_chat_sender(), Some(&alice));
        // A reply the Speaker's office relayed leaves the thread above
        // parked, so the desk takes its escalation back there once the
        // reply has reached the seat.
        let taken_back = eventually("the escalation is taken back above", || async {
            child_statuses(above.admin.as_ref(), &committee, parent_root.seq)
                .await
                .into_iter()
                .find(|(_, status)| status.withdraw)
        })
        .await;
        assert_eq!(taken_back.1.state, StatusState::Processing);
        assert_eq!(
            folded(above.admin.as_ref(), &committee, parent_root.seq)
                .await
                .escalation,
            None
        );
        assert_eq!(
            folded(top.daemon.admin.as_ref(), &committee, forwarded.seq)
                .await
                .escalation,
            None
        );
        // A desk can forward into another committee. The parent still knows
        // the original desk, while the reply belongs to the new local task.
        let work = senate_core::CommitteeId::new("work").unwrap();
        let origin = senate_core::Origin {
            locator: "/acme/alice-desk::relay::committee".parse().unwrap(),
            thread: incoming.seq,
        };
        let other = local
            .append(
                &NewEvent::new(work.clone(), Kind::Request, Address::Speaker, "review")
                    .with_meta(meta::ACTED_BY, serde_json::json!("alice"))
                    .with_meta(meta::ORIGIN, origin.value())
                    .to(claude.clone()),
            )
            .await
            .unwrap()
            .event;
        top.daemon
            .admin
            .append(
                NewEvent::new(work.clone(), Kind::Question, claude.clone(), "Which file?")
                    .in_thread(other.seq)
                    .to(alice.clone()),
            )
            .await
            .unwrap();
        let question = wait_for_event(
            above.admin.as_ref(),
            &committee,
            "[senator::alice]: Which file?",
        )
        .await;
        assert_eq!(question.from, child);
        assert_eq!(question.thread, Some(parent_root.seq));
        let simulated = Source {
            simulated: true,
            ..source
        };
        above
            .admin
            .append(
                NewEvent::new(
                    committee.clone(),
                    Kind::Note,
                    Address::Speaker,
                    "simulated reply",
                )
                .in_thread(parent_root.seq)
                .on_behalf_of(alice.clone())
                .to(child)
                .with_source(simulated),
            )
            .await
            .unwrap();
        let note = wait_for_event(top.daemon.admin.as_ref(), &work, "simulated reply").await;
        assert_eq!(note.thread, Some(other.seq));
        assert!(note.is_simulated());
        assert_eq!(note.on_behalf_of, None);
        let claim = NewEvent::new(committee.clone(), Kind::Request, claude, "local secretary")
            .on_behalf_of(alice.clone());
        let local_claim = local.append(&claim).await.unwrap().event;
        assert_eq!(local_claim.uplink_chat_sender(), None);
        let forged = NewEvent::new(committee, Kind::Request, Address::Committee, "forged")
            .on_behalf_of(alice);
        assert!(local.append(&forged).await.is_err());
    }
    machine.shutdown().await;

    // A restart registers again, and keeps its cursors.
    let config: BridgeConfig = toml::from_str(&text).unwrap();
    let hosted: Hosted = toml::from_str(&text).unwrap();
    std::fs::remove_file(paths.hosted("top").join(UplinkStatus::FILE)).unwrap();
    let again = Machine::start_with(paths.clone(), config, hosted, quick())
        .await
        .unwrap();
    assert_eq!(
        registration(&paths).await.registration,
        Registration::Registered
    );
    again.shutdown().await;
    above.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_parent_that_does_not_answer_leaves_the_senate_with_no_parent() {
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::new(dir.path().join("h"));
    let text = "person = \"alice\"\nserver_url = \"http://127.0.0.1:1\"\ntoken = \"t\"\n[local]\n";
    let config: BridgeConfig = toml::from_str(text).unwrap();
    let hosted: Hosted = toml::from_str(text).unwrap();
    let machine = Machine::start_with(paths.clone(), config, hosted, quick())
        .await
        .expect("it starts all the same");
    let top = machine.senate().unwrap();
    assert_eq!(top.daemon.admin.parent(), None);
    assert_eq!(
        top.daemon
            .admin
            .senate_path()
            .expect("hosted Senate path")
            .to_string(),
        "/alice-desk"
    );
    let status = registration(&paths).await;
    assert!(
        matches!(status.registration, Registration::Unreachable { .. }),
        "{status:?}"
    );
    machine.shutdown().await;

    for locale in [Locale::En, Locale::Zh] {
        let text = senated::machine::parent_unreachable("http://127.0.0.1:1", "refused", locale);
        assert!(
            text.contains("http://127.0.0.1:1") && text.contains("Senate"),
            "{text}"
        );
    }
    assert!(senated::machine::parent_unreachable("u", "e", Locale::En).contains("did not answer"));
    assert!(senated::machine::parent_unreachable("u", "e", Locale::Zh).contains("没有应答"));
}

/// The wait between tries to register grows from the poll period and stops
/// at a ceiling.
#[test]
fn the_wait_between_tries_to_register_grows_to_a_ceiling() {
    use senated::machine::uplink::{MAX_BACKOFF, next_backoff};
    let poll = Duration::from_secs(2);
    let mut wait = Duration::ZERO;
    let mut seen = Vec::new();
    for _ in 0..8 {
        wait = next_backoff(wait, poll);
        seen.push(wait.as_secs());
    }
    assert_eq!(seen, [2, 4, 8, 16, 32, 60, 60, 60]);
    assert_eq!(next_backoff(MAX_BACKOFF, poll), MAX_BACKOFF);
    // A poll period longer than the ceiling is the wait.
    let slow = Duration::from_secs(90);
    assert_eq!(next_backoff(Duration::ZERO, slow), slow);
}

/// A parent that is not up when the machine starts: the machine's Senate
/// starts with no parent and keeps trying; when the parent comes up it
/// registers, and its `/v1/me` and `senate status` name the parent.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_parent_that_comes_up_after_the_child_is_learned_and_registered_with() {
    // A port nobody listens on yet.
    let port = {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.local_addr().unwrap().port()
    };
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::new(dir.path().join("h"));
    let text = format!(
        "person = \"alice\"\nserver_url = \"http://127.0.0.1:{port}\"\ntoken = \"tok-alice\"\n[local]\n"
    );
    let config: BridgeConfig = toml::from_str(&text).unwrap();
    let hosted: Hosted = toml::from_str(&text).unwrap();
    let machine = Machine::start_with(paths.clone(), config, hosted, quick())
        .await
        .expect("it starts all the same");
    let top = machine.senate().unwrap();
    assert_eq!(top.daemon.admin.parent(), None);
    assert!(matches!(
        registration(&paths).await.registration,
        Registration::Unreachable { .. }
    ));
    let me = |client: &ApiClient| {
        let client = client.clone();
        async move { client.me().await.unwrap() }
    };
    let here = top.local_api().unwrap();
    assert_eq!(me(&here).await.parent, None);

    // The Senate above comes up, on the address the child was told.
    let config = SenatedConfig::from_toml_str(&format!(
        r#"
listen = "127.0.0.1:{port}"
database_url = "memory:"
name = "acme"

[roster]
speaker = "senator::bob"

[[roster.principals]]
handle = "alice"

[[roster.principals]]
handle = "bob"

[[tokens]]
person = "alice"
token = "tok-alice"

[[tokens]]
person = "bob"
token = "tok-bob"
"#
    ))
    .unwrap();
    let above = Assembly::new(config)
        .without_speaker()
        .start()
        .await
        .unwrap();

    // Registered, with no restart and the local Senate never blocked.
    let mut registered = false;
    for _ in 0..200 {
        let status = registration(&paths).await;
        if status.registration == Registration::Registered {
            registered = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(registered, "the uplink never registered");
    assert_eq!(top.daemon.admin.parent().unwrap().to_string(), "/acme");
    assert_eq!(
        top.daemon
            .admin
            .senate_path()
            .expect("hosted Senate path")
            .to_string(),
        "/acme/alice-desk"
    );
    let learned = me(&here).await;
    assert_eq!(learned.parent.clone().unwrap().to_string(), "/acme");
    assert_eq!(learned.senate_path().to_string(), "/acme/alice-desk");
    let children = ApiClient::new(&above.base_url(), "tok-bob")
        .unwrap()
        .children()
        .await
        .unwrap();
    assert_eq!(children.len(), 1);

    // `senate status` asks the daemon, which asks the Senate again.
    let mut senate = String::new();
    for _ in 0..100 {
        let view = senate_machine::status::collect(&paths).await;
        if let Some(path) = view.ok().and_then(|v| v.senate) {
            senate = path.to_string();
            if senate == "/acme/alice-desk" {
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(senate, "/acme/alice-desk");
    machine.shutdown().await;
    above.shutdown().await.unwrap();
}

/// acme with a third person, carol, who is on `ledger` only.
fn acme_with_carol() -> SenatedConfig {
    SenatedConfig::from_toml_str(
        r#"
listen = "127.0.0.1:0"
database_url = "memory:"
name = "acme"

[roster]
speaker = "senator::bob"

[[roster.principals]]
handle = "alice"

[[roster.principals]]
handle = "bob"

[[roster.principals]]
handle = "carol"
committees = ["ledger"]

[[tokens]]
person = "alice"
token = "tok-alice"

[[tokens]]
person = "bob"
token = "tok-bob"

[[tokens]]
person = "carol"
token = "tok-carol"
"#,
    )
    .unwrap()
}

/// A seat below parking a thread that came from above on a person is
/// passed up as the status it is, to a person the Senate above has and
/// would ask; that person's own word there (an answer, a go-ahead, their
/// closing the thread), however they wrote it, comes back down to the seat
/// that waits and ends the wait on both sides. What ends it below ends it
/// above. Reading either log again stores nothing twice.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_seat_waiting_on_a_person_waits_on_them_above_until_their_word_comes_down() {
    let above = Assembly::new(acme_with_carol())
        .without_speaker()
        .start()
        .await
        .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::new(dir.path().join("h"));
    let machine = machine_under(&above, &paths).await;
    let desk = Desk {
        above: &above,
        top: machine.senate().unwrap(),
        committee: CommitteeId::new("desk").unwrap(),
    };
    let committee = desk.committee.clone();
    let (alice, bob, claude) = (person("alice"), person("bob"), Desk::claude());
    let seat = "/acme/alice-desk::desk::senator::claude";
    let in_thread = |kind: Kind, from: &Address, body: &str, root: Seq| {
        NewEvent::new(committee.clone(), kind, from.clone(), body).in_thread(root)
    };

    // ----- the person asked answers above, in their own name ----------------
    let root = desk.asked_by("bob", "review the parser").await;
    let (incoming, task) = desk.handed(&root).await;
    desk.parks(task.seq, "alice", "which branch?").await;
    let (up, status) = desk.passed_up(root.seq, "which branch?").await;
    assert_eq!(up.from, desk.address());
    assert_eq!(up.body, "which branch?");
    assert_eq!(up.thread, Some(root.seq));
    assert_eq!(status.escalated_to, Some(name("alice")));
    assert_eq!(status.takeover, None);
    assert_eq!(up.meta[meta::ANSWERED_BY], seat);
    assert!(!up.meta.contains_key(meta::RELAY_ASKED_PERSON));
    // Above it is a task thread parked on alice by the desk below, as an
    // agent of acme's own would have parked it.
    let parked = desk.above_thread(root.seq).await;
    assert_eq!(parked.state, StatusState::Suspended);
    let escalation = parked.escalation.expect("parked on alice above");
    assert_eq!(escalation.to, name("alice"));
    assert_eq!(escalation.by, desk.address());
    assert_eq!(escalation.reason.as_deref(), Some("which branch?"));

    // Somebody else's word reaches the seat and ends nothing.
    desk.says(
        "tok-bob",
        in_thread(Kind::Note, &bob, "fyi: CI is red", root.seq).to(desk.address()),
    )
    .await;
    let fyi = arrives(desk.here(), &committee, "fyi: CI is red").await;
    assert_eq!(fyi.thread, Some(task.seq));
    assert_eq!(fyi.to, std::slice::from_ref(&claude));
    // Nor is what a senator presiding as Speaker says for alice her word:
    // it goes to the desk, as it always did, and not to the seat.
    above
        .admin
        .append(
            in_thread(
                Kind::Answer,
                &Address::Speaker,
                "alice says: main",
                root.seq,
            )
            .on_behalf_of(alice.clone())
            .to(desk.address())
            .with_meta(meta::ACTED_BY, serde_json::json!("bob")),
        )
        .await
        .unwrap();
    let presided = arrives(desk.here(), &committee, "alice says: main").await;
    assert_eq!(presided.thread, Some(incoming.seq));
    assert_eq!(presided.on_behalf_of, None);
    let waiting = folded(desk.here(), &committee, task.seq).await;
    assert_eq!(waiting.escalation.map(|e| e.to), Some(name("alice")));
    assert_eq!(
        desk.above_thread(root.seq).await.escalation.map(|e| e.to),
        Some(name("alice"))
    );
    assert!(desk.taken_back(root.seq, 0).await.is_empty());

    // alice answers in an app or from a terminal: no chat platform, so no
    // `source`. It goes to the seat that waits, as from above (it claims
    // nobody's authority here), and the seat no longer waits.
    desk.says(
        "tok-alice",
        in_thread(Kind::Answer, &alice, "use main", root.seq).to(desk.address()),
    )
    .await;
    let word = arrives(desk.here(), &committee, "use main").await;
    assert_eq!(word.kind, Kind::Answer);
    assert_eq!(word.thread, Some(task.seq));
    assert_eq!(word.to, std::slice::from_ref(&claude));
    assert_eq!(word.from, Address::Committee);
    assert_eq!(word.on_behalf_of, None);
    assert!(word.source.is_none());
    assert_eq!(word.uplink_chat_sender(), None);
    assert_eq!(desk.resumed(task.seq).await.state, StatusState::Processing);
    let back = desk.taken_back(root.seq, 1).await;
    assert_eq!(back[0].0.from, desk.address());
    assert_eq!(back[0].1.state, StatusState::Processing);
    assert_eq!(back[0].0.meta[meta::ANSWERED_BY], seat);
    assert_eq!(desk.above_thread(root.seq).await.escalation, None);

    // ----- whom to ask above -------------------------------------------------
    // A person the Senate above does not have: whoever asked the thread.
    let ported = desk.asked_by("bob", "port the lexer").await;
    let (_, port) = desk.handed(&ported).await;
    desk.parks(port.seq, "zoe", "which target?").await;
    let (_, status) = desk.passed_up(ported.seq, "which target?").await;
    assert_eq!(status.escalated_to, Some(name("bob")));
    // bob's answer ends the wait here, though the seat named zoe.
    desk.says(
        "tok-bob",
        in_thread(Kind::Answer, &bob, "wasm", ported.seq).to(desk.address()),
    )
    .await;
    let wasm = arrives(desk.here(), &committee, "wasm").await;
    assert_eq!(wasm.thread, Some(port.seq));
    desk.resumed(port.seq).await;
    desk.taken_back(ported.seq, 1).await;
    // A person it has and will not ask on this committee (carol is on
    // `ledger` only): refused for her, asked of whoever asked the thread.
    let tidied = desk.asked_by("bob", "tidy the ledger").await;
    let (_, tidy) = desk.handed(&tidied).await;
    desk.parks(tidy.seq, "carol", "which entries?").await;
    let (_, status) = desk.passed_up(tidied.seq, "which entries?").await;
    assert_eq!(status.escalated_to, Some(name("bob")));
    // Nobody asked it in their own name: this Senate's owner above.
    let swept = above
        .admin
        .append(
            NewEvent::new(
                committee.clone(),
                Kind::Request,
                Address::Speaker,
                "sweep the cache",
            )
            .to(desk.address()),
        )
        .await
        .unwrap()
        .event;
    let (_, sweep) = desk.handed(&swept).await;
    desk.parks(sweep.seq, "zoe", "all of it?").await;
    let (_, status) = desk.passed_up(swept.seq, "all of it?").await;
    assert_eq!(status.escalated_to, Some(name("alice")));

    // ----- the person closes the thread above --------------------------------
    let doomed = desk.asked_by("bob", "delete the branch").await;
    let (_, delete) = desk.handed(&doomed).await;
    desk.parks(delete.seq, "alice", "sure?").await;
    desk.passed_up(doomed.seq, "sure?").await;
    let mut no = StatusPayload::new(StatusState::Archived);
    no.reason = Some("leave it".into());
    desk.says(
        "tok-alice",
        in_thread(Kind::Status, &alice, "", doomed.seq).with_meta(meta::STATUS, no.value()),
    )
    .await;
    let closed = eventually("the thread is closed below", || async {
        let task = folded(desk.here(), &committee, delete.seq).await;
        (task.state == StatusState::Archived).then_some(task)
    })
    .await;
    assert_eq!(closed.escalation, None);
    assert_eq!(closed.reason.as_deref(), Some("leave it"));

    // ----- a thread above that takes no status --------------------------------
    // A note is no task thread, there as in a Senate from before this: the
    // status is refused (400) and the escalation goes up as the note it
    // always was, answered by a relayed chat reply as before.
    let source = senate_core::Source {
        platform: "chat".into(),
        group_id: "team".into(),
        group_name: None,
        simulated: false,
        sender_is_bot: false,
        sender_bot_id: None,
        simulated_by: None,
    };
    let noted = above
        .admin
        .append(
            NewEvent::new(
                committee.clone(),
                Kind::Note,
                Address::Speaker,
                "deploy at five",
            )
            .on_behalf_of(alice.clone())
            .to(desk.address())
            .with_source(source.clone()),
        )
        .await
        .unwrap()
        .event;
    let (_, deploy) = desk.handed(&noted).await;
    desk.parks(deploy.seq, "alice", "which color?").await;
    let legacy = arrives(
        above.admin.as_ref(),
        &committee,
        "[senator::alice]: which color?",
    )
    .await;
    assert_eq!(legacy.kind, Kind::Note);
    assert_eq!(legacy.thread, Some(noted.seq));
    assert_eq!(legacy.from, desk.address());
    assert_eq!(legacy.meta[meta::RELAY_ASKED_PERSON], "alice");
    above
        .admin
        .append(
            in_thread(Kind::Answer, &Address::Speaker, "blue", noted.seq)
                .on_behalf_of(alice.clone())
                .to(desk.address())
                .with_source(source),
        )
        .await
        .unwrap();
    let blue = arrives(desk.here(), &committee, "blue").await;
    assert_eq!(blue.thread, Some(deploy.seq));
    assert_eq!(blue.uplink_chat_sender(), Some(&alice));
    desk.resumed(deploy.seq).await;

    // ----- a hosted session's permission prompt is never an escalation --------
    let suite = desk.asked_by("bob", "run the suite").await;
    let (_, run) = desk.handed(&suite).await;
    desk.top
        .local_api()
        .unwrap()
        .append(
            &in_thread(Kind::Question, &claude, "permission prompt", run.seq)
                .to(alice.clone())
                .with_meta(meta::HOSTED_APPROVAL, serde_json::json!(true))
                .with_meta(
                    meta::APPROVAL_WAIT,
                    serde_json::json!({"thread": run.seq, "label": "cargo test --all"}),
                ),
        )
        .await
        .unwrap();
    let prompt = arrives(
        above.admin.as_ref(),
        &committee,
        "Waiting for approval: cargo test --all",
    )
    .await;
    assert_eq!(prompt.kind, Kind::Note);
    assert_eq!(prompt.thread, Some(suite.seq));
    assert_eq!(prompt.meta[meta::APPROVAL_WAIT], true);
    assert!(!prompt.meta.contains_key(meta::RELAY_ASKED_PERSON));

    // ----- what ends the wait below ends it above ------------------------------
    let bumped = desk.asked_by("bob", "bump the deps").await;
    let (_, bump) = desk.handed(&bumped).await;
    // The seat takes its escalation back.
    desk.parks(bump.seq, "alice", "major too?").await;
    desk.passed_up(bumped.seq, "major too?").await;
    let mut resume = StatusPayload::new(StatusState::Processing);
    resume.withdraw = true;
    desk.here()
        .append(
            in_thread(Kind::Status, &claude, "", bump.seq).with_meta(meta::STATUS, resume.value()),
        )
        .await
        .unwrap();
    desk.taken_back(bumped.seq, 1).await;
    let free = desk.above_thread(bumped.seq).await;
    assert_eq!(free.escalation, None);
    assert_eq!(free.state, StatusState::Processing);
    // The person answers in the Senate below.
    desk.parks(bump.seq, "alice", "really?").await;
    desk.passed_up(bumped.seq, "really?").await;
    assert!(desk.above_thread(bumped.seq).await.escalation.is_some());
    desk.top
        .local_api()
        .unwrap()
        .append(&in_thread(Kind::Answer, &alice, "yes, all of them", bump.seq).to(claude.clone()))
        .await
        .unwrap();
    desk.taken_back(bumped.seq, 2).await;
    assert_eq!(desk.above_thread(bumped.seq).await.escalation, None);
    // The thread is closed below: above it stops waiting on the person,
    // and stays whoever's it is to close there.
    desk.parks(bump.seq, "alice", "once more?").await;
    desk.passed_up(bumped.seq, "once more?").await;
    desk.here()
        .append(in_thread(Kind::Status, &alice, "", bump.seq).with_meta(
            meta::STATUS,
            StatusPayload::new(StatusState::Archived).value(),
        ))
        .await
        .unwrap();
    let back = desk.taken_back(bumped.seq, 3).await;
    assert_eq!(
        back[2].1.reason.as_deref(),
        Some("Closed in the child Senate.")
    );
    let open = desk.above_thread(bumped.seq).await;
    assert_eq!(open.escalation, None);
    assert_eq!(open.state, StatusState::Processing);

    // ----- reading either log again stores nothing twice -----------------------
    // What the uplink wrote on each side, by id.
    let crossed = |events: Vec<Event>, up: bool| -> Vec<String> {
        events
            .into_iter()
            .filter(|event| !event.body.contains("sentinel"))
            .filter(|event| match up {
                true => event.from.as_child().is_some(),
                false => event.from == Address::Committee,
            })
            .map(|event| event.id.to_string())
            .collect()
    };
    // A round trip that only ends once the uplink has read both logs up
    // to it.
    async fn round_trip(desk: &Desk<'_>, label: &str) {
        let root = desk.asked_by("bob", label).await;
        let incoming = arrives(desk.here(), &desk.committee, label).await;
        let done = format!("{label} done");
        desk.top
            .local_api()
            .unwrap()
            .append(
                &NewEvent::new(
                    desk.committee.clone(),
                    Kind::Answer,
                    Address::Speaker,
                    &done,
                )
                .in_thread(incoming.seq)
                .with_meta(meta::ACTED_BY, serde_json::json!("alice")),
            )
            .await
            .unwrap();
        let answer = arrives(desk.above.admin.as_ref(), &desk.committee, &done).await;
        assert_eq!(answer.thread, Some(root.seq));
    }
    round_trip(&desk, "sentinel one").await;
    let went_up = crossed(all(above.admin.as_ref(), &committee).await, true);
    let came_down = crossed(all(desk.here(), &committee).await, false);
    // The uplink reads its cursors at every pass: without them it reads
    // both logs from the start. (Its pass ends by keeping the cursor above
    // it began with, so the forgetting is repeated to land between passes.)
    for _ in 0..12 {
        for key in ["uplink:cursor:desk", "uplink:child-cursor:desk"] {
            desk.here().save_checkpoint(key, None).await.unwrap();
        }
        tokio::time::sleep(Duration::from_millis(70)).await;
    }
    round_trip(&desk, "sentinel two").await;
    assert_eq!(
        crossed(all(above.admin.as_ref(), &committee).await, true),
        went_up
    );
    assert_eq!(
        crossed(all(desk.here(), &committee).await, false),
        came_down
    );
    // Nothing that was over is in force again, and what still waits does.
    assert_eq!(desk.above_thread(root.seq).await.escalation, None);
    assert_eq!(desk.above_thread(bumped.seq).await.escalation, None);
    assert_eq!(
        desk.above_thread(doomed.seq).await.state,
        StatusState::Archived
    );
    assert!(
        child_statuses(above.admin.as_ref(), &committee, noted.seq)
            .await
            .is_empty()
    );
    assert!(
        child_statuses(above.admin.as_ref(), &committee, suite.seq)
            .await
            .is_empty()
    );
    assert_eq!(desk.above_thread(suite.seq).await.escalation, None);
    assert_eq!(
        desk.above_thread(tidied.seq).await.escalation.map(|e| e.to),
        Some(name("bob"))
    );
    machine.shutdown().await;

    // ----- a restart keeps what waits above -------------------------------------
    let again = machine_under(&above, &paths).await;
    let desk = Desk {
        above: &above,
        top: again.senate().unwrap(),
        committee: committee.clone(),
    };
    desk.says(
        "tok-bob",
        NewEvent::new(committee.clone(), Kind::Note, bob.clone(), "the open ones")
            .in_thread(tidied.seq)
            .to(desk.address()),
    )
    .await;
    let go = arrives(desk.here(), &committee, "the open ones").await;
    assert_eq!(go.thread, Some(tidy.seq));
    assert_eq!(go.to, std::slice::from_ref(&claude));
    desk.resumed(tidy.seq).await;
    desk.taken_back(tidied.seq, 1).await;
    assert_eq!(desk.above_thread(tidied.seq).await.escalation, None);
    round_trip(&desk, "sentinel three").await;
    assert_eq!(desk.taken_back(tidied.seq, 1).await.len(), 1);
    again.shutdown().await;
    above.shutdown().await.unwrap();
}

/// A chat platform that can post to a person privately, and keeps what it
/// was asked to post there.
#[derive(Default)]
#[cfg(feature = "builtin-speaker")]
struct PrivateChat {
    /// (operation id, user, markdown), in order.
    direct: std::sync::Mutex<Vec<(String, String, String)>>,
}

#[cfg(feature = "builtin-speaker")]
impl PrivateChat {
    /// The reference of the private post that says `text`, once posted.
    async fn posted(&self, text: &str) -> String {
        eventually(text, || async {
            self.direct
                .lock()
                .unwrap()
                .iter()
                .find(|(_, _, markdown)| markdown.contains(text))
                .map(|(operation, ..)| format!("dm:{operation}"))
        })
        .await
    }
}

#[cfg(feature = "builtin-speaker")]
#[async_trait::async_trait]
impl senate_core::ChatSurface for PrivateChat {
    fn platform(&self) -> &str {
        "chat"
    }

    async fn post(
        &self,
        _target: senate_core::PostTarget,
        _markdown: &str,
        operation_id: &str,
    ) -> Result<senate_core::Posted, senate_core::SurfaceError> {
        Ok(senate_core::Posted {
            message_ref: format!("group:{operation_id}"),
            thread_ref: None,
            duplicate: false,
        })
    }

    async fn post_direct(
        &self,
        user: &str,
        markdown: &str,
        operation_id: &str,
    ) -> Result<senate_core::Posted, senate_core::SurfaceError> {
        let mut direct = self.direct.lock().unwrap();
        let duplicate = direct
            .iter()
            .any(|(operation, ..)| operation == operation_id);
        if !duplicate {
            direct.push((operation_id.into(), user.into(), markdown.into()));
        }
        Ok(senate_core::Posted {
            message_ref: format!("dm:{operation_id}"),
            thread_ref: None,
            duplicate,
        })
    }
}

/// Both Senates whole: the one above runs the built-in Speaker on a chat
/// platform where alice has an account. A seat below parks a thread on
/// her; the Speaker above offers it to her privately, as it would one of
/// its own agents' (yes or no, nothing else); her yes reaches the seat
/// that waits as her go-ahead, her no closes its thread.
#[cfg(feature = "builtin-speaker")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_private_yes_or_no_to_the_speaker_above_reaches_the_seat_that_waits_below() {
    let config = SenatedConfig::from_toml_str(
        r#"
listen = "127.0.0.1:0"
database_url = "memory:"
name = "acme"

[[roster.principals]]
handle = "alice"

[[roster.principals.accounts]]
platform = "chat"
id = "u_alice"

[[roster.principals]]
handle = "bob"

[[tokens]]
person = "alice"
token = "tok-alice"

[[tokens]]
person = "bob"
token = "tok-bob"
"#,
    )
    .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let chat = std::sync::Arc::new(PrivateChat::default());
    let (mut mount, _mentions) = senated::ChatMount::new(chat.clone());
    let (replies, direct) = tokio::sync::mpsc::channel(8);
    mount.direct = Some(direct);
    let above = Assembly::new(config)
        .speaker(senate_speaker::SpeakerConfig::new(
            dir.path().join("speaker"),
        ))
        .brain(senate_speaker::ScriptedBrain::new())
        .chat(mount)
        .start()
        .await
        .unwrap();
    assert!(above.has_speaker());
    let paths = Paths::new(dir.path().join("h"));
    let machine = machine_under(&above, &paths).await;
    let desk = Desk {
        above: &above,
        top: machine.senate().unwrap(),
        committee: CommitteeId::new("desk").unwrap(),
    };
    let committee = desk.committee.clone();
    let (alice, claude) = (person("alice"), Desk::claude());
    let reply = |to: String, text: &str| senate_core::DirectReply {
        platform: "chat".into(),
        message_ref: format!("reply-to:{to}"),
        reply_to: to,
        sender: person("alice"),
        sender_id: "u_alice".into(),
        text: text.into(),
    };

    // ----- yes -----------------------------------------------------------------
    let root = desk.asked_by("bob", "ship the release").await;
    let (_, task) = desk.handed(&root).await;
    desk.parks(task.seq, "alice", "tag v2 first?").await;
    desk.passed_up(root.seq, "tag v2 first?").await;
    let prompt = chat.posted("tag v2 first?").await;
    assert_eq!(chat.direct.lock().unwrap()[0].1, "u_alice");
    replies.send(reply(prompt, "yes")).await.unwrap();
    // Her yes is her own word in the thread above, to the desk below: no
    // agent of hers there is handed anything.
    let approval = eventually("alice's go-ahead above", || async {
        above
            .admin
            .thread(&committee, root.seq)
            .await
            .unwrap()
            .into_iter()
            .find(|event| event.from == alice && event.kind == Kind::Note)
    })
    .await;
    assert_eq!(approval.to, [desk.address()]);
    // It reaches the seat, which no longer waits, here or above.
    let word = arrives(desk.here(), &committee, &approval.body).await;
    assert_eq!(word.thread, Some(task.seq));
    assert_eq!(word.to, std::slice::from_ref(&claude));
    assert_eq!(desk.resumed(task.seq).await.state, StatusState::Processing);
    desk.taken_back(root.seq, 1).await;
    let free = desk.above_thread(root.seq).await;
    assert_eq!(free.escalation, None);
    assert_ne!(free.state, StatusState::Archived);
    // She is told so, privately.
    eventually("the acknowledgement", || async {
        (chat.direct.lock().unwrap().len() >= 2).then_some(())
    })
    .await;
    // The seat asks her something else in the same thread: asked again,
    // and that yes reaches it too.
    desk.parks(task.seq, "alice", "and the changelog?").await;
    desk.passed_up(root.seq, "and the changelog?").await;
    let prompt = chat.posted("and the changelog?").await;
    replies.send(reply(prompt, "yes")).await.unwrap();
    eventually("her second go-ahead reaches the seat", || async {
        let said = desk
            .here()
            .thread(&committee, task.seq)
            .await
            .unwrap()
            .into_iter()
            .filter(|event| event.body == approval.body && event.to == [claude.clone()])
            .count();
        (said == 2).then_some(())
    })
    .await;
    desk.resumed(task.seq).await;
    desk.taken_back(root.seq, 2).await;
    assert_eq!(desk.above_thread(root.seq).await.escalation, None);

    // ----- no ------------------------------------------------------------------
    let root = desk.asked_by("bob", "drop the table").await;
    let (_, task) = desk.handed(&root).await;
    desk.parks(task.seq, "alice", "is it backed up?").await;
    desk.passed_up(root.seq, "is it backed up?").await;
    let prompt = chat.posted("is it backed up?").await;
    replies.send(reply(prompt, "no")).await.unwrap();
    // Her no closes the thread above (the Speaker's office writes it for
    // her), and that closes the seat's thread below.
    let closed = eventually("the thread is closed below", || async {
        let task = folded(desk.here(), &committee, task.seq).await;
        (task.state == StatusState::Archived).then_some(task)
    })
    .await;
    assert_eq!(closed.escalation, None);
    let declined = desk.above_thread(root.seq).await;
    assert_eq!(declined.state, StatusState::Archived);
    assert_eq!(declined.escalation, None);
    // Closed from above: the desk below has nothing to take back there.
    tokio::time::sleep(Duration::from_millis(600)).await;
    assert!(
        child_statuses(above.admin.as_ref(), &committee, root.seq)
            .await
            .iter()
            .all(|(_, status)| !status.withdraw)
    );
    assert_eq!(
        desk.above_thread(root.seq).await.state,
        StatusState::Archived
    );

    machine.shutdown().await;
    above.settle_speaker().await;
    above.shutdown().await.unwrap();
}

/// What stands between a machine and the Senate above, on loopback: it
/// passes everything on, but answers what it was told to in that Senate's
/// place, until it is healed.
#[derive(Clone, Default)]
struct Gate(std::sync::Arc<std::sync::Mutex<GateState>>);

#[derive(Default)]
struct GateState {
    /// Its own address, and where it leads.
    url: String,
    target: String,
    /// A request that contains the text is passed on, and its reply lost.
    losing: Vec<&'static str>,
    /// A request that contains the text is never answered.
    stalling: Vec<&'static str>,
    /// A request that contains the text is answered with the status and body.
    failing: Vec<(&'static str, u16, &'static str)>,
    /// `METHOD uri\nbody` of every request that was failed.
    failed: Vec<String>,
}

/// As the Senate itself answers, and as a proxy in front of it does.
const OWN_WORDS: &str = r#"{"code":"unavailable","message":"not now"}"#;
const A_PROXY: &str = "<html>Bad Gateway</html>";

impl Gate {
    /// The gate in front of `above`, and its address.
    async fn before(above: &Senated) -> (Self, String) {
        let gate = Self::default();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        gate.leads_to(above);
        gate.0.lock().unwrap().url.clone_from(&url);
        let state = gate.clone();
        let http = reqwest::Client::new();
        let app = axum::Router::new().fallback(move |request: axum::extract::Request| {
            let (state, http) = (state.clone(), http.clone());
            async move { state.pass(&http, request).await }
        });
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (gate, url)
    }

    async fn pass(
        &self,
        http: &reqwest::Client,
        request: axum::extract::Request,
    ) -> axum::response::Response {
        let (head, body) = request.into_parts();
        let body = axum::body::to_bytes(body, usize::MAX).await.unwrap();
        let said = format!(
            "{} {}\n{}",
            head.method,
            head.uri,
            String::from_utf8_lossy(&body)
        );
        let (target, lost) = {
            let mut state = self.0.lock().unwrap();
            let failing = state.failing.iter().find(|(text, ..)| said.contains(text));
            if let Some(&(_, status, answer)) = failing {
                state.failed.push(said);
                return axum::response::Response::builder()
                    .status(status)
                    .body(answer.into())
                    .unwrap();
            }
            let lost = state.losing.iter().any(|text| said.contains(text));
            (state.target.clone(), lost)
        };
        let stalls = |state: &GateState| state.stalling.iter().any(|text| said.contains(text));
        if stalls(&self.0.lock().unwrap()) {
            tokio::time::sleep(Duration::from_secs(60)).await;
        }
        let mut headers = head.headers;
        headers.remove("host");
        headers.remove("content-length");
        let answer = http
            .request(head.method, format!("{target}{}", head.uri))
            .headers(headers)
            .body(body)
            .send()
            .await
            .unwrap();
        if lost {
            self.0.lock().unwrap().failed.push(said);
            return axum::response::Response::builder()
                .status(502)
                .body(A_PROXY.into())
                .unwrap();
        }
        let mut back = axum::response::Response::builder().status(answer.status());
        for (name, value) in answer.headers() {
            if !matches!(name.as_str(), "content-length" | "transfer-encoding") {
                back = back.header(name, value);
            }
        }
        back.body(axum::body::Body::from_stream(answer.bytes_stream()))
            .unwrap()
    }

    /// Answer what contains `text` with `status` from now on.
    fn fails(&self, text: &'static str, status: u16, answer: &'static str) {
        let mut state = self.0.lock().unwrap();
        state.failing.push((text, status, answer));
    }

    /// Leave what contains `text` without an answer from now on.
    fn stalls(&self, text: &'static str) {
        self.0.lock().unwrap().stalling.push(text);
    }

    /// Pass on what contains `text` from now on, and lose the reply.
    fn loses(&self, text: &'static str) {
        self.0.lock().unwrap().losing.push(text);
    }

    fn url(&self) -> String {
        self.0.lock().unwrap().url.clone()
    }

    /// Lead to `above` from now on.
    fn leads_to(&self, above: &Senated) {
        self.0.lock().unwrap().target = above.base_url();
    }

    /// Pass everything on again.
    fn heals(&self) {
        let mut state = self.0.lock().unwrap();
        state.failing.clear();
        state.losing.clear();
        state.stalling.clear();
    }

    fn times(&self, text: &str) -> usize {
        let state = self.0.lock().unwrap();
        state.failed.iter().filter(|s| s.contains(text)).count()
    }

    /// Wait until what contains `text` was failed `count` times.
    async fn failed(&self, text: &str, count: usize) {
        eventually(&format!("{text} is tried {count} times"), || async {
            (self.times(text) >= count).then_some(())
        })
        .await;
    }
}

impl Desk<'_> {
    /// The desk here answers what came down as `incoming`.
    async fn answers(&self, incoming: &Event, body: &str) -> Event {
        self.here()
            .append(
                NewEvent::new(
                    incoming.committee.clone(),
                    Kind::Answer,
                    Address::Speaker,
                    body,
                )
                .in_thread(incoming.seq),
            )
            .await
            .unwrap()
            .event
    }

    /// How far the uplink has read `committee` here.
    async fn read_here(&self, committee: &CommitteeId) -> Seq {
        self.here()
            .checkpoint(&format!("uplink:child-cursor:{committee}"))
            .await
            .unwrap()
            .map_or(Seq::ZERO, |seq| serde_json::from_value(seq).unwrap())
    }
}

/// Answers the Senate above could not take when they were sent (it was
/// stopping, too busy, or a proxy stood in for it) are sent again until it
/// does: each is there once, in order, though the uplink reads on
/// meanwhile. Another committee's go up all the same.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_answer_the_senate_above_could_not_take_is_sent_again_until_it_does() {
    let above = acme().await;
    let (gate, url) = Gate::before(&above).await;
    let dir = tempfile::tempdir().unwrap();
    let machine = machine_at(&url, &Paths::new(dir.path().join("h"))).await;
    let desk = |committee: &str| Desk {
        above: &above,
        top: machine.senate().unwrap(),
        committee: CommitteeId::new(committee).unwrap(),
    };
    let (work, other) = (desk("desk"), desk("ledger"));
    for (status, answer, asked, first, second, beside) in [
        (
            503,
            OWN_WORDS,
            "one?",
            "one: first",
            "one: second",
            "one: beside",
        ),
        (
            502,
            A_PROXY,
            "two?",
            "two: first",
            "two: second",
            "two: beside",
        ),
        (
            429,
            OWN_WORDS,
            "three?",
            "three: first",
            "three: second",
            "three: beside",
        ),
    ] {
        let root = work.asked_by("bob", asked).await;
        let incoming = arrives(work.here(), &work.committee, asked).await;
        let elsewhere = other.asked_by("bob", asked).await;
        let incoming_elsewhere = arrives(other.here(), &other.committee, asked).await;

        gate.fails(first, status, answer);
        let held = work.answers(&incoming, first).await;
        work.answers(&incoming, second).await;
        gate.failed(first, 2).await;
        work.passed(held.seq).await;
        other.answers(&incoming_elsewhere, beside).await;
        let through = arrives(above.admin.as_ref(), &other.committee, beside).await;
        assert_eq!(through.thread, Some(elsewhere.seq));

        gate.heals();
        arrives(above.admin.as_ref(), &work.committee, second).await;
        let answers: Vec<String> = above
            .admin
            .thread(&work.committee, root.seq)
            .await
            .unwrap()
            .into_iter()
            .filter(|event| event.kind == Kind::Answer)
            .map(|event| event.body)
            .collect();
        assert_eq!(answers, [first, second], "{status}");
    }
    machine.shutdown().await;
    above.shutdown().await.unwrap();
}

/// What the Senate above, or a proxy before it, refuses for what it is
/// goes up once, and what comes after it goes on.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_answer_the_senate_above_refuses_is_sent_once() {
    let above = acme().await;
    let (gate, url) = Gate::before(&above).await;
    let dir = tempfile::tempdir().unwrap();
    let machine = machine_at(&url, &Paths::new(dir.path().join("h"))).await;
    let desk = Desk {
        above: &above,
        top: machine.senate().unwrap(),
        committee: CommitteeId::new("desk").unwrap(),
    };
    for (status, answer, asked, first, second) in [
        (400, OWN_WORDS, "one?", "one: refused", "one: after"),
        (413, A_PROXY, "two?", "two: refused", "two: after"),
    ] {
        desk.asked_by("bob", asked).await;
        let incoming = arrives(desk.here(), &desk.committee, asked).await;
        gate.fails(first, status, answer);
        desk.answers(&incoming, first).await;
        desk.answers(&incoming, second).await;
        arrives(above.admin.as_ref(), &desk.committee, second).await;
        assert_eq!(gate.times(first), 1, "{status}");
    }
    machine.shutdown().await;
    above.shutdown().await.unwrap();
}

/// A thread that waits on a person is said to wait on the right one above,
/// and to wait no longer, though the Senate above could not take either at
/// first.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_wait_on_a_person_and_its_end_outlast_a_senate_above_that_cannot_take_them() {
    let above = acme().await;
    let (gate, url) = Gate::before(&above).await;
    let dir = tempfile::tempdir().unwrap();
    let machine = machine_at(&url, &Paths::new(dir.path().join("h"))).await;
    let desk = Desk {
        above: &above,
        top: machine.senate().unwrap(),
        committee: CommitteeId::new("desk").unwrap(),
    };
    let (alice, bob) = (person("alice"), person("bob"));

    // It goes up as the wait it is, not as a note that parks nothing.
    let root = desk.asked_by("bob", "review the parser").await;
    let (_, task) = desk.handed(&root).await;
    gate.fails("which branch?", 503, OWN_WORDS);
    desk.parks(task.seq, "alice", "which branch?").await;
    gate.failed("which branch?", 2).await;
    gate.heals();
    let (_, status) = desk.passed_up(root.seq, "which branch?").await;
    assert_eq!(status.escalated_to, Some(name("alice")));
    let thread = above.admin.thread(&desk.committee, root.seq).await.unwrap();
    assert!(!thread.iter().any(|event| event.kind == Kind::Note));

    // The person's word comes down, and the wait ends above as well.
    let withdrawal = r#""withdraw":true"#;
    gate.fails(withdrawal, 502, A_PROXY);
    desk.says(
        "tok-alice",
        NewEvent::new(
            desk.committee.clone(),
            Kind::Answer,
            alice.clone(),
            "use main",
        )
        .in_thread(root.seq)
        .to(desk.address()),
    )
    .await;
    desk.resumed(task.seq).await;
    gate.failed(withdrawal, 2).await;
    // What else is said above still comes down.
    let next = desk.asked_by("bob", "port the lexer").await;
    let (_, port) = desk.handed(&next).await;
    gate.heals();
    assert_eq!(desk.taken_back(root.seq, 1).await.len(), 1);
    assert_eq!(desk.above_thread(root.seq).await.escalation, None);
    let word = all(desk.here(), &desk.committee).await;
    assert_eq!(word.iter().filter(|e| e.body == "use main").count(), 1);

    // Whom to ask is read above: a read that fails there asks nobody else.
    gate.fails("limit=1\n", 503, OWN_WORDS);
    desk.parks(port.seq, "zoe", "which target?").await;
    gate.failed("limit=1\n", 2).await;
    gate.heals();
    let (_, status) = desk.passed_up(next.seq, "which target?").await;
    assert_eq!(bob, person(status.escalated_to.unwrap().as_str()));
    machine.shutdown().await;
    above.shutdown().await.unwrap();
}

/// A thread for a committee archived here is refused above, once the
/// Senate above can take that; what comes after it is not kept waiting.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_archived_committees_refusal_outlasts_a_senate_above_that_cannot_take_it() {
    let above = acme().await;
    let (gate, url) = Gate::before(&above).await;
    let dir = tempfile::tempdir().unwrap();
    let machine = machine_at(&url, &Paths::new(dir.path().join("h"))).await;
    let desk = |committee: &str| Desk {
        above: &above,
        top: machine.senate().unwrap(),
        committee: CommitteeId::new(committee).unwrap(),
    };
    let (closed, open) = (desk("closed"), desk("open"));
    closed.asked_by("bob", "before").await;
    arrives(closed.here(), &closed.committee, "before").await;
    closed
        .top
        .local_api()
        .unwrap()
        .set_committee_archive(
            &closed.committee,
            &senate_core::api::SetCommitteeArchive {
                archived: true,
                id: senate_core::EventId::derived(0, "archive-closed"),
            },
        )
        .await
        .unwrap();

    gate.fails("is archived and takes no new threads", 503, OWN_WORDS);
    let root = closed.asked_by("bob", "anyone there?").await;
    gate.failed("is archived", 2).await;
    open.asked_by("bob", "and here?").await;
    arrives(open.here(), &open.committee, "and here?").await;
    gate.heals();
    let refusal = eventually("the refusal is said above", || async {
        let thread = above.admin.thread(&closed.committee, root.seq).await;
        let notes = thread.unwrap().into_iter();
        let notes: Vec<_> = notes.filter(|event| event.kind == Kind::Note).collect();
        (!notes.is_empty()).then_some(notes)
    })
    .await;
    assert_eq!(refusal.len(), 1);
    machine.shutdown().await;
    above.shutdown().await.unwrap();
}

impl Desk<'_> {
    /// alice makes the committee here private, or public again.
    async fn private(&self, private: bool, id: &str) {
        self.top
            .local_api()
            .unwrap()
            .set_committee_visibility(
                &self.committee,
                &senate_core::api::SetCommitteeVisibility {
                    private,
                    members: None,
                    id: senate_core::EventId::derived(0, id),
                },
            )
            .await
            .unwrap();
    }

    /// Wait until the uplink has read `committee` here up to `seq`.
    async fn passed(&self, seq: Seq) {
        eventually("the uplink reads on", || async {
            (self.read_here(&self.committee).await >= seq).then_some(())
        })
        .await;
    }

    /// What the thread `root` above holds of `kind`.
    async fn said_above(&self, root: Seq, kind: Kind) -> Vec<Event> {
        let thread = self.above.admin.thread(&self.committee, root).await;
        let thread = thread.unwrap().into_iter();
        thread.filter(|event| event.kind == kind).collect()
    }
}

/// Nothing said on a committee that is private here goes up, into a thread
/// it was asked in before either, and not later when it is public again. A
/// wait on a person that is in force above still ends there, without a
/// word on who ended it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn nothing_said_on_a_private_committee_goes_up() {
    let above = acme().await;
    let dir = tempfile::tempdir().unwrap();
    let machine = machine_under(&above, &Paths::new(dir.path().join("h"))).await;
    let desk = Desk {
        above: &above,
        top: machine.senate().unwrap(),
        committee: CommitteeId::new("desk").unwrap(),
    };
    let asked = desk.asked_by("bob", "which parser?").await;
    let incoming = arrives(desk.here(), &desk.committee, "which parser?").await;
    let waiting = desk.asked_by("bob", "review it").await;
    let (_, parked) = desk.handed(&waiting).await;
    desk.parks(parked.seq, "alice", "which branch?").await;
    desk.passed_up(waiting.seq, "which branch?").await;
    let other = desk.asked_by("bob", "port it").await;
    let (_, port) = desk.handed(&other).await;

    desk.private(true, "close").await;
    desk.answers(&incoming, "the secret one").await;
    desk.parks(port.seq, "alice", "a secret question").await;
    // alice answers claude here: above, the wait was over before that.
    let last = desk
        .here()
        .append(
            NewEvent::new(
                desk.committee.clone(),
                Kind::Answer,
                person("alice"),
                "the secret branch",
            )
            .in_thread(parked.seq)
            .to(Desk::claude()),
        )
        .await
        .unwrap()
        .event;
    desk.passed(last.seq).await;
    assert!(desk.said_above(asked.seq, Kind::Answer).await.is_empty());
    assert!(
        child_statuses(above.admin.as_ref(), &desk.committee, other.seq)
            .await
            .is_empty()
    );

    let back = desk.taken_back(waiting.seq, 1).await;
    assert_eq!(
        back[0].0.meta[meta::ANSWERED_BY],
        "/acme/alice-desk::desk::speaker"
    );

    desk.private(false, "open").await;
    desk.answers(&incoming, "the open one").await;
    arrives(above.admin.as_ref(), &desk.committee, "the open one").await;
    let everything = all(above.admin.as_ref(), &desk.committee).await;
    let everything = serde_json::to_string(&everything).unwrap();
    assert!(!everything.contains("secret"), "{everything}");
    machine.shutdown().await;
    above.shutdown().await.unwrap();
}

/// Nothing from above is brought to a committee that is private here. Who
/// asks it something there is told it was not delivered, once, and not
/// why; nobody else is answered.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn nothing_from_above_reaches_a_private_committee() {
    let above = acme().await;
    let dir = tempfile::tempdir().unwrap();
    let machine = machine_under(&above, &Paths::new(dir.path().join("h"))).await;
    let desk = |committee: &str| Desk {
        above: &above,
        top: machine.senate().unwrap(),
        committee: CommitteeId::new(committee).unwrap(),
    };
    let (closed, open) = (desk("closed"), desk("open"));
    let before = closed.asked_by("bob", "asked before").await;
    let (_, task) = closed.handed(&before).await;
    closed.parks(task.seq, "alice", "which branch?").await;
    closed.passed_up(before.seq, "which branch?").await;
    closed.private(true, "close").await;
    // Nobody is asked above any more what they could not answer.
    closed.taken_back(before.seq, 1).await;

    let bob = person("bob");
    let from_bob = |kind: Kind, body: &str| {
        NewEvent::new(closed.committee.clone(), kind, bob.clone(), body).to(closed.address())
    };
    let fresh = closed.asked_by("bob", "asked after").await;
    closed
        .says(
            "tok-bob",
            from_bob(Kind::Question, "and this?").in_thread(before.seq),
        )
        .await;
    let note = closed
        .says("tok-bob", from_bob(Kind::Note, "just so you know"))
        .await;
    let archived = StatusPayload::new(StatusState::Archived);
    closed
        .says(
            "tok-bob",
            NewEvent::new(closed.committee.clone(), Kind::Status, bob.clone(), "")
                .in_thread(before.seq)
                .with_meta(meta::STATUS, archived.value()),
        )
        .await;
    // Each is answered above before what follows it is read.
    for (root, count) in [(fresh.seq, 1), (before.seq, 1)] {
        let told = eventually("the asker is told", || async {
            let told = closed.said_above(root, Kind::Note).await;
            (told.len() >= count).then_some(told)
        })
        .await;
        assert_eq!(told.len(), count);
        assert_eq!(told[0].to, std::slice::from_ref(&bob));
        assert!(!told[0].body.contains("private"), "{}", told[0].body);
    }
    open.asked_by("bob", "still there?").await;
    arrives(open.here(), &open.committee, "still there?").await;
    assert_eq!(closed.said_above(note.seq, Kind::Note).await.len(), 1);
    let here = all(closed.here(), &closed.committee).await;
    for body in ["asked after", "and this?", "just so you know"] {
        assert!(!here.iter().any(|event| event.body == body), "{body}");
    }
    let thread = folded(closed.here(), &closed.committee, task.seq).await;
    assert_eq!(thread.state, StatusState::Suspended);
    machine.shutdown().await;
    above.shutdown().await.unwrap();
}

impl Desk<'_> {
    /// alice archives the committee here.
    async fn archived(&self, id: &str) {
        self.top
            .local_api()
            .unwrap()
            .set_committee_archive(
                &self.committee,
                &senate_core::api::SetCommitteeArchive {
                    archived: true,
                    id: senate_core::EventId::derived(0, id),
                },
            )
            .await
            .unwrap();
    }
}

/// A thread above that turns to a second committee, archived here: whoever
/// asked is told so, and what else comes down is not stopped by it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_thread_above_that_turns_to_an_archived_committee_does_not_stop_the_link() {
    let above = acme().await;
    let dir = tempfile::tempdir().unwrap();
    let machine = machine_under(&above, &Paths::new(dir.path().join("h"))).await;
    let desk = |committee: &str| Desk {
        above: &above,
        top: machine.senate().unwrap(),
        committee: CommitteeId::new(committee).unwrap(),
    };
    let (closed, open) = (desk("closed"), desk("open"));
    closed.asked_by("bob", "before").await;
    arrives(closed.here(), &closed.committee, "before").await;
    closed.archived("archive-closed").await;

    let root = open.asked_by("bob", "who takes this?").await;
    arrives(open.here(), &open.committee, "who takes this?").await;
    open.says(
        "tok-bob",
        NewEvent::new(
            open.committee.clone(),
            Kind::Question,
            person("bob"),
            "or you?",
        )
        .in_thread(root.seq)
        .to(closed.address()),
    )
    .await;
    open.asked_by("bob", "and this?").await;
    arrives(open.here(), &open.committee, "and this?").await;
    let told = open.said_above(root.seq, Kind::Note).await;
    assert_eq!(told.len(), 1);
    assert_eq!(told[0].from, closed.address());
    assert!(told[0].body.contains("archived"), "{}", told[0].body);
    machine.shutdown().await;
    above.shutdown().await.unwrap();
}

/// What the Senate above decided is not a decision of this one: it comes
/// down as a note.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_decision_above_comes_down_as_a_note() {
    let above = acme().await;
    let dir = tempfile::tempdir().unwrap();
    let machine = machine_under(&above, &Paths::new(dir.path().join("h"))).await;
    let desk = Desk {
        above: &above,
        top: machine.senate().unwrap(),
        committee: CommitteeId::new("desk").unwrap(),
    };
    desk.says(
        "tok-bob",
        NewEvent::new(
            desk.committee.clone(),
            Kind::Decision,
            person("bob"),
            "we ship on Friday",
        )
        .to(desk.address()),
    )
    .await;
    let here = arrives(desk.here(), &desk.committee, "we ship on Friday").await;
    assert_eq!(here.kind, Kind::Note);
    machine.shutdown().await;
    above.shutdown().await.unwrap();
}

/// A Senate above that no longer knows this child, and says so, is
/// registered with again: without a restart here or another log there.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_senate_above_that_forgot_this_child_is_registered_with_again() {
    let above = acme().await;
    let (gate, url) = Gate::before(&above).await;
    let dir = tempfile::tempdir().unwrap();
    let machine = machine_at(&url, &Paths::new(dir.path().join("h"))).await;
    const UNKNOWN: &str = r#"{"code":"not_found","message":"no child Senate is registered here"}"#;
    gate.fails("PUT /v1/children/alice-desk/seats", 404, UNKNOWN);
    gate.failed("PUT /v1/children/alice-desk/seats", 1).await;
    // Any further registration is seen here, and nothing else puts there.
    gate.fails("PUT /v1/children/alice-desk\n", 503, OWN_WORDS);
    gate.failed("PUT /v1/children/alice-desk\n", 1).await;
    gate.heals();
    let desk = Desk {
        above: &above,
        top: machine.senate().unwrap(),
        committee: CommitteeId::new("desk").unwrap(),
    };
    desk.asked_by("bob", "back again?").await;
    arrives(desk.here(), &desk.committee, "back again?").await;
    machine.shutdown().await;
    above.shutdown().await.unwrap();
}

/// The answer to what the desk had forwarded up goes to that question here,
/// and not to another one that stands at its seq: this log was set back or
/// started again since.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_answer_above_does_not_land_in_another_thread_here() {
    let above = acme().await;
    let dir = tempfile::tempdir().unwrap();
    let machine = machine_under(&above, &Paths::new(dir.path().join("h"))).await;
    let desk = Desk {
        above: &above,
        top: machine.senate().unwrap(),
        committee: CommitteeId::new("desk").unwrap(),
    };
    let asked = desk
        .here()
        .append(
            NewEvent::new(
                desk.committee.clone(),
                Kind::Question,
                Desk::claude(),
                "which port?",
            )
            .to(Address::Speaker),
        )
        .await
        .unwrap()
        .event;
    let origin = senate_core::Origin {
        locator: "/acme/alice-desk::desk::senator::claude".parse().unwrap(),
        thread: asked.seq,
    };
    for (question, answer) in [("which colour?", "blue"), ("which port?", "8080")] {
        let up = desk
            .says(
                "tok-alice",
                NewEvent::new(
                    desk.committee.clone(),
                    Kind::Question,
                    desk.address(),
                    question,
                )
                .to(person("bob"))
                .with_meta(meta::ORIGIN, origin.value()),
            )
            .await;
        desk.says(
            "tok-bob",
            NewEvent::new(desk.committee.clone(), Kind::Answer, person("bob"), answer)
                .in_thread(up.seq)
                .to(desk.address()),
        )
        .await;
    }
    let answered = arrives(desk.here(), &desk.committee, "8080").await;
    assert_eq!(answered.thread, Some(asked.seq));
    let thread = desk.here().thread(&desk.committee, asked.seq).await;
    assert!(!thread.unwrap().iter().any(|event| event.body == "blue"));
    machine.shutdown().await;
    above.shutdown().await.unwrap();
}

/// A Senate above behind a gate, and alice's machine under it.
async fn gated(dir: &tempfile::TempDir) -> (Senated, Gate, Machine) {
    let above = acme().await;
    let (gate, url) = Gate::before(&above).await;
    let machine = machine_at(&url, &Paths::new(dir.path().join("h"))).await;
    (above, gate, machine)
}

impl<'a> Desk<'a> {
    fn on(above: &'a Senated, machine: &'a Machine, committee: &str) -> Self {
        Self {
            above,
            top: machine.senate().unwrap(),
            committee: CommitteeId::new(committee).unwrap(),
        }
    }
}

impl Desk<'_> {
    /// `person`'s word above in the thread `root`, to this desk.
    async fn told(&self, root: Seq, handle: &str, body: &str) -> Event {
        let word = NewEvent::new(self.committee.clone(), Kind::Answer, person(handle), body)
            .in_thread(root)
            .to(self.address());
        self.says(&format!("tok-{handle}"), word).await
    }
}

/// What one thread has to say above and cannot keeps no other thread of its
/// committee waiting.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_thread_that_cannot_go_on_above_holds_up_no_other() {
    let dir = tempfile::tempdir().unwrap();
    let (above, gate, machine) = gated(&dir).await;
    let desk = Desk::on(&above, &machine, "desk");
    desk.asked_by("bob", "one?").await;
    let one = arrives(desk.here(), &desk.committee, "one?").await;
    desk.asked_by("bob", "two?").await;
    let two = arrives(desk.here(), &desk.committee, "two?").await;
    gate.fails("one: stuck", 503, OWN_WORDS);
    desk.answers(&one, "one: stuck").await;
    gate.failed("one: stuck", 1).await;
    desk.answers(&two, "two: through").await;
    arrives(above.admin.as_ref(), &desk.committee, "two: through").await;
    gate.heals();
    arrives(above.admin.as_ref(), &desk.committee, "one: stuck").await;
    machine.shutdown().await;
    above.shutdown().await.unwrap();
}

/// Whoever wrote what the Senate above refuses is told, once, in words of
/// this Senate: the seat, the desk's worker, or the desk when nobody is
/// named.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn whoever_wrote_what_is_refused_above_is_told() {
    let dir = tempfile::tempdir().unwrap();
    let (above, gate, machine) = gated(&dir).await;
    let desk = Desk::on(&above, &machine, "desk");
    for (body, from, acted_by) in [
        ("a seat's", Desk::claude(), None),
        ("a worker's", Address::Speaker, Some("claude")),
        ("nobody's", Address::Speaker, None),
    ] {
        desk.asked_by("bob", &format!("{body}?")).await;
        let incoming = arrives(desk.here(), &desk.committee, &format!("{body}?")).await;
        gate.fails(body, 400, OWN_WORDS);
        let mut answer =
            NewEvent::new(desk.committee.clone(), Kind::Answer, from, body).in_thread(incoming.seq);
        if let Some(worker) = acted_by {
            answer = answer.with_meta(meta::ACTED_BY, serde_json::json!(worker));
        }
        let answer = desk.here().append(answer).await.unwrap().event;
        let told = eventually("the author is told", || async {
            let here = all(desk.here(), &desk.committee).await;
            let told: Vec<_> = here
                .into_iter()
                .filter(|e| e.seq > answer.seq && e.from == Address::Committee)
                .collect();
            (!told.is_empty()).then_some(told)
        })
        .await;
        assert_eq!(told.len(), 1, "{body}");
        assert!(told[0].body.contains("not delivered"), "{}", told[0].body);
        assert!(!told[0].body.contains("not now"), "{}", told[0].body);
        if body == "nobody's" {
            assert_eq!(told[0].thread, None);
            assert_eq!(told[0].to, [Address::Speaker]);
        } else {
            assert_eq!(told[0].thread, Some(incoming.seq));
            assert_eq!(told[0].to, [Desk::claude()]);
        }
        gate.heals();
    }
    machine.shutdown().await;
    above.shutdown().await.unwrap();
}

/// What a proxy before the Senate above says is not that Senate's word:
/// nothing is over with it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn what_a_proxy_refuses_is_sent_again() {
    let dir = tempfile::tempdir().unwrap();
    let (above, gate, machine) = gated(&dir).await;
    let desk = Desk::on(&above, &machine, "desk");
    for (status, body) in [(403, "past a 403"), (404, "past a 404")] {
        desk.asked_by("bob", &format!("{body}?")).await;
        let incoming = arrives(desk.here(), &desk.committee, &format!("{body}?")).await;
        gate.fails(body, status, A_PROXY);
        desk.answers(&incoming, body).await;
        gate.failed(body, 2).await;
        gate.heals();
        arrives(above.admin.as_ref(), &desk.committee, body).await;
    }
    machine.shutdown().await;
    above.shutdown().await.unwrap();
}

/// A wait that stands above though its reply was lost ends with the
/// person's word like any other.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_wait_whose_reply_was_lost_ends_with_the_persons_word() {
    let dir = tempfile::tempdir().unwrap();
    let (above, gate, machine) = gated(&dir).await;
    let desk = Desk::on(&above, &machine, "desk");
    let root = desk.asked_by("bob", "review the parser").await;
    let (_, task) = desk.handed(&root).await;
    gate.loses("which branch?");
    desk.parks(task.seq, "alice", "which branch?").await;
    desk.passed_up(root.seq, "which branch?").await;
    desk.told(root.seq, "alice", "use main").await;
    arrives(desk.here(), &desk.committee, "use main").await;
    gate.heals();
    desk.resumed(task.seq).await;
    desk.taken_back(root.seq, 1).await;
    assert_eq!(desk.above_thread(root.seq).await.escalation, None);
    machine.shutdown().await;
    above.shutdown().await.unwrap();
}

/// A person's answer ends the wait they were asked about, not a later one
/// that has not got there yet.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_answer_to_an_earlier_wait_leaves_the_next_in_force() {
    let dir = tempfile::tempdir().unwrap();
    let (above, gate, machine) = gated(&dir).await;
    let desk = Desk::on(&above, &machine, "desk");
    let root = desk.asked_by("bob", "review the parser").await;
    let (_, task) = desk.handed(&root).await;
    desk.parks(task.seq, "alice", "which branch?").await;
    desk.passed_up(root.seq, "which branch?").await;
    gate.fails("delete the old one?", 503, OWN_WORDS);
    desk.parks(task.seq, "alice", "delete the old one?").await;
    gate.failed("delete the old one?", 1).await;
    desk.told(root.seq, "alice", "yes, main").await;
    arrives(desk.here(), &desk.committee, "yes, main").await;
    // What comes down next is read after all that came of the answer.
    desk.asked_by("bob", "port the lexer").await;
    arrives(desk.here(), &desk.committee, "port the lexer").await;
    let waits = folded(desk.here(), &desk.committee, task.seq).await;
    assert!(waits.escalation.is_some(), "the second wait is over");
    // Nor does taking the thread up again above.
    let resumed = StatusPayload::new(StatusState::Processing);
    desk.says(
        "tok-alice",
        NewEvent::new(desk.committee.clone(), Kind::Status, person("alice"), "")
            .in_thread(root.seq)
            .with_meta(meta::STATUS, resumed.value()),
    )
    .await;
    desk.asked_by("bob", "port the printer").await;
    arrives(desk.here(), &desk.committee, "port the printer").await;
    let waits = folded(desk.here(), &desk.committee, task.seq).await;
    assert!(waits.escalation.is_some(), "the second wait is over");
    gate.heals();
    desk.passed_up(root.seq, "delete the old one?").await;
    desk.told(root.seq, "alice", "delete it").await;
    desk.resumed(task.seq).await;
    machine.shutdown().await;
    above.shutdown().await.unwrap();
}

/// An answer in a thread the Senate above no longer has is not put into
/// another one that has its number there now, and its author is told.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_answer_does_not_land_in_another_thread_above() {
    let dir = tempfile::tempdir().unwrap();
    let (above, gate, machine) = gated(&dir).await;
    let desk = Desk::on(&above, &machine, "desk");
    let old = desk.asked_by("bob", "which port?").await;
    let incoming = arrives(desk.here(), &desk.committee, "which port?").await;
    let anew = acme().await;
    let after = Desk::on(&anew, &machine, "desk");
    gate.leads_to(&anew);
    let client = ApiClient::new(&anew.base_url(), "tok-bob").unwrap();
    eventually("the machine registers there too", || async {
        let children = client.children().await.unwrap();
        (!children.is_empty()).then_some(())
    })
    .await;
    let new = after.asked_by("bob", "delete the data?").await;
    assert_eq!(new.seq, old.seq);
    arrives(desk.here(), &desk.committee, "delete the data?").await;
    desk.answers(&incoming, "yes, 8080").await;
    after.asked_by("bob", "and then?").await;
    let next = arrives(desk.here(), &desk.committee, "and then?").await;
    desk.answers(&next, "nothing").await;
    arrives(anew.admin.as_ref(), &desk.committee, "nothing").await;
    let there = after.said_above(new.seq, Kind::Answer).await;
    let there: Vec<_> = there.iter().map(|event| event.body.as_str()).collect();
    assert_eq!(there, [""; 0]);
    eventually("the author is told", || async {
        let here = all(desk.here(), &desk.committee).await;
        here.into_iter().find(|e| e.body.contains("not delivered"))
    })
    .await;
    machine.shutdown().await;
    above.shutdown().await.unwrap();
    anew.shutdown().await.unwrap();
}

/// One committee above that cannot be read stops neither direction for the
/// others.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_committee_above_that_cannot_be_read_stops_no_other() {
    let dir = tempfile::tempdir().unwrap();
    let (above, gate, machine) = gated(&dir).await;
    let (bad, good) = (
        Desk::on(&above, &machine, "aaa"),
        Desk::on(&above, &machine, "desk"),
    );
    bad.asked_by("bob", "before?").await;
    arrives(bad.here(), &bad.committee, "before?").await;
    gate.fails("GET /v1/committees/aaa/events", 500, OWN_WORDS);
    gate.failed("GET /v1/committees/aaa/events", 1).await;
    bad.asked_by("bob", "meanwhile?").await;
    good.asked_by("bob", "and here?").await;
    let incoming = arrives(good.here(), &good.committee, "and here?").await;
    good.answers(&incoming, "here, yes").await;
    arrives(above.admin.as_ref(), &good.committee, "here, yes").await;
    gate.heals();
    arrives(bad.here(), &bad.committee, "meanwhile?").await;
    machine.shutdown().await;
    above.shutdown().await.unwrap();
}

/// Our own answer above, brought back into a thread here that lacks it, is
/// not said above a second time.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_answer_brought_back_from_above_is_not_said_there_again() {
    let dir = tempfile::tempdir().unwrap();
    let (above, _gate, machine) = gated(&dir).await;
    let desk = Desk::on(&above, &machine, "desk");
    let root = desk.asked_by("bob", "which port?").await;
    arrives(desk.here(), &desk.committee, "which port?").await;
    let ours = NewEvent::new(desk.committee.clone(), Kind::Answer, desk.address(), "8080");
    desk.says("tok-alice", ours.in_thread(root.seq)).await;
    let back = arrives(desk.here(), &desk.committee, "8080").await;
    desk.passed(back.seq).await;
    desk.asked_by("bob", "and then?").await;
    let next = arrives(desk.here(), &desk.committee, "and then?").await;
    desk.answers(&next, "nothing").await;
    arrives(above.admin.as_ref(), &desk.committee, "nothing").await;
    assert_eq!(desk.said_above(root.seq, Kind::Answer).await.len(), 1);
    machine.shutdown().await;
    above.shutdown().await.unwrap();
}

/// A Senate above whose log can be set back to a copy of it.
struct Backup {
    log: std::path::PathBuf,
    copy: std::path::PathBuf,
}

impl Backup {
    fn under(dir: &tempfile::TempDir) -> Self {
        let (log, copy) = (dir.path().join("log"), dir.path().join("copy"));
        std::fs::create_dir_all(&log).unwrap();
        Self { log, copy }
    }

    /// The last connection to the log takes these away as it closes, which
    /// can be after the shutdown. Until then nobody else may open or copy it.
    async fn is_closed(&self) {
        eventually("the log is closed", || async {
            let open = |end: &str| self.log.join(format!("acme.db-{end}")).exists();
            (!open("wal") && !open("shm")).then_some(())
        })
        .await;
    }

    async fn acme(&self) -> Senated {
        self.is_closed().await;
        acme_in(&format!("sqlite:{}", self.log.join("acme.db").display())).await
    }

    /// Copy the log of `above`, which is stopped for that and started again.
    async fn taken(&self, above: Senated, gate: &Gate) -> Senated {
        above.shutdown().await.unwrap();
        self.is_closed().await;
        std::fs::create_dir_all(&self.copy).unwrap();
        for file in std::fs::read_dir(&self.log).unwrap() {
            let file = file.unwrap();
            std::fs::copy(file.path(), self.copy.join(file.file_name())).unwrap();
        }
        let above = self.acme().await;
        gate.leads_to(&above);
        above
    }

    /// The Senate above again, on the copy. Nothing leads to it yet.
    async fn restored(&self, above: Senated) -> Senated {
        above.shutdown().await.unwrap();
        self.is_closed().await;
        std::fs::remove_dir_all(&self.log).unwrap();
        std::fs::rename(&self.copy, &self.log).unwrap();
        self.acme().await
    }
}

/// A Senate above whose log was restored from a backup has other events
/// where the uplink had read already: they come down, and what was asked in
/// a thread it lost gets no answer into another one.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_log_above_that_was_set_back_is_read_again() {
    let dir = tempfile::tempdir().unwrap();
    let backup = Backup::under(&dir);
    let above = backup.acme().await;
    let (gate, url) = Gate::before(&above).await;
    let machine = machine_at(&url, &Paths::new(dir.path().join("h"))).await;
    let desk = Desk::on(&above, &machine, "desk");
    desk.asked_by("bob", "one?").await;
    arrives(desk.here(), &desk.committee, "one?").await;

    let above = backup.taken(above, &gate).await;
    let desk = Desk::on(&above, &machine, "desk");
    let lost = desk.asked_by("bob", "lost?").await;
    let incoming = arrives(desk.here(), &desk.committee, "lost?").await;

    let above = backup.restored(above).await;
    let desk = Desk::on(&above, &machine, "desk");
    let other = desk.asked_by("bob", "delete the data?").await;
    assert_eq!(other.seq, lost.seq);
    gate.leads_to(&above);
    arrives(desk.here(), &desk.committee, "delete the data?").await;
    let answer = desk.answers(&incoming, "yes").await;
    desk.told_undelivered(&answer).await;
    assert_eq!(desk.said_above(other.seq, Kind::Answer).await.len(), 0);
    machine.shutdown().await;
    above.shutdown().await.unwrap();
}

impl Desk<'_> {
    /// The note here that `event` was not delivered, once it is there: one.
    async fn told_undelivered(&self, event: &Event) -> Event {
        let what = format!("Seq {} was not delivered", event.seq);
        let told = eventually(&what, || async {
            let here = all(self.here(), &self.committee).await;
            let told: Vec<_> = here
                .into_iter()
                .filter(|e| e.body.starts_with(&what))
                .collect();
            (!told.is_empty()).then_some(told)
        })
        .await;
        assert_eq!(told.len(), 1);
        told[0].clone()
    }

    /// How many threads `senate status` shows as late.
    async fn shows_late(&self, paths: &Paths, count: usize) -> Vec<serde_json::Value> {
        let file = paths.hosted("top").join(UplinkStatus::FILE);
        eventually(&format!("{count} late threads are shown"), || async {
            let text = std::fs::read_to_string(&file).ok()?;
            let status: serde_json::Value = serde_json::from_str(&text).ok()?;
            let late = status["late"].as_array().cloned().unwrap_or_default();
            (late.len() == count).then_some(late)
        })
        .await
    }
}

/// What is late when this Senate stops is said once it runs again: once, in
/// order. Meanwhile it is shown.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn what_is_late_outlasts_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::new(dir.path().join("h"));
    let (above, gate, machine) = gated(&dir).await;
    let desk = Desk::on(&above, &machine, "desk");
    let root = desk.asked_by("bob", "one?").await;
    let incoming = arrives(desk.here(), &desk.committee, "one?").await;
    gate.fails("first", 503, OWN_WORDS);
    let first = desk.answers(&incoming, "first").await;
    let second = desk.answers(&incoming, "second").await;
    desk.passed(second.seq).await;
    let late = desk.shows_late(&paths, 1).await;
    assert_eq!(late[0]["thread"], format!("desk:{}", incoming.seq));
    assert!(late[0]["reason"].as_str().unwrap().contains("not now"));
    machine.shutdown().await;
    gate.heals();

    let machine = machine_at(&gate.url(), &paths).await;
    let desk = Desk::on(&above, &machine, "desk");
    arrives(above.admin.as_ref(), &desk.committee, "second").await;
    desk.shows_late(&paths, 0).await;
    let answers = desk.said_above(root.seq, Kind::Answer).await;
    let answers: Vec<_> = answers.iter().map(|event| event.body.as_str()).collect();
    assert_eq!(answers, ["first", "second"]);
    assert!(first.seq < second.seq);
    machine.shutdown().await;
    above.shutdown().await.unwrap();
}

/// Whether something may go up is asked at every try: a committee made
/// private meanwhile keeps what was late, and its author is told.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn what_is_late_stays_here_when_its_committee_becomes_private() {
    let dir = tempfile::tempdir().unwrap();
    let (above, gate, machine) = gated(&dir).await;
    let desk = Desk::on(&above, &machine, "desk");
    let root = desk.asked_by("bob", "one?").await;
    let incoming = arrives(desk.here(), &desk.committee, "one?").await;
    gate.fails("a secret", 503, OWN_WORDS);
    let answer = desk.answers(&incoming, "a secret").await;
    gate.failed("a secret", 1).await;
    desk.private(true, "private").await;
    gate.heals();
    desk.told_undelivered(&answer).await;
    assert_eq!(desk.said_above(root.seq, Kind::Answer).await.len(), 0);
    machine.shutdown().await;
    above.shutdown().await.unwrap();
}

/// More threads that cannot go on than a pass tries hold up no other, on a
/// committee above that cannot be read either.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn many_late_threads_hold_up_no_other() {
    let dir = tempfile::tempdir().unwrap();
    let (above, gate, machine) = gated(&dir).await;
    let (bad, good) = (
        Desk::on(&above, &machine, "aaa"),
        Desk::on(&above, &machine, "desk"),
    );
    let mut asked = Vec::new();
    for n in 0..5 {
        for desk in [&bad, &good] {
            let body = format!("{} {n}?", desk.committee);
            desk.asked_by("bob", &body).await;
            asked.push(arrives(desk.here(), &desk.committee, &body).await);
        }
    }
    good.asked_by("bob", "well?").await;
    let well = arrives(good.here(), &good.committee, "well?").await;
    // Its pages cannot be read, though the root of a thread there could.
    let pages = "GET /v1/committees/aaa/events?after=4&limit=200";
    gate.fails(pages, 503, OWN_WORDS);
    gate.failed(pages, 1).await;
    gate.fails("stuck", 503, OWN_WORDS);
    for incoming in &asked {
        let body = format!("stuck {} {}", incoming.committee, incoming.seq);
        (if incoming.committee == bad.committee {
            &bad
        } else {
            &good
        })
        .answers(incoming, &body)
        .await;
    }
    good.answers(&well, "well").await;
    arrives(above.admin.as_ref(), &good.committee, "well").await;
    // Nothing is said on a committee that was not read.
    assert_eq!(gate.times("stuck aaa"), 0);
    gate.heals();
    for incoming in &asked {
        let body = format!("stuck {} {}", incoming.committee, incoming.seq);
        let through = arrives(above.admin.as_ref(), &incoming.committee, &body).await;
        assert!(through.thread.is_some());
    }
    machine.shutdown().await;
    above.shutdown().await.unwrap();
}

/// A wait that is over before it got there is not said there at all; one
/// whose thread is closed there meanwhile does not open it again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_wait_that_is_over_is_not_said_above() {
    let dir = tempfile::tempdir().unwrap();
    let (above, gate, machine) = gated(&dir).await;
    let desk = Desk::on(&above, &machine, "desk");
    let root = desk.asked_by("bob", "review the parser").await;
    let (_, task) = desk.handed(&root).await;
    gate.fails("which branch?", 503, OWN_WORDS);
    desk.parks(task.seq, "alice", "which branch?").await;
    gate.failed("which branch?", 1).await;
    let mut status = StatusPayload::new(StatusState::Processing);
    status.withdraw = true;
    let over = NewEvent::new(desk.committee.clone(), Kind::Status, Desk::claude(), "")
        .in_thread(task.seq)
        .with_meta(meta::STATUS, status.value());
    desk.here().append(over).await.unwrap();
    gate.heals();
    desk.shows_late(&Paths::new(dir.path().join("h")), 0).await;
    let said = child_statuses(above.admin.as_ref(), &desk.committee, root.seq).await;
    assert!(said.is_empty(), "{said:?}");

    // It stands there, unknown to us, and the person closes the thread.
    let next = desk.asked_by("bob", "port the lexer").await;
    let (_, port) = desk.handed(&next).await;
    gate.loses("which target?");
    desk.parks(port.seq, "alice", "which target?").await;
    desk.passed_up(next.seq, "which target?").await;
    let closed = StatusPayload::new(StatusState::Archived);
    desk.says(
        "tok-alice",
        NewEvent::new(desk.committee.clone(), Kind::Status, person("alice"), "")
            .in_thread(next.seq)
            .with_meta(meta::STATUS, closed.value()),
    )
    .await;
    eventually("the thread is closed here", || async {
        let task = folded(desk.here(), &desk.committee, port.seq).await;
        (task.state == StatusState::Archived).then_some(())
    })
    .await;
    gate.heals();
    desk.shows_late(&Paths::new(dir.path().join("h")), 0).await;
    let thread = desk.above_thread(next.seq).await;
    assert_eq!(thread.state, StatusState::Archived);
    machine.shutdown().await;
    above.shutdown().await.unwrap();
}

impl Desk<'_> {
    /// claude takes back what it had parked the thread `thread` on.
    async fn takes_back(&self, thread: Seq) {
        let mut status = StatusPayload::new(StatusState::Processing);
        status.withdraw = true;
        let over = NewEvent::new(self.committee.clone(), Kind::Status, Self::claude(), "")
            .in_thread(thread)
            .with_meta(meta::STATUS, status.value());
        self.here().append(over).await.unwrap();
    }
}

/// A wait that stands above unknown to us (its reply was lost) and is over
/// here meanwhile is ended there: by the seat, or as the committee became
/// private.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_wait_that_stands_above_unknown_to_us_is_ended_there() {
    let dir = tempfile::tempdir().unwrap();
    let (above, gate, machine) = gated(&dir).await;
    let desk = Desk::on(&above, &machine, "desk");
    for (private, asked) in [(false, "which branch?"), (true, "which target?")] {
        let root = desk.asked_by("bob", asked).await;
        let (_, task) = desk.handed(&root).await;
        // The reply is lost, and then nothing there can be read.
        gate.loses(asked);
        desk.parks(task.seq, "alice", asked).await;
        gate.failed(asked, 1).await;
        gate.fails("GET /v1/committees/desk/events", 503, OWN_WORDS);
        if private {
            desk.private(true, "private").await;
        } else {
            desk.takes_back(task.seq).await;
        }
        gate.failed("GET /v1/committees/desk/events", 1).await;
        gate.heals();
        desk.taken_back(root.seq, 1).await;
        assert_eq!(desk.above_thread(root.seq).await.escalation, None);
    }
    machine.shutdown().await;
    above.shutdown().await.unwrap();
}

/// A desk that was asked later in a thread above puts a question to a person
/// there like any other. Once they have answered it has nothing more to say:
/// the thread is somebody else's, and may be finished.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_desk_asked_later_adds_nothing_once_the_person_has_answered() {
    let dir = tempfile::tempdir().unwrap();
    let (above, _gate, machine) = gated(&dir).await;
    let desk = Desk::on(&above, &machine, "desk");
    let says =
        |kind, to, body| NewEvent::new(desk.committee.clone(), kind, person("bob"), body).to(to);
    let other = Desk::on(&above, &machine, "work").address();
    let root = says(Kind::Request, other, "review the parser");
    let root = desk.says("tok-bob", root).await;
    let later = says(Kind::Question, desk.address(), "and the lexer?").in_thread(root.seq);
    let later = desk.says("tok-bob", later).await;
    let (_, task) = desk.handed(&later).await;
    desk.parks(task.seq, "alice", "which branch?").await;
    let (parked, _) = desk.passed_up(root.seq, "which branch?").await;
    let waits = desk.above_thread(root.seq).await.escalation;
    assert_eq!(waits.map(|wait| wait.seq), Some(parked.seq));
    desk.told_having_seen(root.seq, "alice", "main", parked.seq)
        .await;
    desk.resumed(task.seq).await;
    // What is said here after that is there: so is all from before.
    desk.asked_by("bob", "one more?").await;
    let incoming = arrives(desk.here(), &desk.committee, "one more?").await;
    desk.answers(&incoming, "no more").await;
    arrives(above.admin.as_ref(), &desk.committee, "no more").await;
    let after: Vec<_> = above
        .admin
        .thread(&desk.committee, root.seq)
        .await
        .unwrap()
        .into_iter()
        .filter(|event| event.seq > parked.seq)
        .map(|event| event.body)
        .collect();
    assert_eq!(after, ["main"]);
    machine.shutdown().await;
    above.shutdown().await.unwrap();
}

/// Where the Senate above takes no `status` that a wait is over, a note
/// says so.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_end_of_a_wait_that_is_refused_as_a_status_goes_up_as_a_note() {
    let dir = tempfile::tempdir().unwrap();
    let (above, gate, machine) = gated(&dir).await;
    let desk = Desk::on(&above, &machine, "desk");
    let root = desk.asked_by("bob", "review the parser").await;
    let (_, task) = desk.handed(&root).await;
    desk.parks(task.seq, "alice", "which branch?").await;
    desk.passed_up(root.seq, "which branch?").await;
    gate.fails(r#""withdraw":true"#, 403, OWN_WORDS);
    desk.takes_back(task.seq).await;
    let body = "No longer waiting for an answer.";
    let note = arrives(above.admin.as_ref(), &desk.committee, body).await;
    assert_eq!((note.kind, note.thread), (Kind::Note, Some(root.seq)));
    machine.shutdown().await;
    above.shutdown().await.unwrap();
}

/// What was said while its committee was private stays there, though the
/// uplink reads it when it is public again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn what_was_said_in_private_stays_there_once_it_is_public_again() {
    let dir = tempfile::tempdir().unwrap();
    let (above, gate, machine) = gated(&dir).await;
    let desk = Desk::on(&above, &machine, "desk");
    let root = desk.asked_by("bob", "one?").await;
    let incoming = arrives(desk.here(), &desk.committee, "one?").await;
    gate.fails("GET /v1/me", 503, OWN_WORDS);
    gate.failed("GET /v1/me", 1).await;
    let before = desk.answers(&incoming, "in public").await;
    desk.private(true, "private").await;
    let unsaid = desk.answers(&incoming, "in private").await;
    desk.private(false, "public").await;
    desk.answers(&incoming, "in public again").await;
    gate.heals();
    arrives(above.admin.as_ref(), &desk.committee, "in public again").await;
    desk.told_undelivered(&unsaid).await;
    let there = desk.said_above(root.seq, Kind::Answer).await;
    let there: Vec<_> = there.iter().map(|event| event.body.as_str()).collect();
    assert_eq!(there, ["in public", "in public again"]);
    assert!(before.seq < unsaid.seq);
    machine.shutdown().await;
    above.shutdown().await.unwrap();
}

/// A person who had seen only the first wait answers that one, though the
/// next stood there already.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_answer_ends_only_a_wait_its_author_had_seen() {
    let dir = tempfile::tempdir().unwrap();
    let (above, _gate, machine) = gated(&dir).await;
    let desk = Desk::on(&above, &machine, "desk");
    let root = desk.asked_by("bob", "review the parser").await;
    let (_, task) = desk.handed(&root).await;
    desk.parks(task.seq, "alice", "which branch?").await;
    let (first, _) = desk.passed_up(root.seq, "which branch?").await;
    desk.parks(task.seq, "alice", "delete the old one?").await;
    desk.passed_up(root.seq, "delete the old one?").await;
    let word = NewEvent::new(
        desk.committee.clone(),
        Kind::Answer,
        person("alice"),
        "yes, main",
    )
    .in_thread(root.seq)
    .to(desk.address())
    .with_meta(meta::SEEN, serde_json::json!(first.seq));
    desk.says("tok-alice", word).await;
    desk.asked_by("bob", "port the lexer").await;
    arrives(desk.here(), &desk.committee, "port the lexer").await;
    let waits = folded(desk.here(), &desk.committee, task.seq).await;
    assert!(waits.escalation.is_some(), "the second wait is over");
    machine.shutdown().await;
    above.shutdown().await.unwrap();
}

/// A thread closed above before anybody here waited on a person is not
/// opened again by that; who waits is told.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_wait_does_not_open_a_closed_thread_above() {
    let dir = tempfile::tempdir().unwrap();
    let (above, _gate, machine) = gated(&dir).await;
    let desk = Desk::on(&above, &machine, "desk");
    let root = desk.asked_by("bob", "review the parser").await;
    let (_, task) = desk.handed(&root).await;
    let closed = StatusPayload::new(StatusState::Archived);
    desk.says(
        "tok-bob",
        NewEvent::new(desk.committee.clone(), Kind::Status, person("bob"), "")
            .in_thread(root.seq)
            .with_meta(meta::STATUS, closed.value()),
    )
    .await;
    assert_eq!(
        desk.above_thread(root.seq).await.state,
        StatusState::Archived
    );
    let wait = desk.parks(task.seq, "alice", "which branch?").await;
    let told = desk.told_undelivered(&wait).await;
    assert_eq!(told.to, [Desk::claude()]);
    assert_eq!(
        desk.above_thread(root.seq).await.state,
        StatusState::Archived
    );
    machine.shutdown().await;
    above.shutdown().await.unwrap();
}

/// What stands above though its reply was lost was delivered: nobody is
/// told otherwise as the committee becomes private.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn what_stands_above_is_not_called_undelivered() {
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::new(dir.path().join("h"));
    let (above, gate, machine) = gated(&dir).await;
    let desk = Desk::on(&above, &machine, "desk");
    let root = desk.asked_by("bob", "one?").await;
    let incoming = arrives(desk.here(), &desk.committee, "one?").await;
    gate.loses("said already");
    desk.answers(&incoming, "said already").await;
    gate.failed("said already", 1).await;
    desk.private(true, "private").await;
    desk.shows_late(&paths, 0).await;
    assert_eq!(desk.said_above(root.seq, Kind::Answer).await.len(), 1);
    let here = all(desk.here(), &desk.committee).await;
    assert!(!here.iter().any(|e| e.body.contains("not delivered")));
    machine.shutdown().await;
    above.shutdown().await.unwrap();
}

/// What was refused above, for a committee that was private, does not come
/// down after all when that is public again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn what_was_refused_does_not_come_down_later() {
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::new(dir.path().join("h"));
    let (above, gate, machine) = gated(&dir).await;
    let desk = Desk::on(&above, &machine, "desk");
    desk.asked_by("bob", "before?").await;
    arrives(desk.here(), &desk.committee, "before?").await;
    desk.private(true, "private").await;
    gate.loses("this was not delivered");
    let refused = desk.asked_by("bob", "anyone there?").await;
    gate.failed("this was not delivered", 1).await;
    desk.private(false, "public").await;
    gate.heals();
    desk.shows_late(&paths, 0).await;
    desk.asked_by("bob", "and now?").await;
    arrives(desk.here(), &desk.committee, "and now?").await;
    assert_eq!(desk.said_above(refused.seq, Kind::Note).await.len(), 1);
    let here = all(desk.here(), &desk.committee).await;
    assert!(!here.iter().any(|e| e.body == "anyone there?"));
    machine.shutdown().await;
    above.shutdown().await.unwrap();
}

/// A committee above that never answers takes its time from the others once,
/// not in every pass.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_committee_above_that_never_answers_starves_no_other() {
    let dir = tempfile::tempdir().unwrap();
    let (above, gate, machine) = gated(&dir).await;
    let (bad, good) = (
        Desk::on(&above, &machine, "aaa"),
        Desk::on(&above, &machine, "desk"),
    );
    bad.asked_by("bob", "before?").await;
    arrives(bad.here(), &bad.committee, "before?").await;
    gate.stalls("GET /v1/committees/aaa/events");
    good.asked_by("bob", "and here?").await;
    let incoming = arrives(good.here(), &good.committee, "and here?").await;
    good.answers(&incoming, "here, yes").await;
    arrives(above.admin.as_ref(), &good.committee, "here, yes").await;
    machine.shutdown().await;
    above.shutdown().await.unwrap();
}

impl Desk<'_> {
    /// bob makes the committee above private, or public again.
    async fn private_above(&self, private: bool, id: &str) {
        ApiClient::new(&self.above.base_url(), "tok-bob")
            .unwrap()
            .set_committee_visibility(
                &self.committee,
                &senate_core::api::SetCommitteeVisibility {
                    private,
                    members: None,
                    id: senate_core::EventId::derived(0, id),
                },
            )
            .await
            .unwrap();
    }
}

/// What this Senate may not read above any more proves nothing: an answer
/// that stands there, its reply lost, is not called undelivered.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn what_cannot_be_read_above_is_not_called_undelivered() {
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::new(dir.path().join("h"));
    let (above, gate, machine) = gated(&dir).await;
    let desk = Desk::on(&above, &machine, "desk");
    let root = desk.asked_by("bob", "one?").await;
    let incoming = arrives(desk.here(), &desk.committee, "one?").await;
    gate.loses("said already");
    desk.answers(&incoming, "said already").await;
    gate.failed("said already", 1).await;
    desk.private_above(true, "private-above").await;
    gate.heals();
    let late = eventually("it is tried without reading", || async {
        let late = desk.shows_late(&paths, 1).await;
        let why = late[0]["reason"].as_str()?.to_owned();
        (!why.contains("502")).then_some(why)
    })
    .await;
    assert!(!late.is_empty());
    let here = all(desk.here(), &desk.committee).await;
    assert!(!here.iter().any(|e| e.body.contains("not delivered")));
    desk.private_above(false, "public-above").await;
    desk.shows_late(&paths, 0).await;
    assert_eq!(desk.said_above(root.seq, Kind::Answer).await.len(), 1);
    let here = all(desk.here(), &desk.committee).await;
    assert!(!here.iter().any(|e| e.body.contains("not delivered")));
    machine.shutdown().await;
    above.shutdown().await.unwrap();
}

/// Whether a thread above is closed is known only when all of it was read:
/// until then nobody's wait goes up into it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_wait_does_not_go_up_into_a_thread_that_cannot_be_read() {
    let dir = tempfile::tempdir().unwrap();
    let (above, gate, machine) = gated(&dir).await;
    let desk = Desk::on(&above, &machine, "desk");
    let root = desk.asked_by("bob", "review the parser").await;
    let (_, task) = desk.handed(&root).await;
    let closed = StatusPayload::new(StatusState::Archived);
    desk.says(
        "tok-bob",
        NewEvent::new(desk.committee.clone(), Kind::Status, person("bob"), "")
            .in_thread(root.seq)
            .with_meta(meta::STATUS, closed.value()),
    )
    .await;
    desk.asked_by("bob", "port the lexer").await;
    arrives(desk.here(), &desk.committee, "port the lexer").await;
    let history = "after=0&limit=200";
    gate.fails(history, 413, A_PROXY);
    let wait = desk.parks(task.seq, "alice", "which branch?").await;
    gate.failed(history, 2).await;
    let state = desk.above_thread(root.seq).await.state;
    assert_eq!(state, StatusState::Archived);
    gate.heals();
    desk.told_undelivered(&wait).await;
    let state = desk.above_thread(root.seq).await.state;
    assert_eq!(state, StatusState::Archived);
    machine.shutdown().await;
    above.shutdown().await.unwrap();
}

/// A wait that got there just before its committee became private is taken
/// back when it is read there: nothing further has to happen here.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_wait_read_above_once_its_committee_is_private_is_taken_back() {
    let dir = tempfile::tempdir().unwrap();
    let (above, gate, machine) = gated(&dir).await;
    let desk = Desk::on(&above, &machine, "desk");
    let root = desk.asked_by("bob", "review the parser").await;
    let (_, task) = desk.handed(&root).await;
    desk.parks(task.seq, "alice", "which branch?").await;
    let pages = "GET /v1/committees/desk/events";
    desk.passed_up(root.seq, "which branch?").await;
    gate.fails(pages, 503, OWN_WORDS);
    desk.private(true, "private").await;
    let change = all(desk.here(), &desk.committee).await.pop().unwrap();
    desk.passed(change.seq).await;
    gate.heals();
    desk.taken_back(root.seq, 1).await;
    assert_eq!(desk.above_thread(root.seq).await.escalation, None);
    machine.shutdown().await;
    above.shutdown().await.unwrap();
}

/// Of several committees above that failed, one that can be read again is,
/// though another goes on failing.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn failing_committees_above_take_turns() {
    let dir = tempfile::tempdir().unwrap();
    let (above, gate, machine) = gated(&dir).await;
    let (bad, good) = (
        Desk::on(&above, &machine, "aaa"),
        Desk::on(&above, &machine, "desk"),
    );
    for desk in [&bad, &good] {
        let body = format!("{} before?", desk.committee);
        desk.asked_by("bob", &body).await;
        arrives(desk.here(), &desk.committee, &body).await;
    }
    let (one, two) = (
        "GET /v1/committees/aaa/events",
        "GET /v1/committees/desk/events",
    );
    gate.fails(one, 503, OWN_WORDS);
    gate.fails(two, 503, OWN_WORDS);
    gate.failed(one, 2).await;
    gate.failed(two, 2).await;
    gate.heals();
    // As good as a lost link, to this committee alone: it ends the reading.
    gate.fails(one, 401, OWN_WORDS);
    good.asked_by("bob", "and here?").await;
    arrives(good.here(), &good.committee, "and here?").await;
    machine.shutdown().await;
    above.shutdown().await.unwrap();
}

/// Only a hosted session's own permission prompt is nobody's message: an
/// answer that merely carries the word for one is, and its author is told.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_answer_that_looks_like_a_prompt_is_not_lost_in_silence() {
    let dir = tempfile::tempdir().unwrap();
    let (above, gate, machine) = gated(&dir).await;
    let desk = Desk::on(&above, &machine, "desk");
    desk.asked_by("bob", "one?").await;
    let incoming = arrives(desk.here(), &desk.committee, "one?").await;
    gate.fails("refuse me", 400, OWN_WORDS);
    let answer = NewEvent::new(
        desk.committee.clone(),
        Kind::Answer,
        Address::Speaker,
        "refuse me",
    )
    .in_thread(incoming.seq)
    .with_meta(meta::APPROVAL_WAIT, serde_json::json!(false));
    let answer = desk.here().append(answer).await.unwrap().event;
    desk.told_undelivered(&answer).await;
    machine.shutdown().await;
    above.shutdown().await.unwrap();
}

impl Desk<'_> {
    /// `incoming` on the committee of this desk, handed on by it to claude
    /// on that of `work`: the task there.
    async fn handed_on(&self, incoming: &Event, work: &Desk<'_>) -> Event {
        let origin = senate_core::Origin {
            locator: format!("/acme/alice-desk::{}::committee", self.committee)
                .parse()
                .unwrap(),
            thread: incoming.seq,
        };
        let task = NewEvent::new(
            work.committee.clone(),
            Kind::Request,
            Address::Speaker,
            &incoming.body,
        )
        .with_meta(meta::ACTED_BY, serde_json::json!("alice"))
        .with_meta(meta::ORIGIN, origin.value())
        .to(Desk::claude());
        let task = work.top.local_api().unwrap().append(&task).await;
        task.unwrap().event
    }

    fn chat() -> senate_core::Source {
        senate_core::Source {
            platform: "test".into(),
            group_id: "team".into(),
            group_name: None,
            simulated: false,
            sender_is_bot: false,
            sender_bot_id: None,
            simulated_by: None,
        }
    }

    /// What `handle` answers above on a chat platform, having seen all up to
    /// `seen` when that is known: the office there says it for them.
    async fn told_in_chat(&self, root: Seq, handle: &str, body: &str, seen: Option<Seq>) {
        let desk = Address::Speaker;
        let mut word = NewEvent::new(self.committee.clone(), Kind::Answer, desk, body)
            .on_behalf_of(person(handle))
            .with_source(Self::chat())
            .to(self.address())
            .in_thread(root);
        if let Some(seen) = seen {
            word = word.with_meta(meta::SEEN, serde_json::json!(seen));
        }
        self.above.admin.append(word).await.unwrap();
    }

    /// What `handle` writes above on a chat platform.
    async fn chats(&self, root: Seq, handle: &str, body: &str) -> Event {
        let chat = NewEvent::new(self.committee.clone(), Kind::Chat, person(handle), body);
        let chat = chat.in_thread(root).with_source(Self::chat());
        self.above.admin.append(chat).await.unwrap().event
    }

    /// The office above passes `chat` on, by now.
    async fn passed_on(&self, chat: &Event) {
        let office = Address::Speaker;
        let word = NewEvent::new(self.committee.clone(), Kind::Answer, office, &chat.body)
            .on_behalf_of(chat.from.clone())
            .with_source(Self::chat())
            .to(self.address())
            .in_thread(chat.thread.unwrap())
            .with_meta(meta::RELAYED_FROM, serde_json::json!(chat.seq));
        self.above.admin.append(word).await.unwrap();
    }

    /// The same, for a request that came from a chat platform.
    async fn handed_in_chat(&self, incoming: &Event, work: &Desk<'_>) -> Event {
        let origin = senate_core::Origin {
            locator: format!("/acme/alice-desk::{}::committee", self.committee)
                .parse()
                .unwrap(),
            thread: incoming.seq,
        };
        let task = NewEvent::new(
            work.committee.clone(),
            Kind::Request,
            Address::Speaker,
            &incoming.body,
        )
        .with_meta(meta::ORIGIN, origin.value())
        .with_source(Self::chat())
        .to(Desk::claude());
        let task = work.here().append(task).await.unwrap().event;
        eventually("it is linked", || async {
            let kept = self.here().checkpoints("uplink:down:").await.unwrap();
            let to = serde_json::json!([work.committee, task.seq, Desk::claude()]);
            kept.iter()
                .any(|(_, brought)| brought["recipient"] == to)
                .then_some(())
        })
        .await;
        task
    }

    /// What is kept about the thread `root` above, as a version left it
    /// that knew of the task linked last and no other.
    async fn as_before_links(&self, root: Seq) {
        let key = format!("uplink:down:{}:{root}", self.committee);
        let mut kept = self.here().checkpoint(&key).await.unwrap().unwrap();
        kept.as_object_mut().unwrap().remove("linked").unwrap();
        assert!(kept["recipient"].is_array());
        let kept = self.here().save_checkpoint(&key, Some(kept));
        kept.await.unwrap();
    }

    /// Read `event` above, and what follows it, a second time, as if it
    /// had stopped before the cursor was kept. A pass that runs just then
    /// keeps its own cursor over this one: more than once.
    async fn read_again(&self, event: &Event) {
        self.caught_up().await;
        let key = format!("uplink:cursor:{}", self.committee);
        for _ in 0..5 {
            let cursor = Some(serde_json::json!(event.seq.0 - 1));
            let cursor = self.here().save_checkpoint(&key, cursor);
            cursor.await.unwrap();
            self.caught_up().await;
        }
    }

    /// `bob` asks the seat itself for `body`, which has a session here for as
    /// long as the first of what this returns is kept: (that, the request
    /// above, the task here).
    async fn asked_directly(&self, body: &str) -> (impl Sized + use<>, Event, Event) {
        let api = self.top.local_api().unwrap();
        let agent = Self::claude().as_senator().unwrap().clone();
        let stream = api.open_stream(&self.committee, Seq::ZERO, &agent);
        let online = stream.await.unwrap();
        let beat = senate_core::api::Heartbeat {
            dir: None,
            branch: None,
            hosted: None,
            paused: false,
            agent,
            sessions: 1,
            cursor: Seq::ZERO,
            left: false,
        };
        api.heartbeat(&self.committee, &beat).await.unwrap();
        let root = NewEvent::new(self.committee.clone(), Kind::Request, person("bob"), body)
            .to(self.address())
            .with_meta(
                meta::INTENDED,
                serde_json::json!("/acme/alice-desk::desk::senator::claude"),
            );
        let root = self.above.admin.append(root).await.unwrap().event;
        let task = arrives(self.here(), &self.committee, body).await;
        assert_eq!(task.to, [Self::claude()]);
        // The office here puts such a request to the person first: a wait
        // from before that would be over.
        eventually("it is triaged", || async {
            let task = folded(self.here(), &self.committee, task.seq).await;
            task.escalation.is_some().then_some(())
        })
        .await;
        (online, root, task)
    }

    /// How often the desk here is asked to pass `body` on: on its docket.
    async fn asked_to_pass_on(&self, body: &str) -> usize {
        let api = self.top.local_api().unwrap();
        let items = api.docket(&self.committee).await.unwrap().items;
        let asks = |item: &senate_core::DocketItem| {
            item.event.to == [Address::Speaker]
                && item.event.body != body
                && item.event.body.ends_with(body)
        };
        items.iter().filter(|item| asks(item)).count()
    }

    /// What `handle` says above that is no answer.
    async fn remarks(&self, root: Seq, handle: &str, body: &str) -> Event {
        let word = NewEvent::new(self.committee.clone(), Kind::Note, person(handle), body)
            .in_thread(root)
            .to(self.address());
        self.says(&format!("tok-{handle}"), word).await
    }

    /// What `handle` answers above, having seen all up to `seen`.
    async fn told_having_seen(&self, root: Seq, handle: &str, body: &str, seen: Seq) -> Event {
        let word = NewEvent::new(self.committee.clone(), Kind::Answer, person(handle), body)
            .in_thread(root)
            .to(self.address())
            .with_meta(meta::SEEN, serde_json::json!(seen));
        self.says(&format!("tok-{handle}"), word).await
    }

    /// The seat asks `handle` in a plain question, which goes up as a note:
    /// that note.
    async fn asks_plainly(&self, thread: Seq, handle: &str, body: &str, at: &Desk<'_>) -> Event {
        let ask = NewEvent::new(self.committee.clone(), Kind::Question, Desk::claude(), body);
        let ask = ask.in_thread(thread).to(person(handle));
        self.here().append(ask).await.unwrap();
        let note = format!("[senator::{handle}]: {body}");
        arrives(self.above.admin.as_ref(), &at.committee, &note).await
    }

    /// Wait until all that was said above by now was brought here: a later
    /// request, put to this committee, was.
    async fn caught_up(&self) {
        let body = format!("caught up? {}", senate_core::EventId::new());
        self.asked_by("bob", &body).await;
        arrives(self.here(), &self.committee, &body).await;
    }

    /// Wait until `count` waits are known here to be in force above.
    async fn noted(&self, count: usize) {
        eventually("the waits are noted", || async {
            let noted = self.here().checkpoints("uplink:escalated:").await.unwrap();
            (noted.len() == count).then_some(())
        })
        .await;
    }

    /// Whether `body` was said on the committee here.
    async fn holds(&self, body: &str) -> bool {
        let here = all(self.here(), &self.committee).await;
        here.iter().any(|event| event.body == body)
    }
}

/// What was said while its committee was private stays there, also when the
/// thread came down to another committee and was handed on to that one.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn what_was_said_in_private_stays_there_in_a_thread_handed_on() {
    let dir = tempfile::tempdir().unwrap();
    let (above, gate, machine) = gated(&dir).await;
    let desk = Desk::on(&above, &machine, "desk");
    let work = Desk::on(&above, &machine, "work");
    // The thread at the desk has a higher number than all that follows.
    for n in 0..4 {
        desk.asked_by("bob", &format!("{n}?")).await;
    }
    let root = desk.asked_by("bob", "review it").await;
    let incoming = arrives(desk.here(), &desk.committee, "review it").await;
    let task = desk.handed_on(&incoming, &work).await;
    gate.fails("GET /v1/me", 503, OWN_WORDS);
    gate.failed("GET /v1/me", 1).await;
    work.private(true, "private").await;
    let unsaid = work.parks(task.seq, "alice", "private detail").await;
    work.private(false, "public").await;
    gate.heals();
    work.told_undelivered(&unsaid).await;
    work.parks(task.seq, "alice", "which branch?").await;
    desk.passed_up(root.seq, "which branch?").await;
    let there = all(above.admin.as_ref(), &desk.committee).await;
    let there = serde_json::to_string(&there).unwrap();
    assert!(!there.contains("private detail"));
    machine.shutdown().await;
    above.shutdown().await.unwrap();
}

/// A committee that was archived above meanwhile can still be read, and is
/// told what it waits for.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn what_waits_on_a_committee_archived_above_gets_there() {
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::new(dir.path().join("h"));
    let (above, gate, machine) = gated(&dir).await;
    let desk = Desk::on(&above, &machine, "desk");
    desk.asked_by("bob", "before?").await;
    arrives(desk.here(), &desk.committee, "before?").await;
    desk.archived("archived-here").await;
    let notice = "is archived and takes no new threads";
    gate.fails(notice, 503, OWN_WORDS);
    let asked = desk.asked_by("bob", "anyone there?").await;
    desk.shows_late(&paths, 1).await;
    ApiClient::new(&above.base_url(), "tok-bob")
        .unwrap()
        .set_committee_archive(
            &desk.committee,
            &senate_core::api::SetCommitteeArchive {
                archived: true,
                id: senate_core::EventId::derived(0, "archived-above"),
            },
        )
        .await
        .unwrap();
    gate.heals();
    let told = eventually("bob is told", || async {
        let said = desk.said_above(asked.seq, Kind::Note).await;
        (!said.is_empty()).then_some(said)
    })
    .await;
    assert!(told[0].body.contains(notice), "{}", told[0].body);
    desk.shows_late(&paths, 0).await;
    machine.shutdown().await;
    above.shutdown().await.unwrap();
}

/// The command in a permission prompt that came up in private is not told
/// when the prompt is answered in public.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_prompt_from_a_private_time_is_not_told_when_it_ends() {
    let dir = tempfile::tempdir().unwrap();
    let (above, _gate, machine) = gated(&dir).await;
    let desk = Desk::on(&above, &machine, "desk");
    let root = desk.asked_by("bob", "review it").await;
    let (_, task) = desk.handed(&root).await;
    let client = desk.top.local_api().unwrap();
    let mut last = Seq::ZERO;
    for private in [true, false] {
        if private {
            desk.private(true, "private").await;
        }
        let label = if private {
            "mail secret.txt"
        } else {
            "cargo test"
        };
        let notice = NewEvent::new(
            desk.committee.clone(),
            Kind::Question,
            Desk::claude(),
            "permission prompt",
        )
        .to(person("alice"))
        .in_thread(task.seq)
        .with_meta(meta::HOSTED_APPROVAL, serde_json::json!(true))
        .with_meta(
            meta::APPROVAL_WAIT,
            serde_json::json!({"thread": task.seq, "label": label}),
        );
        let notice = client.append(&notice).await.unwrap().event;
        if private {
            desk.private(false, "public").await;
        }
        let archived = StatusPayload::new(StatusState::Archived);
        let end = NewEvent::new(desk.committee.clone(), Kind::Status, Desk::claude(), "")
            .in_thread(notice.seq)
            .with_meta(meta::STATUS, archived.value())
            .with_meta(meta::HOSTED_APPROVAL, serde_json::json!(notice.id))
            .with_meta(
                meta::APPROVAL_WAIT,
                serde_json::json!({"decision": "allow", "actor": "[senator::alice]"}),
            );
        last = client.append(&end).await.unwrap().event.seq;
    }
    desk.passed(last).await;
    let there = all(above.admin.as_ref(), &desk.committee).await;
    let there = serde_json::to_string(&there).unwrap();
    assert!(there.contains("Approved: cargo test"), "{there}");
    assert!(!there.contains("secret"), "{there}");
    machine.shutdown().await;
    above.shutdown().await.unwrap();
}

/// A desk whose committee is private speaks above for no other committee
/// either: what it had passed up for one is taken back, who asks later is
/// told, and so is the person whose answer reaches nobody.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_private_desk_passes_nothing_up_for_another_committee() {
    let above = acme().await;
    let dir = tempfile::tempdir().unwrap();
    let machine = machine_under(&above, &Paths::new(dir.path().join("h"))).await;
    let (desk, work) = (
        Desk::on(&above, &machine, "desk"),
        Desk::on(&above, &machine, "work"),
    );
    let mut tasks = Vec::new();
    for body in ["review the lexer", "review the parser"] {
        let root = desk.asked_by("bob", body).await;
        let incoming = arrives(desk.here(), &desk.committee, body).await;
        tasks.push((root, desk.handed_on(&incoming, &work).await));
    }
    let [(before, one), (after, two)] = tasks.as_slice() else {
        unreachable!()
    };
    work.parks(one.seq, "alice", "asked before").await;
    desk.passed_up(before.seq, "asked before").await;
    desk.noted(1).await;
    desk.private(true, "private").await;
    desk.taken_back(before.seq, 1).await;
    let late = work.parks(two.seq, "alice", "asked after").await;
    work.told_undelivered(&late).await;
    assert_eq!(desk.above_thread(after.seq).await.escalation, None);

    // An answer, and what an approval on a chat platform is written as.
    for (n, kind) in [Kind::Answer, Kind::Note].into_iter().enumerate() {
        let word = NewEvent::new(desk.committee.clone(), kind, person("alice"), "use main")
            .in_thread(before.seq)
            .to(desk.address());
        desk.says("tok-alice", word).await;
        eventually("alice is told", || async {
            let mut told = desk.said_above(before.seq, Kind::Note).await;
            told.retain(|note| note.from == desk.address() && note.to == [person("alice")]);
            let all = told.iter().all(|note| note.body.contains("not delivered"));
            (told.len() == n + 1 && all).then_some(())
        })
        .await;
    }
    assert!(!desk.holds("use main").await && !work.holds("use main").await);
    machine.shutdown().await;
    above.shutdown().await.unwrap();
}

/// What is said above in a thread that was handed on to a committee that is
/// private now stays with the desk it was said to.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn nothing_from_above_reaches_a_private_committee_a_thread_was_handed_to() {
    let above = acme().await;
    let dir = tempfile::tempdir().unwrap();
    let machine = machine_under(&above, &Paths::new(dir.path().join("h"))).await;
    let (desk, work) = (
        Desk::on(&above, &machine, "desk"),
        Desk::on(&above, &machine, "work"),
    );
    let root = desk.asked_by("bob", "review it").await;
    let incoming = arrives(desk.here(), &desk.committee, "review it").await;
    let task = desk.handed_on(&incoming, &work).await;
    work.parks(task.seq, "alice", "which branch?").await;
    desk.passed_up(root.seq, "which branch?").await;
    desk.noted(1).await;
    work.private(true, "private").await;
    desk.taken_back(root.seq, 1).await;
    desk.told(root.seq, "bob", "use main").await;
    let word = arrives(desk.here(), &desk.committee, "use main").await;
    assert_eq!(word.thread, Some(incoming.seq));
    assert!(!work.holds("use main").await);

    // Nor does an answer that stands there in the desk's own name.
    desk.private(true, "private").await;
    let ours = NewEvent::new(desk.committee.clone(), Kind::Answer, desk.address(), "8080");
    desk.says("tok-alice", ours.in_thread(root.seq)).await;
    Desk::on(&above, &machine, "open").caught_up().await;
    desk.private(false, "public").await;
    desk.caught_up().await;
    assert!(!desk.holds("8080").await);
    machine.shutdown().await;
    above.shutdown().await.unwrap();
}

/// Two tasks of one thread above ask a person: their answer goes to the one
/// whose question they had seen, and ends that wait alone. Closed above,
/// the thread is closed in both.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_answer_goes_to_the_task_whose_question_was_seen() {
    let above = acme().await;
    let dir = tempfile::tempdir().unwrap();
    let machine = machine_under(&above, &Paths::new(dir.path().join("h"))).await;
    let desk = Desk::on(&above, &machine, "desk");
    // On two committees, and on one.
    for (n, committees) in [["one", "two"], ["one", "one"]].iter().enumerate() {
        let (one, two) = (
            Desk::on(&above, &machine, committees[0]),
            Desk::on(&above, &machine, committees[1]),
        );
        let body = format!("review {n}");
        let root = desk.asked_by("bob", &body).await;
        let incoming = arrives(desk.here(), &desk.committee, &body).await;
        let first = desk.handed_on(&incoming, &one).await;
        let second = desk.handed_on(&incoming, &two).await;
        one.parks(first.seq, "alice", "which branch?").await;
        let (seen, _) = desk.passed_up(root.seq, "which branch?").await;
        two.parks(second.seq, "alice", "delete the table?").await;
        desk.passed_up(root.seq, "delete the table?").await;
        desk.noted(2).await;
        let yes = format!("yes, main {n}");
        let word = NewEvent::new(desk.committee.clone(), Kind::Answer, person("alice"), &yes)
            .in_thread(root.seq)
            .to(desk.address())
            .with_meta(meta::SEEN, serde_json::json!(seen.seq));
        desk.says("tok-alice", word).await;
        let word = arrives(one.here(), &one.committee, &yes).await;
        assert_eq!(word.thread, Some(first.seq));
        one.resumed(first.seq).await;
        desk.caught_up().await;
        assert_eq!(
            two.holds(&yes).await,
            one.committee == two.committee,
            "it went to the second too"
        );
        let waits = folded(two.here(), &two.committee, second.seq).await;
        assert!(waits.escalation.is_some(), "the second wait is over");
        let archived = StatusPayload::new(StatusState::Archived);
        let close = NewEvent::new(desk.committee.clone(), Kind::Status, person("alice"), "")
            .in_thread(root.seq)
            .with_meta(meta::STATUS, archived.value());
        desk.says("tok-alice", close).await;
        for (at, task) in [(&one, &first), (&two, &second)] {
            eventually("the task is closed", || async {
                let task = folded(at.here(), &at.committee, task.seq).await;
                (task.state == StatusState::Archived).then_some(())
            })
            .await;
        }
        desk.noted(0).await;
    }
    machine.shutdown().await;
    above.shutdown().await.unwrap();
}

/// A yes of someone who says they had not seen what the only task asks goes
/// to the desk: that seat would take it for its answer. So it is when what
/// is kept is an earlier version's, and when nothing waits any more.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_yes_to_what_was_not_seen_stays_with_the_desk() {
    let above = acme().await;
    let dir = tempfile::tempdir().unwrap();
    let machine = machine_under(&above, &Paths::new(dir.path().join("h"))).await;
    let desk = Desk::on(&above, &machine, "desk");
    let work = Desk::on(&above, &machine, "work");
    let question = |thread, body: &str| {
        NewEvent::new(work.committee.clone(), Kind::Question, Desk::claude(), body)
            .in_thread(thread)
            .to(person("alice"))
    };
    let cases = [
        "waits",
        "waited",
        "waits, upgraded",
        "waited, upgraded",
        "asked, upgraded",
    ];
    for case in cases {
        let root = desk.asked_by("bob", case).await;
        let incoming = arrives(desk.here(), &desk.committee, case).await;
        let task = desk.handed_on(&incoming, &work).await;
        let what = format!("delete it? {case}");
        if case.starts_with("asked") {
            work.here().append(question(task.seq, &what)).await.unwrap();
            let note = format!("[senator::alice]: {what}");
            arrives(above.admin.as_ref(), &desk.committee, &note).await;
        } else {
            work.parks(task.seq, "alice", &what).await;
            desk.passed_up(root.seq, &what).await;
        }
        if case.starts_with("waited") {
            desk.told(root.seq, "alice", "no").await;
            work.resumed(task.seq).await;
        }
        desk.caught_up().await;
        if case.ends_with("upgraded") {
            desk.as_before_links(root.seq).await;
        }
        let yes = format!("yes {case}");
        desk.told_having_seen(root.seq, "alice", &yes, root.seq)
            .await;
        let word = arrives(desk.here(), &desk.committee, &yes).await;
        assert_eq!(word.thread, Some(incoming.seq), "{case}");
        assert!(!work.holds(&yes).await, "{case}: it went to the task");
        let waits = folded(work.here(), &work.committee, task.seq).await;
        assert_eq!(waits.escalation.is_some(), case.starts_with("waits"));
    }
    machine.shutdown().await;
    above.shutdown().await.unwrap();
}

/// A task the thread was handed on to last gets a yes that was said when
/// its own question had not got above: that is not what it is for. It gets
/// what is said again once it takes back what was refused there.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_yes_does_not_go_to_a_question_that_is_not_there() {
    let dir = tempfile::tempdir().unwrap();
    let (above, gate, machine) = gated(&dir).await;
    let desk = Desk::on(&above, &machine, "desk");
    let work = Desk::on(&above, &machine, "work");
    let root = desk.asked_by("bob", "review it").await;
    let incoming = arrives(desk.here(), &desk.committee, "review it").await;
    let first = desk.handed_on(&incoming, &work).await;
    work.parks(first.seq, "alice", "which branch?").await;
    desk.passed_up(root.seq, "which branch?").await;
    desk.noted(1).await;
    let second = desk.handed_in_chat(&incoming, &work).await;
    desk.remarks(root.seq, "bob", "be quick").await;
    let word = arrives(work.here(), &work.committee, "be quick").await;
    assert_eq!(word.thread, Some(second.seq));

    // Still on its way.
    gate.fails("delete everything?", 503, OWN_WORDS);
    work.parks(second.seq, "alice", "delete everything?").await;
    gate.failed("delete everything?", 1).await;
    desk.remarks(root.seq, "alice", "yes, main").await;
    let word = arrives(work.here(), &work.committee, "yes, main").await;
    assert_eq!(word.thread, Some(first.seq));
    work.resumed(first.seq).await;
    // Refused for good, and it still waits here.
    gate.heals();
    gate.fails("delete everything?", 400, OWN_WORDS);
    let waits = folded(work.here(), &work.committee, second.seq).await;
    let waits = waits.escalation.unwrap();
    let asked = work.here().get(&work.committee, waits.seq).await;
    work.told_undelivered(&asked.unwrap().unwrap()).await;
    desk.remarks(root.seq, "alice", "yes, do").await;
    let word = arrives(work.here(), &work.committee, "yes, do").await;
    assert_eq!(word.thread, Some(first.seq));
    work.takes_back(second.seq).await;
    desk.remarks(root.seq, "alice", "thanks").await;
    let word = arrives(work.here(), &work.committee, "thanks").await;
    assert_eq!(word.thread, Some(second.seq));
    // A plain question that was refused is not taken back.
    let plain = NewEvent::new(
        work.committee.clone(),
        Kind::Question,
        Desk::claude(),
        "delete everything?",
    );
    let plain = plain.in_thread(second.seq).to(person("alice"));
    let plain = work.here().append(plain).await.unwrap().event;
    work.told_undelivered(&plain).await;
    desk.remarks(root.seq, "alice", "yes, v2").await;
    let word = arrives(work.here(), &work.committee, "yes, v2").await;
    assert_eq!(word.thread, Some(first.seq));
    machine.shutdown().await;
    above.shutdown().await.unwrap();
}

/// A second question that the Senate above takes as a note only is answered
/// like any other, while the first is still known as a wait there.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_answer_ends_the_wait_that_got_there_as_a_note() {
    let dir = tempfile::tempdir().unwrap();
    let (above, gate, machine) = gated(&dir).await;
    let desk = Desk::on(&above, &machine, "desk");
    let root = desk.asked_by("bob", "review the parser").await;
    let (_, task) = desk.handed(&root).await;
    desk.parks(task.seq, "alice", "which branch?").await;
    desk.passed_up(root.seq, "which branch?").await;
    desk.noted(1).await;
    gate.fails("escalated_to", 400, OWN_WORDS);
    desk.parks(task.seq, "alice", "and which tag?").await;
    let note = "[senator::alice]: and which tag?";
    arrives(above.admin.as_ref(), &desk.committee, note).await;
    desk.told(root.seq, "alice", "v2").await;
    let word = arrives(desk.here(), &desk.committee, "v2").await;
    assert_eq!(word.thread, Some(task.seq));
    desk.resumed(task.seq).await;
    machine.shutdown().await;
    above.shutdown().await.unwrap();
}

/// An answer ends the wait of a task that asked about it once more in a
/// plain question, which is no wait.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_answer_ends_a_wait_that_was_asked_about_again() {
    let above = acme().await;
    let dir = tempfile::tempdir().unwrap();
    let machine = machine_under(&above, &Paths::new(dir.path().join("h"))).await;
    let desk = Desk::on(&above, &machine, "desk");
    for by_status in [false, true] {
        let body = format!("review it, by status: {by_status}");
        let root = desk.asked_by("bob", &body).await;
        let (_, task) = desk.handed(&root).await;
        desk.parks(task.seq, "alice", "which branch?").await;
        desk.passed_up(root.seq, "which branch?").await;
        let again = format!("the branch, please? {by_status}");
        desk.asks_plainly(task.seq, "alice", &again, &desk).await;
        if by_status {
            let mut resumed = StatusPayload::new(StatusState::Processing);
            resumed.withdraw = true;
            let resume = NewEvent::new(desk.committee.clone(), Kind::Status, person("alice"), "")
                .in_thread(root.seq)
                .with_meta(meta::STATUS, resumed.value());
            desk.says("tok-alice", resume).await;
        } else {
            desk.told(root.seq, "alice", "main").await;
        }
        desk.resumed(task.seq).await;
    }
    machine.shutdown().await;
    above.shutdown().await.unwrap();
}

/// An answer from a chat platform is stored here as that person's own, and
/// ends a wait on them by that alone: not one that they had not seen, or
/// that had not got there.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_answer_in_a_chat_ends_no_wait_its_author_had_not_seen() {
    let dir = tempfile::tempdir().unwrap();
    let (above, gate, machine) = gated(&dir).await;
    let desk = Desk::on(&above, &machine, "desk");
    let root = desk.asked_by("bob", "review it").await;
    let (_, task) = desk.handed(&root).await;
    desk.parks(task.seq, "alice", "which branch?").await;
    let (first, _) = desk.passed_up(root.seq, "which branch?").await;
    gate.fails("delete the old one?", 503, OWN_WORDS);
    desk.parks(task.seq, "alice", "delete the old one?").await;
    gate.failed("delete the old one?", 1).await;
    let waits = async || {
        desk.caught_up().await;
        let task = folded(desk.here(), &desk.committee, task.seq).await;
        task.escalation.is_some()
    };
    desk.told_in_chat(root.seq, "alice", "yes, main", None)
        .await;
    let word = arrives(desk.here(), &desk.committee, "yes, main").await;
    assert_eq!(word.thread, Some(task.seq));
    assert!(waits().await, "it had not got there");
    gate.heals();
    desk.passed_up(root.seq, "delete the old one?").await;
    desk.told_in_chat(root.seq, "alice", "yes, that one", Some(first.seq))
        .await;
    arrives(desk.here(), &desk.committee, "yes, that one").await;
    assert!(waits().await, "she had not seen it");
    desk.told_in_chat(root.seq, "alice", "yes, delete it", None)
        .await;
    let word = arrives(desk.here(), &desk.committee, "yes, delete it").await;
    assert_eq!(word.thread, Some(task.seq));
    desk.resumed(task.seq).await;
    machine.shutdown().await;
    above.shutdown().await.unwrap();
}

/// Nor does it answer a plain question like that, which stays with them.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_answer_in_a_chat_leaves_a_question_its_author_had_not_seen() {
    let dir = tempfile::tempdir().unwrap();
    let (above, gate, machine) = gated(&dir).await;
    let desk = Desk::on(&above, &machine, "desk");
    let root = desk.asked_by("bob", "review it").await;
    let (_, task) = desk.handed(&root).await;
    let first = desk
        .asks_plainly(task.seq, "alice", "use main?", &desk)
        .await;
    gate.fails("delete everything?", 503, OWN_WORDS);
    let ask = NewEvent::new(
        desk.committee.clone(),
        Kind::Question,
        Desk::claude(),
        "delete everything?",
    );
    let ask = ask.in_thread(task.seq).to(person("alice"));
    let second = desk.here().append(ask).await.unwrap().event;
    gate.failed("delete everything?", 1).await;
    let open = async || {
        desk.caught_up().await;
        let task = folded(desk.here(), &desk.committee, task.seq).await;
        task.directed.iter().any(|asked| asked.seq == second.seq)
    };
    desk.told_in_chat(root.seq, "alice", "yes, main", None)
        .await;
    arrives(desk.here(), &desk.committee, "yes, main").await;
    assert!(open().await, "it had not got there");
    gate.heals();
    let note = "[senator::alice]: delete everything?";
    arrives(above.admin.as_ref(), &desk.committee, note).await;
    desk.told_in_chat(root.seq, "alice", "yes, that", Some(first.seq))
        .await;
    arrives(desk.here(), &desk.committee, "yes, that").await;
    assert!(open().await, "she had not seen it");
    desk.told_in_chat(root.seq, "alice", "no, keep it", None)
        .await;
    arrives(desk.here(), &desk.committee, "no, keep it").await;
    assert!(!open().await);
    machine.shutdown().await;
    above.shutdown().await.unwrap();
}

/// An answer in a chat is about what was asked before it was written, not
/// before the office above passed it on.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_answer_in_a_chat_is_as_old_as_the_chat() {
    let above = acme().await;
    let dir = tempfile::tempdir().unwrap();
    let machine = machine_under(&above, &Paths::new(dir.path().join("h"))).await;
    let desk = Desk::on(&above, &machine, "desk");
    let (one, two) = (
        Desk::on(&above, &machine, "one"),
        Desk::on(&above, &machine, "two"),
    );
    let root = desk.asked_by("bob", "review it").await;
    let incoming = arrives(desk.here(), &desk.committee, "review it").await;
    let first = desk.handed_on(&incoming, &one).await;
    let second = desk.handed_on(&incoming, &two).await;
    one.parks(first.seq, "alice", "use main?").await;
    desk.passed_up(root.seq, "use main?").await;
    let chat = desk.chats(root.seq, "alice", "yes, main").await;
    two.parks(second.seq, "alice", "delete everything?").await;
    desk.passed_up(root.seq, "delete everything?").await;
    desk.passed_on(&chat).await;
    let word = arrives(one.here(), &one.committee, "yes, main").await;
    assert_eq!(word.thread, Some(first.seq));
    one.resumed(first.seq).await;
    assert!(!two.holds("yes, main").await);
    let waits = folded(two.here(), &two.committee, second.seq).await;
    assert!(waits.escalation.is_some(), "the second wait is over");
    machine.shutdown().await;
    above.shutdown().await.unwrap();
}

/// A chat written just after the thread was handed on goes to that task,
/// though the hand-over was seen here only later; an answer to a question
/// from before stays with the desk.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_chat_goes_to_the_task_the_thread_was_just_handed_to() {
    let dir = tempfile::tempdir().unwrap();
    let (above, gate, machine) = gated(&dir).await;
    let desk = Desk::on(&above, &machine, "desk");
    let (one, two) = (
        Desk::on(&above, &machine, "one"),
        Desk::on(&above, &machine, "two"),
    );
    for case in ["nothing asked", "answered", "still asked"] {
        let root = desk.asked_by("bob", case).await;
        let incoming = arrives(desk.here(), &desk.committee, case).await;
        let first = desk.handed_on(&incoming, &one).await;
        if case != "nothing asked" {
            one.parks(first.seq, "alice", "which branch?").await;
            desk.passed_up(root.seq, "which branch?").await;
        }
        if case == "answered" {
            desk.told(root.seq, "alice", "main").await;
            one.resumed(first.seq).await;
        }
        desk.caught_up().await;
        // Nothing is read above until both are there.
        gate.fails("GET /v1/me", 503, OWN_WORDS);
        let tried = gate.times("GET /v1/me");
        gate.failed("GET /v1/me", tried + 2).await;
        let (_, chat) = tokio::join!(desk.handed_in_chat(&incoming, &two), async {
            arrives(two.here(), &two.committee, case).await;
            let more = format!("more: {case}");
            let chat = desk.chats(root.seq, "alice", &more).await;
            gate.heals();
            chat
        });
        desk.passed_on(&chat).await;
        desk.caught_up().await;
        assert!(!one.holds(&chat.body).await, "{case}");
        let handed = case == "nothing asked";
        assert_eq!(two.holds(&chat.body).await, handed, "{case}");
        assert_eq!(desk.holds(&chat.body).await, !handed, "{case}");
    }
    machine.shutdown().await;
    above.shutdown().await.unwrap();
}

/// An answer after the thread was handed on to another task stays with the
/// desk, whoever was asked and whether it was answered: it ends no wait.
/// Any other word goes to that task, and so does the answer to what it asks.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_answer_after_a_hand_over_stays_with_the_desk() {
    let above = acme().await;
    let dir = tempfile::tempdir().unwrap();
    let machine = machine_under(&above, &Paths::new(dir.path().join("h"))).await;
    let desk = Desk::on(&above, &machine, "desk");
    let (one, two) = (
        Desk::on(&above, &machine, "one"),
        Desk::on(&above, &machine, "two"),
    );
    // Whom the first task asks, whether plainly, whether they answered it
    // before the thread was handed on, how alice says it then, and whether
    // all is read above again in between.
    for (asked, plainly, answered, how, anew) in [
        ("alice", false, false, "chat", false),
        ("alice", false, false, "app", false),
        ("alice", false, false, "app, seen", false),
        ("alice", true, false, "chat", false),
        ("alice", false, true, "app", false),
        ("alice", true, true, "chat", false),
        ("bob", false, false, "app", false),
        ("alice", false, false, "app", true),
    ] {
        let case = format!("{asked}, plainly {plainly}, answered {answered}, {how}, anew {anew}");
        let root = desk.asked_by("bob", &case).await;
        let incoming = arrives(desk.here(), &desk.committee, &case).await;
        let task = desk.handed_on(&incoming, &one).await;
        let question = format!("which branch? {case}");
        let asks = if plainly {
            one.asks_plainly(task.seq, asked, &question, &desk).await
        } else {
            one.parks(task.seq, asked, &question).await;
            desk.passed_up(root.seq, &question).await.0
        };
        desk.caught_up().await;
        let says = async |body: &str, seen: Seq| {
            match how {
                "chat" => {
                    let chat = desk.chats(root.seq, "alice", body).await;
                    desk.passed_on(&chat).await;
                }
                "app" => {
                    desk.told(root.seq, "alice", body).await;
                }
                _ => {
                    desk.told_having_seen(root.seq, "alice", body, seen).await;
                }
            }
            desk.caught_up().await;
        };
        if answered {
            let body = format!("main: {case}");
            says(&body, asks.seq).await;
            assert!(one.holds(&body).await, "{case}");
        }
        let second = desk.handed_in_chat(&incoming, &two).await;
        if anew {
            for _ in 0..5 {
                let beyond = Some(serde_json::json!(99_999));
                let beyond = desk.here().save_checkpoint("uplink:cursor:desk", beyond);
                beyond.await.unwrap();
                desk.caught_up().await;
            }
        }
        let body = format!("yes: {case}");
        says(&body, asks.seq).await;
        assert!(desk.holds(&body).await, "{case}");
        assert_eq!(desk.asked_to_pass_on(&body).await, 1, "{case}");
        assert!(!one.holds(&body).await, "{case}");
        assert!(!two.holds(&body).await, "{case}");
        let first = folded(one.here(), &one.committee, task.seq).await;
        let waits = !plainly && !answered;
        assert_eq!(first.escalation.is_some(), waits, "{case}");

        let body = format!("by the way: {case}");
        desk.remarks(root.seq, "bob", &body).await;
        desk.caught_up().await;
        if !anew {
            assert!(two.holds(&body).await, "{case}");
        }
        let question = format!("delete it? {case}");
        two.parks(second.seq, "alice", &question).await;
        let (asks, _) = desk.passed_up(root.seq, &question).await;
        desk.caught_up().await;
        let body = format!("yes, delete it: {case}");
        says(&body, asks.seq).await;
        assert!(two.holds(&body).await, "{case}");
        assert!(!one.holds(&body).await, "{case}");
        two.resumed(second.seq).await;
        let first = folded(one.here(), &one.committee, task.seq).await;
        assert_eq!(first.escalation.is_some(), waits, "{case}");
    }
    machine.shutdown().await;
    above.shutdown().await.unwrap();
}

/// A yes goes to who asked last of what was seen, also when that one asked
/// something else since: not to another task that waits on its author.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_yes_to_a_question_that_was_replaced_ends_no_other_wait() {
    let above = acme().await;
    let dir = tempfile::tempdir().unwrap();
    let machine = machine_under(&above, &Paths::new(dir.path().join("h"))).await;
    let desk = Desk::on(&above, &machine, "desk");
    let (one, two) = (
        Desk::on(&above, &machine, "one"),
        Desk::on(&above, &machine, "two"),
    );
    for plainly in [true, false] {
        let case = format!("plainly {plainly}");
        let root = desk.asked_by("bob", &case).await;
        let incoming = arrives(desk.here(), &desk.committee, &case).await;
        let first = desk.handed_on(&incoming, &one).await;
        let second = desk.handed_on(&incoming, &two).await;
        let delete = format!("delete it? {case}");
        one.parks(first.seq, "alice", &delete).await;
        desk.passed_up(root.seq, &delete).await;
        desk.caught_up().await;
        let mut seen = Vec::new();
        for what in ["docs", "tests"] {
            let question = format!("review the {what}? {case}");
            seen.push(if plainly {
                two.asks_plainly(second.seq, "alice", &question, &desk)
                    .await
            } else {
                two.parks(second.seq, "alice", &question).await;
                desk.passed_up(root.seq, &question).await.0
            });
            desk.caught_up().await;
        }
        let yes = format!("yes, the docs: {case}");
        desk.told_having_seen(root.seq, "alice", &yes, seen[0].seq)
            .await;
        arrives(two.here(), &two.committee, &yes).await;
        desk.caught_up().await;
        assert!(!one.holds(&yes).await, "{case}");
        let first = folded(one.here(), &one.committee, first.seq).await;
        assert!(first.escalation.is_some(), "{case}: the first wait is over");
        let second = folded(two.here(), &two.committee, second.seq).await;
        assert_eq!(second.escalation.is_some(), !plainly, "{case}");
    }
    machine.shutdown().await;
    above.shutdown().await.unwrap();
}

/// Only a word of theirs that can have been about a question answers it: not
/// one from before they had seen it, nor a simulated one of somebody else.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_question_is_still_asked_after_a_word_that_is_not_about_it() {
    let above = acme().await;
    let dir = tempfile::tempdir().unwrap();
    let machine = machine_under(&above, &Paths::new(dir.path().join("h"))).await;
    let desk = Desk::on(&above, &machine, "desk");
    let (one, two) = (
        Desk::on(&above, &machine, "one"),
        Desk::on(&above, &machine, "two"),
    );
    for case in ["unseen", "simulated"] {
        let root = desk.asked_by("bob", case).await;
        let incoming = arrives(desk.here(), &desk.committee, case).await;
        let first = desk.handed_on(&incoming, &one).await;
        let second = desk.handed_on(&incoming, &two).await;
        let (delete, branch) = (format!("delete it? {case}"), format!("which one? {case}"));
        let docs = format!("review the docs? {case}");
        one.parks(first.seq, "alice", &delete).await;
        desk.passed_up(root.seq, &delete).await;
        two.parks(second.seq, "alice", &branch).await;
        let (branch, _) = desk.passed_up(root.seq, &branch).await;
        let docs = two.asks_plainly(second.seq, "alice", &docs, &desk).await;
        let aside = format!("aside: {case}");
        if case == "unseen" {
            desk.told_having_seen(root.seq, "alice", &aside, branch.seq)
                .await;
        } else {
            let mut source = Desk::chat();
            source.simulated = true;
            let office = Address::Speaker;
            let note = NewEvent::new(desk.committee.clone(), Kind::Note, office, &aside)
                .on_behalf_of(person("bob"))
                .with_source(source)
                .to(desk.address())
                .in_thread(root.seq);
            above.admin.append(note).await.unwrap();
        }
        arrives(two.here(), &two.committee, &aside).await;
        let yes = format!("yes, the docs: {case}");
        desk.told_having_seen(root.seq, "alice", &yes, docs.seq)
            .await;
        arrives(two.here(), &two.committee, &yes).await;
        desk.caught_up().await;
        assert!(!one.holds(&yes).await, "{case}");
        let waits = folded(one.here(), &one.committee, first.seq).await;
        assert!(waits.escalation.is_some(), "{case}: the wait is over");
    }
    machine.shutdown().await;
    above.shutdown().await.unwrap();
}

/// A thread that was closed above and opened again closes no task that it
/// was handed to since, when all is read there again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_thread_opened_again_closes_nothing_when_read_again() {
    let above = acme().await;
    let dir = tempfile::tempdir().unwrap();
    let machine = machine_under(&above, &Paths::new(dir.path().join("h"))).await;
    let desk = Desk::on(&above, &machine, "desk");
    let work = Desk::on(&above, &machine, "work");
    let root = desk.asked_by("bob", "clean up").await;
    let incoming = arrives(desk.here(), &desk.committee, "clean up").await;
    let set = async |state, reason: &str| {
        let mut status = StatusPayload::new(state);
        status.reason = Some(reason.into());
        let status = NewEvent::new(desk.committee.clone(), Kind::Status, person("bob"), "")
            .in_thread(root.seq)
            .with_meta(meta::STATUS, status.value());
        desk.says("tok-bob", status).await;
        desk.caught_up().await;
    };
    // As after a log above that is shorter than it was.
    let read_anew = async || {
        for _ in 0..5 {
            let beyond = Some(serde_json::json!(999));
            let beyond = desk.here().save_checkpoint("uplink:cursor:desk", beyond);
            beyond.await.unwrap();
            desk.caught_up().await;
        }
        folded(work.here(), &work.committee, Seq(1)).await
    };
    set(StatusState::Archived, "too early").await;
    set(StatusState::Processing, "go on").await;
    let task = desk.handed_on(&incoming, &work).await;
    work.parks(task.seq, "alice", "which branch?").await;
    desk.passed_up(root.seq, "which branch?").await;
    desk.noted(1).await;
    assert_eq!(task.seq, Seq(1));
    let now = read_anew().await;
    assert_ne!(now.state, StatusState::Archived);
    assert!(now.escalation.is_some());
    // Closed for good, it is so for the reason it was closed last.
    set(StatusState::Archived, "done").await;
    let now = read_anew().await;
    assert_eq!(now.state, StatusState::Archived);
    assert_eq!(now.reason.as_deref(), Some("done"));
    machine.shutdown().await;
    above.shutdown().await.unwrap();
}

/// A yes to what was not seen is not addressed to the seat that asks, also
/// when the thread was put to that seat itself.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_yes_to_what_was_not_seen_is_not_put_to_the_seat_named_above() {
    let above = acme().await;
    let dir = tempfile::tempdir().unwrap();
    let machine = machine_under(&above, &Paths::new(dir.path().join("h"))).await;
    let desk = Desk::on(&above, &machine, "desk");
    let (_online, root, task) = desk.asked_directly("clean up").await;
    desk.told(root.seq, "alice", "all of it").await;
    let word = arrives(desk.here(), &desk.committee, "all of it").await;
    assert_eq!(word.to, [Desk::claude()]);
    // Asked by a task that will be private: the answer finds nobody there.
    let work = Desk::on(&above, &machine, "work");
    let other = desk.handed_on(&task, &work).await;
    work.parks(other.seq, "alice", "use main?").await;
    let (other, _) = desk.passed_up(root.seq, "use main?").await;
    desk.noted(1).await;
    work.private(true, "private").await;
    desk.taken_back(root.seq, 1).await;
    desk.parks(task.seq, "alice", "delete everything?").await;
    let (asked, _) = desk.passed_up(root.seq, "delete everything?").await;
    desk.told_in_chat(root.seq, "alice", "yes, go", Some(root.seq))
        .await;
    let word = arrives(desk.here(), &desk.committee, "yes, go").await;
    assert_eq!(word.to, [Address::Committee]);
    assert_eq!(desk.asked_to_pass_on("yes, go").await, 1);
    let waits = folded(desk.here(), &desk.committee, task.seq).await;
    assert!(waits.escalation.is_some(), "the wait is over");
    for (yes, seen, to) in [
        ("yes", root.seq, Address::Committee),
        ("yes, main", other.seq, Address::Committee),
        ("yes, do", asked.seq, Desk::claude()),
    ] {
        desk.told_having_seen(root.seq, "alice", yes, seen).await;
        let word = arrives(desk.here(), &desk.committee, yes).await;
        assert_eq!((word.thread, word.to), (Some(task.seq), vec![to]));
    }
    desk.resumed(task.seq).await;
    // Nor does the desk read there what the private one is called.
    let here = all(desk.here(), &desk.committee).await;
    let mut asked = here.iter().filter(|e| e.to == [Address::Speaker]);
    assert!(asked.all(|e| !e.body.contains("work #")));
    machine.shutdown().await;
    above.shutdown().await.unwrap();
}

/// A yes that stays in its thread, as it is not clear whose it is, ends no
/// wait of a seat that works in that thread itself.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_unclear_answer_ends_no_wait_in_the_thread_it_stays_in() {
    let above = acme().await;
    let dir = tempfile::tempdir().unwrap();
    let machine = machine_under(&above, &Paths::new(dir.path().join("h"))).await;
    let desk = Desk::on(&above, &machine, "desk");
    let (one, two) = (
        Desk::on(&above, &machine, "one"),
        Desk::on(&above, &machine, "two"),
    );
    let (_online, root, task) = desk.asked_directly("clean up").await;
    desk.parks(task.seq, "alice", "delete it?").await;
    desk.passed_up(root.seq, "delete it?").await;
    desk.caught_up().await;
    let other = desk.handed_on(&task, &one).await;
    one.parks(other.seq, "alice", "review the docs?").await;
    desk.passed_up(root.seq, "review the docs?").await;
    desk.caught_up().await;
    desk.handed_in_chat(&task, &two).await;
    let chat = desk.chats(root.seq, "alice", "yes, the docs").await;
    desk.passed_on(&chat).await;
    arrives(desk.here(), &desk.committee, "yes, the docs").await;
    desk.caught_up().await;
    for (at, thread) in [(&desk, task.seq), (&one, other.seq)] {
        let waits = folded(at.here(), &at.committee, thread).await;
        assert!(waits.escalation.is_some(), "a wait on {}", at.committee);
    }
    assert_eq!(desk.asked_to_pass_on("yes, the docs").await, 1);
    machine.shutdown().await;
    above.shutdown().await.unwrap();
}

/// The desk is asked to pass on also what the only task with the thread is
/// not given, as its question was not seen; and a simulated chat is not said
/// to be the word of whom it is played for.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_desk_is_asked_to_pass_on_what_no_task_is_given() {
    let above = acme().await;
    let dir = tempfile::tempdir().unwrap();
    let machine = machine_under(&above, &Paths::new(dir.path().join("h"))).await;
    let desk = Desk::on(&above, &machine, "desk");
    let work = Desk::on(&above, &machine, "work");
    let root = desk.asked_by("bob", "review it").await;
    let incoming = arrives(desk.here(), &desk.committee, "review it").await;
    let task = desk.handed_in_chat(&incoming, &work).await;
    work.parks(task.seq, "alice", "delete it?").await;
    desk.passed_up(root.seq, "delete it?").await;
    desk.noted(1).await;
    desk.told_having_seen(root.seq, "alice", "yes, review it", root.seq)
        .await;
    arrives(desk.here(), &desk.committee, "yes, review it").await;
    assert_eq!(desk.asked_to_pass_on("yes, review it").await, 1);
    assert!(!work.holds("yes, review it").await);

    work.private(true, "private").await;
    desk.taken_back(root.seq, 1).await;
    let mut source = Desk::chat();
    source.simulated = true;
    let office = Address::Speaker;
    let word = NewEvent::new(desk.committee.clone(), Kind::Note, office, "yes, delete it")
        .on_behalf_of(person("alice"))
        .with_source(source)
        .to(desk.address())
        .in_thread(root.seq);
    above.admin.append(word).await.unwrap();
    arrives(desk.here(), &desk.committee, "yes, delete it").await;
    assert_eq!(desk.asked_to_pass_on("yes, delete it").await, 1);
    let here = all(desk.here(), &desk.committee).await;
    let said = |of: &str| {
        let mut asks = here.iter().filter(|e| e.to == [Address::Speaker]);
        asks.find(|e| e.body.ends_with(of)).unwrap()
    };
    assert!(said("yes, review it").body.contains("senator::alice"));
    let simulated = said("yes, delete it");
    assert!(simulated.is_simulated());
    assert!(!simulated.body.contains("alice"), "{}", simulated.body);
    machine.shutdown().await;
    above.shutdown().await.unwrap();
}

/// The end of a wait here takes back above what was asked for it, and not
/// what another task on that thread asked since in the name of the same
/// desk.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_end_of_a_wait_leaves_a_later_question_above() {
    let above = acme().await;
    let dir = tempfile::tempdir().unwrap();
    let machine = machine_under(&above, &Paths::new(dir.path().join("h"))).await;
    let desk = Desk::on(&above, &machine, "desk");
    let (one, two) = (
        Desk::on(&above, &machine, "one"),
        Desk::on(&above, &machine, "two"),
    );
    for answered in [true, false] {
        let case = format!("answered {answered}");
        let root = desk.asked_by("bob", &case).await;
        let incoming = arrives(desk.here(), &desk.committee, &case).await;
        let first = desk.handed_on(&incoming, &one).await;
        let second = desk.handed_on(&incoming, &two).await;
        let (branch, delete) = (format!("which one? {case}"), format!("delete it? {case}"));
        one.parks(first.seq, "alice", &branch).await;
        let (seen, _) = desk.passed_up(root.seq, &branch).await;
        two.parks(second.seq, "alice", &delete).await;
        let (later, _) = desk.passed_up(root.seq, &delete).await;
        desk.caught_up().await;
        if answered {
            let body = format!("main: {case}");
            desk.told_having_seen(root.seq, "alice", &body, seen.seq)
                .await;
            one.resumed(first.seq).await;
        } else {
            one.takes_back(first.seq).await;
        }
        for _ in 0..2 {
            desk.caught_up().await;
        }
        let there = folded(above.admin.as_ref(), &desk.committee, root.seq).await;
        assert_eq!(there.escalation.map(|e| e.seq), Some(later.seq), "{case}");
        // Its own end takes that one back too.
        two.takes_back(second.seq).await;
        eventually("it is taken back above", || async {
            let there = folded(above.admin.as_ref(), &desk.committee, root.seq).await;
            there.escalation.is_none().then_some(())
        })
        .await;
    }
    machine.shutdown().await;
    above.shutdown().await.unwrap();
}

/// What a task got before its committee was private is not given to the desk
/// when it is read again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_word_read_again_stays_with_a_task_that_is_private_now() {
    let above = acme().await;
    let dir = tempfile::tempdir().unwrap();
    let machine = machine_under(&above, &Paths::new(dir.path().join("h"))).await;
    let desk = Desk::on(&above, &machine, "desk");
    let work = Desk::on(&above, &machine, "work");
    let root = desk.asked_by("bob", "review it").await;
    let incoming = arrives(desk.here(), &desk.committee, "review it").await;
    let task = desk.handed_on(&incoming, &work).await;
    work.parks(task.seq, "alice", "which branch?").await;
    desk.passed_up(root.seq, "which branch?").await;
    let word = desk.told(root.seq, "bob", "ask alice").await;
    arrives(work.here(), &work.committee, "ask alice").await;
    work.private(true, "private").await;
    desk.taken_back(root.seq, 1).await;
    desk.read_again(&word).await;
    assert!(!desk.holds("ask alice").await, "the desk got it too");
    machine.shutdown().await;
    above.shutdown().await.unwrap();
}

/// A person's resume above ends the wait they were asked about last, and
/// that one alone when it is read a second time.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_resume_above_read_again_ends_no_other_wait() {
    let above = acme().await;
    let dir = tempfile::tempdir().unwrap();
    let machine = machine_under(&above, &Paths::new(dir.path().join("h"))).await;
    let desk = Desk::on(&above, &machine, "desk");
    let (one, two) = (
        Desk::on(&above, &machine, "one"),
        Desk::on(&above, &machine, "two"),
    );
    for upgraded in [false, true] {
        let body = format!("review it, upgraded: {upgraded}");
        let root = desk.asked_by("bob", &body).await;
        let incoming = arrives(desk.here(), &desk.committee, &body).await;
        let first = desk.handed_on(&incoming, &one).await;
        let second = desk.handed_on(&incoming, &two).await;
        one.parks(first.seq, "alice", "which branch?").await;
        desk.passed_up(root.seq, "which branch?").await;
        two.parks(second.seq, "alice", "delete the table?").await;
        desk.passed_up(root.seq, "delete the table?").await;
        desk.caught_up().await;
        if upgraded {
            desk.as_before_links(root.seq).await;
        }
        let mut resumed = StatusPayload::new(StatusState::Processing);
        resumed.withdraw = true;
        let resume = NewEvent::new(desk.committee.clone(), Kind::Status, person("alice"), "")
            .in_thread(root.seq)
            .with_meta(meta::STATUS, resumed.value());
        let resume = desk.says("tok-alice", resume).await;
        two.resumed(second.seq).await;
        desk.read_again(&resume).await;
        let waits = folded(one.here(), &one.committee, first.seq).await;
        assert!(waits.escalation.is_some(), "one resume ended two waits");
    }
    machine.shutdown().await;
    above.shutdown().await.unwrap();
}

/// An entry of a version that kept only the task linked last: the questions
/// in force above say what the others asked.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_answer_finds_its_task_after_an_upgrade() {
    let above = acme().await;
    let dir = tempfile::tempdir().unwrap();
    let machine = machine_under(&above, &Paths::new(dir.path().join("h"))).await;
    let desk = Desk::on(&above, &machine, "desk");
    let (one, two) = (
        Desk::on(&above, &machine, "one"),
        Desk::on(&above, &machine, "two"),
    );
    let root = desk.asked_by("bob", "review it").await;
    let incoming = arrives(desk.here(), &desk.committee, "review it").await;
    let first = desk.handed_on(&incoming, &one).await;
    let second = desk.handed_on(&incoming, &two).await;
    one.parks(first.seq, "alice", "which branch?").await;
    let (seen, _) = desk.passed_up(root.seq, "which branch?").await;
    two.parks(second.seq, "alice", "delete the table?").await;
    desk.passed_up(root.seq, "delete the table?").await;
    desk.noted(2).await;
    desk.as_before_links(root.seq).await;
    // When the thread was handed to the second is not known.
    desk.told_having_seen(root.seq, "alice", "yes, main", seen.seq)
        .await;
    arrives(desk.here(), &desk.committee, "yes, main").await;
    assert!(!one.holds("yes, main").await && !two.holds("yes, main").await);
    desk.noted(2).await;
    // The second asked last.
    let yes = desk.told(root.seq, "alice", "yes").await;
    let word = arrives(two.here(), &two.committee, "yes").await;
    assert_eq!(word.thread, Some(second.seq));
    two.resumed(second.seq).await;
    assert!(!one.holds("yes").await, "it went to the other task");
    // Known from then on, also when the second one waits no more.
    desk.noted(1).await;
    desk.read_again(&yes).await;
    assert!(!desk.holds("yes").await, "the desk got it too");
    machine.shutdown().await;
    above.shutdown().await.unwrap();
}

/// Of what an earlier version kept, the thread above says where each
/// question stands: which one was last, which one was seen, and one that
/// got there as a note. A word waits until that can be read.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn after_an_upgrade_the_thread_above_says_what_was_asked_when() {
    let dir = tempfile::tempdir().unwrap();
    let (above, gate, machine) = gated(&dir).await;
    let desk = Desk::on(&above, &machine, "desk");
    let (one, two) = (
        Desk::on(&above, &machine, "one"),
        Desk::on(&above, &machine, "two"),
    );
    let root = desk.asked_by("bob", "review it").await;
    let incoming = arrives(desk.here(), &desk.committee, "review it").await;
    let first = desk.handed_on(&incoming, &one).await;
    let second = desk.handed_on(&incoming, &two).await;
    one.asks_plainly(first.seq, "alice", "are you there?", &desk)
        .await;
    one.parks(first.seq, "alice", "drop the database?").await;
    desk.passed_up(root.seq, "drop the database?").await;
    two.parks(second.seq, "alice", "use main?").await;
    desk.passed_up(root.seq, "use main?").await;
    desk.noted(2).await;
    desk.caught_up().await;
    desk.as_before_links(root.seq).await;
    // That log from its first event on: the root.
    assert_eq!(root.seq, Seq(1));
    gate.fails("after=0&limit=200", 503, OWN_WORDS);
    desk.told(root.seq, "alice", "yes, main").await;
    gate.failed("after=0&limit=200", 1).await;
    // Only that thread waits.
    desk.caught_up().await;
    assert!(!one.holds("yes, main").await && !two.holds("yes, main").await);
    gate.heals();
    let word = arrives(two.here(), &two.committee, "yes, main").await;
    assert_eq!(word.thread, Some(second.seq));
    two.resumed(second.seq).await;
    assert!(!one.holds("yes, main").await);

    let root = desk.asked_by("bob", "test it").await;
    let (_, task) = desk.handed(&root).await;
    let asked = desk
        .asks_plainly(task.seq, "alice", "which tests?", &desk)
        .await;
    desk.caught_up().await;
    desk.as_before_links(root.seq).await;
    desk.told_having_seen(root.seq, "alice", "all", asked.seq)
        .await;
    let word = arrives(desk.here(), &desk.committee, "all").await;
    assert_eq!(word.thread, Some(task.seq));

    let root = desk.asked_by("bob", "tag it").await;
    let (_, task) = desk.handed(&root).await;
    gate.fails("escalated_to", 400, OWN_WORDS);
    desk.parks(task.seq, "alice", "which tag?").await;
    let note = "[senator::alice]: which tag?";
    arrives(above.admin.as_ref(), &desk.committee, note).await;
    desk.caught_up().await;
    desk.as_before_links(root.seq).await;
    desk.told(root.seq, "alice", "v2").await;
    let word = arrives(desk.here(), &desk.committee, "v2").await;
    assert_eq!(word.thread, Some(task.seq));
    desk.resumed(task.seq).await;
    machine.shutdown().await;
    above.shutdown().await.unwrap();
}

/// A thread above that was put to two committees here is known on both: what
/// the second asks a person gets there, and it gets the answer.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_thread_above_put_to_two_committees_is_linked_to_both() {
    let above = acme().await;
    let dir = tempfile::tempdir().unwrap();
    let machine = machine_under(&above, &Paths::new(dir.path().join("h"))).await;
    let (desk, ledger) = (
        Desk::on(&above, &machine, "desk"),
        Desk::on(&above, &machine, "ledger"),
    );
    let root = desk.asked_by("bob", "review it").await;
    let (first, own) = desk.handed(&root).await;
    desk.parks(own.seq, "alice", "delete the table?").await;
    desk.passed_up(root.seq, "delete the table?").await;
    let to_ledger = |body: &str| {
        NewEvent::new(desk.committee.clone(), Kind::Request, person("bob"), body)
            .in_thread(root.seq)
            .to(ledger.address())
    };
    let too = desk.says("tok-bob", to_ledger("you too")).await;
    let (incoming, task) = ledger.handed(&too).await;
    desk.says("tok-bob", to_ledger("and the tests")).await;
    let more = arrives(ledger.here(), &ledger.committee, "and the tests").await;
    assert_eq!(more.thread, Some(incoming.seq));

    ledger.parks(task.seq, "alice", "which branch?").await;
    // The Senate above takes a status only from the desk the thread was
    // first put to: this goes up as a note.
    let asked = "[senator::alice]: which branch?";
    let asked = arrives(above.admin.as_ref(), &desk.committee, asked).await;
    assert_eq!(
        (asked.from, asked.thread),
        (ledger.address(), Some(root.seq))
    );
    assert_eq!(asked.meta[meta::RELAY_ASKED_PERSON], "alice");
    // Said to the first desk, it is not taken for a yes to its question.
    desk.told(root.seq, "alice", "yes, that").await;
    let word = arrives(desk.here(), &desk.committee, "yes, that").await;
    assert_eq!(word.thread, Some(first.seq));
    let waits = folded(desk.here(), &desk.committee, own.seq).await;
    assert!(waits.escalation.is_some(), "the first wait is over");

    let word = NewEvent::new(
        desk.committee.clone(),
        Kind::Answer,
        person("alice"),
        "main",
    )
    .in_thread(root.seq)
    .to(ledger.address());
    desk.says("tok-alice", word).await;
    let word = arrives(ledger.here(), &ledger.committee, "main").await;
    assert_eq!(word.thread, Some(task.seq));
    assert_eq!(word.to, [Desk::claude()]);
    ledger.resumed(task.seq).await;
    assert!(!desk.holds("main").await);
    machine.shutdown().await;
    above.shutdown().await.unwrap();
}

/// The log above is set back to a copy that holds a wait, and an answer to
/// another: the wait still gets its answer, and what was answered is not
/// brought down again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_wait_outlasts_a_log_above_that_was_set_back() {
    // Found by another event at the cursor, and by a log that ends before it.
    for goes_on in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let backup = Backup::under(&dir);
        let above = backup.acme().await;
        let (gate, url) = Gate::before(&above).await;
        let machine = machine_at(&url, &Paths::new(dir.path().join("h"))).await;
        let desk = Desk::on(&above, &machine, "desk");
        let work = Desk::on(&above, &machine, "work");
        let done = desk.asked_by("bob", "clean up").await;
        let incoming = arrives(desk.here(), &desk.committee, "clean up").await;
        // The desk's own: said before the thread was handed on.
        desk.told(done.seq, "alice", "yes, all of it").await;
        arrives(desk.here(), &desk.committee, "yes, all of it").await;
        let task = desk.handed_on(&incoming, &work).await;
        work.parks(task.seq, "alice", "delete main?").await;
        desk.passed_up(done.seq, "delete main?").await;
        desk.told(done.seq, "alice", "delete main").await;
        work.resumed(task.seq).await;
        desk.taken_back(done.seq, 1).await;
        let root = desk.asked_by("bob", "review it").await;
        let incoming = arrives(desk.here(), &desk.committee, "review it").await;
        let task = desk.handed_on(&incoming, &work).await;
        work.parks(task.seq, "alice", "which branch?").await;
        desk.passed_up(root.seq, "which branch?").await;
        desk.noted(1).await;

        let plain = desk.asked_by("bob", "tidy up").await;
        let incoming = arrives(desk.here(), &desk.committee, "tidy up").await;

        let above = backup.taken(above, &gate).await;
        let desk = Desk::on(&above, &machine, "desk");
        for body in ["lost?", "lost too?"] {
            desk.asked_by("bob", body).await;
            arrives(desk.here(), &desk.committee, body).await;
        }
        // Handed on, as from a chat platform, when that log was longer than
        // it will be.
        let work = Desk::on(&above, &machine, "work");
        let tidy = desk.handed_in_chat(&incoming, &work).await;
        let above = backup.restored(above).await;
        let desk = Desk::on(&above, &machine, "desk");
        let work = Desk::on(&above, &machine, "work");
        if goes_on {
            for body in ["one more?", "and more?", "and that?"] {
                desk.asked_by("bob", body).await;
            }
        }
        gate.leads_to(&above);
        // It has gone back once its cursor is where that log ends.
        let end = all(above.admin.as_ref(), &desk.committee).await;
        let end = end.last().unwrap().seq;
        eventually("the uplink goes back", || async {
            let at = desk.here().checkpoint("uplink:cursor:desk").await;
            (at.unwrap()?.as_u64()? == end.0).then_some(())
        })
        .await;
        desk.told(plain.seq, "alice", "only the docs").await;
        desk.told(root.seq, "alice", "use main").await;
        let word = arrives(work.here(), &work.committee, "use main").await;
        assert_eq!(word.thread, Some(task.seq));
        work.resumed(task.seq).await;
        desk.caught_up().await;
        let word = arrives(work.here(), &work.committee, "only the docs").await;
        assert_eq!(word.thread, Some(tidy.seq));
        assert!(!desk.holds("delete main").await, "it came down again");
        let early = work.holds("yes, all of it").await;
        assert!(!early, "it came down to a task that asked later");
        machine.shutdown().await;
        above.shutdown().await.unwrap();
    }
}

/// Two Senates under one, whose committees are archived, do not answer each
/// other's notes for ever.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_note_of_another_child_to_an_archived_committee_is_not_answered() {
    let above = acme().await;
    let dir = tempfile::tempdir().unwrap();
    let machine = machine_under(&above, &Paths::new(dir.path().join("h"))).await;
    let closed = Desk::on(&above, &machine, "closed");
    closed.asked_by("bob", "before").await;
    arrives(closed.here(), &closed.committee, "before").await;
    closed.archived("archive").await;
    let children = ApiClient::new(&above.base_url(), "tok-bob").unwrap();
    children
        .register_child(&name("bob-desk"), &"/acme::senator::bob".parse().unwrap())
        .await
        .unwrap();
    let from_bobs = |kind: Kind, body: &str| {
        let from = "bob-desk::closed::speaker".parse().unwrap();
        NewEvent::new(closed.committee.clone(), kind, from, body).to(closed.address())
    };
    let note = closed
        .says("tok-bob", from_bobs(Kind::Note, "it is archived"))
        .await;
    let asked = closed
        .says("tok-bob", from_bobs(Kind::Question, "anyone?"))
        .await;
    eventually("the question is refused", || async {
        let told = closed.said_above(asked.seq, Kind::Note).await;
        (!told.is_empty()).then_some(())
    })
    .await;
    let thread = closed.said_above(note.seq, Kind::Note).await;
    assert_eq!(thread.len(), 1, "{thread:?}");
    machine.shutdown().await;
    above.shutdown().await.unwrap();
}

/// acme with two agents of bob's, chief and scout, where questions go up one
/// level at a time to `speaker`, and alice's Senate below it. That one
/// registered before: a new one is refused by then.
async fn in_a_chain(speaker: &str, paths: &Paths) -> (Senated, Machine) {
    let above = Assembly::new(acme_led_by(speaker))
        .without_speaker()
        .start()
        .await
        .unwrap();
    let machine = machine_under(&above, paths).await;
    chained(&above).await;
    (above, machine)
}

/// The Senate above of [`in_a_chain`].
fn acme_led_by(speaker: &str) -> SenatedConfig {
    SenatedConfig::from_toml_str(&format!(
        r#"
listen = "127.0.0.1:0"
database_url = "memory:"
name = "acme"

[roster]
speaker = "senator::{speaker}"

[[roster.principals]]
handle = "alice"

[[roster.principals]]
handle = "bob"

[[roster.agents]]
name = "chief"
owner = "bob"

[[roster.agents]]
name = "scout"
owner = "bob"

[[tokens]]
person = "alice"
token = "tok-alice"

[[tokens]]
person = "bob"
token = "tok-bob"
"#
    ))
    .unwrap()
}

/// Let questions go up one level at a time in the Senate `above`.
async fn chained(above: &Senated) {
    above.admin.set_appointed_authority(true).await.unwrap();
    above.admin.set_command_chain(true).await.unwrap();
}

impl Desk<'_> {
    /// What the Speaker's office above, held by `speaker`, writes in the
    /// thread `root` there: it names nobody it is for.
    async fn office_writes(&self, root: Seq, speaker: &str, kind: Kind, body: &str) -> Event {
        let word = NewEvent::new(self.committee.clone(), kind, Address::Speaker, body)
            .in_thread(root)
            .with_meta(meta::ACTED_BY, serde_json::json!(speaker));
        self.says("tok-bob", word).await
    }

    /// The same, of a status there.
    async fn office_reports(&self, root: Seq, speaker: &str, status: StatusPayload) -> Event {
        let status = NewEvent::new(self.committee.clone(), Kind::Status, Address::Speaker, "")
            .in_thread(root)
            .with_meta(meta::ACTED_BY, serde_json::json!(speaker))
            .with_meta(meta::STATUS, status.value());
        self.says("tok-bob", status).await
    }

    /// The Speaker above puts what waits for it in the thread `root` to
    /// `handle`.
    async fn put_to(&self, root: Seq, handle: &str) -> Event {
        let mut status = StatusPayload::new(StatusState::Suspended);
        status.escalated_to = Some(name(handle));
        self.office_reports(root, "chief", status).await
    }

    /// A task here from a request `body` of bob's above, parked on alice for
    /// `reason`, once the Speaker there has that: (the root there, the task).
    async fn asks_above(&self, body: &str, reason: &str) -> (Seq, Seq) {
        let root = self.asked_by("bob", body).await;
        let (_, task) = self.handed(&root).await;
        self.waits_above(root.seq, task.seq, reason).await;
        (root.seq, task.seq)
    }

    /// The task `task` here is parked on alice for `reason`, and the thread
    /// `root` above waits on the Speaker for it. Where that stands there.
    async fn waits_above(&self, root: Seq, task: Seq, reason: &str) -> Seq {
        self.parks(task, "alice", reason).await;
        let there = eventually(reason, || async {
            let waiting = self.above_thread(root).await.waiting?;
            (waiting.reason.as_deref() == Some(reason)).then_some(waiting)
        })
        .await;
        assert_eq!(there.on, Address::Speaker);
        assert_eq!(there.by, self.address());
        there.seq
    }

    /// Once all that was said above until now is dealt with here, `task`
    /// here still waits on alice.
    async fn still_waits(&self, task: Seq) {
        self.caught_up().await;
        let task = folded(self.here(), &self.committee, task).await;
        assert!(task.escalation.is_some(), "the wait is over: {task:?}");
    }
}

/// While questions go up one level at a time above, what a seat here asks of
/// a person is the Speaker's there. Whether that is a person or an agent, the
/// word that decides reaches the seat, and the wait is over on both sides. So
/// it is when the Speaker puts it to a person.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn whoever_decides_above_ends_the_wait_here() {
    for speaker in ["bob", "chief"] {
        let dir = tempfile::tempdir().unwrap();
        let (above, machine) = in_a_chain(speaker, &Paths::new(dir.path().join("h"))).await;
        let desk = Desk::on(&above, &machine, "desk");
        let decided = async |body: &str, (root, task): (Seq, Seq), by: &str| {
            let word = arrives(desk.here(), &desk.committee, body).await;
            assert_eq!(word.thread, Some(task), "{speaker}: {body}");
            assert_eq!(word.to, [Desk::claude()]);
            assert_eq!(word.from, Address::Committee);
            assert_eq!(word.meta[meta::ANSWERED_BY], format!("/acme::desk::{by}"));
            assert_eq!(word.on_behalf_of, None);
            assert_eq!(desk.resumed(task).await.state, StatusState::Processing);
            desk.taken_back(root, 1).await;
            let there = desk.above_thread(root).await;
            assert_eq!((there.waiting, there.escalation), (None, None));
            assert_eq!(there.state, StatusState::Processing);
        };

        // In their own name.
        let asked = desk.asks_above("review the parser", "which branch?").await;
        let word = NewEvent::new(
            desk.committee.clone(),
            Kind::Answer,
            person(speaker),
            "use main",
        );
        desk.says("tok-bob", word.in_thread(asked.0)).await;
        decided("use main", asked, &format!("senator::{speaker}")).await;

        // As the office.
        let asked = desk.asks_above("port the lexer", "to which crate?").await;
        desk.office_writes(asked.0, speaker, Kind::Answer, "to core")
            .await;
        decided("to core", asked, "speaker").await;

        // By way of a person, who is not the one the seat asked.
        if speaker == "chief" {
            let asked = desk.asks_above("drop the shim", "is it used?").await;
            desk.put_to(asked.0, "bob").await;
            desk.still_waits(asked.1).await;
            let word = NewEvent::new(desk.committee.clone(), Kind::Answer, person("bob"), "no");
            desk.says("tok-bob", word.in_thread(asked.0)).await;
            decided("no", asked, "senator::bob").await;
        }

        // The person the seat asked can still say it, though nobody asked
        // them there.
        let asked = desk.asks_above("sort the imports", "by name?").await;
        desk.told(asked.0, "alice", "by crate").await;
        decided("by crate", asked, "senator::alice").await;
        machine.shutdown().await;
        above.shutdown().await.unwrap();
    }
}

/// What the Speaker above has not decided goes on waiting here, whoever else
/// speaks in that thread and whomever the Speaker asks.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn what_is_not_decided_above_goes_on_waiting_here() {
    let dir = tempfile::tempdir().unwrap();
    let (above, machine) = in_a_chain("chief", &Paths::new(dir.path().join("h"))).await;
    let desk = Desk::on(&above, &machine, "desk");
    let (root, task) = desk.asks_above("review the parser", "which branch?").await;

    // Another agent there, to whom it was not put.
    let word = NewEvent::new(
        desk.committee.clone(),
        Kind::Note,
        person("scout"),
        "it is on main",
    );
    desk.says("tok-bob", word.in_thread(root).to(desk.address()))
        .await;
    let word = arrives(desk.here(), &desk.committee, "it is on main").await;
    assert_eq!(word.to, [Address::Speaker]);
    desk.still_waits(task).await;

    // The person it was put to gives it back, and the Speaker has it again.
    desk.put_to(root, "bob").await;
    let mut back = StatusPayload::new(StatusState::Processing);
    back.withdraw = true;
    desk.office_reports(root, "chief", back).await;
    let waiting = desk.above_thread(root).await.waiting.unwrap();
    assert_eq!(
        (&waiting.on, &waiting.by),
        (&Address::Speaker, &desk.address())
    );
    desk.still_waits(task).await;

    desk.office_writes(root, "chief", Kind::Answer, "main it is")
        .await;
    assert_eq!(desk.resumed(task).await.state, StatusState::Processing);

    // It was answered: what the Speaker says after that is news for the desk.
    let news = NewEvent::new(
        desk.committee.clone(),
        Kind::Note,
        Address::Speaker,
        "please",
    )
    .in_thread(root)
    .with_meta(meta::ACTED_BY, serde_json::json!("chief"))
    .to(desk.address());
    desk.says("tok-bob", news).await;
    let news = arrives(desk.here(), &desk.committee, "please").await;
    assert_eq!(news.to, [Address::Speaker]);
    assert_ne!(news.thread, Some(task));
    machine.shutdown().await;
    above.shutdown().await.unwrap();
}

/// A wait that ends here is taken back above from whoever has it there by
/// then, and only that one.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_wait_that_ends_here_is_taken_back_from_whoever_has_it_above() {
    let dir = tempfile::tempdir().unwrap();
    let (above, machine) = in_a_chain("chief", &Paths::new(dir.path().join("h"))).await;
    let desk = Desk::on(&above, &machine, "desk");
    for put in [0, 1, 2] {
        let body = format!("review {put}");
        let (root, task) = desk.asks_above(&body, "which branch?").await;
        if put > 0 {
            desk.put_to(root, "bob").await;
        }
        if put > 1 {
            let mut back = StatusPayload::new(StatusState::Processing);
            back.withdraw = true;
            desk.office_reports(root, "chief", back).await;
        }
        desk.takes_back(task).await;
        desk.taken_back(root, 1).await;
        let there = desk.above_thread(root).await;
        assert_eq!((there.waiting, there.escalation), (None, None), "{put}");
        assert_eq!(there.state, StatusState::Processing);
    }

    // Two tasks on one thread there: the wait of the second replaced the
    // first one's, whose end leaves it alone.
    let root = desk.asked_by("bob", "port the lexer").await;
    let (_, one) = desk.handed(&root).await;
    let (_, two) = desk.handed(&root).await;
    desk.waits_above(root.seq, one.seq, "to which crate?").await;
    let at = desk
        .waits_above(root.seq, two.seq, "keep the old one?")
        .await;
    desk.noted(2).await;
    desk.takes_back(one.seq).await;
    desk.noted(1).await;
    let waiting = desk.above_thread(root.seq).await.waiting;
    assert_eq!(waiting.map(|w| w.seq), Some(at));
    machine.shutdown().await;
    above.shutdown().await.unwrap();
}

/// The word of whoever decides above goes to the task that asked, on whichever
/// committee here it is, and stays there when it is read a second time.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn what_was_decided_above_stays_with_its_task_when_read_again() {
    let dir = tempfile::tempdir().unwrap();
    let (above, machine) = in_a_chain("chief", &Paths::new(dir.path().join("h"))).await;
    let desk = Desk::on(&above, &machine, "desk");
    let work = Desk::on(&above, &machine, "work");
    let root = desk.asked_by("bob", "review it").await;
    let incoming = arrives(desk.here(), &desk.committee, "review it").await;
    let task = desk.handed_on(&incoming, &work).await;
    work.parks(task.seq, "alice", "which branch?").await;
    eventually("it waits on the Speaker", || async {
        desk.above_thread(root.seq).await.waiting
    })
    .await;
    let word = desk
        .office_writes(root.seq, "chief", Kind::Answer, "use main")
        .await;
    work.resumed(task.seq).await;
    desk.taken_back(root.seq, 1).await;
    desk.read_again(&word).await;
    assert!(work.holds("use main").await);
    assert!(!desk.holds("use main").await, "the desk got it too");
    machine.shutdown().await;
    above.shutdown().await.unwrap();
}

/// The Speaker above that a question waits on closes its thread: the task here
/// is closed, as by a person.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn whoever_decides_above_can_close_the_thread() {
    for speaker in ["bob", "chief"] {
        let dir = tempfile::tempdir().unwrap();
        let (above, machine) = in_a_chain(speaker, &Paths::new(dir.path().join("h"))).await;
        let desk = Desk::on(&above, &machine, "desk");
        let (root, task) = desk.asks_above("review the parser", "which branch?").await;
        let mut closed = StatusPayload::new(StatusState::Archived);
        closed.reason = Some("not now".into());
        desk.office_reports(root, speaker, closed).await;
        let task = eventually("the task is closed", || async {
            let task = folded(desk.here(), &desk.committee, task).await;
            (task.state == StatusState::Archived).then_some(task)
        })
        .await;
        assert_eq!(task.reason.as_deref(), Some("not now"));
        assert_eq!(task.escalation, None);
        desk.caught_up().await;
        assert_eq!(desk.above_thread(root).await.state, StatusState::Archived);
        machine.shutdown().await;
        above.shutdown().await.unwrap();
    }
}

/// Which machines take part is for the people of the Senate above, and one
/// that is new cannot ask them. It says so, and what to do. One that was there
/// before registers as ever.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_new_child_waits_until_the_chain_above_is_off() {
    let above = acme().await;
    chained(&above).await;
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::new(dir.path().join("h"));
    let text = format!(
        "person = \"alice\"\nserver_url = \"{}\"\ntoken = \"tok-alice\"\n[local]\n",
        above.base_url()
    );
    let start = || {
        let config: BridgeConfig = toml::from_str(&text).unwrap();
        let hosted: Hosted = toml::from_str(&text).unwrap();
        Machine::start_with(paths.clone(), config, hosted, quick())
    };
    let machine = start().await.unwrap();
    let Registration::Refused { reason } = registration(&paths).await.registration else {
        panic!("a new child was registered by its token alone");
    };
    assert!(reason.contains("command chain"), "{reason}");
    assert!(reason.contains("switch"), "{reason}");

    // Once: it stays known there.
    above.admin.set_command_chain(false).await.unwrap();
    eventually("it registers", || async {
        let status = UplinkStatus::read(&paths.hosted("top"))?;
        (status.registration == Registration::Registered).then_some(())
    })
    .await;
    machine.shutdown().await;
    above.admin.set_command_chain(true).await.unwrap();
    let machine = start().await.unwrap();
    assert_eq!(
        registration(&paths).await.registration,
        Registration::Registered
    );
    machine.shutdown().await;
    above.shutdown().await.unwrap();
}

impl Desk<'_> {
    /// The note above that the thread `root` was not delivered here, once
    /// all that was said there by then was read: one.
    async fn turned_away(&self, root: &Event) -> Event {
        let notes = async || {
            let mut notes = self.said_above(root.seq, Kind::Note).await;
            notes.retain(|note| note.body.contains("not delivered"));
            notes
        };
        eventually(&format!("{} is not delivered", root.body), || async {
            (!notes().await.is_empty()).then_some(())
        })
        .await;
        let read = format!("uplink:cursor:{}", self.committee);
        let last = all(self.above.admin.as_ref(), &self.committee).await;
        let last = last.last().map(|event| event.seq);
        eventually("the note is read", || async {
            let read = self.here().checkpoint(&read).await.unwrap()?;
            (serde_json::from_value(read).ok() >= last).then_some(())
        })
        .await;
        let mut notes = notes().await;
        assert_eq!(notes.len(), 1);
        notes.remove(0)
    }
}

/// A committee that both Senates have takes no part until the person here
/// names it: what is asked of it above is not brought here, and whoever
/// asked is told. The secretary's own takes none, though it stands on the
/// list.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_committee_that_nobody_named_takes_no_part() {
    let above = acme().await;
    let dir = tempfile::tempdir().unwrap();
    let url = above.base_url();
    let machine = machine_alone(&url, &Paths::new(dir.path().join("h"))).await;
    let open = Desk::on(&above, &machine, "open");
    for committee in ["desk", "office", "open"] {
        let desk = Desk::on(&above, &machine, committee);
        let note = NewEvent::new(desk.committee.clone(), Kind::Note, Desk::claude(), "ours");
        desk.here().append(note).await.unwrap();
        let root = desk.asked_by("bob", "before?").await;
        desk.turned_away(&root).await;
    }
    shares(&machine, &url, &["office", "open"]).await;
    open.caught_up().await;
    for committee in ["desk", "office"] {
        let desk = Desk::on(&above, &machine, committee);
        let root = desk.asked_by("bob", "and now?").await;
        let told = desk.turned_away(&root).await;
        assert_eq!(told.to, [person("bob")]);
        let here = all(desk.here(), &desk.committee).await;
        assert_eq!(here.len(), 1, "{here:?}");
    }
    assert!(!open.holds("before?").await);
    machine.shutdown().await;
    above.shutdown().await.unwrap();
}

/// The machine at `paths`, which does not run, without a list of what it
/// shares.
async fn as_an_earlier_version_leaves_it(paths: &Paths) {
    let log = paths.hosted("top").join("log.db");
    let log = format!("sqlite:{}", log.display());
    let log = senate_log::connect(&log).await.unwrap();
    log.put_registry("uplink:shared", None).await.unwrap();
}

/// An earlier version shared every committee that both Senates had. Those
/// still are, without the secretary's own and the private ones. This is
/// done once: one that gets the same name later is not among them.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn what_an_earlier_version_shared_still_is() {
    let above = acme().await;
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::new(dir.path().join("h"));
    let url = above.base_url();
    let machine = machine_under(&above, &paths).await;
    for committee in ["closed", "desk", "office", "work"] {
        let desk = Desk::on(&above, &machine, committee);
        if committee != "work" {
            let note = NewEvent::new(desk.committee.clone(), Kind::Note, Desk::claude(), "ours");
            desk.here().append(note).await.unwrap();
        }
        let theirs = NewEvent::new(desk.committee.clone(), Kind::Note, person("bob"), "theirs");
        let last = desk.says("tok-bob", theirs).await.seq;
        let read = format!("uplink:cursor:{committee}");
        eventually("it is read above", || async {
            let read = desk.here().checkpoint(&read).await.unwrap()?;
            (serde_json::from_value(read).ok() >= Some(last)).then_some(())
        })
        .await;
    }
    Desk::on(&above, &machine, "closed")
        .private(true, "private")
        .await;
    let here = NewEvent::new(
        CommitteeId::new("mine").unwrap(),
        Kind::Note,
        Desk::claude(),
        "only here",
    );
    let admin = &machine.senate().unwrap().daemon.admin;
    admin.append(here).await.unwrap();
    machine.shutdown().await;

    as_an_earlier_version_leaves_it(&paths).await;
    let machine = machine_alone(&url, &paths).await;
    let admin = &machine.senate().unwrap().daemon.admin;
    let named = admin.checkpoint("uplink:shared").await.unwrap();
    let expected = serde_json::json!({"above": url, "committees": {"desk": 0}});
    assert_eq!(named, Some(expected));
    Desk::on(&above, &machine, "desk").caught_up().await;

    let work = Desk::on(&above, &machine, "work");
    let note = NewEvent::new(work.committee.clone(), Kind::Note, Desk::claude(), "ours");
    work.here().append(note).await.unwrap();
    let root = work.asked_by("bob", "one of ours?").await;
    work.turned_away(&root).await;
    machine.shutdown().await;
    above.shutdown().await.unwrap();
}

/// The list is for the Senate above that it was made for. Under another one
/// nothing is shared, though the committees there have the same names.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn under_another_senate_nothing_is_shared() {
    let (above, other) = (acme().await, acme().await);
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::new(dir.path().join("h"));
    let machine = machine_under(&above, &paths).await;
    Desk::on(&above, &machine, "desk").caught_up().await;
    machine.shutdown().await;

    let machine = machine_alone(&other.base_url(), &paths).await;
    let desk = Desk::on(&other, &machine, "desk");
    let root = desk.asked_by("bob", "you too?").await;
    desk.turned_away(&root).await;
    assert!(!desk.holds("you too?").await);
    machine.shutdown().await;

    let machine = machine_alone(&above.base_url(), &paths).await;
    Desk::on(&above, &machine, "desk").caught_up().await;
    machine.shutdown().await;

    // Nor what an earlier version shared with the first one.
    as_an_earlier_version_leaves_it(&paths).await;
    let machine = machine_alone(&other.base_url(), &paths).await;
    let desk = Desk::on(&other, &machine, "desk");
    let root = desk.asked_by("bob", "and now?").await;
    desk.turned_away(&root).await;
    machine.shutdown().await;
    above.shutdown().await.unwrap();
    other.shutdown().await.unwrap();
}

/// Once a committee is no longer shared, what waits above on a person for it
/// is taken back, though nobody says anything here, and what is said here
/// stays here.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn what_waits_above_is_taken_back_once_a_committee_is_not_shared() {
    let above = acme().await;
    let dir = tempfile::tempdir().unwrap();
    let url = above.base_url();
    let machine = machine_under(&above, &Paths::new(dir.path().join("h"))).await;
    let desk = Desk::on(&above, &machine, "desk");
    let asked = desk.asked_by("bob", "which parser?").await;
    let incoming = arrives(desk.here(), &desk.committee, "which parser?").await;
    let root = desk.asked_by("bob", "review it").await;
    let (_, task) = desk.handed(&root).await;
    desk.parks(task.seq, "alice", "which branch?").await;
    desk.passed_up(root.seq, "which branch?").await;
    desk.noted(1).await;

    shares(&machine, &url, &[]).await;
    let back = desk.taken_back(root.seq, 1).await;
    assert_eq!(
        back[0].0.meta[meta::ANSWERED_BY],
        "/acme/alice-desk::desk::speaker"
    );
    desk.noted(0).await;
    let task = folded(desk.here(), &desk.committee, task.seq).await;
    assert!(task.escalation.is_some(), "alice is still asked here");
    let unsaid = desk.answers(&incoming, "the secret one").await;
    let told = desk.told_undelivered(&unsaid).await;
    assert!(told.body.contains("not shared"), "{}", told.body);
    assert!(desk.said_above(asked.seq, Kind::Answer).await.is_empty());
    // The question that did get there is not called undelivered.
    let here = all(desk.here(), &desk.committee).await;
    let told = here.iter().filter(|e| e.body.contains("not delivered"));
    assert_eq!(told.count(), 1);
    machine.shutdown().await;
    above.shutdown().await.unwrap();
}

/// What was said on a committee before it was named stays here, also when
/// that is read only once it takes part.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn what_was_said_before_a_committee_was_named_stays() {
    let dir = tempfile::tempdir().unwrap();
    let (above, gate, machine) = gated(&dir).await;
    let desk = Desk::on(&above, &machine, "desk");
    let root = desk.asked_by("bob", "which parser?").await;
    let incoming = arrives(desk.here(), &desk.committee, "which parser?").await;
    gate.fails("GET /v1/me", 503, OWN_WORDS);
    gate.failed("GET /v1/me", 1).await;
    let before = desk.answers(&incoming, "the secret one").await;
    let list = serde_json::json!({"above": gate.url(), "committees": {"desk": before.seq}});
    let kept = desk.here().save_checkpoint("uplink:shared", Some(list));
    kept.await.unwrap();
    desk.answers(&incoming, "the open one").await;
    gate.heals();
    arrives(above.admin.as_ref(), &desk.committee, "the open one").await;
    let told = desk.told_undelivered(&before).await;
    assert!(told.body.contains("not shared"), "{}", told.body);
    assert_eq!(desk.said_above(root.seq, Kind::Answer).await.len(), 1);
    machine.shutdown().await;
    above.shutdown().await.unwrap();
}

/// The desk of a shared committee hands a thread to one that is not. What is
/// asked there stays there, and who asked is told. The answer that the desk
/// passes on goes up as the desk's own.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_desk_does_not_say_which_other_committee_did_the_work() {
    let above = acme().await;
    let dir = tempfile::tempdir().unwrap();
    let url = above.base_url();
    let machine = machine_alone(&url, &Paths::new(dir.path().join("h"))).await;
    shares(&machine, &url, &["desk"]).await;
    let desk = Desk::on(&above, &machine, "desk");
    let work = Desk::on(&above, &machine, "work");
    let root = desk.asked_by("bob", "review it").await;
    let incoming = arrives(desk.here(), &desk.committee, "review it").await;
    let task = desk.handed_on(&incoming, &work).await;
    let asks = work.parks(task.seq, "alice", "which secret branch?").await;
    let told = work.told_undelivered(&asks).await;
    assert!(told.body.contains("not shared"), "{}", told.body);

    let seat = "/acme/alice-desk::work::senator::claude";
    let passed_on = NewEvent::new(
        desk.committee.clone(),
        Kind::Answer,
        Address::Speaker,
        "reviewed",
    )
    .in_thread(incoming.seq)
    .with_meta(meta::ANSWERED_BY, serde_json::json!(seat));
    desk.here().append(passed_on).await.unwrap();
    let said = arrives(above.admin.as_ref(), &desk.committee, "reviewed").await;
    assert_eq!(said.thread, Some(root.seq));
    assert_eq!(
        said.meta[meta::ANSWERED_BY],
        "/acme/alice-desk::desk::speaker"
    );
    let there = all(above.admin.as_ref(), &desk.committee).await;
    let there = serde_json::to_string(&there).unwrap();
    assert!(!there.contains("secret") && !there.contains("work"));

    // Once that one is shared too, it is named.
    shares(&machine, &url, &["desk", "work"]).await;
    let passed_on = NewEvent::new(
        desk.committee.clone(),
        Kind::Answer,
        Address::Speaker,
        "once more",
    )
    .in_thread(incoming.seq)
    .with_meta(meta::ANSWERED_BY, serde_json::json!(seat));
    desk.here().append(passed_on).await.unwrap();
    let said = arrives(above.admin.as_ref(), &desk.committee, "once more").await;
    assert_eq!(said.meta[meta::ANSWERED_BY], seat);
    machine.shutdown().await;
    above.shutdown().await.unwrap();
}
