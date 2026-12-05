//! `senate senator a2a`: an A2A v1.0 agent sits as a senator for as long as this
//! command runs. The bridge itself is [`senate_a2a`]; this is the command:
//! its flags, where the secrets come from, and which Senate it reaches.
//!
//! Secrets are never arguments: the agent's bearer token and any secret
//! header come from environment variables named on the command line.
//!
//! The command reaches the Senate over HTTP with a person's token: the one
//! in `senate.toml` (a team Senate at `server_url`), or `--server` with
//! `--token-env`. A Senate this machine hosts (`[local]`) gives out no
//! HTTP token, so it is refused with a word on what to do instead.

use super::completion;
use clap_complete::engine::ArgValueCandidates;
use std::sync::Arc;

use anyhow::{Context as _, anyhow, bail};
use clap::Args;
use senate_a2a::{
    A2aClient, A2aSenator, CancellationToken, HttpSenate, SeatConfig, StaticHeaders, Target,
};
use senate_core::{CommitteeId, SenatorName};

use crate::config::Hosted;
use crate::{BridgeConfig, Paths};

#[derive(Args)]
pub(super) struct A2a {
    /// The agent's base URL (its card is at
    /// `<url>/.well-known/agent-card.json`) or its agent card's URL.
    #[arg(long, value_name = "URL")]
    url: String,
    /// The committee to sit on. Default: this directory's (`senate committee where`).
    #[arg(long, add = ArgValueCandidates::new(completion::committees))]
    committee: Option<CommitteeId>,
    /// The name it is addressed by on the committee (its senator name).
    /// Default: `a2a-` and the agent card's name.
    #[arg(long, value_name = "NAME")]
    alias: Option<SenatorName>,
    /// Its one-line duty. Default: from the agent card's description and
    /// skills.
    #[arg(long)]
    duty: Option<String>,
    /// The environment variable holding the agent's bearer token.
    #[arg(long, value_name = "ENV_VAR")]
    bearer_env: Option<String>,
    /// An extra header on every request to the agent, `NAME=VALUE`; not
    /// for secrets (use --header-env). Repeat for more.
    #[arg(long = "header", value_name = "NAME=VALUE")]
    headers: Vec<String>,
    /// A header whose value is read from an environment variable,
    /// `NAME=ENV_VAR`. Repeat for more.
    #[arg(long = "header-env", value_name = "NAME=ENV_VAR")]
    header_envs: Vec<String>,
    /// The Senate server to sit in, instead of senate.toml's `server_url`.
    #[arg(long, value_name = "URL", requires = "token_env")]
    server: Option<String>,
    /// With --server: the environment variable holding your Senate token.
    #[arg(long, value_name = "ENV_VAR", requires = "server")]
    token_env: Option<String>,
}

fn from_env(var: &str, what: &str) -> anyhow::Result<String> {
    match std::env::var(var) {
        Ok(value) if !value.trim().is_empty() => Ok(value.trim().to_owned()),
        Ok(_) => bail!("{what}: the environment variable {var} is empty"),
        Err(_) => bail!("{what}: the environment variable {var} is not set"),
    }
}

fn split_pair<'a>(pair: &'a str, flag: &str) -> anyhow::Result<(&'a str, &'a str)> {
    pair.split_once('=')
        .filter(|(name, _)| !name.trim().is_empty())
        .map(|(name, value)| (name.trim(), value))
        .ok_or_else(|| anyhow!("{flag} takes NAME=VALUE, not {pair:?}"))
}

impl A2a {
    fn headers(&self) -> anyhow::Result<StaticHeaders> {
        let mut headers = match &self.bearer_env {
            Some(var) => StaticHeaders::bearer(&from_env(var, "--bearer-env")?)?,
            None => StaticHeaders::new(),
        };
        for pair in &self.headers {
            let (name, value) = split_pair(pair, "--header")?;
            headers = headers.with(name, value)?;
        }
        for pair in &self.header_envs {
            let (name, var) = split_pair(pair, "--header-env")?;
            headers = headers.with_sensitive(name, &from_env(var, "--header-env")?)?;
        }
        Ok(headers)
    }

