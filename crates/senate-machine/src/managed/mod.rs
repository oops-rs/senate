//! Declarative A2A and ACP seats. Each enabled declaration owns its own restart loop.
mod acp;
mod config;
pub use config::{A2a, Acp, Config, Seat};

use crate::client::ApiClient;
use crate::daemon::managed_acp::BridgeContext;
use anyhow::{Context as _, anyhow};
use senate_a2a::{
    A2aClient, A2aRequestCustomizer, A2aSenator, Attribution, CancellationToken, OutboundRequest,
    SeatConfig, StaticHeaders, Target, seat::Connection,
};
use senate_core::managed::{Health, Protocol, State, Status};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::watch;

#[derive(Clone)]
pub enum Entry {
    A2a(A2a),
    Acp(Acp),
    /// An external A2A secretary (`[[a2a_secretaries]]`), seated on `office`
    /// and whatever else it declares.
    Secretary(Box<Secretary>),
}

/// A declared A2A secretary as the supervisor runs it.
#[derive(Clone)]
pub struct Secretary {
    seat: Seat,
    decl: crate::a2a_secretary::A2aSecretary,
    live: crate::a2a_secretary::Live,
}

impl Entry {
    /// `decl` as a supervised seat; what it learns while connected goes to
    /// `live`.
    pub fn secretary(
        decl: crate::a2a_secretary::A2aSecretary,
        live: crate::a2a_secretary::Live,
    ) -> Self {
        let committee = decl
            .committees()
            .into_iter()
            .next()
            .unwrap_or_else(|| unreachable!("office is always a secretary's committee"));
        Self::Secretary(Box::new(Secretary {
            seat: Seat {
                name: decl.name.clone(),
                committee,
                duty: decl.duty.clone(),
                enabled: true,
                reconnect_backoff_secs: 2,
            },
            decl,
            live,
        }))
    }
}

impl Config {
    pub fn enabled(&self) -> impl Iterator<Item = Entry> + '_ {
        self.a2a_senators
            .iter()
            .filter(|s| s.seat.enabled)
            .cloned()
            .map(Entry::A2a)
            .chain(
                self.acp_senators
                    .iter()
                    .filter(|s| s.seat.enabled)
                    .cloned()
                    .map(Entry::Acp),
            )
    }
}

struct Credentials {
    origin: reqwest::Url,
    headers: StaticHeaders,
}

#[async_trait::async_trait]
impl A2aRequestCustomizer for Credentials {
    async fn customize(
        &self,
        request: &mut OutboundRequest,
        attribution: Option<&Attribution>,
    ) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.headers.is_empty() || self.origin.origin() == request.url.origin(),
            "A2A credential origin differs from the endpoint"
        );
        self.headers.customize(request, attribution).await
    }
}

impl A2a {
    fn target(&self) -> anyhow::Result<Target> {
        let url = reqwest::Url::parse(&self.url)?;
        if self.streaming.is_none() && (url.path().ends_with('/') || url.path().ends_with(".json"))
        {
            Ok(Target::Card(url))
        } else {
            Ok(Target::Endpoint {
                url,
                streaming: self.streaming.unwrap_or(false),
            })
        }
    }

    async fn connect(&self, target: Target) -> anyhow::Result<A2aClient> {
        let secret = match (&self.token_env, &self.token_file) {
            (Some(name), _) => {
                Some(std::env::var(name).context("A2A credential variable unavailable")?)
            }
            (_, Some(file)) => Some(
                tokio::fs::read_to_string(file)
                    .await
                    .context("A2A credential file unavailable")?,
            ),
            _ => None,
        };
        let headers = match secret.as_deref().map(str::trim) {
            Some("") => anyhow::bail!("A2A credential is empty"),
            Some(token) => StaticHeaders::bearer(token)?,
            None => StaticHeaders::new(),
        };
        A2aClient::connect(
            target,
            Arc::new(Credentials {
                origin: reqwest::Url::parse(&self.url)?,
                headers,
            }),
        )
        .await
        .map_err(|_| anyhow!("A2A agent discovery failed"))
    }
}

impl Entry {
    pub fn seat(&self) -> &Seat {
        match self {
            Self::A2a(a) => &a.seat,
            Self::Acp(a) => &a.seat,
            Self::Secretary(s) => &s.seat,
        }
    }

    pub async fn supervise(
        &self,
        api: ApiClient,
        health: Health,
        data_dir: &std::path::Path,
        shutdown: CancellationToken,
    ) {
        self.supervise_inner(api, health, data_dir, None, shutdown)
            .await;
    }

    pub(crate) async fn supervise_with_bridge(
        &self,
        api: ApiClient,
        health: Health,
        data_dir: &std::path::Path,
        bridge: BridgeContext,
        shutdown: CancellationToken,
    ) {
        self.supervise_inner(api, health, data_dir, Some(bridge), shutdown)
            .await;
    }

