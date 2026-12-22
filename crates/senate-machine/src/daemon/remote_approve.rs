//! Answering the permission prompt in a Senate-hosted terminal without
//! attaching to it (`senate session approve`, the app's buttons).
//!
//! The answer is the one a person would give in the terminal:
//!
//! - Codex asks through its app-server, which the approvals relay hears
//!   ([`crate::approvals`]); the relay sends the answer on the same
//!   connection, and the TUI is told the request was resolved.
//! - An ACP agent asks `senate acp`, which reports what waits to the
//!   daemon ([`super::acp_approvals`]); the relay sends the answer to that
//!   process's socket, and its terminal UI shows who answered.
//! - Claude Code asks in a dialog its hooks tell the daemon of
//!   ([`super::hosted_approvals`]). The host checks that its screen shows
//!   Claude Code's permission dialog and types the chosen option's number
//!   ([`host::prompt::permission_key`]), and types nothing when it does not.
//!
//! - Claude Code's folder trust dialog at startup reaches no hook. When no
//!   hooked prompt waits, the host checks that its screen shows that dialog
//!   and types the keys that trust the folder (allow) or exit (deny)
//!   ([`host::prompt::trust_keys`]), and types nothing when it does not.
//!
//! Any other choice the host only saw on the screen is not answered this
//! way. The person path refuses connections from
//! inside a coding session's process tree ([`super::approval_guard`]). Each
//! answer is a note in the committee log from the actor, naming the
//! session, the tool and the choice, and a line in the daemon's log.

use super::host_policy::HostAuthority;
use super::*;
use crate::approvals::Decision;
use crate::host;
use crate::host::control::Answer;
use crate::host::prompt::PermissionChoice;
use crate::ipc::ApproveSessionReply;

const AUDIT_TIMEOUT: Duration = Duration::from_secs(4);
/// What the log names when the folder trust dialog was answered.
const TRUST: &str = "Claude Code folder trust";

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
enum PendingPrompt {
    Codex(String),
    Claude {
        fingerprint: String,
        at: u64,
        /// Answer only while no other request can be on the screen, and only
        /// if nothing was typed since that was checked.
        sole: bool,
    },
}

#[cfg(target_os = "macos")]
pub(super) struct HostedApprovalTarget {
    session_id: String,
    host: EventId,
    prompt: PendingPrompt,
    pub description: String,
}

const PROMPT_TIMEOUT: Duration = Duration::from_secs(15);

impl Front {
    pub(super) async fn route_chair_prompt(
        &self,
        session: SessionSelector,
        seq: Seq,
        allow: bool,
    ) -> Reply {
        let Some((shared, _)) = self.locate_with_activity(&session, false) else {
            return Reply::err(self.no_session_authority(codes::NO_SESSION));
        };
        let proof = match Box::pin(shared.chair_relay(&session)).await {
            Ok(proof) => proof,
            Err(e) => return Reply::err(e),
        };
        if let Some(hub) = &self.hub {
            return hub
                .call(
                    &Request::ChairPrompt {
                        session,
                        seq,
                        allow,
                        relay: Some(Box::new(proof)),
                    },
                    true,
                )
                .await;
        }
        on_heap(|| self.deliver_chair_prompt(&shared, proof, seq, allow))
            .await
            .unwrap_or_else(Reply::err)
    }

