//! Bind the listener, adapt the SINS host to Axum, and drain it on shutdown.
use crate::http::{self, AppState};
use crate::{Admin, Authenticate, ServerConfig, ServerError, default_built_in_name};
use axum::http::HeaderValue;

use sins::chat_sim::ChatSimulator;
use sins::engine::host::{self, Runtime};
use sins::storage::LogStore;
use sins::{Roster, SenatorName};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio::{net::TcpListener, sync::oneshot, task::JoinHandle};

const SHUTDOWN_GRACE: Duration = Duration::from_secs(10);
pub struct Server;
impl Server {
    /// Start with everything from `config`: its tokens authenticate
    /// ([`crate::StaticTokens`]) and its roster says who exists. Shorthand for
    /// `Server::builder(config, store).start()`.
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
            service_speaker: None,
            triaged: false,
            built_in: None,
            http: HttpOptions::default(),
            administration: None,
        }
    }
}

/// Assembles a [`Server`].
///
/// - **Authentication** ([`Authenticate`]): bearer token to person. Default:
///   [`crate::StaticTokens`] from `config.tokens`.
/// - **Roster**: the people, and the agents seated from the start. Default:
///   `config.roster`. A layer whose people live elsewhere builds the
///   [`Roster`] itself and passes it here. Agents are seated on first contact.
pub struct ServerBuilder {
    config: ServerConfig,
    store: Arc<dyn LogStore>,
    auth: Option<Arc<dyn Authenticate>>,
    roster: Option<Roster>,
    service_speaker: Option<sins::engine::ServiceSpeakerPolicy>,
    triaged: bool,
    built_in: Option<SenatorName>,
    http: HttpOptions,
    administration: Option<sins::Administration>,
}

/// What only the HTTP transport uses.
#[derive(Default)]
struct HttpOptions {
    simulator: Option<Arc<dyn ChatSimulator>>,
    observe: Option<Arc<senate_observe::Registry>>,
    local_person: Option<sins::Name>,
    managed_owners: std::collections::BTreeSet<sins::Name>,
    personal: senate_core::personal::PersonalPolicy,
}

impl ServerBuilder {
    /// Only the host can ask at startup. Remote requests never receive this handle.
    pub fn with_administration(mut self, grant: sins::Administration) -> Self {
        self.administration = Some(grant);
        self
    }

    /// Prepare private transports for configured seat owners only.
    pub fn managed_owner(mut self, owner: sins::Name) -> Self {
        self.http.managed_owners.insert(owner);
        self
    }

    /// Permit this persona on the in-memory router only.
    pub fn local_person(mut self, person: sins::Name) -> Self {
        self.http.local_person = Some(person);
        self
    }
    /// The limits of the local person's personal grants. Off by default.
    pub fn personal_policy(mut self, policy: senate_core::personal::PersonalPolicy) -> Self {
        self.http.personal = policy;
        self
    }
    /// Mount the machine-owned observer on its embedded loopback listener.
    pub fn observe(mut self, registry: Arc<senate_observe::Registry>) -> Self {
        self.http.observe = Some(registry);
        self
    }

    /// Serve simulated chat (`senate chat send`, [`sins::chat_sim`])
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

    /// Opt into the engine's scoped Service Speaker policy at startup.
    pub fn service_speaker(mut self, policy: sins::engine::ServiceSpeakerPolicy) -> Self {
        self.service_speaker = Some(policy);
        self
    }

    /// Say that a Speaker attached to this server's hub judges task roots
    /// (`/v1/me`'s [`triaged`](sins::api::Me::triaged)). Off by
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
    /// serve the HTTP API. The returned [`Running::admin`] is the same hub the
    /// HTTP layer uses; attach the gateway and the Speaker to it.
    pub async fn start(self) -> Result<Running, ServerError> {
        self.serve(None).await
    }

    /// Start on the listener already bound by a local embedded Senate.
    pub async fn start_with_listener(self, listener: TcpListener) -> Result<Running, ServerError> {
        self.serve(Some(listener)).await
    }

    fn into_engine(self) -> sins::engine::ServerBuilder {
        let mut builder = sins::engine::Server::builder(self.config.runtime, self.store)
            .product_version(env!("CARGO_PKG_VERSION"))
            .triaged(self.triaged)
            .built_in_session(self.built_in);
        if let Some(auth) = self.auth {
            builder = builder.auth(auth);
        }
        if let Some(roster) = self.roster {
            builder = builder.roster(roster);
        }
        if let Some(policy) = self.service_speaker {
            builder = builder.service_speaker(policy);
        }
        builder
    }

    pub async fn start_embedded(self) -> Result<crate::Embedded, ServerError> {
        let machine = self.http.local_person.is_some();
        host::start_embedded(self.into_engine(), machine).await
    }

