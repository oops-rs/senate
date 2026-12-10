use std::collections::BTreeSet;

use axum::Json;
use axum::extract::rejection::QueryRejection;
use axum::extract::{Query, State};
use senate_core::api::{
    DEFAULT_SEARCH, DirectoryCommittee, DirectoryMember, DirectoryPresence, DirectoryQuery,
    DirectoryReply, DirectoryRole, FederationMemoryQuery, FederationMemoryReply, FederationPoint,
    MAX_SEARCH, MemorySource,
};
use senate_core::{Address, CommitteeId, Hub, PresenceState, SenatorName};
use senate_observe::CardKey;
use serde_json::{Map, Value};

use super::{ApiFailure, AppState, Person, query};

fn card(state: &AppState, key: CardKey) -> Option<Map<String, Value>> {
    state.cards.as_ref()?.card(&key).map(|card| card.value)
}

fn contains(text: &str, term: &str) -> bool {
    text.to_lowercase().contains(term)
}

fn card_matches(card: &Option<Map<String, Value>>, term: &str) -> bool {
    card.as_ref()
        .is_some_and(|c| contains(&serde_json::json!(c).to_string(), term))
}

pub(super) async fn directory(
    State(state): State<AppState>,
    person: Person,
    params: Result<Query<DirectoryQuery>, QueryRejection>,
) -> Result<Json<DirectoryReply>, ApiFailure> {
    let params = query(params)?;
    let term = params
        .query
        .as_deref()
        .unwrap_or_default()
        .trim()
        .to_lowercase();
    let hub = &state.hub;
    let (open, archived) = hub.committees_by_archive().await?;
    let roster = hub.roster_now();
    let in_scope = |id: &CommitteeId| {
        roster.can_read_committee(&person.0, id)
            && params.committee.as_ref().is_none_or(|c| c == id)
    };
    let secretaries: BTreeSet<&SenatorName> = roster.secretaries().values().flatten().collect();
    let aliases = hub.aliases().await;
    let mut committees = Vec::new();
    for id in open.into_iter().filter(&in_scope) {
        let chair = hub.chair(&id).await?.chair;
        let page = hub.presence(&id).await?;
        let mut seated: BTreeSet<_> = hub
            .agents_with_presence(&id, &page, &roster)
            .into_iter()
            .collect();
        seated.extend(chair.iter().cloned());
        let committee_card = card(
            &state,
            CardKey::Committee {
                committee_id: id.clone(),
            },
        );
        let whole =
            term.is_empty() || contains(id.as_str(), &term) || card_matches(&committee_card, &term);
        let mut active_members = 0;
        let mut members = Vec::new();
        for senator in seated {
            let observed = page.agents.iter().find(|p| p.agent == senator);
            let presence = match observed {
                Some(p) if p.paused => DirectoryPresence::Idle,
                Some(p) if p.state == PresenceState::Online => DirectoryPresence::Online,
                Some(p) if p.state == PresenceState::Disconnected => {
                    DirectoryPresence::Disconnected
                }
                _ => DirectoryPresence::Absent,
            };
            if matches!(
                presence,
                DirectoryPresence::Online | DirectoryPresence::Idle
            ) {
                active_members += 1;
            }
            let role = if chair.as_ref() == Some(&senator) {
                DirectoryRole::Chair
            } else if secretaries.contains(&senator) {
                DirectoryRole::Secretary
            } else {
                DirectoryRole::Member
            };
            let key = if roster.is_person(&senator) {
                CardKey::Person {
                    senator_id: senator.clone(),
                }
            } else {
                CardKey::Seat {
                    committee_id: id.clone(),
                    senator_id: senator.clone(),
                }
            };
            let member = DirectoryMember {
                hosted: observed.and_then(|p| p.hosted),
                address: Address::senator(&senator),
                alias: aliases.alias_of(&id, &senator).cloned(),
                display_name: roster
                    .principal(senator.name())
                    .and_then(senate_core::Principal::display_name)
                    .map(str::to_owned),
                role,
                duty: page.duties.get(&senator).cloned(),
                card: card(&state, key),
                presence,
            };
            if whole
                || contains(&member.address.to_string(), &term)
                || member
                    .alias
                    .as_ref()
                    .is_some_and(|a| contains(a.as_str(), &term))
                || member
                    .display_name
                    .as_deref()
                    .is_some_and(|n| contains(n, &term))
                || member.duty.as_deref().is_some_and(|d| contains(d, &term))
                || card_matches(&member.card, &term)
            {
                members.push(member);
            }
        }
        if whole || !members.is_empty() {
            let last_activity = hub.get(&id, page.head).await?.map(|event| event.ts);
            committees.push(DirectoryCommittee {
                id,
                chair,
                card: committee_card,
                active_members,
                head: page.head,
                last_activity,
                members,
            });
        }
    }
    let mut children = hub.children();
    children.retain_mut(|child| {
        let named = contains(child.name.as_str(), &term) || contains(child.speaker.as_str(), &term);
        child.seats.retain(|s| {
            in_scope(&s.committee)
                && !archived.contains(&s.committee)
                && (named
                    || contains(s.committee.as_str(), &term)
                    || contains(s.senator.as_str(), &term)
                    || s.alias
                        .as_ref()
                        .is_some_and(|a| contains(a.as_str(), &term))
                    || s.duty.as_deref().is_some_and(|d| contains(d, &term)))
        });
        (params.committee.is_none() && named) || !child.seats.is_empty()
    });
    let parent = hub
        .parent()
        .filter(|p| params.committee.is_none() && contains(&p.to_string(), &term));
    Ok(Json(DirectoryReply {
        senate: hub.senate_name().clone(),
        committees,
        parent,
        children,
    }))
}

