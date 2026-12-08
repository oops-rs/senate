use super::intake::SECRETARY_DELIVERY;
use super::*;

fn companion_question(event: &Event) -> bool {
    event.kind == Kind::Question
        && event.thread.is_none()
        && !event.is_chair_discussion()
        && !event.meta.contains_key(SECRETARY_DELIVERY)
}

impl Shared {
    // ---- delivery --------------------------------------------------------

    /// Whether `sid`'s inbox may be pushed to now. `held`: items are held
    /// for the session after an inbox failure.
    pub(super) fn hold(&self, sid: &str, held: bool, now: Instant) -> Hold {
        let pushes = lock(&self.pushes);
        let Some(p) = pushes.get(sid) else {
            return Hold::Ready;
        };
        if held && p.failures > INBOX_RETRIES {
            return Hold::Indefinitely;
        }
        let mut at = now;
        if held && let Some(retry) = p.retry_at {
            at = at.max(retry);
        }
        if let Some(last) = p.last_attempt {
            at = at.max(last + self.timing.push_spacing);
        }
        if at > now {
            Hold::Until(at)
        } else {
            Hold::Ready
        }
    }

    pub(super) fn note_attempt(&self, sid: &str) {
        lock(&self.pushes)
            .entry(sid.to_string())
            .or_default()
            .last_attempt = Some(Instant::now());
    }

    pub(super) fn note_delivered(&self, sid: &str) {
        if let Some(p) = lock(&self.pushes).get_mut(sid) {
            p.failures = 0;
            p.retry_at = None;
        }
    }

    /// The inbox did not take a batch; when to retry, if retries remain.
    fn note_refused(&self, sid: &str) -> Option<Duration> {
        let mut pushes = lock(&self.pushes);
        let p = pushes.entry(sid.to_string()).or_default();
        p.failures = p.failures.saturating_add(1);
        if p.failures > INBOX_RETRIES {
            p.retry_at = None;
            return None;
        }
        let delay = retry_delay(&self.timing, p.failures);
        p.retry_at = Some(Instant::now() + delay);
        Some(delay)
    }

