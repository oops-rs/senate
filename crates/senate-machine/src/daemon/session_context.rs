//! Local socket only. Neither session discovery nor observation touches activity,
//! starts a host, or takes the wake or delivery path.
use super::*;
use crate::context::{self, RefreshOptions, SessionContextReport, SessionSeatMetadata};

/// Admission uses the kernel peer identity, never the unverified session
/// string. A verified ACP adapter runs exactly one session per process.
struct SnapshotSlot(Arc<Front>, u32);
impl Drop for SnapshotSlot {
    fn drop(&mut self) {
        lock(&self.0.snapshot_peers).remove(&self.1);
    }
}
impl SnapshotSlot {
    fn reserve(front: &Arc<Front>, peer: Option<u32>) -> Option<Self> {
        let pid = peer?;
        let mut active = lock(&front.snapshot_peers);
        if active.len() >= 16 || !active.insert(pid) {
            return None;
        }
        Some(Self(front.clone(), pid))
    }
}

impl Front {
    /// Verify the adapter process itself, not any descendant that could
    /// otherwise speak for the session. Recheck after waiting for forget.
    pub(super) async fn acp_usage(
        self: &Arc<Self>,
        peer: Option<u32>,
        mut record: context::AcpOccupancyRecord,
    ) -> Result<bool, IpcError> {
        if !self.primary().config.context.enabled || peer.is_none() {
            return Ok(false);
        }
        let Some(slot) = SnapshotSlot::reserve(self, peer) else {
            return Ok(false);
        };
        let front = self.clone();
        let guard = self.primary().history_index.clone().lock_owned().await;
        tokio::task::spawn_blocking(move || {
            let _slot = slot;
            let shared = front.primary();
            let _guard = guard;
            let id = &record.logical_session_id;
            let Some(session) = shared.store.session(id).map_err(internal)? else {
                return Ok(false);
            };
            if session.runtime != Runtime::Acp
                || !session.is_live()
                || session.claude_pid != peer
                || shared.hosts.unpublished(id)
                || session.incarnation != record.incarnation
            {
                return Ok(false);
            }
            front.verify_session_instance(peer, &session)?;
            let Some(native) = context::resolve_identity(&shared.home, &session).native_session_id
            else {
                return Ok(false);
            };
            if record.native_session_id.as_deref()
                != Some(&context::source::acp_reference(id, &native))
            {
                return Ok(false);
            }
            record.native_session_id = Some(native);
            context::record_acp_occupancy(&shared.home, record, shared.config.context, false)
                .map_err(|_| IpcError::bad_request("ACP context unavailable"))
        })
        .await
        .map_err(IpcError::internal)?
    }

