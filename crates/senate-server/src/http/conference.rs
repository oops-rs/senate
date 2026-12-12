//! HTTP + SSE endpoints for `/v1/conferences*`.

use axum::Json;
use axum::extract::rejection::{JsonRejection, PathRejection, QueryRejection};
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response, Sse};
use senate_core::api::{DEFAULT_PAGE, EventsPage, MAX_PAGE, StreamQuery};
use senate_core::conference::{
    AdjournConferenceRequest, ConferenceDetail, ConferenceId, ConferenceList, ConferenceRsvpAction,
    ConferenceSummary, CreateConferenceRequest, PostConferenceEventRequest,
    PostConferenceEventResponse,
};
use senate_core::{Hub, SenatorName, Seq};

use super::{
    ApiFailure, AppState, CallerCommittee, Person, json_body, last_event_id, query,
    reject_cursor_ahead, sse,
};
use crate::hub::ConferenceError;

impl From<ConferenceError> for ApiFailure {
    fn from(error: ConferenceError) -> Self {
        match error {
            ConferenceError::BadRequest(msg) => Self::bad_request(msg),
            ConferenceError::Forbidden(msg) => Self::forbidden(msg),
            ConferenceError::NotFound(msg) => Self::not_found(msg),
            ConferenceError::Conflict(msg) => Self::conflict(msg),
            ConferenceError::Hub(err) => err.into(),
        }
    }
}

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
    if let Some(src) = &caller.0
        && state.hub.is_committee_private(src).await?
    {
        return Err(ApiFailure::forbidden(state.hub.locale().pick(
            "私密委员会不能发起跨委员会会议。",
            "Private committees cannot convene conferences.",
        )));
    }
    let summary = state
        .hub
        .convene_conference(&person.0, json_body(body)?)
        .await?;
    Ok((StatusCode::CREATED, Json(summary)))
}

pub(super) async fn list(
    State(state): State<AppState>,
    person: Person,
) -> Result<Json<ConferenceList>, ApiFailure> {
    Ok(Json(state.hub.list_conferences(&person.0).await?))
}

pub(super) async fn get(
    State(state): State<AppState>,
    person: Person,
    path: Result<Path<String>, PathRejection>,
) -> Result<Json<ConferenceDetail>, ApiFailure> {
    let id = conference_id(path)?;
    Ok(Json(state.hub.get_conference(&person.0, &id).await?))
}

pub(super) async fn signoff(
    State(state): State<AppState>,
    person: Person,
    path: Result<Path<String>, PathRejection>,
    body: Result<Json<senate_core::conference::SignoffRequest>, JsonRejection>,
) -> Result<Json<ConferenceSummary>, ApiFailure> {
    Ok(Json(
        state
            .hub
            .signoff_conference(&person.0, &conference_id(path)?, json_body(body)?)
            .await?,
    ))
}

pub(super) async fn escalate(
    State(state): State<AppState>,
    person: Person,
    path: Result<Path<String>, PathRejection>,
    body: Result<Json<senate_core::conference::EscalateOverdueRequest>, JsonRejection>,
) -> Result<Json<ConferenceSummary>, ApiFailure> {
    Ok(Json(
        state
            .hub
            .escalate_conference(&person.0, &conference_id(path)?, json_body(body)?.from)
            .await?,
    ))
}

pub(super) async fn rsvp(
    State(state): State<AppState>,
    person: Person,
    path: Result<Path<String>, PathRejection>,
    body: Result<Json<ConferenceRsvpAction>, JsonRejection>,
) -> Result<Json<ConferenceSummary>, ApiFailure> {
    let id = conference_id(path)?;
    Ok(Json(
        state
            .hub
            .rsvp_conference(&person.0, &id, json_body(body)?)
            .await?,
    ))
}

pub(super) async fn start(
    State(state): State<AppState>,
    person: Person,
    path: Result<Path<String>, PathRejection>,
) -> Result<Json<ConferenceSummary>, ApiFailure> {
    let id = conference_id(path)?;
    Ok(Json(state.hub.start_conference(&person.0, &id).await?))
}

pub(super) async fn post_event(
    State(state): State<AppState>,
    person: Person,
    path: Result<Path<String>, PathRejection>,
    body: Result<Json<PostConferenceEventRequest>, JsonRejection>,
) -> Result<Json<PostConferenceEventResponse>, ApiFailure> {
    let id = conference_id(path)?;
    Ok(Json(
        state
            .hub
            .post_conference_event(&person.0, &id, json_body(body)?)
            .await?,
    ))
}

#[derive(serde::Deserialize)]
pub(super) struct RoomEventsQuery {
    #[serde(default)]
    after: Seq,
    limit: Option<usize>,
    senator: SenatorName,
}

pub(super) async fn events(
    State(state): State<AppState>,
    person: Person,
    path: Result<Path<String>, PathRejection>,
    params: Result<Query<RoomEventsQuery>, QueryRejection>,
) -> Result<Json<EventsPage>, ApiFailure> {
    let id = conference_id(path)?;
    let params = query(params)?;
    state
        .hub
        .authorize_conference_stream(&person.0, &id, Some(&params.senator))
        .await?;
    let committee = id.as_committee_id();
    let limit = params.limit.unwrap_or(DEFAULT_PAGE).clamp(1, MAX_PAGE);
    let mut events = state.hub.read(&committee, params.after, limit + 1).await?;
    state
        .hub
        .authorize_conference_stream(&person.0, &id, Some(&params.senator))
        .await?;
    if events.is_empty() {
        reject_cursor_ahead(&state, &committee, params.after).await?;
    }
    let has_more = events.len() > limit;
    events.truncate(limit);
    Ok(Json(EventsPage { events, has_more }))
}

pub(super) async fn stream(
    State(state): State<AppState>,
    person: Person,
    path: Result<Path<String>, PathRejection>,
    params: Result<Query<StreamQuery>, QueryRejection>,
    headers: HeaderMap,
) -> Result<Response, ApiFailure> {
    let id = conference_id(path)?;
    let params = query(params)?;
    state
        .hub
        .authorize_conference_stream(&person.0, &id, params.senator.as_ref())
        .await?;
    let stream_id = id.as_committee_id();
    let after = last_event_id(&headers)?.unwrap_or(params.after);
    reject_cursor_ahead(&state, &stream_id, after).await?;
    // Conference seats are independent of committee presence.
    let live = state
        .hub
        .open_stream(&stream_id, None, Some(&person.0))
        .await?;
    let feed = sse::feed(
        state.hub.clone(),
        stream_id,
        live,
        after,
        state.ping_every,
        sse::Access::Conference {
            person: person.0,
            id,
            senator: params.senator,
        },
    );
    let mut response = Sse::new(feed).into_response();
    response
        .headers_mut()
        .insert("x-accel-buffering", HeaderValue::from_static("no"));
    Ok(response)
}

pub(super) async fn adjourn(
    State(state): State<AppState>,
    person: Person,
    path: Result<Path<String>, PathRejection>,
    body: Result<Json<AdjournConferenceRequest>, JsonRejection>,
) -> Result<Json<ConferenceSummary>, ApiFailure> {
    let id = conference_id(path)?;
    Ok(Json(
        state
            .hub
            .adjourn_conference(&person.0, &id, json_body(body)?)
            .await?,
    ))
}
