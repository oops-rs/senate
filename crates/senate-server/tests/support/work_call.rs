use super::common::{TestServer, path};
use reqwest::{Method, Response};
use senate_core::api;
use senate_core::secretary_work::{SecretaryWorkOp, SecretaryWorkRequest};

pub(super) async fn work_call(
    server: &TestServer,
    token: &str,
    actor: &str,
    operation: SecretaryWorkOp,
) -> Response {
    server
        .request(Method::POST, api::SECRETARY_WORK_PATH, token)
        .json(&SecretaryWorkRequest {
            actor: path(actor),
            principal: Some(path("alice")),
            operation,
        })
        .send()
        .await
        .unwrap()
}
