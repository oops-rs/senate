//! Only the authenticated machine path can originate a handover.
use super::*;
use senate_core::handover::*;
use sins::{Kind, NewEvent};

fn denied() -> PersonalError {
    PersonalError::Refused("Invalid or unauthorized handover / 交办无效或未获授权".into())
}
fn failed(e: ApiFailure) -> PersonalError {
    if e.status() == 409 {
        PersonalError::Conflict(e.message().to_owned())
    } else if refused(&e) {
        PersonalError::Refused(e.message().to_owned())
    } else {
        PersonalError::Unknown(format!(
            "Look up the original operation / 请核对原操作: {}",
            e.message()
        ))
    }
}

impl Personal {
    async fn root_id(
        &self,
        committee: &CommitteeId,
        h: &Handover,
    ) -> Result<EventId, PersonalError> {
        let me = ops::me(&self.ops, &self.person()?, None)
            .await
            .map_err(failed)?;
        if !me.committees.contains(committee)
            || me.private.iter().any(|v| &v.committee == committee)
        {
            return Err(denied());
        }
        let session = serde_json::to_string(&h.source).map_err(|_| denied())?;
        Ok(senate_core::derived_ids::operation_event_id(
            &me.senate_path().to_string(),
            &self.store.epoch().await.map_err(stored)?,
            &format!("person:{}", me.person),
            Some(&session),
            committee,
            "handover",
            &h.key,
        ))
    }
    pub(super) async fn send_goal(
        &self,
        source: HandoverSource,
        committee: CommitteeId,
        goal: Goal,
    ) -> Result<HandoverReceipt, PersonalError> {
        if !self.policy.enabled {
            return Err(PersonalError::Disabled);
        }
        if !goal.secretary.is_session_name()
            || !source.session.is_session_name()
            || source.session == goal.secretary
            || source.machine.trim().is_empty()
            || !senate_core::derived_ids::valid_operation_key(&goal.key)
            || goal.goal.trim().is_empty()
            || goal.goal.len() > 8192
        {
            return Err(denied());
        }
        let h = Handover::new(source, &goal);
        let id = self.root_id(&committee, &h).await?;
        let mut pending = Pending {
            batch: None,
            committee: committee.clone(),
            event: id.clone(),
            handover: h.clone(),
        };
        let key = pending.open_key();
        let _writing = self.handovers.lock().await;
        {
            let mut turn = self.turn.lock().await;
            let proof = pending.proof_key();
            let recorded = self.store.registry_value(&proof).await.map_err(stored)?;
            if let Some(raw) = recorded.as_ref() {
                let prior: Pending = decode(raw.clone())?;
                pending.batch = prior.batch;
            }
            if let Some(prior) = recorded.as_ref()
                && prior != &encode(&pending)?
            {
                return Err(PersonalError::Conflict(
                    "Operation key already used with other content / 操作键内容冲突".into(),
                ));
            }
            if self
                .store
                .get_by_id(&committee, &id)
                .await
                .map_err(stored)?
                .is_none()
            {
                // A lost append may leave only the attribution. A retry must
                // use that same batch, even if a later one names this source.
                if recorded.is_some() && pending.batch.is_none() {
                    return Err(denied());
                }
                let (_, batch) = self.authorized(&h, pending.batch.as_ref()).await?;
                pending.batch = Some(batch);
                let open = self
                    .store
                    .registry(&pending.prefix())
                    .await
                    .map_err(stored)?;
                if open.len() >= 16 && !open.iter().any(|(k, _)| k == &key) {
                    drop(turn);
                    self.scan_open(&pending.prefix()).await?;
                    turn = self.turn.lock().await;
                    if self
                        .store
                        .registry(&pending.prefix())
                        .await
                        .map_err(stored)?
                        .len()
                        >= 16
                    {
                        return Err(PersonalError::Refused(
                            "16 open handovers for this session / 当前会话已有 16 个待处理交办"
                                .into(),
                        ));
                    }
                    self.authorized(&h, pending.batch.as_ref()).await?;
                }
                // Record attribution before writing. A crash after append leaves
                // enough information to deliver without a caller retry.
                if !self
                    .store
                    .bind_registry(&[(proof, encode(&pending)?), (key.clone(), encode(&pending)?)])
                    .await
                    .map_err(stored)?
                {
                    return Err(denied());
                }
            } else if recorded.is_none() {
                return Err(denied());
            }
            drop(turn);
        }
        let event = NewEvent::new(
            committee.clone(),
            Kind::Question,
            Address::Senator(h.source.session.clone()),
            goal.goal,
        )
        .with_id(id.clone())
        .to(Address::Senator(goal.secretary))
        .with_meta(ROOT, encode(&h)?);
        let saved = procedure::invoke(
            &self.ops,
            &self.person()?,
            Some(&committee),
            procedure::Write(committee.clone(), event),
        )
        .await
        .map_err(failed)?
        .event;
        let receipt = HandoverReceipt {
            committee,
            thread: saved.seq,
            event: id,
            digest: h.digest,
            state: Creation::Created,
        };
        Ok(receipt)
    }
}

