use super::*;
use senate_core::personal::PersonalError;

pub(super) fn handover_error(error: PersonalError) -> IpcError {
    match error {
        PersonalError::Unknown(reason) => IpcError::new(
            codes::HANDOVER_UNKNOWN,
            format!(
                "Outcome unknown. Look up the original operation / 结果未知，请核对原操作: {reason}"
            ),
        ),
        PersonalError::Conflict(reason) => IpcError::new(codes::HANDOVER_CONFLICT, reason),
        PersonalError::Refused(reason) => IpcError::new(codes::HANDOVER_REFUSED, reason),
        other => IpcError::bad_request(other.to_string()),
    }
}

#[derive(Debug, PartialEq, Eq)]
enum HelperError {
    Ambiguous,
    Held,
}
impl HelperError {
    fn message(&self, l: Locale) -> &'static str {
        match self {
            Self::Ambiguous => l.pick(
                "无法确定当前对话。请恢复原对话并通过 MCP 重试。",
                "Cannot tell which conversation this is. Resume the original conversation and retry through MCP.",
            ),
            Self::Held => l.pick(
                "无法确定当前对话。另一个助手已占用此会话。Codex 可能重复配置了 Senate，请只保留一项并重启对话。",
                "Cannot tell which conversation this is. Another live helper holds this thread. Senate may be configured twice in Codex. Keep one entry and restart the conversation.",
            ),
        }
    }
}
// A live helper may name one thread and a thread has one live holder.
// The direct parent check only rejects indirect launches.
fn claim_helper<P: Eq>(
    holders: &mut Vec<(P, String)>,
    peer: P,
    thread: &str,
    live: impl Fn(&P) -> bool,
) -> Result<(), HelperError> {
    holders.retain(|(p, _)| live(p));
    if !live(&peer) {
        return Err(HelperError::Ambiguous);
    }
    if let Some((_, id)) = holders.iter().find(|(p, _)| p == &peer) {
        return (id == thread).then_some(()).ok_or(HelperError::Ambiguous);
    }
    if holders.iter().any(|(_, id)| id == thread) {
        return Err(HelperError::Held);
    }
    holders.push((peer, thread.to_owned()));
    Ok(())
}

impl Front {
    fn handover_source(
        &self,
        peer: Option<u32>,
        selector: &SessionSelector,
        metadata: bool,
    ) -> Result<(SenatorName, CommitteeId), IpcError> {
        let shared = self.primary();
        let denied = || IpcError::bad_request(HelperError::Ambiguous.message(shared.locale));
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
                if !metadata || !crate::host::codex_backend::is_child(pid, &owner) {
                    return Err(denied());
                }
                claim_helper(
                    &mut lock(&shared.handover_helpers),
                    helper,
                    &session.session_id,
                    |p| p.live(),
                )
                .map_err(|e| IpcError::bad_request(e.message(shared.locale)))?;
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
        if let Some(error) = self.primary().order_run_refusal(&Request::Handover {
            session: session.clone(),
            metadata,
            goal: goal.clone(),
            verified: None,
        }) {
            return Reply::err(error);
        }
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
            .map_err(handover_error),
        )
    }
}

#[test]
fn handover_helper_is_exclusive_until_exit_even_if_pid_is_reused() {
    let mut held = vec![];
    let a = (20, 1);
    let b = (21, 1);
    assert_eq!(claim_helper(&mut held, a, "first", |_| true), Ok(()));
    assert_eq!(claim_helper(&mut held, a, "first", |_| true), Ok(()));
    assert_eq!(
        claim_helper(&mut held, a, "second", |_| true),
        Err(HelperError::Ambiguous)
    );
    assert_eq!(
        claim_helper(&mut held, b, "first", |_| true),
        Err(HelperError::Held)
    );
    assert!(
        HelperError::Held
            .message(Locale::En)
            .contains("Keep one entry")
    );
    assert_eq!(claim_helper(&mut held, b, "first", |p| *p != a), Ok(()));
    assert_eq!(claim_helper(&mut held, (20, 2), "second", |_| true), Ok(()));
    assert!(claim_helper(&mut held, a, "third", |p| *p != a).is_err());
}

