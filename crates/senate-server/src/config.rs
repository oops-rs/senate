//! Senate deployment configuration. Only validated runtime settings enter SINS.
use serde::Deserialize;
use sins::{
    RosterConfig,
    engine::{ServerConfig as RuntimeConfig, TokenConfig, redact_url},
};
use std::{
    fmt,
    ops::{Deref, DerefMut},
    path::{Path, PathBuf},
};

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("reading {path}: {source}")]
    Read {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("parsing config: {0}")]
    Parse(#[from] toml::de::Error),
    #[error("invalid config: {0}")]
    Invalid(String),
}

impl From<sins::engine::ConfigError> for ConfigError {
    fn from(sins::engine::ConfigError::Invalid(message): sins::engine::ConfigError) -> Self {
        Self::Invalid(message)
    }
}

/// Deployment options wrap the listener-free engine configuration.
#[derive(Clone, Deserialize)]
#[serde(from = "FileConfig")]
pub struct ServerConfig {
    /// Runtime settings supplied to the kernel.
    pub runtime: RuntimeConfig,
    /// Bind address for the Senate HTTP listener.
    pub listen: String,
    /// Private state directory for daemon components.
    pub data_dir: PathBuf,
    /// Additional top-level sections for downstream applications.
    pub extra: toml::Table,
}

// `[triggers]` belongs to an extension: the kernel must not take it for its own.
#[derive(Deserialize)]
struct FileConfig {
    listen: String,
    #[serde(default = "default_data_dir")]
    data_dir: PathBuf,
    #[serde(default, rename = "triggers")]
    extension: Option<toml::Value>,
    #[serde(flatten)]
    runtime: RuntimeConfig,
    #[serde(flatten)]
    extra: toml::Table,
}

impl From<FileConfig> for ServerConfig {
    fn from(mut file: FileConfig) -> Self {
        if let Some(ext) = file.extension {
            file.extra.insert("triggers".into(), ext);
        }
        Self {
            runtime: file.runtime,
            listen: file.listen,
            data_dir: file.data_dir,
            extra: file.extra,
        }
    }
}

impl Deref for ServerConfig {
    type Target = RuntimeConfig;
    fn deref(&self) -> &RuntimeConfig {
        &self.runtime
    }
}
impl DerefMut for ServerConfig {
    fn deref_mut(&mut self) -> &mut RuntimeConfig {
        &mut self.runtime
    }
}

impl From<RuntimeConfig> for ServerConfig {
    fn from(runtime: RuntimeConfig) -> Self {
        Self {
            runtime,
            listen: "127.0.0.1:0".into(),
            data_dir: default_data_dir(),
            extra: toml::Table::new(),
        }
    }
}

impl fmt::Debug for ServerConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ServerConfig")
            .field("listen", &self.listen)
            .field("data_dir", &self.data_dir)
            .field("runtime", &self.runtime)
            .field("extra", &self.extra.keys().collect::<Vec<_>>())
            .finish()
    }
}

fn default_data_dir() -> PathBuf {
    PathBuf::from("data")
}

impl ServerConfig {
    /// Read, parse and validate a config file.
    pub fn load(path: &Path) -> Result<Self, ConfigError> {
        let text = std::fs::read_to_string(path).map_err(|source| ConfigError::Read {
            path: path.to_path_buf(),
            source,
        })?;
        Self::from_toml_str(&text)
    }

    /// Parse and validate config text.
    pub fn from_toml_str(text: &str) -> Result<Self, ConfigError> {
        let config: Self = parse(text)?;
        parse::<senate_core::FormerTriggers>(text)?
            .check(config.locale)
            .map_err(ConfigError::Invalid)?;
        config.validate()?;
        Ok(config)
    }

    /// In-memory deployment with an ephemeral loopback port.
    pub fn new(roster: RosterConfig, tokens: Vec<TokenConfig>) -> Self {
        RuntimeConfig::new(roster, tokens).into()
    }
}

/// TOML errors retain the entire input for Debug and quote a source line in
/// Display. Keep the location and reason only.
fn parse<T: serde::de::DeserializeOwned>(text: &str) -> Result<T, ConfigError> {
    toml::from_str(text).map_err(|error: toml::de::Error| {
        let line = error
            .span()
            .and_then(|span| text.get(..span.start))
            .map(|prefix| prefix.bytes().filter(|&b| b == b'\n').count() + 1);
        let reason = redact_url(error.message());
        let message = match line {
            Some(line) => format!("line {line}: {reason}"),
            None => reason,
        };
        ConfigError::Parse(serde::de::Error::custom(message))
    })
}

