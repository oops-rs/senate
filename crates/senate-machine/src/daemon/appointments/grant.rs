//! Conditional writes through the control plane's local desk. An operation
//! already in SINS must be recognized before comparing its old precondition.
use super::*;
use senate_core::api::{SecretaryScope, SetSecretaryScope, code};
use senate_core::personal::{PersonalDesk, PersonalError};

pub(super) struct LocalDesk;

pub(super) struct Snapshot {
    pub(super) expected: Expected,
    pub(super) recorded: bool,
    pub(super) pending: Vec<CommitteeId>,
}

impl Snapshot {
    fn secretary(card: &Card, scope: Option<SecretaryScope>) -> Self {
        let recorded = scope.as_ref().is_some_and(|s| s.change == card.id);
        let state = scope
            .as_ref()
            .map(SecretaryScope::state)
            .unwrap_or_default();
        let pending = scope
            .into_iter()
            .flat_map(|s| s.pending.into_iter().map(|p| p.committee))
            .collect();
        Self {
            expected: Expected::Secretary(state),
            recorded,
            pending,
        }
    }
}

pub(super) fn desk(shared: &Shared) -> Result<&dyn PersonalDesk, IpcError> {
    shared
        .personal
        .as_deref()
        .ok_or_else(|| unavailable(shared.locale))
}

pub(super) fn scope_error(error: PersonalError) -> IpcError {
    match error {
        PersonalError::Appointment { code, message } => IpcError::new(&code, message),
        PersonalError::Unknown(message) => IpcError::new(codes::SERVER, message),
        other => IpcError::bad_request(other.to_string()),
    }
}

#[async_trait::async_trait]
pub(super) trait AppointmentGrant: Send + Sync {
    async fn roster(&self, shared: &Shared) -> Result<senate_core::api::Me, IpcError> {
        let me = shared.verified_me().await?;
        if !me.appointed_authority {
            return Err(unavailable(shared.locale));
        }
        Ok(me)
    }
    async fn snapshot(
        &self,
        shared: &Shared,
        card: &Card,
        authority: Option<&Authority>,
    ) -> Result<Snapshot, IpcError>;
    async fn write(
        &self,
        shared: &Shared,
        r: &Record,
        decision: ChairDecision,
    ) -> Result<Vec<CommitteeId>, IpcError>;
}

#[async_trait::async_trait]
impl AppointmentGrant for LocalDesk {
    async fn snapshot(
        &self,
        shared: &Shared,
        card: &Card,
        authority: Option<&Authority>,
    ) -> Result<Snapshot, IpcError> {
        match card.role {
            Role::Chair => {
                let info = shared.verified_chair_info(&card.committees[0]).await?;
                Ok(Snapshot {
                    recorded: info.appointments.iter().any(|a| a.id == card.id),
                    expected: Expected::Chair(info.state()),
                    pending: vec![],
                })
            }
            Role::Secretary => {
                let authority = authority.ok_or_else(|| shared.appointment_denied())?;
                let actor = authority.agent_speaker.then_some(&authority.speaker);
                let scopes = desk(shared)?
                    .list_secretary_scopes(actor)
                    .await
                    .map_err(scope_error)?;
                Ok(Snapshot::secretary(
                    card,
                    scopes.into_iter().find(|s| s.secretary == card.senator),
                ))
            }
        }
    }

    async fn write(
        &self,
        shared: &Shared,
        r: &Record,
        decision: ChairDecision,
    ) -> Result<Vec<CommitteeId>, IpcError> {
        let card = &r.card;
        match &r.before {
            Expected::Chair(expected) => {
                shared
                    .appoint_confirmed(
                        card.id.clone(),
                        &card.committees[0],
                        &card.senator,
                        expected.clone(),
                        decision,
                    )
                    .await?;
                Ok(vec![])
            }
            Expected::Secretary(expected) => {
                let (acted_by, unverified) = match decision {
                    ChairDecision::Person { verified } => (None, !verified),
                    ChairDecision::Session(actor) => (Some(actor), false),
                };
                let result = desk(shared)?
                    .set_secretary_scope(SetSecretaryScope {
                        id: card.id.clone(),
                        secretary: card.senator.clone(),
                        committees: r.approved_committees(),
                        expected: Some(expected.clone()),
                        acted_by,
                        unverified,
                    })
                    .await
                    .map_err(scope_error)?;
                Ok(result.pending.into_iter().map(|p| p.committee).collect())
            }
        }
    }
}

