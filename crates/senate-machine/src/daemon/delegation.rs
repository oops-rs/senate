//! A chair's delegated child requests: the one place a parent is bound and
//! its grant checked before a child is filed or a worker started for one.
//!
//! The server's writer decides whether a child gets a slot; it refuses
//! every lapse with one sentence. This side reads the parent thread (the
//! public log) and the server's permit for the parent's grant, so the chair
//! is told which lapse it is, and checks it again at every point of action:
//! a check, a filing, a retry, a filing after a restart. Nothing here grants
//! anything, and a parent is never inferred from recency, a sole open
//! thread or a displayed link.

use super::*;
use crate::ipc::{
    AwaitingReason, CandidateStanding, DelegationDenial, DelegationOutcome, DelegationStanding,
    DenialReason, ParentCandidate,
};
use chrono::{DateTime, Utc};
use senate_core::{DelegationBudget, ExecutionAuthMode, ExecutionAuthPayload};

/// How many open roots a refusal for want of a parent lists.
const MAX_CANDIDATES: usize = 12;

/// What the log says of a parent, before the server's permit is asked.
#[derive(Debug, Clone, PartialEq)]
pub(super) enum Assessment {
    /// A recorded grant with a budget, not revoked, closed or expired.
    Active {
        grant: Event,
        budget: DelegationBudget,
        used: u8,
    },
    Denied(Lapse),
}

/// Why a parent cannot be delegated under, as the log shows it.
#[derive(Debug, Clone, PartialEq)]
pub(super) enum Lapse {
    /// `parent` is a reply; its root is `root`.
    NotRoot {
        root: Seq,
    },
    /// Not a request addressed to this chair alone.
    NotYours,
    /// No decision recorded yet.
    NoGrant,
    /// Approved without a budget: an ordinary approval.
    Ordinary,
    Refused,
    Closed,
    Revoked {
        grant: Event,
    },
    Expired {
        grant: Event,
        at: DateTime<Utc>,
    },
    Exhausted {
        grant: Event,
        limit: u8,
    },
    /// The chair named is not the committee's chair now.
    NotChair,
    /// The server issues no permit for the grant now.
    NoPermit {
        grant: Event,
    },
    /// The server refused this worker under an active grant.
    Worker,
    WorkerNotLocal,
    /// The server refused for a reason the log does not show.
    Server {
        message: String,
    },
}

impl Lapse {
    pub(super) fn reason(&self) -> DenialReason {
        match self {
            Self::NoGrant | Self::Ordinary => DenialReason::Missing,
            Self::Revoked { .. } => DenialReason::Revoked,
            Self::Expired { .. } => DenialReason::Expired,
            Self::Exhausted { .. } => DenialReason::Exhausted,
            Self::NotRoot { .. }
            | Self::NotYours
            | Self::Refused
            | Self::Closed
            | Self::NotChair
            | Self::NoPermit { .. }
            | Self::Worker
            | Self::WorkerNotLocal
            | Self::Server { .. } => DenialReason::OutOfScope,
        }
    }

    /// The parent's recorded grant, when there is one.
    fn grant(&self) -> Option<&Event> {
        match self {
            Self::Revoked { grant }
            | Self::Expired { grant, .. }
            | Self::Exhausted { grant, .. }
            | Self::NoPermit { grant } => Some(grant),
            _ => None,
        }
    }

    fn words(&self, parent: Seq, locale: Locale) -> String {
        match self {
            Self::NotRoot { root } => locale.pick(
                format!("#{parent} 是 #{root} 里的回复；父请求必须是线程根"),
                format!("#{parent} is a reply in #{root}; a parent must be a thread root"),
            ),
            Self::NotYours => locale.pick(
                format!("#{parent} 不是只发给你的请求"),
                format!("#{parent} is not a request addressed to you alone"),
            ),
            Self::NoGrant => locale.pick(
                format!("#{parent} 还没有记录在案的委派授权"),
                format!("#{parent} has no recorded delegation grant"),
            ),
            Self::Ordinary => locale.pick(
                format!(
                    "#{parent} 是普通批准，没有委派额度：每个 worker 的请求都要单独批准"
                ),
                format!(
                    "#{parent} was approved without a delegation budget: each worker's request needs its own approval"
                ),
            ),
            Self::Refused => locale.pick(
                format!("#{parent} 已被拒绝执行"),
                format!("#{parent} was refused"),
            ),
            Self::Closed => locale.pick(
                format!("#{parent} 已归档、被接管或挂起"),
                format!("#{parent} is archived, taken over or held"),
            ),
            Self::Revoked { grant } => locale.pick(
                format!("#{parent} 的委派（授权 #{}）已被撤回", grant.seq),
                format!("#{parent}'s delegation (grant #{}) was revoked", grant.seq),
            ),
            Self::Expired { at, .. } => locale.pick(
                format!("#{parent} 的委派已于 {at} 过期"),
                format!("#{parent}'s delegation expired at {at}"),
            ),
            Self::Exhausted { limit, .. } => locale.pick(
                format!("#{parent} 的 {limit} 个委派名额都已用完"),
                format!("all {limit} delegation slots of #{parent} are used"),
            ),
            Self::NotChair => locale
                .pick(
                    "你现在不是这个委员会的主席",
                    "you do not chair this committee now",
                )
                .to_owned(),
            Self::NoPermit { grant } => locale.pick(
                format!(
                    "服务器现在不为 #{parent} 的授权 #{} 签发许可（主席或归属变了、委员会已归档或对此人不可见）",
                    grant.seq
                ),
                format!(
                    "the server issues no permit for #{parent}'s grant #{} now (the chair or an owner changed, or the committee is archived or hidden from the person)",
                    grant.seq
                ),
            ),
            Self::Server { message } => locale.pick(
                format!("服务器拒绝了 #{parent} 下的这个子请求：{message}"),
                format!("the server refused this child under #{parent}: {message}"),
            ),
            Self::WorkerNotLocal => locale.pick(
                format!("个人授权 #{parent} 只能委派给本机托管且在线或可唤醒的 worker"),
                format!("personal grant #{parent} requires a worker hosted by this daemon, live or wakeable"),
            ),
            Self::Worker => locale.pick(
                format!(
                    "服务器在 #{parent} 下拒绝了这个 worker：它不是同一个人的 agent、已离席、就是主席本人，或身兼秘书或议长席职务"
                ),
                format!(
                    "the server refused this worker under #{parent}: it is not the same person's agent, is unseated, is the chair itself, or holds a secretary or desk role"
                ),
            ),
        }
    }
}