    pub(super) async fn deliver_chair_prompt(
        &self,
        shared: &Shared,
        proof: ipc::ChairRelay,
        seq: Seq,
        allow: bool,
    ) -> Result<Reply, IpcError> {
        let c = &proof.committee;
        let event = shared.fetch_event(c, seq).await?;
        let worker = event
            .from
            .as_senator()
            .filter(|_| event.meta.contains_key(meta::HOSTED_APPROVAL))
            .ok_or_else(|| IpcError::bad_request("Expected a permission notice"))?;
        let local = shared
            .store
            .hosted_approval_states()
            .map_err(internal)?
            .iter()
            .any(|(_, state)| {
                state
                    .notices
                    .iter()
                    .any(|n| n.committee == *c && n.seq == Some(seq))
            });
        if !local
            && let Some(node) = self.machines.find_senator_node(&AliasName {
                committee: Some(c.clone()),
                alias: worker.clone(),
            })
        {
            // Serialize with control-plane changes while the holder verifies
            // and consumes the exact pending prompt under its own lock.
            let _guard = shared
                .check_appointment(c, Some(&proof.appointment))
                .await?;
            return self
                .machines
                .call_node(
                    &node,
                    Request::ChairPrompt {
                        session: SessionSelector::default(),
                        seq,
                        allow,
                        relay: Some(Box::new(proof)),
                    },
                    (false, true),
                    PROMPT_TIMEOUT,
                )
                .await;
        }
        Ok(wrap(
            on_heap(|| shared.answer_chair_prompt(&proof, seq, allow)).await,
        ))
    }
}

impl Shared {
    pub(super) async fn chair_relay(
        &self,
        selector: &SessionSelector,
    ) -> Result<ipc::ChairRelay, IpcError> {
        let caller = self.resolve(selector)?;
        let committee = self.bound(&caller)?;
        let auth = self.authorize_host_action(selector).await?;
        let appointment = auth
            .appointment
            .ok_or_else(|| IpcError::new(codes::NOT_PRESIDING, "Appointed chair required"))?;
        Ok(ipc::ChairRelay {
            committee,
            chair: caller.agent,
            appointment,
        })
    }

    pub(super) async fn answer_chair_prompt(
        &self,
        proof: &ipc::ChairRelay,
        seq: Seq,
        allow: bool,
    ) -> Result<ApproveSessionReply, IpcError> {
        let denied = || {
            IpcError::new(
                codes::NOT_PRESIDING,
                self.locale.pick(
                    "仅现任获任命主席可回应本委员会执行者当前的权限提示。",
                    "Only the current appointed chair can answer a pending prompt from this committee’s appointed workers.",
                ),
            )
        };
        let committee = proof.committee.clone();
        let auth = self
            .authorize_spawn(
                &SessionSelector::default(),
                Some(&ipc::RemoteSpawnCaller::Session {
                    senator: proof.chair.clone(),
                    committee: Some(committee.clone()),
                    managed_acp: false,
                }),
            )
            .await?;
        let term = auth
            .appointment
            .as_ref()
            .filter(|id| **id == proof.appointment)
            .ok_or_else(denied)?;
        let (host, state) = self
            .store
            .hosted_approval_states()
            .map_err(internal)?
            .into_iter()
            .find(|(_, state)| {
                state
                    .notices
                    .iter()
                    .any(|n| n.committee == committee && n.seq == Some(seq))
            })
            .ok_or_else(denied)?;
        let notice = state
            .notices
            .iter()
            .find(|n| {
                n.committee == committee
                    && n.seq == Some(seq)
                    && !n.screen
                    && !n.dismissed
                    && !n.unseated
                    && n.archive.is_none()
                    && n.answer.is_none()
            })
            .ok_or_else(denied)?;
        let session = &state.session_id;
        let (live, worker) = self
            .approval_host(session)
            .map_err(internal)?
            .ok_or_else(denied)?;
        if live != host
            || worker.agent != notice.agent
            || worker.agent == proof.chair
            || worker.committee() != Some(&committee)
            || self
                .store
                .worker_term(session, &committee, &worker.agent)
                .map_err(internal)?
                .is_none()
        {
            return Err(denied());
        }
        let prompt = match worker.runtime {
            Runtime::Codex | Runtime::Acp => PendingPrompt::Codex(notice.prompt.clone()),
            Runtime::Claude if state.answerable(notice) => PendingPrompt::Claude {
                fingerprint: notice.prompt.clone(),
                at: notice.request_at.ok_or_else(denied)?,
                sole: true,
            },
            Runtime::Claude => return Err(self.not_on_screen()),
            Runtime::Agy => return Err(denied()),
        };
        // Match launch ordering: chair lock before session bindings.
        let _guard = self.check_appointment(&committee, Some(term)).await?;
        self.approve_hosted(
            &auth,
            session,
            Some((&host, &prompt)),
            if allow {
                Decision::Allow
            } else {
                Decision::Deny
            },
        )
        .await
    }

