//! What may be handed over now ([`Shared::recheck_batches`]).
//!
//! An authorization is judged when a request arrives; the bridge may hand
//! the request over much later (the seat was busy, the daemon was offline or
//! restarted, the seat was asleep). So just before any hand-over, push or
//! hook, it is checked again as the server has it then:
//!
//! - no longer authorized: cancelled, never handed over;
//! - the server cannot say: it waits and is checked again, never handed
//!   over unchecked.

use super::*;

/// How soon an item whose check the server could not answer is tried again.
pub(super) const BATCH_RECHECK: Duration = Duration::from_secs(5);

/// The queue's reason for an approved action dispatch whose TTL expired before handover.
pub(super) const ACTION_DISPATCH_EXPIRED: &str = "action_dispatch_expired";
/// The queue's reason for a collaborator request whose seat grant expired or was revoked.
/// A request put to a chair was accepted, refused or lapsed before the chair
/// was told of it.
const HANDOFF_SETTLED: &str = "handoff_settled";
pub(super) const SEAT_GRANT_REFUSED: &str = "seat_grant_revalidation_refused";
/// The queue's reason for a secretary-proxy execution request whose proxy expired or was revoked.
pub(super) const EXECUTION_PROXY_REVOKED: &str = "execution_proxy_revoked";

/// What became of one item at its delivery-time check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Recheck {
    /// Authorized now: deliver it.
    Deliver,
    /// Cancelled: refused.
    Cancelled(String),
    /// The server could not say: it waits.
    Unchecked,
}

/// Changes observed between a server lookup and the final local handoff.
/// Parent and chair changes require a fresh lookup for affected children.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum GrantChange {
    Revoked(EventId),
    Parent(Seq),
    Seats,
}

/// One bounded subscription per handover, only for grant-backed batches.
/// A later item's network check can suspend after an earlier item passed.
#[derive(Default)]
pub(super) struct SeatChecks {
    changes: Option<broadcast::Receiver<(CommitteeId, GrantChange)>>,
    parents: BTreeMap<ItemKey, Seq>,
    grants: BTreeMap<ItemKey, (EventId, Option<chrono::DateTime<chrono::Utc>>)>,
}

impl SeatChecks {
    pub(super) fn claim(
        self,
        shared: &Shared,
        mut keys: Vec<ItemKey>,
        claim: impl FnOnce(&[ItemKey]) -> Result<Vec<ItemKey>, StoreError>,
    ) -> Result<Vec<ItemKey>, StoreError> {
        let Some(mut changes) = self.changes else {
            return claim(&keys);
        };
        let _guard = lock(&shared.seat_revocations);
        let mut revoked = BTreeSet::new();
        let lagged = loop {
            match changes.try_recv() {
                Ok(change) => {
                    revoked.insert(change);
                }
                Err(broadcast::error::TryRecvError::Empty) => break false,
                // On overflow recheck all grant-backed items. Other work can proceed.
                Err(_) => break true,
            }
        };
        let now = chrono::Utc::now();
        let offered = keys.len();
        keys.retain(|key| {
            self.grants.get(key).is_none_or(|(id, expiry)| {
                !lagged
                    && expiry.is_none_or(|end| end > now)
                    && (revoked.is_empty() || {
                        let changed = |change| revoked.contains(&(key.1.clone(), change));
                        !changed(GrantChange::Revoked(id.clone()))
                            && self.parents.get(key).is_none_or(|parent| {
                                !changed(GrantChange::Parent(*parent))
                                    && !changed(GrantChange::Seats)
                            })
                    })
            })
        });
        if keys.len() != offered {
            shared.batch_recheck_due(Instant::now());
        }
        // Commit provenance before the push, wake or hook can expose work.
        // A failed handover may leave a conservative restriction.
        for key in &keys {
            if let Some(parent) = self.parents.get(key) {
                let (grant, _) = &self.grants[key];
                shared
                    .store
                    .remember_handoff(&key.0, &key.1, *parent, grant)?;
            }
        }
        claim(&keys)
    }
}

impl Shared {
    /// After a successful personal revoke, invalidate local permits before
    /// acknowledging it. Claims already committed under this lock are in flight.
    pub(crate) fn revoke_personal_roots(&self, committee: &CommitteeId, roots: &[EventId]) {
        let changes = lock(&self.seat_revocations);
        for root in roots {
            let _ = changes.send((committee.clone(), GrantChange::Revoked(root.clone())));
        }
    }