use senate_core::derived_ids::derived_event_id;
use senate_core::secretary_work::{
    SecretaryWorkOp, SecretaryWorkReply, SecretaryWorkRequest, WorkThread,
};

#[derive(Serialize, Deserialize, PartialEq, Eq)]
struct Choice {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    batch: Option<EventId>,
    root: EventId,
    review: Review,
    handover: Handover,
}
impl Choice {
    fn item(&self) -> EventId {
        derived_event_id(&["handover-item", &self.root.to_string()])
    }
    fn answer(&self) -> EventId {
        derived_event_id(&["handover-decision", &self.root.to_string()])
    }
}
// An interrupted acceptance may have reserved its append receipt before
// the answer reached the log. Closing it is a different operation.
fn ended_id(root: &EventId) -> EventId {
    derived_event_id(&["handover-unaccepted-ended", &root.to_string()])
}
fn choice_key(item: &EventId) -> String {
    format!("{PREFIX}handover-choice:{item}")
}

impl Personal {
    async fn team(
        &self,
        actor: &SenatorName,
        operation: SecretaryWorkOp,
    ) -> Result<SecretaryWorkReply, PersonalError> {
        let principal = SenatorName::new(self.person()?.into_name()).map_err(|_| denied())?;
        ops::secretary_work::work(
            self.ops.clone(),
            self.person()?,
            Ok(SecretaryWorkRequest {
                actor: actor.clone(),
                principal: Some(principal),
                operation,
            }),
        )
        .await
        .map_err(failed)
    }

    // Decisions hold the desk turn. Reminder checks are advisory only.
    async fn authorized(
        &self,
        h: &Handover,
        required: Option<&EventId>,
    ) -> Result<(SecretaryGrant, EventId), PersonalError> {
        if !self.policy.enabled {
            return Err(PersonalError::Disabled);
        }
        let SecretaryWorkReply::Members { members, .. } =
            self.team(&h.secretary, SecretaryWorkOp::Members).await?
        else {
            return Err(denied());
        };
        if !members.contains(&h.secretary) || members.contains(&h.source.session) {
            return Err(denied());
        }
        // This snapshot checks registration only. A dispatch still needs its
        // own grant, slot, chair check and execution permit.
        let active = ops::secretary_work::list_grants(&self.ops, &self.person()?)
            .await
            .map_err(failed)?;
        self.registered(h, required, &active).await
    }

    async fn registered(
        &self,
        h: &Handover,
        required: Option<&EventId>,
        active: &[SecretaryGrant],
    ) -> Result<(SecretaryGrant, EventId), PersonalError> {
        for grant in active {
            if grant.secretary == h.secretary
                && grant.expires_at > Utc::now()
                && let Some(mut line) = self.line(&grant.id).await?
                && required.is_none_or(|id| id == &line.batch)
                && line.line == LineState::Issued
                && let Some(batch) = self.batch(&line.batch).await?
                && batch.sources.contains(&h.source.machine)
                && batch.lines.contains(grant)
                && !self.chair_changed(grant, &mut line).await?
            {
                return Ok((grant.clone(), line.batch));
            }
        }
        Err(denied())
    }