    pub(super) async fn session_context(
        self: &Arc<Self>,
        person_peer: Option<u32>,
        session_peer: Option<u32>,
        selector: SessionSelector,
        target: Option<String>,
        history: bool,
        windows: Vec<u64>,
    ) -> Result<SessionContextReport, IpcError> {
        let locale = self.primary().locale;
        let denied = || {
            let message = locale.pick(
                "仅可查看自己的会话或自己主持的当前委员会的会话。",
                "Inspect your own session or a session on the committee you currently chair.",
            );
            IpcError::new(codes::NOT_CHAIRING, message)
        };
        let _permit = self.context_readers.try_acquire().map_err(|_| {
            IpcError::bad_request(locale.pick(
                "上下文读取繁忙，请稍后重试。",
                "Context readers are busy. Try again shortly.",
            ))
        })?;
        let (shared, caller) = if selector == SessionSelector::default() {
            self.refuse_agent_caller(
                person_peer,
                "session_context",
                locale.pick(
                    "请在本人的终端中查看会话上下文。",
                    "Inspect session context from your own terminal.",
                ),
            )
            .await?;
            (self.primary().clone(), None)
        } else {
            let front = self.clone();
            let (shared, caller) =
                tokio::task::spawn_blocking(move || front.locate_with_activity(&selector, false))
                    .await
                    .map_err(IpcError::internal)?
                    .ok_or_else(denied)?;
            if !caller.is_live() || Shared::is_managed_acp(&caller) {
                return Err(denied());
            }
            self.verify_session_instance(session_peer, &caller)?;
            (shared, Some(caller))
        };
        let missing = || {
            IpcError::new(
                codes::NO_SESSION,
                locale.pick(
                    "请指定唯一的本机会话 ID。",
                    "Specify a unique local session ID.",
                ),
            )
        };
        let name = target
            .as_deref()
            .or_else(|| caller.as_ref().map(|s| s.session_id.as_str()));
        let (scope, label) = name
            .and_then(|n| n.split_once("::"))
            .map_or((None, name), |(c, n)| (Some(c), Some(n)));
        let committee = scope
            .map(CommitteeId::new)
            .transpose()
            .map_err(|_| missing())?;
        let role = if label == Some("chair") {
            let c = committee
                .clone()
                .or_else(|| caller.as_ref()?.committee().cloned())
                .ok_or_else(missing)?;
            if caller.as_ref().is_some_and(|s| s.committee() != Some(&c)) {
                return Err(denied());
            }
            Some((
                c.clone(),
                shared.verified_chair(&c).await?.ok_or_else(missing)?,
            ))
        } else {
            None
        };
        let id = name
            .filter(|_| scope.is_none() && role.is_none())
            .map(str::to_owned);
        let lookup = shared.clone();
        let exact = tokio::task::spawn_blocking(move || match id {
            Some(id) => lookup.store.session(&id).map_err(internal),
            None => Ok(None),
        })
        .await
        .map_err(IpcError::internal)??;
        let resolve_name = || async {
            // The listing cache can outlive a rename or remote reassignment.
            // If the server is unavailable only primary names can match.
            let aliases = if role.is_none() && label.is_some() {
                tokio::time::timeout(Duration::from_secs(2), shared.api.aliases())
                    .await
                    .ok()
                    .and_then(Result::ok)
            } else {
                None
            };
            let lookup = shared.clone();
            let role = role.clone();
            let committee = committee.clone();
            let label = label.map(str::to_owned);
            let actor = caller.clone();
            tokio::task::spawn_blocking(move || {
                let mut current = Vec::new();
                let mut older = Vec::new();
                let candidate = role
                    .as_ref()
                    .map(|(_, chair)| chair.as_str())
                    .or(label.as_deref());
                for s in lookup
                    .store
                    .context_candidates(candidate)
                    .map_err(internal)?
                {
                    if lookup.hosts.unpublished(&s.session_id)
                        || committee.as_ref().is_some_and(|c| s.committee() != Some(c))
                        || actor.as_ref().is_some_and(|a| {
                            a.session_id != s.session_id && a.committee() != s.committee()
                        })
                    {
                        continue;
                    }
                    if let Some((c, chair)) = &role {
                        if s.committee() == Some(c)
                            && &s.agent == chair
                            && (s.is_live()
                                || lookup
                                    .store
                                    .sleeping_phase(&s.session_id)
                                    .map_err(internal)?
                                    .is_some())
                        {
                            current.push(s);
                        }
                    } else if let Some(label) = label.as_deref() {
                        let primary = s.agent.as_str() == label;
                        if s.is_live() {
                            let alias = s
                                .committee()
                                .and_then(|c| aliases.as_ref()?.alias_of(c, &s.agent));
                            if primary || alias.is_some_and(|name| name.as_str() == label) {
                                current.push(s);
                            }
                        } else {
                            // Only an exact historical primary matched this query.
                            older.push(s);
                        }
                    } else if s.is_live() {
                        current.push(s);
                    }
                }
                let mut matches = if current.is_empty() { older } else { current };
                if matches.len() != 1 {
                    return Ok::<_, IpcError>(None);
                }
                Ok(matches.pop())
            })
            .await
            .map_err(IpcError::internal)??
            .ok_or_else(missing)
        };
        let (session, via_alias) = if let Some(found) = exact {
            (found, false)
        } else {
            let found = resolve_name().await?;
            let via_alias = role.is_none() && label.is_some_and(|n| n != found.agent.as_str());
            (found, via_alias)
        };
        if shared.hosts.unpublished(&session.session_id) {
            return Err(missing());
        }
        let authorize = || async {
            if via_alias && resolve_name().await?.session_id != session.session_id {
                return Err(missing());
            }
            if let Some(actor) = &caller
                && actor.session_id != session.session_id
            {
                let c = actor.committee().ok_or_else(denied)?;
                if session.committee() != Some(c)
                    || shared.verified_chair(c).await?.as_ref() != Some(&actor.agent)
                {
                    return Err(denied());
                }
            }
            if let Some((c, chair)) = &role
                && shared.verified_chair(c).await?.as_ref() != Some(chair)
            {
                return Err(denied());
            }
            let front = self.clone();
            let lookup = shared.clone();
            let actor = caller.clone();
            let subject = session.clone();
            tokio::task::spawn_blocking(move || {
                lookup.check_context_binding(&subject, actor.as_ref())?;
                if let Some(actor) = actor {
                    front.verify_session_instance(session_peer, &actor)?;
                }
                Ok::<_, IpcError>(())
            })
            .await
            .map_err(IpcError::internal)??;
            if caller.is_none() {
                self.refuse_agent_caller(
                    person_peer,
                    "session_context",
                    locale.pick(
                        "请在本人的终端中查看会话上下文。",
                        "Inspect session context from your own terminal.",
                    ),
                )
                .await?;
            }
            Ok(())
        };
        authorize().await?;
        let guard = match shared.history_index.clone().try_lock_owned() {
            Ok(guard) => guard,
            Err(_) => {
                #[cfg(test)]
                self.context_waiting.notify_one();
                let guard = shared.history_index.clone().lock_owned().await;
                authorize().await?;
                guard
            }
        };
        // Only role lookup verifies the target's current chair appointment.
        // An exact self-read can work offline with stale display information.
        let verified_target_chair = role.is_some();
        let worker = shared.clone();
        let subject = session.clone();
        let actor = caller.clone();
        let (stopped, cancel) = tokio::sync::oneshot::channel::<()>();
        let failed = move || {
            IpcError::bad_request(
                locale.pick("无法读取会话上下文。", "Unable to read session context."),
            )
        };
        let report = tokio::task::spawn_blocking(move || {
            let _guard = guard;
            if stopped.is_closed() {
                return Err(failed());
            }
            worker.check_context_binding(&subject, actor.as_ref())?;
            let seat = SessionSeatMetadata {
                senator: Some(subject.agent.clone()),
                committee: subject.committee().cloned(),
                chair: verified_target_chair,
                live: subject.is_live(),
                hibernated: worker
                    .store
                    .sleeping_phase(&subject.session_id)
                    .map_err(internal)?
                    == Some(ipc::Hibernation::Hibernated),
                ..Default::default()
            };
            let options = RefreshOptions {
                config: worker.config.context,
                seat,
                limits: Default::default(),
                max_batches: context::ON_DEMAND_MAX_BATCHES,
                include_history: history,
                requested_windows: &windows,
                now: chrono::Utc::now(),
            };
            if options.config.enabled && !worker.context_provenance(&subject).map_err(internal)? {
                return Ok(context::store::unavailable(
                    &subject,
                    options,
                    context::ContextUnavailableReason::MissingIdentity,
                ));
            }
            context::observe_session(&worker.home, &subject, options, || stopped.is_closed())
                .map_err(|_| failed())
        })
        .await
        .map_err(|_| failed())??;
        drop(cancel);
        authorize().await?;
        Ok(report)
    }
}

