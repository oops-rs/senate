//! Private Speaker desk. One writer sequences decisions and recovery on this control plane. Never hold the SQLite lock over I/O.
use super::*;
use crate::ipc::{
    AppointmentAction as Action, AppointmentActor as Actor, AppointmentCard as Card,
    AppointmentDecision as Decision, AppointmentRole as Role, AppointmentState as State,
};
use crate::state::appointments::{Expected, Identity, Record};
use chrono::Utc;
use serde::{Deserialize, Serialize};
#[cfg(test)]
use std::sync::OnceLock;
mod grant;
mod probes;
use grant::{AppointmentGrant, LocalDesk};
use probes::Probes;

const LIFETIME: chrono::Duration = chrono::Duration::hours(24);

pub(super) fn unavailable(l: Locale) -> IpcError {
    IpcError::new(
        ipc::APPOINTMENTS_OFF,
        l.pick("任命规则尚未开启。", "Appointment rules are turned off."),
    )
}

#[derive(Default)]
pub(super) struct Desk {
    writer: Arc<tokio::sync::Mutex<()>>,
    nodes: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    #[cfg(test)]
    provider: OnceLock<Box<dyn AppointmentGrant>>,
}

impl Shared {
    pub(super) fn appointments_enabled(&self) -> bool {
        #[cfg(test)]
        if self.appointments.provider.get().is_some() {
            return true;
        }
        self.machines.require_appointed.load(Ordering::SeqCst)
    }
}

impl Desk {
    fn grant(&self) -> &dyn AppointmentGrant {
        #[cfg(test)]
        if let Some(provider) = self.provider.get() {
            return provider.as_ref();
        }
        &LocalDesk
    }
}

struct Authority {
    owner: String,
    speaker: SenatorName,
    agent_speaker: bool,
    term: String,
    held: Vec<CommitteeId>,
    archived: Vec<CommitteeId>,
    agents: Vec<SenatorName>,
}

impl Identity {
    fn same_session(&self, other: &Self) -> bool {
        self.id == other.id && self.senator == other.senator && self.device == other.device
    }
}

impl Record {
    fn end_request(&mut self, shared: &Shared) {
        self.finish(shared.locale, State::SessionEnded);
        if self
            .requester
            .as_ref()
            .is_some_and(|who| shared.replaced_device(who))
        {
            self.card.reason = Some(
                shared
                    .locale
                    .pick(
                        "申请机器已由另一台设备替换。",
                        "A different device replaced the requesting machine.",
                    )
                    .into(),
            );
        }
    }

    fn display(mut self, l: Locale) -> Card {
        self.card.quoted_alias = self.alias.map(|s| {
            let text = quote(&s);
            l.pick(
                format!("会话自取名「{text}」"),
                format!("Session’s chosen name “{text}”"),
            )
        });
        if let Some(note) = self.note {
            let text = quote(&note);
            self.card.quoted_note = Some(l.pick(
                format!("申请者说明「{text}」"),
                format!("Requester’s note “{text}”"),
            ));
        }
        self.card
    }

    fn approved_committees(&self) -> Vec<CommitteeId> {
        let mut all = self.card.retained.clone();
        if !self.card.removal {
            all.extend_from_slice(&self.card.committees);
        }
        all.sort();
        all
    }
}

/// Why an appointment call is refused, for the person or agent reading it.
enum Why {
    NoSpeaker,
    /// Who the Speaker is.
    Speaker(String),
    /// An agent's session asked for what only a person decides.
    Agent,
    NotYours,
    Session,
    NoRequest,
    OwnRequest,
}

impl dyn AppointmentGrant + '_ {
    async fn authority(
        &self,
        shared: &Shared,
        senator: Option<&SenatorName>,
    ) -> Result<Authority, IpcError> {
        let me = self.roster(shared).await?;
        let office = me
            .office
            .as_ref()
            .ok_or_else(|| shared.appointment_refused(&Why::NoSpeaker))?;
        // A person seated in the parent Senate presides here too, as SINS
        // decides it. An agent of another Senate does not.
        if office.desk_owner().is_none() {
            return Err(shared.appointment_refused(&Why::Speaker(office.speaker.to_string())));
        }
        if senator.is_some_and(|s| !me.agents.contains(s)) {
            return Err(shared.appointment_refused(&Why::NotYours));
        }
        if !me.person_kind.is_person() || me.person != shared.config.person || me.epoch.is_empty() {
            return Err(shared.appointment_denied());
        }
        let speaker = desk_decision::actor(&me)
            .ok_or_else(|| shared.appointment_refused(&Why::Speaker(office.speaker.to_string())))?;
        let held = me
            .committees
            .iter()
            .filter(|c| {
                !me.archived.contains(c)
                    && !me.private.iter().any(|p| &p.committee == *c && p.private)
            })
            .cloned()
            .collect();
        Ok(Authority {
            owner: me.person.to_string(),
            term: format!("{}/{}/{}", me.senate_path(), me.epoch, speaker),
            speaker,
            agent_speaker: office.kind == senate_core::SenatorKind::Agent,
            held,
            archived: me.archived,
            agents: me.agents,
        })
    }
}

