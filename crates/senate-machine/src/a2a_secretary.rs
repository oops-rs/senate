//! `[[a2a_secretaries]]` in `senate.toml`: an external A2A agent that works
//! the Speaker's desk.
//!
//! ```toml
//! [[a2a_secretaries]]
//! name = "orca"
//! url = "https://orca.example/"            # base or card URL
//! # endpoint = true                        # `url` is the JSON-RPC endpoint itself
//! # streaming = true                       # with `endpoint`: it streams (SSE)
//! headers = { authorization = "env:ORCA_TOKEN" }
//! duty = "Routes the desk from Feishu"
//! committees = ["office"]                  # `office` is always among them
//! allowed_committees = ["ios-*", "infra"]  # empty: every committee
//! ```
//!
//! The daemon seats it like any managed A2A senator ([`crate::managed`]) and
//! keeps it reconnecting. Declaring it here is half of its authority: it may
//! start, restore and stop hosted senators only once a person has also put
//! it on the Speaker's desk, and then only in `allowed_committees`.
//!
//! It has no local process to bind a session to, so it is named by a
//! virtual session id ([`session_id`]). That id proves nothing on its own:
//! the daemon serves it only from a caller that passes the operator-origin
//! check a person's own `senate spawn` passes (never from inside a hosted
//! session's process tree), and only for spawn, restore and stop.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};

use senate_a2a::{StaticHeaders, Target};
use senate_core::{CommitteeId, SenatorName};
use serde::{Deserialize, Serialize};

use crate::ipc::{A2aCard, SessionSelector};

/// What a virtual session id of an A2A secretary starts with.
pub const SESSION_PREFIX: &str = "a2a:secretary-";
/// The committee every secretary sits on.
pub const OFFICE: &str = crate::daemon::default_secretary::COMMITTEE;
/// A header value read from the daemon's environment: `env:VAR_NAME`.
const ENV_PREFIX: &str = "env:";

/// One `[[a2a_secretaries]]` entry.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct A2aSecretary {
    /// The senator it sits as.
    pub name: SenatorName,
    /// Its base or Agent Card URL; with `endpoint`, its JSON-RPC endpoint.
    pub url: String,
    /// `url` is the JSON-RPC endpoint itself: no Agent Card is read.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub endpoint: bool,
    /// With `endpoint`: the endpoint streams.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub streaming: bool,
    /// Headers sent with every request to it. A value `env:VAR_NAME` is
    /// read from the daemon's environment at each connection.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub headers: BTreeMap<String, String>,
    /// Its duty; absent, the Agent Card's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duty: Option<String>,
    /// The committees it joins; `office` is always among them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub committees: Vec<CommitteeId>,
    /// Where it may start, restore and stop hosted senators: exact names
    /// and trailing-`*` prefixes (`ios-*`). Empty: every committee.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allowed_committees: Vec<String>,
}

// Header values may be secrets written in the file: never printed.
impl std::fmt::Debug for A2aSecretary {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("A2aSecretary")
            .field("name", &self.name)
            .field("url", &self.url)
            .field("endpoint", &self.endpoint)
            .field("streaming", &self.streaming)
            .field("headers", &self.headers.keys().collect::<Vec<_>>())
            .field("duty", &self.duty)
            .field("committees", &self.committees)
            .field("allowed_committees", &self.allowed_committees)
            .finish()
    }
}

fn office() -> CommitteeId {
    CommitteeId::new(OFFICE).unwrap_or_else(|_| unreachable!("a valid committee id"))
}

fn env_name(name: &str) -> bool {
    let mut chars = name.bytes();
    chars
        .next()
        .is_some_and(|c| c == b'_' || c.is_ascii_alphabetic())
        && chars.all(|c| c == b'_' || c.is_ascii_alphanumeric())
}

/// Whether `committee` matches one of `patterns` (an exact name, or a
/// prefix ending in `*`). No patterns: every committee does.
pub fn committee_allowed(patterns: &[String], committee: &CommitteeId) -> bool {
    patterns.is_empty()
        || patterns
            .iter()
            .any(|pattern| match pattern.strip_suffix('*') {
                Some(prefix) => committee.as_str().starts_with(prefix),
                None => pattern == committee.as_str(),
            })
}

