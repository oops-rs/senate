//! Local socket only. Neither session discovery nor observation touches activity,
//! starts a host, or takes the wake or delivery path.
use super::*;
use crate::context::{self, RefreshOptions, SessionContextReport, SessionSeatMetadata};

static READERS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);

impl Front {
    pub(super) async fn session_context(
        &self,
        person_peer: Option<u32>,
        session_peer: Option<u32>,
        selector: SessionSelector,
        target: Option<String>,
        history: bool,
        windows: Vec<u64>,
    ) -> Result<SessionContextReport, IpcError> {
        let locale = self.primary().locale;
        let denied =
            || {
                IpcError::new(codes::NOT_CHAIRING, locale.pick(
            "仅可查看自己的会话或自己主持的当前委员会的会话。",
            "Inspect your own session or a session on the committee you currently chair."))
            };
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
            let (shared, caller) = self
                .locate_with_activity(&selector, false)
                .ok_or_else(denied)?;
            if !caller.is_live() || Shared::is_managed_acp(&caller) {
                return Err(denied());
            }
            self.verify_session_instance(session_peer, &caller)?;
            (shared, Some(caller))
        };
        let permit = READERS.try_acquire().map_err(|_| {
            IpcError::bad_request(locale.pick(
                "上下文读取繁忙，请稍后重试。",
                "Context readers are busy. Try again shortly.",
            ))
        })?;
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
        let exact = if let Some(id) = name.filter(|_| scope.is_none() && role.is_none()) {
            shared.store.session(id).map_err(internal)?
        } else {
            None
        };
        let session = if let Some(s) = exact {
            s
        } else {
            let mut matches = Vec::new();
            for s in shared.store.all_sessions().map_err(internal)? {
                if shared.hosts.unpublished(&s.session_id)
                    || committee.as_ref().is_some_and(|c| s.committee() != Some(c))
                {
                    continue;
                }
                let matched = if let Some((c, chair)) = &role {
                    s.committee() == Some(c)
                        && &s.agent == chair
                        && (s.is_live()
                            || shared
                                .store
                                .sleeping_phase(&s.session_id)
                                .map_err(internal)?
                                .is_some())
                } else if let Some(label) = label {
                    s.agent.as_str() == label
                        || shared
                            .store
                            .history_name(&s.session_id)
                            .map_err(internal)?
                            .is_some_and(|(a, shown)| {
                                shown == label || a.as_ref().is_some_and(|a| a.as_str() == label)
                            })
                } else {
                    s.is_live()
                };
                if matched {
                    matches.push(s);
                }
            }
            if matches.len() != 1 {
                return Err(missing());
            }
            matches.pop().ok_or_else(missing)?
        };
        if shared.hosts.unpublished(&session.session_id) {
            return Err(missing());
        }
        let authorize = || async {
            if let Some(actor) = &caller {
                if actor.session_id != session.session_id {
                    let c = actor.committee().ok_or_else(denied)?;
                    if session.committee() != Some(c)
                        || shared.verified_chair(c).await?.as_ref() != Some(&actor.agent)
                    {
                        return Err(denied());
                    }
                }
                self.verify_session_instance(session_peer, actor)?;
            }
            if let Some((c, chair)) = &role
                && shared.verified_chair(c).await?.as_ref() != Some(chair)
            {
                return Err(denied());
            }
            shared.check_context_binding(&session, caller.as_ref())
        };
        authorize().await?;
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
            let _permit = permit;
            let _guard = lock(&worker.history_index);
            worker.check_context_binding(&subject, actor.as_ref())?;
            let seat = SessionSeatMetadata {
                senator: Some(subject.agent.clone()),
                committee: subject.committee().cloned(),
                chair: subject
                    .committee()
                    .is_some_and(|c| worker.chair_of(c).as_ref() == Some(&subject.agent)),
                live: subject.is_live(),
                hibernated: worker
                    .store
                    .sleeping_phase(&subject.session_id)
                    .map_err(internal)?
                    == Some(ipc::Hibernation::Hibernated),
                ..Default::default()
            };
            context::observe_session(
                &worker.home,
                &subject,
                RefreshOptions {
                    config: worker.config.context,
                    seat,
                    limits: Default::default(),
                    max_batches: context::ON_DEMAND_MAX_BATCHES,
                    include_history: history,
                    requested_windows: &windows,
                    now: chrono::Utc::now(),
                },
                || stopped.is_closed(),
            )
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
