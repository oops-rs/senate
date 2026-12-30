//! Classification from a synthetic committee log: each kind of item, the
//! mixes and edges, and a summary in the shape an older log left.

use super::*;
use crate::ipc::HostedPrompt;
use chrono::Utc;
use senate_core::{
    CommitteeId, EventId, ExecutionAuthMode, ExecutionAuthPayload, NewEvent, People, StatusPayload,
    TaskBoard, meta,
};

/// A committee log folded the way the server folds it.
struct Log {
    committee: CommitteeId,
    board: TaskBoard,
    seq: u64,
}

impl Log {
    fn new() -> Self {
        Self {
            committee: CommitteeId::new("refund-v2").unwrap(),
            board: TaskBoard::new(People::new(["alice", "bob"].map(name))),
            seq: 0,
        }
    }

    fn put(&mut self, e: NewEvent) -> Seq {
        self.seq += 1;
        self.board.observe(&e.into_event(Seq(self.seq), Utc::now()));
        Seq(self.seq)
    }

    fn event(&self, kind: Kind, from: &str, body: &str) -> NewEvent {
        NewEvent::new(self.committee.clone(), kind, addr(from), body)
    }

    fn status(&mut self, root: Seq, from: &str, p: StatusPayload) -> Seq {
        let e = self
            .event(Kind::Status, from, "")
            .in_thread(root)
            .with_meta(meta::STATUS, p.value());
        self.put(e)
    }

    fn thread(&self, root: Seq) -> ThreadSummary {
        self.board.get(root).cloned().expect("thread")
    }

    fn head(&self) -> Seq {
        Seq(self.seq)
    }
}

/// A row of what the server lists as waiting for alice.
pub(crate) fn listed(root: u64, reason: &str, from: &str, title: &str) -> senate_core::Pending {
    serde_json::from_value(serde_json::json!({
        "root": root,
        "on": "senator::alice",
        "reason": reason,
        "seq": root,
        "since": "2026-12-18T09:00:00Z",
        "from": from,
        "title": title,
    }))
    .unwrap()
}

fn name(handle: &str) -> Name {
    Name::new(handle).unwrap()
}

fn addr(text: &str) -> Address {
    text.parse().unwrap()
}

fn alice() -> Name {
    name("alice")
}

fn escalate(to: &str, reason: &str) -> StatusPayload {
    let mut p = StatusPayload::new(StatusState::Suspended);
    p.escalated_to = Some(name(to));
    p.reason = Some(reason.into());
    p
}

fn delivered(next_owner: Option<&str>) -> StatusPayload {
    let mut p = StatusPayload::new(StatusState::Active);
    p.awaiting_acceptance = true;
    p.next_owner = next_owner.map(addr);
    p
}

fn section(log: &Log, root: Seq, seen: Seq) -> Option<InboxSection> {
    thread_section(&log.thread(root), &alice(), seen)
}

#[test]
fn an_escalation_naming_the_person_asks_for_their_decision_until_they_act() {
    let mut log = Log::new();
    let root = log.put(
        log.event(Kind::Request, "senator::alice", "migrate the ledger")
            .to(addr("senator::copilot")),
    );
    assert_eq!(section(&log, root, Seq::ZERO), None, "the agents' work");

    log.status(root, "senator::copilot", escalate("alice", "which table?"));
    let t = log.thread(root);
    assert!(escalated_to(&t, &alice()));
    // Seen or not, it waits until they act.
    assert_eq!(
        section(&log, root, Seq::ZERO),
        Some(InboxSection::Authorization)
    );
    assert_eq!(
        section(&log, root, log.head()),
        Some(InboxSection::Authorization)
    );
    // Alice sent it herself: there is nothing for her to authorize, only
    // to decide.
    assert!(!authorizable_request(&t, &alice()));

    // An escalation to someone else is not hers.
    let other = log.put(
        log.event(Kind::Request, "senator::bob", "other")
            .to(addr("senator::copilot")),
    );
    log.status(other, "senator::copilot", escalate("bob", "bob's call"));
    assert_eq!(section(&log, other, Seq::ZERO), None);

    // Alice answers: the escalation is no longer in force.
    let reply = log
        .event(Kind::Note, "senator::alice", "use the first")
        .in_thread(root);
    log.put(reply);
    log.status(
        root,
        "senator::copilot",
        StatusPayload::new(StatusState::Processing),
    );
    assert_eq!(section(&log, root, log.head()), None);
}

