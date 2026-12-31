//! Which committees a machine's Senate shares with the one above
//! (`senate committee share`): the ones its person names, and no other. The
//! real daemon, two real Senates and the real command. The one above,
//! `acme`, is reached through a relay that writes down what is asked there.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use crate::common;

use common::*;
use senate_bridge::ipc::{Forwarded, Request, SayKind, SendReply, SharedCommitteesReply};
use senate_core::{Address, CommitteeId, Event, Kind, Locale, NewEvent};

use super::offline_seats::{Relay, senate};

fn ledger() -> CommitteeId {
    CommitteeId::new("ledger").unwrap()
}

/// What `body` answers when it asks bob on `ledger` above, as codex.
fn to_bob(body: &str) -> Request {
    Request::Send {
        session: Laptop::session("s-codex"),
        kind: SayKind::Question,
        to: Vec::new(),
        at: Some("/acme::ledger::senator::bob".parse().unwrap()),
        body: body.into(),
        refs: None,
        id: None,
    }
}

/// `sent` passed on by claude, who works the desk.
fn passed_on(sent: &SendReply) -> Request {
    Request::Forward {
        session: Laptop::session("s-claude"),
        committee: committee(),
        seq: sent.posted.seq,
        authorize: false,
        note: None,
        id: None,
    }
}

/// bob asks alice's desk for the committee that both Senates have.
async fn asked_above(world: &World, body: &str) -> Event {
    let desk = Address::child(name("alice-desk"), committee());
    let question = NewEvent::new(committee(), Kind::Question, person("bob"), body).to(desk);
    speak(&world.server_url(), "tok-bob", &question)
        .await
        .unwrap()
}

/// Why the machine refuses `request`.
async fn refused(desk: &Desk, request: Request) -> String {
    let refused = desk.try_ipc::<serde_json::Value>(request).await;
    refused.expect_err("refused").to_string()
}

async fn share(desk: &Desk, committee: &CommitteeId, share: bool) -> Vec<CommitteeId> {
    let committee = committee.clone();
    let request = Request::ShareCommittee { committee, share };
    let reply: SharedCommitteesReply = desk.ipc(request).await;
    assert_eq!(reply.above, "/acme");
    reply.committees
}

/// Both Senates have the committee, and nothing passes between them on it
/// until alice shares it: no seat, no message, no name that an agent asks
/// for. Nor does anything any more once she stops.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn nothing_passes_on_a_committee_that_the_person_does_not_share() {
    let world = team_above().await;
    let relay = Relay::to(&world.server_url()).await;
    for committee in [ledger(), committee()] {
        let note = NewEvent::new(committee, Kind::Note, person("bob"), "here");
        speak(&world.server_url(), "tok-bob", &note).await.unwrap();
    }
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let mut desk = Desk::new(
        dir.path(),
        "alice",
        Locale::En,
        &format!(
            "server_url = \"{}\"\ntoken = \"tok-alice\"\n\n[local]\nsecretaries = [\"claude\"]\n",
            relay.url
        ),
    );
    desk.start().await;
    desk.wait_registration().await;
    let claude = desk.inbox("s-claude");
    desk.session_start("s-claude", &claude).await.unwrap();
    let codex = desk.inbox("s-codex");
    desk.session_start_as("s-codex", &codex, "codex")
        .await
        .unwrap();
    desk.wait_connected("claude", true).await;
    desk.wait_connected("codex", true).await;
    let declared = || {
        let children = world.daemon().admin.child_snapshot();
        let seats = children.iter().flat_map(|child| &child.seats);
        seats.filter(|seat| seat.committee == committee()).count()
    };

    let asked = asked_above(&world, "Which parser?").await;
    eventually_async("bob is told", || async {
        let there = world.events_of(&committee()).await;
        let told = there.iter().find(|e| e.thread == Some(asked.seq))?;
        told.body.contains("not delivered").then_some(())
    })
    .await;
    assert_eq!(declared(), 0);
    for request in [
        to_bob("Does ledger retry too?"),
        Request::ParentContext {
            session: Laptop::session("s-codex"),
            ask: Default::default(),
        },
    ] {
        let why = refused(&desk, request).await;
        assert!(why.contains("`senate committee share refund-v2`"), "{why}");
    }
    // A name that is nowhere is still told apart from a close one here.
    let mut close = to_bob("Are you there?");
    if let Request::Send { at, .. } = &mut close {
        *at = Some("refund-v3::senator::claude".parse().unwrap());
    }
    let why = refused(&desk, close).await;
    assert!(why.contains("did you mean `refund-v2`"), "{why}");
    let read = relay.lines();
    let named = |line: &&String| line.contains("resolve") || line.contains("brief");
    assert_eq!(read.iter().find(named), None);

    let (home, root) = (desk.paths.home().to_path_buf(), desk.home.clone());
    let cli = |args: &[&str]| senate(&home, &root, args, None);
    // A terminal is as wide as it is.
    let words = |shown: String| shown.split_whitespace().collect::<Vec<_>>().join(" ");
    let shown = words(cli(&["committee", "share"]));
    let none = "No committee is shared with the Senate above, /acme.";
    assert!(shown.contains(none), "{shown}");
    let shown = cli(&["committee", "share", "refund-v2"]);
    assert!(
        shown.contains("refund-v2 is shared with the Senate above"),
        "{shown}"
    );
    for (args, said) in [
        (
            &["committee", "share"],
            "Shared with the Senate above, /acme: refund-v2",
        ),
        (&["status", "--verbose"], "; shared committees: refund-v2"),
    ] {
        let shown = words(cli(args));
        assert!(shown.contains(said), "{shown}");
    }
    eventually("its seats are declared above", || {
        (declared() == 2).then_some(())
    })
    .await;
    let sent: SendReply = desk.ipc(to_bob("Does ledger retry too?")).await;
    let _: Forwarded = desk.ipc(passed_on(&sent)).await;
    let later: SendReply = desk.ipc(to_bob("And how often?")).await;
    // What was refused before does not come down now.
    let here = desk.events_of(&committee()).await;
    assert!(!here.iter().any(|event| event.body == "Which parser?"));

    let shown = cli(&["committee", "unshare", "refund-v2"]);
    assert!(shown.contains("no longer shared"), "{shown}");
    eventually("its seats are not declared above any more", || {
        (declared() == 0).then_some(())
    })
    .await;
    for request in [passed_on(&later), to_bob("Why?")] {
        let why = refused(&desk, request).await;
        assert!(why.contains("not shared with the Senate above"), "{why}");
    }
    let there = world.events_of(&ledger()).await;
    let there: Vec<&str> = there.iter().map(|event| event.body.as_str()).collect();
    assert_eq!(there, ["here", "Does ledger retry too?"]);
    desk.stop().await;
    world.stop().await;
}