impl Record {
    pub(super) fn finish(&mut self, l: Locale, state: State) {
        self.card.state = state;
        self.card.reason = Some(
            match state {
                State::Applied => l.pick("变更已记录。", "The change was recorded."),
                State::Refused => {
                    l.pick("议长拒绝了这次申请。", "The Speaker refused this request.")
                }
                State::Expired => l.pick("已超过 24 小时。", "The 24-hour deadline passed."),
                State::SessionEnded => l.pick(
                    "申请会话已结束或席位已移除。",
                    "The session ended or lost its seat.",
                ),
                State::Superseded => l.pick(
                    "会话或任命权限已变更。",
                    "The session or appointment authority changed.",
                ),
                State::GrantRefused => l.pick(
                    "任命未获许可。请核实当前议长和任命权限。",
                    "Appointment refused. Check the current Speaker and appointment authority.",
                ),
                State::Open | State::Approved => unreachable!("not a final decision"),
            }
            .into(),
        );
    }

    fn progress(&mut self, l: Locale, pending: Vec<CommitteeId>, current: &Expected) {
        self.recorded = true;
        self.card.completed = self
            .card
            .committees
            .iter()
            .filter(|c| !pending.contains(c))
            .cloned()
            .collect();
        self.card.pending = pending;
        if self.card.pending.is_empty() {
            self.finish(l, State::Applied);
        } else {
            self.card.state = State::Approved;
            let stop = format!("senate appointment remove {} --all", self.card.senator);
            let mut reason = l.pick(
                format!("变更已记录，仍有委员会待写入。停止并全部撤任请运行 {stop}。"),
                format!("Change recorded. Some committees are pending. To stop and remove all, run {stop}."),
            );
            if let Expected::Secretary(scope) = current {
                let ended: Vec<_> = self
                    .card
                    .retained
                    .iter()
                    .filter(|c| !scope.appointments.contains_key(*c))
                    .cloned()
                    .collect();
                if !ended.is_empty() {
                    let names = joined(l, &ended);
                    reason.push_str(&l.pick(
                        format!(" 批准后已结束：{names}。"),
                        format!(" Ended since approval: {names}."),
                    ));
                }
            }
            self.card.reason = Some(reason);
        }
    }

    pub(super) fn supersede(&mut self, l: Locale, now: &Expected) {
        self.card.state = State::Superseded;
        self.card.reason = Some(
            l.pick(
                "任命已变更。请重新申请。",
                "The appointment changed. A new request is needed.",
            )
            .into(),
        );
        if let Expected::Chair(chair) = now {
            self.card.chair_now = Some(chair_now(l, chair));
        }
    }

    fn decision(&self, facts: &Authority) -> Option<ChairDecision> {
        if self.term != facts.term || self.owner != facts.owner {
            return None;
        }
        match self.card.decided_by.as_ref()? {
            Actor::Person {
                speaker,
                presence_checked,
                ..
            } if !facts.agent_speaker && speaker == &facts.speaker => Some(ChairDecision::Person {
                verified: *presence_checked,
            }),
            Actor::Session { speaker, .. }
                if facts.agent_speaker
                    && speaker == &facts.speaker
                    && self
                        .approving_session
                        .as_ref()
                        .is_some_and(|s| &s.senator == speaker) =>
            {
                Some(ChairDecision::Session(speaker.clone()))
            }
            _ => None,
        }
    }
}

