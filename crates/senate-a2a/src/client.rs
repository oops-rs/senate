//! An A2A v1.0 JSON-RPC client: discovery, `SendMessage`,
//! `SendStreamingMessage` (SSE), `GetTask` and `CancelTask`.
//!
//! Every outbound request passes through an [`A2aRequestCustomizer`] just
//! before it is sent. The customizer sees the request's URL and headers,
//! and, for a request made for a Senate message, that message's verified
//! [`Attribution`]: the committee, the thread, who wrote it and for whom.
//! That is where a deployment adds credentials or routing: a static bearer
//! token ([`StaticHeaders`]), or headers derived per request from who in
//! Senate asked (an on-behalf-of identity), or a different target URL.

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context as _, anyhow, bail};
use async_trait::async_trait;
use eventsource_stream::Eventsource as _;
use futures::stream::BoxStream;
use futures::{StreamExt as _, TryStreamExt as _};
use reqwest::Url;
use reqwest::header::{ACCEPT, HeaderMap, HeaderName, HeaderValue};
use senate_core::{Address, CommitteeId, Kind, SenatorName, Seq};
use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::protocol::{
    AGENT_CARD_PATH, AgentCard, Message, PROTOCOL_VERSION, RpcRequest, RpcResponse,
    SendMessageRequest, StreamResponse, Task, TaskIdParams, Update, method,
};

/// How long a non-streaming request may take.
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(120);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const VERSION_HEADER_LOWER: &str = "a2a-version";

/// The Senate message an A2A request is made for, as the Senate server
/// stored it: `from` and `on_behalf_of` are what the server authenticated
/// and recorded, never anything the message's text claims.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Attribution {
    pub committee: CommitteeId,
    /// The thread's root.
    pub root_seq: Seq,
    /// The message itself.
    pub event_seq: Seq,
    pub from: Address,
    /// Whom `from` spoke for (the Speaker relaying a person or a guest).
    pub on_behalf_of: Option<Address>,
    pub kind: Kind,
    /// The senator the A2A agent sits as.
    pub senator: SenatorName,
}

impl Attribution {
    /// Who asked: the party spoken for, else the writer.
    pub fn asker(&self) -> &Address {
        self.on_behalf_of.as_ref().unwrap_or(&self.from)
    }
}

/// What an outbound request is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Purpose {
    /// Fetching the Agent Card.
    AgentCard,
    /// A JSON-RPC call.
    Rpc { method: &'static str },
}

/// A request about to be sent. A customizer may change the URL and the
/// headers; the body is the protocol's.
#[derive(Debug, Clone)]
pub struct OutboundRequest {
    pub purpose: Purpose,
    pub url: Url,
    pub headers: HeaderMap,
}

/// Called once per outbound A2A request, just before it is sent.
/// `attribution` is `None` for a request no Senate message caused (the
/// Agent Card at start).
#[async_trait]
pub trait A2aRequestCustomizer: Send + Sync {
    async fn customize(
        &self,
        request: &mut OutboundRequest,
        attribution: Option<&Attribution>,
    ) -> anyhow::Result<()>;
}

/// The same headers on every request: a bearer token, an API key.
#[derive(Debug, Clone, Default)]
pub struct StaticHeaders {
    headers: HeaderMap,
}

impl StaticHeaders {
    pub fn new() -> Self {
        Self::default()
    }

    /// `Authorization: Bearer <token>`, marked sensitive so it is never
    /// printed by a `Debug` of the headers.
    pub fn bearer(token: &str) -> anyhow::Result<Self> {
        Self::new().with_sensitive("authorization", &format!("Bearer {token}"))
    }

    pub fn with(mut self, name: &str, value: &str) -> anyhow::Result<Self> {
        self.headers
            .insert(header_name(name)?, header_value(name, value)?);
        Ok(self)
    }

    /// [`Self::with`], kept out of debug output.
    pub fn with_sensitive(mut self, name: &str, value: &str) -> anyhow::Result<Self> {
        let mut value = header_value(name, value)?;
        value.set_sensitive(true);
        self.headers.insert(header_name(name)?, value);
        Ok(self)
    }

    pub fn is_empty(&self) -> bool {
        self.headers.is_empty()
    }
}