    /// One pass: route pending items, add items held for sessions with an
    /// inbox, and push each session's share. Returns when a held session
    /// becomes ready, if one is waiting.
    pub(super) async fn delivery_pass(self: &Arc<Self>) -> anyhow::Result<Option<Instant>> {
        let cover_due = self.cover_pass().await;
        self.chair_pass().await;
        let pending = self.store.pending()?;
        let sessions = self.checked_live_sessions()?;
        let mut plan: BTreeMap<String, Vec<QueueItem>> = BTreeMap::new();
        let mut due: Option<Instant> = cover_due;
        let mut waiting: BTreeSet<String> = BTreeSet::new();
        let mut for_companion: Option<QueueItem> = None;
        for item in pending {
            let conference = senate_core::is_conference_stream(&item.event.committee);
            let cands = if conference {
                sessions
                    .iter()
                    .filter(|s| s.agent == item.agent && s.committee().is_some())
                    .collect()
            } else {
                routing::candidates(&sessions, &item.agent, &item.event.committee)
            };
            let route = if conference {
                self.recipient(&item.agent, &item.event, &cands)?
                    .map_or(Route::Nowhere, Route::To)
            } else {
                self.route(&item, &cands)?
            };
            if !conference
                && !matches!(route, Route::Wait { .. })
                && for_companion.is_none()
                && self.companion_wanted(&item, &cands)
            {
                for_companion = Some(item);
                continue;
            }
            match route {
                Route::To(s) => plan.entry(s.session_id.clone()).or_default().push(item),
                Route::Wait { until, to } => {
                    self.observe_route(
                        &item.event.committee,
                        item.event.seq,
                        Some(&item.agent),
                        senate_observe_protocol::RoutePhase::Queued,
                        Some(senate_observe_protocol::HoldReason::AwaitingTriage),
                    );
                    due = Some(due.map_or(until, |d| d.min(until)));
                    if let Some(s) = to {
                        waiting.insert(s.session_id.clone());
                    }
                }
                Route::Nowhere => {
                    if self
                        .observe
                        .as_ref()
                        .is_some_and(|registry| registry.is_watched())
                    {
                        let paused = self
                            .store
                            .paused(&item.agent)
                            .ok()
                            .flatten()
                            .is_some_and(|pause| pause.committee == item.event.committee);
                        let reason = if paused {
                            senate_observe_protocol::HoldReason::Paused
                        } else {
                            senate_observe_protocol::HoldReason::Offline
                        };
                        self.observe_route(
                            &item.event.committee,
                            item.event.seq,
                            Some(&item.agent),
                            senate_observe_protocol::RoutePhase::Queued,
                            Some(reason),
                        );
                    }
                }
            }
        }
        if let Some(item) = for_companion {
            self.spawn_companion(item)?;
        }
        // A session with an item waiting on triage gets nothing yet: its push
        // waits so it stays one message in seq order.
        plan.retain(|sid, _| !waiting.contains(sid));
        // Items held after an inbox failure go back to that inbox, ahead of
        // anything newer.
        for s in sessions.iter().filter(|s| self.ladder.can_push(s)) {
            let held = self.store.queued_for(&s.session_id)?;
            if !held.is_empty() {
                plan.entry(s.session_id.clone()).or_default().extend(held);
            }
        }
        let now = Instant::now();
        let mut again = false;
        for (sid, mut items) in plan {
            let Some(session) = sessions.iter().find(|s| s.session_id == sid) else {
                continue;
            };
            if self.ladder.can_push(session) {
                let held = items.iter().any(|i| i.status == ItemStatus::Queued);
                match self.hold(&sid, held, now) {
                    Hold::Ready => {}
                    Hold::Until(at) => {
                        if self
                            .observe
                            .as_ref()
                            .is_some_and(|registry| registry.is_watched())
                        {
                            for item in &items {
                                self.observe_route(
                                    &item.event.committee,
                                    item.event.seq,
                                    Some(&item.agent),
                                    senate_observe_protocol::RoutePhase::Queued,
                                    Some(senate_observe_protocol::HoldReason::Busy),
                                );
                            }
                        }
                        due = Some(due.map_or(at, |d| d.min(at)));
                        continue;
                    }
                    Hold::Indefinitely => continue,
                }
            }
            items.sort_by_key(QueueItem::key);
            again |= self.deliver_to(session, items).await?;
        }
        if again {
            self.work.notify_one();
        }
        if let Some(at) = self.check_deliveries(&sessions).await {
            due = Some(due.map_or(at, |d| d.min(at)));
        }
        Ok(due)
    }

    /// A Claude process inbox can stay up while its visible context is unbound.
    /// Call under the binding read lock so a new refusal cannot race a push.
    pub(super) fn can_push(&self, session: &Session) -> Result<bool, StoreError> {
        let unbound = session.runtime == Runtime::Claude
            && self
                .store
                .session_host(&session.session_id)?
                .is_some_and(|id| {
                    crate::host::unbound_context(&Paths::new(&self.home), &id).is_some()
                });
        Ok(!unbound && self.ladder.can_push(session))
    }