    fn not_on_screen(&self) -> IpcError {
        IpcError::bad_request(self.locale.pick(
            "无法确定终端当前显示的是这个请求。未输入任何内容，请由本人在终端处理。",
            "This may not be the request on the worker's screen. Nothing was typed. Your person has to answer it in the terminal.",
        ))
    }

    pub(super) async fn on_approve_session(
        &self,
        senator: &AliasName,
        decision: Decision,
    ) -> Result<ApproveSessionReply, IpcError> {
        let auth = self
            .authorize_host_action(&SessionSelector::default())
            .await?;
        let session = self.find_local_senator(senator, None).await?;
        self.approve_hosted(&auth, &session.session_id, None, decision)
            .await
    }

    #[cfg(target_os = "macos")]
    pub(super) async fn pending_hosted_approval(
        &self,
        senator: &AliasName,
    ) -> Result<HostedApprovalTarget, IpcError> {
        let session = self.find_local_senator(senator, None).await?;
        let (host, session) = self
            .approval_host(&session.session_id)
            .map_err(internal)?
            .ok_or_else(|| IpcError::bad_request("This session has no running hosted terminal"))?;
        let (prompt, tool) = match session.runtime {
            Runtime::Codex | Runtime::Acp => {
                let approval = self
                    .relay
                    .list()
                    .into_iter()
                    .find(|approval| approval.session_id == session.session_id)
                    .ok_or_else(|| self.nothing_pending(&host, &session))?;
                (
                    PendingPrompt::Codex(approval.id),
                    crate::host_approval::tool_label(&format!(
                        "{:?}: {}",
                        approval.kind,
                        approval
                            .command
                            .as_deref()
                            .unwrap_or(&approval.summary)
                            .lines()
                            .next()
                            .unwrap_or_default()
                    )),
                )
            }
            Runtime::Claude => {
                let candidate = self
                    .claude_candidate(&host, &session.session_id)
                    .map_err(internal)?
                    .ok_or_else(|| self.nothing_pending(&host, &session))?;
                (
                    PendingPrompt::Claude {
                        fingerprint: candidate.fingerprint,
                        at: candidate.at,
                        sole: false,
                    },
                    candidate.confirmation_label.unwrap_or(candidate.tool),
                )
            }
            Runtime::Agy => return Err(self.nothing_pending(&host, &session)),
        };
        let alias = self.shown_session_name(&session.session_id);
        let subject = session.committee().map_or_else(
            || alias.clone(),
            |committee| format!("{committee}::{alias}"),
        );
        Ok(HostedApprovalTarget {
            host,
            session_id: session.session_id,
            prompt,
            description: format!("{tool} for {subject}"),
        })
    }

    #[cfg(target_os = "macos")]
    pub(super) async fn answer_confirmed_hosted_prompt(
        &self,
        target: &HostedApprovalTarget,
        decision: Decision,
    ) -> Result<ApproveSessionReply, IpcError> {
        let auth = self
            .authorize_host_action(&SessionSelector::default())
            .await?;
        self.approve_hosted(
            &auth,
            &target.session_id,
            Some((&target.host, &target.prompt)),
            decision,
        )
        .await
    }