#[derive(Serialize, Deserialize)]
pub(super) struct ProbeReply {
    pub(super) session: Option<Probe>,
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Probe {
    senator: SenatorName,
    incarnation: u64,
    live: bool,
    committee: Option<CommitteeId>,
}

#[derive(Clone)]
enum Caller {
    Person {
        checked: bool,
        machine: Option<String>,
    },
    Session(Identity),
}

impl Front {
    #[cfg(target_os = "macos")]
    pub(super) async fn appointment_reason(&self, d: &Decision) -> Result<String, IpcError> {
        let shared = self.primary();
        let (id, verb) = match d {
            Decision::Approve { id } => (id, shared.locale.pick("同意", "Approve")),
            Decision::Refuse { id } => (id, shared.locale.pick("拒绝", "Refuse")),
            Decision::AllowRetry { id } => (
                id,
                shared.locale.pick("允许再次申请", "Allow another request"),
            ),
            _ => return Err(shared.appointment_denied()),
        };
        // The node has no journal. Fetch the control plane's own question
        // after origin verification and before asking for human presence.
        let card = if self.hub.is_some() {
            let reply = self
                .person_appointment(
                    Decision::Show { id: id.clone() },
                    false,
                    shared.machines.local(),
                )
                .await;
            if let Some(e) = reply.error {
                return Err(e);
            }
            serde_json::from_value::<Vec<Card>>(
                reply.result.ok_or_else(|| shared.appointment_denied())?,
            )
            .map_err(IpcError::internal)?
            .pop()
            .filter(|c| &c.id == id)
            .ok_or_else(|| shared.appointment_denied())?
        } else {
            shared.record(id)?.display(shared.locale)
        };
        let alias = card
            .quoted_alias
            .map(|name| format!(" · {name}"))
            .unwrap_or_default();
        Ok(format!("{verb} · {}{alias} · {id}", card.question))
    }

    pub(super) async fn appointment_session(
        &self,
        peer: Option<u32>,
        selector: SessionSelector,
        action: Action,
    ) -> Reply {
        let Ok((shared, session)) = self.verified_session(peer, &selector, codes::NO_SESSION)
        else {
            return Reply::err(self.no_session_authority(codes::NO_SESSION));
        };
        if !session.is_live()
            || Shared::is_managed_acp(&session)
            || selector == SessionSelector::default()
        {
            return Reply::err(self.no_session_authority(codes::NO_SESSION));
        }
        if let Some(hub) = &self.hub {
            return hub
                .call(
                    &Request::AppointmentRelay {
                        session_id: session.session_id,
                        incarnation: session.incarnation,
                        action,
                    },
                    true,
                )
                .await;
        }
        let who = Identity {
            id: session.session_id,
            incarnation: session.incarnation,
            senator: session.agent,
            machine: shared.machines.local().into(),
            device: None,
        };
        shared.appointment_call(Caller::Session(who), action).await
    }

    async fn appointment_overview(
        &self,
        machine: &str,
    ) -> Result<ipc::AppointmentOverview, IpcError> {
        let shared = self.primary();
        let me = shared.verified_me().await?;
        if !me.office.as_ref().is_some_and(|o| {
            o.kind == senate_core::SenatorKind::Person && o.speaker.name().name() == &me.person
        }) {
            return Err(shared.appointment_denied());
        }
        let key = personal_readers::scope(&me);
        let scopes = if me.appointed_authority {
            grant::desk(shared)?
                .list_secretary_scopes(None)
                .await
                .map_err(grant::scope_error)?
                .into_iter()
                .filter(|s| !s.committees.is_empty() || !s.pending.is_empty())
                .map(|s| ipc::AppointmentScope {
                    senator: s.secretary,
                    committees: s.committees.into_iter().map(|(c, _)| c).collect(),
                    pending: s.pending.into_iter().map(|p| p.committee).collect(),
                })
                .collect()
        } else {
            vec![]
        };
        Ok(ipc::AppointmentOverview {
            pending: shared
                .store
                .chair_rollout(&key)
                .map_err(internal)?
                .is_some(),
            key,
            enabled: me.appointed_authority,
            machine: shared.machines.local().into(),
            local: machine == shared.machines.local(),
            presence_required: self.user_presence_auth,
            scopes,
        })
    }

    pub(super) async fn appointment_desk(&self, decision: Decision) -> Reply {
        let shared = self.primary();
        let origin = approval_guard::VERIFIED_ORIGIN
            .try_with(|o| *o)
            .unwrap_or("");
        if !matches!(origin, "app" | "person-terminal") {
            return Reply::err(shared.appointment_refused(&Why::Agent));
        }
        self.person_appointment(decision, self.user_presence_auth, shared.machines.local())
            .await
    }

