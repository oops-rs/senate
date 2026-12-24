//! The app's Inbox sections, end to end through the exported functions:
//! a synthetic committee log folded as the server folds it, the model the
//! daemon's replies fill, the snapshot, then `project_inbox_feed` and
//! `filter_inbox_items` as Swift calls them.

use super::*;
use crate::ffi::{filter_inbox_items, project_inbox_feed};
use crate::model::Model;
use crate::state::inbox_fixtures::{approval, prompt_session};
use chrono::Utc;
use senate_core::{
    Address, CommitteeId, Kind, Name, NewEvent, People, Seq, StatusPayload, StatusState, TaskBoard,
    meta,
};
use senate_machine::ipc::{InboxReply, ThreadSeen, WatchEvent};

fn addr(text: &str) -> Address {
    text.parse().unwrap()
}

fn escalate(reason: &str) -> StatusPayload {
    let mut p = StatusPayload::new(StatusState::Suspended);
    p.escalated_to = Some(Name::new("alice").unwrap());
    p.reason = Some(reason.into());
    p
}

fn delivered() -> StatusPayload {
    let mut p = StatusPayload::new(StatusState::Active);
    p.awaiting_acceptance = true;
    p
}

/// Committee `a`, agent `claude`, person `alice`: an escalated delivery
/// (1), a request the Speaker parked on her (4), delivered work (6), an
/// answer to her own request (8), and her request in progress (10).
fn reply() -> InboxReply {
    let c = CommitteeId::new("a").unwrap();
    let mut board = TaskBoard::new(People::new(["alice", "bob"].map(|h| Name::new(h).unwrap())));
    let mut seq = 0;
    let mut put = |e: NewEvent| {
        seq += 1;
        board.observe(&e.into_event(Seq(seq), Utc::now()));
        Seq(seq)
    };
    let ev = |kind, from: &str, body: &str| NewEvent::new(c.clone(), kind, addr(from), body);
    let status = |root: Seq, from: &str, p: StatusPayload| {
        NewEvent::new(c.clone(), Kind::Status, addr(from), "")
            .in_thread(root)
            .with_meta(meta::STATUS, p.value())
    };
    let rollout =
        put(ev(Kind::Request, "senator::alice", "Roll out v2").to(addr("senator::claude")));
    put(status(rollout, "senator::claude", delivered()));
    put(status(rollout, "senator::claude", escalate("EU first?")));
    let keys = put(ev(Kind::Request, "senator::codex", "Rotate keys").to(addr("senator::claude")));
    put(status(
        keys,
        "speaker",
        escalate("A change request goes to the person first"),
    ));
    let report =
        put(ev(Kind::Request, "senator::alice", "Ship the report").to(addr("senator::claude")));
    put(status(report, "senator::claude", delivered()));
    put(ev(Kind::Request, "senator::alice", "Fix the flaky test").to(addr("senator::claude")));
    put(ev(Kind::Answer, "senator::claude", "Fixed")
        .to(addr("senator::alice"))
        .in_thread(Seq(8)));
    put(ev(Kind::Request, "senator::alice", "Profile the ledger").to(addr("senator::claude")));
    InboxReply {
        awaiting_chair: Vec::new(),
        handoffs: Vec::new(),
        committee: c,
        agents: vec!["claude".parse().unwrap()],
        person: Name::new("alice").unwrap(),
        threads: board.threads(None).into_iter().cloned().collect(),
        settled: 0,
        seen: Vec::new(),
        at_desk: Vec::new(),
    }
}

fn state(reply: InboxReply) -> AppState {
    let mut m = Model::default();
    m.connected();
    m.apply(WatchEvent::Status(Box::new(crate::model::tests::status(
        &[("claude", "a")],
    ))));
    m.set_inbox(reply);
    let mut s = AppState::from_model(&m, Utc::now());
    s.sessions = vec![prompt_session("reviewer", 10)];
    s.approvals = vec![approval("tool", 20)];
    s
}