    /// Answer what waits in the terminal hosting `session_id`; for Codex,
    /// approval `codex_id` when given, else its oldest.
    async fn approve_hosted(
        &self,
        auth: &HostAuthority,
        session_id: &str,
        expected: Option<(&EventId, &PendingPrompt)>,
        decision: Decision,
    ) -> Result<ApproveSessionReply, IpcError> {
        // The host keeps its session while it is answered.
        let _binding = self.session_bindings.read().await;
        let Some((host_id, session)) = self.approval_host(session_id).map_err(internal)? else {
            return Err(IpcError::new(
                codes::NO_SESSION,
                self.locale.pick(
                    "此会话没有正在运行的 Senate 托管终端。",
                    "This session has no running Senate-hosted terminal.",
                ),
            ));
        };
        if expected.is_some_and(|(host, _)| host != &host_id) {
            return Err(IpcError::bad_request("The host changed / 托管终端已更换"));
        }
        let expected = expected.map(|(_, prompt)| prompt);
        let who = Address::senator(&session.agent).in_text();
        let committee = session
            .committee()
            .cloned()
            .ok_or_else(|| IpcError::bad_request(format!("no committee is recorded for {who}")))?;
        auth.check_target(&committee, false)?;

        if auth.appointment.is_some() {
            let me = self.verified_me().await?;
            if !me.agents.contains(&session.agent)
                || self.seat_is_unseated(&committee, &session.agent).await?
                || self
                    .store
                    .worker_term(session_id, &committee, &session.agent)
                    .map_err(internal)?
                    .is_none()
            {
                return Err(IpcError::bad_request("Worker changed / 执行者已变更"));
            }
        }
        let tool = match session.runtime {
            Runtime::Codex | Runtime::Acp => {
                let approval = self
                    .relay
                    .list()
                    .into_iter()
                    .find(|a| {
                        a.session_id == session.session_id
                            && expected.is_none_or(
                                |prompt| matches!(prompt, PendingPrompt::Codex(id) if &a.id == id),
                            )
                    })
                    .ok_or_else(|| self.nothing_pending(&host_id, &session))?;
                let answered = self
                    .relay
                    .answer_with(&approval.id, decision, Some(auth.actor()), |_| Ok(()))
                    .await
                    .map_err(IpcError::bad_request)?;
                self.observe_approval_decided(
                    &answered.id,
                    &session,
                    super::observe::approval_tool(answered.kind),
                    decision,
                );
                Some(answered.summary)
            }
            Runtime::Claude => {
                let choice = match decision {
                    Decision::Allow => PermissionChoice::Once,
                    Decision::AllowForSession => PermissionChoice::Always,
                    Decision::Deny => PermissionChoice::Deny,
                    Decision::Cancel => {
                        return Err(IpcError::bad_request(self.locale.pick(
                            "Claude Code 的权限对话没有“取消”选项；请用拒绝。",
                            "Claude Code's permission dialog has no cancel choice; deny it instead.",
                        )));
                    }
                };
                let _answering = self.hosted_approvals.claude_answer.read().await;
                let sole = matches!(expected, Some(PendingPrompt::Claude { sole: true, .. }));
                let checked = crate::host_approval::observed_at();
                let Some(candidate) = self
                    .claude_candidate(&host_id, &session.session_id)
                    .map_err(internal)?
                else {
                    // No hook told of a prompt: only the folder trust
                    // dialog at startup, which the host recognizes itself.
                    if expected.is_some() {
                        return Err(self.nothing_pending(&host_id, &session));
                    }
                    self.answer_trust(&host_id, &session, decision).await?;
                    return self
                        .audit_answer(auth, session, committee, who, Some(TRUST.into()), decision)
                        .await;
                };
                if expected.is_some_and(|prompt| !matches!(prompt, PendingPrompt::Claude { fingerprint, at, .. } if fingerprint == &candidate.fingerprint && *at == candidate.at)) {
                    return Err(IpcError::bad_request("The permission prompt changed while awaiting confirmation"));
                }
                if sole
                    && !self
                        .sole_claude_request(&host_id, &session.session_id, candidate.at)
                        .map_err(internal)?
                {
                    return Err(self.not_on_screen());
                }
                let paths = Paths::new(&self.home);
                let attach = format!("senate attach {}", session.agent);
                let check_started = crate::host_approval::observed_at();
                match host::control::answer(&paths, &host_id, choice, sole.then_some(checked))
                    .await?
                {
                    Answer::Stale => return Err(self.not_on_screen()),
                    Answer::Answered => {}
                    Answer::NoDialog => {
                        self.dismiss_claude(&host_id, &session.session_id, check_started)
                            .map_err(internal)?;
                        return Err(IpcError::bad_request(self.locale.pick(
                            format!("{who} 的终端已无 Claude Code 权限对话。已将该请求标记为未答复关闭，未输入任何内容。"),
                            format!("{who}'s terminal shows no Claude Code permission dialog. The pending request was dismissed unanswered and nothing was typed."),
                        )));
                    }
                    Answer::NoOption => {
                        return Err(IpcError::bad_request(self.locale.pick(
                            "这个权限对话没有“始终允许”选项，未输入任何内容。请选择允许一次或拒绝。",
                            "This permission dialog has no \"always\" option, so nothing was typed. Allow it once or deny it.",
                        )));
                    }
                    Answer::Unchanged => {
                        tracing::warn!(senator = %session.agent, ?decision, "typed a permission answer, but the terminal did not change");
                        return Err(IpcError::internal(self.locale.pick(
                            format!("已在 {who} 的终端输入选择，但终端没有变化。请运行 `{attach}` 查看。"),
                            format!("The choice was typed into {who}'s terminal, but the terminal did not change. Run `{attach}` to check."),
                        )));
                    }
                }
                self.settle_claude_answer(&host_id, &candidate, decision, auth.actor())
                    .map_err(internal)?;
                self.observe_approval_decided(
                    &super::observe::claude_id(&host_id, &candidate),
                    &session,
                    super::observe::claude_tool(&candidate.tool),
                    decision,
                );
                Some(candidate.tool)
            }
            Runtime::Agy => {
                return Err(IpcError::bad_request(self.locale.pick(
                    format!(
                        "Senate 只能回答 Codex、Claude Code 和 ACP 会话的权限请求。请运行 `senate attach {}`。",
                        session.agent
                    ),
                    format!(
                        "Senate answers only Codex, Claude Code and ACP permission prompts. Run `senate attach {}`.",
                        session.agent
                    ),
                )));
            }
        };
        self.audit_answer(auth, session, committee, who, tool, decision)
            .await
    }