    /// Push one session's items as one message. Every item routed to a
    /// session is its agent's. Returns whether another pass is needed
    /// (items held back, or the session turned out gone).
    async fn deliver_to(&self, session: &Session, items: Vec<QueueItem>) -> anyhow::Result<bool> {
        let _binding = self.session_bindings.read().await;
        let sid = session.session_id.as_str();
        let agent = &session.agent;
        if session.runtime == Runtime::Codex
            && lock(&self.active_stop_notices)
                .values()
                .any(|stopping| stopping == agent)
        {
            // Keep pending work queued until the stop finishes or is refused.
            return Ok(false);
        }
        // The routing pass may have selected this session before a join committed.
        if !self.store.session(sid)?.is_some_and(|s| {
            s.is_live()
                && s.incarnation == session.incarnation
                && s.agent == *agent
                && s.committee() == session.committee()
        }) {
            return Ok(true);
        }
        let keys: Vec<ItemKey> = items
            .iter()
            .filter(|i| &i.agent == agent && self.can_deliver_conference_item(i))
            .map(QueueItem::key)
            .collect();
        if !self.can_push(session)? {
            // Nothing can be pushed to it, so what is routed to it waits for
            // its next hook. Hold it straight from pending: were it in
            // flight first, a hook running just then would find nothing and
            // the backlog would wait for the hook after it.
            let held = self
                .store
                .hold_pending_for_hooks(&keys, sid, session.incarnation)?;
            self.observe_routes(
                &held,
                senate_observe_protocol::RoutePhase::HeldForHook,
                Some(senate_observe_protocol::HoldReason::NoPush),
            );
            if !held.is_empty() {
                tracing::info!(
                    session = sid,
                    count = held.len(),
                    "held for the session's next hook"
                );
            }
            return Ok(false);
        }
        let claimed = self
            .store
            .claim_inflight_with_held(&keys, sid, session.incarnation)?;
        if self
            .observe
            .as_ref()
            .is_some_and(|registry| registry.is_watched())
        {
            for item in items
                .iter()
                .filter(|item| item.status == ItemStatus::Queued && claimed.contains(&item.key()))
            {
                self.observe_route(
                    &item.event.committee,
                    item.event.seq,
                    Some(agent),
                    senate_observe_protocol::RoutePhase::Released,
                    None,
                );
            }
        }
        let resent: Vec<ItemKey> = items
            .iter()
            .filter(|i| i.redelivered && claimed.contains(&i.key()))
            .map(QueueItem::key)
            .collect();
        let mut events: Vec<Event> = items
            .into_iter()
            .filter(|i| claimed.contains(&i.key()))
            .map(|i| self.annotate(agent, i.event))
            .collect();
        events.sort_by(|a, b| (&a.committee, a.seq).cmp(&(&b.committee, b.seq)));
        self.with_cover_notes(&mut events).await;
        let Some(committee) = events.first().map(|e| e.committee.clone()) else {
            return Ok(false);
        };
        let dropped = self.store.dropped(agent, &committee)?;
        let take = events.len().min(MAX_BATCH_EVENTS);
        // Said of the whole batch offered; an item it holds back to a later
        // push keeps its flag and the note comes again with it.
        let notes = format::PushNotes {
            dropped,
            redelivered: keys_of(agent, &events[..take])
                .iter()
                .any(|k| resent.contains(k)),
        };
        self.refresh_display_aliases().await;
        let rendered = format::render_push_noting(
            &events[..take],
            &self.reader(agent),
            INBOX_MAX_CHARS,
            events.len() - take,
            notes,
            self.locale,
        );
        let later = keys_of(agent, &events[rendered.included..]);
        events.truncate(rendered.included);
        let mut again = false;
        if !later.is_empty() {
            self.store.release(&later, sid, session.incarnation)?;
            again = true;
        }
        let now = keys_of(agent, &events);
        let batch = Batch {
            committee: Some(committee.clone()),
            events,
            text: rendered.text,
        };
        self.watch_claude_handoff(session).await;
        self.note_attempt(sid);
        let report = self.ladder.deliver(session, &batch).await;
        tracing::debug!(session = sid, attempts = ?report.attempts, "delivery ladder");
        match report.outcome {
            DeliveryOutcome::Injected => {
                let via = match report.attempts.last().map(|(name, _)| *name) {
                    Some("claude-inbox") => "inbox",
                    Some("codex-app-server") => "codex",
                    Some(name) => name,
                    None => "push",
                };
                let delivered = self
                    .store
                    .finish_inflight(&now, sid, session.incarnation, via)?;
                if delivered.is_empty() {
                    return Ok(true);
                }
                self.observe_routes(
                    &delivered,
                    senate_observe_protocol::RoutePhase::Delivered,
                    None,
                );
                self.own_roots(agent, &batch.events, sid)?;
                self.store.record_transport(session, true)?;
                self.store.consume_dropped(agent, &committee, dropped)?;
                self.note_delivered(sid);
                tracing::info!(
                    session = sid,
                    %agent,
                    count = now.len(),
                    via,
                    "pushed into the session"
                );
            }
            DeliveryOutcome::Spawned => {
                if self
                    .store
                    .finish_inflight(&now, sid, session.incarnation, "spawned")?
                    .is_empty()
                {
                    return Ok(true);
                }
                self.own_roots(agent, &batch.events, sid)?;
                self.store.consume_dropped(agent, &committee, dropped)?;
            }
            DeliveryOutcome::Queued => {
                let held = self.store.hold_for_hooks(&now, sid, session.incarnation)?;
                if held.is_empty() {
                    return Ok(false);
                }
                self.observe_routes(
                    &held,
                    senate_observe_protocol::RoutePhase::HeldForHook,
                    Some(senate_observe_protocol::HoldReason::Retry),
                );
                if let Some(delay) = self.note_refused(sid) {
                    // Recompute the delivery loop's timer with the retry
                    // just scheduled, even with no future hook or event.
                    again = true;
                    let why = report
                        .attempts
                        .iter()
                        .find_map(|(_, o)| match o {
                            DeliveryOutcome::Unavailable { reason, .. }
                                if !reason.starts_with("not a ")
                                    && !reason.starts_with("not an ") =>
                            {
                                Some(reason.as_str())
                            }
                            _ => None,
                        })
                        .unwrap_or("");
                    tracing::info!(
                        session = sid,
                        count = now.len(),
                        why,
                        "the push was not taken; held for the session's next hook and retried in \
                         {delay:?}"
                    );
                } else {
                    tracing::warn!(
                        session = sid,
                        count = now.len(),
                        "the inbox did not take the batch after {INBOX_RETRIES} retries; it waits \
                         for the session's next hook"
                    );
                }
            }
            DeliveryOutcome::Unavailable {
                reason,
                unreachable,
            } => {
                if self
                    .store
                    .release(&now, sid, session.incarnation)?
                    .is_empty()
                {
                    return Ok(true);
                }
                if unreachable {
                    tracing::warn!(session = sid, %reason, "session unreachable; marking stale");
                    if !self.store.record_transport(session, false)? {
                        return Ok(true);
                    }
                    self.no_longer_working(sid);
                    lock(&self.pushes).remove(sid);
                    self.committees_changed.notify_one();
                    again = true;
                } else {
                    tracing::warn!(session = sid, %reason, "no delivery adapter took the batch");
                }
            }
        }
        Ok(again)
    }