impl A2aSecretary {
    /// The committees it sits on: `office` first, then the configured ones.
    pub fn committees(&self) -> Vec<CommitteeId> {
        let mut seen = BTreeSet::new();
        std::iter::once(office())
            .chain(self.committees.iter().cloned())
            .filter(|committee| seen.insert(committee.clone()))
            .collect()
    }

    /// Whether it may start, restore or stop a hosted senator on `committee`.
    pub fn allows(&self, committee: &CommitteeId) -> bool {
        committee_allowed(&self.allowed_committees, committee)
    }

    /// The virtual session id it is named by in a [`SessionSelector`].
    pub fn session_id(&self) -> String {
        session_id(&self.name)
    }

    /// Where the agent is found.
    pub fn target(&self) -> anyhow::Result<Target> {
        let url = reqwest::Url::parse(&self.url)?;
        Ok(if self.endpoint {
            Target::Endpoint {
                url,
                streaming: self.streaming,
            }
        } else {
            Target::Card(url)
        })
    }

    /// Its headers with every `env:VAR_NAME` value read through `env`. An
    /// unset or empty variable is an error naming the variable, never a
    /// request sent without the credential.
    pub fn resolved_headers(
        &self,
        env: impl Fn(&str) -> Option<String>,
    ) -> Result<BTreeMap<String, String>, String> {
        self.headers
            .iter()
            .map(|(name, value)| {
                let value = match value.strip_prefix(ENV_PREFIX) {
                    Some(var) => env(var)
                        .map(|v| v.trim().to_owned())
                        .filter(|v| !v.is_empty())
                        .ok_or_else(|| {
                            format!("header {name}: environment variable {var} is not set")
                        })?,
                    None => value.trim().to_owned(),
                };
                Ok((name.clone(), value))
            })
            .collect()
    }

    /// [`Self::resolved_headers`] from the daemon's environment, as what
    /// every request to the agent carries. Kept out of debug output.
    pub fn static_headers(&self) -> anyhow::Result<StaticHeaders> {
        let resolved = self
            .resolved_headers(|var| std::env::var(var).ok())
            .map_err(anyhow::Error::msg)?;
        resolved
            .iter()
            .try_fold(StaticHeaders::new(), |headers, (name, value)| {
                headers.with_sensitive(name, value)
            })
    }

    fn validate(&self) -> Result<(), String> {
        let name = &self.name;
        if !reqwest::Url::parse(&self.url).is_ok_and(|url| {
            matches!(url.scheme(), "http" | "https")
                && url.has_host()
                && url.username().is_empty()
                && url.password().is_none()
                && url.query().is_none()
                && url.fragment().is_none()
        }) {
            return Err(format!(
                "a2a_secretaries {name}: expected an HTTP(S) URL without credentials, query or fragment"
            ));
        }
        if self.streaming && !self.endpoint {
            return Err(format!(
                "a2a_secretaries {name}: streaming is read only with endpoint = true (an Agent Card says whether the agent streams)"
            ));
        }
        if self.duty.as_ref().is_some_and(|d| {
            d.trim().is_empty()
                || d.contains(['\r', '\n'])
                || d.chars().count() > senate_core::duty::MAX_DUTY_CHARS
        }) {
            return Err(format!(
                "a2a_secretaries {name}: duty must be one short nonempty line"
            ));
        }
        for (header, value) in &self.headers {
            let named = reqwest::header::HeaderName::from_bytes(header.as_bytes()).is_ok();
            let valued = match value.strip_prefix(ENV_PREFIX) {
                Some(var) => env_name(var),
                None => {
                    !value.trim().is_empty()
                        && reqwest::header::HeaderValue::from_str(value).is_ok()
                }
            };
            if !named || !valued {
                // Never echo the value: it may be a secret.
                return Err(format!(
                    "a2a_secretaries {name}: header {header:?} needs a valid name and a value (or env:VAR_NAME)"
                ));
            }
        }
        for pattern in &self.allowed_committees {
            let valid = match pattern.strip_suffix('*') {
                Some(prefix) => {
                    !prefix.contains('*')
                        && (prefix.is_empty()
                            || CommitteeId::new(prefix.trim_end_matches(['-', '_', '.'])).is_ok())
                }
                None => CommitteeId::new(pattern).is_ok(),
            };
            if !valid {
                return Err(format!(
                    "a2a_secretaries {name}: allowed_committees entry {pattern:?} must be a committee name or a prefix ending in `*`"
                ));
            }
        }
        Ok(())
    }
}

