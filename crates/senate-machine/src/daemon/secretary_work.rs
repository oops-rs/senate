use senate_core::api::Secretaries;
use senate_core::personal::{DispatchCheck, PersonalError};
use senate_core::secretary_work::SecretaryGrant;
use senate_core::secretary_work::{
    SecretaryReminder, SecretaryWorkOp, SecretaryWorkReply, SecretaryWorkRequest,
    SetSecretarySession,
};

use super::personal_replies::Reminder;
use super::*;

pub(super) const REMINDER_POLL: Duration = Duration::from_secs(2);
const REMINDER_API_TIMEOUT: Duration = Duration::from_millis(800);
pub(super) const HOOK_REMINDER_TIMEOUT: Duration = Duration::from_millis(250);

pub(super) fn reminder_text(l: Locale, reminder: &SecretaryReminder) -> String {
    let team = &reminder.principal;
    let item = &reminder.item;
    l.pick(
        format!("[senate · 秘书团队] {team} 的事项 {item} 已指派给本会话。用 mcp__senate__secretary_work 的 read 查看。"),
        format!("[senate · secretary team] Item {item} for {team} is assigned to this session. Read it with mcp__senate__secretary_work."),
    )
}

impl Shared {
    pub(super) fn native_session(&self, session: &Session) -> bool {
        if session.agent_source != AgentSource::Session
            || Self::is_companion(session)
            || self.hosts.unpublished(&session.session_id)
        {
            return false;
        }
        if session.runtime == Runtime::Claude {
            match self.store.hosted_native_retired(&session.session_id) {
                Ok(Some(retired)) => return !retired && session.agent.is_session_name(),
                Ok(None) => {}
                Err(_) => return false,
            }
        }
        session.agent == agent::session_name(session.runtime, &session.session_id)
    }

    fn person_senator(&self) -> Result<SenatorName, IpcError> {
        SenatorName::new(self.config.person.clone())
            .map_err(|e| IpcError::bad_request(e.to_string()))
    }

    pub(super) async fn on_set_secretary_session(
        &self,
        target: Option<String>,
        senator: Option<SenatorName>,
        principal: Option<SenatorName>,
        appointed: bool,
    ) -> Result<Secretaries, IpcError> {
        let senator = match (target, senator) {
            (Some(id), None) => self
                .store
                .session(&id)
                .map_err(internal)?
                .filter(|session| self.native_session(session))
                .map(|session| session.agent)
                .ok_or_else(|| {
                    IpcError::bad_request("name the full ID of a registered coding session")
                })?,
            (None, Some(senator)) if !appointed => senator,
            _ => {
                return Err(IpcError::bad_request(
                    "use a session ID to appoint, or a session ID or registered senator to dismiss",
                ));
            }
        };
        let principal = principal.unwrap_or(self.person_senator()?);
        self.api
            .set_secretary_session(&principal, &SetSecretarySession { senator, appointed })
            .await
            .map_err(server_error)
    }

    fn published_coding_session(&self, session: &Session) -> bool {
        if !session.is_live()
            || Self::is_companion(session)
            || self.hosts.unpublished(&session.session_id)
        {
            return false;
        }
        if session.runtime == Runtime::Claude
            && let Ok(Some(true)) | Err(_) = self.store.hosted_native_retired(&session.session_id)
        {
            return false;
        }
        true
    }

    pub(super) async fn on_secretary_work(
        &self,
        selector: &SessionSelector,
        principal: Option<SenatorName>,
        operation: SecretaryWorkOp,
    ) -> Result<SecretaryWorkReply, IpcError> {
        let is_person_call = selector.session_id.is_none() && selector.claude_pid.is_none();
        if matches!(operation, SecretaryWorkOp::SetIntelligentGrant { .. }) && !is_person_call {
            return Err(IpcError::new(
                crate::ipc::codes::NOT_A_PERSON,
                "only the human person may grant or revoke intelligent task authority",
            ));
        }
        let actor = if is_person_call {
            self.person_senator()?
        } else {
            let session = self.resolve(selector)?;
            if operation.is_intelligent_task() {
                if !self.published_coding_session(&session) {
                    return Err(IpcError::bad_request(
                        "intelligent tasks need a live published coding session",
                    ));
                }
            } else if !self.native_session(&session) {
                return Err(IpcError::bad_request(
                    "team work needs a registered native coding session",
                ));
            }
            session.agent
        };
        self.api
            .secretary_work(&SecretaryWorkRequest {
                actor,
                principal,
                operation,
            })
            .await
            .map_err(server_error)
    }

