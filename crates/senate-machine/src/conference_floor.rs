//! Senate's bounded delivery of addressed conference posts.
//!
//! SINS decides each room post's turn pushes ([`senate_core::FloorState`]):
//! a person's post opens a round with one agent hop, and an agent's post
//! pushes another agent only when it names an agent that has not spoken
//! this round while that hop remains. A room whose seats are all agents
//! never gets a person's post, so its agents share one push for the life
//! of the room, and every later post addressed to a peer is stored with
//! `conference_push_targets: []`.
//!
//! Senate adds one bounded path on top of the floor, decided here from the
//! room log alone, so every daemon and every replay reach the same answer:
//!
//! - An agent's post whose `to` names another agent pushes that agent as an
//!   *addressed notification* while it has had fewer than
//!   [`ADDRESSED_PER_ROUND`] of them this round.
//! - A person's post begins a new round (as it does on the floor).
//! - Only `to` counts. Mentions in the body, posts to nobody, a person's
//!   posts and the Speaker's lifecycle notes never notify through here.
//! - A post the floor already pushes to the agent spends nothing.
//!
//! So without a person, an agent receives at most [`ADDRESSED_PER_ROUND`]
//! agent-addressed pushes per round, and a room of `n` agents at most
//! `n × ADDRESSED_PER_ROUND` (plus the floor's one hop): a run of automatic
//! replies stops there, and no agent is pushed that was not named.

use std::collections::BTreeMap;

use senate_core::{Address, Event, People, SenatorName, Seq, meta};
use serde::{Deserialize, Serialize};

/// Agent-addressed notifications one agent receives per round.
///
/// Three lets two agents finish a question, an answer and a confirmation
/// each way without a person, and no more.
pub const ADDRESSED_PER_ROUND: u8 = 3;

/// Meta the daemon puts on a room post it pushes as an addressed
/// notification ([`Addressed`]). Never trusted from the server: intake
/// removes it from every room event before deciding.
pub const ADDRESSED_META: &str = "senate_conference_addressed";

/// What an addressed notification says about its place in the round.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Addressed {
    /// This notification's number in the round, from 1.
    pub nth: u8,
    /// [`ADDRESSED_PER_ROUND`].
    pub of: u8,
}

impl Addressed {
    pub fn of(event: &Event) -> Option<Self> {
        Self::deserialize(event.meta.get(ADDRESSED_META)?).ok()
    }

    pub fn last(self) -> bool {
        self.nth >= self.of
    }
}

/// The addressed notifications of one room's round so far, folded from its
/// log in seq order.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AddressedFloor {
    /// The last seq folded.
    seen: Seq,
    received: BTreeMap<SenatorName, u8>,
}

impl AddressedFloor {
    /// The last seq folded.
    pub fn seen(&self) -> Seq {
        self.seen
    }

    /// How many addressed notifications `agent` has had this round.
    pub fn received(&self, agent: &SenatorName) -> u8 {
        self.received.get(agent).copied().unwrap_or(0)
    }

    /// Fold `event`, the room's next event, and return the agents it
    /// notifies with their place in the round. An event at or before the
    /// last one folded changes nothing and notifies no one.
    pub fn observe(&mut self, event: &Event, people: &People) -> Vec<(SenatorName, Addressed)> {
        if event.seq <= self.seen {
            return Vec::new();
        }
        self.seen = event.seq;
        if lifecycle(event) {
            return Vec::new();
        }
        if people.is_person_address(&event.from) {
            self.received.clear();
            return Vec::new();
        }
        let Some(from) = people.as_agent(&event.from) else {
            return Vec::new();
        };
        let turns = floor_targets(event);
        let mut out: Vec<(SenatorName, Addressed)> = Vec::new();
        for to in &event.to {
            let Some(agent) = people.as_agent(to) else {
                continue;
            };
            if agent == from || turns.contains(to) || out.iter().any(|(a, _)| a == agent) {
                continue;
            }
            let count = self.received.entry(agent.clone()).or_default();
            if *count >= ADDRESSED_PER_ROUND {
                continue;
            }
            *count += 1;
            out.push((
                agent.clone(),
                Addressed {
                    nth: *count,
                    of: ADDRESSED_PER_ROUND,
                },
            ));
        }
        out
    }
}

/// The Speaker's notes about the room (state, invitations, reports,
/// decisions): never a peer's post.
pub fn lifecycle(event: &Event) -> bool {
    event.from == Address::Speaker
        || [
            meta::CONFERENCE_STATE,
            meta::CONFERENCE_REPORT,
            meta::CONFERENCE_INVITE,
            meta::CONFERENCE_DECISION,
        ]
        .iter()
        .any(|key| event.meta.contains_key(*key))
}