    /// Note an answer in the committee log and the daemon's log.
    async fn audit_answer(
        &self,
        auth: &HostAuthority,
        session: Session,
        committee: CommitteeId,
        who: String,
        tool: Option<String>,
        decision: Decision,
    ) -> Result<ApproveSessionReply, IpcError> {
        tracing::info!(
            senator = %session.agent,
            %committee,
            runtime = session.runtime.as_str(),
            tool = tool.as_deref().unwrap_or_default(),
            ?decision,
            "answered a hosted permission prompt from outside its terminal",
        );
        let body = audit_body(
            self.locale,
            &auth.actor(),
            &who,
            &committee,
            tool.as_deref(),
            decision,
        );
        let note = auth.note(committee.clone(), body).with_meta(
            meta::PROMPT_ANSWER,
            serde_json::json!({
                "decision": decision,
                "runtime": session.runtime.as_str(),
                "session_id": session.session_id,
            }),
        );
        let audit_pending = !matches!(
            tokio::time::timeout(AUDIT_TIMEOUT, self.post(note.clone())).await,
            Ok(Ok(_))
        );
        if audit_pending {
            self.store.queue_host_notice(&note).map_err(|error| {
                IpcError::internal(format!(
                    "the prompt was answered, but its log note could not be queued: {error}"
                ))
            })?;
            self.host_notices_ready.notify_one();
        }
        Ok(ApproveSessionReply {
            senator: session.agent,
            committee,
            runtime: session.runtime,
            tool,
            decision,
            audit_pending,
        })
    }