    async fn verify_root(
        &self,
        review: &Review,
        actor: &SenatorName,
    ) -> Result<Choice, PersonalError> {
        let root = self
            .store
            .get(&review.committee, review.thread)
            .await
            .map_err(stored)?
            .ok_or_else(denied)?;
        let h: Handover =
            decode(root.meta.get(ROOT).cloned().ok_or_else(denied)?).map_err(|_| denied())?;
        if root.kind != Kind::Question
            || root.thread.is_some()
            || root.on_behalf_of.is_some()
            || root.source.is_some()
            || root.from != Address::senator(&h.source.session)
            || root.to != [Address::senator(actor)]
            || &h.secretary != actor
            || h.digest != review.digest
            || h != Handover::new(
                h.source.clone(),
                &Goal {
                    secretary: actor.clone(),
                    key: h.key.clone(),
                    goal: root.body,
                },
            )
            || root.id != self.root_id(&review.committee, &h).await?
        {
            return Err(denied());
        }
        let proof = format!("{PREFIX}handover:{}", root.id);
        let pending: Pending = decode(
            self.store
                .registry_value(&proof)
                .await
                .map_err(stored)?
                .ok_or_else(denied)?,
        )?;
        if pending.event != root.id
            || pending.committee != review.committee
            || pending.handover != h
            || self
                .store
                .get_by_id(&review.committee, &ended_id(&root.id))
                .await
                .map_err(stored)?
                .is_some()
        {
            return Err(denied());
        }
        Ok(Choice {
            batch: pending.batch,
            root: root.id,
            review: review.clone(),
            handover: h,
        })
    }

    // Only the original batch can explain a natural expiry. Any line
    // being revoked closes reporting for the whole batch.
    async fn expired_report(
        &self,
        choice: &Choice,
    ) -> Result<Option<SecretaryGrant>, PersonalError> {
        let id = choice.batch.as_ref().ok_or_else(denied)?;
        let batch = self.batch(id).await?.ok_or_else(denied)?;
        if !batch.sources.contains(&choice.handover.source.machine) {
            return Err(denied());
        }
        let now = Utc::now();
        let mut expired = None;
        let mut all_expired = true;
        for grant in batch.lines {
            let line = self.line(&grant.id).await?.ok_or_else(denied)?;
            if &line.batch != id
                || matches!(line.line, LineState::Revoking | LineState::Revoked { .. })
            {
                return Err(denied());
            }
            all_expired &= grant.expires_at <= now;
            if grant.secretary == choice.handover.secretary && line.line == LineState::Issued {
                expired = Some(grant);
            }
        }
        if all_expired {
            expired.map(Some).ok_or_else(denied)
        } else {
            Ok(None)
        }
    }

    async fn check_review(
        &self,
        choice: &Choice,
        check: &dyn DispatchCheck,
    ) -> Result<(), PersonalError> {
        if !self.policy.enabled {
            return Err(PersonalError::Disabled);
        }
        let timeout = std::time::Duration::from_secs(2);
        if matches!(choice.review.action, Decision::Report { .. })
            && let Some(expired) = self.expired_report(choice).await?
        {
            return tokio::time::timeout(timeout, check.before_expired_report(&expired))
                .await
                .map_err(|_| denied())?;
        }
        let (grant, _) = self
            .authorized(
                &choice.handover,
                Some(choice.batch.as_ref().ok_or_else(denied)?),
            )
            .await?;
        tokio::time::timeout(timeout, check.before_send(&grant))
            .await
            .map_err(|_| denied())??;
        // The process check may have yielded across a dismissal.
        if grant.expires_at <= Utc::now()
            || !ops::secretary_work::list_grants(&self.ops, &self.person()?)
                .await
                .map_err(failed)?
                .contains(&grant)
        {
            return Err(denied());
        }
        Ok(())
    }

