use super::{ApiFailure, AppState, CallerCommittee, Person};
use axum::{
    Json,
    extract::{Path, State},
};
use sins::{
    CommitteeId,
    joint::{JointDissolve, JointInfo, JointMandate},
};

pub(super) async fn list(
    State(state): State<AppState>,
    person: Person,
    caller: CallerCommittee,
) -> Result<Json<Vec<JointInfo>>, ApiFailure> {
    let value = crate::ops::mandates::list(state.ops, person, caller.0).await?;
    Ok(Json(value))
}

pub(super) async fn open(
    State(state): State<AppState>,
    person: Person,
    Json(mandate): Json<JointMandate>,
) -> Result<Json<JointInfo>, ApiFailure> {
    let value = crate::ops::mandates::open(state.ops, person, mandate).await?;
    Ok(Json(value))
}

pub(super) async fn dissolve(
    State(state): State<AppState>,
    person: Person,
    Path(name): Path<CommitteeId>,
    body: Option<Json<JointDissolve>>,
) -> Result<Json<JointInfo>, ApiFailure> {
    let value =
        crate::ops::mandates::dissolve(state.ops, person, name, body.map(|Json(b)| b)).await?;
    Ok(Json(value))
}
