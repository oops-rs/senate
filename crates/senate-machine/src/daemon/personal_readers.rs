//! A snapshot immediately before each new personal write. This does not
//! lock out a reconnect while the server commits. Always check again on retry.
use super::*;
use futures::{StreamExt, TryStreamExt};
use senate_core::api::{AppointChair, AppointedChair, Me};

pub(super) fn scope(me: &Me) -> String {
    format!("{}:{}:{}", me.senate, me.person, me.epoch)
}

fn rollout_matches(info: &senate_core::api::ChairInfo, change: &AppointChair) -> bool {
    info.source == Some(senate_core::ChairSource::Set) && Some(info.state()) == change.expected
}

/// A request being served for a client that is older than this build.
pub(super) struct OldClient<'a>(&'a machines::MachineRegistry, Reads);

impl Drop for OldClient<'_> {
    fn drop(&mut self) {
        let mut serving = lock(&self.0.old_clients);
        if let Some(count) = serving.get_mut(&self.1) {
            *count -= 1;
            if *count == 0 {
                serving.remove(&self.1);
            }
        }
    }
}

/// Only verified host entry points construct a decision. Agent sessions
/// cannot claim a human presence result.
pub(crate) enum ChairDecision {
    Person { verified: bool },
    Session(SenatorName),
}

pub(super) enum ReviewDecision {
    Confirm { verified: bool },
    Resume,
}

tokio::task_local! {
    pub(super) static CONFIRMED_CHAIR: (Option<Arc<node_mode::HubLink>>,bool);
}

impl Front {
    pub(super) fn chair_confirmation_needed(&self, request: &Request) -> bool {
        self.requires_appointed_reader()
            && match request {
                Request::SetChair { session, .. }
                | Request::Spawn {
                    session,
                    chair: true,
                    ..
                }
                | Request::DeskOpenCommittee { session, .. } => {
                    session == &SessionSelector::default()
                }
                Request::Replace { .. } | Request::ReplaceTo { .. } => true,
                _ => false,
            }
    }

    pub(super) async fn dispatch_confirmed_host(
        self: &Arc<Self>,
        request: Request,
        verified: bool,
    ) -> Reply {
        if self.chair_confirmation_needed(&request) {
            return machines::USER_VERIFIED
                .scope(
                    verified,
                    CONFIRMED_CHAIR.scope(
                        (self.hub.clone(), verified),
                        Box::pin(self.dispatch_authorized(request)),
                    ),
                )
                .await;
        }
        Box::pin(self.dispatch_authorized(request)).await
    }

