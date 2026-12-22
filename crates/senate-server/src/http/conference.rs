//! HTTP + SSE endpoints for `/v1/conferences*`.

use axum::Json;
use axum::extract::rejection::{JsonRejection, PathRejection, QueryRejection};
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use sins::api::{EventsPage, StreamQuery};
use sins::conference::{
    AdjournConferenceRequest, ConferenceDetail, ConferenceId, ConferenceList, ConferenceRsvpAction,
    ConferenceSummary, CreateConferenceRequest, PostConferenceEventRequest,
    PostConferenceEventResponse,
};

use super::{
    ApiFailure, AppState, CallerCommittee, Person, json_body, last_event_id, query, sse_response,
};

fn conference_id(path: Result<Path<String>, PathRejection>) -> Result<ConferenceId, ApiFailure> {
    let Path(raw) = path.map_err(|e| ApiFailure::bad_request(e.body_text()))?;
    ConferenceId::new(raw).map_err(|e| ApiFailure::bad_request(e.to_string()))
}

pub(super) async fn create(
    State(state): State<AppState>,
    person: Person,
    caller: CallerCommittee,
    body: Result<Json<CreateConferenceRequest>, JsonRejection>,
) -> Result<(StatusCode, Json<ConferenceSummary>), ApiFailure> {
    let value = crate::ops::conference::create(
        state.ops,
        person,
        caller.0,
        json_body(body).map_err(Into::into),
    )
    .await?;
    Ok((StatusCode::CREATED, Json(value)))
}

pub(super) async fn create_by_key(
    State(state): State<AppState>,
    person: Person,
    caller: CallerCommittee,
    key: Result<Path<String>, PathRejection>,
    body: Result<Json<CreateConferenceRequest>, JsonRejection>,
) -> Result<(StatusCode, Json<sins::conference::KeyedConference>), ApiFailure> {
    use sins::conference::{ConferenceCreateKey, KeyedOutcome};
    let key = ConferenceCreateKey::new(super::decode_path(key)?)
        .map_err(|e| ApiFailure::bad_request(e.to_string()))?;
    let reply =
        crate::ops::conference::create_by_key(state.ops, person, caller.0, key, json_body(body)?)
            .await?;
    let status = match reply.outcome {
        KeyedOutcome::Created => StatusCode::CREATED,
        _ => StatusCode::OK,
    };
    Ok((status, Json(reply)))
}

pub(super) async fn list(
    State(state): State<AppState>,
    person: Person,
) -> Result<Json<ConferenceList>, ApiFailure> {
    let value = crate::ops::conference::list(state.ops, person).await?;
    Ok(Json(value))
}

pub(super) async fn get(
    State(state): State<AppState>,
    person: Person,
    path: Result<Path<String>, PathRejection>,
) -> Result<Json<ConferenceDetail>, ApiFailure> {
    let value = crate::ops::conference::get(state.ops, person, super::decode_path(path)).await?;
    Ok(Json(value))
}

pub(super) async fn signoff(
    State(state): State<AppState>,
    person: Person,
    path: Result<Path<String>, PathRejection>,
    body: Result<Json<sins::conference::SignoffRequest>, JsonRejection>,
) -> Result<Json<ConferenceSummary>, ApiFailure> {
    let value = crate::ops::conference::signoff(
        state.ops,
        person,
        super::decode_path(path),
        json_body(body).map_err(Into::into),
    )
    .await?;
    Ok(Json(value))
}

pub(super) async fn escalate(
    State(state): State<AppState>,
    person: Person,
    path: Result<Path<String>, PathRejection>,
    body: Result<Json<sins::conference::EscalateOverdueRequest>, JsonRejection>,
) -> Result<Json<ConferenceSummary>, ApiFailure> {
    let value = crate::ops::conference::escalate(
        state.ops,
        person,
        super::decode_path(path),
        json_body(body).map_err(Into::into),
    )
    .await?;
    Ok(Json(value))
}

pub(super) async fn rsvp(
    State(state): State<AppState>,
    person: Person,
    path: Result<Path<String>, PathRejection>,
    body: Result<Json<ConferenceRsvpAction>, JsonRejection>,
) -> Result<Json<ConferenceSummary>, ApiFailure> {
    let value = crate::ops::conference::rsvp(
        state.ops,
        person,
        super::decode_path(path),
        json_body(body).map_err(Into::into),
    )
    .await?;
    Ok(Json(value))
}

pub(super) async fn start(
    State(state): State<AppState>,
    person: Person,
    path: Result<Path<String>, PathRejection>,
) -> Result<Json<ConferenceSummary>, ApiFailure> {
    let value = crate::ops::conference::start(state.ops, person, super::decode_path(path)).await?;
    Ok(Json(value))
}

pub(super) async fn post_event(
    State(state): State<AppState>,
    person: Person,
    path: Result<Path<String>, PathRejection>,
    body: Result<Json<PostConferenceEventRequest>, JsonRejection>,
) -> Result<Json<PostConferenceEventResponse>, ApiFailure> {
    let value = crate::ops::conference::post_event(
        state.ops,
        person,
        super::decode_path(path),
        json_body(body).map_err(Into::into),
    )
    .await?;
    Ok(Json(value))
}

use crate::ops::conference::RoomEventsQuery;

pub(super) async fn events(
    State(state): State<AppState>,
    person: Person,
    path: Result<Path<String>, PathRejection>,
    params: Result<Query<RoomEventsQuery>, QueryRejection>,
) -> Result<Json<EventsPage>, ApiFailure> {
    let value = crate::ops::conference::events(
        state.ops,
        person,
        super::decode_path(path),
        query(params).map_err(Into::into),
    )
    .await?;
    Ok(Json(value))
}

pub(super) async fn stream(
    State(state): State<AppState>,
    person: Person,
    path: Result<Path<String>, PathRejection>,
    params: Result<Query<StreamQuery>, QueryRejection>,
    headers: HeaderMap,
) -> Result<Response, ApiFailure> {
    let feed = crate::ops::conference::stream(
        state.ops,
        conference_id(path)?,
        person,
        query(params)?,
        last_event_id(&headers).map_err(Into::into),
    )
    .await?;
    Ok(sse_response(feed))
}

pub(super) async fn adjourn(
    State(state): State<AppState>,
    person: Person,
    path: Result<Path<String>, PathRejection>,
    body: Result<Json<AdjournConferenceRequest>, JsonRejection>,
) -> Result<Json<ConferenceSummary>, ApiFailure> {
    let value = crate::ops::conference::adjourn(
        state.ops,
        person,
        super::decode_path(path),
        json_body(body).map_err(Into::into),
    )
    .await?;
    Ok(Json(value))
}