    /// A Claude session using only its hooks receives a pending assignment
    /// on its next hook, even when it has no committee binding.
    pub(super) async fn secretary_hook_reminder(&self, session: &Session) -> Option<Reminder> {
        if session.runtime != Runtime::Claude
            || self.ladder.can_push(session)
            || !self.native_session(session)
        {
            return None;
        }
        let agents = std::slice::from_ref(&session.agent);
        tokio::time::timeout(HOOK_REMINDER_TIMEOUT, async {
            if let Ok(reminders) = self.api.secretary_reminders(agents).await
                && let Some(r) = reminders.into_iter().find(|r| r.to == session.agent)
            {
                return Some(Reminder::Assignment(r));
            }
            self.personal_replies(agents).await.into_iter().next()
        })
        .await
        .ok()?
    }

    /// Private reminders use the same sequential delivery loop and spacing
    /// as the committee inbox. The server retains each pending assignment
    /// until a transport accepts it and the bridge acknowledges it.
    pub(super) async fn push_secretary_reminders(
        &self,
        sent: &mut BTreeSet<SecretaryReminder>,
    ) -> Result<(), StoreError> {
        let sessions: BTreeMap<_, _> = self
            .store
            .live_sessions()?
            .into_iter()
            .filter(|s| self.native_session(s) && self.ladder.can_push(s))
            .map(|s| (s.agent.clone(), s.session_id))
            .collect();
        // The reminder itself remains on the server until a transport
        // takes it. Never acknowledge it merely because a host started.
        let mut asleep = BTreeMap::new();
        if self.config.hibernation.wake_on_message {
            for p in self.store.all_paused()? {
                if p.phase == Some(crate::ipc::Hibernation::Hibernated)
                    && !sessions.contains_key(&p.agent)
                    && let Some(sid) = p.sleep_session
                {
                    asleep.insert(p.agent, sid);
                }
            }
        }
        if sessions.is_empty() && asleep.is_empty() {
            // Open handovers can expire even when nobody can take a reminder.
            self.personal_replies(&[]).await;
            return Ok(());
        }
        let agents: Vec<_> = sessions.keys().chain(asleep.keys()).cloned().collect();
        let mut pending = vec![];
        if let Ok(Ok(reminders)) =
            tokio::time::timeout(REMINDER_API_TIMEOUT, self.api.secretary_reminders(&agents)).await
        {
            sent.retain(|item| reminders.contains(item));
            pending.extend(reminders.into_iter().map(Reminder::Assignment));
        }
        pending.extend(self.personal_replies(&agents).await);
        for entry in pending {
            let reminder = entry.target();
            if matches!(entry, Reminder::Reply(_)) || !sent.contains(reminder) {
                if let Some(sid) = asleep.remove(&reminder.to) {
                    let name = AliasName::bare(reminder.to.clone());
                    if let Err(error) =
                        on_heap(|| self.wake(&name, hibernation::Trigger::Secretary(&sid))).await
                    {
                        tracing::warn!(%error,"secretary assignment retained after failed wake");
                    }
                    continue;
                }
                let Some(sid) = sessions.get(&reminder.to) else {
                    continue;
                };
                let _binding = self.session_bindings.read().await;
                let Some(session) = self
                    .store
                    .session(sid)?
                    .filter(|s| s.agent == reminder.to && s.is_live() && self.native_session(s))
                else {
                    continue;
                };
                if !self.can_push(&session)?
                    || !matches!(self.hold(sid, false, Instant::now()), Hold::Ready)
                {
                    continue;
                }
                let delivery = match &entry {
                    Reminder::Assignment(_) => None,
                    Reminder::Reply(reply) => {
                        let Some(claim) = self.claim_personal_reply(&session, reply).await else {
                            continue;
                        };
                        Some(claim)
                    }
                };
                let text = entry.text(self.locale, delivery.as_ref().is_none_or(|d| d.readable()));
                let batch = Batch {
                    committee: None,
                    events: Vec::new(),
                    text,
                };
                self.note_attempt(sid);
                if self.ladder.deliver(&session, &batch).await.outcome != DeliveryOutcome::Injected
                {
                    continue;
                }
                if let Some(delivery) = delivery {
                    personal_replies::acknowledge(delivery).await;
                    continue;
                }
                sent.insert(reminder.clone());
            }
            let _ = tokio::time::timeout(
                REMINDER_API_TIMEOUT,
                self.api.ack_secretary_reminder(reminder),
            )
            .await;
        }
        Ok(())
    }
}

