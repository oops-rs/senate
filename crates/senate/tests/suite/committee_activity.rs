//! The person-facing reads on a real bridge socket and an isolated log.
#![allow(clippy::unwrap_used)]

use crate::common;

use std::collections::BTreeMap;
use std::time::Duration;

use common::{Harness, committee, note, question, senator};
use senate_bridge::ipc::{self, ActivityBatch, CommitteeThreadPage, Reply, Request};
use senate_core::{Address, Kind, NewEvent, Origin, Seq, meta, task::StatusPayload};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::UnixStream,
};

const TIMEOUT: Duration = Duration::from_secs(5);

async fn watch(harness: &Harness, request: Request) -> BufReader<UnixStream> {
    let mut stream = UnixStream::connect(harness.socket()).await.unwrap();
    let mut line = serde_json::to_vec(&request).unwrap();
    line.push(b'\n');
    stream.write_all(&line).await.unwrap();
    BufReader::new(stream)
}

async fn read(stream: &mut BufReader<UnixStream>) -> String {
    let mut line = String::new();
    tokio::time::timeout(TIMEOUT, stream.read_line(&mut line))
        .await
        .unwrap()
        .unwrap();
    line
}

async fn batch(stream: &mut BufReader<UnixStream>) -> ActivityBatch {
    serde_json::from_str(&read(stream).await).unwrap()
}

fn activity(after: Option<Seq>) -> Request {
    Request::ActivityWatch {
        committees: Some(vec![committee()]),
        after: after
            .map(|after| BTreeMap::from([(committee(), after)]))
            .unwrap_or_default(),
    }
}

#[tokio::test]
async fn activity_start_at_head_shared_feed_replay_no_duplicates_and_coalescing() {
    let mut h = Harness::new().await;
    h.start().await;
    let root = h
        .server
        .append(question(senator("bob"), senator("alice"), "Check this?"));
    assert_eq!(h.server.active_streams("refund-v2"), 0);

    let mut quiet = watch(&h, activity(None)).await;
    let ready = batch(&mut quiet).await;
    assert!(ready.events.is_empty());
    assert_eq!(ready.cursors[&committee()], root.seq);
    let mut replay = watch(&h, activity(Some(Seq::ZERO))).await;
    assert!(batch(&mut replay).await.events.is_empty());
    assert_eq!(batch(&mut replay).await.events[0].seq, root.seq);

    h.wait_stream("refund-v2").await;
    assert_eq!(h.server.active_streams("refund-v2"), 1);
    assert_eq!(h.server.active_streams("other"), 0);
    h.server.append(NewEvent::new(
        "other".parse().unwrap(),
        Kind::Note,
        senator("bob"),
        "other committee",
    ));
    let first = h.server.append(
        note(
            senator("bob"),
            &format!("{}\nnot the preview", "图".repeat(100)),
        )
        .in_thread(root.seq),
    );
    let second = h
        .server
        .append(note(senator("alice"), "second").in_thread(root.seq));
    for stream in [&mut quiet, &mut replay] {
        let updates = batch(stream).await;
        assert!(!updates.reset);
        assert_eq!(
            updates.events.iter().map(|e| e.seq).collect::<Vec<_>>(),
            [first.seq, second.seq]
        );
        assert_eq!(updates.events[0].line, "图".repeat(80));
        assert_eq!(updates.events[1].thread, Some(root.seq));
    }

    // Lose one SSE update: the next seq forces bounded canonical replay.
    let missing = h
        .server
        .append_silently(note(senator("alice"), "gap").in_thread(root.seq));
    let next = h
        .server
        .append(note(senator("bob"), "next").in_thread(root.seq));
    assert_eq!(batch(&mut quiet).await.events[0].seq, missing.seq);
    assert_eq!(batch(&mut quiet).await.events[0].seq, next.seq);

    drop(quiet);
    drop(replay);
    common::eventually("last watcher releases passive feed", TIMEOUT, || {
        (h.server.active_streams("refund-v2") == 0).then_some(())
    })
    .await;
}

