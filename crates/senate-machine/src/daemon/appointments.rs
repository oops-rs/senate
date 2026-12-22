//! Private Speaker desk. One writer sequences decisions and recovery on this control plane. Never hold the SQLite lock over I/O.
use super::*;
use crate::ipc::{
    AppointmentAction as Action, AppointmentActor as Actor, AppointmentCard as Card,
    AppointmentDecision as Decision, AppointmentRole as Role, AppointmentState as State,
};
use crate::state::appointments::{Expected, Identity, Record};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use std::sync::OnceLock;

const LIFETIME: chrono::Duration = chrono::Duration::hours(24);

pub(super) fn unavailable(l: Locale) -> IpcError {
    IpcError::bad_request(l.pick(
        "此版本暂不支持申请任命。",
        "Appointment requests are not available in this version.",
    ))
}

#[derive(Default)]
pub(super) struct Desk {
    writer: tokio::sync::Mutex<()>,
    provider: OnceLock<Box<dyn AppointmentGrant>>,
}

impl Desk {
    pub(super) fn enabled(&self) -> bool {
        ipc::APPOINTMENTS_ENABLED || (cfg!(test) && self.provider.get().is_some())
    }

    fn grant(&self) -> &dyn AppointmentGrant {
        self.provider.get().map(Box::as_ref).unwrap_or(&Unavailable)
    }
}

/// Read with the current Speaker tenure and committee coverage.
struct Scope {
    term: String,
    held: Vec<CommitteeId>,
    managed: Vec<CommitteeId>,
}

/// Derived from the current office and appointment ledger, never IPC fields.
struct Authority {
    owner: String,
    speaker: SenatorName,
    agent_speaker: bool,
    /// Includes the Senate epoch and continuous Speaker tenure.
    term: String,
    held: Vec<CommitteeId>,

    managed: Vec<CommitteeId>,
}

#[derive(PartialEq, Eq)]
enum Outcome {
    Applied,
    Superseded,
    Refused,
    Unknown,
}

/// Every change after the cursor, oldest first, including removals. The
/// adapter reads only this chair or this secretary's appointment history.
#[derive(Clone)]
struct Change {
    senator: Option<SenatorName>,
    by: SenatorName,
    committees: Vec<CommitteeId>,
}

impl Identity {
    fn same_session(&self, other: &Self) -> bool {
        self.id == other.id && self.senator == other.senator && self.device == other.device
    }
}

impl Record {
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

    /// The Speaker sees only additions. The writer receives the full
    /// approved set, conditional on the existing scope staying unchanged.
    fn approved_committees(&self) -> Vec<CommitteeId> {
        let mut all = self.card.committees.clone();
        if self.card.role == Role::Secretary
            && let Some(before) = &self.before
        {
            all.extend_from_slice(&before.managed);
            all.sort();
            all.dedup();
        }
        all
    }
}

fn reconcile(r: &Record, changes: &[Change]) -> Option<Outcome> {
    let approved = r.approved_committees();
    let speaker = match r.card.decided_by.as_ref()? {
        Actor::Person { speaker, .. } | Actor::Session { speaker, .. } => speaker,
    };
    if changes.iter().any(|c| {
        c.senator.as_ref() == Some(&r.requester.senator)
            && &c.by == speaker
            && c.committees == approved
    }) {
        Some(Outcome::Applied)
    } else {
        (!changes.is_empty()).then_some(Outcome::Superseded)
    }
}

/// The adapter must recheck authority at the actual write. For a writer
/// without idempotency keys, quiesce any previous call before looking at
/// history. A matching later appointment counts even after its removal.
#[async_trait::async_trait]
trait AppointmentGrant: Send + Sync {
    async fn roster(&self, shared: &Shared) -> Result<senate_core::api::Me, IpcError> {
        shared.verified_me().await
    }
    async fn scope(
        &self,
        shared: &Shared,
        senator: Option<&SenatorName>,
    ) -> Result<Scope, IpcError>;
    async fn snapshot(&self, request: &Card) -> Result<Expected, IpcError>;
    /// Hold the committee writer across history check and append. Wait
    /// for a previous attempt to finish before reading its outcome.
    async fn begin(&self, shared: &Shared, request: &Record) -> Result<Box<dyn Attempt>, IpcError>;
}

