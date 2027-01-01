//! The roles of one Senate as this machine sees them: the Speaker's office
//! (who works its desk, and which of this machine's agents does), each
//! committee's chair, the secretaries, and what an agent's message for
//! another committee becomes (the boundary rule).
//!
//! - **The desk.** A session presides when its agent works the Speaker's
//!   desk: the Speaker itself when it is an agent, else one of the
//!   Speaker's secretaries ([`senate_core::Office`], from `/v1/me`). What
//!   is put to the Speaker is pushed to the first desk worker this machine
//!   runs that has a live session (else the first one it runs), so it is
//!   pushed once. Everything a desk worker writes as `speaker` carries
//!   `meta.acted_by`. The office is in no committee's log, so the Senate
//!   says it on every stream, when the stream opens and whenever the desk
//!   changes ([`senate_core::api::SSE_OFFICE`]); this side then asks
//!   `/v1/me` again ([`Shared::on_office`]). A desk changed from anywhere
//!   is known here at once, with no request of this machine's.
//! - **The chair.** One per committee, a fact of its log
//!   ([`senate_core::ChairFold`]); this side asks `GET .../chair` when a
//!   stream opens and follows the log after. What is addressed to `chair`
//!   is pushed to the chair's session (an agent), or announced to the
//!   person (when the person chairs). When the chair moves, what is open on
//!   the chair's docket goes to the new chair and is withdrawn from the old
//!   one where it was not pushed yet ([`Shared::chair_pass`]).
//! - **Escalation** goes one step up: a member to its chair, the chair (or
//!   a committee with no chair) to the desk, a desk worker to the Speaker.
//! - **Secretaries** are registered with the Senate (`/v1/secretaries`);
//!   the companion ([`crate::companion`]) is registered as one for every
//!   agent it serves.

use senate_core::api::ChairInfo;
use senate_core::{
    Awaiting, ChairFold, ChairPayload, ChairSource, CommitteeSeatAction, CommitteeSeatChange,
    DocketItem, Office, Origin, PresencePayload, SenatorId, SenatorKind,
};

use super::*;
use crate::ipc::{
    ChairDocketReply, DeskRole, EscalateReply, EscalatedTo, Forwarded, RolesReply,
    SecretariesReply, SecretaryOp, SendReply, SessionRole, SessionRoleHolder,
};
use crate::paths::HOSTED_KEY;

/// Bound on asking the server for a chair or for `/v1/me` while a request
/// waits.
const ROLE_TIMEOUT: Duration = Duration::from_secs(2);

/// What this side knows of one committee's chair.
#[derive(Debug, Default)]
pub(crate) struct ChairCache {
    latest: Option<senate_core::Appointment>,
    /// As the server said (`GET .../chair`), kept current from the log.
    known: Option<(SenatorName, ChairSource)>,
    /// The log as this side saw it.
    fold: ChairFold,
    /// Whether the fold saw the committee from its first event.
    whole: Option<bool>,
    /// The last senator this side knew to chair it.
    held: Option<SenatorName>,
}

impl ChairCache {
    fn observe(&mut self, event: &Event) -> bool {
        if event.seq <= self.fold.head() {
            return false;
        }
        if self.whole.is_none() {
            self.whole = Some(event.seq == Seq(1));
        }
        self.fold.observe(event);
        if let Some(change) = CommitteeSeatChange::of(event)
            && change.action == CommitteeSeatAction::Unseat
            && let Some(term) = self.latest.as_mut()
            && term.ended.is_none()
            && term.chair == change.senator
            && term.since < event.seq
        {
            term.ended = Some(event.seq);
        }
        if ChairPayload::of(event).is_some()
            && self.latest.as_ref().is_none_or(|a| a.since < event.seq)
        {
            if let Some(term) = self.latest.as_mut()
                && term.ended.is_none()
            {
                term.ended = Some(event.seq);
            }
            if let Some(term) = self.fold.appointment() {
                self.latest = Some(term.clone());
            }
        }
        if let Some(change) = CommitteeSeatChange::of(event) {
            if change.action == CommitteeSeatAction::Unseat
                && self
                    .known
                    .as_ref()
                    .is_some_and(|(chair, _)| chair == &change.senator)
            {
                self.known = None;
            }
            return true;
        }
        if let Some(chair) = ChairPayload::of(event) {
            self.known = Some((chair.senator, ChairSource::Set));
        } else if event.kind == Kind::Presence
            && let Some(p) = PresencePayload::of(event)
            && matches!(&self.known, Some((_, ChairSource::Creator)))
        {
            self.known = Some((p.agent, ChairSource::FirstAgent));
        }
        false
    }

    /// Whether the chair passed from one senator to another since this was
    /// last asked: the first chair known is no move, and neither is a
    /// committee left with none for a while.
    fn handed_over(&mut self) -> bool {
        let Some(now) = self.chair() else {
            return false;
        };
        if self.held.as_ref() == Some(&now) {
            return false;
        }
        self.held.replace(now).is_some()
    }

    fn snapshot(&self, committee: &CommitteeId, enabled: bool) -> Option<ipc::ChairStatus> {
        let chair = self.chair();
        if chair.is_none() && (!enabled || self.latest.is_none()) {
            return None;
        }
        let appointment = self
            .latest
            .as_ref()
            .filter(|a| enabled && a.ended.is_none() && Some(&a.chair) == chair.as_ref())
            .cloned();
        Some(ipc::ChairStatus {
            handoffs_unavailable: false,
            handoffs: Vec::new(),
            committee: committee.clone(),
            chair,
            appointed_authority: enabled,
            appointment,
        })
    }

    fn chair(&self) -> Option<SenatorName> {
        if let Some((chair, _)) = &self.known {
            return Some(chair.clone());
        }
        if self.whole == Some(true) {
            return self.fold.chair().map(|(c, _)| c.clone());
        }
        None
    }
}

/// Whether the command chain handed the request `event` to the chair. It names
/// who chaired when it was sent, and is the office's until a chair accepts it.
fn is_handed_to_the_chair(event: &Event) -> bool {
    let handoff = senate_core::Handoff::of(event);
    handoff.is_some_and(|h| h.basis == senate_core::HandoffBasis::Chain)
}

/// Whether `event` is for whoever chairs its committee.
fn is_for_the_chair(event: &Event) -> bool {
    event.to.contains(&Address::Chair) || is_handed_to_the_chair(event)
}

/// What an agent writes: see [`Shared::on_send`].
pub(crate) struct SendMessage {
    pub(crate) kind: SayKind,
    pub(crate) to: Vec<Address>,
    pub(crate) at: Option<Locator>,
    pub(crate) body: String,
    pub(crate) refs: Option<Refs>,
    pub(crate) id: Option<ipc::MessageId>,
}

impl Shared {
    // ---- the office --------------------------------------------------------

    /// Record the Speaker's office, the child Senates `/v1/me` named and whether
    /// the command chain is on, which decides what waits for the person.
    pub(crate) fn note_office(&self, me: &senate_core::api::Me) {
        self.set_office(me.office.clone());
        *lock(&self.children) = me.children.clone();
        let was_on = self.command_chain.swap(me.command_chain, Ordering::SeqCst);
        if was_on != me.command_chain {
            self.publish(WatchEvent::Roles);
        }
    }

    /// Whether the command chain is on, as `/v1/me` last said.
    pub(crate) fn command_chain(&self) -> bool {
        self.command_chain.load(Ordering::SeqCst)
    }

    /// Record the Speaker's office. Another one than before is told to
    /// whoever watches ([`WatchEvent::Roles`]): the sessions of the agents
    /// on the desk, and of those off it now, have other tools.
    pub(crate) fn set_office(&self, now: Option<Office>) {
        {
            let mut office = lock(&self.office);
            if *office == now {
                return;
            }
            tracing::info!(office = ?now, "the Speaker's office");
            *office = now;
        }
        self.reconcile_desk_items();
        self.publish(WatchEvent::Roles);
    }

    /// The Speaker's office, as `/v1/me` last said.
    pub(crate) fn office(&self) -> Option<Office> {
        lock(&self.office).clone()
    }

    /// Ask `/v1/me` again (bounded), and record what it says. False when
    /// it did not answer: what was known stays.
    pub(crate) async fn refresh_me(&self) -> bool {
        self.verified_me().await.is_ok()
    }

    pub(super) async fn verified_me(&self) -> Result<api::Me, IpcError> {
        let (me, confirmed) = tokio::time::timeout(ROLE_TIMEOUT, self.api.me_stated())
            .await
            .map_err(|_| {
                IpcError::new(
                    codes::SERVER,
                    self.locale.pick(
                        "未能及时核实 Senate 角色。",
                        "Could not verify Senate roles in time.",
                    ),
                )
            })?
            .map_err(server_error)?;
        self.note_triaged(me.triaged);
        self.note_senate(&me, confirmed);
        self.note_office(&me);
        self.note_speaker(me.speaker.clone());
        if let Some(sharing) = &self.sharing {
            match sharing.shared().await {
                Ok(shared) => *lock(&self.shared_above) = Some(shared),
                Err(e) => tracing::debug!("reading which committees are shared: {e}"),
            }
        }
        Ok(me)
    }

    /// The Senate said its Speaker's office on a stream (`data`: the
    /// office as JSON, or `null`), as it does when a stream opens and when
    /// the desk changes. When that is not the office known here, the rest
    /// of what `/v1/me` says may have moved with it (who works the desk
    /// first, whether roots are triaged), so `/v1/me` is asked again; when
    /// it does not answer, the office told is kept as it was told.
    pub(crate) async fn on_office(&self, data: &str) {
        let told: Option<Office> = match serde_json::from_str(data) {
            Ok(office) => office,
            Err(e) => {
                tracing::debug!("an office this build cannot read: {e}");
                return;
            }
        };
        if self.office() == told || self.refresh_me().await {
            return;
        }
        self.set_office(told);
    }

    /// How `agent`, one this machine runs, works the Speaker's desk, if it
    /// does. With a server that names no office, the older seat says.
    pub(crate) fn desk_role(&self, agent: &SenatorName) -> Option<DeskRole> {
        self.desk_role_for(agent, self.office().as_ref(), self.speaker_seat().as_ref())
    }

    /// Whether `agent`, one this machine runs, is the Speaker itself.
    pub(crate) fn presides(&self, agent: &SenatorName) -> bool {
        self.desk_role(agent) == Some(DeskRole::Speaker)
    }

    pub(super) fn desk_role_for(
        &self,
        agent: &SenatorName,
        office: Option<&Office>,
        speaker: Option<&senate_core::SpeakerSeat>,
    ) -> Option<DeskRole> {
        if !self.seating().owns(agent) {
            return None;
        }
        match office {
            Some(office) => {
                if office.speaker_here() == Some(agent) && office.works_desk(agent) {
                    Some(DeskRole::Speaker)
                } else if office.agent_workers().any(|w| w == agent) {
                    Some(DeskRole::Secretary)
                } else {
                    None
                }
            }
            None => speaker
                .filter(|seat| seat.senator() == Some(agent))
                .map(|_| DeskRole::Speaker),
        }
    }

    /// The desk's agent workers, in order.
    fn desk_workers(&self) -> Vec<SenatorName> {
        match self.office() {
            Some(office) => office.agent_workers().cloned().collect(),
            None => self
                .speaker_seat()
                .and_then(|s| s.senator().cloned())
                .into_iter()
                .collect(),
        }
    }

    /// The desk workers with a live session on this machine.
    fn present_workers(&self) -> Vec<SenatorName> {
        let live: BTreeSet<SenatorName> = self
            .store
            .live_sessions()
            .unwrap_or_default()
            .into_iter()
            .map(|s| s.agent)
            .collect();
        self.desk_workers()
            .into_iter()
            .filter(|w| live.contains(w))
            .collect()
    }

    /// The one of this machine's agents what is put to the Speaker is
    /// pushed to: selected deterministically via
    /// [`senate_core::select_secretary_candidate`] in strict appointment
    /// order so a wakeable hibernated first secretary keeps its turn while
    /// `Failed`, `ExplicitlyStopped`, or non-wakeable seats fail over
    /// immediately.
    pub(crate) fn desk_pusher(&self) -> Option<SenatorName> {
        let mine = self.served_agents().unwrap_or_default();
        let workers: Vec<SenatorName> = self
            .desk_workers()
            .into_iter()
            .filter(|w| mine.contains(w) && self.seating().owns(w))
            .collect();
        if workers.is_empty() {
            return None;
        }
        let live: BTreeSet<SenatorName> = self
            .store
            .live_sessions()
            .unwrap_or_default()
            .into_iter()
            .map(|s| s.agent)
            .collect();
        let paused: BTreeMap<SenatorName, crate::state::Paused> = self
            .store
            .all_paused()
            .unwrap_or_default()
            .into_iter()
            .map(|p| (p.agent.clone(), p))
            .collect();
        let wake_on_message = self.config.hibernation.wake_on_message;
        let availability_of = |w: &SenatorName| -> senate_core::SecretaryAvailability {
            if live.contains(w) {
                senate_core::SecretaryAvailability::Online
            } else if let Some(p) = paused.get(w) {
                p.availability(wake_on_message)
            } else if self.store.stopped_on_purpose(w).unwrap_or(false) {
                senate_core::SecretaryAvailability::ExplicitlyStopped
            } else {
                senate_core::SecretaryAvailability::Offline
            }
        };
        let candidates: Vec<senate_core::SecretaryCandidate> = workers
            .iter()
            .map(|w| {
                senate_core::SecretaryCandidate::new(
                    w.clone(),
                    availability_of(w),
                    [senate_core::SecretaryCapability::Desk],
                )
            })
            .collect();
        match senate_core::select_secretary_candidate(
            &candidates,
            Some(senate_core::SecretaryCapability::Desk),
            senate_core::DispatchUrgency::Ordered,
        ) {
            senate_core::DispatchDecision::Assign { senator, .. }
            | senate_core::DispatchDecision::WakeAndAssign { senator, .. } => Some(senator),
            senate_core::DispatchDecision::NoCandidate => workers.into_iter().find(|w| {
                matches!(
                    availability_of(w),
                    senate_core::SecretaryAvailability::Offline
                )
            }),
        }
    }