    async fn serve(mut self, listener: Option<TcpListener>) -> Result<Running, ServerError> {
        let HttpOptions {
            simulator,
            observe,
            local_person,
            managed_owners,
            personal,
        } = std::mem::take(&mut self.http);
        let store = self.store.clone();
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
        let reader_blocker = if self.auth.is_some() || !self.config.tokens.is_empty() {
            Some("server bearer tokens or custom authentication")
        } else if self.roster.is_some() || self.config.roster.principals.len() != 1 {
            Some("custom roster or additional principals")
        } else if self.config.parent.is_some() {
            Some("parent Senate")
        } else if simulator.is_some() {
            Some("chat simulator")
        } else {
            None
        };
        let (hosted, admin) = match self.administration {
            Some(grant) => {
                let (hosted, admin) = sins::engine::assembly::launch(
                    self.into_engine(),
                    grant,
                    local_person,
                    managed_owners,
                    epoch_header,
                    bind,
                )
                .await?;
                (hosted, Some(admin))
            }
            None => (
                host::launch(
                    self.into_engine(),
                    local_person,
                    managed_owners,
                    epoch_header,
                    bind,
                )
                .await?,
                None,
            ),
        };
        let host::Hosted {
            observer,
            runtime: core,
            requests: ops,
            local,
            managed: identities,
            health: managed,
            epoch: epoch_header,
            bound: (listener, local_addr),
        } = hosted;
        let observer = Arc::new(observer);
        let personal = local.clone().map(|identity| {
            let mut desk = crate::Personal::new(
                ops.clone(),
                identity,
                store.clone(),
                personal,
                reader_blocker,
                observer.clone(),
            );
            desk.governance = admin.clone();
            desk
        });
        let dispatched = match &personal {
            Some(desk) => desk.load_known().await,
            None => crate::personal::Known::without_desk(store.as_ref()).await,
        };
        let observe = observe.filter(|registry| embedded && registry.address() == local_addr);
        let mut app = http::router(AppState {
            handoff_decision: Default::default(),
            invitations: Default::default(),
            store,
            ops,
            dispatched,
            cards: observe.clone(),
            bound: local_addr,
            epoch_header,
            simulator,
        });
        let seat_transports = identities
            .into_iter()
            .map(|(owner, identity)| {
                let transport = LocalBridge {
                    app: app.clone().layer(axum::Extension(identity)),
                    personal: None,
                };
                (owner, transport)
            })
            .collect();
        let local_bridge = local.map(|identity| LocalBridge {
            app: app.clone().layer(axum::Extension(identity)),
            personal,
        });
        let observe_enabled = observe.is_some();
        if let Some(registry) = &observe {
            registry.attach_senate(Arc::new(crate::observe::Source::new(observer, registry)));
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
            core,
            managed,
            seat_transports,
            local_bridge,
            admin,
            local_addr,
            stop_http: Some(stop_http),
            http_task: Some(http_task),
        })
    }
}
// The bridge holds an open SSE stream per seat. Hyper's default limit of
// 200 streams queues excess seats forever when all the streams are SSE.
// Change that limit only on the machine-owned loopback listener.
const EMBEDDED_CONNECTION_LIMIT: usize = 64;
const FIRST_HTTP_REQUEST: Duration = Duration::from_secs(5);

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
pub struct Running {
    /// First, so that dropping the handle stops the tree before the HTTP
    /// task is told to stop, as it always has.
    core: Runtime,
    pub managed: sins::managed::Health,
    pub seat_transports: std::collections::BTreeMap<sins::Name, LocalBridge>,
    pub local_bridge: Option<LocalBridge>,
    admin: Option<Arc<Admin>>,
    pub local_addr: SocketAddr,

    stop_http: Option<oneshot::Sender<()>>,
    http_task: Option<JoinHandle<std::io::Result<()>>>,
}

/// A handle to the machine-private router. No socket or bearer grants access.
#[derive(Clone)]
pub struct LocalBridge {
    app: axum::Router,
    personal: Option<crate::Personal>,
}

impl LocalBridge {
    /// The local person's personal desk. In process only: it is not a route,
    /// and a managed seat's link has none.
    pub fn personal(&self) -> Option<&crate::Personal> {
        self.personal.as_ref()
    }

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
        // Only the person's own bridge has a desk. Managed seats also
        // have a LocalIdentity, so that extension alone is insufficient.
        if let Some(desk) = &self.personal
            && !local
                .headers()
                .contains_key(senate_core::api::NODE_RELAY_HEADER)
        {
            local
                .extensions_mut()
                .insert(http::PersonalLink(desk.clone()));
        }
        let response = match self.app.clone().oneshot(local).await {
            Ok(response) => response,
            Err(never) => match never {},
        };
        Ok(response
            .map(|body| reqwest::Body::wrap_stream(body.into_data_stream()))
            .into())
    }
}

impl Running {
    pub fn admin(&self) -> Option<&Arc<Admin>> {
        self.admin.as_ref()
    }

    pub fn writer_ids(&self) -> Vec<String> {
        self.core.writers()
    }
    pub fn tree_stopped(&self) -> impl Future<Output = ()> + Send + 'static {
        self.core.tree_stopped()
    }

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
        let signal = self.stop_http.take();
        let task = self.http_task.take();
        self.core
            .shutdown_with(
                move || {
                    if let Some(tx) = signal {
                        let _ = tx.send(());
                    }
                },
                async move {
                    if let Some(task) = task {
                        tokio::time::timeout(SHUTDOWN_GRACE, task)
                            .await
                            .map_err(|_| ServerError::ShutdownTimeout("in-flight HTTP requests"))??
                            .map_err(ServerError::Serve)?;
                    }
                    Ok(())
                },
            )
            .await?;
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