/// Owns the existing chair writer guard until the call completes. The
/// operation key for the append is request.card.id.
#[async_trait::async_trait]
trait Attempt: Send {
    fn changes(&self) -> &[Change];
    /// Ok(false) is a definitive rejection. An I/O error leaves the
    /// outcome unknown until the history is reconciled.
    async fn append(&mut self, request: &Record) -> Result<bool, IpcError>;
}

impl dyn AppointmentGrant + '_ {
    async fn authority(
        &self,
        shared: &Shared,
        senator: Option<&SenatorName>,
    ) -> Result<Authority, IpcError> {
        let scope = self.scope(shared, senator).await?;
        let me = self.roster(shared).await?;
        let office = me
            .office
            .as_ref()
            .ok_or_else(|| shared.appointment_denied())?;
        if !me.person_kind.is_person()
            || me.person != shared.config.person
            || office.speaker_here().is_none()
            || me.epoch.is_empty()
            || scope.term.is_empty()
            || senator.is_some_and(|s| !me.agents.contains(s))
        {
            return Err(shared.appointment_denied());
        }
        let speaker = desk_decision::actor(&me).ok_or_else(|| shared.appointment_denied())?;
        let held = scope
            .held
            .into_iter()
            .filter(|c| {
                me.committees.contains(c)
                    && !me.archived.contains(c)
                    && !me.private.iter().any(|p| &p.committee == c && p.private)
            })
            .collect();
        Ok(Authority {
            owner: me.person.to_string(),
            term: format!(
                "{}/{}/{}/{}",
                me.senate_path(),
                me.epoch,
                speaker,
                scope.term
            ),
            speaker,
            agent_speaker: office.kind == senate_core::SenatorKind::Agent,
            held,
            managed: scope.managed,
        })
    }

    async fn apply(&self, shared: &Shared, r: &Record) -> Result<Outcome, IpcError> {
        let mut attempt = self.begin(shared, r).await?;
        if let Some(result) = reconcile(r, attempt.changes()) {
            return Ok(result);
        }
        if r.before.as_ref() != Some(&self.snapshot(&r.card).await?) {
            return Ok(Outcome::Superseded);
        }
        // A definite loss of office or seat ends recovery. A transient
        // failure to reach the roster must keep the approval pending.
        let facts = match self.authority(shared, Some(&r.requester.senator)).await {
            Ok(facts) => facts,
            Err(e) if e.code == codes::NOT_PRESIDING => return Ok(Outcome::Superseded),
            Err(e) => return Err(e),
        };
        let actor = match (&r.approving_session, &r.card.decided_by) {
            (Some(ai), Some(Actor::Session { .. })) => Caller::Session(ai.clone()),
            (
                None,
                Some(Actor::Person {
                    presence_checked,
                    machine,
                    ..
                }),
            ) => Caller::Person {
                checked: *presence_checked,
                machine: machine.clone(),
            },
            _ => return Ok(Outcome::Superseded),
        };
        if !facts.valid(r)
            || facts.actor(&actor) != r.card.decided_by
            || !shared.current(&r.requester).await?
        {
            return Ok(Outcome::Superseded);
        }
        if let Some(ai) = &r.approving_session
            && !shared.current(ai).await?
        {
            return Ok(Outcome::Superseded);
        }
        Ok(match attempt.append(r).await {
            Ok(true) => Outcome::Applied,
            Ok(false) => Outcome::Refused,
            Err(_) => Outcome::Unknown,
        })
    }
}

struct Unavailable;
#[async_trait::async_trait]
impl AppointmentGrant for Unavailable {
    async fn scope(&self, shared: &Shared, _: Option<&SenatorName>) -> Result<Scope, IpcError> {
        Err(unavailable(shared.locale))
    }
    async fn snapshot(&self, _: &Card) -> Result<Expected, IpcError> {
        Err(unavailable(Locale::En))
    }
    async fn begin(&self, shared: &Shared, _: &Record) -> Result<Box<dyn Attempt>, IpcError> {
        Err(unavailable(shared.locale))
    }
}

#[derive(Serialize, Deserialize)]
pub(super) struct ProbeReply {
    pub(super) session: Option<Probe>,
}

