//! How a thread stands where a committee's threads are listed.
//!
//! The log moves a thread on only when somebody writes. One that got its
//! answer stays open until someone archives it, and one whose agent has
//! ended says "in progress" for good. A list says how the thread stands now:
//!
//! - **in progress** (`processing`) while it waits on an agent that is there,
//!   and something was said in it within [`WORKING`];
//! - **closed** (`archived`) once nobody has anything left to do in it and
//!   nothing was said in it for [`CLOSES_AFTER`];
//! - **open** (`active`) otherwise.
//!
//! Nothing is written for it: whatever is said next in a closed thread brings
//! it back, and the log, search and the inbox stay as they are. What waits for
//! a person, and a question nobody answered, never closes by itself.

use std::time::Duration;

use chrono::{DateTime, Utc};
use senate_core::{Address, Kind, SenatorName, StatusState, ThreadSummary, WaitsOn};

/// How long nothing may be said in a thread that is still in progress.
pub const WORKING: Duration = Duration::from_secs(24 * 3600);

/// How long nothing is said in a finished thread before it closes by itself.
pub const CLOSES_AFTER: Duration = Duration::from_secs(7 * 24 * 3600);

/// A question or a request: somebody has to answer. Nobody has to answer a
/// note.
fn asks(t: &ThreadSummary) -> bool {
    matches!(t.kind, Kind::Question | Kind::Request)
}

/// Whether something was said in it within `time`. Where the server does not
/// say when that was, its state began then.
fn within(t: &ThreadSummary, time: Duration, now: DateTime<Utc>) -> bool {
    let last = t.activity.as_ref().map_or(t.since_ts, |a| a.last_at);
    now.signed_duration_since(last).to_std().unwrap_or_default() <= time
}

/// The Speaker's own work is a note it writes, and reports on there.
fn speakers_work(t: &ThreadSummary) -> bool {
    t.kind == Kind::Note && t.from == Address::Speaker && t.state == StatusState::Processing
}

/// Whom it waits on. The log has every thread wait on agents until it is
/// answered: a note waits on nobody, and what was put to people waits on them.
/// `person` says whether an address is a person, or an office that one holds.
pub fn waits(t: &ThreadSummary, person: impl Fn(&Address) -> bool) -> Option<WaitsOn> {
    let waits = t.waits();
    // Put to a person, who has said nothing since.
    let asked = t
        .directed
        .iter()
        .any(|d| d.escalated || matches!(d.kind, Kind::Question | Kind::Request));
    if asked && t.state != StatusState::Archived {
        return Some(WaitsOn::Person);
    }
    if waits != Some(WaitsOn::Agents) || speakers_work(t) {
        return waits;
    }
    let to_people = !t.answered && !t.to.is_empty() && t.to.iter().all(person);
    asks(t).then_some(if to_people {
        WaitsOn::Person
    } else {
        WaitsOn::Agents
    })
}

/// Whether an agent has it in hand, if one of its agents is there: it waits on
/// them, and something was said in it lately.
fn in_hand(t: &ThreadSummary, person: impl Fn(&Address) -> bool, now: DateTime<Utc>) -> bool {
    let unseen = |to: &Address| to.as_child().is_some() || to.as_guest().is_some();
    waits(t, person) == Some(WaitsOn::Agents)
        && (!t.agents.is_empty() || t.to.iter().any(unseen) || speakers_work(t))
        && within(t, WORKING, now)
}

/// Whether somebody is there to do it: one of its agents, or someone this
/// Senate does not see (a child Senate's office, an outside bot, its own
/// worker).
pub fn somebody_there(t: &ThreadSummary, online: impl Fn(&SenatorName) -> bool) -> bool {
    t.agents.is_empty() || t.agents.iter().any(online)
}

/// Whether nobody has anything left to do in it.
pub fn finished(t: &ThreadSummary, person: impl Fn(&Address) -> bool) -> bool {
    match waits(t, &person) {
        None => true,
        // An agent that did not accept the work in all that time will not.
        Some(WaitsOn::Acceptance { owner }) => t.answered && !person(&owner),
        Some(_) => false,
    }
}