#[test]
fn a_request_put_to_the_person_stays_until_answered_not_until_read() {
    let mut log = Log::new();
    let own = log.put(
        log.event(Kind::Request, "senator::alice", "tidy the docs")
            .to(addr("senator::copilot")),
    );
    // Mid-thread, the agent puts a request to her: hers to decide, though
    // the root is hers and there is nothing to authorize on it.
    let ask = log
        .event(Kind::Request, "senator::copilot", "may I delete docs/old?")
        .to(addr("senator::alice"))
        .in_thread(own);
    log.put(ask);
    assert!(!authorizable_request(&log.thread(own), &alice()));
    assert_eq!(
        section(&log, own, Seq::ZERO),
        Some(InboxSection::Authorization)
    );
    // Reading it (the read mark) grants nothing and does not drop it.
    assert_eq!(
        section(&log, own, log.head()),
        Some(InboxSection::Authorization)
    );
    // Her reply in the thread is the act that ends it.
    let reply = log
        .event(Kind::Note, "senator::alice", "no, keep it")
        .in_thread(own);
    log.put(reply);
    assert_eq!(section(&log, own, log.head()), None);

    // A request root naming her beside an agent is not a decision for
    // her by itself: the server's request rule parks it on her when it
    // needs one (an escalation, below in the grant cases).
    let root = log.put(
        log.event(
            Kind::Request,
            "senator::codex",
            "may copilot drop the index?",
        )
        .to(addr("senator::alice"))
        .to(addr("senator::copilot")),
    );
    assert!(authorizable_request(&log.thread(root), &alice()));
    assert_eq!(section(&log, root, Seq::ZERO), None);
}

#[test]
fn an_answer_to_the_persons_own_request_is_an_unread_update_not_an_approval() {
    let mut log = Log::new();
    let root = log.put(
        log.event(Kind::Request, "senator::alice", "fix the flaky test")
            .to(addr("senator::copilot")),
    );
    let answer = log
        .event(Kind::Answer, "senator::copilot", "fixed in 1a2b3c")
        .to(addr("senator::alice"))
        .in_thread(root);
    let at = log.put(answer);
    assert_eq!(section(&log, root, Seq::ZERO), Some(InboxSection::Unread));
    // Read: nothing more for her.
    assert_eq!(section(&log, root, at), None);

    // A note said to her later in the thread is news again.
    let note = log
        .event(Kind::Note, "senator::copilot", "FYI: CI is green again")
        .to(addr("senator::alice"))
        .in_thread(root);
    log.put(note);
    assert_eq!(section(&log, root, at), Some(InboxSection::Unread));
    assert_eq!(section(&log, root, log.head()), None);
}

#[test]
fn delivered_work_waits_on_its_acceptance_owner_only() {
    let mut log = Log::new();
    let root = log.put(
        log.event(Kind::Request, "senator::alice", "ship the report")
            .to(addr("senator::copilot")),
    );
    log.status(root, "senator::copilot", delivered(None));
    let t = log.thread(root);
    assert!(awaits_acceptance_of(&t, &alice()));
    assert_eq!(
        section(&log, root, log.head()),
        Some(InboxSection::Acceptance)
    );

    // Handed to an agent to verify: not hers.
    log.status(
        root,
        "senator::copilot",
        delivered(Some("senator::reviewer")),
    );
    assert_eq!(section(&log, root, log.head()), None);

    // Handed back to her by name.
    log.status(root, "senator::copilot", delivered(Some("senator::alice")));
    assert_eq!(
        section(&log, root, log.head()),
        Some(InboxSection::Acceptance)
    );

    // Accepted (archived): gone.
    log.status(
        root,
        "senator::alice",
        StatusPayload::new(StatusState::Archived),
    );
    assert_eq!(section(&log, root, Seq::ZERO), None);
}

#[test]
fn escalated_and_awaiting_acceptance_asks_for_the_decision_first() {
    let mut log = Log::new();
    let root = log.put(
        log.event(Kind::Request, "senator::alice", "deploy staging")
            .to(addr("senator::copilot")),
    );
    log.status(root, "senator::copilot", delivered(None));
    log.status(
        root,
        "senator::copilot",
        escalate("alice", "staging needs a secret"),
    );
    let t = log.thread(root);
    assert!(t.awaiting_acceptance, "still marked delivered");
    assert!(awaits_acceptance_of(&t, &alice()));
    assert_eq!(
        section(&log, root, log.head()),
        Some(InboxSection::Authorization)
    );

    // The escalation withdrawn, the acceptance remains.
    let mut back = delivered(None);
    back.withdraw = true;
    log.status(root, "senator::copilot", back);
    assert_eq!(
        section(&log, root, log.head()),
        Some(InboxSection::Acceptance)
    );
}