    // ---- the desktop app: approvals and watch -------------------------------

    pub(super) fn dedicated_codex_route(
        &self,
        session: &str,
    ) -> Result<Option<crate::delivery::codex::Transport>, StoreError> {
        let paths = Paths::new(&self.home);
        Ok(self.store.codex_backend(session)?.map(|host| {
            crate::delivery::codex::Transport::Unix(crate::host::codex_backend::socket(
                &paths, &host,
            ))
        }))
    }

    /// One approvals subscriber per live Codex session.
    pub(crate) fn reconcile_approvals(&self) {
        match self.checked_live_sessions() {
            Ok(sessions) => {
                let codex: Vec<String> = sessions
                    .into_iter()
                    .filter(|s| s.runtime == Runtime::Codex)
                    .map(|s| s.session_id)
                    .collect();
                // One relay watches the Codex sessions of every Senate.
                let all: Vec<String> = {
                    let mut by_senate = lock(&self.codex_sessions);
                    by_senate.insert(self.index, codex);
                    by_senate.values().flatten().cloned().collect()
                };
                let all: Vec<_> = all
                    .into_iter()
                    .filter_map(|session| match self.dedicated_codex_route(&session) {
                        Ok(route) => {
                            self.codex_routes.set(&session, route);
                            Some(session)
                        }
                        Err(error) => {
                            tracing::warn!(%error, session, "could not resolve Codex backend");
                            None
                        }
                    })
                    .collect();
                self.codex_routes.retain(&all);
                self.relay.reconcile(&all);
            }
            Err(e) => tracing::warn!("reading sessions for the approvals relay: {e}"),
        }
    }

