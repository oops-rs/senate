//! The operations the server offers, independent of any transport.
//!
//! Each operation takes the authenticated [`Person`] and typed input, checks
//! authority against the roster and the committee as they are now, and
//! returns a typed result or an [`ApiFailure`]. The HTTP handlers extract,
//! call one of these and serialize; the embedded API
//! ([`crate::embedded`]) calls the very same functions. Neither has a check
//! of its own the other lacks.
//!
//! Every operation runs inside one [`crate::auth::request`] scope, so the
//! bearer a person was identified by ([`identify`]) is checked again where
//! the committee's writer admits the write.

mod error;

use std::sync::Arc;
use std::time::Duration;

use senate_core::{Address, CommitteeId, Kind, Name, NewEvent, SenatorName, meta};

use crate::auth::Authenticate;
use crate::hub::ServerHub;
pub use error::ApiFailure;

/// What every operation needs: the hub, how bearers are checked, and the
/// facts about this server a response reports. No transport type lives
/// here.
#[derive(Clone)]
pub(crate) struct Context {
    pub(crate) hub: Arc<ServerHub>,
    pub(crate) auth: Arc<dyn Authenticate>,
    pub(crate) managed: senate_core::managed::Health,
    /// A machine-owned Senate: a refused bearer is told to use the local
    /// Senate CLI or app.
    pub(crate) machine: bool,
    pub(crate) ping_every: Duration,
    /// Whether a Speaker judges task roots here.
    pub(crate) triaged: bool,
}

/// The authenticated person. A token never names an agent; what the person
/// does as an agent names it in the request (see [`Context::act_as`]).
pub(crate) struct Person(pub(crate) Name);

/// The person `token` (a bare bearer token) names, bound to the current
/// [`crate::auth::request`] scope. An order intake capability is good for
/// its intake alone, never here.
pub(crate) async fn identify(ctx: &Context, token: Option<&str>) -> Result<Person, ApiFailure> {
    let refused = || {
        if ctx.machine {
            ApiFailure::machine_unauthorized()
        } else {
            ApiFailure::unauthorized()
        }
    };
    let token = token
        .filter(|token| !token.starts_with(senate_core::standing_order::ORDER_TOKEN_PREFIX))
        .ok_or_else(refused)?;
    crate::auth::Proof::identify(&ctx.auth, &ctx.hub, token)
        .await
        .map(Person)
        .ok_or_else(refused)
}

/// A committee an operation names. Conference streams are reached through
/// their own operations only.
pub(crate) fn committee_id(raw: &str) -> Result<CommitteeId, ApiFailure> {
    let id = CommitteeId::new(raw).map_err(|e| ApiFailure::bad_request(e.to_string()))?;
    require_committee(&id)?;
    Ok(id)
}

pub(crate) fn require_committee(id: &CommitteeId) -> Result<(), ApiFailure> {
    if senate_core::is_conference_stream(id) {
        return Err(ApiFailure::forbidden(
            "conference streams must be accessed via /v1/conferences/{id}",
        ));
    }
    Ok(())
}

impl Context {
    /// `person` acts as `senator`: themselves, or an agent under their own
    /// name that could sit in this Senate, which is seated if this is its
    /// first contact. Anyone else's, and the built-in session, is 403.
    pub(crate) fn can_read_committee(&self, person: &Person, committee: &CommitteeId) -> bool {
        self.hub
            .roster_now()
            .can_read_committee(&person.0, committee)
    }

    pub(crate) fn require_read_committee(
        &self,
        person: &Person,
        committee: &CommitteeId,
    ) -> Result<(), ApiFailure> {
        if self.can_read_committee(person, committee) {
            return Ok(());
        }
        Err(ApiFailure::forbidden(format!(
            "{} may not read committee {committee}",
            person.0
        )))
    }

    pub(crate) async fn require_committee_access(
        &self,
        person: &Person,
        committee: &CommitteeId,
        caller: Option<&CommitteeId>,
    ) -> Result<(), ApiFailure> {
        if self
            .hub
            .can_access_committee(&person.0, committee, caller)
            .await?
        {
            return Ok(());
        }
        // Anti-enumeration: unauthorized private committees respond 404.
        if self.hub.is_committee_private(committee).await? {
            return Err(ApiFailure::not_found(format!(
                "unknown committee {committee}"
            )));
        }
        Err(ApiFailure::forbidden(format!(
            "{} may not read committee {committee}",
            person.0
        )))
    }