    pub(super) fn is_own_person_direct(&self, event: &Event) -> bool {
        if !lock(&self.person_kind).is_person()
            || event.is_simulated()
            || event
                .source
                .as_ref()
                .is_some_and(|s| s.simulated || s.sender_is_bot)
        {
            return false;
        }
        let own_person = event.on_behalf_of.is_none()
            && event.from.as_senator().map(SenatorName::name) == Some(&self.config.person);
        let relayed_own_person = event.from == Address::Speaker
            && event
                .on_behalf_of
                .as_ref()
                .and_then(Address::as_senator)
                .map(SenatorName::name)
                == Some(&self.config.person)
            && (event
                .source
                .as_ref()
                .is_some_and(|s| !s.simulated && !s.sender_is_bot)
                || !event.meta.contains_key(meta::ACTED_BY));
        own_person || relayed_own_person
    }

    /// Whether `event` is a root `Kind::Request` that has no separate
    /// server-verified execution envelope and was not written by this
    /// machine's own human person. One the server put to a committee's chair
    /// ([`senate_core::Handoff`]) is not such a request: it authorizes
    /// nothing, and the chair has to hear of it to accept or refuse.
    pub(super) fn is_non_own_person_seat_request(&self, event: &Event) -> bool {
        event.kind == Kind::Request
            && event.thread.is_none()
            && senate_core::Handoff::of(event).is_none()
            && senate_core::ExecutionAuthPayload::of(event).is_none()
            && senate_core::standing_order::OrderRunPayload::of(event).is_none()
            && senate_core::ActionDispatchPayload::of(event).is_none()
            && !self.is_own_person_direct(event)
            && !(event.from == Address::Speaker && event.on_behalf_of.is_none())
    }

    /// Keep of `items` only what may be handed over now: every item whose
    /// delivery-time authorization check passes (action dispatch TTLs,
    /// collaborator seat grants, and secretary execution proxies, including
    /// after hibernation wake). Items refused or expired
    /// are cancelled; items the server could not check stay pending/held and
    /// are checked again within [`BATCH_RECHECK`].
    pub(super) async fn recheck_batches(
        &self,
        items: Vec<QueueItem>,
    ) -> Result<(Vec<QueueItem>, SeatChecks), StoreError> {
        let mut checks = SeatChecks::default();
        let mut held = BTreeSet::new();
        let mut kept = Vec::with_capacity(items.len());
        for item in items {
            let outcome = self
                .recheck_delivery_authorization(&item, &mut checks)
                .await?;
            if outcome == Recheck::Deliver {
                kept.push(item);
            } else if self.is_non_own_person_seat_request(&item.event)
                || senate_core::delegation::grant_id(&item.event).is_some()
            {
                held.insert(item.key());
            }
        }
        // A queued continuation cannot outrun its own waiting request.
        if !held.is_empty() || !checks.grants.is_empty() {
            kept.retain(|item| {
                let Some(seq) = item.event.thread else {
                    return true;
                };
                let root = (item.agent.clone(), item.event.committee.clone(), seq);
                if let Some(grant) = checks.grants.get(&root).cloned() {
                    checks.grants.insert(item.key(), grant);
                }
                !held.contains(&root)
            });
        }
        // Office notices can arrive during any of the checks above. Both
        // hook and push handover must drop revoked desk copies.
        kept.retain(|item| !self.cancel_revoked_desk_item(item));
        Ok((kept, checks))
    }

    /// Whether the chair still has to hear of a request put to it: only
    /// while it waits for the chair. The notice carries no permission to
    /// execute, so there is no permit to check yet.
    async fn recheck_handoff(&self, item: &QueueItem) -> Result<Recheck, StoreError> {
        let event = &item.event;
        let found = match self.api.handoffs(&event.committee, &[event.seq]).await {
            Ok(found) => found,
            Err(error) => {
                tracing::warn!(%error, committee = %event.committee, seq = %event.seq, "could not check whether a request still waits for the chair, holding delivery");
                self.batch_recheck_due(Instant::now() + BATCH_RECHECK);
                return Ok(Recheck::Unchecked);
            }
        };
        if found.iter().any(|(root, view)| {
            *root == event.seq
                && view.chair == item.agent
                && view.accepted.is_none()
                && view.lapsed.is_none()
        }) {
            return Ok(Recheck::Deliver);
        }
        self.cancel_batch(
            item,
            HANDOFF_SETTLED,
            "the request no longer waits for this chair",
        )
    }

