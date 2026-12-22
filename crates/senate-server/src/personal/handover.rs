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
