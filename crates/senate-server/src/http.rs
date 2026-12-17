//! The HTTP/SSE API, exactly as `senate_core::api` documents it.

mod chat_sim;
mod committee_seat;
mod compression;
mod conference;
mod discovery;
mod governance;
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
use senate_core::alias::CommitteeAliases;
use senate_core::api::{
    AppendResponse, CheckpointQuery, Cursor, CursorQuery, DEFAULT_SEARCH, EPOCH_HEADER, EventsPage,
    EventsQuery, Heartbeat, MAX_SEARCH, Me, MemoryQuery, MemoryResults, PresencePage, ResolveQuery,
    Resolved, SSE_CONFERENCES, SSE_EVENT, SSE_OFFICE, SSE_PING, SearchQuery, SearchResults,
    StreamQuery, ThreadsPage, ThreadsQuery,
};
use senate_core::{
    Address, Brief, CheckpointRecord, CommitteeId, Hub, Name, NewEvent, SenatorName, Seq,
};

use crate::auth::bearer_token;
pub(crate) use crate::ops::{
    ApiFailure, Context, Frame, Person, committee_id, reject_cursor_ahead, seat_duty,
};

/// The router's state: what every operation needs ([`Context`], which it
/// dereferences to), and what only the HTTP routes use.
#[derive(Clone)]
pub(crate) struct AppState {
    pub(crate) ops: Context,
    pub(crate) cards: Option<Arc<senate_observe::Registry>>,
    pub(crate) triggers: Arc<crate::hub::triggers::Triggers>,
    pub(crate) orders: Arc<crate::hub::orders::OrderEngine>,
    pub(crate) bound: std::net::SocketAddr,
    pub(crate) workers: Option<std::sync::Arc<worker::Book>>,
    /// The log's epoch, as stamped on every response.
    pub(crate) epoch_header: HeaderValue,
    /// The chat gateway, for simulated chat.
    pub(crate) simulator: Option<Arc<dyn senate_core::chat_sim::ChatSimulator>>,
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
    if !state.triggers.hooks.is_empty() {
        routes = routes.route(
            "/v1/webhooks/{name}",
            post(triggers::webhook).layer(axum::extract::DefaultBodyLimit::max(
                senate_core::trigger::BODY_LIMIT,
            )),
        );
    }
    routes
        .route(senate_core::trigger::ADMIN_PATH, post(triggers::admin))
        .route("/healthz", get(|| async { "ok" }))
        .route(senate_core::worker::ADMIN_PATH, post(worker::admin))
        .merge(worker::routes(state.bound))
        .route(senate_core::api::DIRECTORY_PATH, get(discovery::directory))
        .route(
            senate_core::api::FEDERATION_MEMORY_PATH,
            get(discovery::memory),
        )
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
        .route("/v1/committees/{committee}/threads", get(threads))
        .route("/v1/committees/{committee}/presence", get(presence))
        .route(
            "/v1/committees/{committee}/batch-context",
            get(batch_context),
        )
        .route("/v1/committees/{committee}/seat-grants", get(seat_grants))
        .route("/v1/committees/{committee}/delegation", get(delegation))
        .route(
            "/v1/committees/{committee}/delegation/preview",
            get(delegation_preview),
        )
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
        .route(
            senate_core::api::SECRETARY_WORK_PATH,
            post(secretary_work::work),
        )
        .route(
            senate_core::api::SECRETARY_REMINDERS_PATH,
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

/// A capability installed only on the private router cloned by the server.
#[derive(Clone)]
pub(crate) struct LocalPerson(pub Name);

/// In-process agent seat. Authenticates its owner without granting machine-only routes.
#[derive(Clone)]
pub(crate) struct ManagedOwner(pub Name);

impl FromRequestParts<AppState> for Person {
    type Rejection = ApiFailure;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &AppState,
    ) -> Result<Self, Self::Rejection> {
        if let Some(person) = parts.extensions.get::<LocalPerson>() {
            return Ok(Person(person.0.clone()));
        }
        if let Some(owner) = parts.extensions.get::<ManagedOwner>() {
            return Ok(Person(owner.0.clone()));
        }
        let token = parts
            .headers
            .get(header::AUTHORIZATION)
            .and_then(|value| value.to_str().ok())
            .and_then(bearer_token);
        crate::ops::identify(state, token).await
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
        let Some(raw) = parts.headers.get(senate_core::api::CALLER_COMMITTEE_HEADER) else {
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
    committee_id(&raw)
}

/// Cursor names are short slugs: `delivered`, `read`, ...
fn cursor_name(raw: &str) -> Result<&str, ApiFailure> {
    let valid = !raw.is_empty()
        && raw.len() <= 64
        && raw
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    if valid {
        Ok(raw)
    } else {
        Err(ApiFailure::bad_request(format!(
            "cursor name must be 1-64 chars of [A-Za-z0-9_-]: {raw:?}"
        )))
    }
}

fn cursor_path(
    path: Result<Path<(String, String)>, PathRejection>,
) -> Result<(CommitteeId, String), ApiFailure> {
    let Path((committee, name)) = path.map_err(|e| ApiFailure::bad_request(e.body_text()))?;
    let name = cursor_name(&name)?.to_string();
    Ok((committee_id(&committee)?, name))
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
) -> Result<Json<senate_core::api::SenatorAliases>, ApiFailure> {
    let aliases = filtered_aliases(&state, &person, caller.0.as_ref()).await?;
    Ok(Json(aliases.flat()))
}

/// Every committee's aliases visible to the caller.
async fn committee_aliases(
    State(state): State<AppState>,
    person: Person,
    caller: CallerCommittee,
) -> Result<Json<CommitteeAliases>, ApiFailure> {
    Ok(Json(
        filtered_aliases(&state, &person, caller.0.as_ref()).await?,
    ))
}

async fn filtered_aliases(
    state: &AppState,
    person: &Person,
    caller: Option<&CommitteeId>,
) -> Result<CommitteeAliases, ApiFailure> {
    let mut aliases = state.hub.aliases().await;
    let committees: Vec<CommitteeId> = aliases
        .iter()
        .map(|q| q.committee)
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .collect();
    let mut allowed = std::collections::BTreeSet::new();
    for committee in committees {
        if state
            .hub
            .can_access_committee(&person.0, &committee, caller)
            .await?
        {
            allowed.insert(committee);
        }
    }
    aliases.retain_committees(|c| allowed.contains(c));
    Ok(aliases)
}

async fn set_alias(
    State(state): State<AppState>,
    person: Person,
    Path(primary): Path<SenatorName>,
    body: Result<Json<senate_core::api::SetAlias>, JsonRejection>,
) -> Result<Json<SenatorName>, ApiFailure> {
    let request = json_body(body)?;
    if !primary.is_session_name() || primary == person.0 {
        return Err(ApiFailure::bad_request(
            "an alias needs a coding session's primary senator ID",
        ));
    }
    let roster = state.hub.roster_now();
    let runs_it = roster.may_act_as(&person.0, &primary);
    // Only when the person does not run it does the office's grant count.
    let office = || {
        request.acted_by.as_ref().is_some_and(|agent| {
            state.hub.built_in() != Some(agent) && crate::auth::office(&roster, &person.0, agent)
        })
    };
    if let Err(error) = &runs_it
        && !office()
    {
        return Err(ApiFailure::forbidden(error.to_string()));
    }
    let set = state
        .hub
        .set_alias(&person.0, &primary, request, runs_it.is_ok())
        .await?;
    Ok(Json(set.alias))
}

/// `DELETE /v1/aliases/{primary}/{alias}`: the alias while it stands for
/// `primary`, on `committee` or (an older bridge) on every committee.
async fn remove_alias(
    State(state): State<AppState>,
    person: Person,
    Path((primary, alias)): Path<(SenatorName, SenatorName)>,
    params: Result<Query<senate_core::api::RemoveAlias>, QueryRejection>,
) -> Result<StatusCode, ApiFailure> {
    let params = query(params)?;
    if !state
        .hub
        .may_remove_alias(&person.0, &primary, params.acted_by.as_ref())
    {
        return Err(ApiFailure::forbidden(format!(
            "{} cannot remove an alias for {primary}",
            person.0
        )));
    }
    state
        .hub
        .remove_alias(
            &person.0,
            &primary,
            &alias,
            params.committee.as_ref(),
            params.acted_by.as_ref(),
        )
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

/// `GET .../batch-context`: what a bridge re-checks a granted batch
/// dispatch against just before it hands it over
/// ([`senate_core::delivery_check`]): the plan's thread and the dispatch's
/// own as stored now, the people and the agents seated now.
async fn batch_context(
    State(state): State<AppState>,
    person: Person,
    caller: CallerCommittee,
    path: Result<Path<String>, PathRejection>,
    params: Result<Query<senate_core::BatchContextQuery>, QueryRejection>,
) -> Result<Json<senate_core::BatchContext>, ApiFailure> {
    let committee = committee_path(path)?;
    state
        .require_committee_access(&person, &committee, caller.0.as_ref())
        .await?;
    let params = query(params)?;
    let roster = state.hub.roster().await?;
    Ok(Json(senate_core::BatchContext {
        plan_thread: state.hub.thread(&committee, params.plan_root).await?,
        dispatch_thread: state.hub.thread(&committee, params.dispatch).await?,
        people: roster.human_people(),
        agents: roster.agents(),
    }))
}

#[derive(serde::Deserialize)]
struct DelegationQuery {
    seq: senate_core::Seq,
}

async fn delegation_preview(
    State(state): State<AppState>,
    person: Person,
    caller: CallerCommittee,
    path: Result<Path<String>, PathRejection>,
    params: Result<Query<DelegationQuery>, QueryRejection>,
) -> Result<Json<senate_core::delegation::AuthorizationPreview>, ApiFailure> {
    let committee = committee_path(path)?;
    state
        .require_committee_access(&person, &committee, caller.0.as_ref())
        .await?;
    let event = state
        .hub
        .get(&committee, query(params)?.seq)
        .await?
        .ok_or_else(|| ApiFailure::bad_request("no such thread"))?;
    let history = state
        .hub
        .thread(&committee, event.thread.unwrap_or(event.seq))
        .await?;
    let root = history
        .first()
        .ok_or_else(|| ApiFailure::bad_request("no root"))?;
    let budget = if let Some(prior) = history
        .iter()
        .find(|e| senate_core::ExecutionAuthPayload::grant_of(e).is_some())
    {
        prior
            .meta
            .get(senate_core::meta::DELEGATION_BUDGET)
            .and_then(|v| serde_json::from_value(v.clone()).ok())
    } else {
        crate::delegation::offered_budget(&state.hub, root, &state.hub.roster().await?, &person.0)
            .await?
    };
    Ok(Json(senate_core::delegation::AuthorizationPreview {
        root_id: root.id.clone(),
        budget,
    }))
}

async fn delegation(
    State(state): State<AppState>,
    person: Person,
    caller: CallerCommittee,
    path: Result<Path<String>, PathRejection>,
    params: Result<Query<DelegationQuery>, QueryRejection>,
) -> Result<Json<Option<senate_core::DelegationPermit>>, ApiFailure> {
    let committee = committee_path(path)?;
    state
        .require_committee_access(&person, &committee, caller.0.as_ref())
        .await?;
    Ok(Json(
        state
            .hub
            .delegation(&committee, query(params)?.seq, &person.0)
            .await?,
    ))
}

/// `GET .../seat-grants`: folded seat grants on a committee.
async fn seat_grants(
    State(state): State<AppState>,
    person: Person,
    caller: CallerCommittee,
    path: Result<Path<String>, PathRejection>,
) -> Result<Json<senate_core::SeatGrantsPage>, ApiFailure> {
    let committee = committee_path(path)?;
    state
        .require_committee_access(&person, &committee, caller.0.as_ref())
        .await?;
    let roster = state.hub.roster().await?;
    let fold = state.hub.seat_grants(&committee).await?;
    Ok(Json(senate_core::SeatGrantsPage {
        committee,
        head: fold.head(),
        grants: fold.records_with_roster(&roster),
    }))
}

async fn me(
    State(state): State<AppState>,
    person: Person,
    caller: CallerCommittee,
) -> Result<Json<Me>, ApiFailure> {
    crate::ops::me(&state, &person, caller.0.as_ref())
        .await
        .map(Json)
}

async fn append(
    State(state): State<AppState>,
    person: Person,
    caller: CallerCommittee,
    local: Option<axum::Extension<LocalPerson>>,
    path: Result<Path<String>, PathRejection>,
    body: Result<Json<NewEvent>, JsonRejection>,
) -> Result<Json<AppendResponse>, ApiFailure> {
    let committee = committee_path(path)?;
    let event = json_body(body)?;
    crate::ops::append(
        &state,
        &person,
        caller.0.as_ref(),
        local.is_some(),
        committee,
        event,
    )
    .await
    .map(Json)
}

async fn events(
    State(state): State<AppState>,
    person: Person,
    caller: CallerCommittee,
    path: Result<Path<String>, PathRejection>,
    params: Result<Query<EventsQuery>, QueryRejection>,
) -> Result<Json<EventsPage>, ApiFailure> {
    let committee = committee_path(path)?;
    crate::ops::events(&state, &person, caller.0.as_ref(), committee, query(params))
        .await
        .map(Json)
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
) -> Result<Response, ApiFailure> {
    let committee = committee_path(path)?;
    let watch_conferences = headers
        .get(senate_core::api::WATCH_CONFERENCES_HEADER)
        .is_some_and(|value| value == "1");
    let feed = crate::ops::subscribe(
        &state,
        &person,
        caller.0.as_ref(),
        committee,
        crate::ops::Subscribe {
            params: query(params),
            last_event_id: last_event_id(&headers),
            watch_conferences,
        },
    )
    .await?;
    Ok(sse_response(feed))
}

/// A stream's frames as an SSE response, each as `senate_core::api` names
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
    }
}

async fn get_cursor(
    State(state): State<AppState>,
    person: Person,
    caller: CallerCommittee,
    path: Result<Path<(String, String)>, PathRejection>,
    params: Result<Query<CursorQuery>, QueryRejection>,
) -> Result<Json<Cursor>, ApiFailure> {
    let (committee, name) = cursor_path(path)?;
    state
        .require_committee_access(&person, &committee, caller.0.as_ref())
        .await?;
    let params = query(params)?;
    let owner = if params.peek {
        let owner = params.senator.unwrap_or(
            SenatorName::new(person.0.clone()).map_err(|e| ApiFailure::forbidden(e.to_string()))?,
        );
        state
            .hub
            .roster_now()
            .may_act_as(&person.0, &owner)
            .map_err(|e| ApiFailure::forbidden(e.to_string()))?;
        owner
    } else {
        let owner = state.act_as_or_self(&person, params.senator).await?;
        seat_duty::check_seat(&state, &committee, &owner, None).await?;
        state.hub.take_seat(&committee, &owner).await;
        owner
    };
    let seq = state.hub.owned_cursor(&committee, &owner, &name).await?;
    Ok(Json(Cursor { seq }))
}

async fn put_cursor(
    State(state): State<AppState>,
    person: Person,
    caller: CallerCommittee,
    path: Result<Path<(String, String)>, PathRejection>,
    params: Result<Query<CursorQuery>, QueryRejection>,
    body: Result<Json<Cursor>, JsonRejection>,
) -> Result<Json<Cursor>, ApiFailure> {
    let (committee, name) = cursor_path(path)?;
    state
        .require_committee_access(&person, &committee, caller.0.as_ref())
        .await?;
    let owner = state
        .act_as_or_self(&person, query(params)?.senator)
        .await?;
    let cursor = json_body(body)?;
    seat_duty::check_seat(&state, &committee, &owner, None).await?;
    state.hub.take_seat(&committee, &owner).await;
    state
        .hub
        .set_owned_cursor(&committee, &owner, &name, cursor.seq)
        .await?;
    Ok(Json(cursor))
}

async fn heartbeat(
    State(state): State<AppState>,
    person: Person,
    caller: CallerCommittee,
    path: Result<Path<String>, PathRejection>,
    body: Result<Json<Heartbeat>, JsonRejection>,
) -> Result<StatusCode, ApiFailure> {
    let committee = committee_path(path)?;
    state
        .require_committee_access(&person, &committee, caller.0.as_ref())
        .await?;
    let beat = json_body(body)?;
    if state.hub.roster_now().is_person(&beat.agent) {
        return Err(ApiFailure::bad_request(format!(
            "a heartbeat is an agent's, and {} is a person",
            beat.agent
        )));
    }
    state.connect_as(&person, &beat.agent).await?;
    if !beat.left {
        // Leaving takes no seat.
        seat_duty::check_seat(&state, &committee, &beat.agent, None).await?;
    }
    state.hub.record_heartbeat(&committee, beat).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn search(
    State(state): State<AppState>,
    person: Person,
    caller: CallerCommittee,
    path: Result<Path<String>, PathRejection>,
    params: Result<Query<SearchQuery>, QueryRejection>,
) -> Result<Json<SearchResults>, ApiFailure> {
    let committee = committee_path(path)?;
    state
        .require_committee_access(&person, &committee, caller.0.as_ref())
        .await?;
    let params = query(params)?;
    if params.q.trim().is_empty() {
        return Err(ApiFailure::bad_request("q must name at least one term"));
    }
    let limit = params.limit.unwrap_or(DEFAULT_SEARCH).clamp(1, MAX_SEARCH);
    let events = state.hub.search(&committee, &params.q, limit).await?;
    Ok(Json(SearchResults { events }))
}

async fn memory(
    State(state): State<AppState>,
    person: Person,
    caller: CallerCommittee,
    path: Result<Path<String>, PathRejection>,
    params: Result<Query<MemoryQuery>, QueryRejection>,
) -> Result<Json<MemoryResults>, ApiFailure> {
    let committee = committee_path(path)?;
    state
        .require_committee_access(&person, &committee, caller.0.as_ref())
        .await?;
    let params = query(params)?;
    let limit = params.limit.unwrap_or(DEFAULT_SEARCH).clamp(1, MAX_SEARCH);
    let points = state
        .hub
        .memory_search(&committee, &params.q, limit, params.all)
        .await?;
    Ok(Json(MemoryResults { points }))
}

async fn brief(
    State(state): State<AppState>,
    person: Person,
    caller: CallerCommittee,
    path: Result<Path<String>, PathRejection>,
) -> Result<Json<Brief>, ApiFailure> {
    let committee = committee_path(path)?;
    state
        .require_committee_access(&person, &committee, caller.0.as_ref())
        .await?;
    Ok(Json(state.hub.brief(&committee).await?))
}

async fn presence(
    State(state): State<AppState>,
    person: Person,
    caller: CallerCommittee,
    path: Result<Path<String>, PathRejection>,
) -> Result<Json<PresencePage>, ApiFailure> {
    let committee = committee_path(path)?;
    state
        .require_committee_access(&person, &committee, caller.0.as_ref())
        .await?;
    Ok(Json(state.hub.presence(&committee).await?))
}

async fn latest_checkpoint(
    State(state): State<AppState>,
    person: Person,
    caller: CallerCommittee,
    path: Result<Path<String>, PathRejection>,
    params: Result<Query<CheckpointQuery>, QueryRejection>,
) -> Result<Json<CheckpointRecord>, ApiFailure> {
    let committee = committee_path(path)?;
    state
        .require_committee_access(&person, &committee, caller.0.as_ref())
        .await?;
    let agent = state
        .hub
        .primary_name(&query(params)?.agent, Some(&committee))
        .await?;
    state
        .hub
        .latest_checkpoint(&committee, &agent)
        .await?
        .map(Json)
        .ok_or_else(|| {
            ApiFailure::not_found(format!(
                "{} has no checkpoint on {committee}",
                Address::senator(&agent)
            ))
        })
}

async fn threads(
    State(state): State<AppState>,
    person: Person,
    caller: CallerCommittee,
    path: Result<Path<String>, PathRejection>,
    params: Result<Query<ThreadsQuery>, QueryRejection>,
) -> Result<Json<ThreadsPage>, ApiFailure> {
    let committee = committee_path(path)?;
    state
        .require_committee_access(&person, &committee, caller.0.as_ref())
        .await?;
    let mut readable = std::collections::BTreeSet::new();
    for c in state.hub.committees().await? {
        if state
            .hub
            .can_access_committee(&person.0, &c, caller.0.as_ref())
            .await?
        {
            readable.insert(c);
        }
    }
    let params = query(params)?;
    if params.include_discussions && params.agent.is_none() {
        return Ok(Json(
            state
                .hub
                .committee_threads(&committee, &params, |dst| readable.contains(dst))
                .await?,
        ));
    }
    let board = state.hub.tasks(&committee).await?;
    let mut threads: Vec<senate_core::ThreadSummary> = match &params.agent {
        Some(agent) => board
            .threads_for(
                &state.hub.primary_name(agent, Some(&committee)).await?,
                params.state,
            )
            .into_iter()
            .cloned()
            .collect(),
        None => board.threads(params.state).into_iter().cloned().collect(),
    };
    state
        .hub
        .project_linked_downstream(&board, &mut threads, |dst| readable.contains(dst))
        .await;
    Ok(Json(ThreadsPage {
        threads,
        head: board.head(),
    }))
}

/// `GET /v1/resolve`: whether a qualified name is in this Senate, answered
/// for this Senate alone ([`ServerHub::resolve`](crate::ServerHub::resolve)).
async fn resolve(
    State(state): State<AppState>,
    person: Person,
    caller: CallerCommittee,
    params: Result<Query<ResolveQuery>, QueryRejection>,
) -> Result<Json<Resolved>, ApiFailure> {
    let params = query(params)?;
    let resolved = state
        .hub
        .resolve(&params.name, params.committee.as_ref())
        .await?;
    let resolved = match resolved {
        Resolved::Here { ref committee, .. }
            if !state
                .hub
                .can_access_committee(&person.0, committee, caller.0.as_ref())
                .await? =>
        {
            Resolved::Unknown {
                reason: format!("unknown committee {committee}"),
            }
        }
        other => other,
    };
    Ok(Json(resolved))
}