fn sections(feed: &InboxFeed) -> Vec<(&str, Option<InboxSection>)> {
    feed.items
        .iter()
        .map(|item| (item.id.as_str(), item.section))
        .collect()
}

#[test]
fn each_item_carries_its_section_across_the_ffi() {
    let feed = project_inbox_feed(state(reply()), None, None);
    use InboxSection::*;
    assert_eq!(
        sections(&feed),
        [
            ("prompt:reviewer", Some(HostedPrompt)),
            ("approval:tool", Some(HostedPrompt)),
            ("thread:a:1", Some(Authorization)),
            ("thread:a:4", Some(Authorization)),
            ("thread:a:6", Some(Acceptance)),
            ("thread:a:8", Some(Unread)),
            ("thread:a:10", None),
        ]
    );
    assert_eq!(
        (
            feed.counts.authorization,
            feed.counts.hosted_prompts,
            feed.counts.acceptance,
            feed.counts.unread
        ),
        (2, 2, 1, 1)
    );
    // Every sectioned item needs the person; the commission in progress
    // does not.
    let needs_me: Vec<String> = filter_inbox_items(feed.clone(), InboxFilter::NeedsMe)
        .into_iter()
        .map(|item| item.id)
        .collect();
    for (id, section) in sections(&feed) {
        assert_eq!(needs_me.iter().any(|n| n == id), section.is_some(), "{id}");
    }

    // The answer to her own request is news, not a decision.
    let thread = |id: &str| match &feed.items.iter().find(|i| i.id == id).unwrap().payload {
        InboxItemPayload::Thread { thread } => thread.as_ref().clone(),
        _ => panic!("{id} is not a thread"),
    };
    let answer = thread("thread:a:8");
    assert!(!answer.needs_authorization && answer.unread);
    assert_eq!(answer.section, Some(Unread));
    // Escalated and delivered: the decision first.
    let rollout = thread("thread:a:1");
    assert!(rollout.needs_authorization && rollout.awaiting_acceptance);
}

#[test]
fn reading_moves_only_unread_updates_and_a_resolved_prompt_leaves() {
    let mut r = reply();
    r.seen = r
        .threads
        .iter()
        .map(|t| ThreadSeen {
            thread: t.root,
            seen: t.updated,
        })
        .collect();
    let mut s = state(r);
    s.sessions.clear();
    let feed = project_inbox_feed(s, None, None);
    use InboxSection::*;
    let by_id: std::collections::BTreeMap<&str, Option<InboxSection>> =
        sections(&feed).into_iter().collect();
    assert_eq!(by_id.get("thread:a:1"), Some(&Some(Authorization)));
    assert_eq!(by_id.get("thread:a:4"), Some(&Some(Authorization)));
    assert_eq!(by_id.get("thread:a:6"), Some(&Some(Acceptance)));
    assert!(
        !matches!(by_id.get("thread:a:8"), Some(Some(_))),
        "{by_id:?}"
    );
    assert!(!by_id.contains_key("prompt:reviewer"));
    assert_eq!(feed.counts.hosted_prompts, 1, "the relayed approval only");
    assert_eq!(feed.counts.unread, 0);
}

#[test]
fn an_older_snapshot_without_sections_still_decodes() {
    // A record from before `section` existed: its default is none.
    let item = InboxItem {
        id: "thread:a:1".into(),
        quiet: false,
        payload: InboxItemPayload::Thread {
            thread: Box::new(
                project_inbox_feed(state(reply()), None, None)
                    .items
                    .into_iter()
                    .find_map(|i| match i.payload {
                        InboxItemPayload::Thread { thread } => Some(*thread),
                        _ => None,
                    })
                    .unwrap(),
            ),
        },
        section: None,
    };
    assert!(item.matches(InboxFilter::NeedsMe));
    assert_eq!(InboxCounts::default().authorization, 0);
}