    /// Re-verify execution authority right before handover (push or hook,
    /// including right after waking from hibernation).
    async fn recheck_delivery_authorization(
        &self,
        item: &QueueItem,
        checks: &mut SeatChecks,
    ) -> Result<Recheck, StoreError> {
        let event = &item.event;

        if senate_core::Handoff::of(event).is_some() {
            return self.recheck_handoff(item).await;
        }
        if senate_core::delegation::grant_id(event).is_some() {
            // Subscribe before asking. A streamed revocation between this
            // lookup and the final push/hook claim invalidates that claim.
            checks
                .changes
                .get_or_insert_with(|| lock(&self.seat_revocations).subscribe());
            let permit = match self.api.delegation(&event.committee, event.seq).await {
                Ok(permit) => permit,
                Err(error) => {
                    tracing::warn!(%error,seq=%event.seq,"delegation could not be checked, holding delivery");
                    self.batch_recheck_due(Instant::now() + BATCH_RECHECK);
                    return Ok(Recheck::Unchecked);
                }
            };
            let Some(permit) = permit
                .filter(|p| p.allows(event, &item.agent, &self.config.person, chrono::Utc::now()))
            else {
                return self.cancel_batch(
                    item,
                    "delegation_revoked",
                    "parent delegation no longer valid",
                );
            };
            let parent = match senate_core::ExecutionAuthPayload::of(event).map(|a| a.mode) {
                Some(senate_core::ExecutionAuthMode::Delegated { parent, .. }) => parent,
                _ => event.thread.unwrap_or(event.seq),
            };
            checks.parents.insert(item.key(), parent);
            checks
                .grants
                .insert(item.key(), (permit.grant_id, permit.expires_at));
            return Ok(Recheck::Deliver);
        }

        // a) ActionDispatchPayload expiry.
        if let Some(dispatch) = senate_core::ActionDispatchPayload::of(event)
            && dispatch.spec.expired(chrono::Utc::now())
        {
            return self.cancel_batch(item, ACTION_DISPATCH_EXPIRED, "action dispatch expired");
        }

        // Sharing an owner does not let an agent act as that person, even
        // if an old triage note says own_agent.
        if self.is_non_own_person_seat_request(event) {
            // The persisted verdict outlives the bounded triage cache. Recover
            // the Speaker note before fetching current grants after a restart.
            let people = self.people();
            let mut triage = lock(&self.triage_notes)
                .get(&(event.committee.clone(), event.seq))
                .cloned();
            if triage.is_none()
                && !people.is_person_address(event.on_behalf_of.as_ref().unwrap_or(&event.from))
            {
                triage = match self
                    .find_thread_note(&event.committee, event.seq, |note| {
                        if note.from == Address::Speaker {
                            TriagePayload::of(note)
                        } else {
                            None
                        }
                    })
                    .await
                {
                    Ok(note) => note,
                    Err(error) => {
                        tracing::warn!(committee = %event.committee, seq = %event.seq, %error, "could not reload seat grant triage before delivery");
                        self.batch_recheck_due(Instant::now() + BATCH_RECHECK);
                        return Ok(Recheck::Unchecked);
                    }
                };
            }
            checks
                .changes
                .get_or_insert_with(|| lock(&self.seat_revocations).subscribe());
            let page = match self.api.seat_grants(&event.committee).await {
                Ok(page) => page,
                Err(error) => {
                    tracing::warn!(
                        committee = %event.committee,
                        seq = %event.seq,
                        %error,
                        "could not re-check seat grants before delivery; item waits and is not delivered"
                    );
                    self.batch_recheck_due(Instant::now() + BATCH_RECHECK);
                    return Ok(Recheck::Unchecked);
                }
            };
            let Some(record) = page.delivery_grant(
                event,
                &item.agent,
                &self.config.person,
                &people,
                triage.as_ref(),
                chrono::Utc::now(),
            ) else {
                return self.cancel_batch(
                    item,
                    SEAT_GRANT_REFUSED,
                    "seat grant expired or revoked before delivery",
                );
            };
            checks.grants.insert(
                item.key(),
                (record.grant_id.clone(), record.grant.expires_at),
            );
        }

        // c) ExecutionAuthMode::SecretaryProxy revocation / expiry while waiting or hibernated.
        let proxy_auth = if event.kind == Kind::Request && event.thread.is_none() {
            senate_core::ExecutionAuthPayload::of(event)
        } else {
            senate_core::ExecutionAuthPayload::grant_of(event)
        };
        if let Some(auth) = proxy_auth
            && let senate_core::ExecutionAuthMode::SecretaryProxy { ref secretary } = auth.mode
        {
            let me = match self.api.me_stated().await {
                Ok((me, confirmed)) => {
                    self.note_triaged(me.triaged);
                    self.note_senate(&me, confirmed);
                    self.note_office(&me);
                    self.note_speaker(me.speaker.clone());
                    me
                }
                Err(error) => {
                    tracing::warn!(
                        committee = %event.committee,
                        seq = %event.seq,
                        %error,
                        "could not re-check /v1/me for secretary execution proxy; item waits and is not delivered"
                    );
                    self.batch_recheck_due(Instant::now() + BATCH_RECHECK);
                    return Ok(Recheck::Unchecked);
                }
            };
            let proxy_active = me
                .office
                .as_ref()
                .is_some_and(|o| o.has_active_execution_proxy(secretary, chrono::Utc::now()));
            if !proxy_active {
                let root_seq = event.thread.unwrap_or(event.seq);
                match self
                    .has_direct_execution_grant(&event.committee, root_seq)
                    .await
                {
                    Ok(true) => {}
                    Ok(false) => {
                        return self.cancel_batch(
                            item,
                            EXECUTION_PROXY_REVOKED,
                            "secretary execution proxy expired or revoked before delivery",
                        );
                    }
                    Err(error) => {
                        tracing::warn!(
                            committee = %event.committee,
                            seq = %event.seq,
                            %error,
                            "could not check thread for follow-up direct grant; item waits and is not delivered"
                        );
                        self.batch_recheck_due(Instant::now() + BATCH_RECHECK);
                        return Ok(Recheck::Unchecked);
                    }
                }
            }
        }

        Ok(Recheck::Deliver)
    }