pub(super) async fn memory(
    State(state): State<AppState>,
    person: Person,
    params: Result<Query<FederationMemoryQuery>, QueryRejection>,
) -> Result<Json<FederationMemoryReply>, ApiFailure> {
    let params = query(params)?;
    let subset = params
        .committees
        .as_deref()
        .map(|csv| {
            csv.split(',')
                .map(|id| {
                    CommitteeId::new(id.trim()).map_err(|e| ApiFailure::bad_request(e.to_string()))
                })
                .collect::<Result<BTreeSet<_>, _>>()
        })
        .transpose()?;
    let limit = params.limit.unwrap_or(DEFAULT_SEARCH).clamp(1, MAX_SEARCH);
    let terms = senate_core::memory::terms(&params.q).into_iter().collect();
    let mut ranked = Vec::new();
    let roster = state.hub.roster_now();
    for committee in state.hub.committees_by_archive().await?.0 {
        if !roster.can_read_committee(&person.0, &committee) {
            continue;
        }
        if subset.as_ref().is_some_and(|ids| !ids.contains(&committee)) {
            continue;
        }
        for (score, hit) in state
            .hub
            .ranked_memory(&committee, &terms, limit, params.all)
            .await?
        {
            ranked.push((score, committee.clone(), hit));
        }
        ranked.sort_unstable_by(|(a, ca, x), (b, cb, y)| {
            b.cmp(a)
                .then_with(|| y.point.ts.cmp(&x.point.ts))
                .then_with(|| ca.cmp(cb))
                .then_with(|| y.point.seq.cmp(&x.point.seq))
        });
        ranked.truncate(limit);
    }
    let mut points = Vec::with_capacity(ranked.len());
    for (_, committee, hit) in ranked {
        let p = hit.point;
        let mut sources = Vec::with_capacity(p.refs.len());
        for seq in p.refs {
            let event = state.hub.get(&committee, seq).await?;
            let thread = event.as_ref().and_then(|e| {
                e.thread.or_else(|| {
                    matches!(
                        e.kind,
                        senate_core::Kind::Question | senate_core::Kind::Request
                    )
                    .then_some(seq)
                })
            });
            let commit = event.and_then(|e| {
                e.refs.as_ref().and_then(|r| r.commit.clone()).or_else(|| {
                    senate_core::CheckpointPayload::of(&e).map(|checkpoint| checkpoint.commit)
                })
            });
            sources.push(MemorySource {
                seq,
                thread,
                commit,
            });
        }
        points.push(FederationPoint {
            committee,
            seq: p.seq,
            ts: p.ts,
            text: p.text,
            sources,
            retired: hit.retired,
        });
    }
    Ok(Json(FederationMemoryReply { points }))
}
