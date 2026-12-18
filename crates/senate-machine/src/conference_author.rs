//! Who wrote a conference message, as the room shows it: the TUI's room
//! and the app's both use this.
//!
//! A senator's message is labelled by the seat it posted from, as
//! `committee::alias` (`commons::main`). The alias comes from what the
//! Senate knows ([`KnownAliases`]). The committee comes from the seat
//! the senator holds or once held, so a delegate's alias is looked up
//! on the committee it sits for, not on the room's own stream. The role
//! (`chair`, `delegate`) is added when the seat says so. With no alias,
//! the label is the short id (`claude-5506523e`) and the full address is
//! kept for details.
//!
//! The label is always derived from the event's own `from`, never from
//! whoever holds the seat now: after a seat changes hands, earlier
//! messages keep their author. Authors that are not a plain senator (the
//! Speaker, a secretary's answer, a takeover) keep [`format::author`].

use senate_core::alias::{KnownAliases, short_name};
use senate_core::conference::InvitedSeat;
use senate_core::{
    Address, CommitteeId, ConferenceSummary, Event, Locale, SeatStatus, SenatorName,
};

use crate::format;

/// How many tones a participant can take: the app's conversation page
/// has the same eight (`senderTone` in `apps/shared/web/conversation.js`).
pub const TONES: u8 = 8;

/// A conference message's author, ready to show.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConferenceAuthor {
    /// `commons::main`, else the short id (`claude-5506523e`); for any
    /// other author, its byline as [`format::author`] writes it.
    pub label: String,
    /// What the seat says of them, in `locale`: `chair`, `delegate`, and
    /// the committee when the label does not already name it.
    pub role: Option<String>,
    /// The full address (`senator::claude-5506523e-1ad2-…`), for a
    /// tooltip or an expanded view. `None` for authors that are not a
    /// plain senator: their byline is already whole.
    pub id: Option<String>,
    /// The label came from an alias, not the id.
    pub aliased: bool,
    /// A stable tone for this participant, `0..TONES`; `None` for authors
    /// that keep their own rendering (the Speaker).
    pub tone: Option<u8>,
}

impl ConferenceAuthor {
    /// `label (role)` / `label（role）`, the role only when known.
    pub fn header(&self, locale: Locale) -> String {
        match &self.role {
            Some(role) => crate::person::role(locale, &self.label, role),
            None => self.label.clone(),
        }
    }
}

/// The seat `name` posted from: the one it holds now, else the one whose
/// record shows it signing off for it (a seat since handed on).
struct Held<'a> {
    seat: &'a InvitedSeat,
    current: bool,
}

fn held<'a>(summary: &'a ConferenceSummary, name: &SenatorName) -> Option<Held<'a>> {
    let me = Address::Senator(name.clone());
    if let Some(seat) = summary.seats.iter().find(
        |seat| matches!(&seat.status, SeatStatus::Seated { participant, .. } if *participant == me),
    ) {
        return Some(Held {
            seat,
            current: true,
        });
    }
    summary
        .seats
        .iter()
        .find(|seat| seat.signoffs.iter().any(|signoff| signoff.by == me))
        .map(|seat| Held {
            seat,
            current: false,
        })
}

fn seat_committee(seat: &InvitedSeat) -> Option<&CommitteeId> {
    seat.committee.as_ref().or_else(|| seat.target.committee())
}

/// The alias `name` goes by: on `committee` first, else its only alias
/// anywhere in the Senate. Qualified with its committee.
fn alias(
    aliases: Option<&KnownAliases>,
    committee: Option<&CommitteeId>,
    name: &SenatorName,
) -> Option<String> {
    let aliases = aliases?;
    if let Some(committee) = committee
        && let Some(alias) = aliases.alias_of(committee, name)
    {
        return Some(format!("{committee}::{alias}"));
    }
    match aliases {
        KnownAliases::Scoped(table) => {
            let mut seats = table.iter().filter(|seat| &seat.primary == name);
            let first = seats.next()?;
            seats
                .next()
                .is_none()
                .then(|| format!("{}::{}", first.committee, first.alias))
        }
        KnownAliases::Unscoped(map) => map
            .iter()
            .find_map(|(alias, target)| (target == name).then(|| alias.to_string())),
    }
}