// A single command can replace its shell. Direct parentage alone cannot
// identify a thread. Keep both launch shapes in the regression.
#[cfg(all(test, target_os = "macos"))]
#[tokio::test]
async fn handover_direct_parent_allows_shell_replacement_but_rejects_an_intermediate_shell()
-> anyhow::Result<()> {
    use std::io::{BufRead, BufReader};
    use std::process::{Command, Stdio};
    let owner = kernel_process::BoundProcess::capture(
        kernel_process::inspect(std::process::id())?.identity,
    )?;
    senate_keystore::keychain::use_fake();
    let dir = tempfile::tempdir()?;
    let front = machines::tests::test_front_configured(dir.path(), "studio", None, |_, _| {}).await;
    let native = |name: &str| SessionUpsert {
        session_id: name.into(),
        cwd: dir.path().into(),
        git_root: None,
        branch: None,
        inferred_committee: Some((
            "ops".parse().expect("fixture"),
            crate::session::CommitteeSource::Join,
        )),
        socket: None,
        token: None,
        claude_pid: None,
        transcript_path: None,
        ancestor_pids: vec![],
        runtime: Runtime::Codex,
        agent: agent::session_name(Runtime::Codex, name),
        agent_source: AgentSource::Session,
    };
    for name in ["same", "other"] {
        front.primary().store.upsert_session(&native(name))?;
        front
            .primary()
            .store
            .claim_native_process(name, &owner, false)?;
    }
    let source = |peer: Option<u32>, thread: &str, meta: bool| {
        front.handover_source(
            peer,
            &SessionSelector {
                session_id: Some(thread.into()),
                claude_pid: None,
            },
            meta,
        )
    };
    assert!(source(None, "same", true).is_err());
    let launch = |compound: bool| -> anyhow::Result<_> {
        let suffix = if compound { "; :" } else { "" };
        let mut child = Command::new("/bin/zsh")
            .env_clear()
            .args([
                "-fc",
                &format!("/bin/zsh -fc 'print $$; read response || :' {suffix}"),
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?;
        let mut id = String::new();
        BufReader::new(
            child
                .stdout
                .take()
                .ok_or_else(|| anyhow::anyhow!("no pipe"))?,
        )
        .read_line(&mut id)?;
        let helper = kernel_process::BoundProcess::capture(
            kernel_process::inspect(id.trim().parse()?)?.identity,
        )?;
        Ok((child, helper))
    };
    let (mut indirect, peer) = launch(true)?;
    let allowed = crate::host::codex_backend::is_child(peer.pid, &owner);
    assert!(source(Some(peer.pid), "same", true).is_err());
    indirect.wait()?;
    assert!(!allowed);
    let (mut first, a) = launch(false)?;
    let (mut second, b) = launch(false)?;
    // Even a verified runtime and its direct child may not claim a
    // thread registered as hosted. Neither leaves a holder behind.
    front.primary().store.register_hosted_session(
        &native("hosted"),
        &EventId::new(),
        &"ops".parse()?,
        crate::state::HostedRegistration {
            review_mode: None,
            cursor: None,
            model: &Default::default(),
            private_codex: true,
            project: Default::default(),
        },
    )?;
    front
        .primary()
        .store
        .claim_native_process("hosted", &owner, false)?;
    assert!(source(Some(owner.pid), "same", true).is_err());
    assert!(source(Some(a.pid), "hosted", true).is_err());
    assert!(lock(&front.primary().handover_helpers).is_empty());
    assert!(source(Some(a.pid), "same", false).is_err());
    assert!(source(Some(a.pid), "same", true).is_ok());
    assert!(source(Some(a.pid), "other", true).is_err());
    assert!(source(Some(b.pid), "same", true).is_err_and(|e| e.message.contains("Keep one entry")));
    let mut held = vec![];
    assert!(crate::host::codex_backend::is_child(a.pid, &owner));
    assert!(crate::host::codex_backend::is_child(b.pid, &owner));
    assert_eq!(claim_helper(&mut held, a, "same", |p| p.live()), Ok(()));
    assert_eq!(
        claim_helper(&mut held, b.clone(), "same", |p| p.live()),
        Err(HelperError::Held)
    );
    first.wait()?;
    assert!(source(Some(b.pid), "same", true).is_ok());
    assert_eq!(claim_helper(&mut held, b, "same", |p| p.live()), Ok(()));
    second.wait()?;
    Ok(())
}