#[tokio::test]
async fn activity_reuses_a_running_agent_feed_and_refuses_a_foreign_committee() {
    let mut h = Harness::with_committees(&["refund-v2"]).await;
    h.start().await;
    let mut denied = watch(
        &h,
        Request::ActivityWatch {
            committees: Some(vec!["foreign".parse().unwrap()]),
            after: BTreeMap::new(),
        },
    )
    .await;
    let reply: Reply = serde_json::from_str(&read(&mut denied).await).unwrap();
    assert!(!reply.ok);
    assert_eq!(h.server.active_streams("foreign"), 0);

    let cwd = h.workdir("activity-reuse", Some("refund-v2"));
    h.hook(
        senate_bridge::hook::HookKind::SessionStart,
        "activity-reuse",
        &cwd,
        None,
    )
    .await;
    h.wait_stream_of("refund-v2", "claude").await;
    let mut reader = watch(&h, activity(None)).await;
    assert!(batch(&mut reader).await.events.is_empty());
    let event = h.server.append(note(senator("alice"), "existing stream"));
    assert_eq!(batch(&mut reader).await.events[0].seq, event.seq);
    assert_eq!(h.server.active_streams("refund-v2"), 1);
    let mut ahead = watch(&h, activity(Some(Seq(9999)))).await;
    assert!(batch(&mut ahead).await.events.is_empty());
    assert!(batch(&mut ahead).await.reset);
}

/// The app follows every committee, and goes on from the cursors it has when
/// its stream ends. One was archived since: the others were refused with it,
/// however often the app asked.
#[tokio::test]
async fn following_every_committee_leaves_out_one_archived_since() {
    let mut h = Harness::new().await;
    h.start().await;
    let said = h.server.append(note(senator("bob"), "Before"));
    let every = |after: BTreeMap<_, _>| Request::ActivityWatch {
        committees: None,
        after,
    };
    let archived = "archived-since".parse().unwrap();
    let cursors = BTreeMap::from([(committee(), said.seq), (archived, Seq(7))]);
    let mut reader = watch(&h, every(cursors.clone())).await;
    let first = batch(&mut reader).await;
    assert_eq!(first.cursors.get(&committee()), Some(&said.seq));
    assert!(first.cursors.keys().all(|c| c.as_str() != "archived-since"));
    let said = h.server.append(note(senator("bob"), "After"));
    assert_eq!(batch(&mut reader).await.events[0].seq, said.seq);

    // Asked for by name, it is refused as before.
    let mut denied = watch(
        &h,
        Request::ActivityWatch {
            committees: Some(vec![committee()]),
            after: cursors,
        },
    )
    .await;
    let reply: Reply = serde_json::from_str(&read(&mut denied).await).unwrap();
    assert!(!reply.ok);
}

#[tokio::test]
async fn committee_threads_list_both_copies_and_keep_inbox_filtering_separate() {
    let mut h = Harness::new().await;
    h.start().await;
    let other = "other".parse().unwrap();
    let local = h.server.append(
        note(senator("alice"), "Cross-committee discussion")
            .with_meta(meta::INTENDED, "other::chair".into())
            .with_meta(
                meta::CHAIR_DISCUSSION,
                "/senate::other::senator::codex".into(),
            ),
    );
    let origin = Origin {
        locator: "/senate::refund-v2::senator::alice".parse().unwrap(),
        thread: local.seq,
    };
    let copy = h.server.append(
        NewEvent::new(
            other,
            Kind::Note,
            Address::Committee,
            "Cross-committee discussion",
        )
        .on_behalf_of(senator("alice"))
        .to(senator("codex"))
        .with_meta(meta::CHAIR_DISCUSSION, true.into())
        .with_meta(meta::ORIGIN, origin.value()),
    );
    let reply = h
        .server
        .append(note(senator("bob"), "Reply").in_thread(local.seq));
    let archived = h
        .server
        .append(question(senator("bob"), senator("alice"), "Archived"));
    h.server.append(
        NewEvent::new(committee(), Kind::Status, senator("alice"), "Closed")
            .in_thread(archived.seq)
            .with_meta(
                meta::STATUS,
                StatusPayload::new(senate_core::StatusState::Archived).value(),
            ),
    );

    let page = |committee, include_archived, cursor| {
        let op = Request::CommitteeThreads {
            committee,
            include_archived,
            limit: Some(1),
            cursor,
        };
        let socket = h.socket();
        async move {
            ipc::request::<CommitteeThreadPage>(&socket, &op, TIMEOUT, TIMEOUT)
                .await
                .unwrap()
        }
    };
    let local_rows = page(committee(), false, None).await;
    assert_eq!(local_rows.rows.len(), 1);
    let row = &local_rows.rows[0];
    assert_eq!(row.root, local.seq);
    assert_eq!(row.last_seq, reply.seq);
    assert_eq!(row.last_author.as_deref(), Some("senator::bob"));
    assert_eq!(row.message_count, Some(2));
    assert_eq!(
        row.other_committee
            .as_ref()
            .map(ToString::to_string)
            .as_deref(),
        Some("other")
    );
    let other_rows = page("other".parse().unwrap(), false, None).await;
    assert_eq!(other_rows.rows[0].root, copy.seq);
    assert_eq!(other_rows.rows[0].other_committee, Some(committee()));
    assert_eq!(other_rows.rows[0].opener, origin.locator.to_string());

    let all = page(committee(), true, None).await;
    assert_eq!(all.rows[0].root, archived.seq);
    assert_eq!(
        page(committee(), true, all.next_cursor).await.rows[0].root,
        local.seq
    );
}