    pub(super) async fn review_now(
        self,
        actor: SenatorName,
        review: Review,
        check: Arc<dyn DispatchCheck>,
    ) -> Result<ReviewReceipt, PersonalError> {
        let writing = self.handovers.lock().await;
        let turn = self.turn.lock().await;
        let choice = self.verify_root(&review, &actor).await?;
        self.check_review(&choice, check.as_ref()).await?;
        let id = choice.item();
        if let Decision::Report {
            id: change,
            progress,
            text,
        } = &review.action
        {
            if text.trim().is_empty() || text.len() > 8192 {
                return Err(denied());
            }
            let Some(raw) = self
                .store
                .registry_value(&choice_key(&id))
                .await
                .map_err(stored)?
            else {
                return Err(denied());
            };
            let accepted: Choice = decode(raw)?;
            let mut expected = choice.review.clone();
            expected.action = Decision::Accept;
            if accepted.review != expected
                || accepted.root != choice.root
                || accepted.batch != choice.batch
                || accepted.handover != choice.handover
                || !self.accepted_answer(&choice).await?
            {
                return Err(denied());
            }
            // Read verifies current appointment under the kernel team gate.
            // After natural expiry a reappointed acceptor may report again.
            let SecretaryWorkReply::History { item, .. } = self
                .team(
                    &actor,
                    SecretaryWorkOp::Read {
                        item: id.clone(),
                        offset: 0,
                    },
                )
                .await?
            else {
                return Err(denied());
            };
            if item.id != id
                || item.created_by != actor
                || item.thread
                    != Some(WorkThread {
                        committee: review.committee.clone(),
                        root: review.thread,
                    })
            {
                return Err(denied());
            }
            drop(turn);
            let event = derived_event_id(&[
                "handover-report",
                &choice.root.to_string(),
                &change.to_string(),
            ]);
            let answer = self
                .post_status(
                    &choice,
                    event,
                    HandoverState::Report {
                        progress: progress.clone(),
                    },
                    text,
                )
                .await?;
            return Ok(ReviewReceipt {
                item: Some(id),
                answer,
            });
        }
        let (state, text) = match &review.action {
            Decision::Accept => (HandoverState::Accepted, "Accepted / 已接手"),
            Decision::Refuse { reason } if !reason.trim().is_empty() && reason.len() <= 2048 => {
                (HandoverState::Refused, reason.as_str())
            }
            _ => return Err(denied()),
        };
        if !self
            .store
            .bind_registry(&[(choice_key(&id), encode(&choice)?)])
            .await
            .map_err(stored)?
        {
            return Err(PersonalError::Conflict("Already decided / 已决定".into()));
        }
        let item = if review.action == Decision::Accept {
            self.team(
                &actor,
                SecretaryWorkOp::Create {
                    id: id.clone(),
                    title: format!("Handover {} #{}", review.committee, review.thread),
                    thread: Some(WorkThread {
                        committee: review.committee.clone(),
                        root: review.thread,
                    }),
                },
            )
            .await?;
            Some(id)
        } else {
            None
        };
        drop(turn);
        let answer = self
            .post_status(&choice, choice.answer(), state, text)
            .await?;
        let pending = Pending {
            batch: choice.batch,
            committee: review.committee,
            event: choice.root,
            handover: choice.handover,
        };
        self.store
            .put_registry(&pending.open_key(), None)
            .await
            .map_err(stored)?;
        drop(writing);
        self.replies.invalidate().await;
        Ok(ReviewReceipt { item, answer })
    }

    // A decision interrupted before its answer may have ended instead.
    // The stable decision ID alone never proves acceptance.
    async fn accepted_answer(&self, choice: &Choice) -> Result<bool, PersonalError> {
        let Some(answer) = self
            .store
            .get_by_id(&choice.review.committee, &choice.answer())
            .await
            .map_err(stored)?
        else {
            return Ok(false);
        };
        Ok(answer.kind == Kind::Answer
            && answer.thread == Some(choice.review.thread)
            && answer.from == Address::senator(&choice.handover.secretary)
            && answer.to == [Address::senator(&choice.handover.source.session)]
            && answer.meta.get(STATUS)
                == Some(&encode(&HandoverStatus {
                    root: choice.root.clone(),
                    state: HandoverState::Accepted,
                })?))
    }

    async fn post_status(
        &self,
        choice: &Choice,
        id: EventId,
        state: HandoverState,
        text: &str,
    ) -> Result<Seq, PersonalError> {
        let committee = &choice.review.committee;
        let answer = NewEvent::new(
            committee.clone(),
            Kind::Answer,
            Address::senator(&choice.handover.secretary),
            text,
        )
        .with_id(id)
        .to(Address::senator(&choice.handover.source.session))
        .in_thread(choice.review.thread)
        .with_meta(
            STATUS,
            encode(&HandoverStatus {
                root: choice.root.clone(),
                state,
            })?,
        );
        Ok(procedure::invoke(
            &self.ops,
            &self.person()?,
            None,
            procedure::Write(committee.clone(), answer),
        )
        .await
        .map_err(failed)?
        .event
        .seq)
    }