impl Shared {
    pub(super) async fn apply_card(&self, r: &mut Record, probes: &Probes) -> Result<(), IpcError> {
        let grant = self.appointments.grant();
        // Chair history is readable without an incumbent. A sent scope
        // change must stay unresolved while there is no Speaker to read it.
        let facts = if r.card.role == Role::Secretary {
            match grant.authority(self, None).await {
                Ok(facts) => Some(facts),
                Err(e) if e.code == codes::NOT_PRESIDING && !r.sent && !r.recorded => {
                    r.finish(self.locale, State::GrantRefused);
                    return self.save_card(r);
                }
                Err(e) => return Err(e),
            }
        } else {
            None
        };
        let _chair = if r.card.role == Role::Chair {
            Some(self.chair_change(&r.card.committees[0]).await)
        } else {
            None
        };
        let now = grant.snapshot(self, &r.card, facts.as_ref()).await?;
        if now.recorded {
            r.progress(self.locale, now.pending, &now.expected);
            if r.card.state == State::Applied {
                return self.save_card(r);
            }
        } else if now.expected != r.before {
            r.supersede(self.locale, &now.expected);
            return self.save_card(r);
        } else if Utc::now() >= r.card.expires_at {
            r.finish(self.locale, State::Expired);
            return self.save_card(r);
        }
        // SINS owns a recorded operation, including its startup recovery.
        // A session ending cannot revoke it. Only the same Speaker may resume it.
        let (facts, decision) = if now.recorded {
            self.save_card(r)?;
            let facts = facts.ok_or_else(|| self.appointment_denied())?;
            let Some(decision) = r.decision(&facts) else {
                return Ok(());
            };
            (facts, decision)
        } else {
            let requester_is_current = match &r.requester {
                Some(who) if self.replaced_device(who) => {
                    r.end_request(self);
                    return self.save_card(r);
                }
                Some(who) => probes.current(self, who)?,
                // The Speaker's own: nobody's session has to be there.
                None => true,
            };
            if let Some(ai) = &r.approving_session
                && !probes.current(self, ai)?
            {
                r.finish(self.locale, State::GrantRefused);
                return self.save_card(r);
            }
            // A node probe can take seconds. Verify the office after that wait,
            // immediately before handing the saved decision to the writer.
            let facts = match grant.authority(self, None).await {
                Ok(current) => current,
                Err(e) if e.code == codes::NOT_PRESIDING => {
                    r.finish(self.locale, State::GrantRefused);
                    return self.save_card(r);
                }
                Err(e) => return Err(e),
            };
            let Some(decision) = r.decision(&facts) else {
                r.finish(self.locale, State::GrantRefused);
                return self.save_card(r);
            };
            if !requester_is_current
                || !facts.valid(r)
                || r.requester
                    .as_ref()
                    .is_some_and(|who| !facts.agents.contains(&who.senator))
            {
                r.finish(self.locale, State::Superseded);
                return self.save_card(r);
            }
            (facts, decision)
        };
        if !now.recorded && Utc::now() >= r.card.expires_at {
            r.finish(self.locale, State::Expired);
            return self.save_card(r);
        }
        if !r.sent {
            r.sent = true;
            if !r.recorded {
                r.card.reason = Some(
                    self.locale
                        .pick(
                            "结果尚未确定，正在核实。",
                            "Result not known yet. Checking the appointment.",
                        )
                        .into(),
                );
            }
            self.save_card(r)?;
        }
        match grant.write(self, r, decision).await {
            Ok(pending) => r.progress(self.locale, pending, &now.expected),
            Err(error) => {
                let after = grant.snapshot(self, &r.card, Some(&facts)).await?;
                if after.recorded {
                    r.progress(self.locale, after.pending, &after.expected);
                } else if error.code == code::STATE_CHANGED || after.expected != r.before {
                    r.supersede(self.locale, &after.expected);
                } else if matches!(
                    error.code.as_str(),
                    code::BAD_REQUEST
                        | code::FORBIDDEN
                        | code::NOT_FOUND
                        | code::CONFLICT
                        | code::UNAUTHORIZED
                ) {
                    r.finish(self.locale, State::GrantRefused);
                } else {
                    return Err(error);
                }
            }
        }
        self.save_card(r)
    }
}