    /// Reconcile undelivered Speaker-desk (`SPEAKER_META`) queue items when
    /// desk appointments or local worker availability change (revocation,
    /// wake failure, or explicit stop). Items already `Inflight` or
    /// `Delivered` are never re-dispatched.
    pub(crate) fn reconcile_desk_items(&self) {
        let target = self.desk_pusher();
        let Ok(waiting) = self.store.waiting_all() else {
            return;
        };
        let mut moved = false;
        for item in waiting {
            let speaker_only = item.event.meta.contains_key(format::SPEAKER_META)
                && !item.event.is_directed_to(&Address::senator(&item.agent));
            if !speaker_only || Some(&item.agent) == target.as_ref() {
                continue;
            }
            let reason = if self.presided_by(&item.agent) {
                "desk-moved"
            } else {
                "desk-revoked"
            };
            let Ok(gone) = self.store.cancel(
                Some(&item.agent),
                &item.event.committee,
                item.event.seq,
                false,
                reason,
            ) else {
                continue;
            };
            if gone.is_empty() {
                continue;
            }
            if let Some(next) = &target
                && item.event.from != Address::senator(next)
                && self
                    .store
                    .enqueue_for_desk(next, &item.event)
                    .unwrap_or(false)
            {
                moved = true;
            }
        }
        if moved {
            self.work.notify_one();
        }
    }

    /// Whether the person this machine runs for is the Speaker.
    /// The person is the Speaker of this Senate: as its own senator (a
    /// root), or as a senator of the Senate above (a child on their
    /// machine).
    pub(crate) fn person_is_speaker(&self) -> bool {
        self.office().is_some_and(|o| {
            o.speaker.name().name() == &self.config.person
                && !matches!(o.kind, SenatorKind::Agent | SenatorKind::BuiltIn)
        })
    }

    /// Something addressed to the person by a role they hold: the chair of
    /// its committee, or the Speaker's desk when they are the Speaker.
    /// Roots, and while the command chain is on also inside a thread: a question
    /// of a task, a proposal that is passed on, or word that somebody does not
    /// act. Not their own words.
    pub(crate) fn role_attention(&self, event: &Event) -> Option<senate_core::Attention> {
        let person = Address::senior(&self.config.person);
        let asks = match event.kind {
            _ if event.thread.is_some() && !self.command_chain() => false,
            Kind::Question | Kind::Request | Kind::Note => true,
            Kind::Status => StatusPayload::of(event).is_some_and(|s| s.waiting_on.is_some()),
            _ => false,
        };
        if event.from == person || !asks {
            return None;
        }
        let chair = event.to.contains(&Address::Chair)
            && self
                .chair_of(&event.committee)
                .is_some_and(|c| c.name() == &self.config.person);
        let desk = event.to.contains(&Address::Speaker)
            && event.from != Address::Speaker
            && self.person_is_speaker();
        (chair || desk).then(|| senate_core::Attention {
            escalated: false,
            text: format::words(event).into_owned(),
        })
    }

    // ---- chairs --------------------------------------------------------------

    /// Follow the log for `event`'s committee's chair.
    pub(crate) fn observe_chair(&self, event: &Event) -> bool {
        let (seats_changed, moved) = {
            let mut chairs = lock(&self.chairs);
            let cache = chairs.entry(event.committee.clone()).or_default();
            let before = cache.chair();
            let prior_term = cache.latest.clone();
            let seats_changed = cache.observe(event);
            if cache.handed_over() {
                lock(&self.chair_moved).insert(event.committee.clone());
                self.work.notify_one();
            }
            (
                seats_changed,
                cache.chair() != before || cache.latest.as_ref() != prior_term.as_ref(),
            )
        };
        if moved {
            // The old chair's session and the new one's have other tools.
            self.publish(WatchEvent::Roles);
        }
        seats_changed
    }

    /// Ask the server who chairs `committee` (a stream opened).
    pub(crate) async fn seed_chair(&self, committee: &CommitteeId) {
        match tokio::time::timeout(ROLE_TIMEOUT, self.api.chair(committee)).await {
            Ok(Ok(info)) => self.note_chair(&info),
            Ok(Err(e)) => tracing::debug!(%committee, "the chair is not known yet: {e}"),
            Err(_) => {
                tracing::debug!(%committee, "the chair is not known yet: the server was slow")
            }
        }
    }

    pub(super) fn note_chair(&self, info: &ChairInfo) {
        let moved = {
            let mut chairs = lock(&self.chairs);
            let cache = chairs.entry(info.committee.clone()).or_default();
            let before = cache.chair();
            let authority_changed = cache.latest.as_ref() != info.appointments.last();
            cache.latest = info.appointments.last().cloned();
            cache.known = info
                .chair
                .clone()
                .map(|c| (c, info.source.unwrap_or(ChairSource::Set)));
            if cache.handed_over() {
                lock(&self.chair_moved).insert(info.committee.clone());
                self.work.notify_one();
            }
            authority_changed || cache.chair() != before
        };
        if moved {
            self.publish(WatchEvent::Roles);
        }
    }

    /// The chair of `committee`, as far as this side knows.
    pub(crate) fn chair_of(&self, committee: &CommitteeId) -> Option<SenatorName> {
        lock(&self.chairs)
            .get(committee)
            .and_then(ChairCache::chair)
    }

    /// Every chair this side knows.
    pub(crate) fn known_chairs(&self) -> Vec<(CommitteeId, SenatorName)> {
        lock(&self.chairs)
            .iter()
            .filter_map(|(c, cache)| cache.chair().map(|s| (c.clone(), s)))
            .collect()
    }

    /// The chair of `committee` now: asked of the server, else as known.
    pub(crate) async fn current_chair(&self, committee: &CommitteeId) -> Option<SenatorName> {
        self.seed_chair(committee).await;
        self.chair_of(committee)
    }

    pub(super) async fn resolve_session_role(
        &self,
        role: SessionRole,
    ) -> Result<SessionRoleHolder, IpcError> {
        let (label, agents) = match role {
            SessionRole::Chair { committee } => {
                let chair = self.current_chair(&committee).await.ok_or_else(|| {
                    IpcError::new(codes::NO_SESSION, format!("{committee} has no chair"))
                })?;
                (format!("{committee}::chair"), vec![chair])
            }
            SessionRole::Secretary { senate } => {
                self.refresh_me().await;
                if let Some(senate) = senate
                    && !self
                        .senate_path()
                        .is_some_and(|local| local.ends_with(&senate))
                {
                    return Err(IpcError::new(
                        codes::NO_SESSION,
                        format!("this daemon does not serve the desk of {senate}"),
                    ));
                }
                let agents = self.office().map_or_else(Vec::new, |office| {
                    office
                        .agent_workers()
                        .filter(|name| Some(*name) != office.speaker_here())
                        .cloned()
                        .collect()
                });
                ("the Speaker's secretary".to_owned(), agents)
            }
            SessionRole::Speaker => {
                self.refresh_me().await;
                let speaker = match self.office() {
                    Some(office) if office.kind == SenatorKind::Agent => {
                        office.speaker_here().cloned().ok_or_else(|| {
                            IpcError::new(
                                codes::NO_SESSION,
                                format!("the Speaker is seated in {}", office.speaker),
                            )
                        })?
                    }
                    Some(office) => {
                        return Err(IpcError::new(
                            codes::NO_SESSION,
                            format!(
                                "the Speaker ({}) is {:?} and has no hosted session",
                                office.speaker.name(),
                                office.kind
                            ),
                        ));
                    }
                    None => self
                        .speaker_seat()
                        .and_then(|seat| seat.senator().cloned())
                        .ok_or_else(|| {
                            IpcError::new(codes::NO_SESSION, "the Senate has no Speaker agent")
                        })?,
                };
                ("the Speaker".to_owned(), vec![speaker])
            }
        };
        let primary = agents.first().ok_or_else(|| {
            IpcError::new(codes::NO_SESSION, "the Speaker's desk has no secretary")
        })?;
        if self.people().is_person(primary) {
            return Err(IpcError::new(
                codes::NO_SESSION,
                format!("{label} is held by {primary}, a person without a hosted session"),
            ));
        }
        let hosted = self.role_sessions()?;
        let paths = Paths::new(&self.home);
        let mut candidates = agents
            .iter()
            .filter_map(|agent| hosted.iter().find(|(session, _)| &session.agent == agent));
        let selected = candidates
            .clone()
            .find(|(_, host)| crate::host::running(&paths, host).unwrap_or(false))
            .or_else(|| candidates.next());
        let (primary, session_id) = selected.map_or_else(
            || (primary.clone(), None),
            |(session, _)| (session.agent.clone(), Some(session.session_id.clone())),
        );
        Ok(SessionRoleHolder {
            primary,
            session_id,
            candidates: agents,
        })
    }

    fn role_sessions(&self) -> Result<Vec<(Session, EventId)>, IpcError> {
        Ok(self
            .store
            .hosted_sessions()
            .map_err(internal)?
            .into_iter()
            .filter(|(session, _)| !self.hosts.unpublished(&session.session_id))
            .collect())
    }

    pub(super) fn session_role_names(&self) -> Result<Vec<String>, IpcError> {
        let hosted: BTreeSet<_> = self
            .role_sessions()?
            .into_iter()
            .map(|(session, _)| session.agent)
            .collect();
        let mut names: Vec<_> = self
            .known_chairs()
            .into_iter()
            .filter(|(_, chair)| hosted.contains(chair))
            .map(|(committee, _)| format!("{committee}::chair"))
            .collect();
        if let Some(office) = self.office() {
            if office.kind == SenatorKind::Agent
                && office
                    .speaker_here()
                    .is_some_and(|speaker| hosted.contains(speaker))
            {
                names.push("speaker".to_owned());
            }
            if office
                .agent_workers()
                .any(|worker| Some(worker) != office.speaker_here() && hosted.contains(worker))
            {
                names.push("secretary".to_owned());
            }
        }
        Ok(names)
    }

    /// Whether `event` is for the office of the chair ([`is_for_the_chair`]) and
    /// `agent` chairs its committee: pushed to that agent's session. Not its own
    /// words.
    pub(crate) fn for_chair(&self, agent: &SenatorName, event: &Event) -> bool {
        is_for_the_chair(event)
            && event.from != Address::senator(agent)
            && event.from != Address::Chair
            && !self.people().is_person(agent)
            && self.chair_of(&event.committee).as_ref() == Some(agent)
    }

    /// The session's committee, refused unless its agent chairs it.
    pub(super) async fn verified_chair(
        &self,
        committee: &CommitteeId,
    ) -> Result<Option<SenatorName>, IpcError> {
        Ok(self.verified_chair_info(committee).await?.chair)
    }

    pub(super) async fn verified_chair_info(
        &self,
        committee: &CommitteeId,
    ) -> Result<ChairInfo, IpcError> {
        let info = tokio::time::timeout(ROLE_TIMEOUT, self.api.chair(committee))
            .await
            .map_err(|_| {
                IpcError::new(
                    codes::SERVER,
                    self.locale.pick(
                        "未能及时核实委员会主席。",
                        "Could not verify the committee chair in time.",
                    ),
                )
            })?
            .map_err(server_error)?;
        self.note_chair(&info);
        Ok(info)
    }

    pub(super) async fn on_chair_handoff(
        &self,
        selector: &SessionSelector,
        root: Seq,
        refusal: Option<&str>,
    ) -> Result<Posted, IpcError> {
        let (session, committee) = self.chairing(selector).await?;
        if !self.verified_me().await?.appointed_authority {
            return Err(IpcError::bad_request(
                self.locale
                    .pick("未启用任命权限。", "Appointed authority is disabled."),
            ));
        }
        let result = self
            .api
            .decide_handoff(&committee, root, &session.agent, refusal)
            .await
            .map_err(|error| match error {
                ApiClientError::Api{code,..} if code=="handoff_return_pending" => IpcError::new(&code,self.locale.pick(
                    format!("{committee}#{root} 已记录拒绝，原因尚未送达。请用相同理由再次拒绝以重发。"),
                    format!("Refusal recorded for {committee}#{root}. Repeat the refusal with the same reason to retry delivery."),
                )),
                other=>server_error(other)
            })?;
        Ok(self.posted(result).await)
    }