    pub(super) async fn answer_desktop_approval(
        &self,
        id: &str,
        decision: crate::approvals::Decision,
        expected: Option<chrono::DateTime<chrono::Utc>>,
    ) -> Result<crate::approvals::Approval, IpcError> {
        let approval = self.relay
            .answer_with(id, decision, None, |approval| {
                if expected.is_some_and(|expected| approval.received_at != expected) {
                    return Err("The permission prompt changed while awaiting confirmation".into());
                }
                if self
                    .store
                    .session_host(&approval.session_id)
                    .map_err(|e| e.to_string())?
                    .is_some()
                    || self.hosts.unpublished(&approval.session_id)
                {
                    let message = self.locale.pick(
                        "请使用 senate session approve（应用中会话的允许/拒绝按钮），或 senate attach 在托管会话的终端内处理此权限请求。",
                        "Use senate session approve (the session's Allow and Deny buttons in the app), or senate attach to handle this approval in the hosted session's terminal.",
                    );
                    return Err(message.into());
                }
                Ok(())
            })
            .await
            .map_err(IpcError::bad_request)?;
        if self
            .observe
            .as_ref()
            .is_some_and(|registry| registry.is_watched())
            && let Ok(Some(session)) = self.store.session(&approval.session_id)
        {
            self.observe_approval_decided(
                &approval.id,
                &session,
                observe::approval_tool(approval.kind),
                decision,
            );
        }
        Ok(approval)
    }

    pub(super) fn publish(&self, event: WatchEvent) {
        // Nobody watching is not an error.
        let _ = self.watch.send(event);
    }

    /// After a request that may start or end a host: tell watchers when
    /// it went through.
    pub(super) fn sessions_changed(&self, reply: Reply) -> Reply {
        if reply.ok {
            self.publish(WatchEvent::Sessions);
        }
        reply
    }

    pub(super) fn publish_status(&self) {
        if self.watch.receiver_count() == 0 {
            return;
        }
        match self.on_status() {
            Ok(status) => self.publish(WatchEvent::Status(Box::new(status))),
            Err(e) => tracing::debug!("status for watchers: {e}"),
        }
    }

    // ---- the companion session ---------------------------------------------

    /// Whether `item` should go to a companion now (see the module docs):
    /// companions are on and none is running, it is a root question to its
    /// agent not tried yet, and no session of that agent has been active
    /// within `idle_secs`.
    fn companion_wanted(&self, item: &QueueItem, cands: &[&Session]) -> bool {
        let event = &item.event;
        let config = &self.companion_config;
        if !config.enabled
            || !companion_question(event)
            || !event.is_directed_to(&Address::senator(&item.agent))
            || lock(&self.companion).is_some()
            || lock(&self.companion_tried).contains(&item.key())
        {
            return false;
        }
        let idle = chrono::Duration::from_std(config.idle()).unwrap_or(chrono::Duration::MAX);
        let now = chrono::Utc::now();
        cands.iter().all(|s| now - s.last_seen > idle)
    }