/// `label` folded to a tone the way the app's conversation page folds a
/// sender's name: FNV-1a over its trimmed, lower-cased UTF-16 units.
pub fn tone(label: &str) -> u8 {
    let mut hash: u32 = 2_166_136_261;
    for unit in label.trim().to_lowercase().encode_utf16() {
        hash ^= u32::from(unit);
        hash = hash.wrapping_mul(16_777_619);
    }
    (hash % u32::from(TONES)) as u8
}

/// Who wrote `event` in the conference `summary`, as people are shown it.
pub fn conference_author(
    event: &Event,
    summary: &ConferenceSummary,
    aliases: Option<&KnownAliases>,
    locale: Locale,
) -> ConferenceAuthor {
    let plain_senator = match &event.from {
        Address::Senator(name)
            if event.on_behalf_of.is_none() && format::secretary_answer(event).is_none() =>
        {
            Some(name)
        }
        _ => None,
    };
    let Some(name) = plain_senator else {
        return ConferenceAuthor {
            label: format::author(event, locale),
            role: None,
            id: None,
            aliased: false,
            tone: None,
        };
    };
    let held = held(summary, name);
    let committee = held.as_ref().and_then(|held| seat_committee(held.seat));
    let aliased = alias(aliases, committee, name);
    let role = held.as_ref().and_then(|held| {
        let SeatStatus::Seated {
            delegated_by,
            ephemeral,
            ..
        } = &held.seat.status
        else {
            return None;
        };
        if !held.current {
            return None;
        }
        if delegated_by.is_some() || *ephemeral {
            Some(locale.pick("代表", "delegate"))
        } else if *held.seat.target.address() == Address::Chair {
            Some(locale.pick("主席", "chair"))
        } else {
            None
        }
    });
    // Without an alias, the label does not say which committee: the role does.
    let role = match (&aliased, committee, role) {
        (None, Some(committee), Some(role)) => Some(format!("{committee} {role}")),
        (None, Some(committee), None) => Some(committee.to_string()),
        (_, _, role) => role.map(str::to_owned),
    };
    let label = aliased.clone().unwrap_or_else(|| short_name(name));
    let label = format::one_line(&label);
    ConferenceAuthor {
        tone: Some(tone(&label)),
        label,
        role,
        id: Some(event.from.to_string()),
        aliased: aliased.is_some(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use senate_core::conference::{ConferenceState, Signoff, Stance};
    use senate_core::{EventId, FloorState, Kind};

    fn name(s: &str) -> SenatorName {
        s.parse().unwrap()
    }

    fn seat(committee: &str, holder: Option<&str>, delegated: bool) -> InvitedSeat {
        InvitedSeat {
            target: format!("{committee}::chair").parse().unwrap(),
            committee: Some(committee.parse().unwrap()),
            status: holder.map_or(SeatStatus::Pending, |holder| SeatStatus::Seated {
                participant: Address::Senator(name(holder)),
                delegated_by: delegated.then_some(Address::Chair),
                ephemeral: false,
            }),
            signoffs: Vec::new(),
        }
    }

    pub(crate) fn summary(seats: Vec<InvitedSeat>) -> ConferenceSummary {
        let now = chrono::Utc::now();
        serde_json::from_value(serde_json::json!({
            "id": senate_core::ConferenceId::fresh(), "topic": "t", "state": ConferenceState::InSession,
            "seats": seats, "convener": Address::Speaker, "floor": FloorState::default(),
            "origin": "senate", "created_at": now,
        }))
        .unwrap()
    }

    fn event(from: Address) -> Event {
        Event {
            seq: senate_core::Seq(1),
            committee: "senate".parse().unwrap(),
            id: EventId::new(),
            ts: chrono::Utc::now(),
            kind: Kind::Note,
            from,
            to: Vec::new(),
            thread: None,
            on_behalf_of: None,
            source: None,
            body: "hi".into(),
            refs: None,
            mirror: None,
            meta: Default::default(),
        }
    }

    fn aliases(rows: &[(&str, &str, &str)]) -> KnownAliases {
        let mut table = senate_core::alias::CommitteeAliases::new();
        for (committee, alias, primary) in rows {
            table
                .set(&committee.parse().unwrap(), name(alias), name(primary))
                .unwrap();
        }
        KnownAliases::Scoped(table)
    }

    const COMMONS: &str = "claude-5506523e-1ad2-4d3b-a28e-4422ace71a7b";
    const SENATE: &str = "claude-fb03577a-2a02-428d-9c7f-56c55f837cb1";

    #[test]
    fn a_seated_chair_is_its_committee_alias_with_its_role() {
        let summary = summary(vec![
            seat("senate", Some(SENATE), false),
            seat("commons", Some(COMMONS), false),
        ]);
        let known = aliases(&[("senate", "main", SENATE), ("commons", "main", COMMONS)]);
        let author = conference_author(
            &event(Address::Senator(name(COMMONS))),
            &summary,
            Some(&known),
            Locale::En,
        );
        assert_eq!(author.label, "commons::main");
        assert_eq!(author.header(Locale::En), "commons::main (chair)");
        let zh = conference_author(
            &event(Address::Senator(name(COMMONS))),
            &summary,
            Some(&known),
            Locale::Zh,
        );
        assert_eq!(zh.header(Locale::Zh), "commons::main（主席）");
        assert_eq!(author.id.as_deref(), Some(&*format!("senator::{COMMONS}")));
        assert!(author.aliased);
        let other = conference_author(
            &event(Address::Senator(name(SENATE))),
            &summary,
            Some(&known),
            Locale::En,
        );
        assert_eq!(other.label, "senate::main");
        assert_eq!(author.tone, Some(tone("commons::main")));
    }

    #[test]
    fn without_an_alias_the_short_id_names_the_committee_and_keeps_the_full_id() {
        let summary = summary(vec![seat("commons", Some(COMMONS), true)]);
        let author = conference_author(
            &event(Address::Senator(name(COMMONS))),
            &summary,
            None,
            Locale::En,
        );
        assert_eq!(
            author.header(Locale::En),
            "claude-5506523e (commons delegate)"
        );
        assert_eq!(author.id.as_deref(), Some(&*format!("senator::{COMMONS}")));
        assert!(!author.aliased);
        // Not seated, not on the roster of aliases: the short id alone.
        let stranger = conference_author(
            &event(Address::Senator(name("codex-0123abcd-ffff"))),
            &summary,
            None,
            Locale::En,
        );
        assert_eq!(stranger.header(Locale::En), "codex-0123abcd");
    }

    #[test]
    fn a_seat_that_changed_hands_keeps_each_message_with_its_own_author() {
        const NEXT: &str = "codex-9f9f9f9f-0000-0000-0000-000000000000";
        // commons::chair was COMMONS's, who signed off; NEXT holds it now
        // and has taken over the alias.
        let mut handed = seat("commons", Some(NEXT), false);
        handed.signoffs.push(Signoff {
            stance: Stance::Approve,
            by: Address::Senator(name(COMMONS)),
            updated_at: chrono::Utc::now(),
            note: None,
        });
        let summary = summary(vec![handed]);
        let known = aliases(&[("commons", "main", NEXT)]);
        let before = conference_author(
            &event(Address::Senator(name(COMMONS))),
            &summary,
            Some(&known),
            Locale::En,
        );
        let after = conference_author(
            &event(Address::Senator(name(NEXT))),
            &summary,
            Some(&known),
            Locale::En,
        );
        assert_eq!(before.header(Locale::En), "claude-5506523e (commons)");
        assert_eq!(before.id.as_deref(), Some(&*format!("senator::{COMMONS}")));
        assert_eq!(after.header(Locale::En), "commons::main (chair)");
    }

    #[test]
    fn the_speaker_and_carried_words_keep_their_own_byline() {
        let summary = summary(vec![seat("commons", Some(COMMONS), false)]);
        let speaker = event(Address::Speaker);
        let author = conference_author(&speaker, &summary, None, Locale::En);
        assert_eq!(author.label, format::author(&speaker, Locale::En));
        assert_eq!((author.role, author.id, author.tone), (None, None, None));
        let mut for_other = event(Address::Senator(name(COMMONS)));
        for_other.on_behalf_of = Some(Address::Senator(name(SENATE)));
        let author = conference_author(&for_other, &summary, None, Locale::En);
        assert_eq!(author.label, format::author(&for_other, Locale::En));
    }

    #[test]
    fn tone_matches_the_conversation_pages_fnv_fold() {
        // FNV-1a 32 of "commons::main", as `senderTone` computes it.
        let mut hash: u32 = 0x811c_9dc5;
        for byte in b"commons::main" {
            hash ^= u32::from(*byte);
            hash = hash.wrapping_mul(0x0100_0193);
        }
        assert_eq!(u32::from(tone("  Commons::Main ")), hash % 8);
    }
}