fn delegated(by: &str) -> serde_json::Value {
    serde_json::to_value(ExecutionAuthPayload {
        authorized_by: name(by),
        mode: ExecutionAuthMode::Delegated {
            parent: Seq(1),
            grant_id: EventId::new(),
            command_id: EventId::new(),
            slot: 0,
            worker: "worker".parse().unwrap(),
        },
        note: None,
        target_event_id: None,
    })
    .unwrap()
}

#[test]
fn a_revoked_or_expired_grant_is_never_shown_as_authorized_or_reauthorized_by_listing() {
    let mut log = Log::new();
    // A child request carrying a delegated grant from alice, later revoked
    // on its parent. The summary keeps the root's authorization; the
    // server, not the inbox, decides whether it still holds.
    let child = log.put(
        log.event(Kind::Request, "senator::lead", "build the parser")
            .to(addr("senator::worker"))
            .with_meta(meta::EXECUTION_AUTH, delegated("alice")),
    );
    let revoke = log
        .event(Kind::Status, "senator::alice", "")
        .in_thread(Seq(1))
        .with_meta("delegation_revoked", serde_json::json!(EventId::new()));
    log.put(revoke);
    let t = log.thread(child);
    assert!(t.is_authorized());
    assert!(!authorizable_request(&t, &alice()), "already carries one");
    assert_eq!(section(&log, child, Seq::ZERO), None, "nothing put to her");

    // If the server parks it on her for a fresh decision, that is an
    // authorization item, like any escalation.
    log.status(
        child,
        "speaker",
        escalate("alice", "the delegation was revoked"),
    );
    assert_eq!(
        section(&log, child, Seq::ZERO),
        Some(InboxSection::Authorization)
    );

    // Another agent's request that nothing authorizes: the Speaker parks it
    // on the seat's owner.
    let waiting = log.put(
        log.event(Kind::Request, "senator::codex", "rotate the keys")
            .to(addr("senator::copilot")),
    );
    assert_eq!(section(&log, waiting, Seq::ZERO), None);
    log.status(
        waiting,
        "speaker",
        escalate("alice", "A change request goes to the person first"),
    );
    let t = log.thread(waiting);
    assert!(authorizable_request(&t, &alice()));
    assert_eq!(
        section(&log, waiting, Seq::ZERO),
        Some(InboxSection::Authorization)
    );
}

/// While the command chain is on: the server knows who holds which office and
/// how far a question or a proposal has come.
#[test]
fn what_the_server_lists_is_the_persons_whatever_the_thread_says() {
    use InboxSection::*;
    let mut log = Log::new();
    let root = log.put(
        log.event(Kind::Request, "chair", "migrate the ledger")
            .to(addr("senator::copilot")),
    );
    let mut ask = StatusPayload::new(StatusState::Suspended);
    ask.waiting_on = Some(Address::Speaker);
    ask.reason = Some("which table?".into());
    log.status(root, "chair", ask);
    assert_eq!(section(&log, root, Seq::ZERO), None, "for an office");
    let thread = log.thread(root);
    let reply = |reasons: Option<&[&str]>| crate::ipc::InboxReply {
        awaiting_chair: Vec::new(),
        handoffs: Vec::new(),
        committee: log.committee.clone(),
        agents: Vec::new(),
        person: alice(),
        threads: vec![thread.clone()],
        settled: 0,
        seen: Vec::new(),
        at_desk: Vec::new(),
        pending: reasons.map(|reasons| {
            let row = |reason: &&str| listed(root.0, reason, "chair", "migrate the ledger");
            reasons.iter().map(row).collect()
        }),
    };
    let cases: [(&[&str], _); 8] = [
        (&[], None),
        (&["decision"], Some(Authorization)),
        (&["answer"], Some(Authorization)),
        (&["handoff"], Some(Authorization)),
        (&["a later reason"], Some(Authorization)),
        (&["acceptance"], Some(Acceptance)),
        (&["news"], Some(Unread)),
        (&["news", "decision"], Some(Authorization)),
    ];
    for (reasons, section) in cases {
        let reply = reply(Some(reasons));
        assert_eq!(reply.section_of(&thread), section, "{reasons:?}");
        assert_eq!(reply.lists(root), section.is_some(), "{reasons:?}");
        assert_eq!(reply.is_put_to_person(root), section.is_some());
    }
    // Without a list, the thread alone says it, and all that is open is theirs.
    let reply = reply(None);
    assert_eq!(reply.section_of(&thread), None);
    assert!(!reply.lists(root) && reply.is_put_to_person(root));
}

