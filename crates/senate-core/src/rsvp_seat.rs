//! Which invited seat an RSVP without a `target` is for.
//!
//! SINS answers an untargeted RSVP with the first seat the *person* can
//! reach. One person may run several sessions that each hold a different
//! seat (two committees' chairs), so that choice can seat one session in
//! another session's seat. Senate's own clients and routes call
//! [`resolve_rsvp_seat`] first and send SINS the explicit target it picks,
//! or refuse with the candidates.

use std::fmt;

use sins::conference::{InvitedSeat, SeatStatus};
use sins::{Address, CommitteeId, Locator, SenatorName};

/// Why an untargeted RSVP names no single seat.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UnresolvedSeat {
    /// No invited seat is the actor's by role, nor sat in or delegated by it.
    /// `invited` lists every seat of the conference.
    NoSeat {
        actor: SenatorName,
        invited: Vec<Locator>,
    },
    /// More than one seat fits the actor equally.
    Ambiguous {
        actor: SenatorName,
        candidates: Vec<Locator>,
    },
}

impl UnresolvedSeat {
    /// The targets the caller can name instead.
    pub fn candidates(&self) -> &[Locator] {
        match self {
            Self::NoSeat { invited, .. } => invited,
            Self::Ambiguous { candidates, .. } => candidates,
        }
    }
}

fn joined(targets: &[Locator]) -> String {
    targets
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(", ")
}

impl fmt::Display for UnresolvedSeat {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoSeat { actor, invited } => write!(
                f,
                "senator::{actor} holds none of this conference's invited seats; \
                 RSVP with an explicit target (invited: {})",
                joined(invited)
            ),
            Self::Ambiguous { actor, candidates } => write!(
                f,
                "several invited seats fit senator::{actor}; \
                 RSVP with an explicit target (one of: {})",
                joined(candidates)
            ),
        }
    }
}

impl std::error::Error for UnresolvedSeat {}

/// Who holds `seat` by role, as SINS resolves it: the chair of the seat's
/// committee for a chair seat, the named senator for a senator seat.
fn holder(
    seat: &InvitedSeat,
    chair_of: &impl Fn(&CommitteeId) -> Option<SenatorName>,
) -> Option<SenatorName> {
    match seat.target.address() {
        Address::Chair => seat.committee.as_ref().and_then(chair_of),
        Address::Senator(senator) => Some(senator.clone()),
        _ => None,
    }
}

