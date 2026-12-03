//! A seat's duty derived from an Agent Card, for when none is given.

use senate_core::duty::{MAX_DUTY_CHARS, normalize};

use crate::protocol::AgentCard;

/// The most skill names listed after the description.
const MAX_SKILLS: usize = 6;

/// One line saying what the agent does: the card's description, then its
/// skills by name (`Skills: route planning, traffic.`), folded to one line
/// and cut to [`MAX_DUTY_CHARS`] on a character boundary (an ellipsis marks
/// the cut). The card's name stands in when it says nothing else; `None`
/// when it has no name either.
pub fn from_card(card: &AgentCard) -> Option<String> {
    let description = normalize(&card.description);
    let skills: Vec<String> = card
        .skills
        .iter()
        .map(|s| normalize(if s.name.is_empty() { &s.id } else { &s.name }))
        .filter(|s| !s.is_empty())
        .take(MAX_SKILLS)
        .collect();
    let mut duty = description;
    if !skills.is_empty() {
        if !duty.is_empty() {
            if !duty.ends_with(['.', '!', '?']) {
                duty.push('.');
            }
            duty.push(' ');
        }
        duty.push_str("Skills: ");
        duty.push_str(&skills.join(", "));
        duty.push('.');
    }
    if duty.is_empty() {
        duty = normalize(&card.name);
    }
    (!duty.is_empty()).then(|| truncate(&duty, MAX_DUTY_CHARS))
}

/// `text` cut to at most `max` characters, with `…` as the last one when
/// it was cut.
pub fn truncate(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_owned();
    }
    let mut cut: String = text.chars().take(max.saturating_sub(1)).collect();
    cut.truncate(cut.trim_end().len());
    cut.push('…');
    cut
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::AgentSkill;

    fn skill(name: &str) -> AgentSkill {
        AgentSkill {
            id: name.to_lowercase(),
            name: name.into(),
            ..AgentSkill::default()
        }
    }

    #[test]
    fn description_then_skills_on_one_line() {
        let card = AgentCard {
            name: "Geo".into(),
            description: "Plans routes\n  and reads traffic".into(),
            skills: vec![skill("Route planning"), skill("Traffic")],
            ..AgentCard::default()
        };
        assert_eq!(
            from_card(&card).unwrap(),
            "Plans routes and reads traffic. Skills: Route planning, Traffic."
        );
    }

    #[test]
    fn the_name_stands_in_and_nothing_gives_none() {
        let named = AgentCard {
            name: "Geo".into(),
            ..AgentCard::default()
        };
        assert_eq!(from_card(&named).unwrap(), "Geo");
        assert_eq!(from_card(&AgentCard::default()), None);
    }

    #[test]
    fn a_long_card_is_cut_to_the_duty_limit() {
        let card = AgentCard {
            name: "Wordy".into(),
            description: "é".repeat(MAX_DUTY_CHARS * 2),
            skills: (0..20).map(|i| skill(&format!("s{i}"))).collect(),
            ..AgentCard::default()
        };
        let duty = from_card(&card).unwrap();
        assert_eq!(duty.chars().count(), MAX_DUTY_CHARS);
        assert!(duty.ends_with('…'));
        let payload = senate_core::DutyPayload {
            senator: "a2a-wordy".parse().unwrap(),
            duty,
        };
        payload.check().unwrap();
    }
}