/// Whether `e` ends a grant the way the server's `Mandate::active` reads
/// it: a refusal, or an archive, takeover or hold after the grant by the
/// Speaker, the owner or the chair.
fn ends(e: &Event, grant: &Event, owner: &Name, chair: &SenatorName) -> bool {
    e.meta.contains_key(meta::EXECUTION_REFUSED)
        || ((matches!(e.from, Address::Speaker)
            || e.from == Address::senior(owner)
            || e.from == Address::senator(chair))
            && StatusPayload::of(e).is_some_and(|s| {
                s.state == StatusState::Archived
                    || s.takeover.is_some()
                    || (e.seq > grant.seq && s.state == StatusState::Suspended)
            }))
}

/// The decision a parent's delegation stands on: the person's follow-up
/// authorization, or a personal secretary's root, which carries its own.
/// Read the way the server's `Mandate::read` does.
pub(super) fn decision(history: &[Event]) -> Option<(&Event, ExecutionAuthPayload)> {
    let root = history.first()?;
    if let Some(auth) = ExecutionAuthPayload::of(root)
        && let ExecutionAuthMode::PersonalSecretary { secretary, .. } = &auth.mode
    {
        return (root.from == Address::senator(secretary) && auth.target_event_id.is_none())
            .then_some((root, auth));
    }
    history
        .iter()
        .find_map(|e| ExecutionAuthPayload::grant_of(e).map(|auth| (e, auth)))
}

fn budget_of(grant: &Event) -> Option<DelegationBudget> {
    serde_json::from_value(grant.meta.get(meta::DELEGATION_BUDGET)?.clone()).ok()
}

/// The parent's standing from its own thread, `history` root first.
pub(super) fn assess(
    chair: &SenatorName,
    parent: Seq,
    history: &[Event],
    now: DateTime<Utc>,
) -> Assessment {
    let Some(root) = history.first() else {
        return Assessment::Denied(Lapse::NotYours);
    };
    if root.seq != parent {
        return Assessment::Denied(Lapse::NotRoot { root: root.seq });
    }
    if root.thread.is_some() || root.kind != Kind::Request || root.to != [Address::senator(chair)] {
        return Assessment::Denied(Lapse::NotYours);
    }
    let Some((grant, auth)) = decision(history) else {
        if history
            .iter()
            .any(|e| e.meta.contains_key(meta::EXECUTION_REFUSED))
        {
            return Assessment::Denied(Lapse::Refused);
        }
        let closed = history.iter().any(|e| {
            StatusPayload::of(e)
                .is_some_and(|s| s.state == StatusState::Archived || s.takeover.is_some())
        });
        return Assessment::Denied(if closed {
            Lapse::Closed
        } else {
            Lapse::NoGrant
        });
    };
    let personal = grant.id == root.id;
    if !personal
        && (auth.mode != ExecutionAuthMode::Direct
            || auth.target_event_id.as_ref() != Some(&root.id))
    {
        return Assessment::Denied(Lapse::Ordinary);
    }
    let Some(budget) = budget_of(grant) else {
        return Assessment::Denied(Lapse::Ordinary);
    };
    let grant_id = serde_json::json!(grant.id);
    if history
        .iter()
        .any(|e| e.meta.get(meta::DELEGATION_REVOKED) == Some(&grant_id))
    {
        return Assessment::Denied(Lapse::Revoked {
            grant: grant.clone(),
        });
    }
    if history
        .iter()
        .any(|e| ends(e, grant, &auth.authorized_by, chair))
    {
        return Assessment::Denied(
            if history
                .iter()
                .any(|e| e.meta.contains_key(meta::EXECUTION_REFUSED))
            {
                Lapse::Refused
            } else {
                Lapse::Closed
            },
        );
    }
    // A personal root is executable without a single child.
    if personal && budget.limit == 0 && now < budget.expires_at {
        return Assessment::Denied(Lapse::Ordinary);
    }
    if budget.limit == 0 || grant.ts >= budget.expires_at || now >= budget.expires_at {
        return Assessment::Denied(Lapse::Expired {
            grant: grant.clone(),
            at: budget.expires_at,
        });
    }
    let used = used_slots(history, grant);
    if used >= budget.limit {
        return Assessment::Denied(Lapse::Exhausted {
            grant: grant.clone(),
            limit: budget.limit,
        });
    }
    Assessment::Active {
        grant: grant.clone(),
        budget,
        used,
    }
}