    // A status is a projection of a known result. Never turn an uncertain
    // dispatch into a refusal, and never expose team or grant identifiers.
    pub(super) async fn dispatch_status(
        &self,
        actor: &SenatorName,
        intent: &DispatchIntent,
        result: &Result<DispatchReceipt, PersonalError>,
    ) -> Result<(), PersonalError> {
        let Some(raw) = self
            .store
            .registry_value(&choice_key(&intent.item))
            .await
            .map_err(stored)?
        else {
            return Ok(());
        };
        let choice: Choice = decode(raw)?;
        if choice.review.action != Decision::Accept
            || &choice.handover.secretary != actor
            || !self.accepted_answer(&choice).await?
        {
            return Ok(());
        }
        let (tag, state, text) = match result {
            Ok(r) if !r.ended => (
                "sent",
                HandoverState::Dispatched {
                    committee: r.committee.clone(),
                    thread: r.root,
                },
                format!("Dispatched / 已派单 · {} #{}", r.committee, r.root),
            ),
            Ok(_) => (
                "ended",
                HandoverState::Ended,
                "Grant ended / 授权已结束".to_owned(),
            ),
            Err(PersonalError::Refused(_))
                if matches!(
                    self.authorized(&choice.handover, None).await,
                    Err(PersonalError::Refused(_))
                ) =>
            {
                (
                    "ended",
                    HandoverState::Ended,
                    "Grant ended / 授权已结束".to_owned(),
                )
            }
            _ => return Ok(()),
        };
        self.verify_root(&choice.review, actor).await?;
        let id = derived_event_id(&[
            "handover-dispatch",
            &choice.root.to_string(),
            &intent.operation.to_string(),
            tag,
        ]);
        self.post_status(&choice, id, state, &text).await?;
        Ok(())
    }

    pub(super) async fn check_handover_dispatch(
        &self,
        item: &EventId,
        actor: &SenatorName,
        batch: &EventId,
    ) -> Result<(), PersonalError> {
        let Some(raw) = self
            .store
            .registry_value(&choice_key(item))
            .await
            .map_err(stored)?
        else {
            return Ok(());
        };
        let choice: Choice = decode(raw)?;
        if choice.review.action != Decision::Accept
            || &choice.item() != item
            || &choice.handover.secretary != actor
            || !self
                .batch(batch)
                .await?
                .is_some_and(|b| b.sources.contains(&choice.handover.source.machine))
            || self.verify_root(&choice.review, actor).await? != choice
            || !self.accepted_answer(&choice).await?
        {
            return Err(denied());
        }
        Ok(())
    }
}

#[derive(Serialize, Deserialize)]
struct Pending {
    // A pre-batch record can never authorize a new decision.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    batch: Option<EventId>,
    committee: CommitteeId,
    event: EventId,
    handover: Handover,
}
impl Pending {
    fn prefix(&self) -> String {
        format!(
            "{PREFIX}handover-open:{}:",
            serde_json::to_string(&self.handover.source).expect("source contains strings")
        )
    }
    fn open_key(&self) -> String {
        format!("{}{}", self.prefix(), self.event)
    }
    fn proof_key(&self) -> String {
        format!("{PREFIX}handover:{}", self.event)
    }
}
impl Personal {
    pub(super) async fn pending_handovers(&self) -> Result<Vec<PersonalReply>, PersonalError> {
        if !self.policy.enabled {
            return Ok(vec![]);
        }
        let _writing = self.handovers.lock().await;
        self.scan_open(&format!("{PREFIX}handover-open:")).await
    }