#[test]
fn summaries_from_an_older_log_classify_by_the_fields_they_have() {
    let mut log = Log::new();
    let escalated = log.put(
        log.event(Kind::Request, "senator::alice", "migrate")
            .to(addr("senator::copilot")),
    );
    log.status(escalated, "senator::copilot", escalate("alice", "which?"));
    let answered = log.put(
        log.event(Kind::Question, "senator::alice", "status?")
            .to(addr("senator::copilot")),
    );
    let answer = log
        .event(Kind::Answer, "senator::copilot", "green")
        .to(addr("senator::alice"))
        .in_thread(answered);
    log.put(answer);

    // An older daemon's summary: no `escalation`, `directed`,
    // `awaiting_acceptance`, `next_owner` or `execution_auth`.
    let older = |t: &ThreadSummary| -> ThreadSummary {
        let mut wire = serde_json::to_value(t).unwrap();
        let object = wire.as_object_mut().unwrap();
        for key in [
            "escalation",
            "directed",
            "awaiting_acceptance",
            "next_owner",
            "execution_auth",
        ] {
            object.remove(key);
        }
        serde_json::from_value(wire).unwrap()
    };
    let t = older(&log.thread(escalated));
    assert!(t.escalation.is_none() && t.escalated_to.is_some());
    assert_eq!(
        thread_section(&t, &alice(), Seq::ZERO),
        Some(InboxSection::Authorization),
        "suspended with escalated_to alone"
    );
    // Without `directed` an older summary has no news to show: listed
    // nowhere rather than guessed at.
    let t = older(&log.thread(answered));
    assert_eq!(thread_section(&t, &alice(), Seq::ZERO), None);
}

#[test]
fn a_hosted_prompt_is_listed_until_it_resolves() {
    let mut row =
        crate::sessions::tests::row("claude-1", Some("reviewer"), crate::ipc::HostState::Running);
    assert_eq!(session_section(&row), None);
    row.prompt = Some(HostedPrompt {
        notice_id: None,
        tool: Some("Bash(cargo test)".into()),
        kind: None,
        since: Utc::now(),
        screen: false,
    });
    assert_eq!(session_section(&row), Some(InboxSection::HostedPrompt));
    // A trust dialog seen only on the screen is a hosted prompt too.
    row.prompt.as_mut().unwrap().screen = true;
    assert_eq!(session_section(&row), Some(InboxSection::HostedPrompt));
    // Answered (by anyone): the listing drops it.
    row.prompt = None;
    assert_eq!(session_section(&row), None);
}

#[test]
fn sections_are_ordered_and_named_in_both_languages() {
    assert!(InboxSection::ALL.is_sorted());
    for s in InboxSection::ALL {
        let wire = serde_json::to_value(s).unwrap();
        assert_eq!(wire, s.wire());
        for locale in [senate_core::Locale::En, senate_core::Locale::Zh] {
            assert!(!s.title(locale).is_empty() && !s.action(locale).is_empty());
        }
    }
    assert!(
        InboxSection::Authorization
            .action(senate_core::Locale::En)
            .contains("nothing is granted until you act")
    );
}

#[test]
fn unknown_stamp_survives_summary_replay_without_authorizing_work() {
    let mut log = Log::new();
    let root = log.put(
        log.event(Kind::Request, "senator::lead", "work")
            .to(addr("senator::worker")),
    );
    let mut wire = serde_json::to_value(log.thread(root)).unwrap();
    let stamp = serde_json::json!({"authorized_by":"alice","mode":{"kind":"future","detail":7}});
    wire["execution_auth"] = stamp.clone();
    let thread: ThreadSummary = serde_json::from_value(wire).unwrap();
    assert!(!thread.is_authorized());
    assert!(authorizable_request(&thread, &alice()));
    assert_eq!(
        serde_json::to_value(&thread).unwrap()["execution_auth"],
        stamp
    );
}
