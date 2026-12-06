//! Proven in-memory session bindings for managed ACP seats.
//!
//! A managed ACP seat is spawned by the bridge daemon itself and receives
//! Senate traffic over its own A2A/ACP seat driver, not through the daemon's
//! inbox push queue. To let its child process call Senate MCP tools without
//! weakening zero-trust:
//! - Each spawned managed ACP process gets a fresh `acp:managed-<uuid>` key.
//! - The daemon captures the child's [`kernel_process::BoundProcess`] before
//!   sending `session/new` (which mounts `senate mcp --acp-session <key>`).
//! - Any IPC request naming that key must come from a peer inside the child's
//!   proven process tree, and is refused person-only and Speaker desk actions.
//! - Dropping the [`Registration`] guard unregisters the seat immediately.

use std::collections::BTreeMap;
use std::io;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use chrono::{DateTime, Utc};
use senate_core::{Address, CommitteeId, SenatorName};

use crate::agent::AgentSource;
use crate::ipc::SessionSelector;
use crate::kernel_process;
use crate::session::{Runtime, Session, SessionState};

pub(crate) const SESSION_PREFIX: &str = "acp:managed-";

pub(crate) fn new_session_id() -> String {
    format!("{SESSION_PREFIX}{}", uuid::Uuid::new_v4())
}

pub(crate) fn is_managed_acp(session: &Session) -> bool {
    session.session_id.starts_with(SESSION_PREFIX)
}

#[derive(Clone)]
pub(crate) struct BridgeContext {
    pub(crate) registry: Arc<Registry>,
    pub(crate) host_binary: PathBuf,
    pub(crate) home: PathBuf,
}

impl BridgeContext {
    pub(crate) fn mcp_server_entry(&self, session_id: &str) -> serde_json::Value {
        serde_json::json!({
            "name": "senate",
            "command": self.host_binary,
            "args": ["mcp", "--acp-session", session_id],
            "env": [{"name": crate::paths::HOME_ENV, "value": self.home}],
        })
    }
}

struct Entry {
    session_id: String,
    agent: SenatorName,
    committee: CommitteeId,
    cwd: PathBuf,
    pid: u32,
    owner: kernel_process::BoundProcess,
    started_at: DateTime<Utc>,
}

impl Entry {
    fn to_session(&self) -> Session {
        Session {
            incarnation: 1,
            session_id: self.session_id.clone(),
            runtime: Runtime::Acp,
            agent: self.agent.clone(),
            agent_source: AgentSource::Harness,
            cwd: self.cwd.clone(),
            git_root: None,
            branch: None,
            inferred_committee: None,
            committee_source: None,
            joined_committee: Some(self.committee.clone()),
            socket: None,
            token: None,
            claude_pid: Some(self.pid),
            transcript_path: None,
            state: SessionState::Live,
            started_at: self.started_at,
            last_seen: Utc::now(),
            socket_ok: None,
        }
    }
}

#[derive(Default)]
pub(crate) struct Registry {
    entries: Mutex<BTreeMap<String, Entry>>,
}

pub(crate) struct Registration {
    registry: Arc<Registry>,
    session_id: String,
}

impl Drop for Registration {
    fn drop(&mut self) {
        let mut entries = self
            .registry
            .entries
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        entries.remove(&self.session_id);
    }
}

impl Registry {
    pub(crate) fn register(
        self: &Arc<Self>,
        session_id: String,
        agent: SenatorName,
        committee: CommitteeId,
        cwd: PathBuf,
        pid: u32,
    ) -> io::Result<Registration> {
        let process = kernel_process::inspect(pid)?;
        let owner = kernel_process::BoundProcess::capture(process.identity)?;
        let entry = Entry {
            session_id: session_id.clone(),
            agent,
            committee,
            cwd,
            pid,
            owner,
            started_at: Utc::now(),
        };
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        entries.insert(session_id.clone(), entry);
        Ok(Registration {
            registry: Arc::clone(self),
            session_id,
        })
    }

    pub(crate) fn session(&self, selector: &SessionSelector) -> Option<Session> {
        let sid = selector.session_id.as_deref()?;
        if !sid.starts_with(SESSION_PREFIX) {
            return None;
        }
        let entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        entries.get(sid).map(Entry::to_session)
    }

    pub(crate) fn sessions(&self) -> Vec<Session> {
        let entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        entries.values().map(Entry::to_session).collect()
    }

    pub(crate) fn owns(&self, session_id: &str, peer_pid: u32) -> bool {
        let entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        entries
            .get(session_id)
            .is_some_and(|entry| entry.owner.contains(peer_pid, 64))
    }

    pub(crate) fn insert_agent_processes(&self, out: &mut BTreeMap<u32, String>) {
        let entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        for entry in entries.values() {
            out.insert(entry.pid, Address::senator(&entry.agent).in_text());
        }
    }
}

