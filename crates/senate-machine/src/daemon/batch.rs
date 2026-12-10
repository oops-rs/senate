//! Batch dispatches at delivery ([`senate_core::batch_plan`]).
//!
//! The Speaker's grant is judged once, when the dispatch arrives; the
//! bridge may hand it over much later (the seat was busy, the daemon was
//! offline or restarted). So just before any hand-over, push or hook, a
//! dispatch is checked again against the plan's thread and the roster as
//! the server has them then ([`senate_core::delivery_check`]):
//!
//! - out of scope now (expired, revoked, a seat gone, the plan missing):
//!   cancelled, never handed over;
//! - the server cannot say: it waits and is checked again, never handed
//!   over unchecked;
//! - anything already ran or reported on it, or this bridge may have handed
//!   it over before (a crash or timeout mid-push, a re-offer): cancelled as
//!   *reconcile needed*. A dispatch is handed over at most once, so a runner
//!   never starts twice for one grant.

use super::*;
use senate_core::{BatchContextQuery, DeliveryCheck, ReconcileReason};

/// How soon a dispatch whose check the server could not answer is tried
/// again.
pub(super) const BATCH_RECHECK: Duration = Duration::from_secs(5);

/// The queue's reason for a dispatch the delivery-time check refused.
pub(super) const REVALIDATION_REFUSED: &str = "plan_revalidation_refused";
/// The queue's reason for a dispatch that may already have run.
pub(super) const RECONCILE_NEEDED: &str = "reconcile_needed";

/// What became of one dispatch at its delivery-time check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Recheck {
    /// In scope now and never handed over: deliver it.
    Deliver,
    /// Cancelled: refused or needing a person to reconcile.
    Cancelled(String),
    /// The server could not say: it waits.
    Unchecked,
}

impl Shared {
    /// Keep of `items` only what may be handed over now: every item that is
    /// no batch dispatch, and each dispatch that passes its delivery-time
    /// check. A dispatch refused or needing reconciling is cancelled; one
    /// the server could not check stays where it is (pending or held) and
    /// is checked again within [`BATCH_RECHECK`].
    pub(super) async fn recheck_batches(
        &self,
        items: Vec<QueueItem>,
    ) -> Result<Vec<QueueItem>, StoreError> {
        let mut kept = Vec::with_capacity(items.len());
        for item in items {
            if !senate_core::is_dispatch(&item.event) || item.event.thread.is_some() {
                kept.push(item);
                continue;
            }
            if self.recheck_batch(&item).await? == Recheck::Deliver {
                kept.push(item);
            }
        }
        Ok(kept)
    }

    /// The delivery-time check of one dispatch `item` ([module docs](self)).
    pub(super) async fn recheck_batch(&self, item: &QueueItem) -> Result<Recheck, StoreError> {
        let event = &item.event;
        if item.redelivered {
            // It may already be in the seat's hands: handing it over again
            // could start a second run.
            let why = ReconcileReason::DeliveryUncertain;
            return self.cancel_batch(item, RECONCILE_NEEDED, why.label(Locale::En));
        }
        let Some(dispatch) = senate_core::BatchDispatch::of(event) else {
            return self.cancel_batch(item, REVALIDATION_REFUSED, "no batch_dispatch payload");
        };
        let query = BatchContextQuery {
            plan_root: dispatch.parent_root,
            dispatch: event.seq,
        };
        let context = match self.api.batch_context(&event.committee, &query).await {
            Ok(context) => context,
            Err(error) => {
                tracing::warn!(
                    committee = %event.committee,
                    seq = %event.seq,
                    %error,
                    "could not re-check a batch dispatch's plan; it waits and is not delivered"
                );
                self.batch_recheck_due(Instant::now() + BATCH_RECHECK);
                return Ok(Recheck::Unchecked);
            }
        };
        match senate_core::delivery_check(event, &context, chrono::Utc::now()) {
            DeliveryCheck::Deliver(_) => Ok(Recheck::Deliver),
            DeliveryCheck::Refused(refusal) => {
                self.cancel_batch(item, REVALIDATION_REFUSED, &refusal.reason(Locale::En))
            }
            DeliveryCheck::Reconcile(why) => {
                self.cancel_batch(item, RECONCILE_NEEDED, why.label(Locale::En))
            }
        }
    }

    fn cancel_batch(
        &self,
        item: &QueueItem,
        reason: &str,
        detail: &str,
    ) -> Result<Recheck, StoreError> {
        let event = &item.event;
        let cancelled = self.store.cancel(
            Some(&item.agent),
            &event.committee,
            event.seq,
            false,
            reason,
        )?;
        if reason == RECONCILE_NEEDED {
            tracing::warn!(
                agent = %item.agent,
                committee = %event.committee,
                seq = %event.seq,
                dispatch = %event.id,
                detail,
                cancelled = cancelled.len(),
                "batch dispatch not handed over again: reconcile needed"
            );
        } else {
            tracing::info!(
                agent = %item.agent,
                committee = %event.committee,
                seq = %event.seq,
                dispatch = %event.id,
                detail,
                cancelled = cancelled.len(),
                "batch dispatch refused at delivery; not handed over"
            );
        }
        Ok(Recheck::Cancelled(format!("{reason}: {detail}")))
    }

    /// Run the delivery loop again by `at` at the latest.
    fn batch_recheck_due(&self, at: Instant) {
        let mut due = lock(&self.batch_recheck);
        *due = Some(due.map_or(at, |d| d.min(at)));
    }

    /// When the delivery loop must check a waiting dispatch again, once.
    pub(super) fn take_batch_recheck(&self) -> Option<Instant> {
        lock(&self.batch_recheck).take()
    }
}