/// Listener-free builder used when HTTP support is disabled.
#[cfg(not(feature = "http"))]
pub struct Server;
#[cfg(not(feature = "http"))]
impl Server {
    pub fn builder(
        config: ServerConfig,
        store: std::sync::Arc<dyn sins::storage::LogStore>,
    ) -> sins::engine::ServerBuilder {
        // `/v1/me` reports Senate's version, as with HTTP.
        sins::engine::Server::builder(config.runtime, store)
            .product_version(env!("CARGO_PKG_VERSION"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sins::{DEFAULT_SENATE_NAME, Locale, Name, api::SSE_PING_SECS};
    use std::time::Duration;

    const EXAMPLE: &str = include_str!("../config/senate-server.example.toml");

    fn name(s: &str) -> Name {
        Name::new(s).unwrap()
    }

    #[test]
    fn example_config_parses_and_keeps_extra_sections() {
        let config = ServerConfig::from_toml_str(EXAMPLE).unwrap();
        assert_eq!(config.service_run_limit, None);
        assert_eq!(config.tokens.len(), 2);
        let roster = config.roster().unwrap();
        let alice = roster.resolve("Alice").unwrap();
        assert_eq!(alice.handle.as_str(), "alice");
        assert_eq!(alice.account_ids("chat").collect::<Vec<_>>(), ["u_alice"]);
        assert!(roster.principal(&name("bob")).is_some());
        assert_eq!(roster.agents().len(), 1, "claude is seated from the start");
        let claude: sins::SenatorName = "claude".parse().unwrap();
        assert_eq!(roster.owner_of(&claude), Some(&name("alice")));
        assert_eq!(roster.named_speaker(), None);
        assert_eq!(config.senate_name().as_str(), DEFAULT_SENATE_NAME);
        assert_eq!(config.parent, None);
        assert_eq!(config.sse_ping_secs, SSE_PING_SECS);
        assert_eq!(config.presence_grace(), Duration::from_secs(150));
        assert_eq!(config.locale, Locale::default());
        assert!(config.extra.contains_key("gateway"));
    }

    #[test]
    fn the_locale_the_senate_name_and_the_speaker_come_from_config() {
        let config = ServerConfig::from_toml_str(
            r#"
            name = "north-desk"
            parent = "acme"
            listen = "127.0.0.1:0"
            database_url = "memory:"
            locale = "en"

            [roster]
            speaker = "claude"
            agents = [{ name = "claude", owner = "alice" }]

            [[roster.principals]]
            handle = "alice"

            [[roster.principals]]
            handle = "bob"
            "#,
        )
        .unwrap();
        assert_eq!(config.locale, Locale::En);
        assert_eq!(config.senate_name(), name("north-desk"));
        assert_eq!(
            config.parent.as_ref().map(ToString::to_string).as_deref(),
            Some("acme")
        );
        // A bare name in a Senate with a parent is the parent's senator.
        let roster = config.roster().unwrap();
        assert_eq!(roster.named_speaker(), None);
        assert_eq!(
            roster.speaker().map(|s| s.id.to_string()).as_deref(),
            Some("/acme::senator::claude")
        );
        assert_eq!(
            roster.owner_of(&"claude".parse().unwrap()),
            Some(&name("alice"))
        );
        let bad = "listen = 'x'\ndatabase_url = 'memory:'\nlocale = 'fr'";
        assert!(matches!(
            ServerConfig::from_toml_str(bad),
            Err(ConfigError::Parse(_))
        ));
    }

    #[test]
    fn a_senate_name_that_is_a_keyword_or_not_a_slug_is_refused() {
        let text =
            |senate: &str| format!("name = '{senate}'\nlisten = 'x'\ndatabase_url = 'memory:'");
        for keyword in ["senator", "speaker", "committee", "guest"] {
            assert!(
                matches!(
                    ServerConfig::from_toml_str(&text(keyword)),
                    Err(ConfigError::Invalid(_))
                ),
                "accepted: {keyword}"
            );
        }
        for bad in ["North Desk", "acme/north-desk"] {
            assert!(
                matches!(
                    ServerConfig::from_toml_str(&text(bad)),
                    Err(ConfigError::Parse(_))
                ),
                "accepted: {bad}"
            );
        }
        assert!(ServerConfig::from_toml_str(&text("north-desk")).is_ok());
    }

    #[test]
    fn intervals_must_be_positive() {
        for key in [
            "sse_ping_secs",
            "presence_grace_secs",
            "presence_disconnected_secs",
        ] {
            let text = format!("listen = 'x'\ndatabase_url = 'memory:'\n{key} = 0");
            assert!(
                matches!(
                    ServerConfig::from_toml_str(&text),
                    Err(ConfigError::Invalid(_))
                ),
                "accepted {key} = 0"
            );
        }
        let text = "listen = 'x'\ndatabase_url = 'memory:'\npresence_grace_secs = 2";
        let config = ServerConfig::from_toml_str(text).unwrap();
        assert_eq!(config.presence_grace(), Duration::from_secs(2));
        assert_eq!(config.lease_secs, 900);
        let text = "listen = 'x'\ndatabase_url = 'memory:'\nlease_secs = 120";
        assert!(
            matches!(
                ServerConfig::from_toml_str(text),
                Err(ConfigError::Invalid(_))
            ),
            "the lease must outlast the disconnect"
        );
    }

    #[test]
    fn unknown_sections_are_kept_not_rejected() {
        let config = ServerConfig::from_toml_str(
            r#"
            listen = "127.0.0.1:0"
            database_url = "memory:"

            [gateway]
            addr = "http://127.0.0.1:50051"

            [speaker]
            answer_fallback_secs = 60
            "#,
        )
        .unwrap();
        let gateway = config.extra["gateway"].as_table().unwrap();
        assert_eq!(gateway["addr"].as_str(), Some("http://127.0.0.1:50051"));
        let speaker = config.extra["speaker"].as_table().unwrap();
        assert_eq!(speaker["answer_fallback_secs"].as_integer(), Some(60));
        assert!(!config.extra.contains_key("listen"));
        assert_eq!(config.data_dir, PathBuf::from("data"));
    }

    #[test]
    fn tokens_are_validated() {
        let roster = "[roster]\n[[roster.principals]]\nhandle = \"alice\"\n";
        let bad = [
            // neither
            "[[tokens]]\nperson = \"alice\"",
            // both
            "[[tokens]]\nperson = \"alice\"\ntoken = \"t\"\ntoken_sha256 = \"00\"",
            // not hex
            "[[tokens]]\nperson = \"alice\"\ntoken_sha256 = \"zz\"",
            // wrong length
            "[[tokens]]\nperson = \"alice\"\ntoken_sha256 = \"abcd\"",
            // empty
            "[[tokens]]\nperson = \"alice\"\ntoken = \"\"",
            // a person the roster does not list
            "[[tokens]]\nperson = \"mallory\"\ntoken = \"t\"",
        ];
        for tokens in bad {
            let text =
                format!("listen = \"127.0.0.1:0\"\ndatabase_url = \"memory:\"\n{tokens}\n{roster}");
            assert!(
                matches!(
                    ServerConfig::from_toml_str(&text),
                    Err(ConfigError::Invalid(_))
                ),
                "accepted: {tokens}"
            );
        }
        let bad_name = "listen = \"x\"\ndatabase_url = \"memory:\"\n[[tokens]]\nperson = \"Al/ice\"\ntoken = \"t\"";
        assert!(matches!(
            ServerConfig::from_toml_str(bad_name),
            Err(ConfigError::Parse(_))
        ));
    }

    #[test]
    fn a_roster_that_breaks_its_rules_is_refused() {
        // A person listed twice; an agent whose person is not listed; one
        // name run by two people; an agent named like a person; a named
        // Speaker nobody runs, with several people listed.
        let alice_and_bob =
            "[[roster.principals]]\nhandle = \"alice\"\n[[roster.principals]]\nhandle = \"bob\"";
        for roster in [
            "[[roster.principals]]\nhandle = \"alice\"\n[[roster.principals]]\nhandle = \"alice\"".to_string(),
            "agents = [{ name = \"copilot\", owner = \"bob\" }]\n[[roster.principals]]\nhandle = \"alice\"".to_string(),
            format!("agents = [{{ name = \"claude\", owner = \"alice\" }}, {{ name = \"claude\", owner = \"bob\" }}]\n{alice_and_bob}"),
            format!("agents = [{{ name = \"bob\", owner = \"alice\" }}]\n{alice_and_bob}"),
            format!("speaker = \"claude\"\n{alice_and_bob}"),
        ] {
            let text = format!("listen = 'x'\ndatabase_url = 'memory:'\n[roster]\n{roster}");
            assert!(
                matches!(
                    ServerConfig::from_toml_str(&text),
                    Err(ConfigError::Invalid(_))
                ),
                "accepted: {roster}"
            );
        }
        // A path inside an agent's name is not a name at all.
        let nested = "listen = 'x'\ndatabase_url = 'memory:'\n[roster]\nagents = [{ name = \"alice/claude\", owner = \"alice\" }]\n[[roster.principals]]\nhandle = \"alice\"";
        assert!(matches!(
            ServerConfig::from_toml_str(nested),
            Err(ConfigError::Parse(_))
        ));
    }

    #[test]
    fn parse_errors_do_not_quote_url_credentials() {
        let text =
            "listen = 'x'\ndatabase_url = 'postgres://user:pw@db/log?password=hidden&token=secret";
        let error = ServerConfig::from_toml_str(text).unwrap_err();
        for shown in [error.to_string(), format!("{error:?}")] {
            assert!(
                !shown.contains("hidden") && !shown.contains("secret") && !shown.contains("pw@")
            );
            assert!(shown.contains("line 2"));
        }
    }

    #[test]
    fn extensions_do_not_capture_runtime_fields_or_credentials() {
        let config = ServerConfig::from_toml_str(
            r#"
            listen = "127.0.0.1:0"
            database_url = "memory:"
            [[roster.principals]]
            handle = "alice"
            [[tokens]]
            person = "alice"
            token = "example-token"
            [triggers]
            x = 1
            "#,
        )
        .unwrap();
        assert_eq!(config.extra.len(), 1);
        assert_eq!(config.extra["triggers"]["x"].as_integer(), Some(1));
        assert!(!format!("{config:?}").contains("example-token"));
    }

    #[test]
    fn a_schedule_or_webhook_that_is_still_configured_is_refused() {
        for table in ["schedules", "webhooks"] {
            let text = format!(
                "listen = \"127.0.0.1:0\"\ndatabase_url = \"memory:\"\n[[{table}]]\nname = \"ci\"\nenabled = false\n"
            );
            let refused = ServerConfig::from_toml_str(&text).unwrap_err().to_string();
            assert!(refused.contains("senate order propose"), "{refused}");
        }
        let empty =
            "schedules = []\nwebhooks = []\nlisten = \"127.0.0.1:0\"\ndatabase_url = \"memory:\"\n";
        assert!(ServerConfig::from_toml_str(empty).is_ok());

        // Not even a file that cannot be read as either shows its secrets.
        let wrong = "schedules = 1\nlisten = \"127.0.0.1:0\"\ndatabase_url = \"memory:\"\n[[tokens]]\ntoken = \"example-token\"\nperson = \"alice\"\n[[roster.principals]]\nhandle = \"alice\"\n";
        let refused = ServerConfig::from_toml_str(wrong).unwrap_err();
        assert!(!format!("{refused} {refused:?}").contains("example-token"));
    }

    #[test]
    fn config_watchdog_overrides() {
        let defaults = sins::engine::WatchdogConfig::default();
        assert!(defaults.enabled);
        assert_eq!(
            (
                defaults.check_interval_secs,
                defaults.orphan_grace_secs,
                defaults.request_silent_secs,
                defaults.stale_acceptance_secs
            ),
            (60, 120, 1_800, 86_400)
        );
        let config = ServerConfig::from_toml_str(
            "listen = \"127.0.0.1:0\"\ndatabase_url = \"memory:\"\n[watchdog]\nenabled = false\nrequest_silent_secs = 600\n",
        )
        .unwrap();
        assert!(!config.watchdog.enabled);
        assert_eq!(config.watchdog.request_silent_secs, 600);
        assert_eq!(config.watchdog.orphan_grace_secs, 120);
        assert!(!config.extra.contains_key("watchdog"));
    }
}