    /// Count a request of a client on this machine while it is served, unless
    /// the client reads all there is.
    pub(super) fn local_reader(&self, reads: Reads) -> Option<OldClient<'_>> {
        let machines = &self.primary().machines;
        (reads < Reads::Chain).then(|| {
            *lock(&machines.old_clients).entry(reads).or_default() += 1;
            OldClient(machines, reads)
        })
    }

    /// Why a client that `reads` this much is not served now, if it is not.
    pub(crate) fn refuses(&self, reads: Reads) -> Option<&'static str> {
        let needs = self.primary().machines.needs();
        (reads < needs).then(|| needs.missing())
    }

    pub(crate) fn requires_appointed_reader(&self) -> bool {
        self.primary()
            .machines
            .require_appointed
            .load(Ordering::SeqCst)
    }

    pub(super) async fn chair_review(&self) -> Result<ipc::ChairReview, IpcError> {
        let shared = self.primary();
        let me = shared.verified_me().await.map_err(|e| {
            IpcError::new(
                &e.code,
                format!("Chair authority unknown / 主席权限状态未知. {}", e.message),
            )
        })?;
        if self.hub.is_some() || !senate_core::personal::leads(&me) {
            return Err(IpcError::bad_request(
                "Review and enable on the control plane, as Speaker or as the person who runs it / 请由议长本人或议长 agent 的主人在控制面查看并启用",
            ));
        }
        let saved = shared.store.chair_rollout(&scope(&me)).map_err(internal)?;
        let pending = saved.is_some();
        let mut plan = std::collections::BTreeMap::new();
        let mut list: Vec<_> = futures::stream::iter(me.committees)
            .map(|committee| async move {
                let mut info = shared.verified_chair_info(&committee).await?;
                info.secretaries.retain(|s| s.ended.is_none());
                Ok::<_, IpcError>(info)
            })
            .buffer_unordered(8)
            .try_collect()
            .await?;
        let changes: std::collections::BTreeMap<_, _> = saved
            .into_iter()
            .flatten()
            .map(|c| (c.committee.clone(), c))
            .collect();
        for info in &mut list {
            if let Some(change) = changes.get(&info.committee) {
                let applied = info.appointments.iter().any(|a| a.id == change.id);
                let skipped = !applied && !rollout_matches(info, change);
                plan.insert(
                    info.committee.clone(),
                    ipc::PlannedChair {
                        senator: change.senator.clone(),
                        skipped,
                        applied,
                    },
                );
            }
            info.appointments = info.appointments.pop().into_iter().collect();
        }
        list.sort_by(|a, b| a.committee.cmp(&b.committee));
        let mut joints = shared.api.joints().await.map_err(server_error)?;
        joints.retain(|j| j.status == senate_core::joint::JointStatus::Active);
        joints.sort_by(|a, b| a.joint.mandate.name.cmp(&b.joint.mandate.name));
        Ok(ipc::ChairReview {
            plan,
            pending,
            enabled: me.appointed_authority,
            chain: me.command_chain,
            office: me.office,
            chairs: list,
            joints,
        })
    }

    // Reachable only after operator verification and the configured presence check.
    pub(super) async fn confirmed_chair_action(
        &self,
        verified: bool,
        request: &Request,
    ) -> Option<Reply> {
        match request {
            Request::Personal(ipc::PersonalRequest::EnableChairs { reviewed }) => Some(wrap(
                self.enable_chairs(reviewed, ReviewDecision::Confirm { verified })
                    .await,
            )),
            Request::Personal(ipc::PersonalRequest::EnableChain { speaker }) => {
                Some(wrap(self.switch_chain(Some(speaker), verified).await))
            }
            Request::Personal(ipc::PersonalRequest::DisableChain) => {
                Some(wrap(self.switch_chain(None, verified).await))
            }
            Request::SetChair {
                session,
                committee,
                senator,
            } if *session == SessionSelector::default() && self.requires_appointed_reader() => {
                let Some(c) = committee else {
                    return Some(Reply::err(IpcError::bad_request(
                        "Specify the committee / 请指定委员会",
                    )));
                };
                if let Some(hub) = &self.hub {
                    return Some(
                        machines::USER_VERIFIED
                            .scope(verified, hub.call(request, false))
                            .await,
                    );
                }
                let Ok(_guard) =
                    tokio::time::timeout(Duration::from_secs(5), self.primary().chair_change(c))
                        .await
                else {
                    return Some(Reply::err(IpcError::new(
                        codes::SERVER,
                        "Waiting for a worker start, prompt or chair change. Retry shortly / 正在等待执行者启动、权限回复或主席变更，请稍后重试",
                    )));
                };
                Some(wrap(
                    self.primary()
                        .appoint_current(c, senator, ChairDecision::Person { verified })
                        .await,
                ))
            }
            _ => None,
        }
    }

    pub(super) async fn enable_chairs(
        &self,
        reviewed: &ipc::ChairReview,
        decision: ReviewDecision,
    ) -> Result<Vec<CommitteeId>, IpcError> {
        let shared = self.primary();
        if self.hub.is_some() {
            return Err(IpcError::bad_request(
                "Enable on the control plane / 请在控制面启用",
            ));
        }
        let _rollout = shared.chair_rollout.lock().await;
        let desk = shared
            .personal
            .as_ref()
            .ok_or_else(|| IpcError::bad_request("Local desk required / 需要本机议长台"))?;
        let current = self.chair_review().await?;
        let me = shared.verified_me().await?;
        let scope = scope(&me);
        if reviewed.pending && !current.pending {
            if current.enabled {
                return Ok(vec![]);
            }
            return Err(IpcError::bad_request(
                "No saved confirmation. Review again / 请重新确认清单",
            ));
        }
        if current.pending && current.enabled {
            shared.remember_reader(Reads::Appointed)?;
            return shared.resume_chair_rollout(&scope).await;
        }
        let speaker = |review: &ipc::ChairReview| review.office.as_ref().map(|o| o.speaker.clone());
        if !current.pending
            && speaker(reviewed).is_some_and(|before| Some(before) != speaker(&current))
        {
            return Err(IpcError::bad_request(
                "The Speaker changed. Review again / 议长已更换，请重新确认",
            ));
        }
        let mut committees = me.committees;
        committees.sort();
        if (!current.pending && current.chairs.iter().map(|c| &c.committee).ne(&committees))
            || current.joints != reviewed.joints
            || current.chairs.len() != reviewed.chairs.len()
            || current
                .chairs
                .iter()
                .zip(&reviewed.chairs)
                .any(|(now, shown)| {
                    now.committee != shown.committee
                        || (!current.pending
                            && (now.state() != shown.state()
                                || now.source != shown.source
                                || now.secretaries != shown.secretaries))
                })
        {
            return Err(IpcError::bad_request(
                "Chair list changed. Review again / 主席清单有变，请重新确认",
            ));
        }
        let saved = shared.store.chair_rollout(&scope).map_err(internal)?;
        let changes = match (saved, decision) {
            (Some(rows), _) => rows,
            (None, ReviewDecision::Resume) => {
                return Err(IpcError::bad_request(
                    "Saved plan no longer available / 原清单不存在",
                ));
            }
            (None, ReviewDecision::Confirm { verified }) => current
                .chairs
                .iter()
                .filter(|info| current.will_appoint(info))
                .filter_map(|info| {
                    Some(AppointChair {
                        id: EventId::new(),
                        committee: info.committee.clone(),
                        senator: info.chair.clone()?,
                        acted_by: None,
                        unverified: !verified,
                        expected: Some(info.state()),
                    })
                })
                .collect(),
        };
        // Close admission before inspecting registered readers. On cancellation
        // during persistence keep admission closed until restart.
        let gate = &shared.machines.require_appointed;
        if gate.swap(true, Ordering::SeqCst) && !current.pending {
            return Err(IpcError::bad_request("Already enabled / 已启用"));
        }
        if let Err(e) = shared.personal_readers_ready(Reads::Appointed) {
            gate.store(false, Ordering::SeqCst);
            return Err(e);
        }
        if let Err(e) = shared.store.save_chair_rollout(&scope, &changes) {
            gate.store(false, Ordering::SeqCst);
            return Err(internal(e));
        }
        // Also reconcile an unknown result in the running daemon. The
        // reconciler waits for this operation to release the rollout lock.
        shared.retry_chairs.notify_one();
        if let Err(e) = desk.enable_appointed_authority().await
            && !shared.verified_me().await.map_err(|_|IpcError::new(codes::SERVER,"Chair authority unknown. Run desk chairs again / 主席权限未知，请重试 desk chairs"))?.appointed_authority
        {
            shared
                .store
                .finish_chair_rollout(&scope)
                .map_err(internal)?;
            gate.store(false, Ordering::SeqCst);
            return Err(IpcError::bad_request(e.to_string()));
        }
        shared.remember_reader(Reads::Appointed)?;
        shared.resume_chair_rollout(&scope).await
    }

    /// Switch the command chain, which the person confirmed: on if they saw
    /// `speaker` as the Speaker, else off.
    async fn switch_chain(
        &self,
        speaker: Option<&senate_core::SenatorId>,
        verified: bool,
    ) -> Result<(), IpcError> {
        let shared = self.primary();
        let desk = shared.personal.as_ref().filter(|_| self.hub.is_none());
        let desk = desk.ok_or_else(|| {
            IpcError::bad_request(
                "Switch the command chain on the control plane / 请在控制面开关命令链",
            )
        })?;
        let _rollout = shared.chair_rollout.lock().await;
        let on = speaker.is_some();
        let gate = &shared.machines.require_chain;
        let was = gate.load(Ordering::SeqCst);
        if let Some(speaker) = speaker {
            let current = self.chair_review().await?;
            if !current.enabled || current.pending {
                return Err(IpcError::bad_request(ipc::CHAIN_NEEDS_CHAIRS));
            }
            if current.office.is_none_or(|now| now.speaker != *speaker) {
                return Err(IpcError::bad_request(
                    "The Speaker changed. Review again / 议长已更换，请重新确认",
                ));
            }
            // Close admission before inspecting who is connected, as above.
            gate.store(true, Ordering::SeqCst);
            if let Err(error) = shared.personal_readers_ready(Reads::Chain) {
                gate.store(was, Ordering::SeqCst);
                return Err(error);
            }
        } else if shared.verified_me().await?.command_chain {
            // What was written while it was on stays in the log.
            shared.remember_reader(Reads::Chain)?;
        }
        if let Err(error) = desk.set_command_chain(on).await {
            // The switch may have been stored all the same.
            let now = shared.verified_me().await.map_err(|_| {
                IpcError::new(
                    codes::SERVER,
                    "Unknown whether the command chain is on. Run senate desk chain again / 命令链状态未知，请重新运行 senate desk chain",
                )
            })?;
            if now.command_chain != on {
                gate.store(was, Ordering::SeqCst);
                return Err(IpcError::bad_request(error.to_string()));
            }
        }
        tracing::info!(on, verified, "the person switched the command chain");
        // No event tells of it, and each machine has to act on it at once.
        shared.refresh_me().await;
        for node in self.machines.online_names() {
            let machines = self.machines.clone();
            tokio::spawn(async move {
                // To say its status, a node asks the server for `/v1/me`.
                let wait = Duration::from_secs(10);
                let status = machines.call_node(&node, Request::Status, (false, false), wait);
                if let Err(error) = status.await {
                    tracing::warn!(%node, %error, "a compute node may not know yet that the command chain was switched");
                }
            });
        }
        if on {
            shared.remember_reader(Reads::Chain)?;
        }
        Ok(())
    }
}

