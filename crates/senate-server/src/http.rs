//! The HTTP/SSE API, exactly as `sins::api` documents it.

mod chat_sim;
mod committee_seat;
mod compression;
mod conference;
mod discovery;
mod governance;
mod invitations;
mod joint;
mod orders;
mod roles;
mod secretary_work;
mod triggers;
pub(crate) mod worker;

use std::sync::Arc;

use axum::extract::rejection::{JsonRejection, PathRejection, QueryRejection};
use axum::extract::{FromRequestParts, Path, Query, State};
use axum::http::request::Parts;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::middleware::map_response_with_state;
use axum::response::{IntoResponse, Response, Sse, sse};
use axum::routing::{delete, get, post, put};
use axum::{Json, Router};
use chrono::SecondsFormat;
use futures::{Stream, StreamExt};
use sins::alias::CommitteeAliases;
use sins::api::{
    AppendResponse, CheckpointQuery, Cursor, CursorQuery, EPOCH_HEADER, EventsPage, EventsQuery,
    Heartbeat, Me, MemoryQuery, MemoryResults, PresencePage, ResolveQuery, Resolved,
    SSE_CONFERENCES, SSE_EVENT, SSE_OFFICE, SSE_PING, SearchQuery, SearchResults, StreamQuery,
    ThreadsPage, ThreadsQuery,
};
use sins::engine::host::procedure;
use sins::{Brief, CheckpointRecord, CommitteeId, NewEvent, SenatorName, Seq};

mod failure;
use crate::auth::bearer_token;
pub(crate) use crate::ops::{Context, Frame, Person, committee_id};
use failure::HttpFailure as ApiFailure;

/// The router's state: what every operation needs ([`Context`], which it
/// dereferences to), and what only the HTTP routes use.
#[derive(Clone)]
pub(crate) struct AppState {
    // All transports of this control plane share the decision order.
    pub(crate) handoff_decision: Arc<tokio::sync::Mutex<()>>,
    pub(crate) invitations: invitations::Invitations,
    pub(crate) store: Arc<dyn sins::storage::LogStore>,
    pub(crate) ops: Context,
    pub(crate) dispatched: crate::personal::Known,
    pub(crate) cards: Option<Arc<senate_observe::Registry>>,

    pub(crate) bound: std::net::SocketAddr,

    /// The log's epoch, as stamped on every response.
    pub(crate) epoch_header: HeaderValue,
    /// The chat gateway, for simulated chat.
    pub(crate) simulator: Option<Arc<dyn sins::chat_sim::ChatSimulator>>,
}

impl std::ops::Deref for AppState {
    type Target = Context;

    fn deref(&self) -> &Context {
        &self.ops
    }
}

