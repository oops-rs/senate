//! A separate, deliberately small authorization domain for desk intake.

use axum::{
    Extension, Json, Router,
    extract::{ConnectInfo, Query, Request, State},
    http::{HeaderMap, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
};

use sins::worker::{self, Admin, Identity, Issued, Question, Receipt, Replies, RepliesQuery};

use super::{ApiFailure, AppState, LocalIdentity, bearer_token};

pub(super) fn routes(bound: std::net::SocketAddr) -> Router<AppState> {
    Router::new()
        .route(worker::IDENTITY_PATH, get(identity))
        .route(worker::QUESTIONS_PATH, post(question))
        .route(worker::REPLIES_PATH, get(replies))
        .route_layer(middleware::from_fn_with_state(bound, loopback_only))
}

async fn loopback_only(
    State(bound): State<std::net::SocketAddr>,
    request: Request,
    next: Next,
) -> Response {
    if request
        .extensions()
        .get::<ConnectInfo<std::net::SocketAddr>>()
        .is_some_and(|ConnectInfo(peer)| peer.ip().is_loopback())
        && senate_observe::valid_authority(&request, bound)
    {
        next.run(request).await
    } else {
        ApiFailure::forbidden("desk-worker API requires its bound loopback authority")
            .into_response()
    }
}

use crate::ops::worker as intake;

fn token(headers: &HeaderMap) -> Option<&str> {
    headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(bearer_token)
}
pub(super) async fn admin(
    State(state): State<AppState>,
    local: Option<Extension<LocalIdentity>>,
    Json(request): Json<Admin>,
) -> Result<Json<Option<Issued>>, ApiFailure> {
    Ok(Json(
        intake::admin(&state, local.as_deref(), request).await?,
    ))
}
pub(super) async fn identity(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Identity>, ApiFailure> {
    Ok(Json(intake::identity(&state, token(&headers)).await?))
}
pub(super) async fn question(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(request): Json<Question>,
) -> Result<Json<Receipt>, ApiFailure> {
    Ok(Json(
        intake::question(&state, token(&headers), request).await?,
    ))
}
pub(super) async fn replies(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<RepliesQuery>,
) -> Result<Json<Replies>, ApiFailure> {
    Ok(Json(intake::replies(&state, token(&headers), query).await?))
}