/// The one invited seat an untargeted RSVP by `actor` is for.
///
/// 1. Seats `actor` holds by role. When there are several, those on
///    `own_committee` (the calling session's committee) win.
/// 2. Only when it holds none by role: the seat it already sits in or
///    delegated.
///
/// Exactly one seat resolves; none or several is refused, with the targets
/// to choose from. `chair_of` gives a committee's current chair; an unknown
/// chair only ever narrows the choice, never widens it.
pub fn resolve_rsvp_seat(
    seats: &[InvitedSeat],
    actor: &SenatorName,
    own_committee: Option<&CommitteeId>,
    chair_of: impl Fn(&CommitteeId) -> Option<SenatorName>,
) -> Result<Locator, UnresolvedSeat> {
    let me = Address::senator(actor);
    let mut tier: Vec<&InvitedSeat> = seats
        .iter()
        .filter(|seat| holder(seat, &chair_of).as_ref() == Some(actor))
        .collect();
    if tier.len() > 1
        && let Some(own) = own_committee
    {
        let own_seats: Vec<_> = tier
            .iter()
            .copied()
            .filter(|seat| seat.committee.as_ref() == Some(own))
            .collect();
        if !own_seats.is_empty() {
            tier = own_seats;
        }
    }
    if tier.is_empty() {
        tier = seats
            .iter()
            .filter(|seat| match &seat.status {
                SeatStatus::Seated {
                    participant,
                    delegated_by,
                    ..
                } => participant == &me || delegated_by.as_ref() == Some(&me),
                _ => false,
            })
            .collect();
    }
    match tier.as_slice() {
        [one] => Ok(one.target.clone()),
        [] => Err(UnresolvedSeat::NoSeat {
            actor: actor.clone(),
            invited: seats.iter().map(|seat| seat.target.clone()).collect(),
        }),
        many => Err(UnresolvedSeat::Ambiguous {
            actor: actor.clone(),
            candidates: many.iter().map(|seat| seat.target.clone()).collect(),
        }),
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    fn committee(raw: &str) -> CommitteeId {
        CommitteeId::new(raw).unwrap()
    }

    fn senator(raw: &str) -> SenatorName {
        raw.parse().unwrap()
    }

    fn chair_seat(c: &str, status: SeatStatus) -> InvitedSeat {
        InvitedSeat {
            target: Locator::on(committee(c), Address::Chair),
            committee: Some(committee(c)),
            status,
            signoffs: vec![],
        }
    }

    fn seated(who: &str) -> SeatStatus {
        SeatStatus::Seated {
            participant: Address::senator(&senator(who)),
            delegated_by: None,
            ephemeral: false,
        }
    }

    fn chairs(c: &CommitteeId) -> Option<SenatorName> {
        match c.as_str() {
            "senate" => Some(senator("chair-s")),
            "commons" => Some(senator("chair-c")),
            _ => None,
        }
    }

    /// The observed order: the senate chair sits first, then the commons
    /// chair answers without a target. It gets its own seat, not the first
    /// one its person can reach.
    #[test]
    fn untargeted_rsvp_after_another_session_sat_resolves_its_own_seat() {
        let seats = [
            chair_seat("senate", seated("chair-s")),
            chair_seat("commons", SeatStatus::Pending),
        ];
        let got = resolve_rsvp_seat(
            &seats,
            &senator("chair-c"),
            Some(&committee("commons")),
            chairs,
        );
        assert_eq!(
            got.unwrap(),
            Locator::on(committee("commons"), Address::Chair)
        );
    }

    #[test]
    fn several_role_seats_prefer_the_sessions_committee_then_refuse() {
        let both = |c: &CommitteeId| match c.as_str() {
            "senate" | "commons" => Some(senator("wendell")),
            _ => None,
        };
        let seats = [
            chair_seat("senate", SeatStatus::Pending),
            chair_seat("commons", SeatStatus::Pending),
        ];
        assert_eq!(
            resolve_rsvp_seat(
                &seats,
                &senator("wendell"),
                Some(&committee("commons")),
                both
            )
            .unwrap(),
            Locator::on(committee("commons"), Address::Chair)
        );
        let refused = resolve_rsvp_seat(&seats, &senator("wendell"), None, both).unwrap_err();
        assert!(matches!(refused, UnresolvedSeat::Ambiguous { .. }));
        assert_eq!(refused.candidates().len(), 2);
        let text = refused.to_string();
        assert!(
            text.contains("senate::chair") && text.contains("commons::chair"),
            "{text}"
        );
    }

    #[test]
    fn a_session_without_a_seat_is_refused_with_every_invited_target() {
        let seats = [
            chair_seat("senate", SeatStatus::Pending),
            chair_seat("commons", SeatStatus::Pending),
        ];
        let refused = resolve_rsvp_seat(
            &seats,
            &senator("member"),
            Some(&committee("senate")),
            chairs,
        )
        .unwrap_err();
        assert!(matches!(refused, UnresolvedSeat::NoSeat { .. }));
        assert_eq!(refused.candidates().len(), 2);
    }

    #[test]
    fn a_delegate_without_a_role_seat_resolves_the_seat_it_sits_in() {
        let seats = [
            chair_seat("senate", seated("chair-s")),
            chair_seat(
                "commons",
                SeatStatus::Seated {
                    participant: Address::senator(&senator("delegate")),
                    delegated_by: Some(Address::senator(&senator("chair-c"))),
                    ephemeral: true,
                },
            ),
        ];
        assert_eq!(
            resolve_rsvp_seat(&seats, &senator("delegate"), None, chairs).unwrap(),
            Locator::on(committee("commons"), Address::Chair)
        );
    }

    /// A role seat wins over a seat the session wrongly sits in, so a chair
    /// can reclaim its own seat without naming it.
    #[test]
    fn a_role_seat_wins_over_a_seat_sat_in_by_mistake() {
        let seats = [
            chair_seat("senate", seated("chair-c")),
            chair_seat("commons", SeatStatus::Pending),
        ];
        assert_eq!(
            resolve_rsvp_seat(
                &seats,
                &senator("chair-s"),
                Some(&committee("senate")),
                chairs
            )
            .unwrap(),
            Locator::on(committee("senate"), Address::Chair)
        );
    }

    #[test]
    fn an_unknown_chair_never_makes_a_seat_fit() {
        let seats = [chair_seat("senate", SeatStatus::Pending)];
        let refused = resolve_rsvp_seat(&seats, &senator("chair-s"), None, |_| None).unwrap_err();
        assert!(matches!(refused, UnresolvedSeat::NoSeat { .. }));
    }
}