/// Slots of `grant` taken, from the writer's usage notes in the parent.
fn used_slots(history: &[Event], grant: &Event) -> u8 {
    let slots: BTreeSet<u8> = history
        .iter()
        .filter_map(|e| e.meta.get(meta::DELEGATION_USAGE))
        .filter_map(|v| serde_json::from_value::<senate_core::DelegationUsage>(v.clone()).ok())
        .filter(|u| u.grant_id == grant.id)
        .filter_map(|u| u.slot)
        .collect();
    u8::try_from(slots.len()).unwrap_or(u8::MAX)
}

/// What the writer stored of a delegated child: the envelope it issued,
/// else the display link it left on one that waits for a person. `history`
/// is the parent's thread, for the slot count at submission.
pub(super) fn outcome(child: &Event, history: &[Event]) -> Option<DelegationOutcome> {
    if let Some(ExecutionAuthPayload {
        mode: ExecutionAuthMode::Delegated { parent, slot, .. },
        ..
    }) = ExecutionAuthPayload::of(child)
    {
        let link = child
            .meta
            .get(meta::DELEGATION)
            .and_then(|v| serde_json::from_value::<senate_core::Delegation>(v.clone()).ok());
        let budget = decision(history).and_then(|(grant, _)| budget_of(grant));
        let limit = budget.map(|b| b.limit);
        return Some(DelegationOutcome::Assigned {
            parent,
            slot,
            limit,
            remaining: limit.map(|l| l.saturating_sub(slot.saturating_add(1))),
            expires_at: link
                .map(|l| l.expires_at)
                .or(budget.map(|b| b.expires_at))
                .unwrap_or_default(),
        });
    }
    let link = serde_json::from_value::<senate_core::Delegation>(
        child.meta.get(meta::DELEGATION)?.clone(),
    )
    .ok()?;
    let usage = history
        .iter()
        .filter_map(|e| e.meta.get(meta::DELEGATION_USAGE))
        .filter_map(|v| serde_json::from_value::<senate_core::DelegationUsage>(v.clone()).ok())
        .find(|u| u.child == child.seq);
    let reason = match usage {
        Some(u) if u.remaining == 0 => AwaitingReason::Exhausted,
        Some(_) => AwaitingReason::SeparateApproval,
        None => AwaitingReason::Other,
    };
    Some(DelegationOutcome::AwaitingApproval {
        parent: link.parent,
        reason,
    })
}