/// Whether nothing was said in it for [`CLOSES_AFTER`].
pub fn quiet(t: &ThreadSummary, now: DateTime<Utc>) -> bool {
    !within(t, CLOSES_AFTER, now)
}

/// How it stands, as far as its summary tells. Whoever can ask the server makes
/// it open again when nobody is there to do it ([`somebody_there`]), or when it
/// is a proposal that nobody decided.
pub fn state(
    t: &ThreadSummary,
    person: impl Fn(&Address) -> bool,
    now: DateTime<Utc>,
) -> StatusState {
    match t.state {
        StatusState::Archived | StatusState::Suspended => t.state,
        _ if in_hand(t, &person, now) => StatusState::Processing,
        _ if quiet(t, now) && finished(t, person) => StatusState::Archived,
        StatusState::Processing | StatusState::Active => StatusState::Active,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use senate_core::task::StatusPayload;
    use senate_core::{CommitteeId, Event, EventId, Name, People, Seq, TaskBoard, meta};

    fn person() -> Address {
        Address::senior(&"alice".parse::<Name>().unwrap())
    }

    fn agent(name: &str) -> Address {
        Address::senator(&name.parse().unwrap())
    }

    fn now() -> DateTime<Utc> {
        "2027-01-20T12:00:00Z".parse().unwrap()
    }

    /// A thread as the server lists it, from what was written and how many
    /// hours ago.
    fn thread(events: Vec<(i64, Event)>) -> ThreadSummary {
        let mut board = TaskBoard::with_discussions(People::new(["alice".parse().unwrap()]));
        for (i, (hours, mut event)) in events.into_iter().enumerate() {
            event.seq = Seq(i as u64 + 1);
            event.ts = now() - chrono::Duration::hours(hours);
            event.thread = (i > 0).then_some(Seq(1));
            board.observe(&event);
        }
        let all = board.committee_threads(None, true, None, 10);
        assert_eq!(all.len(), 1);
        all[0].clone()
    }

    fn said(kind: Kind, from: Address, to: &[Address]) -> Event {
        Event {
            committee: CommitteeId::new("refund-v2").unwrap(),
            seq: Seq::ZERO,
            id: EventId::new(),
            ts: now(),
            kind,
            from,
            to: to.to_vec(),
            thread: None,
            on_behalf_of: None,
            source: None,
            body: "Words".into(),
            refs: None,
            mirror: None,
            meta: Default::default(),
        }
    }

    fn status(from: Address, edit: impl FnOnce(&mut StatusPayload)) -> Event {
        let mut payload = StatusPayload::new(StatusState::Active);
        edit(&mut payload);
        let mut event = said(Kind::Status, from, &[]);
        event.meta.insert(meta::STATUS.into(), payload.value());
        event
    }

    fn is_person(address: &Address) -> bool {
        *address == person()
    }

    fn stands(t: &ThreadSummary) -> StatusState {
        state(t, is_person, now())
    }

    fn closed(t: &ThreadSummary) -> bool {
        stands(t) == StatusState::Archived
    }

    #[test]
    fn a_task_is_in_progress_while_its_agent_is_there_and_something_moves() {
        let ask = said(Kind::Request, person(), &[agent("codex-one")]);
        let t = thread(vec![(3, ask.clone())]);
        assert!(in_hand(&t, is_person, now()));
        assert!(somebody_there(&t, |a| a.as_str() == "codex-one"));
        // Its session has ended.
        assert!(!somebody_there(&t, |_| false));
        // Nothing for more than a day, whoever is there.
        let old = thread(vec![(30, ask.clone())]);
        assert!(!in_hand(&old, is_person, now()));
        // A word brings it back, also after the answer.
        let answer = said(Kind::Answer, agent("codex-one"), &[person()]);
        let more = said(Kind::Note, person(), &[agent("codex-one")]);
        let answered = vec![(300, ask), (299, answer)];
        assert!(!in_hand(&thread(answered.clone()), is_person, now()));
        let t = thread([answered, vec![(1, more)]].concat());
        assert!(in_hand(&t, is_person, now()) && !finished(&t, is_person));
    }

    #[test]
    fn a_note_is_nobodys_work_however_the_log_has_it() {
        let t = thread(vec![
            (3, said(Kind::Note, agent("codex-one"), &[])),
            (2, said(Kind::Note, agent("codex-two"), &[])),
        ]);
        assert_eq!(t.state, StatusState::Processing);
        assert_eq!(t.waits(), Some(WaitsOn::Agents));
        assert!(!in_hand(&t, is_person, now()) && waits(&t, is_person).is_none());
        assert!(finished(&t, is_person) && !closed(&t));
        // The Speaker reports on its own work in a note's thread.
        let t = thread(vec![
            (3, said(Kind::Note, Address::Speaker, &[])),
            (
                2,
                status(Address::Speaker, |s| s.state = StatusState::Processing),
            ),
        ]);
        assert!(in_hand(&t, is_person, now()) && somebody_there(&t, |_| false));
    }

    #[test]
    fn what_is_done_closes_after_a_week() {
        let ask = said(Kind::Question, person(), &[agent("codex-one")]);
        let answer = said(Kind::Answer, agent("codex-one"), &[person()]);
        let week = 7 * 24;
        assert!(closed(&thread(vec![
            (900, ask.clone()),
            (week + 1, answer.clone())
        ])));
        assert!(!closed(&thread(vec![
            (900, ask.clone()),
            (week - 1, answer.clone())
        ])));
        let note = said(Kind::Note, agent("codex-two"), &[]);
        assert!(closed(&thread(vec![(900, note.clone()), (800, note)])));
        // Nobody answered, or not what was said since.
        assert!(!closed(&thread(vec![(900, ask.clone())])));
        let more = said(Kind::Question, person(), &[agent("codex-one")]);
        assert!(!closed(&thread(vec![
            (900, ask),
            (800, answer),
            (700, more)
        ])));
    }

    #[test]
    fn what_waits_for_a_person_never_closes() {
        let worker = agent("codex-one");
        let chair = agent("claude-chair");
        let delivered = |asker: &Address| {
            thread(vec![
                (
                    900,
                    said(Kind::Request, asker.clone(), std::slice::from_ref(&worker)),
                ),
                (
                    800,
                    said(Kind::Answer, worker.clone(), std::slice::from_ref(asker)),
                ),
                (
                    799,
                    status(worker.clone(), |s| s.awaiting_acceptance = true),
                ),
            ])
        };
        assert!(!closed(&delivered(&person())));
        // An agent had a week to accept it.
        assert!(closed(&delivered(&chair)));

        let ask = said(Kind::Request, chair.clone(), std::slice::from_ref(&worker));
        let answer = said(Kind::Answer, worker.clone(), std::slice::from_ref(&chair));
        let put = status(worker.clone(), |s| {
            s.state = StatusState::Suspended;
            s.escalated_to = Some("alice".parse().unwrap());
        });
        let asked = said(Kind::Question, worker.clone(), &[person()]);
        for last in [put, asked.clone()] {
            let t = thread(vec![
                (900, ask.clone()),
                (800, answer.clone()),
                (799, last.clone()),
            ]);
            assert!(!closed(&t), "{last:?}");
            assert_eq!(waits(&t, is_person), Some(WaitsOn::Person), "{last:?}");
        }
        // A question to the person in a thread that is otherwise a note.
        let note = said(Kind::Note, chair, &[]);
        let t = thread(vec![(900, note), (800, asked.clone())]);
        assert!(!closed(&t));
        assert_eq!(waits(&t, is_person), Some(WaitsOn::Person));
        // One put to them from the start, or to an office that they hold.
        let chair = said(Kind::Question, agent("codex-one"), &[Address::Chair]);
        for root in [asked, chair] {
            let t = thread(vec![(900, root)]);
            assert_eq!(t.waits(), Some(WaitsOn::Agents));
            let holds = |to: &Address| is_person(to) || *to == Address::Chair;
            assert_eq!(waits(&t, holds), Some(WaitsOn::Person));
        }
    }
}