    pub(super) async fn person_appointment(
        &self,
        decision: Decision,
        checked: bool,
        machine: &str,
    ) -> Reply {
        let shared = self.primary();
        if !checked
            && self.user_presence_auth
            && !matches!(
                decision,
                Decision::Overview
                    | Decision::ReviewRules
                    | Decision::List
                    | Decision::Show { .. }
                    | Decision::ReviewRemoval { .. }
                    | Decision::ReviewAddition { .. }
            )
        {
            return Reply::err(shared.appointment_denied());
        }
        if let Some(hub) = &self.hub {
            return machines::USER_VERIFIED
                .scope(
                    checked,
                    hub.call(&Request::AppointmentDesk { decision }, false),
                )
                .await;
        }
        match decision {
            Decision::ReviewRules => return wrap(self.chair_review().await),
            Decision::Overview => return wrap(self.appointment_overview(machine).await),
            _ => {}
        }
        shared
            .appointment_call(
                Caller::Person {
                    checked,
                    machine: Some(quote(machine)),
                },
                Action::Desk { decision },
            )
            .await
    }
}

impl Shared {
    /// [`Self::appointment_denied`] when it is known what is wrong, with what
    /// to do about it.
    fn appointment_refused(&self, why: &Why) -> IpcError {
        let l = self.locale;
        let message = match why {
            Why::NoSpeaker => l.pick(
                "这个 Senate 没有议长，无人能决定任命。请在 senate.toml 的 [local] 中设置 speaker。".into(),
                "This Senate has no Speaker, so nobody can decide appointments. Set speaker under [local] in senate.toml.".into(),
            ),
            Why::Speaker(who) => l.pick(
                format!("只有议长 {who} 能决定任命。"),
                format!("Only the Speaker, {who}, can decide appointments."),
            ),
            Why::Agent => l.pick(
                "这条命令来自代理的会话，代理不能决定任命。请在 Senate 应用中处理，或在代理之外的终端里运行。".into(),
                "This came from an agent's session, and an agent cannot decide appointments. Use the Senate app, or a terminal outside any agent.".into(),
            ),
            Why::NotYours => l.pick(
                "这个 Senate 还不认识此会话的代理。请先在该会话里发一条消息，然后重试。".into(),
                "This Senate does not know this session's agent yet. Send a prompt in that session, then try again.".into(),
            ),
            Why::Session => l.pick(
                "申请的会话已结束或已重启。请在当前会话里重新申请。".into(),
                "The session that asked has ended or restarted. Ask again from the current one.".into(),
            ),
            Why::NoRequest => l.pick(
                "没有这个任命申请，或它不属于你。用 `senate appointment list` 查看待处理的申请。".into(),
                "There is no such appointment request, or it is not yours. `senate appointment list` shows the open ones.".into(),
            ),
            Why::OwnRequest => l.pick(
                "会话不能批准自己的申请。".into(),
                "A session cannot decide its own request.".into(),
            ),
        };
        IpcError::new(codes::NOT_PRESIDING, message)
    }

    fn appointment_denied(&self) -> IpcError {
        IpcError::new(codes::NOT_PRESIDING,self.locale.pick(
            "无法核实此会话或任命权限。只有当前 Speaker 能答复。",
            "Cannot verify the session or appointment authority. Only the current Speaker can decide.",
        ))
    }

    pub(super) fn appointment_probe(&self, id: &str) -> Result<Option<Probe>, IpcError> {
        if !self.appointments_enabled() {
            return Err(unavailable(self.locale));
        }
        let Some(s) = self.store.session(id).map_err(internal)? else {
            return Ok(None);
        };
        if Self::is_managed_acp(&s)
            || (self.store.session_host(id).map_err(internal)?.is_some()
                && self.store.stopped_on_purpose(&s.agent).map_err(internal)?)
        {
            return Ok(None);
        }
        // Pause and restart record a pause before stopping the process.
        // Hibernation additionally pins the exact sleeping session.
        if s.state == SessionState::Ended
            && !self
                .store
                .paused(&s.agent)
                .map_err(internal)?
                .is_some_and(|p| p.sleep_session.as_deref().is_none_or(|sleep| sleep == id))
        {
            return Ok(None);
        }
        Ok(Some(Probe {
            live: s.is_live(),
            committee: s.committee().cloned(),
            senator: s.agent,
            incarnation: s.incarnation,
        }))
    }

    async fn probe_appointment(
        &self,
        machine: &str,
        device: Option<&str>,
        id: &str,
    ) -> Result<Option<Probe>, IpcError> {
        let connection = self.machines.appointment_connection(machine);
        if connection.as_ref().map(|(id, _)| id.as_str()) != device || device.is_none() {
            return Err(self.offline_appointment());
        }
        let limit = Duration::from_secs(5);
        // call_node times the reply only. Bound a full outbound queue too.
        let reply = tokio::time::timeout(
            limit,
            self.machines.call_node(
                machine,
                Request::AppointmentProbe {
                    session_id: id.into(),
                },
                (false, true),
                limit,
            ),
        )
        .await
        .map_err(|_| self.offline_appointment())??;
        if connection != self.machines.appointment_connection(machine) || !reply.ok {
            return Err(self.offline_appointment());
        }
        serde_json::from_value::<ProbeReply>(
            reply.result.ok_or_else(|| self.offline_appointment())?,
        )
        .map(|r| r.session)
        .map_err(IpcError::internal)
    }

    fn offline_appointment(&self) -> IpcError {
        IpcError::new(
            codes::MACHINE_OFFLINE,
            self.locale.pick(
                "暂时无法核实会话。",
                "Cannot verify this session right now.",
            ),
        )
    }