impl Shared {
    fn remember_reader(&self, what: Reads) -> Result<(), IpcError> {
        self.store.remember_reader(what).map_err(internal)
    }

    pub(super) async fn recover_chair_rollout(&self, me: &Me) -> Result<(), IpcError> {
        if me.appointed_authority {
            self.remember_reader(Reads::Appointed)?;
        } else if self.store.reader_state().map_err(internal)?.0 < Reads::Appointed {
            self.machines
                .require_appointed
                .store(false, Ordering::SeqCst);
        }
        if me.appointed_authority && self.personal.is_some() {
            for committee in self.resume_chair_rollout(&scope(me)).await? {
                tracing::warn!(%committee,"Skipped changed or refused chair / 已跳过变更或被拒绝的主席");
            }
        }
        Ok(())
    }

    async fn resume_chair_rollout(&self, scope: &str) -> Result<Vec<CommitteeId>, IpcError> {
        let mut skipped = vec![];
        let Some(changes) = self.store.chair_rollout(scope).map_err(internal)? else {
            return Ok(skipped);
        };
        for change in changes {
            let c = change.committee.clone();
            let _guard = self.chair_change(&c).await;
            let now = self.verified_chair_info(&c).await?;
            if now.appointments.iter().any(|a| a.id == change.id) {
                continue;
            }
            if !rollout_matches(&now, &change) {
                skipped.push(c);
                continue;
            }
            let id = change.id.clone();
            if let Err(error) = self.submit_appointment(change).await {
                // A lost reply can follow a successful commit. Keep the
                // durable plan if the read fails, so restart can reconcile.
                let after = self.verified_chair_info(&c).await?;
                if !after.appointments.iter().any(|a| a.id == id) {
                    if matches!(error.code.as_str(), codes::INTERNAL | codes::SERVER) {
                        return Err(error);
                    }
                    skipped.push(c);
                }
            }
        }
        self.store.finish_chair_rollout(scope).map_err(internal)?;
        Ok(skipped)
    }
}