#[cfg(all(test, unix))]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::companion::CompanionConfig;
    use crate::daemon::{
        CODEX_PUSH_TIMEOUT, CodexAppServerAdapter, Common, Front, Relay, Shared, Timing,
        WATCH_CAPACITY, approval_guard,
    };
    use crate::ipc::{Request, codes};
    use crate::paths::Paths;
    use senate_core::Locale;
    use tokio::sync::broadcast;

    async fn test_front(dir: &std::path::Path) -> Arc<Front> {
        let paths = Paths::new(dir);
        paths.ensure_home().unwrap();
        let mut config =
            crate::BridgeConfig::new("http://127.0.0.1:1", "tok", "alice".parse().unwrap());
        config.locale = Locale::En;
        std::fs::write(paths.senate_toml(), toml::to_string(&config).unwrap()).unwrap();

        let timing = Timing::default();
        let (watch, _) = broadcast::channel(WATCH_CAPACITY);
        let codex = CodexAppServerAdapter {
            transport: crate::delivery::codex::Transport::Proxy {
                program: PathBuf::from("codex"),
            },
            routes: Default::default(),
            lookup: None,
            timeout: CODEX_PUSH_TIMEOUT,
        };
        let relay = Arc::new(Relay::new(
            codex.transport.clone(),
            (timing.backoff_base, timing.backoff_max),
            watch.clone(),
        ));
        let common = Common {
            scope_fixture: false,
            local: None,
            owned_codex_backends: false,
            #[cfg(target_os = "macos")]
            protected_hosting: false,
            observe: None,
            host_binary: PathBuf::from("senate"),
            timing,
            codex,
            relay: relay.clone(),
            watch: watch.clone(),
            notifications: None,
            companion_config: CompanionConfig::default(),
            home: paths.home().to_path_buf(),
            codex_sessions: Arc::new(Mutex::new(BTreeMap::new())),
        };
        let shared = Shared::open(config, &paths.state_db(), 0, &common, true).unwrap();
        Arc::new(Front::new(shared, relay, watch, Arc::default()))
    }

    #[tokio::test]
    async fn managed_acp_proves_identity_and_cannot_reach_person_only_or_desk_tools() {
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let front = test_front(dir.path()).await;
        let shared = front.primary().clone();

        let mut child = tokio::process::Command::new("/bin/sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let child_pid = child.id().unwrap();

        let session_id = new_session_id();
        let registration = shared
            .managed_acp
            .register(
                session_id.clone(),
                "local-helper".parse().unwrap(),
                "ops".parse().unwrap(),
                dir.path().to_path_buf(),
                child_pid,
            )
            .unwrap();
        let selector = SessionSelector {
            session_id: Some(session_id.clone()),
            claude_pid: None,
        };

        // 1. Proven caller identity resolves only for the managed child process.
        let caller = front
            .caller_session(Some(child_pid))
            .unwrap()
            .expect("managed child resolves its caller session");
        assert_eq!(caller.session_id, session_id);
        assert_eq!(caller.senator.as_str(), "local-helper");
        assert_eq!(
            caller.committee.as_ref().map(CommitteeId::as_str),
            Some("ops")
        );
        assert!(
            front
                .caller_session(Some(std::process::id()))
                .unwrap()
                .is_none()
        );

        assert_eq!(
            front
                .verify_selector_owner(Some(child_pid), &selector)
                .unwrap(),
            session_id
        );
        assert_eq!(
            front
                .verify_bound_selector(Some(child_pid), &selector)
                .unwrap(),
            session_id
        );
        assert!(
            front
                .verify_selector_owner(Some(std::process::id()), &selector)
                .is_err()
        );
        assert!(front.verify_selector_owner(None, &selector).is_err());

        // 2. Person-only / operator-only IPC is refused for the managed child's process tree.
        assert!(approval_guard::person_only(&Request::EnsureSecretary).is_some());
        assert!(approval_guard::operator_only(&Request::Docket {
            session: SessionSelector::default(),
            committee: None,
        }));
        let refused = front
            .refuse_agent_caller(Some(child_pid), "person only")
            .await
            .unwrap_err();
        assert!(
            refused.message.contains("senator::local-helper"),
            "unexpected refusal: {}",
            refused.message
        );

        // 3. Speaker desk tools are refused even if the server lists the name as Speaker.
        let desk_err = match front.presiding(&selector).await {
            Err(err) => err,
            Ok((_, agent)) => panic!("managed ACP seat unexpectedly presided as {agent}"),
        };
        assert_eq!(desk_err.code, codes::NOT_PRESIDING);

        // 4. Managed ACP seats cannot re-join a different committee.
        let join_err = shared
            .on_join(&selector, "ops".parse().unwrap(), None)
            .await
            .unwrap_err();
        assert!(join_err.message.contains("fixed by configuration"));

        drop(registration);
        let _ = child.kill().await;
        let _ = child.wait().await;
        assert!(front.caller_session(Some(child_pid)).unwrap().is_none());
    }
}