impl Shared {
    fn hosted_here(&self, committee: &CommitteeId, agent: &SenatorName) -> Result<bool, IpcError> {
        if let Some(paused) = self.store.paused(agent).map_err(internal)? {
            return Ok(&paused.committee == committee
                && paused.phase == Some(crate::ipc::Hibernation::Hibernated)
                && paused.sleep_host.is_some()
                && paused.is_message_wakeable(self.config.hibernation.wake_on_message));
        }
        let paths = Paths::new(&self.home);
        for (session, host) in self.store.hosted_sessions().map_err(internal)? {
            if &session.agent == agent
                && session.committee() == Some(committee)
                && session.is_live()
                && crate::host::running(&paths, &host).map_err(IpcError::internal)?
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    pub(super) fn personal_chair_is_local(
        &self,
        committee: &CommitteeId,
        chair: &SenatorName,
    ) -> Result<(), IpcError> {
        if self.hosted_here(committee, chair)? {
            return Ok(());
        }
        Err(IpcError::bad_request(self.locale.pick(
            format!("个人授权要求主席 {chair} 由本机托管且在线或可唤醒"),
            format!(
                "personal dispatch requires chair {chair} hosted by this daemon, live or wakeable"
            ),
        )))
    }

    async fn check_personal_hosts(
        &self,
        committee: &CommitteeId,
        chair: &SenatorName,
        parent: Seq,
        grant: Seq,
        operation: &api::ThreadOperation,
    ) -> Result<(), IpcError> {
        // decision() accepts only the personal root itself or a separate
        // Direct note. Use the already verified decision, never caller metadata.
        if grant == parent
            && let api::ThreadOperation::Delegate { worker, .. } = operation
        {
            if !self.hosted_here(committee, worker)? {
                return Err(self
                    .denial(committee, parent, &Lapse::WorkerNotLocal, None)
                    .await);
            }
            self.personal_chair_is_local(committee, chair)?;
        }
        Ok(())
    }

    /// [`Request::DelegationCheck`].
    pub(super) async fn on_delegation_check(
        &self,
        selector: &SessionSelector,
        committee: CommitteeId,
        parent: Option<Seq>,
    ) -> Result<DelegationStanding, IpcError> {
        let chair = self.delegating_chair(selector, &committee)?;
        match parent {
            Some(parent) => self.delegation_standing(&committee, &chair, parent).await,
            None => Err(self.parent_required(&committee, &chair).await),
        }
    }

    /// The agent of a session bound to `committee`: only it may delegate
    /// there, and the server checks that it chairs.
    pub(super) fn delegating_chair(
        &self,
        selector: &SessionSelector,
        committee: &CommitteeId,
    ) -> Result<SenatorName, IpcError> {
        if selector == &SessionSelector::default() {
            return Err(IpcError::bad_request(
                "delegation is a chair session's: a person authorizes the parent instead",
            ));
        }
        let session = self.resolve(selector)?;
        if &self.bound(&session)? != committee {
            return Err(IpcError::bad_request(
                "delegate under a root in your bound committee",
            ));
        }
        Ok(session.agent)
    }

    /// Whether `chair` may delegate under `parent` now: the parent's own
    /// thread, the committee's chair and the server's permit for the
    /// grant, read fresh at this point of action.
    pub(super) async fn delegation_standing(
        &self,
        committee: &CommitteeId,
        chair: &SenatorName,
        parent: Seq,
    ) -> Result<DelegationStanding, IpcError> {
        match self.parent_standing(committee, chair, parent).await? {
            Ok(standing) => Ok(standing),
            Err(lapse) => Err(self.denial(committee, parent, &lapse, None).await),
        }
    }

    pub(super) async fn parent_standing(
        &self,
        committee: &CommitteeId,
        chair: &SenatorName,
        parent: Seq,
    ) -> Result<Result<DelegationStanding, Lapse>, IpcError> {
        let root = self.task_root(committee, parent).await?;
        if root.seq != parent {
            return Ok(Err(Lapse::NotRoot { root: root.seq }));
        }
        let (_, history) = self.thread_events(committee, root).await?;
        let (grant, budget, used) = match assess(chair, parent, &history, Utc::now()) {
            Assessment::Active {
                grant,
                budget,
                used,
            } => (grant, budget, used),
            Assessment::Denied(lapse) => return Ok(Err(lapse)),
        };
        let now = self.api.chair(committee).await.map_err(server_error)?;
        if now.chair.as_ref() != Some(chair) {
            return Ok(Err(Lapse::NotChair));
        }
        let permit = self
            .api
            .delegation(committee, grant.seq)
            .await
            .map_err(server_error)?;
        if !permit.is_some_and(|p| &p.seat == chair && p.grant_id == grant.id) {
            return Ok(Err(Lapse::NoPermit { grant }));
        }
        Ok(Ok(DelegationStanding {
            committee: committee.clone(),
            parent,
            grant: grant.seq,
            limit: budget.limit,
            used,
            remaining: budget.limit - used,
            expires_at: budget.expires_at,
        }))
    }

    /// The refusal for `lapse`, with what can be done about it.
    pub(super) async fn denial(
        &self,
        committee: &CommitteeId,
        parent: Seq,
        lapse: &Lapse,
        prior: Option<Seq>,
    ) -> IpcError {
        let l = self.locale;
        let offer = match lapse {
            Lapse::NoGrant => self.offer(committee, parent).await,
            _ => None,
        };
        let mut message = lapse.words(parent, l);
        if let Some(prior) = prior {
            message += &l.pick(
                format!("；这次重试的原请求 #{prior} 已不再有授权"),
                format!("; the earlier attempt with this id filed #{prior}, which no longer carries authority"),
            );
        }
        message += &match (lapse, &offer) {
            (Lapse::NoGrant, Some(offer)) => l.pick(
                format!(
                    "。什么都没提交。请你的人运行 `{offer}` 给它一个有上限的委派，等授权记录在案后再用同样的参数重试。"
                ),
                format!(
                    ". Nothing was filed. Have your person run `{offer}` to give it a bounded delegation, and retry with the same arguments once that grant is recorded."
                ),
            ),
            (Lapse::NoGrant | Lapse::Ordinary, _) => self_request_hint(l),
            (Lapse::Exhausted { .. }, _) => l
                .pick(
                    "。什么都没提交。要再派一个，用 ask(request=true) 不带 delegation 另开请求，等你的人单独批准。",
                    ". Nothing was filed. For one more worker, ask(request=true) without delegation and let your person approve it separately.",
                )
                .to_owned(),
            _ => l
                .pick("。什么都没提交。", ". Nothing was filed.")
                .to_owned(),
        };
        IpcError::delegation_denied(
            message,
            DelegationDenial {
                reason: lapse.reason(),
                parent: Some(parent),
                offer,
                prior,
                candidates: Vec::new(),
            },
        )
    }

    /// The person's command that gives `parent` a bounded delegation, when
    /// the server would offer one for it ([`senate_core::api::delegation_preview_path`]).
    async fn offer(&self, committee: &CommitteeId, parent: Seq) -> Option<String> {
        let preview = self.api.delegation_preview(committee, parent).await.ok()?;
        preview
            .budget
            .map(|_| format!("senate thread authorize {parent} --committee {committee}"))
    }

    /// No parent named: refuse, listing the open requests to this chair
    /// and what each would take. A single candidate is listed too.
    async fn parent_required(&self, committee: &CommitteeId, chair: &SenatorName) -> IpcError {
        let l = self.locale;
        let mut candidates = Vec::new();
        if let Ok(page) = self.api.threads(committee, Some(chair)).await {
            let mut roots: Vec<_> = page
                .threads
                .into_iter()
                .filter(|t| {
                    t.kind == Kind::Request
                        && t.to == [Address::senator(chair)]
                        && t.state != StatusState::Archived
                })
                .collect();
            roots.sort_by_key(|t| std::cmp::Reverse(t.root));
            for t in roots.into_iter().take(MAX_CANDIDATES) {
                let standing = match self.parent_standing(committee, chair, t.root).await {
                    Ok(Ok(s)) => CandidateStanding::Delegable {
                        remaining: s.remaining,
                    },
                    Ok(Err(Lapse::NoGrant)) => match self.offer(committee, t.root).await {
                        Some(offer) => CandidateStanding::Offerable { offer },
                        None => CandidateStanding::NotDelegable {
                            why: DenialReason::Missing,
                        },
                    },
                    Ok(Err(lapse)) => CandidateStanding::NotDelegable {
                        why: lapse.reason(),
                    },
                    Err(_) => continue,
                };
                candidates.push(ParentCandidate {
                    parent: t.root,
                    title: t.title,
                    standing,
                });
            }
        }
        let mut message = l
            .pick(
                "委派需要明确的 `parent`：不会按最近、唯一或显示的线程推断。",
                "Delegation needs an explicit `parent`: none is inferred from recency, a sole open thread or a displayed link.",
            )
            .to_owned();
        if candidates.is_empty() {
            message += &self_request_hint(l);
        } else {
            message += l.pick(" 候选：", " Candidates:");
            for c in &candidates {
                let what = match &c.standing {
                    CandidateStanding::Delegable { remaining } => l.pick(
                        format!("可委派，剩 {remaining}"),
                        format!("delegable, {remaining} left"),
                    ),
                    CandidateStanding::Offerable { offer } => l.pick(
                        format!("尚无授权，你的人可运行 `{offer}`"),
                        format!("no grant yet; your person can run `{offer}`"),
                    ),
                    CandidateStanding::NotDelegable { why } => l.pick(
                        format!("不可委派（{why:?}）"),
                        format!("not delegable ({why:?})"),
                    ),
                    CandidateStanding::Other => "?".to_owned(),
                };
                message += &format!(" #{} {:?} [{what}];", c.parent, c.title);
            }
        }
        IpcError::delegation_denied(
            message,
            DelegationDenial {
                reason: DenialReason::ParentRequired,
                parent: None,
                offer: None,
                prior: None,
                candidates,
            },
        )
    }

    /// The child an earlier attempt with `command` filed under `grant`, if
    /// any: a retry after a lost reply is reconciled, never filed twice.
    pub(super) async fn delegated_child(
        &self,
        committee: &CommitteeId,
        grant: &Event,
        command: &EventId,
    ) -> Result<Option<Event>, IpcError> {
        let mut after = grant.seq;
        loop {
            let page = match self.api.events(committee, after, Some(api::MAX_PAGE)).await {
                Ok(page) => page,
                Err(e) => return Err(self.page_error(e).await),
            };
            let Some(last) = page.events.iter().filter_map(client::seq_of).max() else {
                return Ok(None);
            };
            for value in page.events {
                let Decoded::Event(e) = client::decode_event(value) else {
                    continue;
                };
                let ours = &e.id == command
                    || matches!(
                        ExecutionAuthPayload::of(&e).map(|a| a.mode),
                        Some(ExecutionAuthMode::Delegated { command_id, grant_id, .. })
                            if &command_id == command && grant_id == grant.id
                    );
                if ours && e.thread.is_none() {
                    return Ok(Some(*e));
                }
            }
            after = last;
            if !page.has_more {
                return Ok(None);
            }
        }
    }

    /// File one delegated child under `parent` for `chair`, checked at this
    /// point of action. A retry with the same `id` returns the stored child.
    pub(super) async fn delegate(
        &self,
        committee: CommitteeId,
        chair: &SenatorName,
        parent: Seq,
        id: EventId,
        operation: api::ThreadOperation,
    ) -> Result<Posted, IpcError> {
        let grant = match self.parent_standing(&committee, chair, parent).await? {
            Ok(standing) => standing.grant,
            Err(lapse) => {
                // A retry after a lost reply: the slot the first attempt
                // took is its own, even once the budget is used up. Any
                // other lapse refuses, naming what the first one filed.
                let prior = match lapse.grant() {
                    Some(grant) => self.delegated_child(&committee, grant, &id).await?,
                    None => None,
                };
                if let Lapse::Exhausted { grant, .. } = &lapse
                    && prior.is_some()
                {
                    grant.seq
                } else {
                    return Err(self
                        .denial(&committee, parent, &lapse, prior.map(|p| p.seq))
                        .await);
                }
            }
        };
        self.check_personal_hosts(&committee, chair, parent, grant, &operation)
            .await?;
        let command =
            operation.append_command(committee.clone(), Address::senator(chair), parent, id);
        let stored = match self.append_raw(command).await? {
            Ok(r) => r,
            // The server said no after the check passed: nothing was
            // filed. Say why, as the log shows it now.
            Err(e) if e.definitive_rejection() => {
                let lapse = match self.parent_standing(&committee, chair, parent).await {
                    Ok(Ok(_)) if e.status() == Some(403) => Lapse::Worker,
                    Ok(Err(lapse)) => lapse,
                    Ok(Ok(_)) | Err(_) => Lapse::Server {
                        message: e.to_string(),
                    },
                };
                return Err(self.denial(&committee, parent, &lapse, None).await);
            }
            // It may be stored: the caller retries with the same id.
            Err(e) => return Err(server_error(e)),
        };
        let child = stored.event.clone();
        let mut posted = self.posted(stored).await;
        // Filed: what is read next only adds the slot count, and never
        // turns a filing into an error.
        let history = match self.task_root(&committee, parent).await {
            Ok(root) => self
                .thread_events(&committee, root)
                .await
                .map(|(_, history)| history)
                .unwrap_or_default(),
            Err(_) => Vec::new(),
        };
        posted.delegation = outcome(&child, &history);
        Ok(posted)
    }
}

/// A chair with no request root: one self-request for the whole batch.
fn self_request_hint(l: Locale) -> String {
    l.pick(
        "。什么都没提交。任务只在终端里给出时，先用 ask(to=<你自己>, request=true) 为整批工作提交一个请求，请你的人授权它，再在它下面委派；不要每个 worker 各开一个请求。",
        ". Nothing was filed. If the task came only in your terminal, file one request to yourself for the whole batch with ask(to=<yourself>, request=true), have your person authorize it, then delegate under it; never one request per worker.",
    )
    .to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use senate_core::{Delegation, DelegationUsage};
    use serde_json::json;

    fn committee() -> CommitteeId {
        "refund-v2".parse().unwrap()
    }
    fn lead() -> SenatorName {
        "lead".parse().unwrap()
    }
    fn alice() -> Address {
        Address::senator(&"alice".parse().unwrap())
    }
    fn now() -> DateTime<Utc> {
        "2026-12-18T12:00:00Z".parse().unwrap()
    }

    /// A request from the person to the chair, and the person's decision
    /// on it with a budget of `limit` until `expires`.
    fn parent(limit: u8, expires: DateTime<Utc>) -> Vec<Event> {
        let root = NewEvent::new(committee(), Kind::Request, alice(), "split the work")
            .to(Address::senator(&lead()))
            .into_event(Seq(10), now());
        let auth = ExecutionAuthPayload {
            authorized_by: "alice".parse().unwrap(),
            mode: ExecutionAuthMode::Direct,
            note: None,
            target_event_id: Some(root.id.clone()),
        };
        let grant = NewEvent::new(committee(), Kind::Note, alice(), "authorized")
            .in_thread(Seq(10))
            .to(Address::senator(&lead()))
            .with_meta(meta::EXECUTION_AUTH, auth.value())
            .with_meta(
                meta::DELEGATION_BUDGET,
                json!(DelegationBudget {
                    limit,
                    expires_at: expires
                }),
            )
            .into_event(Seq(11), now());
        vec![root, grant]
    }

    fn usage(history: &mut Vec<Event>, slot: Option<u8>, child: u64) {
        let grant = history[1].id.clone();
        let seq = Seq(history.last().unwrap().seq.0 + 1);
        history.push(
            NewEvent::new(committee(), Kind::Note, Address::Committee, "usage")
                .in_thread(Seq(10))
                .with_meta(
                    meta::DELEGATION_USAGE,
                    json!(DelegationUsage {
                        grant_id: grant,
                        child: Seq(child),
                        worker: "worker".parse().unwrap(),
                        slot,
                        used: slot.map_or(8, |s| s + 1),
                        remaining: slot.map_or(0, |s| 7 - s),
                    }),
                )
                .into_event(seq, now()),
        );
    }

    fn later() -> DateTime<Utc> {
        now() + chrono::Duration::hours(24)
    }

    #[test]
    fn an_unapproved_parent_is_missing_not_inferred() {
        let history = parent(8, later());
        assert_eq!(
            assess(&lead(), Seq(10), &history[..1], now()),
            Assessment::Denied(Lapse::NoGrant)
        );
        assert_eq!(Lapse::NoGrant.reason(), DenialReason::Missing);
    }

    #[test]
    fn a_recorded_grant_is_active_with_its_slots() {
        let mut history = parent(8, later());
        usage(&mut history, Some(0), 20);
        usage(&mut history, Some(1), 21);
        // A retried usage note for the same slot counts once.
        usage(&mut history, Some(1), 21);
        let Assessment::Active { budget, used, .. } = assess(&lead(), Seq(10), &history, now())
        else {
            panic!("active")
        };
        assert_eq!((budget.limit, used), (8, 2));
    }

    /// A personal secretary's root, which carries its own budget.
    fn personal(limit: u8, expires: DateTime<Utc>) -> Vec<Event> {
        let secretary: SenatorName = "codex-secretary".parse().unwrap();
        let auth = ExecutionAuthPayload {
            authorized_by: "alice".parse().unwrap(),
            mode: ExecutionAuthMode::PersonalSecretary {
                secretary: secretary.clone(),
                grant_id: EventId::new(),
                slot: 0,
            },
            note: None,
            target_event_id: None,
        };
        vec![
            NewEvent::new(
                committee(),
                Kind::Request,
                Address::senator(&secretary),
                "split the work",
            )
            .to(Address::senator(&lead()))
            .with_meta(meta::EXECUTION_AUTH, auth.value())
            .with_meta(
                meta::DELEGATION_BUDGET,
                json!(DelegationBudget {
                    limit,
                    expires_at: expires
                }),
            )
            .into_event(Seq(10), now()),
        ]
    }

    /// Git runs through a plain fork, whose child holds copies of every open
    /// lock until it execs. In its own process those are only this test's.
    #[test]
    fn personal_handoff_requires_a_readable_direct_origin_even_after_restart() {
        let name = std::thread::current().name().unwrap().to_owned();
        let run = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "--ignored", "--nocapture"])
            .arg(format!("{name}_child"))
            .output()
            .unwrap();
        let said = String::from_utf8_lossy(&run.stdout);
        assert!(
            run.status.success() && said.contains("1 passed"),
            "{said}{}",
            String::from_utf8_lossy(&run.stderr)
        );
    }