impl Shared {
    pub(crate) async fn chair_change(
        &self,
        committee: &CommitteeId,
    ) -> tokio::sync::OwnedMutexGuard<()> {
        self.chair_changes.enter(committee).await
    }

    pub(super) async fn appoint_current(
        &self,
        c: &CommitteeId,
        senator: &SenatorName,
        decision: ChairDecision,
    ) -> Result<api::ChairInfo, IpcError> {
        let expected = self.verified_chair_info(c).await?.state();
        Ok(self
            .appoint_confirmed(EventId::new(), c, senator, expected, decision)
            .await?
            .chair)
    }

    /// Caller holds chair_change and has verified the deciding person or session.
    pub(crate) async fn appoint_confirmed(
        &self,
        id: EventId,
        committee: &CommitteeId,
        senator: &SenatorName,
        expected: senate_core::ChairState,
        decision: ChairDecision,
    ) -> Result<AppointedChair, IpcError> {
        let (acted_by, unverified) = match decision {
            ChairDecision::Person { verified } => (None, !verified),
            ChairDecision::Session(actor) => (Some(actor), false),
        };
        self.submit_appointment(AppointChair {
            id,
            committee: committee.clone(),
            senator: senator.clone(),
            expected: Some(expected),
            acted_by,
            unverified,
        })
        .await
    }

    // Also accepts the exact decision persisted before rollout, never a
    // presence value reconstructed from the current machine settings.
    pub(super) async fn submit_appointment(
        &self,
        change: AppointChair,
    ) -> Result<AppointedChair, IpcError> {
        let desk = self
            .personal
            .as_ref()
            .ok_or_else(|| IpcError::bad_request("Local desk required / 需要本机议长台"))?;
        let result = desk.appoint_chair(change).await.map_err(|e| match e {
            senate_core::personal::PersonalError::Appointment { code, message } => {
                IpcError::new(&code, message)
            }
            senate_core::personal::PersonalError::Unknown(message) => {
                IpcError::new(codes::SERVER, message)
            }
            other => IpcError::bad_request(other.to_string()),
        })?;
        self.note_chair(&result.chair);
        Ok(result)
    }
}

