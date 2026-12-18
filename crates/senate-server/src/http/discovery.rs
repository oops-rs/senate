use axum::Json;
use axum::extract::rejection::QueryRejection;
use axum::extract::{Query, State};
use senate_observe::CardKey;
use serde_json::{Map, Value};
use sins::api::{DirectoryQuery, DirectoryReply, FederationMemoryQuery, FederationMemoryReply};

use super::{ApiFailure, AppState, CallerCommittee, Person, query};

fn card(state: &AppState, key: CardKey) -> Option<Map<String, Value>> {
    state.cards.as_ref()?.card(&key).map(|card| card.value)
}

use crate::ops::discovery::{self, CardKey as Subject};

pub(super) async fn directory(
    State(state): State<AppState>,
    person: Person,
    caller: CallerCommittee,
    params: Result<Query<DirectoryQuery>, QueryRejection>,
) -> Result<Json<DirectoryReply>, ApiFailure> {
    let project = |key| {
        card(
            &state,
            match key {
                Subject::Committee { committee_id } => CardKey::Committee { committee_id },
                Subject::Person { senator_id } => CardKey::Person { senator_id },
                Subject::Seat {
                    committee_id,
                    senator_id,
                } => CardKey::Seat {
                    committee_id,
                    senator_id,
                },
            },
        )
    };
    Ok(Json(
        discovery::directory(state.ops.clone(), person, caller.0, query(params)?, project).await?,
    ))
}
pub(super) async fn memory(
    State(state): State<AppState>,
    person: Person,
    caller: CallerCommittee,
    params: Result<Query<FederationMemoryQuery>, QueryRejection>,
) -> Result<Json<FederationMemoryReply>, ApiFailure> {
    Ok(Json(
        discovery::memory(state.ops, person, caller.0, query(params)?).await?,
    ))
}