async fn threads_of(h: &Harness, all: bool, limit: usize) -> CommitteeThreadPage {
    threads_from(h, all, limit, None).await
}

async fn threads_from(
    h: &Harness,
    all: bool,
    limit: usize,
    cursor: Option<String>,
) -> CommitteeThreadPage {
    let op = Request::CommitteeThreads {
        committee: committee(),
        include_archived: all,
        limit: Some(limit),
        cursor,
    };
    ipc::request::<CommitteeThreadPage>(&h.socket(), &op, TIMEOUT, TIMEOUT)
        .await
        .unwrap()
}

/// `(title, state, who it waits on)` of each row.
fn states(page: &CommitteeThreadPage) -> Vec<(&str, &str, Option<&str>)> {
    page.rows
        .iter()
        .map(|r| (r.title.as_str(), r.state.as_str(), r.waits_on.as_deref()))
        .collect()
}

/// The log never says that a note is over or that an answer settled it, so a
/// list of threads tells by itself: what is done and was left for a week is
/// closed, and "in progress" is what somebody works on.
#[tokio::test]
async fn a_thread_that_is_done_and_quiet_is_closed_until_somebody_speaks() {
    let mut h = Harness::new().await;
    h.start().await;
    let claude = || senator("claude");
    let say = |event: NewEvent| h.server.append(event).seq;

    let read = say(note(senator("bob"), "Old note"));
    say(note(senator("alice"), "Read it").in_thread(read));
    let settled = say(question(senator("bob"), claude(), "Old answered question"));
    say(NewEvent::new(committee(), Kind::Answer, claude(), "Yes").in_thread(settled));
    say(question(
        claude(),
        senator("alice"),
        "Old question to the person",
    ));
    let payload = senate_core::ProposalPayload {
        v: senate_core::proposal::PROPOSAL_V1,
        title: "Old proposal".into(),
        resolution: "Do it.".into(),
        effect: senate_core::ProposalEffect::Decision,
        origin_order: None,
        origin_order_rev: None,
        matters: Vec::new(),
        supersedes: None,
    };
    let proposal = say(note(claude(), "Old proposal").with_meta(meta::PROPOSAL, payload.value()));
    say(note(senator("bob"), "Sounds right").in_thread(proposal));
    say(question(
        senator("alice"),
        claude(),
        "Old question to an agent",
    ));
    h.server.age("refund-v2", 8);

    let discussed = say(note(senator("bob"), "New note"));
    say(note(senator("alice"), "And a reply").in_thread(discussed));
    let asked = say(question(senator("alice"), claude(), "New question"));

    let open = [
        ("New question", "active", Some("agents")),
        ("New note", "active", None),
        ("Old question to an agent", "active", Some("agents")),
        ("Old proposal", "active", None),
        ("Old question to the person", "active", Some("person")),
    ];
    assert_eq!(states(&threads_of(&h, false, 40).await), open);

    // It is in progress while the agent it was put to is there.
    h.server.state.inner.lock().unwrap().present = vec![common::path("claude")];
    let now = threads_of(&h, false, 40).await;
    assert_eq!(
        states(&now)[0],
        ("New question", "processing", Some("agents"))
    );
    assert_eq!(states(&now)[1..], open[1..]);

    // The closed ones are still there to be read, and say that they are.
    let all = threads_of(&h, true, 40).await;
    assert_eq!(
        states(&all)[5..],
        [
            ("Old answered question", "archived", None),
            ("Old note", "archived", None),
        ]
    );
    assert!(all.next_cursor.is_none());

    // Its own page says the same as the list.
    let state = async |seq: Seq| {
        let op = Request::Thread {
            session: Default::default(),
            committee: Some(committee()),
            thread: seq,
            mark_seen: false,
        };
        let reply: ipc::ThreadReply = ipc::request(&h.socket(), &op, TIMEOUT, TIMEOUT)
            .await
            .unwrap();
        reply.state.unwrap()
    };
    assert_eq!(state(read).await, senate_core::StatusState::Archived);
    assert_eq!(state(asked).await, senate_core::StatusState::Processing);

    say(note(senator("bob"), "One more thing").in_thread(read));
    let back = threads_of(&h, false, 40).await;
    assert_eq!(states(&back)[0], ("Old note", "active", None));
    assert_eq!(state(read).await, senate_core::StatusState::Active);
}

