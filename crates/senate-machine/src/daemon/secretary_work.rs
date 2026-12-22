use senate_core::api::Secretaries;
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
                "only the human person may revoke intelligent task authority",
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
