//! What a Senate ACP session needs to resume: how its agent was started and
//! the agent's own session ID. One JSON file per session under
//! `<SENATE_HOME>/acp/`, beside its transcript.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::ipc::AcpLaunch;
use crate::paths::Paths;
use crate::session::Runtime;

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Record {
    pub launch: AcpLaunch,
    /// The agent's session ID (`session/new`), for `session/load`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_session: Option<String>,
    #[serde(default)]
    pub load_session: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_name: Option<String>,
}

pub fn dir(paths: &Paths) -> PathBuf {
    paths.home().join("acp")
}

/// The file name stem for `session_key` (`acp:<nonce>`), when it is one.
fn stem(session_key: &str) -> Option<&str> {
    Runtime::Acp
        .native_id(session_key)
        .filter(|id| !id.is_empty() && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'))
}

pub fn record_path(paths: &Paths, session_key: &str) -> Option<PathBuf> {
    stem(session_key).map(|stem| dir(paths).join(format!("{stem}.json")))
}

pub fn transcript_path(paths: &Paths, session_key: &str) -> Option<PathBuf> {
    stem(session_key).map(|stem| dir(paths).join(format!("{stem}.jsonl")))
}

pub fn load(paths: &Paths, session_key: &str) -> Option<Record> {
    let text = std::fs::read_to_string(record_path(paths, session_key)?).ok()?;
    let mut record: Record = serde_json::from_str(&text).ok()?;
    if let Some(name) = &record.launch.agent
        && !record.launch.command.is_empty()
    {
        if super::presets::command(name)? != record.launch.command {
            return None;
        }
        record.launch.agent = None;
    }
    Some(record)
}

pub fn save(paths: &Paths, session_key: &str, record: &Record) -> anyhow::Result<()> {
    let path = record_path(paths, session_key)
        .ok_or_else(|| anyhow::anyhow!("not an ACP session key: {session_key}"))?;
    std::fs::create_dir_all(dir(paths))?;
    crate::fsmode::set_mode(&dir(paths), 0o700)?;
    let temp = path.with_extension("json.tmp");
    std::fs::write(&temp, serde_json::to_vec_pretty(record)?)?;
    crate::fsmode::set_mode(&temp, 0o600)?;
    std::fs::rename(temp, path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn records_round_trip_and_odd_keys_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::new(dir.path());
        let key = Runtime::Acp.session_key("0190abc-def");
        let record = Record {
            launch: AcpLaunch {
                command: vec!["agy".into(), "acp".into()],
                ..Default::default()
            },
            agent_session: Some("s-1".into()),
            load_session: true,
            agent_name: None,
        };
        save(&paths, &key, &record).unwrap();
        let mut legacy = record.clone();
        legacy.launch.agent = Some("agy".into());
        save(&paths, &key, &legacy).unwrap();
        assert_eq!(load(&paths, &key), Some(record));
        legacy.launch.agent = Some("pi".into());
        save(&paths, &key, &legacy).unwrap();
        assert!(load(&paths, &key).is_none());
        assert!(record_path(&paths, "acp:../x").is_none());
        assert!(record_path(&paths, "claude:abc").is_none());
    }
}