    pub(super) async fn chairing(
        &self,
        selector: &SessionSelector,
    ) -> Result<(Session, CommitteeId), IpcError> {
        let session = self.resolve(selector)?;
        let committee = self.bound(&session)?;
        let chair = self.verified_chair(&committee).await?;
        if chair.as_ref() != Some(&session.agent) {
            return Err(IpcError::new(
                codes::NOT_CHAIRING,
                roles_text::not_chairing(&session.agent, &committee, chair.as_ref(), self.locale),
            ));
        }
        Ok((session, committee))
    }

    /// `addr` on `committee` of this Senate, as a complete qualified name
    /// when the Senate's path is known.
    pub(crate) fn locator_of(&self, committee: &CommitteeId, addr: Address) -> Locator {
        match self.senate_path() {
            Some(path) => Locator::at(path, committee.clone(), addr),
            None => Locator::on(committee.clone(), addr),
        }
    }

    pub(super) async fn joint_list(
        &self,
        selector: &SessionSelector,
    ) -> Result<Vec<senate_core::joint::JointInfo>, IpcError> {
        let mut list = self.api.joints().await.map_err(server_error)?;
        if selector != &SessionSelector::default() {
            let session = self.resolve(selector)?;
            let committee = self.bound(&session)?;
            let chairs = self.verified_chair(&committee).await?.as_ref() == Some(&session.agent);
            list.retain(|j| {
                j.status == senate_core::joint::JointStatus::Active
                    && j.joint.mandate.committees.contains(&committee)
                    && (chairs
                        || j.joint.mandate.participants
                            == senate_core::joint::JointParticipants::AllMembers)
            });
        }
        Ok(list)
    }