    pub(super) async fn node_appointment(
        self: &Arc<Self>,
        node: &str,
        id: String,
        incarnation: u64,
        action: Action,
    ) -> Reply {
        if !self.appointments_enabled() {
            return Reply::err(unavailable(self.locale));
        }
        let Some((device, _)) = self.machines.appointment_connection(node) else {
            return Reply::err(self.offline_appointment());
        };
        let gate = lock(&self.appointments.nodes)
            .entry(node.to_owned())
            .or_default()
            .clone();
        let one = gate.lock().await;
        let probe = match self.probe_appointment(node, Some(&device), &id).await {
            Ok(Some(p)) if p.live && p.incarnation == incarnation => p,
            Ok(_) => return Reply::err(self.appointment_refused(&Why::Session)),
            Err(e) => return Reply::err(e),
        };
        drop(one);
        let who = Identity {
            id,
            device: Some(device),
            machine: node.into(),
            incarnation: probe.incarnation,
            senator: probe.senator,
        };
        self.appointment_call(Caller::Session(who), action).await
    }

    async fn appointment_call(self: &Arc<Self>, caller: Caller, action: Action) -> Reply {
        if !self.appointments_enabled() {
            return Reply::err(unavailable(self.locale));
        }
        // A dropped socket must not cancel an in-flight write and release the lock.
        let shared = self.clone();
        tokio::spawn(async move {
            match (caller, action) {
                (
                    Caller::Session(who),
                    Action::Chair {
                        id,
                        committee,
                        senator,
                    },
                ) => wrap(
                    shared
                        .secretary_appoints(&who, id, &committee, &senator)
                        .await,
                ),
                (caller, action) => wrap(shared.handle_appointment(caller, action).await),
            }
        })
        .await
        .unwrap_or_else(|e| Reply::err(IpcError::internal(e)))
    }

    fn save_card(&self, r: &Record) -> Result<(), IpcError> {
        self.store.save_appointment(r)?;
        self.publish(WatchEvent::Roles);
        Ok(())
    }

    fn record(&self, id: &EventId) -> Result<Record, IpcError> {
        self.store
            .appointment(id)?
            .ok_or_else(|| self.appointment_refused(&Why::NoRequest))
    }

    async fn refresh_card(&self, r: &mut Record, probes: &Probes) -> Result<(), IpcError> {
        if r.card.state != State::Open {
            return Ok(());
        }
        let ended = if let Some(who) = &r.requester
            && Utc::now() < r.card.expires_at
        {
            !probes.current(self, who)?
                || !self
                    .appointments
                    .grant()
                    .roster(self)
                    .await?
                    .agents
                    .contains(&who.senator)
        } else {
            false
        };
        if ended {
            r.end_request(self);
        } else if Utc::now() >= r.card.expires_at {
            r.finish(self.locale, State::Expired)
        } else {
            return Ok(());
        }
        self.save_card(r)
    }

    async fn sweep_open_card(&self, r: &mut Record, probes: &Probes) -> Result<(), IpcError> {
        if r.card.removal && Utc::now() < r.card.expires_at {
            let grant = self.appointments.grant();
            let facts = grant.authority(self, None).await?;
            let current = grant.snapshot(self, &r.card, Some(&facts)).await?;
            self.refresh_removal(r, &facts, &current.expected)?;
            return Ok(());
        }
        self.refresh_card(r, probes).await
    }