    async fn supervise_inner(
        &self,
        api: ApiClient,
        health: Health,
        data_dir: &std::path::Path,
        bridge: Option<BridgeContext>,
        shutdown: CancellationToken,
    ) {
        let seat = self.seat();
        let base = Duration::from_secs(seat.reconnect_backoff_secs.min(60));
        let mut delay = base;
        let mut status = Status {
            name: seat.name.clone(),
            committee: seat.committee.clone(),
            protocol: match self {
                Self::A2a(_) | Self::Secretary(_) => Protocol::A2a,
                Self::Acp(_) => Protocol::Acp,
            },
            state: State::Reconnecting,
            restarts: 0,
            last_error: None,
        };
        loop {
            status.state = State::Reconnecting;
            health.set(status.clone());
            let (report, mut connection) = watch::channel(Connection::Connecting);
            let stop = shutdown.child_token();
            let attempt = self.run(api.clone(), data_dir, bridge.as_ref(), report, stop.clone());
            tokio::pin!(attempt);
            let mut online_since = None;
            let mut watching = true;
            let mut finished = false;
            let error = loop {
                tokio::select! {
                    biased;
                    result = &mut attempt => { finished = true; break result.err().map_or("managed session ended".into(), |e| format!("{e:#}")); }
                    () = shutdown.cancelled() => { stop.cancel(); let _ = attempt.await; return; }
                    changed = connection.changed(), if watching => {
                        if changed.is_err() { watching = false; continue; }
                        match *connection.borrow_and_update() {
                            Connection::Online => { online_since = Some(tokio::time::Instant::now()); status.state = State::Online; health.set(status.clone()); }
                            Connection::AgentFailed => break "A2A exchange failed".into(),
                            Connection::Disconnected => {
                                // The seat driver reconnects its own Senate stream while active turns continue.
                                status.state = State::Reconnecting;
                                status.last_error = Some("Senate stream disconnected".into());
                                health.set(status.clone());
                            }
                            Connection::Connecting => {}
                        }
                    }
                }
            };
            stop.cancel();
            // The seat may still be unwinding after a stream or agent failure.
            if !finished {
                let _ = attempt.await;
            }
            if shutdown.is_cancelled() {
                return;
            }
            status.state = State::Error;
            status.last_error = Some(error);
            health.set(status.clone());
            if online_since.is_some_and(|since| since.elapsed() >= Duration::from_secs(60)) {
                delay = base;
            }
            tokio::select! { () = shutdown.cancelled() => return, () = tokio::time::sleep(delay) => {} }
            status.restarts = status.restarts.saturating_add(1);
            delay = (delay * 2).min(Duration::from_secs(60));
        }
    }

    async fn run(
        &self,
        api: ApiClient,
        data_dir: &std::path::Path,
        bridge: Option<&BridgeContext>,
        report: watch::Sender<Connection>,
        stop: CancellationToken,
    ) -> anyhow::Result<()> {
        let seat = self.seat();
        let mut config = SeatConfig::new(seat.name.clone(), vec![seat.committee.clone()]);
        config.duty.clone_from(&seat.duty);
        config.stream_backoff = (
            Duration::from_secs(seat.reconnect_backoff_secs.min(60)),
            Duration::from_secs(60),
        );
        let api = Arc::new(api);
        match self {
            Self::A2a(decl) => {
                let target = decl.target()?;
                let client = tokio::select! {
                    result = decl.connect(target.clone()) => result?,
                    () = stop.cancelled() => return Ok(()),
                };
                let driver = A2aSenator::new(api, client.clone(), config);
                seat_remote(driver, client, target, report, stop).await
            }
            Self::Secretary(secretary) => {
                let Secretary { decl, live, .. } = &**secretary;
                config.committees = decl.committees();
                let target = decl.target()?;
                // Read at each attempt: a secret set after a failure is picked up.
                let credentials = Credentials {
                    origin: reqwest::Url::parse(&decl.url)?,
                    headers: decl.static_headers()?,
                };
                let client = tokio::select! {
                    result = A2aClient::connect(target.clone(), Arc::new(credentials)) => {
                        result.map_err(|_| anyhow!("A2A agent discovery failed"))?
                    }
                    () = stop.cancelled() => return Ok(()),
                };
                let driver = A2aSenator::new(api, client.clone(), config);
                let card = client.card().map(|card| crate::ipc::A2aCard {
                    name: card.name.clone(),
                    description: card.description.clone(),
                    skills: card.skills.iter().map(|skill| skill.name.clone()).collect(),
                });
                live.connected(&decl.name, card, driver.activity());
                let result = seat_remote(driver, client, target, report, stop).await;
                live.disconnected(&decl.name);
                result
            }
            Self::Acp(decl) => {
                let (mut driver, session) = acp::Driver::spawn(decl, data_dir, bridge)
                    .context("could not start the ACP command")?;
                let result = async {
                    tokio::select! { ready = driver.ready() => ready?, () = stop.cancelled() => return Ok(()) }
                    config.max_concurrent_turns = 1;
                    let seat_stop = stop.child_token();
                    let seat = A2aSenator::with_text_agent(api, Arc::new(session), config).observe_connection(report).run(seat_stop.clone());
                    tokio::pin!(seat);
                    tokio::select! {
                        result = &mut seat => result.map_err(|_| anyhow!("Senate refused or could not establish the ACP seat")),
                        result = driver.run() => {
                            seat_stop.cancel();
                            let _ = seat.await;
                            result
                        }
                    }
                }.await;
                driver.stop().await;
                result
            }
        }
    }
}