pub(crate) fn router(state: AppState) -> Router {
    let epoch = state.epoch_header.clone();
    let mut routes = Router::new();
    if state.ops.has_hooks() {
        routes = routes.route(
            "/v1/webhooks/{name}",
            post(triggers::webhook).layer(axum::extract::DefaultBodyLimit::max(
                sins::trigger::BODY_LIMIT,
            )),
        );
    }
    routes
        .route(sins::trigger::ADMIN_PATH, post(triggers::admin))
        .route("/healthz", get(|| async { "ok" }))
        .route(sins::worker::ADMIN_PATH, post(worker::admin))
        .merge(worker::routes(state.bound))
        .route(sins::api::DIRECTORY_PATH, get(discovery::directory))
        .route(sins::api::FEDERATION_MEMORY_PATH, get(discovery::memory))
        .route("/v1/me", get(me))
        .route("/v1/aliases", get(list_aliases))
        .route("/v1/committee-aliases", get(committee_aliases))
        .route("/v1/aliases/{primary}", put(set_alias))
        .route("/v1/aliases/{primary}/{alias}", delete(remove_alias))
        .route(
            "/v1/committees/{committee}/events",
            post(append).get(events),
        )
        .route("/v1/committees/{committee}/stream", get(stream))
        .route(
            "/v1/committees/{committee}/cursors/{name}",
            get(get_cursor).put(put_cursor),
        )
        .route("/v1/committees/{committee}/heartbeat", post(heartbeat))
        .route(
            "/v1/committees/{committee}/archive",
            axum::routing::put(committee_seat::put_archive),
        )
        .route(
            "/v1/committees/{committee}/visibility",
            get(committee_seat::get_visibility).put(committee_seat::put_visibility),
        )
        .route(
            "/v1/committees/{committee}/seat",
            get(committee_seat::get_seat).put(committee_seat::put_seat),
        )
        .route(
            "/v1/committees/{committee}/seat-policy",
            get(committee_seat::get_seat_policy).put(committee_seat::put_seat_policy),
        )
        .route(
            "/v1/committees/{committee}/bot-seats",
            get(committee_seat::get_bot_seats).put(committee_seat::put_bot_seat),
        )
        .route(
            "/v1/committees/{committee}/proposals",
            get(governance::list),
        )
        .route(
            "/v1/committees/{committee}/proposals/{root_seq}",
            get(governance::get),
        )
        .route(
            "/v1/committees/{committee}/proposals/{root_seq}/resolve",
            post(governance::resolve),
        )
        .route(
            "/v1/committees/{committee}/agendas",
            get(governance::agendas),
        )
        .route(
            "/v1/committees/{committee}/agendas/{name}",
            put(governance::put_agenda),
        )
        .route("/v1/committees/{committee}/orders", get(orders::list))
        .route(
            "/v1/committees/{committee}/orders/{name}/run",
            post(orders::run),
        )
        .route(
            "/v1/committees/{committee}/orders/{name}/state",
            put(orders::put_state),
        )
        .route(
            "/v1/committees/{committee}/orders/{name}/matters",
            get(orders::matters),
        )
        .route(
            "/v1/committees/{committee}/orders/{name}/matters/{matter}",
            delete(orders::dismiss),
        )
        .route(
            "/v1/committees/{committee}/orders/{name}/tokens",
            post(orders::tokens),
        )
        .route(
            "/v1/committees/{committee}/orders/{name}/intake",
            post(orders::intake),
        )
        .route(
            "/v1/committees/{committee}/orders/{name}/runs/{run_id}/complete",
            post(orders::complete),
        )
        .route("/v1/orders/runs/claim", post(orders::claim))
        .route("/v1/committees/{committee}/search", get(search))
        .route("/v1/committees/{committee}/brief", get(brief))
        .route("/v1/committees/{committee}/memory", get(memory))
        .route("/v1/committees/{committee}/handoffs", post(handoffs))
        .route(
            "/v1/committees/{committee}/handoffs/resolve",
            post(resolve_task_root),
        )
        .route(
            "/v1/committees/{committee}/handoffs/inbox",
            post(handoff_inbox),
        )
        .route(
            "/v1/committees/{committee}/handoffs/decide",
            post(decide_handoff),
        )
        .route("/v1/committees/{committee}/threads", get(threads))
        .route("/v1/committees/{committee}/presence", get(presence))
        .route(
            "/v1/committees/{committee}/batch-context",
            get(batch_context),
        )
        .route("/v1/committees/{committee}/seat-grants", get(seat_grants))
        .route("/v1/committees/{committee}/delegation", get(delegation))
        .route(
            "/v1/committees/{committee}/checkpoints/latest",
            get(latest_checkpoint),
        )
        .route("/v1/committees/{committee}/docket", get(roles::docket))
        .route(
            "/v1/committees/{committee}/chair",
            get(roles::get_chair).put(roles::put_chair),
        )
        .route("/v1/secretaries", get(roles::secretaries))
        .route(
            "/v1/secretaries/{senator}",
            put(roles::put_secretaries).post(roles::put_secretaries),
        )
        .route(
            "/v1/secretary-teams/{person}/session",
            put(secretary_work::put_session),
        )
        .route(sins::api::SECRETARY_WORK_PATH, post(secretary_work::work))
        .route(
            sins::api::SECRETARY_REMINDERS_PATH,
            post(secretary_work::reminders).put(secretary_work::ack_reminder),
        )
        .route("/v1/children", get(roles::children))
        .route(
            "/v1/children/{name}",
            get(roles::get_child).put(roles::put_child),
        )
        .route("/v1/children/{name}/seats", put(roles::put_child_seats))
        .route("/v1/resolve", get(resolve))
        .route("/v1/joints", get(joint::list).post(joint::open))
        .route("/v1/joints/{name}/dissolve", post(joint::dissolve))
        .route(
            "/v1/conferences",
            get(conference::list).post(conference::create),
        )
        .route(
            "/v1/conferences/by-key/{key}",
            put(conference::create_by_key),
        )
        .route("/v1/conferences/{id}", get(conference::get))
        .route("/v1/conferences/{id}/signoff", post(conference::signoff))
        .route(
            "/v1/conferences/{id}/escalate-overdue",
            post(conference::escalate),
        )
        .route("/v1/conferences/{id}/rsvp", post(conference::rsvp))
        .route("/v1/conferences/{id}/start", post(conference::start))
        .route(
            "/v1/conferences/{id}/events",
            get(conference::events).post(conference::post_event),
        )
        .route("/v1/conferences/{id}/stream", get(conference::stream))
        .route("/v1/conferences/{id}/adjourn", post(conference::adjourn))
        .route(
            "/v1/committees/{committee}/chat/simulate",
            post(chat_sim::simulate),
        )
        .route(
            "/v1/committees/{committee}/chat/simulated",
            get(chat_sim::transcript),
        )
        .fallback(|| async { ApiFailure::not_found("no such route") })
        .method_not_allowed_fallback(|| async { ApiFailure::method_not_allowed() })
        .layer(axum::middleware::from_fn(
            |req: axum::extract::Request, next: axum::middleware::Next| {
                crate::auth::request(next.run(req))
            },
        ))
        // Outermost, so errors and fallbacks carry it too.
        .layer(map_response_with_state(epoch, stamp_epoch))
        // Outside even that: the epoch header is set before the body is
        // encoded, and a gzip request body is decoded before any handler.
        .layer(axum::middleware::from_fn(compression::gzip))
        .with_state(state)
}