    async fn handle_appointment(
        &self,
        caller: Caller,
        action: Action,
    ) -> Result<Vec<Card>, IpcError> {
        let session = match &caller {
            Caller::Session(who) => Some(who),
            Caller::Person { .. } => None,
        };
        let id = match &action {
            Action::Desk {
                decision: Decision::Approve { id },
            } => Some(id),
            _ => None,
        };
        let listing = matches!(
            &action,
            Action::Desk {
                decision: Decision::List
            }
        );
        let (_guard, probes, _) = self.prepare(session, id, None, listing).await?;
        if let Some(who) = session {
            probes.live(self, who)?;
        }
        let decision = match action {
            Action::Request {
                role,
                committees,
                note,
            } => {
                let Caller::Session(who) = caller else {
                    return Err(self.appointment_denied());
                };
                return self
                    .request_card(who, role, committees, note, probes)
                    .await
                    .map(|c| vec![c]);
            }
            Action::Status { id } => {
                let mut r = self.record(&id)?;
                if !matches!(caller, Caller::Session(ref who) if r.requester.as_ref().is_some_and(|old|who.same_session(old)))
                {
                    return Err(self.appointment_refused(&Why::NoRequest));
                }
                self.refresh_card(&mut r, &probes).await?;
                return Ok(vec![r.display(self.locale)]);
            }
            Action::Chair { .. } => return Err(self.appointment_denied()),
            Action::Desk { decision } => decision,
        };
        let grant = self.appointments.grant();
        let facts = grant.authority(self, None).await?;
        let actor = facts
            .actor(&caller)
            .ok_or_else(|| self.appointment_refused(&facts.not_the_speaker(&caller)))?;
        let id = match &decision {
            Decision::Overview | Decision::ReviewRules => return Err(self.appointment_denied()),
            Decision::ReviewRemoval { senator, committee } => {
                return self
                    .review_removal(&facts, senator.clone(), committee.as_ref())
                    .await
                    .map(|card| vec![card]);
            }
            Decision::ReviewAddition {
                senator,
                committees,
            } => {
                return self
                    .review_addition(&facts, senator.clone(), committees.clone())
                    .await
                    .map(|card| vec![card]);
            }
            Decision::List => {
                // Polls read the journal. Only the sweep and explicit
                // actions need to contact the requester's machine.
                return Ok(self
                    .store
                    .active_appointments()?
                    .into_iter()
                    .map(|r| r.display(self.locale))
                    .collect());
            }
            Decision::Approve { id }
            | Decision::Refuse { id }
            | Decision::Show { id }
            | Decision::AllowRetry { id } => id.clone(),
        };
        let mut r = self.record(&id)?;
        if let Caller::Session(s) = &caller
            && s.senator == r.card.senator
        {
            return Err(self.appointment_refused(&Why::OwnRequest));
        }
        if matches!(decision, Decision::AllowRetry { .. })
            && r.card.state == State::Refused
            && r.requester.is_some()
            && r.card.retry_allowed_by.is_none()
        {
            r.card.retry_allowed_by = Some(actor);
            self.save_card(&r)?;
            return Ok(vec![r.display(self.locale)]);
        }
        if r.card.state == State::Approved
            && matches!(decision, Decision::Approve { .. })
            && let Err(e) = self.apply_card(&mut r, &probes).await
        {
            tracing::warn!(code=%e.code,"appointment recovery pending");
            r = self.record(&id)?;
        }
        if r.card.state != State::Open {
            return Ok(vec![r.display(self.locale)]);
        }
        let approve = matches!(decision, Decision::Approve { .. });
        // Show also supplies the node's confirmation prompt. Neither that
        // read nor a refusal depends on a live requester. Expiry still wins.
        if approve {
            self.refresh_card(&mut r, &probes).await?;
        } else if r.card.removal {
            self.sweep_open_card(&mut r, &probes).await?;
        } else if Utc::now() >= r.card.expires_at {
            r.finish(self.locale, State::Expired);
            self.save_card(&r)?;
        }
        if r.card.state != State::Open {
            return Ok(vec![r.display(self.locale)]);
        }
        if approve {
            let now = grant.snapshot(self, &r.card, Some(&facts)).await?;
            if now.expected != r.before {
                r.supersede(self.locale, &now.expected);
                self.save_card(&r)?;
                return Ok(vec![r.display(self.locale)]);
            }
        }
        if !matches!(decision, Decision::Approve { .. } | Decision::Refuse { .. }) {
            return Ok(vec![r.display(self.locale)]);
        }
        let facts = grant
            .authority(self, r.requester.as_ref().map(|w| &w.senator))
            .await?;
        if !facts.valid(&r) || facts.actor(&caller).as_ref() != Some(&actor) {
            r.finish(self.locale, State::Superseded);
        } else {
            if let Caller::Session(who) = caller {
                probes.live(self, &who)?;
                r.approving_session = Some(who);
            }
            if approve {
                self.refresh_card(&mut r, &probes).await?;
                if r.card.state != State::Open {
                    return Ok(vec![r.display(self.locale)]);
                }
            }
            let now = Utc::now();
            if now >= r.card.expires_at {
                r.finish(self.locale, State::Expired);
                self.save_card(&r)?;
                return Ok(vec![r.display(self.locale)]);
            }
            if approve {
                r.card.state = State::Approved;
                r.card.pending = r.card.committees.clone();
            } else {
                r.finish(self.locale, State::Refused);
            }
            r.card.decided_by = Some(actor);
            r.card.decided_at = Some(now);
        }
        self.save_card(&r)?;
        if r.card.state == State::Approved
            && let Err(e) = self.apply_card(&mut r, &probes).await
        {
            tracing::warn!(code=%e.code,"appointment application pending recovery");
            return Ok(vec![self.record(&id)?.display(self.locale)]);
        }
        Ok(vec![r.display(self.locale)])
    }

    /// The secretary's own appointment is the permission, so nobody is
    /// asked. SINS checks that appointment again where it writes, keeps the
    /// term of a chair named again and answers a repeated `id` with what
    /// the first call did.
    async fn secretary_appoints(
        &self,
        who: &Identity,
        id: EventId,
        committee: &CommitteeId,
        senator: &SenatorName,
    ) -> Result<senate_core::api::ChairInfo, IpcError> {
        let (_guard, probes, _) = self.prepare(Some(who), None, None, false).await?;
        let _chair = self.chair_change(committee).await;
        probes.live(self, who)?;
        let info = self.verified_chair_info(committee).await?;
        if info.secretary(&who.senator).is_none() {
            return Err(IpcError::new(
                codes::NOT_PRESIDING,
                self.locale.pick(
                    "仅本委员会的现任秘书可以这样任命主席。",
                    "Only a current secretary of this committee can appoint its chair this way.",
                ),
            ));
        }
        Ok(self
            .appoint_confirmed(
                id,
                committee,
                senator,
                info.state(),
                ChairDecision::Session(who.senator.clone()),
            )
            .await?
            .chair)
    }

