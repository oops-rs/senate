//! Starting and stopping the server.
//!
//! [`ServerBuilder::start`] serves the HTTP API (with the `http` feature);
//! [`ServerBuilder::start_embedded`] starts the very same supervision tree,
//! writers and schedules with no listener at all. Both go through one
//! startup path (`ServerBuilder::launch`) and stop through one [`Core`].

#[cfg(feature = "http")]
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

#[cfg(feature = "http")]
use axum::http::HeaderValue;
use ractor::{Actor, ActorCell};
#[cfg(feature = "http")]
use senate_core::chat_sim::ChatSimulator;
use senate_core::{Roster, SenatorName};
use senate_log::{EngineLease, LogStore};
#[cfg(feature = "http")]
use tokio::net::TcpListener;
use tokio::sync::broadcast;
#[cfg(feature = "http")]
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

use crate::actors::presence::Presence;
use crate::actors::supervisor::{Registry, SenateSupervisor, SupervisorArgs};
use crate::auth::{Authenticate, StaticTokens};
use crate::config::{ConfigError, ServerConfig};
#[cfg(feature = "http")]
use crate::http::{self, AppState};
use crate::hub::{BROADCAST_CAPACITY, HubParts, ServerHub};
use crate::office::{self, default_built_in_name};
use crate::registry;
use crate::seats::Seats;

/// How long a shutdown waits for each stage.
const SHUTDOWN_GRACE: Duration = Duration::from_secs(10);