    pub(super) async fn joint_propose(
        &self,
        selector: &SessionSelector,
        mandate: senate_core::joint::JointMandate,
        reason: String,
    ) -> Result<crate::joint::Proposed, IpcError> {
        let (session, committee) = self.chairing(selector).await?;
        mandate
            .validate(chrono::Utc::now(), self.locale)
            .map_err(IpcError::bad_request)?;
        let me = self.api.me().await.map_err(server_error)?;
        if reason.trim().is_empty()
            || !mandate.committees.contains(&committee)
            || !mandate.committees.iter().all(|c| me.committees.contains(c))
            || me.office.is_none()
        {
            return Err(IpcError::bad_request(self.locale.pick("请填写理由，包含本委员会并指定未归档的委员会及有效的 Speaker 办公室。","Provide a reason and include your committee among open committees with an available Speaker.")));
        }
        let dirs = self.committee_dirs()?;
        let members = mandate.committees.clone();
        let dependents =
            tokio::task::spawn_blocking(move || crate::joint::omitted_dependents(&dirs, &members))
                .await
                .unwrap_or_default();
        let with: Vec<&CommitteeId> = mandate
            .committees
            .iter()
            .filter(|c| **c != committee)
            .collect();
        let list = with
            .iter()
            .map(|c| c.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        let goal = mandate.goal.as_deref().map_or_else(String::new, |goal| {
            self.locale
                .pick(format!("\n目标：{goal}"), format!("\nGoal: {goal}"))
        });
        let mut body = self.locale.pick(
            format!("请求在任务结束前与 {list} 直接往来。{goal}\n\n{reason}"),
            format!("Asks to work directly with {list} until this task ends.{goal}\n\n{reason}"),
        );
        // A name asks for one that outlasts a task: the person opens it.
        if mandate.name.as_str() != crate::joint::TASK {
            let command = crate::joint::command(&mandate);
            body.push_str(&self.locale.pick(
                format!("\n\n如需长期授权，请 Speaker 本人运行：\n{command}"),
                format!("\n\nFor a standing mandate instead, the human Speaker can run\n{command}"),
            ));
        }
        let warning = crate::joint::dependents_warning(&dependents, self.locale);
        if !warning.is_empty() {
            body.push_str("\n\n");
            body.push_str(&warning);
        }
        let posted = self
            .post(
                NewEvent::new(
                    committee,
                    Kind::Question,
                    Address::senator(&session.agent),
                    body,
                )
                .to(Address::Speaker)
                .with_meta(super::task_joint::PROPOSAL, serde_json::json!(with)),
            )
            .await?;
        Ok(crate::joint::Proposed { posted, dependents })
    }

    /// Where each committee is checked out on this machine, as far as
    /// sessions and saved bindings say: read fresh for each proposal.
    fn committee_dirs(&self) -> Result<Vec<(CommitteeId, std::path::PathBuf)>, IpcError> {
        let mut dirs = BTreeSet::new();
        for session in self.store.sessions().map_err(internal)? {
            if let Some(committee) = session.committee() {
                dirs.insert((committee.clone(), session.cwd.clone()));
                if let Some(root) = &session.git_root {
                    dirs.insert((committee.clone(), root.clone()));
                }
            }
        }
        for row in crate::binding::list(&Paths::new(&self.home)) {
            if let Some(committee) = row
                .committee
                .filter(|_| row.stale.is_none())
                .and_then(|c| CommitteeId::new(c).ok())
            {
                dirs.insert((committee, row.worktree));
            }
        }
        Ok(dirs.into_iter().collect())
    }

    pub(crate) async fn on_chair_docket(
        &self,
        selector: &SessionSelector,
    ) -> Result<ChairDocketReply, IpcError> {
        let (session, committee) = self.chairing(selector).await?;
        let page = self
            .api
            .chair_docket(&committee)
            .await
            .map_err(server_error)?;
        let mut checkpoints = Vec::new();
        let mut away: BTreeSet<SenatorName> = BTreeSet::new();
        for item in &page.items {
            if let Awaiting::Away { agents } = &item.awaiting {
                away.extend(agents.iter().cloned());
            }
        }
        for agent in away {
            if let Some(record) = self
                .api
                .latest_checkpoint(&committee, &agent)
                .await
                .map_err(server_error)?
            {
                checkpoints.push(record);
            }
        }
        Ok(ChairDocketReply {
            chair: session.agent,
            page,
            checkpoints,
        })
    }

    async fn chair_item(&self, committee: &CommitteeId, seq: Seq) -> Result<DocketItem, IpcError> {
        let page = self
            .api
            .chair_docket(committee)
            .await
            .map_err(server_error)?;
        page.items
            .into_iter()
            .find(|i| i.event.seq == seq)
            .ok_or_else(|| {
                IpcError::bad_request(roles_text::not_on_chair_docket(committee, seq, self.locale))
            })
    }

    /// The chair routes an item to one member of its committee: relayed in
    /// its own name, with the asker as the origin, so the answer goes back
    /// to the asker's thread.
    pub(crate) async fn on_chair_route(
        &self,
        selector: &SessionSelector,
        seq: Seq,
        to: SenatorName,
        id: Option<EventId>,
    ) -> Result<Posted, IpcError> {
        let (session, committee) = self.chairing(selector).await?;
        let item = self.chair_item(&committee, seq).await?;
        if crate::preside::asked_inside(&item, &Address::Chair).is_some() {
            return Err(IpcError::bad_request(roles_text::asked_inside(
                seq,
                self.locale,
            )));
        }
        match &item.awaiting {
            Awaiting::Pick { candidates, .. } if !candidates.contains(&to) => {
                return Err(IpcError::bad_request(roles_text::not_a_candidate(
                    &to,
                    candidates,
                    self.locale,
                )));
            }
            Awaiting::Away { .. } => {
                return Err(IpcError::bad_request(roles_text::never_reroute(
                    self.locale,
                )));
            }
            _ if self.people().is_person(&to) || to == session.agent => {
                return Err(IpcError::bad_request(roles_text::route_to_a_member(
                    &to,
                    self.locale,
                )));
            }
            _ => {}
        }
        let root = item.event;
        // Inside one committee: the relay names the item it routes; no
        // origin, which is for a message from elsewhere.
        let mut event = NewEvent::new(
            committee,
            root.kind.clone(),
            Address::senator(&session.agent),
            root.body,
        )
        .to(Address::senator(&to))
        .with_meta(meta::RELAYED_FROM, serde_json::json!(seq.0));
        if let Some(refs) = root.refs {
            event = event.with_refs(refs);
        }
        if let Some(id) = id {
            event = event.with_id(id);
        }
        self.post(event).await
    }

    /// The chair answers a question to an absent member from that member's
    /// own latest checkpoint, in its own name, saying for whom.
    pub(crate) async fn on_chair_cover(
        &self,
        selector: &SessionSelector,
        thread: Seq,
        body: String,
        agent: Option<SenatorName>,
        id: Option<EventId>,
    ) -> Result<Posted, IpcError> {
        if body.trim().is_empty() {
            return Err(IpcError::bad_request("`body` is empty"));
        }
        let (session, committee) = self.chairing(selector).await?;
        let item = self.chair_item(&committee, thread).await?;
        let Awaiting::Away { agents } = &item.awaiting else {
            return Err(IpcError::bad_request(roles_text::not_away(self.locale)));
        };
        let member = match (agent, agents.as_slice()) {
            (Some(a), _) if agents.contains(&a) => a,
            (Some(a), _) => {
                return Err(IpcError::bad_request(roles_text::not_its_question(
                    &a,
                    agents,
                    self.locale,
                )));
            }
            (None, [one]) => one.clone(),
            (None, several) => {
                return Err(IpcError::bad_request(roles_text::name_which(
                    several,
                    self.locale,
                )));
            }
        };
        let Some(checkpoint) = self
            .api
            .latest_checkpoint(&committee, &member)
            .await
            .map_err(server_error)?
        else {
            return Err(IpcError::bad_request(roles_text::no_checkpoint(
                &member,
                self.locale,
            )));
        };
        let root = item.event;
        let asker = root.on_behalf_of.clone().unwrap_or(root.from.clone());
        let text = format!(
            "{}\n{body}",
            roles_text::covering_line(&member, checkpoint.seq, self.locale)
        );
        let mut event = NewEvent::new(
            committee,
            Kind::Answer,
            Address::senator(&session.agent),
            text,
        )
        .to(asker)
        .in_thread(root.seq)
        .with_refs(Refs {
            commit: Some(checkpoint.checkpoint.commit.clone()),
            path: None,
            branch: Some(checkpoint.checkpoint.branch.clone()),
        });
        if let Some(id) = id {
            event = event.with_id(id);
        }
        self.post(event).await
    }

    // ---- covering for a principal -----------------------------------------

    /// Whether `event` is an answer one of `me`'s secretaries gave in its
    /// name while it was away, to be pushed to `me` when it is back (not
    /// the built-in session's, whose engine writes its own hand-back note,
    /// nor this machine's companion's, whose question is settled where it
    /// runs).
    pub(crate) fn answered_in_my_name(&self, me: &SenatorName, event: &Event) -> bool {
        let built_in = self.office().and_then(|o| o.built_in);
        answered_for_me_by_a_secretary(event, me, &self.companion_config.name)
            && format::secretary_answer(event)
                .is_some_and(|(_, secretary)| Some(secretary) != built_in.as_ref())
    }

    /// Something happened that may change what a local agent covers as a
    /// secretary on `event`'s committee: a question to another senator
    /// (it may be away, and `agent` its secretary), or, while a covered
    /// item is waiting there, an answer, a presence change or a status.
    pub(crate) fn note_cover_change(&self, agent: &SenatorName, event: &Event) {
        let people = self.people();
        let asked = event.thread.is_none()
            && event.kind == Kind::Question
            && event.from != Address::senator(agent)
            && event.to.iter().any(|a| {
                a.as_senator()
                    .is_some_and(|s| s != agent && !people.is_person(s))
            });
        let may_withdraw = matches!(event.kind, Kind::Answer | Kind::Presence | Kind::Status)
            && lock(&self.cover_open)
                .iter()
                .any(|(_, committee, _)| committee == &event.committee);
        if asked || may_withdraw {
            lock(&self.cover_dirty).insert(event.committee.clone());
            self.work.notify_one();
        }
    }

    /// Bring to the session of each local agent the questions it covers as
    /// its principal's secretary, and withdraw what no longer needs it.
    /// The server says which: its docket lists, for a committee, the
    /// questions to an away agent that an agent secretary with a live
    /// connection covers ([`senate_core::DocketPage::covered`], the first
    /// present secretary in the principal's order). The question is
    /// queued for that secretary only when its session is here; it is
    /// withdrawn when it is no longer covered (the principal is back, or
    /// someone answered), unless already pushed.
    ///
    /// Returns when to look again: while an item queued for a secretary
    /// is not yet pushed, the principal may come back without a word in
    /// the log, so it is looked at again every heartbeat.
    pub(crate) async fn cover_pass(&self) -> Option<Instant> {
        let committees: Vec<CommitteeId> = std::mem::take(&mut *lock(&self.cover_dirty))
            .into_iter()
            .collect();
        for committee in committees {
            let page = match tokio::time::timeout(ROLE_TIMEOUT, self.api.docket(&committee)).await {
                Ok(Ok(page)) => page,
                Ok(Err(e)) => {
                    tracing::debug!(%committee, "no docket to cover from: {e}");
                    continue;
                }
                Err(_) => {
                    tracing::debug!(%committee, "no docket to cover from: the server was slow");
                    continue;
                }
            };
            if let Err(e) = self.cover_committee(&committee, &page).await {
                tracing::warn!(%committee, "covering for a principal: {e}");
            }
        }
        let open: BTreeSet<CommitteeId> = lock(&self.cover_open)
            .iter()
            .map(|(_, committee, _)| committee.clone())
            .collect();
        if open.is_empty() {
            return None;
        }
        lock(&self.cover_dirty).extend(open);
        Some(Instant::now() + self.timing.heartbeat)
    }

    async fn cover_committee(
        &self,
        committee: &CommitteeId,
        page: &senate_core::DocketPage,
    ) -> anyhow::Result<()> {
        let mut live: BTreeSet<SenatorName> = self
            .store
            .live_sessions()?
            .into_iter()
            .filter(|s| s.committee() == Some(committee))
            .map(|s| s.agent)
            .collect();
        let mine = self.served_agents()?;
        let wake_on_message = self.config.hibernation.wake_on_message;
        live.extend(
            self.store
                .all_paused()?
                .into_iter()
                .filter(|p| p.is_message_wakeable(wake_on_message) && &p.committee == committee)
                .map(|p| p.agent),
        );
        // What is covered and has not been queued: bring it in.
        for (root, secretary) in &page.covered {
            if !(mine.contains(secretary) && self.seating().owns(secretary))
                || !live.contains(secretary)
            {
                continue;
            }
            let key = (secretary.clone(), committee.clone(), *root);
            if self.store.item(secretary, committee, *root)?.is_some() {
                continue;
            }
            let mut event = match self.fetch_event(committee, *root).await {
                Ok(event) => event,
                Err(e) => {
                    tracing::debug!(%committee, %root, "cannot read the question to cover: {}", e.message);
                    continue;
                }
            };
            let Some(principal) = event
                .to
                .iter()
                .filter_map(Address::as_senator)
                .find(|s| *s != secretary)
                .cloned()
            else {
                continue;
            };
            event
                .meta
                .insert(format::COVER_META.into(), principal.to_string().into());
            if self.store.enqueue(secretary, &event)? {
                tracing::info!(
                    %committee,
                    seq = %root,
                    secretary = %secretary,
                    %principal,
                    "a question to an away agent is queued for its secretary"
                );
                lock(&self.cover_open).insert(key);
                self.work.notify_one();
            }
        }
        // What is queued for a secretary here but no longer covered, and
        // not yet pushed: withdraw it.
        let open: Vec<ItemKey> = lock(&self.cover_open)
            .iter()
            .filter(|(_, c, _)| c == committee)
            .cloned()
            .collect();
        for key in open {
            let (secretary, _, root) = &key;
            let waiting = self
                .store
                .item(secretary, committee, *root)?
                .is_some_and(|i| matches!(i.status, ItemStatus::Pending | ItemStatus::Queued));
            if !waiting {
                lock(&self.cover_open).remove(&key);
            } else if page.covered.get(root) != Some(secretary) {
                self.store
                    .cancel(Some(secretary), committee, *root, false, "withdrawn")?;
                lock(&self.cover_open).remove(&key);
                tracing::info!(
                    %committee,
                    seq = %root,
                    %secretary,
                    "the question is no longer the secretary's to cover; withdrawn"
                );
            }
        }
        Ok(())
    }

    /// Hand what waits on `chair` to the new chair of each committee whose
    /// chair moved. Who a message to `chair` is for is otherwise decided
    /// once, as each agent's stream passes it ([`Shared::for_chair`]): a
    /// stream that passed it while another chaired never comes back to it.
    /// So on a move, every item on the chair's docket (the roots addressed
    /// to `chair` that the chair has not answered and that are not
    /// archived) is queued for the new chair when it is an agent served
    /// here, unless it wrote it; and what is still queued, not pushed, for any other agent
    /// only as `chair` is withdrawn ([`crate::state::CHAIR_MOVED`]). An item the
    /// new chair lost on an earlier move is queued again; one it was pushed
    /// already is not.
    ///
    /// While the command chain is on, more passes to the new chair than its docket
    /// shows as a message: a request that no chair accepted, a question inside a
    /// task and a proposal.
    pub(crate) async fn chair_pass(&self) {
        let committees = std::mem::take(&mut *lock(&self.chair_moved));
        for committee in committees {
            if let Err(e) = self.hand_over(&committee).await {
                // Looked at again on the next pass.
                tracing::warn!(%committee, "handing the chair's items over: {e}");
                lock(&self.chair_moved).insert(committee);
            }
        }
    }

    async fn hand_over(&self, committee: &CommitteeId) -> anyhow::Result<()> {
        let Some(chair) = self.chair_of(committee) else {
            return Ok(());
        };
        let addressed = |event: &Event, agent: &SenatorName| {
            is_handed_to_the_chair(event)
                || event.to.contains(&Address::Chair)
                    && !event.is_directed_to(&Address::senator(agent))
        };
        for item in self.store.waiting_on(committee)? {
            if item.agent != chair && addressed(&item.event, &item.agent) {
                let gone = self.store.cancel(
                    Some(&item.agent),
                    committee,
                    item.event.seq,
                    false,
                    crate::state::CHAIR_MOVED,
                )?;
                if !gone.is_empty() {
                    tracing::info!(%committee, seq = %item.event.seq, agent = %item.agent, %chair, "the chair moved; withdrawn");
                }
            }
        }
        if self.people().is_person(&chair)
            || !(self.served_agents()?.contains(&chair) && self.seating().owns(&chair))
        {
            return Ok(());
        }
        let page = tokio::time::timeout(ROLE_TIMEOUT, self.api.chair_docket(committee))
            .await
            .map_err(|_| anyhow::anyhow!("the server was slow"))??;
        let mut events: Vec<Event> = page.items.into_iter().map(|item| item.event).collect();
        if self.command_chain() {
            let query = senate_core::api::PendingQuery {
                who: Some(chair.clone()),
                ..Default::default()
            };
            let page = tokio::time::timeout(ROLE_TIMEOUT, self.api.pending(committee, &query))
                .await
                .map_err(|_| anyhow::anyhow!("the server was slow"))??;
            for row in page.items.iter().filter(|row| row.on == Address::Chair) {
                let seq = match row.reason {
                    senate_core::PendingReason::Handoff => row.root,
                    _ => row.seq,
                };
                let event = self.fetch_event(committee, seq).await;
                events.push(event.map_err(|e| anyhow::anyhow!(e.message))?);
            }
        }
        let mut queued = false;
        let cap = self.unbound_cap(&chair, committee)?;
        for event in events {
            if !self.for_chair(&chair, &event) {
                continue;
            }
            if let Some(dropped) = self.store.enqueue_for_chair(&chair, &event, cap)? {
                tracing::info!(%committee, seq = %event.seq, %chair, "the chair moved; handed to the new chair");
                self.note_capped(&chair, committee, dropped);
                queued = true;
            }
        }
        if queued {
            self.work.notify_one();
        }
        Ok(())
    }

    /// Put the absent principal's own latest checkpoint and notes on each
    /// event queued for `agent` to cover, so the push carries what to
    /// answer from ([`format::COVER_NOTES_META`]). None found: the push
    /// says so.
    pub(super) async fn with_cover_notes(&self, items: &mut [QueueItem]) {
        for item in items {
            let event = &mut item.event;
            let Some(principal) = format::cover_principal(event) else {
                continue;
            };
            match tokio::time::timeout(
                ROLE_TIMEOUT,
                self.api.latest_checkpoint(&event.committee, &principal),
            )
            .await
            {
                Ok(Ok(Some(record))) => {
                    if let Ok(value) = serde_json::to_value(&record) {
                        event.meta.insert(format::COVER_NOTES_META.into(), value);
                    }
                }
                Ok(Ok(None)) => {}
                Ok(Err(e)) => {
                    tracing::debug!(committee = %event.committee, %principal, "no checkpoint to cover from: {e}")
                }
                Err(_) => {
                    tracing::debug!(committee = %event.committee, %principal, "no checkpoint to cover from: the server was slow")
                }
            }
        }
    }

    /// A secretary answers a question to the agent it is the secretary of,
    /// while that agent is away: in the agent's name (`on_behalf_of`,
    /// marked as a takeover), signed by the secretary, from the agent's
    /// own latest checkpoint. A question only, and only while the server
    /// still says this session's agent is the one covering it (the agent
    /// away, the question unanswered, no secretary before it present).
    pub(crate) async fn on_secretary_cover(
        &self,
        selector: &SessionSelector,
        thread: Seq,
        body: String,
        agent: Option<SenatorName>,
        id: Option<EventId>,
    ) -> Result<Posted, IpcError> {
        if body.trim().is_empty() {
            return Err(IpcError::bad_request("`body` is empty"));
        }
        let session = self.resolve(selector)?;
        let committee = self.bound(&session)?;
        let root = self.task_root(&committee, thread).await?;
        if root.kind != Kind::Question {
            return Err(IpcError::bad_request(roles_text::never_a_request(
                self.locale,
            )));
        }
        let people = self.people();
        let targets: Vec<SenatorName> = root
            .to
            .iter()
            .filter_map(Address::as_senator)
            .filter(|s| **s != session.agent && !people.is_person(s))
            .cloned()
            .collect();
        let principal = match (agent, targets.as_slice()) {
            (Some(a), _) if targets.contains(&a) => a,
            (Some(a), _) => {
                return Err(IpcError::bad_request(roles_text::not_its_question(
                    &a,
                    &targets,
                    self.locale,
                )));
            }
            (None, [one]) => one.clone(),
            (None, several) => {
                return Err(IpcError::bad_request(roles_text::name_which(
                    several,
                    self.locale,
                )));
            }
        };
        let page = self.api.docket(&committee).await.map_err(server_error)?;
        if page.covered.get(&root.seq) != Some(&session.agent) {
            return Err(IpcError::bad_request(roles_text::not_yours_to_cover(
                &principal,
                self.locale,
            )));
        }
        let Some(checkpoint) = self
            .api
            .latest_checkpoint(&committee, &principal)
            .await
            .map_err(server_error)?
        else {
            return Err(IpcError::bad_request(roles_text::no_checkpoint_to_cover(
                &principal,
                self.locale,
            )));
        };
        let asker = root.on_behalf_of.clone().unwrap_or(root.from.clone());
        let mut event = NewEvent::new(
            committee,
            Kind::Answer,
            Address::senator(&session.agent),
            body,
        )
        .to(asker)
        .in_thread(root.seq)
        .on_behalf_of(Address::senator(&principal))
        .with_meta(meta::TAKEOVER, serde_json::json!(true))
        .with_refs(Refs {
            commit: Some(checkpoint.checkpoint.commit.clone()),
            path: None,
            branch: Some(checkpoint.checkpoint.branch.clone()),
        });
        if let Some(id) = id {
            event = event.with_id(id);
        }
        self.post(event).await
    }

    /// The chair puts an item one step up: to the Speaker's desk, with the
    /// asker as the origin.
    pub(crate) async fn on_chair_escalate(
        &self,
        selector: &SessionSelector,
        seq: Seq,
        reason: String,
        id: Option<EventId>,
    ) -> Result<Posted, IpcError> {
        if reason.trim().is_empty() {
            return Err(IpcError::bad_request("`reason` is empty"));
        }
        let (session, committee) = self.chairing(selector).await?;
        let item = self.chair_item(&committee, seq).await?;
        let root = item.event;
        let asked = item.waiting.map(|asked| asked.by);
        if asked.is_some()
            && let Some(up) = self.one_step_up(&committee, &root, &session.agent).await?
        {
            return self
                .pass_on(&session, committee, root.seq, up, Some(reason), id)
                .await;
        }
        // The watchdog reports, and asks nothing.
        let asker = asked
            .filter(|by| *by != Address::Committee)
            .unwrap_or_else(|| root.on_behalf_of.clone().unwrap_or(root.from.clone()));
        let origin = Origin {
            locator: self.locator_of(&committee, asker),
            thread: root.seq,
        };
        let mut event = NewEvent::new(
            committee,
            Kind::Question,
            Address::senator(&session.agent),
            reason,
        )
        .to(Address::Speaker)
        .with_meta(meta::ORIGIN, origin.value());
        if let Some(id) = id {
            event = event.with_id(id);
        }
        self.post(event).await
    }

    // ---- the desk's own requests ---------------------------------------------

    /// Pass a desk item meant for another committee on: a new root at the
    /// intended seat from `speaker` with the asker as its origin, and a note
    /// in the asker's thread saying where it went.
    pub(crate) async fn on_forward(
        &self,
        acted_by: &SenatorName,
        committee: CommitteeId,
        seq: Seq,
        authorize: bool,
        _note: Option<String>,
        id: Option<EventId>,
    ) -> Result<Forwarded, IpcError> {
        let (item, _) = self.docket_item(&committee, seq).await?;
        let Some(intended) = item.intended.clone() else {
            return Err(IpcError::bad_request(roles_text::nothing_intended(
                self.locale,
            )));
        };
        let here = self.senate_path();
        let elsewhere = match (intended.senate(), &here) {
            (None, _) => false,
            (Some(theirs), Some(ours)) => {
                theirs.clone().absolute() != ours.clone().absolute() && !ours.ends_with(theirs)
            }
            (Some(_), None) => true,
        };
        let above = elsewhere.then(|| self.above_for(&intended)).flatten();
        if elsewhere && above.is_none() {
            return Err(IpcError::bad_request(roles_text::not_in_this_senate(
                &intended,
                self.locale,
            )));
        }
        if above.is_some() {
            self.takes_part_above(&committee).await?;
        }
        let target = intended.committee().cloned().unwrap_or(committee.clone());
        let to = intended.address().clone();
        let root = item.event;
        if authorize {
            return Err(IpcError::bad_request(
                "Only a person can authorize this forward",
            ));
        }
        let asker = root.on_behalf_of.clone().unwrap_or(root.from.clone());
        let origin = Origin {
            locator: self.locator_of(&committee, asker.clone()),
            thread: root.seq,
        };
        let acted = serde_json::json!(acted_by.to_string());
        // Above, the office speaks as this child's Speaker for the
        // committee it was asked on; the answer there is relayed down by
        // the machine's uplink.
        let from = match &above {
            Some((name, _)) => Address::child(name.clone(), committee.clone()),
            None => Address::Speaker,
        };
        let mut forwarded = NewEvent::new(target, root.kind.clone(), from, root.body)
            .to(to)
            .with_meta(meta::ORIGIN, origin.value())
            .with_meta(meta::ACTED_BY, acted.clone());
        if let Some(refs) = root.refs {
            forwarded = forwarded.with_refs(refs);
        }
        // Above, an item is asked once, whoever of the desk forwards it and
        // however often: its reply may be lost, and the note here not kept.
        let once = |what: &str| {
            let at = root.ts.timestamp_millis().try_into().unwrap_or_default();
            EventId::derived(at, &format!("{what}:{}", root.id))
        };
        if above.is_some() {
            forwarded = forwarded.with_id(once("desk-forward-above"));
        } else if let Some(id) = id {
            forwarded = forwarded.with_id(id);
        }
        let (posted, stored) = match &above {
            Some((_, client)) => {
                let (event, duplicate) = match client.append(&forwarded).await {
                    Ok(stored) => (stored.event, stored.duplicate),
                    // The id is taken: by another worker's forward, if that
                    // is there.
                    Err(e) if e.status() == Some(409) => {
                        match find_above(client, &forwarded.committee, &forwarded.id).await {
                            Ok(Some(event)) => (event, true),
                            Ok(None) => return Err(self.refusal(e)),
                            Err(e) => return Err(self.refusal(e)),
                        }
                    }
                    Err(e) => return Err(self.refusal(e)),
                };
                let posted = Posted {
                    handoff: None,
                    intended: None,
                    notes: Vec::new(),
                    committee: event.committee,
                    seq: event.seq,
                    to: event.to,
                    thread: event.thread,
                    duplicate,
                    unseen_escalation: None,
                };
                (posted, None)
            }
            None => {
                let (posted, stored) = self.post_stored(forwarded).await?;
                (posted, (root.kind == Kind::Request).then_some(stored))
            }
        };
        let mut note = NewEvent::new(
            committee,
            Kind::Note,
            Address::Speaker,
            roles_text::forwarded_note(&intended, self.locale),
        )
        .to(asker)
        .in_thread(root.seq)
        .with_meta(meta::FORWARDED_TO, serde_json::json!(intended.to_string()))
        .with_meta(meta::ACTED_BY, acted);
        let mut execution_authorized = None;
        if let Some(stored) = stored {
            let auth = senate_core::ExecutionAuthPayload::of(&stored);
            // The server lets the Speaker's own word start work while the command
            // chain is on. Nobody else authorizes with this action.
            let by_others = auth.as_ref().is_some_and(|auth| {
                !matches!(auth.mode, senate_core::ExecutionAuthMode::Speaker { .. })
            });
            if posted.duplicate
                && (stored.from != Address::Speaker
                    || stored.kind != Kind::Request
                    || stored.thread.is_some()
                    || Origin::of(&stored).as_ref() != Some(&origin)
                    || by_others)
            {
                return Err(IpcError::bad_request(
                    "This forward ID already belongs to a different request or authorization",
                ));
            }
            let chair = posted.waits_for_chair();
            note.body.push(' ');
            note.body.push_str(&format::forwarded_request_status(
                &posted.committee,
                posted.seq,
                auth.is_some(),
                chair,
                self.locale,
            ));
            execution_authorized = Some(auth.is_some());
            let outcome = crate::ipc::DeskOutcome::Delivered {
                destination: intended.to_string(),
                committee: posted.committee.clone(),
                seq: posted.seq,
                chair: chair.cloned(),
            };
            note = note.with_meta(meta::DESK_OUTCOME, serde_json::json!(outcome));
        }
        let note = self.post(note).await?;
        Ok(Forwarded {
            posted,
            note,
            to: intended,
            execution_authorized,
        })
    }

    /// Refused when `committee` takes no part in what passes between this
    /// Senate and the one above: it is private here, or the person did not
    /// name it ([`crate::sharing`]). The Senate above checks only what it
    /// knows of its own committee of that name.
    pub(super) async fn takes_part_above(&self, committee: &CommitteeId) -> Result<(), IpcError> {
        if self
            .on_committee_visibility(committee.clone())
            .await?
            .private
        {
            return Err(IpcError::bad_request(self.locale.pick(
                format!("委员会 {committee} 是私密的，不与上级 Senate 往来。"),
                format!(
                    "Committee {committee} is private: it takes no part in what passes between this Senate and the one above."
                ),
            )));
        }
        let shared = match &self.sharing {
            Some(sharing) => sharing.shared().await.map_err(IpcError::internal)?,
            None => Vec::new(),
        };
        if shared.contains(committee) {
            return Ok(());
        }
        let why = crate::sharing::refusal(committee, self.locale);
        Err(IpcError::bad_request(why))
    }

    /// The Senate above, when `intended` is in it: this Senate's name
    /// there and the client that writes to it. Only the parent: a seat
    /// further up is not forwarded to.
    fn above_for(&self, intended: &Locator) -> Option<(Name, &ApiClient)> {
        let client = self.uplink.as_ref()?;
        let here = self.senate_path()?;
        let parent = here.parent()?.absolute();
        let theirs = intended.senate()?;
        let in_parent =
            parent.ends_with(theirs) && theirs.clone().absolute() != here.clone().absolute();
        in_parent.then(|| (here.name().clone(), client))
    }

    /// Send a desk item back to its sender with the reason: an answer in
    /// the asker's thread.
    pub(crate) async fn on_refuse(
        &self,
        acted_by: &SenatorName,
        committee: CommitteeId,
        seq: Seq,
        reason: String,
        id: Option<EventId>,
    ) -> Result<Posted, IpcError> {
        if reason.trim().is_empty() {
            return Err(IpcError::bad_request("`reason` is empty"));
        }
        let people = self.people();
        let root = match self.docket_item(&committee, seq).await {
            Ok((item, _)) if crate::preside::asked_inside(&item, &Address::Speaker).is_some() => {
                let why = roles_text::asked_inside(item.event.seq, self.locale);
                return Err(IpcError::bad_request(why));
            }
            Ok((item, _)) => item.event,
            Err(error) => self
                .fetch_event(&committee, seq)
                .await
                .ok()
                .filter(|event| event.is_hosted_approval(&people))
                .ok_or(error)?,
        };
        if root.is_hosted_approval(&people) {
            let mut archived = Self::status_event(
                committee,
                Address::Speaker,
                root.seq,
                &StatusPayload::new(senate_core::StatusState::Archived),
                id,
            )
            .with_meta(meta::ACTED_BY, serde_json::json!(acted_by.to_string()))
            .with_meta(meta::HOSTED_APPROVAL, serde_json::json!(root.id));
            archived.body = reason;
            return self.post(archived).await;
        }
        let asker = root.on_behalf_of.clone().unwrap_or(root.from.clone());
        let mut event = NewEvent::new(committee, Kind::Answer, Address::Speaker, reason)
            .to(asker)
            .in_thread(root.seq)
            .with_meta(meta::ACTED_BY, serde_json::json!(acted_by.to_string()));
        if let Some(id) = id {
            event = event.with_id(id);
        }
        self.post(event).await
    }

    /// Make `senator` the chair of `committee`: for the Speaker's office
    /// (`acted_by`, a presiding session) or as the person.
    pub(crate) async fn on_set_chair(
        &self,
        selector: &SessionSelector,
        committee: Option<CommitteeId>,
        senator: SenatorName,
        acted_by: Option<&SenatorName>,
    ) -> Result<ChairInfo, IpcError> {
        let committee = match committee {
            Some(c) => c,
            None => {
                let session = self.resolve(selector)?;
                self.bound(&session)?
            }
        };
        let _guard = self.chair_change(&committee).await;
        if *selector != SessionSelector::default()
            && self.machines.require_appointed.load(Ordering::SeqCst)
            && let Some(actor) = acted_by
        {
            let caller = self.resolve(selector)?;
            let me = self.verified_me().await?;
            if me.appointed_authority
                && me.office.is_some_and(|o| {
                    o.kind == senate_core::SenatorKind::Agent && o.speaker.name() == actor
                })
            {
                if caller.agent != *actor || !caller.is_live() || !me.agents.contains(actor) {
                    return Err(IpcError::bad_request(
                        "Speaker session required / 需要议长本人的会话",
                    ));
                }
                return self
                    .appoint_current(&committee, &senator, ChairDecision::Session(actor.clone()))
                    .await;
            }
        }
        let info = self
            .api
            .set_chair_as(&committee, &senator, acted_by)
            .await
            .map_err(|e| self.refusal(e))?;
        self.note_chair(&info);
        Ok(info)
    }

    /// A refusal from the server, in the person's language when it is one
    /// the bridge knows.
    pub(crate) fn refusal(&self, e: ApiClientError) -> IpcError {
        match e.status() {
            Some(403) => IpcError::new(
                codes::SERVER,
                roles_text::forbidden(&e.to_string(), self.locale),
            ),
            Some(400) => IpcError::new(
                codes::SERVER,
                roles_text::refused(&e.to_string(), self.locale),
            ),
            _ => server_error(e),
        }
    }

    /// `senator` as written on `committee`: the primary an alias there
    /// stands for, else the name itself.
    async fn primary_on(
        &self,
        committee: &CommitteeId,
        senator: SenatorName,
    ) -> Result<SenatorName, IpcError> {
        let aliases = self.api.aliases().await.map_err(server_error)?;
        let written = AliasName {
            committee: Some(committee.clone()),
            alias: senator.clone(),
        };
        Ok(match aliases.resolve(&written, Some(committee)) {
            AliasMatch::One(primary) => primary,
            _ => senator,
        })
    }

    /// `speaker_alias`: the office (`speaker`, a desk worker) gives
    /// `senator` the alias `alias` on `committee`. The server checks the
    /// office's authority; the agent keeps its owner.
    pub(crate) async fn on_speaker_alias(
        &self,
        speaker: &SenatorName,
        committee: CommitteeId,
        senator: SenatorName,
        alias: SenatorName,
    ) -> Result<serde_json::Value, IpcError> {
        let primary = self.primary_on(&committee, senator).await?;
        let alias = self
            .api
            .set_alias_for_office(&primary, &alias, &committee, speaker)
            .await
            .map_err(|e| self.refusal(e))?;
        *lock(&self.display_aliases) = None;
        Ok(serde_json::json!({
            "committee": committee,
            "senator": primary,
            "alias": alias,
        }))
    }

    /// `speaker_unseat`: the office removes `senator`'s seat on `committee`.
    /// The server checks the office's authority.
    pub(crate) async fn on_speaker_unseat(
        &self,
        speaker: &SenatorName,
        committee: CommitteeId,
        senator: SenatorName,
        id: Option<EventId>,
    ) -> Result<senate_core::api::CommitteeSeatInfo, IpcError> {
        let primary = self.primary_on(&committee, senator).await?;
        let _guard = self.chair_change(&committee).await;
        let info = self
            .api
            .set_committee_seat(
                &committee,
                &senate_core::api::SetCommitteeSeat {
                    senator: primary,
                    action: senate_core::CommitteeSeatAction::Unseat,
                    id: id.unwrap_or_default(),
                    acted_by: Some(speaker.clone()),
                    duty: None,
                    keep_alias: false,
                },
            )
            .await
            .map_err(|e| self.refusal(e))?;
        self.forget_aliases();
        self.seat_decided(&committee, &info.senator);
        match self.store.clear_paused_on(&info.senator, &committee) {
            Ok(true) => self.publish(WatchEvent::Sessions),
            Ok(false) => {}
            Err(error) => {
                tracing::warn!(
                    senator = %info.senator,
                    %committee,
                    %error,
                    "clearing paused state after speaker unseat"
                );
            }
        }
        Ok(info)
    }

    // ---- secretaries ----------------------------------------------------------

    /// List, add or remove a senator's secretaries: the session's agent's, or
    /// without a session the person's, unless `for_` names another.
    pub(crate) async fn on_secretaries(
        &self,
        selector: &SessionSelector,
        op: SecretaryOp,
        for_: Option<SenatorName>,
        secretary: Option<SenatorName>,
    ) -> Result<SecretariesReply, IpcError> {
        let named = selector.session_id.is_some() || selector.claude_pid.is_some();
        let session = if named {
            Some(self.resolve(selector)?)
        } else {
            None
        };
        let whose = match (for_, &session) {
            (Some(s), _) => s,
            (None, Some(s)) => s.agent.clone(),
            (None, None) => SenatorName::new(self.config.person.clone())
                .map_err(|e| IpcError::bad_request(e.to_string()))?,
        };
        let all = self.api.secretaries().await.map_err(server_error)?;
        let mut list = all.get(&whose).cloned().unwrap_or_default();
        if op == SecretaryOp::List {
            self.refresh_me().await;
            return Ok(SecretariesReply {
                senator: whose,
                secretaries: list,
                all,
            });
        }
        let Some(secretary) = secretary else {
            return Err(IpcError::bad_request(roles_text::name_a_secretary(
                self.locale,
            )));
        };
        match op {
            SecretaryOp::Add if !list.contains(&secretary) => list.push(secretary),
            SecretaryOp::Remove => list.retain(|s| s != &secretary),
            _ => {}
        }
        // Writing for the Speaker's office: the desk worker acts.
        let acted_by = session
            .as_ref()
            .filter(|s| self.desk_role(&s.agent).is_some())
            .filter(|_| self.office().is_some_and(|o| o.speaker.name() == &whose))
            .map(|s| s.agent.clone());
        let all = self
            .api
            .set_secretaries(&whose, list.clone(), acted_by)
            .await
            .map_err(|e| self.refusal(e))?;
        // The desk may have changed.
        self.refresh_me().await;
        Ok(SecretariesReply {
            senator: whose.clone(),
            secretaries: all.get(&whose).cloned().unwrap_or(list),
            all,
        })
    }

    /// The Speaker's desk workers, its secretaries in order: read, or with
    /// `set` replaced as given. The server decides who may change them (the
    /// Speaker, the person who runs it, or the Speaker's office).
    pub(crate) async fn on_desk(
        &self,
        set: Option<Vec<SenatorName>>,
    ) -> Result<crate::ipc::DeskReply, IpcError> {
        self.refresh_me().await;
        let speaker = self
            .office()
            .and_then(|o| o.desk_owner().cloned())
            .ok_or_else(|| {
                let speaker = self.office().map(|o| o.speaker);
                IpcError::bad_request(roles_text::desk_elsewhere(speaker.as_ref(), self.locale))
            })?;
        let all = match set {
            Some(list) => {
                let mut seen = std::collections::BTreeSet::new();
                if let Some(twice) = list.iter().find(|s| !seen.insert(*s)) {
                    return Err(IpcError::bad_request(roles_text::desk_named_twice(
                        twice,
                        self.locale,
                    )));
                }
                if list.contains(&speaker) {
                    return Err(IpcError::bad_request(roles_text::desk_not_the_speaker(
                        &speaker,
                        self.locale,
                    )));
                }
                let all = self
                    .api
                    .set_secretaries(&speaker, list, None)
                    .await
                    .map_err(|e| self.refusal(e))?;
                // The desk changed.
                self.refresh_me().await;
                all
            }
            None => self.api.secretaries().await.map_err(server_error)?,
        };
        Ok(crate::ipc::DeskReply {
            secretaries: all.get(&speaker).cloned().unwrap_or_default(),
            desk: self.office().map(|o| o.desk).unwrap_or_default(),
            speaker,
        })
    }

    /// Register this machine's companion as a secretary of `agent`, once
    /// per daemon run, keeping the secretaries it already has.
    pub(crate) async fn register_companion(&self, agent: &SenatorName) {
        let name = self.companion_config.name.clone();
        if !self.companion_config.enabled || &name == agent {
            return;
        }
        if !lock(&self.companion_registered).insert(agent.clone()) {
            return;
        }
        let all = match self.api.secretaries().await {
            Ok(all) => all,
            Err(e) => {
                tracing::debug!(%agent, "the companion is not registered as a secretary: {e}");
                lock(&self.companion_registered).remove(agent);
                return;
            }
        };
        let mut list = all.get(agent).cloned().unwrap_or_default();
        if list.contains(&name) {
            return;
        }
        list.push(name.clone());
        match self.api.set_secretaries(agent, list, None).await {
            Ok(_) => {
                tracing::info!(%agent, secretary = %name, "the companion is a secretary of this agent")
            }
            Err(e) => {
                tracing::warn!(%agent, "registering the companion as a secretary: {e}");
                lock(&self.companion_registered).remove(agent);
            }
        }
    }

    // ---- what an agent writes -----------------------------------------------

    /// An agent writes: to addresses on its own committee, or to a
    /// qualified name. A name on another committee (or in another Senate)
    /// is written on its own committee to the Speaker's desk with
    /// `meta.intended`: the boundary rule.
    pub(crate) async fn on_send(
        &self,
        selector: &SessionSelector,
        send: SendMessage,
    ) -> Result<SendReply, IpcError> {
        let SendMessage {
            kind,
            mut to,
            at,
            body,
            refs,
            id,
        } = send;
        let session = self.resolve(selector)?;
        let committee = self.bound(&session)?;
        if body.trim().is_empty() {
            return Err(IpcError::bad_request("`body` is empty"));
        }
        let mut intended = None;
        if matches!(id, Some(ipc::MessageId::Work { .. }))
            && at
                .as_ref()
                .is_some_and(|a| matches!(a.address(), Address::AnyAgent))
        {
            return Err(IpcError::bad_request(
                self.locale
                    .pick("请指定收件人。", "Name an explicit recipient."),
            ));
        }
        if let Some(at) = at {
            // A committee that takes no part with the Senate above asks it
            // nothing either.
            let mut levels = self.levels();
            let outward = match levels.len() {
                1 => Ok(()),
                _ => self.takes_part_above(&committee).await,
            };
            if outward.is_err() {
                levels.truncate(1);
            }
            let (level, found) = crate::client::resolve_outward(&levels, &at, Some(&committee))
                .await
                .map_err(server_error)?;
            match found {
                api::Resolved::Here {
                    committee: there,
                    address,
                    ..
                } if level == 0 && there == committee => {
                    to = vec![address];
                }
                api::Resolved::Here { locator, .. } => intended = Some(locator),
                api::Resolved::Elsewhere => {
                    if let Err(apart) = outward {
                        return Err(self.only_here(&at, &apart).await);
                    }
                    // No Senate this machine reaches has it: refused here,
                    // unless it can be below the topmost one, in a child
                    // Senate it cannot see into.
                    if let Some(reason) = self.nowhere(&at).await? {
                        return Err(self.unresolved(&at, api::Resolved::Unknown { reason }));
                    }
                    intended = Some(at);
                }
                other => return Err(self.unresolved(&at, other)),
            }
        }
        // Resolve single-chair requests in post_message, after deriving any retry ID.
        let chair_request = intended.is_none()
            && kind == SayKind::Request
            && to == [Address::Chair]
            && self.machines.require_appointed.load(Ordering::SeqCst);
        if intended.is_some() {
            to = vec![Address::Speaker];
        } else if kind != SayKind::Note && !chair_request {
            // Validate a question to the chair against the actual holder, while
            // keeping the role address in the log for handover and delivery.
            if to.contains(&Address::Chair)
                && let info = self.verified_chair_info(&committee).await?
                && let Some(holder) = info.chair.as_ref()
            {
                let recipients = to
                    .iter()
                    .map(|address| match address {
                        Address::Chair => Address::senator(holder),
                        other => other.clone(),
                    })
                    .collect::<Vec<_>>();
                routing::check_ask_recipients(&recipients, &self.people(), self.locale)
            } else {
                routing::check_ask_recipients(&to, &self.people(), self.locale)
            }
            .map_err(IpcError::bad_request)?;
        }
        let me = Address::senator(&session.agent);
        if to.contains(&me) {
            return Err(IpcError::bad_request(roles_text::not_yourself(
                &me,
                self.locale,
            )));
        }
        if to.is_empty() {
            return Err(IpcError::bad_request("`to` is empty"));
        }
        let mut refs = refs.unwrap_or_default();
        if refs.branch.is_none() && !matches!(id, Some(ipc::MessageId::Work { .. })) {
            refs.branch = session.branch.clone();
        }
        let mut event = NewEvent::new(committee, kind.event_kind(), me, body)
            .with_to(to)
            .with_refs(refs);
        if let Some(intended) = &intended {
            event = event.with_meta(meta::INTENDED, serde_json::json!(intended.to_string()));
        }
        if chair_request {
            event = event.with_meta(super::committee_ops::CHAIR_TARGET, serde_json::json!(true));
        }
        let (posted, joint) = self.post_message(event, id).await?;
        let desk = posted.to.contains(&Address::Speaker);
        Ok(SendReply {
            joint,
            speaker: desk.then(|| self.office().map(|o| o.speaker)).flatten(),
            senate: desk.then(|| self.senate_path()).flatten(),
            speaker_decides: desk && self.command_chain(),
            posted,
            intended,
        })
    }

    /// A name every Senate this machine reaches said is elsewhere: when the
    /// topmost of them has no Senate above, the reason it is nowhere, else
    /// `None` (it may be above that one, or in a child Senate below it:
    /// a crossing, as before).
    async fn nowhere(&self, at: &Locator) -> Result<Option<String>, IpcError> {
        let levels = self.levels();
        let Some(top) = levels.last() else {
            return Ok(None);
        };
        let (own, top) = if levels.len() == 1 {
            let me = self.api.me().await.map_err(server_error)?;
            (me.clone(), me)
        } else {
            tokio::try_join!(self.api.me(), top.me()).map_err(server_error)?
        };
        Ok(nowhere(at, &own, &top))
    }

    /// This Senate does not have `at`, and the one above was not asked:
    /// `apart` says why the writer's committee takes no part there.
    async fn only_here(&self, at: &Locator, apart: &IpcError) -> IpcError {
        let mut reason = self
            .locale
            .pick("这个 Senate 里没有", "it is not in this Senate")
            .to_owned();
        if at.senate().is_none()
            && let Some(committee) = at.committee()
            && let Ok(me) = self.api.me().await
        {
            let here = me.senate_path();
            reason = senate_core::ids::no_committee(&here, committee, &me.committees);
        }
        reason.push_str(&match self.locale {
            Locale::Zh => format!("。没有去上级 Senate 查找：{}", apart.message),
            Locale::En => format!(
                ". It was not looked for in the Senate above. {}",
                apart.message
            ),
        });
        self.unresolved(at, api::Resolved::Unknown { reason })
    }

    /// A qualified name that resolved to no one, or to several.
    pub(crate) fn unresolved(&self, at: &Locator, found: api::Resolved) -> IpcError {
        match found {
            api::Resolved::Unknown { reason } => IpcError::bad_request(match self.locale {
                Locale::Zh => format!("{} 无法送达：{reason}", at.in_text()),
                Locale::En => format!("{} cannot be reached: {reason}", at.in_text()),
            }),
            api::Resolved::Ambiguous { candidates } => {
                let list = candidates
                    .iter()
                    .map(Locator::in_text)
                    .collect::<Vec<_>>()
                    .join(", ");
                IpcError::bad_request(match self.locale {
                    Locale::Zh => format!("{} 指向不止一处：{list}。写明其中一个。", at.in_text()),
                    Locale::En => format!(
                        "{} names more than one place: {list}. Name one of them.",
                        at.in_text()
                    ),
                })
            }
            _ => IpcError::bad_request(match self.locale {
                Locale::Zh => format!(
                    "{} 不在这个 Senate，也不在它知道的任何上一级 Senate 里。",
                    at.in_text()
                ),
                Locale::En => format!(
                    "{} is not in this Senate, nor in any Senate above it knows of.",
                    at.in_text()
                ),
            }),
        }
    }

    // ---- escalation one step up --------------------------------------------

    /// Who is one step above `agent` for what the task in `root`'s thread waits
    /// for it to decide: as the chair, or by name. `None` when it does not wait
    /// for `agent`, or waits for it as the Speaker, who asks a person.
    async fn one_step_up(
        &self,
        committee: &CommitteeId,
        root: &Event,
        agent: &SenatorName,
    ) -> Result<Option<Address>, IpcError> {
        let task = self.task_now(committee, root).await?;
        let Some(asked) = task.and_then(|task| task.waiting) else {
            return Ok(None);
        };
        let chair = self.current_chair(committee).await;
        let is_chair = chair.as_ref() == Some(agent);
        Ok(match asked.on {
            Address::Chair if is_chair => Some(Address::Speaker),
            Address::Senator(asked) if asked == *agent => Some(match chair {
                Some(_) if !is_chair => Address::Chair,
                _ => Address::Speaker,
            }),
            _ => None,
        })
    }

    /// Whoever a task waits for puts the question to the office above it, in the
    /// same thread. It stays the question of whoever asked first, who hears the
    /// answer.
    async fn pass_on(
        &self,
        session: &Session,
        committee: CommitteeId,
        root: Seq,
        up: Address,
        reason: Option<String>,
        id: Option<EventId>,
    ) -> Result<Posted, IpcError> {
        let mut status = StatusPayload::new(senate_core::StatusState::Suspended);
        status.waiting_on = Some(up.clone());
        status.reason = reason
            .map(|r| r.trim().to_string())
            .filter(|r| !r.is_empty());
        status.check().map_err(IpcError::bad_request)?;
        let from = Address::senator(&session.agent);
        self.post(Self::status_event(committee, from, root, &status, id).to(up))
            .await
    }

    /// `escalate` with no `to`: one step up. What the task waits for the agent
    /// to decide it passes on in the same thread ([`Self::pass_on`]).
    /// Otherwise it asks something of its own. A desk worker hands it to the
    /// Speaker (a principal; an agent Speaker to its own person: it stops
    /// at the Speaker); a member to its committee's chair (a person chair
    /// gets an escalation, an agent chair a question addressed to `chair`
    /// with the thread as the origin); the chair itself, or a committee
    /// with no chair, to the Speaker's desk.
    pub(crate) async fn escalate_up(
        &self,
        session: &Session,
        committee: CommitteeId,
        root: &Event,
        reason: Option<String>,
        id: Option<EventId>,
    ) -> Result<EscalateReply, IpcError> {
        let agent = &session.agent;
        if let Some(up) = self.one_step_up(&committee, root, agent).await? {
            let posted = self
                .pass_on(session, committee, root.seq, up, reason, id)
                .await?;
            return Ok(EscalateReply {
                went: self.office_told(&posted).await,
                posted,
                instead_of: None,
            });
        }
        let people = self.people();
        if self.desk_role(agent).is_some() {
            let person = self
                .office()
                .and_then(|o| o.desk_owner().cloned())
                .filter(|s| people.is_person(s))
                .map(|s| s.name().clone())
                .unwrap_or_else(|| self.config.person.clone());
            return self
                .escalate_to_person(session, committee, root, person, reason, id)
                .await;
        }
        let chair = self.current_chair(&committee).await;
        let up = match &chair {
            Some(c) if c != agent && people.is_person(c) => {
                return self
                    .escalate_to_person(session, committee, root, c.name().clone(), reason, id)
                    .await;
            }
            Some(c) if c != agent => (Address::Chair, EscalatedTo::Chair { chair: c.clone() }),
            _ => (Address::Speaker, EscalatedTo::Desk),
        };
        let reason = reason
            .map(|r| r.trim().to_string())
            .filter(|r| !r.is_empty())
            .unwrap_or_else(|| roles_text::default_escalation(root.seq, self.locale));
        let origin = Origin {
            locator: self.locator_of(&committee, Address::senator(agent)),
            thread: root.seq,
        };
        let mut event = NewEvent::new(committee, Kind::Question, Address::senator(agent), reason)
            .to(up.0)
            .with_meta(meta::ORIGIN, origin.value());
        if let Some(id) = id {
            event = event.with_id(id);
        }
        let posted = self.post(event).await?;
        Ok(EscalateReply {
            posted,
            went: Some(up.1),
            instead_of: None,
        })
    }

    /// The office that `posted` went to, if it went to one.
    async fn office_told(&self, posted: &Posted) -> Option<EscalatedTo> {
        match posted.to.first()? {
            Address::Chair => Some(EscalatedTo::Chair {
                chair: self.current_chair(&posted.committee).await?,
            }),
            Address::Speaker => Some(EscalatedTo::Desk),
            _ => None,
        }
    }

    /// The thread is suspended on `person` (`escalated_to`) or, while the command
    /// chain is on, on the office above the agent: the stored event says which.
    pub(crate) async fn escalate_to_person(
        &self,
        session: &Session,
        committee: CommitteeId,
        root: &Event,
        person: Name,
        reason: Option<String>,
        id: Option<EventId>,
    ) -> Result<EscalateReply, IpcError> {
        let mut status = StatusPayload::new(senate_core::StatusState::Suspended);
        status.escalated_to = Some(person.clone());
        status.reason = reason
            .map(|r| r.trim().to_string())
            .filter(|r| !r.is_empty());
        status.check().map_err(IpcError::bad_request)?;
        let event = Self::status_event(
            committee,
            Address::senator(&session.agent),
            root.seq,
            &status,
            id,
        );
        let posted = self.post(event).await?;
        let office = self.office_told(&posted).await;
        Ok(EscalateReply {
            posted,
            instead_of: office.is_some().then(|| person.clone()),
            went: office.or(Some(EscalatedTo::Person { person })),
        })
    }

    // ---- what `senate status` shows ----------------------------------------------

    /// The roles as this side knows them now, with no request: the office
    /// and the children `/v1/me` last named, the chairs known from the
    /// log, and the registration with the Senate above.
    pub(super) fn cached_chair_info(&self, committee: &CommitteeId) -> Option<ipc::ChairStatus> {
        lock(&self.chairs).get(committee)?.snapshot(
            committee,
            self.machines.require_appointed.load(Ordering::SeqCst),
        )
    }

    pub(crate) fn roles_now(&self) -> RolesReply {
        RolesReply {
            senate: self.senate_path(),
            office: self.office(),
            present: self.present_workers(),
            chairs: lock(&self.chairs)
                .iter()
                .filter_map(|(c, cache)| {
                    cache.snapshot(c, self.machines.require_appointed.load(Ordering::SeqCst))
                })
                .collect(),
            handoffs_person_only: false,
            children: lock(&self.children).clone(),
            uplink: self.uplink_status(),
        }
    }

    /// What the machine's uplink last wrote, when this Senate is a child,
    /// and which committees are shared with the Senate above.
    pub(crate) fn uplink_status(&self) -> Option<crate::ipc::UplinkStatus> {
        let uplink = self.config.uplink.as_ref()?;
        let dir = crate::paths::Paths::new(&self.home).hosted(HOSTED_KEY);
        let mut status =
            crate::ipc::UplinkStatus::read(&dir).unwrap_or_else(|| crate::ipc::UplinkStatus {
                url: uplink.url.clone(),
                parent: None,
                name: self
                    .senate_path()
                    .map(|p| p.name().clone())
                    .unwrap_or_else(|| crate::config::default_desk_name(&self.config.person)),
                speaker: self.speaker_id().unwrap_or_else(|| {
                    SenatorId::here(
                        SenatorName::new(self.config.person.clone())
                            .unwrap_or_else(|_| unreachable!("a handle is a senator name")),
                    )
                }),
                registration: crate::ipc::Registration::Pending,
                at: chrono::Utc::now(),
                shared: None,
            });
        status.shared.clone_from(&lock(&self.shared_above));
        Some(status)
    }

    /// The Speaker of this Senate, as a senator id, when known.
    pub(crate) fn speaker_id(&self) -> Option<SenatorId> {
        self.office().map(|o| o.speaker)
    }
}

/// The event `id` on `committee` in the Senate above, if it is there.
async fn find_above(
    above: &ApiClient,
    committee: &CommitteeId,
    id: &EventId,
) -> Result<Option<Event>, crate::client::ApiClientError> {
    let mut after = Seq::ZERO;
    loop {
        let page = above.events(committee, after, Some(200)).await?;
        let mut last = after;
        for raw in page.events {
            match crate::client::decode_event(raw) {
                crate::client::Decoded::Event(event) if event.id == *id => return Ok(Some(*event)),
                crate::client::Decoded::Event(event) => last = last.max(event.seq),
                crate::client::Decoded::Undecodable { seq, .. } => {
                    last = last.max(seq.unwrap_or(last));
                }
            }
        }
        if !page.has_more || last == after {
            return Ok(None);
        }
        after = last;
    }
}

/// What the roles' requests say, in the bridge's locale.
pub(crate) mod roles_text {
    use senate_core::{Address, CommitteeId, Locale, Locator, SenatorName, Seq};