/// Check every `[[a2a_secretaries]]` entry, and that none takes the name of
/// the machine's person or of another declared seat (`taken`).
pub fn validate<'a>(
    secretaries: &[A2aSecretary],
    person: &senate_core::Name,
    taken: impl IntoIterator<Item = &'a SenatorName>,
) -> Result<(), String> {
    let mut names: BTreeSet<&SenatorName> = taken.into_iter().collect();
    for secretary in secretaries {
        secretary.validate()?;
        if secretary.name.name() == person {
            return Err(format!(
                "a2a_secretaries {}: this is the machine's person",
                secretary.name
            ));
        }
        if !names.insert(&secretary.name) {
            return Err(format!(
                "a2a_secretaries {}: duplicate managed senator name",
                secretary.name
            ));
        }
    }
    Ok(())
}

/// The virtual session id of the A2A secretary `name`.
pub fn session_id(name: &SenatorName) -> String {
    format!("{SESSION_PREFIX}{name}")
}

/// The selector that names the A2A secretary `name`.
pub fn selector(name: &SenatorName) -> SessionSelector {
    SessionSelector {
        session_id: Some(session_id(name)),
        claude_pid: None,
    }
}

/// Whether `selector` claims to be an A2A secretary. A claim only: who may
/// make it and whether such a secretary exists are checked where it is
/// served.
pub fn is_claimed(selector: &SessionSelector) -> bool {
    selector
        .session_id
        .as_deref()
        .is_some_and(|id| id.starts_with(SESSION_PREFIX))
}

/// The senator `selector` claims to be, when it names an A2A secretary.
pub fn senator_of(selector: &SessionSelector) -> Option<SenatorName> {
    selector
        .session_id
        .as_deref()?
        .strip_prefix(SESSION_PREFIX)?
        .parse()
        .ok()
}

/// What the daemon learned of each secretary while connected: its Agent
/// Card and how many turns it is working on. In memory only.
#[derive(Clone, Default)]
pub struct Live(Arc<Mutex<BTreeMap<SenatorName, Seen>>>);

#[derive(Clone, Default)]
struct Seen {
    card: Option<A2aCard>,
    /// The seat's turn counter and when it connected; `None` while down.
    connection: Option<(senate_a2a::seat::Activity, chrono::DateTime<chrono::Utc>)>,
}

impl Live {
    fn lock(&self) -> std::sync::MutexGuard<'_, BTreeMap<SenatorName, Seen>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// A connection to `name` was made: its card (none for a bare
    /// endpoint) and the seat's turn counter.
    pub(crate) fn connected(
        &self,
        name: &SenatorName,
        card: Option<A2aCard>,
        activity: senate_a2a::seat::Activity,
    ) {
        let mut seen = self.lock();
        let entry = seen.entry(name.clone()).or_default();
        // A bare endpoint has no card; one read earlier stays.
        if card.is_some() {
            entry.card = card;
        }
        entry.connection = Some((activity, chrono::Utc::now()));
    }

    /// The connection to `name` ended: no turn is in flight.
    pub(crate) fn disconnected(&self, name: &SenatorName) {
        if let Some(entry) = self.lock().get_mut(name) {
            entry.connection = None;
        }
    }

    pub fn card(&self, name: &SenatorName) -> Option<A2aCard> {
        self.lock().get(name).and_then(|seen| seen.card.clone())
    }