    #[tokio::test]
    #[ignore = "private child of personal_handoff_requires_a_readable_direct_origin_even_after_restart"]
    async fn personal_handoff_requires_a_readable_direct_origin_even_after_restart_child()
    -> anyhow::Result<()> {
        use crate::state::SessionUpsert;
        use std::process::Command;
        for case in [
            "ordinary",
            "direct",
            "root",
            "child",
            "unreadable",
            "changed",
        ] {
            let home = tempfile::tempdir()?;
            let repo = home.path().join("work");
            let bare = home.path().join("remote.git");
            std::fs::create_dir(&repo)?;
            let git = |args: &[&str]| {
                let output = Command::new("git")
                    .current_dir(&repo)
                    .args(args)
                    .output()
                    .unwrap();
                assert!(
                    output.status.success(),
                    "{args:?}: {}",
                    String::from_utf8_lossy(&output.stderr)
                );
                output.stdout
            };
            git(&["init", "--bare", "../remote.git"]);
            git(&["init", "-b", "topic"]);
            git(&["remote", "add", "origin", "../remote.git"]);
            git(&[
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=test@example.invalid",
                "commit",
                "--allow-empty",
                "-m",
                "fixture",
            ]);
            let actor = lead();
            let mut history = if matches!(case, "direct" | "changed") {
                parent(1, later())
            } else {
                personal(1, later())
            };
            let id = if case == "changed" {
                EventId::new()
            } else {
                history.last().unwrap().id.clone()
            };
            history.push(
                NewEvent::new(committee(), Kind::Status, alice(), "archived")
                    .in_thread(Seq(10))
                    .with_meta(meta::STATUS, json!({"state":"archived"}))
                    .into_event(Seq(12), now()),
            );
            if case == "unreadable" {
                history.clear();
            }
            let local: crate::client::LocalTransport = Arc::new(move |request| {
                let after = request
                    .url()
                    .query_pairs()
                    .find(|(k, _)| k == "after")
                    .and_then(|(_, s)| s.parse::<u64>().ok())
                    .unwrap_or(0);
                let events: Vec<_> = history.iter().filter(|e| e.seq.0 > after).collect();
                let body = if request.method() == reqwest::Method::POST {
                    let event: NewEvent =
                        serde_json::from_slice(request.body().unwrap().as_bytes().unwrap())
                            .unwrap();
                    json!({"event":event.into_event(Seq(13),now()),"duplicate":false})
                } else {
                    json!({"events":events,"has_more":false})
                };
                Box::pin(async move {
                    Ok(http::Response::builder()
                        .status(200)
                        .body(body.to_string())
                        .unwrap()
                        .into())
                })
            });
            let open = || {
                machines::tests::test_front_configured(
                    home.path(),
                    "studio",
                    Some(local.clone()),
                    |common, _| common.scope_fixture = true,
                )
            };
            let front = open().await;
            let shared = front.primary();
            shared.store.upsert_session(&SessionUpsert {
                session_id: "host".into(),
                cwd: repo.clone(),
                git_root: Some(repo.clone()),
                branch: Some("topic".into()),
                inferred_committee: None,
                socket: None,
                token: None,
                claude_pid: None,
                transcript_path: None,
                ancestor_pids: vec![],
                runtime: Runtime::Claude,
                agent: actor.clone(),
                agent_source: AgentSource::Session,
            })?;
            shared.store.join_session("host", &committee())?;
            if case != "ordinary" {
                shared
                    .store
                    .remember_handoff(&actor, &committee(), Seq(10), &id)?;
            }
            drop(front);
            let front = open().await;
            let shared = front.primary();
            assert!(!shared.config.personal_dispatch.enabled);
            let selector = SessionSelector {
                session_id: Some("host".into()),
                claude_pid: None,
            };
            let bound = shared.on_bound(&selector).await.unwrap();
            let allowed = matches!(case, "ordinary" | "direct");
            assert_eq!(bound.push_allowed, allowed, "{case}");
            assert_eq!(bound.cwd.is_some(), allowed);
            let result = crate::mcp::push_handoff(bound).await;
            assert_eq!(matches!(&result, Ok(Ok(_))), allowed, "{case}: {result:?}");
            assert_eq!(bare.join("refs/heads/topic").exists(), allowed);
            let files = senate_core::CheckpointFiles {
                progress: Some("test".into()),
                ..Default::default()
            };
            let checkpoint = shared
                .on_checkpoint(&selector, None, files.clone(), true, None)
                .await;
            assert_eq!(checkpoint.is_ok(), allowed, "{case}: {checkpoint:?}");
            assert_eq!(repo.join(".senate/PROGRESS.md").exists(), allowed);
            shared
                .on_checkpoint(&selector, None, files, false, None)
                .await
                .unwrap();
        }
        Ok(())
    }