impl Shared {
    /// Whether everyone who reads this log can read what the person is about to
    /// `switch` on.
    pub(crate) fn personal_readers_ready(&self, switch: Reads) -> Result<(), IpcError> {
        let l = self.locale;
        let what = match switch {
            Reads::Chain => l.pick("命令链仍然关闭", "The command chain stays off"),
            _ => l.pick("主席权限仍然关闭", "Chair authority stays off"),
        };
        let refused = |reason: &str, fix: &str| {
            let message = l.pick(
                format!("{what}：{reason}。{fix}"),
                format!("{what}: {reason}. {fix}"),
            );
            IpcError::new(codes::BAD_REQUEST, message)
        };
        let blocked = |reason: &str| {
            refused(
                reason,
                l.pick(
                    "请去掉这条读取日志的途径，再运行本命令。",
                    "Remove this access to the log, then run the command again.",
                ),
            )
        };
        let unpaired = |reason: &str| {
            refused(
                reason,
                l.pick(
                    "请升级并连接该应用或机器。若是不再使用的配对，用 senate setup remote devices 查出完整 ID，运行 senate setup remote revoke <ID>，再运行它给出的 sudo 命令。然后重新运行本命令。",
                    "Update and connect that app or machine. If you no longer use a pairing, find its full ID with senate setup remote devices, run senate setup remote revoke <ID>, then run the sudo command it prints. Then run this command again.",
                ),
            )
        };
        let needs = self.machines.needs();
        if lock(&self.machines.old_clients)
            .keys()
            .any(|reads| *reads < needs)
        {
            return Err(refused(
                needs.missing(),
                l.pick(
                    "请关闭旧版 Senate 客户端，再运行本命令。",
                    "Close older Senate clients, then run the command again.",
                ),
            ));
        }
        if !self.config.token.is_empty() {
            return Err(blocked(
                l.pick("配置了 bearer token", "configured bearer token"),
            ));
        }
        let desk = self.personal.as_ref().ok_or_else(|| {
            refused(
                l.pick("本机不是控制面", "no local control plane"),
                l.pick(
                    "请在运行这个 Senate 的机器上执行。",
                    "Run the command on the machine that hosts this Senate.",
                ),
            )
        })?;
        if let Some(reason) = desk.reader_blocker() {
            return Err(blocked(reason));
        }
        if self
            .observe
            .as_ref()
            .is_some_and(|registry| !registry.list().is_empty())
        {
            return Err(refused(
                l.pick("有生效的 Observe 授权", "active observer grants"),
                l.pick(
                    "用 senate senator observe token list 查看，用 senate senator observe token revoke <ID> 逐个撤销，再运行本命令。",
                    "List them with senate senator observe token list and remove each with senate senator observe token revoke <ID>. Then run this command again.",
                ),
            ));
        }
        // Not the uplink: a Senate above has no access to this log.
        if !lock(&self.children).is_empty() {
            return Err(blocked(l.pick("有下级 Senate", "child Senate")));
        }
        let people = lock(&self.senate);
        if !people
            .as_ref()
            .is_some_and(|(_, known)| known == &People::new([self.config.person.clone()]))
        {
            return Err(blocked(l.pick(
                "成员名单未核实，或有其他人",
                "unverified roster or other principals",
            )));
        }
        drop(people);
        if !self.config.a2a_secretaries.is_empty()
            || !self.config.managed.a2a_senators.is_empty()
            || !self.config.managed.acp_senators.is_empty()
            || !lock(&self.server_managed).is_empty()
        {
            return Err(blocked(
                l.pick("配置了 A2A 或 ACP 席位", "configured A2A or ACP seats"),
            ));
        }
        let (devices, mut problems) = match self.remote.get() {
            Some(service) => service
                .personal_devices(needs)
                .map_err(|reason| unpaired(&reason))?,
            None => {
                // Listener startup is asynchronous and it can be disabled
                // while the administrator still has paired devices on record.
                let profile = crate::remote::authority_for(&Paths::new(&self.home))
                    .and_then(|store| store.read())
                    .map_err(|_| {
                        blocked(l.pick("无法核实远程配对", "cannot verify remote pairings"))
                    })?;
                if !profile
                    .live_devices(chrono::Utc::now().timestamp())
                    .is_empty()
                {
                    return Err(unpaired(l.pick(
                        "有配对的设备，但远程监听没有运行",
                        "paired devices without an active listener",
                    )));
                }
                (Vec::new(), Vec::new())
            }
        };
        problems.extend(self.machines.check_personal_nodes(&devices));
        if problems.is_empty() {
            Ok(())
        } else {
            Err(unpaired(&problems.join("; ")))
        }
    }
}