    /// The turns `name` is working on now, and since when it is connected.
    pub fn connection(&self, name: &SenatorName) -> Option<(usize, chrono::DateTime<chrono::Utc>)> {
        self.lock()
            .get(name)
            .and_then(|seen| seen.connection.as_ref())
            .map(|(activity, since)| (activity.turns(), *since))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(text: &str) -> Vec<A2aSecretary> {
        #[derive(Deserialize)]
        struct File {
            a2a_secretaries: Vec<A2aSecretary>,
        }
        toml::from_str::<File>(text).unwrap().a2a_secretaries
    }

    const MINIMAL: &str = "[[a2a_secretaries]]\nname = 'orca'\nurl = 'https://orca.example/'\n";

    fn person() -> senate_core::Name {
        "alice".parse().unwrap()
    }

    #[test]
    fn a_minimal_entry_sits_on_office_unrestricted_and_reads_its_card() {
        let secretary = parse(MINIMAL).remove(0);
        assert_eq!(secretary.name.to_string(), "orca");
        assert!(!secretary.endpoint && !secretary.streaming);
        assert!(secretary.headers.is_empty() && secretary.duty.is_none());
        assert_eq!(secretary.committees(), vec![office()]);
        assert!(secretary.allows(&"anything".parse().unwrap()));
        assert!(matches!(secretary.target().unwrap(), Target::Card(_)));
        assert_eq!(secretary.session_id(), "a2a:secretary-orca");
        assert_eq!(validate(&[secretary], &person(), []), Ok(()));
    }

    #[test]
    fn every_field_parses_and_office_is_always_a_committee() {
        let secretary = parse(
            r#"
[[a2a_secretaries]]
name = "orca"
url = "https://orca.example/rpc"
endpoint = true
streaming = true
headers = { authorization = "env:ORCA_TOKEN", "x-team" = "ios" }
duty = "Routes the desk from Feishu"
committees = ["ios-bugfix", "office", "ios-bugfix"]
allowed_committees = ["ios-*", "infra"]
"#,
        )
        .remove(0);
        assert_eq!(
            secretary.target().unwrap(),
            Target::Endpoint {
                url: "https://orca.example/rpc".parse().unwrap(),
                streaming: true,
            }
        );
        assert_eq!(
            secretary.duty.as_deref(),
            Some("Routes the desk from Feishu")
        );
        assert_eq!(
            secretary.committees(),
            vec![office(), "ios-bugfix".parse().unwrap()]
        );
        assert_eq!(secretary.allowed_committees, ["ios-*", "infra"]);
        assert_eq!(
            validate(std::slice::from_ref(&secretary), &person(), []),
            Ok(())
        );
        // What is written is what is read back.
        #[derive(Serialize)]
        struct File<'a> {
            a2a_secretaries: &'a [A2aSecretary],
        }
        let written = toml::to_string(&File {
            a2a_secretaries: std::slice::from_ref(&secretary),
        })
        .unwrap();
        assert_eq!(parse(&written), [secretary]);
    }

    #[test]
    fn env_headers_resolve_at_connection_and_a_missing_secret_is_an_error() {
        let secretary = parse(&format!(
            "{MINIMAL}headers = {{ authorization = 'env:ORCA_TOKEN', 'x-team' = ' ios ' }}\n"
        ))
        .remove(0);
        let env = |var: &str| (var == "ORCA_TOKEN").then(|| " Bearer s3cret\n".to_owned());
        assert_eq!(
            secretary.resolved_headers(env).unwrap(),
            BTreeMap::from([
                ("authorization".to_owned(), "Bearer s3cret".to_owned()),
                ("x-team".to_owned(), "ios".to_owned()),
            ])
        );
        for unset in [None, Some(String::new()), Some("  ".to_owned())] {
            let error = secretary.resolved_headers(|_| unset.clone()).unwrap_err();
            assert_eq!(
                error,
                "header authorization: environment variable ORCA_TOKEN is not set"
            );
        }
        // Neither a debug print nor an error shows a value written in the file.
        let literal = parse(&format!(
            "{MINIMAL}headers = {{ authorization = 'Bearer s3cret' }}\n"
        ))
        .remove(0);
        assert!(!format!("{literal:?}").contains("s3cret"));
        assert!(format!("{literal:?}").contains("authorization"));
    }

