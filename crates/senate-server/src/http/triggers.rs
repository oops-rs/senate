use super::{ApiFailure, AppState, LocalPerson, Person};
use crate::hub::triggers::Hook;
use axum::{
    Extension, Json,
    body::Bytes,
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
};
use ring::hmac;
use senate_core::trigger::{Admin, event_name};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

const SIGNATURES: &[&str] = &[
    "x-hub-signature-256",
    "x-senate-signature-256",
    "x-gitlab-token",
];

fn authorized(hook: &Hook, headers: &HeaderMap, body: &[u8]) -> bool {
    let custom;
    let candidates = if let Some(h) = hook.spec.signature_header.as_deref() {
        custom = [h];
        &custom[..]
    } else {
        SIGNATURES
    };
    let mut signatures = candidates
        .iter()
        .flat_map(|h| headers.get_all(*h).iter().map(move |v| (*h, v)));
    let Some((name, value)) = signatures.next() else {
        return false;
    };
    if signatures.next().is_some() {
        return false;
    }
    if name.eq_ignore_ascii_case("x-gitlab-token") {
        let supplied: [u8; 32] = Sha256::digest(value.as_bytes()).into();
        return hook
            .token_digest
            .is_some_and(|expected| expected.ct_eq(&supplied).into());
    }
    let Some(signature) = value.as_bytes().strip_prefix(b"sha256=") else {
        return false;
    };
    let mut mac = [0; 32];
    hex::decode_to_slice(signature, &mut mac).is_ok()
        && hook
            .key
            .as_ref()
            .is_some_and(|key| hmac::verify(key, body, &mac).is_ok())
}

pub(super) async fn webhook(
    State(s): State<AppState>,
    Path(name): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>, ApiFailure> {
    let hook = s
        .triggers
        .hooks
        .get(&name)
        .filter(|h| h.spec.target.enabled)
        .ok_or_else(|| ApiFailure::not_found("no such route"))?;
    if !authorized(hook, &headers, &body) {
        return Err(ApiFailure::new(
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            "invalid webhook credentials",
        ));
    }
    let data: Value =
        serde_json::from_slice(&body).map_err(|_| ApiFailure::bad_request("invalid JSON"))?;
    let header = |names: &[&str]| -> Result<Option<&str>, ApiFailure> {
        let mut fields = names.iter().flat_map(|name| headers.get_all(*name).iter());
        let first = fields
            .next()
            .map(|v| {
                v.to_str()
                    .ok()
                    .filter(|s| !s.is_empty() && s.len() <= 256)
                    .ok_or_else(|| ApiFailure::bad_request("invalid webhook header"))
            })
            .transpose()?;
        if fields.next().is_some() {
            return Err(ApiFailure::bad_request("ambiguous webhook headers"));
        }
        Ok(first)
    };
    let event = event_name(
        header(&["x-github-event", "x-gitlab-event", "x-senate-event"])?,
        &data,
    );
    let digest = hex::encode(Sha256::digest(&body));
    let delivery = header(&[
        "x-github-delivery",
        "x-senate-delivery",
        "x-gitlab-event-uuid",
    ])?
    .unwrap_or(&digest);
    let result = s
        .triggers
        .webhook(hook, event, &data, delivery, Some(&digest))
        .await
        .map_err(|e| {
            tracing::error!(%name,%e,"webhook append failed");
            ApiFailure::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "unavailable",
                "webhook delivery unavailable",
            )
        })?;
    Ok(Json(json!({"outcome":result})))
}

pub(super) async fn admin(
    State(s): State<AppState>,
    person: Person,
    local: Option<Extension<LocalPerson>>,
    Json(cmd): Json<Admin>,
) -> Result<Json<Value>, ApiFailure> {
    if local.is_none() && !matches!(cmd, Admin::List) {
        return Err(ApiFailure::not_found("no such route"));
    }
    s.triggers
        .admin(cmd, &person.0)
        .await
        .map(Json)
        .map_err(|e| ApiFailure::bad_request(e.to_string()))
}
