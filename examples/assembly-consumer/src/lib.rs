//! An embedder's daemon: `senated::Assembly` with every extension point a
//! layer outside Senate fills in, each a toy.
//!
//! - [`Directory`]: bearer token to person ([`senated::Authenticate`]).
//! - [`EchoTools`]: tools for the built-in Speaker's agent mode
//!   ([`senate_speaker::ExternalToolProvider`]).
//! - [`LoopChat`]: a chat platform in memory ([`senate_core::ChatSurface`]),
//!   mounted through [`senated::ChatGateway`] with join notices.
//! - [`Watcher`]: a [`senated::Component`] that reads through its `Admin`.
//! - [`AgentCard`]: a component that reaches an A2A agent with a
//!   [`senate_a2a::A2aRequestCustomizer`] ([`StampHeader`]).
//!
//! The organization: Alice is a person and the Speaker, with an account
//! on `loopchat`. She runs the agent `worker`.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

use anyhow::Context as _;
use async_trait::async_trait;
use senate_a2a::{A2aClient, A2aRequestCustomizer, Attribution, OutboundRequest, Target};
use senate_core::{ChatSurface, Event, Name, PostTarget, Posted, SurfaceError};
use senate_speaker::{
    ExternalToolCall, ExternalToolContext, ExternalToolDef, ExternalToolError, ExternalToolOutcome,
    ExternalToolProvider,
};
use senated::{Assembly, Authenticate, ChatGateway, Component, ComponentContext, SenatedConfig};

pub const ALICE_TOKEN: &str = "consumer-alice-token";
/// Alice's id on the chat platform.
pub const ALICE_USER: &str = "u_alice";
pub const PLATFORM: &str = "loopchat";
/// The header [`StampHeader`] adds to every outbound A2A request.
pub const STAMP: &str = "x-embedder";

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The embedder's bearer tokens.
pub struct Directory;

#[async_trait]
impl Authenticate for Directory {
    async fn authenticate(&self, token: &str) -> Option<Name> {
        (token == ALICE_TOKEN)
            .then(|| Name::new("alice").ok())
            .flatten()
    }
}

/// One tool, `echo`, offered to the Speaker in agent mode.
pub struct EchoTools;

#[async_trait]
impl ExternalToolProvider for EchoTools {
    fn tools(&self) -> Vec<ExternalToolDef> {
        vec![ExternalToolDef {
            name: "echo".into(),
            description: "Repeats its text".into(),
            input_schema: serde_json::json!({
                "type": "object",
                "properties": {"text": {"type": "string"}},
            }),
        }]
    }

    async fn invoke(
        &self,
        _ctx: ExternalToolContext,
        call: ExternalToolCall,
    ) -> Result<ExternalToolOutcome, ExternalToolError> {
        let text = call.arguments["text"].as_str().unwrap_or_default();
        Ok(ExternalToolOutcome::Immediate(text.to_owned()))
    }
}

/// A chat platform in memory: what is posted, by group.
#[derive(Default)]
pub struct LoopChat {
    posts: Mutex<Vec<(PostTarget, String)>>,
}

impl LoopChat {
    pub fn posts(&self) -> Vec<(PostTarget, String)> {
        lock(&self.posts).clone()
    }
}

#[async_trait]
impl ChatSurface for LoopChat {
    fn platform(&self) -> &str {
        PLATFORM
    }

    async fn post(
        &self,
        target: PostTarget,
        markdown: &str,
        operation_id: &str,
    ) -> Result<Posted, SurfaceError> {
        lock(&self.posts).push((target, markdown.to_owned()));
        Ok(Posted {
            message_ref: format!("posted-{operation_id}"),
            thread_ref: None,
            duplicate: false,
        })
    }
}

/// The notice posted in a bound group when an agent is admitted.
pub fn join_notice(agent: &str, duty: Option<&str>) -> String {
    match duty {
        Some(duty) => format!("{agent} joined: {duty}"),
        None => format!("{agent} joined"),
    }
}

/// What [`Watcher`] read through its `Admin`.
#[derive(Default)]
pub struct Seen {
    /// Alice is a person on the roster the component read at start.
    pub alice_on_roster: bool,
    pub events: Vec<Event>,
}

/// A component that reads the roster and follows the log.
pub struct Watcher {
    pub seen: Arc<Mutex<Seen>>,
}

#[async_trait]
impl Component for Watcher {
    fn name(&self) -> &str {
        "watcher"
    }