    #[test]
    fn allowed_committees_match_exact_names_and_trailing_star_prefixes() {
        let allowed = |patterns: &[&str], committee: &str| {
            let patterns: Vec<String> = patterns.iter().map(ToString::to_string).collect();
            committee_allowed(&patterns, &committee.parse().unwrap())
        };
        // Empty: unrestricted.
        assert!(allowed(&[], "billing"));
        // Exact.
        assert!(allowed(&["ios-bugfix"], "ios-bugfix"));
        assert!(!allowed(&["ios-bugfix"], "ios-bugfix-2"));
        assert!(!allowed(&["ios-bugfix"], "ios"));
        // Prefix glob.
        assert!(allowed(&["ios-*"], "ios-bugfix"));
        assert!(allowed(&["ios-*"], "ios-"));
        assert!(!allowed(&["ios-*"], "ios"));
        assert!(!allowed(&["ios-*"], "macos-ios-port"));
        // Any pattern suffices; a `*` elsewhere is not a wildcard.
        assert!(allowed(&["ios-*", "infra"], "infra"));
        assert!(!allowed(&["ios-*", "infra"], "infrastructure"));
        assert!(allowed(&["*"], "billing"));
    }

    #[test]
    fn invalid_entries_are_refused_by_name_without_echoing_secrets() {
        let other: SenatorName = "build-bot".parse().unwrap();
        for (entry, taken, expect) in [
            (MINIMAL.replace("https://", "file://"), None, "HTTP(S) URL"),
            (
                MINIMAL.replace("https://", "https://u:p@"),
                None,
                "HTTP(S) URL",
            ),
            (
                format!("{MINIMAL}streaming = true\n"),
                None,
                "endpoint = true",
            ),
            (format!("{MINIMAL}duty = ' '\n"), None, "duty"),
            (
                format!("{MINIMAL}headers = {{ 'bad name' = 'v' }}\n"),
                None,
                "header",
            ),
            (
                format!("{MINIMAL}headers = {{ a = 'env:1BAD' }}\n"),
                None,
                "header",
            ),
            (
                format!("{MINIMAL}headers = {{ a = \"hunter2\\nhunter2\" }}\n"),
                None,
                "header",
            ),
            (
                format!("{MINIMAL}allowed_committees = ['']\n"),
                None,
                "allowed_committees",
            ),
            (
                format!("{MINIMAL}allowed_committees = ['i*s']\n"),
                None,
                "allowed_committees",
            ),
            (
                format!("{MINIMAL}allowed_committees = ['not valid']\n"),
                None,
                "allowed_committees",
            ),
            (
                MINIMAL.replace("'orca'", "'alice'"),
                None,
                "machine's person",
            ),
            (
                MINIMAL.replace("'orca'", "'build-bot'"),
                Some(&other),
                "duplicate",
            ),
            (format!("{MINIMAL}{MINIMAL}"), None, "duplicate"),
        ] {
            let error = validate(&parse(&entry), &person(), taken).unwrap_err();
            assert!(error.contains(expect), "{entry}: {error}");
            assert!(!error.contains("hunter2"), "{error}");
        }
        assert!(toml::from_str::<toml::Table>(&format!("{MINIMAL}urll = 'x'\n")).is_ok());
        #[derive(Deserialize)]
        struct File {
            #[allow(dead_code)]
            a2a_secretaries: Vec<A2aSecretary>,
        }
        assert!(toml::from_str::<File>(&format!("{MINIMAL}urll = 'x'\n")).is_err());
    }

    #[test]
    fn a_selector_names_a_secretary_only_by_its_prefixed_id() {
        let orca: SenatorName = "orca".parse().unwrap();
        let named = selector(&orca);
        assert!(is_claimed(&named));
        assert_eq!(senator_of(&named), Some(orca));
        for other in [
            SessionSelector::default(),
            SessionSelector {
                session_id: Some("orca".into()),
                claude_pid: None,
            },
            SessionSelector {
                session_id: Some("acp:managed-1".into()),
                claude_pid: Some(7),
            },
        ] {
            assert!(!is_claimed(&other));
            assert_eq!(senator_of(&other), None);
        }
    }
}
