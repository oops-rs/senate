//! The roles over HTTP: the chair, the Speaker's desk, secretaries and
//! child Senates. The rules an append follows across a committee's
//! boundary are [`crate::ops`]'s.

use axum::Json;
use axum::extract::rejection::{JsonRejection, PathRejection, QueryRejection};
use axum::extract::{Path, Query, State};
use senate_core::api::{
    ChairInfo, ChildSeats, ChildSenate, RegisterChild, Secretaries, SetChair, SetSecretaries,
};
use senate_core::{Address, CommitteeId, DocketPage, Name, SenatorName};
use serde::Deserialize;

use super::{ApiFailure, AppState, CallerCommittee, Person, committee_path, json_body, query};

#[derive(Debug, Default, Deserialize)]
pub(super) struct DocketQuery {
    /// `speaker` (the default): the Speaker's desk. `chair`: what awaits
    /// the committee's chair.
    #[serde(default)]
    role: Option<String>,
}

pub(super) async fn docket(
    State(state): State<AppState>,
    person: Person,
    caller: CallerCommittee,
    path: Result<Path<String>, PathRejection>,
    params: Result<Query<DocketQuery>, QueryRejection>,
) -> Result<Json<DocketPage>, ApiFailure> {
    let committee = committee_path(path)?;
    state
        .require_committee_access(&person, &committee, caller.0.as_ref())
        .await?;
    match query(params)?.role.as_deref() {
        None | Some("speaker") => Ok(Json(state.hub.docket(&committee).await?)),
        Some("chair") => Ok(Json(state.hub.chair_docket(&committee).await?)),
        Some(other) => Err(ApiFailure::bad_request(format!(
            "role is speaker or chair, not {other:?}"
        ))),
    }
}

pub(super) async fn get_chair(
    State(state): State<AppState>,
    person: Person,
    caller: CallerCommittee,
    path: Result<Path<String>, PathRejection>,
) -> Result<Json<ChairInfo>, ApiFailure> {
    let committee = committee_path(path)?;
    state
        .require_committee_access(&person, &committee, caller.0.as_ref())
        .await?;
    Ok(Json(state.hub.chair(&committee).await?))
}

/// A principal of the Senate sets a committee's chair (the Speaker's
/// office over HTTP is a principal's session too).
pub(super) async fn put_chair(
    State(state): State<AppState>,
    person: Person,
    caller: CallerCommittee,
    path: Result<Path<String>, PathRejection>,
    params: Result<Query<ChairAuthority>, QueryRejection>,
    body: Result<Json<SetChair>, JsonRejection>,
) -> Result<Json<ChairInfo>, ApiFailure> {
    let committee: CommitteeId = committee_path(path)?;
    state
        .require_committee_access(&person, &committee, caller.0.as_ref())
        .await?;
    let SetChair { senator } = json_body(body)?;
    let roster = state.hub.roster_now();
    let Some(principal) = roster.principal(&person.0) else {
        return Err(ApiFailure::forbidden(format!(
            "{} is not a principal of this Senate: a principal or the Speaker's office sets a chair",
            person.0
        )));
    };
    let by = match query(params)?.acted_by {
        Some(actor) => {
            if !crate::auth::office(&roster, &person.0, &actor)
                || roster
                    .office()
                    .is_some_and(|office| office.built_in.as_ref() == Some(&actor))
            {
                return Err(ApiFailure::forbidden(format!(
                    "{} may not set the chair as {}: only the Speaker or its secretary may act for the office",
                    person.0,
                    Address::senator(&actor)
                )));
            }
            actor
        }
        None => principal.path(),
    };
    Ok(Json(
        state
            .hub
            .set_chair_as(&committee, senator, Address::senator(&by))
            .await?,
    ))
}

#[derive(Deserialize)]
pub(super) struct ChairAuthority {
    acted_by: Option<SenatorName>,
}

pub(super) async fn secretaries(
    State(state): State<AppState>,
    _person: Person,
) -> Result<Json<Secretaries>, ApiFailure> {
    Ok(Json(state.hub.secretaries()))
}

/// A senator's secretaries are registered by the senator itself, by the
/// principal that runs it, or by the Speaker's office (naming who acts).
pub(super) async fn put_secretaries(
    method: axum::http::Method,
    State(state): State<AppState>,
    person: Person,
    path: Result<Path<String>, PathRejection>,
    body: Result<Json<SetSecretaries>, JsonRejection>,
) -> Result<Json<Secretaries>, ApiFailure> {
    let Path(raw) = path.map_err(|e| ApiFailure::bad_request(e.body_text()))?;
    let senator: SenatorName = raw
        .parse()
        .map_err(|e: senate_core::SenatorNameError| ApiFailure::bad_request(e.to_string()))?;
    let senator = state.hub.primary_name(&senator, None).await?;
    let SetSecretaries {
        mut secretaries,
        mut execution_proxies,
        acted_by,
    } = json_body(body)?;
    let roster = state.hub.roster_now();
    for name in &mut secretaries {
        *name = state.hub.primary_name(name, None).await?;
    }
    let itself = senator == person.0;
    let runs_it = roster.owner_of(&senator) == Some(&person.0);
    let office = || {
        acted_by.as_ref().is_some_and(|acted_by| {
            state.hub.built_in() != Some(acted_by)
                && crate::auth::office(&roster, &person.0, acted_by)
        })
    };
    if !(itself || runs_it || office()) {
        return Err(ApiFailure::forbidden(format!(
            "{} may not register secretaries for {}: the senator itself, the principal that runs it, or the Speaker's office does",
            person.0,
            Address::senator(&senator)
        )));
    }
    let is_human = roster
        .principal(&person.0)
        .is_some_and(|principal| principal.kind.is_person());
    if let Some(ref mut grants) = execution_proxies {
        if !(itself && acted_by.is_none() && is_human) {
            return Err(ApiFailure::forbidden(
                "only the human principal in person may grant or revoke execution proxy rights",
            ));
        }
        for grant in grants.iter_mut() {
            grant.secretary = state.hub.primary_name(&grant.secretary, None).await?;
            if state.hub.built_in() == Some(&grant.secretary) {
                return Err(ApiFailure::bad_request(
                    "the built-in session cannot hold a secretary execution proxy",
                ));
            }
        }
    }
    // A secretary not seated yet (a daemon-provided one, say) is seated now,
    // run by whoever registers it, when they may act as it.
    for secretary in &secretaries {
        let fresh = !roster.knows(secretary) && state.hub.built_in() != Some(secretary);
        if fresh {
            state
                .hub
                .act_as(&person.0, secretary)
                .await
                .map_err(|e| ApiFailure::forbidden(e.to_string()))?;
        }
    }
    let result = if method == axum::http::Method::POST {
        state
            .hub
            .add_secretaries_with_proxies(senator, secretaries, execution_proxies)
            .await?
    } else {
        state
            .hub
            .set_secretaries_with_proxies(senator, secretaries, execution_proxies)
            .await?
    };
    Ok(Json(result))
}

