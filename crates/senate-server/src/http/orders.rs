//! Standing orders over HTTP (see `sins::api::governance`): the
//! orders and their runs for people, and the vendor-neutral intake
//! protocol for outside systems, which takes only an `so1.` capability
//! token.

use axum::Json;
use axum::extract::rejection::{JsonRejection, PathRejection};
use axum::extract::{Path, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use sins::api::{
    ClaimOrderRunRequest, ClaimOrderRunResponse, CompleteOrderRunRequest, CompleteOrderRunResponse,
    OrderIntakePayload, OrderTokenAdmin, OrderTokenResponse, OrdersPage, PendingMattersPage,
    PutOrderStateRequest, RunOrderRequest, RunOrderResponse,
};
use sins::standing_order::ORDER_TOKEN_PREFIX;
use sins::{CommitteeId, Name, StandingOrderRecord};

use super::{ApiFailure, AppState, CallerCommittee, Person, bearer_token, committee_id, json_body};
use sins::engine::host::OrderError;

/// An [`OrderError`] as a response, with `Retry-After` on 429.
fn failure(error: OrderError) -> Response {
    let retry = match &error {
        OrderError::TooMany(_, secs) => Some(*secs),
        _ => None,
    };
    let mut response = ApiFailure::from(crate::ApiFailure::from(error)).into_response();
    if let Some(secs) = retry
        && let Ok(value) = HeaderValue::from_str(&secs.to_string())
    {
        response.headers_mut().insert(header::RETRY_AFTER, value);
    }
    response
}

fn order_path(
    path: Result<Path<(String, String)>, PathRejection>,
) -> Result<(CommitteeId, Name), ApiFailure> {
    let Path((committee, name)) = path.map_err(|e| ApiFailure::bad_request(e.body_text()))?;
    Ok((
        committee_id(&committee)?,
        Name::new(name).map_err(|e| ApiFailure::bad_request(e.to_string()))?,
    ))
}

pub(super) async fn list(
    State(state): State<AppState>,
    person: Person,
    caller: CallerCommittee,
    path: Result<Path<String>, PathRejection>,
) -> Result<Json<OrdersPage>, ApiFailure> {
    let value =
        crate::ops::orders::list(state.ops, person, caller.0, super::decode_path(path)).await?;
    Ok(Json(value))
}

pub(super) async fn run(
    State(state): State<AppState>,
    person: Person,
    caller: CallerCommittee,
    path: Result<Path<(String, String)>, PathRejection>,
    body: Result<Json<RunOrderRequest>, JsonRejection>,
) -> Result<Json<RunOrderResponse>, ApiFailure> {
    let value = crate::ops::orders::run(
        state.ops,
        person,
        caller.0,
        super::decode_path(path),
        json_body(body).map_err(Into::into),
    )
    .await?;
    Ok(Json(value))
}

/// Pause, resume or revoke: a note carrying the order's record with its
/// new state (same revision), by a person who governs the committee.
pub(super) async fn put_state(
    State(state): State<AppState>,
    person: Person,
    caller: CallerCommittee,
    path: Result<Path<(String, String)>, PathRejection>,
    body: Result<Json<PutOrderStateRequest>, JsonRejection>,
) -> Result<Json<StandingOrderRecord>, ApiFailure> {
    let value = crate::ops::orders::put_state(
        state.ops,
        person,
        caller.0,
        super::decode_path(path),
        json_body(body).map_err(Into::into),
    )
    .await?;
    Ok(Json(value))
}

pub(super) async fn matters(
    State(state): State<AppState>,
    person: Person,
    caller: CallerCommittee,
    path: Result<Path<(String, String)>, PathRejection>,
) -> Result<Json<PendingMattersPage>, ApiFailure> {
    let value =
        crate::ops::orders::matters(state.ops, person, caller.0, super::decode_path(path)).await?;
    Ok(Json(value))
}

pub(super) async fn dismiss(
    State(state): State<AppState>,
    person: Person,
    caller: CallerCommittee,
    path: Result<Path<(String, String, String)>, PathRejection>,
) -> Result<StatusCode, ApiFailure> {
    crate::ops::orders::dismiss(state.ops, person, caller.0, super::decode_path(path)).await?;
    Ok(StatusCode::NO_CONTENT)
}

pub(super) async fn tokens(
    State(state): State<AppState>,
    person: Person,
    caller: CallerCommittee,
    path: Result<Path<(String, String)>, PathRejection>,
    body: Result<Json<OrderTokenAdmin>, JsonRejection>,
) -> Result<Json<OrderTokenResponse>, ApiFailure> {
    let value = crate::ops::orders::tokens(
        state.ops,
        person,
        caller.0,
        super::decode_path(path),
        json_body(body).map_err(Into::into),
    )
    .await?;
    Ok(Json(value))
}

/// An outside system's delivery. Only an `so1.` token is taken here; a
/// person's token is not.
pub(super) async fn intake(
    State(state): State<AppState>,
    headers: HeaderMap,
    path: Result<Path<(String, String)>, PathRejection>,
    body: Result<Json<OrderIntakePayload>, JsonRejection>,
) -> Response {
    let token = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(bearer_token)
        .filter(|token| token.starts_with(ORDER_TOKEN_PREFIX));
    let Some(token) = token else {
        return failure(OrderError::Unauthorized);
    };
    let (committee, name) = match order_path(path) {
        Ok(found) => found,
        Err(_) => return failure(OrderError::Unauthorized),
    };
    let payload = match json_body(body) {
        Ok(payload) => payload,
        Err(error) => return error.into_response(),
    };
    match state.ops.intake(token, &committee, &name, payload).await {
        Ok((created, receipt)) => {
            let status = if created {
                StatusCode::CREATED
            } else {
                StatusCode::OK
            };
            (status, Json(receipt)).into_response()
        }
        Err(error) => failure(error),
    }
}

/// A machine claims the next worktree run meant for it, on a committee its
/// person may access.
pub(super) async fn claim(
    State(state): State<AppState>,
    person: Person,
    body: Result<Json<ClaimOrderRunRequest>, JsonRejection>,
) -> Result<Json<ClaimOrderRunResponse>, ApiFailure> {
    let value =
        crate::ops::orders::claim(state.ops, person, json_body(body).map_err(Into::into)).await?;
    Ok(Json(value))
}

pub(super) async fn complete(
    State(state): State<AppState>,
    person: Person,
    caller: CallerCommittee,
    path: Result<Path<(String, String, String)>, PathRejection>,
    body: Result<Json<CompleteOrderRunRequest>, JsonRejection>,
) -> Result<Json<CompleteOrderRunResponse>, ApiFailure> {
    let value = crate::ops::orders::complete(
        state.ops,
        person,
        caller.0,
        super::decode_path(path),
        json_body(body).map_err(Into::into),
    )
    .await?;
    Ok(Json(value))
}
