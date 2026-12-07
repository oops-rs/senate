//! Operator-owned declarations shared by machine and server configurations.
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use senate_core::{CommitteeId, SenatorName};
use serde::{Deserialize, Serialize};

#[derive(Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
pub struct Config {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub a2a_senators: Vec<A2a>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub acp_senators: Vec<Acp>,
}

#[derive(Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct Seat {
    pub name: SenatorName,
    pub committee: CommitteeId,
    pub duty: Option<String>,
    #[serde(default = "enabled")]
    pub enabled: bool,
    #[serde(default = "backoff")]
    pub reconnect_backoff_secs: u64,
}

fn enabled() -> bool {
    true
}
fn backoff() -> u64 {
    2
}

#[derive(Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct A2a {
    #[serde(flatten)]
    pub seat: Seat,
    pub url: String,
    pub token_env: Option<String>,
    pub token_file: Option<PathBuf>,
    /// For a direct JSON-RPC endpoint, select streaming or polling explicitly.
    /// Base URLs ending in a slash and card JSON URLs default to discovery.
    pub streaming: Option<bool>,
}

#[derive(Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Acp {
    #[serde(flatten)]
    pub seat: Seat,
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    pub cwd: Option<PathBuf>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub env_passthrough: Vec<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub trust_senate_tools: bool,
}

fn env_name(name: &str) -> bool {
    let mut chars = name.bytes();
    chars
        .next()
        .is_some_and(|c| c == b'_' || c.is_ascii_alphabetic())
        && chars.all(|c| c == b'_' || c.is_ascii_alphanumeric())
}

impl Config {
    pub fn seats(&self) -> impl Iterator<Item = &Seat> {
        self.a2a_senators
            .iter()
            .map(|s| &s.seat)
            .chain(self.acp_senators.iter().map(|s| &s.seat))
    }

    pub fn validate_machine(&self, person: &senate_core::Name) -> Result<(), String> {
        self.validate()?;
        if self.seats().any(|s| s.name.name() == person) {
            return Err(format!("managed senator {person} is the machine's person"));
        }
        Ok(())
    }

    pub fn validate(&self) -> Result<(), String> {
        let mut names = BTreeSet::new();
        for seat in self.seats() {
            if !names.insert(&seat.name) {
                return Err(format!("duplicate managed senator name {}", seat.name));
            }
            if seat.reconnect_backoff_secs == 0 {
                return Err(format!(
                    "{}: reconnect_backoff_secs must be positive",
                    seat.name
                ));
            }
            if seat.duty.as_ref().is_some_and(|d| {
                d.trim().is_empty()
                    || d.contains(['\r', '\n'])
                    || d.chars().count() > senate_core::duty::MAX_DUTY_CHARS
            }) {
                return Err(format!(
                    "{}: duty must be one short nonempty line",
                    seat.name
                ));
            }
        }
        for agent in &self.a2a_senators {
            if !reqwest::Url::parse(&agent.url).is_ok_and(|url| {
                matches!(url.scheme(), "http" | "https")
                    && url.has_host()
                    && url.username().is_empty()
                    && url.password().is_none()
                    && url.query().is_none()
                    && url.fragment().is_none()
            }) {
                return Err(format!(
                    "a2a_senators {}: expected an HTTP(S) URL without credentials, query or fragment",
                    agent.seat.name
                ));
            }
            if (agent.token_env.is_some() && agent.token_file.is_some())
                || agent.token_env.as_deref().is_some_and(|v| !env_name(v))
                || agent
                    .token_file
                    .as_ref()
                    .is_some_and(|p| p.as_os_str().is_empty())
            {
                return Err(format!(
                    "a2a_senators {}: specify at most one valid token_env or token_file",
                    agent.seat.name
                ));
            }
        }
        for agent in &self.acp_senators {
            if agent.command.trim().is_empty() || agent.command.contains('\0') {
                return Err(format!(
                    "acp_senators {}: command must name an executable",
                    agent.seat.name
                ));
            }
            if !agent
                .env
                .keys()
                .chain(&agent.env_passthrough)
                .all(|k| env_name(k))
                || agent
                    .env
                    .values()
                    .chain(&agent.args)
                    .any(|v| v.contains('\0'))
            {
                return Err(format!(
                    "acp_senators {}: invalid environment or argument",
                    agent.seat.name
                ));
            }
            if agent.cwd.as_ref().is_some_and(|p| p.as_os_str().is_empty()) {
                return Err(format!(
                    "acp_senators {}: cwd must name a directory",
                    agent.seat.name
                ));
            }
        }
        Ok(())
    }

    pub fn resolve_paths(&mut self, file: &Path) {
        let base = file.parent().unwrap_or(Path::new("."));
        for agent in &mut self.a2a_senators {
            if let Some(path) = &mut agent.token_file {
                *path = base.join(&*path);
            }
        }
        for agent in &mut self.acp_senators {
            if let Some(cwd) = &mut agent.cwd {
                *cwd = base.join(&*cwd);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const A2A: &str =
        "[[a2a_senators]]\nname='build-bot'\ncommittee='ops'\nurl='https://example.test'\n";
    const ACP: &str = "[[acp_senators]]\nname='local'\ncommittee='ops'\ncommand='goose'\n";

    #[test]
    fn all_entries_validate_and_only_enabled_entries_run() {
        let config: Config = toml::from_str(&format!("{A2A}{ACP}enabled=false")).unwrap();
        assert!(config.validate().is_ok());
        assert_eq!(config.enabled().count(), 1);
        assert_eq!(config.a2a_senators[0].seat.reconnect_backoff_secs, 2);
        assert!(!config.acp_senators[0].trust_senate_tools);
        let trusted: Config = toml::from_str(&format!("{ACP}trust_senate_tools=true")).unwrap();
        assert!(trusted.validate().is_ok());
        assert!(trusted.acp_senators[0].trust_senate_tools);
        for invalid in [
            format!("{A2A}{}", ACP.replace("'local'", "'build-bot'")),
            A2A.replace("https://", "file://"),
            A2A.replace("https://", "https://secret@"),
            format!("{A2A}token_env='KEY'\ntoken_file='key'"),
            format!("{A2A}reconnect_backoff_secs=0"),
            format!("{ACP}enbaled=false"),
            format!("{ACP}env_passthrough=['']"),
            ACP.replace("'goose'", "' '"),
            ACP.replace("'ops'", "'not valid'"),
            A2A.replace("'build-bot'", "'speaker'"),
            format!("{}enabled=false", ACP.replace("'goose'", "''")),
        ] {
            assert!(
                toml::from_str::<Config>(&invalid)
                    .map_or(true, |config| config.validate().is_err())
            );
        }
    }
}