fn header_name(name: &str) -> anyhow::Result<HeaderName> {
    HeaderName::from_bytes(name.as_bytes()).with_context(|| format!("bad header name {name:?}"))
}

fn header_value(name: &str, value: &str) -> anyhow::Result<HeaderValue> {
    // Never echo the value: it may be a secret.
    HeaderValue::from_str(value).map_err(|_| anyhow!("the value of header {name:?} is not valid"))
}

#[async_trait]
impl A2aRequestCustomizer for StaticHeaders {
    async fn customize(
        &self,
        request: &mut OutboundRequest,
        _attribution: Option<&Attribution>,
    ) -> anyhow::Result<()> {
        for (name, value) in &self.headers {
            request.headers.insert(name.clone(), value.clone());
        }
        Ok(())
    }
}

/// Where to find an agent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    /// The agent's base URL (its card is at
    /// `<base>/.well-known/agent-card.json`) or the card's own URL (one
    /// ending in `.json`).
    Card(Url),
    /// The JSON-RPC endpoint itself, with no card to read.
    Endpoint { url: Url, streaming: bool },
}

impl Target {
    /// A base or card URL.
    pub fn parse(url: &str) -> anyhow::Result<Self> {
        Ok(Self::Card(
            Url::parse(url).with_context(|| format!("not a URL: {url:?}"))?,
        ))
    }

    /// Where the card is, for [`Target::Card`].
    pub fn card_url(base: &Url) -> anyhow::Result<Url> {
        if base.path().ends_with(".json") {
            return Ok(base.clone());
        }
        let mut dir = base.clone();
        if !dir.path().ends_with('/') {
            let path = format!("{}/", dir.path());
            dir.set_path(&path);
        }
        dir.set_query(None);
        dir.join(AGENT_CARD_PATH)
            .context("building the agent card URL")
    }
}

/// One A2A agent, reached over JSON-RPC.
#[derive(Clone)]
pub struct A2aClient {
    http: reqwest::Client,
    streaming_http: reqwest::Client,
    card: Option<AgentCard>,
    endpoint: Url,
    streaming: bool,
    customizer: Arc<dyn A2aRequestCustomizer>,
}

impl std::fmt::Debug for A2aClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("A2aClient")
            .field("endpoint", &self.endpoint.as_str())
            .field("streaming", &self.streaming)
            .finish_non_exhaustive()
    }
}

/// What `SendMessage` answered.
#[derive(Debug, Clone, PartialEq)]
pub enum Sent {
    Task(Task),
    /// A direct reply, with no task.
    Message(Message),
}

impl A2aClient {
    /// Reach the agent at `target`: read its card, unless the target is an
    /// endpoint.
    pub async fn connect(
        target: Target,
        customizer: Arc<dyn A2aRequestCustomizer>,
    ) -> anyhow::Result<Self> {
        let http = reqwest::Client::builder()
            .connect_timeout(CONNECT_TIMEOUT)
            .timeout(REQUEST_TIMEOUT)
            .build()?;
        // No overall timeout: an SSE response lasts as long as the task.
        let streaming_http = reqwest::Client::builder()
            .connect_timeout(CONNECT_TIMEOUT)
            .build()?;
        let mut client = Self {
            http,
            streaming_http,
            card: None,
            endpoint: Url::parse("http://unset.invalid/")?,
            streaming: false,
            customizer,
        };
        match target {
            Target::Endpoint { url, streaming } => {
                client.endpoint = url;
                client.streaming = streaming;
            }
            Target::Card(base) => {
                let card_url = Target::card_url(&base)?;
                let card = client.fetch_card(&card_url).await?;
                let written = card.jsonrpc_url().ok_or_else(|| {
                    anyhow!(
                        "the agent card at {card_url} offers no JSON-RPC interface (supportedInterfaces with protocolBinding JSONRPC)"
                    )
                })?;
                client.endpoint = card_url
                    .join(written)
                    .with_context(|| format!("the card's JSON-RPC URL {written:?}"))?;
                client.streaming = card.capabilities.streaming;
                client.card = Some(card);
            }
        }
        Ok(client)
    }