    /// Enforce strict bidirectional cross-committee isolation for private
    /// committees: neither inbound nor outbound cross-committee routing is
    /// allowed when either endpoint is private.
    pub(crate) async fn check_cross_committee_privacy(
        &self,
        source: &CommitteeId,
        dest: &CommitteeId,
    ) -> Result<(), ApiFailure> {
        if source == dest {
            return Ok(());
        }
        if self.hub.is_committee_private(dest).await? {
            return Err(ApiFailure::not_found(format!("unknown committee {dest}")));
        }
        if self.hub.is_committee_private(source).await? {
            return Err(ApiFailure::forbidden(
                "private committees cannot communicate across committees",
            ));
        }
        Ok(())
    }

    pub(crate) async fn act_as(
        &self,
        person: &Person,
        senator: &SenatorName,
    ) -> Result<(), ApiFailure> {
        self.hub
            .act_as(&person.0, senator)
            .await
            .map(|_| ())
            .map_err(|e| ApiFailure::forbidden(e.to_string()))
    }

    /// `person` writes for the Speaker's office (`from: speaker`), naming
    /// who acts in [`meta::ACTED_BY`]: the Speaker itself (a principal
    /// Speaker, or an agent Speaker `person` runs) or one of the Speaker's
    /// secretaries that `person` runs. With no `acted_by` and exactly one
    /// desk worker run by `person`, it is that one, stamped on the event.
    /// The built-in session writes in process; nobody acts as it here.
    pub(crate) fn preside(&self, person: &Person, event: &mut NewEvent) -> Result<(), ApiFailure> {
        let roster = self.hub.roster_now();
        let Some(office) = roster.office() else {
            return Err(ApiFailure::forbidden(
                "this Senate has no Speaker; nobody writes as the Speaker",
            ));
        };
        let speaker = office.speaker.clone();
        let acted_by = match event.meta.get(meta::ACTED_BY) {
            Some(value) => value
                .as_str()
                .and_then(|s| s.parse::<SenatorName>().ok())
                .ok_or_else(|| {
                    ApiFailure::bad_request(format!(
                        "meta.{} names the senator acting for the Speaker's office, as a name",
                        meta::ACTED_BY
                    ))
                })?,
            None => {
                let mine: Vec<&SenatorName> = office
                    .agent_workers()
                    .filter(|w| roster.owner_of(w) == Some(&person.0))
                    .collect();
                match mine.as_slice() {
                    [one] => (*one).clone(),
                    _ => {
                        return Err(ApiFailure::forbidden(format!(
                            "{} writes for the office of the Speaker {speaker} only naming who acts in meta.{}: the Speaker, or one of the Speaker's secretaries {} runs",
                            person.0,
                            meta::ACTED_BY,
                            person.0
                        )));
                    }
                }
            }
        };
        if office.built_in.as_ref() == Some(&acted_by)
            || !crate::auth::office(&roster, &person.0, &acted_by)
        {
            return Err(ApiFailure::forbidden(format!(
                "{} may not act for the office of the Speaker {speaker} as {}: only the Speaker, or a secretary of the Speaker that {} runs",
                person.0,
                Address::senator(&acted_by),
                person.0
            )));
        }
        if let Some(approved_by) = event.meta.get(meta::DESK_PERSON)
            && (!roster.principal(&person.0).is_some_and(|principal| {
                principal.kind == senate_core::roster::PrincipalKind::Person
            }) || approved_by.as_str() != Some(person.0.as_str()))
        {
            return Err(ApiFailure::forbidden(
                "desk_person must name the authenticated human principal",
            ));
        }
        if let Some(raw_auth) = event.meta.get(meta::EXECUTION_AUTH) {
            let auth: senate_core::ExecutionAuthPayload = serde_json::from_value(raw_auth.clone())
                .map_err(|e| {
                    ApiFailure::bad_request(format!(
                        "meta.{} is not an execution auth payload: {e}",
                        meta::EXECUTION_AUTH
                    ))
                })?;
            // On the forwarded root itself, or as a follow-up grant in the
            // thread of a root already forwarded (checked against that root
            // in `check_execution_auth_grant`).
            let on_root = event.kind == Kind::Request
                && event.thread.is_none()
                && senate_core::Origin::of_new(event).is_some()
                && auth.target_event_id.is_none();
            let grant = event.kind == Kind::Note
                && event.thread.is_some()
                && auth.target_event_id.is_some();
            if !on_root && !grant {
                return Err(ApiFailure::bad_request(format!(
                    "meta.{} is only valid on a cross-committee forwarded request root, or as a grant in its thread naming it",
                    meta::EXECUTION_AUTH
                )));
            }
            match &auth.mode {
                senate_core::ExecutionAuthMode::Joint { .. } => {
                    return Err(ApiFailure::forbidden(
                        "joint execution authorizations are issued by the server",
                    ));
                }
                senate_core::ExecutionAuthMode::Direct => {
                    let is_human = roster
                        .principal(&person.0)
                        .is_some_and(|p| p.kind.is_person());
                    let acted_by_allowed = acted_by.name() == &person.0
                        || (office.kind == senate_core::SenatorKind::Agent
                            && office.speaker_here() == Some(&acted_by)
                            && roster.owner_of(&acted_by) == Some(&person.0));
                    let desk_matches = event.meta.get(meta::DESK_PERSON).and_then(|v| v.as_str())
                        == Some(person.0.as_str());
                    if !is_human
                        || !acted_by_allowed
                        || auth.authorized_by != person.0
                        || !desk_matches
                    {
                        return Err(ApiFailure::forbidden(
                            "direct execution_auth must be issued by the authenticated human principal and match meta.desk_person",
                        ));
                    }
                }
                senate_core::ExecutionAuthMode::SecretaryProxy { secretary } => {
                    if &acted_by != secretary {
                        return Err(ApiFailure::forbidden(
                            "secretary_proxy execution_auth must be written by the named secretary",
                        ));
                    }
                    if !roster.is_active_execution_proxy(secretary, chrono::Utc::now()) {
                        return Err(ApiFailure::forbidden(format!(
                            "{} does not hold an active execution proxy grant",
                            Address::senator(secretary)
                        )));
                    }
                    let owner_person = office
                        .desk_owner()
                        .filter(|owner| {
                            roster
                                .principal(owner.name())
                                .is_some_and(|p| p.kind.is_person())
                        })
                        .map(|owner| owner.name());
                    if owner_person != Some(&auth.authorized_by) {
                        return Err(ApiFailure::forbidden(
                            "secretary_proxy authorized_by must match the Speaker's human principal",
                        ));
                    }
                    crate::auth::rely(crate::auth::Grant::Proxy {
                        secretary: secretary.clone(),
                        authorized_by: auth.authorized_by.clone(),
                    });
                }
            }
        }
        // Who asked for the person's in-person act: on that act only (its
        // `desk_person` was checked above to be this person).
        if let Some(initiated) = event.meta.get(meta::INITIATED_BY) {
            let in_person = event.meta.contains_key(meta::DESK_PERSON)
                && senate_core::ExecutionAuthPayload::of_new(event)
                    .is_none_or(|auth| auth.mode == senate_core::ExecutionAuthMode::Direct);
            let initiated = initiated
                .as_str()
                .and_then(|s| s.parse::<SenatorName>().ok())
                .filter(|secretary| {
                    office.works_desk(secretary)
                        && crate::auth::office(&roster, &person.0, secretary)
                });
            if !in_person || initiated.is_none() {
                return Err(ApiFailure::forbidden(format!(
                    "meta.{} names a desk secretary of the person acting in person (meta.desk_person, direct execution_auth)",
                    meta::INITIATED_BY
                )));
            }
        }
        event.meta.insert(
            meta::ACTED_BY.into(),
            serde_json::Value::String(acted_by.to_string()),
        );
        Ok(())
    }