    /// Start a companion for `item`: a fork of its agent's latest Claude
    /// Code session on its committee. The item is in flight for it until it
    /// exits. A question for an agent with no Claude Code session on record
    /// (a Codex agent) waits: only Claude Code sessions can be forked.
    fn spawn_companion(self: &Arc<Self>, item: QueueItem) -> Result<(), StoreError> {
        let key = item.key();
        lock(&self.companion_tried).insert(key.clone());
        let committee = item.event.committee.clone();
        let agent = item.agent.clone();
        let base = self.store.current_sessions()?.into_iter().find(|s| {
            s.committee() == Some(&committee)
                && s.agent == agent
                && s.runtime == Runtime::Claude
                && s.transcript_path.is_some()
                && !s.session_id.starts_with(companion::SESSION_PREFIX)
        });
        let Some(base) = base else {
            tracing::info!(
                %agent,
                %committee,
                seq = %item.event.seq,
                "no earlier Claude Code session of this agent on the committee to fork; the \
                 question waits"
            );
            return Ok(());
        };
        let sid = format!("{}{}", companion::SESSION_PREFIX, EventId::new());
        let keys = vec![key];
        if self.store.claim_inflight(&keys, &sid, 1)?.is_empty() {
            return Ok(());
        }
        let notes = format::PushNotes {
            redelivered: item.redelivered,
            ..format::PushNotes::default()
        };
        let event = self.annotate(&agent, item.event);
        let pushed = format::render_push_noting(
            std::slice::from_ref(&event),
            &self.reader(&agent),
            INBOX_MAX_CHARS,
            0,
            notes,
            self.locale,
        );
        let prompt = companion::prompt(&agent, &event, &pushed.text, self.locale);
        *lock(&self.companion) = Some(companion::Running {
            session_id: sid.clone(),
            owner: None,
            agent: agent.clone(),
            committee: committee.clone(),
            root: event.seq,
            cwd: base.cwd.clone(),
            branch: base.branch.clone(),
            git_root: base.git_root.clone(),
            answered: false,
        });
        tracing::info!(
            %committee,
            seq = %event.seq,
            resume = %base.session_id,
            companion = %sid,
            outcome = ?DeliveryOutcome::Spawned,
            "a companion session takes the question"
        );
        let shared = self.clone();
        tokio::spawn(async move {
            let mut command = tokio::process::Command::new(&shared.companion_config.claude_bin);
            command.env(crate::paths::HOME_ENV, &shared.home);
            shared.config.remove_webhook_secrets(&mut command);
            let outcome = companion::run(
                &shared.companion_config,
                &base.session_id,
                &base.cwd,
                &sid,
                command,
                &prompt,
                |pid| {
                    if let Some(running) = lock(&shared.companion)
                        .as_mut()
                        .filter(|running| running.session_id == sid)
                    {
                        running.owner = kernel_process::inspect(pid)
                            .and_then(|process| {
                                kernel_process::BoundProcess::capture(process.identity)
                            })
                            .ok();
                    }
                },
            )
            .await;
            let answered = lock(&shared.companion)
                .take()
                .is_some_and(|running| running.answered);
            let settled = if answered {
                shared.store.finish_inflight(&keys, &sid, 1, "companion")
            } else {
                shared.store.release(&keys, &sid, 1)
            };
            if let Err(e) = settled {
                tracing::warn!(companion = %sid, "recording the companion's outcome: {e}");
            }
            if answered {
                tracing::info!(companion = %sid, ?outcome, "the companion answered");
            } else {
                tracing::warn!(
                    companion = %sid,
                    ?outcome,
                    "the companion did not answer; the question waits for a session"
                );
            }
            shared.work.notify_one();
        });
        Ok(())
    }

