//! Proposals and agendas over HTTP (see `sins::api::governance`).

use axum::Json;
use axum::extract::rejection::{JsonRejection, PathRejection, QueryRejection};
use axum::extract::{Path, Query, State};
use sins::AgendaRecord;
use sins::api::{
    AgendasPage, ProposalDetail, ProposalsPage, ProposalsQuery, PutAgendaRequest,
    ResolveProposalRequest, ResolveProposalResponse,
};

use super::{ApiFailure, AppState, CallerCommittee, Person, json_body, query};

pub(super) async fn list(
    State(state): State<AppState>,
    person: Person,
    caller: CallerCommittee,
    path: Result<Path<String>, PathRejection>,
    params: Result<Query<ProposalsQuery>, QueryRejection>,
) -> Result<Json<ProposalsPage>, ApiFailure> {
    let value = crate::ops::decisions::list(
        state.ops,
        person,
        caller.0,
        super::decode_path(path),
        query(params).map_err(Into::into),
    )
    .await?;
    Ok(Json(value))
}

pub(super) async fn get(
    State(state): State<AppState>,
    person: Person,
    caller: CallerCommittee,
    path: Result<Path<(String, String)>, PathRejection>,
) -> Result<Json<ProposalDetail>, ApiFailure> {
    let value =
        crate::ops::decisions::get(state.ops, person, caller.0, super::decode_path(path)).await?;
    Ok(Json(value))
}

/// Approve or reject one revision, as the person calling: the same
/// resolution as every other surface (`resolve_governance`),
/// its refusals answered 400, 403, 404 or 409.
///
/// `resolve_governance`: crate::hub::ServerHub
pub(super) async fn resolve(
    State(state): State<AppState>,
    person: Person,
    caller: CallerCommittee,
    path: Result<Path<(String, String)>, PathRejection>,
    body: Result<Json<ResolveProposalRequest>, JsonRejection>,
) -> Result<Json<ResolveProposalResponse>, ApiFailure> {
    let value = crate::ops::decisions::resolve(
        state.ops,
        person,
        caller.0,
        super::decode_path(path),
        json_body(body).map_err(Into::into),
    )
    .await?;
    Ok(Json(value))
}

pub(super) async fn agendas(
    State(state): State<AppState>,
    person: Person,
    caller: CallerCommittee,
    path: Result<Path<String>, PathRejection>,
) -> Result<Json<AgendasPage>, ApiFailure> {
    let value =
        crate::ops::decisions::agendas(state.ops, person, caller.0, super::decode_path(path))
            .await?;
    Ok(Json(value))
}

/// Set an agenda directly: a person who governs the committee (on
/// `office`, a Senate owner).
pub(super) async fn put_agenda(
    State(state): State<AppState>,
    person: Person,
    caller: CallerCommittee,
    path: Result<Path<(String, String)>, PathRejection>,
    body: Result<Json<PutAgendaRequest>, JsonRejection>,
) -> Result<Json<AgendaRecord>, ApiFailure> {
    let value = crate::ops::decisions::put_agenda(
        state.ops,
        person,
        caller.0,
        super::decode_path(path),
        json_body(body).map_err(Into::into),
    )
    .await?;
    Ok(Json(value))
}