/// Every response names the log's epoch ([`EPOCH_HEADER`]).
async fn stamp_epoch(State(epoch): State<HeaderValue>, mut response: Response) -> Response {
    response.headers_mut().insert(EPOCH_HEADER, epoch);
    response
}

use sins::engine::host::LocalIdentity;

impl FromRequestParts<AppState> for Person {
    type Rejection = ApiFailure;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &AppState,
    ) -> Result<Self, Self::Rejection> {
        if let Some(identity) = parts.extensions.get::<LocalIdentity>() {
            return Ok(identity.identify(state)?);
        }
        let token = parts
            .headers
            .get(header::AUTHORIZATION)
            .and_then(|value| value.to_str().ok())
            .and_then(bearer_token);
        crate::ops::identify(state, token).await.map_err(Into::into)
    }
}

/// Optional caller committee id sent via `X-Senate-Caller-Committee` by agent
/// sessions so private committees stay isolated from outside-committee agents
/// owned by the same person.
pub(crate) struct CallerCommittee(pub(crate) Option<CommitteeId>);

impl FromRequestParts<AppState> for CallerCommittee {
    type Rejection = ApiFailure;

    async fn from_request_parts(
        parts: &mut Parts,
        _state: &AppState,
    ) -> Result<Self, Self::Rejection> {
        let Some(raw) = parts.headers.get(sins::api::CALLER_COMMITTEE_HEADER) else {
            return Ok(Self(None));
        };
        let text = raw
            .to_str()
            .map_err(|_| ApiFailure::bad_request("X-Senate-Caller-Committee is not ASCII"))?
            .trim();
        if text.is_empty() {
            return Ok(Self(None));
        }
        CommitteeId::new(text)
            .map(|c| Self(Some(c)))
            .map_err(|e| ApiFailure::bad_request(format!("X-Senate-Caller-Committee: {e}")))
    }
}

fn committee_path(path: Result<Path<String>, PathRejection>) -> Result<CommitteeId, ApiFailure> {
    let Path(raw) = path.map_err(|e| ApiFailure::bad_request(e.body_text()))?;
    Ok(committee_id(&raw)?)
}

use crate::ops::common::DelegationQuery;
fn decode_path<T>(path: Result<Path<T>, PathRejection>) -> Result<T, crate::ApiFailure> {
    path.map(|Path(value)| value)
        .map_err(|err| crate::ApiFailure::bad_request(err.body_text()))
}
fn json_body<T>(body: Result<Json<T>, JsonRejection>) -> Result<T, ApiFailure> {
    body.map(|Json(value)| value)
        .map_err(|e| ApiFailure::bad_request(e.body_text()))
}

fn query<T>(query: Result<Query<T>, QueryRejection>) -> Result<T, ApiFailure> {
    query
        .map(|Query(value)| value)
        .map_err(|e| ApiFailure::bad_request(e.body_text()))
}

/// The Senate-wide view older bridges read: each alias that stands for
/// one agent ([`CommitteeAliases::flat`]).
async fn list_aliases(
    State(state): State<AppState>,
    person: Person,
    caller: CallerCommittee,
) -> Result<Json<sins::api::SenatorAliases>, ApiFailure> {
    let value = crate::ops::common::list_aliases(state.ops, person, caller.0).await?;
    Ok(Json(value))
}

async fn committee_aliases(
    State(state): State<AppState>,
    person: Person,
    caller: CallerCommittee,
) -> Result<Json<CommitteeAliases>, ApiFailure> {
    Ok(Json(
        crate::ops::common::committee_aliases(state.ops, person, caller.0).await?,
    ))
}
async fn set_alias(
    State(state): State<AppState>,
    person: Person,
    Path(primary): Path<SenatorName>,
    body: Result<Json<sins::api::SetAlias>, JsonRejection>,
) -> Result<Json<SenatorName>, ApiFailure> {
    let value = crate::ops::common::set_alias(
        state.ops,
        person,
        primary,
        json_body(body).map_err(Into::into),
    )
    .await?;
    Ok(Json(value))
}