/// The turn pushes the floor stored on `event`.
pub fn floor_targets(event: &Event) -> Vec<Address> {
    event
        .meta
        .get(senate_core::conference::PUSH_TARGETS)
        .and_then(serde_json::Value::as_array)
        .map(|targets| {
            targets
                .iter()
                .filter_map(|t| t.as_str()?.parse().ok())
                .collect()
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use senate_core::{CommitteeId, Kind, NewEvent};

    fn room() -> CommitteeId {
        "conf-01test".parse().unwrap()
    }

    fn agent(name: &str) -> SenatorName {
        name.parse().unwrap()
    }

    fn people() -> People {
        People::new(["wendell".parse().unwrap()])
    }

    fn post(seq: u64, from: &str, to: &[&str]) -> Event {
        let mut new = NewEvent::new(
            room(),
            Kind::Note,
            Address::senator(&agent(from)),
            format!("post {seq}"),
        );
        new.to = to.iter().map(|t| Address::senator(&agent(t))).collect();
        new.into_event(Seq(seq), chrono::Utc::now())
    }

    fn names(out: &[(SenatorName, Addressed)]) -> Vec<String> {
        out.iter().map(|(a, _)| a.to_string()).collect()
    }

    #[test]
    fn a_loop_of_addressed_replies_stops_at_the_bound() {
        let mut floor = AddressedFloor::default();
        let mut pushed = Vec::new();
        // Two agents answer each other forever.
        for seq in 1..=20u64 {
            let (from, to) = if seq % 2 == 1 { ("a", "b") } else { ("b", "a") };
            pushed.extend(floor.observe(&post(seq, from, &[to]), &people()));
        }
        let per = usize::from(ADDRESSED_PER_ROUND);
        assert_eq!(pushed.len(), 2 * per);
        assert_eq!(floor.received(&agent("a")), ADDRESSED_PER_ROUND);
        assert_eq!(floor.received(&agent("b")), ADDRESSED_PER_ROUND);
        assert!(pushed.last().unwrap().1.last());
        // A person's post opens a new round.
        let mut human = post(21, "a", &["b"]);
        human.from = Address::senator(&agent("wendell"));
        assert!(floor.observe(&human, &people()).is_empty());
        assert_eq!(
            names(&floor.observe(&post(22, "a", &["b"]), &people())),
            ["b"]
        );
    }

    #[test]
    fn only_explicit_agent_addressees_count_and_floor_turns_spend_nothing() {
        let mut floor = AddressedFloor::default();
        // No `to`: a broadcast or an @mention in the body is the floor's.
        let mut mention = post(1, "a", &[]);
        mention.body = "@b please look".into();
        assert!(floor.observe(&mention, &people()).is_empty());
        // Self, a person and duplicates are skipped.
        assert_eq!(
            names(&floor.observe(&post(2, "a", &["a", "wendell", "b", "b", "c"]), &people())),
            ["b", "c"]
        );
        // The floor already pushes b: nothing spent.
        let mut turn = post(3, "a", &["b"]);
        turn.meta.insert(
            senate_core::conference::PUSH_TARGETS.into(),
            serde_json::json!(["senator::b"]),
        );
        assert!(floor.observe(&turn, &people()).is_empty());
        assert_eq!(floor.received(&agent("b")), 1);
        // The Speaker's notes never notify.
        let mut note = post(4, "a", &["b"]);
        note.from = Address::Speaker;
        assert!(floor.observe(&note, &people()).is_empty());
        let mut state = post(5, "a", &["b"]);
        state.meta.insert(
            meta::CONFERENCE_STATE.into(),
            serde_json::json!("in_session"),
        );
        assert!(floor.observe(&state, &people()).is_empty());
    }

    #[test]
    fn folding_is_idempotent_and_replay_reaches_the_same_answer() {
        let log: Vec<Event> = (1..=8u64)
            .map(|seq| post(seq, if seq % 2 == 0 { "b" } else { "a" }, &["a", "b"]))
            .collect();
        let mut live = AddressedFloor::default();
        let mut first = Vec::new();
        for event in &log {
            first.push(live.observe(event, &people()));
            // A duplicate delivery of the same event changes nothing.
            assert!(live.observe(event, &people()).is_empty());
        }
        let mut replay = AddressedFloor::default();
        let again: Vec<_> = log.iter().map(|e| replay.observe(e, &people())).collect();
        assert_eq!(first, again);
        assert_eq!(live, replay);
        assert_eq!(live.seen(), Seq(8));
    }
}
