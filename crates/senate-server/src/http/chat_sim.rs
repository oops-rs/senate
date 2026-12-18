//! Simulated chat ([`sins::chat_sim`]): who may inject a message,
//! decided here, before the gateway sees it.
//!
//! - A person, as any person on the roster: their token, `by` naming
//!   nobody or themselves, the message from them or from another person.
//!   The event names who injected it (`Source::simulated_by`).
//! - The Speaker's office (`office`), as any person on the roster: who acts
//!   is checked as for any write for the office ([`Context::preside`](crate::ops::Context::preside)).
//! - Never an agent (`by` naming one the person runs: the bridge names the
//!   coding session that called it), and never as a guest or an agent: the
//!   message is from a person on the roster.

use axum::Json;
use axum::extract::rejection::{JsonRejection, PathRejection, QueryRejection};
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use sins::chat_sim::{SimError, SimRequest, SimTranscript, SimulateChat, SimulatedChat};

use super::{ApiFailure, AppState, Person, committee_path, json_body, query};

impl From<SimError> for ApiFailure {
    fn from(error: SimError) -> Self {
        match error {
            SimError::Invalid(message) => Self::bad_request(message),
            SimError::NotFound(message) => Self::not_found(message),
            SimError::Unavailable(message) => Self::new(
                StatusCode::SERVICE_UNAVAILABLE,
                sins::api::code::INTERNAL,
                message,
            ),
        }
    }
}

fn simulator(
    state: &AppState,
) -> Result<std::sync::Arc<dyn sins::chat_sim::ChatSimulator>, ApiFailure> {
    state.simulator.clone().ok_or_else(|| {
        ApiFailure::not_found("this Senate has no chat platform: there is no chat to simulate")
    })
}

pub(super) async fn simulate(
    State(state): State<AppState>,
    person: Person,
    path: Result<Path<String>, PathRejection>,
    body: Result<Json<SimulateChat>, JsonRejection>,
) -> Result<Json<SimulatedChat>, ApiFailure> {
    let committee = committee_path(path)?;
    let request = json_body(body)?;
    let from = crate::ops::authorize_simulation(&state, &person, &committee, &request)?;
    let simulator = simulator(&state)?;
    let simulated = simulator
        .simulate(SimRequest {
            committee,
            from,
            by: person.into_name(),
            text: request.text,
            group: request.group,
            reply_to: request.reply_to,
            ambient: request.ambient,
            live: request.live,
        })
        .await?;
    Ok(Json(simulated))
}

#[derive(Debug, serde::Deserialize)]
pub(super) struct TranscriptQuery {
    #[serde(rename = "ref")]
    message_ref: String,
}

pub(super) async fn transcript(
    State(state): State<AppState>,
    _person: Person,
    path: Result<Path<String>, PathRejection>,
    params: Result<Query<TranscriptQuery>, QueryRejection>,
) -> Result<Json<SimTranscript>, ApiFailure> {
    let committee = committee_path(path)?;
    let params = query(params)?;
    let transcript = simulator(&state)?
        .transcript(&committee, &params.message_ref)
        .await?;
    Ok(Json(transcript))
}