    /// The Senate server and the person's token.
    fn senate(&self, paths: &Paths) -> anyhow::Result<HttpSenate> {
        if let (Some(server), Some(var)) = (&self.server, &self.token_env) {
            return HttpSenate::new(server, &from_env(var, "--token-env")?);
        }
        let file = paths.config();
        let hosted = Hosted::load(&file).unwrap_or_default();
        let config = BridgeConfig::load_unchecked(&file)
            .with_context(|| format!("reading {}", file.display()))?;
        if hosted.local.is_some() || config.server_url.is_empty() || config.token.is_empty() {
            bail!(
                "This machine's Senate is hosted here and gives out no HTTP token, so `senate senator a2a` \
                 cannot sit in it yet. Give --server <URL> and --token-env <ENV_VAR> for a Senate \
                 reached over HTTP."
            );
        }
        HttpSenate::new(&config.server_url, &config.token)
    }
}

/// `a2a-` and the card's name as a senator name: lowercase letters, digits
/// and dashes, at most 63 characters.
fn default_name(card_name: &str) -> anyhow::Result<SenatorName> {
    let mut slug = String::new();
    for c in card_name.chars().flat_map(char::to_lowercase) {
        if c.is_ascii_alphanumeric() {
            slug.push(c);
        } else if !slug.ends_with('-') {
            slug.push('-');
        }
    }
    let slug = slug.trim_matches('-');
    let slug = if slug.is_empty() { "agent" } else { slug };
    let mut name = format!("a2a-{slug}");
    name.truncate(63);
    let name = name.trim_end_matches('-');
    name.parse().map_err(|e| {
        anyhow!("no senator name from the card's name {card_name:?}: {e}; give --alias")
    })
}

pub(super) fn run(args: A2a) -> anyhow::Result<()> {
    let paths = Paths::from_env()?;
    let locale = BridgeConfig::locale_at(&paths.config());
    let target = Target::parse(&args.url)?;
    let headers = args.headers()?;
    let senate = args.senate(&paths)?;
    super::runtime(true)?.block_on(async move {
        let committee = super::committee_here(args.committee.clone()).await?;
        let agent = A2aClient::connect(target, Arc::new(headers))
            .await
            .context("reaching the A2A agent")?;
        let card_name = agent.card().map(|c| c.name.clone()).unwrap_or_default();
        let senator = match args.alias.clone() {
            Some(name) => name,
            None => default_name(&card_name)?,
        };
        let mut config = SeatConfig::new(senator.clone(), vec![committee.clone()]);
        config.duty = args.duty.clone();
        let bridge = A2aSenator::new(Arc::new(senate), agent.clone(), config);
        let streaming = if agent.supports_streaming() {
            locale.pick("，流式", ", streaming")
        } else {
            ""
        };
        eprintln!(
            "{}",
            locale.pick(
                format!(
                    "已将 {card_name:?}（{}{streaming}）作为 senator::{senator} 入席 {committee}。按 Ctrl-C 离席。",
                    agent.endpoint(),
                ),
                format!(
                    "Sitting {card_name:?} ({}{streaming}) as senator::{senator} on {committee}. Ctrl-C to leave.",
                    agent.endpoint(),
                ),
            )
        );
        if let Some(duty) = bridge.duty() {
            eprintln!("{}", locale.pick(format!("职责：{duty}"), format!("Duty: {duty}")));
        }
        let shutdown = CancellationToken::new();
        let stop = shutdown.clone();
        tokio::spawn(async move {
            stopped().await;
            stop.cancel();
        });
        bridge.run(shutdown).await?;
        eprintln!(
            "{}",
            locale.pick(
                format!("senator::{senator} 已离开 {committee}。"),
                format!("senator::{senator} left {committee}."),
            )
        );
        Ok(())
    })
}

/// Ctrl-C, or SIGTERM on Unix.
async fn stopped() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        if let Ok(mut term) = signal(SignalKind::terminate()) {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                _ = term.recv() => {}
            }
            return;
        }
    }
    let _ = tokio::signal::ctrl_c().await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_default_name_is_a_slug_of_the_card() {
        assert_eq!(
            default_name("Geo Route Agent!").unwrap().as_str(),
            "a2a-geo-route-agent"
        );
        assert_eq!(default_name("  ").unwrap().as_str(), "a2a-agent");
        assert_eq!(
            default_name("Ünïcode ☃ bot").unwrap().as_str(),
            "a2a-n-code-bot"
        );
        assert!(default_name(&"x".repeat(200)).unwrap().as_str().len() <= 63);
    }

    #[test]
    fn header_pairs_need_a_name() {
        assert_eq!(
            split_pair("X-Team=blue", "--header").unwrap(),
            ("X-Team", "blue")
        );
        assert_eq!(split_pair("X-Empty=", "--header").unwrap(), ("X-Empty", ""));
        assert!(split_pair("=blue", "--header").is_err());
        assert!(split_pair("nopair", "--header").is_err());
    }
}