    fn mention(s: &SenatorName) -> String {
        Address::senator(s).in_text()
    }

    fn mentions(names: &[SenatorName]) -> String {
        names.iter().map(mention).collect::<Vec<_>>().join(", ")
    }

    pub(crate) fn not_chairing(
        agent: &SenatorName,
        committee: &CommitteeId,
        chair: Option<&SenatorName>,
        locale: Locale,
    ) -> String {
        let me = mention(agent);
        let chair = chair.map(mention);
        match (locale, chair) {
            (Locale::Zh, Some(c)) => format!(
                "{me} 不是委员会 `{committee}` 的主席（chair），{c} 才是；这个会话不能使用主席工具。\
                 主席工具（chair: docket、route、cover、escalate）用来处理\
                 等待主席的事项，只归主席使用；要找主席，用 ask 发给 `chair`。"
            ),
            (Locale::Zh, None) => format!(
                "{me} 不是委员会 `{committee}` 的主席（chair）；这个会话不能使用主席工具。\
                 主席工具（chair: docket、route、cover、escalate）用来处理\
                 等待主席的事项，只归主席使用；要找主席，用 ask 发给 `chair`。"
            ),
            (Locale::En, Some(c)) => format!(
                "{me} does not chair the committee `{committee}`: the chair of `{committee}` is \
                 {c}, so this session cannot use the chair tool. The chair tool (`chair`: docket, \
                 route, cover, escalate) works what awaits the chair and is the \
                 chair's alone; to reach the chair, ask `chair`."
            ),
            (Locale::En, None) => format!(
                "{me} does not chair the committee `{committee}`, so this session cannot use the chair \
                 tool. The chair tool (`chair`: docket, route, cover, escalate) \
                 works what awaits the chair and is the chair's alone; to reach the chair, ask \
                 `chair`."
            ),
        }
    }