#[derive(Serialize, Deserialize)]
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

    pub(super) async fn appointment_desk(&self, decision: Decision) -> Reply {
        let shared = self.primary();
        let origin = approval_guard::VERIFIED_ORIGIN
            .try_with(|o| *o)
            .unwrap_or("");
        if !matches!(origin, "app" | "person-terminal") {
            return Reply::err(shared.appointment_denied());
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
            && !matches!(decision, Decision::List | Decision::Show { .. })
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
    fn appointment_denied(&self) -> IpcError {
        IpcError::new(codes::NOT_PRESIDING,self.locale.pick(
            "无法核实此会话或任命权限。只有当前 Speaker 能答复。",
            "Cannot verify the session or appointment authority. Only the current Speaker can decide.",
        ))
    }

    pub(super) fn appointment_probe(&self, id: &str) -> Result<Option<Probe>, IpcError> {
        if !self.appointments.enabled() {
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
        let Some(device) = device else {
            if machine != self.machines.local() {
                return Err(self.appointment_denied());
            }
            return self.appointment_probe(id);
        };
        let same = || self.machines.appointment_device(machine).as_deref() == Some(device);
        if !same() {
            return Err(self.offline_appointment());
        }
        let reply = self
            .machines
            .call_node(
                machine,
                Request::AppointmentProbe {
                    session_id: id.into(),
                },
                (false, true),
                Duration::from_secs(5),
            )
            .await?;
        if !same() || !reply.ok {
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
        if !self.appointments.enabled() {
            return Reply::err(unavailable(self.locale));
        }
        let Some(device) = self.machines.appointment_device(node) else {
            return Reply::err(self.appointment_denied());
        };
        let probe = match self.probe_appointment(node, Some(&device), &id).await {
            Ok(Some(p)) if p.live && p.incarnation == incarnation => p,
            Ok(_) => return Reply::err(self.appointment_denied()),
            Err(e) => return Reply::err(e),
        };
        let who = Identity {
            id,
            device: Some(device),
            machine: node.into(),
            incarnation: probe.incarnation,
            senator: probe.senator,
        };
        self.appointment_call(Caller::Session(who), action).await
    }

    async fn current(&self, who: &Identity) -> Result<bool, IpcError> {
        Ok(self
            .probe_appointment(&who.machine, who.device.as_deref(), &who.id)
            .await?
            .is_some_and(|s| s.senator == who.senator))
    }

    async fn live_caller(&self, who: &Identity) -> Result<Probe, IpcError> {
        self.probe_appointment(&who.machine, who.device.as_deref(), &who.id)
            .await?
            .filter(|s| s.live && s.incarnation == who.incarnation && s.senator == who.senator)
            .ok_or_else(|| self.appointment_denied())
    }

    async fn appointment_call(self: &Arc<Self>, caller: Caller, action: Action) -> Reply {
        if !self.appointments.enabled() {
            return Reply::err(unavailable(self.locale));
        }
        // A dropped socket must not cancel an in-flight write and release the lock.
        let shared = self.clone();
        tokio::spawn(async move {
            let _guard = shared.appointments.writer.lock().await;
            match shared.handle_appointment(caller, action).await {
                Ok(cards) => Reply::ok(&cards),
                Err(e) => Reply::err(e),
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
            .ok_or_else(|| self.appointment_denied())
    }

    async fn refresh_card(&self, r: &mut Record) -> Result<(), IpcError> {
        if r.card.state != State::Open {
            return Ok(());
        }
        let ended = if Utc::now() >= r.card.expires_at {
            false
        } else {
            !self.current(&r.requester).await?
                || !self
                    .appointments
                    .grant()
                    .roster(self)
                    .await?
                    .agents
                    .contains(&r.requester.senator)
        };
        if ended {
            r.card.state = State::SessionEnded
        } else if Utc::now() >= r.card.expires_at {
            r.card.state = State::Expired
        } else {
            return Ok(());
        }
        self.save_card(r)
    }

    pub(super) async fn recover_appointments(&self) -> Result<(), IpcError> {
        let _guard = self.appointments.writer.lock().await;
        for mut r in self.store.active_appointments()? {
            let result = match r.card.state {
                State::Approved => self.apply_card(&mut r).await,
                State::Open => self.refresh_card(&mut r).await,
                _ => continue,
            };
            if let Err(e) = result
                && e.code != codes::MACHINE_OFFLINE
            {
                tracing::warn!(code=%e.code,"checking appointment");
            }
        }
        Ok(())
    }

    async fn apply_card(&self, r: &mut Record) -> Result<(), IpcError> {
        r.card.state = match self.appointments.grant().apply(self, r).await? {
            Outcome::Applied => State::Applied,
            Outcome::Superseded => {
                if r.card.role == Role::Chair {
                    // A failed display read must never reopen an obsolete write.
                    r.card.chair_now =
                        Some(match self.appointments.grant().snapshot(&r.card).await {
                            Ok(now) => chair_now(self.locale, &now),
                            Err(_) => self
                                .locale
                                .pick("无法核实现任主席。", "Could not verify the current chair.")
                                .to_owned(),
                        });
                }
                State::Superseded
            }
            Outcome::Refused => State::GrantRefused,
            Outcome::Unknown => return Ok(()),
        };
        self.save_card(r)
    }

    async fn handle_appointment(
        &self,
        caller: Caller,
        action: Action,
    ) -> Result<Vec<Card>, IpcError> {
        if let Caller::Session(who) = &caller {
            self.live_caller(who).await?;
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
                    .request_card(who, role, committees, note)
                    .await
                    .map(|c| vec![c]);
            }
            Action::Status { id } => {
                let mut r = self.record(&id)?;
                if !matches!(caller, Caller::Session(ref who) if who.same_session(&r.requester)) {
                    return Err(self.appointment_denied());
                }
                self.refresh_card(&mut r).await?;
                return Ok(vec![r.display(self.locale)]);
            }
            Action::Desk { decision } => decision,
        };
        let grant = self.appointments.grant();
        let facts = grant.authority(self, None).await?;
        let actor = facts
            .actor(&caller)
            .ok_or_else(|| self.appointment_denied())?;
        let id = match &decision {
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
            && s.senator == r.requester.senator
        {
            return Err(self.appointment_denied());
        }
        if matches!(decision, Decision::AllowRetry { .. })
            && r.card.state == State::Refused
            && r.card.retry_allowed_by.is_none()
        {
            r.card.retry_allowed_by = Some(actor);
            self.save_card(&r)?;
            return Ok(vec![r.display(self.locale)]);
        }
        if r.card.state != State::Open {
            return Ok(vec![r.display(self.locale)]);
        }
        self.refresh_card(&mut r).await?;
        if r.card.state != State::Open {
            return Ok(vec![r.display(self.locale)]);
        }
        let approve = matches!(decision, Decision::Approve { .. });
        if approve {
            let now = grant.snapshot(&r.card).await?;
            if r.card.role == Role::Chair {
                if r.before.as_ref() != Some(&now) {
                    r.card.state = State::Superseded;
                    r.card.chair_now = Some(chair_now(self.locale, &now));
                    self.save_card(&r)?;
                    return Ok(vec![r.display(self.locale)]);
                }
            } else {
                r.before = Some(now)
            }
        }
        if !matches!(decision, Decision::Approve { .. } | Decision::Refuse { .. }) {
            return Ok(vec![r.display(self.locale)]);
        }
        let facts = grant.authority(self, Some(&r.requester.senator)).await?;
        if !facts.valid(&r) || facts.actor(&caller).as_ref() != Some(&actor) {
            r.card.state = State::Superseded;
        } else {
            if let Caller::Session(who) = caller {
                self.live_caller(&who).await?;
                r.approving_session = Some(who);
            }
            self.refresh_card(&mut r).await?;
            if r.card.state != State::Open {
                return Ok(vec![r.display(self.locale)]);
            }
            let now = Utc::now();
            if now >= r.card.expires_at {
                r.card.state = State::Expired;
                self.save_card(&r)?;
                return Ok(vec![r.display(self.locale)]);
            }
            r.card.state = if approve {
                State::Approved
            } else {
                State::Refused
            };
            r.card.decided_by = Some(actor);
            r.card.decided_at = Some(now);
        }
        self.save_card(&r)?;
        if r.card.state == State::Approved
            && let Err(e) = self.apply_card(&mut r).await
        {
            tracing::warn!(code=%e.code,"appointment application pending recovery");
            return Ok(vec![self.record(&id)?.display(self.locale)]);
        }
        Ok(vec![r.display(self.locale)])
    }

    async fn request_card(
        &self,
        who: Identity,
        role: Role,
        mut committees: Vec<CommitteeId>,
        note: Option<String>,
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
        if !committees.iter().all(|c| facts.permits(c)) {
            return Err(IpcError::bad_request(l.pick(
                "只能申请当前 Speaker 管辖的公开委员会。",
                "Choose public committees held by the current Speaker.",
            )));
        }
        if who.senator == facts.speaker {
            return Err(self.appointment_denied());
        }
        if role == Role::Secretary {
            committees.retain(|c| !facts.managed.contains(c))
        }
        if committees.is_empty() {
            return Err(IpcError::bad_request(
                l.pick("已管理这些委员会。", "Already managing these committees."),
            ));
        }
        let mut recent = false;
        let since = Utc::now() - LIFETIME;
        for r in self
            .store
            .appointment_refusals(&who.id, since.timestamp())?
        {
            if r.requester.same_session(&who) && r.card.retry_allowed_by.is_none() {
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
            if !r.requester.same_session(&who) {
                continue;
            }
            self.refresh_card(&mut r).await?;
            if matches!(r.card.state, State::Open | State::Approved) {
                if r.card.role == role && r.card.committees == committees && r.note == note {
                    return Ok(r.display(l));
                }
                return Err(IpcError::bad_request(l.pick(
                    "此会话已有待处理的任命申请。",
                    "This session already has a pending appointment request.",
                )));
            }
        }
        let probe = self.live_caller(&who).await?;
        let alias = if let Some(committee) = probe.committee {
            self.session_aliases().await.and_then(|a| {
                a.alias_of(&committee, &who.senator)
                    .map(ToString::to_string)
            })
        } else {
            None
        };
        let session_id = quote(&who.id);
        let machine = quote(&who.machine);
        let subject = format!("{} ({session_id} @ {machine})", who.senator);
        let names = committees
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(l.pick("、", ", "));
        let question = match role {
            Role::Secretary if committees.len() > 3 => {
                let n = committees.len();
                l.pick(
                    format!("允许 {subject} 管理 {n} 个委员会（{names}）吗？"),
                    format!("Allow {subject} to manage {n} committees: {names}?"),
                )
            }
            Role::Secretary => l.pick(
                format!("允许 {subject} 管理 {names} 吗？"),
                format!("Allow {subject} to manage {names}?"),
            ),
            Role::Chair => String::new(),
        };
        let mut card = Card {
            id: EventId::new(),
            senator: who.senator.clone(),
            session_id,
            machine,
            role,
            committees,
            question,
            chair_now: None,
            quoted_alias: None,
            quoted_note: None,
            recent_refusal: recent,
            expires_at: Utc::now() + LIFETIME,
            state: State::Open,
            decided_by: None,
            decided_at: None,
            retry_allowed_by: None,
        };
        let before = if role == Role::Chair {
            let shown = self.appointments.grant().snapshot(&card).await?;
            card.question = chair_question(l, &card, &shown);
            Some(shown)
        } else {
            None
        };
        let record = Record {
            card,
            note,
            alias,
            requester: who,
            owner: facts.owner,
            term: facts.term,
            before,
            approving_session: None,
        };
        self.save_card(&record)?;
        Ok(record.display(l))
    }
}

impl Authority {
    fn permits(&self, c: &CommitteeId) -> bool {
        self.held.contains(c)
    }
    fn valid(&self, r: &Record) -> bool {
        (r.card.role != Role::Secretary
            || r.before.as_ref().is_none_or(|b| b.managed == self.managed))
            && self.term == r.term
            && self.owner == r.owner
            && self.speaker != r.requester.senator
            && r.card.committees.iter().all(|c| {
                self.permits(c) && (r.card.role != Role::Secretary || !self.managed.contains(c))
            })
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

fn chair_now(l: Locale, now: &Expected) -> String {
    match &now.chair {
        Some(chair) => l.pick(
            format!("现任主席为 {chair}"),
            format!("Current chair is {chair}"),
        ),
        None => l.pick("目前无主席", "No chair now").to_owned(),
    }
}

fn chair_question(l: Locale, card: &Card, shown: &Expected) -> String {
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