    async fn request_card(
        &self,
        who: Identity,
        role: Role,
        mut committees: Vec<CommitteeId>,
        note: Option<String>,
        probes: Probes,
    ) -> Result<Card, IpcError> {
        let l = self.locale;
        if committees.is_empty()
            || committees.len() > 64
            || (role == Role::Chair && committees.len() != 1)
            || note.as_ref().is_some_and(|s| s.len() > 2048)
        {
            return Err(IpcError::bad_request(l.pick(
                "主席限一个委员会，秘书限 1 至 64 个，说明限 2048 字节。",
                "Choose one committee for chair or 1–64 for secretary. Limit the note to 2048 bytes.",
            )));
        }
        committees.sort();
        committees.dedup();
        let facts = self
            .appointments
            .grant()
            .authority(self, Some(&who.senator))
            .await?;
        if role == Role::Chair && !facts.permits(&committees[0]) {
            return Err(IpcError::bad_request(l.pick(
                "只能申请当前 Speaker 管辖的公开委员会。",
                "Choose public committees held by the current Speaker.",
            )));
        }
        if who.senator == facts.speaker {
            return Err(self.appointment_denied());
        }
        let mut recent = false;
        let since = Utc::now() - LIFETIME;
        for r in self
            .store
            .appointment_refusals(&who.id, since.timestamp())?
        {
            if r.requester
                .as_ref()
                .is_some_and(|old| old.same_session(&who))
                && r.card.retry_allowed_by.is_none()
            {
                return Err(IpcError::bad_request(l.pick(
                    "Speaker 已拒绝。须由 Speaker 允许再次申请。",
                    "Refused. The Speaker must allow another request.",
                )));
            }
            recent |= r.owner == facts.owner
                && r.card.decided_at.is_some_and(|t| t >= since)
                && committees.iter().any(|c| r.card.committees.contains(c));
        }
        for mut r in self.store.active_appointments()? {
            if !r
                .requester
                .as_ref()
                .is_some_and(|old| old.same_session(&who))
            {
                continue;
            }
            self.refresh_card(&mut r, &probes).await?;
            if matches!(r.card.state, State::Open | State::Approved) {
                if r.card.role == role
                    && match &r.asked {
                        Some(asked) => *asked == committees,
                        None => r
                            .card
                            .committees
                            .iter()
                            .eq(committees.iter().filter(|c| !r.card.retained.contains(c))),
                    }
                    && r.note == note
                {
                    return Ok(r.display(l));
                }
                return Err(IpcError::bad_request(l.pick(
                    "此会话已有待处理的任命申请。",
                    "This session already has a pending appointment request.",
                )));
            }
        }
        let probe = probes.live(self, &who)?;
        let alias = if let Some(committee) = probe.committee {
            self.session_aliases().await.and_then(|a| {
                a.alias_of(&committee, &who.senator)
                    .map(ToString::to_string)
            })
        } else {
            None
        };
        let mut card = blank_card(who.senator.clone(), role, committees.clone());
        card.session_id = quote(&who.id);
        card.machine = quote(&who.machine);
        let before = self
            .appointments
            .grant()
            .snapshot(self, &card, Some(&facts))
            .await?;
        if !before.pending.is_empty() {
            return Err(pending_scope(l));
        }
        card.question = match &before.expected {
            Expected::Chair(shown) => {
                if shown
                    .latest
                    .as_ref()
                    .is_some_and(|a| a.ended.is_none() && a.chair == card.senator)
                {
                    return Err(IpcError::bad_request(l.pick(
                        "此会话已获任命为本委员会主席。",
                        "This session already chairs this committee.",
                    )));
                }
                chair_question(l, &card, shown)
            }
            Expected::Secretary(scope) => {
                let (archived, retained): (Vec<_>, Vec<_>) = scope
                    .appointments
                    .keys()
                    .cloned()
                    .partition(|c| facts.archived.contains(c));
                card.retained = retained;
                card.committees
                    .retain(|c| !scope.appointments.contains_key(c));
                if !card.committees.iter().all(|c| facts.permits(c)) {
                    return Err(IpcError::bad_request(l.pick(
                        "只能申请当前 Speaker 管辖的公开委员会。",
                        "Choose public committees held by the current Speaker.",
                    )));
                }
                if card.committees.is_empty() {
                    return Err(IpcError::bad_request(
                        l.pick("已管理这些委员会。", "Already managing these committees."),
                    ));
                }
                let subject = format!("{} ({} @ {})", card.senator, card.session_id, card.machine);
                let names = joined(l, &card.committees);
                let n = card.committees.len();
                let mut q = if n > 3 {
                    l.pick(
                        format!("允许 {subject} 管理 {n} 个委员会（{names}）吗？"),
                        format!("Allow {subject} to manage {n} committees: {names}?"),
                    )
                } else {
                    l.pick(
                        format!("允许 {subject} 管理 {names} 吗？"),
                        format!("Allow {subject} to manage {names}?"),
                    )
                };
                if !card.retained.is_empty() {
                    let held = joined(l, &card.retained);
                    q.push_str(&l.pick(
                        format!("\n已管理 {held}。"),
                        format!("\nAlready manages {held}."),
                    ));
                }
                if !archived.is_empty() {
                    let ends = joined(l, &archived);
                    q.push_str(&l.pick(
                        format!("\n结束在已归档委员会 {ends} 的任命。"),
                        format!("\nEnds for archived {ends}."),
                    ));
                }
                q
            }
        };
        card.recent_refusal = recent;
        let record = Record {
            card,
            note,
            alias,
            requester: Some(who),
            asked: Some(committees),
            removal_target: None,
            owner: facts.owner,
            term: facts.term,
            before: before.expected,
            recorded: false,
            sent: false,
            approving_session: None,
        };
        self.save_card(&record)?;
        // Only creation reaches here. Replays, sweeps and Speaker removals
        // must never announce a request on behalf of a session.
        if let Some(notifications) = &self.notifications {
            let committees = joined(l, &record.card.committees);
            let body = match role {
                Role::Chair => l.pick(
                    format!("有会话申请担任 {committees} 的主席。"),
                    format!("A session asks to chair {committees}."),
                ),
                Role::Secretary => l.pick(
                    format!("有会话申请担任秘书，管理 {committees}。"),
                    format!("A session asks to manage {committees} as secretary."),
                ),
            };
            notifications.appointment(
                l.pick("Senate · 任命申请", "Senate · Appointment request")
                    .into(),
                body,
            );
        }
        Ok(record.display(l))
    }