/// Only what is said once a committee is shared goes up, in a thread that
/// came from above before as well.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn only_what_is_said_while_a_committee_is_shared_goes_up() {
    let world = team_above().await;
    let dir = tempfile::tempdir().unwrap();
    let mut desk = Desk::new(
        dir.path(),
        "alice",
        Locale::En,
        &under(&world, "tok-alice", ""),
    );
    desk.shares(&world, &[committee()]).await;
    desk.start().await;
    desk.wait_registration().await;
    asked_above(&world, "Which parser?").await;
    let root = eventually_async("it is on the desk", || async {
        let here = desk.events_of(&committee()).await;
        here.into_iter().find(|event| event.body == "Which parser?")
    })
    .await;
    let (url, token) = (desk.senate().url.clone(), desk.senate().token.clone());
    let answers = async |body: &str| {
        let answer = NewEvent::new(committee(), Kind::Answer, person("alice"), body);
        speak(&url, &token, &answer.in_thread(root.seq))
            .await
            .unwrap()
    };

    assert_eq!(share(&desk, &committee(), false).await, []);
    let before = answers("The secret one.").await;
    assert_eq!(share(&desk, &committee(), true).await, [committee()]);
    let list = desk.log().await.registry("uplink:shared").await.unwrap();
    let since = list[0].1["committees"][committee().as_str()].as_u64();
    assert!(since >= Some(before.seq.0), "{list:?}");
    answers("The open one.").await;
    let there = eventually_async("the answer is above", || async {
        let there = world.events_of(&committee()).await;
        let answered = there.iter().any(|event| event.body == "The open one.");
        answered.then_some(there)
    })
    .await;
    assert!(!there.iter().any(|event| event.body.contains("secret")));
    desk.stop().await;
    world.stop().await;
}

/// Only an open and public committee of this Senate can be shared, never
/// the secretary's own, and only where there is a Senate above.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn what_cannot_be_shared_is_refused() {
    let world = team_above().await;
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let mut desk = Desk::new(
        dir.path(),
        "alice",
        Locale::En,
        &under(&world, "tok-alice", ""),
    );
    desk.start().await;
    desk.wait_registration().await;
    let admin = desk.senate().daemon.admin.clone();
    for id in ["office", "ledger", "refund-v2"] {
        let committee = CommitteeId::new(id).unwrap();
        let note = NewEvent::new(committee, Kind::Note, person("alice"), "here");
        admin.append(note).await.unwrap();
    }
    let archive = senate_core::api::SetCommitteeArchive {
        archived: true,
        id: senate_core::EventId::derived(0, "archive-ledger"),
    };
    let top = desk.senate();
    let path = senate_core::api::committee_archive_path(&ledger());
    let archived = reqwest::Client::new()
        .put(format!("{}{path}", top.url))
        .bearer_auth(&top.token)
        .json(&archive)
        .send()
        .await
        .unwrap();
    assert!(archived.status().is_success(), "{archived:?}");
    for (id, why) in [
        ("office", "cannot be shared"),
        ("ledger", "is archived"),
        ("refund", "did you mean `refund-v2`"),
    ] {
        let committee = CommitteeId::new(id).unwrap();
        let share = Request::ShareCommittee {
            committee,
            share: true,
        };
        let refused = refused(&desk, share).await;
        assert!(refused.contains(why), "{refused}");
    }

    // A private one takes no part, named or not, and does again afterwards.
    let (home, root) = (desk.paths.home().to_path_buf(), desk.home.clone());
    let cli = |args: &[&str]| senate(&home, &root, args, None);
    assert_eq!(share(&desk, &committee(), true).await, [committee()]);
    cli(&["committee", "private", "refund-v2"]);
    let shown = cli(&["committee", "share"]);
    assert!(shown.contains("No committee is shared"), "{shown}");
    let share_it = Request::ShareCommittee {
        committee: committee(),
        share: true,
    };
    let why = refused(&desk, share_it.clone()).await;
    assert!(why.contains("`senate committee public refund-v2`"), "{why}");
    let shown = cli(&["committee", "public", "refund-v2"]);
    assert!(
        shown.contains("refund-v2 is shared with the Senate above"),
        "{shown}"
    );
    desk.stop().await;
    world.stop().await;

    let mut alone = Desk::new(dir.path(), "bob", Locale::En, "[local]\n");
    alone.start().await;
    for request in [share_it, Request::SharedCommittees] {
        let why = refused(&alone, request).await;
        assert!(why.contains("no Senate above"), "{why}");
    }
    alone.stop().await;
}