    async fn scan_open(&self, prefix: &str) -> Result<Vec<PersonalReply>, PersonalError> {
        let mut pending = Vec::new();
        let open = self.store.registry(prefix).await.map_err(stored)?;
        if open.is_empty() {
            return Ok(pending);
        }
        let active = ops::secretary_work::list_grants(&self.ops, &self.person()?)
            .await
            .map_err(failed)?;
        for (key, value) in open {
            let p: Pending = decode(value)?;
            let actor = &p.handover.secretary;
            let ended = match &p.batch {
                None => true,
                Some(batch) => match self.registered(&p.handover, Some(batch), &active).await {
                    Ok(_) => false,
                    Err(PersonalError::Refused(_)) => true,
                    Err(error) => return Err(error),
                },
            };
            let Some(event) = self
                .store
                .get_by_id(&p.committee, &p.event)
                .await
                .map_err(stored)?
            else {
                // No append in flight under the handover lock. Keep the proof
                // for retries, but a missing root needs no notification or slot.
                self.store.put_registry(&key, None).await.map_err(stored)?;
                continue;
            };
            // A completed decision can outlive a lost cleanup write.
            let answer = derived_event_id(&["handover-decision", &p.event.to_string()]);
            if self
                .store
                .get_by_id(&p.committee, &answer)
                .await
                .map_err(stored)?
                .is_some()
                || self
                    .store
                    .get_by_id(&p.committee, &ended_id(&p.event))
                    .await
                    .map_err(stored)?
                    .is_some()
            {
                self.store.put_registry(&key, None).await.map_err(stored)?;
                continue;
            }
            if ended {
                let review = Review {
                    committee: p.committee.clone(),
                    thread: event.seq,
                    digest: p.handover.digest.clone(),
                    action: Decision::Accept,
                };
                match self.verify_root(&review, actor).await {
                    Ok(choice) => {
                        self.post_status(
                            &choice,
                            ended_id(&choice.root),
                            HandoverState::Ended,
                            "Grant ended / 授权已结束",
                        )
                        .await?;
                    }
                    // Do not cross a newly private boundary or stall unrelated reminders.
                    Err(PersonalError::Refused(_)) => {}
                    Err(error) => return Err(error),
                }
                self.store.put_registry(&key, None).await.map_err(stored)?;
                continue;
            }
            let reply = PersonalReply {
                reminder: senate_core::secretary_work::SecretaryReminder {
                    principal: SenatorName::new(self.person()?.into_name())
                        .map_err(|_| denied())?,
                    to: actor.clone(),
                    item: derived_event_id(&["handover-item", &p.event.to_string()]),
                    id: p.event,
                },
                committee: p.committee,
                root: event.seq,
                seq: event.seq,
                change: senate_core::personal::ReplyChange::Handover,
                handover_digest: Some(p.handover.digest.clone()),
            };
            pending.push(reply);
        }
        Ok(pending)
    }
    pub(super) async fn handover_pending(
        &self,
        reply: &PersonalReply,
    ) -> Result<bool, PersonalError> {
        match self.reminder_choice(reply).await {
            Ok(choice) => Ok(self
                .store
                .get_by_id(&reply.committee, &choice.answer())
                .await
                .map_err(stored)?
                .is_none()),
            Err(PersonalError::Refused(_)) => Ok(false),
            Err(e) => Err(e),
        }
    }
    async fn reminder_choice(&self, reply: &PersonalReply) -> Result<Choice, PersonalError> {
        let review = Review {
            committee: reply.committee.clone(),
            thread: reply.root,
            digest: reply.handover_digest.clone().ok_or_else(denied)?,
            action: Decision::Accept,
        };
        let choice = self.verify_root(&review, &reply.reminder.to).await?;
        self.authorized(
            &choice.handover,
            Some(choice.batch.as_ref().ok_or_else(denied)?),
        )
        .await?;
        Ok(choice)
    }
    pub(super) async fn delivered(&self, reply: &PersonalReply) -> Result<(), PersonalError> {
        // Keep the decision lookup and append in the same order as review
        // and closure. A late acknowledgement cannot undo either status.
        let _writing = self.handovers.lock().await;
        let choice = self.reminder_choice(reply).await?;
        if self
            .store
            .get_by_id(&reply.committee, &choice.answer())
            .await
            .map_err(stored)?
            .is_none()
        {
            let id = derived_event_id(&["handover-delivered", &choice.root.to_string()]);
            self.post_status(&choice, id, HandoverState::Delivered, "Delivered / 已送达")
                .await?;
        }
        Ok(())
    }
}
