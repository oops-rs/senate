use super::{ApiFailure, AppState, Person};
use axum::{
    Json,
    body::Bytes,
    extract::{Path, State},
    http::HeaderMap,
};
use serde_json::Value;
use sins::trigger::Admin;

pub(super) async fn webhook(
    State(state): State<AppState>,
    Path(name): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>, ApiFailure> {
    let fields: Vec<_> = headers
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_bytes()))
        .collect();
    Ok(Json(state.ops.webhook(&name, &fields, &body).await?))
}

pub(super) async fn admin(
    State(state): State<AppState>,
    person: Person,
    Json(cmd): Json<Admin>,
) -> Result<Json<Value>, ApiFailure> {
    Ok(Json(state.ops.manage_trigger(cmd, &person).await?))
}