    /// Check liveness without sending a user message. A direct message-only
    /// endpoint may reject GetTask with JSON-RPC method-not-found.
    pub async fn check_liveness(&self, target: &Target) -> anyhow::Result<()> {
        match target {
            Target::Card(base) => {
                self.fetch_card(&Target::card_url(base)?).await?;
            }
            Target::Endpoint { .. } => {
                let id = senate_core::EventId::new().to_string();
                if let Err(error) = self.get_task(&id, None).await {
                    let answered = error
                        .downcast_ref::<crate::protocol::RpcError>()
                        .is_some_and(|reply| matches!(reply.code, -32001 | -32601));
                    if !answered {
                        return Err(error);
                    }
                }
            }
        }
        Ok(())
    }

    async fn fetch_card(&self, url: &Url) -> anyhow::Result<AgentCard> {
        let mut request = OutboundRequest {
            purpose: Purpose::AgentCard,
            url: url.clone(),
            headers: base_headers("application/json"),
        };
        self.customizer.customize(&mut request, None).await?;
        let response = self
            .http
            .get(request.url.clone())
            .headers(request.headers)
            .send()
            .await
            .with_context(|| format!("fetching the agent card at {url}"))?;
        let status = response.status();
        if !status.is_success() {
            bail!("the agent card at {url} answered {status}");
        }
        response
            .json()
            .await
            .with_context(|| format!("reading the agent card at {url}"))
    }

    /// The card read at connect, if there was one.
    pub fn card(&self) -> Option<&AgentCard> {
        self.card.as_ref()
    }

    pub fn endpoint(&self) -> &Url {
        &self.endpoint
    }

    /// Whether the agent says it streams.
    pub fn supports_streaming(&self) -> bool {
        self.streaming
    }

    async fn prepare(
        &self,
        method: &'static str,
        accept: &str,
        attribution: Option<&Attribution>,
    ) -> anyhow::Result<OutboundRequest> {
        let mut request = OutboundRequest {
            purpose: Purpose::Rpc { method },
            url: self.endpoint.clone(),
            headers: base_headers(accept),
        };
        self.customizer.customize(&mut request, attribution).await?;
        Ok(request)
    }

    async fn call<P: Serialize + Sync, R: DeserializeOwned>(
        &self,
        method: &'static str,
        params: P,
        attribution: Option<&Attribution>,
    ) -> anyhow::Result<R> {
        let request = self
            .prepare(method, "application/json", attribution)
            .await?;
        let id = senate_core::EventId::new().to_string();
        let body = RpcRequest {
            jsonrpc: "2.0",
            id: &id,
            method,
            params,
        };
        let response = self
            .http
            .post(request.url)
            .headers(request.headers)
            .json(&body)
            .send()
            .await
            .with_context(|| format!("A2A {method}"))?;
        let status = response.status();
        if !status.is_success() {
            bail!("A2A {method} answered {status}");
        }
        let reply: RpcResponse = response
            .json()
            .await
            .with_context(|| format!("reading the A2A {method} reply"))?;
        rpc_result(method, reply)
    }

    /// `SendMessage`.
    pub async fn send(
        &self,
        message: Message,
        attribution: Option<&Attribution>,
    ) -> anyhow::Result<Sent> {
        let reply: StreamResponse = self
            .call(
                method::SEND_MESSAGE,
                SendMessageRequest { message },
                attribution,
            )
            .await?;
        match reply.into_update() {
            Some(Update::Task(task)) => Ok(Sent::Task(task)),
            Some(Update::Message(message)) => Ok(Sent::Message(message)),
            _ => bail!("A2A SendMessage answered neither a task nor a message"),
        }
    }