    #[test]
    fn a_personal_root_is_its_own_grant_until_it_ends() {
        let assessed = |history: &[Event]| assess(&lead(), Seq(10), history, now());
        let root = personal(2, later());
        let mut history = root.clone();
        let Assessment::Active { grant, used, .. } = assessed(&history) else {
            panic!("active")
        };
        assert_eq!((&grant.id, used), (&root[0].id, 0));
        // Zero children is a complete authorization, not an expired one.
        assert_eq!(
            assessed(&personal(0, later())),
            Assessment::Denied(Lapse::Ordinary)
        );
        assert!(matches!(
            assessed(&personal(2, now())),
            Assessment::Denied(Lapse::Expired { .. })
        ));
        // Someone else's event with the secretary's envelope is no mandate.
        let mut forged = root.clone();
        forged[0].from = Address::senator(&"worker".parse().unwrap());
        assert_eq!(assessed(&forged), Assessment::Denied(Lapse::NoGrant));
        history.push(
            NewEvent::new(committee(), Kind::Note, alice(), "Delegation revoked.")
                .in_thread(Seq(10))
                .with_meta(meta::DELEGATION_REVOKED, json!(root[0].id))
                .into_event(Seq(11), now()),
        );
        assert_eq!(
            assessed(&history).clone(),
            Assessment::Denied(Lapse::Revoked {
                grant: root[0].clone()
            })
        );
    }