/// `DELETE /v1/aliases/{primary}/{alias}`: the alias while it stands for
/// `primary`, on `committee` or (an older bridge) on every committee.
async fn remove_alias(
    State(state): State<AppState>,
    person: Person,
    Path((primary, alias)): Path<(SenatorName, SenatorName)>,
    params: Result<Query<sins::api::RemoveAlias>, QueryRejection>,
) -> Result<StatusCode, ApiFailure> {
    crate::ops::common::remove_alias(
        state.ops,
        person,
        primary,
        alias,
        query(params).map_err(Into::into),
    )
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

/// `GET .../batch-context`: what a bridge re-checks a granted batch
/// dispatch against just before it hands it over
/// ([`sins::delivery_check`]): the plan's thread and the dispatch's
/// own as stored now, the people and the agents seated now.
async fn batch_context(
    State(state): State<AppState>,
    person: Person,
    caller: CallerCommittee,
    path: Result<Path<String>, PathRejection>,
    params: Result<Query<sins::BatchContextQuery>, QueryRejection>,
) -> Result<Json<sins::BatchContext>, ApiFailure> {
    let value = crate::ops::common::batch_context(
        state.ops,
        person,
        caller.0,
        decode_path(path),
        query(params).map_err(Into::into),
    )
    .await?;
    Ok(Json(value))
}

/// The person's own in-process link, with the desk that settles dispatches.
#[derive(Clone)]
pub(crate) struct PersonalLink(pub(crate) crate::Personal);

async fn delegation(
    local: Option<axum::Extension<PersonalLink>>,
    State(state): State<AppState>,
    person: Person,
    caller: CallerCommittee,
    path: Result<Path<String>, PathRejection>,
    params: Result<Query<DelegationQuery>, QueryRejection>,
) -> Result<Json<Option<sins::DelegationPermit>>, ApiFailure> {
    let path = decode_path(path)?;
    let value = crate::ops::common::delegation(
        state.ops,
        person,
        caller.0,
        Ok(path.clone()),
        query(params).map_err(Into::into),
    )
    .await?;
    if let Some(axum::Extension(PersonalLink(desk))) = &local
        && let Some(permit) = &value
        && !desk
            .settled(&committee_id(&path)?, &permit.grant_id)
            .await
            .unwrap_or(false)
    {
        // An error, not a missing permit: the caller must hold and ask again.
        return Err(ApiFailure::new(
            503u16,
            "unavailable",
            "this personal request is not settled yet",
        ));
    }
    if local.is_none()
        && let Some(permit) = &value
        && state.dispatched.may_be_personal(&committee_id(&path)?)
    {
        // The kernel binds both a child and its parent permit to the
        // stored decision. For a personal grant that decision IS the root.
        // Only an ordinary Direct decision may leave this daemon.
        let committee = committee_id(&path)?;
        let Ok(Some(grant)) = state.store.get_by_id(&committee, &permit.grant_id).await else {
            return Ok(Json(None));
        };
        if !matches!(
            sins::ExecutionAuthPayload::of(&grant).map(|auth| auth.mode),
            Some(sins::ExecutionAuthMode::Direct)
        ) {
            return Ok(Json(None));
        }
    }
    Ok(Json(value))
}

/// `GET .../seat-grants`: folded seat grants on a committee.
async fn seat_grants(
    State(state): State<AppState>,
    person: Person,
    caller: CallerCommittee,
    path: Result<Path<String>, PathRejection>,
) -> Result<Json<sins::SeatGrantsPage>, ApiFailure> {
    let value =
        crate::ops::common::seat_grants(state.ops, person, caller.0, decode_path(path)).await?;
    Ok(Json(value))
}

/// `/v1/me`: [`Me`], whose body omits a person's kind as older readers
/// expect, and the kind named in [`senate_core::api::PERSON_KIND_HEADER`].
async fn me(
    State(state): State<AppState>,
    person: Person,
    caller: CallerCommittee,
) -> Result<([(&'static str, String); 1], Json<Me>), ApiFailure> {
    let me = crate::ops::me(&state, &person, caller.0.as_ref()).await?;
    let kind = senate_core::api::person_kind_header(me.person_kind);
    Ok(([(senate_core::api::PERSON_KIND_HEADER, kind)], Json(me)))
}

async fn resolve_task_root(
    State(state): State<AppState>,
    person: Person,
    caller: CallerCommittee,
    path: Result<Path<String>, PathRejection>,
    body: Result<Json<(String, sins::EventId)>, JsonRejection>,
) -> Result<Json<Option<Seq>>, ApiFailure> {
    let committee = committee_path(path)?;
    let (epoch, id) = json_body(body)?;
    let task = procedure::invoke(
        &state,
        &person,
        caller.0.as_ref(),
        sins::engine::procedure::ResolveTask {
            epoch,
            committee: committee.clone(),
            id: id.clone(),
        },
    )
    .await;
    match task {
        Ok(found) => Ok(Json(found.map(|r| r.root))),
        // 0.41.0 kept the role address. Such requests are discussions, outside
        // ResolveTask's board. Only return an index hit visible on the caller's page.
        Err(e) if e.status() == 404 && e.message() == "task unavailable" => {
            let Some(event) = state
                .store
                .get_by_id(&committee, &id)
                .await
                .map_err(|err| ApiFailure::new(500u16, "store", err.to_string()))?
            else {
                return Err(e.into());
            };
            let page = procedure::invoke(
                &state,
                &person,
                caller.0.as_ref(),
                procedure::Page(
                    committee,
                    Ok(EventsQuery {
                        after: Seq(event.seq.0.saturating_sub(1)),
                        limit: Some(1),
                    }),
                ),
            )
            .await?;
            if page.events.first().is_some_and(|r| {
                r.id == id
                    && r.kind == sins::Kind::Request
                    && r.thread.is_none()
                    && r.to == [sins::Address::Chair]
            }) {
                Ok(Json(Some(event.seq)))
            } else {
                Err(e.into())
            }
        }
        Err(e) => Err(e.into()),
    }
}

async fn handoffs(
    State(state): State<AppState>,
    person: Person,
    caller: CallerCommittee,
    path: Result<Path<String>, PathRejection>,
    body: Result<Json<Vec<Seq>>, JsonRejection>,
) -> Result<Json<Vec<(Seq, senate_core::api::HandoffView)>>, ApiFailure> {
    let committee = committee_path(path)?;
    let roots = json_body(body)?;
    if roots.len() > 128 {
        return Err(ApiFailure::bad_request("too many handoff roots"));
    }
    let mut found = Vec::new();
    for root in roots {
        if let Some(info) = procedure::invoke(
            &state,
            &person,
            caller.0.as_ref(),
            sins::engine::procedure::ReadHandoff(committee.clone(), root),
        )
        .await?
        {
            found.push((root, handoff_view(&state, &committee, root, info).await?));
        }
    }
    Ok(Json(found))
}

async fn handoff_view(
    state: &AppState,
    committee: &CommitteeId,
    root: Seq,
    info: sins::api::HandoffInfo,
) -> Result<senate_core::api::HandoffView, ApiFailure> {
    // Read only the same committee after ReadHandoff checked access.
    let mut refusal = None;
    if info.accepted.is_none() && info.lapsed.is_some() {
        let events = state
            .store
            .thread(committee, root)
            .await
            .map_err(|e| ApiFailure::new(500u16, "store", e.to_string()))?;
        let id = decision_id(committee, root, "refuse");
        for event in events {
            if event.id == id
                && event.from.as_senator() == Some(&info.chair)
                && let Some(status) = sins::StatusPayload::of(&event)
                && status.state == sins::StatusState::Archived
            {
                refusal = status.reason;
                break;
            }
            if event.kind == sins::Kind::Answer
                && event.is_chair_discussion()
                && event.from == sins::Address::Committee
                && event
                    .on_behalf_of
                    .as_ref()
                    .and_then(sins::Address::as_senator)
                    == Some(&info.chair)
                && let Some(origin) = sins::Origin::of(&event)
                && let Some(source) = origin.locator.committee()
                && event.id == relayed_refusal_id(source, origin.thread, event.id.timestamp_ms())
            {
                refusal = Some(event.body);
            }
        }
    }
    Ok(senate_core::api::HandoffView {
        info,
        refusal,
        listing: None,
    })
}

#[derive(serde::Deserialize)]
struct InboxQuery {
    agent: Option<sins::SenatorName>,
    #[serde(default)]
    handoffs_only: bool,
}

async fn handoff_inbox(
    State(state): State<AppState>,
    person: Person,
    caller: CallerCommittee,
    path: Result<Path<String>, PathRejection>,
    params: Result<Query<InboxQuery>, QueryRejection>,
    body: Result<Json<i64>, JsonRejection>,
) -> Result<Json<senate_core::api::InboxPage>, ApiFailure> {
    let committee = committee_path(path)?;
    let since = json_body(body)?;
    let InboxQuery {
        agent,
        handoffs_only,
    } = query(params)?;
    // ReadHandoffs checks the same person, committee and caller scope.
    let mut threads = if handoffs_only {
        Vec::new()
    } else {
        crate::ops::threads(
            &state,
            &person,
            caller.0.as_ref(),
            committee.clone(),
            Ok(Default::default()),
        )
        .await?
        .threads
    };
    use sins::api::HandoffDirection::{Received, Sent};
    let since = chrono::DateTime::from_timestamp(since, 0)
        .ok_or_else(|| ApiFailure::bad_request("invalid handoff time"))?;
    let entries = procedure::invoke(
        &state,
        &person,
        caller.0.as_ref(),
        sins::engine::procedure::ReadHandoffs {
            committee: committee.clone(),
            since,
        },
    )
    .await?;
    let ordinary: std::collections::BTreeSet<_> = threads
        .iter()
        .filter(|t| t.state != sins::StatusState::Archived)
        .map(|t| t.root)
        .collect();
    let mut handoffs = Vec::new();
    let mut ended = std::collections::BTreeSet::new();
    // One that ended before `since` is not among the entries, but its task
    // may still look open on the board.
    let listed: std::collections::BTreeSet<_> = entries.iter().map(|e| e.root).collect();
    for t in &threads {
        if t.kind != sins::Kind::Request
            || t.state == sins::StatusState::Archived
            || listed.contains(&t.root)
        {
            continue;
        }
        let root = state
            .store
            .get(&committee, t.root)
            .await
            .map_err(|e| ApiFailure::new(500u16, "store", e.to_string()))?;
        if root.is_some_and(|e| sins::Handoff::of(&e).is_some())
            && procedure::invoke(
                &state,
                &person,
                caller.0.as_ref(),
                sins::engine::procedure::ReadHandoff(committee.clone(), t.root),
            )
            .await?
            .is_some_and(|info| info.accepted.is_none() && info.lapsed.is_some())
        {
            ended.insert(t.root);
        }
    }
    for entry in entries {
        let root = entry.root;
        let local_sender = entry.direction == Sent || entry.peer.is_none();
        let for_sender = local_sender && agent.as_ref().is_none_or(|a| a == &entry.from);
        if entry.direction == Sent && !for_sender {
            continue;
        }
        if entry.settled.is_some() {
            if entry.direction == Received && entry.info.accepted.is_none() {
                ended.insert(root);
            }
            // Accepted work stays on the ordinary board. Closing it later
            // does not notify the sender of the same acceptance again.
            if !for_sender
                || (entry.info.accepted.is_some()
                    && entry.info.lapsed == Some(sins::HandoffLapse::Closed))
            {
                continue;
            }
        }
        if !entry.info.delivered {
            // SINS deliberately retains missing copies for retries even
            // after the sender has closed its own discussion.
            let events = state
                .store
                .thread(&committee, root)
                .await
                .map_err(|e| ApiFailure::new(500u16, "store", e.to_string()))?;
            if events.iter().any(|e| {
                sins::StatusPayload::of(e).is_some_and(|s| s.state == sins::StatusState::Archived)
            }) {
                continue;
            }
        }
        let mut view = if entry.info.lapsed == Some(sins::HandoffLapse::Closed) {
            handoff_view(&state, &committee, root, entry.info).await?
        } else {
            senate_core::api::HandoffView {
                info: entry.info,
                refusal: None,
                listing: None,
            }
        };
        view.listing = Some(senate_core::api::HandoffListing {
            standalone: !ordinary.contains(&root) || ended.contains(&root),
            direction: entry.direction,
            peer: entry.peer,
            from: entry.from,
            title: entry.title,
            settled: entry.settled,
        });
        handoffs.push((root, view));
    }
    threads.retain(|t| t.state != sins::StatusState::Archived && !ended.contains(&t.root));
    Ok(Json(senate_core::api::InboxPage { threads, handoffs }))
}

// Mirrors SINS chair_discussion::copy_id. The copy carries the source
// timestamp in its own ID and the receiving root in its recorded origin.
fn relayed_refusal_id(source: &CommitteeId, root: Seq, ms: u64) -> sins::EventId {
    let answer = decision_id(source, root, "answer");
    sins::EventId::derived(ms, &format!("chair-discussion:{source}:{answer}"))
}

fn decision_id(c: &CommitteeId, root: Seq, step: &str) -> sins::EventId {
    sins::EventId::derived(0, &format!("handoff-{step}:{c}:{root}"))
}

async fn decide_handoff(
    State(state): State<AppState>,
    person: Person,
    caller: CallerCommittee,
    path: Result<Path<String>, PathRejection>,
    body: Result<Json<(Seq, SenatorName, Option<String>)>, JsonRejection>,
) -> Result<Json<AppendResponse>, ApiFailure> {
    let committee = committee_path(path)?;
    let (root, chair, refusal) = json_body(body)?;
    let _turn = state.handoff_decision.lock().await;
    if let Some(reason) = refusal {
        let reason = reason.trim();
        if reason.is_empty() {
            return Err(ApiFailure::bad_request("refusal reason required"));
        }
        let caller = caller.0.as_ref();
        let info = procedure::invoke(
            &state,
            &person,
            caller,
            sins::engine::procedure::ReadHandoff(committee.clone(), root),
        )
        .await?
        .ok_or_else(|| ApiFailure::bad_request("no handoff here"))?;
        if info.chair != chair
            || info.accepted.is_some()
            || !info.delivered
            || !matches!(info.lapsed, None | Some(sins::HandoffLapse::Closed))
        {
            return Err(ApiFailure::new(
                409u16,
                "handoff_conflict",
                "request is not waiting for this chair",
            ));
        }
        let id = decision_id(&committee, root, "refuse");
        let event = state
            .store
            .get(&committee, root)
            .await
            .map_err(|e| ApiFailure::new(500u16, "store", e.to_string()))?
            .ok_or_else(|| ApiFailure::bad_request("missing root"))?;
        let from = sins::Address::senator(&chair);
        if event.to != [from.clone()]
            || (info.lapsed.is_some()
                && state
                    .store
                    .get_by_id(&committee, &id)
                    .await
                    .map_err(|e| ApiFailure::new(500u16, "store", e.to_string()))?
                    .is_none())
        {
            return Err(ApiFailure::new(
                409u16,
                "handoff_conflict",
                "request is not awaiting acceptance here",
            ));
        }
        let close = sins::api::ThreadOperation::Close {
            hold: false,
            decision: None,
            reason: Some(reason.to_owned()),
        };
        let result = procedure::invoke(
            &state,
            &person,
            caller,
            procedure::Write(
                committee.clone(),
                close.append_command(committee.clone(), from.clone(), root, id),
            ),
        )
        .await?;
        // Replaying the same close repairs an interrupted return message.
        if let Some(recipient) = event.on_behalf_of.filter(|_| info.handoff.source.is_some()) {
            let answer = NewEvent::new(committee.clone(), sins::Kind::Answer, from, reason)
                .with_id(decision_id(&committee, root, "answer"))
                .in_thread(root)
                .to(recipient);
            procedure::invoke(&state, &person, caller, procedure::Write(committee, answer))
                .await
                .map_err(|e| ApiFailure::new(502u16,"handoff_return_pending",format!("Refusal recorded. Repeat the refusal with the same reason to retry delivery. {}",e.message())))?;
        }
        return Ok(Json(result));
    }
    procedure::invoke(
        &state,
        &person,
        caller.0.as_ref(),
        sins::engine::procedure::AcceptHandoff {
            committee,
            root,
            chair,
        },
    )
    .await
    .map(Json)
    .map_err(Into::into)
}

async fn append(
    State(state): State<AppState>,
    person: Person,
    caller: CallerCommittee,
    path: Result<Path<String>, PathRejection>,
    body: Result<Json<NewEvent>, JsonRejection>,
) -> Result<Json<AppendResponse>, ApiFailure> {
    let committee = committee_path(path)?;
    let event = json_body(body)?;
    if event
        .meta
        .get(senate_core::api::ThreadOperation::META_KEY)
        .and_then(|op| op.get("action"))
        .and_then(|v| v.as_str())
        == Some("delegate")
    {
        return Err(ApiFailure::forbidden(
            "Delegation budgets have been retired / 已取消委派额度",
        ));
    }
    procedure::invoke(
        &state,
        &person,
        caller.0.as_ref(),
        procedure::Write(committee, event),
    )
    .await
    .map(Json)
    .map_err(Into::into)
}

async fn events(
    State(state): State<AppState>,
    person: Person,
    caller: CallerCommittee,
    path: Result<Path<String>, PathRejection>,
    params: Result<Query<EventsQuery>, QueryRejection>,
) -> Result<Json<EventsPage>, ApiFailure> {
    let committee = committee_path(path)?;
    procedure::invoke(
        &state,
        &person,
        caller.0.as_ref(),
        procedure::Page(committee, query(params).map_err(Into::into)),
    )
    .await
    .map(Json)
    .map_err(Into::into)
}

fn last_event_id(headers: &HeaderMap) -> Result<Option<Seq>, ApiFailure> {
    let Some(value) = headers.get("last-event-id") else {
        return Ok(None);
    };
    let text = value
        .to_str()
        .map_err(|_| ApiFailure::bad_request("Last-Event-ID is not ASCII"))?
        .trim();
    if text.is_empty() {
        return Ok(None);
    }
    text.parse()
        .map(Some)
        .map_err(|_| ApiFailure::bad_request(format!("Last-Event-ID must be a seq: {text:?}")))
}

async fn stream(
    State(state): State<AppState>,
    person: Person,
    caller: CallerCommittee,
    path: Result<Path<String>, PathRejection>,
    params: Result<Query<StreamQuery>, QueryRejection>,
    headers: HeaderMap,
    local: Option<axum::Extension<LocalIdentity>>,
) -> Result<Response, ApiFailure> {
    let committee = committee_path(path)?;
    let watch_conferences = headers
        .get(sins::api::WATCH_CONFERENCES_HEADER)
        .is_some_and(|value| value == "1");
    let params = query(params).map_err(Into::into);
    let agent = params.as_ref().ok().and_then(|p| p.senator.clone());
    let feed = procedure::invoke(
        &state,
        &person,
        caller.0.as_ref(),
        procedure::Open(
            committee.clone(),
            procedure::Subscribe {
                params,
                last_event_id: last_event_id(&headers).map_err(Into::into),
                watch_conferences,
            },
        ),
    )
    .await?;
    let owner = person.into_name();
    let Some(agent) = agent.filter(|a| a.name() != &owner) else {
        return Ok(sse_response(feed));
    };
    let connection = invitations::Connection {
        ctx: state.ops,
        owner,
        committee,
        local: local.map(|identity| identity.0),
        authorization: headers.get(header::AUTHORIZATION).cloned(),
    };
    Ok(sse_response(
        feed.inspect(connection.watch(&state.invitations, agent)),
    ))
}

/// A stream's frames as an SSE response, each as `sins::api` names
/// it. A frame that does not serialize ends the response: the client
/// reconnects with `Last-Event-ID`.
pub(super) fn sse_response(feed: impl Stream<Item = Frame> + Send + 'static) -> Response {
    let events = feed.scan((), |(), frame| std::future::ready(sse_event(frame)));
    let mut response = Sse::new(events.map(Ok::<_, std::convert::Infallible>)).into_response();
    // Ask reverse proxies not to buffer the stream.
    response
        .headers_mut()
        .insert("x-accel-buffering", HeaderValue::from_static("no"));
    response
}

fn sse_event(frame: Frame) -> Option<sse::Event> {
    match frame {
        Frame::Event(event) => match serde_json::to_string(&*event) {
            Ok(json) => Some(
                sse::Event::default()
                    .event(SSE_EVENT)
                    .id(event.seq.to_string())
                    .data(json),
            ),
            Err(error) => {
                tracing::error!(%error, seq = %event.seq, "event does not serialize; closing stream");
                None
            }
        },
        // The office carries no id: it is not of the log, and the
        // client's `Last-Event-ID` stays the last event's.
        Frame::Office(office) => match serde_json::to_string(&office) {
            Ok(json) => Some(sse::Event::default().event(SSE_OFFICE).data(json)),
            Err(error) => {
                tracing::error!(%error, "the office does not serialize; closing stream");
                None
            }
        },
        // No SSE id: the committee cursor belongs solely to its log.
        Frame::Conferences(subscriptions) => serde_json::to_string(&subscriptions)
            .ok()
            .map(|data| sse::Event::default().event(SSE_CONFERENCES).data(data)),
        Frame::Ping(at) => Some(
            sse::Event::default()
                .event(SSE_PING)
                .data(at.to_rfc3339_opts(SecondsFormat::Millis, true)),
        ),
        _ => {
            tracing::warn!("unsupported engine frame; ending subscription");
            None
        }
    }
}

async fn get_cursor(
    State(state): State<AppState>,
    person: Person,
    caller: CallerCommittee,
    path: Result<Path<(String, String)>, PathRejection>,
    params: Result<Query<CursorQuery>, QueryRejection>,
) -> Result<Json<Cursor>, ApiFailure> {
    let value = crate::ops::common::get_cursor(
        state.ops,
        person,
        caller.0,
        decode_path(path),
        query(params).map_err(Into::into),
    )
    .await?;
    Ok(Json(value))
}

async fn put_cursor(
    State(state): State<AppState>,
    person: Person,
    caller: CallerCommittee,
    path: Result<Path<(String, String)>, PathRejection>,
    params: Result<Query<CursorQuery>, QueryRejection>,
    body: Result<Json<Cursor>, JsonRejection>,
) -> Result<Json<Cursor>, ApiFailure> {
    let value = crate::ops::common::put_cursor(
        state.ops,
        person,
        caller.0,
        decode_path(path),
        query(params).map_err(Into::into),
        json_body(body).map_err(Into::into),
    )
    .await?;
    Ok(Json(value))
}

async fn heartbeat(
    State(state): State<AppState>,
    person: Person,
    caller: CallerCommittee,
    path: Result<Path<String>, PathRejection>,
    body: Result<Json<Heartbeat>, JsonRejection>,
) -> Result<StatusCode, ApiFailure> {
    crate::ops::common::heartbeat(
        state.ops,
        person,
        caller.0,
        decode_path(path),
        json_body(body).map_err(Into::into),
    )
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn search(
    State(state): State<AppState>,
    person: Person,
    caller: CallerCommittee,
    path: Result<Path<String>, PathRejection>,
    params: Result<Query<SearchQuery>, QueryRejection>,
) -> Result<Json<SearchResults>, ApiFailure> {
    let value = crate::ops::common::search(
        state.ops,
        person,
        caller.0,
        decode_path(path),
        query(params).map_err(Into::into),
    )
    .await?;
    Ok(Json(value))
}

async fn memory(
    State(state): State<AppState>,
    person: Person,
    caller: CallerCommittee,
    path: Result<Path<String>, PathRejection>,
    params: Result<Query<MemoryQuery>, QueryRejection>,
) -> Result<Json<MemoryResults>, ApiFailure> {
    let committee = committee_path(path)?;
    crate::ops::memory(
        &state,
        &person,
        caller.0.as_ref(),
        committee,
        query(params).map_err(Into::into),
    )
    .await
    .map(Json)
    .map_err(Into::into)
}

async fn brief(
    State(state): State<AppState>,
    person: Person,
    caller: CallerCommittee,
    path: Result<Path<String>, PathRejection>,
) -> Result<Json<Brief>, ApiFailure> {
    let value = crate::ops::common::brief(state.ops, person, caller.0, decode_path(path)).await?;
    Ok(Json(value))
}

async fn presence(
    State(state): State<AppState>,
    person: Person,
    caller: CallerCommittee,
    path: Result<Path<String>, PathRejection>,
) -> Result<Json<PresencePage>, ApiFailure> {
    let value =
        crate::ops::common::presence(state.ops, person, caller.0, decode_path(path)).await?;
    Ok(Json(value))
}

async fn latest_checkpoint(
    State(state): State<AppState>,
    person: Person,
    caller: CallerCommittee,
    path: Result<Path<String>, PathRejection>,
    params: Result<Query<CheckpointQuery>, QueryRejection>,
) -> Result<Json<CheckpointRecord>, ApiFailure> {
    let value = crate::ops::common::latest_checkpoint(
        state.ops,
        person,
        caller.0,
        decode_path(path),
        query(params).map_err(Into::into),
    )
    .await?;
    Ok(Json(value))
}

async fn threads(
    State(state): State<AppState>,
    person: Person,
    caller: CallerCommittee,
    path: Result<Path<String>, PathRejection>,
    params: Result<Query<ThreadsQuery>, QueryRejection>,
) -> Result<Json<ThreadsPage>, ApiFailure> {
    let committee = committee_path(path)?;
    crate::ops::threads(
        &state,
        &person,
        caller.0.as_ref(),
        committee,
        query(params).map_err(Into::into),
    )
    .await
    .map(Json)
    .map_err(Into::into)
}

/// `GET /v1/resolve`: whether a qualified name is in this Senate, answered
/// for this Senate alone (`resolve`).
async fn resolve(
    State(state): State<AppState>,
    person: Person,
    caller: CallerCommittee,
    params: Result<Query<ResolveQuery>, QueryRejection>,
) -> Result<Json<Resolved>, ApiFailure> {
    let value = crate::ops::common::resolve(
        state.ops,
        person,
        caller.0,
        query(params).map_err(Into::into),
    )
    .await?;
    Ok(Json(value))
}