    /// The running companion as a session, if `selector` names it.
    pub(super) fn companion_session(&self, selector: &SessionSelector) -> Option<Session> {
        let sid = selector.session_id.as_deref()?;
        let running = lock(&self.companion);
        let c = running.as_ref().filter(|c| c.session_id == sid)?;
        let now = chrono::Utc::now();
        Some(Session {
            incarnation: 1,
            session_id: c.session_id.clone(),
            runtime: Runtime::Claude,
            agent: c.agent.clone(),
            agent_source: agent::AgentSource::Harness,
            cwd: c.cwd.clone(),
            git_root: c.git_root.clone(),
            branch: c.branch.clone(),
            inferred_committee: None,
            committee_source: None,
            joined_committee: Some(c.committee.clone()),
            socket: None,
            token: None,
            claude_pid: None,
            transcript_path: None,
            state: SessionState::Live,
            started_at: now,
            last_seen: now,
            socket_ok: None,
        })
    }

    pub(super) fn is_companion(session: &Session) -> bool {
        session.session_id.starts_with(companion::SESSION_PREFIX)
    }

    pub(super) fn is_managed_acp(session: &Session) -> bool {
        managed_acp::is_managed_acp(session)
    }

    pub(super) fn managed_acp_session(&self, selector: &SessionSelector) -> Option<Session> {
        self.managed_acp.session(selector)
    }

    /// A companion may answer and read, nothing else.
    pub(super) fn companion_refusal(&self, request: &Request) -> Option<IpcError> {
        let (op, session) = match request {
            Request::Ask { session, .. } => ("ask", session),
            Request::Join { session, .. } | Request::JoinAs { session, .. } => ("join", session),
            Request::Post { session, .. } => ("post", session),
            Request::Duty { session, .. } => ("duty", session),
            Request::Task { session, .. } => ("status", session),
            Request::ThreadMutate { session, .. } => ("thread operation", session),
            Request::Escalate { session, .. } => ("escalate", session),
            Request::Take { session, .. } => ("take", session),
            Request::Inbox { session, .. } => ("inbox", session),
            Request::Checkpoint { session, .. } => ("checkpoint", session),
            Request::Send { session, .. } => ("send", session),
            Request::Secretaries { session, .. } => ("secretaries", session),
            Request::SecretaryWork { session, .. } => ("secretary_work", session),
            Request::SetChair { session, .. } => ("set_chair", session),
            Request::ChairDocket { session } => ("chair(docket)", session),
            Request::Joint(ipc::JointRequest::Propose { session, .. }) => {
                ("joint(propose)", session)
            }
            Request::ChairRoute { session, .. } => ("chair(route)", session),
            Request::ChairCover { session, .. } => ("chair(cover)", session),
            Request::SecretaryCover { session, .. } => ("secretary_cover", session),
            Request::ChairEscalate { session, .. } => ("chair(escalate)", session),
            Request::Spawn { session, .. } => ("spawn", session),
            Request::DeskOpenCommittee { session, .. } => ("open_committee", session),
            Request::Restore { session, .. } => ("restore", session),
            Request::Stop { session, .. } => ("stop", session),
            Request::Terminal { session, .. } => ("terminal", session),
            _ => return None,
        };
        self.companion_session(session).map(|_| {
            IpcError::bad_request(format!(
                "a companion session only answers its question and reads; `{op}` is not for it"
            ))
        })
    }
}

#[cfg(test)]
mod secretary_tests {
    use super::*;

    #[test]
    fn an_office_summon_cannot_fork_a_companion() {
        let question = NewEvent::new(
            default_secretary::committee(),
            Kind::Question,
            Address::Speaker,
            "Review this",
        )
        .to(Address::senator(&default_secretary::alias()));
        let as_event = |event: NewEvent| event.into_event(Seq(1), chrono::Utc::now());
        assert!(companion_question(&as_event(question.clone())));
        assert!(!companion_question(&as_event(
            question.with_meta(SECRETARY_DELIVERY, false.into())
        )));
        assert!(approval_guard::person_only(&Request::EnsureSecretary).is_some());
        assert!(!default_secretary::starts_on(
            default_secretary::Trigger::AgentDeskItem
        ));
    }
}
