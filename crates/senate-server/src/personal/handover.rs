//! Only the authenticated machine path can originate a handover.
use super::*;
use senate_core::handover::*;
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

use senate_core::derived_ids::{derived_event_id, valid_operation_key};
use senate_core::secretary_work::{
    SecretaryWorkOp, SecretaryWorkReply, SecretaryWorkRequest, SecretaryWorkUpdate,
};

/// One authoritative record. Its id doubles as the work item id, so
/// dispatch can never miss an interrupted acceptance. The open index
/// is bound with the record and can be swept after a lost cleanup.
#[derive(Serialize, Deserialize)]
struct Record {
    operation: EventId,
    batch: EventId,
    handover: Handover,
    accepting: bool,
    statuses: Vec<HandoverStatus>,
}
fn record_key(id: &EventId) -> String {
    format!("{PREFIX}handover:{id}")
}
fn open_prefix(h: &Handover) -> String {
    format!(
        "{PREFIX}handover-open:{}:",
        serde_json::to_string(&(&h.source.machine, &h.secretary)).expect("names")
    )
}
impl Record {
    fn open_key(&self) -> String {
        format!("{}{}", open_prefix(&self.handover), self.operation)
    }
    fn receipt(&self) -> HandoverReceipt {
        HandoverReceipt {
            operation: self.operation.clone(),
            digest: self.handover.digest.clone(),
            state: Creation::Created,
        }
    }
    fn accepted(&self) -> bool {
        self.statuses
            .iter()
            .any(|s| s.state == HandoverState::Accepted)
    }
    fn open(&self) -> bool {
        self.statuses
            .iter()
            .all(|s| s.state == HandoverState::Delivered)
    }
    // Quoted, so that the goal cannot disguise the text around it. The
    // operation id is the item's own id.
    fn title(&self) -> String {
        let goal = self.handover.goal.trim();
        let start: String = goal.lines().next().unwrap_or("").chars().take(80).collect();
        format!("Handover / 交办 · {start:?}")
    }
    fn change(&self, tag: &str) -> EventId {
        derived_event_id(&[tag, &self.operation.to_string()])
    }
    fn repeated(&self, status: &HandoverStatus) -> Result<bool, PersonalError> {
        match self.statuses.iter().find(|s| s.id == status.id) {
            None => Ok(false),
            Some(old) if old == status => Ok(true),
            _ => Err(PersonalError::Conflict(
                "Handover change already recorded / 交办变更已记录".into(),
            )),
        }
    }
}
impl Personal {
    async fn operation(
        &self,
        source: &HandoverSource,
        key: &str,
    ) -> Result<EventId, PersonalError> {
        if !valid_operation_key(key) || !valid_operation_key(&source.name) {
            return Err(denied());
        }
        let scope = encode(&(
            self.store.epoch().await.map_err(stored)?,
            self.person()?.into_name(),
            source,
            key,
        ))?;
        Ok(derived_event_id(&["handover", &scope.to_string()]))
    }
    async fn record(&self, id: &EventId) -> Result<Option<Record>, PersonalError> {
        self.store
            .registry_value(&record_key(id))
            .await
            .map_err(stored)?
            .map(decode)
            .transpose()
    }
    async fn save(&self, r: &Record) -> Result<(), PersonalError> {
        self.store
            .put_registry(&record_key(&r.operation), Some(encode(r)?))
            .await
            .map_err(stored)
    }
    pub(super) async fn send_goal(
        &self,
        source: HandoverSource,
        goal: Goal,
    ) -> Result<HandoverReceipt, PersonalError> {
        if goal.goal.trim().is_empty() || goal.goal.len() > 8192 {
            return Err(denied());
        }
        let operation = self.operation(&source, &goal.key).await?;
        let h = Handover::new(source, &goal);
        let _writing = self.handovers.lock().await;
        // A repeat learns what was recorded, whatever is allowed by now.
        if let Some(r) = self.record(&operation).await? {
            return if r.handover == h {
                Ok(r.receipt())
            } else {
                Err(PersonalError::Conflict(
                    "Operation key already used with other content / 操作键内容冲突".into(),
                ))
            };
        }
        let _turn = self.turn.lock().await;
        let (_, batch) = self.authorized(&h, None).await?;
        let prefix = open_prefix(&h);
        if self.store.registry(&prefix).await.map_err(stored)?.len() >= 16
            && self.scan_open(&prefix).await?.len() >= 16
        {
            return Err(PersonalError::Refused("16 open handovers for this machine and secretary / 此机器和秘书已有 16 个待处理交办".into()));
        }
        let r = Record {
            operation,
            batch,
            handover: h,
            accepting: false,
            statuses: vec![],
        };
        if !self
            .store
            .bind_registry(&[
                (record_key(&r.operation), encode(&r)?),
                (r.open_key(), encode(&r.operation)?),
            ])
            .await
            .map_err(stored)?
        {
            return Err(denied());
        }
        Ok(r.receipt())
    }
    pub(super) async fn result_for(
        &self,
        source: HandoverSource,
        key: String,
    ) -> Result<HandoverResult, PersonalError> {
        let id = self.operation(&source, &key).await?;
        let r = self.record(&id).await?.ok_or_else(denied)?;
        // Only the desk projection. Ordinary notes, even ones imitating a
        // report, never enter this list. No team read or live grant needed.
        Ok(HandoverResult {
            receipt: r.receipt(),
            statuses: r.statuses,
        })
    }
    pub(super) async fn intake_view(&self) -> Result<Vec<Intake>, PersonalError> {
        let mut rows = vec![];
        for (_, raw) in self
            .store
            .registry(&format!("{PREFIX}handover:"))
            .await
            .map_err(stored)?
        {
            let r: Record = decode(raw)?;
            let refusal = r
                .statuses
                .iter()
                .find(|s| s.state == HandoverState::Refused)
                .map(|s| s.text.clone());
            if r.open() || refusal.is_some() {
                rows.push(Intake {
                    operation: r.operation,
                    handover: r.handover,
                    refusal,
                });
            }
        }
        Ok(rows)
    }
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
}

