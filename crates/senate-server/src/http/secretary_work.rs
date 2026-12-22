use axum::Json;
use axum::extract::rejection::{JsonRejection, PathRejection};
use axum::extract::{Path, State};
use axum::http::StatusCode;
use sins::SenatorName;
use sins::api::Secretaries;
use sins::secretary_work::{
    SecretaryReminder, SecretaryWorkOp, SecretaryWorkReply, SecretaryWorkRequest,
    SetSecretarySession,
};

use super::{ApiFailure, AppState, Person, json_body};

pub(super) async fn put_session(
    State(state): State<AppState>,
    person: Person,
    path: Result<Path<String>, PathRejection>,
    body: Result<Json<SetSecretarySession>, JsonRejection>,
) -> Result<Json<Secretaries>, ApiFailure> {
    let value = crate::ops::secretary_work::put_session(
        state.ops,
        person,
        super::decode_path(path),
        json_body(body).map_err(Into::into),
    )
    .await?;
    Ok(Json(value))
}

pub(super) async fn work(
    State(state): State<AppState>,
    person: Person,
    body: Result<Json<SecretaryWorkRequest>, JsonRejection>,
) -> Result<Json<SecretaryWorkReply>, ApiFailure> {
    let request = json_body(body).map_err(Into::into);
    let worker_action = request.as_ref().is_ok_and(|r| {
        matches!(
            r.operation,
            SecretaryWorkOp::ClaimIntelligentTask { .. }
                | SecretaryWorkOp::SubmitIntelligentTask { .. }
                | SecretaryWorkOp::FailIntelligentTask { .. }
        )
    });
    let value = crate::ops::secretary_work::work(state.ops, person, request)
        .await.map_err(|error| {
            if worker_action && error.status() == 403 && error.code() == "forbidden" {
                ApiFailure::forbidden(format!(
                    "{}. Personal team membership alone gives no task authority. Ask the authorized person to check access and, if needed, use SetIntelligentGrant for this worker, task kind and committee.",
                    error.message()
                ))
            } else {
                error.into()
            }
        })?;
    Ok(Json(value))
}

pub(super) async fn reminders(
    State(state): State<AppState>,
    person: Person,
    body: Result<Json<Vec<SenatorName>>, JsonRejection>,
) -> Result<Json<Vec<SecretaryReminder>>, ApiFailure> {
    let value = crate::ops::secretary_work::reminders(
        state.ops,
        person,
        json_body(body).map_err(Into::into),
    )
    .await?;
    Ok(Json(value))
}

pub(super) async fn ack_reminder(
    State(state): State<AppState>,
    person: Person,
    body: Result<Json<SecretaryReminder>, JsonRejection>,
) -> Result<StatusCode, ApiFailure> {
    crate::ops::secretary_work::ack_reminder(
        state.ops,
        person,
        json_body(body).map_err(Into::into),
    )
    .await?;
    Ok(StatusCode::NO_CONTENT)
}