    pub(crate) fn not_on_chair_docket(committee: &CommitteeId, seq: Seq, locale: Locale) -> String {
        match locale {
            Locale::Zh => format!(
                "`{committee}` 的 seq {seq} 不在主席（chair）的待办里（可能已处理）。先用 chair_docket 看看。"
            ),
            Locale::En => format!(
                "seq {seq} in `{committee}` does not await the chair (it may be dealt with). Look \
                 with chair_docket first."
            ),
        }
    }

    pub(crate) fn not_a_candidate(
        to: &SenatorName,
        candidates: &[SenatorName],
        locale: Locale,
    ) -> String {
        let to = mention(to);
        match locale {
            Locale::Zh => format!("{to} 不是候选之一；从 {} 中选一个。", mentions(candidates)),
            Locale::En => format!(
                "{to} is not one of the candidates; pick one of {}.",
                mentions(candidates)
            ),
        }
    }

    pub(crate) fn never_reroute(locale: Locale) -> String {
        locale
            .pick(
                "这是问某个不在的成员的问题：不转给别人。用 chair_cover 依据它自己的 checkpoint 代答，\
                 或 chair_escalate 交给 Speaker 的办公桌。",
                "This is a question to an absent member: it is never rerouted to someone else. \
                 Answer for it from its own checkpoint with chair_cover, or put it to the Speaker's \
                 desk with chair_escalate.",
            )
            .to_owned()
    }