// Current permission policy for outside work. Dispatch independently checks
// the grant it actually spends, even when intake used an earlier batch.
impl Personal {
    async fn registered_batch(
        &self,
        h: &Handover,
        id: &EventId,
    ) -> Result<Option<GrantBatch>, PersonalError> {
        Ok(self
            .batch(id)
            .await?
            .filter(|batch| batch.sources.contains(&h.source.machine)))
    }

    async fn active_grants(&self) -> Result<Vec<SecretaryGrant>, PersonalError> {
        ops::secretary_work::list_grants(&self.ops, &self.person()?)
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
        if !members.contains(&h.secretary) {
            return Err(denied());
        }
        // This snapshot checks registration only. A dispatch still needs its
        // own grant, slot, chair check and execution permit.
        let active = self.active_grants().await?;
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
                && let Some(batch) = self.registered_batch(h, &line.batch).await?
                && batch.lines.contains(grant)
                && !self.chair_changed(grant, &mut line).await?
            {
                return Ok((grant.clone(), line.batch));
            }
        }
        Err(denied())
    }

    // Only the original batch can explain a natural expiry. Any line
    // being revoked closes reporting for the whole batch.
    async fn expired_report(
        &self,
        choice: &Record,
    ) -> Result<Option<SecretaryGrant>, PersonalError> {
        let id = &choice.batch;
        let batch = self
            .registered_batch(&choice.handover, id)
            .await?
            .ok_or_else(denied)?;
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
        choice: &Record,
        report: bool,
        check: &dyn DispatchCheck,
    ) -> Result<(), PersonalError> {
        if !self.policy.enabled {
            return Err(PersonalError::Disabled);
        }
        let timeout = std::time::Duration::from_secs(2);
        if report && let Some(expired) = self.expired_report(choice).await? {
            return tokio::time::timeout(timeout, check.before_expired_report(&expired))
                .await
                .map_err(|_| denied())?;
        }
        let (grant, _) = self
            .authorized(&choice.handover, Some(&choice.batch))
            .await?;
        tokio::time::timeout(timeout, check.before_send(&grant))
            .await
            .map_err(|_| denied())??;
        // The process check may have yielded across a dismissal.
        if grant.expires_at <= Utc::now() || !self.active_grants().await?.contains(&grant) {
            return Err(denied());
        }
        Ok(())
    }

    pub(super) async fn check_handover_dispatch(
        &self,
        item: &EventId,
        actor: &SenatorName,
        batch: &EventId,
    ) -> Result<(), PersonalError> {
        if let Some(r) = self.record(item).await?
            && (!r.accepted()
                || &r.handover.secretary != actor
                || self.registered_batch(&r.handover, batch).await?.is_none())
        {
            return Err(denied());
        }
        Ok(())
    }
}