    async fn run(&self, ctx: ComponentContext) -> anyhow::Result<()> {
        let mut events = ctx.admin.subscribe();
        let roster = ctx.admin.roster().await?;
        let alice = Name::new("alice")?;
        lock(&self.seen).alice_on_roster = roster.principal(&alice).is_some();
        loop {
            tokio::select! {
                () = ctx.shutdown.cancelled() => return Ok(()),
                event = events.recv() => match event {
                    Ok(event) => lock(&self.seen).events.push(event),
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                    Err(error) => return Err(error.into()),
                },
            }
        }
    }
}

/// Adds [`STAMP`] to every outbound A2A request, and counts them.
#[derive(Default)]
pub struct StampHeader {
    pub stamped: Mutex<usize>,
}

#[async_trait]
impl A2aRequestCustomizer for StampHeader {
    async fn customize(
        &self,
        request: &mut OutboundRequest,
        _attribution: Option<&Attribution>,
    ) -> anyhow::Result<()> {
        request.headers.insert(STAMP, "assembly-consumer".parse()?);
        *lock(&self.stamped) += 1;
        Ok(())
    }
}

/// A component that reaches an A2A agent through [`StampHeader`] and
/// records the name on its card.
pub struct AgentCard {
    pub url: String,
    pub customizer: Arc<StampHeader>,
    pub name: Arc<Mutex<Option<String>>>,
}

#[async_trait]
impl Component for AgentCard {
    fn name(&self) -> &str {
        "agent-card"
    }

    async fn run(&self, ctx: ComponentContext) -> anyhow::Result<()> {
        let client = A2aClient::connect(Target::parse(&self.url)?, self.customizer.clone()).await?;
        *lock(&self.name) = client.card().map(|card| card.name.clone());
        ctx.shutdown.cancelled().await;
        Ok(())
    }
}

/// Write the deployment file into `dir`: loopback on any port, data in
/// `dir`, Alice as the Speaker. No `[[tokens]]`: [`Directory`] decides.
pub fn write_config(dir: &Path) -> anyhow::Result<PathBuf> {
    let file = dir.join("senated.toml");
    let text = format!(
        r#"
listen = "127.0.0.1:0"
data_dir = '{data}'
database_url = 'sqlite:{db}'
locale = "en"

[roster]
speaker = "senator::alice"

[[roster.principals]]
handle = "alice"
accounts = [{{ platform = "{PLATFORM}", id = "{ALICE_USER}" }}]

[[roster.agents]]
name = "worker"
owner = "alice"
"#,
        data = dir.display(),
        db = dir.join("unused.db").display(),
    );
    std::fs::write(&file, text).with_context(|| format!("writing {}", file.display()))?;
    Ok(file)
}

/// The embedder's half of every hook: what the test reads back.
pub struct Hooks {
    pub chat: Arc<LoopChat>,
    pub gateway: ChatGateway,
    pub seen: Arc<Mutex<Seen>>,
    pub a2a_url: String,
    pub customizer: Arc<StampHeader>,
    pub card_name: Arc<Mutex<Option<String>>>,
}

impl Hooks {
    pub fn new(a2a_url: String) -> Self {
        let chat = Arc::new(LoopChat::default());
        let gateway = ChatGateway::new(chat.clone()).with_join_messages(join_notice);
        Self {
            chat,
            gateway,
            seen: Arc::default(),
            a2a_url,
            customizer: Arc::default(),
            card_name: Arc::default(),
        }
    }
}

/// Assemble the daemon over `dir`: the log in `dir/senate.db`, opened by
/// the embedder and handed in as the store.
pub async fn assemble(dir: &Path, hooks: &Hooks) -> anyhow::Result<senated::Senated> {
    let file = write_config(dir)?;
    let config = SenatedConfig::load(&file)?;
    let url = format!("sqlite:{}", dir.join("senate.db").display());
    let store = sins::storage::connect(&url).await?;
    let daemon = Assembly::new(config)
        .config_file(&file)
        .store(store)
        .auth(Arc::new(Directory))
        .external_tools(Arc::new(EchoTools))
        .chat_gateway(hooks.gateway.clone())?
        // Takes effect only on the IPC gateway `[chat_gateway]` configures,
        // which this daemon has none of: one surface is mounted above.
        .remote_join_messages(join_notice)
        .component(Watcher {
            seen: hooks.seen.clone(),
        })
        .component(AgentCard {
            url: hooks.a2a_url.clone(),
            customizer: hooks.customizer.clone(),
            name: hooks.card_name.clone(),
        })
        .start()
        .await?;
    Ok(daemon)
}
