//! Only the authenticated machine path can originate a handover.
use super::*;
use senate_core::handover::*;
use sins::{Kind, NewEvent};

fn denied() -> PersonalError {
    PersonalError::Refused("Invalid or unauthorized handover / 交办无效或未获授权".into())
}
fn failed(e: ApiFailure) -> PersonalError {
    if refused(&e) {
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
            || goal.key.trim().is_empty()
            || goal.key.len() > 128
            || goal.goal.trim().is_empty()
            || goal.goal.len() > 8192
        {
            return Err(denied());
        }
        let h = Handover::new(source, &goal);
        let id = self.root_id(&committee, &h).await?;
        if self
            .store
            .get_by_id(&committee, &id)
            .await
            .map_err(stored)?
            .is_none()
        {
            let _turn = self.turn.lock().await;
            self.authorized(&h).await?;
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
            state: "created".into(),
        };
        if !self
            .store
            .bind_registry(&[(
                format!("{PREFIX}handover:{}", receipt.event),
                encode(&receipt)?,
            )])
            .await
            .map_err(stored)?
        {
            return Err(denied());
        }
        Ok(receipt)
    }
}

use senate_core::derived_ids::derived_event_id;
use senate_core::secretary_work::{
    SecretaryWorkOp, SecretaryWorkReply, SecretaryWorkRequest, WorkThread,
};

#[derive(Serialize, Deserialize, PartialEq, Eq)]
struct Choice {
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

    // Caller holds the desk turn. Historical receipts alone cannot prove authority.
    async fn authorized(&self, h: &Handover) -> Result<SecretaryGrant, PersonalError> {
        if !self.policy.enabled {
            return Err(PersonalError::Disabled);
        }
        if !matches!(self.team(&h.secretary,SecretaryWorkOp::Members).await?,SecretaryWorkReply::Members{members,..} if members.contains(&h.secretary)&&!members.contains(&h.source.session))
        {
            return Err(denied());
        }
        // This snapshot checks registration only. A dispatch still needs its
        // own grant, slot, chair check and execution permit.
        let active = ops::secretary_work::list_grants(&self.ops, &self.person()?)
            .await
            .map_err(failed)?;
        for grant in active {
            if grant.secretary == h.secretary
                && grant.expires_at > Utc::now()
                && let Some(mut line) = self.line(&grant.id).await?
                && line.line == LineState::Issued
                && let Some(batch) = self.batch(&line.batch).await?
                && batch.sources.contains(&h.source)
                && batch.lines.contains(&grant)
                && !self.chair_changed(&grant, &mut line).await?
            {
                return Ok(grant);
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
        let receipt = HandoverReceipt {
            committee: review.committee.clone(),
            thread: review.thread,
            event: root.id.clone(),
            digest: h.digest.clone(),
            state: "created".into(),
        };
        if self
            .store
            .registry_value(&format!("{PREFIX}handover:{}", root.id))
            .await
            .map_err(stored)?
            != Some(encode(&receipt)?)
        {
            return Err(denied());
        }
        Ok(Choice {
            root: root.id,
            review: review.clone(),
            handover: h,
        })
    }

    pub(super) async fn review_now(
        self,
        actor: SenatorName,
        review: Review,
        check: Arc<dyn DispatchCheck>,
    ) -> Result<ReviewReceipt, PersonalError> {
        let turn = self.turn.lock().await;
        let choice = self.verify_root(&review, &actor).await?;
        let grant = self.authorized(&choice.handover).await?;
        tokio::time::timeout(std::time::Duration::from_secs(2), check.before_send(&grant))
            .await
            .map_err(|_| denied())??;
        if grant.expires_at <= Utc::now() {
            return Err(denied());
        }
        let id = choice.item();
        let (state, text) = match &review.action {
            Decision::Accept => ("accepted", "Accepted / 已接手"),
            Decision::Refuse { reason } if !reason.trim().is_empty() && reason.len() <= 2048 => {
                ("refused", reason.as_str())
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
        let answer = NewEvent::new(
            review.committee.clone(),
            Kind::Answer,
            Address::senator(&actor),
            text,
        )
        .with_id(choice.answer())
        .to(Address::senator(&choice.handover.source.session))
        .in_thread(review.thread)
        .with_meta(
            STATUS,
            serde_json::json!({"root":choice.root,"state":state}),
        );
        let saved = procedure::invoke(
            &self.ops,
            &self.person()?,
            None,
            procedure::Write(review.committee, answer),
        )
        .await
        .map_err(failed)?;
        Ok(ReviewReceipt {
            item,
            answer: saved.event.seq,
        })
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
                .is_some_and(|b| b.sources.contains(&choice.handover.source))
            || self.verify_root(&choice.review, actor).await? != choice
            || self
                .store
                .get_by_id(&choice.review.committee, &choice.answer())
                .await
                .map_err(stored)?
                .is_none()
        {
            return Err(denied());
        }
        Ok(())
    }
}