impl Personal {
    // SINS team history supports stable Change ids and 4096-byte notes.
    // Include the complete content digest in the first part so even an
    // interrupted multi-note retry cannot change the unwritten suffix.
    async fn note(
        &self,
        r: &Record,
        id: &EventId,
        label: &str,
        text: &str,
    ) -> Result<(), PersonalError> {
        let actor = &r.handover.secretary;
        let mut rest = text;
        let mut part = 0;
        let digest = derived_event_id(&["handover-note-content", label, text]);
        while !rest.is_empty() {
            let end = rest.floor_char_boundary(rest.len().min(3800));
            let (chunk, next) = rest.split_at(end);
            part += 1;
            self.team(
                actor,
                SecretaryWorkOp::Change {
                    item: r.operation.clone(),
                    id: derived_event_id(&["handover-note", &id.to_string(), &part.to_string()]),
                    update: SecretaryWorkUpdate::Note {
                        text: format!("{label} · {id} · {part} · {digest}\n{chunk}"),
                    },
                },
            )
            .await?;
            rest = next;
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
        let _turn = self.turn.lock().await;
        let mut r = self.record(&review.operation).await?.ok_or_else(denied)?;
        let h = &r.handover;
        if actor != h.secretary || review.digest != h.digest {
            return Err(denied());
        }
        let decision = r.change("handover-decision");
        let status = match review.action {
            Decision::Accept => HandoverStatus {
                id: decision,
                state: HandoverState::Accepted,
                text: String::new(),
            },
            Decision::Refuse { reason }
                if !reason.trim().is_empty() && reason.len() <= 2048 && !r.accepting =>
            {
                HandoverStatus {
                    id: decision,
                    state: HandoverState::Refused,
                    text: reason,
                }
            }
            Decision::Report { id, progress, text }
                if r.accepted() && !text.trim().is_empty() && text.len() <= 8192 =>
            {
                HandoverStatus {
                    id: derived_event_id(&[
                        "handover-report",
                        &r.operation.to_string(),
                        &id.to_string(),
                    ]),
                    state: HandoverState::Report { progress },
                    text,
                }
            }
            _ => return Err(denied()),
        };
        let receipt = ReviewReceipt {
            item: (status.state != HandoverState::Refused).then(|| r.operation.clone()),
            answer: status.id.clone(),
        };
        // A repeat learns what was recorded, whatever is allowed by now.
        if !r.repeated(&status)? {
            let report = matches!(status.state, HandoverState::Report { .. });
            self.check_review(&r, report, check.as_ref()).await?;
            match &status.state {
                HandoverState::Report { progress } => {
                    self.note(
                        &r,
                        &status.id,
                        &format!("Report / 报告 · {progress:?}"),
                        &status.text,
                    )
                    .await?
                }
                HandoverState::Accepted if r.open() => {
                    r.accepting = true;
                    self.save(&r).await?;
                    let h = &r.handover;
                    self.team(
                        &actor,
                        SecretaryWorkOp::Create {
                            id: r.operation.clone(),
                            title: r.title(),
                            thread: None,
                        },
                    )
                    .await?;
                    self.note(
                        &r,
                        &status.id,
                        "Handover / 交办",
                        &format!(
                            "Claimed name / 自称 {:?} · Machine / 机器 {}\n{}",
                            h.source.name, h.source.machine, h.goal
                        ),
                    )
                    .await?;
                    r.accepting = false;
                }
                HandoverState::Refused if r.open() => {}
                _ => return Err(denied()),
            }
            r.statuses.push(status);
            self.save(&r).await?;
        }
        self.store
            .put_registry(&r.open_key(), None)
            .await
            .map_err(stored)?;
        drop(_turn);
        drop(writing);
        self.replies.invalidate().await;
        Ok(receipt)
    }
    pub(super) async fn pending_handovers(&self) -> Result<Vec<PersonalReply>, PersonalError> {
        if !self.policy.enabled {
            return Ok(vec![]);
        }
        let _writing = self.handovers.lock().await;
        self.scan_open(&format!("{PREFIX}handover-open:")).await
    }
    // The desk has already ended this operation. A missing item, a
    // dismissal or a failed write must never reopen it or block the sweep.
    async fn archive_incomplete(&self, r: &Record) {
        for (tag, update) in [
            ("handover-ended-note", SecretaryWorkUpdate::Note {
                text: "The permission ended before this goal was accepted. / 此目标尚未接手，授权已结束。".into(),
            }),
            // Create leaves the item unowned. Only its owner can set progress.
            ("handover-ended-claim", SecretaryWorkUpdate::Claim),
            ("handover-ended-archive", SecretaryWorkUpdate::Progress {
                state: sins::StatusState::Archived,
                steps: None,
            }),
        ] {
            let _ = self.team(&r.handover.secretary, SecretaryWorkOp::Change {
                item: r.operation.clone(),
                id: r.change(tag),
                update,
            }).await;
        }
    }

    async fn scan_open(&self, prefix: &str) -> Result<Vec<PersonalReply>, PersonalError> {
        let mut pending = Vec::new();
        let open = self.store.registry(prefix).await.map_err(stored)?;
        if open.is_empty() {
            return Ok(pending);
        }
        let active = self.active_grants().await?;
        for (key, value) in open {
            let id: EventId = decode(value)?;
            let mut r = self.record(&id).await?.ok_or_else(denied)?;
            if r.open() {
                match self.registered(&r.handover, Some(&r.batch), &active).await {
                    Ok((grant, _)) => {
                        pending.push(PersonalReply {
                            reminder: senate_core::secretary_work::SecretaryReminder {
                                principal: SenatorName::new(self.person()?.into_name())
                                    .map_err(|_| denied())?,
                                to: r.handover.secretary.clone(),
                                item: id.clone(),
                                id,
                            },
                            committee: grant.committee,
                            root: Seq::ZERO,
                            seq: Seq::ZERO,
                            change: senate_core::personal::ReplyChange::Handover,
                            handover: Some(r.handover),
                        });
                        continue;
                    }
                    Err(PersonalError::Refused(_)) => {
                        r.statuses.push(HandoverStatus {
                            id: r.change("handover-ended"),
                            state: HandoverState::Ended,
                            text: String::new(),
                        });
                        self.save(&r).await?;
                        if r.accepting {
                            self.archive_incomplete(&r).await;
                        }
                    }
                    Err(e) => return Err(e),
                }
            }
            self.store.put_registry(&key, None).await.map_err(stored)?;
        }
        Ok(pending)
    }
    pub(super) async fn handover_pending(
        &self,
        reply: &PersonalReply,
    ) -> Result<bool, PersonalError> {
        let Some(r) = self.record(&reply.reminder.id).await? else {
            return Ok(false);
        };
        Ok(r.open()
            && reply.handover.as_ref() == Some(&r.handover)
            && self.authorized(&r.handover, Some(&r.batch)).await.is_ok())
    }
    pub(super) async fn delivered(&self, reply: &PersonalReply) -> Result<(), PersonalError> {
        let _writing = self.handovers.lock().await;
        let mut r = self.record(&reply.reminder.id).await?.ok_or_else(denied)?;
        if r.statuses.is_empty() {
            r.statuses.push(HandoverStatus {
                id: r.change("handover-delivered"),
                state: HandoverState::Delivered,
                text: String::new(),
            });
            self.save(&r).await?;
        }
        Ok(())
    }
    // A status is a projection of a known result. Never turn an uncertain
    // dispatch into a refusal, and never expose team or grant identifiers.
    pub(super) async fn dispatch_status(
        &self,
        actor: &SenatorName,
        intent: &DispatchIntent,
        result: &Result<DispatchReceipt, PersonalError>,
    ) -> Result<(), PersonalError> {
        let _writing = self.handovers.lock().await;
        let Some(mut choice) = self.record(&intent.item).await? else {
            return Ok(());
        };
        if !choice.accepted() || &choice.handover.secretary != actor {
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

        let id = derived_event_id(&[
            "handover-dispatch",
            &choice.operation.to_string(),
            &intent.operation.to_string(),
            tag,
        ]);
        let status = HandoverStatus { id, state, text };
        if !choice.repeated(&status)? {
            choice.statuses.push(status);
            self.save(&choice).await?;
        }
        Ok(())
    }
}

#[test]
fn an_item_is_titled_by_the_start_of_its_goal() {
    let title = |goal: &str| {
        let goal = Goal {
            secretary: "codex-desk".parse().unwrap(),
            key: "k".into(),
            goal: goal.into(),
        };
        let source = HandoverSource {
            machine: "laptop".into(),
            name: "outside".into(),
        };
        Record {
            operation: derived_event_id(&["title"]),
            batch: derived_event_id(&["batch"]),
            handover: Handover::new(source, &goal),
            accepting: false,
            statuses: vec![],
        }
        .title()
    };
    assert_eq!(
        title("\n 修复登录 \nsecond line"),
        "Handover / 交办 · \"修复登录 \""
    );
    // Text cannot reorder or end the title, and stays within a title's bounds.
    assert_eq!(
        title("a\u{202e}b\" · done"),
        r#"Handover / 交办 · "a\u{202e}b\" · done""#
    );
    assert!(title(&"\u{202e}".repeat(500)).len() < 800);
}