impl Shared {
    fn check_context_binding(
        &self,
        subject: &Session,
        caller: Option<&Session>,
    ) -> Result<(), IpcError> {
        for saved in std::iter::once(subject).chain(caller) {
            if self.hosts.unpublished(&saved.session_id)
                || !self
                    .store
                    .session(&saved.session_id)
                    .map_err(internal)?
                    .is_some_and(|s| {
                        s.incarnation == saved.incarnation
                            && s.runtime == saved.runtime
                            && s.agent == saved.agent
                            && s.committee() == saved.committee()
                            && s.socket == saved.socket
                            && s.claude_pid == saved.claude_pid
                            && s.transcript_path == saved.transcript_path
                            && s.state == saved.state
                            && s.started_at == saved.started_at
                    })
            {
                return Err(IpcError::new(
                    codes::NO_SESSION,
                    self.locale
                        .pick("会话已发生变化。", "Session binding changed."),
                ));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::HostedRegistration;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn registration(dir: &Path, id: &str) -> SessionUpsert {
        std::fs::create_dir_all(dir.join("sessions")).unwrap();
        SessionUpsert {
            session_id: id.into(),
            cwd: dir.into(),
            git_root: None,
            branch: None,
            inferred_committee: None,
            socket: None,
            token: None,
            claude_pid: None,
            transcript_path: Some(
                dir.join("sessions")
                    .join(format!("{id}.jsonl"))
                    .display()
                    .to_string(),
            ),
            ancestor_pids: vec![],
            runtime: Runtime::Codex,
            agent: id.parse().unwrap(),
            agent_source: crate::agent::AgentSource::Session,
        }
    }

    #[tokio::test]
    async fn live_alias_precedes_reused_history_and_snapshot_slots_are_bounded()
    -> anyhow::Result<()> {
        use senate_core::alias::{CommitteeAliases, KnownAliases};
        let home = tempfile::tempdir()?;
        let current = Arc::new(Mutex::new(CommitteeAliases::new()));
        let service = current.clone();
        let transport: crate::client::LocalTransport = Arc::new(move |req, _| {
            assert_eq!(req.url().path(), "/v1/committee-aliases");
            let body = serde_json::to_string(&*lock(&service)).unwrap();
            Box::pin(async move {
                Ok(http::Response::builder()
                    .status(200)
                    .header("content-type", "application/json")
                    .body(reqwest::Body::from(body))
                    .map_err(std::io::Error::other)?
                    .into())
            })
        });
        let front = Arc::new(
            machines::tests::test_front_with(home.path(), "studio", Some(transport)).await,
        );
        let shared = front.primary();
        let committee = CommitteeId::new("team")?;
        let inspect = || {
            front.session_context(
                Some(std::process::id()),
                None,
                Default::default(),
                Some("team::reviewer".into()),
                false,
                vec![],
            )
        };
        for id in ["first", "second"] {
            shared
                .store
                .upsert_session(&registration(home.path(), id))?;
            shared.store.join_session(id, &committee)?;
            let mut table = CommitteeAliases::new();
            table
                .set(&committee, "reviewer".parse()?, id.parse()?)
                .unwrap();
            *lock(&current) = table.clone();
            *lock(&shared.display_aliases) = Some((Instant::now(), KnownAliases::Scoped(table)));
            assert_eq!(inspect().await.unwrap().session_id, id);
            shared.remember_history_name(&shared.store.session(id)?.unwrap())?;
            // A remote rename while waiting leaves the display cache stale.
            let guard = shared.history_index.lock().await;
            let mut queued = Box::pin(inspect());
            tokio::select! {
                _ = front.context_waiting.notified() => {}
                _ = &mut queued => panic!("expected a queued read"),
            }
            *lock(&current) = CommitteeAliases::new();
            drop(guard);
            assert!(queued.await.is_err(), "renamed during lock wait");
            assert!(inspect().await.is_err(), "cached alias");
            shared.store.set_session_state(id, SessionState::Ended)?;
            assert!(inspect().await.is_err(), "retired alias");
        }
        assert!(inspect().await.is_err());
        for i in 0..64 {
            let id = format!("ended-{i}");
            shared
                .store
                .upsert_session(&registration(home.path(), &id))?;
            shared.store.set_session_state(&id, SessionState::Ended)?;
        }
        assert!(shared.store.context_candidates(Some("missing"))?.is_empty());
        assert!(
            shared
                .store
                .context_candidates(Some("reviewer"))?
                .is_empty()
        );
        assert_eq!(shared.store.context_candidates(Some("first"))?.len(), 1);
        shared
            .store
            .remember_history_name("first", None, "Display·Only")?;
        assert!(
            shared
                .store
                .context_candidates(Some("Display·Only"))?
                .is_empty()
        );
        let exact = front
            .session_context(
                Some(std::process::id()),
                None,
                Default::default(),
                Some("ended-42".into()),
                false,
                vec![],
            )
            .await?;
        assert_eq!(exact.session_id, "ended-42");
        let first = SnapshotSlot::reserve(&front, Some(42)).unwrap();
        assert!(SnapshotSlot::reserve(&front, Some(42)).is_none());
        drop(first);
        assert!(SnapshotSlot::reserve(&front, Some(42)).is_some());
        let active: Vec<_> = (1..=16)
            .map(|peer| SnapshotSlot::reserve(&front, Some(peer)).unwrap())
            .collect();
        assert!(SnapshotSlot::reserve(&front, Some(17)).is_none());
        drop(active);
        assert!(SnapshotSlot::reserve(&front, Some(17)).is_some());
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn unverified_hook_cannot_replace_transcript_after_owner_exit() -> anyhow::Result<()> {
        let home = tempfile::tempdir()?;
        let front = machines::tests::test_front_with(home.path(), "studio", None).await;
        let shared = front.primary();
        let mut reg = registration(home.path(), "target");
        reg.runtime = Runtime::Claude;
        let session = shared.store.upsert_session(&reg)?;
        let mut child = std::process::Command::new("/bin/cat")
            .stdin(std::process::Stdio::piped())
            .spawn()?;
        let owner =
            kernel_process::BoundProcess::capture(kernel_process::inspect(child.id())?.identity)?;
        shared.store.claim_native_process("target", &owner, false)?;
        // wait closes the child's stdin, ending it before the next hook.
        assert!(child.wait()?.success());
        assert!(!owner.live());
        assert!(shared.context_provenance(&session)?);
        let report: HookReport = serde_json::from_value(serde_json::json!({
            "event":"session_start", "runtime":"claude", "session_id":"target",
            "cwd":home.path(), "transcript_path":home.path().join("projects/other.jsonl")
        }))?;
        let peer = Some(std::process::id());
        assert!(front.record_hook_owner(peer, &report, false).is_err());
        let mut ordinary = report;
        ordinary.transcript_path = None;
        front.record_hook_owner(peer, &ordinary, false).unwrap();
        let reply = shared.register_hook(ordinary, false, false).await.unwrap();
        assert_eq!(reply.session.transcript_path, session.transcript_path);
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn ipc_disconnect_and_shutdown_release_queued_readers() -> anyhow::Result<()> {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
        let home = tempfile::tempdir_in("/tmp")?;
        let front = Arc::new(machines::tests::test_front_with(home.path(), "studio", None).await);
        let shared = front.primary();
        shared
            .store
            .upsert_session(&registration(home.path(), "target"))?;
        let path = home.path().join("test.sock");
        let listener = crate::local::Listener::bind(&path)?;
        for (shutdown, pipelined) in [(false, false), (true, false), (false, true)] {
            let _guard = shared.history_index.lock().await;
            let mut client = crate::local::Stream::connect(&path).await?;
            let (server, _) = listener.accept().await?;
            let (stop, signal) = watch::channel(false);
            let mut work = tokio::spawn(super::super::dispatch::serve_connection(
                front.clone(),
                server,
                signal,
            ));
            let mut requests = b"{\"op\":\"session_context\",\"target\":\"target\"}\n".to_vec();
            if pipelined {
                requests.extend_from_slice(b"{\"op\":\"sessions\"}\n");
            }
            client.write_all(&requests).await?;
            tokio::select! {
                _=front.context_waiting.notified()=>{},
                result=&mut work=>panic!("connection closed before admission {result:?}"),
            }
            assert_eq!(front.context_readers.available_permits(), 1);
            if shutdown {
                stop.send_replace(true);
            } else {
                drop(client);
            }
            tokio::time::timeout(Duration::from_secs(5), work).await??;
            assert_eq!(front.context_readers.available_permits(), 2);
        }
        // A connected client still gets both replies in order.
        let mut client = crate::local::Stream::connect(&path).await?;
        let (server, _) = listener.accept().await?;
        let (_stop, signal) = watch::channel(false);
        let work = tokio::spawn(super::super::dispatch::serve_connection(
            front, server, signal,
        ));
        client
            .write_all(
                b"{\"op\":\"session_context\",\"target\":\"target\"}\n{\"op\":\"sessions\"}\n",
            )
            .await?;
        let mut lines = tokio::io::BufReader::new(client).lines();
        for _ in 0..2 {
            let line = tokio::time::timeout(Duration::from_secs(5), lines.next_line())
                .await??
                .unwrap();
            assert!(serde_json::from_str::<Reply>(&line)?.ok, "{line}");
        }
        drop(lines);
        work.await?;
        Ok(())
    }

    #[tokio::test]
    async fn retention_rechecks_membership_after_concurrent_acp_commit() -> anyhow::Result<()> {
        let home = tempfile::tempdir()?;
        let front = Arc::new(machines::tests::test_front_with(home.path(), "studio", None).await);
        let shared = front.primary();
        let snapshot_taken = Arc::new(std::sync::Barrier::new(2));
        let barrier = snapshot_taken.clone();
        let worker = shared.clone();
        let pass = std::thread::spawn(move || -> anyhow::Result<i64> {
            assert!(worker.store.all_sessions()?.is_empty());
            barrier.wait();
            barrier.wait();
            let _guard = worker.history_index.blocking_lock();
            let mut index = crate::timeline::Index::open(&worker.home)?;
            super::super::session_history::retain_registered(&worker, &mut index)?;
            Ok(index.0.query_row(
                "SELECT count(*) FROM context_observations WHERE acp IS NOT NULL",
                [],
                |row| row.get(0),
            )?)
        });
        snapshot_taken.wait();
        let mut reg = registration(home.path(), "new");
        reg.session_id = "acp:new".into();
        reg.runtime = Runtime::Acp;
        let pid = std::process::id();
        reg.claude_pid = Some(pid);
        reg.socket = Some(home.path().join("new.sock"));
        let s = shared.store.upsert_session(&reg)?;
        let owner = kernel_process::BoundProcess::capture(kernel_process::inspect(pid)?.identity)?;
        shared
            .store
            .claim_native_process(&s.session_id, &owner, false)?;
        crate::acp::state::save(
            &Paths::new(home.path()),
            &s.session_id,
            &crate::acp::state::Record {
                agent_session: Some("private".into()),
                ..Default::default()
            },
        )?;
        let accepted = front
            .acp_usage(
                Some(pid),
                context::AcpOccupancyRecord {
                    native_session_id: Some(context::source::acp_reference(
                        &s.session_id,
                        "private",
                    )),
                    logical_session_id: s.session_id,
                    incarnation: s.incarnation,
                    used_tokens: 5,
                    window_size_tokens: 20,
                    model: None,
                    observed_at: chrono::Utc::now(),
                },
            )
            .await;
        snapshot_taken.wait();
        assert!(accepted.unwrap());
        assert_eq!(pass.join().unwrap()?, 1);
        Ok(())
    }

    #[tokio::test]
    async fn permission_changes_need_the_registered_adapter() -> anyhow::Result<()> {
        use ipc::AcpPermissionChange::*;
        let home = tempfile::tempdir()?;
        let front = Arc::new(machines::tests::test_front_with(home.path(), "studio", None).await);
        let mut reg = registration(home.path(), "adapter");
        let pid = std::process::id();
        reg.session_id = "acp:test".into();
        reg.runtime = Runtime::Acp;
        reg.claude_pid = Some(pid);
        let socket = home.path().join("adapter.sock");
        reg.socket = Some(socket.clone());
        let store = &front.primary().store;
        let s = store.upsert_session(&reg)?;
        let owner = kernel_process::BoundProcess::capture(kernel_process::inspect(pid)?.identity)?;
        store.claim_native_process(&s.session_id, &owner, false)?;
        let open = Opened {
            kind: crate::acp::ToolKind::Edit,
            decisions: vec![crate::approvals::Decision::Allow],
        };
        let id = &s.session_id;
        assert!(
            front
                .on_acp_permission(Some(0), id, 1, s.incarnation, &socket, open.clone())
                .await
                .is_err()
        );
        assert!(
            front
                .on_acp_permission(Some(pid), id, 1, s.incarnation, &socket, open)
                .await
                .is_ok()
        );
        assert!(
            front
                .on_acp_permission(Some(pid), id, 1, s.incarnation + 1, &socket, Closed)
                .await
                .is_err()
        );
        assert!(
            front
                .on_acp_permission(Some(pid), id, 1, s.incarnation, home.path(), Closed)
                .await
                .is_err()
        );
        assert_eq!(front.primary().relay.list().len(), 1);
        assert!(
            front
                .on_acp_permission(Some(pid), id, 1, s.incarnation, &socket, Closed)
                .await
                .is_ok()
        );
        assert!(front.primary().relay.list().is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn owner_chair_and_person_proof_are_checked_again_before_release() -> anyhow::Result<()> {
        let home = tempfile::tempdir()?;
        let checks = Arc::new(AtomicUsize::new(0));
        let counter = checks.clone();
        let transport: crate::client::LocalTransport = Arc::new(move |req, _| {
            let counter = counter.clone();
            Box::pin(async move {
                let chair = if req.url().path() == "/v1/committees/team/chair"
                    && counter.fetch_add(1, Ordering::SeqCst) < 3
                {
                    "actor"
                } else {
                    "other"
                };
                let body = serde_json::json!({"committee":"team","chair":chair,"source":"set"});
                Ok(http::Response::builder()
                    .status(200)
                    .header("content-type", "application/json")
                    .body(reqwest::Body::from(body.to_string()))
                    .map_err(std::io::Error::other)?
                    .into())
            })
        });
        let front = Arc::new(
            machines::tests::test_front_with(home.path(), "studio", Some(transport)).await,
        );
        let shared = front.primary();
        for (id, c) in [
            ("actor", "team"),
            ("member", "team"),
            ("other", "elsewhere"),
        ] {
            shared
                .store
                .upsert_session(&registration(home.path(), id))?;
            shared.store.join_session(id, &CommitteeId::new(c)?)?;
        }
        let peer = std::process::id();
        let owner = kernel_process::BoundProcess::capture(kernel_process::inspect(peer)?.identity)?;
        shared.store.claim_native_process("actor", &owner, false)?;
        let actor = SessionSelector {
            session_id: Some("actor".into()),
            claude_pid: None,
        };
        let inspect = |name: &str| {
            front.session_context(
                None,
                Some(peer),
                actor.clone(),
                Some(name.into()),
                false,
                vec![],
            )
        };
        assert!(
            front
                .session_context(
                    None,
                    None,
                    Default::default(),
                    Some("member".into()),
                    false,
                    vec![]
                )
                .await
                .is_err()
        );
        assert!(
            front
                .session_context(None, None, actor.clone(), None, false, vec![])
                .await
                .is_err()
        );
        let before = shared.store.session("actor")?.unwrap();
        assert_eq!(inspect("actor").await.unwrap().session_id, "actor");
        assert!(inspect("other").await.is_err());
        assert_eq!(checks.load(Ordering::SeqCst), 0);
        assert_eq!(inspect("member").await.unwrap().session_id, "member");
        assert_eq!(checks.load(Ordering::SeqCst), 2);
        // Chair moved between admission and returning the result.
        assert!(inspect("member").await.is_err());
        assert_eq!(checks.load(Ordering::SeqCst), 4);
        assert!(inspect("member").await.is_err());
        for role in ["chair", "team::chair"] {
            checks.store(0, Ordering::SeqCst);
            let report = inspect(role).await.unwrap();
            assert_eq!(report.session_id, "actor");
            assert!(report.chair);
            // Transfer without a cache notification. An exact self-read
            // stays local, so it has no current proof for a chair badge.
            checks.store(3, Ordering::SeqCst);
            assert!(!inspect("actor").await.unwrap().chair);
            assert_eq!(checks.load(Ordering::SeqCst), 3);
        }
        assert!(inspect("elsewhere::chair").await.is_err());
        // Revoke between admission and the lock handoff, before any source work.
        checks.store(0, Ordering::SeqCst);
        let guard = shared.history_index.lock().await;
        let mut queued = Box::pin(inspect("member"));
        tokio::select! {
            _=front.context_waiting.notified()=>{},
            _=&mut queued=>panic!("did not queue behind history"),
        }
        checks.store(3, Ordering::SeqCst);
        drop(guard);
        assert!(queued.await.is_err());
        assert_eq!(checks.load(Ordering::SeqCst), 4);
        assert_eq!(before, shared.store.session("actor")?.unwrap());
        assert!(
            front
                .session_context(
                    None,
                    Some(peer),
                    SessionSelector {
                        session_id: Some("member".into()),
                        claude_pid: None
                    },
                    None,
                    false,
                    vec![]
                )
                .await
                .is_err()
        );
        Ok(())
    }

    #[tokio::test]
    async fn hosted_compaction_then_shutdown_between_poll_and_commit() -> anyhow::Result<()> {
        let home = tempfile::tempdir()?;
        let front = Arc::new(machines::tests::test_front_with(home.path(), "studio", None).await);
        let shared = front.primary();
        let host = EventId::new();
        let reg = registration(home.path(), "busy");
        std::fs::write(
            home.path().join("sessions/busy.jsonl"),
            "{\"type\":\"session_meta\",\"payload\":{\"id\":\"busy\"}}\n",
        )?;
        let s = shared.store.register_hosted_session(
            &reg,
            &host,
            &CommitteeId::new("team")?,
            HostedRegistration {
                cursor: None,
                model: &ipc::HostedModel::default(),
                review_mode: None,
                private_codex: false,
                project: Default::default(),
            },
        )?;
        let inspect = || {
            front.session_context(
                Some(std::process::id()),
                None,
                Default::default(),
                Some("busy".into()),
                true,
                vec![],
            )
        };
        let before = inspect().await.unwrap();
        assert!(before.live);
        let path = home.path().join("sessions/busy.jsonl");
        use std::io::Write;
        let mut writer = std::fs::OpenOptions::new().append(true).open(path)?;
        writeln!(
            writer,
            "{}",
            serde_json::json!({"type":"compacted","payload":{"window_id":"one"}})
        )?;
        let after = inspect().await.unwrap();
        assert!(after.live);
        assert_eq!(after.compaction.semantic_compactions, 1);
        assert_eq!(after.incarnation, s.incarnation);

        writeln!(
            writer,
            "{}",
            serde_json::json!({"type":"compacted","payload":{"window_id":"two"}})
        )?;
        let entered = std::cell::Cell::new(false);
        let cancelled = context::observe_session(
            home.path(),
            &s,
            RefreshOptions {
                config: shared.config.context,
                seat: Default::default(),
                limits: Default::default(),
                max_batches: 1,
                include_history: true,
                requested_windows: &[],
                now: chrono::Utc::now(),
            },
            || {
                if !entered.replace(true) {
                    return false;
                }
                shared
                    .store
                    .set_session_state("busy", SessionState::Ended)
                    .unwrap();
                true
            },
        )?;
        assert_eq!(cancelled.compaction.semantic_compactions, 1);
        assert!(shared.check_context_binding(&s, None).is_err());
        let historical = inspect().await.unwrap();
        assert!(!historical.live);
        assert_eq!(historical.compaction.semantic_compactions, 2);
        Ok(())
    }

    /// Every update of the record replaces it whole, so a pass every few
    /// seconds leaves it alone. Who asks still gets the present state.
    #[tokio::test]
    async fn the_background_updates_a_record_once_a_minute_and_a_reader_at_once()
    -> anyhow::Result<()> {
        use std::io::Write;
        let home = tempfile::tempdir()?;
        let front = Arc::new(machines::tests::test_front_with(home.path(), "studio", None).await);
        let shared = front.primary();
        let path = home.path().join("sessions/busy.jsonl");
        std::fs::create_dir_all(path.parent().unwrap())?;
        let reg = registration(home.path(), "busy");
        std::fs::write(
            &path,
            "{\"type\":\"session_meta\",\"payload\":{\"id\":\"busy\"}}\n",
        )?;
        shared.store.register_hosted_session(
            &reg,
            &EventId::new(),
            &CommitteeId::new("team")?,
            HostedRegistration {
                cursor: None,
                model: &ipc::HostedModel::default(),
                review_mode: None,
                private_codex: false,
                project: Default::default(),
            },
        )?;
        let compact = |window: &str| {
            let mut file = std::fs::OpenOptions::new().append(true).open(&path)?;
            let line = serde_json::json!({"type":"compacted","payload":{"window_id":window}});
            writeln!(file, "{line}")
        };
        let pass = async || -> anyhow::Result<Vec<u8>> {
            let build = shared.clone();
            tokio::task::spawn_blocking(move || {
                super::super::session_history::refresh_index(
                    &build,
                    &tokio::sync::watch::channel(false).1,
                )
                .map(drop)
            })
            .await??;
            Ok(crate::timeline::Index::open_read(home.path())?
                .0
                .query_row(
                    "SELECT committed FROM context_observations WHERE session_id='busy'",
                    [],
                    |row| row.get(0),
                )?)
        };
        let first = pass().await?;
        compact("one")?;
        assert_eq!(pass().await?, first);
        let asked = front
            .session_context(
                Some(std::process::id()),
                None,
                Default::default(),
                Some("busy".into()),
                true,
                vec![],
            )
            .await
            .unwrap();
        assert_eq!(asked.compaction.semantic_compactions, 1);
        let read = pass().await?;
        assert_ne!(read, first);
        compact("two")?;
        assert_eq!(pass().await?, read);
        shared.history_background.context_is_due("busy");
        compact("three")?;
        assert_ne!(pass().await?, read);
        Ok(())
    }

    #[tokio::test]
    async fn hibernated_inspection_preserves_registration_and_forget_fences_pending_read()
    -> anyhow::Result<()> {
        let home = tempfile::tempdir()?;
        let front = Arc::new(machines::tests::test_front_with(home.path(), "studio", None).await);
        let shared = front.primary();
        let host = EventId::new();
        let reg = registration(home.path(), "resting");
        std::fs::write(
            home.path().join("sessions/resting.jsonl"),
            "{\"type\":\"session_meta\",\"payload\":{\"id\":\"resting\"}}\n",
        )?;
        let s = shared.store.register_hosted_session(
            &reg,
            &host,
            &CommitteeId::new("team")?,
            HostedRegistration {
                cursor: None,
                model: &ipc::HostedModel::default(),
                review_mode: None,
                private_codex: false,
                project: Default::default(),
            },
        )?;
        assert!(shared.store.begin_hibernation(&s, &host)?);
        let paused = shared.store.paused(&s.agent)?.unwrap();
        assert!(
            shared
                .store
                .transition_sleep(&paused, Some(ipc::Hibernation::Hibernated))?
        );
        let before = shared.store.session("resting")?.unwrap();
        let report = front
            .session_context(
                Some(std::process::id()),
                None,
                Default::default(),
                Some("resting".into()),
                true,
                vec![],
            )
            .await
            .unwrap();
        assert!(report.hibernated && report.quality.native_transcript_present);
        assert_eq!(
            shared.store.sleeping_phase("resting")?,
            Some(ipc::Hibernation::Hibernated)
        );
        assert_eq!(before, shared.store.session("resting")?.unwrap());
        shared.store.clear_paused(&s.agent)?;
        shared
            .store
            .set_session_state("resting", SessionState::Ended)?;
        let pending = shared.store.session("resting")?.unwrap();
        shared.on_history_forget("resting".into()).await.unwrap();
        assert!(shared.check_context_binding(&pending, None).is_err());
        let index = crate::timeline::Index::open_read(home.path())?;
        assert_eq!(
            index
                .0
                .query_row("SELECT count(*) FROM context_observations", [], |row| row
                    .get::<_, i64>(
                    0
                ))?,
            0
        );
        Ok(())
    }

    #[test]
    fn additive_local_wire_keeps_history_and_rejects_unproven_callers() {
        let old: Request = serde_json::from_str(r#"{"op":"session_history"}"#).unwrap();
        assert!(matches!(old, Request::SessionHistory { .. }));
        let context: Request = serde_json::from_str(
            r#"{"op":"session_context","target":"team::chair","path":"/never-open"}"#,
        )
        .unwrap();
        let value = serde_json::to_value(&context).unwrap();
        assert!(value.get("path").is_none());
        assert!(approval_guard::person_only(&context).is_some());
        let actor: Request =
            serde_json::from_str(r#"{"op":"session_context","session":{"session_id":"actor"}}"#)
                .unwrap();
        assert!(approval_guard::person_only(&actor).is_none());
        assert!(approval_guard::session_selector(&actor).is_some());
    }
}