#[derive(Clone)]
struct LocalDispatch {
    front: Arc<Front>,
    selector: SessionSelector,
    peer: kernel_process::BoundProcess,
}

#[async_trait::async_trait]
impl DispatchCheck for LocalDispatch {
    async fn before_expired_report(&self, grant: &SecretaryGrant) -> Result<(), PersonalError> {
        // Returning evidence does not depend on an old chair still being online.
        let this = self.clone();
        let actor = grant.secretary.clone();
        tokio::task::spawn_blocking(move || this.verify_actor(&actor))
            .await
            .map_err(|_| {
                PersonalError::Refused("Could not verify secretary / 无法核实秘书".into())
            })?
    }

    async fn before_send(&self, grant: &SecretaryGrant) -> Result<(), PersonalError> {
        // Reader and process inspection can block on local OS resources.
        // Let the desk timeout release its turn even if a read stalls.
        let this = self.clone();
        let grant = grant.clone();
        tokio::task::spawn_blocking(move || this.verify(&grant))
            .await
            .map_err(|_| {
                PersonalError::Refused("could not complete local dispatch checks".into())
            })?
    }
}

impl LocalDispatch {
    fn verify(&self, grant: &SecretaryGrant) -> Result<(), PersonalError> {
        self.front
            .primary()
            .personal_readers_ready()
            .map_err(|error| PersonalError::Refused(error.message))?;
        self.front
            .primary()
            .personal_chair_is_local(&grant.committee, &grant.chair)
            .map_err(|error| PersonalError::Refused(error.message))?;
        self.verify_actor(&grant.secretary)
    }

    fn verify_actor(&self, actor: &SenatorName) -> Result<(), PersonalError> {
        if !self.peer.live()
            || self
                .front
                .personal_actor(Some(self.peer.pid), &self.selector)
                .as_ref()
                .ok()
                != Some(actor)
        {
            return Err(PersonalError::Refused(
                "the hosted secretary process changed".into(),
            ));
        }
        Ok(())
    }
}

#[cfg(all(test, target_os = "macos", debug_assertions))]
pub(super) static ACTOR_CHECKS: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

impl Front {
    // A stored native owner alone can revive a stale session on other paths.
    // Here require the running host's own process tree, even in fixture mode.
    fn personal_actor(
        &self,
        peer: Option<u32>,
        selector: &SessionSelector,
    ) -> Result<SenatorName, IpcError> {
        #[cfg(all(test, target_os = "macos", debug_assertions))]
        ACTOR_CHECKS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let denied = || {
            IpcError::bad_request(
                "personal work requires a verified live native session hosted on the control plane",
            )
        };
        if crate::a2a_secretary::is_claimed(selector) {
            return Err(denied());
        }
        let peer = peer.ok_or_else(denied)?;
        let shared = self.primary();
        let session = shared.resolve_with_activity(selector, false)?;
        if !session.is_live()
            || self.caller_session(Some(peer))?.is_none_or(|caller| {
                caller.session_id != session.session_id || caller.senator != session.agent
            })
            || !self
                .personal_owner(&session.agent, Some(&session.session_id))?
                .contains(peer, 64)
        {
            return Err(denied());
        }
        Ok(session.agent)
    }