// ---- the person's grant and revocation ------------------------------------

impl Shared {
    /// The root of the plan's thread, which `thread` must be exactly: the
    /// person confirmed that thread, and the plan names it.
    async fn plan_thread_root(
        &self,
        committee: &CommitteeId,
        thread: Seq,
    ) -> Result<Event, IpcError> {
        let root = self.task_root(committee, thread).await?;
        if root.seq != thread {
            return Err(IpcError::bad_request(match self.locale {
                Locale::Zh => format!("{thread} 不是 thread 的根；请给出根 {}", root.seq),
                Locale::En => format!(
                    "{thread} is not a thread's root; name the root, {}",
                    root.seq
                ),
            }));
        }
        Ok(root)
    }

    /// `senate batch grant`: the person's plan, as a note in its thread in
    /// their own name, its id the plan's. The server checks it again
    /// (author, seats, expiry, thread) before storing it.
    pub(super) async fn on_batch_grant(
        &self,
        plan: senate_core::BatchPlan,
        note: Option<String>,
    ) -> Result<Posted, IpcError> {
        plan.check().map_err(IpcError::bad_request)?;
        if plan.expires_at <= chrono::Utc::now() {
            return Err(IpcError::bad_request(
                self.locale
                    .pick("过期时间已经过去", "the expiry is already past"),
            ));
        }
        self.plan_thread_root(&plan.committee, plan.parent_root)
            .await?;
        let body = note
            .map(|n| n.trim().to_owned())
            .filter(|n| !n.is_empty())
            .unwrap_or_else(|| plan_summary(&plan, self.locale));
        let event = NewEvent::new(plan.committee.clone(), Kind::Note, self.person(), body)
            .in_thread(plan.parent_root)
            .with_meta(meta::BATCH_PLAN, plan.value())
            .with_id(plan.plan_id.clone());
        let posted = self.post_receipt(event).await?.0;
        tracing::info!(
            committee = %plan.committee,
            plan = %plan.plan_id,
            seq = %posted.seq,
            seat = %plan.execution_seat,
            batches = plan.allowed_batches.len(),
            expires_at = %plan.expires_at,
            "the person granted a batch plan"
        );
        Ok(posted)
    }

    /// `senate batch revoke`: the person ends a plan granted in `thread`.
    pub(super) async fn on_batch_revoke(
        &self,
        committee: CommitteeId,
        thread: Seq,
        plan_id: EventId,
        reason: Option<String>,
        id: EventId,
    ) -> Result<Posted, IpcError> {
        self.plan_thread_root(&committee, thread).await?;
        let context = self
            .api
            .batch_context(
                &committee,
                &BatchContextQuery {
                    plan_root: thread,
                    dispatch: thread,
                },
            )
            .await
            .map_err(server_error)?;
        if !context
            .plan_thread
            .iter()
            .filter_map(|e| senate_core::BatchPlan::grant_of(e, &context.people))
            .any(|p| p.plan_id == plan_id)
        {
            return Err(IpcError::bad_request(match self.locale {
                Locale::Zh => format!("thread {thread} 里没有本人授予的批次计划 {plan_id}"),
                Locale::En => {
                    format!("no batch plan {plan_id} granted by a person in thread {thread}")
                }
            }));
        }
        let reason = reason
            .map(|r| r.trim().to_owned())
            .filter(|r| !r.is_empty());
        let revoke = senate_core::BatchPlanRevocation {
            plan_id: plan_id.clone(),
            revoked_by: self.config.person.clone(),
            reason: reason.clone(),
        };
        let body = match (self.locale, &reason) {
            (Locale::Zh, Some(r)) => format!("撤销批次计划 {plan_id}：{r}"),
            (Locale::Zh, None) => format!("撤销批次计划 {plan_id}"),
            (Locale::En, Some(r)) => format!("Revoked batch plan {plan_id}: {r}"),
            (Locale::En, None) => format!("Revoked batch plan {plan_id}"),
        };
        let event = NewEvent::new(committee.clone(), Kind::Note, self.person(), body)
            .in_thread(thread)
            .with_meta(meta::BATCH_PLAN_REVOKE, revoke.value())
            .with_id(id);
        let posted = self.post_receipt(event).await?.0;
        // Its waiting dispatches are cancelled when the stream brings the
        // note back ([`super::intake`]), and refused at delivery until then
        // ([`Shared::recheck_batch`]).
        tracing::info!(%committee, plan = %plan_id, seq = %posted.seq, "the person revoked a batch plan");
        Ok(posted)
    }
}

/// The plan in one line, for its note's body when the person wrote none.
pub(crate) fn plan_summary(plan: &senate_core::BatchPlan, l: Locale) -> String {
    let sha = &plan.base_sha[..plan.base_sha.len().min(12)];
    let actions = plan
        .allowed_actions
        .iter()
        .map(|a| a.wire())
        .collect::<Vec<_>>()
        .join(",");
    let n = plan.allowed_batches.len();
    let at = plan.expires_at.format("%Y-%m-%d %H:%M UTC");
    match l {
        Locale::Zh => format!(
            "批次计划：{repo}@{sha}，{n} 个批次，动作 {actions}，由 [senator::{caller}] 发起、[senator::{seat}] 执行，{at} 过期",
            repo = plan.repo,
            caller = plan.authorized_caller,
            seat = plan.execution_seat,
        ),
        Locale::En => format!(
            "Batch plan: {repo}@{sha}, {n} batch(es), actions {actions}, dispatched by [senator::{caller}] to [senator::{seat}], expires {at}",
            repo = plan.repo,
            caller = plan.authorized_caller,
            seat = plan.execution_seat,
        ),
    }
}
