//! Resolving a proposal (see `senate_core::api::governance`).

use senate_core::api::{ResolveProposalRequest, ResolveProposalResponse};
use senate_core::{CommitteeId, Seq};

use super::{ApiFailure, Context, Person};
use crate::hub::ResolveError;

/// A principal of kind person: never a team, a service, an agent or a
/// guest.
pub(crate) fn require_person(state: &Context, person: &Person) -> Result<(), ApiFailure> {
    if state
        .hub
        .roster_now()
        .principal(&person.0)
        .is_some_and(|p| p.kind.is_person())
    {
        return Ok(());
    }
    Err(ApiFailure::forbidden(format!(
        "{} is not a person: only a person does this",
        person.0
    )))
}

/// `POST .../proposals/{root}/resolve`: approve or reject one revision, as
/// the person calling: the same resolution as every other surface
/// (`ServerHub::resolve_governance`), its refusals answered 400, 403, 404
/// or 409. A standing order it enacts wakes the order engine.
pub(crate) async fn resolve_proposal(
    state: &Context,
    person: &Person,
    caller: Option<&CommitteeId>,
    committee: CommitteeId,
    root: Seq,
    request: ResolveProposalRequest,
) -> Result<ResolveProposalResponse, ApiFailure> {
    state
        .require_committee_access(person, &committee, caller)
        .await?;
    require_person(state, person)?;
    let (resolved, enacted) = state
        .hub
        .resolve_governance(&person.0, &committee, root, request, chrono::Utc::now())
        .await?;
    if enacted {
        state.hub.wake_orders();
    }
    Ok(resolved)
}

impl From<ResolveError> for ApiFailure {
    fn from(error: ResolveError) -> Self {
        match error {
            ResolveError::BadRequest(message) => Self::bad_request(message),
            ResolveError::Forbidden(message) => Self::forbidden(message),
            ResolveError::NotFound(message) => Self::not_found(message),
            ResolveError::Conflict(message) => Self::conflict(message),
            ResolveError::Hub(error) => error.into(),
        }
    }
}