/// Closed threads are not counted among those asked for: the list reads on
/// for the open ones, and its cursor goes on from where it stopped.
#[tokio::test]
async fn a_page_of_open_threads_reads_past_the_closed_ones() {
    let mut h = Harness::new().await;
    h.start().await;
    let ask = |body: &str| question(senator("claude"), senator("alice"), body);
    h.server.append(ask("First"));
    let closed = |many: usize| {
        for n in 0..many {
            let root = h.server.append(note(senator("bob"), &format!("Note {n}")));
            h.server
                .append(note(senator("alice"), "Read").in_thread(root.seq));
        }
    };
    closed(150);
    h.server.append(ask("Second"));
    h.server.append(ask("Third"));
    h.server.age("refund-v2", 8);

    let titles = |page: &CommitteeThreadPage| {
        let titles = page.rows.iter().map(|r| r.title.clone());
        titles.collect::<Vec<_>>()
    };
    let page = threads_of(&h, false, 2).await;
    assert_eq!(titles(&page), ["Third", "Second"]);
    let rest = threads_from(&h, false, 2, page.next_cursor).await;
    assert_eq!(titles(&rest), ["First"]);
    assert_eq!(rest.next_cursor, None);

    // One answer reads only so much, and says where the next one goes on.
    closed(1_000);
    h.server.age("refund-v2", 8);
    let none = threads_of(&h, false, 2).await;
    assert!(none.rows.is_empty());
    let found = threads_from(&h, false, 2, none.next_cursor).await;
    assert_eq!(titles(&found), ["Third", "Second"]);
}

/// A second stream of a committee that says nothing would hold a place that
/// a compute node needs for an agent's.
#[tokio::test]
async fn a_quiet_committee_is_handed_to_a_newly_seated_stream_too() {
    let mut h = Harness::with_committees(&["refund-v2"]).await;
    h.start().await;
    h.server
        .append(note(senator("bob"), "Before anyone looked"));
    let mut reader = watch(&h, activity(None)).await;
    assert!(batch(&mut reader).await.events.is_empty());
    h.wait_stream("refund-v2").await;
    let cwd = h.workdir("activity-quiet", Some("refund-v2"));
    h.hook(
        senate_bridge::hook::HookKind::SessionStart,
        "activity-quiet",
        &cwd,
        None,
    )
    .await;
    h.wait_stream_of("refund-v2", "claude").await;
    common::eventually("the passive stream's end", TIMEOUT, || {
        (h.server.active_streams_of("refund-v2", "alice") == 0).then_some(())
    })
    .await;
    assert_eq!(h.server.active_streams("refund-v2"), 1);
    // Nothing is lost by it, an external bot's words included, which no
    // agent is given.
    let mut bot = common::chat_source();
    bot.sender_is_bot = true;
    let bot = NewEvent::new(committee(), Kind::Chat, senator("bob"), "Beep").with_source(bot);
    for said in [bot, note(senator("bob"), "And a note")] {
        let event = h.server.append(said);
        let heard = batch(&mut reader).await.events;
        assert_eq!(heard.len(), 1, "{heard:?}");
        assert_eq!(heard[0].seq, event.seq);
    }
}

#[tokio::test]
async fn an_existing_watch_hands_off_to_a_newly_seated_stream() {
    let mut h = Harness::with_committees(&["refund-v2"]).await;
    h.start().await;
    let mut reader = watch(&h, activity(None)).await;
    assert!(batch(&mut reader).await.events.is_empty());
    h.wait_stream("refund-v2").await;
    assert_eq!(h.server.active_streams_of("refund-v2", "alice"), 1);

    let cwd = h.workdir("activity-handoff", Some("refund-v2"));
    h.hook(
        senate_bridge::hook::HookKind::SessionStart,
        "activity-handoff",
        &cwd,
        None,
    )
    .await;
    h.wait_stream_of("refund-v2", "claude").await;
    let first = h.server.append(note(senator("bob"), "Switch feeds"));
    assert_eq!(batch(&mut reader).await.events[0].seq, first.seq);
    common::eventually(
        "the seated feed replaces the passive stream",
        TIMEOUT,
        || (h.server.active_streams("refund-v2") == 1).then_some(()),
    )
    .await;
    let second = h
        .server
        .append(note(senator("alice"), "Now only the seated stream"));
    assert_eq!(batch(&mut reader).await.events[0].seq, second.seq);
    let member = senate_core::CommitteeSeatChange {
        senator: "reviewer".parse().unwrap(),
        action: senate_core::CommitteeSeatAction::Join,
        by: "alice".parse().unwrap(),
    };
    let joined = h
        .server
        .append(member.event(committee(), senate_core::EventId::new()));
    let update = batch(&mut reader).await;
    assert_eq!(update.events[0].seq, joined.seq);
    assert_eq!(update.events[0].kind, "joined");
    assert_eq!(update.events[0].from, "senator::reviewer");
}
