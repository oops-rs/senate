use super::*;

// A live helper may name one thread and a thread has one live holder.
// The direct parent check only rejects indirect launches.
fn claim_helper<P: Eq>(
    holders: &mut Vec<(P, String)>,
    peer: P,
    thread: &str,
    live: impl Fn(&P) -> bool,
) -> bool {
    holders.retain(|(p, _)| live(p));
    if !live(&peer) {
        return false;
    }
    if let Some((_, id)) = holders.iter().find(|(p, _)| p == &peer) {
        return id == thread;
    }
    if holders.iter().any(|(_, id)| id == thread) {
        return false;
    }
    holders.push((peer, thread.to_owned()));
    true
}

impl Front {
    fn handover_source(
        &self,
        peer: Option<u32>,
        selector: &SessionSelector,
        metadata: bool,
    ) -> Result<(SenatorName, CommitteeId), IpcError> {
        let shared = self.primary();
        let denied = || {
            IpcError::bad_request(shared.locale.pick(
                "无法确定当前对话。请关闭冲突的助手进程，恢复原对话后重试。",
                "Cannot tell which conversation this is. Close conflicting helpers and resume the original conversation.",
            ))
        };

        let session = shared
            .resolve_with_activity(selector, false)
            .map_err(|_| denied())?;
        self.verify_session_instance(peer, &session)
            .map_err(|_| denied())?;
        if !session.is_live()
            || !shared.native_session(&session)
            || shared
                .store
                .session_host(&session.session_id)
                .map_err(|_| denied())?
                .is_some()
        {
            return Err(denied());
        }
        match session.runtime {
            Runtime::Codex => {
                let pid = peer.ok_or_else(denied)?;
                let owner = shared
                    .store
                    .verified_native_owner(&session.session_id)
                    .map_err(|_| denied())?
                    .ok_or_else(denied)?;
                let helper = kernel_process::inspect(pid)
                    .ok()
                    .and_then(|p| kernel_process::BoundProcess::capture(p.identity).ok())
                    .ok_or_else(denied)?;
                if !metadata
                    || !crate::host::codex_backend::is_child(pid, &owner)
                    || !claim_helper(
                        &mut lock(&shared.handover_helpers),
                        helper,
                        &session.session_id,
                        |p| p.live(),
                    )
                {
                    return Err(denied());
                }
            }
            Runtime::Claude
                if self
                    .caller_session(peer)
                    .map_err(|_| denied())?
                    .is_some_and(|c| {
                        c.session_id == session.session_id && c.senator == session.agent
                    }) => {}
            _ => return Err(denied()),
        }
        let committee = session
            .committee()
            .cloned()
            .ok_or_else(|| IpcError::bad_request("Join a committee first / 请先加入委员会"))?;
        Ok((session.agent, committee))
    }
    pub(super) async fn send_handover(
        &self,
        peer: Option<u32>,
        session: SessionSelector,
        metadata: bool,
        goal: senate_core::handover::Goal,
    ) -> Reply {
        let _binding = self.primary().session_bindings.read().await;
        let (actor, committee) = match self.handover_source(peer, &session, metadata) {
            Ok(v) => v,
            Err(e) => return Reply::err(e),
        };
        if let Some(hub) = self.hub_route() {
            return hub
                .call(
                    &Request::Handover {
                        session: SessionSelector::default(),
                        metadata,
                        goal,
                        verified: Some((actor, committee)),
                    },
                    true,
                )
                .await;
        }
        self.write_handover(self.machines.local(), actor, committee, goal)
            .await
    }
    pub(super) async fn write_handover(
        &self,
        machine: &str,
        session: SenatorName,
        committee: CommitteeId,
        goal: senate_core::handover::Goal,
    ) -> Reply {
        let shared = self.primary();
        let Some(desk) = shared
            .personal
            .as_ref()
            .filter(|_| shared.config.personal_dispatch.enabled && self.hub.is_none())
        else {
            return Reply::err(IpcError::bad_request("Handover not supported / 不支持交办"));
        };
        wrap(
            desk.handover(
                senate_core::handover::HandoverSource {
                    machine: machine.to_owned(),
                    session,
                },
                committee,
                goal,
            )
            .await
            .map_err(|e| IpcError::bad_request(e.to_string())),
        )
    }
}

#[test]
fn handover_helper_is_exclusive_until_exit_even_if_pid_is_reused() {
    let mut held = vec![];
    let a = (20, 1);
    let b = (21, 1);
    assert!(claim_helper(&mut held, a, "first", |_| true));
    assert!(claim_helper(&mut held, a, "first", |_| true));
    assert!(!claim_helper(&mut held, a, "second", |_| true));
    assert!(!claim_helper(&mut held, b, "first", |_| true));
    assert!(claim_helper(&mut held, b, "first", |p| *p != a));
    assert!(claim_helper(&mut held, (20, 2), "second", |_| true));
    assert!(!claim_helper(&mut held, a, "third", |p| *p != a));
}