pub(super) async fn children(
    State(state): State<AppState>,
    _person: Person,
) -> Result<Json<Vec<ChildSenate>>, ApiFailure> {
    Ok(Json(state.hub.children()))
}

fn child_name(path: Result<Path<String>, PathRejection>) -> Result<Name, ApiFailure> {
    let Path(raw) = path.map_err(|e| ApiFailure::bad_request(e.body_text()))?;
    senate_core::senate::senate_name(&raw).map_err(|e| ApiFailure::bad_request(e.to_string()))
}

pub(super) async fn get_child(
    State(state): State<AppState>,
    _person: Person,
    path: Result<Path<String>, PathRejection>,
) -> Result<Json<ChildSenate>, ApiFailure> {
    let name = child_name(path)?;
    state
        .hub
        .child(&name)
        .map(Json)
        .ok_or_else(|| ApiFailure::not_found(format!("no child Senate {name} is registered here")))
}

/// A registered child declares its seats, authenticated as its Speaker:
/// the whole set, replacing the last one, and the child is seen now.
pub(super) async fn put_child_seats(
    State(state): State<AppState>,
    person: Person,
    path: Result<Path<String>, PathRejection>,
    body: Result<Json<ChildSeats>, JsonRejection>,
) -> Result<Json<ChildSenate>, ApiFailure> {
    let name = child_name(path)?;
    let ChildSeats { seats } = json_body(body)?;
    let Some(child) = state.hub.child(&name) else {
        return Err(ApiFailure::not_found(format!(
            "no child Senate {name} is registered here; register it first"
        )));
    };
    if child.speaker != person.0 {
        return Err(ApiFailure::forbidden(format!(
            "{} may not declare the seats of {name}: its Speaker {} does",
            person.0,
            Address::senator(&child.speaker)
        )));
    }
    state
        .hub
        .set_child_seats(&name, seats)
        .await
        .map(Json)
        .ok_or_else(|| ApiFailure::not_found(format!("no child Senate {name} is registered here")))
}

/// A child Senate registers authenticated as its Speaker: `speaker` is
/// `/<this Senate's path>::senator::<x>`, `x` a principal here and the one
/// who authenticated. A child whose Speaker would be an agent of this
/// Senate is refused: not supported yet.
pub(super) async fn put_child(
    State(state): State<AppState>,
    person: Person,
    path: Result<Path<String>, PathRejection>,
    body: Result<Json<RegisterChild>, JsonRejection>,
) -> Result<Json<ChildSenate>, ApiFailure> {
    let name = child_name(path)?;
    let RegisterChild { speaker } = json_body(body)?;
    if &name == state.hub.senate_name() {
        return Err(ApiFailure::bad_request(format!(
            "{name} is this Senate's own name; a child Senate is named otherwise"
        )));
    }
    let here = state.hub.senate_path();
    if !speaker.senate().is_some_and(|s| s.same_names(&here)) {
        return Err(ApiFailure::bad_request(format!(
            "a child's Speaker is a senator of this Senate, written {here}::senator::<name>; not {speaker}"
        )));
    }
    let roster = state.hub.roster_now();
    let x = speaker.name();
    if roster.is_agent(x) {
        return Err(ApiFailure::forbidden(format!(
            "{speaker} is an agent: an agent as a child Senate's Speaker is not supported yet"
        )));
    }
    if roster.principal(x.name()).is_none() {
        return Err(ApiFailure::bad_request(format!(
            "{speaker} is not on this Senate's roster: a child's Speaker is one of its principals"
        )));
    }
    if x != &person.0 {
        return Err(ApiFailure::forbidden(format!(
            "{} may not register a child Senate whose Speaker is {speaker}: the Speaker registers it",
            person.0
        )));
    }
    if let Some(existing) = state.hub.child(&name)
        && existing.speaker != *x
    {
        return Err(ApiFailure::conflict(format!(
            "the child Senate {name} is already registered with the Speaker {}",
            Address::senator(&existing.speaker)
        )));
    }
    let child = ChildSenate::new(name, x.clone());
    Ok(Json(state.hub.register_child(child).await?))
}