    pub(crate) fn asked_inside(root: Seq, locale: Locale) -> String {
        match locale {
            Locale::Zh => format!(
                "这是任务 {root} 里的提问，不能转派或退回。在它的 thread 里回答（answer），或往上交一级（escalate）。\
                 需要别的 agent 提供情况时，用 ask 问它。"
            ),
            Locale::En => format!(
                "This is a question inside task {root}: it is not routed or sent back. Answer it in its thread \
                 (answer), or pass it one step up (escalate). To hear from another agent first, ask it."
            ),
        }
    }

    pub(crate) fn route_to_a_member(to: &SenatorName, locale: Locale) -> String {
        let to = mention(to);
        match locale {
            Locale::Zh => format!("只能交给这个委员会的另一个 agent，不能交给 {to}。"),
            Locale::En => format!("Route it to another agent of this committee, not to {to}."),
        }
    }

    pub(crate) fn never_a_request(locale: Locale) -> String {
        locale
            .pick(
                "secretary 只代答问题，不替它去做请求：留着，它回来后会自己收到。",
                "A secretary answers questions for its principal and never performs a request: \
                 leave it, the agent gets it itself when it returns.",
            )
            .to_owned()
    }

    pub(crate) fn not_yours_to_cover(principal: &SenatorName, locale: Locale) -> String {
        let principal = mention(principal);
        match locale {
            Locale::Zh => format!(
                "这个问题现在不归你代 {principal} 回答：它已经回来了，或已有人回答了，\
                 或你不是它的第一个在线的 secretary。"
            ),
            Locale::En => format!(
                "This question is not yours to answer for {principal} now: it is back, or \
                 someone answered, or you are not its first present secretary."
            ),
        }
    }

    pub(crate) fn no_checkpoint_to_cover(principal: &SenatorName, locale: Locale) -> String {
        let principal = mention(principal);
        match locale {
            Locale::Zh => format!(
                "{principal} 在这个委员会没有 checkpoint，没有依据可以代它回答：留着，它回来后会自己收到。"
            ),
            Locale::En => format!(
                "{principal} has no checkpoint on this committee, so there is nothing to answer \
                 for it from: leave it, it gets it itself when it returns."
            ),
        }
    }

    pub(crate) fn not_away(locale: Locale) -> String {
        locale
            .pick(
                "这件事不是问某个不在的成员的问题，不能代答。用 chair_route 或 chair_escalate。",
                "This item is not a question to an absent member, so there is no one to answer \
                 for. Use chair_route or chair_escalate.",
            )
            .to_owned()
    }