    #[test]
    fn each_lapse_has_its_own_reason() {
        let base = parent(8, later());
        let grant = base[1].clone();
        // Revoked.
        let mut revoked = base.clone();
        revoked.push(
            NewEvent::new(committee(), Kind::Note, alice(), "Delegation revoked.")
                .in_thread(Seq(10))
                .with_meta(meta::DELEGATION_REVOKED, json!(grant.id))
                .into_event(Seq(12), now()),
        );
        assert_eq!(
            assess(&lead(), Seq(10), &revoked, now()),
            Assessment::Denied(Lapse::Revoked {
                grant: grant.clone()
            })
        );
        // Expired.
        let expired = parent(8, now() - chrono::Duration::seconds(1));
        assert!(matches!(
            assess(&lead(), Seq(10), &expired, now()),
            Assessment::Denied(Lapse::Expired { .. })
        ));
        // Exhausted: every one of 8 slots is used.
        let mut full = base.clone();
        for slot in 0..8 {
            usage(&mut full, Some(slot), 20 + u64::from(slot));
        }
        let lapse = match assess(&lead(), Seq(10), &full, now()) {
            Assessment::Denied(lapse) => lapse,
            other => panic!("{other:?}"),
        };
        assert_eq!(lapse.reason(), DenialReason::Exhausted);
        // An ordinary approval, with no budget.
        let mut ordinary = base.clone();
        ordinary[1].meta.remove(meta::DELEGATION_BUDGET);
        assert_eq!(
            assess(&lead(), Seq(10), &ordinary, now()),
            Assessment::Denied(Lapse::Ordinary)
        );
        // Archived by the person after the grant.
        let mut closed = base.clone();
        closed.push(
            NewEvent::new(committee(), Kind::Status, alice(), "")
                .in_thread(Seq(10))
                .with_meta(
                    meta::STATUS,
                    StatusPayload::new(StatusState::Archived).value(),
                )
                .into_event(Seq(12), now()),
        );
        assert_eq!(
            assess(&lead(), Seq(10), &closed, now()),
            Assessment::Denied(Lapse::Closed)
        );
    }

