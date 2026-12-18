//! The HTTP representation of a typed engine refusal.
use axum::{
    Json,
    http::{HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};
use sins::engine::ApiFailure;
use sins::{HubError, api::ApiError};

#[derive(Debug)]
pub(crate) struct HttpFailure(pub(crate) ApiFailure);
impl From<ApiFailure> for HttpFailure {
    fn from(e: ApiFailure) -> Self {
        Self(e)
    }
}
impl From<HubError> for HttpFailure {
    fn from(e: HubError) -> Self {
        Self(e.into())
    }
}
impl From<HttpFailure> for ApiFailure {
    fn from(e: HttpFailure) -> Self {
        e.0
    }
}
impl HttpFailure {
    pub(crate) fn new(
        status: impl Into<u16>,
        code: &'static str,
        message: impl Into<String>,
    ) -> Self {
        Self(ApiFailure::new(status, code, message))
    }
    pub(crate) fn method_not_allowed() -> Self {
        Self(ApiFailure::method_not_allowed())
    }
    pub(crate) fn bad_request(message: impl Into<String>) -> Self {
        Self(ApiFailure::bad_request(message))
    }
    pub(crate) fn forbidden(message: impl Into<String>) -> Self {
        Self(ApiFailure::forbidden(message))
    }
    pub(crate) fn not_found(message: impl Into<String>) -> Self {
        Self(ApiFailure::not_found(message))
    }
}
fn guidance(locale: sins::Locale, remedy: &sins::engine::SeatRemedy) -> String {
    use senate_core::duty_template;
    use sins::{Locale, engine::SeatRemedy};

    match remedy {
        SeatRemedy::DeclareDuty(committee) => locale.pick(
            format!("请先设置职责（`senate join {committee} --duty '…'`、`senate spawn --duty '…'` 或 `senate senator duty`）。{}", duty_template(locale)),
            format!(" Set one first (`senate join {committee} --duty '…'`, `senate spawn --duty '…'` or `senate senator duty`). {}", duty_template(locale)),
        ),
        SeatRemedy::ImproveDuty => match locale {
            Locale::Zh => duty_template(locale).into(),
            Locale::En => format!(" {}", duty_template(locale)),
        },
        SeatRemedy::ReviewPolicy(committee) => format!(" `senate committee policy {committee}`"),
        SeatRemedy::Unseat { committee, target } => {
            format!(" `senate senator unseat {target} --committee {committee}`")
        }
        _ => String::new(),
    }
}

/// The kernel says an archived committee can be unarchived by its Speaker;
/// the CLI says how. SINS 0.1.0 words it exactly so (`=0.1.0` pins it, and
/// the archive tests catch a change).
fn unarchive_guidance(message: &str) -> Option<String> {
    let named = |head: &str| {
        let at = head.rfind("committee ")? + "committee ".len();
        head[at..].split(' ').next().map(str::to_owned)
    };
    if let Some((head, tail)) = message.split_once(" is archived; its Speaker can unarchive it") {
        let c = named(head)?;
        return Some(format!(
            "{head} is archived; `senate committees unarchive {c}` restores it{tail}"
        ));
    }
    let (head, tail) = message.split_once(" (its Speaker can unarchive it)")?;
    let c = named(head)?;
    Some(format!(
        "{head} (its Speaker can run `senate committees unarchive {c}`){tail}"
    ))
}

impl IntoResponse for HttpFailure {
    fn into_response(self) -> Response {
        let status =
            StatusCode::from_u16(self.0.status()).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        let suffix = self
            .0
            .seat_remedy()
            .map(|(locale, remedy)| guidance(*locale, remedy));
        let mut body = ApiError::from(self.0);
        if let Some(text) = unarchive_guidance(&body.message) {
            body.message = text;
        }
        if let Some(text) = suffix {
            body.message.push_str(&text);
        }
        let mut response = (status, Json(body)).into_response();
        if status == StatusCode::UNAUTHORIZED {
            response
                .headers_mut()
                .insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
        }
        response
    }
}