/// Sit `driver` until `stop`, an agent that stopped answering its health
/// check, or a seat Senate ended.
async fn seat_remote(
    driver: A2aSenator,
    client: A2aClient,
    target: Target,
    report: watch::Sender<Connection>,
    stop: CancellationToken,
) -> anyhow::Result<()> {
    let probe = || async {
        tokio::time::timeout(Duration::from_secs(10), client.check_liveness(&target))
            .await
            .context("A2A health check timed out")?
            .map_err(|_| anyhow!("A2A endpoint is unreachable"))
    };
    if matches!(target, Target::Endpoint { .. }) {
        tokio::select! { result = probe() => result?, () = stop.cancelled() => return Ok(()) }
    }
    let seat_stop = stop.child_token();
    let seat = driver.observe_connection(report).run(seat_stop.clone());
    tokio::pin!(seat);
    let check = async {
        loop {
            tokio::time::sleep(Duration::from_secs(30)).await;
            probe().await?;
        }
    };
    tokio::select! {
        result = &mut seat => result.map_err(|_| anyhow!("Senate refused or could not establish the A2A seat")),
        result = check => {
            seat_stop.cancel();
            let _ = seat.await;
            result
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ipc::A2aConnection;

    fn secretary(extra: &str) -> crate::a2a_secretary::A2aSecretary {
        // Port 1 on loopback: refused at once, like an agent that is down.
        toml::from_str(&format!(
            "name = 'orca'\nurl = 'http://127.0.0.1:1/'\n{extra}"
        ))
        .unwrap()
    }

    async fn failure(decl: crate::a2a_secretary::A2aSecretary) -> senate_core::managed::Status {
        let live = crate::a2a_secretary::Live::default();
        let health = Health::default();
        let api = ApiClient::new("http://127.0.0.1:1", "tok").unwrap();
        let dir = tempfile::tempdir().unwrap();
        let shutdown = CancellationToken::new();
        let entry = Entry::secretary(decl.clone(), live.clone());
        let task = {
            let (health, shutdown, dir) = (health.clone(), shutdown.clone(), dir.path().to_owned());
            tokio::spawn(async move { entry.supervise(api, health, &dir, shutdown).await })
        };
        let failed = tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                if let Some(status) = health
                    .snapshot()
                    .into_iter()
                    .find(|status| status.state == State::Error)
                {
                    break status;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("an unreachable agent is reported, not waited on");
        // It never connected: nothing is working and no card was read.
        assert_eq!(live.connection(&decl.name), None);
        assert_eq!(live.card(&decl.name), None);
        // The supervisor is still running (backing off), and stops when told.
        assert!(!task.is_finished());
        shutdown.cancel();
        tokio::time::timeout(Duration::from_secs(10), task)
            .await
            .expect("shutdown ends the supervisor during its backoff")
            .unwrap();
        failed
    }

    #[tokio::test]
    async fn an_unreachable_secretary_is_failed_and_retried_never_fatal() {
        let status = failure(secretary("")).await;
        assert_eq!(status.name.to_string(), "orca");
        assert_eq!(status.committee.as_str(), crate::a2a_secretary::OFFICE);
        assert_eq!(status.protocol, Protocol::A2a);
        assert_eq!(
            status.last_error.as_deref(),
            Some("A2A agent discovery failed")
        );
        assert_eq!(A2aConnection::of(Some(&status)), A2aConnection::Failed);
        // Before anything is reported, and on the first attempt, it is starting.
        assert_eq!(A2aConnection::of(None), A2aConnection::Starting);
        let mut retrying = status;
        retrying.state = State::Reconnecting;
        assert_eq!(
            A2aConnection::of(Some(&retrying)),
            A2aConnection::Reconnecting
        );
        retrying.state = State::Online;
        assert_eq!(A2aConnection::of(Some(&retrying)), A2aConnection::Connected);
    }

    #[tokio::test]
    async fn a_missing_header_secret_fails_the_attempt_by_variable_name() {
        let status = failure(secretary(
            "headers = { authorization = 'env:SENATE_TEST_A2A_SECRETARY_UNSET' }",
        ))
        .await;
        assert_eq!(
            status.last_error.as_deref(),
            Some(
                "header authorization: environment variable SENATE_TEST_A2A_SECRETARY_UNSET is not set"
            )
        );
    }
}
