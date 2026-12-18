use axum::Json;
use axum::extract::rejection::{JsonRejection, PathRejection, QueryRejection};
use axum::extract::{Path, Query, State};
use sins::api::{
    CommitteeArchiveInfo, CommitteeSeatInfo, CommitteeSeatPolicyInfo, CommitteeSeatStatus,
    CommitteeVisibilityInfo, ExternalBotSeatInfo, ExternalBotSeatsPage, SetCommitteeArchive,
    SetCommitteeSeat, SetCommitteeSeatPolicy, SetCommitteeVisibility, SetExternalBotSeat,
};

use super::{ApiFailure, AppState, CallerCommittee, Person, json_body, query};

use crate::ops::committee_seat::SeatQuery;

pub(super) async fn get_seat(
    State(state): State<AppState>,
    person: Person,
    caller: CallerCommittee,
    path: Result<Path<String>, PathRejection>,
    params: Result<Query<SeatQuery>, QueryRejection>,
) -> Result<Json<CommitteeSeatStatus>, ApiFailure> {
    let value = crate::ops::committee_seat::get_seat(
        state.ops,
        person,
        caller.0,
        super::decode_path(path),
        query(params).map_err(Into::into),
    )
    .await?;
    Ok(Json(value))
}

pub(super) async fn put_seat(
    State(state): State<AppState>,
    person: Person,
    caller: CallerCommittee,
    path: Result<Path<String>, PathRejection>,
    body: Result<Json<SetCommitteeSeat>, JsonRejection>,
) -> Result<Json<CommitteeSeatInfo>, ApiFailure> {
    let value = crate::ops::committee_seat::put_seat(
        state.ops,
        person,
        caller.0,
        super::decode_path(path),
        json_body(body).map_err(Into::into),
    )
    .await?;
    Ok(Json(value))
}

/// `GET /v1/committees/{committee}/seat-policy`: read the effective seat
/// admission and duplicate-duty policy for `committee`.
pub(super) async fn get_seat_policy(
    State(state): State<AppState>,
    person: Person,
    caller: CallerCommittee,
    path: Result<Path<String>, PathRejection>,
) -> Result<Json<CommitteeSeatPolicyInfo>, ApiFailure> {
    let value = crate::ops::committee_seat::get_seat_policy(
        state.ops,
        person,
        caller.0,
        super::decode_path(path),
    )
    .await?;
    Ok(Json(value))
}

/// `PUT /v1/committees/{committee}/seat-policy`: set or clear (`policy: None`)
/// a committee's runtime seat admission and duplicate-duty policy override.
///
/// Allowed for the Speaker in person or the committee owner (never agents).
pub(super) async fn put_seat_policy(
    State(state): State<AppState>,
    person: Person,
    caller: CallerCommittee,
    path: Result<Path<String>, PathRejection>,
    body: Result<Json<SetCommitteeSeatPolicy>, JsonRejection>,
) -> Result<Json<CommitteeSeatPolicyInfo>, ApiFailure> {
    let value = crate::ops::committee_seat::put_seat_policy(
        state.ops,
        person,
        caller.0,
        super::decode_path(path),
        json_body(body).map_err(Into::into),
    )
    .await?;
    Ok(Json(value))
}

/// `GET /v1/committees/{committee}/bot-seats`: the committee's seated
/// external bots ([`sins::ExternalBotSeat`]).
pub(super) async fn get_bot_seats(
    State(state): State<AppState>,
    person: Person,
    caller: CallerCommittee,
    path: Result<Path<String>, PathRejection>,
) -> Result<Json<ExternalBotSeatsPage>, ApiFailure> {
    let value = crate::ops::committee_seat::get_bot_seats(
        state.ops,
        person,
        caller.0,
        super::decode_path(path),
    )
    .await?;
    Ok(Json(value))
}

/// `PUT /v1/committees/{committee}/bot-seats`: register or unseat an
/// external bot seat. Only a person (never an agent) who may govern the
/// committee; the authenticated person is recorded as the one who answers
/// for it, whatever the body says.
pub(super) async fn put_bot_seat(
    State(state): State<AppState>,
    person: Person,
    caller: CallerCommittee,
    path: Result<Path<String>, PathRejection>,
    body: Result<Json<SetExternalBotSeat>, JsonRejection>,
) -> Result<Json<ExternalBotSeatInfo>, ApiFailure> {
    let value = crate::ops::committee_seat::put_bot_seat(
        state.ops,
        person,
        caller.0,
        super::decode_path(path),
        json_body(body).map_err(Into::into),
    )
    .await?;
    Ok(Json(value))
}

/// Archive or unarchive a committee. Only the Speaker in person: the
/// authenticated person is the Speaker, a person, and no one acts for the
/// office here. (A person's agents hold the person's token too: the
/// machine refuses this request from inside a coding session, which is the
/// rest of the guard.)
pub(super) async fn put_archive(
    State(state): State<AppState>,
    person: Person,
    path: Result<Path<String>, PathRejection>,
    body: Result<Json<SetCommitteeArchive>, JsonRejection>,
) -> Result<Json<CommitteeArchiveInfo>, ApiFailure> {
    let value = crate::ops::committee_seat::put_archive(
        state.ops,
        person,
        super::decode_path(path),
        json_body(body).map_err(Into::into),
    )
    .await?;
    Ok(Json(value))
}

/// `GET /v1/committees/{committee}/visibility`: read public vs private state.
/// Allowed for allowlisted members, the privacy owner, or the Speaker in person;
/// unauthorized callers receive 404 (anti-enumeration).
pub(super) async fn get_visibility(
    State(state): State<AppState>,
    person: Person,
    caller: CallerCommittee,
    path: Result<Path<String>, PathRejection>,
) -> Result<Json<CommitteeVisibilityInfo>, ApiFailure> {
    let value = crate::ops::committee_seat::get_visibility(
        state.ops,
        person,
        caller.0,
        super::decode_path(path),
    )
    .await?;
    Ok(Json(value))
}

/// `PUT /v1/committees/{committee}/visibility`: set public vs private state
/// and allowlisted members.
///
/// Rules:
/// - Agents (any caller carrying `X-Senate-Caller-Committee` or non-person
///   principal) are always refused.
/// - Opening a brand-new committee as private: any person may do so (becomes owner).
/// - Privatizing an existing public committee: Speaker in person only.
/// - Editing members of, or un-privatizing, a private committee: owner or Speaker in person.
pub(super) async fn put_visibility(
    State(state): State<AppState>,
    person: Person,
    caller: CallerCommittee,
    path: Result<Path<String>, PathRejection>,
    body: Result<Json<SetCommitteeVisibility>, JsonRejection>,
) -> Result<Json<CommitteeVisibilityInfo>, ApiFailure> {
    let value = crate::ops::committee_seat::put_visibility(
        state.ops,
        person,
        caller.0,
        super::decode_path(path),
        json_body(body).map_err(Into::into),
    )
    .await?;
    Ok(Json(value))
}