#[derive(Debug, thiserror::Error)]
pub enum ServerError {
    #[error("claiming the log for this server: {0}")]
    Ownership(#[source] senate_log::LogError),
    #[error(transparent)]
    Config(#[from] ConfigError),
    #[error("binding {addr}: {source}")]
    Bind {
        addr: String,
        source: std::io::Error,
    },
    #[error("starting the supervision tree: {0}")]
    Spawn(String),
    #[error("loading senator aliases: {0}")]
    Aliases(String),
    #[error("loading roster registry: {0}")]
    Registry(#[from] senate_log::LogError),
    #[error("reading the log's epoch: {0}")]
    Epoch(String),
    #[error("HTTP server: {0}")]
    Serve(std::io::Error),
    #[error("HTTP server task: {0}")]
    Join(#[from] tokio::task::JoinError),
    #[error("shutdown timed out waiting for {0}")]
    ShutdownTimeout(&'static str),
}

pub struct Server;

// Also stop the tree if the caller cancels startup at an await point.
struct Starting(Option<ActorCell>);

impl Drop for Starting {
    fn drop(&mut self) {
        if let Some(supervisor) = self.0.take() {
            supervisor.stop(None);
        }
    }
}

impl Server {
    /// Start with everything from `config`: its tokens authenticate
    /// ([`StaticTokens`]) and its roster says who exists. Shorthand for
    /// `Server::builder(config, store).start()`.
    #[cfg(feature = "http")]
    pub async fn start(
        config: ServerConfig,
        store: Arc<dyn LogStore>,
    ) -> Result<Running, ServerError> {
        Self::builder(config, store).start().await
    }

    /// A server over `store`, with the two seams a private layer may replace:
    /// [`ServerBuilder::auth`] and [`ServerBuilder::roster`].
    pub fn builder(config: ServerConfig, store: Arc<dyn LogStore>) -> ServerBuilder {
        ServerBuilder {
            config,
            store,
            auth: None,
            roster: None,
            triaged: false,
            built_in: None,
            #[cfg(feature = "http")]
            http: HttpOptions::default(),
        }
    }
}

/// Assembles a [`Server`].
///
/// - **Authentication** ([`Authenticate`]): bearer token to person. Default:
///   [`StaticTokens`] from `config.tokens`.
/// - **Roster**: the people, and the agents seated from the start. Default:
///   `config.roster`. A layer whose people live elsewhere builds the
///   [`Roster`] itself and passes it here, and can change the people while
///   the server runs with [`ServerHub::set_principals`]. Agents are seated as
///   they connect either way.
pub struct ServerBuilder {
    config: ServerConfig,
    store: Arc<dyn LogStore>,
    auth: Option<Arc<dyn Authenticate>>,
    roster: Option<Roster>,
    triaged: bool,
    built_in: Option<SenatorName>,
    #[cfg(feature = "http")]
    http: HttpOptions,
}

/// What only the HTTP transport uses.
#[cfg(feature = "http")]
#[derive(Default)]
struct HttpOptions {
    simulator: Option<Arc<dyn ChatSimulator>>,
    observe: Option<Arc<senate_observe::Registry>>,
    local_person: Option<senate_core::Name>,
    managed_owners: std::collections::BTreeSet<senate_core::Name>,
}

#[cfg(feature = "http")]
impl ServerBuilder {
    /// Prepare private transports for configured seat owners only.
    pub fn managed_owner(mut self, owner: senate_core::Name) -> Self {
        self.http.managed_owners.insert(owner);
        self
    }

    /// Permit this persona on the in-memory router only.
    pub fn local_person(mut self, person: senate_core::Name) -> Self {
        self.http.local_person = Some(person);
        self
    }
    /// Mount the machine-owned observer on its embedded loopback listener.
    pub fn observe(mut self, registry: Arc<senate_observe::Registry>) -> Self {
        self.http.observe = Some(registry);
        self
    }

    /// Serve simulated chat (`senate chat send`, [`senate_core::chat_sim`])
    /// through `simulator`, the mounted chat gateway. Without one, those
    /// requests are answered that this Senate has no chat platform.
    pub fn chat_simulator(mut self, simulator: Arc<dyn ChatSimulator>) -> Self {
        self.http.simulator = Some(simulator);
        self
    }
}

impl ServerBuilder {
    /// Authenticate with `auth` instead of the configured tokens. With this
    /// set, `config.tokens` is not read.
    pub fn auth(mut self, auth: Arc<dyn Authenticate>) -> Self {
        self.auth = Some(auth);
        self
    }

    /// Start from `roster` instead of the configured one. With this set,
    /// `config.roster` is not read.
    pub fn roster(mut self, roster: Roster) -> Self {
        self.roster = Some(roster);
        self
    }

    /// Say that a Speaker attached to this server's hub judges task roots
    /// (`/v1/me`'s [`triaged`](senate_core::api::Me::triaged)). Off by
    /// default: the server alone judges nothing, and a bridge that waited
    /// for a verdict would hold every question for nothing. Whoever attaches
    /// the built-in Speaker turns it on.
    pub fn triaged(mut self, triaged: bool) -> Self {
        self.triaged = triaged;
        self
    }

    /// Say that the daemon runs the built-in session beside this server's
    /// hub, under the flat name `name` (`None`: it does not run). It is a
    /// senator of the roster ([`Roster::with_built_in`]), run by the
    /// Speaker's principal; it is the Speaker when the configuration names
    /// it, or names no Speaker at all (an unattended root, as a Senate
    /// configured before Speakers were named had it); else it works the
    /// desk of whoever lists it as a secretary.
    pub fn built_in_session(mut self, name: Option<SenatorName>) -> Self {
        self.built_in = name;
        self
    }

    /// The older form of [`ServerBuilder::built_in_session`]: the built-in
    /// session runs under its default name, `secretary`.
    pub fn built_in_speaker(self, built_in: bool) -> Self {
        self.built_in_session(built_in.then(default_built_in_name))
    }

    /// Spawn the supervision tree over the store, bind `config.listen`, and
    /// serve the HTTP API. The returned [`Running::hub`] is the same hub the
    /// HTTP layer uses; attach the gateway and the Speaker to it.
    #[cfg(feature = "http")]
    pub async fn start(self) -> Result<Running, ServerError> {
        self.serve(None).await
    }

    /// Start on the listener already bound by a local embedded Senate.
    #[cfg(feature = "http")]
    pub async fn start_with_listener(self, listener: TcpListener) -> Result<Running, ServerError> {
        self.serve(Some(listener)).await
    }

    /// Start the server with no listener: the same supervision tree,
    /// roster and Speaker's office, engine lease, committee writers, alias
    /// migration, triage catch-up, triggers, standing orders and watchdog as
    /// `ServerBuilder::start`, but nothing bound and nothing served. A
    /// Rust host in this process calls it through
    /// [`Embedded::client`](crate::Embedded::client), with bearer tokens
    /// checked exactly as over HTTP.
    ///
    /// The HTTP-only settings (`observe`, `chat_simulator`, `local_person`,
    /// `managed_owner`) mount nothing here.
    pub async fn start_embedded(self) -> Result<crate::Embedded, ServerError> {
        #[cfg(feature = "http")]
        let machine = self.http.local_person.is_some();
        #[cfg(not(feature = "http"))]
        let machine = false;
        let launched = self.launch(machine, |_| Ok(()), async { Ok(()) }).await?;
        tracing::info!("senate server started embedded, with no listener");
        Ok(crate::Embedded::new(launched.core, launched.ops))
    }

    #[cfg(feature = "http")]
    async fn serve(mut self, listener: Option<TcpListener>) -> Result<Running, ServerError> {
        let HttpOptions {
            simulator,
            observe,
            local_person,
            managed_owners,
        } = std::mem::take(&mut self.http);
        let embedded = listener.is_some();
        let listen = self.config.listen.clone();
        let bind = async move {
            let listener = match listener {
                Some(listener) => Ok(listener),
                None => TcpListener::bind(&listen).await,
            }
            .map_err(|source| ServerError::Bind {
                addr: listen.clone(),
                source,
            })?;
            let local_addr = listener.local_addr().map_err(|source| ServerError::Bind {
                addr: listen.clone(),
                source,
            })?;
            Ok((listener, local_addr))
        };
        let epoch_header = |epoch: &str| {
            HeaderValue::from_str(epoch)
                .map_err(|_| ServerError::Epoch(format!("{epoch:?} is not a valid header value")))
        };
        let Launched {
            core,
            ops,
            store,
            triggers,
            epoch: epoch_header,
            bound: (listener, local_addr),
        } = self
            .launch(local_person.is_some(), epoch_header, bind)
            .await?;
        let hub = ops.hub.clone();
        let managed = ops.managed.clone();
        let workers = local_person
            .as_ref()
            .map(|_| Arc::new(http::worker::Book::new(store)));
        let observe = observe.filter(|registry| embedded && registry.address() == local_addr);
        let mut app = http::router(AppState {
            ops,
            cards: observe.clone(),
            triggers,
            orders: core.orders.clone(),
            bound: local_addr,
            workers,
            epoch_header,
            simulator,
        });
        let seat_transports = managed_owners
            .into_iter()
            .map(|owner| {
                let transport = LocalBridge {
                    app: app
                        .clone()
                        .layer(axum::Extension(http::ManagedOwner(owner.clone()))),
                };
                (owner, transport)
            })
            .collect();
        let local_bridge = local_person.map(|person| LocalBridge {
            app: app
                .clone()
                .layer(axum::Extension(http::LocalPerson(person))),
        });
        let observe_enabled = observe.is_some();
        if let Some(registry) = &observe {
            registry.attach_senate(Arc::new(crate::observe::Source::new(&hub, registry)));
            app = app.merge(senate_observe::router(registry.clone()));
        }
        let (stop_http, stopped) = oneshot::channel::<()>();
        let http_task = tokio::spawn(async move {
            let shutdown = async move {
                // Either an explicit shutdown or `Running` was dropped.
                if stopped.await.is_err() {
                    tracing::debug!("server handle dropped; shutting down HTTP");
                }
                if let Some(registry) = observe {
                    registry.shutdown_observation();
                }
            };
            if embedded && local_addr.ip().is_loopback() {
                serve_embedded_http(listener, app, observe_enabled, shutdown).await;
                Ok(())
            } else {
                axum::serve(listener, app)
                    .with_graceful_shutdown(shutdown)
                    .await
            }
        });
        tracing::info!(%local_addr, "senate server listening");

        Ok(Running {
            supervisor: core.supervisor.clone(),
            core,
            managed,
            seat_transports,
            local_bridge,
            hub,
            local_addr,
            stop_http: Some(stop_http),
            http_task: Some(http_task),
        })
    }

    /// The one startup path, whatever serves the result. `check_epoch` checks the
    /// log's epoch before anything starts (the HTTP layer stamps it on every
    /// response); `bind` binds the listener, if any, once the writers run
    /// and before the schedules start. A failure at either stops what had
    /// started.
    async fn launch<E, T>(
        self,
        machine: bool,
        check_epoch: impl FnOnce(&str) -> Result<E, ServerError>,
        bind: impl Future<Output = Result<T, ServerError>>,
    ) -> Result<Launched<E, T>, ServerError> {
        let Self {
            config,
            store,
            auth,
            roster,
            triaged,
            built_in,
            // The HTTP options, if any, are `serve`'s.
            ..
        } = self;
        config.validate_intervals()?;
        // Claim the actual store (which may differ from config.database_url)
        // before any registry reads, migrations or writer recovery.
        let lease = store
            .acquire_engine()
            .await
            .map_err(ServerError::Ownership)?;
        let store = lease.as_ref().map_or(store, EngineLease::store);
        let auth: Arc<dyn Authenticate> = match auth {
            Some(auth) => auth,
            // Only what is not replaced is read from, and so checked in,
            // the configuration.
            None => Arc::new(StaticTokens::new(&config.tokens)?),
        };
        let roster = match roster {
            Some(roster) => roster.to_config(),
            None => config.roster.clone(),
        };
        let (mut roster, notes) = office::settle(
            roster,
            config.parent.as_ref(),
            built_in.clone(),
            config.locale,
        )?;
        let inferred_speaker = roster.defer_inferred_speaker();
        // What was registered at runtime, over the configuration's: who
        // runs each agent, the secretaries, the child Senates.
        let loaded = load_registry(store.as_ref(), &mut roster).await?;
        let speaker = roster
            .speaker_seat(built_in.is_some())
            .map_err(|e| ConfigError::Invalid(format!("the Speaker: {e}")))?;
        if let Some(office) = roster.office() {
            tracing::info!(speaker = %office.speaker, kind = ?office.kind, desk = ?office.desk, "the Speaker's office");
        }
        let mut said = Vec::with_capacity(notes.len());
        for note in notes {
            if registry::first_time(store.as_ref(), &note.key).await {
                match note.level {
                    office::Level::Info => tracing::info!("{}", note.text),
                    office::Level::Warn => tracing::warn!("{}", note.text),
                }
            } else {
                tracing::debug!("{}", note.text);
            }
            said.push(note.text);
        }
        let aliases = registry::aliases(store.as_ref())
            .await
            .map_err(|e| ServerError::Aliases(e.to_string()))?;
        for q in aliases.iter() {
            // An alias can predate the agent's first committee event.
            reserve_name(&mut roster, &q.primary);
        }
        for q in aliases.iter() {
            if roster.knows(&q.alias) || !roster.is_agent(&q.primary) {
                return Err(ServerError::Aliases(format!(
                    "invalid stored alias {q} for {}",
                    q.primary
                )));
            }
        }
        let seats = Arc::new(Seats::new(roster));
        let epoch = store
            .epoch()
            .await
            .map_err(|e| ServerError::Epoch(e.to_string()))?;
        let checked_epoch = check_epoch(&epoch)?;

        let (events, _) = broadcast::channel(BROADCAST_CAPACITY);
        let presence = Arc::new(Presence::new(config.presence_grace()));
        let registry = Arc::new(Registry::default());
        let (supervisor, supervisor_task) = Actor::spawn(
            None,
            SenateSupervisor,
            SupervisorArgs {
                store: store.clone(),
                events: events.clone(),
                presence: presence.clone(),
                registry: registry.clone(),
                leases: config.lease_timing(),
                seats: seats.clone(),
            },
        )
        .await
        .map_err(|e| ServerError::Spawn(e.to_string()))?;
        let mut starting = Starting(Some(supervisor.get_cell()));
        tracing::info!(%epoch, "log epoch");
        let hub = Arc::new(ServerHub::new(HubParts {
            store: store.clone(),
            epoch,
            supervisor: supervisor.clone(),
            registry,
            events,
            presence,
            seats,
            locale: config.locale,
            seat_duty_policy: config.seat_duty_policy,
            delegation_policy: config.delegation,
            seat_policy: config.seat_policy.clone(),
            owners: config.owners.clone(),
            speaker,
            built_in,
            notes: said,
            children: loaded,
            aliases,
            senate: config.senate_name(),
            parent: config.parent.clone(),
        }));

        let ready = async {
            // Every committee's writer runs its presence leases, so start them all
            // now: after a restart an agent that never comes back must still go
            // `disconnected` and `absent`. Starting one also seats again the
            // agents its log has seen, so this finishes before anything is
            // served: the roster the hub hands the Speaker, and the agents
            // `/v1/me` lists, are complete from the first request.
            hub.clone()
                .start_writers()
                .await
                .map_err(|error| ServerError::Spawn(error.to_string()))?;
            // Both the registry and every committee's replay now reserve
            // historical names. Only a new name can take the default owner.
            if let Some((agent, owner)) = inferred_speaker {
                hub.act_as(&owner, &agent).await.map_err(|error| {
                    ConfigError::Invalid(format!(
                        "cannot infer the owner of Speaker {agent}: {error}. List the agent with its owner"
                    ))
                })?;
            }
            // Seats are known once the writers run: only now can the
            // Senate-wide aliases of before move to their agents' committees.
            hub.migrate_global_aliases()
                .await
                .map_err(|e| ServerError::Aliases(e.to_string()))?;
            hub.catch_up_deterministic_triage().await;

            let bound = bind.await?;

            let triggers = Arc::new(crate::hub::triggers::Triggers::new(
                &config.triggers,
                hub.clone(),
            )?);
            Ok((bound, triggers))
        }
        .await;
        let (bound, triggers) = match ready {
            Ok(ready) => ready,
            Err(error) => {
                drop(starting);
                wait_for_supervisor(supervisor_task).await?;
                return Err(error);
            }
        };
        let scheduler = triggers.start().await;
        let orders = Arc::new(crate::hub::orders::OrderEngine::new(hub.clone()));
        let order_scheduler = orders.start();
        let watchdog = crate::watchdog::Watchdog::new(hub.clone(), config.watchdog.clone()).start();
        let managed = senate_core::managed::Health::default();

        starting.0 = None;
        Ok(Launched {
            core: Core {
                lease,
                scheduler,
                order_scheduler: Some(order_scheduler),
                #[cfg(feature = "http")]
                orders,
                watchdog,
                supervisor: supervisor.get_cell(),
                supervisor_task: Some(supervisor_task),
            },
            ops: crate::ops::Context {
                hub,
                auth,
                managed,
                machine,
                ping_every: config.sse_ping_interval(),
                triaged,
                stopped: None,
            },
            store,
            triggers,
            epoch: checked_epoch,
            bound,
        })
    }
}

/// What [`ServerBuilder::launch`] started, before anything serves it.
struct Launched<E, T> {
    core: Core,
    ops: crate::ops::Context,
    /// The store the engine lease names.
    #[cfg_attr(not(feature = "http"), allow(dead_code))]
    store: Arc<dyn LogStore>,
    #[cfg_attr(not(feature = "http"), allow(dead_code))]
    triggers: Arc<crate::hub::triggers::Triggers>,
    /// What the epoch check returned.
    #[cfg_attr(not(feature = "http"), allow(dead_code))]
    epoch: E,
    /// What `bind` returned.
    #[cfg_attr(not(feature = "http"), allow(dead_code))]
    bound: T,
}

/// The supervision tree and the server's own tasks: what every way of
/// running the server stops the same way. Dropping it stops the server
/// without waiting.
pub(crate) struct Core {
    lease: Option<EngineLease>,
    scheduler: Option<JoinHandle<()>>,
    /// The standing-order engine's scheduler ([`crate::hub::orders`]).
    order_scheduler: Option<JoinHandle<()>>,
    /// For [`Running`]'s orders intake and its test clock.
    #[cfg(feature = "http")]
    orders: Arc<crate::hub::orders::OrderEngine>,
    /// The obligation watchdog ([`crate::watchdog`]), when enabled.
    watchdog: Option<JoinHandle<()>>,
    /// The root of the supervision tree.
    supervisor: ActorCell,
    supervisor_task: Option<JoinHandle<()>>,
}

impl Core {
    /// Evaluate every standing order's schedule as of `now`.
    #[cfg(feature = "http")]
    pub(crate) async fn tick_standing_orders(&self, now: chrono::DateTime<chrono::Utc>) {
        self.orders.tick(now).await;
    }

    /// Stop the trigger, standing-order and watchdog schedules.
    async fn stop_schedules(&mut self) {
        for task in [
            self.scheduler.take(),
            self.order_scheduler.take(),
            self.watchdog.take(),
        ]
        .into_iter()
        .flatten()
        {
            task.abort();
            let _ = task.await;
        }
    }

    /// Stop the supervision tree, which ends every open stream, and wait for
    /// it.
    async fn stop_tree(&mut self) -> Result<(), ServerError> {
        self.supervisor.stop(Some("shutdown".into()));
        if let Some(task) = self.supervisor_task.take() {
            wait_for_supervisor(task).await?;
        }
        Ok(())
    }

    /// Release the engine lease on the log.
    async fn release(&mut self) -> Result<(), ServerError> {
        if let Some(lease) = self.lease.take() {
            tokio::time::timeout(SHUTDOWN_GRACE, lease.release())
                .await
                .map_err(|_| ServerError::ShutdownTimeout("the log"))?;
        }
        Ok(())
    }

    /// Stop with nothing in front of the tree: the schedules, then the
    /// tree, then the lease.
    pub(crate) async fn shutdown(mut self) -> Result<(), ServerError> {
        self.stop_schedules().await;
        self.stop_tree().await?;
        self.release().await
    }
}

impl Drop for Core {
    fn drop(&mut self) {
        for task in [
            self.scheduler.take(),
            self.order_scheduler.take(),
            self.watchdog.take(),
        ]
        .into_iter()
        .flatten()
        {
            task.abort();
        }
        if self.supervisor_task.is_some() {
            // Not shut down explicitly: dropping `stop_http` starts the HTTP
            // shutdown; stop the tree so open streams end too.
            self.supervisor.stop(Some("server handle dropped".into()));
        }
    }
}

fn reserve_name(roster: &mut Roster, agent: &SenatorName) {
    if !roster.knows(agent)
        && let Ok(true) = roster.seat_again(agent.clone())
    {
        tracing::warn!(%agent, "agent reserved until its owner is restored in the roster");
    }
}

/// Recover ownership before delegation. An unreadable registry cannot
/// establish which names are new or which configured grants were revoked.
async fn load_registry(
    store: &dyn LogStore,
    roster: &mut Roster,
) -> Result<
    std::collections::BTreeMap<senate_core::Name, senate_core::api::ChildSenate>,
    senate_log::LogError,
> {
    for (agent, owner) in registry::seats(store).await? {
        if roster.built_in() == Some(&agent) {
            continue;
        }
        if let Some(owner) = owner
            && let Err(e) = roster.seat(agent.clone(), &owner)
        {
            tracing::warn!(%agent, %owner, "a kept seat is not seated again: {e}");
        }
        reserve_name(roster, &agent);
    }
    for (_, members) in registry::secretary_teams(store).await? {
        for member in members {
            reserve_name(roster, &member);
        }
    }
    for worker in registry::granted_workers(store).await? {
        reserve_name(roster, &worker);
    }
    // The checked writer always records the secretary list, even for an
    // older client omitting execution_proxies. Never apply a standalone
    // proxy record to a configured or otherwise unrelated desk.
    let mut grants = registry::execution_proxies(store).await?;
    for (principal, mut secretaries) in registry::secretaries(store).await? {
        reserve_name(roster, &principal);
        for secretary in &secretaries {
            reserve_name(roster, secretary);
        }
        secretaries.retain(|s| roster.owner_of(s).is_some() || roster.built_in() == Some(s));
        roster
            .set_secretaries(principal.clone(), Vec::new())
            .map_err(|e| senate_log::LogError::Invalid(e.to_string()))?;
        if let Err(e) = roster.set_secretaries(principal.clone(), secretaries) {
            tracing::warn!(%principal, "kept secretaries are not registered again: {e}");
            continue;
        }
        if let Some(proxies) = grants.remove(&principal)
            && roster.is_human_person(&principal)
            && let Err(e) = roster.set_execution_proxies(principal.clone(), proxies)
        {
            tracing::warn!(%principal, "kept execution proxies are not registered again: {e}");
        }
    }
    Ok(match registry::children(store).await {
        Ok(children) => children,
        Err(e) => {
            tracing::warn!("reading the registered child Senates: {e}");
            Default::default()
        }
    })
}

// The bridge holds an open SSE stream per seat. Hyper's default limit of
// 200 streams queues excess seats forever when all the streams are SSE.
// Change that limit only on the machine-owned loopback listener.
#[cfg(feature = "http")]
const EMBEDDED_CONNECTION_LIMIT: usize = 64;
#[cfg(feature = "http")]
const FIRST_HTTP_REQUEST: Duration = Duration::from_secs(5);

#[cfg(feature = "http")]
async fn serve_embedded_http(
    mut listener: TcpListener,
    app: axum::Router,
    observe_enabled: bool,
    shutdown: impl Future<Output = ()>,
) {
    use hyper_util::rt::{TokioExecutor, TokioIo, TokioTimer};
    use hyper_util::server::{conn::auto, graceful::GracefulShutdown};
    use hyper_util::service::TowerToHyperService;

    let connections = Arc::new(tokio::sync::Semaphore::new(EMBEDDED_CONNECTION_LIMIT));
    let mut builder = auto::Builder::new(TokioExecutor::new());
    builder.http2().max_concurrent_streams(8192);
    if observe_enabled {
        builder
            .http1()
            .timer(TokioTimer::new())
            .header_read_timeout(FIRST_HTTP_REQUEST);
        builder
            .http2()
            .timer(TokioTimer::new())
            .keep_alive_interval(Duration::from_secs(15))
            .keep_alive_timeout(Duration::from_secs(5));
    }
    let builder = Arc::new(builder);
    let graceful = GracefulShutdown::new();
    tokio::pin!(shutdown);
    loop {
        let (stream, address) = tokio::select! {
            // Axum's listener retries accept errors, including EMFILE/ENFILE.
            accepted = axum::serve::Listener::accept(&mut listener) => accepted,
            _ = &mut shutdown => break,
        };
        let permit = if observe_enabled {
            let Ok(permit) = connections.clone().try_acquire_owned() else {
                continue;
            };
            Some(permit)
        } else {
            None
        };
        let mut connection_app = app
            .clone()
            .layer(axum::Extension(axum::extract::ConnectInfo(address)));
        let first = Arc::new(tokio::sync::Notify::new());
        if observe_enabled {
            let first = first.clone();
            connection_app = connection_app.layer(axum::middleware::from_fn(
                move |request: axum::extract::Request, next: axum::middleware::Next| {
                    let first = first.clone();
                    async move {
                        first.notify_one();
                        next.run(request).await
                    }
                },
            ));
        }
        let builder = builder.clone();
        let service = TowerToHyperService::new(connection_app);
        let watcher = graceful.watcher();
        tokio::spawn(async move {
            let _permit = permit;
            let connection = watcher.watch(builder.serve_connection(TokioIo::new(stream), service));
            tokio::pin!(connection);
            if observe_enabled {
                tokio::select! {
                    _ = &mut connection => return,
                    _ = tokio::time::sleep(FIRST_HTTP_REQUEST) => return,
                    _ = first.notified() => {}
                }
            }
            if let Err(error) = connection.await {
                tracing::trace!(%error, "embedded Senate HTTP connection ended");
            }
        });
    }
    drop(listener);
    if tokio::time::timeout(SHUTDOWN_GRACE, graceful.shutdown())
        .await
        .is_err()
    {
        tracing::warn!("embedded Senate HTTP connections did not shut down in time");
    }
}

/// A started server. Dropping it stops the server without waiting; prefer
/// [`Running::shutdown`].
#[cfg(feature = "http")]
pub struct Running {
    /// First, so that dropping the handle stops the tree before the HTTP
    /// task is told to stop, as it always has.
    core: Core,
    pub managed: senate_core::managed::Health,
    pub seat_transports: std::collections::BTreeMap<senate_core::Name, LocalBridge>,
    pub local_bridge: Option<LocalBridge>,
    pub hub: Arc<ServerHub>,
    pub local_addr: SocketAddr,
    /// The root of the supervision tree.
    pub supervisor: ActorCell,
    stop_http: Option<oneshot::Sender<()>>,
    http_task: Option<JoinHandle<std::io::Result<()>>>,
}

/// A handle to the machine-private router. No socket or bearer grants access.
#[cfg(feature = "http")]
#[derive(Clone)]
pub struct LocalBridge {
    app: axum::Router,
}

#[cfg(feature = "http")]
impl LocalBridge {
    pub async fn send(
        &self,
        request: reqwest::Request,
    ) -> Result<reqwest::Response, std::io::Error> {
        use tower::ServiceExt as _;
        let url = request.url();
        let mut target = url.path().to_owned();
        if let Some(query) = url.query() {
            target.push('?');
            target.push_str(query);
        }
        let body = match request.body() {
            None => axum::body::Body::empty(),
            Some(body) => axum::body::Body::from(
                body.as_bytes()
                    .ok_or_else(|| {
                        std::io::Error::other("The local bridge expects a buffered request body")
                    })?
                    .to_vec(),
            ),
        };
        let mut local = axum::http::Request::builder()
            .method(request.method())
            .uri(target)
            .body(body)
            .map_err(std::io::Error::other)?;
        *local.headers_mut() = request.headers().clone();
        local
            .headers_mut()
            .remove(axum::http::header::AUTHORIZATION);
        let response = match self.app.clone().oneshot(local).await {
            Ok(response) => response,
            Err(never) => match never {},
        };
        Ok(response
            .map(|body| reqwest::Body::wrap_stream(body.into_data_stream()))
            .into())
    }
}

async fn wait_for_supervisor(task: JoinHandle<()>) -> Result<(), ServerError> {
    tokio::time::timeout(SHUTDOWN_GRACE, task)
        .await
        .map_err(|_| ServerError::ShutdownTimeout("the supervision tree"))??;
    Ok(())
}

#[cfg(feature = "http")]
impl Running {
    /// Evaluate every standing order's schedule as of `now`, at once. The
    /// server does this by itself every few seconds; tests call it to
    /// pass a tick without waiting for the clock.
    #[doc(hidden)]
    pub async fn tick_standing_orders(&self, now: chrono::DateTime<chrono::Utc>) {
        self.core.tick_standing_orders(now).await;
    }

    /// `http://<local_addr>`.
    pub fn base_url(&self) -> String {
        format!("http://{}", self.local_addr)
    }

    /// Stop accepting connections, stop the supervision tree (which ends
    /// every open SSE stream), then wait for in-flight requests to finish.
    pub async fn shutdown(mut self) -> Result<(), ServerError> {
        self.core.stop_schedules().await;
        if let Some(stop) = self.stop_http.take() {
            // Err means the HTTP task already exited; awaiting it reports why.
            if stop.send(()).is_err() {
                tracing::debug!("HTTP server already stopped");
            }
        }
        self.core.stop_tree().await?;
        if let Some(task) = self.http_task.take() {
            tokio::time::timeout(SHUTDOWN_GRACE, task)
                .await
                .map_err(|_| ServerError::ShutdownTimeout("in-flight HTTP requests"))??
                .map_err(ServerError::Serve)?;
        }
        self.core.release().await?;
        tracing::info!("senate server stopped");
        Ok(())
    }
}

#[cfg(all(test, feature = "http"))]
mod embedded_tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpStream;

    #[tokio::test]
    async fn an_h2_preface_without_a_request_releases_its_connection()
    -> Result<(), Box<dyn std::error::Error>> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let address = listener.local_addr()?;
        let (stop, stopped) = oneshot::channel();
        let server = tokio::spawn(serve_embedded_http(
            listener,
            axum::Router::new(),
            true,
            async move {
                let _ = stopped.await;
            },
        ));
        let mut client = TcpStream::connect(address).await?;
        client
            .write_all(b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n")
            .await?;
        let mut bytes = Vec::new();
        let result = tokio::time::timeout(
            FIRST_HTTP_REQUEST + Duration::from_secs(2),
            client.read_to_end(&mut bytes),
        )
        .await?;
        assert!(
            result.is_ok()
                || result.is_err_and(|error| error.kind() == std::io::ErrorKind::ConnectionReset)
        );
        let _ = stop.send(());
        server.await?;
        Ok(())
    }
}

#[cfg(all(test, feature = "http"))]
mod cap_test {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpStream;

    #[tokio::test]
    async fn the_embedded_listener_rejects_connections_past_its_cap()
    -> Result<(), Box<dyn std::error::Error>> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let address = listener.local_addr()?;
        let (stop, stopped) = oneshot::channel();
        let app = axum::Router::new().route(
            "/",
            axum::routing::get(|| async { axum::http::StatusCode::NO_CONTENT }),
        );
        let server = tokio::spawn(serve_embedded_http(listener, app, true, async move {
            let _ = stopped.await;
        }));
        let request = b"GET / HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n";
        let mut clients = Vec::new();
        for _ in 0..EMBEDDED_CONNECTION_LIMIT {
            let mut client = TcpStream::connect(address).await?;
            client.write_all(request).await?;
            let mut prefix = [0; 12];
            tokio::time::timeout(Duration::from_secs(2), client.read_exact(&mut prefix)).await??;
            assert_eq!(&prefix, b"HTTP/1.1 204");
            clients.push(client);
        }
        let mut extra = TcpStream::connect(address).await?;
        let result = tokio::time::timeout(Duration::from_secs(2), extra.read(&mut [0; 1])).await?;
        assert!(
            matches!(result, Ok(0))
                || result.is_err_and(|error| error.kind() == std::io::ErrorKind::ConnectionReset)
        );
        drop(clients);
        let _ = stop.send(());
        server.await?;
        Ok(())
    }
}