    pub(crate) fn not_its_question(
        agent: &SenatorName,
        agents: &[SenatorName],
        locale: Locale,
    ) -> String {
        let agent = mention(agent);
        match locale {
            Locale::Zh => format!(
                "这个问题不是问 {agent} 的；只能代 {} 回答。",
                mentions(agents)
            ),
            Locale::En => format!(
                "The question was not addressed to {agent}; answer only for {}.",
                mentions(agents)
            ),
        }
    }

    pub(crate) fn name_which(agents: &[SenatorName], locale: Locale) -> String {
        match locale {
            Locale::Zh => format!(
                "问题问的是几个成员：用 `agent` 指定代谁回答：{}。",
                mentions(agents)
            ),
            Locale::En => format!(
                "The question went to several members: name the one you answer for with `agent`: {}.",
                mentions(agents)
            ),
        }
    }

    pub(crate) fn no_checkpoint(agent: &SenatorName, locale: Locale) -> String {
        let agent = mention(agent);
        match locale {
            Locale::Zh => format!(
                "{agent} 在这个委员会没有 checkpoint，没有依据可以代它回答。用 chair_escalate 交给 Speaker 的办公桌。"
            ),
            Locale::En => format!(
                "{agent} has no checkpoint on this committee, so there is nothing to answer for it \
                 from. Put it to the Speaker's desk with chair_escalate."
            ),
        }
    }

    /// The first line of a chair's answer for an absent member.
    pub(crate) fn covering_line(member: &SenatorName, checkpoint: Seq, locale: Locale) -> String {
        let member = mention(member);
        match locale {
            Locale::Zh => format!("（主席代 {member} 回答，依据它的 checkpoint seq {checkpoint}）"),
            Locale::En => {
                format!("(the chair answering for {member}, from its checkpoint seq {checkpoint})")
            }
        }
    }

    pub(crate) fn nothing_intended(locale: Locale) -> String {
        locale
            .pick(
                "这件事没有写明要送去哪里（没有 meta.intended）：用 speaker_route 交给这里的 agent，\
                 或 speaker_escalate。",
                "This item names no intended recipient (no meta.intended): hand it to an agent \
                 here with speaker_route, or use speaker_escalate.",
            )
            .to_owned()
    }

    pub(crate) fn not_in_this_senate(to: &Locator, locale: Locale) -> String {
        let to = to.in_text();
        match locale {
            Locale::Zh => format!(
                "{to} 在另一个 Senate：这里只能转给本 Senate 的席位。把它留给 Speaker，或用 speaker_refuse 说明理由退回。"
            ),
            Locale::En => format!(
                "{to} is in another Senate: only a seat of this Senate can be forwarded to from \
                 here. Leave it for the Speaker, or send it back with a reason with speaker_refuse."
            ),
        }
    }

    /// The desk's note in the asker's thread.
    pub(crate) fn forwarded_note(to: &Locator, locale: Locale) -> String {
        let to = to.in_text();
        match locale {
            Locale::Zh => format!("Speaker 办公室已把它转给 {to}；回答会发回这个 thread。"),
            Locale::En => format!(
                "The Speaker's office forwarded this to {to}; the answer comes back to this thread."
            ),
        }
    }

    pub(crate) fn forbidden(detail: &str, locale: Locale) -> String {
        match locale {
            Locale::Zh => format!(
                "Senate 拒绝了：只有这个 senator 自己、运行它的 principal 或 Speaker 办公室可以这样做。（{detail}）"
            ),
            Locale::En => format!(
                "The Senate refused: only that senator itself, the principal that runs it, or the \
                 Speaker's office may do this. ({detail})"
            ),
        }
    }

    pub(crate) fn refused(detail: &str, locale: Locale) -> String {
        match locale {
            Locale::Zh => format!("Senate 拒绝了这个请求：{detail}"),
            Locale::En => format!("The Senate refused this: {detail}"),
        }
    }

    /// No desk is kept in this Senate: its Speaker (`speaker`, when known)
    /// is an agent of another Senate, whose desk is there.
    pub(crate) fn desk_elsewhere(
        speaker: Option<&senate_core::SenatorId>,
        locale: Locale,
    ) -> String {
        match (speaker, locale) {
            (Some(speaker), Locale::Zh) => {
                let senate = speaker
                    .senate()
                    .map_or_else(|| "另一个 Senate".to_owned(), |s| format!("Senate {s}"));
                format!(
                    "这个 Senate 的 Speaker [{speaker}] 是 {senate} 的 agent，不是这里的人：它的 desk 在 {senate}，在那里设置它的 secretary。"
                )
            }
            (Some(speaker), Locale::En) => {
                let senate = speaker.senate().map_or_else(
                    || "another Senate".to_owned(),
                    |s| format!("the Senate {s}"),
                );
                format!(
                    "This Senate's Speaker, [{speaker}], is an agent of {senate}, not a person here: \
                     its desk is kept in {senate}; appoint its secretaries there."
                )
            }
            (None, Locale::Zh) => "这个 Senate 还没有已知的 Speaker，所以没有 desk。".to_owned(),
            (None, Locale::En) => {
                "This Senate has no Speaker known yet, so it has no desk.".to_owned()
            }
        }
    }

    pub(crate) fn desk_named_twice(senator: &SenatorName, locale: Locale) -> String {
        let who = Address::senator(senator).in_text();
        match locale {
            Locale::Zh => format!("{who} 被列了两次；每个 desk worker 只能出现一次。"),
            Locale::En => format!("{who} is named twice; name each desk worker once."),
        }
    }

    pub(crate) fn desk_not_the_speaker(speaker: &SenatorName, locale: Locale) -> String {
        let who = Address::senator(speaker).in_text();
        match locale {
            Locale::Zh => format!(
                "{who} 是 Speaker 本人，不能做自己的 secretary；它是 agent 时本来就排在 desk 第一位。"
            ),
            Locale::En => format!(
                "{who} is the Speaker itself, not one of its secretaries; as an agent it works the \
                 desk first anyway."
            ),
        }
    }

    pub(crate) fn name_a_secretary(locale: Locale) -> String {
        locale
            .pick(
                "说明要加入或移除哪个 secretary（一个 agent 的名字）。",
                "Name the secretary to add or remove (an agent's name).",
            )
            .to_owned()
    }

    pub(crate) fn not_yourself(me: &Address, locale: Locale) -> String {
        match locale {
            Locale::Zh => format!("{} 就是这个会话自己；请写给别人", me.in_text()),
            Locale::En => format!(
                "{} is this session's own agent; write to someone else",
                me.in_text()
            ),
        }
    }

    pub(crate) fn default_escalation(thread: Seq, locale: Locale) -> String {
        match locale {
            Locale::Zh => format!("thread {thread} 需要上一级处理。"),
            Locale::En => format!("Thread {thread} needs someone one step up."),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::roles_text;
    use senate_core::{CommitteeId, Locale, SenatorName};

    #[test]
    fn a_non_chair_is_told_who_chairs_in_both_languages() {
        let me: SenatorName = "codex".parse().unwrap();
        let chair: SenatorName = "claude".parse().unwrap();
        let c = CommitteeId::new("ledger").unwrap();
        let en = roles_text::not_chairing(&me, &c, Some(&chair), Locale::En);
        assert!(en.contains("[senator::codex] does not chair the committee `ledger`"));
        assert!(
            en.contains("the chair of `ledger` is [senator::claude]"),
            "{en}"
        );
        assert!(en.contains("`chair`: docket"), "{en}");
        let zh = roles_text::not_chairing(&me, &c, None, Locale::Zh);
        assert!(zh.starts_with("[senator::codex] 不是委员会 `ledger` 的主席"));
    }
}

/// Why `at` can be in no Senate reachable from `own` (this machine's
/// Senate) when every Senate up to `top` said it is elsewhere: `None` when
/// `top` has a Senate above (ask there), or `at` names a Senate below `top`
/// through one of its registered children (a crossing it cannot see into).
pub(crate) fn nowhere(at: &Locator, own: &api::Me, top: &api::Me) -> Option<String> {
    if top.parent.is_some() {
        return None;
    }
    let top_path = top.senate_path();
    let own_path = own.senate_path();
    let Some(senate) = at.senate() else {
        // A committee with no Senate named: here, or above. Neither has it.
        let committee = at.committee()?;
        let mut known: Vec<CommitteeId> = own.committees.clone();
        for c in &top.committees {
            if !known.contains(c) {
                known.push(c.clone());
            }
        }
        let above = if own_path.same_names(&top_path) {
            String::new()
        } else {
            format!(" nor in {top_path}")
        };
        let reason = senate_core::ids::no_committee(&own_path, committee, &known);
        return Some(format!("{reason}{above}"));
    };
    let children: Vec<&Name> = top.children.iter().map(|c| &c.name).collect();
    // The first Senate below `top` the name goes through, if it goes below.
    let below = if senate.is_absolute() {
        let (names, top_names) = (senate.names(), top_path.names());
        (names.len() > top_names.len() && names.starts_with(top_names))
            .then(|| &names[top_names.len()])
    } else {
        senate.names().first()
    };
    if below.is_some_and(|first| children.contains(&first)) {
        return None;
    }
    // A Senate nobody here knows: the paths that are known, closest first.
    let mut paths: Vec<String> = vec![own_path.to_string(), top_path.to_string()];
    for child in &children {
        if let Ok(path) = top_path.clone().child((*child).clone()) {
            paths.push(path.to_string());
        }
    }
    paths.dedup();
    let last = senate.name().to_string();
    let close: Vec<String> = paths
        .iter()
        .filter(|p| p.rsplit('/').next() == Some(last.as_str()))
        .cloned()
        .chain(senate_core::ids::closest_names(
            &senate.to_string(),
            paths.iter().map(String::as_str),
            3,
        ))
        .fold(Vec::new(), |mut out, p| {
            if !out.contains(&p) && out.len() < 3 {
                out.push(p);
            }
            out
        });
    let reason = format!("no Senate `{senate}` is reachable from {own_path}");
    Some(if close.is_empty() {
        reason
    } else {
        let list = close
            .iter()
            .map(|p| format!("`{p}`"))
            .collect::<Vec<_>>()
            .join(", ");
        format!("{reason}; did you mean {list}?")
    })
}

#[cfg(test)]
mod nowhere_tests {
    use super::nowhere;
    use senate_core::{Locator, api::Me};

    fn me(value: serde_json::Value) -> Me {
        serde_json::from_value(value).unwrap()
    }

    /// Wendell's machine: `/senate/dark-conclave`, under the root `/senate`,
    /// which has it and `other-desk` as registered children.
    fn tree() -> (Me, Me) {
        let own = me(serde_json::json!({
            "person": "wendell", "senate": "dark-conclave", "parent": "/senate",
            "committees": ["yoki-ios-wendell-feat-iphone-duo-modal", "lama-ludo-ios-feat-iphone-duo-main"],
            "epoch": "e"
        }));
        let top = me(serde_json::json!({
            "person": "wendell", "senate": "senate",
            "committees": ["senate"],
            "children": [
                {"name": "dark-conclave", "speaker": "wendell"},
                {"name": "other-desk", "speaker": "bob"}
            ],
            "epoch": "e"
        }));
        (own, top)
    }

    fn at(s: &str) -> Locator {
        s.parse().unwrap()
    }

    #[test]
    fn a_committee_no_reachable_senate_has_is_refused_with_its_closest_names() {
        let (own, top) = tree();
        let why = nowhere(&at("yoki-ios-feat-iphone-duo-modal::chair"), &own, &top).unwrap();
        assert!(
            why.starts_with(
                "no committee `yoki-ios-feat-iphone-duo-modal` in /senate/dark-conclave; did you mean `yoki-ios-wendell-feat-iphone-duo-modal`"
            ) && why.ends_with(" nor in /senate"),
            "{why}"
        );
        // A Senate path written from the root that names no Senate there:
        // the one it probably meant.
        let why = nowhere(
            &at("/dark-conclave::yoki-ios-feat-iphone-duo-modal::chair"),
            &own,
            &top,
        )
        .unwrap();
        assert!(
            why.starts_with("no Senate `/dark-conclave` is reachable from /senate/dark-conclave")
                && why.contains("`/senate/dark-conclave`"),
            "{why}"
        );
    }

    #[test]
    fn what_may_be_in_a_child_or_above_still_crosses() {
        let (own, top) = tree();
        // Below the root, through a registered child it cannot see into.
        for name in [
            "/senate/other-desk::ledger::chair",
            "other-desk::ledger::senator::claude",
            "/senate/other-desk/deeper::ledger::speaker",
        ] {
            assert_eq!(nowhere(&at(name), &own, &top), None, "{name}");
        }
        // The topmost Senate reached has one above: ask there, as before.
        let mut child_top = top.clone();
        child_top.parent = Some("/acme".parse().unwrap());
        assert_eq!(nowhere(&at("no-such::chair"), &own, &child_top), None);
        // An unregistered Senate below the root is nowhere.
        assert!(nowhere(&at("/senate/gone::ledger::chair"), &own, &top).is_some());
    }
}