    #[test]
    fn only_the_chairs_own_root_is_in_scope() {
        let history = parent(8, later());
        let other: SenatorName = "other".parse().unwrap();
        assert_eq!(
            assess(&other, Seq(10), &history, now()),
            Assessment::Denied(Lapse::NotYours)
        );
        assert_eq!(
            assess(&lead(), Seq(11), &history, now()),
            Assessment::Denied(Lapse::NotRoot { root: Seq(10) })
        );
        for lapse in [
            Lapse::NotYours,
            Lapse::NotChair,
            Lapse::Worker,
            Lapse::Refused,
        ] {
            assert_eq!(lapse.reason(), DenialReason::OutOfScope);
        }
    }

    fn child(meta_key: &str, value: serde_json::Value, seq: u64) -> Event {
        NewEvent::new(
            committee(),
            Kind::Request,
            Address::senator(&lead()),
            "brief",
        )
        .to(Address::senator(&"worker".parse().unwrap()))
        .with_meta(meta_key, value)
        .into_event(Seq(seq), now())
    }

    #[test]
    fn the_outcome_is_read_from_what_the_writer_stored() {
        let mut history = parent(8, later());
        let link = |slot| {
            json!(Delegation {
                parent: Seq(10),
                parent_id: EventId::new(),
                scope: String::new(),
                slot,
                expires_at: later(),
            })
        };
        // Assigned: the writer's envelope.
        let auth = ExecutionAuthPayload {
            authorized_by: "alice".parse().unwrap(),
            mode: ExecutionAuthMode::Delegated {
                parent: Seq(10),
                grant_id: history[1].id.clone(),
                command_id: EventId::new(),
                slot: 2,
                worker: "worker".parse().unwrap(),
            },
            note: None,
            target_event_id: None,
        };
        let mut assigned = child(meta::EXECUTION_AUTH, auth.value(), 30);
        assigned.meta.insert(meta::DELEGATION.into(), link(Some(2)));
        assert_eq!(
            outcome(&assigned, &history),
            Some(DelegationOutcome::Assigned {
                parent: Seq(10),
                slot: 2,
                limit: Some(8),
                remaining: Some(5),
                expires_at: later(),
            })
        );
        // Awaiting approval: the link with no slot, and the usage note.
        let waiting = child(meta::DELEGATION, link(None), 31);
        usage(&mut history, None, 31);
        assert_eq!(
            outcome(&waiting, &history),
            Some(DelegationOutcome::AwaitingApproval {
                parent: Seq(10),
                reason: AwaitingReason::Exhausted,
            })
        );
        // An ordinary request is no delegation outcome at all.
        let plain = NewEvent::new(committee(), Kind::Request, Address::senator(&lead()), "b")
            .into_event(Seq(32), now());
        assert_eq!(outcome(&plain, &history), None);
    }
}