    fn refresh_removal(
        &self,
        r: &mut Record,
        facts: &Authority,
        expected: &Expected,
    ) -> Result<(), IpcError> {
        if Utc::now() >= r.card.expires_at {
            r.finish(self.locale, State::Expired);
        } else if !facts.valid(r) || r.before != *expected {
            r.supersede(self.locale, expected);
        } else {
            return Ok(());
        }
        self.save_card(r)
    }

    /// The Speaker names a secretary without the session asking first.
    async fn review_addition(
        &self,
        facts: &Authority,
        senator: SenatorName,
        mut committees: Vec<CommitteeId>,
    ) -> Result<Card, IpcError> {
        let l = self.locale;
        committees.sort();
        committees.dedup();
        if committees.is_empty() || committees.len() > 64 {
            return Err(IpcError::bad_request(
                l.pick("请指定 1 至 64 个委员会。", "Name 1 to 64 committees."),
            ));
        }
        if facts.speaker == senator || !facts.agents.contains(&senator) {
            return Err(self.appointment_refused(&Why::NotYours));
        }
        let mut card = blank_card(senator, Role::Secretary, committees);
        let snapshot = self
            .appointments
            .grant()
            .snapshot(self, &card, Some(facts))
            .await?;
        if !snapshot.pending.is_empty() {
            return Err(pending_scope(l));
        }
        let Expected::Secretary(scope) = &snapshot.expected else {
            return Err(self.appointment_denied());
        };
        card.retained = scope
            .appointments
            .keys()
            .filter(|c| !facts.archived.contains(c))
            .cloned()
            .collect();
        card.committees
            .retain(|c| !scope.appointments.contains_key(c));
        if card.committees.is_empty() {
            return Err(IpcError::bad_request(
                l.pick("已管理这些委员会。", "Already managing these committees."),
            ));
        }
        if let Some(not) = card.committees.iter().find(|c| !facts.permits(c)) {
            return Err(IpcError::bad_request(l.pick(
                format!("{not} 不存在、已归档或为私密委员会，不能由秘书管理。"),
                format!(
                    "{not} does not exist, is archived or is private: a secretary cannot manage it."
                ),
            )));
        }
        // The same question still open, with nothing changed since, is asked
        // once.
        for r in self.store.active_appointments()? {
            if r.requester.is_none()
                && !r.card.removal
                && r.card.state == State::Open
                && r.card.senator == card.senator
                && r.card.committees == card.committees
                && r.before == snapshot.expected
                && facts.valid(&r)
                && Utc::now() < r.card.expires_at
            {
                return Ok(r.display(l));
            }
        }
        let names = joined(l, &card.committees);
        card.question = l.pick(
            format!("允许 {} 管理 {names} 吗？", card.senator),
            format!("Allow {} to manage {names}?", card.senator),
        );
        if !card.retained.is_empty() {
            let held = joined(l, &card.retained);
            card.question.push_str(&l.pick(
                format!("\n已管理 {held}。"),
                format!("\nAlready manages {held}."),
            ));
        }
        let record = Record {
            card,
            requester: None,
            asked: None,
            removal_target: None,
            note: None,
            alias: None,
            owner: facts.owner.clone(),
            term: facts.term.clone(),
            before: snapshot.expected,
            recorded: false,
            sent: false,
            approving_session: None,
        };
        self.save_card(&record)?;
        Ok(record.display(l))
    }