    /// `SendStreamingMessage`: each SSE event, in order, until the agent
    /// closes the stream.
    pub async fn stream(
        &self,
        message: Message,
        attribution: Option<&Attribution>,
    ) -> anyhow::Result<BoxStream<'static, anyhow::Result<Update>>> {
        let method = method::SEND_STREAMING_MESSAGE;
        let request = self
            .prepare(method, "text/event-stream", attribution)
            .await?;
        let id = senate_core::EventId::new().to_string();
        let body = RpcRequest {
            jsonrpc: "2.0",
            id: &id,
            method,
            params: SendMessageRequest { message },
        };
        let response = self
            .streaming_http
            .post(request.url)
            .headers(request.headers)
            .json(&body)
            .send()
            .await
            .with_context(|| format!("A2A {method}"))?;
        let status = response.status();
        if !status.is_success() {
            bail!("A2A {method} answered {status}");
        }
        // Some A2A servers (including Basis) return a synchronous JSON-RPC
        // error (or single response) with `Content-Type: application/json`
        // instead of an SSE stream; parse it directly so the real JSON-RPC
        // error surfaces instead of an empty stream.
        let is_json = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|ct| ct.to_ascii_lowercase().starts_with("application/json"));
        if is_json {
            let reply: RpcResponse = response
                .json()
                .await
                .with_context(|| format!("reading the A2A {method} reply"))?;
            let response: StreamResponse = rpc_result(method, reply)?;
            let updates: Vec<anyhow::Result<Update>> =
                response.into_update().into_iter().map(Ok).collect();
            return Ok(futures::stream::iter(updates).boxed());
        }
        let events = response
            .bytes_stream()
            .eventsource()
            .map_err(|e| anyhow!("reading the A2A stream: {e}"))
            .try_filter_map(move |event| async move {
                if event.data.trim().is_empty() {
                    return Ok(None);
                }
                let reply: RpcResponse = serde_json::from_str(&event.data)
                    .context("an A2A stream event that is not JSON-RPC")?;
                let response: StreamResponse = rpc_result(method, reply)?;
                Ok(response.into_update())
            });
        Ok(events.boxed())
    }

    /// `GetTask`.
    pub async fn get_task(
        &self,
        id: &str,
        attribution: Option<&Attribution>,
    ) -> anyhow::Result<Task> {
        self.call(
            method::GET_TASK,
            TaskIdParams { id: id.to_owned() },
            attribution,
        )
        .await
    }

    /// `CancelTask`.
    pub async fn cancel_task(
        &self,
        id: &str,
        attribution: Option<&Attribution>,
    ) -> anyhow::Result<Task> {
        self.call(
            method::CANCEL_TASK,
            TaskIdParams { id: id.to_owned() },
            attribution,
        )
        .await
    }
}

fn base_headers(accept: &str) -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert(
        // `A2A-Version`, lowercase as HTTP/2 writes it.
        HeaderName::from_static(VERSION_HEADER_LOWER),
        HeaderValue::from_static(PROTOCOL_VERSION),
    );
    if let Ok(value) = HeaderValue::from_str(accept) {
        headers.insert(ACCEPT, value);
    }
    headers
}

fn rpc_result<R: DeserializeOwned>(method: &str, reply: RpcResponse) -> anyhow::Result<R> {
    if let Some(error) = reply.error {
        return Err(anyhow::Error::new(error).context(format!("A2A {method}")));
    }
    let result = reply
        .result
        .ok_or_else(|| anyhow!("A2A {method} answered with no result"))?;
    serde_json::from_value(result).with_context(|| format!("reading the A2A {method} result"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_card_is_under_the_base_or_is_the_url_given() {
        let at = |s: &str| {
            Target::card_url(&Url::parse(s).unwrap())
                .unwrap()
                .to_string()
        };
        assert_eq!(
            at("https://a.example"),
            "https://a.example/.well-known/agent-card.json"
        );
        assert_eq!(
            at("https://a.example/agents/geo"),
            "https://a.example/agents/geo/.well-known/agent-card.json"
        );
        assert_eq!(
            at("https://a.example/agents/geo/"),
            "https://a.example/agents/geo/.well-known/agent-card.json"
        );
        assert_eq!(
            at("https://a.example/cards/geo.json"),
            "https://a.example/cards/geo.json"
        );
    }

    #[tokio::test]
    async fn static_headers_add_a_sensitive_bearer() {
        let headers = StaticHeaders::bearer("s3cret")
            .unwrap()
            .with("x-team", "blue")
            .unwrap();
        let mut request = OutboundRequest {
            purpose: Purpose::AgentCard,
            url: Url::parse("https://a.example").unwrap(),
            headers: HeaderMap::new(),
        };
        headers.customize(&mut request, None).await.unwrap();
        assert_eq!(request.headers["authorization"], "Bearer s3cret");
        assert!(request.headers["authorization"].is_sensitive());
        assert_eq!(request.headers["x-team"], "blue");
        assert!(!format!("{:?}", request.headers).contains("s3cret"));
        assert!(StaticHeaders::new().with("x", "a\nb").is_err());
    }
}