    async fn has_direct_execution_grant(
        &self,
        committee: &CommitteeId,
        root_seq: Seq,
    ) -> Result<bool, ApiClientError> {
        Ok(self
            .find_thread_note(committee, root_seq, |e| {
                senate_core::ExecutionAuthPayload::grant_of(e)
                    .filter(|g| matches!(g.mode, senate_core::ExecutionAuthMode::Direct))
            })
            .await?
            .is_some())
    }

    async fn find_thread_note<T>(
        &self,
        committee: &CommitteeId,
        root_seq: Seq,
        select: impl Fn(&Event) -> Option<T>,
    ) -> Result<Option<T>, ApiClientError> {
        let mut after = root_seq;
        loop {
            let page = match self.api.events(committee, after, Some(api::MAX_PAGE)).await {
                Ok(page) => page,
                Err(e) if e.is_cursor_ahead() => return Ok(None),
                Err(e) => return Err(e),
            };
            let Some(last) = page.events.iter().filter_map(client::seq_of).max() else {
                return Ok(None);
            };
            for value in page.events {
                let Decoded::Event(e) = client::decode_event(value) else {
                    continue;
                };
                if e.thread == Some(root_seq)
                    && e.kind == Kind::Note
                    && e.committee == *committee
                    && let Some(value) = select(&e)
                {
                    return Ok(Some(value));
                }
            }
            if !page.has_more || last <= after {
                return Ok(None);
            }
            after = last;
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
            matches!(reason, SEAT_GRANT_REFUSED | "delegation_revoked"),
            reason,
        )?;
        tracing::info!(
            agent = %item.agent,
            committee = %event.committee,
            seq = %event.seq,
            event = %event.id,
            detail,
            cancelled = cancelled.len(),
            "refused at delivery; not handed over"
        );
        Ok(Recheck::Cancelled(format!("{reason}: {detail}")))
    }

    /// Run the delivery loop again by `at` at the latest.
    pub(super) fn batch_recheck_due(&self, at: Instant) {
        let mut due = lock(&self.batch_recheck);
        *due = Some(due.map_or(at, |d| d.min(at)));
    }

    /// When the delivery loop must check a waiting item again, once.
    pub(super) fn take_batch_recheck(&self) -> Option<Instant> {
        lock(&self.batch_recheck).take()
    }
}