    /// Type the answer to Claude Code's folder trust dialog: trust the
    /// folder (allow), or exit (deny). The host types nothing unless its
    /// screen shows that dialog ([`host::prompt::trust_keys`]).
    async fn answer_trust(
        &self,
        host_id: &EventId,
        session: &Session,
        decision: Decision,
    ) -> Result<(), IpcError> {
        let paths = Paths::new(&self.home);
        let trust = decision != Decision::Deny;
        match host::control::answer_trust(&paths, host_id, trust).await? {
            Answer::Answered => Ok(()),
            Answer::NoDialog | Answer::NoOption | Answer::Stale => {
                Err(self.nothing_pending(host_id, session))
            }
            Answer::Unchanged => {
                let who = Address::senator(&session.agent).in_text();
                let attach = format!("senate attach {}", session.agent);
                Err(IpcError::internal(self.locale.pick(
                    format!("已在 {who} 的终端回答文件夹信任对话，但终端没有变化。请运行 `{attach}` 查看。"),
                    format!("The folder trust answer was typed into {who}'s terminal, but the terminal did not change. Run `{attach}` to check."),
                )))
            }
        }
    }

    /// Nothing Senate can answer waits: say whether something else does.
    fn nothing_pending(&self, host_id: &EventId, session: &Session) -> IpcError {
        let who = Address::senator(&session.agent).in_text();
        let attach = format!("senate attach {}", session.agent);
        if host::prompt::read(&Paths::new(&self.home), host_id).is_some() {
            return IpcError::bad_request(self.locale.pick(
                format!("{who} 的终端停在一个提示上，但它不是 Senate 知道的权限请求或文件夹信任对话，Senate 不能回答。请运行 `{attach}` 在终端内选择。"),
                format!("{who}'s terminal waits on a prompt that is neither a permission prompt nor a folder trust dialog Senate knows of, so Senate cannot answer it. Run `{attach}` and choose in the terminal."),
            ));
        }
        IpcError::bad_request(self.locale.pick(
            format!("{who} 没有等待中的权限请求。"),
            format!("{who} has no permission prompt waiting."),
        ))
    }
}

fn audit_body(
    locale: Locale,
    actor: &str,
    who: &str,
    committee: &CommitteeId,
    tool: Option<&str>,
    decision: Decision,
) -> String {
    if tool == Some(TRUST) {
        let trust = decision != Decision::Deny;
        return match locale {
            Locale::En => format!(
                "{actor} answered the Claude Code folder trust dialog of {who} in committee `{committee}`, from outside its terminal: {}.",
                if trust { "trust the folder" } else { "exit" }
            ),
            Locale::Zh => format!(
                "{actor} 在终端外回答了 {who} 在委员会 `{committee}` 的 Claude Code 文件夹信任对话：{}。",
                if trust {
                    "信任该文件夹"
                } else {
                    "退出"
                }
            ),
        };
    }
    let tool = tool.map_or_else(String::new, |tool| {
        let quoted = serde_json::json!(crate::host_approval::tool_label(tool));
        match locale {
            Locale::En => format!(" Tool or command {quoted}."),
            Locale::Zh => format!(" 工具或命令 {quoted}。"),
        }
    });
    match locale {
        Locale::En => {
            let verb = match decision {
                Decision::Allow => "allowed once",
                Decision::AllowForSession => "always allowed",
                Decision::Deny => "denied",
                Decision::Cancel => "denied and interrupted",
            };
            format!(
                "{actor} {verb} a permission prompt of {who} in committee `{committee}`, from outside its terminal.{tool}"
            )
        }
        Locale::Zh => {
            let verb = match decision {
                Decision::Allow => "允许了一次",
                Decision::AllowForSession => "始终允许了",
                Decision::Deny => "拒绝了",
                Decision::Cancel => "拒绝并中断了",
            };
            format!("{actor} 在终端之外{verb}委员会 `{committee}` 中 {who} 的权限请求。{tool}")
        }
    }
}
