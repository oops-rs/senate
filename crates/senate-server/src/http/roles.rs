//! The roles over HTTP: the chair, the Speaker's desk, secretaries and
//! child Senates. The rules an append follows across a committee's
//! boundary are [`crate::ops`]'s.

use axum::Json;
use axum::extract::rejection::{JsonRejection, PathRejection, QueryRejection};
use axum::extract::{Path, Query, State};
use sins::DocketPage;
use sins::api::{
    ChairInfo, ChildSeats, ChildSenate, RegisterChild, Secretaries, SetChair, SetSecretaries,
};

use super::{ApiFailure, AppState, CallerCommittee, Person, json_body, query};

use crate::ops::roles::DocketQuery;

pub(super) async fn docket(
    State(state): State<AppState>,
    person: Person,
    caller: CallerCommittee,
    path: Result<Path<String>, PathRejection>,
    params: Result<Query<DocketQuery>, QueryRejection>,
) -> Result<Json<DocketPage>, ApiFailure> {
    let value = crate::ops::roles::docket(
        state.ops,
        person,
        caller.0,
        super::decode_path(path),
        query(params).map_err(Into::into),
    )
    .await?;
    Ok(Json(value))
}

pub(super) async fn get_chair(
    State(state): State<AppState>,
    person: Person,
    caller: CallerCommittee,
    path: Result<Path<String>, PathRejection>,
) -> Result<Json<ChairInfo>, ApiFailure> {
    let value =
        crate::ops::roles::get_chair(state.ops, person, caller.0, super::decode_path(path)).await?;
    Ok(Json(value))
}

/// A principal of the Senate sets a committee's chair (the Speaker's
/// office over HTTP is a principal's session too).
pub(super) async fn put_chair(
    State(state): State<AppState>,
    person: Person,
    caller: CallerCommittee,
    path: Result<Path<String>, PathRejection>,
    params: Result<Query<ChairAuthority>, QueryRejection>,
    body: Result<Json<SetChair>, JsonRejection>,
) -> Result<Json<ChairInfo>, ApiFailure> {
    let value = crate::ops::roles::put_chair(
        state.ops,
        person,
        caller.0,
        super::decode_path(path),
        query(params).map_err(Into::into),
        json_body(body).map_err(Into::into),
    )
    .await?;
    Ok(Json(value))
}

use crate::ops::roles::ChairAuthority;

pub(super) async fn secretaries(
    State(state): State<AppState>,
    _person: Person,
) -> Result<Json<Secretaries>, ApiFailure> {
    let value = crate::ops::roles::secretaries(state.ops, _person).await?;
    Ok(Json(value))
}

/// A senator's secretaries are registered by the senator itself, by the
/// principal that runs it, or by the Speaker's office (naming who acts).
pub(super) async fn put_secretaries(
    method: axum::http::Method,
    State(state): State<AppState>,
    person: Person,
    path: Result<Path<String>, PathRejection>,
    body: Result<Json<SetSecretaries>, JsonRejection>,
) -> Result<Json<Secretaries>, ApiFailure> {
    let value = crate::ops::roles::put_secretaries(
        method == axum::http::Method::POST,
        state.ops,
        person,
        super::decode_path(path),
        json_body(body).map_err(Into::into),
    )
    .await?;
    Ok(Json(value))
}

pub(super) async fn children(
    State(state): State<AppState>,
    _person: Person,
) -> Result<Json<Vec<ChildSenate>>, ApiFailure> {
    let value = crate::ops::roles::children(state.ops, _person).await?;
    Ok(Json(value))
}

pub(super) async fn get_child(
    State(state): State<AppState>,
    _person: Person,
    path: Result<Path<String>, PathRejection>,
) -> Result<Json<ChildSenate>, ApiFailure> {
    let value = crate::ops::roles::get_child(state.ops, _person, super::decode_path(path)).await?;
    Ok(Json(value))
}

/// A registered child declares its seats, authenticated as its Speaker:
/// the whole set, replacing the last one, and the child is seen now.
pub(super) async fn put_child_seats(
    State(state): State<AppState>,
    person: Person,
    path: Result<Path<String>, PathRejection>,
    body: Result<Json<ChildSeats>, JsonRejection>,
) -> Result<Json<ChildSenate>, ApiFailure> {
    let value = crate::ops::roles::put_child_seats(
        state.ops,
        person,
        super::decode_path(path),
        json_body(body).map_err(Into::into),
    )
    .await?;
    Ok(Json(value))
}

/// A child Senate registers authenticated as its Speaker: `speaker` is
/// `/<this Senate's path>::senator::<x>`, `x` a principal here and the one
/// who authenticated. A child whose Speaker would be an agent of this
/// Senate is refused: not supported yet.
pub(super) async fn put_child(
    State(state): State<AppState>,
    person: Person,
    path: Result<Path<String>, PathRejection>,
    body: Result<Json<RegisterChild>, JsonRejection>,
) -> Result<Json<ChildSenate>, ApiFailure> {
    let value = crate::ops::roles::put_child(
        state.ops,
        person,
        super::decode_path(path),
        json_body(body).map_err(Into::into),
    )
    .await?;
    Ok(Json(value))
}