    pub(super) async fn personal_work(
        self: &Arc<Self>,
        peer: Option<u32>,
        request: Request,
    ) -> Result<serde_json::Value, IpcError> {
        use senate_core::personal::{LineState, Standing};
        use senate_core::secretary_work::SecretaryWorkUpdate;
        use serde_json::json;
        let shared = self.primary();
        if !shared.config.personal_dispatch.enabled {
            return Err(IpcError::bad_request(
                "personal dispatch is turned off on this Senate",
            ));
        }
        let desk = shared
            .personal
            .as_ref()
            .ok_or_else(|| IpcError::bad_request("personal work is local to the control plane"))?;
        if let Some(error) = shared.order_run_refusal(&request) {
            return Err(error);
        }
        let selector = approval_guard::session_selector(&request)
            .filter(|_| {
                matches!(
                    request,
                    Request::PersonalGrants { .. }
                        | Request::PersonalDispatch { .. }
                        | Request::PersonalHandover { .. }
                )
            })
            .ok_or_else(|| IpcError::bad_request("personal work requires a session"))?;
        let _binding = shared.session_bindings.read().await;
        let process = peer
            .and_then(|pid| kernel_process::inspect(pid).ok())
            .and_then(|p| kernel_process::BoundProcess::capture(p.identity).ok())
            .ok_or_else(|| IpcError::bad_request("cannot verify the dispatch caller"))?;
        let actor = self.personal_actor(peer, selector)?;
        let principal = shared.person_senator()?;
        let work = |operation| SecretaryWorkRequest {
            actor: actor.clone(),
            principal: Some(principal.clone()),
            operation,
        };
        let check = || {
            if !process.live() || self.personal_actor(peer, selector)? != actor {
                return Err(IpcError::bad_request("the hosted session changed"));
            }
            Ok(())
        };
        match &request {
            Request::PersonalHandover { review, .. } => {
                check()?;
                let guard = LocalDispatch {
                    front: self.clone(),
                    selector: selector.clone(),
                    peer: process.clone(),
                };
                let reviewed = desk
                    .review(&actor, review.clone(), Arc::new(guard))
                    .await
                    .map_err(super::handover::handover_error)?;
                Ok(json!(reviewed))
            }
            Request::PersonalGrants { .. } => {
                let mut grants = desk
                    .receipts()
                    .await
                    .map_err(|_| IpcError::internal("cannot load personal receipts"))?;
                grants.retain(|r| {
                    r.grant.secretary == actor
                        && r.line == LineState::Issued
                        && r.standing == Standing::Unverified
                        && r.bound < r.grant.max_requests
                });
                let mut operations = desk
                    .dispatched()
                    .await
                    .map_err(|_| IpcError::internal("cannot load personal operations"))?;
                operations.retain(|r| r.actor == actor);
                let members = shared
                    .api
                    .secretary_work(&work(SecretaryWorkOp::Members))
                    .await
                    .map_err(server_error)?;
                if !matches!(members, SecretaryWorkReply::Members { members, .. } if members.contains(&actor))
                {
                    return Err(IpcError::bad_request(
                        "this session is not an appointed secretary",
                    ));
                }
                check()?;
                Ok(
                    json!({"grants":grants,"operations":operations,"notice":"History only. These grants may have unused slots. Only dispatch checks current authority. A missing root means unknown. Retry only the recorded operation with identical inputs."}),
                )
            }
            Request::PersonalDispatch { intent, .. } => {
                let item = intent.item.clone();
                let read = shared
                    .api
                    .secretary_work(&work(SecretaryWorkOp::Read {
                        item: item.clone(),
                        offset: 0,
                    }))
                    .await;
                let read = match read {
                    Ok(read) => read,
                    Err(e) => {
                        check()?;
                        desk.unavailable(&actor, intent).await;
                        return Err(server_error(e));
                    }
                };
                if !matches!(read,SecretaryWorkReply::History { item: found, .. } if found.id == item)
                {
                    return Err(IpcError::bad_request("cannot read this team item"));
                }
                check()?;
                let guard = LocalDispatch {
                    front: self.clone(),
                    selector: selector.clone(),
                    peer: process.clone(),
                };
                let sent = match desk.dispatch(&actor, intent.clone(), Arc::new(guard)).await {
                    Ok(sent) => sent,
                    Err(PersonalError::Unknown(reason)) => {
                        return Ok(json!({
                            "operation": intent.operation, "result": "unknown", "reason": reason,
                            "notice": "Retry only this operation ID with identical item, grant and text."
                        }));
                    }
                    Err(e) => return Err(IpcError::bad_request(e.to_string())),
                };
                // A work item's source thread is immutable. Add a stable note so
                // retries repair a missing link without duplicating the entry.
                let link = SecretaryWorkOp::Change {
                    item,
                    id: sent.event.clone(),
                    update: SecretaryWorkUpdate::Note {
                        text: format!(
                            "Dispatched {} to {} #{}",
                            sent.operation, sent.committee, sent.root
                        ),
                    },
                };
                let linked = check().is_ok()
                    && matches!(
                        shared.api.secretary_work(&work(link)).await,
                        Ok(SecretaryWorkReply::Saved { .. })
                    );
                Ok(
                    json!({"operation":sent.operation,"receipt":sent,"linked":linked,"notice": if sent.ended { "The request stands, but its grant has ended. It will not start unless it already did. Do not send it again before reading its thread." } else if linked { "Dispatched and linked" } else { "Dispatch stands. Work item thread note missing or unconfirmed. Retry only this operation to repair." }}),
                )
            }
            _ => Err(IpcError::bad_request("invalid personal operation")),
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use senate_core::personal::{DispatchIntent, GrantBatch, PersonalPolicy};
    use senate_core::{Principal, RosterConfig, SeatedAgent};
    use senate_server::{Administration, Server, ServerConfig};

    #[tokio::test]
    async fn personal_dispatch_only_from_verified_host_to_own_team_item() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let home = dir.path();
        senate_keystore::keychain::use_fake();
        let alice: senate_core::Name = "alice".parse()?;
        let actor = agent::session_name(Runtime::Codex, "secretary");
        let other = agent::session_name(Runtime::Codex, "other");
        let chair: SenatorName = "lead".parse()?;
        let committee: CommitteeId = "alpha".parse()?;
        let roster = RosterConfig {
            speaker: None,
            secretaries: Default::default(),
            execution_proxies: Default::default(),
            principals: vec![Principal::new(alice.clone())],
            agents: [actor.clone(), other.clone(), chair.clone()]
                .map(|s| SeatedAgent::new(s, alice.clone()))
                .into(),
        };
        let server = Server::builder(
            ServerConfig::new(roster, vec![]),
            Arc::new(senate_log::MemoryStore::new()),
        )
        .with_administration(Administration::ServicesAndGovernance)
        .local_person(alice.clone())
        .personal_policy(PersonalPolicy {
            enabled: true,
            ..Default::default()
        })
        .start()
        .await?;
        let admin = server.admin().unwrap();
        admin
            .append(NewEvent::new(
                committee.clone(),
                Kind::Note,
                Address::senator(&chair),
                "ready",
            ))
            .await?;
        admin.set_chair(&committee, chair.clone()).await?;
        let routes = server.local_bridge.clone().unwrap();
        let desk = routes.personal().unwrap().clone();
        // Lose the first work-item note only. The dispatch must stand and
        // an identical retry must repair exactly one link.
        let fail_note = std::sync::atomic::AtomicBool::new(true);
        let local: crate::client::LocalTransport = Arc::new(move |r| {
            if let Some(body) = r.body().and_then(|b| b.as_bytes())
                && let Ok(SecretaryWorkRequest {
                    operation: SecretaryWorkOp::Change { .. },
                    ..
                }) = serde_json::from_slice(body)
                && fail_note.swap(false, std::sync::atomic::Ordering::SeqCst)
            {
                return Box::pin(async {
                    Ok(http::Response::builder()
                        .status(503)
                        .body(String::new())
                        .unwrap()
                        .into())
                });
            }
            let routes = routes.clone();
            Box::pin(async move { routes.send(r).await })
        });
        let front = Arc::new(
            machines::tests::test_front_configured(home, "studio", Some(local), |c, config| {
                config.token.clear();
                config.personal_dispatch.enabled = true;
                c.personal = Some(Arc::new(desk.clone()))
            })
            .await,
        );
        let (service, _listener) = crate::remote::Service::for_test(&home.join("remote")).await?;
        front.publish_remote(service);
        let shared = front.primary();
        *lock(&shared.senate) = Some((
            SenatePath::top("studio".parse()?)?,
            People::new([alice.clone()]),
        ));
        for senator in [actor.clone(), other.clone()] {
            shared
                .api
                .set_secretary_session(
                    &"alice".parse()?,
                    &SetSecretarySession {
                        senator,
                        appointed: true,
                    },
                )
                .await
                .unwrap();
        }
        let [grant, foreign] = [actor.clone(), other].map(|secretary| SecretaryGrant {
            id: EventId::new(),
            principal: alice.clone(),
            secretary,
            committee: committee.clone(),
            chair: chair.clone(),
            expires_at: chrono::Utc::now() + chrono::TimeDelta::hours(1),
            max_requests: 3,
            max_children: 0,
        });
        let foreign_id = foreign.id.clone();
        for line in [grant.clone(), foreign] {
            desk.issue(GrantBatch {
                sources: vec![],
                id: EventId::new(),
                confirmed_at: chrono::Utc::now(),
                seen: [(line.committee.clone(), Seq::ZERO)].into(),
                lines: vec![line],
            })
            .await?;
        }
        let host = EventId::new();
        let native = crate::state::SessionUpsert {
            session_id: "secretary".into(),
            cwd: home.into(),
            git_root: None,
            branch: None,
            inferred_committee: None,
            socket: None,
            token: None,
            claude_pid: None,
            transcript_path: None,
            ancestor_pids: vec![],
            runtime: Runtime::Codex,
            agent: actor.clone(),
            agent_source: AgentSource::Session,
        };
        shared.store.register_hosted_session(
            &native,
            &host,
            &committee,
            crate::state::HostedRegistration {
                review_mode: None,
                cursor: None,
                model: &Default::default(),
                private_codex: true,
                project: Default::default(),
            },
        )?;
        let session = SessionSelector {
            session_id: Some("secretary".into()),
            claude_pid: None,
        };
        let list = Request::PersonalGrants {
            session: session.clone(),
        };
        let pid = std::process::id();
        let peer = Some(pid);
        assert!(front.personal_work(peer, list.clone()).await.is_err());
        let owner =
            kernel_process::BoundProcess::capture(kernel_process::inspect(pid).unwrap().identity)
                .unwrap();
        shared
            .store
            .claim_native_process("secretary", &owner, false)?;
        assert!(front.caller_session(peer).unwrap().is_some());
        assert!(front.personal_work(peer, list.clone()).await.is_err());
        let cx = home.join("cx").join(host.to_string());
        std::fs::create_dir_all(&cx)?;
        std::fs::write(cx.join("owner"), serde_json::to_vec(&owner)?)?;
        let item = EventId::new();
        let intent = DispatchIntent {
            operation: EventId::new(),
            item: item.clone(),
            grant: grant.id.clone(),
            body: "review for beta".into(),
            repeat_of: None,
        };
        let send = |intent| Request::PersonalDispatch {
            session: session.clone(),
            intent,
        };
        let review = Request::PersonalHandover {
            session: session.clone(),
            review: senate_core::handover::Review {
                committee: committee.clone(),
                thread: Seq(1),
                digest: "0".repeat(64),
                action: senate_core::handover::Decision::Accept,
            },
        };
        for request in [list.clone(), send(intent.clone()), review.clone()] {
            assert_eq!(
                approval_guard::missing_session_code(&request),
                ipc::codes::NO_SESSION
            );
            assert!(managed_acp::refusal(&request).is_some());
            #[cfg(target_os = "macos")]
            assert!(matches!(
                ipc::proof_kind(&request),
                Some((crate::mac_scope::ProofKind::Session, true))
            ));
            assert!(
                front
                    .node_up_call("node", request.clone(), true, false)
                    .await
                    .is_err()
            );
            assert!(!shared.dispatch(request.clone()).await.ok);
            assert!(front.personal_work(None, request.clone()).await.is_err());
            assert!(
                front
                    .personal_work(Some(u32::MAX), request.clone())
                    .await
                    .is_err()
            );
            shared
                .store
                .set_session_state("secretary", SessionState::Stale)?;
            assert!(front.personal_work(peer, request).await.is_err());
            shared
                .store
                .set_session_state("secretary", SessionState::Live)?;
        }
        assert_eq!(
            approval_guard::missing_session_code(&Request::SecretaryWork {
                session: session.clone(),
                principal: None,
                operation: SecretaryWorkOp::Members
            }),
            ipc::codes::BAD_REQUEST
        );
        for denied in [
            SessionSelector::default(),
            crate::a2a_secretary::selector(&actor),
            SessionSelector {
                session_id: Some(managed_acp::new_session_id()),
                claude_pid: None,
            },
            SessionSelector {
                session_id: Some(format!("{}test", companion::SESSION_PREFIX)),
                claude_pid: None,
            },
        ] {
            assert!(
                front
                    .personal_work(peer, Request::PersonalGrants { session: denied })
                    .await
                    .is_err()
            );
        }
        // The hosted secretary gets as far as the desk, which knows no such goal.
        let unknown = front.personal_work(peer, review).await.unwrap_err();
        assert!(
            unknown.message.contains("unauthorized handover"),
            "{}",
            unknown.message
        );
        let history = front.personal_work(peer, list.clone()).await.unwrap();
        assert_eq!(history["grants"].as_array().unwrap().len(), 1);
        assert!(!history.to_string().contains(&foreign_id.to_string()));
        assert!(
            front
                .personal_work(peer, send(intent.clone()))
                .await
                .is_err()
        );
        assert!(desk.dispatched().await?.is_empty());
        shared
            .on_secretary_work(
                &session,
                None,
                SecretaryWorkOp::Create {
                    id: item.clone(),
                    title: "review".into(),
                    thread: None,
                },
            )
            .await
            .unwrap();
        assert!(
            front
                .personal_work(
                    peer,
                    send(DispatchIntent {
                        grant: foreign_id,
                        ..intent.clone()
                    })
                )
                .await
                .is_err()
        );
        let blocked = front
            .personal_work(peer, send(intent.clone()))
            .await
            .unwrap_err();
        assert!(blocked.message.contains("chair"), "{blocked:?}");
        let (_, _, chair_lock) = intake::tests::hosted_session(home, shared, &chair, &committee)?;
        // A real, otherwise dispatchable item. Refusals must leave the
        // receipt, slot count, operation list and project head untouched.
        let before = desk.receipts().await?;
        let head = desk.position(&committee).await?;
        let unchanged = || async {
            assert_eq!(desk.receipts().await.unwrap(), before);
            assert!(desk.dispatched().await.unwrap().is_empty());
            assert_eq!(desk.position(&committee).await.unwrap(), head);
        };
        // The daemon's own PID represents an internal client in
        // refuse_agent_caller. Use a separate fixture process under it.
        #[cfg(unix)]
        let mut caller = tokio::process::Command::new("/bin/cat")
            .stdin(std::process::Stdio::piped())
            .kill_on_drop(true)
            .spawn()?;
        for action in [
            ipc::PersonalRequest::View,
            ipc::PersonalRequest::Issue {
                sources: vec![],
                lines: vec![ipc::PersonalLine {
                    secretary: actor.clone(),
                    committee: committee.clone(),
                    expires_at: grant.expires_at,
                    max_requests: 1,
                    max_children: 0,
                }],
            },
            ipc::PersonalRequest::Resume {
                batch: before[0].batch.clone(),
            },
            ipc::PersonalRequest::Revoke {
                grant: grant.id.clone(),
            },
        ] {
            let request = Request::Personal(action);
            assert!(approval_guard::request_effect(&request).requires_operator());
            assert!(
                approval_guard::refused_behind_ssh(&request)
                    || approval_guard::always_requires_touch(&request)
            );
            assert!(managed_acp::refusal(&request).is_some());
            assert!(
                front
                    .node_up_call("node", request.clone(), false, true)
                    .await
                    .is_err()
            );
            assert!(!shared.dispatch(request.clone()).await.ok);
            #[cfg(unix)]
            assert!(
                !front
                    .guarded_dispatch(caller.id(), "test", request)
                    .await
                    .ok
            );
            unchanged().await;
        }
        #[cfg(unix)]
        {
            drop(caller.stdin.take());
            assert!(caller.wait().await?.success());
        }
        let mut duplicate = native;
        duplicate.session_id = "second".into();
        shared.store.upsert_session(&duplicate)?;
        assert!(
            front
                .personal_work(peer, send(intent.clone()))
                .await
                .is_err()
        );
        unchanged().await;
        shared
            .store
            .set_session_state("second", SessionState::Ended)?;
        for denied in [
            SessionSelector {
                session_id: Some("conference-session".into()),
                claude_pid: None,
            },
            crate::a2a_secretary::selector(&actor),
            SessionSelector {
                session_id: Some(managed_acp::new_session_id()),
                claude_pid: None,
            },
        ] {
            let request = Request::PersonalDispatch {
                session: denied,
                intent: intent.clone(),
            };
            assert!(front.personal_work(peer, request).await.is_err());
            unchanged().await;
        }
        // Model a previously captured process instance after PID reuse.
        let mut prior = kernel_process::inspect(pid).unwrap().identity;
        prior.birth = prior.birth.wrapping_sub(1);
        let old = LocalDispatch {
            front: front.clone(),
            selector: session.clone(),
            peer: kernel_process::BoundProcess::capture(prior)?,
        };
        assert!(matches!(
            old.before_send(&grant).await,
            Err(PersonalError::Refused(_))
        ));
        unchanged().await;
        let guard = LocalDispatch {
            front: front.clone(),
            selector: session.clone(),
            peer: owner.clone(),
        };
        guard.before_send(&grant).await?;
        shared
            .store
            .set_session_state("secretary", SessionState::Stale)?;
        assert!(
            matches!(guard.before_send(&grant).await,Err(PersonalError::Refused(reason)) if reason.contains("process changed"))
        );
        shared
            .store
            .set_session_state("secretary", SessionState::Live)?;
        unchanged().await;
        let people = lock(&shared.senate).take();
        let blocked = front
            .personal_work(peer, send(intent.clone()))
            .await
            .unwrap_err();
        assert!(blocked.message.contains("roster"), "{blocked:?}");
        assert!(desk.dispatched().await?.is_empty());
        *lock(&shared.senate) = people;
        let missing = DispatchIntent {
            item: EventId::new(),
            ..intent.clone()
        };
        assert!(front.personal_work(peer, send(missing)).await.is_err());
        assert!(desk.dispatched().await?.is_empty());
        for (replay, linked) in [(false, false), (true, true), (true, true)] {
            let response = front
                .personal_work(peer, send(intent.clone()))
                .await
                .unwrap();
            assert_eq!(response["receipt"]["replayed"], replay);
            assert_eq!(response["receipt"]["committee"], "alpha");
            assert_eq!(response["linked"], linked);
            if !linked {
                chair_lock.unlock()?;
                assert!(
                    response["notice"]
                        .as_str()
                        .unwrap()
                        .contains("Dispatch stands")
                );
            }
        }
        chair_lock.lock()?;
        let again = |body: String| Request::PersonalDispatch {
            session: session.clone(),
            intent: DispatchIntent {
                operation: EventId::new(),
                repeat_of: Some(intent.operation.clone()),
                body,
                ..intent.clone()
            },
        };
        assert!(
            front
                .personal_work(peer, again("different".into()))
                .await
                .is_err()
        );
        let read = shared
            .on_secretary_work(&session, None, SecretaryWorkOp::Read { item, offset: 0 })
            .await
            .unwrap();
        assert!(matches!(read,SecretaryWorkReply::History { entries,.. } if entries.len()==1));
        front
            .personal_work(peer, again(intent.body.clone()))
            .await
            .unwrap();
        assert_eq!(desk.dispatched().await?.len(), 2);
        shared
            .api
            .set_secretary_session(
                &"alice".parse()?,
                &SetSecretarySession {
                    senator: actor,
                    appointed: false,
                },
            )
            .await
            .unwrap();
        assert!(front.personal_work(peer, list).await.is_err());
        assert!(front.personal_work(peer, send(intent)).await.is_err());
        server.shutdown().await?;
        Ok(())
    }
}