    /// Like [`Context::act_as`], for a connection rather than a write: a
    /// stream, a cursor, a heartbeat. Besides the senators `person` may act
    /// as, an agent working the Speaker's desk that `person` runs: the
    /// session working the desk follows this Senate's log with its own
    /// cursors and presence. Should the roster refuse it, it is still let
    /// in.
    pub(crate) async fn connect_as(
        &self,
        person: &Person,
        senator: &SenatorName,
    ) -> Result<(), ApiFailure> {
        let roster = self.hub.roster_now();
        let works_desk = roster.office().is_some_and(|office| {
            office.agent_workers().any(|w| w == senator)
                && roster.owner_of(senator) == Some(&person.0)
        });
        match self.act_as(person, senator).await {
            Err(_) if works_desk => Ok(()),
            result => result,
        }
    }

    /// Like [`Context::connect_as`], for a request that may name no
    /// senator: it is then the person's own.
    pub(crate) async fn act_as_or_self(
        &self,
        person: &Person,
        senator: Option<SenatorName>,
    ) -> Result<SenatorName, ApiFailure> {
        let senator = match senator {
            Some(senator) => senator,
            None => SenatorName::new(person.0.clone())
                .map_err(|e| ApiFailure::forbidden(e.to_string()))?,
        };
        self.connect_as(person, &senator).await?;
        Ok(senator)
    }
}