    async fn review_removal(
        &self,
        facts: &Authority,
        senator: SenatorName,
        committee: Option<&CommitteeId>,
    ) -> Result<Card, IpcError> {
        let l = self.locale;
        if facts.speaker == senator {
            return Err(self.appointment_denied());
        }
        let mut card = blank_card(senator, Role::Secretary, vec![]);
        card.removal = true;
        let snapshot = self
            .appointments
            .grant()
            .snapshot(self, &card, Some(facts))
            .await?;
        let Expected::Secretary(scope) = &snapshot.expected else {
            return Err(self.appointment_denied());
        };
        // Check every target for this secretary before returning a match,
        // even when the new scope no longer has anything to remove.
        let mut existing = None;
        for mut r in self.store.active_appointments()? {
            if r.card.removal && r.card.state == State::Open && r.card.senator == card.senator {
                self.refresh_removal(&mut r, facts, &snapshot.expected)?;
                if r.card.state == State::Open && r.removal_target.as_ref() == committee {
                    existing = Some(r.card);
                }
            }
        }
        if let Some(existing) = existing {
            return Ok(existing);
        }
        // Replacing the scope cancels outstanding work. A single-target
        // removal must never silently cancel work on a different committee.
        if committee.is_some_and(|target| snapshot.pending.iter().any(|c| c != target)) {
            return Err(pending_scope(l));
        }
        let mut covered = scope.appointments.keys().cloned().collect::<Vec<_>>();
        covered.extend(snapshot.pending.iter().cloned());
        covered.sort();
        covered.dedup();
        (card.committees, card.retained) = covered
            .into_iter()
            .partition(|c| committee.is_none_or(|target| target == c));
        if card.committees.is_empty() {
            return Err(IpcError::bad_request(l.pick(
                "没有匹配的秘书任命。",
                "No matching secretary appointment.",
            )));
        }
        let names = joined(l, &card.committees);
        card.question = l.pick(
            format!("撤销 {} 在 {names} 的秘书任命吗？", card.senator),
            format!("Remove {} as secretary for {names}?", card.senator),
        );
        if !snapshot.pending.is_empty() {
            let pending = joined(l, &snapshot.pending);
            card.question.push_str(&l.pick(
                format!("\n包括尚未完成的变更：{pending}。"),
                format!("\nIncludes pending changes for {pending}."),
            ));
        }
        if !card.retained.is_empty() {
            let held = joined(l, &card.retained);
            card.question
                .push_str(&l.pick(format!("\n保留 {held}。"), format!("\nKeeps {held}.")));
        }
        let record = Record {
            card,
            requester: None,
            asked: None,
            removal_target: committee.cloned(),
            note: None,
            alias: None,
            owner: facts.owner.clone(),
            term: facts.term.clone(),
            before: snapshot.expected,
            recorded: false,
            sent: false,
            approving_session: None,
        };
        self.save_card(&record)?;
        Ok(record.display(l))
    }
}

fn pending_scope(l: Locale) -> IpcError {
    IpcError::bad_request(l.pick(
        "上次秘书任命尚未完成。",
        "A previous secretary change is still pending.",
    ))
}
fn joined(l: Locale, cs: &[CommitteeId]) -> String {
    cs.iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(l.pick("、", ", "))
}
fn blank_card(senator: SenatorName, role: Role, committees: Vec<CommitteeId>) -> Card {
    Card {
        id: EventId::new(),
        senator,
        session_id: String::new(),
        machine: String::new(),
        role,
        committees,
        retained: vec![],
        completed: vec![],
        pending: vec![],
        reason: None,
        removal: false,
        question: String::new(),
        chair_now: None,
        quoted_alias: None,
        quoted_note: None,
        recent_refusal: false,
        expires_at: Utc::now() + LIFETIME,
        state: State::Open,
        decided_by: None,
        decided_at: None,
        retry_allowed_by: None,
    }
}

impl Authority {
    fn permits(&self, c: &CommitteeId) -> bool {
        self.held.contains(c)
    }
    fn valid(&self, r: &Record) -> bool {
        self.term == r.term
            && self.owner == r.owner
            && self.speaker != r.card.senator
            && (r.card.removal || r.card.committees.iter().all(|c| self.permits(c)))
            // Archive status can change without changing the appointment IDs.
            && match &r.before {
                Expected::Secretary(scope) if !r.card.removal => scope.appointments.keys()
                    .all(|c| self.archived.contains(c) != r.card.retained.contains(c)),
                _ => true,
            }
    }
    fn not_the_speaker(&self, caller: &Caller) -> Why {
        match caller {
            Caller::Session(_) if !self.agent_speaker => Why::Agent,
            _ => Why::Speaker(self.speaker.to_string()),
        }
    }

    fn actor(&self, caller: &Caller) -> Option<Actor> {
        let speaker = self.speaker.clone();
        match caller {
            Caller::Person { checked, machine } if !self.agent_speaker => Some(Actor::Person {
                machine: machine.clone(),
                speaker,
                presence_checked: *checked,
            }),
            Caller::Session(s) if self.agent_speaker && s.senator == speaker => {
                Some(Actor::Session {
                    speaker,
                    session_id: quote(&s.id),
                    machine: quote(&s.machine),
                    incarnation: s.incarnation,
                })
            }
            _ => None,
        }
    }
}

fn chair_now(l: Locale, now: &senate_core::ChairState) -> String {
    match &now.chair {
        Some(chair) => l.pick(
            format!("现任主席为 {chair}"),
            format!("Current chair is {chair}"),
        ),
        None => l.pick("目前无主席", "No chair now").to_owned(),
    }
}

fn chair_question(l: Locale, card: &Card, shown: &senate_core::ChairState) -> String {
    let subject = format!("{} ({} @ {})", card.senator, card.session_id, card.machine);
    let name = &card.committees[0];
    let current = match &shown.chair {
        Some(chair) => l.pick(format!("接替 {chair}"), format!("replaces {chair}")),
        None => l.pick("目前无主席", "no chair now").to_owned(),
    };
    l.pick(
        format!("允许 {subject} 担任 {name} 的主席吗？（{current}）"),
        format!("Allow {subject} to chair {name}? ({current})"),
    )
}

fn quote(s: &str) -> String {
    use std::fmt::Write;
    let mut out = String::new();
    for c in s.chars() {
        if c.is_alphanumeric() || " ._-,;:!?()[]/@+%&=，。、；：！？（）【】《》…—".contains(c)
        {
            out.push(c)
        } else {
            let _ = write!(out, "{}", c.escape_unicode());
        }
    }
    out
}

#[cfg(test)]
pub(super) mod tests;
